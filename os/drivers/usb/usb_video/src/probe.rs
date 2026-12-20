//! UVC stream negotiation: the Video Probe and Commit controls and the choice of transport.
//!
//! The control is 26 bytes in UVC 1.0, 34 in 1.1 and 48 in 1.5 (UVC 1.5 §4.3.1.1); this driver
//! sends the length of the device's `bcdUVC` and reads back whatever prefix (at least 26 bytes)
//! the device answers. The sequence is `SET_CUR(PROBE)` → `GET_CUR(PROBE)` → `SET_CUR(COMMIT)`
//! with the device's answer, then:
//! - isochronous webcams: the alternate setting with the smallest bytes per service interval
//!   that still carries `dwMaxPayloadTransferSize` (`SET_INTERFACE` is the caller's);
//! - bulk webcams: the bulk IN endpoint of alternate setting 0.
//!
//! `dwMaxVideoFrameSize` is clamped to [`MAX_UVC_FRAME_BYTES`] before anything is sized by it.

use crate::desc::{byte, le16, le32, FrameDesc, VideoFunction, VsAlt};
use makepad_os_core::safe_hw::{UsbDeviceCap, UsbError};
use makepad_os_core::usb::{EndpointDesc, SetupPacket, SsEpCompanionDesc};

/// The largest frame the driver buffers (three are held while streaming).
pub const MAX_UVC_FRAME_BYTES: u32 = 4 << 20;
pub const UVC_SET_CUR: u8 = 0x01;
pub const UVC_GET_CUR: u8 = 0x81;
pub const VS_PROBE_CONTROL: u8 = 0x01;
pub const VS_COMMIT_CONTROL: u8 = 0x02;
pub const CONTROL_TIMEOUT_MS: u32 = 1000;
/// `bmHint` bit 0: keep `dwFrameInterval` fixed while negotiating.
pub const HINT_FRAME_INTERVAL: u16 = 0x0001;

/// The Video Probe and Commit control, all versions' fields (later ones 0 when absent).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UvcProbeCommit {
    pub hint: u16,
    pub format_index: u8,
    pub frame_index: u8,
    /// 100 ns units.
    pub frame_interval: u32,
    pub key_frame_rate: u16,
    pub p_frame_rate: u16,
    pub comp_quality: u16,
    pub comp_window_size: u16,
    pub delay: u16,
    pub max_video_frame_size: u32,
    pub max_payload_transfer_size: u32,
    // UVC 1.1
    pub clock_frequency: u32,
    pub framing_info: u8,
    pub preferred_version: u8,
    pub min_version: u8,
    pub max_version: u8,
    // UVC 1.5
    pub usage: u8,
    pub bit_depth_luma: u8,
    pub settings: u8,
    pub max_ref_frames_plus1: u8,
    pub rate_control_modes: u16,
    pub layout_per_stream: u64,
}

/// Wire length of the control for a device's `bcdUVC`.
pub const fn probe_len(uvc_bcd: u16) -> usize {
    if uvc_bcd >= 0x0150 {
        48
    } else if uvc_bcd >= 0x0110 {
        34
    } else {
        26
    }
}

impl UvcProbeCommit {
    /// Writes the first `out.len()` bytes (26, 34 or 48) of the control.
    pub fn encode(&self, out: &mut [u8]) {
        let mut w = [0u8; 48];
        w[0..2].copy_from_slice(&self.hint.to_le_bytes());
        w[2] = self.format_index;
        w[3] = self.frame_index;
        w[4..8].copy_from_slice(&self.frame_interval.to_le_bytes());
        w[8..10].copy_from_slice(&self.key_frame_rate.to_le_bytes());
        w[10..12].copy_from_slice(&self.p_frame_rate.to_le_bytes());
        w[12..14].copy_from_slice(&self.comp_quality.to_le_bytes());
        w[14..16].copy_from_slice(&self.comp_window_size.to_le_bytes());
        w[16..18].copy_from_slice(&self.delay.to_le_bytes());
        w[18..22].copy_from_slice(&self.max_video_frame_size.to_le_bytes());
        w[22..26].copy_from_slice(&self.max_payload_transfer_size.to_le_bytes());
        w[26..30].copy_from_slice(&self.clock_frequency.to_le_bytes());
        w[30] = self.framing_info;
        w[31] = self.preferred_version;
        w[32] = self.min_version;
        w[33] = self.max_version;
        w[34] = self.usage;
        w[35] = self.bit_depth_luma;
        w[36] = self.settings;
        w[37] = self.max_ref_frames_plus1;
        w[38..40].copy_from_slice(&self.rate_control_modes.to_le_bytes());
        w[40..48].copy_from_slice(&self.layout_per_stream.to_le_bytes());
        let n = out.len().min(48);
        out[..n].copy_from_slice(&w[..n]);
    }

