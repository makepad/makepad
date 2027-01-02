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

use crate::ai_taps::{AiAudioTapReceiver, AiMediaSource, AiTapGate, AiVideoTapReceiver, AiVideoTapSink};
use crate::audio_dec::HostAudioDecoder;
use crate::audio_mixer::{AudioVoice, BrowserAudioMixer, RenderSlot, VoiceHandle, MIXER_SAMPLE_RATE};
use crate::feeder::{SinkPublisher, AUDIO_LEAD_NS, DECODER_DEPTH, IDLE_WAKE_NS, PICTURE_POLL_FIRST_NS, PICTURE_POLL_LIMIT_NS, PICTURE_POLL_MAX_NS};
use crate::sink::{SinkWakes, SurfaceSink, SurfaceSource, VideoSurface};
use crate::HostMediaOptions;
use makepad_lock_free::{ring, Consumer, Producer, UiCell};
use makepad_video::{
    CloseRequest, DecodedFrame, DecodedPicture, StreamVideoCodec, VideoColor, VideoFileError, VideoMatrix,
    VideoPrimaries, VideoRange, VideoStreamDecoder, VideoTransfer,
};
use makepad_web_types::media::{
    AudioClockSnapshot, AudioCodecConfig, BufferedInput, EncodedAudioPacket, EncodedVideoPacket, FrameLease,
    FrameRelease, MediaAudioTap, MediaDecodeError, MediaDecoderSession, PacketReader, PlaybackClock, SinkClockMode, VideoCodecConfig,
    VideoCodecKind, VideoColorMatrix, VideoColorPrimaries, VideoColorRange, VideoColorSpace, VideoColorTransfer,
    VideoFrameBacking, VideoFrameStamp, VideoFrameSurface, VideoHandle, VideoOrientation, VideoPixelLayout,
    VideoPresentedMeta, VideoSurfaceHandoff, VideoSurfaceSource,
};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::sync::{Arc, Weak};
use std::thread;
use std::time::{Duration, Instant};

const VIDEO_INPUT_BOUND: usize = 8;
// Retained pictures each reserve one input slot. Share a slot among small
// preroll packets that will be discarded. This allows a five-second GOP at
// 24 fps in one turn, with at most 128 packets and a 1 MiB backpressure
// threshold. Large packets still count as a full slot. Refill longer GOPs in batches.
const VIDEO_SLOT_WEIGHT: usize = 128 * 1024;
const MIN_PREROLL_WEIGHT: usize = 8 * 1024;
const HD_PIXELS: u64 = 1920 * 1080;
const AUDIO_INPUT_BOUND: usize = 16;
const AUDIO_LEAD_FRAMES: usize = (AUDIO_LEAD_NS * MIXER_SAMPLE_RATE as i64 / 1_000_000_000) as usize;
const AUDIO_SLOT_FRAMES: usize = AUDIO_LEAD_FRAMES / AUDIO_INPUT_BOUND;
const VIDEO_OUTPUT_WATERMARK: usize = 16;
// A seek can overtake one publication from the decoder. Reserve room for
// the first error from the new playback alongside that stale publication.
const ERROR_SLOTS: usize = 2;
pub(crate) const RECYCLE_CHANNEL_CAP: usize = 16;
/// Key frames the video decoder fails in a row before it counts as gone.
const VIDEO_KEY_FAULTS_FATAL: u32 = 3;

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

/// Convert only CPU-backed media. No fallback to a GPU lease's readback.
pub fn cpu_frame_rgb8(frame: &VideoFrameSurface, rgb: &mut Vec<u8>) -> bool {
    let VideoFrameBacking::CpuBytes(bytes) = &frame.backing else { return false; };
    let Some(pixels) = (frame.width as usize).checked_mul(frame.height as usize) else { return false; };
    if pixels == 0 { return false; }
    match frame.layout {
        VideoPixelLayout::CpuNv12 if pixels.checked_add(pixels / 2) == Some(bytes.len()) => {
            makepad_video::nv12::nv12_to_rgb8(bytes, frame.width, frame.height, unmap_video_color(frame.color), rgb)
        }
        VideoPixelLayout::CpuRgba8 if pixels.checked_mul(4) == Some(bytes.len()) => {
            rgb.clear();
            if rgb.try_reserve(pixels * 3).is_err() { return false; }
            for px in bytes.chunks_exact(4) { rgb.extend_from_slice(&px[..3]); }
            true
        }
        _ => false,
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
    color: VideoColor,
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

    fn nv12_conversion(&self) -> Option<makepad_web_types::media::Nv12Conversion> {
        if self.picture.p010 || self.picture.full_chroma { return None; }
        let f = self.color.yuv_to_rgb_fixed();
        Some(makepad_web_types::media::Nv12Conversion { black: f.y_offset, rows: f.k })
    }
}

/// CPU NV12 buffer lease: reclaims `Arc<Vec<u8>>` on drop and returns it to `VideoStreamDecoder`.
struct CpuNv12Lease {
    buf: Option<Arc<Vec<u8>>>,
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
        let nv12 = self.buf.as_ref()?;
        let mut rgb = Vec::new();
        makepad_video::nv12::nv12_to_rgb8(nv12, self.width, self.height, self.color, &mut rgb);
        Some((self.width, self.height, rgb8_to_rgba8(&rgb)))
    }
}

impl Drop for CpuNv12Lease {
    fn drop(&mut self) {
        // Surface backing drops before the lease. Independent readers may still own the buffer.
        if let Some(arc) = self.buf.take() {
            if let Ok(vec) = Arc::try_unwrap(arc) {
                let _ = self.recycler.try_send(vec);
            }
        }
    }
}

/// A platform video decoder as a worker drives it. A push returns the pictures ready by then;
/// the rest come out of later [`Self::ready_into`] calls, and [`Self::flush_into`] drains what it
/// still holds at the end of a stream.
pub trait PictureDecoder {
    fn push_packet_into(&mut self, annex_b: &[u8], pts_100ns: i64, out: &mut Vec<DecodedFrame>) -> Result<(), VideoFileError>;
    /// Whether the push of this key frame settles every packet before it: a picture of theirs that is
    /// not out when the push returns never comes. Decoders that finish out of order cannot say so.
    fn settles_earlier(&self, _annex_b: &[u8]) -> bool { false }
    fn ready_into(&mut self, out: &mut Vec<DecodedFrame>) -> Result<(), VideoFileError>;
    fn flush_into(&mut self, out: &mut Vec<DecodedFrame>) -> Result<(), VideoFileError>;
    /// Storage for a later CPU picture.
    fn recycle(&mut self, nv12: Vec<u8>);
    /// CPU picture buffers it had to allocate.
    fn allocated_buffers(&self) -> u64;
}

impl PictureDecoder for VideoStreamDecoder {
    fn push_packet_into(&mut self, annex_b: &[u8], pts_100ns: i64, out: &mut Vec<DecodedFrame>) -> Result<(), VideoFileError> {
        VideoStreamDecoder::push_packet_into(self, annex_b, pts_100ns, out)
    }
    fn settles_earlier(&self, annex_b: &[u8]) -> bool {
        VideoStreamDecoder::settles_earlier(self, annex_b)
    }
    fn ready_into(&mut self, out: &mut Vec<DecodedFrame>) -> Result<(), VideoFileError> {
        VideoStreamDecoder::ready_into(self, out)
    }
    fn flush_into(&mut self, out: &mut Vec<DecodedFrame>) -> Result<(), VideoFileError> {
        VideoStreamDecoder::flush_into(self, out)
    }
    fn recycle(&mut self, nv12: Vec<u8>) {
        VideoStreamDecoder::recycle(self, nv12)
    }
    fn allocated_buffers(&self) -> u64 {
        VideoStreamDecoder::allocated_buffers(self)
    }
}

/// Forgets the packets `inside` a decoder that a push settled without a picture: all but the one
/// pushed, of time `own`, and those whose pictures are in `batch`. `lost` hears of each.
pub(crate) fn forget_lost<T>(inside: &mut HashMap<i64, T>, own: i64, batch: &[DecodedFrame], mut lost: impl FnMut(&T)) {
    inside.retain(|&pts, packet| {
        let stays = pts == own || batch.iter().any(|picture| picture.pts_100ns == pts);
        if !stays { lost(packet); }
        stays
    });
}

/// How a track's decoded pictures become frames.
#[derive(Clone, Copy, Debug, Default)]
pub struct PictureFormat {
    /// The track's orientation, stamped on every frame it decodes.
    pub orientation: VideoOrientation,
    /// VP9 keyframes identify the matrix and sample range; the HDR primaries and transfer
    /// come from the enclosing track.
    pub vp9_hdr: Option<VideoColorSpace>,
    pub zero_copy_p010: bool,
}

/// The frame of a decoded picture. A 10-bit picture is read back to CPU NV12 unless the format
/// keeps it on the GPU; a CPU buffer returns to its decoder through `recycler` once released.
pub(crate) fn picture_frame(
    mut frame: DecodedFrame, pts_ns: i64, duration_ns: i64, format: PictureFormat, recycler: &SyncSender<Vec<u8>>,
) -> Result<VideoFrameSurface, MediaDecodeError> {
    let mut color = map_video_color(frame.color);
    if let Some(track) = format.vp9_hdr {
        color.primaries = track.primaries;
        color.transfer = track.transfer;
    }
    // An importer that samples only R8/RG8 planes gets 10-bit pictures read back to NV12 here.
    if let Some(pic) = frame.gpu.as_ref().filter(|pic| pic.p010 && !format.zero_copy_p010) {
        frame.nv12 = pic.read_nv12().map_err(|e| MediaDecodeError::DecodeFailed(format!("P010 readback: {e}")))?;
        frame.gpu = None;
    }
    Ok(if let Some(pic) = frame.gpu {
        let layout = if pic.p010 {
            VideoPixelLayout::GpuBiplanarP010
        } else if cfg!(target_os = "android") {
            VideoPixelLayout::GpuExternalVideo
        } else {
            VideoPixelLayout::GpuBiplanarNv12
        };
        let handle = pic.handle;
        let full_chroma = pic.full_chroma;
        let lease = FrameLease::new(Arc::new(GpuPictureLease {
            picture: pic,
            color: frame.color,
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
            orientation: format.orientation,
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
            buf: Some(Arc::clone(&arc)),
            width: frame.width,
            height: frame.height,
            color: unmap_video_color(color),
            recycler: recycler.clone(),
            last_gpu_read_fence: AtomicU64::new(0),
        }));
        VideoFrameSurface {
            frame_id: next_frame_id(),
            pts_ns,
            duration_ns,
            width: frame.width,
            height: frame.height,
            orientation: format.orientation,
            layout: VideoPixelLayout::CpuNv12,
            color,
            backing: VideoFrameBacking::CpuBytes(arc),
            lease: Some(lease),
        }
    })
}

enum WorkerCmd {
    ConfigureVideo {
        config: VideoCodecConfig,
        config_gen: u32,
        generation: u64,
    },
    ConfigureAudio {
        config: AudioCodecConfig,
        config_gen: u32,
        generation: u64,
    },
    PushVideo {
        pkt: EncodedVideoPacket,
        generation: u64,
        epoch: u64,
        weight: usize,
    },
    PushAudio {
        pkt: EncodedAudioPacket,
        generation: u64,
        weight: usize,
    },
    ReadBuffered {
        input: BufferedInput,
        generation: u64,
        epoch: u64,
    },
    EndVideo {
        generation: u64,
        epoch: u64,
        serial: u64,
    },
    EndAudio {
        generation: u64,
    },
    Flush {
        generation: u64,
    },
    /// The mixer takes audio again.
    Resume,
    /// From here on pictures go to this sink.
    Surface(SurfaceSink),
    /// The sink returned credit, or the control end started a playback.
    Credit,
    Close,
}

// One decoder produces pictures. A reordered batch can cross the input watermark:
// reserve the last slot for a continuation, allocated by the worker only on overflow.
enum Picture {
    Frame(u64, VideoFrameSurface),
    Next(Consumer<Picture>),
}

struct SharedSessionState {
    video_input_weight: AtomicUsize,
    video_ready: AtomicUsize,
    audio_input_weight: AtomicUsize,
    current_generation: AtomicU64,
    seek_target_pts_ns: AtomicI64,
    /// The serial of the last video end the worker finished.
    video_eos_serial: AtomicU64,
    allocated_cpu_buffers: AtomicU64,
    closed: AtomicBool,
    /// Pictures go to a frame queue the page asked for, not to `pictures`.
    surface: AtomicBool,
    /// Pictures the frame queue had no room for yet.
    surface_held: AtomicUsize,
    pictures: UiCell<Producer<Picture>>,
    ai_video: RenderSlot<(AiVideoTapSink, AiMediaSource)>,
    errors: UiCell<Producer<(u64, MediaDecodeError)>>,
    wake: Arc<dyn Fn() + Send + Sync>,
}

impl SharedSessionState {
    /// Return the original charge even if a newer seek has replaced the target.
    fn begin_video_packet(&self, generation: u64, pts_ns: i64, weight: usize) -> bool {
        let queued = self.video_input_weight.fetch_sub(weight, Ordering::AcqRel);
        let current = generation == self.current_generation.load(Ordering::Acquire);
        // A sink, a stale packet or discarded preroll gives the page no picture wake.
        // Notify once when the worker crosses the compressed refill threshold.
        let refill = VIDEO_INPUT_BOUND * VIDEO_SLOT_WEIGHT / 2;
        if queued >= refill && queued - weight < refill
            && (self.surface.load(Ordering::Acquire) || !current || pts_ns < self.seek_target_pts_ns.load(Ordering::Acquire))
        {
            self.notify();
        }
        current
    }

    /// Wakes the page, unless it closed this session.
    fn notify(&self) {
        if !self.closed.load(Ordering::Acquire) { (self.wake)(); }
    }

    fn tap_frame(&self, generation: u64, frame: &VideoFrameSurface) {
        self.ai_video.render(|(tap, source)| {
            if source.source_gen == generation { tap.publish(frame, source); }
            tap.gate().is_live()
        });
    }

    fn publish_frame(&self, generation: u64, frame: VideoFrameSurface) {
        if generation != self.current_generation.load(Ordering::Acquire) { return; }
        self.tap_frame(generation, &frame);
        self.pictures.with(|tx| {
            if tx.free() == 1 {
                let (next, rx) = ring(tx.capacity());
                assert!(tx.push(Picture::Next(rx)).is_ok());
                *tx = next;
            }
            assert!(tx.push(Picture::Frame(generation, frame)).is_ok());
        });
        // Publish the count last. A poll takes precisely this prefix. The next picture
        // after it claims that prefix sends a new wake, even during a drain.
        if self.video_ready.fetch_add(1, Ordering::Release) == 0 { self.notify(); }
    }

    fn set_error(&self, generation: u64, err: MediaDecodeError) {
        if generation != self.current_generation.load(Ordering::Acquire) { return; }
        self.errors.with(|tx| { let _ = tx.push((generation, err)); });
        self.notify();
    }
}

/// How a session's decoder worker hands out pictures.
#[derive(Clone, Copy, Debug, Default)]
pub struct WorkerOptions {
    pub media: HostMediaOptions,
    /// Hand 10-bit pictures to composition as two-plane P010 GPU surfaces. Off, the worker reads
    /// them back to CPU NV12 for importers that sample only 8-bit planes.
    pub zero_copy_p010: bool,
}

impl From<HostMediaOptions> for WorkerOptions {
    fn from(media: HostMediaOptions) -> Self {
        Self { media, zero_copy_p010: false }
    }
}

/// Host streaming decoder session owning one worker thread and one mixer voice.
pub struct HostDecoderSession {
    tx: Option<Sender<WorkerCmd>>,
    shared: Arc<SharedSessionState>,
    pictures: Consumer<Picture>,
    errors: Consumer<(u64, MediaDecodeError)>,
    /// Shared with the worker: the mixer's slot is free once neither writes to it.
    voice_handle: Option<Arc<VoiceHandle>>,
    video_gate: Option<Arc<AiTapGate>>,
    close_req: CloseRequest,
    /// Counts video ends asked for.
    video_end_serial: u64,
    /// The video end asked for since the last packet or flush, if any.
    video_end: Option<u64>,
    /// Once the frame queue is handed out, tag compressed video with its input epoch.
    surface_epoch: Option<Arc<AtomicU64>>,
    coded_pixels: u64,
}

