//! Low-latency hardware H.264/HEVC ENCODE seam: raw frames in, Annex-B
//! access units out — no container, no file. This is the realtime sibling
//! of the file-based [`crate::VideoFileEncoder`] (which writes a finished
//! mp4 through `AVAssetWriter`/`IMFSinkWriter`); this one hands the caller
//! compressed packets frame-by-frame so a live network stream (e.g.
//! `makepad-asset-ai`'s realtime session) can push them out immediately.
//!
//! Backends:
//! - macOS: `VTCompressionSession` directly (not `AVAssetWriter` — that API
//!   has no raw-NAL-access seam). AVCC output is converted to Annex-B (see
//!   [`crate::annex_b`]).
//! - Windows: an H.264 encoder MFT (hardware via `MFTEnumEx`, falling back
//!   to the Microsoft software encoder), driven directly with
//!   `ProcessInput`/`ProcessOutput` — Annex-B output natively, no
//!   conversion needed.
//! - Linux: the GPU's hardware H.264 encoder through Vulkan Video on the HAL's device
//!   (`makepad_hal::stream_encode`), Annex-B natively. Takes shared surfaces
//!   ([`VideoStreamEncoder::push_surface`]) as well as CPU NV12.
//! - Android: the phone's MediaCodec encoder in the HAL host (`makepad_hal::stream_encode`, the
//!   same ops as Linux's), CPU NV12 pictures; it may keep one picture back (a push then returns
//!   no packet, the next one the picture before).
//! - Other platforms: [`VideoFileError`] (`NoStreamEncoder`).
//!
//! Every backend is one [`StreamEncoderOs`]; what it can do is its [`EncoderCaps`], so callers
//! plan by capability, never by OS.
//!
//! `keyint` 0 means no scheduled key frames: one at the start and on
//! [`VideoStreamEncoder::request_keyframe`] (a live view whose transport loses nothing).

use crate::surface::{GpuCompletion, SurfaceHandle};
use crate::VideoFileError;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StreamVideoCodec {
    H264,
    /// H.265.
    Hevc,
    /// Raw VP9 frames or superframes.
    Vp9,
    /// AV1 low-overhead OBU temporal units.
    Av1,
}

#[derive(Clone, Copy, Debug)]
pub struct VideoStreamEncoderOptions {
    pub codec: StreamVideoCodec,
    /// Must be even (4:2:0 chroma) — same constraint as the file encoder.
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    /// Frames between forced keyframes (also the GOP size); 0 = only on request.
    pub keyint: u32,
    /// Disables B-frame reordering and asks for the lowest-latency rate
    /// control the platform offers — the live-session use case cares about
    /// per-frame turnaround, not offline quality.
    pub low_latency: bool,
    /// Preserve full-resolution chroma for sharp colour edges. Codec support varies by backend.
    pub full_chroma: bool,
    /// H.264 in the (constrained) baseline profile, for a decoder that takes no other: no
    /// B-frames, no CABAC, no 8x8 transform. An encoder that cannot make it fails to open.
    /// H.264 only, and not with `full_chroma`.
    pub constrained_baseline: bool,
}

impl Default for VideoStreamEncoderOptions {
    fn default() -> Self {
        Self {
            codec: StreamVideoCodec::H264,
            width: 0,
            height: 0,
            fps: 30,
            bitrate_kbps: 4_000,
            keyint: 30,
            low_latency: true,
            full_chroma: false,
            constrained_baseline: false,
        }
    }
}

/// How a stream trades encode time, latency and bits (Linux's encoder; ignored elsewhere).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamTuning {
    /// The encoder's quality level: 0 its fastest; more than it has: its best.
    pub quality: u32,
    /// Constant bit rate instead of VBR: every picture's bits within `buffer_pictures` average
    /// pictures (a burst fits the link).
    pub constant_rate: bool,
    /// The rate control's buffer, in pictures.
    pub buffer_pictures: u32,
    /// The encoder's best pictures per bit (more encode time) instead of its fastest encode.
    pub sharp: bool,
}

