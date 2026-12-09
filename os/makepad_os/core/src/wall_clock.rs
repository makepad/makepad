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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CivilDateTime {
    pub year: i32,
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
    pub weekday: u8,
    pub yday: u16,
}

fn leap(year: i32) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}

fn month_len(year: i32, month: u8) -> u8 {
    match month {
        2 => 28 + u8::from(leap(year)),
        4 | 6 | 9 | 11 => 30,
        1..=12 => 31,
        _ => 0,
    }
}

// March starts each arithmetic year, so its possible leap day is always last.
fn days_from_civil(year: i32, month: u8, day: u8) -> i64 {
    let y = i64::from(year) - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let m = (i64::from(month) + 9) % 12;
    era * 146097 + yoe * 365 + yoe / 4 - yoe / 100 + (153 * m + 2) / 5 + i64::from(day) - 1 - 719468
}

pub fn civil_to_unix_secs(dt: CivilDateTime) -> Option<i64> {
    if dt.day == 0 || dt.day > month_len(dt.year, dt.month) || dt.hour > 23 || dt.minute > 59 || dt.second > 59 {
        return None;
    }
    Some(days_from_civil(dt.year, dt.month, dt.day) * 86400 + i64::from(dt.hour) * 3600 + i64::from(dt.minute) * 60 + i64::from(dt.second))
}

/// Saturates at the first and last second representable with an i32 civil year.
pub fn unix_secs_to_civil(unix_secs: i64) -> CivilDateTime {
    let secs = unix_secs.clamp(days_from_civil(i32::MIN, 1, 1) * 86400, days_from_civil(i32::MAX, 12, 31) * 86400 + 86399);
    let days = secs.div_euclid(86400);
    let tod = secs.rem_euclid(86400);
    let z = days + 719468;
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let m = (5 * doy + 2) / 153;
    let month = ((m + 2) % 12 + 1) as u8;
    let year = (z.div_euclid(146097) * 400 + yoe + i64::from(month <= 2)) as i32;
    CivilDateTime {
        year,
        month,
        day: (doy - (153 * m + 2) / 5 + 1) as u8,
        hour: (tod / 3600) as u8,
        minute: (tod / 60 % 60) as u8,
        second: (tod % 60) as u8,
        weekday: (days + 4).rem_euclid(7) as u8,
        yday: (days - days_from_civil(year, 1, 1)) as u16,
    }
}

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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PosixTz {
    pub std_abbr: [u8; 8],
    pub std_abbr_len: u8,
    pub dst_abbr: [u8; 8],
    pub dst_abbr_len: u8,
    pub std_east_secs: i32,
    pub dst_east_secs: i32,
    pub dst_rule: Option<DstRule>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DstRule {
    pub start: TzTransition,
    pub end: TzTransition,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TzTransition {
    MonthWeekDay { month: u8, week: u8, weekday: u8, at_secs: i32 },
    JulianNoLeap { day: u16, at_secs: i32 },
    JulianZero { day: u16, at_secs: i32 },
}

struct Parser<'a>(&'a [u8]);
impl Parser<'_> {
    fn eat(&mut self, byte: u8) -> bool {
        if let Some(tail) = self.0.strip_prefix(&[byte]) {
            self.0 = tail;
            true
        } else {
            false
        }
    }
    fn number(&mut self, low: i32, high: i32) -> Option<i32> {
        let n = self.0.iter().take_while(|c| c.is_ascii_digit()).count();
        if n == 0 {
            return None;
        }
        let mut v = 0i32;
        for &c in &self.0[..n] {
            v = v.checked_mul(10)?.checked_add(i32::from(c - b'0'))?;
        }
        self.0 = &self.0[n..];
        (low..=high).contains(&v).then_some(v)
    }
    fn name(&mut self) -> Option<([u8; 8], u8)> {
        let quoted = self.eat(b'<');
        let n = self.0.iter().take_while(|&&c| c.is_ascii_alphabetic() || quoted && (c.is_ascii_digit() || c == b'+' || c == b'-')).count();
        if !(3..=8).contains(&n) {
            return None;
        }
        let mut buf = [0; 8];
        buf[..n].copy_from_slice(&self.0[..n]);
        self.0 = &self.0[n..];
        if quoted && !self.eat(b'>') {
            return None;
        }
        Some((buf, n as u8))
    }
    fn hms(&mut self, max_hour: i32) -> Option<i32> {
        let sign = if self.eat(b'-') {
            -1
        } else {
            self.eat(b'+');
            1
        };
        let mut secs = self.number(0, max_hour)? * 3600;
        if self.eat(b':') {
            secs += self.number(0, 59)? * 60;
            if self.eat(b':') {
                secs += self.number(0, 59)?;
            }
        }
        Some(sign * secs)
    }
    fn time(&mut self) -> Option<i32> {
        if self.eat(b'/') {
            self.hms(167)
        } else {
            Some(7200)
        }
    }
    fn transition(&mut self) -> Option<TzTransition> {
        if self.eat(b'M') {
            let month = self.number(1, 12)? as u8;
            self.eat(b'.').then_some(())?;
            let week = self.number(1, 5)? as u8;
            self.eat(b'.').then_some(())?;
            let weekday = self.number(0, 6)? as u8;
            Some(TzTransition::MonthWeekDay { month, week, weekday, at_secs: self.time()? })
        } else if self.eat(b'J') {
            Some(TzTransition::JulianNoLeap { day: self.number(1, 365)? as u16, at_secs: self.time()? })
        } else {
            Some(TzTransition::JulianZero { day: self.number(0, 365)? as u16, at_secs: self.time()? })
        }
    }
}

