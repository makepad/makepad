//! Windows H.264 and HEVC stream and file decoder. Both use
//! synchronous Media Foundation transforms, driven directly via
//! `IMFTransform::ProcessInput`/`ProcessOutput` (see [`crate::windows_
//! mft`]).
//!
//! No DXVA/hardware surface path — output is read back to system memory
//! NV12 via `IMFMediaBuffer::Lock`, same as the file-based decoder.
//!
//! Lifecycle, as measured on a real box (2026-09-02, GPU-A node):
//! 1. Input type = bare H.264 (no frame-size hint; the SPS decides).
//! 2. An output type committed BEFORE the first `ProcessOutput` — the
//!    decoder offers NV12 (at a placeholder size) as soon as the input type
//!    is set, and `ProcessOutput` without one is `MF_E_TRANSFORM_TYPE_NOT_
//!    SET`, not a stream change.
//! 3. `ProcessOutput` reports `MF_E_TRANSFORM_STREAM_CHANGE` once the real
//!    picture size is known; re-negotiate and retry.
//! 4. The decoder delays output by the DPB size it derives from the SPS
//!    `level_idc` — neither `MF_LOW_LATENCY` nor `CODECAPI_AVLowLatencyMode`
//!    shortens that (both accepted, both without effect: six access units
//!    in, nothing out until DRAIN). Rewriting `level_idc` to 1.0 in every
//!    SPS gives a one-picture DPB and every picture comes out as the next
//!    access unit arrives. Both switches are still set for decoders that
//!    do honour them. File playback keeps the stream's DPB and matches output
//!    sample times to pushed times in presentation order (see `claim_pushed_time`).
//!
//! `MAKEPAD_H264_DEBUG=<file>` traces every step (see [`crate::stream_debug`]).

use crate::annex_b;
use crate::stream_debug::{self as dbg, hex_hr};
use crate::stream_decoder::{claim_pushed_time, DecodedFrame, FileTrack, PictureBuffers};
use crate::stream_encoder::StreamVideoCodec;
use crate::windows_encoder::{ensure_media_foundation, hr_err};
use crate::windows_mft;
use crate::{VideoColor, VideoFileError};
use std::collections::VecDeque;
use windows::Win32::Media::MediaFoundation::*;
use windows::{
    core::{GUID, HRESULT},
    Win32::Media::MediaFoundation::{
        IMFMediaType, IMFSample, IMFTransform, MFCreateMediaType, MFCreateMemoryBuffer,
        MFCreateSample, MFMediaType_Video, MFVideoFormat_H264, MFVideoFormat_NV12,
        MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
    },
    Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_INPROC_SERVER},
};

/// The `level_idc` every SPS is rewritten to (level 1.0, MaxDpbMbs 396):
/// one decoded picture of DPB for anything 352x288 or larger, which is
/// what turns the decoder into a one-access-unit-latency pipeline. Live
/// streams here are IPPP with one reference picture, which such a DPB
/// holds; the decoder does not validate the level against the picture
/// size (a 512x512 stream at "level 1.0" decodes cleanly).
const LOW_DELAY_LEVEL_IDC: u8 = 10;

/// Output allocation floor while the decoder still reports a placeholder
/// size (1080p NV12): the first real picture must fit before the stream
/// change that tells us its size has been processed.
const OUTPUT_BUFFER_FLOOR: u32 = 1920 * 1088 * 3 / 2;

/// How many consecutive type re-negotiations one `ProcessOutput` pump may
/// do before giving up — a decoder that keeps flipping types is broken.
const MAX_RENEGOTIATIONS: u32 = 4;

// Media Foundation constants absent from the pinned bindings.
const MFT_CATEGORY_VIDEO_DECODER: GUID = GUID::from_u128(0xd6c02d4b_6833_45b4_971a_05a4b04bab91);
const MFT_ENUM_FLAG_SYNCMFT: MFT_ENUM_FLAG = MFT_ENUM_FLAG(0x1);

pub(crate) const HEVC_MISSING: &str =
    "this computer has no HEVC decoder: install Windows's HEVC video extension to play this movie";