impl Default for StreamTuning {
    fn default() -> Self {
        StreamTuning { quality: 0, constant_rate: false, buffer_pictures: 2, sharp: true }
    }
}

/// One encoded access unit. H.264 and HEVC use Annex-B, VP8 and VP9 use raw frames,
/// and AV1 uses temporal units in low-overhead OBU format. A decoder can
/// initialize from any key packet.
#[derive(Clone, Debug)]
pub struct EncodedPacket {
    pub data: Vec<u8>,
    pub pts_100ns: i64,
    pub is_key: bool,
}

/// A tile of a larger source picture (`source_height` rows): its pixels from column `x0`
/// (a multiple of 4) and row `y0` on, encoded as a stream of its own on encode engine `engine`:
/// the tiles of one picture encode at once on a GPU with several engines
/// ([`EncoderCaps::engines`]), and a picture larger than one stream takes
/// ([`VideoStreamEncoder::max_size`]) is split into columns as well as bands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamTile {
    pub engine: u32,
    pub x0: u32,
    pub y0: u32,
    pub source_height: u32,
}

/// A stream encoder's QP delta map grid ([`VideoStreamEncoder::qp_grid`]): `cols` x `rows`
/// texels, each covering `texel` pixels of the picture, deltas from `min` to `max`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QpGrid {
    pub cols: u32,
    pub rows: u32,
    pub texel: [u32; 2],
    pub min: i32,
    pub max: i32,
}

/// What this machine's stream encoder can do ([`VideoStreamEncoder::caps`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EncoderCaps {
    /// Hardware encode engines: how many tiles a picture is best split into (1 where there is
    /// one, or where pictures are not split).
    pub engines: u32,
    /// Streams of a band of a larger picture ([`StreamTile`] other than the whole picture).
    pub tiles: bool,
    /// 4:4:4 streams.
    pub full_chroma: bool,
    /// H.265 streams.
    pub hevc: bool,
}

// What the encoder is known to do before its probe: two tiles at once (Apple's media engine
// overlaps their work; Windows uses two sessions). Apple always has HEVC and measures full chroma
// by one small encode; Windows enumerates its hardware HEVC encoders (about 30 ms cold).
#[cfg(all(any(target_vendor = "apple", windows), not(makepad_os)))]
pub(crate) const UNPROBED_CAPS: EncoderCaps = EncoderCaps {
    engines: 2, tiles: true, full_chroma: false, hevc: cfg!(target_vendor = "apple"),
};
#[cfg(all(any(target_vendor = "apple", windows), not(makepad_os)))]
static PROBED_CAPS: std::sync::OnceLock<EncoderCaps> = std::sync::OnceLock::new();

/// The last surface picture's stages in µs, where the platform splits them: copy out of the
/// shared surface, conversion to the encoder's layout, encode (Linux: the GPU's encode time).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EncodeTimings {
    pub copy_us: u32,
    pub convert_us: u32,
    pub encode_us: u32,
}

/// One OS's stream encoder (`VideoStreamEncoder` checks the arguments, the backend encodes).
pub(crate) trait StreamEncoderOs: Send {
    fn caps() -> EncoderCaps where Self: Sized;
    /// The largest picture one stream encodes (4:4:4 when `full_chroma`), `None` when not known.
    fn max_size(_codec: StreamVideoCodec, _full_chroma: bool) -> Option<[u32; 2]> where Self: Sized {
        None
    }
    fn open(options: &VideoStreamEncoderOptions, tile: StreamTile, tuning: StreamTuning) -> Result<Self, VideoFileError> where Self: Sized;
    /// The `tile` of the picture in `surface`, once `ready` lets it be read.
    fn encode_surface(&mut self, surface: &SurfaceHandle, tile: StreamTile, ready: &GpuCompletion, pts_100ns: i64) -> Result<Vec<EncodedPacket>, VideoFileError>;
    fn encode_picture(&mut self, picture: &crate::GpuPicture, pts_100ns: i64) -> Result<Vec<EncodedPacket>, VideoFileError>;
    fn encode_nv12(&mut self, nv12: &[u8], pts_100ns: i64) -> Result<Vec<EncodedPacket>, VideoFileError>;
    fn flush(&mut self) -> Result<Vec<EncodedPacket>, VideoFileError> {
        Ok(Vec::new())
    }
    fn in_flight(&self) -> usize {
        0
    }
    fn set_bitrate_kbps(&mut self, kbps: u32);
    fn request_keyframe(&mut self);
    fn request_refinement(&mut self) {}
    fn qp_grid(&self) -> Option<QpGrid> {
        None
    }
    fn set_qp_map(&mut self, _deltas: &[i8]) -> bool {
        false
    }
    fn set_max_qp(&mut self, _qp: u32) {}
    fn timings(&self) -> EncodeTimings {
        EncodeTimings::default()
    }
    fn description(&self) -> String;
}

