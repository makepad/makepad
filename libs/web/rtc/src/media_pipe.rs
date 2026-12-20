//! Safe WebRTC media encode/decode pipelines bridging `MediaStreamTrack` <-> `RtpMux`:
//! - Outbound & inbound H.264 and VP8 video (`makepad-platform-video`, feature-gated `video-codec`)
//! - Outbound & inbound audio (`audio_codec`), 20 ms a packet, with delay-budgeted jitter buffer + PLC,
//!   and the key presses in its place (`dtmf`).

use crate::{
    audio_codec::{AudioCodec, AudioDecoder, AudioEncoder, FRAME},
    peer_conn::{dtmf::{Tone, TonePlayer}, parameters::RtpEncoding},
    stats::{EncoderStats, ReceiverStats, SourceStats, TransportStats},
    stream::{LiveAudioTrackSource, LiveVideoTrackSource, MediaStreamTrack, TrackKind, TrackReadyState, TrackSource},
    video_limits::VideoLimits,
    yuv::{black_nv12, shrink_nv12},
};
#[cfg(feature = "video-codec")]
use crate::yuv::make_cpu_nv12_surface;
use makepad_opus::RATE as OPUS_RATE;
#[cfg(feature = "video-codec")]
use makepad_web_types::media::{FrameLease, FrameRelease, VideoColorSpace};
use makepad_web_types::{
    media::{VideoFrameBacking, VideoFrameSurface, VideoPixelLayout},
    rtc::CapturedAudioChunk,
};
use makepad_webrtc::{
    rtp::{AccessUnit, VideoCodec},
    rtp_mux::{MuxEvent, RtpMux, RtpPacer},
};
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    sync::Arc,
    time::Duration,
};
#[cfg(feature = "video-codec")]
use std::{
    sync::atomic::{AtomicU64, Ordering},
    time::Instant,
};

#[cfg(feature = "video-codec")]
use makepad_video::{
    annex_b,
    DecodedFrame, DecodedPicture, StreamVideoCodec, VideoStreamDecoder, VideoStreamEncoder,
    VideoStreamEncoderOptions,
};

/// Reserve room for reordering on top of the selected playout delay.
const REORDER_MS: u64 = 150;
const JITTER_TARGET_DEPTH: usize = 2;
const KEYFRAME_DEBOUNCE_MS: u64 = 250;
/// Video bitrates, for a picture that is not scaled down: the first one, and the range.
const START_KBPS: u32 = 800;
const MIN_KBPS: u32 = 150;
const MAX_KBPS: u32 = 4000;
const OPUS_BPS: u32 = 32_000;
/// More than this in 20 ms does not fit a packet with its extensions.
const MAX_AUDIO_BYTES: usize = 1_150;

#[cfg(feature = "video-codec")]
static NEXT_DECODED_FRAME_ID: AtomicU64 = AtomicU64::new(1);

#[cfg(feature = "video-codec")]
struct GpuPictureLease {
    picture: DecodedPicture,
    width: u32,
    height: u32,
}

#[cfg(feature = "video-codec")]
impl FrameRelease for GpuPictureLease {
    fn read_rgba8(&self) -> Option<(u32, u32, Vec<u8>)> {
        let rgb = self.picture.read_rgb8().ok()?;
        let mut rgba = Vec::with_capacity((rgb.len() / 3) * 4);
        for px in rgb.chunks_exact(3) {
            rgba.extend_from_slice(&[px[0], px[1], px[2], 255]);
        }
        Some((self.width, self.height, rgba))
    }
}

/// A track that can be sent now.
fn live(track: &Option<Arc<MediaStreamTrack>>) -> Option<&Arc<MediaStreamTrack>> {
    track.as_ref().filter(|t| t.ready_state() == TrackReadyState::Live)
}

fn same_track(a: &Option<Arc<MediaStreamTrack>>, b: &Option<Arc<MediaStreamTrack>>) -> bool {
    a.as_ref().map(|t| t.id()) == b.as_ref().map(|t| t.id())
}

/// The 90 kHz RTP clock of a video section at a time in units of 100 ns.
#[cfg(feature = "video-codec")]
fn video_rtp_time(pts_100ns: i64) -> u32 { (pts_100ns * 9 / 1000) as u32 }

/// The time of a picture with an RTP timestamp, in units of 100 ns.
#[cfg(feature = "video-codec")]
fn picture_time(timestamp: u32) -> i64 { i64::from(timestamp) * 1000 / 9 }

/// The RTP timestamp a picture of a peer came with.
pub fn rtp_timestamp(picture: &VideoFrameSurface) -> u32 { ((picture.pts_ns / 100 * 9 + 999) / 1000) as u32 }

/// Encoders choose a level of their own. The stream names none above what the receiver takes.
#[cfg(feature = "video-codec")]
fn at_level(au: Vec<u8>, level: u8, key: bool) -> Vec<u8> {
    let names_more = |nal: &&[u8]| nal.first().is_some_and(|b| b & 0x1f == 7) && nal.get(3).is_some_and(|l| *l > level);
    if !key || !annex_b::split_annex_b(&au).iter().any(names_more) { return au; }
    annex_b::with_sps_level_idc(&au, level).unwrap_or(au)
}

/// Pictures counted over the last second.
#[derive(Default)]
struct FrameRate(VecDeque<u64>);

impl FrameRate {
    fn note(&mut self, now_ms: u64) {
        self.0.push_back(now_ms);
        while self.0.front().is_some_and(|at| at + 1000 <= now_ms) { self.0.pop_front(); }
    }

    fn at(&self, now_ms: u64) -> f64 { self.0.iter().filter(|at| **at + 1000 > now_ms).count() as f64 }
}

/// Lets pictures through at a rate. A camera is not that regular, so each may be early by a part
/// of the time between two.
#[derive(Default)]
struct FramePace {
    next_ms: f64,
    early_ms: f64,
}

impl FramePace {
    fn is_due(&self, now_ms: f64) -> bool { now_ms + self.early_ms >= self.next_ms }

    fn note(&mut self, now_ms: f64, per_second: f64) {
        let interval = 1000.0 / per_second;
        self.next_ms = if now_ms - self.next_ms < interval { self.next_ms } else { now_ms } + interval;
        self.early_ms = interval.min(1000.0) / 4.0;
    }
}

