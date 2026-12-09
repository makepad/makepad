//! `Temporal.PlainDate`.

use super::super::arg;
use super::calendars::{
    cal_date_add, cal_date_from_fields, cal_md_from_fields, cal_ym_from_fields,
    format_cal_annotation, iso_to_cal, CalendarId,
};
use super::iso::*;
use super::options::*;
use super::parse::*;
use super::rounding::*;
use super::{
    alloc_temporal, alloc_temporal_default, define_temporal_type, get_temporal, value_of_throw,
    TemporalObj, PROTO_DURATION, PROTO_PLAIN_DATE, PROTO_PLAIN_DATE_TIME, PROTO_PLAIN_MONTH_DAY,
    PROTO_PLAIN_YEAR_MONTH, PROTO_ZONED_DATE_TIME,
};
use crate::error::JsResult;
use crate::value::{JsValue, ObjId};
use crate::vm::{JsContext, Vm};

fn require_date(cx: &mut JsContext<'_>, this: JsValue) -> JsResult<(IsoDate, CalendarId)> {
    match get_temporal(cx.vm, this) {
        Some(TemporalObj::PlainDate { date, cal }) => Ok((*date, *cal)),
        _ => Err(cx.vm.type_error("Incompatible Temporal.PlainDate receiver")),
    }
}

pub(crate) fn to_temporal_date(cx: &mut JsContext<'_>, v: JsValue, opts_v: JsValue) -> JsResult<(IsoDate, CalendarId)> {
    if let Some(t) = get_temporal(cx.vm, v) {
        let pair = match *t {
            TemporalObj::PlainDate { date, cal } => (date, cal),
            TemporalObj::PlainDateTime { dt, cal } => (dt.date, cal),
            TemporalObj::ZonedDateTime { epoch_ns, tz, cal } => {
                (dt_from_epoch_ns(epoch_ns + tz.offset_ns_at(epoch_ns) as i128).date, cal)
            }
            _ => return Err(cx.vm.type_error("Cannot convert this Temporal object to PlainDate")),
        };
        let opts = get_options_obj(cx, opts_v)?;
        let _ = get_overflow_option(cx, opts)?;
        return Ok(pair);
    }
    if v.is_string() {
        let s = cx.to_string(v)?;
        let pair = parse_iso_plain_date(&s).map_err(|e| cx.vm.range_error(e))?;
        let opts = get_options_obj(cx, opts_v)?;
        let _ = get_overflow_option(cx, opts)?;
        return Ok(pair);
    }
    if !v.is_object() {
        return Err(cx.vm.type_error("Temporal.PlainDate expects a PlainDate, object, or string"));
    }
    // Exact alphabetical property read + coercion order: calendar, day, [era, eraYear], month, monthCode, year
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
    let d = cal_date_from_fields(cal, year, era.as_deref(), era_year, m_num, m_code.as_deref(), day, overflow)
        .map_err(|e| cal_field_err(cx, e))?;
    if !iso_date_within_limits(d) {
        return Err(cx.vm.range_error("PlainDate out of range"));
    }
    Ok((d, cal))
}

fn ctor(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let nt = cx.vm.native_new_target;
    if nt.is_undefined() {
        return Err(cx.vm.type_error("Temporal.PlainDate requires 'new'"));
    }
    let y = to_int_trunc(cx, arg(args, 0))?;
    let m = to_int_trunc(cx, arg(args, 1))?;
    let d = to_int_trunc(cx, arg(args, 2))?;
    let cal = require_calendar_ctor_arg(cx, arg(args, 3))?;
    let date = regulate_iso_date(y, m, d, Overflow::Reject).map_err(|e| cx.vm.range_error(e))?;
    if !iso_date_within_limits(date) {
        return Err(cx.vm.range_error("PlainDate out of range"));
    }
    alloc_temporal(cx, PROTO_PLAIN_DATE, nt, TemporalObj::PlainDate { date, cal })
}

fn from(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (date, cal) = to_temporal_date(cx, arg(args, 0), arg(args, 1))?;
    Ok(alloc_temporal_default(cx.vm, PROTO_PLAIN_DATE, TemporalObj::PlainDate { date, cal }))
}