#[cfg(makepad_os)]
use crate::makepados_stream_encoder::MakepadOsStreamEncoder as OsStreamEncoder;
#[cfg(all(target_vendor = "apple", not(makepad_os)))]
use crate::apple_stream_encoder::AppleStreamEncoder as OsStreamEncoder;
#[cfg(all(target_os = "windows", not(makepad_os)))]
use crate::windows_stream_encoder::WindowsStreamEncoder as OsStreamEncoder;
#[cfg(any(all(target_os = "linux", not(makepad_os)), all(target_os = "android", not(makepad_os))))]
use crate::hal_stream_encoder::HalStreamEncoder as OsStreamEncoder;
#[cfg(not(any(makepad_os, target_vendor = "apple", target_os = "windows", target_os = "linux", target_os = "android")))]
use NoStreamEncoder as OsStreamEncoder;

/// No stream encoder on this platform.
#[cfg(not(any(makepad_os, target_vendor = "apple", target_os = "windows", target_os = "linux", target_os = "android")))]
pub(crate) enum NoStreamEncoder {}

#[cfg(not(any(makepad_os, target_vendor = "apple", target_os = "windows", target_os = "linux", target_os = "android")))]
impl StreamEncoderOs for NoStreamEncoder {
    fn caps() -> EncoderCaps {
        EncoderCaps { engines: 1, tiles: false, full_chroma: false, hevc: false }
    }
    fn open(_: &VideoStreamEncoderOptions, _: StreamTile, _: StreamTuning) -> Result<Self, VideoFileError> {
        Err(VideoFileError::new(format!("hardware video stream encode is not implemented on {}", std::env::consts::OS)))
    }
    fn encode_surface(&mut self, _: &SurfaceHandle, _: StreamTile, _: &GpuCompletion, _: i64) -> Result<Vec<EncodedPacket>, VideoFileError> {
        match *self {}
    }
    fn encode_nv12(&mut self, _: &[u8], _: i64) -> Result<Vec<EncodedPacket>, VideoFileError> {
        match *self {}
    }
    fn encode_picture(&mut self, _: &crate::GpuPicture, _: i64) -> Result<Vec<EncodedPacket>, VideoFileError> {
        match *self {}
    }
    fn set_bitrate_kbps(&mut self, _: u32) {
        match *self {}
    }
    fn request_keyframe(&mut self) {
        match *self {}
    }
    fn description(&self) -> String {
        match *self {}
    }
}

pub struct VideoStreamEncoder {
    options: VideoStreamEncoderOptions,
    /// The band of its pictures this encoder takes (all of them: `y0` 0, `source_height` its
    /// height).
    tile: StreamTile,
    #[cfg(all(target_os = "linux", not(makepad_os)))]
    os: Box<dyn StreamEncoderOs>,
    #[cfg(not(all(target_os = "linux", not(makepad_os))))]
    os: OsStreamEncoder,
}