unsafe fn input_type(subtype: &GUID) -> Result<IMFMediaType, VideoFileError> {
    let ty = MFCreateMediaType().map_err(|e| hr_err("MFCreateMediaType(in)", e))?;
    ty.as_IMFAttributes().SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
        .map_err(|e| hr_err("set in major type", e))?;
    ty.as_IMFAttributes().SetGUID(&MF_MT_SUBTYPE, subtype)
        .map_err(|e| hr_err("set in subtype", e))?;
    Ok(ty)
}

/// The first synchronous decoder that accepts HEVC with in-band parameter sets.
unsafe fn hevc_transform(track: Option<&FileTrack>) -> Result<Option<(IMFTransform, IMFActivate)>, VideoFileError> {
    ensure_media_foundation()?;
    let input = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_HEVC };
    let mut entries = std::ptr::null_mut();
    let mut count = 0;
    MFTEnumEx(
        MFT_CATEGORY_VIDEO_DECODER,
        MFT_ENUM_FLAG(MFT_ENUM_FLAG_SYNCMFT.0 | MFT_ENUM_FLAG_SORTANDFILTER.0),
        Some(&input), None, &mut entries, &mut count,
    ).map_err(|e| hr_err("MFTEnumEx(HEVC)", e))?;
    let list: Vec<_> = (0..count as usize).map(|i| IMFActivate::from_raw(*entries.add(i))).collect();
    CoTaskMemFree(Some(entries.cast()));
    if list.is_empty() { return Ok(None); }

    let ty = input_type(&MFVideoFormat_HEVC)?;
    if let Some(track) = track {
        let size = (u64::from(track.width) << 32) | u64::from(track.height);
        ty.as_IMFAttributes().SetUINT64(&MF_MT_FRAME_SIZE, size).map_err(|e| hr_err("set HEVC frame size", e))?;
    }
    let mut refused = Vec::new();
    for entry in list {
        let activate = match entry {
            Ok(activate) => activate,
            Err(e) => {
                refused.push(hr_err("HEVC decoder entry", e).to_string());
                continue;
            }
        };
        let opened = activate.ActivateObject(&IMFTransform::IID)
            .and_then(|raw| IMFTransform::from_raw(raw))
            .map_err(|e| hr_err("ActivateObject(HEVC)", e))
            .and_then(|transform| {
                transform.SetInputType(0, &ty, 0).map_err(|e| hr_err("SetInputType(HEVC)", e))?;
                Ok(transform)
            });
        match opened {
            Ok(transform) => return Ok(Some((transform, activate))),
            Err(e) => {
                let _ = activate.ShutdownObject();
                refused.push(e.to_string());
            }
        }
    }
    Err(VideoFileError::new(format!("Windows HEVC decoder refused: {}", refused.join("; "))))
}

fn create_transform(codec: StreamVideoCodec, track: Option<&FileTrack>) -> Result<(IMFTransform, Option<IMFActivate>), VideoFileError> {
    if matches!(codec, StreamVideoCodec::Vp9 | StreamVideoCodec::Av1) {
        return Err(VideoFileError::new("Windows stream decoder does not support VP9/AV1"));
    }
    if codec == StreamVideoCodec::Hevc {
        return unsafe { hevc_transform(track)? }.map(|(transform, entry)| (transform, Some(entry)))
            .ok_or_else(|| VideoFileError::new(HEVC_MISSING));
    }
    ensure_media_foundation()?;
    unsafe {
        CoCreateInstance(
            &CMSH264DecoderMFT,
            None,
            CLSCTX_INPROC_SERVER,
            &IMFTransform::IID,
        )
        .and_then(|raw| IMFTransform::from_raw(raw))
    }
    .map(|transform| (transform, None))
    .map_err(|e| hr_err("CoCreateInstance(CLSID_CMSH264DecoderMFT)", e))
}

