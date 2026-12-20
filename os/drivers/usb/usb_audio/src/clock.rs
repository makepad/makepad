//! Sample-rate negotiation, Feature Unit mute and volume, and the fixed-point isochronous
//! packetizer that follows a device's explicit feedback.
//!
//! Requests (UAC1 §5.2, UAC2 §5.2):
//! - UAC1 rate: `SET_CUR(SAMPLING_FREQ)` to the data endpoint, 3-byte LE Hz
//!   (`0x22, 0x01, 0x0100, ep_addr, 3`).
//! - UAC2 rate: `RANGE` on the Clock Source (`0xA1, 0x02, 0x0100, clk_id << 8 | ac_if`) answers
//!   `(dMIN, dMAX, dRES)` triplets; `SET_CUR` (`0x21, 0x01, 0x0100, clk_id << 8 | ac_if, 4`) sets it.
//! - Feature Unit: `wValue = control << 8 | channel`, `wIndex = unit_id << 8 | ac_if`; mute is one
//!   byte, volume two bytes of signed 1/256 dB.
//!
//! Everything here is integer arithmetic: the kernel builds this crate without an FPU.

use crate::desc::{le16, le32, UacVersion};
use makepad_os_core::safe_hw::{UsbDeviceCap, UsbError};
use makepad_os_core::usb::{SetupPacket, UsbSpeed};

pub const UAC_SET_CUR: u8 = 0x01;
pub const UAC1_GET_CUR: u8 = 0x81;
pub const UAC1_GET_MIN: u8 = 0x82;
pub const UAC1_GET_MAX: u8 = 0x83;
pub const UAC1_GET_RES: u8 = 0x84;
/// UAC2 `CUR` request (both directions).
pub const UAC2_CUR: u8 = 0x01;
/// UAC2 `RANGE` request.
pub const UAC2_RANGE: u8 = 0x02;
/// Endpoint (UAC1) and Clock Source (UAC2) sampling frequency control selector.
pub const CS_SAM_FREQ: u8 = 0x01;
/// Clock Selector control selector.
pub const CX_CLOCK_SELECTOR: u8 = 0x01;
pub const FU_MUTE: u8 = 0x01;
pub const FU_VOLUME: u8 = 0x02;
pub const CONTROL_TIMEOUT_MS: u32 = 1000;
/// Subranges kept from a UAC2 `RANGE` answer.
pub const MAX_RATE_RANGES: usize = 16;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RateRange {
    pub min: u32,
    pub max: u32,
    pub res: u32,
}

impl RateRange {
    pub const fn supports(&self, hz: u32) -> bool {
        hz >= self.min && hz <= self.max && (self.res == 0 || (hz - self.min) % self.res == 0)
    }
}

pub fn ranges_support(ranges: &[RateRange], hz: u32) -> bool {
    ranges.iter().any(|r| r.supports(hz))
}

/// UAC1: sets the rate of the stream on isochronous endpoint `ep_addr`.
pub fn uac1_set_rate<C: UsbDeviceCap + ?Sized>(cap: &mut C, ep_addr: u8, hz: u32) -> Result<(), UsbError> {
    let mut data = [hz as u8, (hz >> 8) as u8, (hz >> 16) as u8];
    let setup = SetupPacket::class_endpoint_out(UAC_SET_CUR, u16::from(CS_SAM_FREQ) << 8, u16::from(ep_addr), 3);
    cap.control_transfer(setup, &mut data, CONTROL_TIMEOUT_MS).map(|_| ())
}

const fn clock_index(ac_if: u8, clock_id: u8) -> u16 {
    (clock_id as u16) << 8 | ac_if as u16
}

