//! `Temporal.PlainDateTime`.

use super::super::arg;
use super::calendars::{
    add_cal_date_time, cal_date_from_fields, format_cal_annotation, iso_to_cal, CalendarId,
};
use super::iso::*;
use super::options::*;
use super::parse::*;
use super::rounding::*;
use super::{
    alloc_temporal, alloc_temporal_default, define_temporal_type, get_temporal, value_of_throw,
    TemporalObj, PROTO_DURATION, PROTO_PLAIN_DATE, PROTO_PLAIN_DATE_TIME, PROTO_PLAIN_TIME,
    PROTO_ZONED_DATE_TIME,
};
use crate::error::JsResult;
use crate::value::{JsValue, ObjId};
use crate::vm::{JsContext, Vm};

fn require_dt(cx: &mut JsContext<'_>, this: JsValue) -> JsResult<(IsoDateTime, CalendarId)> {
    match get_temporal(cx.vm, this) {
        Some(TemporalObj::PlainDateTime { dt, cal }) => Ok((*dt, *cal)),
        _ => Err(cx.vm.type_error("Incompatible Temporal.PlainDateTime receiver")),
    }
}

pub(crate) fn to_temporal_dt(cx: &mut JsContext<'_>, v: JsValue, opts_v: JsValue) -> JsResult<(IsoDateTime, CalendarId)> {
    if let Some(t) = get_temporal(cx.vm, v) {
        let pair = match *t {
            TemporalObj::PlainDateTime { dt, cal } => (dt, cal),
            TemporalObj::PlainDate { date, cal } => (IsoDateTime { date, time: IsoTime::default() }, cal),
            TemporalObj::ZonedDateTime { epoch_ns, tz, cal } => {
                (dt_from_epoch_ns(epoch_ns + tz.offset_ns_at(epoch_ns) as i128), cal)
            }
            _ => return Err(cx.vm.type_error("Cannot convert this Temporal object to PlainDateTime")),
        };
        let opts = get_options_obj(cx, opts_v)?;
        let _ = get_overflow_option(cx, opts)?;
        return Ok(pair);
    }
    if v.is_string() {
        let s = cx.to_string(v)?;
        let pair = parse_iso_plain_date_time(&s).map_err(|e| cx.vm.range_error(e))?;
        let opts = get_options_obj(cx, opts_v)?;
        let _ = get_overflow_option(cx, opts)?;
        return Ok(pair);
    }
    if !v.is_object() {
        return Err(cx.vm.type_error("Temporal.PlainDateTime expects an object or string"));
    }
    // Alphabetical read order: calendar, day, [era, eraYear], hour, microsecond, millisecond, minute, month, monthCode, nanosecond, second, year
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
    let h_v = cx.get_named(v, "hour")?;
    let h = if h_v.is_undefined() { 0 } else { to_int_trunc(cx, h_v)? };
    let us_v = cx.get_named(v, "microsecond")?;
    let us = if us_v.is_undefined() { 0 } else { to_int_trunc(cx, us_v)? };
    let ms_v = cx.get_named(v, "millisecond")?;
    let ms = if ms_v.is_undefined() { 0 } else { to_int_trunc(cx, ms_v)? };
    let min_v = cx.get_named(v, "minute")?;
    let min = if min_v.is_undefined() { 0 } else { to_int_trunc(cx, min_v)? };
    let month_v = cx.get_named(v, "month")?;
    let m_num = if month_v.is_undefined() { None } else { Some(to_pos_int_trunc(cx, month_v)?) };
    let mc_v = cx.get_named(v, "monthCode")?;
    let m_code = if mc_v.is_undefined() { None } else { Some(parse_month_code_prop(cx, mc_v)?) };
    let ns_v = cx.get_named(v, "nanosecond")?;
    let ns = if ns_v.is_undefined() { 0 } else { to_int_trunc(cx, ns_v)? };
    let sec_v = cx.get_named(v, "second")?;
    let sec = if sec_v.is_undefined() { 0 } else { to_int_trunc(cx, sec_v)? };
    let year_v = cx.get_named(v, "year")?;
    let year = if year_v.is_undefined() { None } else { Some(to_int_trunc(cx, year_v)?) };
    let opts = get_options_obj(cx, opts_v)?;
    let overflow = get_overflow_option(cx, opts)?;
    let date = cal_date_from_fields(cal, year, era.as_deref(), era_year, m_num, m_code.as_deref(), day, overflow)
        .map_err(|e| cal_field_err(cx, e))?;
    let time = regulate_iso_time(h, min, sec, ms, us, ns, overflow).map_err(|e| cx.vm.range_error(e))?;
    let dt = IsoDateTime { date, time };
    if !iso_dt_within_limits(dt) {
        return Err(cx.vm.range_error("PlainDateTime out of range"));
    }
    Ok((dt, cal))
}

