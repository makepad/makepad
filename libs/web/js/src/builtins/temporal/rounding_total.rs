//! `Temporal.Duration.prototype.total` calendar/zoned span computation and exact IEEE-754 ratio rounding.

use super::calendars::add_cal_date_time;
use super::iso::{
    add_days_to_date_raw, epoch_ns_from_dt, iso_dt_within_limits,
    IsoDate, IsoDateTime, IsoDuration, IsoTime, Overflow,
};
use super::rounding::{add_zdt_duration, CalendarAnchor, Unit};

/// `Duration.prototype.total({ unit, relativeTo })`
pub fn total_duration(
    dur: IsoDuration,
    unit: Unit,
    rel: Option<super::options::RelativeTo>,
) -> Result<f64, &'static str> {
    use super::options::RelativeTo;
    let has_cal = dur.has_calendar_units();
    if (has_cal || unit.is_calendar()) && rel.is_none() {
        return Err("relativeTo is required for calendar units");
    }
    if dur.sign() == 0 {
        if let Some(RelativeTo::Zoned(zdt_ns, tz, cal)) = rel {
            if unit.is_date() {
                let mut delta = [0; 4];
                delta[unit as usize] = 1;
                CalendarAnchor::zoned(zdt_ns, tz, cal).boundary(delta)?;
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
            let anchor = CalendarAnchor::zoned(zdt_ns, tz, cal);
            let end = tz.local_datetime(end_ns);
            let sign = (end_ns - zdt_ns).signum() as i64;
            let (date, _) = anchor.retreat_from(end.date, end_ns, sign)?;
            total_calendar_span(&anchor, date, end_ns, unit, sign)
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
            let anchor = CalendarAnchor::plain(start, cal);
            let end_ns = epoch_ns_from_dt(end);
            let sign = (end_ns - anchor.ns).signum() as i64;
            // Plain relative dates always start at midnight.
            let date = if sign < 0 && end.time > start.time {
                add_days_to_date_raw(end.date, 1)?
            } else {
                end.date
            };
            total_calendar_span(&anchor, date, end_ns, unit, sign)
        }
        None => {
            let total_ns = dur.day_time_ns_exact().ok_or("Duration out of range")?;
            Ok(exact_ratio_f64(total_ns, unit.ns().unwrap()))
        }
    }
}

/// Interpolate between adjacent boundaries without rounding the whole
/// and fractional parts separately.
fn total_calendar_span(
    anchor: &CalendarAnchor,
    end_date: IsoDate,
    end_ns: i128,
    unit: Unit,
    sign: i64,
) -> Result<f64, &'static str> {
    if sign == 0 {
        return Ok(0.0);
    }
    let index = unit as usize;
    let whole = anchor.until(end_date, unit)[index];
    let boundary = |count| {
        let mut delta = [0; 4];
        delta[index] = count;
        anchor.boundary(delta)
    };
    let ns1 = boundary(whole)?;
    let ns2 = boundary(whole + sign)?;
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
    // When both integers fit exactly, the division is the only rounding step.
    if n <= 1 << 53 && d <= 1 << 53 {
        return num as f64 / den as f64;
    }
    let (mut sig, mut rem, mut exp) = if n >= d {
        let whole = n / d;
        (whole, n % d, 127 - whole.leading_zeros() as i32)
    } else {
        // Shift until the first significant bit of the fraction.
        let mut rem = n;
        let mut exp = -1;
        while rem < d - rem {
            rem <<= 1;
            exp -= 1;
        }
        (1, rem - (d - rem), exp)
    };
    let round_up = if exp > 52 {
        let shift = exp - 52;
        let half = 1u128 << (shift - 1);
        let lost = sig & ((1u128 << shift) - 1);
        sig >>= shift;
        lost > half || (lost == half && (rem > 0 || sig & 1 == 1))
    } else {
        // Fill the low bits in one division when the scaled remainder fits.
        let bits = (52 - exp.max(0)) as u32;
        if rem.leading_zeros() >= bits {
            let scaled = rem << bits;
            sig = (sig << bits) | (scaled / d);
            rem = scaled % d;
        } else {
            // The significand fits in 53 bits even for a full-width divisor.
            let mut fraction = sig as u64;
            for _ in 0..bits {
                let gap = d - rem;
                fraction = (fraction << 1) | u64::from(rem >= gap);
                rem = if rem >= gap { rem - gap } else { rem << 1 };
            }
            sig = u128::from(fraction);
        }
        rem > d - rem || (rem == d - rem && sig & 1 == 1)
    };
    if round_up {
        sig += 1;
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

#[cfg(test)]
mod tests {
    use super::exact_ratio_f64;

    #[test]
    fn exact_ratio_rounds_once_across_the_i128_range() {
        let unit = 1i128 << 100;
        let half = unit >> 53;
        for (num, den, expected) in [
            (i128::MIN, 1, i128::MIN as f64),
            (1, i128::MAX, 2.0f64.powi(-127)),
            (unit + half, unit, 1.0),
            (unit + half + 1, unit, 1.0 + f64::EPSILON),
            (unit + 3 * half, unit, 1.0 + 2.0 * f64::EPSILON),
            (2 * unit - 1, unit, 2.0),
        ] {
            assert_eq!(exact_ratio_f64(num, den), expected, "{num} / {den}");
            if let Some(negative) = num.checked_neg() {
                assert_eq!(exact_ratio_f64(negative, den), -expected);
            }
        }
    }
}