/// UAC2: the rate ranges of Clock Source `clock_id`. Returns the number written to `out`; a
/// device naming more subranges than it sent, or than `out` holds, is cut to what is there.
pub fn uac2_rate_ranges<C: UsbDeviceCap + ?Sized>(cap: &mut C, ac_if: u8, clock_id: u8, out: &mut [RateRange]) -> Result<usize, UsbError> {
    let mut buf = [0u8; 2 + 12 * MAX_RATE_RANGES];
    let setup = SetupPacket::class_interface_in(UAC2_RANGE, u16::from(CS_SAM_FREQ) << 8, clock_index(ac_if, clock_id), buf.len() as u16);
    let got = cap.control_transfer(setup, &mut buf, CONTROL_TIMEOUT_MS)?.min(buf.len());
    if got < 2 {
        return Err(UsbError::Io);
    }
    let named = usize::from(le16(&buf, 0));
    let n = named.min((got - 2) / 12).min(out.len());
    for (i, r) in out.iter_mut().enumerate().take(n) {
        let at = 2 + 12 * i;
        *r = RateRange { min: le32(&buf, at), max: le32(&buf, at + 4), res: le32(&buf, at + 8) };
    }
    Ok(n)
}

/// UAC2: sets the rate of Clock Source `clock_id`.
pub fn uac2_set_rate<C: UsbDeviceCap + ?Sized>(cap: &mut C, ac_if: u8, clock_id: u8, hz: u32) -> Result<(), UsbError> {
    let mut data = hz.to_le_bytes();
    let setup = SetupPacket::class_interface_out(UAC2_CUR, u16::from(CS_SAM_FREQ) << 8, clock_index(ac_if, clock_id), 4);
    cap.control_transfer(setup, &mut data, CONTROL_TIMEOUT_MS).map(|_| ())
}

/// UAC2: points Clock Selector `selector_id` at input pin `pin` (1-based).
pub fn uac2_select_clock<C: UsbDeviceCap + ?Sized>(cap: &mut C, ac_if: u8, selector_id: u8, pin: u8) -> Result<(), UsbError> {
    let mut data = [pin];
    let setup = SetupPacket::class_interface_out(UAC2_CUR, u16::from(CX_CLOCK_SELECTOR) << 8, clock_index(ac_if, selector_id), 1);
    cap.control_transfer(setup, &mut data, CONTROL_TIMEOUT_MS).map(|_| ())
}

const fn fu_value(control: u8, ch: u8) -> u16 {
    (control as u16) << 8 | ch as u16
}

/// Mutes or unmutes channel `ch` (0 = master) of Feature Unit `unit`.
pub fn set_mute<C: UsbDeviceCap + ?Sized>(cap: &mut C, ac_if: u8, unit: u8, ch: u8, mute: bool) -> Result<(), UsbError> {
    let mut data = [u8::from(mute)];
    let setup = SetupPacket::class_interface_out(UAC_SET_CUR, fu_value(FU_MUTE, ch), clock_index(ac_if, unit), 1);
    cap.control_transfer(setup, &mut data, CONTROL_TIMEOUT_MS).map(|_| ())
}

/// A Feature Unit volume control's range, in signed 1/256 dB.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VolumeRange {
    pub min: i16,
    pub max: i16,
    pub res: i16,
}

impl VolumeRange {
    /// The device setting nearest to `db_q8` (1/256 dB): clamped to `min..=max` and rounded to a
    /// whole number of `res` steps above `min`. A device naming `min > max` or `res <= 0` is
    /// taken as `max..=max` or as continuous.
    pub fn snap(&self, db_q8: i32) -> i16 {
        let (min, max) = (i32::from(self.min), i32::from(self.max).max(i32::from(self.min)));
        let v = db_q8.clamp(min, max);
        let res = i32::from(self.res);
        if res <= 0 {
            return v as i16;
        }
        let steps = (v - min + res / 2) / res;
        (min + steps * res).min(max) as i16
    }

    /// A position `0..=1000` of a volume slider, linear in dB from `min` (0) to `max` (1000).
    pub fn db_q8_from_permille(&self, permille: u16) -> i32 {
        let (min, max) = (i32::from(self.min), i32::from(self.max).max(i32::from(self.min)));
        min + (max - min) * i32::from(permille.min(1000)) / 1000
    }
}

