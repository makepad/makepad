//! `Temporal.PlainYearMonth` and `Temporal.PlainMonthDay`.

use super::super::arg;
use super::calendars::{
    cal_date_add, cal_date_from_fields, cal_date_until, cal_md_from_fields, cal_ym_from_fields,
    format_cal_annotation, iso_to_cal, CalendarId,
};
use super::iso::*;
use super::options::*;
use super::parse::*;
use super::rounding::*;
use super::{
    alloc_temporal, alloc_temporal_default, define_temporal_type, get_temporal, value_of_throw,
    TemporalObj, PROTO_DURATION, PROTO_PLAIN_DATE, PROTO_PLAIN_MONTH_DAY, PROTO_PLAIN_YEAR_MONTH,
};
use crate::error::JsResult;
use crate::value::{JsValue, ObjId};
use crate::vm::{JsContext, Vm};

// ---- PlainYearMonth ----

fn require_ym(cx: &mut JsContext<'_>, this: JsValue) -> JsResult<(IsoDate, CalendarId)> {
    match get_temporal(cx.vm, this) {
        Some(TemporalObj::PlainYearMonth { date, cal }) => Ok((*date, *cal)),
        _ => Err(cx.vm.type_error("Incompatible Temporal.PlainYearMonth receiver")),
    }
}

fn to_temporal_ym(cx: &mut JsContext<'_>, v: JsValue, opts_v: JsValue) -> JsResult<(IsoDate, CalendarId)> {
    if let Some(&TemporalObj::PlainYearMonth { date, cal }) = get_temporal(cx.vm, v) {
        let opts = get_options_obj(cx, opts_v)?;
        let _ = get_overflow_option(cx, opts)?;
        return Ok((date, cal));
    }
    if v.is_string() {
        let s = cx.to_string(v)?;
        let pair = parse_iso_plain_year_month(&s).map_err(|e| cx.vm.range_error(e))?;
        let opts = get_options_obj(cx, opts_v)?;
        let _ = get_overflow_option(cx, opts)?;
        return Ok(pair);
    }
    if !v.is_object() {
        return Err(cx.vm.type_error("Temporal.PlainYearMonth expects an object or string"));
    }
    // Alphabetical read order: calendar, [era, eraYear], month, monthCode, year
    let cal_v = cx.get_named(v, "calendar")?;
    let cal = if cal_v.is_undefined() { CalendarId::Iso8601 } else { to_calendar_id(cx, cal_v)? };
    let (era, era_year) = if cal.has_eras() {
        let era_v = cx.get_named(v, "era")?;
        let e = if era_v.is_undefined() { None } else { Some(to_era_prop(cx, era_v)?) };
        let ey_v = cx.get_named(v, "eraYear")?;
        let ey = if ey_v.is_undefined() { None } else { Some(to_int_trunc(cx, ey_v)?) };
        (e, ey)
    } else {
        (None, None)
    };
    let month_v = cx.get_named(v, "month")?;
    let m_num = if month_v.is_undefined() { None } else { Some(to_pos_int_trunc(cx, month_v)?) };
    let mc_v = cx.get_named(v, "monthCode")?;
    let m_code = if mc_v.is_undefined() { None } else { Some(parse_month_code_prop(cx, mc_v)?) };
    let year_v = cx.get_named(v, "year")?;
    let year = if year_v.is_undefined() { None } else { Some(to_int_trunc(cx, year_v)?) };
    let opts = get_options_obj(cx, opts_v)?;
    let overflow = get_overflow_option(cx, opts)?;
    let regulated = cal_ym_from_fields(cal, year, era.as_deref(), era_year, m_num, m_code.as_deref(), overflow)
        .map_err(|e| cal_field_err(cx, e))?;
    if !iso_ym_within_limits(regulated.year, regulated.month) {
        return Err(cx.vm.range_error("PlainYearMonth out of range"));
    }
    Ok((regulated, cal))
}

