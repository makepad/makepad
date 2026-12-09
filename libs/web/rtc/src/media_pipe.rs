//! Safe WebRTC media encode/decode pipelines bridging `MediaStreamTrack` <-> `RtpMux`:
//! - Outbound & inbound H.264 video (`makepad-platform-video`, feature-gated `video-codec`)
//! - Outbound & inbound Opus 48 kHz 20 ms audio (`makepad-opus`) with bounded 16-slot jitter buffer + PLC.

use crate::{
    stream::{LiveAudioTrackSource, LiveVideoTrackSource, MediaStreamTrack},
    yuv::black_nv12,
};
#[cfg(feature = "video-codec")]
use crate::yuv::{make_cpu_nv12_surface, FramePool};
use makepad_opus::{
    Bandwidth, Channels, Decoder as OpusDecoder, Encoder as OpusEncoder, EncoderConfig, FrameSize,
    RATE as OPUS_RATE,
};
#[cfg(feature = "video-codec")]
use makepad_web_types::media::{
    FrameLease, FrameRelease, VideoColorSpace, VideoFrameSurface,
};
use makepad_web_types::{
    media::{VideoFrameBacking, VideoPixelLayout},
    rtc::CapturedAudioChunk,
};
use makepad_webrtc::{
    rtp::AccessUnit,
    rtp_mux::{MuxEvent, RtpMux},
};
use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};
#[cfg(feature = "video-codec")]
use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(feature = "video-codec")]
use makepad_video::{
    DecodedFrame, DecodedPicture, StreamVideoCodec, VideoStreamDecoder, VideoStreamEncoder,
    VideoStreamEncoderOptions,
};

const OPUS_FRAME_SAMPLES: usize = FrameSize::Ms20 as usize; // 960 samples @ 48 kHz
const MAX_JITTER_PACKETS: usize = 16;
const JITTER_TARGET_DEPTH: usize = 2;
const KEYFRAME_DEBOUNCE_MS: u64 = 250;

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

struct VideoSenderPipe {
    track: Arc<MediaStreamTrack>,
    source: Arc<LiveVideoTrackSource>,
    last_seq: u64,
    #[cfg(feature = "video-codec")]
    rtp_ts: u32,
    width: u32,
    height: u32,
    bitrate_kbps: u32,
    last_keyframe_req_ms: u64,
    last_muted_frame_ms: u64,
    #[cfg(feature = "video-codec")]
    encoder: Option<VideoStreamEncoder>,
}