fn get_i16<C: UsbDeviceCap + ?Sized>(cap: &mut C, req: u8, value: u16, index: u16) -> Result<i16, UsbError> {
    let mut b = [0u8; 2];
    let got = cap.control_transfer(SetupPacket::class_interface_in(req, value, index, 2), &mut b, CONTROL_TIMEOUT_MS)?;
    if got < 2 {
        return Err(UsbError::Io);
    }
    Ok(i16::from_le_bytes(b))
}

/// Queries the volume range of channel `ch` of Feature Unit `unit`: UAC1 `GET_MIN`/`GET_MAX`/
/// `GET_RES`, UAC2 `RANGE` (the first subrange's resolution, the outer bounds of all).
pub fn volume_range<C: UsbDeviceCap + ?Sized>(cap: &mut C, version: UacVersion, ac_if: u8, unit: u8, ch: u8) -> Result<VolumeRange, UsbError> {
    let (value, index) = (fu_value(FU_VOLUME, ch), clock_index(ac_if, unit));
    match version {
        UacVersion::Uac1 => Ok(VolumeRange {
            min: get_i16(cap, UAC1_GET_MIN, value, index)?,
            max: get_i16(cap, UAC1_GET_MAX, value, index)?,
            res: get_i16(cap, UAC1_GET_RES, value, index)?,
        }),
        UacVersion::Uac2 => {
            let mut buf = [0u8; 2 + 6 * 8];
            let got = cap.control_transfer(SetupPacket::class_interface_in(UAC2_RANGE, value, index, buf.len() as u16), &mut buf, CONTROL_TIMEOUT_MS)?.min(buf.len());
            let n = usize::from(le16(&buf, 0)).min(got.saturating_sub(2) / 6);
            if n == 0 {
                return Err(UsbError::Io);
            }
            let at = |i: usize, k: usize| le16(&buf, 2 + 6 * i + 2 * k) as i16;
            let mut r = VolumeRange { min: at(0, 0), max: at(0, 1), res: at(0, 2) };
            for i in 1..n {
                r.min = r.min.min(at(i, 0));
                r.max = r.max.max(at(i, 1));
            }
            Ok(r)
        }
    }
}

/// Sets channel `ch` of Feature Unit `unit` to `db_q8` (signed 1/256 dB).
pub fn set_volume<C: UsbDeviceCap + ?Sized>(cap: &mut C, ac_if: u8, unit: u8, ch: u8, db_q8: i16) -> Result<(), UsbError> {
    let mut data = db_q8.to_le_bytes();
    let setup = SetupPacket::class_interface_out(UAC_SET_CUR, fu_value(FU_VOLUME, ch), clock_index(ac_if, unit), 2);
    cap.control_transfer(setup, &mut data, CONTROL_TIMEOUT_MS).map(|_| ())
}

/// `log2` of the service interval of an isochronous endpoint, in frames (full/low speed: 1 ms)
/// or microframes (high speed and up: 125 us). `bInterval` is `1..=16`; out-of-range values are
/// clamped, and the exponent is capped at 10 so the arithmetic below cannot overflow.
pub const fn interval_exp(b_interval: u8) -> u32 {
    let b = if b_interval == 0 { 1 } else if b_interval > 11 { 11 } else { b_interval };
    (b - 1) as u32
}

/// Frames or microframes per second at `speed`.
pub const fn units_per_sec(speed: UsbSpeed) -> u32 {
    match speed {
        UsbSpeed::Low | UsbSpeed::Full => 1000,
        _ => 8000,
    }
}

/// Fixed-point (16.16) packetizer for an isochronous OUT stream.
///
/// Without feedback it emits the nominal rate exactly: `frames_per_interval_q16` keeps the
/// integer quotient of `(rate << 16) * interval / units_per_sec` and a second-order remainder
/// carries what the quotient drops, so 44.1 kHz at 1 ms comes out as 44, 44, ..., 45: exactly 441
/// frames every 10 ms. With feedback, every packet's frame count follows the device's own rate
/// (`apply_feedback`), clamped to `[0.99, 1.01] * nominal` and to what the endpoint's Max ESIT
/// payload can carry, so hostile feedback cannot make a packet larger than its DMA slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AsyncRateTracker {
    frames_per_interval_q16: u64,
    nominal_rem: u64,
    rem_den: u64,
    rem_acc: u64,
    current_q16: u64,
    min_q16: u64,
    max_q16: u64,
    phase_q16: u64,
    max_frames: u32,
    exp: u32,
    feedback: bool,
    /// Feedback packets accepted (within the clamp).
    pub accepted: u32,
    /// Feedback packets clamped to the `±1 %` window or the Max ESIT payload.
    pub clamped: u32,
    /// Feedback packets ignored for a length other than 3 or 4 bytes.
    pub ignored: u32,
}