fn ym_ctor(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let nt = cx.vm.native_new_target;
    if nt.is_undefined() {
        return Err(cx.vm.type_error("Temporal.PlainYearMonth requires 'new'"));
    }
    let y = to_int_trunc(cx, arg(args, 0))?;
    let m = to_int_trunc(cx, arg(args, 1))?;
    let cal = require_calendar_ctor_arg(cx, arg(args, 2))?;
    let ref_day_v = arg(args, 3);
    let ref_day = if ref_day_v.is_undefined() { 1 } else { to_int_trunc(cx, ref_day_v)? };
    let d = regulate_iso_date(y, m, ref_day, Overflow::Reject).map_err(|e| cx.vm.range_error(e))?;
    if !iso_ym_within_limits(d.year, d.month) {
        return Err(cx.vm.range_error("PlainYearMonth out of range"));
    }
    alloc_temporal(cx, PROTO_PLAIN_YEAR_MONTH, nt, TemporalObj::PlainYearMonth { date: d, cal })
}

fn ym_from(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (date, cal) = to_temporal_ym(cx, arg(args, 0), arg(args, 1))?;
    Ok(alloc_temporal_default(cx.vm, PROTO_PLAIN_YEAR_MONTH, TemporalObj::PlainYearMonth { date, cal }))
}

fn ym_compare(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (a, _) = to_temporal_ym(cx, arg(args, 0), JsValue::UNDEFINED)?;
    let (b, _) = to_temporal_ym(cx, arg(args, 1), JsValue::UNDEFINED)?;
    Ok(JsValue::from_i32(match a.cmp(&b) {
        std::cmp::Ordering::Less => -1,
        std::cmp::Ordering::Equal => 0,
        std::cmp::Ordering::Greater => 1,
    }))
}

fn ym_add_sub(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue], negate: bool) -> JsResult<JsValue> {
    let (ym, cal) = require_ym(cx, this)?;
    let mut dur = super::duration::to_temporal_duration(cx, arg(args, 0))?;
    if negate {
        dur = dur.negated();
    }
    let opts = get_options_obj(cx, arg(args, 1))?;
    let overflow = get_overflow_option(cx, opts)?;
    if dur.weeks != 0.0
        || dur.days != 0.0
        || dur.hours != 0.0
        || dur.minutes != 0.0
        || dur.seconds != 0.0
        || dur.milliseconds != 0.0
        || dur.microseconds != 0.0
        || dur.nanoseconds != 0.0
    {
        return Err(cx.vm.range_error("PlainYearMonth does not support units smaller than months"));
    }
    let out_ym = if cal.is_gregorian_like() {
        let start_d = IsoDate { year: ym.year, month: ym.month, day: 1 };
        if !iso_date_within_limits(start_d) {
            return Err(cx.vm.range_error("PlainYearMonth out of range"));
        }
        let y = (ym.year as i64)
            .checked_add(dur.years as i64)
            .ok_or_else(|| cx.vm.range_error("PlainYearMonth out of range"))?;
        let m = (ym.month as i64)
            .checked_add(dur.months as i64)
            .ok_or_else(|| cx.vm.range_error("PlainYearMonth out of range"))?;
        let (new_y, new_m) = balance_iso_year_month(y, m);
        if !(-1_000_000..=1_000_000).contains(&new_y) || !iso_ym_within_limits(new_y as i32, new_m) {
            return Err(cx.vm.range_error("PlainYearMonth out of range"));
        }
        IsoDate { year: new_y as i32, month: new_m, day: 1 }
    } else {
        if !iso_date_within_limits(ym) {
            return Err(cx.vm.range_error("PlainYearMonth out of range"));
        }
        // Normalize receiver to day 1 of its calendar month, then add years/months.
        let c0 = iso_to_cal(cal, ym);
        let mc0 = c0.month_code();
        let start_d = cal_ym_from_fields(cal, Some(c0.year as i64), None, None, None, Some(&mc0), Overflow::Constrain)
            .map_err(|e| cal_field_err(cx, e))?;
        let added = cal_date_add(cal, start_d, dur.years as i64, dur.months as i64, 0, 0, overflow)
            .map_err(|e| cx.vm.range_error(e))?;
        let c1 = iso_to_cal(cal, added);
        let mc1 = c1.month_code();
        let norm = cal_ym_from_fields(cal, Some(c1.year as i64), None, None, None, Some(&mc1), Overflow::Constrain)
            .map_err(|e| cal_field_err(cx, e))?;
        if !iso_ym_within_limits(norm.year, norm.month) {
            return Err(cx.vm.range_error("PlainYearMonth out of range"));
        }
        norm
    };
    Ok(alloc_temporal_default(cx.vm, PROTO_PLAIN_YEAR_MONTH, TemporalObj::PlainYearMonth { date: out_ym, cal }))
}