impl VideoStreamEncoder {
    /// Probe the same encoder, dimensions and profile the caller will use.
    /// Opening a codec may allocate native resources. Run on a worker.
    pub fn encodes(options: VideoStreamEncoderOptions) -> bool {
        #[cfg(all(target_os = "linux", not(makepad_os)))]
        if matches!(options.codec, StreamVideoCodec::Vp9 | StreamVideoCodec::Av1) {
            // GStreamer negotiates the actual encoder profile on the first input.
            let Ok(mut encoder) = Self::new(options) else { return false };
            let mut nv12 = Vec::new();
            let size = crate::nv12::nv12_frame_size(options.width, options.height);
            if nv12.try_reserve_exact(size).is_err() { return false; }
            nv12.resize(size, 128);
            let Ok(mut packets) = encoder.push_frame_nv12(&nv12, 0) else { return false };
            let Ok(tail) = encoder.flush() else { return false };
            packets.extend(tail);
            return packets.len() == 1 && packets[0].is_key && !packets[0].data.is_empty();
        }
        Self::new(options).is_ok()
    }

    pub fn new(options: VideoStreamEncoderOptions) -> Result<Self, VideoFileError> {
        Self::new_tile(options, StreamTile { engine: 0, x0: 0, y0: 0, source_height: options.height })
    }

    /// Encode whole NV12 pictures as raw VP8 frames. This dedicated constructor
    /// ignores `options.codec`. On a media worker each push waits for its packet.
    pub fn new_vp8(options: VideoStreamEncoderOptions) -> Result<Self, VideoFileError> {
        #[cfg(all(target_os = "linux", not(makepad_os)))]
        {
            Self::validate_picture(&options)?;
            let tile = StreamTile { engine: 0, x0: 0, y0: 0, source_height: options.height };
            let os = crate::linux_stream_encoder::LinuxStreamEncoder::open_packet(
                &options, tile, crate::linux_gst_sys::PacketCodec::Vp8,
            )?;
            Ok(Self { options, tile, os: Box::new(os) })
        }
        #[cfg(not(all(target_os = "linux", not(makepad_os))))]
        {
            let _ = options;
            Err(VideoFileError::new("VP8 encoding is unavailable on this platform"))
        }
    }

    /// Known encoder capabilities, cheap enough for a UI thread: this never probes or waits for a
    /// probe. Until `probe_caps` has run, Apple reports no full chroma and Windows no HEVC.
    pub fn caps() -> EncoderCaps {
        #[cfg(all(any(target_vendor = "apple", windows), not(makepad_os)))]
        return PROBED_CAPS.get().copied().unwrap_or(UNPROBED_CAPS);
        #[cfg(any(makepad_os, not(any(target_vendor = "apple", windows))))]
        return OsStreamEncoder::caps();
    }

    /// Measured encoder capabilities; call it on a worker. The first call measures (Apple encodes
    /// a small HEVC picture, 60–120 ms; Windows enumerates hardware HEVC, about 30 ms), later
    /// calls reuse the answer, which `caps` then reports too.
    pub fn probe_caps() -> EncoderCaps {
        #[cfg(all(any(target_vendor = "apple", windows), not(makepad_os)))]
        return *PROBED_CAPS.get_or_init(OsStreamEncoder::caps);
        #[cfg(any(makepad_os, not(any(target_vendor = "apple", windows))))]
        return OsStreamEncoder::caps();
    }

    /// The largest picture one stream encodes (4:4:4 when `full_chroma`), `None` when not known
    /// (no hardware encoder, or a platform that does not say).
    pub fn max_size(codec: StreamVideoCodec, full_chroma: bool) -> Option<[u32; 2]> {
        OsStreamEncoder::max_size(codec, full_chroma)
    }

    /// An encoder of the band `tile` of the surface pictures pushed to it (`options.height`
    /// rows of them). Bands other than the whole picture need [`EncoderCaps::tiles`].
    pub fn new_tile(options: VideoStreamEncoderOptions, tile: StreamTile) -> Result<Self, VideoFileError> {
        Self::new_tuned(options, tile, StreamTuning::default())
    }

