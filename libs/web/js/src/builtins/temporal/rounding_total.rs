//! `Temporal.Duration.prototype.total` calendar/zoned span computation and exact IEEE-754 ratio rounding.

use super::calendars::{add_cal_date_time, cal_date_add, cal_date_add_raw, cal_date_until, CalendarId};
use super::iso::{
    add_days_to_date_raw, dt_from_epoch_ns, epoch_ns_from_dt, instant_within_limits,
    iso_dt_within_limits, IsoDate, IsoDateTime, IsoDuration, IsoTime, Overflow, TimeZone,
};
use super::rounding::{add_zdt_duration, Unit};

/// `Duration.prototype.total({ unit, relativeTo })`
pub fn total_duration(
    dur: IsoDuration,
    unit: Unit,
    rel: Option<super::options::RelativeTo>,
) -> Result<f64, &'static str> {
    use super::options::RelativeTo;
    let has_cal = dur.years != 0.0 || dur.months != 0.0 || dur.weeks != 0.0;
    if dur.sign() == 0 {
        if (has_cal || unit.is_calendar()) && rel.is_none() {
            return Err("relativeTo is required for calendar units");
        }
        if let Some(RelativeTo::Zoned(zdt_ns, tz, cal)) = rel {
            if unit.is_date() {
                let start = dt_from_epoch_ns(zdt_ns + tz.offset_ns_at(zdt_ns) as i128);
                let (dy, dm, dw, dd) = match unit {
                    Unit::Year => (1, 0, 0, 0),
                    Unit::Month => (0, 1, 0, 0),
                    Unit::Week => (0, 0, 1, 0),
                    Unit::Day => (0, 0, 0, 1),
                    _ => (0, 0, 0, 0),
                };
                let next_d = cal_date_add_raw(cal, start.date, dy, dm, dw, dd, Overflow::Constrain)?;
                let next_ns = tz.disambiguate(epoch_ns_from_dt(IsoDateTime { date: next_d, time: start.time }), "compatible")?;
                if !instant_within_limits(next_ns) {
                    return Err("ZonedDateTime out of range");
                }
            }
        }
        return Ok(0.0);
    }
    match rel {
        Some(RelativeTo::Zoned(zdt_ns, tz, cal)) => {
            let end_ns = add_zdt_duration(zdt_ns, tz, cal, dur, Overflow::Constrain)?;
            if !unit.is_date() {
                return Ok(exact_ratio_f64(end_ns - zdt_ns, unit.ns().unwrap()));
            }
            total_zdt_calendar_span(zdt_ns, end_ns, tz, cal, unit)
        }
        Some(RelativeTo::Plain(date, cal)) => {
            let start = IsoDateTime { date, time: IsoTime::default() };
            if !iso_dt_within_limits(start) {
                return Err("relativeTo out of range");
            }
            if !has_cal && !unit.is_calendar() {
                let total_ns = dur.day_time_ns_exact().ok_or("Duration out of range")?;
                return Ok(exact_ratio_f64(total_ns, unit.ns().unwrap()));
            }
            let end = add_cal_date_time(cal, start, dur, Overflow::Constrain)?;
            if !unit.is_calendar() {
                return Ok(exact_ratio_f64(epoch_ns_from_dt(end) - epoch_ns_from_dt(start), unit.ns().unwrap()));
            }
            total_calendar_span(cal, start, end, unit)
        }
        None => {
            if has_cal || unit.is_calendar() {
                return Err("relativeTo is required for calendar units");
            }
            let total_ns = dur.day_time_ns_exact().ok_or("Duration out of range")?;
            Ok(exact_ratio_f64(total_ns, unit.ns().unwrap()))
        }
    }
}

fn total_zdt_calendar_span(
    start_ns: i128,
    end_ns: i128,
    tz: TimeZone,
    cal: CalendarId,
    unit: Unit,
) -> Result<f64, &'static str> {
    if end_ns == start_ns {
        return Ok(0.0);
    }
    let sign: i64 = if end_ns > start_ns { 1 } else { -1 };
    let start = dt_from_epoch_ns(start_ns + tz.offset_ns_at(start_ns) as i128);
    let end = dt_from_epoch_ns(end_ns + tz.offset_ns_at(end_ns) as i128);
    let mut adj_end_date = end.date;
    let resolve_mid = |d: IsoDate| -> Result<i128, &'static str> {
        if d == start.date {
            Ok(start_ns)
        } else {
            tz.disambiguate(epoch_ns_from_dt(IsoDateTime { date: d, time: start.time }), "compatible")
        }
    };
    let mut mid_ns = if (sign > 0 && adj_end_date <= start.date) || (sign < 0 && adj_end_date >= start.date) {
        adj_end_date = start.date;
        start_ns
    } else {
        resolve_mid(adj_end_date)?
    };
    while (sign > 0 && mid_ns > end_ns) || (sign < 0 && mid_ns < end_ns) {
        if adj_end_date == start.date {
            break;
        }
        adj_end_date = add_days_to_date_raw(adj_end_date, -(sign as i128))?;
        mid_ns = resolve_mid(adj_end_date)?;
    }
    let (y, mo, w, d) = cal_date_until(cal, start.date, adj_end_date, unit as u8);
    let anchor = |yy: i64, mm: i64, ww: i64, dd: i128| -> Result<i128, &'static str> {
        if yy == 0 && mm == 0 && ww == 0 && dd == 0 {
            return Ok(start_ns);
        }
        let dt_d = cal_date_add_raw(cal, start.date, yy, mm, ww, dd, Overflow::Constrain)?;
        let ns = tz.disambiguate(epoch_ns_from_dt(IsoDateTime { date: dt_d, time: start.time }), "compatible")?;
        if !instant_within_limits(ns) {
            return Err("ZonedDateTime out of range");
        }
        Ok(ns)
    };
    let (whole, ns1, ns2) = match unit {
        Unit::Year => (y, anchor(y, 0, 0, 0)?, anchor(y + sign, 0, 0, 0)?),
        Unit::Month => (mo, anchor(0, mo, 0, 0)?, anchor(0, mo + sign, 0, 0)?),
        Unit::Week => (w, anchor(0, 0, w, 0)?, anchor(0, 0, w + sign, 0)?),
        Unit::Day => (d, anchor(0, 0, 0, d as i128)?, anchor(0, 0, 0, (d + sign) as i128)?),
        _ => unreachable!(),
    };
    let span = (ns2 - ns1).abs();
    if span == 0 {
        return Ok(whole as f64);
    }
    let prog = (end_ns - ns1).abs();
    let num = (whole as i128) * span + (sign as i128) * prog;
    Ok(exact_ratio_f64(num, span))
}