fn ym_with(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (ym, cal) = require_ym(cx, this)?;
    let bag = arg(args, 0);
    if !bag.is_object() {
        return Err(cx.vm.type_error("PlainYearMonth.prototype.with requires an object"));
    }
    reject_temporal_like_object(cx, bag)?;
    // Alphabetical read order: [era, eraYear], month, monthCode, year
    let (era, era_year) = if cal.has_eras() {
        let era_v = cx.get_named(bag, "era")?;
        let e = if era_v.is_undefined() { None } else { Some(to_era_prop(cx, era_v)?) };
        let ey_v = cx.get_named(bag, "eraYear")?;
        let ey = if ey_v.is_undefined() { None } else { Some(to_int_trunc(cx, ey_v)?) };
        (e, ey)
    } else {
        (None, None)
    };
    let month_v = cx.get_named(bag, "month")?;
    let m_num = if month_v.is_undefined() { None } else { Some(to_pos_int_trunc(cx, month_v)?) };
    let mc_v = cx.get_named(bag, "monthCode")?;
    let m_code = if mc_v.is_undefined() { None } else { Some(parse_month_code_prop(cx, mc_v)?) };
    let year_v = cx.get_named(bag, "year")?;
    let year = if year_v.is_undefined() { None } else { Some(to_int_trunc(cx, year_v)?) };
    if era.is_none() && era_year.is_none() && m_num.is_none() && m_code.is_none() && year.is_none() {
        return Err(cx.vm.type_error("PlainYearMonth.prototype.with requires at least one field"));
    }
    let opts = get_options_obj(cx, arg(args, 1))?;
    let overflow = get_overflow_option(cx, opts)?;
    let cur = iso_to_cal(cal, ym);
    let (eff_y, eff_era, eff_ey) = if year.is_some() || era.is_some() || era_year.is_some() {
        (year, era, era_year)
    } else {
        (Some(cur.year as i64), None, None)
    };
    let (eff_m, eff_mc) = if m_num.is_some() || m_code.is_some() {
        (m_num, m_code)
    } else {
        (None, Some(cur.month_code()))
    };
    let reg = cal_ym_from_fields(cal, eff_y, eff_era.as_deref(), eff_ey, eff_m, eff_mc.as_deref(), overflow)
        .map_err(|e| cal_field_err(cx, e))?;
    if !iso_ym_within_limits(reg.year, reg.month) {
        return Err(cx.vm.range_error("PlainYearMonth out of range"));
    }
    Ok(alloc_temporal_default(cx.vm, PROTO_PLAIN_YEAR_MONTH, TemporalObj::PlainYearMonth { date: reg, cal }))
}