    /// [`Self::new_tile`] with the rate control and quality level of `tuning` (where the
    /// encoder takes them).
    pub fn new_tuned(options: VideoStreamEncoderOptions, tile: StreamTile, tuning: StreamTuning) -> Result<Self, VideoFileError> {
        if tile.x0 % 4 != 0 || tile.y0 % 2 != 0 || tile.y0.checked_add(options.height).is_none_or(|end| end > tile.source_height) {
            return Err(VideoFileError::new(format!("tile rows {}..+{} outside a {} tall picture", tile.y0, options.height, tile.source_height)));
        }
        let caps = if options.full_chroma { Self::probe_caps() } else { Self::caps() };
        if !caps.tiles && (tile.x0 != 0 || tile.y0 != 0 || tile.source_height != options.height || tile.engine != 0) {
            return Err(VideoFileError::new("this encoder takes whole pictures, not tiles"));
        }
        if !caps.full_chroma && options.full_chroma {
            return Err(VideoFileError::new("this encoder has no 4:4:4 streams"));
        }
        Self::validate_picture(&options)?;
        #[cfg(all(target_os = "linux", not(makepad_os)))]
        let os: Box<dyn StreamEncoderOs> = match options.codec {
            StreamVideoCodec::H264 | StreamVideoCodec::Hevc => Box::new(OsStreamEncoder::open(&options, tile, tuning)?),
            StreamVideoCodec::Vp9 | StreamVideoCodec::Av1 => Box::new(crate::linux_stream_encoder::LinuxStreamEncoder::open(&options, tile, tuning)?),
        };
        #[cfg(not(all(target_os = "linux", not(makepad_os))))]
        let os = OsStreamEncoder::open(&options, tile, tuning)?;
        Ok(Self { options, tile, os })
    }

    fn validate_picture(options: &VideoStreamEncoderOptions) -> Result<(), VideoFileError> {
        if options.width == 0 || options.height == 0 || options.width % 2 != 0 || options.height % 2 != 0 {
            return Err(VideoFileError::new(format!(
                "invalid stream encoder frame size {}x{} (must be nonzero and even)",
                options.width, options.height
            )));
        }
        if (options.width as usize).checked_mul(options.height as usize)
            .and_then(|n| n.checked_mul(3)).is_none_or(|n| n > isize::MAX as usize) {
            return Err(VideoFileError::new("stream picture exceeds addressable storage"));
        }
        if options.fps == 0 {
            return Err(VideoFileError::new("invalid stream encoder fps 0"));
        }
        Ok(())
    }

    pub fn options(&self) -> &VideoStreamEncoderOptions {
        &self.options
    }

    /// The band of the pushed pictures this encoder takes.
    pub fn tile(&self) -> StreamTile {
        self.tile
    }

    /// Encodes one tightly packed RGB8 (`width*height*3` bytes) frame.
    /// Returns any pending GPU picture packets before the packets for this frame.
    pub fn push_frame_rgb8(&mut self, rgb: &[u8], pts_100ns: i64) -> Result<Vec<EncodedPacket>, VideoFileError> {
        let expected = self.options.width as usize * self.options.height as usize * 3;
        if rgb.len() != expected {
            return Err(VideoFileError::new(format!(
                "rgb frame size {} != expected {expected}",
                rgb.len()
            )));
        }
        let mut nv12 = Vec::new();
        if self.options.full_chroma {
            crate::nv12::rgbx_to_nv24(rgb, self.options.width, self.options.height, 3, crate::VideoColor::BT709, &mut nv12);
        } else {
            crate::nv12::rgb8_to_nv12(rgb, self.options.width, self.options.height, crate::VideoColor::BT709, &mut nv12);
        }
        self.push_frame_nv12(&nv12, pts_100ns)
    }

    /// Encodes one tightly packed NV12 frame (NV24, full-size interleaved chroma, for a 4:4:4
    /// stream). Returns any pending GPU picture packets before the packets for this frame.
    pub fn push_frame_nv12(&mut self, nv12: &[u8], pts_100ns: i64) -> Result<Vec<EncodedPacket>, VideoFileError> {
        let expected = if self.options.full_chroma { self.options.width as usize * self.options.height as usize * 3 } else { crate::nv12::nv12_frame_size(self.options.width, self.options.height) };
        if nv12.len() != expected {
            return Err(VideoFileError::new(format!(
                "nv12 frame size {} != expected {expected}",
                nv12.len()
            )));
        }
        self.os.encode_nv12(nv12, pts_100ns)
    }

