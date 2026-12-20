//! `Temporal.PlainDate`.

use super::super::arg;
use super::calendars::{cal_date_add, format_cal_annotation, iso_to_cal, CalendarId};
use super::iso::*;
use super::options::*;
use super::parse::*;
use super::rounding::*;
use super::{get_temporal, require_date, value_of_throw, TemporalKind, TemporalObj};
use crate::error::JsResult;
use crate::value::{JsValue, ObjId};
use crate::vm::{JsContext, Vm};

pub(crate) fn to_temporal_date(cx: &mut JsContext<'_>, v: JsValue, opts_v: JsValue) -> JsResult<(IsoDate, CalendarId)> {
    if let Some(t) = get_temporal(cx.vm, v) {
        let pair = match *t {
            TemporalObj::PlainDate { date, cal } => (date, cal),
            TemporalObj::PlainDateTime { dt, cal } => (dt.date, cal),
            TemporalObj::ZonedDateTime { epoch_ns, tz, cal } => {
                (tz.local_datetime(epoch_ns).date, cal)
            }
            _ => return Err(cx.vm.type_error("Cannot convert this Temporal object to PlainDate")),
        };
        overflow_from_options(cx, opts_v)?;
        return Ok(pair);
    }
    if v.is_string() {
        let s = cx.to_string(v)?;
        let pair = parse_iso_plain_date(&s).map_err(|e| cx.vm.range_error(e))?;
        overflow_from_options(cx, opts_v)?;
        return Ok(pair);
    }
    if !v.is_object() {
        return Err(cx.vm.type_error("Temporal.PlainDate expects a PlainDate, object, or string"));
    }
    let (cal, fields) = FieldSet::PlainDate.from_bag(cx, v)?;
    let overflow = overflow_from_options(cx, opts_v)?;
    let d = fields.date.resolve(cal, overflow).map_err(|e| cal_field_err(cx, e))?;
    if !iso_date_within_limits(d) {
        return Err(cx.vm.range_error("PlainDate out of range"));
    }
    Ok((d, cal))
}

fn ctor(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let nt = TemporalKind::PlainDate.new_target(cx)?;
    let y = to_int_trunc(cx, arg(args, 0))?;
    let m = to_int_trunc(cx, arg(args, 1))?;
    let d = to_int_trunc(cx, arg(args, 2))?;
    let cal = require_calendar_ctor_arg(cx, arg(args, 3))?;
    let date = regulate_iso_date(y, m, d, Overflow::Reject).map_err(|e| cx.vm.range_error(e))?;
    if !iso_date_within_limits(date) {
        return Err(cx.vm.range_error("PlainDate out of range"));
    }
    TemporalObj::PlainDate { date, cal }.construct(cx, nt)
}

fn from(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (date, cal) = to_temporal_date(cx, arg(args, 0), arg(args, 1))?;
    Ok(TemporalObj::PlainDate { date, cal }.alloc(cx.vm))
}

fn compare(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (a, _) = to_temporal_date(cx, arg(args, 0), JsValue::UNDEFINED)?;
    let (b, _) = to_temporal_date(cx, arg(args, 1), JsValue::UNDEFINED)?;
    Ok(JsValue::from_i32(a.cmp(&b) as i32))
}

fn add_sub(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue], negate: bool) -> JsResult<JsValue> {
    let (d, cal) = require_date(cx, this)?;
    let mut dur = super::duration::to_temporal_duration(cx, arg(args, 0))?;
    if negate {
        dur = dur.negated();
    }
    let overflow = overflow_from_options(cx, arg(args, 1))?;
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
    Ok(TemporalObj::PlainDate { date: out, cal }.alloc(cx.vm))
}

fn with_m(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (d, cal) = require_date(cx, this)?;
    let mut fields = FieldSet::PlainDate.partial(cx, arg(args, 0), cal)?;
    let overflow = overflow_from_options(cx, arg(args, 1))?;
    fields.date.merge(iso_to_cal(cal, d));
    let out = fields.date.resolve(cal, overflow).map_err(|e| cal_field_err(cx, e))?;
    if !iso_date_within_limits(out) {
        return Err(cx.vm.range_error("PlainDate out of range"));
    }
    Ok(TemporalObj::PlainDate { date: out, cal }.alloc(cx.vm))
}

fn with_calendar(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (date, _) = require_date(cx, this)?;
    let cal = to_calendar_id(cx, arg(args, 0))?;
    Ok(TemporalObj::PlainDate { date, cal }.alloc(cx.vm))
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
    Ok(TemporalObj::Duration(dur).alloc(cx.vm))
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
    Ok(TemporalObj::PlainDateTime { dt, cal }.alloc(cx.vm))
}

fn to_plain_ym(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (d, cal) = require_date(cx, this)?;
    let ref_d = if cal == CalendarId::Iso8601 {
        IsoDate { year: d.year, month: d.month, day: 1 }
    } else {
        iso_to_cal(cal, d).first_of_month(cal)
            .map_err(|e| cal_field_err(cx, e))?
    };
    Ok(TemporalObj::PlainYearMonth { date: ref_d, cal }.alloc(cx.vm))
}

fn to_plain_md(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (d, cal) = require_date(cx, this)?;
    let ref_d = if cal == CalendarId::Iso8601 {
        IsoDate { year: 1972, month: d.month, day: d.day }
    } else {
        iso_to_cal(cal, d).reference_month_day(cal)
            .map_err(|e| cal_field_err(cx, e))?
    };
    Ok(TemporalObj::PlainMonthDay { date: ref_d, cal }.alloc(cx.vm))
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
    Ok(TemporalObj::ZonedDateTime { epoch_ns, tz, cal }.alloc(cx.vm))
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
    TemporalKind::PlainDate.define(
        vm,
        ns,
        3,
        ctor,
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
            ("toLocaleString", 0, |cx, t, args| TemporalKind::PlainDate.to_locale_string(cx, t, args)),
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
