#![forbid(unsafe_code)]

use std::collections::BTreeSet;
use std::fmt;
use std::sync::{Arc, OnceLock, RwLock, Weak};
use std::time::{Duration, Instant};

/// Identifies a `<video>` presentation slot in `DisplayList` and `WebResourceStore`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct VideoHandle(pub u64);

/// ITU-T H.273 colour matrix coefficients (mirrors `makepad_video::VideoMatrix`
/// without pulling `makepad-platform-video` into `makepad-web-types`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum VideoColorMatrix {
    #[default]
    Bt709,
    Bt601,
    Bt2020,
}

/// Video sample code range.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum VideoColorRange {
    #[default]
    Limited,
    Full,
}

/// ITU-T H.273 colour primaries.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum VideoColorPrimaries {
    #[default]
    Bt709,
    Smpte170m,
    Bt470bg,
    Bt2020,
}

/// ITU-T H.273 transfer characteristics.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum VideoColorTransfer {
    #[default]
    Sdr,
    Pq,
    Hlg,
}

/// ITU-T H.273 colour description for decoded video frames.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct VideoColorSpace {
    pub matrix: VideoColorMatrix,
    pub range: VideoColorRange,
    pub primaries: VideoColorPrimaries,
    pub transfer: VideoColorTransfer,
}

impl VideoColorSpace {
    pub const BT709: Self = Self {
        matrix: VideoColorMatrix::Bt709,
        range: VideoColorRange::Limited,
        primaries: VideoColorPrimaries::Bt709,
        transfer: VideoColorTransfer::Sdr,
    };

    pub fn guess(_width: u32, height: u32) -> Self {
        if height >= 720 {
            Self::BT709
        } else {
            Self {
                matrix: VideoColorMatrix::Bt601,
                range: VideoColorRange::Limited,
                primaries: if height == 576 {
                    VideoColorPrimaries::Bt470bg
                } else {
                    VideoColorPrimaries::Smpte170m
                },
                transfer: VideoColorTransfer::Sdr,
            }
        }
    }

    /// Build from ITU-T H.273 code points (`0` or `2` = unspecified -> fall back to `guess`).
    pub fn from_h273(
        primaries: u16,
        transfer: u16,
        matrix: u16,
        full_range: bool,
        width: u32,
        height: u32,
    ) -> Self {
        let fallback = Self::guess(width, height);
        Self {
            matrix: match matrix {
                1 => VideoColorMatrix::Bt709,
                5 | 6 | 7 => VideoColorMatrix::Bt601,
                9 | 10 => VideoColorMatrix::Bt2020,
                _ => fallback.matrix,
            },
            range: if full_range {
                VideoColorRange::Full
            } else {
                VideoColorRange::Limited
            },
            primaries: match primaries {
                1 => VideoColorPrimaries::Bt709,
                5 => VideoColorPrimaries::Bt470bg,
                6 | 7 => VideoColorPrimaries::Smpte170m,
                9 => VideoColorPrimaries::Bt2020,
                _ => fallback.primaries,
            },
            transfer: match transfer {
                16 => VideoColorTransfer::Pq,
                18 => VideoColorTransfer::Hlg,
                _ => VideoColorTransfer::Sdr,
            },
        }
    }
}

/// Compressed video codec family.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum VideoCodecKind {
    H264,
    Hevc,
    Vp9,
    Av1,
    Vp8,
}

/// Compressed or raw audio codec family.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AudioCodecKind {
    Aac,
    Opus,
    Vorbis,
    Mp3,
    Flac,
    Pcm,
}

/// A clockwise turn in quarter turns.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum VideoRotation {
    #[default]
    Deg0,
    Deg90,
    Deg180,
    Deg270,
}

/// How a video track's coded pictures are shown: mirrored left to right (when `mirrored`),
/// then turned clockwise by `rotation`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct VideoOrientation {
    pub rotation: VideoRotation,
    pub mirrored: bool,
}

impl VideoOrientation {
    /// The size a `width` x `height` coded picture is shown at.
    pub fn display_size(self, width: u32, height: u32) -> (u32, u32) {
        match self.rotation {
            VideoRotation::Deg0 | VideoRotation::Deg180 => (width, height),
            VideoRotation::Deg90 | VideoRotation::Deg270 => (height, width),
        }
    }

    /// Where the coded pixel `(x, y)` of a `width` x `height` picture is shown, within
    /// [`Self::display_size`].
    pub fn display_pixel(self, x: u32, y: u32, width: u32, height: u32) -> (u32, u32) {
        let x = if self.mirrored { width - 1 - x } else { x };
        match self.rotation {
            VideoRotation::Deg0 => (x, y),
            VideoRotation::Deg90 => (height - 1 - y, x),
            VideoRotation::Deg180 => (width - 1 - x, height - 1 - y),
            VideoRotation::Deg270 => (y, width - 1 - x),
        }
    }
}

/// Codec configuration extracted from an init segment (`moov`/`Tracks`).
/// Passed whenever a track opens or switches resolution/profile (ABR).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VideoCodecConfig {
    pub codec: VideoCodecKind,
    /// The coded size; `orientation` gives the size it is shown at.
    pub width: u32,
    pub height: u32,
    pub orientation: VideoOrientation,
    /// Bit depth per luma/chroma sample (8 or 10).
    pub bit_depth: u8,
    pub color: VideoColorSpace,
    /// Codec-specific parameter sets:
    /// - H264/Hevc: Annex-B parameter sets (SPS/PPS[/VPS]), ready to prepend to keyframes.
    /// - Vp9: raw `vpcC` payload (or empty for WebM).
    /// - Av1: raw `av1C` configOBUs (Sequence Header OBU if present).
    pub extra_data: Vec<u8>,
    /// For H264/HEVC from fMP4: original `nal_length_size` (0 if already Annex-B).
    pub nal_length_size: u8,
}

