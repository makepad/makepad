//! Exact TC39 Temporal units, rounding modes, increment rounding, duration
//! balancing, relative rounding, and `total` calculations.

use super::calendars::{add_cal_date_time, cal_date_add, cal_date_add_raw, cal_date_until, CalendarId};
use super::iso::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum Unit {
    Year = 0,
    Month = 1,
    Week = 2,
    Day = 3,
    Hour = 4,
    Minute = 5,
    Second = 6,
    Millisecond = 7,
    Microsecond = 8,
    Nanosecond = 9,
}

impl Unit {
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "year" | "years" => Self::Year,
            "month" | "months" => Self::Month,
            "week" | "weeks" => Self::Week,
            "day" | "days" => Self::Day,
            "hour" | "hours" => Self::Hour,
            "minute" | "minutes" => Self::Minute,
            "second" | "seconds" => Self::Second,
            "millisecond" | "milliseconds" => Self::Millisecond,
            "microsecond" | "microseconds" => Self::Microsecond,
            "nanosecond" | "nanoseconds" => Self::Nanosecond,
            _ => return None,
        })
    }

    pub fn is_date(self) -> bool {
        (self as u8) <= (Self::Day as u8)
    }

    pub fn is_calendar(self) -> bool {
        (self as u8) <= (Self::Week as u8)
    }

    pub fn ns(self) -> Option<i128> {
        Some(match self {
            Self::Day => NS_PER_DAY,
            Self::Hour => NS_PER_HOUR,
            Self::Minute => NS_PER_MIN,
            Self::Second => NS_PER_SEC,
            Self::Millisecond => NS_PER_MS,
            Self::Microsecond => NS_PER_US,
            Self::Nanosecond => 1,
            _ => return None,
        })
    }

    /// Maximum rounding increment for `PlainTime`/`PlainDateTime`/`ZonedDateTime.round`.
    pub fn max_time_increment(self) -> Option<u32> {
        Some(match self {
            Self::Hour => 24,
            Self::Minute | Self::Second => 60,
            Self::Millisecond | Self::Microsecond | Self::Nanosecond => 1000,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RoundingMode {
    Ceil,
    Floor,
    Expand,
    Trunc,
    HalfCeil,
    HalfFloor,
    HalfExpand,
    HalfTrunc,
    HalfEven,
}

impl RoundingMode {
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "ceil" => Self::Ceil,
            "floor" => Self::Floor,
            "expand" => Self::Expand,
            "trunc" => Self::Trunc,
            "halfCeil" => Self::HalfCeil,
            "halfFloor" => Self::HalfFloor,
            "halfExpand" => Self::HalfExpand,
            "halfTrunc" => Self::HalfTrunc,
            "halfEven" => Self::HalfEven,
            _ => return None,
        })
    }

    pub fn negate(self) -> Self {
        match self {
            Self::Ceil => Self::Floor,
            Self::Floor => Self::Ceil,
            Self::HalfCeil => Self::HalfFloor,
            Self::HalfFloor => Self::HalfCeil,
            other => other,
        }
    }

    /// `GetUnsignedRoundingMode(mode, false)` / `RoundNumberToIncrementAsIfPositive`
    /// for timestamps relative to epoch (pre-1970 instants round toward +∞ for expand/halfExpand
    /// and toward -∞ for trunc/halfTrunc).
    pub fn as_if_positive(self) -> Self {
        match self {
            Self::Expand => Self::Ceil,
            Self::Trunc => Self::Floor,
            Self::HalfExpand => Self::HalfCeil,
            Self::HalfTrunc => Self::HalfFloor,
            other => other,
        }
    }
}