fn make_input_sample(annex_b: &[u8], pts_100ns: i64) -> Result<IMFSample, VideoFileError> {
    unsafe {
        let buffer = MFCreateMemoryBuffer(annex_b.len().max(1) as u32)
            .map_err(|e| hr_err("MFCreateMemoryBuffer", e))?;
        let mut ptr = std::ptr::null_mut();
        buffer
            .Lock(&mut ptr, None, None)
            .map_err(|e| hr_err("Lock", e))?;
        std::ptr::copy_nonoverlapping(annex_b.as_ptr(), ptr, annex_b.len());
        buffer.Unlock().map_err(|e| hr_err("Unlock", e))?;
        buffer
            .SetCurrentLength(annex_b.len() as u32)
            .map_err(|e| hr_err("SetCurrentLength", e))?;
        let sample = MFCreateSample().map_err(|e| hr_err("MFCreateSample", e))?;
        sample
            .AddBuffer(&buffer)
            .map_err(|e| hr_err("AddBuffer", e))?;
        sample
            .SetSampleTime(pts_100ns)
            .map_err(|e| hr_err("SetSampleTime", e))?;
        Ok(sample)
    }
}

fn make_output_sample(size: u32) -> Result<IMFSample, VideoFileError> {
    unsafe {
        let buffer = MFCreateMemoryBuffer(size.max(1))
            .map_err(|e| hr_err("MFCreateMemoryBuffer(out)", e))?;
        let sample = MFCreateSample().map_err(|e| hr_err("MFCreateSample(out)", e))?;
        sample
            .AddBuffer(&buffer)
            .map_err(|e| hr_err("AddBuffer(out)", e))?;
        Ok(sample)
    }
}

/// `(width, height)` from a media type's `MF_MT_FRAME_SIZE`, `None` while
/// the decoder still carries a placeholder (absent or zero) size.
unsafe fn frame_size_of(media_type: &IMFMediaType) -> Option<(u32, u32)> {
    let packed = media_type
        .as_IMFAttributes()
        .GetUINT64(&MF_MT_FRAME_SIZE)
        .ok()?;
    let size = ((packed >> 32) as u32, (packed & 0xFFFF_FFFF) as u32);
    (size.0 > 0 && size.1 > 0).then_some(size)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FileEnd {
    Open,
    InputEnded,
    EndNotified,
    Draining,
    Finished,
}

struct FileInput {
    accepting: bool,
    waiting: Option<(Vec<u8>, i64)>,
    end: FileEnd,
    unclaimed: Vec<i64>,
    last_claimed: Option<i64>,
    logged_time: bool,
}

impl FileInput {
    /// A refusal leaves ownership with the caller.
    fn submit(transform: &IMFTransform, unit: &[u8], pts: i64) -> Result<bool, VideoFileError> {
        u32::try_from(unit.len()).map_err(|_| VideoFileError::new("access unit exceeds Media Foundation buffer size"))?;
        let sample = make_input_sample(unit, pts)?;
        match unsafe { transform.ProcessInput(0, &sample, 0) } {
            Ok(()) => Ok(true),
            Err(hr) if hr.0 == MF_E_NOTACCEPTING.0 => Ok(false),
            Err(hr) => Err(hr_err("IMFTransform::ProcessInput", hr)),
        }
    }

    fn drain_if_ready(&mut self, transform: &IMFTransform) -> Result<(), VideoFileError> {
        if self.waiting.is_none() && self.end == FileEnd::InputEnded {
            unsafe { transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0) }
                .map_err(|e| hr_err("ProcessMessage(END_OF_STREAM)", e))?;
            self.end = FileEnd::EndNotified;
        }
        if self.end == FileEnd::EndNotified {
            unsafe { transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0) }
                .map_err(|e| hr_err("ProcessMessage(COMMAND_DRAIN)", e))?;
            self.end = FileEnd::Draining;
        }
        Ok(())
    }

    /// Retry the one refused unit when the transform requests input. Only a new
    /// submission requires another ProcessOutput in this pull.
    fn on_need_more_input(&mut self, transform: &IMFTransform) -> Result<bool, VideoFileError> {
        self.accepting = true;
        if self.end == FileEnd::Draining {
            self.end = FileEnd::Finished;
        }
        let Some((unit, pts)) = &self.waiting else { return Ok(false) };
        self.accepting = Self::submit(transform, unit, *pts)?;
        if self.accepting {
            self.waiting = None;
            self.drain_if_ready(transform)?;
        }
        Ok(self.accepting)
    }
}

