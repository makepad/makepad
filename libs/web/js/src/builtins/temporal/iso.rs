//! Core ISO-8601 civil calendar, time, instant, duration, and timezone math
//! for TC39 Temporal. All epoch/time calculations use exact `i128` nanoseconds.

pub const NS_PER_US: i128 = 1_000;
pub const NS_PER_MS: i128 = 1_000_000;
pub const NS_PER_SEC: i128 = 1_000_000_000;
pub const NS_PER_MIN: i128 = 60 * NS_PER_SEC;
pub const NS_PER_HOUR: i128 = 3_600 * NS_PER_SEC;
pub const NS_PER_DAY: i128 = 86_400 * NS_PER_SEC;

/// ±8.64e21 nanoseconds (±100,000,000 days around 1970-01-01T00:00:00Z).
pub const NS_MAX_INSTANT: i128 = 8_640_000_000_000_000_000_000;
pub const NS_MIN_INSTANT: i128 = -NS_MAX_INSTANT;

/// Strict exclusive bound for PlainDateTime: `±(8.64e21 + 8.64e13)`.
pub const NS_MAX_PDT_EXCL: i128 = NS_MAX_INSTANT + NS_PER_DAY;

/// Exclusive bound on normalized duration time nanoseconds: `2^53 * 1e9`.
pub const MAX_TIME_DURATION_NS: i128 = 9_007_199_254_740_992i128 * NS_PER_SEC;

/// Exclusive bound on `years`, `months`, `weeks` in Duration: `2^32`.
pub const MAX_DATE_UNIT: f64 = 4_294_967_296.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct IsoDate {
    pub year: i32,
    pub month: u8,
    pub day: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct IsoTime {
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
    pub ms: u16,
    pub us: u16,
    pub ns: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct IsoDateTime {
    pub date: IsoDate,
    pub time: IsoTime,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct IsoDuration {
    pub years: f64,
    pub months: f64,
    pub weeks: f64,
    pub days: f64,
    pub hours: f64,
    pub minutes: f64,
    pub seconds: f64,
    pub milliseconds: f64,
    pub microseconds: f64,
    pub nanoseconds: f64,
}

use crate::builtins::intl::tz_rules::{
    adjacent_transition, disambiguate_local, offset_ns_at, possible_instants_for,
    start_of_day_named, TzRecord,
};

/// Temporal time zone: `"UTC"`, fixed UTC offset (nanoseconds), or IANA named zone.
/// Equality compares canonical primary identity (per ES2025 `TimeZoneEquals`), while
/// `id()` preserves the ASCII case-normalized identifier (e.g. `"Asia/Calcutta"`, `"Etc/UTC"`).
#[derive(Clone, Copy, Debug)]
pub enum TimeZone {
    Utc,
    Offset(i64),
    Named(TzRecord),
}

impl PartialEq for TimeZone {
    fn eq(&self, other: &Self) -> bool {
        match (*self, *other) {
            (TimeZone::Offset(a), TimeZone::Offset(b)) => a == b,
            (TimeZone::Offset(_), _) | (_, TimeZone::Offset(_)) => false,
            _ => self.primary_name() == other.primary_name(),
        }
    }
}

impl Eq for TimeZone {}

impl TimeZone {
    pub fn primary_name(self) -> Option<&'static str> {
        match self {
            TimeZone::Utc => Some("UTC"),
            TimeZone::Named(r) => Some(r.primary),
            TimeZone::Offset(_) => None,
        }
    }

    pub fn offset_ns_at(self, epoch_ns: i128) -> i64 {
        match self {
            TimeZone::Utc => 0,
            TimeZone::Offset(ns) => ns,
            TimeZone::Named(rec) => offset_ns_at(rec, epoch_ns),
        }
    }

    pub fn id(self) -> String {
        match self {
            TimeZone::Utc => "UTC".to_string(),
            TimeZone::Offset(ns) => format_offset_ns(ns),
            TimeZone::Named(rec) => rec.id.to_string(),
        }
    }

    pub fn possible_instants(self, local_ns: i128) -> Vec<i128> {
        match self {
            TimeZone::Utc => vec![local_ns],
            TimeZone::Offset(ns) => vec![local_ns - ns as i128],
            TimeZone::Named(rec) => possible_instants_for(rec, local_ns),
        }
    }

    pub fn disambiguate(self, local_ns: i128, disamb: &str) -> Result<i128, &'static str> {
        match self {
            TimeZone::Utc => Ok(local_ns),
            TimeZone::Offset(ns) => Ok(local_ns - ns as i128),
            TimeZone::Named(rec) => disambiguate_local(rec, local_ns, disamb),
        }
    }

    pub fn transition(self, epoch_ns: i128, forward: bool) -> Option<i128> {
        match self {
            TimeZone::Utc | TimeZone::Offset(_) => None,
            TimeZone::Named(rec) => adjacent_transition(rec, epoch_ns, forward),
        }
    }

    pub fn start_of_day_ns(self, date: IsoDate) -> Result<i128, &'static str> {
        let midnight = epoch_ns_from_dt(IsoDateTime { date, time: IsoTime::default() });
        let ns = match self {
            TimeZone::Utc => midnight,
            TimeZone::Offset(off) => midnight - off as i128,
            TimeZone::Named(rec) => start_of_day_named(rec, midnight)?,
        };
        if !instant_within_limits(ns) {
            return Err("ZonedDateTime out of range");
        }
        Ok(ns)
    }
}

