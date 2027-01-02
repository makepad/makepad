//! Low-latency hardware H.264/HEVC DECODE seam: Annex-B access units in,
//! raw NV12 frames out — the realtime sibling of the file-based
//! [`crate::VideoFileDecoder`]. See [`crate::stream_encoder`] for the
//! encoder half and the backend notes (`VTDecompressionSession` on macOS,
//! an H.264 decoder MFT on Windows, MediaCodec through the HAL on Android,
//! GStreamer's decodebin on Linux).

use crate::{VideoColor, VideoFileError};
pub use crate::stream_encoder::StreamVideoCodec;

/// One decoded frame: tightly packed NV12, stride == width (same layout as
/// [`crate::DecodedVideoFrame`]), or, from a decoder made with
/// [`VideoStreamDecoder::new_gpu`] or [`VideoStreamDecoder::new_low_latency_gpu`] on a backend
/// that has one, the decoder's own GPU picture
/// (`gpu`, and `nv12` is empty).
#[derive(Clone, Debug)]
pub struct DecodedFrame {
    pub width: u32,
    pub height: u32,
    pub nv12: Vec<u8>,
    pub pts_100ns: i64,
    pub gpu: Option<DecodedPicture>,
    /// The picture's colour as its stream says (SPS VUI, as the decoder reports it), in the
    /// range of the decoded samples: what a viewer draws it with.
    pub color: VideoColor,
}

/// The time a file decoder's output carries. Never fails.
/// 1. `reported` is an unclaimed pushed time: it is that picture. Claim it and drop every
///    earlier unclaimed time.
/// 2. `reported` is **exactly** `last`: the time just given belonged to this picture.
///    Give it again and claim nothing.
/// 3. Otherwise the report says nothing we can use: the decoder gives pictures in
///    presentation order, so this is the earliest unclaimed time. With none unclaimed,
///    `reported`, raised to `last` when it is below it.
/// The result is never below `last`.
///
/// After a seek into an open GOP, if the decoder drops the leading pictures and back-dates
/// the key picture, arm 3 gives the key the earliest leading picture's time. The next exact
/// report puts the rest right. The session may then skip that one picture as before its target.
///
/// If a decoder re-times its output, a dropped picture cannot be detected. Subsequent
/// pictures are labelled one early until the stream ends or a seek opens a new decoder.
/// A re-timed report can also equal a pushed time by chance and take arm 1 or 2.
#[cfg(any(target_os = "windows", test))]
pub(crate) fn claim_pushed_time(unclaimed: &mut Vec<i64>, last: &mut Option<i64>, reported: i64) -> i64 {
    let claimed = if let Some(index) = unclaimed.iter().position(|&pts| pts == reported) {
        unclaimed.swap_remove(index);
        unclaimed.retain(|&pts| pts >= reported);
        reported
    } else if let Some(previous) = last.filter(|&pts| reported == pts) {
        return previous;
    } else if let Some((index, _)) = unclaimed.iter().enumerate().min_by_key(|&(_, pts)| pts) {
        unclaimed.swap_remove(index)
    } else {
        last.map_or(reported, |previous| reported.max(previous))
    };
    *last = Some(claimed);
    claimed
}

/// A biplanar picture's luma or interleaved CbCr plane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PicturePlane {
    Luma,
    Chroma,
}

/// The backing store keeps a decoded GPU picture alive and provides readback where available.
pub trait PictureStore: Send + Sync {
    fn read_rgb8(&self) -> Result<Vec<u8>, VideoFileError>;

    fn read_nv12(&self) -> Result<Vec<u8>, VideoFileError> {
        Err(VideoFileError::new("this picture does not support NV12 readback"))
    }
}

/// A picture in the decoder's own GPU memory. Its colour is the frame's `color`.
/// `handle` names it to the platform's texture import
/// (`Cx::import_picture_plane`; macOS: its global IOSurface id). The decoder does not reuse
/// the picture while any clone of this is alive.
#[derive(Clone)]
pub struct DecodedPicture {
    pub handle: u64,
    /// 4:4:4: the chroma plane is full size (else half each way).
    pub full_chroma: bool,
    /// Two 10-bit planes, each component in the high bits of a little-endian word.
    pub p010: bool,
    store: std::sync::Arc<dyn PictureStore>,
}

impl DecodedPicture {
    pub fn new(handle: u64, full_chroma: bool, store: std::sync::Arc<dyn PictureStore>) -> Self {
        Self { handle, full_chroma, p010: false, store }
    }

    /// Read tightly packed RGB8 in the frame's colour. This can wait on the GPU.
    pub fn read_rgb8(&self) -> Result<Vec<u8>, VideoFileError> {
        self.store.read_rgb8()
    }

    /// For an 8-bit consumer that cannot import a 10-bit picture. This preserves
    /// YUV range, primaries and transfer function, including PQ and HLG.
    pub fn read_nv12(&self) -> Result<Vec<u8>, VideoFileError> {
        self.store.read_nv12()
    }
}

impl std::fmt::Debug for DecodedPicture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "DecodedPicture({:#x})", self.handle)
    }
}

impl DecodedFrame {
    /// Convert to tightly packed RGB8 in the frame's colour.
    pub fn to_rgb8(&self) -> Vec<u8> {
        let mut out = Vec::new();
        crate::nv12::nv12_to_rgb8(&self.nv12, self.width, self.height, self.color, &mut out);
        out
    }
}

