//! `Temporal.PlainDateTime`.

use super::super::arg;
use super::calendars::{
    add_cal_date_time, format_cal_annotation, iso_to_cal, CalendarId,
};
use super::iso::*;
use super::options::*;
use super::parse::*;
use super::rounding::*;
use super::{get_temporal, require_dt, value_of_throw, TemporalKind, TemporalObj};
use crate::error::JsResult;
use crate::value::{JsValue, ObjId};
use crate::vm::{JsContext, Vm};

pub(crate) fn to_temporal_dt(cx: &mut JsContext<'_>, v: JsValue, opts_v: JsValue) -> JsResult<(IsoDateTime, CalendarId)> {
    if let Some(t) = get_temporal(cx.vm, v) {
        let pair = match *t {
            TemporalObj::PlainDateTime { dt, cal } => (dt, cal),
            TemporalObj::PlainDate { date, cal } => (IsoDateTime { date, time: IsoTime::default() }, cal),
            TemporalObj::ZonedDateTime { epoch_ns, tz, cal } => {
                (tz.local_datetime(epoch_ns), cal)
            }
            _ => return Err(cx.vm.type_error("Cannot convert this Temporal object to PlainDateTime")),
        };
        overflow_from_options(cx, opts_v)?;
        return Ok(pair);
    }
    if v.is_string() {
        let s = cx.to_string(v)?;
        let pair = parse_iso_plain_date_time(&s).map_err(|e| cx.vm.range_error(e))?;
        overflow_from_options(cx, opts_v)?;
        return Ok(pair);
    }
    if !v.is_object() {
        return Err(cx.vm.type_error("Temporal.PlainDateTime expects an object or string"));
    }
    let (cal, fields) = FieldSet::PlainDateTime.from_bag(cx, v)?;
    let overflow = overflow_from_options(cx, opts_v)?;
    let date = fields.date.resolve(cal, overflow).map_err(|e| cal_field_err(cx, e))?;
    let time = fields.time(cx, IsoTime::default(), overflow)?;
    let dt = IsoDateTime { date, time };
    if !iso_dt_within_limits(dt) {
        return Err(cx.vm.range_error("PlainDateTime out of range"));
    }
    Ok((dt, cal))
}

fn ctor(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let nt = TemporalKind::PlainDateTime.new_target(cx)?;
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
    TemporalObj::PlainDateTime { dt, cal }.construct(cx, nt)
}

fn from(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (dt, cal) = to_temporal_dt(cx, arg(args, 0), arg(args, 1))?;
    Ok(TemporalObj::PlainDateTime { dt, cal }.alloc(cx.vm))
}

fn compare(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (a, _) = to_temporal_dt(cx, arg(args, 0), JsValue::UNDEFINED)?;
    let (b, _) = to_temporal_dt(cx, arg(args, 1), JsValue::UNDEFINED)?;
    Ok(JsValue::from_i32(a.cmp(&b) as i32))
}

fn add_sub(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue], negate: bool) -> JsResult<JsValue> {
    let (dt, cal) = require_dt(cx, this)?;
    let mut dur = super::duration::to_temporal_duration(cx, arg(args, 0))?;
    if negate {
        dur = dur.negated();
    }
    let overflow = overflow_from_options(cx, arg(args, 1))?;
    let out = add_cal_date_time(cal, dt, dur, overflow).map_err(|e| cx.vm.range_error(e))?;
    Ok(TemporalObj::PlainDateTime { dt: out, cal }.alloc(cx.vm))
}

fn with_m(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (dt, cal) = require_dt(cx, this)?;
    let mut fields = FieldSet::PlainDateTime.partial(cx, arg(args, 0), cal)?;
    let overflow = overflow_from_options(cx, arg(args, 1))?;
    fields.date.merge(iso_to_cal(cal, dt.date));
    let date = fields.date.resolve(cal, overflow).map_err(|e| cal_field_err(cx, e))?;
    let time = fields.time(cx, dt.time, overflow)?;
    let out = IsoDateTime { date, time };
    if !iso_dt_within_limits(out) {
        return Err(cx.vm.range_error("PlainDateTime out of range"));
    }
    Ok(TemporalObj::PlainDateTime { dt: out, cal }.alloc(cx.vm))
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
    Ok(TemporalObj::PlainDateTime { dt: out, cal }.alloc(cx.vm))
}

fn with_calendar(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (dt, _) = require_dt(cx, this)?;
    let cal = to_calendar_id(cx, arg(args, 0))?;
    Ok(TemporalObj::PlainDateTime { dt, cal }.alloc(cx.vm))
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
    Ok(TemporalObj::Duration(dur).alloc(cx.vm))
}

fn round(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (dt, cal) = require_dt(cx, this)?;
    let (su, inc, mode) = RoundTarget::PlainDateTime.settings(cx, arg(args, 0))?;
    let out = round_date_time(dt, su, inc as i128, mode).map_err(|e| cx.vm.range_error(e))?;
    Ok(TemporalObj::PlainDateTime { dt: out, cal }.alloc(cx.vm))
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
    Ok(TemporalObj::ZonedDateTime { epoch_ns, tz, cal }.alloc(cx.vm))
}

fn to_string_m(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (dt, cal) = require_dt(cx, this)?;
    let opts = get_options_obj(cx, arg(args, 0))?;
    let show_cal = get_show_calendar_option(cx, opts)?;
    let (prec, mode) = to_string_precision(cx, opts, true)?;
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
    TemporalKind::PlainDateTime.define(
        vm,
        ns,
        3,
        ctor,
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
                Ok(TemporalObj::PlainDate { date: dt.date, cal }.alloc(cx.vm))
            }),
            ("toPlainTime", 0, |cx, t, _| {
                let (dt, _) = require_dt(cx, t)?;
                Ok(TemporalObj::PlainTime(dt.time).alloc(cx.vm))
            }),
            ("toZonedDateTime", 1, to_zoned_dt),
            ("toString", 0, to_string_m),
            ("toLocaleString", 0, |cx, t, args| TemporalKind::PlainDateTime.to_locale_string(cx, t, args)),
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