#[inline]
pub fn is_leap_year(year: i32) -> bool {
    (year.rem_euclid(4) == 0 && year.rem_euclid(100) != 0) || year.rem_euclid(400) == 0
}

#[inline]
pub fn days_in_year(year: i32) -> u16 {
    if is_leap_year(year) { 366 } else { 365 }
}

#[inline]
pub fn days_in_month(year: i32, month: u8) -> u8 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => if is_leap_year(year) { 29 } else { 28 },
        _ => 0,
    }
}

/// Days since 1970-01-01 (Howard Hinnant's March-based era algorithm).
pub fn epoch_days_from_ymd(year: i64, month: i64, day: i64) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let m = if month > 2 { month - 3 } else { month + 9 };
    era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + (153 * m + 2) / 5 + day - 1 - 719_468
}

/// Converts days since 1970-01-01 back to `(year, month, day)`.
pub fn ymd_from_epoch_days(days: i64) -> IsoDate {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u8;
    let month = (if mp < 10 { mp + 3 } else { mp - 9 }) as u8;
    let year = (yoe + era * 400 + i64::from(month <= 2)) as i32;
    IsoDate { year, month, day }
}

impl IsoTime {
    pub fn total_ns(self) -> i128 {
        self.hour as i128 * NS_PER_HOUR
            + self.minute as i128 * NS_PER_MIN
            + self.second as i128 * NS_PER_SEC
            + self.ms as i128 * NS_PER_MS
            + self.us as i128 * NS_PER_US
            + self.ns as i128
    }

    pub fn from_ns_of_day(ns_of_day: i128) -> Self {
        let mut r = ns_of_day;
        let hour = (r / NS_PER_HOUR) as u8;
        r %= NS_PER_HOUR;
        let minute = (r / NS_PER_MIN) as u8;
        r %= NS_PER_MIN;
        let second = (r / NS_PER_SEC) as u8;
        r %= NS_PER_SEC;
        let ms = (r / NS_PER_MS) as u16;
        r %= NS_PER_MS;
        let us = (r / NS_PER_US) as u16;
        let ns = (r % NS_PER_US) as u16;
        IsoTime { hour, minute, second, ms, us, ns }
    }
}

pub fn is_valid_iso_date(year: i64, month: i64, day: i64) -> bool {
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return false;
    }
    let y = year.rem_euclid(400) as i32;
    (day as u8) <= days_in_month(y, month as u8)
}

pub fn is_valid_iso_time(h: i64, m: i64, s: i64, ms: i64, us: i64, ns: i64) -> bool {
    (0..=23).contains(&h)
        && (0..=59).contains(&m)
        && (0..=59).contains(&s)
        && (0..=999).contains(&ms)
        && (0..=999).contains(&us)
        && (0..=999).contains(&ns)
}

#[inline]
pub fn instant_within_limits(ns: i128) -> bool {
    (NS_MIN_INSTANT..=NS_MAX_INSTANT).contains(&ns)
}

pub fn epoch_ns_from_dt(dt: IsoDateTime) -> i128 {
    let days = epoch_days_from_ymd(dt.date.year as i64, dt.date.month as i64, dt.date.day as i64) as i128;
    days * NS_PER_DAY + dt.time.total_ns()
}