fn compare(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (a, _) = to_temporal_date(cx, arg(args, 0), JsValue::UNDEFINED)?;
    let (b, _) = to_temporal_date(cx, arg(args, 1), JsValue::UNDEFINED)?;
    Ok(JsValue::from_i32(match a.cmp(&b) {
        std::cmp::Ordering::Less => -1,
        std::cmp::Ordering::Equal => 0,
        std::cmp::Ordering::Greater => 1,
    }))
}

fn add_sub(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue], negate: bool) -> JsResult<JsValue> {
    let (d, cal) = require_date(cx, this)?;
    let mut dur = super::duration::to_temporal_duration(cx, arg(args, 0))?;
    if negate {
        dur = dur.negated();
    }
    let opts = get_options_obj(cx, arg(args, 1))?;
    let overflow = get_overflow_option(cx, opts)?;
    let time_ns = dur.time_ns_exact().ok_or_else(|| cx.vm.range_error("Duration out of range"))?;
    let extra_days = time_ns / NS_PER_DAY;
    let out = cal_date_add(
        cal,
        d,
        dur.years as i64,
        dur.months as i64,
        dur.weeks as i64,
        dur.days as i128 + extra_days,
        overflow,
    )
    .map_err(|e| cx.vm.range_error(e))?;
    Ok(alloc_temporal_default(cx.vm, PROTO_PLAIN_DATE, TemporalObj::PlainDate { date: out, cal }))
}

fn with_m(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (d, cal) = require_date(cx, this)?;
    let bag = arg(args, 0);
    if !bag.is_object() {
        return Err(cx.vm.type_error("PlainDate.prototype.with requires an object"));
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
        return Err(cx.vm.type_error("PlainDate.prototype.with requires at least one date field"));
    }
    let opts = get_options_obj(cx, arg(args, 1))?;
    let overflow = get_overflow_option(cx, opts)?;
    let cur = iso_to_cal(cal, d);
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
    let out = cal_date_from_fields(
        cal,
        eff_y,
        eff_era.as_deref(),
        eff_ey,
        eff_m,
        eff_mc.as_deref(),
        Some(day.unwrap_or(cur.day as i64)),
        overflow,
    )
    .map_err(|e| cal_field_err(cx, e))?;
    if !iso_date_within_limits(out) {
        return Err(cx.vm.range_error("PlainDate out of range"));
    }
    Ok(alloc_temporal_default(cx.vm, PROTO_PLAIN_DATE, TemporalObj::PlainDate { date: out, cal }))
}

fn with_calendar(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (date, _) = require_date(cx, this)?;
    let cal = to_calendar_id(cx, arg(args, 0))?;
    Ok(alloc_temporal_default(cx.vm, PROTO_PLAIN_DATE, TemporalObj::PlainDate { date, cal }))
}

fn diff(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue], is_since: bool) -> JsResult<JsValue> {
    let (d1, cal1) = require_date(cx, this)?;
    let (d2, cal2) = to_temporal_date(cx, arg(args, 0), JsValue::UNDEFINED)?;
    let opts = get_options_obj(cx, arg(args, 1))?;
    if cal1 != cal2 {
        return Err(cx.vm.range_error("Calendars must match for PlainDate difference"));
    }
    let ds = get_difference_settings(cx, opts, UnitGroup::Date, Unit::Day, Unit::Day, is_since)?;
    let dt1 = IsoDateTime { date: d1, time: IsoTime::default() };
    let dt2 = IsoDateTime { date: d2, time: IsoTime::default() };
    let mut dur = difference_date_times(cal1, dt1, dt2, ds.largest, ds.smallest, ds.increment as i128, ds.mode)
        .map_err(|e| cx.vm.range_error(e))?;
    if is_since {
        dur = dur.negated();
    }
    Ok(alloc_temporal_default(cx.vm, PROTO_DURATION, TemporalObj::Duration(dur)))
}

fn equals(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (a, c1) = require_date(cx, this)?;
    let (b, c2) = to_temporal_date(cx, arg(args, 0), JsValue::UNDEFINED)?;
    Ok(JsValue::from_bool(a == b && c1 == c2))
}