/// The presenting end of a session's frame queue. It reads the element's audio clock itself, so
/// a display without a clock of its own presents by it.
struct SessionSource {
    source: SurfaceSource,
    clock: Option<Arc<AudioVoice>>,
}

impl SessionSource {
    fn audio(&self, now_ns: u64, audio: Option<AudioClockSnapshot>) -> Option<AudioClockSnapshot> {
        audio.or_else(|| self.clock.as_ref().map(|clock| clock.presentation_clock(now_ns)))
    }
}

impl VideoSurfaceSource for SessionSource {
    fn set_presenter_wake(&mut self, wake: Arc<dyn Fn() + Send + Sync>) {
        self.source.set_presenter_wake(wake);
    }

    fn preview(&mut self) -> Option<(VideoFrameStamp, Arc<VideoFrameSurface>)> {
        self.source.preview()
    }

    fn take_due(&mut self, now_ns: u64, audio: Option<AudioClockSnapshot>) -> Option<(VideoFrameStamp, Arc<VideoFrameSurface>)> {
        if self.source.retired() { return None; }
        let audio = self.audio(now_ns, audio);
        self.source.take_due(now_ns, audio)
    }
    fn presented(&mut self, meta: VideoPresentedMeta) {
        self.source.presented(meta);
    }
    fn rejected(&mut self, stamp: VideoFrameStamp) {
        self.source.rejected(stamp);
    }
    fn next_due_ns(&mut self, now_ns: u64, audio: Option<AudioClockSnapshot>) -> Option<u64> {
        if self.source.retired() { return None; }
        let audio = self.audio(now_ns, audio);
        self.source.next_due_ns(now_ns, audio)
    }
    fn retired(&self) -> bool {
        self.source.retired()
    }
}

impl HostDecoderSession {
    pub(crate) fn new(
        video_handle: VideoHandle,
        mixer: Arc<BrowserAudioMixer>,
        wake: Arc<dyn Fn() + Send + Sync>,
        options: impl Into<WorkerOptions>,
    ) -> Result<Self, MediaDecodeError> {
        let options = options.into();
        let voice_handle = mixer.allocate_voice().map(Arc::new);
        let initial_gen = voice_handle
            .as_ref()
            .map_or(0, |vh| vh.voice().generation());
        let worker_voice = voice_handle.clone();
        let (picture_tx, pictures) = ring(2 * VIDEO_OUTPUT_WATERMARK);
        let (error_tx, errors) = ring(ERROR_SLOTS);
        let shared = Arc::new(SharedSessionState {
            video_input_weight: AtomicUsize::new(0),
            video_ready: AtomicUsize::new(0),
            audio_input_weight: AtomicUsize::new(0),
            current_generation: AtomicU64::new(initial_gen),
            seek_target_pts_ns: AtomicI64::new(i64::MIN),
            video_eos_serial: AtomicU64::new(0),
            allocated_cpu_buffers: AtomicU64::new(0),
            closed: AtomicBool::new(false),
            surface: AtomicBool::new(false),
            surface_held: AtomicUsize::new(0),
            pictures: UiCell::new(picture_tx),
            ai_video: RenderSlot::new(&Arc::new(AtomicBool::new(false))),
            errors: UiCell::new(error_tx),
            wake,
        });
        let close_req = CloseRequest::default();
        let (tx, rx) = mpsc::channel();

        let worker_shared = Arc::clone(&shared);
        let worker_close = close_req.clone();
        let thread_name = format!("makepad-web-media-{}", video_handle.0);
        thread::Builder::new()
            .name(thread_name)
            .spawn(move || {
                run_worker(rx, worker_shared, worker_voice, worker_close, options);
            })
            .map_err(|e| MediaDecodeError::DecodeFailed(format!("spawn media worker: {e}")))?;

        Ok(Self {
            tx: Some(tx),
            shared,
            pictures,
            errors,
            voice_handle,
            video_gate: None,
            close_req,
            video_end_serial: 0,
            video_end: None,
            surface_epoch: None,
            coded_pixels: HD_PIXELS,
        })
    }

    /// The caller supplies source identity from the host, never from script.
    pub fn attach_ai_taps(&mut self, gate: Arc<AiTapGate>, source: &AiMediaSource, min_interval_ns: u64)
        -> Option<(AiAudioTapReceiver, AiVideoTapReceiver)>
    {
        if self.shared.closed.load(Ordering::Acquire) { return None; }
        let (sink, video) = AiVideoTapSink::channel(gate.clone(), source, min_interval_ns)?;
        let audio = self.voice_handle.as_ref()?.attach_ai_tee(gate.clone(), source)?;
        if let Some(old) = self.video_gate.replace(gate) { old.revoke(); }
        self.shared.ai_video.replace(Some((sink, source.clone())));
        Some((audio, video))
    }

    pub fn attach_live_captions(&self, gate: Arc<AiTapGate>, source: &AiMediaSource) -> bool {
        self.voice_handle.as_ref().is_some_and(|vh| vh.attach_live_captions(gate, source))
    }

    /// Call before changing protection, origin or document, even on a
    /// mid-stream transition that does not change the decoder generation.
    pub fn revoke_ai_taps(&mut self) {
        if let Some(gate) = self.video_gate.take() {
            gate.revoke();
            self.shared.ai_video.replace(None);
        }
        if let Some(vh) = &self.voice_handle { vh.detach_ai(); }
    }

    /// Number of CPU NV12 picture buffers allocated by the underlying `VideoStreamDecoder`.
    pub fn allocated_cpu_buffers(&self) -> u64 {
        self.shared.allocated_cpu_buffers.load(Ordering::Acquire)
    }

    fn drain_pictures(&mut self, mut take: impl FnMut(VideoFrameSurface)) {
        let generation = self.shared.current_generation.load(Ordering::Acquire);
        let mut count = self.shared.video_ready.swap(0, Ordering::AcqRel);
        while count != 0 {
            match self.pictures.pop().expect("published picture") {
                Picture::Next(next) => self.pictures = next,
                Picture::Frame(g, frame) => {
                    // A worker racing a seek may have published after the seek's drain.
                    if g == generation { take(frame); }
                    count -= 1;
                }
            }
        }
    }

    fn input_epoch(&self) -> u64 {
        self.surface_epoch.as_ref().map_or(0, |epoch| epoch.load(Ordering::Acquire))
    }

    /// Scale the compressed budget with the coded picture, at 1 MiB per HD frame
    /// area. Cheap packets still stop at the same media-time lead as the mixer.
    fn video_input_weight(&self, pkt: &EncodedVideoPacket) -> usize {
        let target = self.shared.seek_target_pts_ns.load(Ordering::Acquire);
        let preroll = pkt.duration_ns > 0 && pkt.pts_ns.saturating_add(pkt.duration_ns) < target;
        if self.surface_epoch.is_none() {
            return if preroll { pkt.bytes.capacity().clamp(MIN_PREROLL_WEIGHT, VIDEO_SLOT_WEIGHT) } else { VIDEO_SLOT_WEIGHT };
        }
        let budget = VIDEO_INPUT_BOUND * VIDEO_SLOT_WEIGHT;
        let units = if preroll {
            0
        } else if pkt.duration_ns <= 0 || self.shared.surface_held.load(Ordering::Acquire) + VIDEO_INPUT_BOUND > VIDEO_OUTPUT_WATERMARK {
            VIDEO_SLOT_WEIGHT
        } else {
            let time = budget as u64 * pkt.duration_ns.min(AUDIO_LEAD_NS) as u64;
            time.div_ceil(AUDIO_LEAD_NS as u64) as usize
        };
        // An oversized packet always fits once, then leaves no credit until taken.
        let bytes = (pkt.bytes.capacity() as u64).saturating_mul(HD_PIXELS).div_ceil(self.coded_pixels.max(HD_PIXELS));
        (bytes as usize).max(units).clamp(MIN_PREROLL_WEIGHT, budget)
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
        let supported = match map_video_codec(config.codec) {
            PacketCodec::Vp8 => makepad_video::vp8_available(),
            PacketCodec::Stream(codec) => VideoStreamDecoder::decodes(codec),
        };
        if !supported {
            return Err(MediaDecodeError::UnsupportedCodec(format!(
                "video codec {:?} not supported by current host VideoStreamDecoder",
                config.codec
            )));
        }
        self.coded_pixels = u64::from(config.width) * u64::from(config.height);
        let generation = self.shared.current_generation.load(Ordering::Acquire);
        self.send(WorkerCmd::ConfigureVideo { config, config_gen, generation })
    }

    fn configure_audio(
        &mut self,
        config: AudioCodecConfig,
        config_gen: u32,
    ) -> Result<(), MediaDecodeError> {
        let generation = self.shared.current_generation.load(Ordering::Acquire);
        self.send(WorkerCmd::ConfigureAudio { config, config_gen, generation })
    }

    fn wants_video_input(&self) -> bool {
        let queued = self.shared.video_input_weight.load(Ordering::Acquire) / VIDEO_SLOT_WEIGHT;
        // Decoded pictures wait for the page's poll, or for room in the frame queue.
        let waiting = if self.shared.surface.load(Ordering::Acquire) { &self.shared.surface_held } else { &self.shared.video_ready };
        !self.shared.closed.load(Ordering::Acquire)
            && queued < VIDEO_INPUT_BOUND
            && waiting.load(Ordering::Acquire) + queued < VIDEO_OUTPUT_WATERMARK
    }

    fn wants_audio_input(&self) -> bool {
        if self.shared.closed.load(Ordering::Acquire) { return false; }
        let queued = self.shared.audio_input_weight.load(Ordering::Acquire);
        if queued >= AUDIO_LEAD_FRAMES { return false; }
        let Some(vh) = &self.voice_handle else { return true };
        if self.surface_epoch.is_some() {
            // Count compressed input and queued PCM together. A long page turn can
            // cross the entire mixer ring without starving the audio master clock.
            queued + (vh.voice().buffered_frames() as usize) < AUDIO_LEAD_FRAMES
        } else {
            vh.voice().free_frames() > 0
        }
    }

    fn push_video(&mut self, pkt: EncodedVideoPacket) -> Result<(), MediaDecodeError> {
        let generation = self.shared.current_generation.load(Ordering::Acquire);
        let weight = self.video_input_weight(&pkt);
        self.video_end = None;
        self.shared.video_input_weight.fetch_add(weight, Ordering::AcqRel);
        if let Err(e) = self.send(WorkerCmd::PushVideo { pkt, generation, epoch: self.input_epoch(), weight }) {
            self.shared.video_input_weight.fetch_sub(weight, Ordering::AcqRel);
            return Err(e);
        }
        Ok(())
    }

    fn push_audio(&mut self, pkt: EncodedAudioPacket) -> Result<(), MediaDecodeError> {
        let generation = self.shared.current_generation.load(Ordering::Acquire);
        let weight = if self.surface_epoch.is_some() {
            let frames = if pkt.duration_ns <= 0 { AUDIO_SLOT_FRAMES } else {
                let samples = pkt.duration_ns.min(AUDIO_LEAD_NS) as u64 * u64::from(MIXER_SAMPLE_RATE);
                samples.div_ceil(1_000_000_000) as usize
            };
            let bytes = pkt.bytes.capacity().saturating_add(std::mem::size_of::<WorkerCmd>());
            frames.max(bytes.div_ceil(std::mem::size_of::<[f32; 2]>())).min(AUDIO_LEAD_FRAMES)
        } else { AUDIO_SLOT_FRAMES };
        self.shared.audio_input_weight.fetch_add(weight, Ordering::AcqRel);
        if let Err(e) = self.send(WorkerCmd::PushAudio { pkt, generation, weight }) {
            self.shared.audio_input_weight.fetch_sub(weight, Ordering::AcqRel);
            return Err(e);
        }
        Ok(())
    }

    fn read_buffered(&mut self, input: BufferedInput) -> Result<bool, MediaDecodeError> {
        if self.surface_epoch.is_none() { return Ok(false); }
        match input {
            BufferedInput::Audio(_) if self.voice_handle.is_none() => return Ok(false),
            BufferedInput::Audio(_) => {}
            BufferedInput::Video(_) => self.video_end = None,
        }
        let generation = self.shared.current_generation.load(Ordering::Acquire);
        self.send(WorkerCmd::ReadBuffered { input, generation, epoch: self.input_epoch() })?;
        Ok(true)
    }

    fn end_video_input(&mut self) {
        let generation = self.shared.current_generation.load(Ordering::Acquire);
        self.video_end_serial += 1;
        self.video_end = Some(self.video_end_serial);
        let _ = self.send(WorkerCmd::EndVideo { generation, epoch: self.input_epoch(), serial: self.video_end_serial });
    }

    fn end_audio_input(&mut self) {
        let generation = self.shared.current_generation.load(Ordering::Acquire);
        let _ = self.send(WorkerCmd::EndAudio { generation });
    }

    fn flush(&mut self, generation: u64, target_pts_ns: i64) {
        self.revoke_ai_taps();
        self.shared
            .current_generation
            .store(generation, Ordering::Release);
        self.shared
            .seek_target_pts_ns
            .store(target_pts_ns, Ordering::Release);
        self.drain_pictures(drop);
        let _ = self.take_error();
        if let Some(vh) = &self.voice_handle {
            vh.voice().flush(generation, target_pts_ns);
        }
        self.video_end = None;
        let _ = self.send(WorkerCmd::Flush { generation });
    }

    fn set_playback_state(&mut self, playing: bool, volume: f32, muted: bool, rate: f64) {
        let Some(vh) = &self.voice_handle else { return };
        let held = !vh.voice().is_playing();
        let previous = vh.voice().rate();
        vh.voice().set_playback_state(playing, volume, muted, rate);
        if (held || previous != vh.voice().rate()) && vh.voice().is_playing() {
            let _ = self.send(WorkerCmd::Resume);
        }
    }

    fn poll_video_frames(
        &mut self,
        out: &mut Vec<VideoFrameSurface>,
    ) -> Result<(), MediaDecodeError> {
        let first = out.len();
        self.drain_pictures(|frame| out.push(frame));
        // Frame ids increase in decode order, including pictures with identical PTS.
        out[first..].sort_unstable_by_key(|frame| (frame.pts_ns, frame.frame_id));
        if let Some(err) = self.take_error() { return Err(err); }
        Ok(())
    }

    fn take_error(&mut self) -> Option<MediaDecodeError> {
        let current = self.shared.current_generation.load(Ordering::Acquire);
        let mut first = None;
        // A worker racing flush may have published after the seek's drain.
        for _ in 0..ERROR_SLOTS {
            let Some((generation, error)) = self.errors.pop() else { break };
            if generation == current && first.is_none() { first = Some(error); }
        }
        first
    }

    fn set_audio_tap(&mut self, tap: Option<Arc<dyn MediaAudioTap>>) {
        if let Some(vh) = &self.voice_handle {
            vh.voice().set_tap(tap);
        }
    }

    /// The worker publishes pictures into the queue from here on, in presentation order, stamped
    /// with the seek generation they were decoded for: start a seek's playback on the control end
    /// before flushing the session to it. Pictures the queue has no room for wait on the worker,
    /// and the page feeds no more while they and the queued packets reach the output watermark.
    fn video_surface(&mut self, playback: VideoFrameStamp, clock: SinkClockMode) -> Option<VideoSurfaceHandoff> {
        if self.surface_epoch.is_some() || self.shared.closed.load(Ordering::Acquire) { return None; }
        // A video-only session without a mixer voice starts in the element's generation.
        if self.voice_handle.is_none() {
            self.shared.current_generation.store(playback.seek_gen, Ordering::Release);
        }
        let tx = self.tx.clone()?;
        let credit: Arc<dyn Fn() + Send + Sync> = Arc::new(move || { let _ = tx.send(WorkerCmd::Credit); });
        let shared = Arc::clone(&self.shared);
        let page: Arc<dyn Fn() + Send + Sync> = Arc::new(move || shared.notify());
        let wakes = SinkWakes { decoder: credit, presenter: page.clone(), control: page };
        let VideoSurface { sink, source, control } = VideoSurface::new(playback, clock, wakes);
        self.send(WorkerCmd::Surface(sink)).ok()?;
        self.shared.surface.store(true, Ordering::Release);
        self.surface_epoch = Some(control.input_epoch.clone());
        let source = SessionSource { source, clock: self.voice_handle.as_ref().map(|vh| vh.voice().clone()) };
        Some(VideoSurfaceHandoff { source: Box::new(source), control: Box::new(control) })
    }