/// Exact integer rounding of rational `num / den` (`den > 0`).
pub fn round_rational(num: i128, den: i128, mode: RoundingMode) -> i128 {
    debug_assert!(den > 0);
    let q = num / den;
    let r = num % den;
    if r == 0 {
        return q;
    }
    let neg = num < 0;
    let abs_r = r.unsigned_abs();
    let u_den = den as u128;
    // Compare 2 * abs_r vs u_den without overflow:
    let cmp_half = (abs_r).cmp(&(u_den - abs_r));
    let away = match mode {
        RoundingMode::Trunc => false,
        RoundingMode::Expand => true,
        RoundingMode::Ceil => !neg,
        RoundingMode::Floor => neg,
        RoundingMode::HalfTrunc => cmp_half == std::cmp::Ordering::Greater,
        RoundingMode::HalfExpand => cmp_half != std::cmp::Ordering::Less,
        RoundingMode::HalfCeil => match cmp_half {
            std::cmp::Ordering::Greater => true,
            std::cmp::Ordering::Less => false,
            std::cmp::Ordering::Equal => !neg,
        },
        RoundingMode::HalfFloor => match cmp_half {
            std::cmp::Ordering::Greater => true,
            std::cmp::Ordering::Less => false,
            std::cmp::Ordering::Equal => neg,
        },
        RoundingMode::HalfEven => match cmp_half {
            std::cmp::Ordering::Greater => true,
            std::cmp::Ordering::Less => false,
            std::cmp::Ordering::Equal => q.unsigned_abs() % 2 == 1,
        },
    };
    if away {
        if neg { q - 1 } else { q + 1 }
    } else {
        q
    }
}

/// Rounds `x` to a multiple of `increment` (`increment > 0`).
pub fn round_to_increment(x: i128, increment: i128, mode: RoundingMode) -> i128 {
    round_rational(x, increment, mode) * increment
}

/// Rounds an `IsoTime` to `(unit, increment, mode)`, returning `(day_carry, IsoTime)`.
pub fn round_time(t: IsoTime, unit: Unit, increment: i128, mode: RoundingMode) -> (i128, IsoTime) {
    let inc_ns = unit.ns().unwrap_or(1) * increment;
    let rounded = round_to_increment(t.total_ns(), inc_ns, mode);
    let days = rounded.div_euclid(NS_PER_DAY);
    let rem = rounded.rem_euclid(NS_PER_DAY);
    (days, IsoTime::from_ns_of_day(rem))
}

/// Rounds an `IsoDateTime` to `(unit, increment, mode)`.
pub fn round_date_time(dt: IsoDateTime, unit: Unit, increment: i128, mode: RoundingMode) -> Result<IsoDateTime, &'static str> {
    let (days, time) = round_time(dt.time, unit, increment, mode);
    let base_days = epoch_days_from_ymd(dt.date.year as i64, dt.date.month as i64, dt.date.day as i64) as i128;
    let new_days = base_days + days;
    if !(-100_000_002..=100_000_002).contains(&new_days) {
        return Err("PlainDateTime out of range");
    }
    let out = IsoDateTime { date: ymd_from_epoch_days(new_days as i64), time };
    if !iso_dt_within_limits(out) {
        return Err("PlainDateTime out of range");
    }
    Ok(out)
}

/// Rounds `x` as an unsigned/as-if-positive timestamp to a multiple of `increment`.
pub fn round_to_increment_as_if_positive(x: i128, increment: i128, mode: RoundingMode) -> i128 {
    round_rational(x, increment, mode.as_if_positive()) * increment
}

/// Rounds an Instant (`epoch_ns`) to `(unit, increment, mode)`.
pub fn round_instant(epoch_ns: i128, unit: Unit, increment: i128, mode: RoundingMode) -> Result<i128, &'static str> {
    let inc_ns = unit.ns().ok_or("Invalid unit for Instant")? * increment;
    let r = round_to_increment_as_if_positive(epoch_ns, inc_ns, mode);
    if !instant_within_limits(r) {
        return Err("Instant out of range");
    }
    Ok(r)
}

