//! `Temporal.ZonedDateTime`.

use super::super::arg;
use super::calendars::{format_cal_annotation, iso_to_cal, CalendarId};
use super::iso::*;
use super::options::*;
use super::parse::*;
use super::rounding::*;
use super::{get_temporal, require_zdt, value_of_throw, TemporalKind, TemporalObj};
use crate::bigint::JsBigInt;
use crate::error::JsResult;
use crate::value::{JsValue, ObjId};
use crate::vm::{JsContext, Vm};

pub(crate) fn to_temporal_zdt(cx: &mut JsContext<'_>, v: JsValue, opts_v: JsValue) -> JsResult<(i128, TimeZone, CalendarId)> {
    if let Some(&TemporalObj::ZonedDateTime { epoch_ns, tz, cal }) = get_temporal(cx.vm, v) {
        let opts = get_options_obj(cx, opts_v)?;
        let _ = get_disambiguation_option(cx, opts)?;
        let _ = get_offset_option(cx, opts, "reject")?;
        let _ = get_overflow_option(cx, opts)?;
        return Ok((epoch_ns, tz, cal));
    }
    if v.is_string() {
        let s = cx.to_string(v)?;
        let (p, tz) = parse_iso_zoned_date_time(&s).map_err(|e| cx.vm.range_error(e))?;
        let opts = get_options_obj(cx, opts_v)?;
        let disamb = get_disambiguation_option(cx, opts)?;
        let offset_opt = get_offset_option(cx, opts, "reject")?;
        let _ = get_overflow_option(cx, opts)?;
        if p.time.is_none() && !iso_days_within_range(p.date) {
            return Err(cx.vm.range_error("ZonedDateTime date out of range"));
        }
        let epoch_ns = resolve_zoned_iso(cx, &p, tz, offset_opt, disamb)?;
        return Ok((epoch_ns, tz, p.calendar));
    }
    if !v.is_object() {
        return Err(cx.vm.type_error("Temporal.ZonedDateTime expects an object or string"));
    }
    let (cal, fields) = FieldSet::ZonedDateTime.from_bag(cx, v)?;
    let opts = get_options_obj(cx, opts_v)?;
    let disamb = get_disambiguation_option(cx, opts)?;
    let offset_opt = get_offset_option(cx, opts, "reject")?;
    let overflow = get_overflow_option(cx, opts)?;

    let Some(tz) = fields.time_zone else {
        return Err(cx.vm.type_error("ZonedDateTime property bag missing required timeZone field"));
    };
    let date = fields.date.resolve(cal, overflow).map_err(|e| cal_field_err(cx, e))?;
    let time = fields.time(cx, IsoTime::default(), overflow)?;
    let epoch_ns = resolve_zdt_instant(cx, IsoDateTime { date, time }, tz, fields.offset, offset_opt, disamb, false, false)?;
    Ok((epoch_ns, tz, cal))
}

fn ctor(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let nt = TemporalKind::ZonedDateTime.new_target(cx)?;
    let ns = to_epoch_ns(cx, arg(args, 0))?;
    let tz = require_timezone_ctor_arg(cx, arg(args, 1))?;
    let cal = require_calendar_ctor_arg(cx, arg(args, 2))?;
    TemporalObj::ZonedDateTime { epoch_ns: ns, tz, cal }.construct(cx, nt)
}

fn from(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (epoch_ns, tz, cal) = to_temporal_zdt(cx, arg(args, 0), arg(args, 1))?;
    Ok(TemporalObj::ZonedDateTime { epoch_ns, tz, cal }.alloc(cx.vm))
}

fn compare(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (a, _, _) = to_temporal_zdt(cx, arg(args, 0), JsValue::UNDEFINED)?;
    let (b, _, _) = to_temporal_zdt(cx, arg(args, 1), JsValue::UNDEFINED)?;
    Ok(JsValue::from_i32(a.cmp(&b) as i32))
}

fn add_sub(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue], negate: bool) -> JsResult<JsValue> {
    let (epoch_ns, tz, cal) = require_zdt(cx, this)?;
    let mut dur = super::duration::to_temporal_duration(cx, arg(args, 0))?;
    if negate {
        dur = dur.negated();
    }
    let overflow = overflow_from_options(cx, arg(args, 1))?;
    let out_ns = add_zdt_duration(epoch_ns, tz, cal, dur, overflow).map_err(|e| cx.vm.range_error(e))?;
    Ok(TemporalObj::ZonedDateTime { epoch_ns: out_ns, tz, cal }.alloc(cx.vm))
}

