#![forbid(unsafe_code)]

use std::collections::BTreeSet;
use std::fmt;
use std::sync::{Arc, RwLock};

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

/// Codec configuration extracted from an init segment (`moov`/`Tracks`).
/// Passed whenever a track opens or switches resolution/profile (ABR).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VideoCodecConfig {
    pub codec: VideoCodecKind,
    pub width: u32,
    pub height: u32,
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
}

impl fmt::Debug for FrameLease {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("FrameLease(..)")
    }
}

/// Backing payload of a decoded frame crossing `libs/web/runtime` -> `ResourceOp` -> `libs/web/renderer`.
#[derive(Clone, Debug)]
pub enum VideoFrameBacking {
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
    pub width: u32,
    pub height: u32,
    pub layout: VideoPixelLayout,
    pub color: VideoColorSpace,
    pub backing: VideoFrameBacking,
    pub lease: Option<FrameLease>,
}

impl PartialEq for VideoFrameSurface {
    fn eq(&self, other: &Self) -> bool {
        self.frame_id == other.frame_id
            && self.pts_ns == other.pts_ns
            && self.width == other.width
            && self.height == other.height
            && self.layout == other.layout
            && self.color == other.color
    }
}

impl Eq for VideoFrameSurface {}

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
    /// Number of decoded audio frames still queued ahead of the DAC (for backpressure).
    pub buffered_frames: u32,
    /// Seek generation that produced this snapshot (stale generations are ignored).
    pub generation: u64,
    /// True once audio EOS has played out to the DAC.
    pub drained_eos: bool,
}

/// Host-side streaming decoder + audio sink for ONE `<video>` or `<audio>` element.
/// Implementations own background decode threads; ALL methods on this trait are non-blocking
/// (bounded `try_send` / lock-free ring pops) so `PageSession::tick` never stalls the UI thread.
pub trait MediaDecoderSession: Send {
    /// Configure or reconfigure the video decoder (called on first init segment & ABR switches).
    fn configure_video(&mut self, config: VideoCodecConfig, config_gen: u32) -> Result<(), MediaDecodeError>;
    /// Configure or reconfigure the audio decoder.
    fn configure_audio(&mut self, config: AudioCodecConfig, config_gen: u32) -> Result<(), MediaDecodeError>;

    /// Non-blocking check whether the video decode input queue has room (backpressure bound: 8 packets).
    fn wants_video_input(&self) -> bool;
    /// Non-blocking check whether the audio decode input queue has room (backpressure bound: 16 packets).
    fn wants_audio_input(&self) -> bool;

    /// Queue one compressed video access unit (in decode order).
    fn push_video(&mut self, pkt: EncodedVideoPacket) -> Result<(), MediaDecodeError>;
    /// Queue one compressed audio access unit.
    fn push_audio(&mut self, pkt: EncodedAudioPacket) -> Result<(), MediaDecodeError>;

    /// Signal end-of-stream on video or audio so buffered B-frames / lookahead drain.
    fn end_video_input(&mut self);
    fn end_audio_input(&mut self);

    /// Discard queued packets and decoded frames for a seek to `target_pts_ns` at `generation`.
    fn flush(&mut self, generation: u64, target_pts_ns: i64);

    /// Set playback state for the audio mixer voice (playing, volume 0..=1, muted, rate).
    fn set_playback_state(&mut self, playing: bool, volume: f32, muted: bool, rate: f64);

    /// Drain newly decoded video frames in presentation order (non-blocking).
    fn poll_video_frames(&mut self, out: &mut Vec<VideoFrameSurface>) -> Result<(), MediaDecodeError>;

    /// Latest audio master-clock snapshot from the realtime audio callback.
    fn audio_clock(&self) -> Option<AudioClockSnapshot>;

    /// True when the video decoder has drained all pictures after `end_video_input()`.
    fn video_eos_reached(&self) -> bool;

    /// Shut down worker threads and unregister the audio voice immediately.
    fn close(&mut self);

    /// Diverts the voice's 48 kHz output into `tap` (a `MediaElementAudioSourceNode`) instead of the
    /// speakers; `None` restores direct output. Hosts without a mixer ignore it.
    fn set_audio_tap(&mut self, _tap: Option<Arc<dyn MediaAudioTap>>) {}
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
