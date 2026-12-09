#![forbid(unsafe_code)]

//! Per-element streaming decode session (`HostDecoderSession`) implementing
//! [`makepad_web_types::media::MediaDecoderSession`].
//!
//! Owns a single background worker thread per media element so `PageSession::tick` never blocks.
//! Supports:
//! - Zero-copy GPU frames (`DecodedPicture` on macOS/Android) wrapped in [`GpuPictureLease`];
//! - CPU NV12 frames wrapped in [`CpuNv12Lease`] that returns the underlying `Vec<u8>` to
//!   `VideoStreamDecoder::recycle` when the last frame reference drops (zero steady-state allocs);
//! - Audio decoding into [`BrowserAudioMixer`] with lock-free flush generations and backpressure.

use crate::audio_dec::HostAudioDecoder;
use crate::audio_mixer::{AudioVoice, BrowserAudioMixer, VoiceHandle, MIXER_SAMPLE_RATE};
use crate::HostMediaOptions;
use makepad_video::{
    CloseRequest, DecodedFrame, DecodedPicture, StreamVideoCodec, VideoColor, VideoMatrix,
    VideoPrimaries, VideoRange, VideoStreamDecoder, VideoTransfer,
};
use makepad_web_types::media::{
    AudioClockSnapshot, AudioCodecConfig, EncodedAudioPacket, EncodedVideoPacket, FrameLease,
    FrameRelease, MediaAudioTap, MediaDecodeError, MediaDecoderSession, VideoCodecConfig, VideoCodecKind,
    VideoColorMatrix, VideoColorPrimaries, VideoColorRange, VideoColorSpace, VideoColorTransfer,
    VideoFrameBacking, VideoFrameSurface, VideoHandle, VideoPixelLayout,
};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

const VIDEO_INPUT_BOUND: usize = 8;
const AUDIO_INPUT_BOUND: usize = 16;
const VIDEO_OUTPUT_CAP: usize = 16;
const RECYCLE_CHANNEL_CAP: usize = 16;

static NEXT_FRAME_ID: AtomicU64 = AtomicU64::new(1);

fn next_frame_id() -> u64 {
    NEXT_FRAME_ID.fetch_add(1, Ordering::Relaxed)
}

fn map_video_color(c: VideoColor) -> VideoColorSpace {
    VideoColorSpace {
        matrix: match c.matrix {
            VideoMatrix::Bt709 => VideoColorMatrix::Bt709,
            VideoMatrix::Bt601 => VideoColorMatrix::Bt601,
            VideoMatrix::Bt2020 => VideoColorMatrix::Bt2020,
        },
        range: match c.range {
            VideoRange::Limited => VideoColorRange::Limited,
            VideoRange::Full => VideoColorRange::Full,
        },
        primaries: match c.primaries {
            VideoPrimaries::Bt709 => VideoColorPrimaries::Bt709,
            VideoPrimaries::Smpte170m => VideoColorPrimaries::Smpte170m,
            VideoPrimaries::Bt470bg => VideoColorPrimaries::Bt470bg,
            VideoPrimaries::Bt2020 => VideoColorPrimaries::Bt2020,
        },
        transfer: match c.transfer {
            VideoTransfer::Sdr => VideoColorTransfer::Sdr,
            VideoTransfer::Pq => VideoColorTransfer::Pq,
            VideoTransfer::Hlg => VideoColorTransfer::Hlg,
        },
    }
}

fn unmap_video_color(c: VideoColorSpace) -> VideoColor {
    VideoColor {
        matrix: match c.matrix {
            VideoColorMatrix::Bt709 => VideoMatrix::Bt709,
            VideoColorMatrix::Bt601 => VideoMatrix::Bt601,
            VideoColorMatrix::Bt2020 => VideoMatrix::Bt2020,
        },
        range: match c.range {
            VideoColorRange::Limited => VideoRange::Limited,
            VideoColorRange::Full => VideoRange::Full,
        },
        primaries: match c.primaries {
            VideoColorPrimaries::Bt709 => VideoPrimaries::Bt709,
            VideoColorPrimaries::Smpte170m => VideoPrimaries::Smpte170m,
            VideoColorPrimaries::Bt470bg => VideoPrimaries::Bt470bg,
            VideoColorPrimaries::Bt2020 => VideoPrimaries::Bt2020,
        },
        transfer: match c.transfer {
            VideoColorTransfer::Sdr => VideoTransfer::Sdr,
            VideoColorTransfer::Pq => VideoTransfer::Pq,
            VideoColorTransfer::Hlg => VideoTransfer::Hlg,
        },
    }
}