/// Audio codec configuration extracted from an init segment (`moov`/`Tracks`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioCodecConfig {
    pub codec: AudioCodecKind,
    pub sample_rate: u32,
    pub channels: u8,
    /// Samples to discard at stream start (Opus `pre_skip` at 48 kHz, AAC edit-list pre-roll).
    pub pre_skip_frames: u32,
    /// Opus output gain in 1/256 dB (`dOps` / `OpusHead`, Q7.8 signed).
    pub output_gain_q8: i16,
    /// Codec-specific setup:
    /// - Aac: raw `AudioSpecificConfig` (`esds` tag 5).
    /// - Opus: raw `OpusHead` or empty (decoder uses `channels` + `pre_skip_frames`).
    /// - Vorbis: Xiph-laced 3 header packets (ident, comment, setup) from WebM `CodecPrivate`.
    pub extra_data: Vec<u8>,
}

/// One compressed video access unit in decode order.
#[derive(Clone, Debug)]
pub struct EncodedVideoPacket {
    /// Presentation timestamp in nanoseconds (media timeline, may be shifted by MSE timestampOffset).
    pub pts_ns: i64,
    /// Decode timestamp in nanoseconds.
    pub dts_ns: i64,
    /// Sample duration in nanoseconds (0 if unknown).
    pub duration_ns: i64,
    pub is_keyframe: bool,
    /// Monotonic config generation; incremented on ABR init-segment change.
    pub config_gen: u32,
    /// Compressed access unit bytes:
    /// - H264/Hevc: Annex-B with 4-byte start codes (SPS/PPS prepended on keyframes).
    /// - Vp9: single frame or superframe.
    /// - Av1: temporal unit (OBU sequence).
    pub bytes: Vec<u8>,
}

/// One compressed audio access unit in presentation order.
#[derive(Clone, Debug)]
pub struct EncodedAudioPacket {
    pub pts_ns: i64,
    pub duration_ns: i64,
    /// WebM `DiscardPadding` / MP4 end trim in nanoseconds.
    pub discard_padding_ns: i64,
    pub config_gen: u32,
    pub bytes: Vec<u8>,
}

/// Pixel/memory layout of a decoded video frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum VideoPixelLayout {
    /// Tightly packed 8-bit NV12 in CPU RAM: `w*h` Y followed by `w*(h/2)` interleaved UV.
    CpuNv12,
    /// Tightly packed 8-bit RGBA in CPU RAM (`w*h*4`, fallback/mock/SW rasterizer).
    CpuRgba8,
    /// Zero-copy GPU biplanar NV12 (8-bit R8 + RG8) imported via `Cx::import_picture_plane`.
    /// Handle semantics per platform:
    /// - macOS: global `IOSurfaceID`
    /// - Linux/MakepadOS NVDEC: HAL texture-import ticket wrapping VRAM `(y_va, uv_va, gob_h)` or DMABUF
    /// - MakepadOS RK3399 RKVDEC: HAL ticket wrapping DMA32 `(y_phys, uv_phys, y_stride, uv_stride)`
    GpuBiplanarNv12,
    /// Zero-copy GPU biplanar P010 (10-bit R16 + RG16, MSB-aligned) for HDR/10-bit VP9/AV1/HEVC.
    GpuBiplanarP010,
    /// Zero-copy GPU single-texture external YCbCr (Android MediaCodec `texture_handle::VIDEO` ticket).
    GpuExternalVideo,
}

/// Releases a decoded frame's backing storage (CPU buffer back to decoder pool, CVPixelBuffer release,
/// HAL ticket release, or MakepadOS NVDEC/RKVDEC DPB slot release after GPU read fence).
pub trait FrameRelease: Send + Sync {
    /// Called by the renderer when it submits a draw reading this frame, supplying a host-opaque
    /// GPU fence token so MakepadOS HW decoders never overwrite a DPB slot while 3D/VOP reads it.
    fn record_gpu_read_fence(&self, _fence: u64) {}
    /// Optional CPU RGBA8 readback for `ctx.drawImage(video, ...)` and headless tests.
    fn read_rgba8(&self) -> Option<(u32, u32, Vec<u8>)> {
        None
    }
    /// The decoder's byte conversion when an imported NV12 picture can be sampled
    /// in place. Other formats and non-importable pictures use the pixel path.
    fn nv12_conversion(&self) -> Option<Nv12Conversion> { None }
}

/// Ref-counted frame lease. Dropping the last clone recycles the buffer/DPB slot to the decoder.
#[derive(Clone)]
pub struct FrameLease(Arc<dyn FrameRelease>);

impl FrameLease {
    pub fn new(release: Arc<dyn FrameRelease>) -> Self {
        Self(release)
    }

    pub fn record_gpu_read_fence(&self, fence: u64) {
        self.0.record_gpu_read_fence(fence);
    }

    pub fn read_rgba8(&self) -> Option<(u32, u32, Vec<u8>)> {
        self.0.read_rgba8()
    }

    pub fn nv12_conversion(&self) -> Option<Nv12Conversion> { self.0.nv12_conversion() }
}

/// 8.8 fixed-point RGB coefficients on (Y - black, Cb - 128, Cr - 128).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Nv12Conversion {
    pub black: i32,
    pub rows: [[i32; 3]; 3],
}

impl VideoColorSpace {
    /// The byte conversion used for tightly packed software pictures.
    pub fn nv12_conversion(self) -> Nv12Conversion {
        let (black, y, rv, gu, gv, bu) = match (self.matrix, self.range) {
            (VideoColorMatrix::Bt601, VideoColorRange::Limited) => (16, 298, 409, -100, -208, 516),
            (VideoColorMatrix::Bt601, VideoColorRange::Full) => (0, 256, 359, -88, -183, 454),
            (VideoColorMatrix::Bt2020, VideoColorRange::Limited) => (16, 298, 430, -48, -167, 548),
            (VideoColorMatrix::Bt2020, VideoColorRange::Full) => (0, 256, 377, -42, -146, 481),
            (VideoColorMatrix::Bt709, VideoColorRange::Full) => (0, 256, 403, -48, -120, 475),
            (VideoColorMatrix::Bt709, VideoColorRange::Limited) => (16, 298, 459, -55, -136, 541),
        };
        Nv12Conversion { black, rows: [[y, 0, rv], [y, gu, gv], [y, bu, 0]] }
    }
}

impl fmt::Debug for FrameLease {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("FrameLease(..)")
    }
}