/// A stream decoder's spare NV12 picture buffers, given back by its caller with `recycle`. A CPU
/// picture takes a spare when there is one, and a new buffer (counted in `allocated`) when not.
#[cfg(any(target_vendor = "apple", target_os = "windows", target_os = "android", target_os = "linux", makepad_os, feature = "makepados-bridge"))]
#[derive(Default)]
pub(crate) struct PictureBuffers {
    spares: Vec<Vec<u8>>,
    pub(crate) allocated: u64,
}

#[cfg(any(target_vendor = "apple", target_os = "windows", target_os = "android", target_os = "linux", makepad_os, feature = "makepados-bridge"))]
impl PictureBuffers {
    pub(crate) fn take(&mut self) -> Vec<u8> {
        self.spares.pop().unwrap_or_else(|| {
            self.allocated += 1;
            Vec::new()
        })
    }

    pub(crate) fn recycle(&mut self, nv12: Vec<u8>) {
        if nv12.capacity() != 0 {
            self.spares.push(nv12);
        }
    }
}

#[cfg(makepad_os)]
use crate::makepados_stream_decoder::MakepadOsStreamDecoder as OsStreamDecoder;
#[cfg(all(target_vendor = "apple", not(makepad_os)))]
use crate::apple_stream_decoder::AppleStreamDecoder as OsStreamDecoder;
#[cfg(all(target_os = "windows", not(makepad_os)))]
use crate::windows_stream_decoder::WindowsStreamDecoder as OsStreamDecoder;
#[cfg(all(target_os = "android", not(makepad_os)))]
use crate::hal_stream_decoder::HalStreamDecoder as OsStreamDecoder;
#[cfg(all(target_os = "linux", not(makepad_os)))]
use crate::linux_stream_decoder::LinuxStreamDecoder as OsStreamDecoder;

#[cfg(not(any(makepad_os, target_vendor = "apple", target_os = "windows", target_os = "android", target_os = "linux")))]
const UNSUPPORTED: &str = "hardware video stream decode is not implemented on this platform yet";

/// Description from a file's video track. A decoder may need it to open;
/// the stream's own parameter sets still decide the picture dimensions.
#[derive(Clone, Copy, Debug)]
pub struct FileTrack {
    pub codec: StreamVideoCodec,
    pub width: u32,
    pub height: u32,
    pub pictures: u32,
    pub duration_100ns: i64,
}

pub struct VideoStreamDecoder {
    #[cfg(any(makepad_os, target_vendor = "apple", target_os = "windows", target_os = "android", target_os = "linux"))]
    os: OsStreamDecoder,
}

impl VideoStreamDecoder {
    /// Low-latency decoder taking one raw VP8 picture per packet.
    pub fn new_vp8() -> Result<Self, VideoFileError> {
        #[cfg(all(target_os = "linux", not(makepad_os)))]
        return Ok(Self { os: OsStreamDecoder::new_vp8()? });
        #[cfg(not(all(target_os = "linux", not(makepad_os))))]
        Err(VideoFileError::new("VP8 decoding is unavailable on this platform"))
    }

    /// Whether a hardware path for the codec is available. The selected engine
    /// for a particular size/profile is reported separately by `hardware`.
    /// A platform without a hardware probe gives the conservative answer.
    pub fn decodes_hardware(codec: StreamVideoCodec) -> bool {
        #[cfg(all(target_vendor = "apple", not(makepad_os)))]
        return OsStreamDecoder::decodes(codec);
        #[cfg(all(target_os = "linux", not(makepad_os)))]
        return OsStreamDecoder::decodes_hardware(codec);
        #[cfg(makepad_os)]
        return Self::new(codec).ok().and_then(|d| d.hardware()) == Some(true);
        #[cfg(not(any(makepad_os, target_vendor = "apple", target_os = "linux")))]
        {
            let _ = codec;
            false
        }
    }

    /// Whether the GPU stream path can return 10-bit P010 pictures. Run on a
    /// worker. The first call per codec may decode a small reference picture.
    pub fn decodes_p010(codec: StreamVideoCodec) -> bool {
        #[cfg(all(target_vendor = "apple", not(makepad_os)))]
        {
            use crate::web_video_format::{AV1_10, HEVC_10, VP9_10};
            use std::sync::OnceLock;
            static VP9: OnceLock<bool> = OnceLock::new();
            static AV1: OnceLock<bool> = OnceLock::new();
            static HEVC: OnceLock<bool> = OnceLock::new();
            let (cached, key) = match codec {
                StreamVideoCodec::H264 => return false,
                StreamVideoCodec::Hevc => (&HEVC, HEVC_10),
                StreamVideoCodec::Vp9 => (&VP9, VP9_10),
                StreamVideoCodec::Av1 => (&AV1, AV1_10),
            };
            *cached.get_or_init(|| {
                let Ok(mut decoder) = Self::new_gpu(codec) else { return false };
                let Ok(mut frames) = decoder.push_packet(key, 0) else { return false };
                decoder.flush_into(&mut frames).is_ok() && decoder.hardware() == Some(true)
                    && frames.len() == 1 && frames[0].gpu.as_ref().is_some_and(|pic| pic.handle != 0 && pic.p010)
            })
        }
        #[cfg(not(all(target_vendor = "apple", not(makepad_os))))]
        {
            let _ = codec;
            false
        }
    }

