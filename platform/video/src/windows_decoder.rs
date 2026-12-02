//! Windows Media Foundation backend for the video FILE decoder seam.
//!
//! Source-reader based: an mp4 path in, decoded NV12 frames + 16-bit PCM
//! audio out. Hardware transforms and advanced video processing are enabled
//! so the OS auto-selects the hardware decoder MFT when one exists
//! (vendor-neutral) and performs any needed format conversion to NV12.

use {
    crate::{
        windows_encoder::{ensure_media_foundation, hr_err, to_wide},
        DecodedAudioChunk, DecodedVideoFrame, VideoColor, VideoFileCodec, VideoFileError,
        VideoFileInfo,
    },
    windows::{
        core::{GUID, PCWSTR},
        Win32::Media::MediaFoundation::{
            IMFSample, IMFSourceReader, MFAudioFormat_PCM, MFCreateAttributes,
            MFCreateMFByteStreamOnStream, MFCreateMediaType, MFCreateSourceReaderFromByteStream,
            MFCreateSourceReaderFromURL, MFMediaType_Audio, MFMediaType_Video, MFVideoFormat_H264,
            MFVideoFormat_HEVC, MFVideoFormat_NV12, MF_BYTESTREAM_CONTENT_TYPE,
            MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_BLOCK_ALIGNMENT, MF_MT_AUDIO_NUM_CHANNELS,
            MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE,
            MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE, MF_MT_MINIMUM_DISPLAY_APERTURE, MF_MT_SUBTYPE,
            MF_PD_DURATION, MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS,
            MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED, MF_SOURCE_READERF_ENDOFSTREAM,
            MF_SOURCE_READER_ALL_STREAMS, MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING,
            MF_SOURCE_READER_FIRST_AUDIO_STREAM, MF_SOURCE_READER_FIRST_VIDEO_STREAM,
            MF_SOURCE_READER_MEDIASOURCE, MF_MT_TRANSFER_FUNCTION, MF_MT_VIDEO_NOMINAL_RANGE,
            MF_MT_VIDEO_PRIMARIES, MF_MT_YUV_MATRIX, MFNominalRange_0_255,
            MFVideoPrimaries_BT2020, MFVideoPrimaries_BT470_2_SysBG, MFVideoPrimaries_BT709,
            MFVideoPrimaries_SMPTE170M, MFVideoPrimaries_SMPTE240M, MFVideoTransFunc_2020,
            MFVideoTransFunc_2084, MFVideoTransFunc_240M, MFVideoTransFunc_709,
            MFVideoTransFunc_HLG, MFVideoTransFunc_sRGB, MFVideoTransferMatrix_BT2020_10,
            MFVideoTransferMatrix_BT2020_12, MFVideoTransferMatrix_BT601,
            MFVideoTransferMatrix_BT709,
        },
        Win32::System::Com::StructuredStorage::{
            PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0,
        },
        Win32::System::Variant::{VT_I8, VT_UI8},
        Win32::UI::Shell::SHCreateMemStream,
    },
};

pub struct WindowsVideoFileDecoder {
    reader: IMFSourceReader,
    info: VideoFileInfo,
    /// Decoded surface dimensions; codecs pad to block/CTU alignment, so the
    /// coded surface can be larger than the display picture in `info`.
    coded_width: u32,
    coded_height: u32,
    /// Unrounded display aperture, also the source geometry of a tightly packed MF sample.
    display_size: (u32, u32),
    video_stride: usize,
    video_eos: bool,
    audio_eos: bool,
    /// Opened for sound alone: the video stream was never selected, so
    /// nothing may read it and nothing may re-arm it.
    audio_only: bool,
    /// The colour of the bytes `next_frame` returns: the stream's, with the
    /// range of the reader's current NV12 output type.
    frame_color: VideoColor,
    /// The stream's colour attributes, for an output type that leaves some out.
    stream_codes: MfColorCodes,
}

/// The attributes of a media type that carry colour, as the SDK's raw values
/// (`None` when absent or 0 = unknown).
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
struct MfColorCodes {
    primaries: Option<u32>,
    transfer: Option<u32>,
    matrix: Option<u32>,
    range: Option<u32>,
}

