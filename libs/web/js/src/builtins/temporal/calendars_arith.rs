//! Calendar date arithmetic (`CalendarDateAdd`, `CalendarDateUntil`, `AddDateTime`)
//! for all 16 ECMA-402 / TC39 Temporal calendars.

use super::calendars::{cal_ymd_to_iso, iso_to_cal, resolve_month_for_year, year_layout, CalendarId};
use super::iso::{
    add_days_to_date_raw, add_iso_date, add_iso_date_raw, difference_iso_date,
    epoch_days_from_ymd, iso_date_within_limits, iso_dt_within_limits, shift_iso_months, IsoDate, IsoDateTime,
    IsoDuration, IsoTime, Overflow, NS_PER_DAY,
};

/// `CalendarDateAdd(cal, iso, years, months, weeks, days, overflow)`.
pub fn cal_date_add_raw(
    cal: CalendarId,
    iso: IsoDate,
    years: i64,
    months: i64,
    weeks: i64,
    days: i128,
    overflow: Overflow,
) -> Result<IsoDate, &'static str> {
    if cal == CalendarId::Iso8601 {
        return add_iso_date_raw(iso, years, months, weeks, days, overflow);
    }
    let extra_days = (weeks as i128)
        .checked_mul(7)
        .and_then(|w| w.checked_add(days))
        .ok_or("Date out of range")?;
    if years == 0 && months == 0 {
        return add_days_to_date_raw(iso, extra_days);
    }
    if cal.is_gregorian_like() {
        return add_iso_date_raw(iso, years, months, weeks, days, overflow);
    }
    let c = iso_to_cal(cal, iso);
    let y = (c.year as i64).checked_add(years).ok_or("Date out of range")?;
    // Step 1: resolve month after adding `years` (preserving monthCode, constraining leap month if absent).
    let (mut layout, mut ord) = resolve_month_for_year(cal, y, None, Some((c.month_num, c.is_leap_month)), overflow)?;
    // Step 2: advance `months` ordinally across calendar years!
    if months != 0 {
        let (shifted_year, shifted_month) = shift_cal_ym(cal, y, ord, months)?;
        if shifted_year != y {
            layout = year_layout(cal, shifted_year);
        }
        ord = shifted_month;
    }
    let mid = cal_ymd_to_iso(&layout, ord, c.day as i64, overflow)?;
    add_days_to_date_raw(mid, extra_days)
}

pub fn cal_date_add(
    cal: CalendarId,
    iso: IsoDate,
    years: i64,
    months: i64,
    weeks: i64,
    days: i128,
    overflow: Overflow,
) -> Result<IsoDate, &'static str> {
    if cal == CalendarId::Iso8601 {
        return add_iso_date(iso, years, months, weeks, days, overflow);
    }
    let out = cal_date_add_raw(cal, iso, years, months, weeks, days, overflow)?;
    if !iso_date_within_limits(out) {
        return Err("Calendar date out of range");
    }
    Ok(out)
}

/// Shifts `(year, ordinal_month)` by `delta_months` across calendar years in `cal`.
fn shift_cal_ym(cal: CalendarId, mut y: i64, ord: u8, delta_months: i64) -> Result<(i64, u8), &'static str> {
    if delta_months == 0 {
        return Ok((y, ord));
    }
    let mut m_rem = delta_months;
    let mut cur_ord = ord as i64;
    if m_rem > 0 {
        let mut layout = year_layout(cal, y);
        while cur_ord + m_rem > layout.months_in_year as i64 {
            m_rem -= layout.months_in_year as i64 - cur_ord + 1;
            y += 1;
            if y > 1_000_000 {
                return Err("Date out of range");
            }
            cur_ord = 1;
            layout = year_layout(cal, y);
        }
        Ok((y, (cur_ord + m_rem) as u8))
    } else {
        while cur_ord + m_rem < 1 {
            m_rem += cur_ord;
            y -= 1;
            if y < -1_000_000 {
                return Err("Date out of range");
            }
            let layout = year_layout(cal, y);
            cur_ord = layout.months_in_year as i64;
        }
        Ok((y, (cur_ord + m_rem) as u8))
    }
}