fn rgb8_to_rgba8(rgb: &[u8]) -> Vec<u8> {
    let pixels = rgb.len() / 3;
    let mut rgba = Vec::with_capacity(pixels * 4);
    for px in rgb.chunks_exact(3) {
        rgba.extend_from_slice(&[px[0], px[1], px[2], 255]);
    }
    rgba
}

/// Zero-copy GPU picture lease (keeps macOS `CVPixelBuffer` / Android HAL ticket alive until drop).
struct GpuPictureLease {
    picture: DecodedPicture,
    width: u32,
    height: u32,
    last_gpu_read_fence: AtomicU64,
}

impl FrameRelease for GpuPictureLease {
    fn record_gpu_read_fence(&self, fence: u64) {
        self.last_gpu_read_fence.fetch_max(fence, Ordering::AcqRel);
    }

    fn read_rgba8(&self) -> Option<(u32, u32, Vec<u8>)> {
        let rgb = self.picture.read_rgb8().ok()?;
        Some((self.width, self.height, rgb8_to_rgba8(&rgb)))
    }
}

/// CPU NV12 buffer lease: reclaims `Arc<Vec<u8>>` on drop and returns it to `VideoStreamDecoder`.
struct CpuNv12Lease {
    buf: Mutex<Option<Arc<Vec<u8>>>>,
    width: u32,
    height: u32,
    color: VideoColor,
    recycler: SyncSender<Vec<u8>>,
    last_gpu_read_fence: AtomicU64,
}

impl FrameRelease for CpuNv12Lease {
    fn record_gpu_read_fence(&self, fence: u64) {
        self.last_gpu_read_fence.fetch_max(fence, Ordering::AcqRel);
    }

    fn read_rgba8(&self) -> Option<(u32, u32, Vec<u8>)> {
        let guard = self.buf.lock().ok()?;
        let nv12 = guard.as_ref()?;
        let mut rgb = Vec::new();
        makepad_video::nv12::nv12_to_rgb8(nv12, self.width, self.height, self.color, &mut rgb);
        Some((self.width, self.height, rgb8_to_rgba8(&rgb)))
    }
}

impl Drop for CpuNv12Lease {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.buf.lock() {
            if let Some(arc) = guard.take() {
                // `VideoFrameSurface::backing` drops before `VideoFrameSurface::lease`, so when
                // the last surface drops this unwrap succeeds and returns the exact buffer!
                if let Ok(vec) = Arc::try_unwrap(arc) {
                    let _ = self.recycler.try_send(vec);
                }
            }
        }
    }
}

enum WorkerCmd {
    ConfigureVideo {
        config: VideoCodecConfig,
        config_gen: u32,
    },
    ConfigureAudio {
        config: AudioCodecConfig,
        config_gen: u32,
    },
    PushVideo {
        pkt: EncodedVideoPacket,
        generation: u64,
    },
    PushAudio {
        pkt: EncodedAudioPacket,
        generation: u64,
    },
    EndVideo {
        generation: u64,
    },
    EndAudio {
        generation: u64,
    },
    Flush,
    Close,
}

struct SharedSessionState {
    video_queued: AtomicUsize,
    audio_queued: AtomicUsize,
    current_generation: AtomicU64,
    seek_target_pts_ns: AtomicI64,
    video_eos_reached: AtomicBool,
    allocated_cpu_buffers: AtomicU64,
    closed: AtomicBool,
    output_frames: Mutex<VecDeque<VideoFrameSurface>>,
    last_error: Mutex<Option<MediaDecodeError>>,
    wake: Arc<dyn Fn() + Send + Sync>,
}

impl SharedSessionState {
    fn push_frame_sorted(&self, frame: VideoFrameSurface) {
        if let Ok(mut q) = self.output_frames.lock() {
            // Keep decoded queue in presentation order (PTS ascending).
            let pos = q
                .iter()
                .rposition(|f| f.pts_ns <= frame.pts_ns)
                .map_or(0, |i| i + 1);
            q.insert(pos, frame);
            while q.len() > VIDEO_OUTPUT_CAP {
                q.pop_front();
            }
        }
        (self.wake)();
    }

