//! USB Video Class descriptors (UVC 1.0, 1.1 and 1.5): the VideoControl topology and the
//! VideoStreaming formats, frames and alternate settings of the first video function.
//!
//! Kept per function:
//! - the VC header (`bcdUVC`, `dwClockFrequency`), the Camera Terminal and the Processing Unit
//!   with their control bitmaps;
//! - the VS Input Header's streaming endpoint;
//! - every `VS_FORMAT_UNCOMPRESSED` frame in YUY2 or NV12 and every `VS_FORMAT_MJPEG` frame,
//!   with their frame intervals (other GUIDs and frame-based formats are skipped);
//! - every isochronous IN alternate setting `> 0` of the streaming interface with its bytes per
//!   service interval, and the bulk IN endpoint of alternate setting 0 for bulk webcams.
//!
//! Every length and count is bounded by the bytes present and the `MAX_*` limits: a hostile
//! descriptor yields fewer entries or a `DescError`, never a panic.
//!
//! Cost: one pass over the configuration descriptor, `O(len)`.

use alloc::vec::Vec;
use makepad_os_core::usb::{
    parse_iad, parse_ss_ep_companion, EndpointDesc, SsEpCompanionDesc, CLASS_VIDEO, DESC_CONFIG, DESC_CS_INTERFACE, DESC_ENDPOINT,
    DESC_IAD, DESC_INTERFACE, DESC_SS_EP_COMPANION, VIDEO_SUBCLASS_COLLECTION, VIDEO_SUBCLASS_CONTROL, VIDEO_SUBCLASS_STREAMING,
};

/// Frame descriptors kept per function.
pub const MAX_FRAMES: usize = 64;
/// Frame intervals kept per frame descriptor.
pub const MAX_INTERVALS: usize = 16;
/// Isochronous alternate settings kept per streaming interface.
pub const MAX_ALTS: usize = 16;

// VideoControl class-specific interface descriptor subtypes.
pub const VC_HEADER: u8 = 0x01;
pub const VC_INPUT_TERMINAL: u8 = 0x02;
pub const VC_PROCESSING_UNIT: u8 = 0x05;
/// `wTerminalType` of a camera sensor Input Terminal.
pub const ITT_CAMERA: u16 = 0x0201;
// VideoStreaming class-specific interface descriptor subtypes.
pub const VS_INPUT_HEADER: u8 = 0x01;
pub const VS_FORMAT_UNCOMPRESSED: u8 = 0x04;
pub const VS_FRAME_UNCOMPRESSED: u8 = 0x05;
pub const VS_FORMAT_MJPEG: u8 = 0x06;
pub const VS_FRAME_MJPEG: u8 = 0x07;