/// `CalendarDateUntil(cal, d1, d2, largest_unit)` (`0=Year, 1=Month, 2=Week, 3=Day`).
/// Implements exact TC39 unclamped year/month comparison with leap-month constraining
/// so subtracting across leap/common years never overshoots or produces mixed signs.
pub fn cal_date_until(cal: CalendarId, d1: IsoDate, d2: IsoDate, largest: u8) -> (i64, i64, i64, i64) {
    if cal == CalendarId::Iso8601 || largest >= 2 || d1 == d2 {
        return difference_iso_date(d1, d2, largest);
    }
    let sign: i64 = if d1 < d2 { 1 } else { -1 };
    let c1 = iso_to_cal(cal, d1);
    let c2 = iso_to_cal(cal, d2);
    let mc1_key = (c1.month_num, c1.is_leap_month);
    let mc2_key = (c2.month_num, c2.is_leap_month);
    let mut years = 0i64;
    if largest == 0 {
        years = c2.year as i64 - c1.year as i64;
        let target_y = c1.year as i64 + years;
        let target_layout = year_layout(cal, target_y);
        // If `c1` is in a leap month absent in `target_y`, `CalendarDateAdd` constrains it
        // forward in Hebrew (`M05L -> M06`) and backward in Chinese/Dangi (`MxxL -> Mxx`).
        // Only apply the constrained month in the direction that can cause overshoot;
        // in the opposite direction keep the leap month so `MxxL -> Mxx` counts 12mo, not 1y.
        let eff_mc1 = if mc1_key.1 && target_layout.ordinal_of_month_code(mc1_key.0, true).is_none() {
            if cal == CalendarId::Hebrew && sign > 0 {
                (6, false)
            } else if cal != CalendarId::Hebrew && sign < 0 {
                (mc1_key.0, false)
            } else {
                mc1_key
            }
        } else {
            mc1_key
        };
        let cmp = (target_y, eff_mc1, c1.day).cmp(&(c2.year as i64, mc2_key, c2.day));
        if (sign > 0 && cmp == std::cmp::Ordering::Greater)
            || (sign < 0 && cmp == std::cmp::Ordering::Less)
        {
            years -= sign;
        }
    }
    // Determine `(base_y, base_ord)` after adding `years` (constraining leap month if absent in target year).
    let base_y = c1.year as i64 + years;
    let base_ord = resolve_month_for_year(cal, base_y, None, Some(mc1_key), Overflow::Constrain).map_or(1, |(_, ord)| ord);
    // Estimate remaining ordinal months between `(base_y, base_ord)` and `(c2.year, c2.month)`.
    let mut months = (c2.year as i64 - base_y) * 12 + (c2.month as i64 - base_ord as i64);
    let overshoots_month = |m_delta: i64| -> bool {
        let Ok((ty, to)) = shift_cal_ym(cal, base_y, base_ord, m_delta) else {
            return true;
        };
        let cmp = (ty, to, c1.day).cmp(&(c2.year as i64, c2.month, c2.day));
        (sign > 0 && cmp == std::cmp::Ordering::Greater)
            || (sign < 0 && cmp == std::cmp::Ordering::Less)
    };
    while months != 0 && overshoots_month(months) {
        months -= sign;
    }
    while !overshoots_month(months + sign) {
        months += sign;
    }
    let mid = cal_date_add_raw(cal, d1, years, months, 0, 0, Overflow::Constrain).unwrap_or(d1);
    let days = epoch_days_from_ymd(d2.year as i64, d2.month as i64, d2.day as i64)
        - epoch_days_from_ymd(mid.year as i64, mid.month as i64, mid.day as i64);
    (years, months, 0, days)
}

/// `AddDateTime(date, time, cal, dur, overflow)`.
pub fn add_cal_date_time(
    cal: CalendarId,
    dt: IsoDateTime,
    dur: IsoDuration,
    overflow: Overflow,
) -> Result<IsoDateTime, &'static str> {
    let time_ns = dur.time_ns_exact().ok_or("Duration out of range")?;
    let total_ns = dt.time.total_ns() + time_ns;
    let extra_days = total_ns.div_euclid(NS_PER_DAY);
    let rem_ns = total_ns.rem_euclid(NS_PER_DAY);
    let time = IsoTime::from_ns_of_day(rem_ns);
    let total_days = (dur.days as i128) + extra_days;
    let years = dur.years as i64;
    let months = dur.months as i64;
    // Check limits after combining date and time, so that boundary instants
    // such as -271821-04-19T00:00:00.000000001 remain valid.
    let date = if cal.is_gregorian_like() {
        let shifted = shift_iso_months(dt.date, years, months, overflow, "Date out of range")?;
        add_days_to_date_raw(shifted, (dur.weeks as i128) * 7 + total_days)
            .map_err(|_| "DateTime out of range")?
    } else {
        cal_date_add_raw(cal, dt.date, years, months, dur.weeks as i64, total_days, overflow)?
    };
    let out = IsoDateTime { date, time };
    if !iso_dt_within_limits(out) {
        return Err("DateTime out of range");
    }
    Ok(out)
}