/// One stream of a video sender. Its encoder stays while tracks come and go.
struct VideoLayer {
    encoding: RtpEncoding,
    /// What the peer takes.
    limits: VideoLimits,
    /// The last picture it took.
    last_seq: u64,
    width: u32,
    height: u32,
    bitrate_kbps: u32,
    last_keyframe_req_ms: u64,
    last_muted_frame_ms: u64,
    pace: FramePace,
    pacer: RtpPacer,
    unmuted: bool,
    rate: FrameRate,
    encode_time: Duration,
    #[cfg(feature = "video-codec")]
    encoder: Option<VideoStreamEncoder>,
    /// The size the platform last had no encoder for, and when: asked again a second later.
    #[cfg(feature = "video-codec")]
    refused: Option<((u32, u32), u64)>,
}

impl VideoLayer {
    fn new(encoding: RtpEncoding, limits: VideoLimits) -> Self {
        Self {
            encoding, limits, last_seq: 0, width: 0, height: 0, bitrate_kbps: START_KBPS, last_keyframe_req_ms: 0,
            last_muted_frame_ms: 0, pacer: RtpPacer::default(), unmuted: false, pace: FramePace::default(), rate: FrameRate::default(), encode_time: Duration::ZERO,
            #[cfg(feature = "video-codec")]
            encoder: None,
            #[cfg(feature = "video-codec")]
            refused: None,
        }
    }

    fn scale(&self) -> f64 { self.encoding.scale_resolution_down_by.unwrap_or(1.0).max(1.0) }

    /// The newest picture and its negotiated size, once per frame and no
    /// sooner than the app and the peer allow.
    fn next_picture(&mut self, source: &LiveVideoTrackSource, now_ms: u64) -> Option<(VideoFrameSurface, (u32, u32))> {
        let now = now_ms as f64;
        if !self.pace.is_due(now) { return None; }
        let picture = source.latest_after(&mut self.last_seq)?;
        let size = self.limits.fit((picture.width, picture.height), self.scale());
        self.pace.note(now, self.limits.rate(size).min(self.encoding.max_framerate.unwrap_or(f64::INFINITY)));
        Some((picture, size))
    }

    fn request_keyframe(&mut self, now_ms: u64) {
        if now_ms.saturating_sub(self.last_keyframe_req_ms) < KEYFRAME_DEBOUNCE_MS {
            return;
        }
        self.last_keyframe_req_ms = now_ms;
        #[cfg(feature = "video-codec")]
        if let Some(enc) = self.encoder.as_mut() {
            enc.request_keyframe();
        }
    }

    fn set_bitrate_kbps(&mut self, kbps: u32) {
        self.bitrate_kbps = kbps;
        #[cfg(feature = "video-codec")]
        if let Some(enc) = self.encoder.as_mut() {
            enc.set_bitrate_kbps(kbps);
        }
    }

    /// Another track, or none: a picture of the last one is not sent.
    fn restart(&mut self) { (self.last_seq, self.pace, self.pacer) = Default::default(); }

    #[cfg(feature = "video-codec")]
    fn ensure_encoder(&mut self, w: u32, h: u32, now_ms: u64) -> bool {
        if w == 0 || h == 0 || w % 2 != 0 || h % 2 != 0 {
            return false;
        }
        if self.encoder.is_some() && self.width == w && self.height == h {
            return true;
        }
        if self.refused.is_some_and(|(size, at)| size == (w, h) && now_ms < at + 1000) {
            return false;
        }
        let opts = VideoStreamEncoderOptions {
            codec: StreamVideoCodec::H264,
            width: w,
            height: h,
            fps: 30,
            bitrate_kbps: self.bitrate_kbps,
            keyint: 30,
            low_latency: true,
            full_chroma: false,
            constrained_baseline: self.limits.codec == VideoCodec::H264,
        };
        let encoder = match self.limits.codec {
            VideoCodec::H264 => VideoStreamEncoder::new(opts),
            VideoCodec::Vp8 => VideoStreamEncoder::new_vp8(opts),
        };
        // The negotiated profile stands: a platform that does not encode it sends no video.
        self.encoder = match encoder {
            Ok(mut enc) => {
                enc.request_keyframe();
                (self.width, self.height, self.refused) = (w, h, None);
                Some(enc)
            }
            Err(error) => {
                if self.refused.is_none_or(|(size, _)| size != (w, h)) {
                    eprintln!("RTC {:?} encoder unavailable at {w}x{h}: {error:?}", self.limits.codec);
                }
                self.refused = Some(((w, h), now_ms));
                None
            }
        };
        self.encoder.is_some()
    }

    /// Encodes what there is to send now. `source` is missing without a live track. `send` takes
    /// each access unit.
    fn step(&mut self, source: Option<&LiveVideoTrackSource>, enabled: bool, now_ms: u64, send: &mut dyn FnMut(u32, &[u8], bool)) {
        if !self.encoding.active {
            // The next picture after the pause has to stand on its own.
            #[cfg(feature = "video-codec")]
            { self.encoder = None; }
            return;
        }
        let Some(source) = source else { return };
        let picture = self.next_picture(source, now_ms);
        let input = if enabled {
            picture.and_then(|(picture, size)| {
                if picture.layout != VideoPixelLayout::CpuNv12 { return None; }
                let VideoFrameBacking::CpuBytes(bytes) = picture.backing else { return None };
                let from = (picture.width, picture.height);
                let bytes = if from == size { bytes } else { Arc::new(shrink_nv12(&bytes, from, size)?) };
                Some((size.0, size.1, bytes))
            })
        } else if now_ms.saturating_sub(self.last_muted_frame_ms) >= 1000 {
            self.last_muted_frame_ms = now_ms;
            let size = if self.width >= 16 && self.height >= 16 { (self.width, self.height) } else { (64, 64) };
            let (w, h) = self.limits.fit(size, 1.0);
            black_nv12(w, h).map(|black| (w, h, Arc::new(black)))
        } else {
            None
        };

        #[cfg(feature = "video-codec")]
        if let Some((w, h, nv12)) = input {
            if self.ensure_encoder(w, h, now_ms) {
                let pts_100ns = (now_ms as i64).saturating_mul(10_000);
                if let Some(enc) = self.encoder.as_mut() {
                    let start = Instant::now();
                    let mut pkts = enc.push_frame_nv12(&nv12, pts_100ns).unwrap_or_default();
                    if pkts.is_empty() && enc.in_flight() > 0 {
                        if let Ok(flushed) = enc.flush() {
                            pkts.extend(flushed);
                        }
                    }
                    self.encode_time += start.elapsed();
                    for pkt in pkts {
                        self.rate.note(now_ms);
                        let data = match self.limits.codec {
                            VideoCodec::H264 => at_level(pkt.data, self.limits.level, pkt.is_key),
                            VideoCodec::Vp8 => pkt.data,
                        };
                        send(video_rtp_time(pkt.pts_100ns), &data, pkt.is_key);
                    }
                }
            }
        }
        #[cfg(not(feature = "video-codec"))]
        {
            let _ = (send, input, self.limits.level);
        }
    }
}

