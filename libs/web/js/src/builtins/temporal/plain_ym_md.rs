//! `Temporal.PlainYearMonth` and `Temporal.PlainMonthDay`.

use super::super::arg;
use super::calendars::{
    cal_date_add, cal_date_until,
    format_cal_annotation, iso_to_cal, CalendarId, DateFields,
};
use super::iso::*;
use super::options::*;
use super::parse::*;
use super::rounding::*;
use super::{get_temporal, require_ym, require_md, value_of_throw, TemporalKind, TemporalObj};
use crate::error::JsResult;
use crate::value::{JsValue, ObjId};
use crate::vm::{JsContext, Vm};

// ---- PlainYearMonth ----

fn to_temporal_ym(cx: &mut JsContext<'_>, v: JsValue, opts_v: JsValue) -> JsResult<(IsoDate, CalendarId)> {
    if let Some(&TemporalObj::PlainYearMonth { date, cal }) = get_temporal(cx.vm, v) {
        overflow_from_options(cx, opts_v)?;
        return Ok((date, cal));
    }
    if v.is_string() {
        let s = cx.to_string(v)?;
        let pair = parse_iso_plain_year_month(&s).map_err(|e| cx.vm.range_error(e))?;
        overflow_from_options(cx, opts_v)?;
        return Ok(pair);
    }
    if !v.is_object() {
        return Err(cx.vm.type_error("Temporal.PlainYearMonth expects an object or string"));
    }
    let (cal, fields) = FieldSet::PlainYearMonth.from_bag(cx, v)?;
    let overflow = overflow_from_options(cx, opts_v)?;
    let regulated = fields.date.resolve_year_month(cal, overflow).map_err(|e| cal_field_err(cx, e))?;
    if !iso_ym_within_limits(regulated.year, regulated.month) {
        return Err(cx.vm.range_error("PlainYearMonth out of range"));
    }
    Ok((regulated, cal))
}

fn ym_ctor(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let nt = TemporalKind::PlainYearMonth.new_target(cx)?;
    let y = to_int_trunc(cx, arg(args, 0))?;
    let m = to_int_trunc(cx, arg(args, 1))?;
    let cal = require_calendar_ctor_arg(cx, arg(args, 2))?;
    let ref_day_v = arg(args, 3);
    let ref_day = if ref_day_v.is_undefined() { 1 } else { to_int_trunc(cx, ref_day_v)? };
    let d = regulate_iso_date(y, m, ref_day, Overflow::Reject).map_err(|e| cx.vm.range_error(e))?;
    if !iso_ym_within_limits(d.year, d.month) {
        return Err(cx.vm.range_error("PlainYearMonth out of range"));
    }
    TemporalObj::PlainYearMonth { date: d, cal }.construct(cx, nt)
}

fn ym_from(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (date, cal) = to_temporal_ym(cx, arg(args, 0), arg(args, 1))?;
    Ok(TemporalObj::PlainYearMonth { date, cal }.alloc(cx.vm))
}

fn ym_compare(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (a, _) = to_temporal_ym(cx, arg(args, 0), JsValue::UNDEFINED)?;
    let (b, _) = to_temporal_ym(cx, arg(args, 1), JsValue::UNDEFINED)?;
    Ok(JsValue::from_i32(a.cmp(&b) as i32))
}

fn ym_add_sub(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue], negate: bool) -> JsResult<JsValue> {
    let (ym, cal) = require_ym(cx, this)?;
    let mut dur = super::duration::to_temporal_duration(cx, arg(args, 0))?;
    if negate {
        dur = dur.negated();
    }
    let overflow = overflow_from_options(cx, arg(args, 1))?;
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
        let start_d = c0.first_of_month(cal)
            .map_err(|e| cal_field_err(cx, e))?;
        let added = cal_date_add(cal, start_d, dur.years as i64, dur.months as i64, 0, 0, overflow)
            .map_err(|e| cx.vm.range_error(e))?;
        let c1 = iso_to_cal(cal, added);
        let norm = c1.first_of_month(cal)
            .map_err(|e| cal_field_err(cx, e))?;
        if !iso_ym_within_limits(norm.year, norm.month) {
            return Err(cx.vm.range_error("PlainYearMonth out of range"));
        }
        norm
    };
    Ok(TemporalObj::PlainYearMonth { date: out_ym, cal }.alloc(cx.vm))
}