pub fn dt_from_epoch_ns(epoch_ns: i128) -> IsoDateTime {
    let days = epoch_ns.div_euclid(NS_PER_DAY) as i64;
    let rem = epoch_ns.rem_euclid(NS_PER_DAY);
    IsoDateTime { date: ymd_from_epoch_days(days), time: IsoTime::from_ns_of_day(rem) }
}

pub fn iso_dt_within_limits(dt: IsoDateTime) -> bool {
    let ns = epoch_ns_from_dt(dt);
    ns > -NS_MAX_PDT_EXCL && ns < NS_MAX_PDT_EXCL
}

pub fn iso_date_within_limits(d: IsoDate) -> bool {
    iso_dt_within_limits(IsoDateTime { date: d, time: IsoTime { hour: 12, ..Default::default() } })
}

/// `CheckISODaysRange`: `|ISODateToEpochDays(d)| <= 10^8` (`[-271821-04-20, +275760-09-13]`).
pub fn iso_days_within_range(d: IsoDate) -> bool {
    epoch_days_from_ymd(d.year as i64, d.month as i64, d.day as i64).abs() <= 100_000_000
}

pub fn iso_ym_within_limits(year: i32, month: u8) -> bool {
    if !(1..=12).contains(&month) {
        return false;
    }
    if year < -271_821 || year > 275_760 {
        return false;
    }
    if year == -271_821 && month < 4 {
        return false;
    }
    if year == 275_760 && month > 9 {
        return false;
    }
    true
}

/// ISO day of week: 1 = Monday .. 7 = Sunday.
pub fn day_of_week(d: IsoDate) -> u8 {
    let days = epoch_days_from_ymd(d.year as i64, d.month as i64, d.day as i64);
    // 1970-01-01 was Thursday (4).
    ((days + 3).rem_euclid(7) + 1) as u8
}

/// 1-based day of year (`1..=366`).
pub fn day_of_year(d: IsoDate) -> u16 {
    let start = epoch_days_from_ymd(d.year as i64, 1, 1);
    let cur = epoch_days_from_ymd(d.year as i64, d.month as i64, d.day as i64);
    (cur - start + 1) as u16
}

/// ISO-8601 week numbering: `(weekOfYear, yearOfWeek)`.
pub fn iso_week_of_year(d: IsoDate) -> (u8, i32) {
    let doy = day_of_year(d) as i32;
    let dow = day_of_week(d) as i32;
    let w = (doy - dow + 10) / 7;
    if w < 1 {
        let prev_year = d.year - 1;
        let dec31 = IsoDate { year: prev_year, month: 12, day: 31 };
        let (pw, _) = iso_week_of_year(dec31);
        (pw, prev_year)
    } else if w == 53 {
        let jan1_dow = day_of_week(IsoDate { year: d.year, month: 1, day: 1 });
        let dec31_dow = day_of_week(IsoDate { year: d.year, month: 12, day: 31 });
        if jan1_dow == 4 || dec31_dow == 4 {
            (53, d.year)
        } else {
            (1, d.year + 1)
        }
    } else {
        (w as u8, d.year)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Overflow {
    Constrain,
    Reject,
}

pub fn regulate_iso_date(year: i64, month: i64, day: i64, overflow: Overflow) -> Result<IsoDate, &'static str> {
    match overflow {
        Overflow::Reject => {
            if !is_valid_iso_date(year, month, day) {
                return Err("Invalid ISO date");
            }
            if year < i32::MIN as i64 || year > i32::MAX as i64 {
                return Err("ISO date out of range");
            }
            Ok(IsoDate { year: year as i32, month: month as u8, day: day as u8 })
        }
        Overflow::Constrain => {
            if year < -1_000_000 || year > 1_000_000 {
                return Err("ISO date out of range");
            }
            let m = month.clamp(1, 12) as u8;
            let max_d = days_in_month(year as i32, m) as i64;
            let d = day.clamp(1, max_d) as u8;
            Ok(IsoDate { year: year as i32, month: m, day: d })
        }
    }
}

pub fn regulate_iso_time(
    h: i64,
    m: i64,
    s: i64,
    ms: i64,
    us: i64,
    ns: i64,
    overflow: Overflow,
) -> Result<IsoTime, &'static str> {
    match overflow {
        Overflow::Reject => {
            if !is_valid_iso_time(h, m, s, ms, us, ns) {
                return Err("Invalid ISO time");
            }
            Ok(IsoTime { hour: h as u8, minute: m as u8, second: s as u8, ms: ms as u16, us: us as u16, ns: ns as u16 })
        }
        Overflow::Constrain => Ok(IsoTime {
            hour: h.clamp(0, 23) as u8,
            minute: m.clamp(0, 59) as u8,
            second: s.clamp(0, 59) as u8,
            ms: ms.clamp(0, 999) as u16,
            us: us.clamp(0, 999) as u16,
            ns: ns.clamp(0, 999) as u16,
        }),
    }
}