/// One video sender for the life of its section, with a layer for each of its streams.
#[derive(Default)]
struct VideoSenderPipe {
    track: Option<Arc<MediaStreamTrack>>,
    layers: Vec<VideoLayer>,
    /// What the peer says the path carries.
    path_kbps: Option<u32>,
    source: SourceStats,
    source_seq: u64,
    source_rate: FrameRate,
}

impl VideoSenderPipe {
    fn set_track(&mut self, track: Option<Arc<MediaStreamTrack>>) {
        if same_track(&self.track, &track) { return; }
        self.track = track;
        (self.source, self.source_seq, self.source_rate) = Default::default();
        for layer in &mut self.layers { layer.restart(); }
    }

    /// Layers that stay, by their names, keep their encoders.
    fn set_encodings(&mut self, encodings: Vec<(RtpEncoding, VideoLimits)>) {
        let mut before = std::mem::take(&mut self.layers);
        self.layers = encodings.into_iter().map(|(encoding, limits)| {
            let Some(i) = before.iter().position(|l| l.encoding.rid == encoding.rid) else { return VideoLayer::new(encoding, limits) };
            let mut layer = before.swap_remove(i);
            if layer.encoding.max_framerate != encoding.max_framerate { layer.pace = FramePace::default(); }
            if layer.limits.codec != limits.codec { return VideoLayer::new(encoding, limits); }
            (layer.encoding, layer.limits) = (encoding, limits);
            layer
        }).collect();
        self.share_bitrate();
    }

    /// Gives the layers their part of the path, the smallest first, so that it arrives whatever
    /// happens to the larger ones.
    fn share_bitrate(&mut self) {
        let mut left = self.path_kbps;
        let mut order: Vec<usize> = (0..self.layers.len()).filter(|i| self.layers[*i].encoding.active).collect();
        order.sort_by(|a, b| self.layers[*b].scale().total_cmp(&self.layers[*a].scale()));
        for i in order {
            let layer = &mut self.layers[i];
            let wanted = f64::from(if left.is_some() { MAX_KBPS } else { START_KBPS }) / (layer.scale() * layer.scale());
            let limit = layer.encoding.max_bitrate.map_or(MAX_KBPS, |bps| (bps / 1000).max(1)).min(layer.limits.kbps);
            let kbps = (wanted as u32).min(left.unwrap_or(MAX_KBPS)).max(MIN_KBPS).min(limit);
            left = left.map(|l| l.saturating_sub(kbps));
            layer.set_bitrate_kbps(kbps);
        }
    }

    fn set_path_bps(&mut self, bps: u64) {
        self.path_kbps = Some((bps / 1000).min(u64::from(u32::MAX)) as u32);
        self.share_bitrate();
    }

    fn step(&mut self, mid: &str, now_ms: u64, mux: &mut RtpMux, out: &mut Vec<Vec<u8>>) {
        let track = live(&self.track);
        let enabled = track.is_some_and(|t| t.enabled() && !t.muted());
        let source = track.and_then(|t| match t.source() {
            TrackSource::Video(source) => Some(source.as_ref()),
            TrackSource::Audio(_) => None,
        });
        if let Some(source) = source {
            source.poll_capture();
            if let Some(picture) = source.latest_after(&mut self.source_seq) {
                self.source.frames += 1;
                self.source_rate.note(now_ms);
                (self.source.width, self.source.height) = (picture.width, picture.height);
            }
        }
        for (i, layer) in self.layers.iter_mut().enumerate() {
            if layer.unmuted != enabled || !layer.encoding.active || source.is_none() {
                layer.pacer = RtpPacer::default();
                layer.unmuted = enabled;
            }
            let kbps = layer.bitrate_kbps;
            let mut pacer = std::mem::take(&mut layer.pacer);
            layer.step(source, enabled, now_ms, &mut |timestamp, au, key| {
                mux.queue_video(mid, i, timestamp, au, key, kbps, &mut pacer);
            });
            mux.send_paced(mid, i, now_ms, kbps, &mut pacer, out);
            if pacer.needs_keyframe() { layer.request_keyframe(now_ms); }
            layer.pacer = pacer;
        }
    }
}

/// Bounded byte budget for queued video access units awaiting `jitterBufferTarget`.
const MAX_VIDEO_WAIT_BYTES: usize = 32 << 20;

struct VideoReceiverPipe {
    /// Pictures that wait, with when they came.
    waiting: VecDeque<(u64, VideoCodec, AccessUnit)>,
    waiting_bytes: usize,
    /// How long each waits at least.
    hold_ms: u64,
    source: Arc<LiveVideoTrackSource>,
    #[cfg(feature = "video-codec")]
    decoder: Option<(VideoCodec, VideoStreamDecoder)>,
    #[cfg(feature = "video-codec")]
    rate: FrameRate,
    stats: ReceiverStats,
}

impl VideoReceiverPipe {
    fn new(source: Arc<LiveVideoTrackSource>) -> Self {
        Self {
            waiting: VecDeque::new(),
            waiting_bytes: 0,
            hold_ms: 0,
            source,
            #[cfg(feature = "video-codec")]
            decoder: None,
            #[cfg(feature = "video-codec")]
            rate: FrameRate::default(),
            stats: ReceiverStats::default(),
        }
    }

    fn push_waiting(&mut self, now_ms: u64, codec: VideoCodec, au: AccessUnit) {
        let len = au.data.len();
        if len > MAX_VIDEO_WAIT_BYTES {
            self.stats.frames_dropped += 1;
            eprintln!("RTC oversized video access unit: {len} bytes");
            return;
        }
        // A single large keyframe must fit even at a short target.
        let window = (self.hold_ms + REORDER_MS).saturating_mul(u64::from(MAX_KBPS)) / 8;
        let budget = (window as usize).clamp(len, MAX_VIDEO_WAIT_BYTES);
        while self.waiting_bytes.saturating_add(len) > budget {
            if let Some((_, _, dropped)) = self.waiting.pop_front() {
                self.waiting_bytes = self.waiting_bytes.saturating_sub(dropped.data.len());
                self.stats.frames_dropped += 1;
                if self.stats.frames_dropped.is_power_of_two() {
                    eprintln!("RTC video jitter pressure: {} frames dropped", self.stats.frames_dropped);
                }
            }
        }
        self.waiting_bytes = self.waiting_bytes.saturating_add(len);
        self.waiting.push_back((now_ms, codec, au));
    }