    /// Whether this computer supports opening a low-latency decoder for live use.
    /// The probe may load the platform's media runtime. Call it off the UI thread.
    pub fn decodes(codec: StreamVideoCodec) -> bool {
        #[cfg(any(makepad_os, target_vendor = "apple", target_os = "windows", target_os = "android", target_os = "linux"))]
        return OsStreamDecoder::decodes(codec);
        #[cfg(not(any(makepad_os, target_vendor = "apple", target_os = "windows", target_os = "android", target_os = "linux")))]
        {
            let _ = codec;
            false
        }
    }

    /// Probe a 4:4:4 key on the GPU path. Some backends open lazily on a key or return CPU
    /// NV12 from `new_gpu`. Run off the UI thread, once per codec.
    pub fn decodes_gpu_444(codec: StreamVideoCodec) -> bool {
        Self::probe_gpu_444(codec).is_some()
    }

    fn probe_gpu_444(codec: StreamVideoCodec) -> Option<DecodedPicture> {
        // One black 64x64 yuv444p IDR: its parameter sets and slice, SEI dropped. A receiver
        // without a 4:4:4 encoder can still probe with it. Made by `ffmpeg -f lavfi -i
        // color=black:s=64x64,format=yuv444p -frames:v 1 -c:v libx264 -f h264` (and `-c:v libx265
        // -x265-params pools=none:frame-threads=1 -f hevc`).
        let key: &[u8] = match codec {
            StreamVideoCodec::H264 => &[
                0, 0, 1, 0x67, 0xf4, 0x00, 0x0a, 0x91, 0x9b, 0x28, 0x84, 0xd8, 0x08, 0x80, 0x00,
                0x00, 0x03, 0x00, 0x80, 0x00, 0x00, 0x19, 0x07, 0x89, 0x12, 0xcb,
                0, 0, 1, 0x68, 0xeb, 0xe3, 0xc4, 0x48, 0x44,
                0, 0, 1, 0x65, 0x88, 0x84, 0x00, 0x2b, 0xff, 0xfe, 0xf5, 0xdb, 0xf3, 0x2c, 0xac,
                0x66, 0x67, 0x3d, 0xff, 0xf0, 0x7b, 0x65, 0x1b, 0x02, 0x00, 0xe1, 0x05, 0xb7, 0xcd,
            ],
            StreamVideoCodec::Hevc => &[
                0, 0, 1, 0x40, 0x01, 0x0c, 0x01, 0xff, 0xff, 0x04, 0x08, 0x00, 0x00, 0x03, 0x00,
                0x9e, 0x08, 0x00, 0x00, 0x03, 0x00, 0x00, 0x1e, 0x95, 0x98, 0x09,
                0, 0, 1, 0x42, 0x01, 0x01, 0x04, 0x08, 0x00, 0x00, 0x03, 0x00, 0x9e, 0x08, 0x00,
                0x00, 0x03, 0x00, 0x00, 0x1e, 0x90, 0x04, 0x10, 0x20, 0xb2, 0xca, 0xcd, 0x24, 0x99, 0x5e,
                0x02, 0xd0, 0x10, 0x00, 0x00, 0x03, 0x00, 0x10, 0x00, 0x00, 0x03, 0x01, 0x90, 0x80,
                0, 0, 1, 0x44, 0x01, 0xc1, 0x72, 0x86, 0x0c, 0x42, 0x24,
                0, 0, 1, 0x28, 0x01, 0xaf, 0x1d, 0x80, 0xf7, 0x01, 0x5b, 0xff, 0xf2, 0x4e, 0xfe,
                0xcc, 0xf0,
            ],
            StreamVideoCodec::Vp9 | StreamVideoCodec::Av1 => return None,
        };
        let mut decoder = Self::new_gpu(codec).ok()?;
        let mut frames = decoder.push_packet(key, 0).ok()?;
        if frames.is_empty() { decoder.flush_into(&mut frames).ok()?; }
        frames.into_iter().filter_map(|p| p.gpu).find(|p| p.full_chroma && p.handle != 0)
    }

    pub fn new(codec: StreamVideoCodec) -> Result<Self, VideoFileError> {
        Self::with_output(codec, false)
    }

    /// Whether this platform implements file decoding. This does not load a decoder.
    pub const fn has_file_decoder() -> bool {
        cfg!(any(all(target_os = "linux", not(makepad_os)), target_os = "windows"))
    }

    /// Whether a file decoder for this codec is available. Call off the UI thread:
    /// the first query may load the media runtime. The result is cached per codec
    /// until the next process start, including when a codec is installed meanwhile.
    pub fn decodes_file(codec: StreamVideoCodec) -> bool {
        #[cfg(any(all(target_os = "linux", not(makepad_os)), target_os = "windows"))]
        return OsStreamDecoder::decodes_file(codec);
        #[cfg(not(any(all(target_os = "linux", not(makepad_os)), target_os = "windows")))]
        {
            let _ = codec;
            false
        }
    }

    /// Open a CPU decoder for a file. The caller paces input with `wants_input` and
    /// pulls pictures in presentation order with `ready_into`, including after end of input.
    pub fn new_file(track: &FileTrack) -> Result<Self, VideoFileError> {
        #[cfg(target_os = "windows")]
        return Ok(Self { os: OsStreamDecoder::new_file(track)? });
        #[cfg(all(target_os = "linux", not(makepad_os)))]
        return Ok(Self { os: OsStreamDecoder::new_file(track.codec)? });
        #[cfg(not(any(all(target_os = "linux", not(makepad_os)), target_os = "windows")))]
        {
            let _ = track;
            Err(VideoFileError::new("playing a file through the session is not available on this platform yet"))
        }
    }

