//! Civil time, RTC formats and the kernel's continuously advancing UTC clock.
#![deny(unsafe_code)]

use crate::abi::{WallClockInfo, WALL_CLOCK_FALLBACK_SECS};
use crate::hal::HalError;
use core::sync::atomic::{fence, AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};

pub const NS_PER_SEC: u64 = 1_000_000_000;
pub const WALL_CLOCK_MIN_VALID_SECS: u64 = 1_704_067_200;
pub const WALL_CLOCK_MAX_VALID_SECS: u64 = 4_102_444_800;
pub const MAX_SLEW_PPB: u32 = 500_000;
pub const DEFAULT_STEP_THRESHOLD_NS: u64 = 128_000_000;
pub const WALL_ADJ_FLAG_SYNC_RTC: u32 = 1;
pub const WALL_ADJ_FLAG_SOURCE_SNTP: u32 = 2;
pub const WALL_INFO_SYNCED: u32 = 1;
pub const WALL_INFO_RTC_WRITABLE: u32 = 2;

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WallClockSource {
    Fallback,
    Uefi,
    CmosRtc,
    Rk808Rtc,
    Sntp,
}

pub use makepad_os_abi::wall_clock::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CmosRtcRaw {
    pub sec: u8,
    pub min: u8,
    pub hour: u8,
    pub day: u8,
    pub month: u8,
    pub year: u8,
    pub century: u8,
    pub reg_b: u8,
}

pub fn from_bcd(raw: u8) -> Option<u8> {
    (raw >> 4 <= 9 && raw & 15 <= 9).then_some((raw >> 4) * 10 + (raw & 15))
}

pub fn to_bcd(value: u8) -> u8 {
    ((value / 10) << 4) | (value % 10)
}

pub fn decode_cmos_rtc(raw: CmosRtcRaw) -> Option<u64> {
    let decode = |byte| if raw.reg_b & 4 == 0 { from_bcd(byte) } else { Some(byte) };
    let hour = if raw.reg_b & 2 == 0 {
        let hour = decode(raw.hour & 0x7f)?;
        if !(1..=12).contains(&hour) {
            return None;
        }
        hour % 12 + 12 * (raw.hour >> 7)
    } else {
        decode(raw.hour)?
    };
    let century = if raw.century == 0 { 20 } else { decode(raw.century)? };
    let year = decode(raw.year)?;
    if year > 99 {
        return None;
    }
    let secs = civil_to_unix_secs(CivilDateTime {
        year: i32::from(century) * 100 + i32::from(year),
        month: decode(raw.month)?,
        day: decode(raw.day)?,
        hour,
        minute: decode(raw.min)?,
        second: decode(raw.sec)?,
        ..Default::default()
    })? as u64;
    (WALL_CLOCK_MIN_VALID_SECS..=WALL_CLOCK_MAX_VALID_SECS).contains(&secs).then_some(secs)
}

pub fn encode_cmos_rtc(unix_secs: u64, reg_b: u8, has_century: bool) -> Option<CmosRtcRaw> {
    if !(WALL_CLOCK_MIN_VALID_SECS..=WALL_CLOCK_MAX_VALID_SECS).contains(&unix_secs) {
        return None;
    }
    let dt = unix_secs_to_civil(unix_secs as i64);
    if !has_century && dt.year / 100 != 20 {
        return None;
    }
    let encode = |v| if reg_b & 4 == 0 { to_bcd(v) } else { v };
    let hour = if reg_b & 2 == 0 { encode((dt.hour + 11) % 12 + 1) | ((dt.hour >= 12) as u8) << 7 } else { encode(dt.hour) };
    Some(CmosRtcRaw {
        sec: encode(dt.second),
        min: encode(dt.minute),
        hour,
        day: encode(dt.day),
        month: encode(dt.month),
        year: encode((dt.year % 100) as u8),
        century: if has_century { encode((dt.year / 100) as u8) } else { 0 },
        reg_b,
    })
}

pub struct AtomicWallClock {
    seq: AtomicU32,
    epoch: AtomicU64,
    mono: AtomicU64,
    slew: AtomicI64,
    source: AtomicU32,
    flags: AtomicU32,
    offset: AtomicI64,
    adjusted: AtomicBool,
}

impl AtomicWallClock {
    pub const fn new_fallback() -> Self {
        Self {
            seq: AtomicU32::new(0),
            epoch: AtomicU64::new(WALL_CLOCK_FALLBACK_SECS * NS_PER_SEC),
            mono: AtomicU64::new(0),
            slew: AtomicI64::new(0),
            source: AtomicU32::new(0),
            flags: AtomicU32::new(0),
            offset: AtomicI64::new(0),
            adjusted: AtomicBool::new(false),
        }
    }