    fn audio_clock(&self) -> Option<AudioClockSnapshot> {
        self.voice_handle
            .as_ref()
            .map(|vh| vh.voice().clock_snapshot())
    }

    fn playback_clock(&self) -> Option<Arc<dyn PlaybackClock>> {
        Some(self.voice_handle.as_ref()?.voice().clone())
    }

    fn video_eos_reached(&self) -> bool {
        // Acquire the matching end before checking the queue. The worker may
        // have published the last pictures since the page's most recent poll.
        self.video_end == Some(self.shared.video_eos_serial.load(Ordering::Acquire))
            && self.shared.video_ready.load(Ordering::Acquire) == 0
    }

    /// Silences the voice at once. The worker ends on its own: a platform decoder can take a while
    /// to finish its last call, and the page does not wait for it.
    fn close(&mut self) {
        self.shared.closed.store(true, Ordering::Release);
        self.revoke_ai_taps();
        self.close_req.close();
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(WorkerCmd::Close);
        }
        if let Some(vh) = self.voice_handle.take() {
            vh.retire();
        }
        self.drain_pictures(drop);
    }
}

impl Drop for HostDecoderSession {
    fn drop(&mut self) {
        self.close();
    }
}

// The platform exposes raw VP8 pictures through a dedicated packet decoder.
enum PacketCodec { Stream(StreamVideoCodec), Vp8 }

fn map_video_codec(codec: VideoCodecKind) -> PacketCodec {
    PacketCodec::Stream(match codec {
        VideoCodecKind::H264 => StreamVideoCodec::H264,
        VideoCodecKind::Hevc => StreamVideoCodec::Hevc,
        VideoCodecKind::Vp9 => StreamVideoCodec::Vp9,
        VideoCodecKind::Av1 => StreamVideoCodec::Av1,
        VideoCodecKind::Vp8 => return PacketCodec::Vp8,
    })
}