/// Converts a time-only duration (`ns`) balanced into `largest_unit` (`Day..=Nanosecond`).
pub fn balance_time_duration(ns: i128, largest: Unit) -> IsoDuration {
    let mut rem = ns;
    let mut d = IsoDuration::default();
    if largest <= Unit::Day {
        d.days = (rem / NS_PER_DAY) as f64;
        rem %= NS_PER_DAY;
    }
    if largest <= Unit::Hour {
        d.hours = (rem / NS_PER_HOUR) as f64;
        rem %= NS_PER_HOUR;
    }
    if largest <= Unit::Minute {
        d.minutes = (rem / NS_PER_MIN) as f64;
        rem %= NS_PER_MIN;
    }
    if largest <= Unit::Second {
        d.seconds = (rem / NS_PER_SEC) as f64;
        rem %= NS_PER_SEC;
    }
    if largest <= Unit::Millisecond {
        d.milliseconds = (rem / NS_PER_MS) as f64;
        rem %= NS_PER_MS;
    }
    if largest <= Unit::Microsecond {
        d.microseconds = (rem / NS_PER_US) as f64;
        rem %= NS_PER_US;
    }
    d.nanoseconds = rem as f64;
    IsoDuration::from_fields(d.fields())
}

/// Default largest unit of a Duration: the largest non-zero field, or `Nanosecond`.
pub fn default_temporal_largest_unit(d: IsoDuration) -> Unit {
    if d.years != 0.0 { return Unit::Year; }
    if d.months != 0.0 { return Unit::Month; }
    if d.weeks != 0.0 { return Unit::Week; }
    if d.days != 0.0 { return Unit::Day; }
    if d.hours != 0.0 { return Unit::Hour; }
    if d.minutes != 0.0 { return Unit::Minute; }
    if d.seconds != 0.0 { return Unit::Second; }
    if d.milliseconds != 0.0 { return Unit::Millisecond; }
    if d.microseconds != 0.0 { return Unit::Microsecond; }
    Unit::Nanosecond
}

/// Exact difference between two `IsoDateTime`s with balancing & rounding.
pub fn difference_date_times(
    cal: CalendarId,
    dt1: IsoDateTime,
    dt2: IsoDateTime,
    largest: Unit,
    smallest: Unit,
    increment: i128,
    mode: RoundingMode,
) -> Result<IsoDuration, &'static str> {
    if !largest.is_date() {
        let diff_ns = epoch_ns_from_dt(dt2) - epoch_ns_from_dt(dt1);
        let inc_ns = smallest.ns().unwrap_or(1) * increment;
        let rounded = round_to_increment(diff_ns, inc_ns, mode);
        if rounded.abs() >= MAX_TIME_DURATION_NS {
            return Err("Duration out of range");
        }
        let out = balance_time_duration(rounded, largest);
        if !out.is_valid() {
            return Err("Duration out of range");
        }
        return Ok(out);
    }
    // Split into calendar date difference + time difference of same sign!
    let mut time_ns = dt2.time.total_ns() - dt1.time.total_ns();
    let mut adj_date2 = dt2.date;
    let cmp_date = dt1.date.cmp(&dt2.date);
    if cmp_date == std::cmp::Ordering::Less && time_ns < 0 {
        time_ns += NS_PER_DAY;
        adj_date2 = add_days_to_date(adj_date2, -1)?;
    } else if cmp_date == std::cmp::Ordering::Greater && time_ns > 0 {
        time_ns -= NS_PER_DAY;
        adj_date2 = add_days_to_date(adj_date2, 1)?;
    }
    let (y, mo, w, d) = cal_date_until(cal, dt1.date, adj_date2, largest as u8);
    let base = IsoDuration::from_fields([y as f64, mo as f64, w as f64, d as f64, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]);
    let time_bal = balance_time_duration(time_ns, Unit::Hour);
    let combined = IsoDuration {
        years: base.years,
        months: base.months,
        weeks: base.weeks,
        days: base.days,
        ..time_bal
    };
    round_relative_duration(combined, Some((dt1, cal)), largest, smallest, increment, mode)
}