    /// Shows what has waited long enough.
    fn play_due(&mut self, now_ms: u64) {
        while let Some(waited) = self.waiting.front().map(|(came, _, _)| now_ms.saturating_sub(*came)).filter(|w| *w >= self.hold_ms) {
            let Some((_, codec, au)) = self.waiting.pop_front() else { return };
            self.waiting_bytes = self.waiting_bytes.saturating_sub(au.data.len());
            self.stats.wait(waited, self.hold_ms, 1);
            self.decode_au(codec, &au, now_ms);
        }
        // Async decoders can return the last picture after the sender goes quiet.
        #[cfg(feature = "video-codec")]
        if self.decoder.is_some() { self.receive_frames(None, now_ms); }
    }

    fn decode_au(&mut self, codec: VideoCodec, au: &AccessUnit, now_ms: u64) {
        #[cfg(feature = "video-codec")]
        if self.decoder.as_ref().is_none_or(|(current, _)| *current != codec) {
            self.decoder = None;
            if !au.keyframe { self.stats.frames_dropped += 1; return; }
            let decoder = match codec {
                VideoCodec::H264 => VideoStreamDecoder::new_low_latency(StreamVideoCodec::H264),
                VideoCodec::Vp8 => VideoStreamDecoder::new_vp8(),
            };
            match decoder {
                Ok(decoder) => self.decoder = Some((codec, decoder)),
                Err(error) => {
                    self.stats.frames_dropped += 1;
                    eprintln!("RTC video decoder for {codec:?} unavailable: {error:?}");
                    return;
                }
            }
        }
        #[cfg(feature = "video-codec")]
        self.receive_frames(Some(au), now_ms);
        #[cfg(not(feature = "video-codec"))]
        let _ = (codec, au, now_ms);
    }

    #[cfg(feature = "video-codec")]
    fn receive_frames(&mut self, au: Option<&AccessUnit>, now_ms: u64) {
        if let Some((_, dec)) = self.decoder.as_mut() {
            let start = Instant::now();
            let mut frames: Vec<DecodedFrame> = Vec::new();
            if let Some(au) = au {
                if dec.push_packet_into(&au.data, picture_time(au.timestamp), &mut frames).is_err() {
                    self.stats.frames_dropped += 1;
                }
            } else if dec.ready_into(&mut frames).is_err() {
                self.decoder = None;
                return;
            }
            if au.is_some() || !frames.is_empty() { self.stats.total_decode_time += start.elapsed().as_secs_f64(); }
            self.stats.keyframes_decoded += u64::from(au.is_some_and(|au| au.keyframe) && !frames.is_empty());
            for frame in frames {
                self.stats.frames_decoded += 1;
                (self.stats.width, self.stats.height) = (frame.width, frame.height);
                self.rate.note(now_ms);
                let id = NEXT_DECODED_FRAME_ID.fetch_add(1, Ordering::Relaxed);
                let surface = if let Some(gpu) = frame.gpu {
                    let handle = gpu.handle;
                    let full_chroma = gpu.full_chroma;
                    VideoFrameSurface {
                        frame_id: id,
                        pts_ns: frame.pts_100ns.saturating_mul(100),
                        duration_ns: 33_333_333,
                        width: frame.width,
                        height: frame.height,
                        orientation: Default::default(),
                        layout: VideoPixelLayout::GpuBiplanarNv12,
                        color: VideoColorSpace::guess(frame.width, frame.height),
                        backing: VideoFrameBacking::GpuHandle {
                            handle,
                            full_chroma,
                            scanout_capable: false,
                        },
                        lease: Some(FrameLease::new(Arc::new(GpuPictureLease {
                            picture: gpu,
                            width: frame.width,
                            height: frame.height,
                        }))),
                    }
                } else {
                    make_cpu_nv12_surface(
                        id,
                        frame.pts_100ns.saturating_mul(100),
                        frame.width,
                        frame.height,
                        frame.nv12,
                        None,
                    )
                };
                let _ = self.source.push_frame(surface);
            }
        }
    }
}

struct AudioSenderPipe {
    track: Option<Arc<MediaStreamTrack>>,
    /// How far the track's chunks are read.
    heard: u64,
    chunks: Vec<CapturedAudioChunk>,
    encoder: AudioEncoder,
    pcm_ring: Vec<f32>,
    packet: Vec<u8>,
    /// Counts by the clock of the codec, on through a change of it.
    rtp_ts: u32,
    /// The next packet starts a talk spurt.
    first: bool,
    active: bool,
    tones: TonePlayer,
    /// The payload type of the tones.
    events: Option<u8>,
    source: SourceStats,
}

/// How loud a frame is: 1.0 is the loudest there can be.
fn loudness(pcm: &[f32]) -> f64 {
    let energy: f64 = pcm.iter().map(|s| f64::from(*s) * f64::from(*s)).sum();
    (energy / pcm.len().max(1) as f64).sqrt().min(1.0)
}

/// RFC 6464: -dBov, where 127 is silence.
fn dbov(level: f64) -> u8 { (-20.0 * level.log10()).clamp(0.0, 127.0) as u8 }

impl AudioSenderPipe {
    fn new() -> Self {
        Self {
            track: None,
            heard: 0,
            chunks: Vec::new(),
            encoder: AudioEncoder::new(AudioCodec::Opus, OPUS_BPS),
            pcm_ring: Vec::with_capacity(FRAME * 4),
            packet: vec![0u8; MAX_AUDIO_BYTES],
            rtp_ts: 48_000,
            first: true,
            active: true,
            tones: TonePlayer::default(),
            events: None,
            source: SourceStats::default(),
        }
    }

    /// A partial frame of the old track is dropped with it.
    fn set_track(&mut self, track: Option<Arc<MediaStreamTrack>>) {
        if same_track(&self.track, &track) { return; }
        self.track = track;
        self.heard = 0;
        self.pcm_ring.clear();
        self.source = SourceStats::default();
    }

    fn set_encoding(&mut self, encoding: &RtpEncoding) {
        self.active = encoding.active;
        self.encoder.set_bitrate(encoding.max_bitrate.unwrap_or(OPUS_BPS).max(1));
    }