    fn set_error(&self, err: MediaDecodeError) {
        if let Ok(mut slot) = self.last_error.lock() {
            if slot.is_none() {
                *slot = Some(err);
            }
        }
        (self.wake)();
    }
}

/// Host streaming decoder session owning one worker thread and one mixer voice.
pub struct HostDecoderSession {
    tx: Option<Sender<WorkerCmd>>,
    shared: Arc<SharedSessionState>,
    voice_handle: Option<VoiceHandle>,
    close_req: CloseRequest,
    worker: Option<JoinHandle<()>>,
}

impl HostDecoderSession {
    pub(crate) fn new(
        video_handle: VideoHandle,
        mixer: Arc<BrowserAudioMixer>,
        wake: Arc<dyn Fn() + Send + Sync>,
        options: HostMediaOptions,
    ) -> Result<Self, MediaDecodeError> {
        let voice_handle = mixer.allocate_voice();
        let initial_gen = voice_handle
            .as_ref()
            .map_or(0, |vh| vh.voice().generation());
        let voice_arc = voice_handle.as_ref().map(|vh| Arc::clone(vh.voice()));
        let shared = Arc::new(SharedSessionState {
            video_queued: AtomicUsize::new(0),
            audio_queued: AtomicUsize::new(0),
            current_generation: AtomicU64::new(initial_gen),
            seek_target_pts_ns: AtomicI64::new(i64::MIN),
            video_eos_reached: AtomicBool::new(false),
            allocated_cpu_buffers: AtomicU64::new(0),
            closed: AtomicBool::new(false),
            output_frames: Mutex::new(VecDeque::with_capacity(VIDEO_OUTPUT_CAP)),
            last_error: Mutex::new(None),
            wake,
        });
        let close_req = CloseRequest::default();
        let (tx, rx) = mpsc::channel();

        let worker_shared = Arc::clone(&shared);
        let worker_close = close_req.clone();
        let thread_name = format!("makepad-web-media-{}", video_handle.0);
        let worker = thread::Builder::new()
            .name(thread_name)
            .spawn(move || {
                run_worker(rx, worker_shared, voice_arc, worker_close, options);
            })
            .map_err(|e| MediaDecodeError::DecodeFailed(format!("spawn media worker: {e}")))?;

        Ok(Self {
            tx: Some(tx),
            shared,
            voice_handle,
            close_req,
            worker: Some(worker),
        })
    }

    /// Number of CPU NV12 picture buffers allocated by the underlying `VideoStreamDecoder`.
    pub fn allocated_cpu_buffers(&self) -> u64 {
        self.shared.allocated_cpu_buffers.load(Ordering::Acquire)
    }

    fn send(&self, cmd: WorkerCmd) -> Result<(), MediaDecodeError> {
        if self.shared.closed.load(Ordering::Acquire) {
            return Err(MediaDecodeError::Closed);
        }
        let Some(tx) = &self.tx else {
            return Err(MediaDecodeError::Closed);
        };
        tx.send(cmd).map_err(|_| MediaDecodeError::Closed)
    }
}

impl MediaDecoderSession for HostDecoderSession {
    fn configure_video(
        &mut self,
        config: VideoCodecConfig,
        config_gen: u32,
    ) -> Result<(), MediaDecodeError> {
        let stream_codec = map_video_codec(config.codec);
        if matches!(config.codec, VideoCodecKind::Vp9 | VideoCodecKind::Av1)
            && !VideoStreamDecoder::decodes(stream_codec)
        {
            return Err(MediaDecodeError::UnsupportedCodec(format!(
                "video codec {:?} not supported by current host VideoStreamDecoder",
                config.codec
            )));
        }
        self.send(WorkerCmd::ConfigureVideo { config, config_gen })
    }

    fn configure_audio(
        &mut self,
        config: AudioCodecConfig,
        config_gen: u32,
    ) -> Result<(), MediaDecodeError> {
        self.send(WorkerCmd::ConfigureAudio { config, config_gen })
    }

    fn wants_video_input(&self) -> bool {
        !self.shared.closed.load(Ordering::Acquire)
            && self.shared.video_queued.load(Ordering::Acquire) < VIDEO_INPUT_BOUND
    }