impl MfColorCodes {
    unsafe fn read(mt: &windows::Win32::Media::MediaFoundation::IMFMediaType) -> Self {
        let get = |key: &GUID| mt.GetUINT32(key).ok().filter(|v| *v != 0);
        MfColorCodes {
            primaries: get(&MF_MT_VIDEO_PRIMARIES),
            transfer: get(&MF_MT_TRANSFER_FUNCTION),
            matrix: get(&MF_MT_YUV_MATRIX),
            range: get(&MF_MT_VIDEO_NOMINAL_RANGE),
        }
    }

    /// Each property from `self`, else from `other`.
    fn or(self, other: MfColorCodes) -> MfColorCodes {
        MfColorCodes {
            primaries: self.primaries.or(other.primaries),
            transfer: self.transfer.or(other.transfer),
            matrix: self.matrix.or(other.matrix),
            range: self.range.or(other.range),
        }
    }

    fn color(self, width: u32, height: u32) -> VideoColor {
        mf_to_color(self, width, height)
    }
}

/// The colour a media type declares (each property it leaves out: [`VideoColor::from_h273`]'s
/// fallback for the size).
pub(crate) unsafe fn media_type_color(mt: &windows::Win32::Media::MediaFoundation::IMFMediaType, width: u32, height: u32) -> VideoColor {
    MfColorCodes::read(mt).color(width, height)
}

/// MFVideoPrimaries_* to the H.273 ColourPrimaries code point (2 = unspecified).
fn mf_primaries_h273(v: Option<u32>) -> u32 {
    match v {
        Some(v) if v == MFVideoPrimaries_BT709.0 as u32 => 1,
        Some(v) if v == MFVideoPrimaries_BT470_2_SysBG.0 as u32 => 5,
        Some(v) if v == MFVideoPrimaries_SMPTE170M.0 as u32 => 6,
        // SMPTE 240M has the SMPTE 170M primaries
        Some(v) if v == MFVideoPrimaries_SMPTE240M.0 as u32 => 6,
        Some(v) if v == MFVideoPrimaries_BT2020.0 as u32 => 9,
        _ => 2,
    }
}

/// MFVideoTransFunc_* to the H.273 TransferCharacteristics code point.
fn mf_transfer_h273(v: Option<u32>) -> u32 {
    match v {
        Some(v) if v == MFVideoTransFunc_709.0 as u32 => 1,
        Some(v) if v == MFVideoTransFunc_240M.0 as u32 => 7,
        Some(v) if v == MFVideoTransFunc_sRGB.0 as u32 => 13,
        Some(v) if v == MFVideoTransFunc_2020.0 as u32 => 14,
        Some(v) if v == MFVideoTransFunc_2084.0 as u32 => 16,
        Some(v) if v == MFVideoTransFunc_HLG.0 as u32 => 18,
        _ => 2,
    }
}

/// MFVideoTransferMatrix_* to the H.273 MatrixCoefficients code point.
fn mf_matrix_h273(v: Option<u32>) -> u32 {
    match v {
        Some(v) if v == MFVideoTransferMatrix_BT709.0 as u32 => 1,
        Some(v) if v == MFVideoTransferMatrix_BT601.0 as u32 => 6,
        Some(v) if v == MFVideoTransferMatrix_BT2020_10.0 as u32 => 9,
        Some(v) if v == MFVideoTransferMatrix_BT2020_12.0 as u32 => 9,
        _ => 2,
    }
}

fn mf_to_color(codes: MfColorCodes, width: u32, height: u32) -> VideoColor {
    let full = codes.range == Some(MFNominalRange_0_255.0 as u32);
    VideoColor::from_h273(
        mf_primaries_h273(codes.primaries),
        mf_transfer_h273(codes.transfer),
        mf_matrix_h273(codes.matrix),
        full,
        width,
        height,
    )
}

fn gcd(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        let t = a % b;
        a = b;
        b = t;
    }
    a.max(1)
}

/// Read the display picture size from an MF_MT_MINIMUM_DISPLAY_APERTURE blob
/// (an MFVideoArea: two MFOffset {fract:u16, value:i16} + SIZE {cx:i32, cy:i32}).
unsafe fn display_aperture_size(
    media_type: &windows::Win32::Media::MediaFoundation::IMFMediaType,
) -> Option<(u32, u32)> {
    let mut blob = [0u8; 16];
    media_type
        .GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, &mut blob, None)
        .ok()?;
    let cx = i32::from_le_bytes(blob[8..12].try_into().unwrap());
    let cy = i32::from_le_bytes(blob[12..16].try_into().unwrap());
    if cx > 0 && cy > 0 {
        Some((cx as u32, cy as u32))
    } else {
        None
    }
}