fn to_plain_dt(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (d, cal) = require_date(cx, this)?;
    let t_arg = arg(args, 0);
    let time = if t_arg.is_undefined() {
        IsoTime::default()
    } else {
        super::plain_time::to_temporal_time(cx, t_arg, Overflow::Constrain)?
    };
    let dt = IsoDateTime { date: d, time };
    if !iso_dt_within_limits(dt) {
        return Err(cx.vm.range_error("PlainDateTime out of range"));
    }
    Ok(alloc_temporal_default(cx.vm, PROTO_PLAIN_DATE_TIME, TemporalObj::PlainDateTime { dt, cal }))
}

fn to_plain_ym(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (d, cal) = require_date(cx, this)?;
    let ref_d = if cal == CalendarId::Iso8601 {
        IsoDate { year: d.year, month: d.month, day: 1 }
    } else {
        let c = iso_to_cal(cal, d);
        let mc = c.month_code();
        cal_ym_from_fields(cal, Some(c.year as i64), None, None, None, Some(&mc), Overflow::Constrain)
            .map_err(|e| cal_field_err(cx, e))?
    };
    Ok(alloc_temporal_default(cx.vm, PROTO_PLAIN_YEAR_MONTH, TemporalObj::PlainYearMonth { date: ref_d, cal }))
}

fn to_plain_md(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (d, cal) = require_date(cx, this)?;
    let ref_d = if cal == CalendarId::Iso8601 {
        IsoDate { year: 1972, month: d.month, day: d.day }
    } else {
        let c = iso_to_cal(cal, d);
        let mc = c.month_code();
        cal_md_from_fields(cal, None, None, None, None, Some(&mc), Some(c.day as i64), Overflow::Constrain)
            .map_err(|e| cal_field_err(cx, e))?
    };
    Ok(alloc_temporal_default(cx.vm, PROTO_PLAIN_MONTH_DAY, TemporalObj::PlainMonthDay { date: ref_d, cal }))
}

fn to_zoned_dt(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (d, cal) = require_date(cx, this)?;
    let arg0 = arg(args, 0);
    let (tz, opt_time) = if arg0.is_object() && get_temporal(cx.vm, arg0).is_none() {
        let tz_v = cx.get_named(arg0, "timeZone")?;
        let tz = to_timezone_id(cx, tz_v)?;
        let pt_v = cx.get_named(arg0, "plainTime")?;
        let time = if pt_v.is_undefined() {
            None
        } else {
            Some(super::plain_time::to_temporal_time(cx, pt_v, Overflow::Constrain)?)
        };
        (tz, time)
    } else {
        (to_timezone_id(cx, arg0)?, None)
    };
    let epoch_ns = match opt_time {
        None => tz.start_of_day_ns(d).map_err(|e| cx.vm.range_error(e))?,
        Some(time) => {
            let ns = tz
                .disambiguate(epoch_ns_from_dt(IsoDateTime { date: d, time }), "compatible")
                .map_err(|e| cx.vm.range_error(e))?;
            if !instant_within_limits(ns) {
                return Err(cx.vm.range_error("ZonedDateTime out of range"));
            }
            ns
        }
    };
    Ok(alloc_temporal_default(cx.vm, PROTO_ZONED_DATE_TIME, TemporalObj::ZonedDateTime { epoch_ns, tz, cal }))
}

fn to_string_m(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (d, cal) = require_date(cx, this)?;
    let opts = get_options_obj(cx, arg(args, 0))?;
    let show_cal = get_show_calendar_option(cx, opts)?;
    let s = format!("{}{}", format_iso_date(d), format_cal_annotation(show_cal, cal));
    Ok(cx.vm.new_string(&s))
}

fn to_json(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (d, cal) = require_date(cx, this)?;
    let s = format!("{}{}", format_iso_date(d), format_cal_annotation(ShowCalendar::Auto, cal));
    Ok(cx.vm.new_string(&s))
}