impl VideoSenderPipe {
    fn new(track: Arc<MediaStreamTrack>, source: Arc<LiveVideoTrackSource>) -> Self {
        Self {
            track,
            source,
            last_seq: 0,
            #[cfg(feature = "video-codec")]
            rtp_ts: 90_000,
            width: 0,
            height: 0,
            bitrate_kbps: 800,
            last_keyframe_req_ms: 0,
            last_muted_frame_ms: 0,
            #[cfg(feature = "video-codec")]
            encoder: None,
        }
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

    fn set_bitrate_bps(&mut self, bps: u64) {
        let kbps = (bps / 1000).clamp(150, 4000) as u32;
        self.bitrate_kbps = kbps;
        #[cfg(feature = "video-codec")]
        if let Some(enc) = self.encoder.as_mut() {
            enc.set_bitrate_kbps(kbps);
        }
    }

    #[cfg(feature = "video-codec")]
    fn ensure_encoder(&mut self, w: u32, h: u32) -> bool {
        if w == 0 || h == 0 || w % 2 != 0 || h % 2 != 0 {
            return false;
        }
        if self.encoder.is_some() && self.width == w && self.height == h {
            return true;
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
            constrained_baseline: true,
        };
        match VideoStreamEncoder::new(opts) {
            Ok(mut enc) => {
                enc.request_keyframe();
                self.encoder = Some(enc);
                self.width = w;
                self.height = h;
                true
            }
            Err(_) => {
                self.encoder = None;
                false
            }
        }
    }

    fn step(&mut self, mid: &str, now_ms: u64, mux: &mut RtpMux, out: &mut Vec<Vec<u8>>) {
        let _ = self.source.poll_capture();
        let enabled = self.track.enabled() && !self.track.muted();
        let mut nv12_owned: Option<(u32, u32, Vec<u8>)> = None;

        if !enabled {
            if now_ms.saturating_sub(self.last_muted_frame_ms) >= 1000 {
                self.last_muted_frame_ms = now_ms;
                let w = if self.width >= 16 { self.width } else { 64 };
                let h = if self.height >= 16 { self.height } else { 64 };
                if let Some(black) = black_nv12(w, h) {
                    nv12_owned = Some((w, h, black));
                }
            }
        } else {
            let seq = self.source.frame_seq();
            if seq > self.last_seq {
                if let Some((s, surf)) = self.source.latest_frame() {
                    self.last_seq = s;
                    if let VideoFrameBacking::CpuBytes(bytes) = surf.backing {
                        if surf.layout == VideoPixelLayout::CpuNv12 {
                            nv12_owned = Some((surf.width, surf.height, (*bytes).clone()));
                        }
                    }
                }
            }
        }

        #[cfg(feature = "video-codec")]
        if let Some((w, h, nv12)) = nv12_owned {
            if self.ensure_encoder(w, h) {
                let pts_100ns = (now_ms as i64).saturating_mul(10_000);
                let packets = if let Some(enc) = self.encoder.as_mut() {
                    let mut pkts = enc.push_frame_nv12(&nv12, pts_100ns).unwrap_or_default();
                    if pkts.is_empty() && enc.in_flight() > 0 {
                        if let Ok(flushed) = enc.flush() {
                            pkts.extend(flushed);
                        }
                    }
                    pkts
                } else {
                    Vec::new()
                };
                for pkt in packets {
                    let ts = self.rtp_ts;
                    self.rtp_ts = self.rtp_ts.wrapping_add(3000); // 90 kHz / 30 fps
                    out.extend(mux.send_video(mid, ts, &pkt.data, pkt.is_key));
                }
            }
        }
        #[cfg(not(feature = "video-codec"))]
        {
            let _ = (mid, mux, out, nv12_owned);
        }
    }
}

struct VideoReceiverPipe {
    #[cfg(feature = "video-codec")]
    source: Arc<LiveVideoTrackSource>,
    #[cfg(feature = "video-codec")]
    pool: Arc<FramePool>,
    #[cfg(feature = "video-codec")]
    decoder: Option<VideoStreamDecoder>,
}

impl VideoReceiverPipe {
    fn new(source: Arc<LiveVideoTrackSource>) -> Self {
        #[cfg(not(feature = "video-codec"))]
        let _ = source;
        #[cfg(feature = "video-codec")]
        let decoder = VideoStreamDecoder::new_low_latency(StreamVideoCodec::H264).ok();
        Self {
            #[cfg(feature = "video-codec")]
            source,
            #[cfg(feature = "video-codec")]
            pool: FramePool::new(),
            #[cfg(feature = "video-codec")]
            decoder,
        }
    }

    fn decode_au(&mut self, au: &AccessUnit) {
        #[cfg(feature = "video-codec")]
        if let Some(dec) = self.decoder.as_mut() {
            let pts_100ns = i64::from(au.timestamp).saturating_mul(1000) / 9;
            let mut frames: Vec<DecodedFrame> = dec.push_packet(&au.data, pts_100ns).unwrap_or_default();
            let _ = dec.ready_into(&mut frames);
            for frame in frames {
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
                        Some(Arc::clone(&self.pool)),
                    )
                };
                let _ = self.source.push_frame(surface);
            }
        }
        #[cfg(not(feature = "video-codec"))]
        {
            let _ = au;
        }
    }
}