/// Media Foundation may return a tight contiguous sample even when its media type
/// advertises padding. Keep the source UV offset independent of the rounded crop.
pub(super) unsafe fn pack_sample_nv12(
    sample: &IMFSample, coded: (u32, u32), stride: usize, display: (u32, u32), out: &mut Vec<u8>,
) -> Result<(u32, u32), VideoFileError> {
    let buffer = sample.ConvertToContiguousBuffer().map_err(|e| hr_err("ConvertToContiguousBuffer(video)", e))?;
    let (mut ptr, mut len) = (std::ptr::null_mut(), 0u32);
    buffer.Lock(&mut ptr, None, Some(&mut len)).map_err(|e| hr_err("IMFMediaBuffer::Lock(video)", e))?;
    let packed = (|| {
        let len = len as usize;
        if ptr.is_null() || len > isize::MAX as usize { return None }
        let bytes = std::slice::from_raw_parts(ptr, len);
        let coded_rows = coded.1 as usize;
        let layouts = [
            (stride, coded_rows),
            (coded.0 as usize, coded_rows),
            (display.0 as usize, coded_rows),
            (display.0 as usize, display.1 as usize),
        ];
        // A tight alternative must account for the complete sample. Otherwise trust
        // the negotiated stride and let the packer check the last visible row.
        let (stride, rows) = layouts.into_iter().find(|&(stride, rows)| {
            rows.checked_add(rows.div_ceil(2)).and_then(|n| stride.checked_mul(n)) == Some(len)
        }).unwrap_or((stride, coded_rows));
        let (y, uv) = bytes.split_at_checked(stride.checked_mul(rows)?)?;
        crate::nv12::tight_nv12_into(y, stride, uv, stride, display.0, display.1, out)
    })();
    buffer.Unlock().map_err(|e| hr_err("IMFMediaBuffer::Unlock(video)", e))?;
    packed.ok_or_else(|| VideoFileError::new(format!("cannot pack {}x{} NV12 from {len} bytes", display.0, display.1)))
}

impl WindowsVideoFileDecoder {
    pub fn open(path: &str) -> Result<Self, VideoFileError> {
        ensure_media_foundation()?;
        unsafe {
            let reader = Self::reader_from_url(path, true)?;
            Self::from_reader(reader)
        }
    }

    /// Open the container for its sound alone. The video stream is never
    /// selected, so a file with no picture in it opens where [`Self::open`]
    /// refuses -- and a file that has one does not pay to demux it.
    pub fn open_audio(path: &str) -> Result<Self, VideoFileError> {
        ensure_media_foundation()?;
        unsafe {
            let reader = Self::reader_from_url(path, false)?;
            Self::from_reader_audio_only(reader)
        }
    }