    /// Returns true once when the decoder switches to its next element before producing a picture.
    /// A file caller resubmits from its original starting unit. A live caller waits for a new key frame.
    pub fn take_restart(&mut self) -> bool {
        #[cfg(all(target_os = "linux", not(makepad_os)))]
        return self.os.take_restart();
        #[cfg(any(not(target_os = "linux"), makepad_os))]
        return false;
    }

    pub fn wants_input(&self) -> bool {
        #[cfg(any(all(target_os = "linux", not(makepad_os)), target_os = "windows"))]
        return self.os.wants_input();
        #[cfg(not(any(all(target_os = "linux", not(makepad_os)), target_os = "windows")))]
        return true;
    }

    /// Finish submitting units to a file decoder. Delayed pictures can still be pulled.
    pub fn end_input(&mut self) -> Result<(), VideoFileError> {
        #[cfg(any(all(target_os = "linux", not(makepad_os)), target_os = "windows"))]
        return self.os.end_input();
        #[cfg(not(any(all(target_os = "linux", not(makepad_os)), target_os = "windows")))]
        return Err(VideoFileError::new("end_input requires a file decoder"));
    }

    /// Whether output EOS has arrived and the last decoded picture has been pulled.
    pub fn finished(&self) -> bool {
        #[cfg(any(all(target_os = "linux", not(makepad_os)), target_os = "windows"))]
        return self.os.finished();
        #[cfg(not(any(all(target_os = "linux", not(makepad_os)), target_os = "windows")))]
        return false;
    }

    /// A live decoder for streams that need each picture as soon as it is decoded.
    /// Apple decodes each access unit synchronously: `push_packet` returns that unit's
    /// own picture, with no `ready_into` or `flush_into` needed.
    /// Linux tries the codec's installed GStreamer decoders in their measured order (H.264:
    /// libav, then hardware; H.265: hardware, then libav). Until the first
    /// picture arrives, a decoder that refuses the stream gives way to the next one,
    /// which receives the same access units. Each push waits up to 20 ms per decoder
    /// submission for its own picture; a later one can be polled with `ready_into`.
    /// Other platforms use the same decoder as [`Self::new`].
    pub fn new_low_latency(codec: StreamVideoCodec) -> Result<Self, VideoFileError> {
        #[cfg(all(target_os = "linux", not(makepad_os)))]
        return Ok(Self { os: OsStreamDecoder::new_low_latency(codec)? });
        #[cfg(all(target_vendor = "apple", not(makepad_os)))]
        return Ok(Self { os: OsStreamDecoder::new_low_latency(codec, false)? });
        #[cfg(not(all(any(target_os = "linux", target_vendor = "apple"), not(makepad_os))))]
        return Self::new(codec);
    }

    /// [`Self::new_low_latency`] whose frames stay on the GPU (`DecodedFrame::gpu`) where
    /// the backend can. Apple decodes each access unit synchronously into IOSurface-backed
    /// pictures; Linux returns CPU NV12 from the live decoder, as [`Self::new_low_latency`];
    /// other platforms use the same decoder as [`Self::new_gpu`].
    pub fn new_low_latency_gpu(codec: StreamVideoCodec) -> Result<Self, VideoFileError> {
        #[cfg(all(target_vendor = "apple", not(makepad_os)))]
        return Ok(Self { os: OsStreamDecoder::new_low_latency(codec, true)? });
        #[cfg(all(target_os = "linux", not(makepad_os)))]
        return Self::new_low_latency(codec);
        #[cfg(not(all(any(target_os = "linux", target_vendor = "apple"), not(makepad_os))))]
        return Self::new_gpu(codec);
    }

    /// Opens one of the codec's live GStreamer decoder entries for measuring its latency.
    /// Apps should use [`Self::new_low_latency`] for decoder selection.
    #[cfg(all(target_os = "linux", not(makepad_os)))]
    pub fn new_low_latency_engine(codec: StreamVideoCodec, element: &str) -> Result<Self, VideoFileError> {
        Ok(Self { os: OsStreamDecoder::new_low_latency_engine(codec, element)? })
    }

    /// A decoder whose frames stay on the GPU (`DecodedFrame::gpu`) where the backend can
    /// (macOS and Android). Other backends return CPU NV12 as from [`Self::new`].
    pub fn new_gpu(codec: StreamVideoCodec) -> Result<Self, VideoFileError> {
        Self::with_output(codec, true)
    }

    /// A decoder for a stream of about `size` pictures: Android opens its codec for that size
    /// (the stream's own size wins); elsewhere the same as [`Self::new`].
    pub fn with_size_hint(codec: StreamVideoCodec, size: [u32; 2]) -> Result<Self, VideoFileError> {
        #[cfg(target_os = "android")]
        return Ok(Self { os: OsStreamDecoder::new(codec, size)? });
        #[cfg(not(target_os = "android"))]
        {
            let _ = size;
            Self::with_output(codec, false)
        }
    }

    /// [`Self::with_size_hint`] whose frames stay on the GPU (`DecodedFrame::gpu`): Android's
    /// decoder renders into GPU-sampled hardware buffers; elsewhere as [`Self::new_gpu`].
    pub fn with_size_hint_gpu(codec: StreamVideoCodec, size: [u32; 2]) -> Result<Self, VideoFileError> {
        #[cfg(target_os = "android")]
        return Ok(Self { os: OsStreamDecoder::new_with(codec, size, true)? });
        #[cfg(not(target_os = "android"))]
        {
            let _ = size;
            Self::with_output(codec, true)
        }
    }