struct AudioSenderPipe {
    track: Arc<MediaStreamTrack>,
    source: Arc<LiveAudioTrackSource>,
    encoder: OpusEncoder,
    pcm_ring: Vec<f32>,
    opus_buf: Vec<u8>,
    rtp_ts: u32,
    first: bool,
}

impl AudioSenderPipe {
    fn new(track: Arc<MediaStreamTrack>, source: Arc<LiveAudioTrackSource>) -> Self {
        let encoder = OpusEncoder::new(EncoderConfig {
            channels: Channels::Mono,
            bandwidth: Bandwidth::Full,
            frame: FrameSize::Ms20,
            bitrate: 32_000,
        });
        Self {
            track,
            source,
            encoder,
            pcm_ring: Vec::with_capacity(OPUS_FRAME_SAMPLES * 4),
            opus_buf: vec![0u8; 512],
            rtp_ts: 48_000,
            first: true,
        }
    }

    fn step(&mut self, mid: &str, mux: &mut RtpMux, out: &mut Vec<Vec<u8>>) {
        let mut chunks = Vec::new();
        self.source.drain_chunks(&mut chunks);
        for chunk in chunks {
            if chunk.channels <= 1 {
                self.pcm_ring.extend_from_slice(&chunk.samples);
            } else {
                let ch = usize::from(chunk.channels);
                for frame in chunk.samples.chunks_exact(ch) {
                    let sum: f32 = frame.iter().copied().sum();
                    self.pcm_ring.push(sum / ch as f32);
                }
            }
            if self.pcm_ring.len() > OPUS_FRAME_SAMPLES * 16 {
                let excess = self.pcm_ring.len() - OPUS_FRAME_SAMPLES * 4;
                self.pcm_ring.drain(..excess);
            }
        }

        let enabled = self.track.enabled() && !self.track.muted();
        let silence = [0.0f32; OPUS_FRAME_SAMPLES];
        while self.pcm_ring.len() >= OPUS_FRAME_SAMPLES {
            let frame: Vec<f32> = self.pcm_ring.drain(..OPUS_FRAME_SAMPLES).collect();
            let input = if enabled { frame.as_slice() } else { &silence };
            let n = self.encoder.encode(input, &mut self.opus_buf);
            if n > 0 {
                let marker = self.first;
                self.first = false;
                if let Some(pkt) = mux.send_audio(mid, self.rtp_ts, marker, &self.opus_buf[..n]) {
                    out.push(pkt);
                }
                self.rtp_ts = self.rtp_ts.wrapping_add(OPUS_FRAME_SAMPLES as u32);
            }
        }
    }
}

struct AudioReceiverPipe {
    source: Arc<LiveAudioTrackSource>,
    decoder: OpusDecoder,
    jitter: BTreeMap<u64, Vec<u8>>,
    highest_seq: Option<u64>,
    next_seq: Option<u64>,
    pcm_scratch: Vec<f32>,
    timestamp_us: u64,
}