fn ym_diff(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue], is_since: bool) -> JsResult<JsValue> {
    let (a, cal1) = require_ym(cx, this)?;
    let (b, cal2) = to_temporal_ym(cx, arg(args, 0), JsValue::UNDEFINED)?;
    let opts = get_options_obj(cx, arg(args, 1))?;
    if cal1 != cal2 {
        return Err(cx.vm.range_error("Calendars must match for PlainYearMonth difference"));
    }
    let ds = get_difference_settings(cx, opts, UnitGroup::Date, Unit::Year, Unit::Month, is_since)?;
    if matches!(ds.largest, Unit::Week | Unit::Day) || matches!(ds.smallest, Unit::Week | Unit::Day) {
        return Err(cx.vm.range_error("PlainYearMonth difference only supports year and month"));
    }
    let ca = iso_to_cal(cal1, a);
    let cb = iso_to_cal(cal1, b);
    if ca.year == cb.year && ca.month == cb.month {
        return Ok(alloc_temporal_default(cx.vm, PROTO_DURATION, TemporalObj::Duration(IsoDuration::default())));
    }
    if cal1.is_gregorian_like() {
        let d1 = IsoDate { year: a.year, month: a.month, day: 1 };
        let d2 = IsoDate { year: b.year, month: b.month, day: 1 };
        if !iso_date_within_limits(d1) || !iso_date_within_limits(d2) {
            return Err(cx.vm.range_error("PlainYearMonth out of range for difference"));
        }
        let total_months = (d2.year as i64 - d1.year as i64) * 12 + (d2.month as i64 - d1.month as i64);
        let sign: i64 = if total_months > 0 { 1 } else { -1 };
        let inc = ds.increment as i64;
        let check_bound = |yy: i64, mm: i64| -> Result<(), &'static str> {
            let d = add_iso_date(d1, yy, mm, 0, 0, Overflow::Constrain)?;
            if !iso_ym_within_limits(d.year, d.month) {
                return Err("PlainYearMonth out of range");
            }
            Ok(())
        };
        let (y, m) = match ds.smallest {
            Unit::Year => {
                let base_y = total_months / 12;
                let n1 = (base_y / inc) * inc;
                let n2 = n1 + sign * inc;
                check_bound(n1, 0).map_err(|e| cx.vm.range_error(e))?;
                check_bound(n2, 0).map_err(|e| cx.vm.range_error(e))?;
                let yrs = (round_rational(total_months as i128, 12 * inc as i128, ds.mode) as i64) * inc;
                check_bound(yrs, 0).map_err(|e| cx.vm.range_error(e))?;
                (yrs, 0i64)
            }
            Unit::Month => {
                if inc == 1 {
                    if ds.largest == Unit::Year { (total_months / 12, total_months % 12) } else { (0, total_months) }
                } else if ds.largest == Unit::Year {
                    let base_y = total_months / 12;
                    let rem_m = total_months % 12;
                    let n1 = (rem_m / inc) * inc;
                    let n2 = n1 + sign * inc;
                    check_bound(base_y, n1).map_err(|e| cx.vm.range_error(e))?;
                    check_bound(base_y, n2).map_err(|e| cx.vm.range_error(e))?;
                    let rounded_m = round_to_increment(rem_m as i128, inc as i128, ds.mode) as i64;
                    let final_m = base_y * 12 + rounded_m;
                    check_bound(0, final_m).map_err(|e| cx.vm.range_error(e))?;
                    (final_m / 12, final_m % 12)
                } else {
                    let n1 = (total_months / inc) * inc;
                    let n2 = n1 + sign * inc;
                    check_bound(0, n1).map_err(|e| cx.vm.range_error(e))?;
                    check_bound(0, n2).map_err(|e| cx.vm.range_error(e))?;
                    let mos = round_to_increment(total_months as i128, inc as i128, ds.mode) as i64;
                    check_bound(0, mos).map_err(|e| cx.vm.range_error(e))?;
                    (0, mos)
                }
            }
            _ => unreachable!(),
        };
        let mut dur = IsoDuration::from_fields([y as f64, m as f64, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]);
        if is_since { dur = dur.negated(); }
        return Ok(alloc_temporal_default(cx.vm, PROTO_DURATION, TemporalObj::Duration(dur)));
    }
    let mca = ca.month_code();
    let mcb = cb.month_code();
    let d1 = cal_ym_from_fields(cal1, Some(ca.year as i64), None, None, None, Some(&mca), Overflow::Constrain)
        .map_err(|e| cal_field_err(cx, e))?;
    let d2 = cal_ym_from_fields(cal1, Some(cb.year as i64), None, None, None, Some(&mcb), Overflow::Constrain)
        .map_err(|e| cal_field_err(cx, e))?;
    if !iso_date_within_limits(d1) || !iso_date_within_limits(d2) {
        return Err(cx.vm.range_error("PlainYearMonth out of range for difference"));
    }
    let dt1 = IsoDateTime { date: d1, time: IsoTime::default() };
    let dt2 = IsoDateTime { date: d2, time: IsoTime::default() };
    let mut dur = if ds.smallest == Unit::Month && ds.increment == 1 {
        let (y, m, _, _) = cal_date_until(cal1, d1, d2, ds.largest as u8);
        IsoDuration::from_fields([y as f64, m as f64, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0])
    } else {
        difference_date_times(cal1, dt1, dt2, ds.largest, ds.smallest, ds.increment as i128, ds.mode)
            .map_err(|e| cx.vm.range_error(e))?
    };
    if is_since {
        dur = dur.negated();
    }
    Ok(alloc_temporal_default(cx.vm, PROTO_DURATION, TemporalObj::Duration(dur)))
}