/// Backing payload of a decoded frame crossing `libs/web/runtime` -> `ResourceOp` -> `libs/web/renderer`.
#[derive(Clone, Debug)]
pub enum VideoFrameBacking {
    /// Opaque reference to a host-owned frame. Only its issuing broker can resolve it.
    HostRef(u64),
    /// CPU-resident tightly-packed NV12 or RGBA8 bytes (`Arc` so `DisplayList`/tests clone cheaply;
    /// `FrameLease` returns the `Vec<u8>` to the decoder pool when unique or via dedicated recycler).
    CpuBytes(Arc<Vec<u8>>),
    /// Zero-copy GPU/DMA handle (opaque `u64` ticket passed to `Cx::import_picture_plane` /
    /// `Cx::import_picture` or MakepadOS VOP underlay). `lease` keeps the surface pinned in the
    /// decoder's DPB/surface pool until the renderer drops it after GPU completion.
    GpuHandle {
        handle: u64,
        /// True for 4:4:4 chroma (full-size UV), false for 4:2:0 (half-size UV).
        full_chroma: bool,
        /// Optional native scanout hint for MakepadOS RK3399 VOPL `WIN0` HW NV12 overlay.
        scanout_capable: bool,
    },
}

/// One decoded video frame ready for presentation.
///
/// Field drop order is significant: `backing` drops before `lease`, allowing a
/// `CpuBytes` lease to reclaim its `Arc<Vec<u8>>` via `Arc::try_unwrap` when
/// no external clones of `backing` remain.
#[derive(Clone, Debug)]
pub struct VideoFrameSurface {
    /// Process-unique monotonic frame id (used for `PartialEq`/`Eq` and upload deduplication).
    pub frame_id: u64,
    pub pts_ns: i64,
    pub duration_ns: i64,
    /// The size of the stored (coded) pixels; [`Self::display_size`] is the size they are shown at.
    pub width: u32,
    pub height: u32,
    pub orientation: VideoOrientation,
    pub layout: VideoPixelLayout,
    pub color: VideoColorSpace,
    pub backing: VideoFrameBacking,
    pub lease: Option<FrameLease>,
}

impl VideoFrameSurface {
    /// The size the frame is shown at: its stored size, turned by its orientation.
    pub fn display_size(&self) -> (u32, u32) {
        self.orientation.display_size(self.width, self.height)
    }

    /// Whether the frame is the one on screen at `media_ns`: from its time up to its end.
    pub fn covers(&self, media_ns: i64) -> bool {
        self.pts_ns <= media_ns && media_ns < self.pts_ns.saturating_add(self.duration_ns.max(1))
    }
}

impl PartialEq for VideoFrameSurface {
    fn eq(&self, other: &Self) -> bool {
        self.frame_id == other.frame_id
            && self.pts_ns == other.pts_ns
            && self.width == other.width
            && self.height == other.height
            && self.orientation == other.orientation
            && self.layout == other.layout
            && self.color == other.color
    }
}

impl Eq for VideoFrameSurface {}

/// Sample rate of the internal mixer bus, including frames in `AudioClockSnapshot`.
pub const MIXER_SAMPLE_RATE: u32 = 48_000;

/// Decoded interleaved stereo f32 PCM at 48 kHz (normalized by the audio decoder/resampler).
#[derive(Clone, Debug)]
pub struct AudioPcmBlock {
    pub pts_ns: i64,
    /// Always 48_000 on the mixer bus.
    pub sample_rate: u32,
    /// Always 2 (mono duplicated to stereo).
    pub channels: u8,
    pub samples: Vec<f32>,
}

/// Hardware/software capability for one video codec family.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CodecCapability {
    pub supported: bool,
    pub hardware: bool,
    pub max_width: u32,
    pub max_height: u32,
    pub ten_bit: bool,
}

/// Capability report queried once at startup and cached for `canPlayType`,
/// `MediaSource.isTypeSupported`, and `navigator.mediaCapabilities.decodingInfo`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MediaCodecSupport {
    pub h264: CodecCapability,
    pub hevc: CodecCapability,
    pub vp8: CodecCapability,
    pub vp9: CodecCapability,
    pub av1: CodecCapability,
    pub aac: bool,
    pub opus: bool,
    pub vorbis: bool,
    pub mp3: bool,
    pub flac: bool,
}

/// Errors returned by a host decoder session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MediaDecodeError {
    UnsupportedCodec(String),
    DecodeFailed(String),
    Closed,
}

impl fmt::Display for MediaDecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MediaDecodeError::UnsupportedCodec(msg) => write!(f, "unsupported media codec: {msg}"),
            MediaDecodeError::DecodeFailed(msg) => write!(f, "media decode failed: {msg}"),
            MediaDecodeError::Closed => f.write_str("media decoder session closed"),
        }
    }
}

impl std::error::Error for MediaDecodeError {}

/// Playback clock snapshot exposed by the host audio output mixer to `libs/web/runtime`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AudioClockSnapshot {
    /// Media PTS (ns) of the sample most recently handed to the DAC.
    pub played_pts_ns: i64,
    /// Host monotonic timestamp (ns) when `played_pts_ns` was sampled.
    pub host_time_ns: u64,
    /// Number of decoded frames still queued ahead of the DAC, at `MIXER_SAMPLE_RATE`.
    pub buffered_frames: u32,
    /// Seek generation that produced this snapshot (stale generations are ignored).
    pub generation: u64,
    /// True once audio EOS has played out to the DAC.
    pub drained_eos: bool,
}

/// Clock shared with a display that presents decoded pictures between site turns.
/// A snapshot is read from the mixer's atomics without waiting on the decoder.
pub trait PlaybackClock: Send + Sync {
    fn snapshot(&self) -> AudioClockSnapshot;
}

/// A decoder worker can continue a configured stream while the page is busy.
/// Each call claims at most one packet. Stop on revocation or a stream boundary.
pub trait PacketReader<P>: Send + Sync {
    fn next_packet(&self) -> Option<P>;
}

/// The track owns the data. A blocked decoder must not pin an evicted range.
pub enum BufferedInput {
    Video(Weak<dyn PacketReader<EncodedVideoPacket>>),
    Audio(Weak<dyn PacketReader<EncodedAudioPacket>>),
}

