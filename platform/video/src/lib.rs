//! Video FILE codec seam: encode raw frames (+ optional PCM audio) into an
//! MP4 on disk, and decode an MP4 back into raw frames (+ PCM audio).
//!
//! This is the platform-accelerated *offline/artifact* path. It is
//! deliberately free of `Cx` — any thread can construct and drive an encoder
//! or decoder without a running event loop. Lives in `makepad-platform-video` so AI
//! content / H3 mux does not pull the full UI platform crate.
//!
//! Backends:
//! - Windows: Media Foundation sink writer / source reader with hardware
//!   transforms enabled. The OS auto-selects whatever hardware codec MFT the
//!   machine has (NVIDIA NVENC/NVDEC, AMD VCN, Intel QuickSync) and falls back
//!   to the software MFT when no hardware engine exists. The seam is strictly
//!   vendor-neutral: which transform engaged is *reported* (see
//!   [`VideoFileEncoder::video_transform`]) but never required.
//! - macOS: AVFoundation — AVAssetReader / AVAssetWriter with VideoToolbox
//!   codecs (hardware H.264 + H.265 engines on Apple Silicon) and the system
//!   AAC codec for the audio track.
//! - Other platforms: stubs returning [`VideoFileError`] for now. The facade
//!   is shaped so an Android/Quest MediaCodec backend can slot in later.
//!
//! # Integration shape (AI content video backend, H3 et al)
//!
//! A video generation backend produces decoded RGB frames (e.g. VAE output,
//! one `&[u8]` of `w*h*3` per frame at a fixed fps) and optionally a PCM wav
//! track. The encoder here is the artifact producer:
//!
//! ```no_run
//! use makepad_video::*;
//!
//! fn encode(frames: &[Vec<u8>], wav_samples: &[i16], width: u32, height: u32) -> Result<(), VideoFileError> {
//!     let mut enc = VideoFileEncoder::new("out.mp4", VideoFileEncoderOptions {
//!         codec: VideoFileCodec::H265,
//!         width, height,
//!         fps_num: 24, fps_den: 1,
//!         video_bitrate_bps: 8_000_000,
//!         audio: Some(PcmAudioTrackOptions { sample_rate: 24_000, channels: 1, aac_bitrate_bps: 128_000 }),
//!         ..Default::default()
//!     })?;
//!     for frame in frames {
//!         enc.push_frame_rgb8(frame, None)?;   // None = timestamps derived from fps
//!     }
//!     enc.push_audio_i16(wav_samples)?;        // interleaved i16 PCM, AAC-encoded by the OS
//!     enc.finish()                             // finalized mp4 on disk
//! }
//! ```
//!
//! Frames can also be supplied pre-converted as NV12 (`push_frame_nv12`); the
//! RGB entry points use the converters in [`nv12`] with the encoder's
//! [`VideoColor`] (BT.709 limited range by default), which is also what the
//! stream and container are tagged with. Audio may be pushed
//! interleaved with video or in one block at the end for short clips.

pub mod annex_b;
mod audio_stream_decoder;
mod audio_stream_encoder;
#[cfg(any(test, not(any(all(target_os = "linux", not(makepad_os)), target_os = "windows", target_os = "macos"))))]
mod soft_audio_stream_decoder;
pub mod color;
pub mod hevc_config;
pub mod mp4_first_frame;
pub mod nv12;
#[cfg(any(test, target_vendor = "apple"))]
mod nv12_plane_layout;
// The avcC writer reads the H.264 SPS's format fields.
mod sps;
#[cfg(any(test, all(target_vendor = "apple", not(makepad_os))))]
mod web_video_format;
pub mod stream_debug;
pub mod stream_decoder;
pub mod stream_encoder;
pub mod surface;

pub use audio_stream_decoder::{AudioStreamDecoder, CloseRequest};
pub use audio_stream_encoder::AacStreamEncoder;
pub use color::{VideoColor, VideoColorUniforms, VideoMatrix, VideoPrimaries, VideoRange, VideoTransfer};
pub use stream_decoder::{DecodedFrame, DecodedPicture, PicturePlane, VideoStreamDecoder};
pub use stream_encoder::{EncodeTimings, EncodedPacket, EncoderCaps, QpGrid, StreamTile, StreamTuning, StreamVideoCodec, VideoStreamEncoder, VideoStreamEncoderOptions};
pub use surface::{CompletionSource, GpuCompletion, SourceAnswer, SurfaceFormat, SurfaceHandle, SurfaceKind, SyncFile};

use std::fmt;

/// Whether both VP8 packet directions are installed. The first call loads
/// the codec runtime, so prime the cache on a worker before negotiation.
pub fn vp8_available() -> bool {
    #[cfg(all(target_os = "linux", not(makepad_os)))]
    {
        static AVAILABLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *AVAILABLE.get_or_init(|| linux_gst_sys::LibGst::get().is_some_and(|gst| {
            ["appsrc", "videoconvert", "vp8enc", "vp8dec", "appsink"].iter().all(|name| gst.has_element(name))
        }))
    }
    #[cfg(not(all(target_os = "linux", not(makepad_os))))]
    { false }
}

/// Codec for the encoded video stream. H.265/HEVC is the primary target
/// (hardware-decodable on Quest-class devices, ~40% smaller); H.264 is the
/// compatibility fallback.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VideoFileCodec {
    H265,
    H264,
    /// H.265 with an alpha layer (a transparent overlay): BGRA pictures in,
    /// premultiplied, the alpha kept. Only where the OS encoder writes it
    /// (VideoToolbox); elsewhere opening the encoder says so.
    H265Alpha,
}

/// Options for the optional AAC audio track, fed as 16-bit interleaved PCM.
#[derive(Clone, Copy, Debug)]
pub struct PcmAudioTrackOptions {
    pub sample_rate: u32,
    /// 1 (mono) or 2 (stereo).
    pub channels: u16,
    /// Target AAC bitrate in bits/second. Snapped to the nearest rate the
    /// platform AAC encoder supports (96/128/160/192 kbps on Windows).
    pub aac_bitrate_bps: u32,
}