fn ctor(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let nt = cx.vm.native_new_target;
    if nt.is_undefined() {
        return Err(cx.vm.type_error("Temporal.PlainDateTime requires 'new'"));
    }
    let y = to_int_trunc(cx, arg(args, 0))?;
    let mo = to_int_trunc(cx, arg(args, 1))?;
    let d = to_int_trunc(cx, arg(args, 2))?;
    let mut t = [0i64; 6];
    for i in 0..6 {
        let v = arg(args, i + 3);
        if !v.is_undefined() {
            t[i] = to_int_trunc(cx, v)?;
        }
    }
    let cal = require_calendar_ctor_arg(cx, arg(args, 9))?;
    let date = regulate_iso_date(y, mo, d, Overflow::Reject).map_err(|e| cx.vm.range_error(e))?;
    let time = regulate_iso_time(t[0], t[1], t[2], t[3], t[4], t[5], Overflow::Reject)
        .map_err(|e| cx.vm.range_error(e))?;
    let dt = IsoDateTime { date, time };
    if !iso_dt_within_limits(dt) {
        return Err(cx.vm.range_error("PlainDateTime out of range"));
    }
    alloc_temporal(cx, PROTO_PLAIN_DATE_TIME, nt, TemporalObj::PlainDateTime { dt, cal })
}

fn from(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (dt, cal) = to_temporal_dt(cx, arg(args, 0), arg(args, 1))?;
    Ok(alloc_temporal_default(cx.vm, PROTO_PLAIN_DATE_TIME, TemporalObj::PlainDateTime { dt, cal }))
}

fn compare(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (a, _) = to_temporal_dt(cx, arg(args, 0), JsValue::UNDEFINED)?;
    let (b, _) = to_temporal_dt(cx, arg(args, 1), JsValue::UNDEFINED)?;
    Ok(JsValue::from_i32(match a.cmp(&b) {
        std::cmp::Ordering::Less => -1,
        std::cmp::Ordering::Equal => 0,
        std::cmp::Ordering::Greater => 1,
    }))
}

fn add_sub(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue], negate: bool) -> JsResult<JsValue> {
    let (dt, cal) = require_dt(cx, this)?;
    let mut dur = super::duration::to_temporal_duration(cx, arg(args, 0))?;
    if negate {
        dur = dur.negated();
    }
    let opts = get_options_obj(cx, arg(args, 1))?;
    let overflow = get_overflow_option(cx, opts)?;
    let out = add_cal_date_time(cal, dt, dur, overflow).map_err(|e| cx.vm.range_error(e))?;
    Ok(alloc_temporal_default(cx.vm, PROTO_PLAIN_DATE_TIME, TemporalObj::PlainDateTime { dt: out, cal }))
}