/// Balances arbitrary time values into `(days, IsoTime)`.
pub fn balance_time(h: i128, m: i128, s: i128, ms: i128, us: i128, ns: i128) -> (i128, IsoTime) {
    let total = h * NS_PER_HOUR + m * NS_PER_MIN + s * NS_PER_SEC + ms * NS_PER_MS + us * NS_PER_US + ns;
    let days = total.div_euclid(NS_PER_DAY);
    let rem = total.rem_euclid(NS_PER_DAY);
    (days, IsoTime::from_ns_of_day(rem))
}

pub fn balance_iso_year_month(year: i64, month: i64) -> (i64, u8) {
    let m0 = month - 1;
    let y = year + m0.div_euclid(12);
    let m = (m0.rem_euclid(12) + 1) as u8;
    (y, m)
}

pub fn add_days_to_date_raw(d: IsoDate, days: i128) -> Result<IsoDate, &'static str> {
    let base = epoch_days_from_ymd(d.year as i64, d.month as i64, d.day as i64) as i128;
    let sum = base.checked_add(days).ok_or("ISO date out of range")?;
    if !(-100_000_005..=100_000_005).contains(&sum) {
        return Err("ISO date out of range");
    }
    Ok(ymd_from_epoch_days(sum as i64))
}

pub fn add_days_to_date(d: IsoDate, days: i128) -> Result<IsoDate, &'static str> {
    let out = add_days_to_date_raw(d, days)?;
    if !iso_date_within_limits(out) {
        return Err("ISO date out of range");
    }
    Ok(out)
}

pub fn add_iso_date_raw(
    d: IsoDate,
    years: i64,
    months: i64,
    weeks: i64,
    days: i128,
    overflow: Overflow,
) -> Result<IsoDate, &'static str> {
    let y = (d.year as i64).checked_add(years).ok_or("ISO date out of range")?;
    let m = (d.month as i64).checked_add(months).ok_or("ISO date out of range")?;
    let (y, m) = balance_iso_year_month(y, m);
    if !(-1_000_000..=1_000_000).contains(&y) {
        return Err("ISO date out of range");
    }
    let intermediate = regulate_iso_date(y, m as i64, d.day as i64, overflow)?;
    let extra_days = (weeks as i128).checked_mul(7).and_then(|w| w.checked_add(days)).ok_or("ISO date out of range")?;
    add_days_to_date_raw(intermediate, extra_days)
}

/// `AddISODate(date, years, months, weeks, days, overflow)`
pub fn add_iso_date(
    d: IsoDate,
    years: i64,
    months: i64,
    weeks: i64,
    days: i128,
    overflow: Overflow,
) -> Result<IsoDate, &'static str> {
    let out = add_iso_date_raw(d, years, months, weeks, days, overflow)?;
    if !iso_date_within_limits(out) {
        return Err("ISO date out of range");
    }
    Ok(out)
}