impl AudioReceiverPipe {
    fn new(source: Arc<LiveAudioTrackSource>) -> Self {
        Self {
            source,
            decoder: OpusDecoder::new(Channels::Mono),
            jitter: BTreeMap::new(),
            highest_seq: None,
            next_seq: None,
            pcm_scratch: vec![0.0f32; 5760],
            timestamp_us: 0,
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

    fn push_opus(&mut self, seq: u16, payload: Vec<u8>) {
        let ext = self.extend_seq(seq);
        if self.next_seq.is_some_and(|n| ext < n) {
            return;
        }
        if self.highest_seq.is_none_or(|h| ext > h) {
            self.highest_seq = Some(ext);
        }
        if self.next_seq.is_none() {
            self.next_seq = Some(ext);
        }
        while self.jitter.len() >= MAX_JITTER_PACKETS {
            if let Some((&oldest, _)) = self.jitter.first_key_value() {
                self.jitter.remove(&oldest);
                if self.next_seq.is_some_and(|n| n <= oldest) {
                    self.next_seq = Some(oldest + 1);
                }
            } else {
                break;
            }
        }
        self.jitter.insert(ext, payload);
        self.drain_ready();
    }

    fn drain_ready(&mut self) {
        while let Some(next) = self.next_seq {
            if let Some(pkt) = self.jitter.remove(&next) {
                self.next_seq = Some(next + 1);
                if let Ok(frames) = self.decoder.decode(&pkt, &mut self.pcm_scratch) {
                    self.emit_pcm(frames);
                }
            } else if self.jitter.len() >= JITTER_TARGET_DEPTH {
                // Conceal missing packet (Opus PLC) to avoid stalling playout.
                self.next_seq = Some(next + 1);
                self.decoder.conceal(OPUS_FRAME_SAMPLES, &mut self.pcm_scratch);
                self.emit_pcm(OPUS_FRAME_SAMPLES);
            } else {
                break;
            }
        }
    }

    fn emit_pcm(&mut self, frames: usize) {
        let samples = self.pcm_scratch[..frames].to_vec();
        self.timestamp_us = self.timestamp_us.saturating_add(20_000);
        self.source.push_chunk(CapturedAudioChunk {
            samples,
            sample_rate: OPUS_RATE,
            channels: 1,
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
}

impl MediaPipeline {
    pub fn set_video_sender(&mut self, mid: String, track: Option<Arc<MediaStreamTrack>>) {
        match track.and_then(|t| t.video_source().map(|s| (t, s))) {
            Some((t, s)) => {
                self.video_senders.insert(mid, VideoSenderPipe::new(t, s));
            }
            None => {
                self.video_senders.remove(&mid);
            }
        }
    }

    pub fn set_audio_sender(&mut self, mid: String, track: Option<Arc<MediaStreamTrack>>) {
        match track.and_then(|t| t.audio_source().map(|s| (t, s))) {
            Some((t, s)) => {
                self.audio_senders.insert(mid, AudioSenderPipe::new(t, s));
            }
            None => {
                self.audio_senders.remove(&mid);
            }
        }
    }

    pub fn ensure_video_receiver(&mut self, mid: String, source: Arc<LiveVideoTrackSource>) {
        self.video_receivers
            .entry(mid)
            .or_insert_with(|| VideoReceiverPipe::new(source));
    }

    pub fn ensure_audio_receiver(&mut self, mid: String, source: Arc<LiveAudioTrackSource>) {
        self.audio_receivers
            .entry(mid)
            .or_insert_with(|| AudioReceiverPipe::new(source));
    }

    /// Steps all outbound audio/video encoders and returns protected SRTP packets to transmit.
    pub fn step_senders(&mut self, now_ms: u64, mux: &mut RtpMux) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        for (mid, pipe) in &mut self.video_senders {
            pipe.step(mid, now_ms, mux, &mut out);
        }
        for (mid, pipe) in &mut self.audio_senders {
            pipe.step(mid, mux, &mut out);
        }
        out
    }

    /// Feeds decoded `RtpMux` events into remote decoders or local encoder feedback.
    pub fn handle_mux_event(&mut self, event: MuxEvent, now_ms: u64) {
        match event {
            MuxEvent::VideoAccessUnit { mid, au } => {
                if let Some(rx) = self.video_receivers.get_mut(&mid) {
                    rx.decode_au(&au);
                }
            }
            MuxEvent::AudioPacket { mid, seq, payload, .. } => {
                if let Some(rx) = self.audio_receivers.get_mut(&mid) {
                    rx.push_opus(seq, payload);
                }
            }
            MuxEvent::KeyframeRequested { mid } => {
                if let Some(tx) = self.video_senders.get_mut(&mid) {
                    tx.request_keyframe(now_ms);
                }
            }
            MuxEvent::Remb { bitrate_bps, mids } => {
                for mid in mids {
                    if let Some(tx) = self.video_senders.get_mut(&mid) {
                        tx.set_bitrate_bps(bitrate_bps);
                    }
                }
            }
        }
    }
}