    fn wants_audio_input(&self) -> bool {
        !self.shared.closed.load(Ordering::Acquire)
            && self.shared.audio_queued.load(Ordering::Acquire) < AUDIO_INPUT_BOUND
    }

    fn push_video(&mut self, pkt: EncodedVideoPacket) -> Result<(), MediaDecodeError> {
        let generation = self.shared.current_generation.load(Ordering::Acquire);
        self.shared.video_queued.fetch_add(1, Ordering::AcqRel);
        if let Err(e) = self.send(WorkerCmd::PushVideo { pkt, generation }) {
            self.shared.video_queued.fetch_sub(1, Ordering::AcqRel);
            return Err(e);
        }
        Ok(())
    }

    fn push_audio(&mut self, pkt: EncodedAudioPacket) -> Result<(), MediaDecodeError> {
        let generation = self.shared.current_generation.load(Ordering::Acquire);
        self.shared.audio_queued.fetch_add(1, Ordering::AcqRel);
        if let Err(e) = self.send(WorkerCmd::PushAudio { pkt, generation }) {
            self.shared.audio_queued.fetch_sub(1, Ordering::AcqRel);
            return Err(e);
        }
        Ok(())
    }

    fn end_video_input(&mut self) {
        let generation = self.shared.current_generation.load(Ordering::Acquire);
        let _ = self.send(WorkerCmd::EndVideo { generation });
    }

    fn end_audio_input(&mut self) {
        let generation = self.shared.current_generation.load(Ordering::Acquire);
        let _ = self.send(WorkerCmd::EndAudio { generation });
    }

    fn flush(&mut self, generation: u64, target_pts_ns: i64) {
        self.shared
            .current_generation
            .store(generation, Ordering::Release);
        self.shared
            .seek_target_pts_ns
            .store(target_pts_ns, Ordering::Release);
        self.shared
            .video_eos_reached
            .store(false, Ordering::Release);
        if let Ok(mut q) = self.shared.output_frames.lock() {
            q.clear();
        }
        if let Some(vh) = &self.voice_handle {
            vh.voice().flush(generation, target_pts_ns);
        }
        let _ = self.send(WorkerCmd::Flush);
    }

    fn set_playback_state(&mut self, playing: bool, volume: f32, muted: bool, rate: f64) {
        if let Some(vh) = &self.voice_handle {
            vh.voice().set_playback_state(playing, volume, muted, rate);
        }
    }

    fn poll_video_frames(
        &mut self,
        out: &mut Vec<VideoFrameSurface>,
    ) -> Result<(), MediaDecodeError> {
        if let Ok(mut q) = self.shared.output_frames.lock() {
            out.extend(q.drain(..));
        }
        if let Ok(mut err) = self.shared.last_error.lock() {
            if let Some(e) = err.take() {
                return Err(e);
            }
        }
        Ok(())
    }

    fn set_audio_tap(&mut self, tap: Option<Arc<dyn MediaAudioTap>>) {
        if let Some(vh) = &self.voice_handle {
            vh.voice().set_tap(tap);
        }
    }

    fn audio_clock(&self) -> Option<AudioClockSnapshot> {
        self.voice_handle
            .as_ref()
            .map(|vh| vh.voice().clock_snapshot())
    }

    fn video_eos_reached(&self) -> bool {
        self.shared.video_eos_reached.load(Ordering::Acquire)
    }

    fn close(&mut self) {
        self.shared.closed.store(true, Ordering::Release);
        self.close_req.close();
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(WorkerCmd::Close);
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
        self.voice_handle = None;
        if let Ok(mut q) = self.shared.output_frames.lock() {
            q.clear();
        }
    }
}

impl Drop for HostDecoderSession {
    fn drop(&mut self) {
        self.close();
    }
}

fn map_video_codec(codec: VideoCodecKind) -> StreamVideoCodec {
    match codec {
        VideoCodecKind::H264 => StreamVideoCodec::H264,
        VideoCodecKind::Hevc => StreamVideoCodec::Hevc,
        VideoCodecKind::Vp9 => StreamVideoCodec::Vp9,
        VideoCodecKind::Av1 => StreamVideoCodec::Av1,
    }
}