pub struct WindowsStreamDecoder {
    transform: IMFTransform,
    activate: Option<IMFActivate>,
    codec: StreamVideoCodec,
    file: Option<FileInput>,
    provides_samples: bool,
    output_buffer_size: u32,
    width: u32,
    height: u32,
    output_stride: usize,
    /// The output type's colour (the stream's VUI as the decoder reports it).
    color: VideoColor,
    pending_pts: VecDeque<i64>,
    buffers: PictureBuffers,
    packets_in: u64,
    frames_out: u64,
    pumps: u64,
}

impl WindowsStreamDecoder {
    pub fn decodes(codec: StreamVideoCodec) -> bool {
        static H264: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        static HEVC: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let cached = match codec {
            StreamVideoCodec::H264 => &H264,
            StreamVideoCodec::Hevc => &HEVC,
            StreamVideoCodec::Vp9 | StreamVideoCodec::Av1 => return false,
        };
        *cached.get_or_init(|| Self::new(codec).is_ok())
    }

    pub fn decodes_file(codec: StreamVideoCodec) -> bool {
        if codec == StreamVideoCodec::H264 { return Self::decodes(codec); }
        if codec != StreamVideoCodec::Hevc { return false; }
        static HEVC: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *HEVC.get_or_init(|| unsafe {
            if let Ok(Some((_transform, activate))) = hevc_transform(None) {
                let _ = activate.ShutdownObject();
                true
            } else {
                false
            }
        })
    }

    pub fn new(codec: StreamVideoCodec) -> Result<Self, VideoFileError> {
        Self::open(codec, None)
    }

    pub fn new_file(track: &FileTrack) -> Result<Self, VideoFileError> {
        if track.codec == StreamVideoCodec::Hevc && (track.width == 0 || track.height == 0) {
            return Err(VideoFileError::new("HEVC needs the track's picture size"));
        }
        Self::open(track.codec, Some(track))
    }

    fn open(codec: StreamVideoCodec, track: Option<&FileTrack>) -> Result<Self, VideoFileError> {
        let (transform, activate) = create_transform(codec, track)?;
        unsafe {
            if track.is_none() {
                match transform.GetAttributes() {
                    Ok(attributes) => {
                        let set = attributes.SetUINT32(&MF_LOW_LATENCY, 1);
                        dbg::log(|| format!("h264dec: MF_LOW_LATENCY set -> {set:?}"));
                    }
                    Err(e) => dbg::log(|| {
                        format!("h264dec: GetAttributes failed {e:?} (no low-latency attribute)")
                    }),
                }
                let codec_api =
                    windows_mft::set_codec_api_u32(&transform, &CODECAPI_AVLowLatencyMode, 1);
                dbg::log(|| format!("h264dec: CODECAPI_AVLowLatencyMode set -> {codec_api:?}"));
            }
            // Enumerated HEVC transforms have already committed their input type.
            if codec == StreamVideoCodec::H264 {
                let ty = input_type(&MFVideoFormat_H264)?;
                transform.SetInputType(0, &ty, 0).map_err(|e| hr_err("IMFTransform::SetInputType", e))?;
            }
        }
        let mut decoder = Self {
            transform,
            activate,
            codec,
            file: track.map(|_| FileInput {
                accepting: true, waiting: None, end: FileEnd::Open,
                unclaimed: Vec::new(), last_claimed: None, logged_time: false,
            }),
            provides_samples: false,
            output_buffer_size: OUTPUT_BUFFER_FLOOR,
            width: 0,
            height: 0,
            output_stride: 0,
            color: VideoColor::BT709,
            pending_pts: VecDeque::new(),
            buffers: PictureBuffers::default(),
            packets_in: 0,
            frames_out: 0,
            pumps: 0,
        };
        // Committing an output type up front is what makes the first
        // ProcessOutput answer NEED_MORE_INPUT / STREAM_CHANGE instead of
        // TYPE_NOT_SET; a decoder that refuses this early is still driven
        // through the TYPE_NOT_SET branch of the pump.
        if let Err(e) = decoder.negotiate_output_type() {
            dbg::log(|| format!("h264dec: eager output negotiation failed: {e}"));
        }
        unsafe {
            decoder
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .map_err(|e| hr_err("ProcessMessage(BEGIN_STREAMING)", e))?;
            decoder
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .map_err(|e| hr_err("ProcessMessage(START_OF_STREAM)", e))?;
        }
        dbg::log(|| format!("Windows decoder: ready (input {codec:?}, streaming notified)"));
        Ok(decoder)
    }