fn with_m(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (dt, cal) = require_dt(cx, this)?;
    let bag = arg(args, 0);
    if !bag.is_object() {
        return Err(cx.vm.type_error("PlainDateTime.prototype.with requires an object"));
    }
    reject_temporal_like_object(cx, bag)?;
    // Alphabetical read order: day, [era, eraYear], hour, microsecond, millisecond, minute, month, monthCode, nanosecond, second, year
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
    let h_v = cx.get_named(bag, "hour")?;
    let h = if h_v.is_undefined() { None } else { Some(to_int_trunc(cx, h_v)?) };
    let us_v = cx.get_named(bag, "microsecond")?;
    let us = if us_v.is_undefined() { None } else { Some(to_int_trunc(cx, us_v)?) };
    let ms_v = cx.get_named(bag, "millisecond")?;
    let ms = if ms_v.is_undefined() { None } else { Some(to_int_trunc(cx, ms_v)?) };
    let min_v = cx.get_named(bag, "minute")?;
    let min = if min_v.is_undefined() { None } else { Some(to_int_trunc(cx, min_v)?) };
    let month_v = cx.get_named(bag, "month")?;
    let m_num = if month_v.is_undefined() { None } else { Some(to_pos_int_trunc(cx, month_v)?) };
    let mc_v = cx.get_named(bag, "monthCode")?;
    let m_code = if mc_v.is_undefined() { None } else { Some(parse_month_code_prop(cx, mc_v)?) };
    let ns_v = cx.get_named(bag, "nanosecond")?;
    let ns = if ns_v.is_undefined() { None } else { Some(to_int_trunc(cx, ns_v)?) };
    let sec_v = cx.get_named(bag, "second")?;
    let sec = if sec_v.is_undefined() { None } else { Some(to_int_trunc(cx, sec_v)?) };
    let year_v = cx.get_named(bag, "year")?;
    let year = if year_v.is_undefined() { None } else { Some(to_int_trunc(cx, year_v)?) };
    if day.is_none()
        && era.is_none()
        && era_year.is_none()
        && h.is_none()
        && us.is_none()
        && ms.is_none()
        && min.is_none()
        && m_num.is_none()
        && m_code.is_none()
        && ns.is_none()
        && sec.is_none()
        && year.is_none()
    {
        return Err(cx.vm.type_error("PlainDateTime.prototype.with requires at least one field"));
    }
    let opts = get_options_obj(cx, arg(args, 1))?;
    let overflow = get_overflow_option(cx, opts)?;
    let cur = iso_to_cal(cal, dt.date);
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
    let date = cal_date_from_fields(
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
    let time = regulate_iso_time(
        h.unwrap_or(dt.time.hour as i64),
        min.unwrap_or(dt.time.minute as i64),
        sec.unwrap_or(dt.time.second as i64),
        ms.unwrap_or(dt.time.ms as i64),
        us.unwrap_or(dt.time.us as i64),
        ns.unwrap_or(dt.time.ns as i64),
        overflow,
    )
    .map_err(|e| cx.vm.range_error(e))?;
    let out = IsoDateTime { date, time };
    if !iso_dt_within_limits(out) {
        return Err(cx.vm.range_error("PlainDateTime out of range"));
    }
    Ok(alloc_temporal_default(cx.vm, PROTO_PLAIN_DATE_TIME, TemporalObj::PlainDateTime { dt: out, cal }))
}

fn with_plain_time(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (dt, cal) = require_dt(cx, this)?;
    let t_arg = arg(args, 0);
    let time = if t_arg.is_undefined() {
        IsoTime::default()
    } else {
        super::plain_time::to_temporal_time(cx, t_arg, Overflow::Constrain)?
    };
    let out = IsoDateTime { date: dt.date, time };
    if !iso_dt_within_limits(out) {
        return Err(cx.vm.range_error("PlainDateTime out of range"));
    }
    Ok(alloc_temporal_default(cx.vm, PROTO_PLAIN_DATE_TIME, TemporalObj::PlainDateTime { dt: out, cal }))
}

fn with_calendar(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (dt, _) = require_dt(cx, this)?;
    let cal = to_calendar_id(cx, arg(args, 0))?;
    Ok(alloc_temporal_default(cx.vm, PROTO_PLAIN_DATE_TIME, TemporalObj::PlainDateTime { dt, cal }))
}

fn diff(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue], is_since: bool) -> JsResult<JsValue> {
    let (dt1, cal1) = require_dt(cx, this)?;
    let (dt2, cal2) = to_temporal_dt(cx, arg(args, 0), JsValue::UNDEFINED)?;
    let opts = get_options_obj(cx, arg(args, 1))?;
    if cal1 != cal2 {
        return Err(cx.vm.range_error("Calendars must match for PlainDateTime difference"));
    }
    let ds = get_difference_settings(cx, opts, UnitGroup::DateTime, Unit::Day, Unit::Nanosecond, is_since)?;
    let mut dur = difference_date_times(cal1, dt1, dt2, ds.largest, ds.smallest, ds.increment as i128, ds.mode)
        .map_err(|e| cx.vm.range_error(e))?;
    if is_since {
        dur = dur.negated();
    }
    Ok(alloc_temporal_default(cx.vm, PROTO_DURATION, TemporalObj::Duration(dur)))
}

fn round(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (dt, cal) = require_dt(cx, this)?;
    let arg0 = arg(args, 0);
    let (opts, direct_u) = if arg0.is_string() {
        (None, Some(arg0))
    } else if arg0.is_object() {
        (Some(arg0), None)
    } else {
        return Err(cx.vm.type_error("PlainDateTime.prototype.round requires a unit or options object"));
    };
    let inc = get_rounding_increment_option(cx, opts)?;
    let mode = get_rounding_mode_option(cx, opts, RoundingMode::HalfExpand)?;
    let su = if let Some(uv) = direct_u {
        let s = cx.to_string(uv)?;
        Unit::parse(&s).ok_or_else(|| cx.vm.range_error("Invalid smallestUnit"))?
    } else {
        get_unit_option(cx, opts, "smallestUnit", UnitGroup::DateTime, false, true)?.unwrap()
    };
    if su.is_calendar() {
        return Err(cx.vm.range_error("Invalid smallestUnit for PlainDateTime.round"));
    }
    if su == Unit::Day {
        if inc != 1 {
            return Err(cx.vm.range_error("roundingIncrement must be 1 for day"));
        }
    } else {
        validate_rounding_increment(cx, inc, su.max_time_increment().unwrap() as u64, false)?;
    }
    let out = round_date_time(dt, su, inc as i128, mode).map_err(|e| cx.vm.range_error(e))?;
    Ok(alloc_temporal_default(cx.vm, PROTO_PLAIN_DATE_TIME, TemporalObj::PlainDateTime { dt: out, cal }))
}