/// Host-side streaming decoder + audio sink for ONE `<video>` or `<audio>` element.
/// Implementations own background decode threads; ALL methods on this trait are non-blocking
/// (bounded `try_send` / lock-free ring pops) so `PageSession::tick` never stalls the UI thread.
pub trait MediaDecoderSession: Send {
    /// Configure or reconfigure the video decoder (called on first init segment & ABR switches).
    fn configure_video(&mut self, config: VideoCodecConfig, config_gen: u32) -> Result<(), MediaDecodeError>;
    /// Configure or reconfigure the audio decoder.
    fn configure_audio(&mut self, config: AudioCodecConfig, config_gen: u32) -> Result<(), MediaDecodeError>;

    /// Non-blocking check whether the video decode input queue has room. A host may
    /// keep compressed packets ahead of the decoder, subject to sink credit.
    fn wants_video_input(&self) -> bool;
    /// Non-blocking check whether the audio decode input queue has room, including
    /// the compressed lead a sink may keep ahead of the mixer's PCM ring.
    fn wants_audio_input(&self) -> bool;

    /// Queue one compressed video access unit (in decode order).
    fn push_video(&mut self, pkt: EncodedVideoPacket) -> Result<(), MediaDecodeError>;
    /// Queue one compressed audio access unit.
    fn push_audio(&mut self, pkt: EncodedAudioPacket) -> Result<(), MediaDecodeError>;

    /// Optional in-process continuation after the preceding pushes. Read only
    /// with output credit and wake the page when the reader reaches a boundary.
    fn read_buffered(&mut self, _input: BufferedInput) -> Result<bool, MediaDecodeError> { Ok(false) }

    /// Signal end-of-stream on video or audio so buffered B-frames / lookahead drain.
    fn end_video_input(&mut self);
    fn end_audio_input(&mut self);

    /// Discard queued packets and decoded frames for a seek to `target_pts_ns` at `generation`.
    fn flush(&mut self, generation: u64, target_pts_ns: i64);

    /// Set playback state for the audio mixer voice (playing, volume 0..=1, muted, rate).
    fn set_playback_state(&mut self, playing: bool, volume: f32, muted: bool, rate: f64);

    /// Drain newly decoded video frames in presentation order (non-blocking).
    fn poll_video_frames(&mut self, out: &mut Vec<VideoFrameSurface>) -> Result<(), MediaDecodeError>;

    /// A decoder failure when pictures bypass the page through `video_surface`.
    fn take_error(&mut self) -> Option<MediaDecodeError> { None }

    /// Latest audio master-clock snapshot from the realtime audio callback.
    fn audio_clock(&self) -> Option<AudioClockSnapshot>;

    /// Optional live clock for an in-process compositor.
    fn playback_clock(&self) -> Option<Arc<dyn PlaybackClock>> { None }

    /// True when the video decoder has drained all pictures after `end_video_input()`.
    fn video_eos_reached(&self) -> bool;

    /// Shut down worker threads and unregister the audio voice immediately.
    fn close(&mut self);

    /// Diverts the voice's 48 kHz output into `tap` (a `MediaElementAudioSourceNode`) instead of the
    /// speakers; `None` restores direct output. Hosts without a mixer ignore it.
    fn set_audio_tap(&mut self, _tap: Option<Arc<dyn MediaAudioTap>>) {}

    /// Hands out this element's frame queue, once, starting at `playback` paced by `clock`. From
    /// then on decoded pictures go to the queue instead of [`Self::poll_video_frames`]. `None`
    /// when the session presents only through polling, or handed the queue out already.
    fn video_surface(&mut self, _playback: VideoFrameStamp, _clock: SinkClockMode) -> Option<VideoSurfaceHandoff> {
        None
    }
}

/// Factory injected into `RuntimeConfig::media_backend` by the host (`apps/browser`, MakepadOS, or tests).
pub trait MediaDecodeBackend: Send + Sync {
    fn capabilities(&self) -> MediaCodecSupport;
    fn create_session(
        &self,
        video_handle: VideoHandle,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Box<dyn MediaDecoderSession>, MediaDecodeError>;

    /// Mixes one live `AudioContext` into the host output; `None` when the host has no output or
    /// every WebAudio slot is taken (the context then renders nowhere).
    fn attach_audio_render(&self, _source: Box<dyn AudioRenderSource>) -> Option<AudioOutputHandle> {
        None
    }
}

// ----- Video presentation seam -----

/// Which playback of which placement a decoded frame or a presentation record belongs to. A
/// load, a seek and a reconfiguration each start another playback. What is stamped for an
/// earlier one is dropped where it is found: refused when published, discarded when consumed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct VideoFrameStamp {
    pub placement_id: u64,
    pub load_gen: u64,
    pub seek_gen: u64,
    pub config_gen: u32,
    /// Counts the playback's frames in presentation order.
    pub presentation_id: u64,
}

impl VideoFrameStamp {
    /// Whether both belong to one playback: they differ in `presentation_id` at most.
    pub fn same_playback(&self, other: &Self) -> bool {
        (self.placement_id, self.load_gen, self.seek_gen, self.config_gen)
            == (other.placement_id, other.load_gen, other.seek_gen, other.config_gen)
    }
}

/// What decides which queued frame is due.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SinkClockMode {
    /// The element's audio output: media time is where the DAC is, advancing at `rate`.
    Audio { rate: f64 },
    /// The host clock, for playback without audio: media time was `media_ns` at host time
    /// `host_ns` and advances at `rate`.
    Host { media_ns: i64, host_ns: u64, rate: f64 },
    /// Nothing advances: the frame covering `media_ns` stays up (a pause, a seek preview).
    Held { media_ns: i64 },
    /// Every frame is due as it arrives and the latest wins (a live stream).
    Live,
}

impl SinkClockMode {
    /// The media time at host time `now_ns`. `audio` is the element's clock when it is of the
    /// current seek generation. `None` when every frame is due, or the audio has not started.
    pub fn media_time_ns(&self, now_ns: u64, audio: Option<AudioClockSnapshot>) -> Option<i64> {
        let advanced = |media_ns: i64, since_ns: u64, rate: f64| {
            media_ns.saturating_add((now_ns.saturating_sub(since_ns) as f64 * rate) as i64)
        };
        match *self {
            Self::Audio { rate } => {
                let audio = audio?;
                Some(if audio.drained_eos { audio.played_pts_ns } else { advanced(audio.played_pts_ns, audio.host_time_ns, rate) })
            }
            Self::Host { media_ns, host_ns, rate } => Some(advanced(media_ns, host_ns, rate)),
            Self::Held { media_ns } => Some(media_ns),
            Self::Live => None,
        }
    }