fn ym_to_plain_date(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (ym, cal) = require_ym(cx, this)?;
    let bag = arg(args, 0);
    if !bag.is_object() {
        return Err(cx.vm.type_error("PlainYearMonth.prototype.toPlainDate requires an object"));
    }
    let day_v = cx.get_named(bag, "day")?;
    if day_v.is_undefined() {
        return Err(cx.vm.type_error("Missing required 'day' property"));
    }
    let day = to_pos_int_trunc(cx, day_v)?;
    let c = iso_to_cal(cal, ym);
    let mc = c.month_code();
    let d = cal_date_from_fields(cal, Some(c.year as i64), None, None, None, Some(&mc), Some(day), Overflow::Constrain)
        .map_err(|e| cal_field_err(cx, e))?;
    if !iso_date_within_limits(d) {
        return Err(cx.vm.range_error("PlainDate out of range"));
    }
    Ok(alloc_temporal_default(cx.vm, PROTO_PLAIN_DATE, TemporalObj::PlainDate { date: d, cal }))
}

fn ym_format(ym: IsoDate, cal: CalendarId, show_cal: ShowCalendar) -> String {
    let show_day = cal != CalendarId::Iso8601 || matches!(show_cal, ShowCalendar::Always | ShowCalendar::Critical);
    let base = if show_day {
        format!("{}-{:02}-{:02}", format_year(ym.year), ym.month, ym.day)
    } else {
        format!("{}-{:02}", format_year(ym.year), ym.month)
    };
    format!("{base}{}", format_cal_annotation(show_cal, cal))
}

// ---- PlainMonthDay ----

fn require_md(cx: &mut JsContext<'_>, this: JsValue) -> JsResult<(IsoDate, CalendarId)> {
    match get_temporal(cx.vm, this) {
        Some(TemporalObj::PlainMonthDay { date, cal }) => Ok((*date, *cal)),
        _ => Err(cx.vm.type_error("Incompatible Temporal.PlainMonthDay receiver")),
    }
}

fn to_temporal_md(cx: &mut JsContext<'_>, v: JsValue, opts_v: JsValue) -> JsResult<(IsoDate, CalendarId)> {
    if let Some(&TemporalObj::PlainMonthDay { date, cal }) = get_temporal(cx.vm, v) {
        let opts = get_options_obj(cx, opts_v)?;
        let _ = get_overflow_option(cx, opts)?;
        return Ok((date, cal));
    }
    if v.is_string() {
        let s = cx.to_string(v)?;
        let pair = parse_iso_plain_month_day(&s).map_err(|e| cx.vm.range_error(e))?;
        let opts = get_options_obj(cx, opts_v)?;
        let _ = get_overflow_option(cx, opts)?;
        return Ok(pair);
    }
    if !v.is_object() {
        return Err(cx.vm.type_error("Temporal.PlainMonthDay expects an object or string"));
    }
    // Alphabetical read order: calendar, day, [era, eraYear], month, monthCode, year
    let cal_v = cx.get_named(v, "calendar")?;
    let cal = if cal_v.is_undefined() { CalendarId::Iso8601 } else { to_calendar_id(cx, cal_v)? };
    let day_v = cx.get_named(v, "day")?;
    let day = if day_v.is_undefined() { None } else { Some(to_pos_int_trunc(cx, day_v)?) };
    let (era, era_year) = if cal.has_eras() {
        let era_v = cx.get_named(v, "era")?;
        let e = if era_v.is_undefined() { None } else { Some(to_era_prop(cx, era_v)?) };
        let ey_v = cx.get_named(v, "eraYear")?;
        let ey = if ey_v.is_undefined() { None } else { Some(to_int_trunc(cx, ey_v)?) };
        (e, ey)
    } else {
        (None, None)
    };
    let month_v = cx.get_named(v, "month")?;
    let m_num = if month_v.is_undefined() { None } else { Some(to_pos_int_trunc(cx, month_v)?) };
    let mc_v = cx.get_named(v, "monthCode")?;
    let m_code = if mc_v.is_undefined() { None } else { Some(parse_month_code_prop(cx, mc_v)?) };
    let year_v = cx.get_named(v, "year")?;
    let year = if year_v.is_undefined() { None } else { Some(to_int_trunc(cx, year_v)?) };
    let opts = get_options_obj(cx, opts_v)?;
    let overflow = get_overflow_option(cx, opts)?;
    let d = cal_md_from_fields(cal, year, era.as_deref(), era_year, m_num, m_code.as_deref(), day, overflow)
        .map_err(|e| cal_field_err(cx, e))?;
    Ok((d, cal))
}