fn equals(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (a, c1) = require_dt(cx, this)?;
    let (b, c2) = to_temporal_dt(cx, arg(args, 0), JsValue::UNDEFINED)?;
    Ok(JsValue::from_bool(a == b && c1 == c2))
}

fn to_zoned_dt(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (dt, cal) = require_dt(cx, this)?;
    let tz = to_timezone_id(cx, arg(args, 0))?;
    let opts = get_options_obj(cx, arg(args, 1))?;
    let disamb = get_disambiguation_option(cx, opts)?;
    let epoch_ns = tz
        .disambiguate(epoch_ns_from_dt(dt), disamb.as_str())
        .map_err(|e| cx.vm.range_error(e))?;
    if !instant_within_limits(epoch_ns) {
        return Err(cx.vm.range_error("ZonedDateTime out of range"));
    }
    Ok(alloc_temporal_default(cx.vm, PROTO_ZONED_DATE_TIME, TemporalObj::ZonedDateTime { epoch_ns, tz, cal }))
}

fn to_string_m(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (dt, cal) = require_dt(cx, this)?;
    let opts = get_options_obj(cx, arg(args, 0))?;
    let show_cal = get_show_calendar_option(cx, opts)?;
    let (prec, _, mode) = to_string_precision(cx, opts, true)?;
    let out = match precision_round_inc_ns(prec) {
        Some(inc) => {
            let (days, time) = round_time(dt.time, Unit::Nanosecond, inc, mode);
            let base = epoch_days_from_ymd(dt.date.year as i64, dt.date.month as i64, dt.date.day as i64) as i128 + days;
            let r = IsoDateTime { date: ymd_from_epoch_days(base as i64), time };
            if !iso_dt_within_limits(r) {
                return Err(cx.vm.range_error("PlainDateTime out of range"));
            }
            r
        }
        None => dt,
    };
    let s = format!(
        "{}T{}{}",
        format_iso_date(out.date),
        format_iso_time(out.time, prec),
        format_cal_annotation(show_cal, cal)
    );
    Ok(cx.vm.new_string(&s))
}

fn to_json(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (dt, cal) = require_dt(cx, this)?;
    let s = format!(
        "{}T{}{}",
        format_iso_date(dt.date),
        format_iso_time(dt.time, Precision::Auto),
        format_cal_annotation(ShowCalendar::Auto, cal)
    );
    Ok(cx.vm.new_string(&s))
}