/// `guidFormat` of YUY2 (`32595559-0000-0010-8000-00AA00389B71`), as on the wire.
pub const GUID_YUY2: [u8; 16] = [0x59, 0x55, 0x59, 0x32, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71];
/// `guidFormat` of NV12 (`3231564E-0000-0010-8000-00AA00389B71`), as on the wire.
pub const GUID_NV12: [u8; 16] = [0x4E, 0x56, 0x31, 0x32, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PixelFormat {
    /// Packed 4:2:2, `Y0 U Y1 V`, 2 bytes per pixel.
    Yuy2,
    /// Planar 4:2:0: a Y plane, then interleaved `U V` at half resolution; 1.5 bytes per pixel.
    Nv12,
    Mjpeg,
}

impl PixelFormat {
    /// Bytes of one uncompressed frame; `None` for MJPEG (variable) or an overflow.
    pub fn raw_frame_bytes(self, width: u16, height: u16) -> Option<u32> {
        let px = u32::from(width) * u32::from(height);
        match self {
            PixelFormat::Yuy2 => px.checked_mul(2),
            PixelFormat::Nv12 => px.checked_mul(3).map(|b| b / 2),
            PixelFormat::Mjpeg => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DescError {
    /// No VideoControl interface (`0E:01`) in the configuration.
    NoVideoControl,
    /// No VideoStreaming interface with a usable format and endpoint.
    NoStreams,
}

/// Frame intervals of one frame descriptor, in 100 ns units.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IntervalSet {
    Discrete { count: u8, values: [u32; MAX_INTERVALS] },
    Continuous { min: u32, max: u32, step: u32 },
}

impl IntervalSet {
    pub fn supports(&self, interval: u32) -> bool {
        match self {
            IntervalSet::Discrete { count, values } => values[..usize::from(*count).min(MAX_INTERVALS)].contains(&interval),
            IntervalSet::Continuous { min, max, step } => interval >= *min && interval <= *max && (*step == 0 || (interval - min) % step == 0),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameDesc {
    pub format: PixelFormat,
    pub format_index: u8,
    pub frame_index: u8,
    pub width: u16,
    pub height: u16,
    /// `dwMaxVideoFrameBufferSize` (deprecated in UVC 1.5 but still sent).
    pub max_frame_bytes: u32,
    pub default_interval: u32,
    pub intervals: IntervalSet,
}

/// An isochronous alternate setting of the streaming interface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VsAlt {
    pub alt: u8,
    pub ep: EndpointDesc,
    pub ss: Option<SsEpCompanionDesc>,
    /// Bytes the endpoint moves per service interval (Max ESIT payload).
    pub bytes_per_interval: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CameraTerminal {
    pub id: u8,
    pub controls: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProcessingUnit {
    pub id: u8,
    pub source_id: u8,
    pub controls: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VideoFunction {
    /// `bcdUVC` of the VC header: 0x0100, 0x0110 or 0x0150.
    pub uvc_bcd: u16,
    pub clock_hz: u32,
    pub vc_interface: u8,
    pub vs_interface: u8,
    /// `bEndpointAddress` of the VS Input Header.
    pub stream_ep: u8,
    pub camera: Option<CameraTerminal>,
    pub processing: Option<ProcessingUnit>,
    pub frames: Vec<FrameDesc>,
    pub isoch_alts: Vec<VsAlt>,
    pub bulk: Option<(EndpointDesc, Option<SsEpCompanionDesc>)>,
}

impl VideoFunction {
    pub fn find_frame(&self, format: PixelFormat, width: u16, height: u16) -> Option<&FrameDesc> {
        self.frames.iter().find(|f| f.format == format && f.width == width && f.height == height)
    }
}

/// Max ESIT payload of an isochronous endpoint (see `usb_audio::desc::esit_bytes`).
pub fn esit_bytes(ep: &EndpointDesc, ss: Option<SsEpCompanionDesc>) -> u32 {
    let mp = u32::from(ep.max_packet_size());
    match ss {
        Some(c) if c.bytes_per_interval != 0 => u32::from(c.bytes_per_interval),
        Some(c) => mp * (u32::from(c.max_burst) + 1) * (u32::from(c.attributes & 3) + 1),
        None => mp * (1 + u32::from(ep.hs_additional_tx())),
    }
}

pub(crate) fn byte(d: &[u8], at: usize) -> u8 {
    d.get(at).copied().unwrap_or(0)
}

pub(crate) fn le16(d: &[u8], at: usize) -> u16 {
    u16::from(byte(d, at)) | u16::from(byte(d, at + 1)) << 8
}

pub(crate) fn le32(d: &[u8], at: usize) -> u32 {
    u32::from(le16(d, at)) | u32::from(le16(d, at + 2)) << 16
}

/// Up to 4 bytes of a control bitmap at `at` of `size` bytes, little-endian.
fn bitmap(d: &[u8], at: usize, size: usize) -> u32 {
    (0..size.min(4)).fold(0, |acc, i| acc | u32::from(byte(d, at + i)) << (8 * i))
}

/// Calls `f` with every descriptor of a configuration, bounded by `wTotalLength` and the bytes
/// present; the walk ends at the first descriptor shorter than 2 bytes or running past the end.
fn for_each_desc<'a>(cfg: &'a [u8], mut f: impl FnMut(&'a [u8])) {
    if cfg.len() < 9 || byte(cfg, 1) != DESC_CONFIG {
        return;
    }
    let end = usize::from(le16(cfg, 2)).min(cfg.len());
    let mut at = 0usize;
    while at + 2 <= end {
        let len = usize::from(byte(cfg, at));
        if len < 2 || at + len > end {
            return;
        }
        if let Some(d) = cfg.get(at..at + len) {
            f(d);
        }
        at += len;
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    None,
    Control,
    Stream { alt: u8 },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LastEp {
    None,
    Isoch,
    Bulk,
}

struct Parser {
    vc: Option<u8>,
    vs: Option<u8>,
    done: bool,
    in_iad: Option<(u8, u8)>,
    role: Role,
    uvc_bcd: u16,
    clock_hz: u32,
    stream_ep: u8,
    camera: Option<CameraTerminal>,
    processing: Option<ProcessingUnit>,
    /// The format the next frame descriptors belong to: `(bFormatIndex, format)`.
    format: Option<(u8, PixelFormat)>,
    frames: Vec<FrameDesc>,
    isoch_alts: Vec<VsAlt>,
    bulk: Option<(EndpointDesc, Option<SsEpCompanionDesc>)>,
    last: LastEp,
}

impl Parser {
    fn interface(&mut self, d: &[u8]) {
        self.role = Role::None;
        self.last = LastEp::None;
        if d.len() < 9 || byte(d, 5) != CLASS_VIDEO {
            return;
        }
        let (number, alt, subclass) = (byte(d, 2), byte(d, 3), byte(d, 6));
        if self.done {
            return;
        }
        match subclass {
            VIDEO_SUBCLASS_CONTROL => match self.vc {
                None => {
                    self.vc = Some(number);
                    self.role = Role::Control;
                }
                Some(n) if n == number => self.role = Role::Control,
                Some(_) => self.done = true,
            },
            VIDEO_SUBCLASS_STREAMING if self.vc.is_some() => {
                if let Some((first, count)) = self.in_iad {
                    if number < first || u16::from(number) >= u16::from(first) + u16::from(count) {
                        return;
                    }
                }
                match self.vs {
                    None => self.vs = Some(number),
                    Some(n) if n != number => return,
                    Some(_) => {}
                }
                self.role = Role::Stream { alt };
            }
            _ => {}
        }
    }

    fn control(&mut self, d: &[u8]) {
        match byte(d, 2) {
            VC_HEADER if d.len() >= 12 => {
                self.uvc_bcd = le16(d, 3);
                self.clock_hz = le32(d, 7);
            }
            VC_INPUT_TERMINAL if d.len() >= 15 && le16(d, 4) == ITT_CAMERA && self.camera.is_none() => {
                self.camera = Some(CameraTerminal { id: byte(d, 3), controls: bitmap(d, 15, usize::from(byte(d, 14))) });
            }
            VC_PROCESSING_UNIT if d.len() >= 9 && self.processing.is_none() => {
                self.processing = Some(ProcessingUnit { id: byte(d, 3), source_id: byte(d, 4), controls: bitmap(d, 8, usize::from(byte(d, 7))) });
            }
            _ => {}
        }
    }

    fn stream_cs(&mut self, d: &[u8]) {
        match byte(d, 2) {
            VS_INPUT_HEADER if d.len() >= 13 => self.stream_ep = byte(d, 6),
            VS_FORMAT_UNCOMPRESSED if d.len() >= 27 => {
                let guid = d.get(5..21).unwrap_or(&[]);
                self.format = if guid == GUID_YUY2 {
                    Some((byte(d, 3), PixelFormat::Yuy2))
                } else if guid == GUID_NV12 {
                    Some((byte(d, 3), PixelFormat::Nv12))
                } else {
                    None
                };
            }
            VS_FORMAT_MJPEG if d.len() >= 11 => self.format = Some((byte(d, 3), PixelFormat::Mjpeg)),
            VS_FRAME_UNCOMPRESSED | VS_FRAME_MJPEG if d.len() >= 26 => self.frame(d),
            // A format this driver does not decode (MPEG2-TS, DV, frame-based, stream-based,
            // H.264, VP8): the frames after it are not ours.
            0x0A | 0x0C | 0x10 | 0x12 | 0x13 | 0x15 | 0x16 | 0x18 => self.format = None,
            _ => {}
        }
    }

    fn frame(&mut self, d: &[u8]) {
        let Some((format_index, format)) = self.format else { return };
        let is_mjpeg_frame = byte(d, 2) == VS_FRAME_MJPEG;
        if is_mjpeg_frame != (format == PixelFormat::Mjpeg) || self.frames.len() >= MAX_FRAMES {
            return;
        }
        let (width, height) = (le16(d, 5), le16(d, 7));
        if width == 0 || height == 0 {
            return;
        }
        let kind = usize::from(byte(d, 25));
        let intervals = if kind == 0 {
            if d.len() < 38 {
                return;
            }
            IntervalSet::Continuous { min: le32(d, 26), max: le32(d, 30), step: le32(d, 34) }
        } else {
            let mut values = [0u32; MAX_INTERVALS];
            let mut count = 0u8;
            for (i, v) in values.iter_mut().enumerate().take(kind.min(MAX_INTERVALS)) {
                if 26 + 4 * i + 4 > d.len() {
                    break;
                }
                *v = le32(d, 26 + 4 * i);
                count += 1;
            }
            if count == 0 {
                return;
            }
            IntervalSet::Discrete { count, values }
        };
        self.frames.push(FrameDesc {
            format,
            format_index,
            frame_index: byte(d, 3),
            width,
            height,
            max_frame_bytes: le32(d, 17),
            default_interval: le32(d, 21),
            intervals,
        });
    }

    fn endpoint(&mut self, d: &[u8], alt: u8) {
        self.last = LastEp::None;
        if d.len() < 7 {
            return;
        }
        let ep = EndpointDesc { address: byte(d, 2), attributes: byte(d, 3), max_packet: le16(d, 4), interval: byte(d, 6) };
        if ep.max_packet_size() == 0 {
            return;
        }
        if alt == 0 && ep.is_bulk_in() && self.bulk.is_none() {
            self.bulk = Some((ep, None));
            self.last = LastEp::Bulk;
        } else if alt > 0 && ep.is_isoch_in() && self.isoch_alts.len() < MAX_ALTS && !self.isoch_alts.iter().any(|a| a.alt == alt) {
            self.isoch_alts.push(VsAlt { alt, ep, ss: None, bytes_per_interval: esit_bytes(&ep, None) });
            self.last = LastEp::Isoch;
        }
    }

    fn companion(&mut self, d: &[u8]) {
        let ss = parse_ss_ep_companion(d);
        match self.last {
            LastEp::Isoch => {
                if let Some(a) = self.isoch_alts.last_mut() {
                    a.ss = ss;
                    a.bytes_per_interval = esit_bytes(&a.ep, ss);
                }
            }
            LastEp::Bulk => {
                if let Some(b) = self.bulk.as_mut() {
                    b.1 = ss;
                }
            }
            LastEp::None => {}
        }
        self.last = LastEp::None;
    }
}

/// Parses the first video function of a configuration descriptor.
pub fn parse_video_function(cfg: &[u8]) -> Result<VideoFunction, DescError> {
    let mut p = Parser {
        vc: None,
        vs: None,
        done: false,
        in_iad: None,
        role: Role::None,
        uvc_bcd: 0,
        clock_hz: 0,
        stream_ep: 0,
        camera: None,
        processing: None,
        format: None,
        frames: Vec::new(),
        isoch_alts: Vec::new(),
        bulk: None,
        last: LastEp::None,
    };
    for_each_desc(cfg, |d| match (byte(d, 1), p.role) {
        (DESC_INTERFACE, _) => p.interface(d),
        (DESC_IAD, _) => {
            if let Some(iad) = parse_iad(d) {
                if iad.function_class == CLASS_VIDEO && iad.function_subclass == VIDEO_SUBCLASS_COLLECTION && p.vc.is_none() {
                    p.in_iad = Some((iad.first_interface, iad.interface_count));
                }
            }
        }
        (DESC_CS_INTERFACE, Role::Control) => p.control(d),
        (DESC_CS_INTERFACE, Role::Stream { .. }) => p.stream_cs(d),
        (DESC_ENDPOINT, Role::Stream { alt }) => p.endpoint(d, alt),
        (DESC_SS_EP_COMPANION, Role::Stream { .. }) => p.companion(d),
        _ => {}
    });
    let vc_interface = p.vc.ok_or(DescError::NoVideoControl)?;
    let vs_interface = p.vs.ok_or(DescError::NoStreams)?;
    if p.frames.is_empty() || (p.isoch_alts.is_empty() && p.bulk.is_none()) {
        return Err(DescError::NoStreams);
    }
    p.isoch_alts.sort_by_key(|a| (a.bytes_per_interval, a.alt));
    Ok(VideoFunction {
        uvc_bcd: p.uvc_bcd,
        clock_hz: p.clock_hz,
        vc_interface,
        vs_interface,
        stream_ep: p.stream_ep,
        camera: p.camera,
        processing: p.processing,
        frames: p.frames,
        isoch_alts: p.isoch_alts,
        bulk: p.bulk,
    })
}