fn md_ctor(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let nt = cx.vm.native_new_target;
    if nt.is_undefined() {
        return Err(cx.vm.type_error("Temporal.PlainMonthDay requires 'new'"));
    }
    let m = to_int_trunc(cx, arg(args, 0))?;
    let d = to_int_trunc(cx, arg(args, 1))?;
    let cal = require_calendar_ctor_arg(cx, arg(args, 2))?;
    let ref_y_v = arg(args, 3);
    let ref_y = if ref_y_v.is_undefined() { 1972 } else { to_int_trunc(cx, ref_y_v)? };
    let date = regulate_iso_date(ref_y, m, d, Overflow::Reject).map_err(|e| cx.vm.range_error(e))?;
    if !iso_date_within_limits(date) {
        return Err(cx.vm.range_error("PlainMonthDay referenceISOYear out of range"));
    }
    alloc_temporal(cx, PROTO_PLAIN_MONTH_DAY, nt, TemporalObj::PlainMonthDay { date, cal })
}

fn md_from(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (date, cal) = to_temporal_md(cx, arg(args, 0), arg(args, 1))?;
    Ok(alloc_temporal_default(cx.vm, PROTO_PLAIN_MONTH_DAY, TemporalObj::PlainMonthDay { date, cal }))
}

fn md_with(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (md, cal) = require_md(cx, this)?;
    let bag = arg(args, 0);
    if !bag.is_object() {
        return Err(cx.vm.type_error("PlainMonthDay.prototype.with requires an object"));
    }
    reject_temporal_like_object(cx, bag)?;
    // Alphabetical read order: day, [era, eraYear], month, monthCode, year
    let day_v = cx.get_named(bag, "day")?;
    let day = if day_v.is_undefined() { None } else { Some(to_pos_int_trunc(cx, day_v)?) };
    let (era, era_year) = if cal.has_eras() {
        let era_v = cx.get_named(bag, "era")?;
        let e = if era_v.is_undefined() { None } else { Some(to_era_prop(cx, era_v)?) };
        let ey_v = cx.get_named(bag, "eraYear")?;
        let ey = if ey_v.is_undefined() { None } else { Some(to_int_trunc(cx, ey_v)?) };
        (e, ey)
    } else {
        (None, None)
    };
    let month_v = cx.get_named(bag, "month")?;
    let m_num = if month_v.is_undefined() { None } else { Some(to_pos_int_trunc(cx, month_v)?) };
    let mc_v = cx.get_named(bag, "monthCode")?;
    let m_code = if mc_v.is_undefined() { None } else { Some(parse_month_code_prop(cx, mc_v)?) };
    let year_v = cx.get_named(bag, "year")?;
    let year = if year_v.is_undefined() { None } else { Some(to_int_trunc(cx, year_v)?) };
    if day.is_none() && era.is_none() && era_year.is_none() && m_num.is_none() && m_code.is_none() && year.is_none() {
        return Err(cx.vm.type_error("PlainMonthDay.prototype.with requires at least one field"));
    }
    let opts = get_options_obj(cx, arg(args, 1))?;
    let overflow = get_overflow_option(cx, opts)?;
    let cur = iso_to_cal(cal, md);
    let (eff_m, eff_mc) = if m_num.is_some() || m_code.is_some() {
        (m_num, m_code)
    } else {
        (None, Some(cur.month_code()))
    };
    let out = cal_md_from_fields(
        cal,
        year,
        era.as_deref(),
        era_year,
        eff_m,
        eff_mc.as_deref(),
        Some(day.unwrap_or(cur.day as i64)),
        overflow,
    )
    .map_err(|e| cal_field_err(cx, e))?;
    Ok(alloc_temporal_default(cx.vm, PROTO_PLAIN_MONTH_DAY, TemporalObj::PlainMonthDay { date: out, cal }))
}