fn total_calendar_span(
    cal: CalendarId,
    start: IsoDateTime,
    end: IsoDateTime,
    unit: Unit,
) -> Result<f64, &'static str> {
    let start_ns = epoch_ns_from_dt(start);
    let end_ns = epoch_ns_from_dt(end);
    if end_ns == start_ns {
        return Ok(0.0);
    }
    let sign: i64 = if end_ns > start_ns { 1 } else { -1 };
    let time_ns = end.time.total_ns() - start.time.total_ns();
    let mut adj_end_date = end.date;
    if sign > 0 && time_ns < 0 {
        adj_end_date = add_days_to_date_raw(adj_end_date, -1)?;
    } else if sign < 0 && time_ns > 0 {
        adj_end_date = add_days_to_date_raw(adj_end_date, 1)?;
    }
    let (y, mo, w, _) = cal_date_until(cal, start.date, adj_end_date, unit as u8);
    let anchor = |yy: i64, mm: i64, ww: i64| -> Result<i128, &'static str> {
        let d = cal_date_add(cal, start.date, yy, mm, ww, 0, Overflow::Constrain)?;
        Ok(epoch_ns_from_dt(IsoDateTime { date: d, time: start.time }))
    };
    let (whole, ns1, ns2) = match unit {
        Unit::Year => (y, anchor(y, 0, 0)?, anchor(y + sign, 0, 0)?),
        Unit::Month => (mo, anchor(0, mo, 0)?, anchor(0, mo + sign, 0)?),
        Unit::Week => (w, anchor(0, 0, w)?, anchor(0, 0, w + sign)?),
        _ => unreachable!(),
    };
    let span = (ns2 - ns1).abs();
    if span == 0 {
        return Ok(whole as f64);
    }
    let prog = (end_ns - ns1).abs();
    let num = (whole as i128) * span + (sign as i128) * prog;
    Ok(exact_ratio_f64(num, span))
}

/// Exact single-rounded IEEE-754 `f64` (round-to-nearest-even) of `num / den` (`den > 0`).
pub fn exact_ratio_f64(num: i128, den: i128) -> f64 {
    debug_assert!(den > 0);
    if num == 0 {
        return 0.0;
    }
    let neg = num < 0;
    let n = num.unsigned_abs();
    let d = den.unsigned_abs();
    let (mut sig, mut exp): (u128, i32);
    if n >= d {
        let q = n / d;
        let rem = n % d;
        let bits = 128 - q.leading_zeros();
        if bits > 53 {
            let shift = bits - 53;
            exp = bits as i32 - 1;
            sig = q >> shift;
            let mask = (1u128 << shift) - 1;
            let lost = q & mask;
            let half = 1u128 << (shift - 1);
            let gt_half = lost > half || (lost == half && rem > 0);
            let eq_half = lost == half && rem == 0;
            if gt_half || (eq_half && (sig & 1) == 1) {
                sig += 1;
            }
        } else {
            let need = 53 - bits;
            exp = bits as i32 - 1;
            sig = q;
            let mut r = rem;
            for _ in 0..need {
                sig <<= 1;
                let dr = d - r;
                if r >= dr {
                    sig |= 1;
                    r -= dr;
                } else {
                    r <<= 1;
                }
            }
            let dr = d - r;
            match r.cmp(&dr) {
                std::cmp::Ordering::Greater => sig += 1,
                std::cmp::Ordering::Equal if (sig & 1) == 1 => sig += 1,
                _ => {}
            }
        }
    } else {
        exp = -1;
        let mut r = n;
        while r < d - r {
            r <<= 1;
            exp -= 1;
        }
        r -= d - r;
        sig = 1;
        for _ in 0..52 {
            sig <<= 1;
            let dr = d - r;
            if r >= dr {
                sig |= 1;
                r -= dr;
            } else {
                r <<= 1;
            }
        }
        let dr = d - r;
        match r.cmp(&dr) {
            std::cmp::Ordering::Greater => sig += 1,
            std::cmp::Ordering::Equal if (sig & 1) == 1 => sig += 1,
            _ => {}
        }
    }
    if sig == (1u128 << 53) {
        sig >>= 1;
        exp += 1;
    }
    let sign_bit = if neg { 1u64 << 63 } else { 0 };
    let biased = (1023i32 + exp) as u64;
    let mant = (sig as u64) & ((1u64 << 52) - 1);
    f64::from_bits(sign_bit | (biased << 52) | mant)
}