    /// Walks `GetOutputAvailableType` for an NV12 entry and commits it with
    /// `SetOutputType`, then refreshes size, stride, allocation mode and
    /// buffer size from the committed type. Called eagerly at construction
    /// (placeholder size) and again on every stream change (real size).
    fn negotiate_output_type(&mut self) -> Result<(), VideoFileError> {
        unsafe {
            let mut chosen = None;
            let mut offered = Vec::new();
            for index in 0.. {
                let Ok(candidate) = self.transform.GetOutputAvailableType(0, index) else {
                    break;
                };
                let subtype = candidate.as_IMFAttributes().GetGUID(&MF_MT_SUBTYPE).ok();
                offered.push(
                    subtype
                        .map(|g| format!("{g:?}"))
                        .unwrap_or_else(|| "?".into()),
                );
                if subtype == Some(MFVideoFormat_NV12) && chosen.is_none() {
                    chosen = Some(candidate);
                }
            }
            dbg::log(|| {
                format!(
                    "h264dec: output types offered: {} (nv12 {})",
                    offered.join(", "),
                    chosen.is_some()
                )
            });
            let Some(chosen_type) = chosen else {
                return Err(VideoFileError::new(format!("Windows {:?} decoder: no NV12 output type offered", self.codec)));
            };
            #[cfg(test)]
            if self.codec == StreamVideoCodec::Hevc {
                eprintln!("Windows HEVC offered NV12 size {:?}", frame_size_of(&chosen_type));
            }
            self.transform
                .SetOutputType(0, &chosen_type, 0)
                .map_err(|e| hr_err("SetOutputType(NV12)", e))?;
            self.refresh_output_geometry(&chosen_type)?;
        }
        Ok(())
    }

    unsafe fn refresh_output_geometry(
        &mut self,
        committed: &IMFMediaType,
    ) -> Result<(), VideoFileError> {
        if let Some((width, height)) = frame_size_of(committed) {
            crate::nv12::even_size(width, height)
                .ok_or_else(|| VideoFileError::new("decoded picture has no complete NV12 block"))?;
            self.width = width;
            self.height = height;
            self.color = crate::windows_decoder::media_type_color(committed, width, height);
            self.output_stride = committed
                .as_IMFAttributes()
                .GetUINT32(&MF_MT_DEFAULT_STRIDE)
                .map(|stride| (stride as i32).unsigned_abs() as usize)
                .unwrap_or(width as usize)
                .max(width as usize);
        }
        let stream_info = self
            .transform
            .GetOutputStreamInfo(0)
            .map_err(|e| hr_err("GetOutputStreamInfo", e))?;
        self.provides_samples =
            stream_info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 != 0;
        let needed = (self.output_stride as u32).saturating_mul(self.height.div_ceil(2).saturating_mul(3));
        self.output_buffer_size = stream_info.cbSize.max(needed).max(OUTPUT_BUFFER_FLOOR);
        dbg::log(|| {
            format!(
                "h264dec: output committed {}x{} stride {} flags 0x{:x} cbSize {} -> alloc {}",
                self.width,
                self.height,
                self.output_stride,
                stream_info.dwFlags,
                stream_info.cbSize,
                self.output_buffer_size
            )
        });
        Ok(())
    }