impl Default for PcmAudioTrackOptions {
    fn default() -> Self {
        Self {
            sample_rate: 48000,
            channels: 2,
            aac_bitrate_bps: 128_000,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct VideoFileEncoderOptions {
    pub codec: VideoFileCodec,
    /// Frame width in pixels. Must be even (4:2:0 chroma).
    pub width: u32,
    /// Frame height in pixels. Must be even (4:2:0 chroma).
    pub height: u32,
    pub fps_num: u32,
    pub fps_den: u32,
    pub video_bitrate_bps: u32,
    pub audio: Option<PcmAudioTrackOptions>,
    /// Every frame an IDR/key frame (GOP size 1). Costs bitrate but makes
    /// the file cheaply decodable at ANY frame in ANY order — reverse and
    /// bounce playback never forward-decode a GOP to reach a frame.
    pub keyframe_only: bool,
    /// The colour the pushed RGB is converted to and the stream and
    /// container are tagged with (pushed NV12 must already be in it).
    /// The pictures are BT.709 SDR light; another primaries is converted on
    /// the GPU before the frames are pushed (the RGB entry points only apply
    /// the matrix and range, and refuse an HDR transfer: HDR frames are
    /// pushed as NV12 already in the colour).
    pub color: VideoColor,
}

impl Default for VideoFileEncoderOptions {
    fn default() -> Self {
        Self {
            codec: VideoFileCodec::H265,
            width: 0,
            height: 0,
            fps_num: 30,
            fps_den: 1,
            video_bitrate_bps: 8_000_000,
            audio: None,
            keyframe_only: false,
            color: VideoColor::BT709,
        }
    }
}

/// Error from the video file codec seam. `code` carries the platform error
/// (HRESULT on Windows) when one exists.
#[derive(Clone, Debug)]
pub struct VideoFileError {
    pub context: String,
    pub code: Option<i32>,
}

impl VideoFileError {
    pub fn new(context: impl Into<String>) -> Self {
        Self {
            context: context.into(),
            code: None,
        }
    }

    pub fn with_code(context: impl Into<String>, code: i32) -> Self {
        Self {
            context: context.into(),
            code: Some(code),
        }
    }
}

impl fmt::Display for VideoFileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.code {
            Some(code) => write!(f, "{} (os error {:#010x})", self.context, code as u32),
            None => write!(f, "{}", self.context),
        }
    }
}

impl std::error::Error for VideoFileError {}

/// Which codec transform the platform actually engaged for the video stream.
#[derive(Clone, Debug)]
pub struct VideoTransformInfo {
    /// Friendly name of the transform when the platform exposes one.
    pub name: String,
    /// True when a hardware codec engine (vendor-neutral: NVENC / VCN /
    /// QuickSync / ...) is doing the work; false = software fallback.
    pub is_hardware: bool,
}

#[cfg(target_os = "windows")]
mod windows_encoder;
#[cfg(target_os = "windows")]
mod windows_decoder;
#[cfg(target_os = "windows")]
mod windows_mft;
#[cfg(all(target_os = "windows", not(makepad_os)))]
mod windows_stream_encoder;
#[cfg(all(target_os = "windows", not(makepad_os)))]
mod windows_stream_decoder;
#[cfg(target_os = "windows")]
mod windows_audio_stream_decoder;
#[cfg(target_os = "windows")]
use windows_decoder::WindowsVideoFileDecoder as OsVideoFileDecoder;
#[cfg(target_os = "windows")]
use windows_encoder::WindowsVideoFileEncoder as OsVideoFileEncoder;

#[cfg(target_vendor = "apple")]
mod apple_decoder;
#[cfg(target_os = "macos")]
mod apple_audio_stream_decoder;
#[cfg(target_vendor = "apple")]
mod apple_encoder;
#[cfg(target_vendor = "apple")]
mod apple_intra_frame;
#[cfg(target_vendor = "apple")]
mod apple_texture_intake;
#[cfg(target_vendor = "apple")]
mod apple_bgra_reader;
#[cfg(target_vendor = "apple")]
pub use apple_bgra_reader::BgraFrameReader;
// Pure Rust and portable: the still writers that get bitstreams, not files (Apple, Android).
#[cfg(any(target_vendor = "apple", target_os = "android"))]
mod mp4_single_frame;
#[cfg(all(target_vendor = "apple", not(makepad_os)))]
mod apple_stream_encoder;
#[cfg(all(target_vendor = "apple", not(makepad_os)))]
mod apple_stream_decoder;
#[cfg(target_vendor = "apple")]
use apple_decoder::MacosVideoFileDecoder as OsVideoFileDecoder;
#[cfg(target_vendor = "apple")]
use apple_encoder::MacosVideoFileEncoder as OsVideoFileEncoder;

// Linux arm: GStreamer via dlopen (no -dev packages, no link dependency),
// software x264/x265 through the stock plugin set `tools/linux_deps.sh`
// installs. Same facade, same NV12 converters — see linux_encoder.rs /
// linux_decoder.rs for the stated limitations. WRITTEN-UNTESTED: awaiting
// the fleet's Linux verification pass.
#[cfg(all(target_os = "linux", not(makepad_os)))]
mod linux_gst_sys;
#[cfg(all(target_os = "linux", not(makepad_os)))]
mod linux_encoder;
#[cfg(all(target_os = "linux", not(makepad_os)))]
mod linux_decoder;
#[cfg(all(target_os = "linux", not(makepad_os)))]
mod linux_stream_decoder;
#[cfg(all(target_os = "linux", not(makepad_os)))]
mod linux_stream_encoder;
#[cfg(all(target_os = "linux", not(makepad_os)))]
use linux_decoder::LinuxVideoFileDecoder as OsVideoFileDecoder;
#[cfg(all(target_os = "linux", not(makepad_os)))]
use linux_encoder::LinuxVideoFileEncoder as OsVideoFileEncoder;

// Linux's and Android's stream encoders are the HAL's (Vulkan Video; MediaCodec), one op set.
#[cfg(any(all(target_os = "linux", not(makepad_os)), target_os = "android"))]
mod hal_stream_encoder;
#[cfg(target_os = "android")]
mod hal_stream_decoder;

#[cfg(any(makepad_os, all(test, feature = "makepados-bridge")))]
mod makepados_hwenc;
#[cfg(any(makepad_os, feature = "makepados-bridge"))]
mod makepados_hwdec;
#[cfg(any(makepad_os, feature = "makepados-bridge"))]
pub mod makepados_stream_decoder;
#[cfg(any(makepad_os, feature = "makepados-bridge"))]
pub mod makepados_stream_encoder;

// Android arm: NDK MediaExtractor + MediaCodec in the HAL host, reached through its ops.
#[cfg(target_os = "android")]
mod android_decoder;
#[cfg(target_os = "android")]
use android_decoder::AndroidVideoFileDecoder as OsVideoFileDecoder;

#[cfg(not(any(target_os = "windows", target_vendor = "apple", all(target_os = "linux", not(makepad_os)))))]
const UNSUPPORTED: &str = "video file codec is not implemented on this platform yet";

// ---------------------------------------------------------------------------
// Pictures from shared GPU textures
// ---------------------------------------------------------------------------

#[cfg(target_vendor = "apple")]
pub use apple_texture_intake::GpuPicture;

/// A picture ready for the encoder, in GPU memory (see [`GpuPictureMaker`]).
#[cfg(not(any(target_vendor = "apple", all(target_os = "linux", not(makepad_os)), target_os = "windows")))]
pub struct GpuPicture {
    pub width: u32,
    pub height: u32,
}

/// Linux: a picture is the region read back from the shared texture once, as
/// NV12 (the Linux encoder, x264, takes CPU memory anyway).
#[cfg(all(target_os = "linux", not(makepad_os)))]
pub struct GpuPicture {
    pub width: u32,
    pub height: u32,
    nv12: Vec<u8>,
}

/// Windows: a picture is the region copied on the GPU into a texture of its own (BGRA, on the
/// HAL's shared-texture device); pushing it converts and scales it to the track's NV12 on the
/// GPU (one D3D11 video-processor blit) for the encoder. No pixel crosses the CPU.
#[cfg(target_os = "windows")]
pub struct GpuPicture {
    pub width: u32,
    pub height: u32,
    texture: windows::Win32::Graphics::Direct3D11::ID3D11Texture2D,
}

// SAFETY: a texture of a multithread-protected device; a recorder makes it on one worker and
// encodes it on another, never both at once
#[cfg(target_os = "windows")]
unsafe impl Send for GpuPicture {}

/// Makes encoder pictures from shared GPU textures: a region of the texture
/// (the platform's shared-texture handle: an IOSurface id on macOS) copied
/// and converted to the encoder's format on the GPU, no CPU copy. The
/// texture may be written again as soon as `picture` returns; the picture
/// is pushed with [`VideoFileEncoder::push_gpu_picture`] whenever the
/// caller is ready (a recorder holding pictures for their sound).
pub struct GpuPictureMaker {
    #[cfg(target_vendor = "apple")]
    intake: apple_texture_intake::TextureIntake,
}

impl GpuPictureMaker {
    pub fn new() -> Result<GpuPictureMaker, VideoFileError> {
        #[cfg(target_vendor = "apple")]
        return Ok(GpuPictureMaker { intake: apple_texture_intake::TextureIntake::new()? });
        #[cfg(target_os = "windows")]
        makepad_hal::shared_texture::prepare();
        #[cfg(any(all(target_os = "linux", not(makepad_os)), target_os = "windows"))]
        return Ok(GpuPictureMaker {});
        #[cfg(not(any(target_vendor = "apple", all(target_os = "linux", not(makepad_os)), target_os = "windows")))]
        return Err(VideoFileError::new("GPU pictures are not implemented on this platform yet"));
    }

    /// Whether [`Self::nv12_picture`] and [`Self::bgra_picture`] work here.
    pub const TAKES_PLANES: bool = cfg!(target_vendor = "apple");