/// `AddDateTime(date, time, dur, overflow)`
pub fn add_iso_date_time(dt: IsoDateTime, dur: IsoDuration, overflow: Overflow) -> Result<IsoDateTime, &'static str> {
    let time_ns = dur.time_ns_exact().ok_or("Duration out of range")?;
    let total_ns = dt.time.total_ns() + time_ns;
    let extra_days = total_ns.div_euclid(NS_PER_DAY);
    let rem_ns = total_ns.rem_euclid(NS_PER_DAY);
    let time = IsoTime::from_ns_of_day(rem_ns);
    let total_days = (dur.days as i128) + extra_days;
    // Allow boundary dates that pass iso_dt_within_limits (e.g. -271821-04-19T00:00:00.000000001)
    let y = (dt.date.year as i64).checked_add(dur.years as i64).ok_or("Date out of range")?;
    let m = (dt.date.month as i64).checked_add(dur.months as i64).ok_or("Date out of range")?;
    let (y, m) = balance_iso_year_month(y, m);
    if !(-1_000_000..=1_000_000).contains(&y) {
        return Err("Date out of range");
    }
    let intermediate = regulate_iso_date(y, m as i64, dt.date.day as i64, overflow)?;
    let base_days = epoch_days_from_ymd(intermediate.year as i64, intermediate.month as i64, intermediate.day as i64) as i128;
    let final_days = base_days + (dur.weeks as i128) * 7 + total_days;
    if !(-100_000_002..=100_000_002).contains(&final_days) {
        return Err("DateTime out of range");
    }
    let out = IsoDateTime { date: ymd_from_epoch_days(final_days as i64), time };
    if !iso_dt_within_limits(out) {
        return Err("DateTime out of range");
    }
    Ok(out)
}

impl IsoDuration {
    pub fn fields(&self) -> [f64; 10] {
        [
            self.years,
            self.months,
            self.weeks,
            self.days,
            self.hours,
            self.minutes,
            self.seconds,
            self.milliseconds,
            self.microseconds,
            self.nanoseconds,
        ]
    }

    pub fn from_fields(f: [f64; 10]) -> Self {
        let z = |v: f64| if v == 0.0 { 0.0 } else { v };
        IsoDuration {
            years: z(f[0]),
            months: z(f[1]),
            weeks: z(f[2]),
            days: z(f[3]),
            hours: z(f[4]),
            minutes: z(f[5]),
            seconds: z(f[6]),
            milliseconds: z(f[7]),
            microseconds: z(f[8]),
            nanoseconds: z(f[9]),
        }
    }

    pub fn sign(&self) -> i8 {
        for v in self.fields() {
            if v > 0.0 { return 1; }
            if v < 0.0 { return -1; }
        }
        0
    }

    pub fn negated(&self) -> Self {
        let f = self.fields().map(|v| if v == 0.0 { 0.0 } else { -v });
        Self::from_fields(f)
    }

    pub fn abs(&self) -> Self {
        let f = self.fields().map(|v| if v == 0.0 { 0.0 } else { v.abs() });
        Self::from_fields(f)
    }

    /// Exact time-only nanoseconds (`hours..nanoseconds`), `None` on overflow.
    pub fn time_ns_exact(&self) -> Option<i128> {
        let mut total = 0i128;
        let parts = [
            (self.hours, NS_PER_HOUR),
            (self.minutes, NS_PER_MIN),
            (self.seconds, NS_PER_SEC),
            (self.milliseconds, NS_PER_MS),
            (self.microseconds, NS_PER_US),
            (self.nanoseconds, 1i128),
        ];
        for (v, scale) in parts {
            if !v.is_finite() || v.fract() != 0.0 || v.abs() >= 1e25 {
                return None;
            }
            total = total.checked_add((v as i128).checked_mul(scale)?)?;
        }
        Some(total)
    }

    /// Exact `days..nanoseconds` in nanoseconds, for TC39 `IsValidDuration`.
    pub fn day_time_ns_exact(&self) -> Option<i128> {
        let t = self.time_ns_exact()?;
        if !self.days.is_finite() || self.days.fract() != 0.0 || self.days.abs() >= 1e20 {
            return None;
        }
        t.checked_add((self.days as i128).checked_mul(NS_PER_DAY)?)
    }

    pub fn is_valid(&self) -> bool {
        let mut sign = 0i8;
        for v in self.fields() {
            if !v.is_finite() || v.fract() != 0.0 {
                return false;
            }
            if v > 0.0 {
                if sign < 0 { return false; }
                sign = 1;
            } else if v < 0.0 {
                if sign > 0 { return false; }
                sign = -1;
            }
        }
        if self.years.abs() >= MAX_DATE_UNIT
            || self.months.abs() >= MAX_DATE_UNIT
            || self.weeks.abs() >= MAX_DATE_UNIT
        {
            return false;
        }
        match self.day_time_ns_exact() {
            Some(ns) => ns.abs() < MAX_TIME_DURATION_NS,
            None => false,
        }
    }
}