fn avcc_to_annex_b(data: &[u8], len_size: usize) -> Option<Vec<u8>> {
    if !(1..=4).contains(&len_size) {
        return None;
    }
    let mut out = Vec::with_capacity(data.len() + 16);
    let mut pos = 0usize;
    while pos + len_size <= data.len() {
        let mut n = 0usize;
        for &b in &data[pos..pos + len_size] {
            n = (n << 8) | usize::from(b);
        }
        pos += len_size;
        if n == 0 || pos + n > data.len() {
            return None;
        }
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(&data[pos..pos + n]);
        pos += n;
    }
    if pos == data.len() && !out.is_empty() {
        Some(out)
    } else {
        None
    }
}

struct WorkerState {
    video_decoder: Option<VideoStreamDecoder>,
    video_codec: Option<StreamVideoCodec>,
    video_nal_length_size: u8,
    video_config_gen: u32,
    video_color_hint: VideoColorSpace,
    audio_decoder: Option<HostAudioDecoder>,
    audio_config: Option<AudioCodecConfig>,
    audio_config_gen: u32,
    recycle_tx: SyncSender<Vec<u8>>,
    recycle_rx: Receiver<Vec<u8>>,
    pts_lookup: HashMap<i64, (i64, i64)>, // pts_100ns -> (pts_ns, duration_ns)
    decoded_batch: Vec<DecodedFrame>,
    pcm_scratch: Vec<f32>,
    options: HostMediaOptions,
}

impl WorkerState {
    fn new(options: HostMediaOptions) -> Self {
        let (recycle_tx, recycle_rx) = mpsc::sync_channel(RECYCLE_CHANNEL_CAP);
        Self {
            video_decoder: None,
            video_codec: None,
            video_nal_length_size: 0,
            video_config_gen: 0,
            video_color_hint: VideoColorSpace::BT709,
            audio_decoder: None,
            audio_config: None,
            audio_config_gen: 0,
            recycle_tx,
            recycle_rx,
            pts_lookup: HashMap::new(),
            decoded_batch: Vec::new(),
            pcm_scratch: Vec::new(),
            options,
        }
    }

    fn drain_recycled(&mut self, shared: &SharedSessionState) {
        if let Some(dec) = &mut self.video_decoder {
            while let Ok(buf) = self.recycle_rx.try_recv() {
                dec.recycle(buf);
            }
            shared
                .allocated_cpu_buffers
                .store(dec.allocated_buffers(), Ordering::Release);
        } else {
            while self.recycle_rx.try_recv().is_ok() {}
        }
    }

    fn open_video(&mut self, codec: StreamVideoCodec) -> Result<(), MediaDecodeError> {
        let dec = if self.options.prefer_cpu_video {
            VideoStreamDecoder::new(codec)
        } else {
            VideoStreamDecoder::new_gpu(codec)
        }
        .map_err(|e| MediaDecodeError::DecodeFailed(format!("open video decoder: {e}")))?;
        self.video_decoder = Some(dec);
        self.video_codec = Some(codec);
        Ok(())
    }

    fn emit_decoded(&mut self, shared: &SharedSessionState, generation: u64) {
        let cur_gen = shared.current_generation.load(Ordering::Acquire);
        let seek_target = shared.seek_target_pts_ns.load(Ordering::Acquire);
        for frame in self.decoded_batch.drain(..) {
            let (pts_ns, duration_ns) = self
                .pts_lookup
                .remove(&frame.pts_100ns)
                .unwrap_or((frame.pts_100ns.saturating_mul(100), 0));
            if generation != cur_gen || pts_ns < seek_target {
                // Drop pre-roll or stale-generation frames immediately, recycling CPU buffers!
                if frame.gpu.is_none() && !frame.nv12.is_empty() {
                    if let Some(dec) = &mut self.video_decoder {
                        dec.recycle(frame.nv12);
                    }
                }
                continue;
            }
            let color = map_video_color(frame.color);
            let surface = if let Some(pic) = frame.gpu {
                let layout = if cfg!(target_os = "android") {
                    VideoPixelLayout::GpuExternalVideo
                } else {
                    VideoPixelLayout::GpuBiplanarNv12
                };
                let handle = pic.handle;
                let full_chroma = pic.full_chroma;
                let lease = FrameLease::new(Arc::new(GpuPictureLease {
                    picture: pic,
                    width: frame.width,
                    height: frame.height,
                    last_gpu_read_fence: AtomicU64::new(0),
                }));
                VideoFrameSurface {
                    frame_id: next_frame_id(),
                    pts_ns,
                    duration_ns,
                    width: frame.width,
                    height: frame.height,
                    layout,
                    color,
                    backing: VideoFrameBacking::GpuHandle {
                        handle,
                        full_chroma,
                        scanout_capable: false,
                    },
                    lease: Some(lease),
                }
            } else {
                let arc = Arc::new(frame.nv12);
                let lease = FrameLease::new(Arc::new(CpuNv12Lease {
                    buf: Mutex::new(Some(Arc::clone(&arc))),
                    width: frame.width,
                    height: frame.height,
                    color: unmap_video_color(color),
                    recycler: self.recycle_tx.clone(),
                    last_gpu_read_fence: AtomicU64::new(0),
                }));
                VideoFrameSurface {
                    frame_id: next_frame_id(),
                    pts_ns,
                    duration_ns,
                    width: frame.width,
                    height: frame.height,
                    layout: VideoPixelLayout::CpuNv12,
                    color,
                    backing: VideoFrameBacking::CpuBytes(arc),
                    lease: Some(lease),
                }
            };
            shared.push_frame_sorted(surface);
        }
        if let Some(dec) = &self.video_decoder {
            shared
                .allocated_cpu_buffers
                .store(dec.allocated_buffers(), Ordering::Release);
        }
    }