    /// A `width` x `height` NV12 picture whose planes the shared texture
    /// `handle` holds, laid out as BGRA8 texels: `width.div_ceil(4)` texels
    /// a row, each 4 bytes of a plane row in memory order, the `height` luma
    /// rows and then the `height / 2` interleaved chroma rows (a GPU pass's
    /// conversion of a picture). Copied on the GPU into the encoder's NV12
    /// buffer, nothing converted; the planes are in `color`'s matrix and
    /// range. Apple only ([`Self::TAKES_PLANES`]).
    pub fn nv12_picture(&mut self, handle: u64, width: u32, height: u32, color: VideoColor) -> Result<GpuPicture, VideoFileError> {
        #[cfg(target_vendor = "apple")]
        return unsafe { self.intake.nv12_picture(handle, 0, width, height, color.range == VideoRange::Full) };
        #[cfg(not(target_vendor = "apple"))]
        {
            let _ = (handle, width, height, color);
            return Err(VideoFileError::new("NV12 pictures from shared textures are not implemented on this platform yet"));
        }
    }

    /// `region` of the shared texture as a BGRA picture, its alpha kept
    /// (for [`VideoFileCodec::H265Alpha`]). Apple only ([`Self::TAKES_PLANES`]).
    pub fn bgra_picture(&mut self, handle: u64, region: [u32; 4]) -> Result<GpuPicture, VideoFileError> {
        #[cfg(target_vendor = "apple")]
        return unsafe { self.intake.bgra_picture(handle, region) };
        #[cfg(not(target_vendor = "apple"))]
        {
            let _ = (handle, region);
            return Err(VideoFileError::new("BGRA pictures from shared textures are not implemented on this platform yet"));
        }
    }