fn with_m(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (epoch_ns, tz, cal) = require_zdt(cx, this)?;
    let mut fields = FieldSet::ZonedDateTime.partial(cx, arg(args, 0), cal)?;
    let opts = get_options_obj(cx, arg(args, 1))?;
    let disamb = get_disambiguation_option(cx, opts)?;
    let offset_opt = get_offset_option(cx, opts, "prefer")?;
    let overflow = get_overflow_option(cx, opts)?;
    let dt = tz.local_datetime(epoch_ns);
    fields.date.merge(iso_to_cal(cal, dt.date));
    let date = fields.date.resolve(cal, overflow).map_err(|e| cal_field_err(cx, e))?;
    let time = fields.time(cx, dt.time, overflow)?;
    let eff_offset = Some(fields.offset.unwrap_or_else(|| tz.offset_ns_at(epoch_ns)));
    let out_ns = resolve_zdt_instant(cx, IsoDateTime { date, time }, tz, eff_offset, offset_opt, disamb, false, false)?;
    Ok(TemporalObj::ZonedDateTime { epoch_ns: out_ns, tz, cal }.alloc(cx.vm))
}

fn with_plain_time(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (epoch_ns, tz, cal) = require_zdt(cx, this)?;
    let t_arg = arg(args, 0);
    let date = tz.local_datetime(epoch_ns).date;
    let out_ns = if t_arg.is_undefined() {
        tz.start_of_day_ns(date).map_err(|e| cx.vm.range_error(e))?
    } else {
        let time = super::plain_time::to_temporal_time(cx, t_arg, Overflow::Constrain)?;
        let ns = tz
            .disambiguate(epoch_ns_from_dt(IsoDateTime { date, time }), "compatible")
            .map_err(|e| cx.vm.range_error(e))?;
        if !instant_within_limits(ns) {
            return Err(cx.vm.range_error("ZonedDateTime out of range"));
        }
        ns
    };
    Ok(TemporalObj::ZonedDateTime { epoch_ns: out_ns, tz, cal }.alloc(cx.vm))
}

fn with_time_zone(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (epoch_ns, _, cal) = require_zdt(cx, this)?;
    let tz = to_timezone_id(cx, arg(args, 0))?;
    Ok(TemporalObj::ZonedDateTime { epoch_ns, tz, cal }.alloc(cx.vm))
}

fn with_calendar(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (epoch_ns, tz, _) = require_zdt(cx, this)?;
    let cal = to_calendar_id(cx, arg(args, 0))?;
    Ok(TemporalObj::ZonedDateTime { epoch_ns, tz, cal }.alloc(cx.vm))
}

fn diff(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue], is_since: bool) -> JsResult<JsValue> {
    let (ns1, tz1, cal1) = require_zdt(cx, this)?;
    let (ns2, tz2, cal2) = to_temporal_zdt(cx, arg(args, 0), JsValue::UNDEFINED)?;
    let opts = get_options_obj(cx, arg(args, 1))?;
    if cal1 != cal2 {
        return Err(cx.vm.range_error("Calendars must match for ZonedDateTime difference"));
    }
    let ds = get_difference_settings(cx, opts, UnitGroup::DateTime, Unit::Hour, Unit::Nanosecond, is_since)?;
    if ds.largest.is_date() && tz1 != tz2 {
        return Err(cx.vm.range_error("Time zones must match for date-unit ZonedDateTime difference"));
    }
    let mut dur = difference_zoned_date_times(ns1, ns2, tz1, cal1, ds.largest, ds.smallest, ds.increment as i128, ds.mode)
        .map_err(|e| cx.vm.range_error(e))?;
    if is_since {
        dur = dur.negated();
    }
    Ok(TemporalObj::Duration(dur).alloc(cx.vm))
}