/// Adds `dur` to a `ZonedDateTime` `(zdt_ns, tz, cal)` checking exact instant limits.
pub fn add_zdt_duration(
    zdt_ns: i128,
    tz: TimeZone,
    cal: CalendarId,
    dur: IsoDuration,
    overflow: Overflow,
) -> Result<i128, &'static str> {
    let dt = dt_from_epoch_ns(zdt_ns + tz.offset_ns_at(zdt_ns) as i128);
    let mid_ns = if dur.years != 0.0 || dur.months != 0.0 || dur.weeks != 0.0 || dur.days != 0.0 {
        let d2 = cal_date_add_raw(
            cal,
            dt.date,
            dur.years as i64,
            dur.months as i64,
            dur.weeks as i64,
            dur.days as i128,
            overflow,
        )?;
        let ns = tz.disambiguate(epoch_ns_from_dt(IsoDateTime { date: d2, time: dt.time }), "compatible")?;
        if !instant_within_limits(ns) {
            return Err("ZonedDateTime out of range");
        }
        ns
    } else {
        zdt_ns
    };
    let time_ns = dur.time_ns_exact().ok_or("Duration out of range")?;
    let out = mid_ns.checked_add(time_ns).ok_or("ZonedDateTime out of range")?;
    if !instant_within_limits(out) {
        return Err("ZonedDateTime out of range");
    }
    Ok(out)
}