    /// Encodes this encoder's tile of the picture in GPU surface `surface` once `ready` lets
    /// it be read. No pixel crosses the CPU. Returns any pending GPU picture packets first.
    pub fn push_surface(&mut self, surface: &SurfaceHandle, ready: &GpuCompletion, pts_100ns: i64) -> Result<Vec<EncodedPacket>, VideoFileError> {
        self.os.encode_surface(surface, self.tile, ready, pts_100ns)
    }

    /// Submits a whole picture made by a [`crate::GpuPictureMaker`], of this encoder's size.
    /// Returns finished packets in push order, each with its picture's PTS. This batch may
    /// be empty or may already include this picture. On Apple the push does not wait for
    /// encoding to finish. The encoder holds the picture's memory while encoding it.
    /// Callers can bound [`Self::in_flight`] by calling [`Self::flush`].
    pub fn push_gpu_picture(&mut self, picture: &crate::GpuPicture, pts_100ns: i64) -> Result<Vec<EncodedPacket>, VideoFileError> {
        if (picture.width, picture.height) != (self.options.width, self.options.height) {
            return Err(VideoFileError::new(format!("GPU picture is {}x{}, encoder expects {}x{}",
                picture.width, picture.height, self.options.width, self.options.height)));
        }
        self.os.encode_picture(picture, pts_100ns)
    }

    /// Waits for every picture pushed and returns the remaining packets in push order.
    /// More pictures can be pushed afterwards.
    pub fn flush(&mut self) -> Result<Vec<EncodedPacket>, VideoFileError> {
        self.os.flush()
    }

    /// Number of submitted pictures whose encoding has not yet completed.
    pub fn in_flight(&self) -> usize {
        self.os.in_flight()
    }

    /// The rate for the pictures from the next one on.
    pub fn set_bitrate_kbps(&mut self, kbps: u32) {
        self.options.bitrate_kbps = kbps;
        self.os.set_bitrate_kbps(kbps);
    }

    /// The last surface picture's stages.
    pub fn timings(&self) -> EncodeTimings {
        self.os.timings()
    }

    /// The QP delta map's grid, when the encoder takes one (the GPU's quantization maps):
    /// foveated or region-weighted encode with [`Self::set_qp_map`].
    pub fn qp_grid(&self) -> Option<QpGrid> {
        self.os.qp_grid()
    }

    /// A QP delta per texel of [`Self::qp_grid`] (row by row; negative: more bits there,
    /// positive: fewer) for the pictures from the next one on. False when the encoder takes none
    /// or `deltas` is not the grid's size.
    pub fn set_qp_map(&mut self, deltas: &[i8]) -> bool {
        self.os.set_qp_map(deltas)
    }

    /// The highest QP from the next picture on (0: the encoder's own range): a quality floor
    /// under constant rate. Where the encoder takes one.
    pub fn set_max_qp(&mut self, qp: u32) {
        self.os.set_max_qp(qp);
    }

    /// What encodes (codec, size, rate, device), for logs and status lines.
    pub fn description(&self) -> String {
        self.os.description()
    }

    /// Makes the NEXT pushed surface picture a refinement: the same picture as the last one (a
    /// still desktop) again at a near-lossless QP, sharp text and edges at once (where the
    /// encoder can; a no-op elsewhere).
    pub fn request_refinement(&mut self) {
        self.os.request_refinement();
    }

    /// Forces the NEXT pushed frame to be a keyframe (SPS/PPS + IDR) — call
    /// this when a new receiver joins a live stream so it can start
    /// decoding immediately instead of waiting for the next scheduled
    /// keyframe (up to `keyint` frames away).
    pub fn request_keyframe(&mut self) {
        self.os.request_keyframe();
    }
}
