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

    /// Choose the step farther from zero. The same ties apply to a fixed
    /// nanosecond interval and to calendar units of unequal lengths.
    fn round_away(self, negative: bool, half: std::cmp::Ordering, odd: bool) -> bool {
        use std::cmp::Ordering;
        match self {
            Self::Trunc => false,
            Self::Expand => true,
            Self::Ceil => !negative,
            Self::Floor => negative,
            _ if half != Ordering::Equal => half == Ordering::Greater,
            Self::HalfTrunc => false,
            Self::HalfExpand => true,
            Self::HalfCeil => !negative,
            Self::HalfFloor => negative,
            Self::HalfEven => odd,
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
    let away = mode.round_away(neg, cmp_half, q % 2 != 0);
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

pub(super) fn checked_duration(duration: IsoDuration) -> Result<IsoDuration, &'static str> {
    if duration.is_valid() { Ok(duration) } else { Err("Duration out of range") }
}

fn round_fixed_duration(
    ns: i128,
    largest: Unit,
    smallest: Unit,
    increment: i128,
    mode: RoundingMode,
) -> Result<IsoDuration, &'static str> {
    let rounded = round_to_increment(ns, smallest.ns().unwrap_or(1) * increment, mode);
    if rounded.abs() >= MAX_TIME_DURATION_NS {
        return Err("Duration out of range");
    }
    checked_duration(balance_time_duration(rounded, largest))
}

fn combine_date_time((years, months, weeks, days): (i64, i64, i64, i64), time_ns: i128) -> IsoDuration {
    IsoDuration {
        years: years as f64,
        months: months as f64,
        weeks: weeks as f64,
        days: days as f64,
        ..balance_time_duration(time_ns, Unit::Hour)
    }
}

// Keep the clock remainder and the calendar difference on the same side of zero.
fn split_date_time(start: IsoDateTime, end: IsoDateTime) -> Result<(IsoDate, i128), &'static str> {
    let time_ns = end.time.total_ns() - start.time.total_ns();
    if start.date < end.date && time_ns < 0 {
        Ok((add_days_to_date(end.date, -1)?, time_ns + NS_PER_DAY))
    } else if start.date > end.date && time_ns > 0 {
        Ok((add_days_to_date(end.date, 1)?, time_ns - NS_PER_DAY))
    } else {
        Ok((end.date, time_ns))
    }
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
        return round_fixed_duration(diff_ns, largest, smallest, increment, mode);
    }
    let (adj_date2, time_ns) = split_date_time(dt1, dt2)?;
    let date = cal_date_until(cal, dt1.date, adj_date2, largest as u8);
    let combined = combine_date_time(date, time_ns);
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
    let dt = tz.local_datetime(zdt_ns);
    let mid_ns = if dur.has_calendar_units() || dur.days != 0.0 {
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

/// Origin for calendar arithmetic. In a repeated hour the local clock alone
/// cannot identify the original instant, so keep both representations.
pub(super) struct CalendarAnchor {
    start: IsoDateTime,
    cal: CalendarId,
    pub(super) ns: i128,
    zone: Option<TimeZone>,
}

impl CalendarAnchor {
    pub(super) fn plain(start: IsoDateTime, cal: CalendarId) -> Self {
        Self { start, cal, ns: epoch_ns_from_dt(start), zone: None }
    }

    pub(super) fn zoned(ns: i128, tz: TimeZone, cal: CalendarId) -> Self {
        let start = tz.local_datetime(ns);
        Self { start, cal, ns, zone: Some(tz) }
    }

    fn date_after(&self, [y, m, w, d]: [i64; 4]) -> Result<IsoDate, &'static str> {
        if self.zone.is_some() {
            cal_date_add_raw(self.cal, self.start.date, y, m, w, d as i128, Overflow::Constrain)
        } else {
            cal_date_add(self.cal, self.start.date, y, m, w, d as i128, Overflow::Constrain)
        }
    }

    fn resolve(&self, date: IsoDate) -> Result<i128, &'static str> {
        let local = epoch_ns_from_dt(IsoDateTime { date, time: self.start.time });
        match self.zone {
            Some(tz) => tz.disambiguate(local, "compatible"),
            None => Ok(local),
        }
    }

    pub(super) fn boundary(&self, delta: [i64; 4]) -> Result<i128, &'static str> {
        if self.zone.is_some() && delta == [0; 4] {
            return Ok(self.ns);
        }
        let ns = self.resolve(self.date_after(delta)?)?;
        if self.zone.is_some() && !instant_within_limits(ns) {
            return Err("ZonedDateTime out of range");
        }
        Ok(ns)
    }

    /// Keep a full-day step on the original side of the endpoint, even
    /// when a time-zone gap changed the wall time reached on the last day.
    pub(super) fn retreat_from(
        &self, mut date: IsoDate, end_ns: i128, sign: i64,
    ) -> Result<(IsoDate, i128), &'static str> {
        while (sign > 0 && date > self.start.date) || (sign < 0 && date < self.start.date) {
            let ns = self.resolve(date)?;
            if (sign > 0 && ns <= end_ns) || (sign < 0 && ns >= end_ns) {
                return Ok((date, ns));
            }
            date = add_days_to_date_raw(date, -(sign as i128))?;
        }
        Ok((self.start.date, self.ns))
    }

    pub(super) fn until(&self, end: IsoDate, largest: Unit) -> [i64; 4] {
        let (y, m, w, d) = cal_date_until(self.cal, self.start.date, end, largest as u8);
        [y, m, w, d]
    }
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
        return round_fixed_duration(ns2 - ns1, eff_largest, smallest, increment, mode);
    }
    if ns1 == ns2 {
        if !smallest.is_date() && (smallest != Unit::Nanosecond || increment != 1) {
            let d = tz.local_datetime(ns1);
            let next_d = add_days_to_date_raw(d.date, 1)?;
            let next_ns = tz.disambiguate(epoch_ns_from_dt(IsoDateTime { date: next_d, time: d.time }), "compatible")?;
            if !instant_within_limits(next_ns) {
                return Err("Next day out of range");
            }
        }
        return Ok(IsoDuration::default());
    }
    let anchor = CalendarAnchor::zoned(ns1, tz, cal);
    let start_dt = anchor.start;
    let end_dt = tz.local_datetime(ns2);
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
    let (mut adj_end_date, mut mid_ns) = anchor.retreat_from(adj_end_date, ns2, sign)?;
    if adj_end_date != end_dt.date {
        loop {
            let next_d = add_days_to_date_raw(adj_end_date, sign as i128)?;
            let next_m = anchor.resolve(next_d)?;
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
            let next_ns = anchor.resolve(next_date)?;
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
        let date = cal_date_until(cal, start_dt.date, cur_date, eff_largest as u8);
        return checked_duration(combine_date_time(date, rounded_time));
    }
    round_calendar_units(
        &anchor, adj_end_date, ns2, eff_largest, smallest, increment as i64, mode,
    )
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
    let has_cal = dur.has_calendar_units();
    let needs_rel = has_cal || largest.is_calendar() || smallest.is_calendar();
    if !needs_rel {
        // Pure day/time rounding (days are fixed 24h when no ZDT/DST).
        let total_ns = dur.day_time_ns_exact().ok_or("Duration out of range")?;
        return round_fixed_duration(total_ns, largest, smallest, increment, mode);
    }
    let (start, cal) = rel.ok_or("relativeTo is required for calendar units")?;
    let end = add_cal_date_time(cal, start, dur, Overflow::Constrain)?;
    // Unbalance / rebalance relative to `start`:
    let eff_largest = largest.min(smallest);
    if !eff_largest.is_date() {
        let diff_ns = epoch_ns_from_dt(end) - epoch_ns_from_dt(start);
        return round_fixed_duration(diff_ns, eff_largest, smallest, increment, mode);
    }
    let (adj_end_date, time_ns) = split_date_time(start, end)?;
    if !smallest.is_date() {
        let inc_ns = smallest.ns().unwrap() * increment;
        let rounded_time = round_to_increment(time_ns, inc_ns, mode);
        let carry_days = rounded_time / NS_PER_DAY;
        let rem_ns = rounded_time % NS_PER_DAY;
        let final_date = add_days_to_date(adj_end_date, carry_days)?;
        let date = cal_date_until(cal, start.date, final_date, eff_largest as u8);
        return checked_duration(combine_date_time(date, rem_ns));
    }
    let end_ns = epoch_ns_from_dt(end);
    let anchor = CalendarAnchor::plain(start, cal);
    if end_ns == anchor.ns {
        return Ok(IsoDuration::default());
    }
    round_calendar_units(
        &anchor, adj_end_date, end_ns, eff_largest, smallest, increment as i64, mode,
    )
}