    /// What is sent from now on: the audio, and the payload type of tones.
    fn set_format(&mut self, (codec, events): (AudioCodec, Option<u8>)) {
        self.events = events;
        if self.encoder.codec() != codec { self.encoder = AudioEncoder::new(codec, OPUS_BPS); }
    }

    /// Reads what the track has to say into the ring. Returns whether it may be heard.
    fn read_track(&mut self) -> bool {
        let Some(track) = live(&self.track) else { return false };
        let TrackSource::Audio(source) = track.source() else { return false };
        source.read_chunks(&mut self.heard, &mut self.chunks);
        for chunk in self.chunks.drain(..) {
            if chunk.channels <= 1 {
                self.pcm_ring.extend_from_slice(&chunk.samples);
            } else {
                let ch = usize::from(chunk.channels);
                for frame in chunk.samples.chunks_exact(ch) {
                    let sum: f32 = frame.iter().copied().sum();
                    self.pcm_ring.push(sum / ch as f32);
                }
            }
            if self.pcm_ring.len() > FRAME * 16 {
                let excess = self.pcm_ring.len() - FRAME * 4;
                self.pcm_ring.drain(..excess);
            }
        }
        track.enabled() && !track.muted()
    }

    fn step(&mut self, mid: &str, now_ms: u64, mux: &mut RtpMux, out: &mut Vec<Vec<u8>>) {
        let enabled = self.read_track();
        let clock_rate = self.encoder.codec().clock_rate();
        if self.track.is_none() || !self.active || self.events.is_none() { self.tones.stop(); }
        let events = self.events.unwrap_or_default();
        let replaced = self.tones.step(now_ms, &mut self.rtp_ts, clock_rate, |timestamp, marker, payload| {
            out.extend(mux.send_event(mid, events, timestamp, marker, &payload));
        });
        let silence = [0.0f32; FRAME];
        let complete = self.pcm_ring.len() / FRAME * FRAME;
        for frame in self.pcm_ring[..complete].chunks_exact(FRAME) {
            let input = if enabled { frame } else { &silence };
            let level = loudness(input);
            self.source.hear(level, FRAME);
            let timestamp = self.rtp_ts;
            self.rtp_ts = self.rtp_ts.wrapping_add(clock_rate / 50);
            if !self.active || replaced {
                self.first = true;
                continue;
            }
            let n = self.encoder.encode(input, &mut self.packet);
            if n > 0 {
                let marker = std::mem::take(&mut self.first);
                out.extend(mux.send_audio(mid, timestamp, marker, dbov(level), &self.packet[..n], now_ms as f64 / 1000.0));
            }
        }
        // Keep only the next partial frame, moving it once for the whole batch.
        self.pcm_ring.drain(..complete);
    }
}

struct WaitingPacket {
    payload_type: u8,
    payload: Vec<u8>,
    came_ms: u64,
}

struct AudioReceiverPipe {
    source: Arc<LiveAudioTrackSource>,
    /// What its payload types mean. Others, like those of events, have no sound.
    codecs: Vec<(u8, AudioCodec)>,
    decoder: AudioDecoder,
    jitter: BTreeMap<u64, WaitingPacket>,
    /// How long each packet waits at least.
    hold_ms: u64,
    highest_seq: Option<u64>,
    next_seq: Option<u64>,
    timestamp_us: u64,
    stats: ReceiverStats,
}

impl AudioReceiverPipe {
    fn new(source: Arc<LiveAudioTrackSource>) -> Self {
        Self {
            source,
            codecs: Vec::new(),
            decoder: AudioDecoder::new(AudioCodec::Opus),
            jitter: BTreeMap::new(),
            hold_ms: 0,
            highest_seq: None,
            next_seq: None,
            timestamp_us: 0,
            stats: ReceiverStats::default(),
        }
    }

    fn extend_seq(&self, seq: u16) -> u64 {
        let Some(high) = self.highest_seq else {
            return (1u64 << 16) | u64::from(seq);
        };
        let base = high & !0xffff;
        [base.wrapping_sub(1 << 16), base, base + (1 << 16)]
            .into_iter()
            .map(|b| b | u64::from(seq))
            .min_by_key(|c| c.abs_diff(high))
            .unwrap_or(base | u64::from(seq))
    }

    fn push(&mut self, seq: u16, payload_type: u8, payload: Vec<u8>, now_ms: u64) {
        let ext = self.extend_seq(seq);
        if self.next_seq.is_some_and(|n| ext < n) || self.jitter.contains_key(&ext) {
            self.stats.packets_discarded += 1;
            return;
        }
        if self.highest_seq.is_none_or(|h| ext > h) {
            self.highest_seq = Some(ext);
        }
        if self.next_seq.is_none() {
            self.next_seq = Some(ext);
        }
        self.jitter.insert(ext, WaitingPacket { payload_type, payload, came_ms: now_ms });
        // Opus can send 2.5 ms frames. Charge even tiny packets for a full slot.
        let slots = ((self.hold_ms + REORDER_MS) * 2 / 5) as usize;
        while self.jitter.len() > slots {
            let Some((oldest, _)) = self.jitter.pop_first() else { break };
            self.next_seq = Some(oldest + 1);
            self.stats.packets_discarded += 1;
            if self.stats.packets_discarded.is_power_of_two() {
                eprintln!("RTC audio jitter pressure: {} packets discarded", self.stats.packets_discarded);
            }
        }
        self.play_due(now_ms);
    }

    /// Plays what has waited long enough.
    fn play_due(&mut self, now_ms: u64) {
        while let (Some(next), Some(first)) = (self.next_seq, self.jitter.first_entry()) {
            let waited = now_ms.saturating_sub(first.get().came_ms);
            if waited < self.hold_ms { break; }
            if *first.key() == next {
                let packet = first.remove();
                self.next_seq = Some(next + 1);
                let Some((_, codec)) = self.codecs.iter().find(|(pt, _)| *pt == packet.payload_type) else { continue };
                if self.decoder.codec() != *codec { self.decoder = AudioDecoder::new(*codec); }
                let Some(samples) = self.decoder.decode(&packet.payload).map(<[f32]>::to_vec) else { continue };
                self.stats.wait(waited, self.hold_ms, samples.len() as u64 / u64::from(self.decoder.channels()));
                self.emit_pcm(samples);
            } else if first.key().saturating_sub(next) * FRAME as u64 > REORDER_MS * u64::from(OPUS_RATE) / 1000 {
                // A discontinuity must not synthesize thousands of concealed frames.
                let skipped = *first.key() - next;
                self.next_seq = Some(*first.key());
                self.stats.packets_discarded += skipped;
                eprintln!("RTC audio discontinuity: skipped {skipped} packets");
            } else if self.jitter.len() >= JITTER_TARGET_DEPTH {
                // Conceal missing packet to avoid stalling playout.
                self.next_seq = Some(next + 1);
                let samples = self.decoder.conceal().to_vec();
                self.stats.concealed_samples += FRAME as u64;
                self.stats.concealment_events += 1;
                self.emit_pcm(samples);
            } else {
                break;
            }
        }
    }