/// Length-prefixed NAL units as Annex B. `None` when `data` does not divide into such units, or
/// is Annex B already: a first unit of one byte does not occur.
pub(crate) fn avcc_to_annex_b(data: &[u8], len_size: usize) -> Option<Vec<u8>> {
    if !(1..=4).contains(&len_size) || data.starts_with(&[0, 0, 0, 1]) {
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
        if n == 0 { continue; }
        if pos + n > data.len() {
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

/// A packet inside the video decoder.
struct PacketTime {
    pts_ns: i64,
    duration_ns: i64,
}

/// The unwritten part of `pcm_scratch`. Keep the packet's original timestamp
/// so splitting a packet across mixer callbacks never accumulates drift.
struct PcmCursor {
    generation: u64,
    start_pts_ns: i64,
    frame: usize,
    eos: bool,
}

struct BufferedStream<P> {
    reader: Weak<dyn PacketReader<P>>,
    generation: u64,
    epoch: u64,
}

impl<P> BufferedStream<P> {
    fn pull(slot: &mut Option<Self>, shared: &SharedSessionState, epoch: Option<u64>) -> Option<(P, u64, u64)> {
        let stream = slot.as_ref()?;
        if stream.generation == shared.current_generation.load(Ordering::Acquire)
            && epoch.is_none_or(|e| e == stream.epoch) && shared.errors.with(|tx| tx.free() == ERROR_SLOTS)
        {
            if let Some(reader) = stream.reader.upgrade() {
                if let Some(pkt) = reader.next_packet() {
                    return Some((pkt, stream.generation, stream.epoch));
                }
                // The page can evict this index and reserve new bytes in the wake.
                drop(reader);
                *slot = None;
                shared.notify();
                return None;
            }
        }
        *slot = None;
        None
    }
}

/// The video decoder after it failed a packet: the pictures that predict from it wait for the
/// next key frame, while audio and the clock play on.
#[derive(Clone, Copy, Debug, Default)]
struct VideoResync {
    awaiting_key: bool,
    /// Key frames failed in a row.
    failed_keys: u32,
    /// The decoder gave a picture for the playback since it was opened, not only preroll.
    gave_picture: bool,
}

/// Asking an audio decoder for the samples it is behind with.
#[derive(Clone, Copy, Debug, Default)]
struct AudioPoll {
    at: Option<Instant>,
    /// How many times it gave nothing, and for how long.
    empty: u32,
    quiet: Duration,
}

struct WorkerState {
    video_input: Option<BufferedStream<EncodedVideoPacket>>,
    audio_input: Option<BufferedStream<EncodedAudioPacket>>,
    video_decoder: Option<Box<dyn PictureDecoder>>,
    video_codec: Option<VideoCodecKind>,
    video_nal_length_size: u8,
    video_config_gen: u32,
    picture_format: PictureFormat,
    /// The page's frame queue, once it asked for one.
    surface: Option<SinkPublisher>,
    /// The decode time of the last video packet pushed.
    last_video_dts: i64,
    /// The seek generation of a video end whose last pictures wait for room in the queue.
    surface_end: Option<u64>,
    audio_decoder: Option<HostAudioDecoder>,
    audio_config: Option<AudioCodecConfig>,
    audio_config_gen: u32,
    recycle_tx: SyncSender<Vec<u8>>,
    recycle_rx: Receiver<Vec<u8>>,
    /// The packets inside the video decoder, by the 100 ns time their pictures carry.
    pts_lookup: HashMap<i64, PacketTime>,
    decoded_batch: Vec<DecodedFrame>,
    /// The generation of the last video packet pushed.
    video_generation: u64,
    /// The generation of the last audio packet pushed.
    audio_generation: u64,
    video_resync: VideoResync,
    pcm_scratch: Vec<f32>,
    pending_pcm: Option<PcmCursor>,
    audio_poll: AudioPoll,
    next_audio_pts_ns: i64,
    options: WorkerOptions,
}

impl WorkerState {
    fn new(options: impl Into<WorkerOptions>) -> Self {
        let options = options.into();
        let (recycle_tx, recycle_rx) = mpsc::sync_channel(RECYCLE_CHANNEL_CAP);
        Self {
            video_input: None,
            audio_input: None,
            video_decoder: None,
            video_codec: None,
            video_nal_length_size: 0,
            video_config_gen: 0,
            picture_format: PictureFormat { zero_copy_p010: options.zero_copy_p010, ..PictureFormat::default() },
            surface: None,
            last_video_dts: 0,
            surface_end: None,
            audio_decoder: None,
            audio_config: None,
            audio_config_gen: 0,
            recycle_tx,
            recycle_rx,
            pts_lookup: HashMap::new(),
            video_generation: 0,
            audio_generation: 0,
            video_resync: VideoResync::default(),
            decoded_batch: Vec::new(),
            pcm_scratch: Vec::new(),
            pending_pcm: None,
            audio_poll: AudioPoll::default(),
            next_audio_pts_ns: 0,
            options,
        }
    }

    // Earlier packets have drained on this stream. Admit at most one packet
    // directly to the decoder, without filling a second compressed queue.
    fn buffered_packet(&mut self, shared: &SharedSessionState, audio: bool, video: bool) -> Option<WorkerCmd> {
        if audio {
            if let Some((pkt, generation, _)) = BufferedStream::pull(&mut self.audio_input, shared, None) {
                return Some(WorkerCmd::PushAudio { pkt, generation, weight: 0 });
            }
        }
        if video && self.video_input.is_some() {
            let epoch = self.follow_surface(shared);
            if let Some((pkt, generation, epoch)) = BufferedStream::pull(&mut self.video_input, shared, Some(epoch)) {
                return Some(WorkerCmd::PushVideo { pkt, generation, epoch, weight: 0 });
            }
        }
        None
    }

    fn drain_recycled(&mut self) {
        while let Ok(buf) = self.recycle_rx.try_recv() {
            if let Some(dec) = &mut self.video_decoder { dec.recycle(buf); }
        }
    }

    /// Returned slots belong to already decoded pictures first.
    fn surface_for_decode(&mut self, shared: &SharedSessionState) -> Option<&SinkPublisher> {
        if self.surface.as_ref()?.held() != 0 { self.publish_surface(shared); }
        self.surface.as_ref()
    }

    /// Poll a delayed decoder only while the display can accept more output.
    /// A full queue arms its own wake and keeps the remaining pictures in the decoder.
    fn awaiting_picture(&mut self, shared: &SharedSessionState) -> bool {
        self.video_decoder.is_some() && !self.pts_lookup.is_empty()
            && self.surface_for_decode(shared).is_none_or(|s| s.decode_credit() != 0)
    }

    /// Takes the pictures the decoder finished since the last push, which returned only those
    /// ready by then. `true` when there were some.
    fn collect_ready(&mut self, shared: &SharedSessionState) -> bool {
        self.drain_recycled();
        let Some(dec) = &mut self.video_decoder else { return false };
        self.decoded_batch.clear();
        if let Err(e) = dec.ready_into(&mut self.decoded_batch) {
            self.lose_pictures(shared, &e);
            return false;
        }
        let found = !self.decoded_batch.is_empty();
        self.emit_decoded(shared, self.video_generation);
        found
    }

    /// The decoder failed a packet after its push returned, and does not tell which: the pictures
    /// inside it are lost, and those that predict from them wait for the next key frame.
    fn lose_pictures(&mut self, shared: &SharedSessionState, error: &VideoFileError) {
        for (_, PacketTime { pts_ns, .. }) in self.pts_lookup.drain() {
            if let Some(surface) = &mut self.surface { surface.skipped(pts_ns); }
        }
        // Each of these faults costs a key frame.
        self.fail_video(shared, true, error);
    }

    /// Skips to the next key frame, or ends the playback once key frames keep failing.
    fn fail_video(&mut self, shared: &SharedSessionState, key: bool, error: &VideoFileError) {
        let failed_keys = self.video_resync.failed_keys + u32::from(key);
        self.video_resync = VideoResync { awaiting_key: true, failed_keys, ..self.video_resync };
        if failed_keys >= VIDEO_KEY_FAULTS_FATAL {
            shared.set_error(self.video_generation, MediaDecodeError::DecodeFailed(format!("video decode: {error}")));
            return;
        }
        eprintln!("video decode at {} ns: {error}; resuming at the next key frame", self.last_video_dts);
    }

    /// Ends the decoder's input and takes the pictures it still holds.
    fn finish_video(&mut self, shared: &SharedSessionState) -> bool {
        self.drain_recycled();
        let Some(dec) = &mut self.video_decoder else { return true };
        self.decoded_batch.clear();
        if let Err(e) = dec.flush_into(&mut self.decoded_batch) {
            if !self.video_resync.gave_picture {
                self.pts_lookup.clear();
                shared.set_error(self.video_generation, MediaDecodeError::DecodeFailed(format!("video flush: {e}")));
                return false;
            }
            self.lose_pictures(shared, &e);
        }
        self.emit_decoded(shared, self.video_generation);
        // What gave no picture by now never will.
        self.pts_lookup.clear();
        if let Some(surface) = &mut self.surface {
            surface.drain();
            shared.surface_held.store(surface.held(), Ordering::Release);
        }
        true
    }

    fn open_video(&mut self, codec: VideoCodecKind) -> Result<(), MediaDecodeError> {
        // Without a new decoder, the pictures of the next stream must not reach the old one.
        self.video_decoder = None;
        self.video_resync = VideoResync::default();
        let dec = match map_video_codec(codec) {
            PacketCodec::Vp8 => VideoStreamDecoder::new_vp8(),
            PacketCodec::Stream(codec) if self.options.media.prefer_cpu_video => VideoStreamDecoder::new(codec),
            PacketCodec::Stream(codec) => VideoStreamDecoder::new_gpu(codec),
        }
        .map_err(|e| MediaDecodeError::DecodeFailed(format!("open video decoder: {e}")))?;
        self.video_decoder = Some(Box::new(dec));
        self.video_codec = Some(codec);
        Ok(())
    }

    /// Only the codec configuration survives a restart. A hidden playback
    /// may never send another video packet, even while its audio continues.
    fn retire_video(&mut self) {
        self.surface_end = None;
        self.pts_lookup.clear();
        self.decoded_batch.clear();
        self.video_resync = VideoResync::default();
        if self.video_decoder.take().is_some() {
            // Disconnect late CPU leases from the now idle worker.
            (self.recycle_tx, self.recycle_rx) = mpsc::sync_channel(RECYCLE_CHANNEL_CAP);
        }
    }

    fn follow_surface(&mut self, shared: &SharedSessionState) -> u64 {
        let Some(surface) = &mut self.surface else { return 0 };
        let restarted = surface.follow();
        let epoch = surface.epoch();
        if restarted {
            self.retire_video();
            if shared.surface_held.swap(0, Ordering::AcqRel) != 0 {
                shared.notify();
            }
        }
        epoch
    }

    fn emit_decoded(&mut self, shared: &SharedSessionState, generation: u64) {
        let cur_gen = shared.current_generation.load(Ordering::Acquire);
        let seek_target = shared.seek_target_pts_ns.load(Ordering::Acquire);
        self.follow_surface(shared);
        if !self.decoded_batch.is_empty() { self.video_resync.failed_keys = 0; }
        for frame in self.decoded_batch.drain(..) {
            let PacketTime { pts_ns, duration_ns } = self.pts_lookup.remove(&frame.pts_100ns)
                .unwrap_or(PacketTime { pts_ns: frame.pts_100ns.saturating_mul(100), duration_ns: 0 });
            // The runtime chooses the covering frame, including a preview at
            // the end of the clip. Keep the candidate touching that boundary.
            if generation != cur_gen || pts_ns.saturating_add(duration_ns.max(0)) < seek_target {
                // Drop pre-roll or stale-generation frames immediately, recycling CPU buffers!
                if frame.gpu.is_none() && !frame.nv12.is_empty() {
                    if let Some(dec) = &mut self.video_decoder {
                        dec.recycle(frame.nv12);
                    }
                }
                if let Some(surface) = &mut self.surface {
                    surface.skipped(pts_ns);
                }
                continue;
            }
            self.video_resync.gave_picture = true;
            match picture_frame(frame, pts_ns, duration_ns, self.picture_format, &self.recycle_tx) {
                Ok(surface) => match &mut self.surface {
                    Some(queue) => {
                        shared.tap_frame(generation, &surface);
                        queue.decoded_with_config(generation, self.video_config_gen, surface);
                    }
                    None => shared.publish_frame(generation, surface),
                },
                Err(e) => {
                    if let Some(surface) = &mut self.surface {
                        surface.skipped(pts_ns);
                    }
                    shared.set_error(generation, e);
                }
            }
        }
        if let Some(surface) = &mut self.surface {
            // The next packet decodes after the last one pushed.
            surface.release(self.last_video_dts.saturating_add(1));
            shared.surface_held.store(surface.held(), Ordering::Release);
        }
        // A platform decoder may lock its output queue to read the counter.
        // Sample it after decode, never on an unrelated audio or credit wake.
        if let Some(dec) = &self.video_decoder {
            shared
                .allocated_cpu_buffers
                .store(dec.allocated_buffers(), Ordering::Release);
        }
    }

    /// Hands the queue what waited for room; ends the playback's pictures once an end waits for
    /// nothing else. Wakes the page when it may feed again.
    fn publish_surface(&mut self, shared: &SharedSessionState) {
        self.follow_surface(shared);
        let Some(surface) = &mut self.surface else { return };
        let before = shared.surface_held.load(Ordering::Acquire);
        surface.publish_held();
        if surface.held() == 0 {
            if let Some(seek_gen) = self.surface_end.take() {
                surface.finish(seek_gen);
            }
        }
        shared.surface_held.store(surface.held(), Ordering::Release);
        if before != 0 && surface.held() == 0 && shared.video_input_weight.load(Ordering::Acquire) == 0 {
            shared.notify();
        }
    }

    /// Ends the audio decoder's input and queues the samples it still holds.
    fn finish_audio(&mut self, shared: &SharedSessionState, generation: u64, eos: bool) {
        let mut start_pts_ns = self.next_audio_pts_ns;
        self.pcm_scratch.clear();
        if let Some(dec) = &mut self.audio_decoder {
            match dec.flush(&mut self.pcm_scratch) {
                Ok(pts_opt) => start_pts_ns = pts_opt.unwrap_or(start_pts_ns),
                Err(e) => shared.set_error(generation, e),
            }
        }
        self.queue_pcm(shared, generation, start_pts_ns, eos);
    }

    fn queue_pcm(&mut self, shared: &SharedSessionState, generation: u64, start_pts_ns: i64, eos: bool) {
        // A decoder may return a final block without a timestamp at EOS.
        let frames = (self.pcm_scratch.len() / 2) as u128;
        self.next_audio_pts_ns = start_pts_ns.saturating_add(
            (frames * 1_000_000_000 / u128::from(MIXER_SAMPLE_RATE)) as i64,
        );
        // The packet covering a seek can start before the new clock anchor.
        // Skip just the samples before that instant, rounding up to a frame.
        let target = shared.seek_target_pts_ns.load(Ordering::Acquire);
        let lead_ns = target.saturating_sub(start_pts_ns).max(0) as u128;
        let skip = (lead_ns * u128::from(MIXER_SAMPLE_RATE)).div_ceil(1_000_000_000);
        let frame = skip.min(frames) as usize;
        self.pending_pcm = Some(PcmCursor { generation, start_pts_ns, frame, eos });
    }

    /// False while the mixer has no room for the rest of the packet.
    fn drain_pcm(&mut self, shared: &SharedSessionState, voice: Option<&AudioVoice>) -> bool {
        let Some(cursor) = &mut self.pending_pcm else { return true };
        if cursor.generation == shared.current_generation.load(Ordering::Acquire) {
            if let Some(voice) = voice {
                let pcm = self.pcm_scratch.as_slice();
                let first = cursor.frame.min(pcm.len() / 2);
                cursor.frame = first + voice.push_stereo_from(cursor.generation, cursor.start_pts_ns, pcm, first);
                if cursor.frame * 2 < pcm.len() { return false; }
                if cursor.eos { voice.mark_eos(cursor.generation); }
            }
            if cursor.eos { shared.notify(); }
        }
        self.pending_pcm = None;
        true
    }

    /// The platform's audio decoder may work on its own threads and give samples only when asked.
    /// Once it is behind, wait for it before it swallows the rest of the buffer: nothing would
    /// ask again after the last packet. `dry` when the mixer plays and has no sample left.
    fn audio_input(&mut self, shared: &SharedSessionState, dry: bool) -> AudioInput {
        let Some(dec) = self.audio_decoder.as_mut().filter(|dec| dec.behind()) else {
            self.audio_poll = AudioPoll::default();
            return AudioInput::Ready;
        };
        let limit = Duration::from_nanos(PICTURE_POLL_LIMIT_NS);
        // Samples it lost never come. Packets go on, and only silence is worth asking for more.
        let lost = self.audio_poll.quiet >= limit;
        if lost && !dry { return AudioInput::Ready; }
        let now = Instant::now();
        if let Some(at) = self.audio_poll.at.filter(|&at| at > now) { return AudioInput::Collect(at - now, lost); }
        match dec.collect(&mut self.pcm_scratch) {
            Ok(start_pts_ns) if !self.pcm_scratch.is_empty() => {
                self.audio_poll = AudioPoll::default();
                self.queue_pcm(shared, self.audio_generation, start_pts_ns, false);
                return AudioInput::Collected;
            }
            Ok(_) => {}
            Err(e) => shared.set_error(self.audio_generation, e),
        }
        let pause = Duration::from_nanos((PICTURE_POLL_FIRST_NS << self.audio_poll.empty.min(5)).min(PICTURE_POLL_MAX_NS));
        self.audio_poll = AudioPoll { at: Some(now + pause), empty: self.audio_poll.empty + 1, quiet: self.audio_poll.quiet + pause };
        AudioInput::Collect(pause, lost)
    }

    /// Keep a full queue asleep until the display returns credit. Allow an asynchronous
    /// decoder to take another packet if its current batch alone produced no picture.
    fn video_input(&mut self, cmd: Option<&WorkerCmd>, shared: &SharedSessionState, lookahead: bool) -> VideoInput {
        let epoch = match cmd {
            Some(WorkerCmd::PushVideo { epoch, .. } | WorkerCmd::EndVideo { epoch, .. }) => Some(*epoch),
            Some(_) => None,
            None => {
                let Some(stream) = self.video_input.as_ref() else { return VideoInput::Ready };
                Some(stream.epoch)
            }
        };
        if epoch.is_some_and(|e| e != self.follow_surface(shared)) { return VideoInput::Ready; }
        let Some(surface) = self.surface_for_decode(shared) else { return VideoInput::Ready };
        let credit = surface.decode_credit();
        if credit == 0 { return VideoInput::Full; }
        if !lookahead && surface.inside() >= credit.min(DECODER_DEPTH) {
            // A delayed decoder may need another packet. Once it already holds
            // a full batch, back off instead of adding a packet every millisecond.
            let extra = surface.inside().saturating_sub(DECODER_DEPTH);
            let max_shift = (PICTURE_POLL_MAX_NS / PICTURE_POLL_FIRST_NS).ilog2() as usize;
            return VideoInput::Collect(Duration::from_nanos(PICTURE_POLL_FIRST_NS << extra.min(max_shift)));
        }
        VideoInput::Ready
    }
}

enum VideoInput { Ready, Collect(Duration), Full }

/// `Collect` tells when to ask again, and whether packets go in meanwhile.
enum AudioInput { Ready, Collected, Collect(Duration, bool) }

/// The next command, polling the decoder (every 1 ms, backing off to 32 ms) while pushed
/// pictures are still inside it. `None` once the session is gone.
fn next_cmd(rx: &Receiver<WorkerCmd>, state: &mut WorkerState, shared: &SharedSessionState) -> Option<WorkerCmd> {
    let (first, longest, limit) =
        (Duration::from_nanos(PICTURE_POLL_FIRST_NS), Duration::from_nanos(PICTURE_POLL_MAX_NS), Duration::from_nanos(PICTURE_POLL_LIMIT_NS));
    let (mut pause, mut quiet) = (first, Duration::ZERO);
    while quiet < limit && state.awaiting_picture(shared) {
        match rx.recv_timeout(pause) {
            Ok(cmd) => return Some(cmd),
            Err(mpsc::RecvTimeoutError::Disconnected) => return None,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        if state.collect_ready(shared) {
            (pause, quiet) = (first, Duration::ZERO);
        } else {
            quiet += pause;
            pause = (pause * 2).min(longest);
        }
    }
    rx.recv().ok()
}

fn run_worker(
    rx: Receiver<WorkerCmd>,
    shared: Arc<SharedSessionState>,
    voice: Option<Arc<VoiceHandle>>,
    close_req: CloseRequest,
    options: WorkerOptions,
) {
    let voice = voice.as_ref().map(|vh| &**vh.voice());
    let mut state = WorkerState::new(options);
    drive_worker(rx, &shared, voice, &close_req, &mut state);
}

fn drive_worker(
    rx: Receiver<WorkerCmd>,
    shared: &SharedSessionState,
    voice: Option<&AudioVoice>,
    close_req: &CloseRequest,
    state: &mut WorkerState,
) {
    let mut deferred_audio = VecDeque::new();
    let mut deferred_video = VecDeque::new();
    let mut lookahead = false;
    let mut collect_at = None;
    while !shared.closed.load(Ordering::Acquire) {
        state.drain_recycled();
        let audio_ready = state.drain_pcm(shared, voice);
        let (mut audio_wait, mut audio_open) = (None, audio_ready);
        if audio_ready {
            match state.audio_input(shared, voice.is_some_and(|v| v.is_playing() && v.buffered_frames() == 0)) {
                AudioInput::Ready => {}
                AudioInput::Collected => continue,
                AudioInput::Collect(wait, open) => (audio_wait, audio_open) = (Some(wait), open),
            }
        }
        // Leave the next buffered packet revocable in its source until the
        // decoder has room, including while a reordered batch is draining.
        let mut video = state.video_input(deferred_video.front(), shared, lookahead);
        if let VideoInput::Collect(wait) = &mut video {
            // Audio and new source snapshots do not restart a delayed
            // picture's wait. One empty poll admits one more packet.
            let now = Instant::now();
            let at = *collect_at.get_or_insert(now + *wait);
            if now >= at {
                collect_at = None;
                lookahead = !state.collect_ready(shared);
                continue;
            }
            *wait = at - now;
        } else {
            collect_at = None;
        }
        let cmd = if audio_ready && !deferred_audio.is_empty() {
            deferred_audio.pop_front().unwrap()
        } else if !deferred_video.is_empty() && matches!(video, VideoInput::Ready) {
            deferred_video.pop_front().unwrap()
        } else {
            // Blocked streams stay compressed and charged. Keep accepting the other
            // stream, returned credit, seeks and close while either output is full.
            let delay = if let VideoInput::Collect(wait) = video {
                Some(wait)
            } else if let Some(voice) = voice.filter(|v| !audio_ready && v.is_playing()) {
                Some(if state.surface.is_some() && (matches!(video, VideoInput::Full) || !state.awaiting_picture(shared)) {
                    voice.refill_delay().min(Duration::from_nanos(IDLE_WAKE_NS))
                } else { Duration::from_millis(10) })
            } else { None };
            let delay = delay.into_iter().chain(audio_wait).min();
            let next = if state.video_input.is_some() || state.audio_input.is_some() {
                match rx.try_recv() {
                    Ok(cmd) => Some(cmd),
                    Err(mpsc::TryRecvError::Disconnected) => break,
                    Err(mpsc::TryRecvError::Empty) => state.buffered_packet(shared,
                        audio_open && voice.is_some_and(AudioVoice::is_playing),
                        deferred_video.is_empty() && matches!(video, VideoInput::Ready)),
                }
            } else { None };
            let cmd = if let Some(cmd) = next {
                cmd
            } else if let Some(delay) = delay {
                match rx.recv_timeout(delay) {
                    Ok(cmd) => cmd,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        if matches!(video, VideoInput::Ready) && state.awaiting_picture(shared) {
                            state.collect_ready(shared);
                        }
                        continue;
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            } else if matches!(video, VideoInput::Full) {
                // decode_credit armed a wake. Rechecking it in the delayed
                // picture poll could take that wake without retrying input.
                let Ok(cmd) = rx.recv() else { break };
                cmd
            } else {
                let Some(cmd) = next_cmd(&rx, state, shared) else { break };
                cmd
            };
            if !audio_ready && matches!(cmd, WorkerCmd::ConfigureAudio { .. } | WorkerCmd::PushAudio { .. }
                | WorkerCmd::EndAudio { .. } | WorkerCmd::Flush { .. })
            {
                // Flush has already advanced the generation. The next drain
                // discards stale PCM and preserves configuration order.
                deferred_audio.push_back(cmd);
                continue;
            }
            if state.surface.is_some() && matches!(cmd, WorkerCmd::ConfigureVideo { .. } | WorkerCmd::PushVideo { .. } | WorkerCmd::EndVideo { .. }) {
                deferred_video.push_back(cmd);
                continue;
            }
            cmd
        };
        if matches!(cmd, WorkerCmd::PushVideo { .. } | WorkerCmd::Flush { .. } | WorkerCmd::ConfigureVideo { .. }) {
            lookahead = false;
        }
        if let WorkerCmd::PushAudio { pkt, generation, .. } = &cmd {
            if *generation == shared.current_generation.load(Ordering::Acquire)
                && state.audio_decoder.as_ref().is_some_and(|dec| dec.discontinuity(pkt.pts_ns))
            {
                state.finish_audio(shared, *generation, false);
                deferred_audio.push_front(cmd);
                continue;
            }
        }
        if !handle_cmd(cmd, state, shared, close_req) {
            break;
        }
    }
}

fn handle_cmd(
    cmd: WorkerCmd,
    state: &mut WorkerState,
    shared: &SharedSessionState,
    close_req: &CloseRequest,
) -> bool {
    match cmd {
        WorkerCmd::Close => return false,
        WorkerCmd::Resume => {}
        WorkerCmd::Surface(sink) => {
            state.surface = Some(SinkPublisher::new(sink));
            state.publish_surface(shared);
        }
        WorkerCmd::ReadBuffered { input, generation, epoch } => match input {
            BufferedInput::Audio(reader) => state.audio_input = Some(BufferedStream { reader, generation, epoch }),
            BufferedInput::Video(reader) => state.video_input = Some(BufferedStream { reader, generation, epoch }),
        },
        WorkerCmd::Credit => state.publish_surface(shared),
        WorkerCmd::ConfigureVideo { config, config_gen, generation } => {
            state.follow_surface(shared);
            let codec = config.codec;
            state.video_nal_length_size = match codec {
                VideoCodecKind::H264 | VideoCodecKind::Hevc => config.nal_length_size,
                // VP8/9 and AV1 carry raw frame / OBU bytes — never run AVCC->Annex-B framing.
                VideoCodecKind::Vp8 | VideoCodecKind::Vp9 | VideoCodecKind::Av1 => 0,
            };
            if state.video_codec != Some(codec)
                || state.video_config_gen != config_gen
                || state.video_decoder.is_none()
            {
                // The pictures the old configuration's decoder still holds come first.
                state.finish_video(shared);
                state.video_config_gen = config_gen;
                if state.surface.is_some() {
                    // A queued configuration may outlive all its packets.
                    // Open when a packet of the current playback arrives.
                    state.retire_video();
                    state.video_codec = Some(codec);
                } else if let Err(e) = state.open_video(codec) {
                    shared.set_error(generation, e);
                }
            }
            state.picture_format.orientation = config.orientation;
            if let Some(surface) = &mut state.surface {
                let layout = if config.bit_depth > 8 { VideoPixelLayout::GpuBiplanarP010 } else { VideoPixelLayout::GpuBiplanarNv12 };
                surface.sink().set_format(config.width, config.height, layout);
            }
            state.picture_format.vp9_hdr = (codec == VideoCodecKind::Vp9 && config.color.transfer != VideoColorTransfer::Sdr)
                .then_some(config.color);
        }
        WorkerCmd::ConfigureAudio { config, config_gen, generation } => {
            // Configuration generations are local to a source track.
            if state.audio_config_gen != config_gen || state.audio_config.as_ref() != Some(&config) || state.audio_decoder.is_none() {
                state.audio_config_gen = config_gen;
                state.audio_config = Some(config.clone());
                // The samples the old configuration's decoder still holds come first. Without a new
                // decoder, the packets that follow must not reach the old one.
                state.finish_audio(shared, state.audio_generation, false);
                state.audio_decoder = None;
                match HostAudioDecoder::open(&config, close_req.clone()) {
                    Ok(dec) => state.audio_decoder = Some(dec),
                    Err(e) => shared.set_error(generation, e),
                }
            }
        }
        WorkerCmd::PushVideo { pkt, generation, epoch, weight } => {
            if !shared.begin_video_packet(generation, pkt.pts_ns, weight) || epoch != state.follow_surface(shared) {
                return true;
            }
            if state.surface.is_some() && state.video_decoder.is_none() {
                if let Some(codec) = state.video_codec {
                    if let Err(e) = state.open_video(codec) {
                        shared.set_error(generation, e);
                        return true;
                    }
                }
            }
            state.drain_recycled();
            if state.video_resync.awaiting_key && !pkt.is_keyframe {
                // It predicts from a picture the decoder lost; what decoded before it still leaves.
                state.last_video_dts = pkt.dts_ns;
                state.decoded_batch.clear();
                state.emit_decoded(shared, generation);
                return true;
            }
            let Some(dec) = &mut state.video_decoder else {
                shared.set_error(generation, MediaDecodeError::DecodeFailed(
                    "video packet received before configure_video".into(),
                ));
                return true;
            };
            let pts_100ns = pkt.pts_ns / 100;
            state.video_generation = generation;
            let packet = PacketTime { pts_ns: pkt.pts_ns, duration_ns: pkt.duration_ns };
            let replaced = state.pts_lookup.insert(pts_100ns, packet);
            state.last_video_dts = pkt.dts_ns;
            if let Some(surface) = &mut state.surface {
                if let Some(packet) = replaced { surface.skipped(packet.pts_ns); }
                surface.submitted(pkt.pts_ns);
            }
            state.decoded_batch.clear();
            let converted = if state.video_nal_length_size > 0
                && matches!(state.video_codec, Some(VideoCodecKind::H264 | VideoCodecKind::Hevc))
            {
                avcc_to_annex_b(&pkt.bytes, usize::from(state.video_nal_length_size))
            } else {
                None
            };
            let payload = converted.as_deref().unwrap_or(&pkt.bytes);
            match dec.push_packet_into(payload, pts_100ns, &mut state.decoded_batch) {
                // Only a picture shows that the key frame decodes.
                Ok(()) => {
                    state.video_resync.awaiting_key = false;
                    if pkt.is_keyframe && dec.settles_earlier(payload) {
                        let surface = &mut state.surface;
                        forget_lost(&mut state.pts_lookup, pts_100ns, &state.decoded_batch, |packet| {
                            if let Some(surface) = surface { surface.skipped(packet.pts_ns); }
                        });
                    }
                }
                Err(e) => {
                    state.pts_lookup.remove(&pts_100ns);
                    if let Some(surface) = &mut state.surface {
                        surface.skipped(pkt.pts_ns);
                    }
                    state.fail_video(shared, pkt.is_keyframe, &e);
                }
            }
            state.emit_decoded(shared, generation);
        }
        WorkerCmd::PushAudio { pkt, generation, weight } => {
            shared.audio_input_weight.fetch_sub(weight, Ordering::AcqRel);
            if generation != shared.current_generation.load(Ordering::Acquire) {
                return true;
            }
            let Some(dec) = &mut state.audio_decoder else {
                shared.set_error(generation, MediaDecodeError::DecodeFailed(
                    "audio packet received before configure_audio".into(),
                ));
                return true;
            };
            state.audio_generation = generation;
            match dec.decode_packet(&pkt, &mut state.pcm_scratch) {
                Ok(start_pts_ns) => state.queue_pcm(shared, generation, start_pts_ns, false),
                Err(e) => shared.set_error(generation, e),
            }
        }
        WorkerCmd::EndVideo { generation, epoch, serial } => {
            if generation != shared.current_generation.load(Ordering::Acquire) || epoch != state.follow_surface(shared) {
                return true;
            }
            if !state.finish_video(shared) || epoch != state.follow_surface(shared) {
                return true;
            }
            if state.surface.is_some() {
                state.surface_end = Some(generation);
                state.publish_surface(shared);
            }
            shared.video_eos_serial.store(serial, Ordering::Release);
            shared.notify();
        }
        WorkerCmd::EndAudio { generation } => {
            if generation != shared.current_generation.load(Ordering::Acquire) {
                return true;
            }
            state.finish_audio(shared, generation, true);
        }
        WorkerCmd::Flush { generation } => {
            if generation != shared.current_generation.load(Ordering::Acquire) { return true; }
            if let Some(surface) = &mut state.surface {
                surface.clear();
                shared.surface_held.store(0, Ordering::Release);
                state.retire_video();
            } else {
                state.pts_lookup.clear();
                state.decoded_batch.clear();
                if let Some(codec) = state.video_codec {
                    if let Err(e) = state.open_video(codec) {
                        shared.set_error(generation, e);
                    }
                }
            }
            state.next_audio_pts_ns = shared.seek_target_pts_ns.load(Ordering::Acquire);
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

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::audio_mixer::RING_FRAMES;
    use crate::feeder::REORDER_DEPTH;
    use makepad_web_types::media::{AudioCodecKind, VideoSurfaceSink};

    // Hold the worker's inbox so a page turn has deterministic backpressure.
    fn held_video_input() -> (HostDecoderSession, Receiver<WorkerCmd>, Arc<AtomicUsize>) {
        let wakes = Arc::new(AtomicUsize::new(0));
        let wake = wakes.clone();
        let mut session = HostDecoderSession::new(
            VideoHandle(1), Arc::new(BrowserAudioMixer::new()),
            Arc::new(move || { wake.fetch_add(1, Ordering::Relaxed); }), HostMediaOptions::default(),
        ).unwrap();
        let (tx, rx) = mpsc::channel();
        session.tx = Some(tx);
        (session, rx, wakes)
    }

    fn video_packet(i: i64, size: usize) -> EncodedVideoPacket {
        let pts_ns = i * 1_000_000_000 / 24;
        EncodedVideoPacket {
            pts_ns, dts_ns: pts_ns, duration_ns: 41_666_667, is_keyframe: i == 0,
            config_gen: 1, bytes: vec![0; size],
        }
    }

    /// A decoder that fails the packets at the times its log lists and gives the picture of every
    /// other packet at once. A `late` packet fails after its push returned, as an asynchronous
    /// platform decoder does.
    #[derive(Default)]
    struct FaultLog {
        failing: Vec<i64>,
        late: Vec<i64>,
        fault: bool,
        pushed: Vec<i64>,
    }

    impl FaultLog {
        fn report(&mut self) -> Result<(), VideoFileError> {
            if std::mem::take(&mut self.fault) { Err(VideoFileError::new("late fault")) } else { Ok(()) }
        }
    }

    struct FaultyDecoder(Arc<std::sync::Mutex<FaultLog>>);

    impl PictureDecoder for FaultyDecoder {
        fn push_packet_into(&mut self, _: &[u8], pts_100ns: i64, out: &mut Vec<DecodedFrame>) -> Result<(), VideoFileError> {
            let mut log = self.0.lock().unwrap();
            log.pushed.push(pts_100ns);
            if log.failing.contains(&pts_100ns) {
                return Err(VideoFileError::new("hardware fault"));
            }
            if log.late.contains(&pts_100ns) {
                log.fault = true;
                return Ok(());
            }
            out.push(DecodedFrame {
                pts_100ns, width: 2, height: 2, nv12: vec![0; 6], gpu: None, color: unmap_video_color(VideoColorSpace::BT709),
            });
            Ok(())
        }
        fn ready_into(&mut self, _: &mut Vec<DecodedFrame>) -> Result<(), VideoFileError> { self.0.lock().unwrap().report() }
        fn flush_into(&mut self, _: &mut Vec<DecodedFrame>) -> Result<(), VideoFileError> { self.0.lock().unwrap().report() }
        fn recycle(&mut self, _: Vec<u8>) {}
        fn allocated_buffers(&self) -> u64 { 0 }
    }

    /// The same fault costs the same when the decoder reports it after the push: to a poll for
    /// finished pictures, or at the end of the stream.
    #[test]
    fn a_fault_reported_after_the_push_resyncs_at_the_next_key_frame() {
        let packet = |i: i64| EncodedVideoPacket { is_keyframe: i % 6 == 0, ..video_packet(i, 16) };
        let at = |i: i64| packet(i).pts_ns / 100;
        let play = |late: &[i64], packets: std::ops::Range<i64>| {
            let (mut session, rx, _) = held_video_input();
            let generation = session.audio_clock().unwrap().generation + 1;
            session.flush(generation, 0);
            let log = Arc::new(std::sync::Mutex::new(FaultLog { late: late.iter().map(|&i| at(i)).collect(), ..FaultLog::default() }));
            let mut state = WorkerState::new(HostMediaOptions::default());
            state.video_decoder = Some(Box::new(FaultyDecoder(log.clone())));
            for i in packets {
                session.push_video(packet(i)).unwrap();
                for cmd in rx.try_iter() { assert!(handle_cmd(cmd, &mut state, &session.shared, &CloseRequest::default())); }
                if late.last() != Some(&i) || late.len() > 1 { state.collect_ready(&session.shared); }
            }
            let ended = state.finish_video(&session.shared);
            let mut frames = Vec::new();
            let error = session.poll_video_frames(&mut frames).err();
            let shown: Vec<_> = frames.iter().map(|f| f.pts_ns * 24 / 1_000_000_000).collect();
            assert!(state.pts_lookup.is_empty(), "nothing waits for a picture the decoder lost");
            (shown, ended, error)
        };
        let index = |i: &[i64]| i.iter().map(|&i| packet(i).pts_ns * 24 / 1_000_000_000).collect::<Vec<_>>();
        assert_eq!(play(&[2, 9], 0..14), (index(&[0, 1, 6, 7, 8, 12, 13]), true, None));
        assert_eq!(play(&[3], 0..4), (index(&[0, 1, 2]), true, None), "the last picture is lost, the end still comes");
        // Key frames that only fail late are as final as those refused at once.
        let (shown, _, error) = play(&[0, 6, 12, 18], 0..19);
        assert!(shown.is_empty() && matches!(error, Some(MediaDecodeError::DecodeFailed(_))), "{shown:?} {error:?}");
        let (shown, _, error) = play(&[0], 0..1);
        assert!(shown.is_empty() && error.is_some(), "a stream without a single picture reports why");
    }

    /// A packet the decoder fails costs the pictures that predict from it, not the playback: the
    /// worker goes on at the next key frame and reports nothing. Key frames that keep failing end it.
    #[test]
    fn a_failed_video_packet_resyncs_at_the_next_key_frame() {
        fn feed(session: &mut HostDecoderSession, rx: &Receiver<WorkerCmd>, state: &mut WorkerState, packets: impl Iterator<Item = EncodedVideoPacket>) {
            for packet in packets {
                session.push_video(packet).unwrap();
                for cmd in rx.try_iter() {
                    assert!(handle_cmd(cmd, state, &session.shared, &CloseRequest::default()));
                }
            }
        }
        let (mut session, rx, _) = held_video_input();
        let generation = session.audio_clock().unwrap().generation + 1;
        session.flush(generation, 0);
        let packet = |i: i64| EncodedVideoPacket { is_keyframe: i % 6 == 0, ..video_packet(i, 16) };
        let at = |i: i64| packet(i).pts_ns / 100;
        let log = Arc::new(std::sync::Mutex::new(FaultLog { failing: [2, 12, 18, 24].map(at).to_vec(), ..FaultLog::default() }));
        let mut state = WorkerState::new(HostMediaOptions::default());
        state.video_decoder = Some(Box::new(FaultyDecoder(log.clone())));

        feed(&mut session, &rx, &mut state, (0..12).map(packet));
        let mut frames = Vec::new();
        session.poll_video_frames(&mut frames).unwrap();
        assert_eq!(frames.iter().map(|f| f.pts_ns).collect::<Vec<_>>(), [0, 1, 6, 7, 8, 9, 10, 11].map(|i| packet(i).pts_ns));
        assert_eq!(log.lock().unwrap().pushed, [0, 1, 2, 6, 7, 8, 9, 10, 11].map(at), "what predicts from the failed packet never reaches the decoder");

        feed(&mut session, &rx, &mut state, (12..=24).map(packet));
        assert_eq!(log.lock().unwrap().pushed[9..], [12, 18, 24].map(at), "each key frame gets its try");
        assert!(matches!(session.take_error(), Some(MediaDecodeError::DecodeFailed(e)) if e.contains("hardware fault")));
    }

    #[test]
    fn buffered_seek_feeds_a_long_preroll_in_one_page_turn() {
        let (mut session, rx, wakes) = held_video_input();
        let generation = session.audio_clock().unwrap().generation + 1;
        let target = 4_800_000_000;
        session.flush(generation, target);
        // Nearly five seconds from a keyframe to the first displayable picture.
        for i in 0..=115 {
            assert!(session.wants_video_input(), "packet {i} requires another page turn");
            session.push_video(video_packet(i, if i == 0 { 65536 } else { 4096 })).unwrap();
        }
        assert!(!session.wants_video_input(), "the covering picture takes a normal slot");
        let mut state = WorkerState::new(HostMediaOptions::default());
        for cmd in rx.try_iter() {
            let WorkerCmd::PushVideo { pkt, generation, weight, .. } = cmd else { continue };
            assert!(session.shared.begin_video_packet(generation, pkt.pts_ns, weight));
            let pts = pkt.pts_ns / 100;
            state.pts_lookup.insert(pts, PacketTime { pts_ns: pkt.pts_ns, duration_ns: pkt.duration_ns });
            state.decoded_batch.push(DecodedFrame {
                pts_100ns: pts, width: 2, height: 2, nv12: vec![0; 6], gpu: None,
                color: unmap_video_color(VideoColorSpace::BT709),
            });
            state.emit_decoded(&session.shared, generation);
        }
        let mut frames = Vec::new();
        session.poll_video_frames(&mut frames).unwrap();
        assert_eq!(frames.len(), 1);
        assert!(frames[0].pts_ns <= target && frames[0].pts_ns + frames[0].duration_ns > target);
        assert_eq!(wakes.load(Ordering::Relaxed), 2, "one refill and one picture");
        assert_eq!(session.shared.video_input_weight.load(Ordering::Acquire), 0);
    }

    #[test]
    fn seek_discards_old_decode_errors_and_preserves_a_new_failure() {
        let (mut session, _rx, wakes) = held_video_input();
        let old = session.audio_clock().unwrap().generation;
        let failure = |text: &str| MediaDecodeError::DecodeFailed(text.into());
        session.shared.set_error(old, failure("before seek"));
        session.flush(old + 1, 0);
        assert!(session.take_error().is_none());
        session.shared.set_error(old, failure("late decode"));
        assert_eq!(wakes.load(Ordering::Relaxed), 1, "late failure does not wake the page");

        // The worker had checked the generation when the page flushed. Its
        // pending write cannot replace or mask the new decoder's first error.
        session.shared.errors.with(|tx| assert!(tx.push((old, failure("racing seek"))).is_ok()));
        session.shared.set_error(old + 1, failure("current playback"));
        assert!(matches!(session.take_error(), Some(MediaDecodeError::DecodeFailed(s)) if s == "current playback"));
        assert!(session.take_error().is_none());
    }

    #[test]
    fn backward_seek_refills_when_stale_input_drains() {
        // Full packets and a partial charge crossing the refill threshold.
        for (size, target, count) in [(4096, 0, VIDEO_INPUT_BOUND), (13 * 1024, 20_000_000_000, 79)] {
            let (mut session, rx, wakes) = held_video_input();
            let generation = session.audio_clock().unwrap().generation + 1;
            session.flush(generation, target);
            for i in 0..count {
                assert!(session.wants_video_input());
                session.push_video(video_packet(240 + i as i64, size)).unwrap();
            }
            assert!(!session.wants_video_input());
            session.flush(generation + 1, 0);
            let mut state = WorkerState::new(HostMediaOptions::default());
            for cmd in rx.try_iter() {
                assert!(handle_cmd(cmd, &mut state, &session.shared, &session.close_req));
            }
            assert!(session.wants_video_input());
            assert_eq!(session.shared.video_input_weight.load(Ordering::Acquire), 0);
            assert_eq!(wakes.load(Ordering::Relaxed), 1, "old input blocked the new seek, now it needs a refill");
            let mut frames = Vec::new();
            session.poll_video_frames(&mut frames).unwrap();
            assert!(frames.is_empty());
        }
    }

    #[test]
    fn seek_keeps_full_slots_for_large_packets_and_possible_previews() {
        let mut unknown = video_packet(0, 100);
        unknown.duration_ns = 0;
        let boundary = video_packet(23, 100);
        let target = boundary.pts_ns + boundary.duration_ns;
        for packet in [video_packet(0, 256 * 1024), unknown, boundary, video_packet(26, 100)] {
            let (mut session, _rx, _) = held_video_input();
            session.flush(session.audio_clock().unwrap().generation + 1, target);
            for _ in 0..VIDEO_INPUT_BOUND {
                assert!(session.wants_video_input());
                session.push_video(packet.clone()).unwrap();
            }
            assert!(!session.wants_video_input(), "packet at {} ns", packet.pts_ns);
        }
    }

    #[test]
    fn decoder_tap_keeps_normal_delivery_and_flush_drops_all_queued_leases() {
        let (mut decoder, _rx, _) = held_video_input();
        let generation = decoder.audio_clock().unwrap().generation;
        let source = AiMediaSource {
            context_id: 1, tab_id: 2, frame_id: 3, doc_incarnation: 4, source_gen: generation,
            private_sign_in: false, protected_eme: false, cors_tainted: false, origin: "https://video.test".into(),
        };
        let gate = AiTapGate::new(makepad_web_types::ai::TapLeaseStamp {
            capability_id: 1, context_id: 1, tab_id: 2, frame_id: 3, doc_incarnation: 4, source_gen: generation,
            origin: source.origin.clone(), grant_expiry_ms: u64::MAX,
        });
        let (mut audio, mut video) = decoder.attach_ai_taps(gate.clone(), &source, 0).unwrap();
        let pixels = Arc::new(vec![128; 6]);
        for i in 0..5 {
            decoder.shared.publish_frame(generation, VideoFrameSurface {
                frame_id: i, pts_ns: i as i64, duration_ns: 1, width: 2, height: 2,
                orientation: Default::default(), layout: VideoPixelLayout::CpuNv12, color: Default::default(),
                backing: VideoFrameBacking::CpuBytes(pixels.clone()), lease: None,
            });
            if i < 4 { assert_eq!(video.try_recv().unwrap().frame.frame_id, i); }
        }
        let mut frames = Vec::new();
        decoder.poll_video_frames(&mut frames).unwrap();
        assert_eq!(frames.len(), 5);
        drop(frames);
        assert_eq!(Arc::strong_count(&pixels), 2);
        decoder.flush(generation + 1, 0);
        assert_eq!(Arc::strong_count(&pixels), 1);
        assert!(!gate.is_live());
        assert!(audio.try_recv().is_none() && video.try_recv().is_none());
    }

    #[test]
    fn delayed_poll_keeps_the_earliest_picture_and_coalesces_wakes() {
        let (mut session, rx, wakes) = held_video_input();
        session.end_video_input();
        let Ok(WorkerCmd::EndVideo { generation, serial, .. }) = rx.try_recv() else { panic!("an end was sent") };
        // A final reordered decoder batch can cross the output watermark.
        let batch = 5 * VIDEO_OUTPUT_WATERMARK + 1;
        for i in (0..batch).rev() {
            session.shared.publish_frame(generation, VideoFrameSurface {
                frame_id: next_frame_id(), pts_ns: i as i64 * 40_000_000, duration_ns: 40_000_000,
                width: 2, height: 2, orientation: Default::default(), layout: VideoPixelLayout::CpuNv12,
                color: VideoColorSpace::BT709, backing: VideoFrameBacking::CpuBytes(Arc::new(vec![0; 6])),
                lease: None,
            });
        }
        assert!(!session.wants_video_input());
        assert_eq!(wakes.load(Ordering::Relaxed), 1);
        // The worker can finish between the page's poll and its end-of-stream check.
        session.shared.video_eos_serial.store(serial, Ordering::Release);
        assert!(!session.video_eos_reached(), "the page still has pictures to drain");
        let mut frames = Vec::new();
        session.poll_video_frames(&mut frames).unwrap();
        assert!(session.video_eos_reached());
        assert_eq!(frames.len(), batch);
        for (i, frame) in frames.iter().enumerate() {
            assert_eq!(frame.pts_ns, i as i64 * 40_000_000);
        }
        assert_eq!(frames[0].pts_ns, 0);
        assert!(session.wants_video_input());
        session.shared.publish_frame(generation, frames[0].clone());
        assert_eq!(wakes.load(Ordering::Relaxed), 2);
        session.flush(generation + 1, 0);
        session.shared.publish_frame(generation, frames[1].clone());
        frames.clear();
        session.poll_video_frames(&mut frames).unwrap();
        assert!(frames.is_empty());
        assert!(session.wants_video_input());
    }

    fn pcm_session() -> (HostDecoderSession, Arc<BrowserAudioMixer>, Receiver<()>) {
        let mixer = Arc::new(BrowserAudioMixer::new());
        let (tx, rx) = mpsc::channel();
        let mut session = HostDecoderSession::new(
            VideoHandle(1), mixer.clone(), Arc::new(move || { let _ = tx.send(()); }),
            HostMediaOptions::default(),
        ).unwrap();
        session.configure_audio(AudioCodecConfig {
            codec: AudioCodecKind::Pcm, sample_rate: MIXER_SAMPLE_RATE, channels: 2,
            pre_skip_frames: 0, output_gain_q8: 0, extra_data: Vec::new(),
        }, 1).unwrap();
        (session, mixer, rx)
    }

    fn pcm_packet(pts_ns: i64, frames: usize) -> EncodedAudioPacket {
        EncodedAudioPacket {
            pts_ns, duration_ns: frames as i64 * 1_000_000_000 / i64::from(MIXER_SAMPLE_RATE),
            discard_padding_ns: 0, config_gen: 1, bytes: [0, 64, 0, 64].repeat(frames),
        }
    }

    #[test]
    fn buffered_audio_follows_the_mixer_without_a_page_turn() {
        struct Audio {
            at: AtomicUsize,
            ready: Sender<usize>,
        }
        impl PacketReader<EncodedAudioPacket> for Audio {
            fn next_packet(&self) -> Option<EncodedAudioPacket> {
                let i = self.at.fetch_add(1, Ordering::Relaxed);
                self.ready.send(i).unwrap();
                (i < 4).then(|| pcm_packet(i as i64 * RING_FRAMES as i64 * 1_000_000_000 / 48_000, RING_FRAMES))
            }
        }

        let (mut session, mixer, _) = pcm_session();
        let generation = session.audio_clock().unwrap().generation;
        let (ready, rx) = mpsc::channel();
        let reader = Arc::new(Audio { at: AtomicUsize::new(1), ready });
        let weak = Arc::downgrade(&reader);
        assert!(!session.read_buffered(BufferedInput::Audio(weak.clone())).unwrap());
        let _display = session.video_surface(surface_stamp(generation), SinkClockMode::Audio { rate: 1.0 }).unwrap();
        session.set_playback_state(true, 1.0, false, 1.0);
        session.push_audio(pcm_packet(0, RING_FRAMES)).unwrap();
        assert!(session.read_buffered(BufferedInput::Audio(weak)).unwrap());
        let mut left = vec![0.; RING_FRAMES];
        let mut right = left.clone();
        for i in 1..=4 {
            // The next pull means all of the preceding packet reached the ring.
            assert_eq!(rx.recv_timeout(Duration::from_millis(500)).unwrap(), i);
            assert!(rx.try_recv().is_err());
            assert_eq!(session.shared.audio_input_weight.load(Ordering::Acquire), 0);
            mixer.render(48_000.0, i as u64, &mut left, &mut right);
            assert!(left.iter().all(|&v| v == 0.5));
            let expected = (i * RING_FRAMES - 1) as i64 * 1_000_000_000 / 48_000;
            assert!(session.audio_clock().unwrap().played_pts_ns.abs_diff(expected) <= 1);
            // Return display credit now instead of waiting for the wall clock.
            session.send(WorkerCmd::Credit).unwrap();
        }
        assert!(session.take_error().is_none());
    }

    #[test]
    fn paused_audio_overflow_does_not_block_video_or_lose_the_tail() {
        let (mut session, mixer, wakes) = pcm_session();
        assert!(session.wants_audio_input());
        session.push_audio(pcm_packet(0, RING_FRAMES + 96)).unwrap();
        session.end_audio_input();
        session.end_video_input();
        wakes.recv_timeout(Duration::from_millis(500)).expect("video should finish while audio is paused");
        assert!(session.video_eos_reached());
        assert!(!session.wants_audio_input());
        session.set_playback_state(true, 1.0, false, 1.0);
        mixer.render(48_000.0, 0, &mut vec![0.; RING_FRAMES], &mut vec![0.; RING_FRAMES]);
        assert!(!session.audio_clock().unwrap().drained_eos);
        wakes.recv_timeout(Duration::from_millis(500)).expect("audio tail");
        let mut left = [0.; 96];
        mixer.render(48_000.0, 1, &mut left, &mut [0.; 96]);
        assert_eq!(left, [0.5; 96]);
        let clock = session.audio_clock().unwrap();
        assert!(clock.drained_eos);
        assert_eq!(clock.played_pts_ns, (RING_FRAMES as i64 + 95) * 1_000_000_000 / 48_000);
    }

    #[test]
    fn seeking_during_audio_overflow_discards_deferred_packets_and_eos() {
        let (mut session, mixer, wakes) = pcm_session();
        session.push_audio(pcm_packet(0, RING_FRAMES + 96)).unwrap();
        session.push_audio(pcm_packet(700_000_000, 480)).unwrap();
        session.end_audio_input();
        session.end_video_input();
        wakes.recv_timeout(Duration::from_millis(500)).expect("video complete");
        assert!(session.video_eos_reached());
        let generation = session.audio_clock().unwrap().generation + 1;
        session.flush(generation, 1_000_000_000);
        assert!(!session.video_eos_reached());
        mixer.render(48_000.0, 0, &mut [0.; 1], &mut [0.; 1]);
        assert!(session.wants_audio_input());
        session.push_audio(pcm_packet(1_000_000_000, 240)).unwrap();
        session.end_video_input();
        wakes.recv_timeout(Duration::from_millis(500)).expect("video after seek");
        assert!(session.video_eos_reached());
        assert_eq!(session.audio_clock().unwrap().buffered_frames, 240);
        session.set_playback_state(true, 1.0, false, 1.0);
        mixer.render(48_000.0, 1, &mut [0.; 240], &mut [0.; 240]);
        let clock = session.audio_clock().unwrap();
        assert!(!clock.drained_eos);
        assert_eq!(clock.played_pts_ns, 1_000_000_000 + 239 * 1_000_000_000_i64 / 48_000);
    }

    #[test]
    fn more_video_withdraws_a_finished_end() {
        let (mut session, rx, _) = held_video_input();
        session.end_video_input();
        let Ok(WorkerCmd::EndVideo { serial, .. }) = rx.try_recv() else { panic!("an end was sent") };
        session.shared.video_eos_serial.store(serial, Ordering::Release);
        assert!(session.video_eos_reached());
        session.push_video(video_packet(0, 16)).unwrap();
        assert!(!session.video_eos_reached());
        // The first end finishing again says nothing about the second.
        session.end_video_input();
        assert!(!session.video_eos_reached());
    }

    #[test]
    fn seek_discards_pre_target_pcm_in_the_covering_packet() {
        let (mut session, mixer, wakes) = pcm_session();
        let generation = session.audio_clock().unwrap().generation + 1;
        session.flush(generation, 5_000_000);
        session.push_audio(pcm_packet(0, 480)).unwrap();
        session.end_audio_input();
        wakes.recv_timeout(Duration::from_millis(500)).expect("audio ready");
        assert_eq!(session.audio_clock().unwrap().buffered_frames, 240);
        session.set_playback_state(true, 1.0, false, 1.0);
        mixer.render(48_000.0, 0, &mut [0.; 1], &mut [0.; 1]);
        assert_eq!(session.audio_clock().unwrap().played_pts_ns, 5_000_000);
    }

    #[test]
    fn closing_does_not_wait_for_the_worker_and_keeps_its_voice_slot() {
        let mixer = Arc::new(BrowserAudioMixer::new());
        let (entered_tx, entered) = mpsc::channel();
        let (release, gate) = mpsc::channel::<()>();
        let gate = std::sync::Mutex::new(gate);
        let mut session = HostDecoderSession::new(
            VideoHandle(1), mixer.clone(),
            Arc::new(move || { let _ = entered_tx.send(()); let _ = gate.lock().unwrap().recv(); }),
            HostMediaOptions::default(),
        ).unwrap();
        let voice = Arc::clone(session.voice_handle.as_ref().unwrap().voice());
        session.set_playback_state(true, 1.0, false, 1.0);
        session.end_video_input();
        entered.recv_timeout(Duration::from_secs(5)).expect("the worker is inside the page's wake");
        session.close();
        assert!(!voice.is_playing(), "silent at once");
        assert!(session.audio_clock().is_none());
        assert_eq!(session.push_audio(pcm_packet(0, 1)), Err(MediaDecodeError::Closed));
        let other = mixer.allocate_voice().unwrap();
        assert!(!Arc::ptr_eq(other.voice(), &voice), "the worker can still write to its ring");
        release.send(()).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !mixer.allocate_voice().is_some_and(|next| Arc::ptr_eq(next.voice(), &voice)) {
            assert!(std::time::Instant::now() < deadline, "the slot was never freed");
            thread::sleep(Duration::from_millis(1));
        }
        assert!(entered.try_recv().is_err(), "a closed session wakes nobody");
    }

    #[test]
    fn a_new_audio_configuration_takes_over_where_the_old_one_ends() {
        for generation in [2, 3] {
            let (mut session, mixer, wakes) = pcm_session();
            let config = |sample_rate| AudioCodecConfig {
                codec: AudioCodecKind::Pcm, sample_rate, channels: 2, pre_skip_frames: 0, output_gain_q8: 0, extra_data: Vec::new(),
            };
            // 10 ms at 44.1 kHz, whose last frame only plays once something follows it.
            session.configure_audio(config(44_100), 2).unwrap();
            session.push_audio(pcm_packet(0, 441)).unwrap();
            session.configure_audio(config(48_000), generation).unwrap();
            session.push_audio(pcm_packet(10_000_000, 480)).unwrap();
            session.end_audio_input();
            wakes.recv_timeout(Duration::from_secs(5)).expect("audio ready");
            assert_eq!(session.audio_clock().unwrap().buffered_frames, 960);
            session.set_playback_state(true, 1.0, false, 1.0);
            let mut left = [0.; 960];
            mixer.render(48_000.0, 1, &mut left, &mut [0.; 960]);
            assert_eq!(left, [0.5; 960], "no gap and no click");
            assert!(session.audio_clock().unwrap().drained_eos);
            // More audio after the end, without a seek, is played too.
            session.push_audio(pcm_packet(20_000_000, 96)).unwrap();
            session.end_video_input();
            wakes.recv_timeout(Duration::from_secs(5)).expect("the worker has passed the packet");
            let clock = session.audio_clock().unwrap();
            assert_eq!((clock.buffered_frames, clock.drained_eos), (96, false));
        }
    }

    #[test]
    fn errors_reach_the_page_once_and_the_next_stream_still_plays() {
        let (mut session, _mixer, wakes) = pcm_session();
        let surround = AudioCodecConfig {
            codec: AudioCodecKind::Opus, sample_rate: 48_000, channels: 6, pre_skip_frames: 312, output_gain_q8: 0,
            // A `dOps` payload: six channels in four streams, two of them stereo.
            extra_data: vec![0, 6, 1, 56, 0, 0, 187, 128, 0, 0, 1, 4, 2, 0, 4, 1, 2, 3, 5],
        };
        session.configure_audio(surround, 2).unwrap();
        wakes.recv_timeout(Duration::from_secs(5)).expect("configuration refused");
        let mut frames = Vec::new();
        assert!(matches!(session.poll_video_frames(&mut frames), Err(MediaDecodeError::UnsupportedCodec(_))));
        assert_eq!(session.poll_video_frames(&mut frames), Ok(()));
        // The packets of the refused stream do not go to the decoder before it.
        session.push_audio(pcm_packet(0, 480)).unwrap();
        wakes.recv_timeout(Duration::from_secs(5)).expect("packet refused");
        assert!(matches!(session.poll_video_frames(&mut frames), Err(MediaDecodeError::DecodeFailed(_))));
        assert_eq!(session.audio_clock().unwrap().buffered_frames, 0);
        session.configure_audio(AudioCodecConfig {
            codec: AudioCodecKind::Pcm, sample_rate: 48_000, channels: 2, pre_skip_frames: 0, output_gain_q8: 0, extra_data: Vec::new(),
        }, 3).unwrap();
        session.push_audio(pcm_packet(0, 480)).unwrap();
        session.end_audio_input();
        wakes.recv_timeout(Duration::from_secs(5)).expect("audio ready");
        assert_eq!(session.poll_video_frames(&mut frames), Ok(()));
        assert_eq!(session.audio_clock().unwrap().buffered_frames, 480);
    }

    #[test]
    fn length_prefixed_units_become_annex_b() {
        let start = [0, 0, 0, 1];
        let annex_b = |units: &[&[u8]]| units.iter().flat_map(|u| [&start[..], *u].concat()).collect::<Vec<u8>>();
        assert_eq!(avcc_to_annex_b(&[0, 0, 0, 2, 9, 16, 0, 0, 0, 3, 101, 1, 2], 4), Some(annex_b(&[&[9, 16], &[101, 1, 2]])));
        assert_eq!(avcc_to_annex_b(&[0, 2, 9, 16, 0, 1, 101], 2), Some(annex_b(&[&[9, 16], &[101]])));
        assert_eq!(avcc_to_annex_b(&[0, 0, 0, 0, 0, 0, 0, 2, 101, 1], 4), Some(annex_b(&[&[101, 1]])), "empty units are padding");
        // A unit of 256 to 511 bytes looks like a three-byte start code.
        let long = [&[0, 0, 1, 4][..], &[101; 260]].concat();
        assert_eq!(avcc_to_annex_b(&long, 4), Some(annex_b(&[&[101; 260]])));
        for data in [&[][..], &[0, 0, 0, 1, 101, 1], &[0, 0, 0, 9, 101], &[0, 0, 0, 1], &[0, 0, 0, 0], &[0, 0, 0, 2, 9, 16, 0]] {
            assert_eq!(avcc_to_annex_b(data, 4), None, "{data:?}");
        }
        assert_eq!(avcc_to_annex_b(&[1, 101], 0), None);
        assert_eq!(avcc_to_annex_b(&[1, 101], 5), None);
    }

    const MS: i64 = 1_000_000;

    /// Six 40 ms packets in decode order (I P B P B P) from `first_ms` on.
    fn reordered(first_ms: i64) -> impl Iterator<Item = EncodedVideoPacket> {
        [(0, -1), (2, 0), (1, 1), (4, 2), (3, 3), (5, 4)].into_iter().map(move |(shown, decoded)| EncodedVideoPacket {
            pts_ns: (first_ms + shown * 40) * MS, dts_ns: (first_ms + decoded * 40) * MS, duration_ns: 40 * MS,
            is_keyframe: shown == 0, config_gen: 1, bytes: vec![0; 16],
        })
    }

    /// Runs what the page sent, then looks at the decoder twice: it gives pictures on a later look.
    fn work(rx: &Receiver<WorkerCmd>, state: &mut WorkerState, shared: &SharedSessionState) {
        for cmd in rx.try_iter() {
            assert!(handle_cmd(cmd, state, shared, &CloseRequest::default()));
        }
        for _ in 0..2 {
            state.collect_ready(shared);
        }
    }

    fn delayed_worker() -> WorkerState {
        let mut state = WorkerState::new(HostMediaOptions::default());
        state.video_config_gen = 1;
        state.video_decoder = Some(Box::new(crate::stream_playback::tests::LateDecoder::default()));
        state
    }

    /// A decoder that puts its pictures in order within the push, as the one of MakepadOS does: it gives
    /// the earliest once `depth` more wait. A packet of ones is an IDR that drops those still waiting.
    pub(crate) struct OrderingDecoder { pub waiting: Vec<i64>, pub depth: usize }

    impl OrderingDecoder {
        fn give(&mut self, depth: usize, out: &mut Vec<DecodedFrame>) {
            self.waiting.sort_unstable();
            let ready = self.waiting.len().saturating_sub(depth);
            out.extend(self.waiting.drain(..ready).map(|pts_100ns| DecodedFrame {
                pts_100ns, width: 2, height: 2, nv12: vec![0; 6], gpu: None, color: unmap_video_color(VideoColorSpace::BT709),
            }));
        }
    }

    impl PictureDecoder for OrderingDecoder {
        fn push_packet_into(&mut self, annex_b: &[u8], pts_100ns: i64, out: &mut Vec<DecodedFrame>) -> Result<(), VideoFileError> {
            if annex_b.first() == Some(&1) { self.waiting.clear(); }
            self.waiting.push(pts_100ns);
            self.give(self.depth, out);
            Ok(())
        }
        fn settles_earlier(&self, annex_b: &[u8]) -> bool { annex_b.first() == Some(&1) }
        fn ready_into(&mut self, _: &mut Vec<DecodedFrame>) -> Result<(), VideoFileError> { Ok(()) }
        fn flush_into(&mut self, out: &mut Vec<DecodedFrame>) -> Result<(), VideoFileError> {
            self.give(0, out);
            Ok(())
        }
        fn recycle(&mut self, _: Vec<u8>) {}
        fn allocated_buffers(&self) -> u64 { 0 }
    }

    fn ordering_worker(depth: usize) -> WorkerState {
        let mut state = delayed_worker();
        state.video_decoder = Some(Box::new(OrderingDecoder { waiting: Vec::new(), depth }));
        state
    }

    /// A decoder on its own threads may finish a key frame before the pictures ahead of it, which keep
    /// their place and their duration.
    #[test]
    fn a_key_frame_that_finishes_first_forgets_no_earlier_picture() {
        struct Eager(Vec<i64>);
        impl PictureDecoder for Eager {
            fn push_packet_into(&mut self, _: &[u8], pts_100ns: i64, _: &mut Vec<DecodedFrame>) -> Result<(), VideoFileError> {
                self.0.push(pts_100ns);
                Ok(())
            }
            fn ready_into(&mut self, out: &mut Vec<DecodedFrame>) -> Result<(), VideoFileError> {
                out.extend(self.0.pop().map(|pts_100ns| DecodedFrame {
                    pts_100ns, width: 2, height: 2, nv12: vec![0; 6], gpu: None, color: unmap_video_color(VideoColorSpace::BT709),
                }));
                Ok(())
            }
            fn flush_into(&mut self, _: &mut Vec<DecodedFrame>) -> Result<(), VideoFileError> { Ok(()) }
            fn recycle(&mut self, _: Vec<u8>) {}
            fn allocated_buffers(&self) -> u64 { 0 }
        }
        let (mut session, rx, _, _, generation) = surface_session();
        let mut state = delayed_worker();
        state.video_decoder = Some(Box::new(Eager(Vec::new())));
        let VideoSurfaceHandoff { mut source, control: _control } =
            session.video_surface(surface_stamp(generation), SinkClockMode::Host { media_ns: 0, host_ns: 0, rate: 1.0 }).unwrap();
        for i in 0..3 {
            session.push_video(EncodedVideoPacket { is_keyframe: i != 1, ..video_packet(i, 16) }).unwrap();
        }
        for cmd in rx.try_iter() { assert!(handle_cmd(cmd, &mut state, &session.shared, &CloseRequest::default())); }
        // The key frame of packet 2 comes out first.
        assert!(state.collect_ready(&session.shared));
        assert_eq!((state.pts_lookup.len(), state.surface.as_ref().unwrap().inside()), (2, 2));
        assert!(source.take_due(0, None).is_none(), "it waits for those before it");
        while state.collect_ready(&session.shared) {}
        let shown: Vec<_> = (0..3).map(|i| {
            let (_, frame) = source.take_due(video_packet(i, 0).pts_ns as u64, None).unwrap();
            (frame.pts_ns, frame.duration_ns)
        }).collect();
        assert!(shown.into_iter().eq((0..3).map(|i| (video_packet(i, 0).pts_ns, 41_666_667))));
    }

    /// The pictures an IDR drops are forgotten as it goes in: they hold nothing back.
    #[test]
    fn pictures_that_a_key_frame_drops_hold_nothing_back() {
        // The key frame after 20 pictures comes later, or at a time that one of the dropped has.
        for first in [20, 18] {
            let (mut session, rx, _, _, generation) = surface_session();
            let mut state = ordering_worker(4);
            let VideoSurfaceHandoff { mut source, control: _control } =
                session.video_surface(surface_stamp(generation), SinkClockMode::Host { media_ns: 0, host_ns: 0, rate: 1.0 }).unwrap();
            let mut shown = Vec::new();
            let packets = (0..20).map(|i| (i, i == 0, 0)).chain((0..12).map(|i| (first + i, i == 0, u8::from(i == 0))));
            for (n, (at, is_keyframe, drops)) in packets.enumerate() {
                session.push_video(EncodedVideoPacket {
                    pts_ns: at * 40 * MS, dts_ns: at * 40 * MS, duration_ns: 40 * MS, is_keyframe, config_gen: 1, bytes: vec![drops; 16],
                }).unwrap();
                work(&rx, &mut state, &session.shared);
                assert!(state.pts_lookup.len() <= 8, "packet {n}: {} inside", state.pts_lookup.len());
                while let Some((_, frame)) = source.take_due(at as u64 * 40 * MS as u64, None) { shown.push(frame.pts_ns / (40 * MS)); }
                work(&rx, &mut state, &session.shared);
            }
            assert_eq!(state.pts_lookup.len(), 4);
            let surface = state.surface.as_ref().unwrap();
            assert_eq!((surface.inside(), surface.held()), (4, 0));
            assert!(shown.iter().copied().eq((0..16).chain(first..first + 8)), "{shown:?}");
        }
    }

    /// The decoder of a stream that may use the whole picture buffer for reordering gets its packets
    /// without a wait that grows.
    #[test]
    fn a_full_reorder_buffer_does_not_slow_the_input_down() {
        let (mut session, rx, _, _, generation) = surface_session();
        let mut state = ordering_worker(REORDER_DEPTH);
        let _surface = session.video_surface(surface_stamp(generation), SinkClockMode::Live).unwrap();
        for i in 0..REORDER_DEPTH as i64 { session.push_video(video_packet(i, 16)).unwrap(); }
        work(&rx, &mut state, &session.shared);
        assert_eq!(state.surface.as_ref().unwrap().inside(), REORDER_DEPTH);
        assert!(matches!(state.video_input(Some(&WorkerCmd::EndVideo { generation, epoch: state.surface.as_ref().unwrap().epoch(), serial: 0 }),
            &session.shared, false), VideoInput::Collect(wait) if wait == Duration::from_nanos(PICTURE_POLL_FIRST_NS)));
    }

    fn surface_session() -> (HostDecoderSession, Receiver<WorkerCmd>, Arc<AtomicUsize>, WorkerState, u64) {
        let (mut session, rx, wakes) = held_video_input();
        let generation = session.audio_clock().unwrap().generation + 1;
        session.flush(generation, 0);
        (session, rx, wakes, delayed_worker(), generation)
    }

    fn surface_stamp(seek_gen: u64) -> VideoFrameStamp {
        VideoFrameStamp { placement_id: 1, load_gen: 1, seek_gen, config_gen: 1, presentation_id: 0 }
    }

    #[test]
    fn compressed_lead_covers_a_half_second_at_60_hz_at_hd_and_4k() {
        for (pixels, bytes) in [(HD_PIXELS, 32 * 1024), (3840 * 2160, 128 * 1024)] {
            let (mut session, _rx, _) = held_video_input();
            let stamp = surface_stamp(session.audio_clock().unwrap().generation);
            let _surface = session.video_surface(stamp, SinkClockMode::Live).unwrap();
            session.coded_pixels = pixels;
            let packet = EncodedVideoPacket { duration_ns: 16_666_667, ..video_packet(0, bytes) };
            let weight = session.video_input_weight(&packet);
            assert_eq!(VIDEO_INPUT_BOUND * VIDEO_SLOT_WEIGHT / weight, 32);
        }
    }

    #[test]
    fn a_large_packet_is_accepted_then_waits_for_the_worker_before_admitting_more() {
        let (mut session, rx, _) = held_video_input();
        let stamp = surface_stamp(session.audio_clock().unwrap().generation);
        let _surface = session.video_surface(stamp, SinkClockMode::Live).unwrap();
        session.configure_audio(AudioCodecConfig {
            codec: AudioCodecKind::Pcm, sample_rate: MIXER_SAMPLE_RATE, channels: 2,
            pre_skip_frames: 0, output_gain_q8: 0, extra_data: Vec::new(),
        }, 1).unwrap();
        assert!(session.wants_video_input() && session.wants_audio_input());
        session.push_video(video_packet(0, VIDEO_INPUT_BOUND * VIDEO_SLOT_WEIGHT + 1)).unwrap();
        session.push_audio(pcm_packet(0, AUDIO_LEAD_FRAMES)).unwrap();
        assert!(!session.wants_video_input() && !session.wants_audio_input());
        let mut state = delayed_worker();
        work(&rx, &mut state, &session.shared);
        assert!(session.take_error().is_none());
        assert!(session.wants_video_input() && session.wants_audio_input());
    }

    #[test]
    fn a_busy_page_leaves_compressed_video_on_the_worker_until_display_credit_returns() {
        thread::scope(|scope| {
            let (mut session, rx, _) = held_video_input();
            let generation = session.audio_clock().unwrap().generation;
            let VideoSurfaceHandoff { mut source, control } =
                session.video_surface(surface_stamp(generation), SinkClockMode::Host { media_ns: 0, host_ns: 0, rate: 1.0 }).unwrap();
            let (wake, ready) = mpsc::sync_channel(1);
            source.set_presenter_wake(Arc::new(move || { let _ = wake.try_send(()); }));
            let mut packets = 0;
            while session.wants_video_input() {
                session.push_video(video_packet(packets, 4096)).unwrap();
                packets += 1;
            }
            assert_eq!(packets, 36, "one and a half seconds of 24 Hz input");
            session.end_video_input();
            let shared = session.shared.clone();
            scope.spawn(move || drive_worker(rx, &shared, None, &CloseRequest::default(), &mut delayed_worker()));
            let deadline = std::time::Instant::now() + Duration::from_millis(900);
            // Only the display and the decoder run from the first picture to the end.
            for i in 0..packets {
                let now = (i * 1_000_000_000 / 24) as u64;
                let (stamp, frame) = loop {
                    if let Some(taken) = source.take_due(now, None) { break taken; }
                    ready.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now())).expect("display wake");
                };
                assert_eq!((stamp.presentation_id, frame.pts_ns), (i as u64, now as i64));
                if i == 0 {
                    assert!(session.shared.video_input_weight.load(Ordering::Acquire) > 0, "backlog remains compressed");
                }
                assert!(session.shared.surface_held.load(Ordering::Acquire) <= 1, "only the decoder lookahead can spill");
                source.presented(VideoPresentedMeta {
                    stamp, presented_host_ns: now, expected_display_host_ns: now, media_time_ns: frame.pts_ns,
                    width: frame.width, height: frame.height, presented_frames: 0, skipped_frames: 0, processing_ns: None, rtp: None,
                });
            }
            while !control.ended() {
                assert!(source.next_due_ns(AUDIO_LEAD_NS as u64, None).is_none());
                if !control.ended() {
                    ready.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now())).expect("end wake");
                }
            }
            assert_eq!((control.counts().presented, control.counts().skipped), (36, 0));
            assert_eq!(session.shared.video_input_weight.load(Ordering::Acquire), 0);
            session.close();
        });
    }

    struct Pictures(AtomicUsize);

    impl PacketReader<EncodedVideoPacket> for Pictures {
        fn next_packet(&self) -> Option<EncodedVideoPacket> {
            let at = self.0.fetch_add(1, Ordering::Relaxed);
            (at < 96).then(|| video_packet(at as i64, 16))
        }
    }

    #[test]
    fn a_buffered_input_boundary_releases_the_reader_before_waking_the_page() {
        let reader = Arc::new(Pictures(AtomicUsize::new(96)));
        let weak = Arc::downgrade(&reader);
        let observe = weak.clone();
        let (tx, rx) = mpsc::channel();
        let session = HostDecoderSession::new(
            VideoHandle(1), Arc::new(BrowserAudioMixer::new()),
            Arc::new(move || tx.send((observe.strong_count(), observe.weak_count())).unwrap()),
            HostMediaOptions::default(),
        ).unwrap();
        let generation = session.shared.current_generation.load(Ordering::Acquire);
        let mut slot = Some(BufferedStream::<EncodedVideoPacket> { reader: weak, generation, epoch: 1 });
        assert!(BufferedStream::pull(&mut slot, &session.shared, Some(1)).is_none());
        assert!(slot.is_none());
        assert_eq!(rx.try_recv().unwrap(), (1, 1), "only the page owns the index at the wake");
    }

    #[test]
    fn buffered_pictures_follow_display_credit_past_the_compressed_lead() {
        follow_display_credit(delayed_worker);
    }

    /// Sixty pictures within the deadline, so with no wait to speak of for a packet.
    #[test]
    fn buffered_pictures_flow_through_a_full_reorder_buffer() {
        follow_display_credit(|| ordering_worker(REORDER_DEPTH));
    }

    fn follow_display_credit(worker: fn() -> WorkerState) {
        thread::scope(|scope| {
            let (mut session, rx, _) = held_video_input();
            let generation = session.audio_clock().unwrap().generation;
            let VideoSurfaceHandoff { mut source, control } =
                session.video_surface(surface_stamp(generation), SinkClockMode::Host { media_ns: 0, host_ns: 0, rate: 1.0 }).unwrap();
            let (wake, ready) = mpsc::sync_channel(1);
            source.set_presenter_wake(Arc::new(move || { let _ = wake.try_send(()); }));
            session.push_video(video_packet(0, 16)).unwrap();
            let reader = Arc::new(Pictures(AtomicUsize::new(1)));
            let weak = Arc::downgrade(&reader);
            assert!(session.read_buffered(BufferedInput::Video(weak)).unwrap());
            let shared = session.shared.clone();
            scope.spawn(move || drive_worker(rx, &shared, None, &CloseRequest::default(), &mut worker()));
            let deadline = std::time::Instant::now() + Duration::from_millis(900);
            for i in 0..60 {
                let now = i * 1_000_000_000 / 24;
                let (stamp, frame) = loop {
                    if let Some(taken) = source.take_due(now, None) { break taken; }
                    ready.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                        .unwrap_or_else(|e| panic!("picture {i}, read {} packets: {e}", reader.0.load(Ordering::Acquire)));
                };
                assert_eq!((stamp.presentation_id, frame.pts_ns), (i, now as i64));
                source.presented(VideoPresentedMeta {
                    stamp, presented_host_ns: now, expected_display_host_ns: now, media_time_ns: frame.pts_ns,
                    width: frame.width, height: frame.height, presented_frames: 0, skipped_frames: 0, processing_ns: None, rtp: None,
                });
            }
            assert_eq!((control.counts().presented, control.counts().skipped), (60, 0));
            assert!((60..96).contains(&reader.0.load(Ordering::Acquire)));
            assert_eq!(session.shared.video_input_weight.load(Ordering::Acquire), 0);
            session.close();
        });
    }

    #[test]
    fn buffered_pictures_remain_in_the_source_while_the_display_is_full() {
        let (mut session, rx, _, mut state, generation) = surface_session();
        let VideoSurfaceHandoff { mut source, control: _control } =
            session.video_surface(surface_stamp(generation), SinkClockMode::Live).unwrap();
        for packet in reordered(0).chain(reordered(240)).take(7) { session.push_video(packet).unwrap(); }
        let reader = Arc::new(Pictures(AtomicUsize::new(0)));
        let weak = Arc::downgrade(&reader);
        assert!(session.read_buffered(BufferedInput::Video(weak)).unwrap());
        work(&rx, &mut state, &session.shared);
        let next = |state: &mut WorkerState| {
            let video = state.video_input(None, &session.shared, false);
            state.buffered_packet(&session.shared, false, matches!(video, VideoInput::Ready))
        };
        assert!(next(&mut state).is_none());
        assert_eq!(reader.0.load(Ordering::Acquire), 0);
        assert!(source.take_due(0, None).is_some());
        assert!(matches!(rx.try_recv(), Ok(WorkerCmd::Credit)));
        assert!(matches!(next(&mut state), Some(WorkerCmd::PushVideo { .. })));
        assert_eq!(reader.0.load(Ordering::Acquire), 1);
    }

    #[test]
    fn held_pictures_take_returned_slots_before_the_last_source_read() {
        let (mut session, rx, _, mut state, generation) = surface_session();
        let VideoSurfaceHandoff { mut source, control: _control } =
            session.video_surface(surface_stamp(generation), SinkClockMode::Host { media_ns: 0, host_ns: 0, rate: 1.0 }).unwrap();
        for packet in reordered(0).chain(reordered(240)).take(8) { session.push_video(packet).unwrap(); }
        let reader = Arc::new(Pictures(AtomicUsize::new(96)));
        let weak = Arc::downgrade(&reader);
        assert!(session.read_buffered(BufferedInput::Video(weak)).unwrap());
        work(&rx, &mut state, &session.shared);
        assert!(state.pts_lookup.is_empty());
        assert!(matches!(state.video_input(None, &session.shared, false), VideoInput::Full));
        // The presenter takes two pictures and buffers one, returning
        // exactly half of the six slots requested by the held picture.
        assert_eq!(source.take_due(40 * MS as u64, None).unwrap().1.pts_ns, 40 * MS);
        assert!(matches!(rx.try_recv(), Ok(WorkerCmd::Credit)));
        let surface = state.surface.as_ref().unwrap();
        assert_eq!(surface.held(), 1);
        assert_eq!(surface.decode_credit(), 0, "delayed decoder polls cannot take the wake");
        assert!(matches!(state.video_input(None, &session.shared, false), VideoInput::Ready));
        assert_eq!(session.shared.surface_held.load(Ordering::Acquire), 0);
        assert!(state.buffered_packet(&session.shared, false, true).is_none());
        assert_eq!(reader.0.load(Ordering::Acquire), 97);
        assert_eq!(source.take_due(240 * MS as u64, None).unwrap().1.pts_ns, 240 * MS);
    }

    #[test]
    fn buffered_input_cannot_cross_a_seek_or_a_surface_restart() {
        for seek in [false, true] {
            let (mut session, rx, _, mut state, generation) = surface_session();
            let VideoSurfaceHandoff { source: _source, mut control } =
                session.video_surface(surface_stamp(generation), SinkClockMode::Live).unwrap();
            let reader = Arc::new(Pictures(AtomicUsize::new(1)));
            let weak = Arc::downgrade(&reader);
            assert!(session.read_buffered(BufferedInput::Video(weak)).unwrap());
            work(&rx, &mut state, &session.shared);
            if seek {
                session.flush(generation + 1, 0);
            } else {
                control.start(surface_stamp(generation), SinkClockMode::Held { media_ns: 0 });
            }
            assert!(state.buffered_packet(&session.shared, false, true).is_none());
            assert_eq!(reader.0.load(Ordering::Relaxed), 1);
        }
    }

    #[test]
    fn a_held_audio_anchor_is_not_time_already_heard() {
        let (mut session, rx, _, mut state, generation) = surface_session();
        let VideoSurfaceHandoff { mut source, control: _control } =
            session.video_surface(surface_stamp(generation), SinkClockMode::Audio { rate: 1.0 }).unwrap();
        for pkt in reordered(0) { session.push_video(pkt).unwrap(); }
        work(&rx, &mut state, &session.shared);
        let now = makepad_web_types::media::host_now_ns() + 5_000_000_000;
        assert_eq!(source.take_due(now, None).unwrap().1.pts_ns, 0, "nothing has reached the DAC yet");
        assert_eq!(source.next_due_ns(now, None), Some(now + 40 * MS as u64));
    }

    #[test]
    fn a_frame_queue_takes_pictures_in_order_with_credit_backpressure_to_the_end() {
        let (mut session, rx, _, mut state, generation) = surface_session();
        let VideoSurfaceHandoff { mut source, mut control } =
            session.video_surface(surface_stamp(generation), SinkClockMode::Held { media_ns: 0 }).expect("the first ask");
        assert!(session.video_surface(surface_stamp(generation), SinkClockMode::Live).is_none(), "handed out once");
        for pkt in reordered(0).chain(reordered(240)).chain(reordered(480)) {
            session.push_video(pkt).unwrap();
        }
        work(&rx, &mut state, &session.shared);
        // 17 pictures can leave (680 ms waits for the next packet); the queue takes six.
        assert_eq!(session.shared.surface_held.load(Ordering::Acquire), 11);
        let mut fed = 0;
        for pkt in reordered(720).take(5) {
            assert!(session.wants_video_input(), "held pictures and queued packets stay under the watermark");
            session.push_video(pkt).unwrap();
            fed += 1;
        }
        assert!(!session.wants_video_input(), "11 held and {fed} queued reach the watermark: the page feeds no more");
        session.end_video_input();
        work(&rx, &mut state, &session.shared);
        let start = 1_000 * MS as u64;
        control.set_clock(SinkClockMode::of_element(true, 1.0, false, 0, start));
        let mut shown = Vec::new();
        for i in 0..24 {
            let now = start + i * 40 * MS as u64;
            if let Some((stamp, frame)) = source.take_due(now, None) {
                assert_eq!((stamp.seek_gen, stamp.presentation_id), (generation, shown.len() as u64));
                shown.push(frame.pts_ns / MS);
                source.presented(VideoPresentedMeta {
                    stamp, presented_host_ns: now, expected_display_host_ns: now, media_time_ns: frame.pts_ns,
                    width: frame.width, height: frame.height, presented_frames: 0, skipped_frames: 0, processing_ns: None, rtp: None,
                });
            }
            // Returned credit sends the worker on.
            work(&rx, &mut state, &session.shared);
        }
        assert_eq!(shown, (0..23).map(|i| i * 40).collect::<Vec<_>>(), "every picture once, in presentation order");
        assert_eq!(session.shared.surface_held.load(Ordering::Acquire), 0);
        assert!(session.wants_video_input(), "the held pictures left: the page feeds again");
        assert!(control.ended(), "the end was queued after the last picture");
    }

    #[test]
    fn a_full_queue_sleeps_even_with_a_delayed_picture_until_credit_returns() {
        let (mut session, rx, _, mut state, generation) = surface_session();
        let VideoSurfaceHandoff { mut source, control: _control } =
            session.video_surface(surface_stamp(generation), SinkClockMode::Live).unwrap();
        let mut packets = reordered(0).chain(reordered(240));
        for packet in packets.by_ref().take(7) { session.push_video(packet).unwrap(); }
        work(&rx, &mut state, &session.shared);
        assert_eq!(state.surface.as_mut().unwrap().sink().credit(), 0);
        session.push_video(packets.next().unwrap()).unwrap();
        assert!(handle_cmd(rx.try_recv().unwrap(), &mut state, &session.shared, &CloseRequest::default()));
        assert_eq!(state.pts_lookup.len(), 1);
        assert!(!state.awaiting_picture(&session.shared));
        assert!(source.take_due(0, None).is_some());
        assert!(matches!(rx.try_recv(), Ok(WorkerCmd::Credit)));
        assert!(state.awaiting_picture(&session.shared));
    }

    #[test]
    fn a_hidden_playback_releases_the_decoder_and_stops_polling_delayed_pictures() {
        let (mut session, rx, _, mut state, generation) = surface_session();
        let stamp = surface_stamp(generation);
        let VideoSurfaceHandoff { mut source, mut control } = session.video_surface(stamp, SinkClockMode::Live).unwrap();
        let mut packets = reordered(0);
        for packet in packets.by_ref().take(2) { session.push_video(packet).unwrap(); }
        work(&rx, &mut state, &session.shared);
        let (_, shown) = source.take_due(0, None).expect("a CPU picture is still in use");
        session.push_video(packets.next().unwrap()).unwrap();
        for cmd in rx.try_iter() {
            assert!(handle_cmd(cmd, &mut state, &session.shared, &CloseRequest::default()));
        }
        assert!(state.awaiting_picture(&session.shared));
        assert_eq!(state.pts_lookup.len(), 1);
        control.start(stamp, SinkClockMode::Held { media_ns: 40 * MS });
        for cmd in rx.try_iter() {
            assert!(handle_cmd(cmd, &mut state, &session.shared, &CloseRequest::default()));
        }
        assert!(!state.awaiting_picture(&session.shared), "nothing can use the pending output");
        assert!(state.video_decoder.is_none() && state.pts_lookup.is_empty());
        assert_eq!(session.audio_clock().unwrap().generation, generation);
        assert!(source.next_due_ns(0, None).is_none());
        drop(shown);
        assert!(state.recycle_rx.try_recv().is_err(), "late CPU leases must not collect on a sleeping worker");
    }

    #[test]
    fn a_visibility_restart_with_the_same_seek_generation_discards_old_input_and_end() {
        let (mut session, rx, _, mut state, generation) = surface_session();
        let stamp = surface_stamp(generation);
        let VideoSurfaceHandoff { mut source, mut control } = session.video_surface(stamp, SinkClockMode::Live).unwrap();
        reordered(1000).for_each(|pkt| session.push_video(pkt).unwrap());
        session.end_video_input();
        control.start(stamp, SinkClockMode::Held { media_ns: 200 * MS });
        control.set_clock(SinkClockMode::Audio { rate: 1.0 });
        work(&rx, &mut state, &session.shared);
        assert!(source.preview().is_none());
        assert!(!control.ended());
        assert_eq!(session.shared.video_input_weight.load(Ordering::Acquire), 0);
        reordered(120).for_each(|pkt| session.push_video(pkt).unwrap());
        work(&rx, &mut state, &session.shared);
        let clock = AudioClockSnapshot { generation, played_pts_ns: 200 * MS, ..Default::default() };
        assert_eq!(source.take_due(0, Some(clock)).unwrap().1.pts_ns, 200 * MS);
        assert_eq!(control.counts().skipped, 0, "preroll never reached the presenter");
        assert_eq!(session.audio_clock().unwrap().generation, generation);
    }

    #[test]
    fn the_sink_can_stage_audio_for_a_half_second_page_stall() {
        let (mut session, mixer, wakes) = pcm_session();
        let stamp = surface_stamp(session.audio_clock().unwrap().generation);
        let _surface = session.video_surface(stamp, SinkClockMode::Audio { rate: 1.0 }).unwrap();
        for i in 0..100 {
            assert!(session.wants_audio_input(), "packet {i} of one second of PCM");
            session.push_audio(pcm_packet(i * 10 * MS, 480)).unwrap();
        }
        session.end_video_input();
        wakes.recv_timeout(Duration::from_millis(500)).expect("the worker reached the video end");
        assert_eq!(session.audio_clock().unwrap().buffered_frames as usize, RING_FRAMES);
        assert!(session.shared.audio_input_weight.load(Ordering::Acquire) > 0, "tail stays compressed");
        session.set_playback_state(true, 1.0, false, 1.0);
        let mut left = vec![0.0; 24_000];
        let mut right = vec![0.0; 24_000];
        mixer.render(48_000., 0, &mut left, &mut right);
        assert!(left.iter().chain(&right).all(|&v| v == 0.5), "500 ms on both channels without an underrun");
    }

    #[test]
    fn a_seek_restamps_the_frame_queue_and_a_withdrawn_page_retires_it() {
        let (mut session, rx, _, mut state, generation) = surface_session();
        let VideoSurfaceHandoff { mut source, mut control } =
            session.video_surface(surface_stamp(generation), SinkClockMode::Held { media_ns: 0 }).unwrap();
        reordered(0).for_each(|pkt| session.push_video(pkt).unwrap());
        work(&rx, &mut state, &session.shared);
        // The page starts the playback at 400 ms on the control end, then flushes the session to it.
        control.start(surface_stamp(generation + 1), SinkClockMode::of_element(false, 1.0, false, 400 * MS, 0));
        session.flush(generation + 1, 400 * MS);
        // Let the worker discard the old decoder before supplying the new one.
        work(&rx, &mut state, &session.shared);
        state.video_decoder = Some(Box::new(crate::stream_playback::tests::LateDecoder::default()));
        reordered(320).for_each(|pkt| session.push_video(pkt).unwrap());
        work(&rx, &mut state, &session.shared);
        let (stamp, frame) = source.take_due(0, None).expect("the picture covering the target previews");
        assert_eq!((frame.pts_ns, stamp.seek_gen, stamp.presentation_id), (400 * MS, generation + 1, 0));
        assert_eq!(state.surface.as_ref().unwrap().counts().1, 1, "360 ms ends at the target: preroll");
        assert!(!source.retired());
        drop(control);
        assert!(source.retired(), "the page withdrew the queue");
    }

    #[test]
    fn full_audio_ring_stops_audio_input_until_the_mix_drains() {
        let mixer = Arc::new(BrowserAudioMixer::new());
        let mut session = HostDecoderSession::new(
            VideoHandle(1), mixer.clone(), Arc::new(|| {}), HostMediaOptions::default(),
        ).unwrap();
        let voice = session.voice_handle.as_ref().unwrap().voice();
        let generation = voice.generation();
        assert_eq!(voice.push_interleaved_48k_stereo(generation, 0, &vec![0.0; RING_FRAMES * 2]), RING_FRAMES);
        assert!(!session.wants_audio_input());
        assert!(session.wants_video_input());
        session.set_playback_state(true, 1.0, false, 1.0);
        mixer.render(48_000.0, 0, &mut [0.; 128], &mut [0.; 128]);
        assert!(session.wants_audio_input(), "refill while the ring is still mostly full");
        session.flush(generation + 1, 0);
        mixer.render(48_000.0, 0, &mut [0.; 128], &mut [0.; 128]);
        assert!(session.wants_audio_input());
    }
}