impl TzTransition {
    fn instant(self, year: i32, east_before: i32) -> i64 {
        let (days, at) = match self {
            Self::MonthWeekDay { month, week, weekday, at_secs } => {
                let first = days_from_civil(year, month, 1);
                let mut n = (i64::from(weekday) - (first + 4)).rem_euclid(7) + i64::from(week - 1) * 7;
                if n >= i64::from(month_len(year, month)) {
                    n -= 7;
                }
                (first + n, at_secs)
            }
            Self::JulianNoLeap { day, at_secs } => {
                (days_from_civil(year, 1, 1) + i64::from(day - 1) + i64::from(day >= 60 && leap(year)), at_secs)
            }
            Self::JulianZero { day, at_secs } => (days_from_civil(year, 1, 1) + i64::from(day), at_secs),
        };
        days * 86400 + i64::from(at) - i64::from(east_before)
    }
}

impl PosixTz {
    pub const UTC: Self = Self {
        std_abbr: *b"UTC\0\0\0\0\0",
        std_abbr_len: 3,
        dst_abbr: [0; 8],
        dst_abbr_len: 0,
        std_east_secs: 0,
        dst_east_secs: 0,
        dst_rule: None,
    };

    pub fn parse(spec: &[u8]) -> Option<Self> {
        let mut p = Parser(spec);
        let mut tz = Self::UTC;
        (tz.std_abbr, tz.std_abbr_len) = p.name()?;
        tz.std_east_secs = -p.hms(24)?;
        tz.dst_east_secs = tz.std_east_secs;
        if p.0.is_empty() {
            return Some(tz);
        }
        (tz.dst_abbr, tz.dst_abbr_len) = p.name()?;
        tz.dst_east_secs = if p.0.is_empty() || p.0.starts_with(b",") { tz.std_east_secs + 3600 } else { -p.hms(24)? };
        // Conventional default rules for a DST abbreviation without transition dates.
        if p.0.is_empty() {
            p = Parser(b",M3.2.0,M11.1.0");
        }
        p.eat(b',').then_some(())?;
        let start = p.transition()?;
        p.eat(b',').then_some(())?;
        tz.dst_rule = Some(DstRule { start, end: p.transition()? });
        p.0.is_empty().then_some(tz)
    }

    pub fn offset_at(&self, unix_secs: i64) -> (i32, bool) {
        let Some(rule) = self.dst_rule else { return (self.std_east_secs, false) };
        let year = unix_secs_to_civil(unix_secs).year;
        // A transition time can spill into an adjacent year. Select the most recent event.
        let mut latest = i64::MIN;
        let mut dst = false;
        for y in year.saturating_sub(1)..=year.saturating_add(1) {
            for (at, active) in [(rule.start.instant(y, self.std_east_secs), true), (rule.end.instant(y, self.dst_east_secs), false)] {
                if at <= unix_secs && at >= latest {
                    latest = at;
                    dst = active;
                }
            }
        }
        (if dst { self.dst_east_secs } else { self.std_east_secs }, dst)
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

    #[test]
    fn posix_tz_northern_and_southern_dst() {
        for (spec, start, end, std, dst) in [
            (&b"CET-1CEST,M3.5.0,M10.5.0/3"[..], secs(2026, 3, 29, 1), secs(2026, 10, 25, 1), 3600, 7200),
            (b"EST5EDT,M3.2.0,M11.1.0", secs(2026, 3, 8, 7), secs(2026, 11, 1, 6), -18000, -14400),
            (b"AEST-10AEDT,M10.1.0,M4.1.0/3", secs(2026, 10, 3, 16), secs(2026, 4, 4, 16), 36000, 39600),
            (b"AAA0BBB,J60/0,300/1", secs(2024, 3, 1, 0), secs(2024, 10, 27, 0), 0, 3600),
        ] {
            let tz = PosixTz::parse(spec).unwrap();
            for (at, offset, active) in [(start - 1, std, false), (start, dst, true), (end - 1, dst, true), (end, std, false)] {
                assert_eq!(tz.offset_at(at), (offset, active));
            }
        }
        assert_eq!(PosixTz::parse(b"UTC0"), Some(PosixTz::UTC));
        assert_eq!(PosixTz::parse(b"IST-5:30").unwrap().offset_at(0), (19800, false));
        assert!(PosixTz::parse(b"ABC9999999999999").is_none());
    }
}