/// `CalendarDateUntil` for ISO-8601 (`largest_unit`: 0=Year, 1=Month, 2=Week, 3=Day).
pub fn difference_iso_date(d1: IsoDate, d2: IsoDate, largest: u8) -> (i64, i64, i64, i64) {
    if d1 == d2 {
        return (0, 0, 0, 0);
    }
    let sign: i64 = if d1 < d2 { 1 } else { -1 };
    if largest == 3 {
        let days = epoch_days_from_ymd(d2.year as i64, d2.month as i64, d2.day as i64)
            - epoch_days_from_ymd(d1.year as i64, d1.month as i64, d1.day as i64);
        return (0, 0, 0, days);
    }
    if largest == 2 {
        let total = epoch_days_from_ymd(d2.year as i64, d2.month as i64, d2.day as i64)
            - epoch_days_from_ymd(d1.year as i64, d1.month as i64, d1.day as i64);
        return (0, 0, total / 7, total % 7);
    }
    // Year (0) or Month (1)
    let mut years: i64 = 0;
    let months: i64;
    if largest == 0 {
        years = d2.year as i64 - d1.year as i64;
        if years != 0 {
            let cand = regulate_iso_date(d1.year as i64 + years, d1.month as i64, d1.day as i64, Overflow::Constrain).unwrap();
            if (sign > 0 && cand > d2) || (sign < 0 && cand < d2) {
                years -= sign;
            }
        }
        // Now find months starting from d1 + years.
        let base_y = d1.year as i64 + years;
        let mut m_diff = (d2.year as i64 - base_y) * 12 + (d2.month as i64 - d1.month as i64);
        while m_diff != 0 {
            let (ty, tm) = balance_iso_year_month(base_y, d1.month as i64 + m_diff);
            let cand = regulate_iso_date(ty, tm as i64, d1.day as i64, Overflow::Constrain).unwrap();
            if (sign > 0 && cand <= d2) || (sign < 0 && cand >= d2) {
                break;
            }
            m_diff -= sign;
        }
        months = m_diff;
    } else {
        let mut m_diff = (d2.year as i64 - d1.year as i64) * 12 + (d2.month as i64 - d1.month as i64);
        while m_diff != 0 {
            let (ty, tm) = balance_iso_year_month(d1.year as i64, d1.month as i64 + m_diff);
            let cand = regulate_iso_date(ty, tm as i64, d1.day as i64, Overflow::Constrain).unwrap();
            if (sign > 0 && cand <= d2) || (sign < 0 && cand >= d2) {
                break;
            }
            m_diff -= sign;
        }
        months = m_diff;
    }
    let (ty, tm) = balance_iso_year_month(d1.year as i64 + years, d1.month as i64 + months);
    let mid = regulate_iso_date(ty, tm as i64, d1.day as i64, Overflow::Constrain).unwrap();
    let days = epoch_days_from_ymd(d2.year as i64, d2.month as i64, d2.day as i64)
        - epoch_days_from_ymd(mid.year as i64, mid.month as i64, mid.day as i64);
    (years, months, 0, days)
}

// ---- Formatting ----

pub fn format_year(year: i32) -> String {
    if (0..=9999).contains(&year) {
        format!("{year:04}")
    } else if year < 0 {
        format!("-{:06}", -(year as i64))
    } else {
        format!("+{year:06}")
    }
}