    // Kernel callers mask local interrupts around writers. CAS also serializes independent writers.
    fn begin_write(&self) -> u32 {
        loop {
            let seq = self.seq.load(Ordering::Relaxed);
            if seq & 1 == 0 && self.seq.compare_exchange_weak(seq, seq.wrapping_add(1), Ordering::Acquire, Ordering::Relaxed).is_ok() {
                fence(Ordering::Release);
                return seq;
            }
            core::hint::spin_loop();
        }
    }

    pub fn seed(&self, utc_ns: u64, mono_ns: u64, source: WallClockSource, rtc_writable: bool) {
        let seq = self.begin_write();
        self.epoch.store(utc_ns, Ordering::Relaxed);
        self.mono.store(mono_ns, Ordering::Relaxed);
        self.slew.store(0, Ordering::Relaxed);
        self.source.store(source as u32, Ordering::Relaxed);
        self.flags.store(
            u32::from(rtc_writable) * WALL_INFO_RTC_WRITABLE | u32::from(source == WallClockSource::Sntp) * WALL_INFO_SYNCED,
            Ordering::Relaxed,
        );
        self.offset.store(0, Ordering::Relaxed);
        self.adjusted.store(false, Ordering::Relaxed);
        self.seq.store(seq.wrapping_add(2), Ordering::Release);
    }

    fn projected(&self, now: u64, generation: u32) -> WallClockInfo {
        let anchor = self.mono.load(Ordering::Relaxed);
        let elapsed = now.saturating_sub(anchor);
        let slew = self.slew.load(Ordering::Relaxed);
        // MAX_SLEW_PPB divides one second exactly, so the multiplication cancels.
        let limit = (elapsed / (NS_PER_SEC / u64::from(MAX_SLEW_PPB))) as i64;
        let applied = slew.clamp(-limit, limit);
        WallClockInfo {
            utc_ns: (i128::from(self.epoch.load(Ordering::Relaxed)) + i128::from(elapsed) + i128::from(applied)).clamp(0, u64::MAX as i128)
                as u64,
            mono_ns: now.max(anchor),
            slew_remaining_ns: slew - applied,
            freq_ppb: 0,
            source: self.source.load(Ordering::Relaxed),
            flags: self.flags.load(Ordering::Relaxed),
            last_offset_ns: self.offset.load(Ordering::Relaxed),
            generation,
        }
    }

    pub fn snapshot(&self, now_mono_ns: u64) -> WallClockInfo {
        loop {
            let seq = self.seq.load(Ordering::Acquire);
            if seq & 1 == 0 {
                let info = self.projected(now_mono_ns, seq / 2);
                fence(Ordering::Acquire);
                if self.seq.load(Ordering::Relaxed) == seq {
                    return info;
                }
            }
            core::hint::spin_loop();
        }
    }

    pub fn now_ns(&self, now_mono_ns: u64) -> u64 {
        self.snapshot(now_mono_ns).utc_ns
    }