    pub fn push_packet_into(
        &mut self,
        annex_b_data: &[u8],
        pts_100ns: i64,
        out: &mut Vec<DecodedFrame>,
    ) -> Result<(), VideoFileError> {
        // See `WindowsStreamEncoder::push_frame_nv12`'s identical comment —
        // this type is `Send` and may be called from a different thread
        // than the one that constructed it; re-assert MTA membership here.
        ensure_media_foundation()?;
        dbg::dump_packet(self.packets_in, annex_b_data);
        if let Some(file) = &mut self.file {
            if file.end != FileEnd::Open {
                return Err(VideoFileError::new("video decoder input ended"));
            }
            if file.waiting.is_some() {
                return Err(VideoFileError::new("video decoder is waiting to submit an access unit"));
            }
            file.accepting = FileInput::submit(&self.transform, annex_b_data, pts_100ns)?;
            if !file.accepting {
                file.waiting = Some((annex_b_data.to_vec(), pts_100ns));
            }
            file.unclaimed.push(pts_100ns);
            self.packets_in += 1;
            return Ok(());
        }
        self.packets_in += 1;
        let low_delay = if self.codec == StreamVideoCodec::H264 {
            annex_b::with_sps_level_idc(annex_b_data, LOW_DELAY_LEVEL_IDC)
        } else {
            None
        };
        let annex_b_data = low_delay.as_deref().unwrap_or(annex_b_data);
        let sample = make_input_sample(annex_b_data, pts_100ns)?;
        let mut hr = unsafe {
            self.transform
                .ProcessInput(0, &sample, 0)
                .err()
                .unwrap_or(HRESULT(0))
        };
        if hr.0 == MF_E_NOTACCEPTING.0 {
            self.drain_available(out, None)?;
            hr = unsafe {
                self.transform
                    .ProcessInput(0, &sample, 0)
                    .err()
                    .unwrap_or(HRESULT(0))
            };
        }
        dbg::log(|| {
            format!(
                "h264dec: packet #{} {} bytes head [{}] pts {}{} ProcessInput {}",
                self.packets_in,
                annex_b_data.len(),
                dbg::head(annex_b_data),
                pts_100ns,
                if low_delay.is_some() { " (SPS level rewritten)" } else { "" },
                hex_hr(hr.0)
            )
        });
        if hr.is_err() {
            return Err(VideoFileError::with_code("IMFTransform::ProcessInput", hr.0));
        }
        self.pending_pts.push_back(pts_100ns);
        self.drain_available(out, None)
    }

    /// Drives the pull side until the decoder asks for more input. Type
    /// errors re-negotiate and retry; a too-small caller buffer re-reads
    /// the stream info and retries; every produced sample becomes a frame.
    fn drain_available(&mut self, out: &mut Vec<DecodedFrame>, count: Option<usize>) -> Result<(), VideoFileError> {
        let mut renegotiations = 0;
        let start = out.len();
        loop {
            let provided = if self.provides_samples {
                None
            } else {
                Some(make_output_sample(self.output_buffer_size)?)
            };
            let (hr, status, sample) =
                unsafe { windows_mft::process_output(&self.transform, provided) };
            self.pumps += 1;
            if self.pumps <= 40 || hr.0 != MF_E_TRANSFORM_NEED_MORE_INPUT.0 {
                dbg::log(|| {
                    format!(
                        "h264dec: ProcessOutput #{} {} status 0x{status:x}",
                        self.pumps,
                        hex_hr(hr.0)
                    )
                });
            }
            if hr.0 == MF_E_TRANSFORM_NEED_MORE_INPUT.0 {
                if let Some(file) = &mut self.file {
                    if file.on_need_more_input(&self.transform)? { continue; }
                }
                break;
            }
            if hr.0 == MF_E_TRANSFORM_STREAM_CHANGE.0
                || hr.0 == MF_E_TRANSFORM_TYPE_NOT_SET.0
                || hr.0 == MF_E_BUFFERTOOSMALL.0
            {
                renegotiations += 1;
                if renegotiations > MAX_RENEGOTIATIONS {
                    return Err(VideoFileError::with_code(
                        "IMFTransform::ProcessOutput (type never settles)",
                        hr.0,
                    ));
                }
                self.negotiate_output_type()?;
                continue;
            }
            if hr.is_err() {
                return Err(VideoFileError::with_code(
                    "IMFTransform::ProcessOutput",
                    hr.0,
                ));
            }
            let Some(sample) = sample else { break };
            let pts_100ns = if let Some(file) = &mut self.file {
                let reported = unsafe { sample.GetSampleTime() }
                    .map_err(|_| VideoFileError::new("decoded picture has no time"))?;
                let previous = file.last_claimed;
                let claimed = claim_pushed_time(&mut file.unclaimed, &mut file.last_claimed, reported);
                if claimed != reported && !file.logged_time {
                    let arm = if previous.is_some_and(|pts| reported == pts) {
                        "arm 2, repeated last"
                    } else {
                        "arm 3, earliest unclaimed"
                    };
                    eprintln!("Windows file decoder: claimed PTS {claimed}, reported {reported} (100 ns, {arm})");
                    file.logged_time = true;
                }
                claimed
            } else {
                self.pending_pts.pop_front().unwrap_or(0)
            };
            if self.width == 0 || self.height == 0 {
                // A decoder that emitted a picture without ever reporting a
                // stream change still carries the size on its current type.
                if let Ok(current) = unsafe { self.transform.GetOutputCurrentType(0) } {
                    unsafe { self.refresh_output_geometry(&current)? };
                }
                if self.width == 0 || self.height == 0 {
                    return Err(VideoFileError::new("decoded sample has no frame size"));
                }
            }
            let mut nv12 = self.buffers.take();
            let geometry = (self.width, self.height);
            let (width, height) = unsafe {
                crate::windows_decoder::pack_sample_nv12(&sample, geometry, self.output_stride, geometry, &mut nv12)
            }?;
            self.frames_out += 1;
            dbg::log(|| {
                format!(
                    "h264dec: frame #{} {}x{} ({} bytes packed, negotiated stride {}) pts {}",
                    self.frames_out, width, height, nv12.len(), self.output_stride, pts_100ns
                )
            });
            out.push(DecodedFrame { width, height, nv12, pts_100ns, gpu: None, color: self.color });
            if count == Some(out.len() - start) { break; }
        }
        Ok(())
    }