fn round(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (epoch_ns, tz, cal) = require_zdt(cx, this)?;
    let (su, inc, mode) = RoundTarget::ZonedDateTime.settings(cx, arg(args, 0))?;
    let dt = tz.local_datetime(epoch_ns);
    let start_ns = tz.start_of_day_ns(dt.date).map_err(|e| cx.vm.range_error(e))?;
    let next_d = add_days_to_date_raw(dt.date, 1).map_err(|e| cx.vm.range_error(e))?;
    let end_ns = tz.start_of_day_ns(next_d).map_err(|e| cx.vm.range_error(e))?;
    let day_len = end_ns - start_ns;
    if day_len <= 0 {
        return Err(cx.vm.range_error("Invalid day length for ZonedDateTime.round"));
    }
    let elapsed = epoch_ns - start_ns;
    let out_ns = if su == Unit::Day {
        // TC39 #3312: if a >2h backward transition crossed midnight so `dt.date` repeats
        // after `end_ns = startOfDay(next_d)`, measure progress against the later midnight.
        let eff_day_len = if epoch_ns >= end_ns {
            let later_end = tz
                .disambiguate(epoch_ns_from_dt(IsoDateTime { date: next_d, time: IsoTime::default() }), "later")
                .map_err(|e| cx.vm.range_error(e))?;
            if later_end > epoch_ns { later_end - start_ns } else { day_len }
        } else {
            day_len
        };
        let q = round_rational(elapsed, eff_day_len, mode.as_if_positive());
        if q == 0 { start_ns } else { end_ns }
    } else {
        let inc_ns = su.ns().unwrap() * (inc as i128);
        let rounded = round_to_increment_as_if_positive(elapsed, inc_ns, mode);
        start_ns + rounded
    };
    if !instant_within_limits(out_ns) {
        return Err(cx.vm.range_error("ZonedDateTime out of range"));
    }
    Ok(TemporalObj::ZonedDateTime { epoch_ns: out_ns, tz, cal }.alloc(cx.vm))
}

fn equals(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (ns1, tz1, c1) = require_zdt(cx, this)?;
    let (ns2, tz2, c2) = to_temporal_zdt(cx, arg(args, 0), JsValue::UNDEFINED)?;
    Ok(JsValue::from_bool(ns1 == ns2 && tz1 == tz2 && c1 == c2))
}

fn start_of_day(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (epoch_ns, tz, cal) = require_zdt(cx, this)?;
    let date = tz.local_datetime(epoch_ns).date;
    let out_ns = tz.start_of_day_ns(date).map_err(|e| cx.vm.range_error(e))?;
    Ok(TemporalObj::ZonedDateTime { epoch_ns: out_ns, tz, cal }.alloc(cx.vm))
}

fn get_tz_transition(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (epoch_ns, tz, cal) = require_zdt(cx, this)?;
    let arg0 = arg(args, 0);
    if arg0.is_undefined() {
        return Err(cx.vm.type_error("getTimeZoneTransition requires a direction"));
    }
    let dir = if arg0.is_string() {
        cx.to_string(arg0)?.to_string()
    } else if arg0.is_object() {
        get_str_option(cx, Some(arg0), "direction", &["next", "previous"], None)?
            .ok_or_else(|| cx.vm.range_error("Missing direction option"))?
    } else {
        return Err(cx.vm.type_error("Invalid direction argument"));
    };
    if dir != "next" && dir != "previous" {
        return Err(cx.vm.range_error("direction must be 'next' or 'previous'"));
    }
    match tz.transition(epoch_ns, dir == "next") {
        Some(t_ns) => Ok(TemporalObj::ZonedDateTime { epoch_ns: t_ns, tz, cal }.alloc(cx.vm)),
        None => Ok(JsValue::NULL),
    }
}

fn format_zdt(
    epoch_ns: i128,
    tz: TimeZone,
    cal: CalendarId,
    prec: Precision,
    mode: RoundingMode,
    show_cal: ShowCalendar,
    show_off: ShowOffset,
    show_tz: ShowTimeZone,
) -> String {
    let rounded = match precision_round_inc_ns(prec) {
        Some(inc) => round_to_increment_as_if_positive(epoch_ns, inc, mode),
        None => epoch_ns,
    };
    let dt = tz.local_datetime(rounded);
    let off_str = match show_off {
        ShowOffset::Auto => format_offset_ns_rounded(tz.offset_ns_at(rounded)),
        ShowOffset::Never => String::new(),
    };
    let tz_str = match show_tz {
        ShowTimeZone::Auto => format!("[{}]", tz.id()),
        ShowTimeZone::Critical => format!("[!{}]", tz.id()),
        ShowTimeZone::Never => String::new(),
    };
    format!(
        "{}T{}{off_str}{tz_str}{}",
        format_iso_date(dt.date),
        format_iso_time(dt.time, prec),
        format_cal_annotation(show_cal, cal)
    )
}

fn to_string_m(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (epoch_ns, tz, cal) = require_zdt(cx, this)?;
    let opts = get_options_obj(cx, arg(args, 0))?;
    let show_cal = get_show_calendar_option(cx, opts)?;
    let digits = get_frac_digits_option(cx, opts)?;
    let show_off = get_show_offset_option(cx, opts)?;
    let mode = get_rounding_mode_option(cx, opts, RoundingMode::Trunc)?;
    let su = get_unit_opt_raw(cx, opts, "smallestUnit", false)?;
    let show_tz = get_show_tz_option(cx, opts)?;
    let prec = resolve_to_string_precision(cx, digits, su, true)?;
    let s = format_zdt(epoch_ns, tz, cal, prec, mode, show_cal, show_off, show_tz);
    Ok(cx.vm.new_string(&s))
}