    /// The host instant when a running clock reaches a media position. A position
    /// already covered at the anchor is due at the anchor itself.
    pub fn host_time_ns(&self, pts_ns: i64, audio: Option<AudioClockSnapshot>) -> Option<u64> {
        let (media_ns, host_ns, rate) = match *self {
            Self::Host { media_ns, host_ns, rate } => (media_ns, host_ns, rate),
            Self::Audio { rate } => {
                let audio = audio?;
                (audio.played_pts_ns, audio.host_time_ns, rate)
            }
            Self::Held { .. } | Self::Live => return None,
        };
        if rate <= 0.0 || !rate.is_finite() { return None; }
        let ahead = pts_ns.saturating_sub(media_ns).max(0) as f64 / rate;
        Some(host_ns.saturating_add(ahead.ceil() as u64))
    }

    /// How an element paces its frames. Playing at `rate`, it follows its audio output, or the
    /// host clock from `media_ns` at `host_ns` when it has none; paused, seeking or at a rate it
    /// cannot play, it holds the frame that covers `media_ns`.
    pub fn of_element(playing: bool, rate: f64, has_audio: bool, media_ns: i64, host_ns: u64) -> Self {
        if !playing || !(rate.is_finite() && rate > 0.0) {
            Self::Held { media_ns }
        } else if has_audio {
            Self::Audio { rate }
        } else {
            Self::Host { media_ns, host_ns, rate }
        }
    }
}

/// Where a frame of a live stream came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoRtpMeta {
    /// When the frame was captured, on this host's clock, when the sender reported it.
    pub capture_host_ns: Option<u64>,
    /// When its last packet arrived.
    pub receive_host_ns: u64,
    pub rtp_timestamp: u32,
}

/// What `requestVideoFrameCallback` reports for one frame. It is recorded when the frame is
/// handed to composition, not when it is picked from the queue: a picked frame can still fail
/// to import or be superseded. Times are host monotonic nanoseconds, which the document
/// converts to its own clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoPresentedMeta {
    pub stamp: VideoFrameStamp,
    /// When the frame was handed to composition.
    pub presented_host_ns: u64,
    /// When the display is expected to show it: its next refresh, at the display's own rate.
    pub expected_display_host_ns: u64,
    pub media_time_ns: i64,
    /// The size the frame is shown at.
    pub width: u32,
    pub height: u32,
    /// Frames of this placement handed to composition so far, this one included. It never
    /// falls, across playbacks either.
    pub presented_frames: u64,
    /// Frames that came due and never reached composition.
    pub skipped_frames: u64,
    /// From the packet's submission to the decoded frame.
    pub processing_ns: Option<u64>,
    pub rtp: Option<VideoRtpMeta>,
}

/// A frame a sink did not take. It comes back so that the decoder keeps or drops it on its
/// own thread.
#[derive(Clone, Debug)]
pub enum VideoSinkRefusal {
    /// No room: keep the frame and publish it again when credit returns.
    Full(Arc<VideoFrameSurface>),
    /// The playback has moved on: drop the frame.
    Stale(Arc<VideoFrameSurface>),
}

/// The decoder's end of one placement's frame queue. Each end is held by one thread, and no
/// method of any end waits, spins or takes a lock, so no end can stall another.
pub trait VideoSurfaceSink: Send {
    /// How many more frames the queue takes now. It rises as the presenting end takes frames,
    /// which wakes the decoder.
    fn credit(&self) -> u32;
    /// Queues `frame`, in `presentation_id` order within its playback.
    fn publish(&mut self, stamp: VideoFrameStamp, frame: Arc<VideoFrameSurface>) -> Result<(), VideoSinkRefusal>;
    /// The decoder has no further frame for `playback`. The stream has ended once the queued
    /// frames were shown and the audio has played out.
    fn finish(&mut self, playback: VideoFrameStamp);
}

/// The presenting end of one placement's frame queue.
pub trait VideoSurfaceSource: Send {
    /// Once the display takes ownership, wake it directly on a new picture or clock change.
    /// Before then, the decoder wakes the page to send the initial resource.
    fn set_presenter_wake(&mut self, _wake: Arc<dyn Fn() + Send + Sync>) {}

    /// The first ordered picture, still pending until the host accepts it. This lets a page
    /// install a picture and its presenting end in one resource update, even while paused.
    fn preview(&mut self) -> Option<(VideoFrameStamp, Arc<VideoFrameSurface>)> {
        self.take_due(host_now_ns(), None)
    }

    /// The frame to show at host time `now_ns`, by the playback's clock: the queued frame
    /// that covers the media time, or the latest one before it. Frames before that one are
    /// dropped and counted as skipped; a later frame stays pending for a later call, and so
    /// does everything while the clock gives no time. Frames of an earlier playback are
    /// dropped unseen. `None` leaves what is shown.
    fn take_due(&mut self, now_ns: u64, audio: Option<AudioClockSnapshot>) -> Option<(VideoFrameStamp, Arc<VideoFrameSurface>)>;
    /// Records that a taken frame was handed to composition.
    fn presented(&mut self, meta: VideoPresentedMeta);
    /// The display could not import a taken picture. A temporarily full renderer
    /// must wait for room before taking the picture instead.
    fn rejected(&mut self, _stamp: VideoFrameStamp) {}
    /// The host time at which the next frame comes due, for the host's wakeup: `Some(now_ns)`
    /// when one is due already, `None` when nothing is queued or the clock gives it no time.
    fn next_due_ns(&mut self, _now_ns: u64, _audio: Option<AudioClockSnapshot>) -> Option<u64> {
        None
    }
    /// The page withdrew this end: nothing of it comes due again, and the host drops it.
    fn retired(&self) -> bool {
        false
    }
}

/// Older submitted video pictures a placement may keep until GPU reads complete, in
/// addition to its shown picture. Shared by decoder budgeting and display admission.
pub const VIDEO_TEXTURES_IN_FLIGHT: usize = 3;