    /// The reader both doors are built from. One helper rather than two,
    /// so they cannot drift apart on the attributes -- and the sound door
    /// does not ask for picture processing on a file that has no picture.
    unsafe fn reader_from_url(
        path: &str,
        want_video: bool,
    ) -> Result<IMFSourceReader, VideoFileError> {
        unsafe {
            let mut attributes = None;
            MFCreateAttributes(&mut attributes, 2).map_err(|e| hr_err("MFCreateAttributes", e))?;
            let attributes = attributes.unwrap();
            attributes
                .SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)
                .map_err(|e| hr_err("set MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS", e))?;
            if want_video {
                attributes
                    .SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1)
                    .map_err(|e| {
                        hr_err("set MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING", e)
                    })?;
            }
            let wide_path = to_wide(path);
            MFCreateSourceReaderFromURL(PCWSTR(wide_path.as_ptr()), Some(&attributes))
                .map_err(|e| hr_err("MFCreateSourceReaderFromURL", e))
        }
    }

    /// Same as [`Self::open`] but over an in-RAM byte stream — the container
    /// never touches the filesystem. The stream is labeled `video/mp4` so
    /// source resolution does not depend on a URL extension.
    pub fn open_bytes(bytes: &[u8]) -> Result<Self, VideoFileError> {
        ensure_media_foundation()?;
        unsafe {
            let attributes = Self::reader_attributes()?;
            let istream = windows::Win32::System::Com::IStream::from_raw(SHCreateMemStream(
                Some(bytes.as_ptr()),
                bytes
                    .len()
                    .try_into()
                    .map_err(|_| VideoFileError::new("memory stream exceeds Win32 length"))?,
            ))
            .map_err(|e| hr_err("SHCreateMemStream", e))?;
            let byte_stream = MFCreateMFByteStreamOnStream(&istream)
                .map_err(|e| hr_err("MFCreateMFByteStreamOnStream", e))?;

            if let Ok(stream_attributes) =
                windows::Win32::Media::MediaFoundation::IMFAttributes::query(byte_stream.as_raw())
            {
                let content_type = to_wide("video/mp4");
                let _ = stream_attributes
                    .SetString(&MF_BYTESTREAM_CONTENT_TYPE, PCWSTR(content_type.as_ptr()));
            }
            let reader = MFCreateSourceReaderFromByteStream(&byte_stream, Some(&attributes))
                .map_err(|e| hr_err("MFCreateSourceReaderFromByteStream", e))?;
            Self::from_reader(reader)
        }
    }

    unsafe fn reader_attributes(
    ) -> Result<windows::Win32::Media::MediaFoundation::IMFAttributes, VideoFileError> {
        unsafe {
            let mut attributes = None;
            MFCreateAttributes(&mut attributes, 2).map_err(|e| hr_err("MFCreateAttributes", e))?;
            let attributes = attributes.unwrap();
            attributes
                .SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)
                .map_err(|e| hr_err("set MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS", e))?;
            attributes
                .SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1)
                .map_err(|e| hr_err("set MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING", e))?;
            Ok(attributes)
        }
    }

    unsafe fn from_reader(reader: IMFSourceReader) -> Result<Self, VideoFileError> {
        unsafe {
            let video_stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
            let audio_stream = MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32;

            // Compressed video info from the native type.
            let native = reader
                .GetNativeMediaType(video_stream, 0)
                .map_err(|e| hr_err("no video stream in file", e))?;
            let native_subtype = native
                .GetGUID(&MF_MT_SUBTYPE)
                .map_err(|e| hr_err("get native video subtype", e))?;
            #[allow(non_upper_case_globals)]
            let video_codec = match native_subtype {
                value if value == MFVideoFormat_HEVC => Some(VideoFileCodec::H265),
                value if value == MFVideoFormat_H264 => Some(VideoFileCodec::H264),
                _ => None,
            };
            let frame_rate = native
                .GetUINT64(&MF_MT_FRAME_RATE)
                .unwrap_or((30 << 32) | 1);
            let mut fps_num = (frame_rate >> 32) as u32;
            let mut fps_den = ((frame_rate & 0xffff_ffff) as u32).max(1);
            let g = gcd(fps_num, fps_den);
            fps_num /= g;
            fps_den /= g;
            // Display picture size: the codec pads the coded surface to block
            // alignment; the true picture lives in the display aperture when
            // one is present (checked on the decoded type below, then the
            // compressed type), else the native frame size.
            let native_size = native.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0);
            let mut display_width = (native_size >> 32) as u32;
            let mut display_height = (native_size & 0xffff_ffff) as u32;

            // Request NV12 output; the reader inserts decoder + converter.
            let out_type = MFCreateMediaType().map_err(|e| hr_err("MFCreateMediaType", e))?;
            out_type
                .as_IMFAttributes()
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .map_err(|e| hr_err("set decode major type", e))?;
            out_type
                .as_IMFAttributes()
                .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)
                .map_err(|e| hr_err("set decode subtype NV12", e))?;
            reader
                .SetCurrentMediaType(video_stream, None, &out_type)
                .map_err(|e| hr_err("SetCurrentMediaType(video NV12)", e))?;

            let current = reader
                .GetCurrentMediaType(video_stream)
                .map_err(|e| hr_err("GetCurrentMediaType(video)", e))?;
            let frame_size = current
                .as_IMFAttributes()
                .GetUINT64(&MF_MT_FRAME_SIZE)
                .map_err(|e| hr_err("get decoded frame size", e))?;
            let coded_width = (frame_size >> 32) as u32;
            let coded_height = (frame_size & 0xffff_ffff) as u32;
            if let Some((aw, ah)) =
                display_aperture_size(&current).or_else(|| display_aperture_size(&native))
            {
                display_width = aw;
                display_height = ah;
            }
            let width = if display_width != 0 {
                display_width.min(coded_width)
            } else {
                coded_width
            };
            let height = if display_height != 0 {
                display_height.min(coded_height)
            } else {
                coded_height
            };
            let display_size = (width, height);
            let (width, height) = crate::nv12::even_size(width, height)
                .ok_or_else(|| VideoFileError::new("decoded picture has no complete NV12 block"))?;
            let video_stride = current
                .as_IMFAttributes()
                .GetUINT32(&MF_MT_DEFAULT_STRIDE)
                .map(|v| (v as i32).unsigned_abs() as usize)
                .unwrap_or(coded_width as usize)
                .max(coded_width as usize);

            // Colour: what the stream says (the native type, else the decoder's
            // output type, which carries what the bitstream's VUI said), and the
            // range the reader delivers in.
            // The frames are what the output type says where it says it (the
            // reader's video processor may convert), else the stream's.
            let stream_codes = MfColorCodes::read(&native).or(MfColorCodes::read(&current));
            let stream_color = stream_codes.color(width, height);
            let frame_color = MfColorCodes::read(&current).or(stream_codes).color(width, height);

            // Audio: request 16-bit PCM at the native rate/layout when a
            // stream exists.
            let mut has_audio = false;
            let mut audio_sample_rate = 0u32;
            let mut audio_channels = 0u16;
            if let Ok(native_audio) = reader.GetNativeMediaType(audio_stream, 0) {
                let rate = native_audio
                    .GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND)
                    .unwrap_or(48000);
                let channels = native_audio
                    .GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS)
                    .unwrap_or(2)
                    .clamp(1, 2);
                let pcm_type = MFCreateMediaType().map_err(|e| hr_err("MFCreateMediaType", e))?;
                pcm_type
                    .as_IMFAttributes()
                    .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
                    .map_err(|e| hr_err("set decode audio major type", e))?;
                pcm_type
                    .as_IMFAttributes()
                    .SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)
                    .map_err(|e| hr_err("set decode audio subtype PCM", e))?;
                pcm_type
                    .as_IMFAttributes()
                    .SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)
                    .map_err(|e| hr_err("set decode audio bits", e))?;
                pcm_type
                    .as_IMFAttributes()
                    .SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, rate)
                    .map_err(|e| hr_err("set decode audio rate", e))?;
                pcm_type
                    .as_IMFAttributes()
                    .SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, channels)
                    .map_err(|e| hr_err("set decode audio channels", e))?;
                pcm_type
                    .as_IMFAttributes()
                    .SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, channels * 2)
                    .map_err(|e| hr_err("set decode audio block align", e))?;
                reader
                    .SetCurrentMediaType(audio_stream, None, &pcm_type)
                    .map_err(|e| hr_err("SetCurrentMediaType(audio PCM)", e))?;
                let current_audio = reader
                    .GetCurrentMediaType(audio_stream)
                    .map_err(|e| hr_err("GetCurrentMediaType(audio)", e))?;
                audio_sample_rate = current_audio
                    .GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND)
                    .unwrap_or(rate);
                audio_channels = current_audio
                    .GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS)
                    .unwrap_or(channels) as u16;
                has_audio = true;
            }

            // Duration from the presentation descriptor (VT_UI8, 100ns units).
            let mut duration_100ns = 0i64;
            if let Ok(prop) = reader.GetPresentationAttribute(
                MF_SOURCE_READER_MEDIASOURCE.0 as u32,
                &MF_PD_DURATION,
            ) {
                if prop.Anonymous.Anonymous.vt == VT_UI8 {
                    duration_100ns = prop.Anonymous.Anonymous.Anonymous.uhVal as i64;
                }
            }

            Ok(Self {
                reader,
                coded_width,
                coded_height,
                display_size,
                info: VideoFileInfo {
                    width,
                    height,
                    fps_num,
                    fps_den,
                    duration_100ns,
                    video_codec,
                    video_codec_fourcc: native_subtype.data1,
                    has_audio,
                    audio_sample_rate,
                    audio_channels,
                    color: stream_color,
                },
                video_stride,
                video_eos: false,
                audio_eos: false,
                audio_only: false,
                frame_color,
                stream_codes,
            })
        }
    }

    /// The sound door's other half: select the audio stream and nothing
    /// else, so no picture is demuxed at all and a container that has none
    /// is not refused for it.
    unsafe fn from_reader_audio_only(
        reader: IMFSourceReader,
    ) -> Result<Self, VideoFileError> {
        unsafe {
            let audio_stream = MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32;
            reader
                .SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)
                .map_err(|e| hr_err("deselect every stream", e))?;
            // Asked before the stream is selected, and worded the way the
            // other desktop arm words it, so the app reads one refusal
            // whatever machine it is on.
            let native_audio = reader
                .GetNativeMediaType(audio_stream, 0)
                .map_err(|e| hr_err("no audio stream in file", e))?;
            reader
                .SetStreamSelection(audio_stream, true)
                .map_err(|e| hr_err("select the audio stream", e))?;
            let rate = native_audio
                .GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND)
                .unwrap_or(48000);
            // Clamped for the same reason the picture door clamps it: a
            // wider layout's second channel is not the right ear, and the
            // caller pairs the first two.
            let channels = native_audio
                .GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS)
                .unwrap_or(2)
                .clamp(1, 2);
            let pcm_type = MFCreateMediaType().map_err(|e| hr_err("MFCreateMediaType", e))?;
            pcm_type
                .as_IMFAttributes()
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
                .map_err(|e| hr_err("set decode audio major type", e))?;
            pcm_type
                .as_IMFAttributes()
                .SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)
                .map_err(|e| hr_err("set decode audio subtype PCM", e))?;
            pcm_type
                .as_IMFAttributes()
                .SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)
                .map_err(|e| hr_err("set decode audio bits", e))?;
            pcm_type
                .as_IMFAttributes()
                .SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, rate)
                .map_err(|e| hr_err("set decode audio rate", e))?;
            pcm_type
                .as_IMFAttributes()
                .SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, channels)
                .map_err(|e| hr_err("set decode audio channels", e))?;
            pcm_type
                .as_IMFAttributes()
                .SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, channels * 2)
                .map_err(|e| hr_err("set decode audio block align", e))?;
            reader
                .SetCurrentMediaType(audio_stream, None, &pcm_type)
                .map_err(|e| hr_err("SetCurrentMediaType(audio PCM)", e))?;
            let current_audio = reader
                .GetCurrentMediaType(audio_stream)
                .map_err(|e| hr_err("GetCurrentMediaType(audio)", e))?;
            let audio_sample_rate = current_audio
                .GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND)
                .unwrap_or(rate);
            let audio_channels = current_audio
                .GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS)
                .unwrap_or(channels) as u16;
            // A source that reports no duration leaves it at zero rather
            // than failing the open, the same way the picture door treats it.
            let mut duration_100ns = 0i64;
            if let Ok(prop) = reader.GetPresentationAttribute(
                MF_SOURCE_READER_MEDIASOURCE.0 as u32,
                &MF_PD_DURATION,
            ) {
                if prop.Anonymous.Anonymous.vt == VT_UI8 {
                    duration_100ns = prop.Anonymous.Anonymous.Anonymous.uhVal as i64;
                }
            }
            Ok(Self {
                reader,
                coded_width: 0,
                coded_height: 0,
                display_size: (0, 0),
                info: VideoFileInfo {
                    width: 0,
                    height: 0,
                    fps_num: 0,
                    fps_den: 1,
                    duration_100ns,
                    video_codec: None,
                    video_codec_fourcc: 0,
                    has_audio: true,
                    audio_sample_rate,
                    audio_channels,
                    color: VideoColor::BT709,
                },
                video_stride: 0,
                // There is no picture to read, and saying so here is what
                // keeps `next_frame` from asking a deselected stream for one.
                video_eos: true,
                audio_eos: false,
                audio_only: true,
                frame_color: VideoColor::BT709,
                stream_codes: MfColorCodes::default(),
            })
        }
    }

    pub fn info(&self) -> &VideoFileInfo {
        &self.info
    }

    /// Refresh coded size/stride after MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.
    unsafe fn refresh_video_type(&mut self) -> Result<(), VideoFileError> {
        // A deselected video stream can still answer the query. An audio-only
        // reader has no picture geometry to refresh. Unpinned on purpose: a
        // media-type change is only raised for a stream being read, which an
        // audio-only reader never has, so no test can be relied on to catch
        // this line going away.
        if self.audio_only {
            return Ok(());
        }
        let video_stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
        if let Ok(current) = self.reader.GetCurrentMediaType(video_stream) {
            if let Ok(frame_size) = current.as_IMFAttributes().GetUINT64(&MF_MT_FRAME_SIZE) {
                let coded = ((frame_size >> 32) as u32, frame_size as u32);
                let display = (self.display_size.0.min(coded.0), self.display_size.1.min(coded.1));
                let size = crate::nv12::even_size(display.0, display.1)
                    .ok_or_else(|| VideoFileError::new("decoded picture has no complete NV12 block"))?;
                (self.coded_width, self.coded_height) = coded;
                self.display_size = display;
                (self.info.width, self.info.height) = size;
            }
            self.video_stride = current
                .as_IMFAttributes()
                .GetUINT32(&MF_MT_DEFAULT_STRIDE)
                .map(|v| (v as i32).unsigned_abs() as usize)
                .unwrap_or(self.coded_width as usize)
                .max(self.coded_width as usize);
            self.frame_color = MfColorCodes::read(&current).or(self.stream_codes).color(self.info.width, self.info.height);
        }
        Ok(())
    }

    /// Read the next sample from a stream, handling stream ticks and media
    /// type changes. Returns None at end of stream.
    unsafe fn read_stream_sample(
        &mut self,
        stream: u32,
        context: &str,
    ) -> Result<Option<(i64, IMFSample)>, VideoFileError> {
        loop {
            let mut flags = 0u32;
            let mut timestamp = 0i64;
            let mut sample: Option<IMFSample> = None;
            self.reader
                .ReadSample(
                    stream,
                    0,
                    None,
                    Some(&mut flags),
                    Some(&mut timestamp),
                    Some(&mut sample),
                )
                .map_err(|e| hr_err(context, e))?;
            if flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32 != 0 {
                self.refresh_video_type()?;
            }
            if let Some(sample) = sample {
                return Ok(Some((timestamp, sample)));
            }
            if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                return Ok(None);
            }
            // No sample and not EOS (e.g. a stream tick): read again.
        }
    }

    pub fn next_frame(&mut self) -> Result<Option<DecodedVideoFrame>, VideoFileError> {
        if self.video_eos {
            return Ok(None);
        }
        unsafe {
            let video_stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
            let Some((pts_100ns, sample)) =
                self.read_stream_sample(video_stream, "ReadSample(video)")?
            else {
                self.video_eos = true;
                return Ok(None);
            };
            let mut nv12 = Vec::new();
            let (width, height) = pack_sample_nv12(
                &sample, (self.coded_width, self.coded_height), self.video_stride, self.display_size, &mut nv12,
            )?;
            Ok(Some(DecodedVideoFrame {
                pts_100ns,
                width,
                height,
                nv12,
                color: self.frame_color,
            }))
        }
    }

    pub fn next_audio(&mut self) -> Result<Option<DecodedAudioChunk>, VideoFileError> {
        if self.audio_eos || !self.info.has_audio {
            return Ok(None);
        }
        unsafe {
            let audio_stream = MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32;
            let Some((pts_100ns, sample)) =
                self.read_stream_sample(audio_stream, "ReadSample(audio)")?
            else {
                self.audio_eos = true;
                return Ok(None);
            };
            let buffer = sample
                .ConvertToContiguousBuffer()
                .map_err(|e| hr_err("ConvertToContiguousBuffer(audio)", e))?;
            let mut ptr = std::ptr::null_mut();
            let mut len = 0u32;
            buffer
                .Lock(&mut ptr, None, Some(&mut len))
                .map_err(|e| hr_err("IMFMediaBuffer::Lock(audio)", e))?;
            let sample_count = len as usize / 2;
            let mut samples = vec![0i16; sample_count];
            std::ptr::copy_nonoverlapping(
                ptr as *const u8,
                samples.as_mut_ptr() as *mut u8,
                sample_count * 2,
            );
            let _ = buffer.Unlock();

            Ok(Some(DecodedAudioChunk {
                pts_100ns,
                sample_rate: self.info.audio_sample_rate,
                channels: self.info.audio_channels,
                samples,
            }))
        }
    }

    /// Position the demuxer at or before `target_100ns` and re-arm both
    /// streams. Landing exactly on the target is the facade's job: Media
    /// Foundation can only seek to a *sync sample*, so the reader restarts at
    /// the key frame at or before the target and the caller decodes forward
    /// from there.
    pub fn seek_to(&mut self, target_100ns: i64) -> Result<(), VideoFileError> {
        // How a media source answers a request to position past its own end is
        // source-specific — some accept it and report end-of-stream, some fail
        // the call. Clamping inside the file makes it the former everywhere,
        // so a past-the-end seek reaches EOS instead of erroring.
        let position_100ns = if self.info.duration_100ns > 0 {
            target_100ns.min(self.info.duration_100ns - 1)
        } else {
            target_100ns
        };
        unsafe {
            // NULL time format => position is 100ns units as a signed
            // LONGLONG. Built by hand rather than dropped through a
            // conversion so nothing can reinterpret the tag.
            let position = PROPVARIANT {
                Anonymous: PROPVARIANT_0 {
                    Anonymous: PROPVARIANT_0_0 {
                        vt: VT_I8,
                        wReserved1: 0,
                        wReserved2: 0,
                        wReserved3: 0,
                        Anonymous: PROPVARIANT_0_0_0 {
                            hVal: position_100ns,
                        },
                    },
                },
            };
            self.reader
                .SetCurrentPosition(&GUID::zeroed(), &position)
                .map_err(|e| hr_err("IMFSourceReader::SetCurrentPosition", e))?;
        }
        // The seek re-arms whatever streams there are: whatever
        // end-of-stream we had reached before is no longer where we are.
        // A reader opened for sound alone has no picture to re-arm, and
        // re-arming one would send the caller's discard loop at a stream
        // this reader will refuse.
        self.video_eos = self.audio_only;
        self.audio_eos = false;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{VideoMatrix, VideoPrimaries, VideoRange, VideoTransfer};

    #[test]
    fn mf_codes_map_to_video_color() {
        let hd = MfColorCodes {
            primaries: Some(MFVideoPrimaries_BT709.0 as u32),
            transfer: Some(MFVideoTransFunc_709.0 as u32),
            matrix: Some(MFVideoTransferMatrix_BT709.0 as u32),
            range: Some(MFNominalRange_0_255.0 as u32),
        };
        let c = mf_to_color(hd, 1920, 1080);
        assert_eq!((c.matrix, c.range, c.primaries, c.transfer), (VideoMatrix::Bt709, VideoRange::Full, VideoPrimaries::Bt709, VideoTransfer::Sdr));
        let hdr = MfColorCodes {
            primaries: Some(MFVideoPrimaries_BT2020.0 as u32),
            transfer: Some(MFVideoTransFunc_2084.0 as u32),
            matrix: Some(MFVideoTransferMatrix_BT2020_10.0 as u32),
            range: None,
        };
        let c = mf_to_color(hdr, 3840, 2160);
        assert_eq!((c.matrix, c.transfer, c.range), (VideoMatrix::Bt2020, VideoTransfer::Pq, VideoRange::Limited));
        let hlg = MfColorCodes { transfer: Some(MFVideoTransFunc_HLG.0 as u32), ..hdr };
        assert_eq!(mf_to_color(hlg, 3840, 2160).transfer, VideoTransfer::Hlg);
        // nothing said: size guess
        assert_eq!(mf_to_color(MfColorCodes::default(), 1920, 1080), VideoColor::BT709);
        assert_eq!(mf_to_color(MfColorCodes::default(), 720, 576).primaries, VideoPrimaries::Bt470bg);
        let smpte240 = MfColorCodes { primaries: Some(MFVideoPrimaries_SMPTE240M.0 as u32), ..Default::default() };
        assert_eq!(mf_to_color(smpte240, 1280, 720).primaries, VideoPrimaries::Smpte170m);
    }
}