    pub fn adjust(&self, now_mono_ns: u64, offset_ns: i64, step_threshold_ns: u64, flags: u32) -> Result<bool, HalError> {
        if flags & !(WALL_ADJ_FLAG_SYNC_RTC | WALL_ADJ_FLAG_SOURCE_SNTP) != 0 {
            return Err(HalError::InvalidArg);
        }
        let seq = self.begin_write();
        let info = self.projected(now_mono_ns, seq / 2);
        let first_fallback = info.source == WallClockSource::Fallback as u32 && !self.adjusted.load(Ordering::Relaxed);
        let step = first_fallback || offset_ns.unsigned_abs() > step_threshold_ns;
        let Some(target) = info.utc_ns.checked_add_signed(offset_ns) else {
            self.seq.store(seq, Ordering::Release);
            return Err(HalError::InvalidArg);
        };
        self.epoch.store(if step { target } else { info.utc_ns }, Ordering::Relaxed);
        self.mono.store(info.mono_ns, Ordering::Relaxed);
        self.slew.store(if step { 0 } else { offset_ns }, Ordering::Relaxed);
        self.offset.store(offset_ns, Ordering::Relaxed);
        self.adjusted.store(true, Ordering::Relaxed);
        if flags & WALL_ADJ_FLAG_SOURCE_SNTP != 0 {
            self.source.store(WallClockSource::Sntp as u32, Ordering::Relaxed);
            self.flags.store(info.flags | WALL_INFO_SYNCED, Ordering::Relaxed);
        }
        self.seq.store(seq.wrapping_add(2), Ordering::Release);
        Ok(step)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn secs(year: i32, month: u8, day: u8, hour: u8) -> i64 {
        civil_to_unix_secs(CivilDateTime { year, month, day, hour, ..Default::default() }).unwrap()
    }

    #[test]
    fn civil_roundtrip_leap_years_and_epoch() {
        for (unix, date, weekday, yday) in [
            (-1, (1969, 12, 31), 3, 364),
            (0, (1970, 1, 1), 4, 0),
            (951782400, (2000, 2, 29), 2, 59),
            (1709164800, (2024, 2, 29), 4, 59),
            (1796601600, (2026, 12, 7), 1, 340),
            (2147483648, (2038, 1, 19), 2, 18),
            (4107542400, (2100, 3, 1), 1, 59),
        ] {
            let dt = unix_secs_to_civil(unix);
            assert_eq!(((dt.year, dt.month, dt.day), dt.weekday, dt.yday), (date, weekday, yday));
            assert_eq!(civil_to_unix_secs(dt), Some(unix));
        }
        assert!(civil_to_unix_secs(CivilDateTime { year: 2100, month: 2, day: 29, ..Default::default() }).is_none());
    }

    #[test]
    fn cmos_rtc_bcd_binary_and_12h_decoding() {
        for (mode, hour, wire_hour) in [(2, 13, 0x13), (6, 13, 13), (0, 0, 0x12), (0, 12, 0x92), (0, 13, 0x81)] {
            let utc = secs(2026, 12, 7, hour) as u64;
            let raw = encode_cmos_rtc(utc, mode, false).unwrap();
            assert_eq!((raw.hour, raw.century), (wire_hour, 0));
            assert_eq!(decode_cmos_rtc(raw), Some(utc));
            assert_eq!(decode_cmos_rtc(CmosRtcRaw { month: 2, day: if mode == 6 { 30 } else { 0x30 }, ..raw }), None);
            assert_eq!(decode_cmos_rtc(CmosRtcRaw { reg_b: 2, sec: 0x1a, ..raw }), None);
        }
    }

    #[test]
    fn atomic_wall_clock_slew_is_strictly_monotonic() {
        let clock = AtomicWallClock::new_fallback();
        let base = WALL_CLOCK_FALLBACK_SECS * NS_PER_SEC;
        clock.seed(base, 0, WallClockSource::Uefi, true);
        assert_eq!(clock.adjust(0, -50_000_000, DEFAULT_STEP_THRESHOLD_NS, WALL_ADJ_FLAG_SOURCE_SNTP), Ok(false));
        let mut last = base;
        for ms in 1..=120_000 {
            let now = ms * 1_000_000;
            let info = clock.snapshot(now);
            assert!(info.utc_ns > last);
            if ms >= 100_000 {
                assert_eq!((info.utc_ns, info.slew_remaining_ns), (base + now - 50_000_000, 0));
            }
            last = info.utc_ns;
        }
    }

    #[test]
    fn atomic_wall_clock_step_and_reanchor() {
        let c = AtomicWallClock::new_fallback();
        let base = c.now_ns(0);
        assert_eq!(c.adjust(0, 1, DEFAULT_STEP_THRESHOLD_NS, WALL_ADJ_FLAG_SOURCE_SNTP), Ok(true));
        assert_eq!(c.adjust(0, 1_000_000, DEFAULT_STEP_THRESHOLD_NS, 0), Ok(false));
        let middle = c.snapshot(NS_PER_SEC);
        assert_eq!((middle.utc_ns, middle.slew_remaining_ns), (base + 1 + NS_PER_SEC + 500_000, 500_000));
        assert_eq!(c.adjust(NS_PER_SEC, -100, DEFAULT_STEP_THRESHOLD_NS, 0), Ok(false));
        assert_eq!(c.now_ns(NS_PER_SEC), middle.utc_ns);
        assert_eq!(c.adjust(NS_PER_SEC, 200_000_000, DEFAULT_STEP_THRESHOLD_NS, 0), Ok(true));
        let info = c.snapshot(NS_PER_SEC);
        assert_eq!((info.utc_ns, info.generation, info.slew_remaining_ns), (middle.utc_ns + 200_000_000, middle.generation + 2, 0));
    }
}