    /// `region` is `x, y, width, height` of the texture; its sides even.
    pub fn picture(&mut self, handle: u64, region: [u32; 4]) -> Result<GpuPicture, VideoFileError> {
        if region[2] % 2 != 0 || region[3] % 2 != 0 {
            return Err(VideoFileError::new(format!("a {}x{} picture cannot be NV12 (its sides must be even)", region[2], region[3])));
        }
        #[cfg(target_vendor = "apple")]
        return unsafe { self.intake.picture(handle, region) };
        #[cfg(all(target_os = "linux", not(makepad_os)))]
        return read_picture(handle, region);
        #[cfg(target_os = "windows")]
        return makepad_hal::shared_texture::picture(handle, region)
            .map(|texture| GpuPicture { width: region[2], height: region[3], texture })
            .map_err(|e| VideoFileError::new(format!("picture of shared texture {handle:#x}: {e}")));
        #[cfg(not(any(target_vendor = "apple", all(target_os = "linux", not(makepad_os)), target_os = "windows")))]
        {
            let _ = handle;
            return Err(VideoFileError::new("GPU pictures are not implemented on this platform yet"));
        }
    }
}

/// The region's BGRA pixels of a shared texture. Linux: `handle` is a DMA-BUF
/// registered with `makepad_hal::dmabuf::copy` (a frame ring's slot).
#[cfg(all(target_os = "linux", not(makepad_os)))]
fn read_shared_bgra(handle: u64, region: [u32; 4], out: &mut [u8]) -> bool {
    makepad_hal::dmabuf::hal_dmabuf_read(handle, &region, out) == out.len() as i64
}

/// A picture of a shared texture's region, read back once and made NV12.
#[cfg(all(target_os = "linux", not(makepad_os)))]
fn read_picture(handle: u64, region: [u32; 4]) -> Result<GpuPicture, VideoFileError> {
    let (width, height) = (region[2], region[3]);
    let mut bgra = vec![0u8; width as usize * height as usize * 4];
    if !read_shared_bgra(handle, region, &mut bgra) {
        return Err(VideoFileError::new(format!("cannot read shared texture {handle} {region:?}")));
    }
    for px in bgra.chunks_exact_mut(4) {
        px.swap(0, 2);
    }
    let mut nv12 = Vec::new();
    nv12::rgbx_to_nv12(&bgra, width, height, 4, VideoColor::BT709, &mut nv12);
    Ok(GpuPicture { width, height, nv12 })
}

/// Nearest-sample an NV12 picture to `width` x `height` (both even).
#[cfg(all(target_os = "linux", not(makepad_os)))]
fn nv12_resample(src: &[u8], sw: u32, sh: u32, width: u32, height: u32) -> Vec<u8> {
    let (sw, sh, w, h) = (sw as usize, sh as usize, width as usize, height as usize);
    let mut out = vec![0u8; nv12::nv12_frame_size(width, height)];
    let (y_out, uv_out) = out.split_at_mut(w * h);
    let (y_in, uv_in) = src.split_at(sw * sh);
    for y in 0..h {
        let sy = y * sh / h;
        for x in 0..w {
            y_out[y * w + x] = y_in[sy * sw + x * sw / w];
        }
    }
    for y in 0..h / 2 {
        let sy = y * (sh / 2) / (h / 2);
        for x in 0..w / 2 {
            let sx = x * (sw / 2) / (w / 2);
            uv_out[y * w + x * 2] = uv_in[sy * sw + sx * 2];
            uv_out[y * w + x * 2 + 1] = uv_in[sy * sw + sx * 2 + 1];
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Encoder facade
// ---------------------------------------------------------------------------

pub struct VideoFileEncoder {
    options: VideoFileEncoderOptions,
    #[cfg(any(target_os = "windows", target_vendor = "apple", all(target_os = "linux", not(makepad_os))))]
    os: OsVideoFileEncoder,
}

impl VideoFileEncoder {
    /// Create an mp4 encoder writing to `path`. The container is finalized by
    /// [`VideoFileEncoder::finish`]; dropping without `finish` attempts a
    /// best-effort finalize but reports no errors.
    pub fn new(path: &str, options: VideoFileEncoderOptions) -> Result<Self, VideoFileError> {
        Self::new_with(path, options, None)
    }

    /// The same encoder, writing the container in movie fragments
    /// `fragment_interval_secs` apart, so the file on disk is a readable
    /// movie while it is still being written: a recorder that a reader
    /// follows behind, opening the file afresh to see what has been
    /// fragmented so far. `finish` still indexes the whole movie. Apple
    /// honours the interval; the other platforms write one movie, readable
    /// only once finished.
    pub fn new_fragmented(
        path: &str,
        options: VideoFileEncoderOptions,
        fragment_interval_secs: f64,
    ) -> Result<Self, VideoFileError> {
        if !(fragment_interval_secs > 0.0) || !fragment_interval_secs.is_finite() {
            return Err(VideoFileError::new("invalid movie fragment interval"));
        }
        Self::new_with(path, options, Some(fragment_interval_secs))
    }

    fn new_with(
        path: &str,
        options: VideoFileEncoderOptions,
        fragment_interval_secs: Option<f64>,
    ) -> Result<Self, VideoFileError> {
        // Windows: the device frames of shared textures are read on is made before the first one
        #[cfg(target_os = "windows")]
        makepad_hal::shared_texture::prepare();
        if options.width == 0
            || options.height == 0
            || options.width % 2 != 0
            || options.height % 2 != 0
        {
            return Err(VideoFileError::new(format!(
                "invalid encoder frame size {}x{} (must be nonzero and even)",
                options.width, options.height
            )));
        }
        if options.fps_num == 0 || options.fps_den == 0 {
            return Err(VideoFileError::new("invalid encoder fps 0"));
        }
        if let Some(audio) = &options.audio {
            if audio.sample_rate == 0 || !(audio.channels == 1 || audio.channels == 2) {
                return Err(VideoFileError::new(format!(
                    "invalid audio track options: {} Hz, {} channels",
                    audio.sample_rate, audio.channels
                )));
            }
        }
        // Media Foundation and GStreamer have no encoder that writes HEVC's alpha layer.
        #[cfg(not(target_vendor = "apple"))]
        if options.codec == VideoFileCodec::H265Alpha {
            return Err(VideoFileError::new("HEVC with alpha: this platform's video encoder cannot write an alpha layer"));
        }
        #[cfg(target_vendor = "apple")]
        {
            let os = OsVideoFileEncoder::new_with(path, &options, fragment_interval_secs)?;
            return Ok(Self { options, os });
        }
        #[cfg(any(target_os = "windows", all(target_os = "linux", not(makepad_os))))]
        {
            let _ = fragment_interval_secs;
            let os = OsVideoFileEncoder::new(path, &options)?;
            return Ok(Self { options, os });
        }
        #[cfg(not(any(target_os = "windows", target_vendor = "apple", all(target_os = "linux", not(makepad_os)))))]
        {
            let _ = (path, fragment_interval_secs);
            return Err(VideoFileError::new(UNSUPPORTED));
        }
    }

    pub fn options(&self) -> &VideoFileEncoderOptions {
        &self.options
    }

    /// The codec transform the platform selected for the video stream, when
    /// known. Resolved during `new`.
    pub fn video_transform(&self) -> Option<&VideoTransformInfo> {
        #[cfg(any(target_os = "windows", target_vendor = "apple", all(target_os = "linux", not(makepad_os))))]
        return self.os.video_transform();
        #[cfg(not(any(target_os = "windows", target_vendor = "apple", all(target_os = "linux", not(makepad_os)))))]
        return None;
    }

    /// Push one frame of tightly packed RGB, `width*height*3` bytes.
    /// `pts_100ns: None` derives the timestamp from the frame counter and fps.
    pub fn push_frame_rgb8(&mut self, rgb: &[u8], pts_100ns: Option<i64>) -> Result<(), VideoFileError> {
        let expected = self.options.width as usize * self.options.height as usize * 3;
        if rgb.len() != expected {
            return Err(VideoFileError::new(format!(
                "rgb frame size {} != expected {} ({}x{}x3)",
                rgb.len(),
                expected,
                self.options.width,
                self.options.height
            )));
        }
        #[cfg(any(target_os = "windows", target_vendor = "apple", all(target_os = "linux", not(makepad_os))))]
        return self.os.push_frame_rgb(rgb, 3, pts_100ns);
        #[cfg(not(any(target_os = "windows", target_vendor = "apple", all(target_os = "linux", not(makepad_os)))))]
        {
            let _ = pts_100ns;
            return Err(VideoFileError::new(UNSUPPORTED));
        }
    }

    /// Push one frame of tightly packed RGBA, `width*height*4` bytes: alpha
    /// ignored, except by [`VideoFileCodec::H265Alpha`], which keeps it
    /// (premultiplied).
    pub fn push_frame_rgba8(&mut self, rgba: &[u8], pts_100ns: Option<i64>) -> Result<(), VideoFileError> {
        let expected = self.options.width as usize * self.options.height as usize * 4;
        if rgba.len() != expected {
            return Err(VideoFileError::new(format!(
                "rgba frame size {} != expected {} ({}x{}x4)",
                rgba.len(),
                expected,
                self.options.width,
                self.options.height
            )));
        }
        #[cfg(any(target_os = "windows", target_vendor = "apple", all(target_os = "linux", not(makepad_os))))]
        return self.os.push_frame_rgb(rgba, 4, pts_100ns);
        #[cfg(not(any(target_os = "windows", target_vendor = "apple", all(target_os = "linux", not(makepad_os)))))]
        {
            let _ = pts_100ns;
            return Err(VideoFileError::new(UNSUPPORTED));
        }
    }

    /// Push one frame of tightly packed NV12 (`nv12::nv12_frame_size` bytes).
    pub fn push_frame_nv12(&mut self, nv12: &[u8], pts_100ns: Option<i64>) -> Result<(), VideoFileError> {
        let expected = nv12::nv12_frame_size(self.options.width, self.options.height);
        if nv12.len() != expected {
            return Err(VideoFileError::new(format!(
                "nv12 frame size {} != expected {}",
                nv12.len(),
                expected
            )));
        }
        #[cfg(any(target_os = "windows", target_vendor = "apple", all(target_os = "linux", not(makepad_os))))]
        return self.os.push_frame_nv12(nv12, pts_100ns);
        #[cfg(not(any(target_os = "windows", target_vendor = "apple", all(target_os = "linux", not(makepad_os)))))]
        {
            let _ = pts_100ns;
            return Err(VideoFileError::new(UNSUPPORTED));
        }
    }

    /// Push a picture made by a [`GpuPictureMaker`] (any time after it was
    /// made; it stays the caller's).
    pub fn push_gpu_picture(&mut self, picture: &GpuPicture, pts_100ns: Option<i64>) -> Result<(), VideoFileError> {
        #[cfg(target_vendor = "apple")]
        return self.os.push_gpu_picture(picture, pts_100ns);
        #[cfg(target_os = "windows")]
        {
            let device = makepad_hal::shared_texture::device().map_err(VideoFileError::new)?;
            self.os.use_nv12_textures(&device)?;
            let nv12 = makepad_hal::shared_texture::to_nv12(&picture.texture, self.options.width, self.options.height)
                .map_err(|e| VideoFileError::new(format!("picture to NV12: {e}")))?;
            return self.os.push_d3d11_texture(&nv12, pts_100ns);
        }
        #[cfg(all(target_os = "linux", not(makepad_os)))]
        {
            let (w, h) = (self.options.width, self.options.height);
            if picture.width == w && picture.height == h {
                return self.os.push_frame_nv12(&picture.nv12, pts_100ns);
            }
            let scaled = nv12_resample(&picture.nv12, picture.width, picture.height, w, h);
            return self.os.push_frame_nv12(&scaled, pts_100ns);
        }
        #[cfg(not(any(target_vendor = "apple", all(target_os = "linux", not(makepad_os)), target_os = "windows")))]
        {
            let _ = (picture, pts_100ns);
            return Err(VideoFileError::new("GPU pictures are not implemented on this platform yet"));
        }
    }

    /// Push one frame straight from a shared GPU texture: `handle` is the
    /// platform's shared-texture handle (an IOSurface id on macOS, what
    /// `Cx::shared_texture_handle` and the hosted frame rings carry) and
    /// `region` (`x, y, width, height`) the part of it that is the picture.
    /// The region is copied and converted on the GPU (see
    /// [`GpuPictureMaker`]) and scaled to the track's size by the encoder;
    /// no pixel crosses the CPU. The texture may be written again as soon
    /// as this returns.
    pub fn push_frame_shared_texture(&mut self, handle: u64, region: [u32; 4], pts_100ns: Option<i64>) -> Result<(), VideoFileError> {
        #[cfg(target_vendor = "apple")]
        return self.os.push_shared_texture(handle, region, pts_100ns);
        #[cfg(any(all(target_os = "linux", not(makepad_os)), target_os = "windows"))]
        {
            let picture = GpuPictureMaker::new()?.picture(handle, region)?;
            return self.push_gpu_picture(&picture, pts_100ns);
        }
        #[cfg(not(any(target_vendor = "apple", all(target_os = "linux", not(makepad_os)), target_os = "windows")))]
        {
            let _ = (handle, region, pts_100ns);
            return Err(VideoFileError::new("encoding from a shared texture is not implemented on this platform yet"));
        }
    }

    /// Push one frame as a `CVPixelBuffer` (BGRA or NV12, IOSurface-backed
    /// for a copy-free path; any size, VideoToolbox scales it to the
    /// track's). Nothing is converted or copied on the CPU: the buffer goes
    /// to the encoder as is, and the encoder retains it until it is encoded.
    ///
    /// # Safety
    /// `pixel_buffer` must be a valid `CVPixelBufferRef` for the call.
    #[cfg(target_vendor = "apple")]
    pub unsafe fn push_frame_pixel_buffer(
        &mut self,
        pixel_buffer: makepad_apple_sys::CVPixelBufferRef,
        pts_100ns: Option<i64>,
    ) -> Result<(), VideoFileError> {
        unsafe { self.os.push_pixel_buffer(pixel_buffer, pts_100ns) }
    }

    /// Windows: an encoder fed BGRA8 `ID3D11Texture2D`s of
    /// `source_width` x `source_height` on `device`, scaled to the track's
    /// size and converted on the GPU by Media Foundation (no CPU readback).
    /// Frames go in with [`Self::push_frame_d3d11_texture`], or as RGBA bytes
    /// of the source's size with [`Self::push_frame_d3d11_rgba8`].
    #[cfg(target_os = "windows")]
    pub fn new_d3d11(
        path: &str,
        options: VideoFileEncoderOptions,
        device: &windows::Win32::Graphics::Direct3D11::ID3D11Device,
        source_width: u32,
        source_height: u32,
    ) -> Result<Self, VideoFileError> {
        if options.width == 0 || options.height == 0 || options.width % 2 != 0 || options.height % 2 != 0 {
            return Err(VideoFileError::new(format!(
                "invalid encoder frame size {}x{} (must be nonzero and even)",
                options.width, options.height
            )));
        }
        if options.fps_num == 0 || options.fps_den == 0 {
            return Err(VideoFileError::new("invalid encoder fps 0"));
        }
        let os = OsVideoFileEncoder::new_d3d11(path, &options, device, source_width, source_height)?;
        Ok(Self { options, os })
    }

    /// Windows, an encoder from [`Self::new_d3d11`]: encode `texture` as the
    /// next frame. Media Foundation holds a reference to the texture until
    /// it has read it; do not write the texture while its reference count
    /// says someone else still holds it.
    #[cfg(target_os = "windows")]
    pub fn push_frame_d3d11_texture(
        &mut self,
        texture: &windows::Win32::Graphics::Direct3D11::ID3D11Texture2D,
        pts_100ns: Option<i64>,
    ) -> Result<(), VideoFileError> {
        self.os.push_d3d11_texture(texture, pts_100ns)
    }

    /// Windows, an encoder from [`Self::new_d3d11`]: a frame of tightly
    /// packed RGBA bytes at the source's size.
    #[cfg(target_os = "windows")]
    pub fn push_frame_d3d11_rgba8(&mut self, rgba: &[u8], pts_100ns: Option<i64>) -> Result<(), VideoFileError> {
        self.os.push_d3d11_rgba8(rgba, pts_100ns)
    }

    /// Push interleaved 16-bit PCM for the audio track. Timestamps are derived
    /// from the running sample count. Requires `options.audio`.
    pub fn push_audio_i16(&mut self, samples: &[i16]) -> Result<(), VideoFileError> {
        let Some(audio) = self.options.audio else {
            return Err(VideoFileError::new(
                "push_audio_i16 called but encoder was created without an audio track",
            ));
        };
        if samples.len() % audio.channels as usize != 0 {
            return Err(VideoFileError::new(format!(
                "audio sample count {} not a multiple of {} channels",
                samples.len(),
                audio.channels
            )));
        }
        #[cfg(any(target_os = "windows", target_vendor = "apple", all(target_os = "linux", not(makepad_os))))]
        return self.os.push_audio_i16(samples);
        #[cfg(not(any(target_os = "windows", target_vendor = "apple", all(target_os = "linux", not(makepad_os)))))]
        return Err(VideoFileError::new(UNSUPPORTED));
    }

    /// Flush and finalize the container. Must be called for a playable mp4.
    pub fn finish(mut self) -> Result<(), VideoFileError> {
        #[cfg(any(target_os = "windows", target_vendor = "apple", all(target_os = "linux", not(makepad_os))))]
        return self.os.finish();
        #[cfg(not(any(target_os = "windows", target_vendor = "apple", all(target_os = "linux", not(makepad_os)))))]
        {
            let _ = &mut self;
            return Err(VideoFileError::new(UNSUPPORTED));
        }
    }
}

// ---------------------------------------------------------------------------
// Decoder facade
// ---------------------------------------------------------------------------

/// Stream information for an opened video file.
#[derive(Clone, Debug)]
pub struct VideoFileInfo {
    pub width: u32,
    pub height: u32,
    pub fps_num: u32,
    pub fps_den: u32,
    /// Total duration in 100ns units (0 when the container does not report one).
    pub duration_100ns: i64,
    /// The compressed video codec when it is one we name.
    pub video_codec: Option<VideoFileCodec>,
    /// FourCC / first GUID dword of the compressed video subtype, for diagnostics.
    pub video_codec_fourcc: u32,
    pub has_audio: bool,
    pub audio_sample_rate: u32,
    pub audio_channels: u16,
    /// What the stream says its colour is (the container, else the
    /// bitstream), unspecified properties guessed from the size.
    pub color: VideoColor,
}

/// One decoded video frame: tightly packed NV12, stride == width.
pub struct DecodedVideoFrame {
    pub pts_100ns: i64,
    pub width: u32,
    pub height: u32,
    pub nv12: Vec<u8>,
    /// The colour of these bytes: the stream's, in the range the decoder
    /// delivered.
    pub color: VideoColor,
}

impl DecodedVideoFrame {
    /// Convert to tightly packed RGB8 (matrix and range; see [`nv12`]).
    pub fn to_rgb8(&self) -> Vec<u8> {
        let mut out = Vec::new();
        nv12::nv12_to_rgb8(&self.nv12, self.width, self.height, self.color, &mut out);
        out
    }
}

/// Hardware-decodes the FIRST video frame of an in-memory mp4/mov — no temp
/// file anywhere. Windows reads the container through a Media Foundation
/// source reader over an in-RAM byte stream (hardware transforms enabled,
/// same path as [`VideoFileDecoder::open`]); macOS demuxes the first sample
/// with [`mp4_first_frame`] and feeds it to the VideoToolbox stream decoder;
/// Linux demuxes it the same way and decodes it on an idle GStreamer stream
/// decoder (a pipeline that stays up from picture to picture).
pub fn decode_first_frame_from_bytes(bytes: &[u8]) -> Result<DecodedVideoFrame, VideoFileError> {
    decode_first_frame_from_bytes_with(bytes, &CloseRequest::default())
}

/// Decode the first picture, allowing the owner to cancel a wait on a Linux still decoder.
pub fn decode_first_frame_from_bytes_with(bytes: &[u8], close: &CloseRequest) -> Result<DecodedVideoFrame, VideoFileError> {
    // On Apple this checks before demux and decode. Once inside VideoToolbox its
    // synchronous frame wait cannot be interrupted.
    #[cfg(any(target_vendor = "apple", all(target_os = "linux", not(makepad_os))))]
    if close.is_closed() {
        return Err(VideoFileError::new("still decoder closed"));
    }
    #[cfg(not(any(target_vendor = "apple", all(target_os = "linux", not(makepad_os)))))]
    let _ = close;
    #[cfg(target_os = "windows")]
    {
        // The Media Foundation file reader has no cancellation check.
        let mut decoder = VideoFileDecoder::open_bytes(bytes)?;
        return decoder
            .next_frame()?
            .ok_or_else(|| VideoFileError::new("first frame decode: container has no frames"));
    }
    #[cfg(target_vendor = "apple")]
    {
        let au = mp4_first_frame::first_access_unit(bytes)?;
        let mut decoder = VideoStreamDecoder::new(au.codec)?;
        let mut frames = decoder.push_packet(&au.annex_b, 0)?;
        if frames.is_empty() {
            frames = decoder.flush()?;
        }
        let frame = frames
            .into_iter()
            .next()
            .ok_or_else(|| VideoFileError::new("first frame decode: decoder produced no frame"))?;
        return Ok(DecodedVideoFrame {
            pts_100ns: frame.pts_100ns,
            width: frame.width,
            height: frame.height,
            nv12: frame.nv12,
            // the stream decoder delivers the stream's own range
            color: au.color,
        });
    }
    #[cfg(all(target_os = "linux", not(makepad_os)))]
    {
        return decode_still(&mp4_first_frame::first_access_unit(bytes)?, close);
    }
    #[cfg(target_os = "android")]
    {
        let au = mp4_first_frame::first_access_unit(bytes)?;
        if au.codec != stream_encoder::StreamVideoCodec::Hevc {
            return Err(VideoFileError::new("first frame decode: the phone decodes HEVC stills only"));
        }
        let nv12 = android_hevc::decode(&au.annex_b, au.width, au.height)?;
        return Ok(DecodedVideoFrame { pts_100ns: 0, width: au.width, height: au.height, nv12, color: au.color });
    }
    #[cfg(not(any(target_os = "windows", target_vendor = "apple", target_os = "android", all(target_os = "linux", not(makepad_os)))))]
    {
        let _ = bytes;
        Err(VideoFileError::new(
            "in-memory first frame decode is not implemented on this platform yet",
        ))
    }
}

/// Linux: a single picture's access unit decoded on an idle stream decoder.
#[cfg(all(target_os = "linux", not(makepad_os)))]
fn decode_still(au: &mp4_first_frame::FirstAccessUnit, close: &CloseRequest) -> Result<DecodedVideoFrame, VideoFileError> {
    let frame = linux_stream_decoder::decode_still(au, close)?;
    // the stream decoder delivers the stream's own range
    Ok(DecodedVideoFrame { pts_100ns: 0, width: frame.width, height: frame.height, nv12: frame.nv12, color: au.color })
}

/// The first video frame of a file: what a still reader wants. On Linux an
/// mp4/mov of H.264 or HEVC is demuxed here (its `moov` and first sample
/// read, the media data left on disk) and decoded on an idle stream decoder;
/// any other file goes through a file pipeline, whose demuxers read it.
pub fn decode_first_frame_from_file(path: &str) -> Result<DecodedVideoFrame, VideoFileError> {
    #[cfg(all(target_os = "linux", not(makepad_os)))]
    if let Ok(au) = mp4_first_frame::first_access_unit_from_file(path) {
        return decode_still(&au, &CloseRequest::default());
    }
    let mut decoder = VideoFileDecoder::open(path)?;
    decoder.next_frame()?.ok_or_else(|| VideoFileError::new(format!("no frame in {path}")))
}

/// The largest frame (width, height) this machine's HEVC encoder takes, where the platform
/// caps it below what a still writer may ask for: a phone (the Pixel's stops at 3840x2176).
/// `None` = no cap known (the desktops' encoders take any still size we write).
pub fn hevc_encoder_max_size() -> Option<(u32, u32)> {
    #[cfg(target_os = "android")]
    {
        let mut out = [0u8; 8];
        if makepad_hal::hal_hevc_encoder_max(&mut out) == 8 {
            let w = u32::from_le_bytes(out[..4].try_into().unwrap());
            let h = u32::from_le_bytes(out[4..].try_into().unwrap());
            return Some((w, h));
        }
        return Some((0, 0));
    }
    #[cfg(not(target_os = "android"))]
    None
}

/// The phone's HEVC codec through the HAL's `hal_hevc_*` ops (AMediaCodec in the host).
#[cfg(target_os = "android")]
mod android_hevc {
    use crate::android_decoder::{next_id, take};
    use crate::VideoFileError;

    /// (parameter sets, frame), both Annex-B.
    pub fn encode(nv12: &[u8], width: u32, height: u32, bitrate: u32) -> Result<(Vec<u8>, Vec<u8>), VideoFileError> {
        let id = next_id();
        let packed = take(id, makepad_hal::hal_hevc_encode(id, nv12, width, height, bitrate))?;
        let config_len = packed.get(..4).map(|b| u32::from_le_bytes(b.try_into().unwrap()) as usize).unwrap_or(usize::MAX);
        if packed.len() < 4 + config_len {
            return Err(VideoFileError::new("HEVC: a short encoder result"));
        }
        Ok((packed[4..4 + config_len].to_vec(), packed[4 + config_len..].to_vec()))
    }

    pub fn decode(annex_b: &[u8], width: u32, height: u32) -> Result<Vec<u8>, VideoFileError> {
        let id = next_id();
        take(id, makepad_hal::hal_hevc_decode(id, annex_b, width, height))
    }
}

/// One decoded chunk of interleaved 16-bit PCM audio.
pub struct DecodedAudioChunk {
    pub pts_100ns: i64,
    pub sample_rate: u32,
    pub channels: u16,
    pub samples: Vec<i16>,
}

pub struct VideoFileDecoder {
    #[cfg(any(target_os = "windows", target_vendor = "apple", all(target_os = "linux", not(makepad_os)), target_os = "android"))]
    os: OsVideoFileDecoder,
    /// Where [`VideoFileDecoder::seek`]'s discard loop stopped: the frame and
    /// chunk it kept, handed to the next `next_frame`/`next_audio` call. Held
    /// here rather than in each backend so the "first at or after the target"
    /// rule is written once and cannot drift between platforms.
    #[cfg(any(target_os = "windows", target_vendor = "apple", all(target_os = "linux", not(makepad_os)), target_os = "android"))]
    pending_video: Option<DecodedVideoFrame>,
    #[cfg(any(target_os = "windows", target_vendor = "apple", all(target_os = "linux", not(makepad_os)), target_os = "android"))]
    pending_audio: Option<DecodedAudioChunk>,
    #[cfg(not(any(target_os = "windows", target_vendor = "apple", all(target_os = "linux", not(makepad_os)), target_os = "android")))]
    info: VideoFileInfo,
}

impl VideoFileDecoder {
    /// Open a container for decoding, picture and sound. Every platform
    /// opener here wants a picture and refuses a file with none; for a
    /// file that has only sound, see [`Self::open_audio`].
    pub fn open(path: &str) -> Result<Self, VideoFileError> {
        #[cfg(any(target_os = "windows", target_vendor = "apple", all(target_os = "linux", not(makepad_os)), target_os = "android"))]
        {
            let os = OsVideoFileDecoder::open(path)?;
            return Ok(Self {
                os,
                pending_video: None,
                pending_audio: None,
            });
        }
        #[cfg(not(any(target_os = "windows", target_vendor = "apple", all(target_os = "linux", not(makepad_os)), target_os = "android")))]
        {
            let _ = path;
            return Err(VideoFileError::new(UNSUPPORTED));
        }
    }

    /// Open a container for its SOUND alone: the audio stream is
    /// configured and no picture is negotiated at all.
    ///
    /// Every platform opener behind [`Self::open`] demands a video track
    /// before it looks at an audio one, so a file that has no picture
    /// cannot be opened for the sound it does have. `info()` reports
    /// width 0, height 0 and no video codec; `next_frame` is
    /// end-of-stream from the first call.
    pub fn open_audio(path: &str) -> Result<Self, VideoFileError> {
        // The same split as every other entry point in this file: the Apple
        // decoder is built for every Apple target, not macOS alone. Guarded
        // by `target_os = "macos"` this fell through to `UNSUPPORTED` on
        // iOS and tvOS, a constant those targets do not have.
        #[cfg(any(target_os = "windows", target_vendor = "apple", all(target_os = "linux", not(makepad_os)), target_os = "android"))]
        {
            let os = OsVideoFileDecoder::open_audio(path)?;
            return Ok(Self {
                os,
                pending_video: None,
                pending_audio: None,
            });
        }
        #[cfg(not(any(target_os = "windows", target_vendor = "apple", all(target_os = "linux", not(makepad_os)), target_os = "android")))]
        {
            let _ = path;
            return Err(VideoFileError::new(UNSUPPORTED));
        }
    }

    /// Open an in-memory mp4 for decoding, never touching the filesystem.
    /// Windows only: Media Foundation reads any container from a RAM byte
    /// stream; the other platforms' demuxers are file-bound, so a single
    /// frame goes through [`decode_first_frame_from_bytes`] instead.
    #[cfg(target_os = "windows")]
    pub fn open_bytes(bytes: &[u8]) -> Result<Self, VideoFileError> {
        let os = OsVideoFileDecoder::open_bytes(bytes)?;
        Ok(Self {
            os,
            pending_video: None,
            pending_audio: None,
        })
    }

    pub fn info(&self) -> &VideoFileInfo {
        #[cfg(any(target_os = "windows", target_vendor = "apple", all(target_os = "linux", not(makepad_os)), target_os = "android"))]
        return self.os.info();
        #[cfg(not(any(target_os = "windows", target_vendor = "apple", all(target_os = "linux", not(makepad_os)), target_os = "android")))]
        return &self.info;
    }

    /// Pull the next decoded video frame; `Ok(None)` at end of stream.
    pub fn next_frame(&mut self) -> Result<Option<DecodedVideoFrame>, VideoFileError> {
        #[cfg(any(target_os = "windows", target_vendor = "apple", all(target_os = "linux", not(makepad_os)), target_os = "android"))]
        {
            if let Some(frame) = self.pending_video.take() {
                return Ok(Some(frame));
            }
            return self.os.next_frame();
        }
        #[cfg(not(any(target_os = "windows", target_vendor = "apple", all(target_os = "linux", not(makepad_os)), target_os = "android")))]
        return Err(VideoFileError::new(UNSUPPORTED));
    }

    /// Pull the next decoded PCM audio chunk; `Ok(None)` at end of stream.
    pub fn next_audio(&mut self) -> Result<Option<DecodedAudioChunk>, VideoFileError> {
        #[cfg(any(target_os = "windows", target_vendor = "apple", all(target_os = "linux", not(makepad_os)), target_os = "android"))]
        {
            if let Some(chunk) = self.pending_audio.take() {
                return Ok(Some(chunk));
            }
            return self.os.next_audio();
        }
        #[cfg(not(any(target_os = "windows", target_vendor = "apple", all(target_os = "linux", not(makepad_os)), target_os = "android")))]
        return Err(VideoFileError::new(UNSUPPORTED));
    }

    /// Position the decoder at `pts_100ns`: the next [`next_frame`] returns
    /// the first frame whose `pts_100ns` is >= the target, and the next
    /// [`next_audio`] the first chunk whose `pts_100ns` is >= the same target.
    /// Negative targets clamp to 0; a target past the end leaves both streams
    /// at end-of-stream (`Ok(None)`), not an error.
    ///
    /// Both platforms reach that frame the same way — land the demuxer at or
    /// before the target, then decode and discard forward — because neither OS
    /// seam can land on a non-sync sample directly. So the DECODE half of the
    /// cost is a property of the file: on an all-intra file
    /// (`VideoFileEncoderOptions::keyframe_only`) there is nothing to discard
    /// and a seek is one frame's work at any distance; on a GOP file it is the
    /// walk from the preceding key frame, up to a whole group. On top of that
    /// each platform pays a fixed repositioning cost, and on macOS that cost
    /// dominates — see `MacosVideoFileDecoder::seek_to`.
    ///
    /// [`next_frame`]: VideoFileDecoder::next_frame
    /// [`next_audio`]: VideoFileDecoder::next_audio
    pub fn seek(&mut self, pts_100ns: i64) -> Result<(), VideoFileError> {
        #[cfg(any(target_os = "windows", target_vendor = "apple", all(target_os = "linux", not(makepad_os)), target_os = "android"))]
        {
            let target = pts_100ns.max(0);
            // Anything held from a previous seek belongs to the old position.
            self.pending_video = None;
            self.pending_audio = None;
            self.os.seek_to(target)?;
            let has_audio = self.os.info().has_audio;
            // The backend put us at or before the target; walking forward from
            // there is what makes "at or after" exact. The frame we stop on is
            // the one the caller asked for, so it is kept rather than dropped.
            loop {
                match self.next_frame()? {
                    Some(frame) if frame.pts_100ns >= target => {
                        self.pending_video = Some(frame);
                        break;
                    }
                    Some(_) => {}
                    None => break,
                }
            }
            if has_audio {
                loop {
                    match self.next_audio()? {
                        Some(chunk) if chunk.pts_100ns >= target => {
                            self.pending_audio = Some(chunk);
                            break;
                        }
                        Some(_) => {}
                        None => break,
                    }
                }
            }
            return Ok(());
        }
        #[cfg(not(any(target_os = "windows", target_vendor = "apple", all(target_os = "linux", not(makepad_os)), target_os = "android")))]
        {
            let _ = pts_100ns;
            return Err(VideoFileError::new(UNSUPPORTED));
        }
    }
}

// ---------------------------------------------------------------------------
// Single still pictures
// ---------------------------------------------------------------------------

/// Write one intra frame as its own mp4, without standing up a file writer.
///
/// A cache that keeps a picture per file pays the container cost on every
/// picture, and for a single frame that cost dwarfs the encode: measured on an
/// M-series, `AVAssetWriter` wants ~13 ms to open and ~34 ms to finalize around
/// ~0.2 ms of HEVC. This drives the compression session directly and writes
/// the boxes itself, so the file is the same single-frame mp4 the writer
/// produced and the price is the encode.
///
/// `nv12` is a tightly packed NV12 buffer: `width * height` luma followed by
/// interleaved chroma for `ceil(height / 2)` rows.
#[cfg(target_vendor = "apple")]
pub fn encode_intra_frame_mp4(
    nv12: &[u8],
    width: u32,
    height: u32,
    fps: u32,
    bitrate_bps: u32,
    codec: VideoFileCodec,
) -> Result<Vec<u8>, VideoFileError> {
    if width == 0 || height == 0 || width % 2 != 0 || height % 2 != 0 {
        return Err(VideoFileError::new(format!(
            "invalid frame size {width}x{height} (must be nonzero and even)"
        )));
    }
    apple_intra_frame::encode_intra_frame_mp4(nv12, width, height, fps.max(1), bitrate_bps, codec)
}

/// The single-frame mp4 on a phone: MediaCodec gives the parameter sets and the frame as
/// bitstreams; the `hvcC` record and the sample are made from them ([`hevc_config`]) and the
/// boxes written by hand, as on Apple. HEVC only.
#[cfg(target_os = "android")]
pub fn encode_intra_frame_mp4(
    nv12: &[u8],
    width: u32,
    height: u32,
    fps: u32,
    bitrate_bps: u32,
    codec: VideoFileCodec,
) -> Result<Vec<u8>, VideoFileError> {
    if width == 0 || height == 0 || width % 2 != 0 || height % 2 != 0 {
        return Err(VideoFileError::new(format!(
            "invalid frame size {width}x{height} (must be nonzero and even)"
        )));
    }
    if !matches!(codec, VideoFileCodec::H265) {
        return Err(VideoFileError::new("the phone writes HEVC stills only"));
    }
    let (config, frame) = android_hevc::encode(nv12, width, height, bitrate_bps)?;
    // Some encoders put the parameter sets in band instead of a config buffer.
    let sets = if config.is_empty() { &frame } else { &config };
    let record = hevc_config::hvcc_from_annex_b(sets)
        .ok_or_else(|| VideoFileError::new("HEVC: the encoder gave no sequence parameter set"))?;
    let sample = hevc_config::sample_from_annex_b(&frame);
    Ok(mp4_single_frame::write_single_frame_mp4(&mp4_single_frame::IntraSample {
        data: &sample,
        config: &record,
        sample_entry: *b"hvc1",
        config_atom: *b"hvcC",
        width,
        height,
        fps: fps.max(1),
    }))
}

/// The same single-frame mp4 on the other platforms, through the platform
/// file encoder (Media Foundation sink writer on Windows, GStreamer on
/// Linux): one keyframe-only stream, one frame, written to a scratch file
/// and read back. It pays the container machinery the Apple path avoids,
/// but the bytes mean the same thing to every decoder, which is what a
/// tile tape needs — the tape format is not a platform's.
///
/// The frame's budget is `bitrate_bps` over `fps`. The file encoders take a
/// rate per second, within a range made for streams (x265enc's ends at
/// 102.4 Mbit/s, which a large still asked at 30 frames a second exceeds
/// several times over), so the still goes in at one frame a second with its
/// whole budget as the rate.
#[cfg(not(any(target_vendor = "apple", target_os = "android")))]
pub fn encode_intra_frame_mp4(
    nv12: &[u8],
    width: u32,
    height: u32,
    fps: u32,
    bitrate_bps: u32,
    codec: VideoFileCodec,
) -> Result<Vec<u8>, VideoFileError> {
    if width == 0 || height == 0 || width % 2 != 0 || height % 2 != 0 {
        return Err(VideoFileError::new(format!(
            "invalid frame size {width}x{height} (must be nonzero and even)"
        )));
    }
    let options = VideoFileEncoderOptions {
        codec,
        width,
        height,
        fps_num: 1,
        fps_den: 1,
        video_bitrate_bps: bitrate_bps / fps.max(1),
        audio: None,
        keyframe_only: true,
        ..Default::default()
    };
    // A scratch path of our own: the sink writers want a file name, and the
    // caller wants bytes. Unique per process + call so parallel bakers never
    // share one.
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!(
        "makepad-intra-{}-{seq}.mp4",
        std::process::id()
    ));
    let text = path.to_string_lossy().to_string();
    let result = (|| {
        let mut encoder = VideoFileEncoder::new(&text, options)?;
        encoder.push_frame_nv12(nv12, Some(0))?;
        encoder.finish()?;
        std::fs::read(&path).map_err(|e| VideoFileError::new(format!("read {text}: {e}")))
    })();
    let _ = std::fs::remove_file(&path);
    let bytes = result?;
    if bytes.is_empty() {
        return Err(VideoFileError::new(format!("{text}: encoder wrote no bytes")));
    }
    Ok(bytes)
}

#[cfg(all(test, any(target_vendor = "apple", target_os = "android", all(target_os = "linux", not(makepad_os)), target_os = "windows")))]
mod intra_frame_tests {
    use super::*;

    /// One frame in, one decodable frame of the same size and pixels out — on
    /// whichever platform runs the test (the Apple session path or the
    /// file-encoder path), so a tape baked on one machine reads on another.
    /// 130x66 has rows that are not a multiple of 4 bytes, which a decoder
    /// lays out padded (GStreamer's default NV12 layout): the picture must
    /// come back unsheared, its chroma read from where its plane starts.
    #[test]
    fn single_frame_round_trips_through_the_platform_decoder() {
        for (w, h) in [(64u32, 48u32), (130, 66)] {
            let wu = w as usize;
            let mut nv12 = vec![0u8; nv12::nv12_frame_size(w, h)];
            for y in 0..h as usize {
                for x in 0..wu {
                    nv12[y * wu + x] = (16 + (x * 219) / (wu - 1)) as u8;
                }
            }
            for v in &mut nv12[(w * h) as usize..] {
                *v = 128;
            }
            let bytes = encode_intra_frame_mp4(&nv12, w, h, 30, 2_000_000, VideoFileCodec::H265).expect("encode");
            assert!(bytes.len() > 64, "{w}x{h}: {} bytes", bytes.len());
            assert!(
                bytes.windows(4).any(|b| b == b"ftyp") && bytes.windows(4).any(|b| b == b"moov"),
                "{w}x{h}: not an mp4 container"
            );
            let path = std::env::temp_dir().join(format!("makepad-intra-test-{}-{w}x{h}.mp4", std::process::id()));
            std::fs::write(&path, &bytes).expect("write");
            let text = path.to_string_lossy().to_string();
            let decoded = (|| {
                let mut dec = VideoFileDecoder::open(&text)?;
                let frame = dec.next_frame()?.ok_or_else(|| VideoFileError::new("no frame"))?;
                let second = dec.next_frame()?;
                Ok::<_, VideoFileError>((frame, second.is_none()))
            })();
            // The still readers (an idle stream decoder on Linux, the same one across both
            // sizes) give the file pipeline's picture.
            let from_file = decode_first_frame_from_file(&text);
            let from_bytes = decode_first_frame_from_bytes(&bytes);
            let _ = std::fs::remove_file(&path);
            let (frame, single) = decoded.unwrap_or_else(|e| panic!("{w}x{h}: decode: {e:?}"));
            for (name, still) in [("file", from_file), ("bytes", from_bytes)] {
                let still = still.unwrap_or_else(|e| panic!("{w}x{h}: still from {name}: {e:?}"));
                assert_eq!((still.width, still.height), (w, h), "{w}x{h}: still from {name}: size");
                let worst = still.nv12.iter().zip(&frame.nv12).map(|(a, b)| a.abs_diff(*b)).max();
                assert!(still.nv12.len() == frame.nv12.len() && worst <= Some(2), "{w}x{h}: still from {name} differs by up to {worst:?}");
            }
            assert_eq!((frame.width, frame.height), (w, h), "size");
            assert!(single, "{w}x{h}: exactly one frame");
            assert_eq!(frame.nv12.len(), nv12.len(), "{w}x{h}: tight NV12");
            // Every luma row keeps the ramp (a stride error shifts each row further), and the
            // chroma plane is neutral grey (read from the luma plane's padding it would not be).
            let worst_luma = (0..(w * h) as usize).map(|i| frame.nv12[i].abs_diff(nv12[i])).max().unwrap();
            assert!(worst_luma <= 12, "{w}x{h}: luma off by up to {worst_luma}");
            let worst_chroma = frame.nv12[(w * h) as usize..].iter().map(|v| v.abs_diff(128)).max().unwrap();
            assert!(worst_chroma <= 6, "{w}x{h}: chroma off grey by up to {worst_chroma}");
        }
    }

    #[cfg(not(target_os = "android"))] // The Android still decoder supports HEVC only.
    #[test]
    fn first_frame_of_a_long_gop_h264_recording() {
        let (width, height) = (64, 48);
        let codec = VideoFileCodec::H264;
        let options = VideoFileEncoderOptions { codec, width, height, keyframe_only: false, ..Default::default() };
        let luma_len = (width * height) as usize;
        let mut first = vec![128u8; nv12::nv12_frame_size(width, height)];
        first[..luma_len].fill(48);
        let mut later = first.clone();
        later[..luma_len].fill(192);

        let path = std::env::temp_dir().join(format!("makepad-long-gop-test-{}.mp4", std::process::id()));
        let mut encoder = VideoFileEncoder::new(&path.to_string_lossy(), options).expect("open H.264 encoder");
        encoder.push_frame_nv12(&first, None).expect("push first frame");
        for _ in 1..8 {
            encoder.push_frame_nv12(&later, None).expect("push later frame");
        }
        encoder.finish().expect("finish recording");
        let bytes = std::fs::read(&path).expect("read recording");
        let from_file = decode_first_frame_from_file(&path.to_string_lossy());
        std::fs::remove_file(path).expect("remove recording");

        let check = |source: &str, result: Result<DecodedVideoFrame, VideoFileError>, expected: &[u8]| {
            let frame = result.unwrap_or_else(|e| panic!("{source}: {e}"));
            assert_eq!((frame.width, frame.height), (width, height), "{source}: dimensions");
            assert_eq!(frame.nv12.len(), expected.len(), "{source}: NV12 length");
            let worst = frame.nv12.iter().zip(expected).map(|(a, b)| a.abs_diff(*b)).max().unwrap();
            assert!(worst <= 8, "{source}: NV12 differs from the pushed picture by up to {worst}");
        };
        check("long GOP from file", from_file, &first);
        check("long GOP from bytes", decode_first_frame_from_bytes(&bytes), &first);

        let intra = encode_intra_frame_mp4(&later, width, height, 30, 2_000_000, codec).expect("encode intra still");
        check("subsequent intra still", decode_first_frame_from_bytes(&intra), &later);
    }

    /// A still's budget is its rate over its frame rate, whatever the two: one asked at 30
    /// frames a second (a rate several times past the encoder's range) comes out the size of
    /// the same budget asked at one frame a second, not cut down to what the range allows.
    #[cfg(not(any(target_vendor = "apple", target_os = "android")))]
    #[test]
    fn a_still_gets_its_whole_budget_at_any_frame_rate() {
        let (w, h) = (1024u32, 768u32);
        // Gradients under fine grain: a picture that takes every bit it is given.
        let mut frame = vec![128u8; nv12::nv12_frame_size(w, h)];
        let mut s = 0x2545_f491u32;
        for y in 0..h as usize {
            for x in 0..w as usize {
                s ^= s << 13;
                s ^= s >> 17;
                s ^= s << 5;
                frame[y * w as usize + x] = (16 + (x * 150) / w as usize + (y * 40) / h as usize + (s % 24) as usize) as u8;
            }
        }
        let budget = 10_000_000;
        let size = |fps: u32| encode_intra_frame_mp4(&frame, w, h, fps, budget * fps, VideoFileCodec::H265).expect("encode").len();
        let (one, thirty) = (size(1), size(30));
        println!("a {w}x{h} still with a {budget} bit budget: {one} bytes asked at 1 fps, {thirty} at 30 fps");
        assert!(thirty as f64 > one as f64 * 0.85 && (thirty as f64) < one as f64 * 1.15, "1 fps: {one} bytes, 30 fps: {thirty}");
    }
}