/// Totals for one placement, across seeks. Frames from an earlier playback are discarded
/// separately from the due frames counted as dropped by getVideoPlaybackQuality().
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VideoSurfaceCounts {
    pub presented: u64,
    pub skipped: u64,
    pub discarded: u64,
}

/// The end of one placement's frame queue that loads, seeks and reconfigures.
pub trait VideoSurfaceControl: Send {
    /// Starts another playback. From here every frame and record stamped for an earlier one
    /// is refused or dropped, the presenting end's pending frame included.
    fn start(&mut self, playback: VideoFrameStamp, clock: SinkClockMode);
    /// Changes how frames come due within the playback: a pause, a resume, a rate.
    fn set_clock(&mut self, clock: SinkClockMode);
    /// An exclusive edge of contiguous media before an unbuffered gap. A frame beyond
    /// it waits even if the display clock advances while the page is busy.
    fn set_buffered_end_ns(&mut self, _end_ns: Option<i64>) {}
    /// The latest record whose `presented_frames` is past the given count. `None` arms a
    /// wake for the next presentation; the caller asks again after it, so that a
    /// presentation between the question and the arming is not lost.
    fn presented_after(&mut self, presented_frames: u64) -> Option<VideoPresentedMeta>;
    /// Progress of the presenting end, including frames since the last page turn.
    fn counts(&self) -> VideoSurfaceCounts { VideoSurfaceCounts::default() }
    /// End of the latest ordered picture the decoder queued for this playback, in media ns.
    /// Subtract the current media position for the decoded lead. A seek invalidates it.
    fn queued_end_ns(&mut self) -> Option<i64> { None }
    /// The frame most recently handed to composition, for canvas sampling and currentTime.
    /// Reading it must neither advance presentation nor arm a page wake.
    fn displayed_picture(&self) -> Option<Arc<VideoFrameSurface>> { None }
    /// A picture of this playback was permanently refused by the display.
    fn presentation_failed(&self) -> bool { false }
    /// Whether the playback reached its end: the decoder finished it, every frame it queued
    /// was presented or dropped and, on the audio clock, the audio played out. `false` arms a
    /// wake for the end, like [`Self::presented_after`].
    fn ended(&self) -> bool {
        false
    }
}

/// The ends of one placement's frame queue, each for the thread that has its role.
pub struct VideoSurfaceEnds {
    pub sink: Box<dyn VideoSurfaceSink>,
    pub source: Box<dyn VideoSurfaceSource>,
    pub control: Box<dyn VideoSurfaceControl>,
}

/// The ends a decoder session hands to the page: the page passes the presenting end on to the
/// host's display and keeps the control end. The sink stays with the session's decoder.
pub struct VideoSurfaceHandoff {
    pub source: Box<dyn VideoSurfaceSource>,
    pub control: Box<dyn VideoSurfaceControl>,
}

/// Host monotonic nanoseconds, counted from one anchor for the whole process. Audio clock
/// snapshots, presentation records and sink pacing all use it, so their times compare.
pub fn host_now_ns() -> u64 {
    host_ns_at(Instant::now())
}

/// `at` in host nanoseconds; an instant before the anchor is 0.
pub fn host_ns_at(at: Instant) -> u64 {
    at.saturating_duration_since(host_anchor()).as_nanos().min(u128::from(u64::MAX)) as u64
}

/// The instant of host time `ns`.
pub fn host_instant(ns: u64) -> Instant {
    host_anchor() + Duration::from_nanos(ns)
}

fn host_anchor() -> Instant {
    static ANCHOR: OnceLock<Instant> = OnceLock::new();
    *ANCHOR.get_or_init(Instant::now)
}

// ----- WebAudio output seam -----

/// One live `AudioContext`'s renderer, called on the realtime audio thread. It adds its stereo
/// output into `left`/`right` without locking or allocating, and answers `false` once its context
/// closed, so the host deactivates the slot (the source itself is dropped off the audio thread).
pub trait AudioRenderSource: Send {
    fn render_add(&mut self, device_sample_rate: u32, host_time_ns: u64, left: &mut [f32], right: &mut [f32]) -> bool;
}

/// Receives the 48 kHz stereo samples a media element's voice consumed, called on the realtime
/// audio thread (wait-free, no allocation).
pub trait MediaAudioTap: Send + Sync {
    fn push_48k_stereo(&self, left: &[f32], right: &[f32]);
}

/// The host's side of one WebAudio output slot.
pub trait AudioOutputSlot: Send + Sync {
    /// A muted slot renders nothing: its source only drains its commands (called with empty
    /// slices), so the graph stays responsive while the output stays silent.
    fn set_muted(&self, muted: bool);
    /// Deactivates the slot and hands back its source, so the caller drops it off the audio thread.
    fn release(&self) -> Option<Box<dyn AudioRenderSource>>;
}

/// Owns one WebAudio output slot; closing or dropping it stops the slot at once and frees the
/// renderer on the calling (UI) thread.
pub struct AudioOutputHandle(Option<Box<dyn AudioOutputSlot>>);

impl AudioOutputHandle {
    pub fn new(slot: Box<dyn AudioOutputSlot>) -> Self {
        Self(Some(slot))
    }

    pub fn set_muted(&self, muted: bool) {
        if let Some(slot) = &self.0 {
            slot.set_muted(muted);
        }
    }

    pub fn close(&mut self) {
        if let Some(slot) = self.0.take() {
            drop(slot.release());
        }
    }
}

impl Drop for AudioOutputHandle {
    fn drop(&mut self) {
        self.close();
    }
}

impl fmt::Debug for AudioOutputHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(if self.0.is_some() { "AudioOutputHandle(open)" } else { "AudioOutputHandle(closed)" })
    }
}

/// Opt-in policy for WebAudio (`AudioContext`, `OfflineAudioContext`); off by default (a host
/// turns `WebAudioPermissionStore::default_allow` on to let every real site in).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum WebAudioPolicy {
    /// Not exposed: `AudioContext` and `OfflineAudioContext` are absent.
    #[default]
    Disabled,
    /// Exposed, but a site gets audio only when its origin is allowed (a grant, or the store's
    /// `default_allow` for a site not revoked); otherwise construction throws `NotAllowedError`
    /// and no output slot is taken.
    PromptPerOrigin,
    /// Every origin (testing flags and test harnesses only).
    AllowAll,
}