    fn emit_pcm(&mut self, samples: Vec<f32>) {
        let channels = self.decoder.channels();
        let frames = samples.len() / usize::from(channels);
        self.stats.audio.hear(loudness(&samples), frames);
        self.timestamp_us = self.timestamp_us.saturating_add(frames as u64 * 1_000_000 / u64::from(OPUS_RATE));
        self.source.push_chunk(CapturedAudioChunk {
            samples,
            sample_rate: OPUS_RATE,
            channels,
            timestamp_us: self.timestamp_us,
        });
    }
}

/// Manages all local encode and remote decode pipes bound to one `RtcPeerConnection`.
#[derive(Default)]
pub struct MediaPipeline {
    video_senders: HashMap<String, VideoSenderPipe>,
    video_receivers: HashMap<String, VideoReceiverPipe>,
    audio_senders: HashMap<String, AudioSenderPipe>,
    audio_receivers: HashMap<String, AudioReceiverPipe>,
    /// Sections whose media came while their track was muted.
    arrived: Vec<String>,
}

impl MediaPipeline {
    /// What the sender of section `mid` sends from now on, and how.
    pub(crate) fn set_sender(
        &mut self, mid: String, kind: TrackKind, track: Option<Arc<MediaStreamTrack>>, encodings: Vec<(RtpEncoding, VideoLimits)>,
        audio: Option<(AudioCodec, Option<u8>)>,
    ) {
        match kind {
            TrackKind::Video => {
                let pipe = self.video_senders.entry(mid).or_default();
                pipe.set_track(track);
                pipe.set_encodings(encodings);
            }
            TrackKind::Audio => {
                let pipe = self.audio_senders.entry(mid).or_insert_with(AudioSenderPipe::new);
                pipe.set_track(track);
                if let Some(format) = audio { pipe.set_format(format); }
                if let Some((encoding, _)) = encodings.first() { pipe.set_encoding(encoding); }
            }
        }
    }

    pub(crate) fn play_tone(&mut self, mid: &str, tone: Tone) {
        if let Some(pipe) = self.audio_senders.get_mut(mid) { pipe.tones.play(tone); }
    }

    /// The section is over.
    pub fn remove(&mut self, mid: &str) {
        self.video_senders.remove(mid);
        self.video_receivers.remove(mid);
        self.audio_senders.remove(mid);
        self.audio_receivers.remove(mid);
    }

    /// Whether media came for tracks that are muted until it does.
    pub fn has_arrivals(&self) -> bool { !self.arrived.is_empty() }

    /// Unmutes the tracks whose media came.
    pub fn announce_arrivals(&mut self) {
        for mid in self.arrived.drain(..) {
            if let Some(rx) = self.video_receivers.get(&mid) { rx.source.media_arrived(); }
            if let Some(rx) = self.audio_receivers.get(&mid) { rx.source.media_arrived(); }
        }
    }

    /// Adds what the pipes count to `stats`, by section.
    pub(crate) fn publish(&self, now_ms: u64, stats: &mut TransportStats) {
        for (mid, pipe) in &self.video_senders {
            let source = SourceStats { frames_per_second: pipe.source_rate.at(now_ms), ..pipe.source };
            stats.sources.push((mid.clone(), source));
            stats.encoders.extend(pipe.layers.iter().map(|l| (mid.clone(), EncoderStats {
                rid: l.encoding.rid.clone(), active: l.encoding.active, width: l.width, height: l.height,
                frames_per_second: l.rate.at(now_ms), total_encode_time: l.encode_time.as_secs_f64(),
                target_bitrate: u64::from(l.bitrate_kbps) * 1000,
            })));
        }
        for (mid, pipe) in &self.audio_senders {
            stats.sources.push((mid.clone(), pipe.source));
            stats.encoders.push((mid.clone(), EncoderStats {
                active: pipe.active, target_bitrate: u64::from(pipe.encoder.bitrate()), ..EncoderStats::default()
            }));
        }
        #[cfg(feature = "video-codec")]
        for (mid, pipe) in &self.video_receivers {
            stats.receivers.push((mid.clone(), ReceiverStats { frames_per_second: pipe.rate.at(now_ms), ..pipe.stats }));
        }
        stats.receivers.extend(self.audio_receivers.iter().map(|(mid, pipe)| (mid.clone(), pipe.stats)));
    }

    /// Media of section `mid` goes to `track` after `hold_ms`. `audio` names the payload types
    /// sound may come as.
    pub(crate) fn ensure_receiver(&mut self, mid: String, track: &MediaStreamTrack, audio: Vec<(u8, AudioCodec)>, hold_ms: u64) {
        if let Some(source) = track.video_source() {
            self.video_receivers.entry(mid).or_insert_with(|| VideoReceiverPipe::new(source)).hold_ms = hold_ms;
        } else if let Some(source) = track.audio_source() {
            let pipe = self.audio_receivers.entry(mid).or_insert_with(|| AudioReceiverPipe::new(source));
            (pipe.codecs, pipe.hold_ms) = (audio, hold_ms);
        }
    }

    /// Plays the media that has waited long enough.
    pub fn step_receivers(&mut self, now_ms: u64) {
        self.video_receivers.values_mut().for_each(|rx| rx.play_due(now_ms));
        self.audio_receivers.values_mut().for_each(|rx| rx.play_due(now_ms));
    }