impl AsyncRateTracker {
    /// `None` for a zero rate or frame size, or an endpoint too small for one frame.
    pub fn new(sample_rate: u32, speed: UsbSpeed, b_interval: u8, frame_bytes: u32, max_esit: u32) -> Option<Self> {
        if sample_rate == 0 || frame_bytes == 0 || max_esit < frame_bytes {
            return None;
        }
        let exp = interval_exp(b_interval);
        let den = u64::from(units_per_sec(speed));
        let num = (u64::from(sample_rate) << 16) << exp;
        let nominal = num / den;
        let max_frames = max_esit / frame_bytes;
        let cap = u64::from(max_frames) << 16;
        let min_q16 = (nominal * 99 / 100).min(cap);
        let max_q16 = (nominal * 101 / 100).min(cap);
        Some(AsyncRateTracker {
            frames_per_interval_q16: nominal,
            nominal_rem: num % den,
            rem_den: den,
            rem_acc: 0,
            current_q16: nominal.min(cap),
            min_q16,
            max_q16,
            phase_q16: 0,
            max_frames,
            exp,
            feedback: false,
            accepted: 0,
            clamped: 0,
            ignored: 0,
        })
    }

    /// Nominal frames per service interval, 16.16.
    pub const fn nominal_q16(&self) -> u64 {
        self.frames_per_interval_q16
    }

    /// Frames per service interval in use now, 16.16.
    pub const fn current_q16(&self) -> u64 {
        self.current_q16
    }

    pub const fn max_frames(&self) -> u32 {
        self.max_frames
    }

    /// The clamp window, 16.16 frames per service interval.
    pub const fn bounds_q16(&self) -> (u64, u64) {
        (self.min_q16, self.max_q16)
    }

    /// Takes one feedback packet: 3 bytes are full-speed 10.14 frames per 1 ms frame (shifted
    /// `<< 2` to 16.16), 4 bytes are high-speed 16.16 frames per 125 us microframe. The value is
    /// scaled to the data endpoint's service interval and clamped. Returns `false` for a packet of
    /// another length.
    pub fn apply_feedback(&mut self, pkt: &[u8]) -> bool {
        let per_unit_q16 = match pkt {
            [a, b, c] => (u64::from(*a) | u64::from(*b) << 8 | u64::from(*c) << 16) << 2,
            [a, b, c, d] => u64::from(u32::from_le_bytes([*a, *b, *c, *d])),
            _ => {
                self.ignored = self.ignored.saturating_add(1);
                return false;
            }
        };
        let v = per_unit_q16 << self.exp;
        let clamped = v.clamp(self.min_q16, self.max_q16);
        if clamped == v {
            self.accepted = self.accepted.saturating_add(1);
        } else {
            self.clamped = self.clamped.saturating_add(1);
        }
        self.current_q16 = clamped;
        self.feedback = true;
        true
    }

    /// Frames to put in the next packet: the integer part of the accumulated phase, never more
    /// than `max_frames`.
    pub fn next_packet_frames(&mut self) -> u32 {
        self.phase_q16 += self.current_q16;
        if !self.feedback && self.current_q16 == self.frames_per_interval_q16 {
            self.rem_acc += self.nominal_rem;
            if self.rem_acc >= self.rem_den {
                self.rem_acc -= self.rem_den;
                self.phase_q16 += 1;
            }
        }
        let frames = (self.phase_q16 >> 16).min(u64::from(self.max_frames));
        self.phase_q16 &= 0xFFFF;
        frames as u32
    }
}