fn to_json(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (epoch_ns, tz, cal) = require_zdt(cx, this)?;
    let s = format_zdt(epoch_ns, tz, cal, Precision::Auto, RoundingMode::Trunc, ShowCalendar::Auto, ShowOffset::Auto, ShowTimeZone::Auto);
    Ok(cx.vm.new_string(&s))
}

pub(super) fn install(vm: &mut Vm, ns: ObjId) {
    TemporalKind::ZonedDateTime.define(
        vm,
        ns,
        2,
        ctor,
        &[("from", 1, from), ("compare", 2, compare)],
        &[
            ("add", 1, |cx, t, a| add_sub(cx, t, a, false)),
            ("subtract", 1, |cx, t, a| add_sub(cx, t, a, true)),
            ("with", 1, with_m),
            ("withPlainTime", 0, with_plain_time),
            ("withTimeZone", 1, with_time_zone),
            ("withCalendar", 1, with_calendar),
            ("until", 1, |cx, t, a| diff(cx, t, a, false)),
            ("since", 1, |cx, t, a| diff(cx, t, a, true)),
            ("round", 1, round),
            ("equals", 1, equals),
            ("startOfDay", 0, start_of_day),
            ("getTimeZoneTransition", 1, get_tz_transition),
            ("toInstant", 0, |cx, t, _| {
                let (ns, _, _) = require_zdt(cx, t)?;
                Ok(TemporalObj::Instant(ns).alloc(cx.vm))
            }),
            ("toPlainDate", 0, |cx, t, _| {
                let (ns, tz, cal) = require_zdt(cx, t)?;
                Ok(TemporalObj::PlainDate { date: tz.local_datetime(ns).date, cal }.alloc(cx.vm))
            }),
            ("toPlainTime", 0, |cx, t, _| {
                let (ns, tz, _) = require_zdt(cx, t)?;
                Ok(TemporalObj::PlainTime(tz.local_datetime(ns).time).alloc(cx.vm))
            }),
            ("toPlainDateTime", 0, |cx, t, _| {
                let (ns, tz, cal) = require_zdt(cx, t)?;
                Ok(TemporalObj::PlainDateTime { dt: tz.local_datetime(ns), cal }.alloc(cx.vm))
            }),
            ("toString", 0, to_string_m),
            ("toLocaleString", 0, |cx, t, args| TemporalKind::ZonedDateTime.to_locale_string(cx, t, args)),
            ("toJSON", 0, to_json),
            ("valueOf", 0, value_of_throw),
        ],
        &[
            ("calendarId", |cx, t, _| { let (_, _, c) = require_zdt(cx, t)?; Ok(cx.vm.new_string(c.as_str())) }),
            ("timeZoneId", |cx, t, _| { let (_, tz, _) = require_zdt(cx, t)?; Ok(cx.vm.new_string(&tz.id())) }),
            ("era", |cx, t, _| {
                let (n, z, c) = require_zdt(cx, t)?;
                Ok(match iso_to_cal(c, z.local_datetime(n).date).era { Some(e) => cx.vm.new_string(e), None => JsValue::UNDEFINED })
            }),
            ("eraYear", |cx, t, _| {
                let (n, z, c) = require_zdt(cx, t)?;
                Ok(match iso_to_cal(c, z.local_datetime(n).date).era_year { Some(y) => JsValue::from_i32(y), None => JsValue::UNDEFINED })
            }),
            ("year", |cx, t, _| { let (n, z, c) = require_zdt(cx, t)?; Ok(JsValue::from_i32(iso_to_cal(c, z.local_datetime(n).date).year)) }),
            ("month", |cx, t, _| { let (n, z, c) = require_zdt(cx, t)?; Ok(JsValue::from_i32(iso_to_cal(c, z.local_datetime(n).date).month as i32)) }),
            ("monthCode", |cx, t, _| { let (n, z, c) = require_zdt(cx, t)?; Ok(cx.vm.new_string(&iso_to_cal(c, z.local_datetime(n).date).month_code())) }),
            ("day", |cx, t, _| { let (n, z, c) = require_zdt(cx, t)?; Ok(JsValue::from_i32(iso_to_cal(c, z.local_datetime(n).date).day as i32)) }),
            ("hour", |cx, t, _| { let (n, z, _) = require_zdt(cx, t)?; Ok(JsValue::from_i32(z.local_datetime(n).time.hour as i32)) }),
            ("minute", |cx, t, _| { let (n, z, _) = require_zdt(cx, t)?; Ok(JsValue::from_i32(z.local_datetime(n).time.minute as i32)) }),
            ("second", |cx, t, _| { let (n, z, _) = require_zdt(cx, t)?; Ok(JsValue::from_i32(z.local_datetime(n).time.second as i32)) }),
            ("millisecond", |cx, t, _| { let (n, z, _) = require_zdt(cx, t)?; Ok(JsValue::from_i32(z.local_datetime(n).time.ms as i32)) }),
            ("microsecond", |cx, t, _| { let (n, z, _) = require_zdt(cx, t)?; Ok(JsValue::from_i32(z.local_datetime(n).time.us as i32)) }),
            ("nanosecond", |cx, t, _| { let (n, z, _) = require_zdt(cx, t)?; Ok(JsValue::from_i32(z.local_datetime(n).time.ns as i32)) }),
            ("epochMilliseconds", |cx, t, _| { let (n, _, _) = require_zdt(cx, t)?; Ok(JsValue::number(n.div_euclid(NS_PER_MS) as f64)) }),
            ("epochNanoseconds", |cx, t, _| { let (n, _, _) = require_zdt(cx, t)?; cx.vm.new_bigint(JsBigInt::from_i128(n)) }),
            ("dayOfWeek", |cx, t, _| { let (n, z, _) = require_zdt(cx, t)?; Ok(JsValue::from_i32(day_of_week(z.local_datetime(n).date) as i32)) }),
            ("dayOfYear", |cx, t, _| { let (n, z, c) = require_zdt(cx, t)?; Ok(JsValue::from_i32(iso_to_cal(c, z.local_datetime(n).date).day_of_year as i32)) }),
            ("weekOfYear", |cx, t, _| {
                let (n, z, c) = require_zdt(cx, t)?;
                Ok(if c == CalendarId::Iso8601 { JsValue::from_i32(iso_week_of_year(z.local_datetime(n).date).0 as i32) } else { JsValue::UNDEFINED })
            }),
            ("yearOfWeek", |cx, t, _| {
                let (n, z, c) = require_zdt(cx, t)?;
                Ok(if c == CalendarId::Iso8601 { JsValue::from_i32(iso_week_of_year(z.local_datetime(n).date).1) } else { JsValue::UNDEFINED })
            }),
            ("hoursInDay", |cx, t, _| {
                let (n, z, _) = require_zdt(cx, t)?;
                let d = z.local_datetime(n).date;
                let start_ns = z.start_of_day_ns(d).map_err(|e| cx.vm.range_error(e))?;
                let next_d = add_days_to_date_raw(d, 1).map_err(|e| cx.vm.range_error(e))?;
                let end_ns = z.start_of_day_ns(next_d).map_err(|e| cx.vm.range_error(e))?;
                let diff = end_ns - start_ns;
                if diff <= 0 {
                    return Err(cx.vm.range_error("Day length must be positive"));
                }
                Ok(JsValue::number(exact_ratio_f64(diff, NS_PER_HOUR)))
            }),
            ("daysInWeek", |cx, t, _| { require_zdt(cx, t)?; Ok(JsValue::from_i32(7)) }),
            ("daysInMonth", |cx, t, _| { let (n, z, c) = require_zdt(cx, t)?; Ok(JsValue::from_i32(iso_to_cal(c, z.local_datetime(n).date).days_in_month as i32)) }),
            ("daysInYear", |cx, t, _| { let (n, z, c) = require_zdt(cx, t)?; Ok(JsValue::from_i32(iso_to_cal(c, z.local_datetime(n).date).days_in_year as i32)) }),
            ("monthsInYear", |cx, t, _| { let (n, z, c) = require_zdt(cx, t)?; Ok(JsValue::from_i32(iso_to_cal(c, z.local_datetime(n).date).months_in_year as i32)) }),
            ("inLeapYear", |cx, t, _| { let (n, z, c) = require_zdt(cx, t)?; Ok(JsValue::from_bool(iso_to_cal(c, z.local_datetime(n).date).in_leap_year)) }),
            ("offsetNanoseconds", |cx, t, _| { let (n, z, _) = require_zdt(cx, t)?; Ok(JsValue::number(z.offset_ns_at(n) as f64)) }),
            ("offset", |cx, t, _| { let (n, z, _) = require_zdt(cx, t)?; Ok(cx.vm.new_string(&format_offset_ns(z.offset_ns_at(n)))) }),
        ],
    );
}