    /// Steps all outbound audio/video encoders and returns protected SRTP packets to transmit.
    pub fn step_senders(&mut self, now_ms: u64, mux: &mut RtpMux) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        for (mid, pipe) in &mut self.video_senders {
            pipe.step(mid, now_ms, mux, &mut out);
        }
        for (mid, pipe) in &mut self.audio_senders {
            pipe.step(mid, now_ms, mux, &mut out);
        }
        out
    }

    /// Feeds decoded `RtpMux` events into remote decoders or local encoder feedback.
    pub fn handle_mux_event(&mut self, event: MuxEvent, now_ms: u64) {
        match event {
            MuxEvent::VideoAccessUnit { mid, codec, au } => {
                if let Some(rx) = self.video_receivers.get_mut(&mid) {
                    if rx.source.awaits_media() { self.arrived.push(mid); }
                    rx.push_waiting(now_ms, codec, au);
                    rx.play_due(now_ms);
                }
            }
            MuxEvent::AudioPacket { mid, seq, payload_type, payload, .. } => {
                if let Some(rx) = self.audio_receivers.get_mut(&mid) {
                    if rx.source.awaits_media() { self.arrived.push(mid); }
                    rx.push(seq, payload_type, payload, now_ms);
                }
            }
            MuxEvent::KeyframeRequested { mid, layer } => {
                if let Some(layer) = self.video_senders.get_mut(&mid).and_then(|tx| tx.layers.get_mut(layer)) {
                    layer.request_keyframe(now_ms);
                }
            }
            MuxEvent::Goodbye { mid } => {
                if let Some(rx) = self.video_receivers.get(&mid) { rx.source.media_ended(); }
                if let Some(rx) = self.audio_receivers.get(&mid) { rx.source.media_ended(); }
            }
            MuxEvent::Remb { bitrate_bps, mids } | MuxEvent::TransportRate { bitrate_bps, mids } => {
                // The estimate is for all of them together.
                let share = bitrate_bps / mids.len().max(1) as u64;
                for mid in mids {
                    if let Some(tx) = self.video_senders.get_mut(&mid) {
                        tx.set_path_bps(share);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "video-codec")]
    #[test]
    fn browser_vp8_negotiates_only_a_working_pair() {
        use crate::{RtcEngine, TransceiverDirection};
        use makepad_web_types::rtc::{MediaDevicePolicy, RtcPolicyConfig};

        let mut engine = RtcEngine::new("https://call.test".into(), RtcPolicyConfig::for_loopback_tests(), MediaDevicePolicy::DenyByDefault, None);
        let id = engine.create_peer_connection(Default::default()).unwrap();
        let other = engine.create_peer_connection(Default::default()).unwrap();
        let local = engine.peer_mut(id).unwrap();
        let tr = local.add_transceiver(TrackKind::Video, TransceiverDirection::SendRecv).unwrap();
        let default_offer = local.create_offer().unwrap().sdp;
        let vp8 = crate::browser_rtp_capabilities(TrackKind::Video).codecs.into_iter().find(|c| c.mime_type == "video/VP8");
        let available = makepad_video::vp8_available();
        assert_eq!(vp8.is_some(), available);
        assert_eq!(crate::supports_rtp_type(TrackKind::Video, "video/VP8"), available);
        assert_eq!(default_offer.contains("VP8/90000"), available);
        assert!(default_offer.contains("H264/90000"));
        let Some(vp8) = vp8 else {
            let unavailable = crate::RtpCodecCapability { mime_type: "video/VP8".into(), clock_rate: 90_000, channels: None, sdp_fmtp_line: None };
            assert!(local.set_codec_preferences(tr, vec![unavailable]).is_err());
            return;
        };
        assert!(default_offer.find("H264/90000").unwrap() < default_offer.find("VP8/90000").unwrap());
        local.set_codec_preferences(tr, vec![vp8]).unwrap();
        let offer = local.create_offer().unwrap();
        assert!(offer.sdp.contains("VP8/90000") && !offer.sdp.contains("H264/90000"));
        local.set_local_description(offer.clone()).unwrap();
        let remote = engine.peer_mut(other).unwrap();
        remote.set_remote_description(offer).unwrap();
        let answer = remote.create_answer().unwrap();
        assert!(answer.sdp.contains("VP8/90000") && !answer.sdp.contains("H264/90000"));
        remote.set_local_description(answer.clone()).unwrap();
        let local = engine.peer_mut(id).unwrap();
        local.set_remote_description(answer).unwrap();
        let sender = local.transceivers()[0].sender.id;
        let parameters = local.sender_parameters(sender).unwrap();
        assert_eq!(parameters.codecs[0].codec.mime_type, "video/VP8");
        let limits = VideoLimits::of(&makepad_webrtc::sdp_jsep::CodecInfo {
            pt: parameters.codecs[0].payload_type, name: "VP8".into(), clock_rate: 90_000, channels: None, fmtp: None, rtx_pt: None,
        });
        let source = LiveVideoTrackSource::new_remote(160, 128, 30);
        let target = LiveVideoTrackSource::new_remote(160, 128, 30);
        let mut tx = VideoLayer::new(RtpEncoding::default(), limits);
        let mut rx = VideoReceiverPipe::new(target.clone());
        for i in 1..=3 {
            let pic = crate::yuv::synthetic_nv12(160, 128, 0).unwrap();
            source.push_frame(make_cpu_nv12_surface(i, 0, 160, 128, pic, None)).unwrap();
            tx.step(Some(&source), true, i * 40, &mut |timestamp, data, keyframe| {
                assert_eq!(timestamp as u64, i * 3600);
                if i == 1 { assert!(keyframe && data[3..6] == [0x9d, 1, 0x2a]); }
                rx.push_waiting(i * 40, limits.codec, AccessUnit { timestamp, data: data.to_vec(), keyframe });
            });
            rx.play_due(i * 40);
        }
        let (_, frame) = target.latest_frame().expect("VP8 produced a decoded frame");
        assert_eq!((frame.width, frame.height), (160, 128));
        let VideoFrameBacking::CpuBytes(bytes) = frame.backing else { panic!("expected NV12") };
        assert!(bytes[20].abs_diff(210) < 10 && bytes[130].abs_diff(64) < 10);
        assert!(rx.stats.frames_decoded > 0 && rx.stats.frames_dropped == 0);
        eprintln!("RTC VP8: {} decoded, zero drops", rx.stats.frames_decoded);
    }

    #[test]
    fn a_replaced_video_track_never_sends_the_old_picture() {
        let camera = || {
            let source = LiveVideoTrackSource::new_remote(16, 16, 30);
            (Some(Arc::new(MediaStreamTrack::new_video(String::new(), source.clone()))), source)
        };
        let next = |pipe: &mut VideoSenderPipe| {
            let source = live(&pipe.track)?.video_source()?;
            pipe.layers[0].next_picture(&source, 0).map(|(picture, _)| picture)
        };
        let picture = |id| crate::yuv::make_cpu_nv12_surface(id, 0, 16, 16, black_nv12(16, 16).unwrap(), None);
        let ((first, first_source), (second, second_source)) = (camera(), camera());
        let mut pipe = VideoSenderPipe::default();
        pipe.set_encodings(vec![Default::default()]);
        first_source.push_frame(picture(1)).unwrap();
        pipe.set_track(first.clone());
        assert_eq!(next(&mut pipe).unwrap().frame_id, 1);
        assert!(next(&mut pipe).is_none(), "each picture goes out once");
        first_source.push_frame(picture(2)).unwrap();
        pipe.set_track(second);
        assert!(next(&mut pipe).is_none());
        second_source.push_frame(picture(3)).unwrap();
        assert_eq!(next(&mut pipe).unwrap().frame_id, 3);
        pipe.set_track(first.clone());
        assert_eq!(next(&mut pipe).unwrap().frame_id, 2, "the newest one of a track that returns");
        first.unwrap().stop();
        first_source.push_frame(picture(4));
        assert!(next(&mut pipe).is_none());
    }

    #[cfg(feature = "video-codec")]
    #[test]
    fn a_picture_keeps_its_rtp_timestamp() {
        for timestamp in [0, 1, 7, 3_000, 90_001, u32::MAX] {
            let pts_100ns = picture_time(timestamp);
            assert_eq!(rtp_timestamp(&crate::yuv::make_cpu_nv12_surface(1, pts_100ns * 100, 16, 16, Vec::new(), None)), timestamp);
        }
    }

    #[test]
    fn a_camera_that_is_a_little_early_loses_no_pictures() {
        let sent = |per_second: f64, camera: u32| {
            let mut pace = FramePace::default();
            (0..camera * 2).map(|i| f64::from(i * 1000 / camera) + f64::from(i * 7 % 11)).filter(|now| {
                let due = pace.is_due(*now);
                if due { pace.note(*now, per_second); }
                due
            }).count()
        };
        assert_eq!([(30.0, 30), (f64::INFINITY, 60), (30.0, 60), (20.0, 30), (0.0, 30)].map(|(rate, camera)| sent(rate, camera)), [60, 120, 60, 40, 1]);
    }

    #[test]
    fn the_smallest_layer_gets_its_bitrate_first() {
        let layer = |scale, max_bitrate, active| {
            (RtpEncoding { active, max_bitrate, scale_resolution_down_by: Some(scale), ..RtpEncoding::default() }, VideoLimits::default())
        };
        let mut pipe = VideoSenderPipe::default();
        pipe.set_encodings(vec![layer(4.0, None, true), layer(2.0, Some(500_000), true), layer(1.0, None, true)]);
        let rates = |pipe: &VideoSenderPipe| pipe.layers.iter().map(|l| l.bitrate_kbps).collect::<Vec<_>>();
        pipe.set_path_bps(2_000_000);
        assert_eq!(rates(&pipe), [250, 500, 1250]);
        pipe.set_path_bps(600_000);
        assert_eq!(rates(&pipe), [250, 350, 150], "every layer keeps the least it can do with");
        pipe.set_encodings(vec![layer(4.0, None, false), layer(1.0, Some(80_000), true)]);
        pipe.set_path_bps(9_000_000);
        assert_eq!(rates(&pipe)[1], 80, "the limit of the app holds even below that");
    }

    #[test]
    fn a_replaced_microphone_leaves_no_partial_frame_behind() {
        let mic = || Some(Arc::new(MediaStreamTrack::new_audio(String::new(), LiveAudioTrackSource::new_remote(48_000, 1))));
        let push = |track: &Option<Arc<MediaStreamTrack>>, value| track.as_ref().unwrap().audio_source().unwrap().push_chunk(CapturedAudioChunk {
            samples: vec![value; 480], channels: 1, sample_rate: 48_000, timestamp_us: 0,
        });
        let (old, new) = (mic(), mic());
        let mut pipe = AudioSenderPipe::new();
        pipe.set_track(old.clone());
        push(&old, -1.0);
        assert!(pipe.read_track());
        assert_eq!(pipe.pcm_ring, vec![-1.0; 480]);
        pipe.set_track(None);
        assert!(!pipe.read_track());
        pipe.set_track(new.clone());
        push(&new, 1.0);
        push(&new, 1.0);
        assert!(pipe.read_track());
        assert_eq!(pipe.pcm_ring, vec![1.0; 960]);
        new.unwrap().set_enabled(false);
        assert!(!pipe.read_track());
    }

    #[test]
    fn a_discontinuity_resets_without_unbounded_concealment() {
        let mut pipe = AudioReceiverPipe::new(LiveAudioTrackSource::new_remote(48_000, 1));
        pipe.codecs = vec![(0, AudioCodec::Pcmu)];
        for seq in [1, 2, 30_000, 30_001] { pipe.push(seq, 0, vec![0xff; 160], 0); }
        assert_eq!(pipe.stats.concealment_events, 0);
        assert_eq!(pipe.stats.packets_discarded, 29_997);
        assert_eq!(pipe.stats.jitter_buffer_emitted, 4 * 960);
    }

    #[test]
    fn sound_waits_for_as_long_as_the_app_wants() {
        let source = LiveAudioTrackSource::new_remote(48_000, 2);
        let mut pipe = AudioReceiverPipe::new(source.clone());
        pipe.codecs = vec![(0, AudioCodec::Pcmu)];
        let heard = || { let mut chunks = Vec::new(); source.drain_chunks(&mut chunks); chunks.len() };
        pipe.push(1, 0, vec![0xff; 160], 0);
        pipe.push(3, 110, vec![5, 10, 0, 1], 20);
        assert_eq!(heard(), 1, "one that may still come is waited for");
        pipe.push(2, 0, vec![0xff; 160], 25);
        assert_eq!(heard(), 1);
        pipe.hold_ms = 1_000;
        for i in 0..50 { pipe.push(4 + i, 0, vec![0xff; 160], 40 + 20 * u64::from(i)); }
        assert_eq!(heard(), 0);
        pipe.play_due(1_060);
        assert_eq!(heard(), 2);
        assert_eq!((pipe.stats.jitter_buffer_emitted, pipe.stats.concealment_events), (4 * 960, 0));
        assert!((pipe.stats.jitter_buffer_delay / (2.0 * 960.0) - 1.01).abs() < 1e-9, "1020 and 1000 ms");
        pipe.hold_ms = 0;
        pipe.play_due(1_060);
        assert_eq!(pipe.stats.jitter_buffer_emitted, 52 * 960, "nothing waits any more");
    }
}