    /// The selected decoder's name, including any GStreamer settings on Linux.
    pub fn name(&self) -> Option<String> {
        #[cfg(any(makepad_os, target_os = "android", all(target_os = "linux", not(makepad_os))))]
        return Some(self.os.name());
        #[cfg(not(any(makepad_os, target_os = "android", all(target_os = "linux", not(makepad_os)))))]
        return None;
    }

    fn with_output(codec: StreamVideoCodec, gpu: bool) -> Result<Self, VideoFileError> {
        #[cfg(makepad_os)]
        {
            let os = OsStreamDecoder::new(codec, gpu)?;
            return Ok(Self { os });
        }
        #[cfg(all(target_vendor = "apple", not(makepad_os)))]
        {
            let os = OsStreamDecoder::new(codec, gpu)?;
            return Ok(Self { os });
        }
        #[cfg(all(target_os = "windows", not(makepad_os)))]
        {
            let _ = gpu;
            let os = OsStreamDecoder::new(codec)?;
            return Ok(Self { os });
        }
        #[cfg(all(target_os = "android", not(makepad_os)))]
        {
            return Ok(Self { os: OsStreamDecoder::new_with(codec, [1920, 1080], gpu)? });
        }
        #[cfg(all(target_os = "linux", not(makepad_os)))]
        {
            let _ = gpu;
            return Ok(Self { os: OsStreamDecoder::new(codec)? });
        }
        #[cfg(not(any(makepad_os, target_vendor = "apple", target_os = "windows", target_os = "android", target_os = "linux")))]
        {
            let _ = (codec, gpu);
            return Err(VideoFileError::new(UNSUPPORTED));
        }
    }

    /// Pushes an Annex-B H.264/HEVC access unit, raw VP8 or VP9 frame/superframe
    /// or AV1 temporal unit in low-overhead OBU format. Returns any pictures
    /// available now. Collect later output with `ready_into` and `flush_into`.
    pub fn push_packet(&mut self, annex_b: &[u8], pts_100ns: i64) -> Result<Vec<DecodedFrame>, VideoFileError> {
        let mut out = Vec::new();
        self.push_packet_into(annex_b, pts_100ns, &mut out)?;
        Ok(out)
    }

    /// Push one access unit and append its decoded pictures to the caller's output.
    pub fn push_packet_into(&mut self, annex_b: &[u8], pts_100ns: i64, out: &mut Vec<DecodedFrame>) -> Result<(), VideoFileError> {
        #[cfg(any(makepad_os, target_vendor = "apple", target_os = "windows", target_os = "android", target_os = "linux"))]
        return self.os.push_packet_into(annex_b, pts_100ns, out);
        #[cfg(not(any(makepad_os, target_vendor = "apple", target_os = "windows", target_os = "android", target_os = "linux")))]
        {
            let _ = (annex_b, pts_100ns, out);
            return Err(VideoFileError::new(UNSUPPORTED));
        }
    }

    /// Whether the push of this packet settles every packet before it: a picture of theirs that is
    /// not out when the push returns never comes. `false` where the decoder cannot promise that, as
    /// one that works on its own threads.
    pub fn settles_earlier(&self, annex_b: &[u8]) -> bool {
        #[cfg(makepad_os)]
        return self.os.settles_earlier(annex_b);
        #[cfg(not(makepad_os))]
        {
            let _ = annex_b;
            false
        }
    }

    /// Append any decoded pictures already ready in the decoder. This ordinarily
    /// returns without waiting. During Linux live startup, a stream refusal can
    /// reopen the decoder and replay pending units here.
    pub fn ready_into(&mut self, out: &mut Vec<DecodedFrame>) -> Result<(), VideoFileError> {
        #[cfg(any(makepad_os, target_vendor = "apple", target_os = "windows", target_os = "android", target_os = "linux"))]
        return self.os.ready_into(out);
        #[cfg(not(any(makepad_os, target_vendor = "apple", target_os = "windows", target_os = "android", target_os = "linux")))]
        {
            let _ = out;
            Ok(())
        }
    }

    /// Return storage for a later CPU picture. Every buffer with nonzero capacity is kept.
    pub fn recycle(&mut self, nv12: Vec<u8>) {
        #[cfg(any(makepad_os, target_vendor = "apple", target_os = "windows", target_os = "android", target_os = "linux"))]
        self.os.recycle(nv12);
        #[cfg(not(any(makepad_os, target_vendor = "apple", target_os = "windows", target_os = "android", target_os = "linux")))]
        let _ = nv12;
    }

    /// Number of CPU picture buffers obtained when there was no recycled buffer available.
    pub fn allocated_buffers(&self) -> u64 {
        #[cfg(any(makepad_os, target_vendor = "apple", target_os = "windows", target_os = "android", target_os = "linux"))]
        return self.os.allocated_buffers();
        #[cfg(not(any(makepad_os, target_vendor = "apple", target_os = "windows", target_os = "android", target_os = "linux")))]
        return 0;
    }

    /// Whether pictures decode on a hardware decoder (None: not known yet, or not reported on
    /// this platform).
    pub fn hardware(&self) -> Option<bool> {
        #[cfg(makepad_os)]
        return self.os.hardware();
        #[cfg(all(target_vendor = "apple", not(makepad_os)))]
        return self.os.hardware();
        #[cfg(all(target_os = "linux", not(makepad_os)))]
        return self.os.hardware();
        #[cfg(not(any(makepad_os, target_vendor = "apple", all(target_os = "linux", not(makepad_os)))))]
        return None;
    }