    fn push_pcm_to_voice(
        &self,
        voice: &Arc<AudioVoice>,
        shared: &SharedSessionState,
        generation: u64,
        mut pts_ns: i64,
        pcm: &[f32],
    ) {
        let mut frame_off = 0usize;
        let total_frames = pcm.len() / 2;
        while frame_off < total_frames {
            if shared.closed.load(Ordering::Acquire)
                || shared.current_generation.load(Ordering::Acquire) != generation
            {
                return;
            }
            let pushed = voice.push_interleaved_48k_stereo(
                generation,
                pts_ns,
                &pcm[frame_off * 2..],
            );
            if pushed > 0 {
                frame_off += pushed;
                pts_ns = pts_ns.saturating_add(
                    ((pushed as i128 * 1_000_000_000) / i128::from(MIXER_SAMPLE_RATE)) as i64,
                );
            } else {
                // Ring full: yield briefly while staying responsive to Flush/Close.
                thread::sleep(Duration::from_millis(2));
            }
        }
    }
}

fn run_worker(
    rx: Receiver<WorkerCmd>,
    shared: Arc<SharedSessionState>,
    voice: Option<Arc<AudioVoice>>,
    close_req: CloseRequest,
    options: HostMediaOptions,
) {
    let mut state = WorkerState::new(options);

    loop {
        state.drain_recycled(&shared);
        let cmd = match rx.recv_timeout(Duration::from_millis(10)) {
            Ok(cmd) => cmd,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if shared.closed.load(Ordering::Acquire) {
                    break;
                }
                continue;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };

        if !handle_cmd(cmd, &mut state, &shared, &voice, &close_req) {
            break;
        }
        // Drain any immediately queued commands without sleeping.
        loop {
            state.drain_recycled(&shared);
            match rx.try_recv() {
                Ok(cmd) => {
                    if !handle_cmd(cmd, &mut state, &shared, &voice, &close_req) {
                        return;
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return,
            }
        }
    }
}

fn handle_cmd(
    cmd: WorkerCmd,
    state: &mut WorkerState,
    shared: &SharedSessionState,
    voice: &Option<Arc<AudioVoice>>,
    close_req: &CloseRequest,
) -> bool {
    match cmd {
        WorkerCmd::Close => return false,
        WorkerCmd::ConfigureVideo { config, config_gen } => {
            state.video_color_hint = config.color;
            let codec = map_video_codec(config.codec);
            state.video_nal_length_size = match codec {
                StreamVideoCodec::H264 | StreamVideoCodec::Hevc => config.nal_length_size,
                // VP9 and AV1 carry raw frame / OBU bytes — never run AVCC->Annex-B framing.
                StreamVideoCodec::Vp9 | StreamVideoCodec::Av1 => 0,
            };
            if state.video_codec != Some(codec)
                || state.video_config_gen != config_gen
                || state.video_decoder.is_none()
            {
                state.video_config_gen = config_gen;
                if let Err(e) = state.open_video(codec) {
                    shared.set_error(e);
                }
            }
        }
        WorkerCmd::ConfigureAudio { config, config_gen } => {
            if state.audio_config_gen != config_gen || state.audio_decoder.is_none() {
                state.audio_config_gen = config_gen;
                state.audio_config = Some(config.clone());
                match HostAudioDecoder::open(&config, close_req.clone()) {
                    Ok(dec) => state.audio_decoder = Some(dec),
                    Err(e) => shared.set_error(e),
                }
            }
        }
        WorkerCmd::PushVideo { pkt, generation } => {
            shared.video_queued.fetch_sub(1, Ordering::AcqRel);
            if generation != shared.current_generation.load(Ordering::Acquire) {
                return true;
            }
            state.drain_recycled(shared);
            let Some(dec) = &mut state.video_decoder else {
                shared.set_error(MediaDecodeError::DecodeFailed(
                    "video packet received before configure_video".into(),
                ));
                return true;
            };
            let pts_100ns = pkt.pts_ns / 100;
            state.pts_lookup.insert(pts_100ns, (pkt.pts_ns, pkt.duration_ns));
            state.decoded_batch.clear();
            let converted = if state.video_nal_length_size > 0
                && matches!(state.video_codec, Some(StreamVideoCodec::H264 | StreamVideoCodec::Hevc))
            {
                avcc_to_annex_b(&pkt.bytes, usize::from(state.video_nal_length_size))
            } else {
                None
            };
            let payload = converted.as_deref().unwrap_or(&pkt.bytes);
            if let Err(e) = dec.push_packet_into(payload, pts_100ns, &mut state.decoded_batch) {
                shared.set_error(MediaDecodeError::DecodeFailed(format!("video decode: {e}")));
                return true;
            }
            state.emit_decoded(shared, generation);
        }
        WorkerCmd::PushAudio { pkt, generation } => {
            shared.audio_queued.fetch_sub(1, Ordering::AcqRel);
            if generation != shared.current_generation.load(Ordering::Acquire) {
                return true;
            }
            let Some(dec) = &mut state.audio_decoder else {
                shared.set_error(MediaDecodeError::DecodeFailed(
                    "audio packet received before configure_audio".into(),
                ));
                return true;
            };
            match dec.decode_packet(&pkt, &mut state.pcm_scratch) {
                Ok(start_pts_ns) => {
                    if !state.pcm_scratch.is_empty() {
                        if let Some(v) = voice {
                            state.push_pcm_to_voice(v, shared, generation, start_pts_ns, &state.pcm_scratch);
                        }
                    }
                }
                Err(e) => shared.set_error(e),
            }
        }
        WorkerCmd::EndVideo { generation } => {
            if generation != shared.current_generation.load(Ordering::Acquire) {
                return true;
            }
            state.drain_recycled(shared);
            if let Some(dec) = &mut state.video_decoder {
                state.decoded_batch.clear();
                if let Err(e) = dec.flush_into(&mut state.decoded_batch) {
                    shared.set_error(MediaDecodeError::DecodeFailed(format!("video flush: {e}")));
                    return true;
                }
                state.emit_decoded(shared, generation);
            }
            shared.video_eos_reached.store(true, Ordering::Release);
            (shared.wake)();
        }
        WorkerCmd::EndAudio { generation } => {
            if generation != shared.current_generation.load(Ordering::Acquire) {
                return true;
            }
            if let Some(dec) = &mut state.audio_decoder {
                match dec.flush(&mut state.pcm_scratch) {
                    Ok(pts_opt) => {
                        if !state.pcm_scratch.is_empty() {
                            if let Some(v) = voice {
                                state.push_pcm_to_voice(
                                    v,
                                    shared,
                                    generation,
                                    pts_opt.unwrap_or(0),
                                    &state.pcm_scratch,
                                );
                            }
                        }
                    }
                    Err(e) => shared.set_error(e),
                }
            }
            if let Some(v) = voice {
                v.mark_eos(generation);
            }
            (shared.wake)();
        }
        WorkerCmd::Flush => {
            state.pts_lookup.clear();
            state.decoded_batch.clear();
            if let Some(codec) = state.video_codec {
                let _ = state.open_video(codec);
            }
            if let Some(dec) = &mut state.audio_decoder {
                dec.reset();
            } else if let Some(cfg) = state.audio_config.clone() {
                if let Ok(dec) = HostAudioDecoder::open(&cfg, close_req.clone()) {
                    state.audio_decoder = Some(dec);
                }
            }
        }
    }
    true
}