/// W3C autoplay gating for live `AudioContext`s.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum AudioAutoplayPolicy {
    /// A new context stays `suspended` until the page sees a user gesture.
    #[default]
    RequireUserGesture,
    /// Contexts start `running` at once (automated tests that opt in).
    Allow,
}

/// Per-origin WebAudio grants shared by the tabs of a profile. Keys are serialized origins; an
/// opaque origin (`"null"`) is never allowed under `PromptPerOrigin`. `default_allow` (off until
/// the host turns it on) lets every non-opaque origin in without a grant; a revoked origin stays
/// out until it is allowed again. Every site thread reads the same store, so a change applies to
/// the next check on any of them.
#[derive(Default, Debug)]
pub struct WebAudioPermissionStore {
    default_allow: std::sync::atomic::AtomicBool,
    allowed: RwLock<BTreeSet<String>>,
    denied: RwLock<BTreeSet<String>>,
}

impl WebAudioPermissionStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_default_allow(&self, allow: bool) { self.default_allow.store(allow, std::sync::atomic::Ordering::Relaxed); }

    pub fn default_allow(&self) -> bool { self.default_allow.load(std::sync::atomic::Ordering::Relaxed) }

    pub fn is_allowed(&self, policy: WebAudioPolicy, origin: &str) -> bool {
        match policy {
            WebAudioPolicy::Disabled => false,
            WebAudioPolicy::AllowAll => true,
            WebAudioPolicy::PromptPerOrigin => {
                if origin.is_empty() || origin == "null" || self.denied.read().unwrap_or_else(|e| e.into_inner()).contains(origin) {
                    return false;
                }
                self.default_allow() || self.allowed.read().unwrap_or_else(|e| e.into_inner()).contains(origin)
            }
        }
    }

    pub fn allow_origin(&self, origin: String) {
        self.denied.write().unwrap_or_else(|e| e.into_inner()).remove(&origin);
        self.allowed.write().unwrap_or_else(|e| e.into_inner()).insert(origin);
    }

    pub fn revoke_origin(&self, origin: &str) {
        self.allowed.write().unwrap_or_else(|e| e.into_inner()).remove(origin);
        self.denied.write().unwrap_or_else(|e| e.into_inner()).insert(origin.to_owned());
    }

    pub fn snapshot_allowed(&self) -> Vec<String> {
        self.allowed.read().unwrap_or_else(|e| e.into_inner()).iter().cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    struct TestRelease {
        dropped: Arc<AtomicBool>,
        fence: Arc<AtomicU64>,
    }

    impl Drop for TestRelease {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::Release);
        }
    }

    impl FrameRelease for TestRelease {
        fn record_gpu_read_fence(&self, fence: u64) {
            self.fence.store(fence, Ordering::Release);
        }

        fn read_rgba8(&self) -> Option<(u32, u32, Vec<u8>)> {
            Some((2, 2, vec![255; 16]))
        }
    }

    #[test]
    fn color_space_guess_and_h273_mapping() {
        assert_eq!(VideoColorSpace::guess(1920, 1080), VideoColorSpace::BT709);
        assert_eq!(VideoColorSpace::guess(720, 576).primaries, VideoColorPrimaries::Bt470bg);
        assert_eq!(VideoColorSpace::guess(640, 480).primaries, VideoColorPrimaries::Smpte170m);
        let hdr = VideoColorSpace::from_h273(9, 16, 9, true, 3840, 2160);
        assert_eq!(hdr.matrix, VideoColorMatrix::Bt2020);
        assert_eq!(hdr.primaries, VideoColorPrimaries::Bt2020);
        assert_eq!(hdr.transfer, VideoColorTransfer::Pq);
        assert_eq!(hdr.range, VideoColorRange::Full);
    }

    #[test]
    fn web_audio_default_allow_enables_non_opaque_and_honors_revoke() {
        use WebAudioPolicy::*;
        let store = WebAudioPermissionStore::new();
        let site = "https://a.test";
        assert!(!store.default_allow(), "a new store starts with every site needing a grant");
        assert!(!store.is_allowed(Disabled, site) && store.is_allowed(AllowAll, site) && store.is_allowed(AllowAll, "null"));
        assert!(!store.is_allowed(PromptPerOrigin, site), "default off: no grant, no audio");
        store.set_default_allow(true);
        assert!(store.default_allow() && store.is_allowed(PromptPerOrigin, site), "default on: every real origin");
        assert!(!store.is_allowed(PromptPerOrigin, "") && !store.is_allowed(PromptPerOrigin, "null"), "never an opaque origin");
        assert!(!store.is_allowed(Disabled, site), "the default never overrides Disabled");
        store.revoke_origin(site);
        assert!(!store.is_allowed(PromptPerOrigin, site), "a revoke wins over the default");
        assert!(store.is_allowed(PromptPerOrigin, "https://b.test"), "and only for its own origin");
        store.allow_origin(site.to_string());
        assert!(store.is_allowed(PromptPerOrigin, site), "allowing again clears the revoke");
        store.set_default_allow(false);
        assert!(store.is_allowed(PromptPerOrigin, site) && !store.is_allowed(PromptPerOrigin, "https://b.test"),
            "with the default off only the granted origin keeps audio");
        assert_eq!(store.snapshot_allowed(), vec![site.to_string()]);
    }

    #[test]
    fn an_orientation_turns_pixels_into_the_display_size() {
        use VideoRotation::*;
        // Where the corner (0, 0) of a 4x2 picture and its right neighbour (1, 0) are shown.
        for (rotation, mirrored, size, corner, right) in [
            (Deg0, false, (4, 2), (0, 0), (1, 0)),
            (Deg90, false, (2, 4), (1, 0), (1, 1)),
            (Deg180, false, (4, 2), (3, 1), (2, 1)),
            (Deg270, false, (2, 4), (0, 3), (0, 2)),
            (Deg0, true, (4, 2), (3, 0), (2, 0)),
            (Deg90, true, (2, 4), (1, 3), (1, 2)),
            (Deg180, true, (4, 2), (0, 1), (1, 1)),
            (Deg270, true, (2, 4), (0, 0), (0, 1)),
        ] {
            let o = VideoOrientation { rotation, mirrored };
            assert_eq!(o.display_size(4, 2), size, "{o:?}");
            assert_eq!((o.display_pixel(0, 0, 4, 2), o.display_pixel(1, 0, 4, 2)), (corner, right), "{o:?}");
        }
    }

    #[test]
    fn a_stamp_separates_playbacks_and_a_clock_mode_gives_the_media_time() {
        let stamp = VideoFrameStamp { placement_id: 3, load_gen: 2, seek_gen: 5, config_gen: 1, presentation_id: 40 };
        assert!(stamp.same_playback(&VideoFrameStamp { presentation_id: 41, ..stamp }), "the next frame of one playback");
        for other in [
            VideoFrameStamp { placement_id: 4, ..stamp }, VideoFrameStamp { load_gen: 3, ..stamp },
            VideoFrameStamp { seek_gen: 6, ..stamp }, VideoFrameStamp { config_gen: 2, ..stamp },
        ] {
            assert!(!stamp.same_playback(&other), "{other:?}");
        }

        const MS: u64 = 1_000_000;
        let audio = AudioClockSnapshot { played_pts_ns: 2_000 * MS as i64, host_time_ns: 100 * MS, ..Default::default() };
        let at = |mode: SinkClockMode, audio| mode.media_time_ns(110 * MS, audio).map(|ns| ns / MS as i64);
        assert_eq!(at(SinkClockMode::Audio { rate: 1.0 }, Some(audio)), Some(2_010));
        assert_eq!(at(SinkClockMode::Audio { rate: 2.0 }, Some(audio)), Some(2_020));
        assert_eq!(at(SinkClockMode::Audio { rate: 1.0 }, Some(AudioClockSnapshot { drained_eos: true, ..audio })), Some(2_000),
            "played-out audio no longer advances");
        assert_eq!(at(SinkClockMode::Audio { rate: 1.0 }, None), None, "no sample of this seek has played");
        assert_eq!(at(SinkClockMode::Host { media_ns: 500 * MS as i64, host_ns: 90 * MS, rate: 0.5 }, None), Some(510));
        assert_eq!(at(SinkClockMode::Host { media_ns: 500 * MS as i64, host_ns: 120 * MS, rate: 1.0 }, None), Some(500),
            "an anchor ahead of now does not run backwards");
        assert_eq!(at(SinkClockMode::Held { media_ns: 700 * MS as i64 }, Some(audio)), Some(700));
        assert_eq!(at(SinkClockMode::Live, Some(audio)), None);
        let host = SinkClockMode::Host { media_ns: 500 * MS as i64, host_ns: 90 * MS, rate: 0.5 };
        assert_eq!(host.host_time_ns(510 * MS as i64, None), Some(110 * MS));
        assert_eq!(host.host_time_ns(490 * MS as i64, None), Some(90 * MS));
        assert_eq!(SinkClockMode::Audio { rate: 2.0 }.host_time_ns(2_020 * MS as i64, Some(audio)), Some(110 * MS));
        assert_eq!(SinkClockMode::Audio { rate: 2.0 }.host_time_ns(2_020 * MS as i64, None), None);

        let frame = VideoFrameSurface {
            frame_id: 1, pts_ns: 40, duration_ns: 10, width: 2, height: 2, orientation: VideoOrientation::default(),
            layout: VideoPixelLayout::GpuBiplanarNv12, color: VideoColorSpace::BT709, backing: VideoFrameBacking::HostRef(1), lease: None,
        };
        assert_eq!([39, 40, 49, 50].map(|at| frame.covers(at)), [false, true, true, false]);
        assert!(VideoFrameSurface { duration_ns: 0, ..frame }.covers(40), "a frame of unknown length still covers its own time");
    }

    #[test]
    fn host_nanoseconds_and_instants_share_one_anchor() {
        let now = host_now_ns();
        assert_eq!(host_ns_at(host_instant(now)), now, "a round trip is exact");
        assert!(host_now_ns() >= now);
        assert_eq!(host_instant(5_000) - host_instant(2_000), Duration::from_nanos(3_000));
        if let Some(before) = host_instant(0).checked_sub(Duration::from_millis(1)) {
            assert_eq!(host_ns_at(before), 0, "before the anchor reads as its start");
        }
    }

    #[test]
    fn an_element_paces_by_its_audio_the_host_clock_or_a_held_frame() {
        assert_eq!(SinkClockMode::of_element(true, 1.5, true, 7, 9), SinkClockMode::Audio { rate: 1.5 });
        assert_eq!(SinkClockMode::of_element(true, 2.0, false, 7, 9), SinkClockMode::Host { media_ns: 7, host_ns: 9, rate: 2.0 });
        for (playing, rate) in [(false, 1.0), (true, 0.0), (true, -1.0), (true, f64::NAN)] {
            assert_eq!(SinkClockMode::of_element(playing, rate, true, 7, 9), SinkClockMode::Held { media_ns: 7 });
        }
    }

    #[test]
    fn frame_lease_tracks_fence_readback_and_release() {
        let dropped = Arc::new(AtomicBool::new(false));
        let fence = Arc::new(AtomicU64::new(0));
        let lease = FrameLease::new(Arc::new(TestRelease {
            dropped: Arc::clone(&dropped),
            fence: Arc::clone(&fence),
        }));
        let surface = VideoFrameSurface {
            frame_id: 7,
            pts_ns: 33_333_333,
            duration_ns: 33_333_333,
            width: 2,
            height: 2,
            orientation: VideoOrientation::default(),
            layout: VideoPixelLayout::GpuBiplanarNv12,
            color: VideoColorSpace::BT709,
            backing: VideoFrameBacking::GpuHandle {
                handle: 42,
                full_chroma: false,
                scanout_capable: true,
            },
            lease: Some(lease.clone()),
        };
        assert_eq!(surface, surface.clone());
        surface.lease.as_ref().unwrap().record_gpu_read_fence(99);
        assert_eq!(fence.load(Ordering::Acquire), 99);
        assert_eq!(lease.read_rgba8(), Some((2, 2, vec![255; 16])));
        drop(surface);
        assert!(!dropped.load(Ordering::Acquire));
        drop(lease);
        assert!(dropped.load(Ordering::Acquire));
    }
}