pub fn format_iso_date(d: IsoDate) -> String {
    format!("{}-{:02}-{:02}", format_year(d.year), d.month, d.day)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Precision {
    Auto,
    Minute,
    Fixed(u8), // 0..=9 fractional digits
}

pub fn format_iso_time(t: IsoTime, precision: Precision) -> String {
    match precision {
        Precision::Minute => format!("{:02}:{:02}", t.hour, t.minute),
        Precision::Fixed(0) => format!("{:02}:{:02}:{:02}", t.hour, t.minute, t.second),
        Precision::Fixed(digits) => {
            let sub = format!("{:03}{:03}{:03}", t.ms, t.us, t.ns);
            format!("{:02}:{:02}:{:02}.{}", t.hour, t.minute, t.second, &sub[..digits as usize])
        }
        Precision::Auto => {
            let frac = t.ms as u32 * 1_000_000 + t.us as u32 * 1_000 + t.ns as u32;
            if frac == 0 {
                format!("{:02}:{:02}:{:02}", t.hour, t.minute, t.second)
            } else {
                let sub = format!("{:09}", frac);
                let trimmed = sub.trim_end_matches('0');
                format!("{:02}:{:02}:{:02}.{trimmed}", t.hour, t.minute, t.second)
            }
        }
    }
}

pub fn format_offset_ns(offset_ns: i64) -> String {
    let sign = if offset_ns < 0 { '-' } else { '+' };
    let abs = offset_ns.unsigned_abs();
    let total_secs = abs / 1_000_000_000;
    let rem_ns = abs % 1_000_000_000;
    let h = total_secs / 3600;
    let m = (total_secs % 3600) / 60;
    let s = total_secs % 60;
    if s == 0 && rem_ns == 0 {
        format!("{sign}{h:02}:{m:02}")
    } else if rem_ns == 0 {
        format!("{sign}{h:02}:{m:02}:{s:02}")
    } else {
        let sub = format!("{rem_ns:09}");
        let trimmed = sub.trim_end_matches('0');
        format!("{sign}{h:02}:{m:02}:{s:02}.{trimmed}")
    }
}

/// TC39 `FormatDateTimeUTCOffsetRounded(offsetNanoseconds)`: rounds to the nearest minute (halfExpand).
pub fn format_offset_ns_rounded(offset_ns: i64) -> String {
    let neg = offset_ns < 0;
    let abs = offset_ns.unsigned_abs() as u128;
    let ns_per_min = 60_000_000_000u128;
    let rounded_mins = (abs + ns_per_min / 2) / ns_per_min;
    let sign = if neg && rounded_mins > 0 { '-' } else { '+' };
    let h = rounded_mins / 60;
    let m = rounded_mins % 60;
    format!("{sign}{h:02}:{m:02}")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShowCalendar {
    Auto,
    Always,
    Never,
    Critical,
}

pub fn format_duration(d: IsoDuration, precision: Precision) -> String {
    let sign = d.sign();
    let mut out = String::new();
    if sign < 0 {
        out.push('-');
    }
    out.push('P');
    let push_int = |out: &mut String, v: f64, suffix: char| {
        if v != 0.0 {
            out.push_str(&format!("{:.0}{suffix}", v.abs()));
        }
    };
    push_int(&mut out, d.years, 'Y');
    push_int(&mut out, d.months, 'M');
    push_int(&mut out, d.weeks, 'W');
    push_int(&mut out, d.days, 'D');
    let has_hms = d.hours != 0.0 || d.minutes != 0.0 || d.seconds != 0.0
        || d.milliseconds != 0.0 || d.microseconds != 0.0 || d.nanoseconds != 0.0;
    let force_zero_sec = matches!(precision, Precision::Fixed(_)) || (!has_hms && sign == 0);
    if has_hms || force_zero_sec {
        out.push('T');
        push_int(&mut out, d.hours, 'H');
        push_int(&mut out, d.minutes, 'M');
        let sub_ns: i128 = (d.seconds as i128).abs() * NS_PER_SEC
            + (d.milliseconds as i128).abs() * NS_PER_MS
            + (d.microseconds as i128).abs() * NS_PER_US
            + (d.nanoseconds as i128).abs();
        let show_sec = sub_ns != 0
            || matches!(precision, Precision::Fixed(_))
            || (d.hours == 0.0 && d.minutes == 0.0 && force_zero_sec);
        if show_sec {
            let secs = sub_ns / NS_PER_SEC;
            let frac = (sub_ns % NS_PER_SEC) as u32;
            match precision {
                Precision::Auto | Precision::Minute => {
                    if frac == 0 {
                        out.push_str(&format!("{secs}S"));
                    } else {
                        let s = format!("{frac:09}");
                        let trimmed = s.trim_end_matches('0');
                        out.push_str(&format!("{secs}.{trimmed}S"));
                    }
                }
                Precision::Fixed(0) => out.push_str(&format!("{secs}S")),
                Precision::Fixed(digits) => {
                    let s = format!("{frac:09}");
                    out.push_str(&format!("{secs}.{}S", &s[..digits as usize]));
                }
            }
        }
    }
    out
}