/// Exact difference/rounding between two instants `(ns1, ns2)` in the same `TimeZone` & `CalendarId`.
pub fn difference_zoned_date_times(
    ns1: i128,
    ns2: i128,
    tz: TimeZone,
    cal: CalendarId,
    largest: Unit,
    smallest: Unit,
    increment: i128,
    mode: RoundingMode,
) -> Result<IsoDuration, &'static str> {
    let eff_largest = largest.min(smallest);
    if !eff_largest.is_date() {
        let diff_ns = ns2 - ns1;
        let inc_ns = smallest.ns().unwrap_or(1) * increment;
        let rounded = round_to_increment(diff_ns, inc_ns, mode);
        if rounded.abs() >= MAX_TIME_DURATION_NS {
            return Err("Duration out of range");
        }
        let out = balance_time_duration(rounded, eff_largest);
        if !out.is_valid() {
            return Err("Duration out of range");
        }
        return Ok(out);
    }
    if ns1 == ns2 {
        if !smallest.is_date() && (smallest != Unit::Nanosecond || increment != 1) {
            let d = dt_from_epoch_ns(ns1 + tz.offset_ns_at(ns1) as i128);
            let next_d = add_days_to_date_raw(d.date, 1)?;
            let next_ns = tz.disambiguate(epoch_ns_from_dt(IsoDateTime { date: next_d, time: d.time }), "compatible")?;
            if !instant_within_limits(next_ns) {
                return Err("Next day out of range");
            }
        }
        return Ok(IsoDuration::default());
    }
    let start_dt = dt_from_epoch_ns(ns1 + tz.offset_ns_at(ns1) as i128);
    let end_dt = dt_from_epoch_ns(ns2 + tz.offset_ns_at(ns2) as i128);
    let sign: i64 = if ns2 > ns1 { 1 } else { -1 };
    let mut adj_end_date = end_dt.date;
    if start_dt.date != end_dt.date {
        let time_cmp = end_dt.time.cmp(&start_dt.time);
        if sign > 0 && time_cmp == std::cmp::Ordering::Less {
            adj_end_date = add_days_to_date_raw(adj_end_date, -1)?;
        } else if sign < 0 && time_cmp == std::cmp::Ordering::Greater {
            adj_end_date = add_days_to_date_raw(adj_end_date, 1)?;
        }
    }
    let resolve_mid = |d: IsoDate| -> Result<i128, &'static str> {
        if d == start_dt.date {
            Ok(ns1)
        } else {
            tz.disambiguate(epoch_ns_from_dt(IsoDateTime { date: d, time: start_dt.time }), "compatible")
        }
    };
    let mut mid_ns = if (sign > 0 && adj_end_date <= start_dt.date) || (sign < 0 && adj_end_date >= start_dt.date) {
        adj_end_date = start_dt.date;
        ns1
    } else {
        resolve_mid(adj_end_date)?
    };
    while (sign > 0 && mid_ns > ns2) || (sign < 0 && mid_ns < ns2) {
        if adj_end_date == start_dt.date {
            mid_ns = ns1;
            break;
        }
        adj_end_date = add_days_to_date_raw(adj_end_date, -(sign as i128))?;
        mid_ns = resolve_mid(adj_end_date)?;
    }
    if adj_end_date != end_dt.date {
        loop {
            let next_d = add_days_to_date_raw(adj_end_date, sign as i128)?;
            let next_m = resolve_mid(next_d)?;
            if (sign > 0 && next_m < ns2) || (sign < 0 && next_m > ns2) {
                adj_end_date = next_d;
                mid_ns = next_m;
            } else {
                break;
            }
        }
    }
    let time_ns = ns2 - mid_ns;
    if !smallest.is_date() {
        let inc_ns = smallest.ns().unwrap() * increment;
        let mut rounded_time = round_to_increment(time_ns, inc_ns, mode);
        let mut cur_date = adj_end_date;
        let mut cur_mid = mid_ns;
        let mut carried = false;
        loop {
            let next_date = add_days_to_date_raw(cur_date, sign as i128)?;
            let next_ns = resolve_mid(next_date)?;
            if smallest != Unit::Nanosecond || increment != 1 {
                if !instant_within_limits(next_ns) {
                    return Err("Next day out of range");
                }
            }
            let day_len = (next_ns - cur_mid).abs();
            let should_carry = day_len > 0
                && rounded_time.abs() >= day_len
                && (carried || rounded_time != time_ns || rounded_time.abs() > day_len);
            if should_carry {
                cur_date = next_date;
                cur_mid = next_ns;
                carried = true;
                rounded_time = round_to_increment(rounded_time - (sign as i128) * day_len, inc_ns, mode);
                if rounded_time == 0 {
                    if !instant_within_limits(cur_mid) {
                        return Err("ZonedDateTime out of range");
                    }
                    break;
                }
            } else {
                if !instant_within_limits(cur_mid + rounded_time) {
                    return Err("ZonedDateTime out of range");
                }
                break;
            }
        }
        let (y, mo, w, d) = cal_date_until(cal, start_dt.date, cur_date, eff_largest as u8);
        let t = balance_time_duration(rounded_time, Unit::Hour);
        let out = IsoDuration::from_fields([
            y as f64, mo as f64, w as f64, d as f64,
            t.hours, t.minutes, t.seconds, t.milliseconds, t.microseconds, t.nanoseconds,
        ]);
        if !out.is_valid() {
            return Err("Duration out of range");
        }
        return Ok(out);
    }
    let (mut y, mut mo, mut w, mut d) = cal_date_until(cal, start_dt.date, adj_end_date, eff_largest as u8);
    if smallest == Unit::Week && eff_largest < Unit::Week {
        w = d / 7;
        d %= 7;
    }
    let inc = increment as i64;
    let zdt_anchor = |yy: i64, mm: i64, ww: i64, dd: i128| -> Result<i128, &'static str> {
        if yy == 0 && mm == 0 && ww == 0 && dd == 0 {
            return Ok(ns1);
        }
        let date = cal_date_add_raw(cal, start_dt.date, yy, mm, ww, dd, Overflow::Constrain)?;
        let ns = tz.disambiguate(epoch_ns_from_dt(IsoDateTime { date, time: start_dt.time }), "compatible")?;
        if !instant_within_limits(ns) {
            return Err("ZonedDateTime out of range");
        }
        Ok(ns)
    };
    let (ay, amo, aw, ad) = match smallest {
        Unit::Year => {
            let n1 = (y / inc) * inc;
            let n2 = n1 + sign * inc;
            let chosen = pick_rounded_step(ns2, zdt_anchor(n1, 0, 0, 0)?, zdt_anchor(n2, 0, 0, 0)?, n1, n2, inc, mode);
            (chosen, 0, 0, 0)
        }
        Unit::Month => {
            let n1 = (mo / inc) * inc;
            let n2 = n1 + sign * inc;
            let chosen = pick_rounded_step(ns2, zdt_anchor(y, n1, 0, 0)?, zdt_anchor(y, n2, 0, 0)?, n1, n2, inc, mode);
            (y, chosen, 0, 0)
        }
        Unit::Week => {
            let n1 = (w / inc) * inc;
            let n2 = n1 + sign * inc;
            let chosen = pick_rounded_step(ns2, zdt_anchor(y, mo, n1, 0)?, zdt_anchor(y, mo, n2, 0)?, n1, n2, inc, mode);
            (y, mo, chosen, 0)
        }
        Unit::Day => {
            let n1 = (d / inc) * inc;
            let n2 = n1 + sign * inc;
            let chosen = pick_rounded_step(
                ns2,
                zdt_anchor(y, mo, w, n1 as i128)?,
                zdt_anchor(y, mo, w, n2 as i128)?,
                n1,
                n2,
                inc,
                mode,
            );
            (y, mo, w, chosen)
        }
        _ => unreachable!(),
    };
    y = ay; mo = amo; w = aw; d = ad;
    if eff_largest < smallest {
        let final_date = cal_date_add_raw(cal, start_dt.date, y, mo, w, d as i128, Overflow::Constrain)?;
        let (ry, rmo, rw, rd) = cal_date_until(cal, start_dt.date, final_date, eff_largest as u8);
        if smallest == Unit::Week {
            y = ry; mo = rmo; w = rd / 7; d = 0;
        } else {
            y = ry; mo = rmo; w = rw; d = rd;
        }
    }
    let out = IsoDuration::from_fields([y as f64, mo as f64, w as f64, d as f64, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]);
    if !out.is_valid() {
        return Err("Duration out of range");
    }
    Ok(out)
}