    pub fn recycle(&mut self, nv12: Vec<u8>) {
        self.buffers.recycle(nv12);
    }

    pub fn allocated_buffers(&self) -> u64 {
        self.buffers.allocated
    }

    pub fn wants_input(&self) -> bool {
        self.file.as_ref().is_none_or(|f| f.accepting && f.waiting.is_none() && f.end == FileEnd::Open)
    }

    pub fn end_input(&mut self) -> Result<(), VideoFileError> {
        let file = self.file.as_mut().ok_or_else(|| VideoFileError::new("end_input requires a file decoder"))?;
        if file.end == FileEnd::Open {
            file.end = FileEnd::InputEnded;
        }
        if file.waiting.is_some() || matches!(file.end, FileEnd::Draining | FileEnd::Finished) {
            return Ok(());
        }
        ensure_media_foundation()?;
        file.drain_if_ready(&self.transform)
    }

    pub fn finished(&self) -> bool {
        self.file.as_ref().is_some_and(|f| f.end == FileEnd::Finished)
    }

    pub fn ready_into(&mut self, out: &mut Vec<DecodedFrame>) -> Result<(), VideoFileError> {
        if self.finished() { return Ok(()); }
        ensure_media_foundation()?;
        self.drain_available(out, self.file.as_ref().map(|_| 4))
    }

    /// Asks the decoder for everything it still holds (`COMMAND_DRAIN`);
    /// reference pictures survive, so streaming can continue afterwards.
    pub fn flush_into(&mut self, out: &mut Vec<DecodedFrame>) -> Result<(), VideoFileError> {
        if self.file.is_some() {
            self.end_input()?;
            return self.ready_into(out);
        }
        ensure_media_foundation()?;
        unsafe { self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0) }
            .map_err(|e| hr_err("ProcessMessage(COMMAND_DRAIN)", e))?;
        self.drain_available(out, None)
    }
}

impl Drop for WindowsStreamDecoder {
    fn drop(&mut self) {
        if let Some(activate) = &self.activate {
            let _ = ensure_media_foundation();
            unsafe { let _ = activate.ShutdownObject(); }
        }
    }
}

// SAFETY: see `WindowsStreamEncoder`'s identical `Send` impl in
// windows_stream_encoder.rs — same reasoning (Mutex-enforced exclusive
// access + per-thread MTA re-assertion on every entry point).
unsafe impl Send for WindowsStreamDecoder {}