pub(super) fn install(vm: &mut Vm, ns: ObjId) {
    define_temporal_type(
        vm,
        ns,
        PROTO_PLAIN_DATE_TIME,
        "PlainDateTime",
        3,
        ctor,
        "Temporal.PlainDateTime",
        &[("from", 1, from), ("compare", 2, compare)],
        &[
            ("add", 1, |cx, t, a| add_sub(cx, t, a, false)),
            ("subtract", 1, |cx, t, a| add_sub(cx, t, a, true)),
            ("with", 1, with_m),
            ("withPlainTime", 0, with_plain_time),
            ("withCalendar", 1, with_calendar),
            ("until", 1, |cx, t, a| diff(cx, t, a, false)),
            ("since", 1, |cx, t, a| diff(cx, t, a, true)),
            ("round", 1, round),
            ("equals", 1, equals),
            ("toPlainDate", 0, |cx, t, _| {
                let (dt, cal) = require_dt(cx, t)?;
                Ok(alloc_temporal_default(cx.vm, PROTO_PLAIN_DATE, TemporalObj::PlainDate { date: dt.date, cal }))
            }),
            ("toPlainTime", 0, |cx, t, _| {
                let (dt, _) = require_dt(cx, t)?;
                Ok(alloc_temporal_default(cx.vm, PROTO_PLAIN_TIME, TemporalObj::PlainTime(dt.time)))
            }),
            ("toZonedDateTime", 1, to_zoned_dt),
            ("toString", 0, to_string_m),
            ("toLocaleString", 0, |cx, t, args| {
                let (dt, cal) = require_dt(cx, t)?;
                crate::builtins::intl::datetime::temporal_to_locale_string(cx, &TemporalObj::PlainDateTime { dt, cal }, args)
            }),
            ("toJSON", 0, to_json),
            ("valueOf", 0, value_of_throw),
        ],
        &[
            ("calendarId", |cx, t, _| { let (_, c) = require_dt(cx, t)?; Ok(cx.vm.new_string(c.as_str())) }),
            ("era", |cx, t, _| {
                let (dt, c) = require_dt(cx, t)?;
                Ok(match iso_to_cal(c, dt.date).era { Some(e) => cx.vm.new_string(e), None => JsValue::UNDEFINED })
            }),
            ("eraYear", |cx, t, _| {
                let (dt, c) = require_dt(cx, t)?;
                Ok(match iso_to_cal(c, dt.date).era_year { Some(y) => JsValue::from_i32(y), None => JsValue::UNDEFINED })
            }),
            ("year", |cx, t, _| { let (dt, c) = require_dt(cx, t)?; Ok(JsValue::from_i32(iso_to_cal(c, dt.date).year)) }),
            ("month", |cx, t, _| { let (dt, c) = require_dt(cx, t)?; Ok(JsValue::from_i32(iso_to_cal(c, dt.date).month as i32)) }),
            ("monthCode", |cx, t, _| { let (dt, c) = require_dt(cx, t)?; Ok(cx.vm.new_string(&iso_to_cal(c, dt.date).month_code())) }),
            ("day", |cx, t, _| { let (dt, c) = require_dt(cx, t)?; Ok(JsValue::from_i32(iso_to_cal(c, dt.date).day as i32)) }),
            ("hour", |cx, t, _| Ok(JsValue::from_i32(require_dt(cx, t)?.0.time.hour as i32))),
            ("minute", |cx, t, _| Ok(JsValue::from_i32(require_dt(cx, t)?.0.time.minute as i32))),
            ("second", |cx, t, _| Ok(JsValue::from_i32(require_dt(cx, t)?.0.time.second as i32))),
            ("millisecond", |cx, t, _| Ok(JsValue::from_i32(require_dt(cx, t)?.0.time.ms as i32))),
            ("microsecond", |cx, t, _| Ok(JsValue::from_i32(require_dt(cx, t)?.0.time.us as i32))),
            ("nanosecond", |cx, t, _| Ok(JsValue::from_i32(require_dt(cx, t)?.0.time.ns as i32))),
            ("dayOfWeek", |cx, t, _| Ok(JsValue::from_i32(day_of_week(require_dt(cx, t)?.0.date) as i32))),
            ("dayOfYear", |cx, t, _| { let (dt, c) = require_dt(cx, t)?; Ok(JsValue::from_i32(iso_to_cal(c, dt.date).day_of_year as i32)) }),
            ("weekOfYear", |cx, t, _| {
                let (dt, c) = require_dt(cx, t)?;
                Ok(if c == CalendarId::Iso8601 { JsValue::from_i32(iso_week_of_year(dt.date).0 as i32) } else { JsValue::UNDEFINED })
            }),
            ("yearOfWeek", |cx, t, _| {
                let (dt, c) = require_dt(cx, t)?;
                Ok(if c == CalendarId::Iso8601 { JsValue::from_i32(iso_week_of_year(dt.date).1) } else { JsValue::UNDEFINED })
            }),
            ("daysInWeek", |cx, t, _| { require_dt(cx, t)?; Ok(JsValue::from_i32(7)) }),
            ("daysInMonth", |cx, t, _| { let (dt, c) = require_dt(cx, t)?; Ok(JsValue::from_i32(iso_to_cal(c, dt.date).days_in_month as i32)) }),
            ("daysInYear", |cx, t, _| { let (dt, c) = require_dt(cx, t)?; Ok(JsValue::from_i32(iso_to_cal(c, dt.date).days_in_year as i32)) }),
            ("monthsInYear", |cx, t, _| { let (dt, c) = require_dt(cx, t)?; Ok(JsValue::from_i32(iso_to_cal(c, dt.date).months_in_year as i32)) }),
            ("inLeapYear", |cx, t, _| { let (dt, c) = require_dt(cx, t)?; Ok(JsValue::from_bool(iso_to_cal(c, dt.date).in_leap_year)) }),
        ],
    );
}