/// Rounds and balances `dur` relative to an optional plain `(IsoDateTime, CalendarId)`.
pub fn round_relative_duration(
    dur: IsoDuration,
    rel: Option<(IsoDateTime, CalendarId)>,
    largest: Unit,
    smallest: Unit,
    increment: i128,
    mode: RoundingMode,
) -> Result<IsoDuration, &'static str> {
    let has_cal = dur.years != 0.0 || dur.months != 0.0 || dur.weeks != 0.0;
    let needs_rel = has_cal || largest.is_calendar() || smallest.is_calendar();
    if !needs_rel {
        // Pure day/time rounding (days are fixed 24h when no ZDT/DST).
        let total_ns = dur.day_time_ns_exact().ok_or("Duration out of range")?;
        let inc_ns = smallest.ns().unwrap_or(1) * increment;
        let rounded = round_to_increment(total_ns, inc_ns, mode);
        if rounded.abs() >= MAX_TIME_DURATION_NS {
            return Err("Duration out of range");
        }
        let out = balance_time_duration(rounded, largest);
        if !out.is_valid() {
            return Err("Duration out of range");
        }
        return Ok(out);
    }
    let (start, cal) = rel.ok_or("relativeTo is required for calendar units")?;
    let end = add_cal_date_time(cal, start, dur, Overflow::Constrain)?;
    // Unbalance / rebalance relative to `start`:
    let eff_largest = largest.min(smallest);
    if !eff_largest.is_date() {
        let diff_ns = epoch_ns_from_dt(end) - epoch_ns_from_dt(start);
        let inc_ns = smallest.ns().unwrap() * increment;
        let rounded = round_to_increment(diff_ns, inc_ns, mode);
        if rounded.abs() >= MAX_TIME_DURATION_NS {
            return Err("Duration out of range");
        }
        let out = balance_time_duration(rounded, eff_largest);
        if !out.is_valid() {
            return Err("Duration out of range");
        }
        return Ok(out);
    }
    if !smallest.is_date() {
        let mut time_ns = end.time.total_ns() - start.time.total_ns();
        let mut adj_end_date = end.date;
        if start.date < adj_end_date && time_ns < 0 {
            time_ns += NS_PER_DAY;
            adj_end_date = add_days_to_date(adj_end_date, -1)?;
        } else if start.date > adj_end_date && time_ns > 0 {
            time_ns -= NS_PER_DAY;
            adj_end_date = add_days_to_date(adj_end_date, 1)?;
        }
        let inc_ns = smallest.ns().unwrap() * increment;
        let rounded_time = round_to_increment(time_ns, inc_ns, mode);
        let carry_days = rounded_time / NS_PER_DAY;
        let rem_ns = rounded_time % NS_PER_DAY;
        let final_date = add_days_to_date(adj_end_date, carry_days)?;
        let (y, mo, w, d) = cal_date_until(cal, start.date, final_date, eff_largest as u8);
        let t = balance_time_duration(rem_ns, Unit::Hour);
        let out = IsoDuration::from_fields([
            y as f64, mo as f64, w as f64, d as f64,
            t.hours, t.minutes, t.seconds, t.milliseconds, t.microseconds, t.nanoseconds,
        ]);
        if !out.is_valid() {
            return Err("Duration out of range");
        }
        return Ok(out);
    }
    let end_ns = epoch_ns_from_dt(end);
    let start_ns = epoch_ns_from_dt(start);
    if end_ns == start_ns {
        return Ok(IsoDuration::default());
    }
    let sign: i64 = if end_ns > start_ns { 1 } else { -1 };
    let time_ns = end.time.total_ns() - start.time.total_ns();
    let mut adj_end_date = end.date;
    if sign > 0 && time_ns < 0 {
        adj_end_date = add_days_to_date(adj_end_date, -1)?;
    } else if sign < 0 && time_ns > 0 {
        adj_end_date = add_days_to_date(adj_end_date, 1)?;
    }
    let (mut y, mut mo, mut w, mut d) = cal_date_until(cal, start.date, adj_end_date, eff_largest as u8);
    if smallest == Unit::Week && eff_largest < Unit::Week {
        w = d / 7;
        d %= 7;
    }
    let inc = increment as i64;
    let (anchor_y, anchor_mo, anchor_w, anchor_d) = match smallest {
        Unit::Year => {
            let n1 = (y / inc) * inc;
            let n2 = n1 + sign * inc;
            let d1 = IsoDateTime { date: cal_date_add(cal, start.date, n1, 0, 0, 0, Overflow::Constrain)?, time: start.time };
            let d2 = IsoDateTime { date: cal_date_add(cal, start.date, n2, 0, 0, 0, Overflow::Constrain)?, time: start.time };
            let chosen = pick_rounded_step(end_ns, epoch_ns_from_dt(d1), epoch_ns_from_dt(d2), n1, n2, inc, mode);
            (chosen, 0, 0, 0)
        }
        Unit::Month => {
            let n1 = (mo / inc) * inc;
            let n2 = n1 + sign * inc;
            let d1 = IsoDateTime { date: cal_date_add(cal, start.date, y, n1, 0, 0, Overflow::Constrain)?, time: start.time };
            let d2 = IsoDateTime { date: cal_date_add(cal, start.date, y, n2, 0, 0, Overflow::Constrain)?, time: start.time };
            let chosen = pick_rounded_step(end_ns, epoch_ns_from_dt(d1), epoch_ns_from_dt(d2), n1, n2, inc, mode);
            (y, chosen, 0, 0)
        }
        Unit::Week => {
            let n1 = (w / inc) * inc;
            let n2 = n1 + sign * inc;
            let d1 = IsoDateTime { date: cal_date_add(cal, start.date, y, mo, n1, 0, Overflow::Constrain)?, time: start.time };
            let d2 = IsoDateTime { date: cal_date_add(cal, start.date, y, mo, n2, 0, Overflow::Constrain)?, time: start.time };
            let chosen = pick_rounded_step(end_ns, epoch_ns_from_dt(d1), epoch_ns_from_dt(d2), n1, n2, inc, mode);
            (y, mo, chosen, 0)
        }
        Unit::Day => {
            let n1 = (d / inc) * inc;
            let n2 = n1 + sign * inc;
            let d1 = IsoDateTime { date: cal_date_add(cal, start.date, y, mo, w, n1 as i128, Overflow::Constrain)?, time: start.time };
            let d2 = IsoDateTime { date: cal_date_add(cal, start.date, y, mo, w, n2 as i128, Overflow::Constrain)?, time: start.time };
            let chosen = pick_rounded_step(end_ns, epoch_ns_from_dt(d1), epoch_ns_from_dt(d2), n1, n2, inc, mode);
            (y, mo, w, chosen)
        }
        _ => unreachable!(),
    };
    y = anchor_y;
    mo = anchor_mo;
    w = anchor_w;
    d = anchor_d;
    if eff_largest < smallest {
        let final_date = cal_date_add(cal, start.date, y, mo, w, d as i128, Overflow::Constrain)?;
        let (ry, rmo, rw, rd) = cal_date_until(cal, start.date, final_date, eff_largest as u8);
        if smallest == Unit::Week {
            y = ry;
            mo = rmo;
            w = rd / 7;
            d = 0;
        } else {
            y = ry;
            mo = rmo;
            w = rw;
            d = rd;
        }
    }
    let out = IsoDuration::from_fields([y as f64, mo as f64, w as f64, d as f64, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]);
    if !out.is_valid() {
        return Err("Duration out of range");
    }
    Ok(out)
}