fn ym_with(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (ym, cal) = require_ym(cx, this)?;
    let mut fields = FieldSet::PlainYearMonth.partial(cx, arg(args, 0), cal)?;
    let overflow = overflow_from_options(cx, arg(args, 1))?;
    fields.date.merge(iso_to_cal(cal, ym));
    let reg = fields.date.resolve_year_month(cal, overflow).map_err(|e| cal_field_err(cx, e))?;
    if !iso_ym_within_limits(reg.year, reg.month) {
        return Err(cx.vm.range_error("PlainYearMonth out of range"));
    }
    Ok(TemporalObj::PlainYearMonth { date: reg, cal }.alloc(cx.vm))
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
        return Ok(TemporalObj::Duration(IsoDuration::default()).alloc(cx.vm));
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
        return Ok(TemporalObj::Duration(dur).alloc(cx.vm));
    }
    let d1 = ca.first_of_month(cal1)
        .map_err(|e| cal_field_err(cx, e))?;
    let d2 = cb.first_of_month(cal1)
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
    Ok(TemporalObj::Duration(dur).alloc(cx.vm))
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
    let mut fields = iso_to_cal(cal, ym).fields();
    fields.day = Some(day);
    let d = fields.resolve(cal, Overflow::Constrain).map_err(|e| cal_field_err(cx, e))?;
    if !iso_date_within_limits(d) {
        return Err(cx.vm.range_error("PlainDate out of range"));
    }
    Ok(TemporalObj::PlainDate { date: d, cal }.alloc(cx.vm))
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

fn to_temporal_md(cx: &mut JsContext<'_>, v: JsValue, opts_v: JsValue) -> JsResult<(IsoDate, CalendarId)> {
    if let Some(&TemporalObj::PlainMonthDay { date, cal }) = get_temporal(cx.vm, v) {
        overflow_from_options(cx, opts_v)?;
        return Ok((date, cal));
    }
    if v.is_string() {
        let s = cx.to_string(v)?;
        let pair = parse_iso_plain_month_day(&s).map_err(|e| cx.vm.range_error(e))?;
        overflow_from_options(cx, opts_v)?;
        return Ok(pair);
    }
    if !v.is_object() {
        return Err(cx.vm.type_error("Temporal.PlainMonthDay expects an object or string"));
    }
    let (cal, fields) = FieldSet::PlainMonthDay.from_bag(cx, v)?;
    let overflow = overflow_from_options(cx, opts_v)?;
    let d = fields.date.resolve_month_day(cal, overflow).map_err(|e| cal_field_err(cx, e))?;
    Ok((d, cal))
}

fn md_ctor(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let nt = TemporalKind::PlainMonthDay.new_target(cx)?;
    let m = to_int_trunc(cx, arg(args, 0))?;
    let d = to_int_trunc(cx, arg(args, 1))?;
    let cal = require_calendar_ctor_arg(cx, arg(args, 2))?;
    let ref_y_v = arg(args, 3);
    let ref_y = if ref_y_v.is_undefined() { 1972 } else { to_int_trunc(cx, ref_y_v)? };
    let date = regulate_iso_date(ref_y, m, d, Overflow::Reject).map_err(|e| cx.vm.range_error(e))?;
    if !iso_date_within_limits(date) {
        return Err(cx.vm.range_error("PlainMonthDay referenceISOYear out of range"));
    }
    TemporalObj::PlainMonthDay { date, cal }.construct(cx, nt)
}

fn md_from(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (date, cal) = to_temporal_md(cx, arg(args, 0), arg(args, 1))?;
    Ok(TemporalObj::PlainMonthDay { date, cal }.alloc(cx.vm))
}

fn md_with(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (md, cal) = require_md(cx, this)?;
    let mut fields = FieldSet::PlainMonthDay.partial(cx, arg(args, 0), cal)?;
    let overflow = overflow_from_options(cx, arg(args, 1))?;
    fields.date.merge_month_day(iso_to_cal(cal, md));
    let out = fields.date.resolve_month_day(cal, overflow).map_err(|e| cal_field_err(cx, e))?;
    Ok(TemporalObj::PlainMonthDay { date: out, cal }.alloc(cx.vm))
}

fn md_to_plain_date(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (md, cal) = require_md(cx, this)?;
    let bag = arg(args, 0);
    if !bag.is_object() {
        return Err(cx.vm.type_error("PlainMonthDay.prototype.toPlainDate requires an object"));
    }
    // Alphabetical read order: [era, eraYear], year
    let mut fields = DateFields::default();
    if cal.has_eras() {
        fields.era = field(cx, bag, "era", to_era_prop)?;
        fields.era_year = field(cx, bag, "eraYear", to_int_trunc)?;
    }
    fields.year = field(cx, bag, "year", to_int_trunc)?;
    fields.merge_month_day(iso_to_cal(cal, md));
    let d = fields.resolve(cal, Overflow::Constrain).map_err(|e| cal_field_err(cx, e))?;
    if !iso_date_within_limits(d) {
        return Err(cx.vm.range_error("PlainDate out of range"));
    }
    Ok(TemporalObj::PlainDate { date: d, cal }.alloc(cx.vm))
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
    TemporalKind::PlainYearMonth.define(
        vm,
        ns,
        2,
        ym_ctor,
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
            ("toLocaleString", 0, |cx, t, args| TemporalKind::PlainYearMonth.to_locale_string(cx, t, args)),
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

    TemporalKind::PlainMonthDay.define(
        vm,
        ns,
        2,
        md_ctor,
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
            ("toLocaleString", 0, |cx, t, args| TemporalKind::PlainMonthDay.to_locale_string(cx, t, args)),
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