    /// Reads a control of at least 26 bytes; fields past the end stay 0.
    pub fn decode(b: &[u8]) -> Option<Self> {
        if b.len() < 26 {
            return None;
        }
        let at = |i: usize| byte(b, i);
        Some(UvcProbeCommit {
            hint: le16(b, 0),
            format_index: at(2),
            frame_index: at(3),
            frame_interval: le32(b, 4),
            key_frame_rate: le16(b, 8),
            p_frame_rate: le16(b, 10),
            comp_quality: le16(b, 12),
            comp_window_size: le16(b, 14),
            delay: le16(b, 16),
            max_video_frame_size: le32(b, 18),
            max_payload_transfer_size: le32(b, 22),
            clock_frequency: if b.len() >= 30 { le32(b, 26) } else { 0 },
            framing_info: at(30),
            preferred_version: at(31),
            min_version: at(32),
            max_version: at(33),
            usage: at(34),
            bit_depth_luma: at(35),
            settings: at(36),
            max_ref_frames_plus1: at(37),
            rate_control_modes: le16(b, 38),
            layout_per_stream: u64::from(le32(b, 40)) | u64::from(le32(b, 44)) << 32,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbeError {
    Usb(UsbError),
    /// `GET_CUR(PROBE)` answered fewer than 26 bytes.
    Short(usize),
    /// An uncompressed frame larger than [`MAX_UVC_FRAME_BYTES`].
    FrameTooLarge(u32),
    /// No isochronous alternate setting carries the payload size the device asked for.
    NoBandwidth(u32),
    /// The device has neither isochronous alternate settings nor a bulk endpoint.
    NoTransport,
}

impl From<UsbError> for ProbeError {
    fn from(e: UsbError) -> Self {
        ProbeError::Usb(e)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transport {
    Isoch(VsAlt),
    Bulk { ep: EndpointDesc, ss: Option<SsEpCompanionDesc> },
}

/// The committed stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Negotiated {
    pub committed: UvcProbeCommit,
    pub transport: Transport,
    /// Bytes a complete frame has (uncompressed) or may have (MJPEG), `<= MAX_UVC_FRAME_BYTES`.
    pub frame_bytes: u32,
}

/// The isochronous alternate setting with the smallest bytes per interval `>= payload`; a device
/// that names no payload size (0) gets the largest.
pub fn select_isoch_alt(alts: &[VsAlt], payload: u32) -> Option<VsAlt> {
    if payload == 0 {
        return alts.iter().max_by_key(|a| (a.bytes_per_interval, a.alt)).copied();
    }
    alts.iter().filter(|a| a.bytes_per_interval >= payload).min_by_key(|a| (a.bytes_per_interval, a.alt)).copied()
}

fn control<C: UsbDeviceCap + ?Sized>(cap: &mut C, req: u8, selector: u8, vs_if: u8, buf: &mut [u8]) -> Result<usize, UsbError> {
    let setup = if req == UVC_GET_CUR {
        SetupPacket::class_interface_in(req, u16::from(selector) << 8, u16::from(vs_if), buf.len() as u16)
    } else {
        SetupPacket::class_interface_out(req, u16::from(selector) << 8, u16::from(vs_if), buf.len() as u16)
    };
    cap.control_transfer(setup, buf, CONTROL_TIMEOUT_MS)
}

/// Probes and commits `frame` at `interval` (100 ns units; 0 = the frame's default) and picks the
/// transport. The caller switches the interface (`set_interface`) or binds the bulk endpoint.
pub fn negotiate<C: UsbDeviceCap + ?Sized>(cap: &mut C, func: &VideoFunction, frame: &FrameDesc, interval: u32) -> Result<Negotiated, ProbeError> {
    let raw = frame.format.raw_frame_bytes(frame.width, frame.height);
    if let Some(bytes) = raw {
        if bytes > MAX_UVC_FRAME_BYTES {
            return Err(ProbeError::FrameTooLarge(bytes));
        }
    }
    if func.isoch_alts.is_empty() && func.bulk.is_none() {
        return Err(ProbeError::NoTransport);
    }
    let len = probe_len(func.uvc_bcd);
    let interval = if interval == 0 { frame.default_interval } else { interval };
    let want = UvcProbeCommit {
        hint: HINT_FRAME_INTERVAL,
        format_index: frame.format_index,
        frame_index: frame.frame_index,
        frame_interval: interval,
        ..UvcProbeCommit::default()
    };
    let mut buf = [0u8; 48];
    want.encode(&mut buf[..len]);
    control(cap, UVC_SET_CUR, VS_PROBE_CONTROL, func.vs_interface, &mut buf[..len])?;
    let mut back = [0u8; 48];
    let got = control(cap, UVC_GET_CUR, VS_PROBE_CONTROL, func.vs_interface, &mut back[..len])?.min(len);
    let mut committed = UvcProbeCommit::decode(&back[..got]).ok_or(ProbeError::Short(got))?;
    // The device's own answer is committed as it sent it; only our copy is clamped.
    control(cap, UVC_SET_CUR, VS_COMMIT_CONTROL, func.vs_interface, &mut back[..len])?;
    committed.max_video_frame_size = committed.max_video_frame_size.min(MAX_UVC_FRAME_BYTES);
    let frame_bytes = match raw {
        Some(bytes) => bytes,
        // MJPEG: the committed maximum, else the frame descriptor's, else the cap.
        None => [committed.max_video_frame_size, frame.max_frame_bytes.min(MAX_UVC_FRAME_BYTES), MAX_UVC_FRAME_BYTES].into_iter().find(|&n| n != 0).unwrap_or(MAX_UVC_FRAME_BYTES),
    };
    let transport = if func.isoch_alts.is_empty() {
        let (ep, ss) = func.bulk.ok_or(ProbeError::NoTransport)?;
        Transport::Bulk { ep, ss }
    } else {
        let payload = committed.max_payload_transfer_size;
        Transport::Isoch(select_isoch_alt(&func.isoch_alts, payload).ok_or(ProbeError::NoBandwidth(payload))?)
    };
    Ok(Negotiated { committed, transport, frame_bytes })
}