fn pick_rounded_step(
    target_ns: i128,
    ns1: i128,
    ns2: i128,
    n1: i64,
    n2: i64,
    inc: i64,
    mode: RoundingMode,
) -> i64 {
    let span = (ns2 - ns1).abs();
    if span == 0 || target_ns == ns1 {
        return n1;
    }
    let prog = (target_ns - ns1).abs();
    let neg = n2 < n1;
    let q1_even = (n1 / inc).unsigned_abs() % 2 == 0;
    let cmp_half = prog.cmp(&(span - prog));
    let take_n2 = match mode {
        RoundingMode::Trunc => false,
        RoundingMode::Expand => true,
        RoundingMode::Ceil => !neg,
        RoundingMode::Floor => neg,
        RoundingMode::HalfTrunc => cmp_half == std::cmp::Ordering::Greater,
        RoundingMode::HalfExpand => cmp_half != std::cmp::Ordering::Less,
        RoundingMode::HalfCeil => match cmp_half {
            std::cmp::Ordering::Greater => true,
            std::cmp::Ordering::Less => false,
            std::cmp::Ordering::Equal => !neg,
        },
        RoundingMode::HalfFloor => match cmp_half {
            std::cmp::Ordering::Greater => true,
            std::cmp::Ordering::Less => false,
            std::cmp::Ordering::Equal => neg,
        },
        RoundingMode::HalfEven => match cmp_half {
            std::cmp::Ordering::Greater => true,
            std::cmp::Ordering::Less => false,
            std::cmp::Ordering::Equal => !q1_even,
        },
    };
    if take_n2 { n2 } else { n1 }
}

pub use super::rounding_total::{exact_ratio_f64, total_duration};