/// Round at the two adjacent calendar boundaries, then rebalance any carry.
/// Zoned boundaries keep the start's wall time and resolve to actual instants.
fn round_calendar_units(
    anchor: &CalendarAnchor,
    end_date: IsoDate,
    end_ns: i128,
    largest: Unit,
    smallest: Unit,
    increment: i64,
    mode: RoundingMode,
) -> Result<IsoDuration, &'static str> {
    let [years, months, mut weeks, days] = anchor.until(end_date, largest);
    if smallest == Unit::Week && largest < Unit::Week {
        weeks = days / 7;
    }

    // Unit discriminants use the same order as IsoDuration::fields.
    let index = smallest as usize;
    let mut fields = [years, months, weeks, days];
    fields[index + 1..].fill(0);
    let near = (fields[index] / increment) * increment;
    let far = if end_ns > anchor.ns { near + increment } else { near - increment };
    let boundary = |step: i64| {
        let mut delta = fields;
        delta[index] = step;
        anchor.boundary(delta)
    };
    fields[index] = pick_rounded_step(end_ns, boundary(near)?, boundary(far)?, near, far, increment, mode);
    if largest < smallest {
        let final_date = anchor.date_after(fields)?;
        let [y, mo, w, d] = anchor.until(final_date, largest);
        fields = if smallest == Unit::Week { [y, mo, d / 7, 0] } else { [y, mo, w, d] };
    }
    let [years, months, weeks, days] = fields;
    checked_duration(IsoDuration {
        years: years as f64,
        months: months as f64,
        weeks: weeks as f64,
        days: days as f64,
        ..IsoDuration::default()
    })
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
    let cmp_half = prog.cmp(&(span - prog));
    let take_n2 = mode.round_away(neg, cmp_half, (n1 / inc) % 2 != 0);
    if take_n2 { n2 } else { n1 }
}

pub use super::rounding_total::{exact_ratio_f64, total_duration};