pub(super) fn install(vm: &mut Vm, ns: ObjId) {
    define_temporal_type(
        vm,
        ns,
        PROTO_PLAIN_DATE,
        "PlainDate",
        3,
        ctor,
        "Temporal.PlainDate",
        &[("from", 1, from), ("compare", 2, compare)],
        &[
            ("add", 1, |cx, t, a| add_sub(cx, t, a, false)),
            ("subtract", 1, |cx, t, a| add_sub(cx, t, a, true)),
            ("with", 1, with_m),
            ("withCalendar", 1, with_calendar),
            ("until", 1, |cx, t, a| diff(cx, t, a, false)),
            ("since", 1, |cx, t, a| diff(cx, t, a, true)),
            ("equals", 1, equals),
            ("toPlainDateTime", 0, to_plain_dt),
            ("toPlainYearMonth", 0, to_plain_ym),
            ("toPlainMonthDay", 0, to_plain_md),
            ("toZonedDateTime", 1, to_zoned_dt),
            ("toString", 0, to_string_m),
            ("toLocaleString", 0, |cx, t, args| {
                let (date, cal) = require_date(cx, t)?;
                crate::builtins::intl::datetime::temporal_to_locale_string(cx, &TemporalObj::PlainDate { date, cal }, args)
            }),
            ("toJSON", 0, to_json),
            ("valueOf", 0, value_of_throw),
        ],
        &[
            ("calendarId", |cx, t, _| { let (_, c) = require_date(cx, t)?; Ok(cx.vm.new_string(c.as_str())) }),
            ("era", |cx, t, _| {
                let (d, c) = require_date(cx, t)?;
                Ok(match iso_to_cal(c, d).era { Some(e) => cx.vm.new_string(e), None => JsValue::UNDEFINED })
            }),
            ("eraYear", |cx, t, _| {
                let (d, c) = require_date(cx, t)?;
                Ok(match iso_to_cal(c, d).era_year { Some(y) => JsValue::from_i32(y), None => JsValue::UNDEFINED })
            }),
            ("year", |cx, t, _| { let (d, c) = require_date(cx, t)?; Ok(JsValue::from_i32(iso_to_cal(c, d).year)) }),
            ("month", |cx, t, _| { let (d, c) = require_date(cx, t)?; Ok(JsValue::from_i32(iso_to_cal(c, d).month as i32)) }),
            ("monthCode", |cx, t, _| { let (d, c) = require_date(cx, t)?; Ok(cx.vm.new_string(&iso_to_cal(c, d).month_code())) }),
            ("day", |cx, t, _| { let (d, c) = require_date(cx, t)?; Ok(JsValue::from_i32(iso_to_cal(c, d).day as i32)) }),
            ("dayOfWeek", |cx, t, _| { let (d, _) = require_date(cx, t)?; Ok(JsValue::from_i32(day_of_week(d) as i32)) }),
            ("dayOfYear", |cx, t, _| { let (d, c) = require_date(cx, t)?; Ok(JsValue::from_i32(iso_to_cal(c, d).day_of_year as i32)) }),
            ("weekOfYear", |cx, t, _| {
                let (d, c) = require_date(cx, t)?;
                Ok(if c == CalendarId::Iso8601 { JsValue::from_i32(iso_week_of_year(d).0 as i32) } else { JsValue::UNDEFINED })
            }),
            ("yearOfWeek", |cx, t, _| {
                let (d, c) = require_date(cx, t)?;
                Ok(if c == CalendarId::Iso8601 { JsValue::from_i32(iso_week_of_year(d).1) } else { JsValue::UNDEFINED })
            }),
            ("daysInWeek", |cx, t, _| { require_date(cx, t)?; Ok(JsValue::from_i32(7)) }),
            ("daysInMonth", |cx, t, _| { let (d, c) = require_date(cx, t)?; Ok(JsValue::from_i32(iso_to_cal(c, d).days_in_month as i32)) }),
            ("daysInYear", |cx, t, _| { let (d, c) = require_date(cx, t)?; Ok(JsValue::from_i32(iso_to_cal(c, d).days_in_year as i32)) }),
            ("monthsInYear", |cx, t, _| { let (d, c) = require_date(cx, t)?; Ok(JsValue::from_i32(iso_to_cal(c, d).months_in_year as i32)) }),
            ("inLeapYear", |cx, t, _| { let (d, c) = require_date(cx, t)?; Ok(JsValue::from_bool(iso_to_cal(c, d).in_leap_year)) }),
        ],
    );
}