fn md_to_plain_date(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (md, cal) = require_md(cx, this)?;
    let bag = arg(args, 0);
    if !bag.is_object() {
        return Err(cx.vm.type_error("PlainMonthDay.prototype.toPlainDate requires an object"));
    }
    // Alphabetical read order: [era, eraYear], year
    let (era, era_year) = if cal.has_eras() {
        let era_v = cx.get_named(bag, "era")?;
        let e = if era_v.is_undefined() { None } else { Some(to_era_prop(cx, era_v)?) };
        let ey_v = cx.get_named(bag, "eraYear")?;
        let ey = if ey_v.is_undefined() { None } else { Some(to_int_trunc(cx, ey_v)?) };
        (e, ey)
    } else {
        (None, None)
    };
    let year_v = cx.get_named(bag, "year")?;
    let year = if year_v.is_undefined() { None } else { Some(to_int_trunc(cx, year_v)?) };
    let cur = iso_to_cal(cal, md);
    let mc = cur.month_code();
    let d = cal_date_from_fields(cal, year, era.as_deref(), era_year, None, Some(&mc), Some(cur.day as i64), Overflow::Constrain)
        .map_err(|e| cal_field_err(cx, e))?;
    if !iso_date_within_limits(d) {
        return Err(cx.vm.range_error("PlainDate out of range"));
    }
    Ok(alloc_temporal_default(cx.vm, PROTO_PLAIN_DATE, TemporalObj::PlainDate { date: d, cal }))
}

fn md_format(md: IsoDate, cal: CalendarId, show_cal: ShowCalendar) -> String {
    let show_year = cal != CalendarId::Iso8601 || matches!(show_cal, ShowCalendar::Always | ShowCalendar::Critical);
    let base = if show_year {
        format!("{}-{:02}-{:02}", format_year(md.year), md.month, md.day)
    } else {
        format!("{:02}-{:02}", md.month, md.day)
    };
    format!("{base}{}", format_cal_annotation(show_cal, cal))
}