    /// Drains any frames still buffered inside the decoder (call at stream
    /// end; a decoder that reorders pictures holds some until then). Input
    /// after a flush has to start at a key picture: the Linux decoder starts
    /// over, without the earlier pictures to predict from.
    pub fn flush(&mut self) -> Result<Vec<DecodedFrame>, VideoFileError> {
        let mut out = Vec::new();
        self.flush_into(&mut out)?;
        Ok(out)
    }

    /// On a file decoder, end input and pull one ready batch. Continue calling
    /// `ready_into` until `finished`. Other decoders use their native flush.
    pub fn flush_into(&mut self, out: &mut Vec<DecodedFrame>) -> Result<(), VideoFileError> {
        #[cfg(any(makepad_os, target_vendor = "apple", target_os = "windows", target_os = "android", target_os = "linux"))]
        return self.os.flush_into(out);
        #[cfg(not(any(makepad_os, target_vendor = "apple", target_os = "windows", target_os = "android", target_os = "linux")))]
        {
            let _ = out;
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_picture_takes_its_pushed_time() {
        let mut last = None;
        let mut unclaimed = vec![30_000_000, 34_000_000, 32_000_000, 38_000_000, 36_000_000];
        assert_eq!(claim_pushed_time(&mut unclaimed, &mut last, 31_666_333), 30_000_000);
        for pts in [32_000_000, 34_000_000, 36_000_000, 38_000_000] {
            assert_eq!(claim_pushed_time(&mut unclaimed, &mut last, pts), pts);
        }
        assert!(unclaimed.is_empty());

        let mut last = None;
        let mut unclaimed = vec![30_000_000, 30_800_000, 30_400_000, 31_600_000, 31_200_000];
        assert_eq!(claim_pushed_time(&mut unclaimed, &mut last, 30_066_333), 30_000_000);

        let mut last = None;
        let mut unclaimed = vec![100, 60, 80];
        assert_eq!(claim_pushed_time(&mut unclaimed, &mut last, 100), 100);
        assert!(unclaimed.is_empty(), "drop both leading picture times");

        unclaimed.push(120);
        assert_eq!(claim_pushed_time(&mut unclaimed, &mut last, 100), 100);
        assert_eq!(unclaimed, [120], "a repeat leaves the next picture unclaimed");
        assert_eq!(claim_pushed_time(&mut unclaimed, &mut last, 120), 120);
        assert!(unclaimed.is_empty());
        assert_eq!(claim_pushed_time(&mut unclaimed, &mut last, 500), 500);

        let mut last = None;
        let mut unclaimed: Vec<_> = (0..21).map(|n| n * 400_000).collect();
        for n in 0..21 {
            assert_eq!(claim_pushed_time(&mut unclaimed, &mut last, n * 333_667), n * 400_000,
                "re-timed output {n} must take its pushed time in order");
        }
        assert!(unclaimed.is_empty(), "all 21 pushed times must be claimed");

        let mut last = Some(100);
        let mut unclaimed = vec![120];
        assert_eq!(claim_pushed_time(&mut unclaimed, &mut last, 100), 100, "an exact repeat keeps the last time");
        assert_eq!(unclaimed, [120], "an exact repeat claims nothing");
        assert_eq!(claim_pushed_time(&mut unclaimed, &mut last, 90), 120, "an earlier report takes the next pushed time");
        assert!(unclaimed.is_empty(), "the earlier report must consume the next pushed time");

        let mut last = Some(100);
        let mut unclaimed = Vec::new();
        assert_eq!(claim_pushed_time(&mut unclaimed, &mut last, 90), 100, "with nothing unclaimed, never below the last time");
    }

    #[cfg(any(all(target_os = "linux", not(makepad_os)), target_os = "macos", target_os = "windows"))]
    #[test]
    fn a_file_decoder_keeps_every_picture() {
        check_file_decoder(StreamVideoCodec::H264, false);
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        {
            check_file_decoder(StreamVideoCodec::Hevc, false);
            check_file_decoder(StreamVideoCodec::H264, true);
        }
    }

    #[cfg(any(all(target_os = "linux", not(makepad_os)), target_os = "macos", target_os = "windows"))]
    fn check_file_decoder(codec: StreamVideoCodec, keyframe_only: bool) {
        use crate::{VideoFileCodec, VideoFileEncoder, VideoFileEncoderOptions};
        use makepad_mp4_index::{parameter_sets_annex_b, parse_file, sample_to_annex_b, VideoCodec};
        let file_codec = match codec {
            StreamVideoCodec::H264 => VideoFileCodec::H264,
            StreamVideoCodec::Hevc => VideoFileCodec::H265,
            StreamVideoCodec::Vp9 | StreamVideoCodec::Av1 => return,
        };
        // At 25 fps the Windows encoder's three-second key has four pictures after it.
        const COUNT: u32 = 80;
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        let available = {
            let start = std::time::Instant::now();
            let result = VideoStreamDecoder::decodes_file(codec);
            eprintln!("{} decodes_file({codec:?}) = {result} in {:?}", std::env::consts::OS, start.elapsed());
            result
        };
        // A machine missing HEVC may also lack the recorder.
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        if codec == StreamVideoCodec::Hevc && !available {
            let track = FileTrack { codec, width: 64, height: 48, pictures: COUNT, duration_100ns: 32_000_000 };
            let e = VideoStreamDecoder::new_file(&track).err().expect("unavailable HEVC decoder must fail to open");
            #[cfg(target_os = "windows")]
            assert_eq!(e.context, crate::windows_stream_decoder::HEVC_MISSING);
            #[cfg(target_os = "linux")]
            for element in OsStreamDecoder::file_elements(codec) {
                assert!(e.context.contains(element), "missing decoder {element}: {e}");
            }
            eprintln!("HEVC file decoding not covered on this node: {e}");
            return;
        }
        let path = std::env::temp_dir().join(format!("makepad-reordered-{codec:?}-{}.mp4", std::process::id()));
        let mut encoder = VideoFileEncoder::new(path.to_str().unwrap(), VideoFileEncoderOptions {
            codec: file_codec, width: 64, height: 48, fps_num: 25, keyframe_only, ..Default::default()
        }).expect("open recording");
        let mut picture = vec![128; 64 * 48 * 3 / 2];
        for i in 0..COUNT {
            picture[..64 * 48].fill(32 + i as u8);
            encoder.push_frame_nv12(&picture, None).expect("encode picture");
        }
        encoder.finish().expect("finish recording");
        let bytes = std::fs::read(&path).expect("read recording");
        std::fs::remove_file(path).expect("clean up recording");
        let index = parse_file(&bytes).expect("index recording");
        let track = FileTrack {
            codec, width: index.width, height: index.height,
            pictures: index.samples.len().try_into().unwrap(), duration_100ns: index.duration_100ns,
        };
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        let decoder = {
            let start = std::time::Instant::now();
            let opened = VideoStreamDecoder::new_file(&track);
            eprintln!("{} {codec:?} file decoder open: {:?} in {:?}",
                std::env::consts::OS, opened.as_ref().map(|_| ()), start.elapsed());
            assert_eq!(available, opened.is_ok(), "file capability must agree with open");
            opened.expect("file decoder for recording")
        };
        let nal_length_size = match (&index.codec, codec) {
            (VideoCodec::H264 { nal_length_size, .. }, StreamVideoCodec::H264)
            | (VideoCodec::Hevc { nal_length_size, .. }, StreamVideoCodec::Hevc) => *nal_length_size,
            _ => panic!("recording must contain {codec:?}"),
        };
        let config = parameter_sets_annex_b(&index.codec);
        let recorded: Vec<_> = index.samples.iter().map(|s| {
            let mut unit = if s.sync { config.clone() } else { Vec::new() };
            let offset = s.offset as usize;
            sample_to_annex_b(&bytes[offset..offset + s.size as usize], nal_length_size, &mut unit).unwrap();
            (unit, s.pts_100ns)
        }).collect();
        let units = &recorded;
        let reordered = units.windows(2).any(|pair| pair[0].1 > pair[1].1);
        #[cfg(target_os = "windows")]
        eprintln!("Windows {codec:?} file recording: {} access units, reordered PTS = {reordered}", units.len());
        #[cfg(target_os = "linux")]
        let fallback = (codec == StreamVideoCodec::H264 && !keyframe_only && !reordered)
            .then(|| crate::linux_stream_decoder::tests::b_frame_units(COUNT));
        #[cfg(target_os = "linux")]
        let units = fallback.as_ref().unwrap_or(units);
        #[cfg(target_os = "macos")]
        if !reordered {
            eprintln!("Apple recording supplied no reordered pictures");
            assert!(VideoStreamDecoder::new_file(&track).is_err(), "unproven file route");
            return;
        }
        assert_eq!(units.len(), COUNT as usize, "one access unit per recorded picture");
        if keyframe_only {
            assert!(index.samples.iter().all(|s| s.sync), "every picture in the keyframe-only recording must be a sync sample");
        } else if codec == StreamVideoCodec::H264 {
            assert!(units.windows(2).any(|pair| pair[0].1 > pair[1].1), "H.264 recording must exercise reordering");
        }
        let expected = {
            let mut pts: Vec<_> = units.iter().map(|u| u.1).collect();
            pts.sort_unstable();
            pts
        };
        #[cfg(target_os = "macos")]
        {
            // Qualify the existing CPU path before offering it for file playback.
            let mut candidate = VideoStreamDecoder::new(StreamVideoCodec::H264).unwrap();
            let mut pictures = Vec::new();
            for (unit, pts) in units {
                candidate.push_packet_into(unit, *pts, &mut pictures).unwrap();
            }
            candidate.flush_into(&mut pictures).unwrap();
            let actual: Vec<_> = pictures.iter().map(|f| f.pts_100ns).collect();
            eprintln!("Apple file candidate: {} of {COUNT} pictures, in order = {}", actual.len(), actual == expected);
            assert_eq!(VideoStreamDecoder::new_file(&track).is_ok(), actual == expected,
                "Apple file opener must agree with the reordered recording");
        }
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        {
            #[cfg(target_os = "linux")]
            if codec == StreamVideoCodec::H264 && !keyframe_only { crate::linux_stream_decoder::tests::report_file_open_times(); }
            let no_size = VideoStreamDecoder::new_file(&FileTrack { width: 0, height: 0, ..track });
            if cfg!(target_os = "windows") && codec == StreamVideoCodec::Hevc {
                assert_eq!(no_size.err().expect("HEVC requires dimensions").context, "HEVC needs the track's picture size");
            } else {
                drop(no_size.expect("this decoder takes its size from the stream"));
            }
            assert!(expected.windows(2).all(|p| p[0] < p[1]), "recording needs distinct picture times");
            fn decode(mut decoder: VideoStreamDecoder, units: &[(Vec<u8>, i64)], size: Option<(u32, u32)>) -> Vec<i64> {
                let mut sent = 0;
                let mut frames = Vec::new();
                let mut actual = Vec::new();
                for round in 0..2_000_000 {
                    let mut pushed_last = false;
                    if sent < units.len() && decoder.wants_input() {
                        let (unit, pts) = &units[sent];
                        decoder.push_packet_into(unit, *pts, &mut frames).unwrap();
                        #[cfg(target_os = "windows")]
                        assert!(frames.is_empty(), "a file push must leave output for the pull");
                        sent += 1;
                        pushed_last = sent == units.len();
                    }
                    if round % 8 == 0 {
                        decoder.ready_into(&mut frames).unwrap();
                        assert!(frames.len() <= 4, "one pull fits the worker's batch");
                        for frame in frames.drain(..) {
                            if let Some(size) = size {
                                assert_eq!((frame.width, frame.height), size, "picture {} at PTS {} must have the stream size", actual.len(), frame.pts_100ns);
                            }
                            actual.push(frame.pts_100ns);
                        }
                    }
                    if decoder.take_restart() {
                        assert!(actual.is_empty() && frames.is_empty(), "a fallback requests replay before any picture");
                        sent = 0;
                    } else if pushed_last {
                        decoder.end_input().unwrap();
                        decoder.end_input().unwrap();
                        let (unit, pts) = &units[sent - 1];
                        assert!(decoder.push_packet_into(unit, *pts, &mut frames).is_err(), "input after EOS");
                    } else if decoder.finished() {
                        break;
                    }
                    std::thread::yield_now();
                }
                assert!(decoder.finished(), "drain did not finish: {sent} units, {} pictures", actual.len());
                actual
            }
            let real_size = (codec == StreamVideoCodec::Hevc).then_some((64, 48));
            assert_eq!(decode(decoder, units, real_size), expected, "{codec:?} keyframe_only={keyframe_only}: every pushed PTS must arrive once in display order");
            eprintln!("{} {codec:?} keyframe_only={keyframe_only}: every PTS arrived once in display order ({} pictures)", std::env::consts::OS, expected.len());
            if keyframe_only { return; }
            if codec == StreamVideoCodec::Hevc {
                #[cfg(target_os = "windows")]
                {
                    let hint = FileTrack { width: track.width * 2, height: track.height * 2, ..track };
                    let decoder = VideoStreamDecoder::new_file(&hint).expect("open with doubled size");
                    assert_eq!(decode(decoder, units, real_size), expected, "doubled size: every PTS in display order");
                    eprintln!("Windows HEVC doubled hint {}x{}: all {COUNT} pictures at 64x48, every PTS in display order", hint.width, hint.height);
                }
                return;
            }

            // Every time out must be one that went in. Only the session reproduced the timestamp fault.
            let keys: Vec<_> = index.samples.iter().enumerate().filter(|(_, s)| s.sync)
                .map(|(i, s)| (i, s.pts_100ns)).collect();
            let &(second, key_pts) = keys.get(1).unwrap_or_else(|| panic!("need a second sync sample; keys (index, PTS): {keys:?}"));
            let seek = recorded.get(second..second + 5).expect("the second key needs four following units");
            let start = std::time::Instant::now();
            let runs: Vec<_> = (0..8).map(|_| decode(VideoStreamDecoder::new_file(&track).expect("fresh file decoder"), seek, None)).collect();
            eprintln!("eight fresh file decoders took {:?}; key PTS {key_pts}, output PTS {runs:?}", start.elapsed());
            for (i, times) in runs.iter().enumerate() {
                assert_eq!(times.first(), Some(&key_pts), "fresh decoder {}: first picture must carry the key PTS", i + 1);
                assert!(times.iter().all(|pts| seek.iter().any(|u| u.1 == *pts)),
                    "fresh decoder {} returned a PTS outside its input: {times:?}", i + 1);
                assert!(times.windows(2).all(|p| p[0] < p[1]),
                    "fresh decoder {} must return pictures in ascending order: {times:?}", i + 1);
            }
        }
    }

    #[test]
    fn decodes_says_what_opens() {
        for codec in [StreamVideoCodec::H264, StreamVideoCodec::Hevc] {
            let decodes = VideoStreamDecoder::decodes(codec);
            let opened = VideoStreamDecoder::new_low_latency(codec).map(|decoder| decoder.name());
            eprintln!("{codec:?}: decodes={decodes}, new_low_latency={opened:?}");
            assert!(!decodes || opened.is_ok(), "an advertised {codec:?} live decoder must open: {opened:?}");
            let gpu = VideoStreamDecoder::probe_gpu_444(codec);
            eprintln!("{codec:?}: full-chroma GPU picture={}", gpu.is_some());
            if let Some(picture) = gpu {
                let rgb = picture.read_rgb8().expect("a biplanar full-chroma picture supports RGB readback");
                assert_eq!(rgb.len(), 64 * 64 * 3, "{codec:?}: tightly packed RGB");
                assert!(rgb.iter().all(|&v| v <= 2), "{codec:?}: limited-range black is black in RGB");
            }
            #[cfg(all(target_os = "linux", not(makepad_os)))]
            if let Ok(name) = opened {
                let name = name.expect("an open Linux decoder must report its element");
                assert!(OsStreamDecoder::live_elements(codec).contains(&name.as_str()),
                    "the reported {codec:?} decoder must be one of its live elements: {name}");
            }
        }
    }
}