pub(super) fn install(vm: &mut Vm, ns: ObjId) {
    define_temporal_type(
        vm,
        ns,
        PROTO_PLAIN_YEAR_MONTH,
        "PlainYearMonth",
        2,
        ym_ctor,
        "Temporal.PlainYearMonth",
        &[("from", 1, ym_from), ("compare", 2, ym_compare)],
        &[
            ("add", 1, |cx, t, a| ym_add_sub(cx, t, a, false)),
            ("subtract", 1, |cx, t, a| ym_add_sub(cx, t, a, true)),
            ("with", 1, ym_with),
            ("until", 1, |cx, t, a| ym_diff(cx, t, a, false)),
            ("since", 1, |cx, t, a| ym_diff(cx, t, a, true)),
            ("equals", 1, |cx, t, a| {
                let (x, c1) = require_ym(cx, t)?;
                let (y, c2) = to_temporal_ym(cx, arg(a, 0), JsValue::UNDEFINED)?;
                Ok(JsValue::from_bool(x == y && c1 == c2))
            }),
            ("toPlainDate", 1, ym_to_plain_date),
            ("toString", 0, |cx, t, a| {
                let (ym, cal) = require_ym(cx, t)?;
                let opts = get_options_obj(cx, arg(a, 0))?;
                let show_cal = get_show_calendar_option(cx, opts)?;
                Ok(cx.vm.new_string(&ym_format(ym, cal, show_cal)))
            }),
            ("toLocaleString", 0, |cx, t, args| {
                let (date, cal) = require_ym(cx, t)?;
                crate::builtins::intl::datetime::temporal_to_locale_string(cx, &TemporalObj::PlainYearMonth { date, cal }, args)
            }),
            ("toJSON", 0, |cx, t, _| {
                let (ym, cal) = require_ym(cx, t)?;
                Ok(cx.vm.new_string(&ym_format(ym, cal, ShowCalendar::Auto)))
            }),
            ("valueOf", 0, value_of_throw),
        ],
        &[
            ("calendarId", |cx, t, _| { let (_, c) = require_ym(cx, t)?; Ok(cx.vm.new_string(c.as_str())) }),
            ("era", |cx, t, _| {
                let (d, c) = require_ym(cx, t)?;
                Ok(match iso_to_cal(c, d).era { Some(e) => cx.vm.new_string(e), None => JsValue::UNDEFINED })
            }),
            ("eraYear", |cx, t, _| {
                let (d, c) = require_ym(cx, t)?;
                Ok(match iso_to_cal(c, d).era_year { Some(y) => JsValue::from_i32(y), None => JsValue::UNDEFINED })
            }),
            ("year", |cx, t, _| { let (d, c) = require_ym(cx, t)?; Ok(JsValue::from_i32(iso_to_cal(c, d).year)) }),
            ("month", |cx, t, _| { let (d, c) = require_ym(cx, t)?; Ok(JsValue::from_i32(iso_to_cal(c, d).month as i32)) }),
            ("monthCode", |cx, t, _| { let (d, c) = require_ym(cx, t)?; Ok(cx.vm.new_string(&iso_to_cal(c, d).month_code())) }),
            ("daysInMonth", |cx, t, _| { let (d, c) = require_ym(cx, t)?; Ok(JsValue::from_i32(iso_to_cal(c, d).days_in_month as i32)) }),
            ("daysInYear", |cx, t, _| { let (d, c) = require_ym(cx, t)?; Ok(JsValue::from_i32(iso_to_cal(c, d).days_in_year as i32)) }),
            ("monthsInYear", |cx, t, _| { let (d, c) = require_ym(cx, t)?; Ok(JsValue::from_i32(iso_to_cal(c, d).months_in_year as i32)) }),
            ("inLeapYear", |cx, t, _| { let (d, c) = require_ym(cx, t)?; Ok(JsValue::from_bool(iso_to_cal(c, d).in_leap_year)) }),
        ],
    );

    define_temporal_type(
        vm,
        ns,
        PROTO_PLAIN_MONTH_DAY,
        "PlainMonthDay",
        2,
        md_ctor,
        "Temporal.PlainMonthDay",
        &[("from", 1, md_from)],
        &[
            ("with", 1, md_with),
            ("equals", 1, |cx, t, a| {
                let (x, c1) = require_md(cx, t)?;
                let (y, c2) = to_temporal_md(cx, arg(a, 0), JsValue::UNDEFINED)?;
                Ok(JsValue::from_bool(x == y && c1 == c2))
            }),
            ("toPlainDate", 1, md_to_plain_date),
            ("toString", 0, |cx, t, a| {
                let (md, cal) = require_md(cx, t)?;
                let opts = get_options_obj(cx, arg(a, 0))?;
                let show_cal = get_show_calendar_option(cx, opts)?;
                Ok(cx.vm.new_string(&md_format(md, cal, show_cal)))
            }),
            ("toLocaleString", 0, |cx, t, args| {
                let (date, cal) = require_md(cx, t)?;
                crate::builtins::intl::datetime::temporal_to_locale_string(cx, &TemporalObj::PlainMonthDay { date, cal }, args)
            }),
            ("toJSON", 0, |cx, t, _| {
                let (md, cal) = require_md(cx, t)?;
                Ok(cx.vm.new_string(&md_format(md, cal, ShowCalendar::Auto)))
            }),
            ("valueOf", 0, value_of_throw),
        ],
        &[
            ("calendarId", |cx, t, _| { let (_, c) = require_md(cx, t)?; Ok(cx.vm.new_string(c.as_str())) }),
            ("monthCode", |cx, t, _| { let (d, c) = require_md(cx, t)?; Ok(cx.vm.new_string(&iso_to_cal(c, d).month_code())) }),
            ("day", |cx, t, _| { let (d, c) = require_md(cx, t)?; Ok(JsValue::from_i32(iso_to_cal(c, d).day as i32)) }),
        ],
    );
}
