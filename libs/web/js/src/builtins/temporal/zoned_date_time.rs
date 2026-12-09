//! `Temporal.ZonedDateTime`.

use super::super::arg;
use super::calendars::{cal_date_from_fields, format_cal_annotation, iso_to_cal, CalendarId};
use super::iso::*;
use super::options::*;
use super::parse::*;
use super::rounding::*;
use super::{
    alloc_temporal, alloc_temporal_default, define_temporal_type, get_temporal, value_of_throw,
    TemporalObj, PROTO_DURATION, PROTO_INSTANT, PROTO_PLAIN_DATE, PROTO_PLAIN_DATE_TIME,
    PROTO_PLAIN_TIME, PROTO_ZONED_DATE_TIME,
};
use crate::bigint::JsBigInt;
use crate::error::JsResult;
use crate::value::{JsValue, ObjId};
use crate::vm::{JsContext, Vm};

fn require_zdt(cx: &mut JsContext<'_>, this: JsValue) -> JsResult<(i128, TimeZone, CalendarId)> {
    match get_temporal(cx.vm, this) {
        Some(TemporalObj::ZonedDateTime { epoch_ns, tz, cal }) => Ok((*epoch_ns, *tz, *cal)),
        _ => Err(cx.vm.type_error("Incompatible Temporal.ZonedDateTime receiver")),
    }
}

fn local_dt(epoch_ns: i128, tz: TimeZone) -> IsoDateTime {
    dt_from_epoch_ns(epoch_ns + tz.offset_ns_at(epoch_ns) as i128)
}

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
        let (p, tz, cal) = parse_iso_zoned_date_time(&s).map_err(|e| cx.vm.range_error(e))?;
        let opts = get_options_obj(cx, opts_v)?;
        let disamb = get_disambiguation_option(cx, opts)?;
        let offset_opt = get_offset_option(cx, opts, "reject")?;
        let _ = get_overflow_option(cx, opts)?;
        let date = p.date.ok_or_else(|| cx.vm.range_error("Missing date"))?;
        let epoch_ns = if let Some(time) = p.time {
            resolve_zdt_instant(
                cx,
                IsoDateTime { date, time },
                tz,
                p.offset_ns,
                offset_opt,
                disamb,
                p.z,
                !p.offset_has_subminute,
            )?
        } else {
            if !iso_days_within_range(date) {
                return Err(cx.vm.range_error("ZonedDateTime date out of range"));
            }
            tz.start_of_day_ns(date).map_err(|e| cx.vm.range_error(e))?
        };
        return Ok((epoch_ns, tz, cal));
    }
    if !v.is_object() {
        return Err(cx.vm.type_error("Temporal.ZonedDateTime expects an object or string"));
    }
    // Alphabetical read order: calendar, day, [era, eraYear], hour, microsecond, millisecond, minute, month, monthCode, nanosecond, offset, second, timeZone, year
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
    let off_v = cx.get_named(v, "offset")?;
    let parsed_offset = if off_v.is_undefined() { None } else { Some(to_offset_string_prop(cx, off_v)?) };
    let sec_v = cx.get_named(v, "second")?;
    let sec = if sec_v.is_undefined() { 0 } else { to_int_trunc(cx, sec_v)? };
    let tz_v = cx.get_named(v, "timeZone")?;
    let tz = if tz_v.is_undefined() { None } else { Some(to_timezone_id(cx, tz_v)?) };
    let year_v = cx.get_named(v, "year")?;
    let year = if year_v.is_undefined() { None } else { Some(to_int_trunc(cx, year_v)?) };

    let opts = get_options_obj(cx, opts_v)?;
    let disamb = get_disambiguation_option(cx, opts)?;
    let offset_opt = get_offset_option(cx, opts, "reject")?;
    let overflow = get_overflow_option(cx, opts)?;

    let Some(tz) = tz else {
        return Err(cx.vm.type_error("ZonedDateTime property bag missing required timeZone field"));
    };
    let date = cal_date_from_fields(cal, year, era.as_deref(), era_year, m_num, m_code.as_deref(), day, overflow)
        .map_err(|e| cal_field_err(cx, e))?;
    let time = regulate_iso_time(h, min, sec, ms, us, ns, overflow).map_err(|e| cx.vm.range_error(e))?;
    let epoch_ns = resolve_zdt_instant(cx, IsoDateTime { date, time }, tz, parsed_offset, offset_opt, disamb, false, false)?;
    Ok((epoch_ns, tz, cal))
}

fn ctor(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let nt = cx.vm.native_new_target;
    if nt.is_undefined() {
        return Err(cx.vm.type_error("Temporal.ZonedDateTime requires 'new'"));
    }
    let ns = to_epoch_ns(cx, arg(args, 0))?;
    let tz = require_timezone_ctor_arg(cx, arg(args, 1))?;
    let cal = require_calendar_ctor_arg(cx, arg(args, 2))?;
    alloc_temporal(cx, PROTO_ZONED_DATE_TIME, nt, TemporalObj::ZonedDateTime { epoch_ns: ns, tz, cal })
}

fn from(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (epoch_ns, tz, cal) = to_temporal_zdt(cx, arg(args, 0), arg(args, 1))?;
    Ok(alloc_temporal_default(cx.vm, PROTO_ZONED_DATE_TIME, TemporalObj::ZonedDateTime { epoch_ns, tz, cal }))
}

fn compare(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (a, _, _) = to_temporal_zdt(cx, arg(args, 0), JsValue::UNDEFINED)?;
    let (b, _, _) = to_temporal_zdt(cx, arg(args, 1), JsValue::UNDEFINED)?;
    Ok(JsValue::from_i32(match a.cmp(&b) {
        std::cmp::Ordering::Less => -1,
        std::cmp::Ordering::Equal => 0,
        std::cmp::Ordering::Greater => 1,
    }))
}

fn add_sub(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue], negate: bool) -> JsResult<JsValue> {
    let (epoch_ns, tz, cal) = require_zdt(cx, this)?;
    let mut dur = super::duration::to_temporal_duration(cx, arg(args, 0))?;
    if negate {
        dur = dur.negated();
    }
    let opts = get_options_obj(cx, arg(args, 1))?;
    let overflow = get_overflow_option(cx, opts)?;
    let out_ns = add_zdt_duration(epoch_ns, tz, cal, dur, overflow).map_err(|e| cx.vm.range_error(e))?;
    Ok(alloc_temporal_default(cx.vm, PROTO_ZONED_DATE_TIME, TemporalObj::ZonedDateTime { epoch_ns: out_ns, tz, cal }))
}

fn with_m(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (epoch_ns, tz, cal) = require_zdt(cx, this)?;
    let bag = arg(args, 0);
    if !bag.is_object() {
        return Err(cx.vm.type_error("ZonedDateTime.prototype.with requires an object"));
    }
    reject_temporal_like_object(cx, bag)?;
    let dt = local_dt(epoch_ns, tz);
    // Alphabetical read order: day, [era, eraYear], hour, microsecond, millisecond, minute, month, monthCode, nanosecond, offset, second, year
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
    let off_v = cx.get_named(bag, "offset")?;
    let parsed_offset = if off_v.is_undefined() { None } else { Some(to_offset_string_prop(cx, off_v)?) };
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
        && parsed_offset.is_none()
        && sec.is_none()
        && year.is_none()
    {
        return Err(cx.vm.type_error("ZonedDateTime.prototype.with requires at least one field"));
    }

    let opts = get_options_obj(cx, arg(args, 1))?;
    let disamb = get_disambiguation_option(cx, opts)?;
    let offset_opt = get_offset_option(cx, opts, "prefer")?;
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
    let eff_offset = Some(parsed_offset.unwrap_or_else(|| tz.offset_ns_at(epoch_ns)));
    let out_ns = resolve_zdt_instant(cx, IsoDateTime { date, time }, tz, eff_offset, offset_opt, disamb, false, false)?;
    Ok(alloc_temporal_default(cx.vm, PROTO_ZONED_DATE_TIME, TemporalObj::ZonedDateTime { epoch_ns: out_ns, tz, cal }))
}

fn with_plain_time(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (epoch_ns, tz, cal) = require_zdt(cx, this)?;
    let t_arg = arg(args, 0);
    let date = local_dt(epoch_ns, tz).date;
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
    Ok(alloc_temporal_default(cx.vm, PROTO_ZONED_DATE_TIME, TemporalObj::ZonedDateTime { epoch_ns: out_ns, tz, cal }))
}

fn with_time_zone(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (epoch_ns, _, cal) = require_zdt(cx, this)?;
    let tz = to_timezone_id(cx, arg(args, 0))?;
    Ok(alloc_temporal_default(cx.vm, PROTO_ZONED_DATE_TIME, TemporalObj::ZonedDateTime { epoch_ns, tz, cal }))
}

fn with_calendar(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (epoch_ns, tz, _) = require_zdt(cx, this)?;
    let cal = to_calendar_id(cx, arg(args, 0))?;
    Ok(alloc_temporal_default(cx.vm, PROTO_ZONED_DATE_TIME, TemporalObj::ZonedDateTime { epoch_ns, tz, cal }))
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
    Ok(alloc_temporal_default(cx.vm, PROTO_DURATION, TemporalObj::Duration(dur)))
}

fn round(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (epoch_ns, tz, cal) = require_zdt(cx, this)?;
    let arg0 = arg(args, 0);
    let (opts, direct_u) = if arg0.is_string() {
        (None, Some(arg0))
    } else if arg0.is_object() {
        (Some(arg0), None)
    } else {
        return Err(cx.vm.type_error("ZonedDateTime.prototype.round requires a unit or options object"));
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
        return Err(cx.vm.range_error("Invalid smallestUnit for ZonedDateTime.round"));
    }
    if su == Unit::Day {
        if inc != 1 {
            return Err(cx.vm.range_error("roundingIncrement must be 1 for day"));
        }
    } else {
        validate_rounding_increment(cx, inc, su.max_time_increment().unwrap() as u64, false)?;
    }
    let dt = local_dt(epoch_ns, tz);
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
    Ok(alloc_temporal_default(cx.vm, PROTO_ZONED_DATE_TIME, TemporalObj::ZonedDateTime { epoch_ns: out_ns, tz, cal }))
}

fn equals(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (ns1, tz1, c1) = require_zdt(cx, this)?;
    let (ns2, tz2, c2) = to_temporal_zdt(cx, arg(args, 0), JsValue::UNDEFINED)?;
    Ok(JsValue::from_bool(ns1 == ns2 && tz1 == tz2 && c1 == c2))
}

fn start_of_day(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (epoch_ns, tz, cal) = require_zdt(cx, this)?;
    let date = local_dt(epoch_ns, tz).date;
    let out_ns = tz.start_of_day_ns(date).map_err(|e| cx.vm.range_error(e))?;
    Ok(alloc_temporal_default(cx.vm, PROTO_ZONED_DATE_TIME, TemporalObj::ZonedDateTime { epoch_ns: out_ns, tz, cal }))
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
        Some(t_ns) => Ok(alloc_temporal_default(cx.vm, PROTO_ZONED_DATE_TIME, TemporalObj::ZonedDateTime { epoch_ns: t_ns, tz, cal })),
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
    let dt = local_dt(rounded, tz);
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
    let (prec, _) = resolve_to_string_precision(cx, digits, su, true)?;
    let s = format_zdt(epoch_ns, tz, cal, prec, mode, show_cal, show_off, show_tz);
    Ok(cx.vm.new_string(&s))
}

fn to_json(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (epoch_ns, tz, cal) = require_zdt(cx, this)?;
    let s = format_zdt(epoch_ns, tz, cal, Precision::Auto, RoundingMode::Trunc, ShowCalendar::Auto, ShowOffset::Auto, ShowTimeZone::Auto);
    Ok(cx.vm.new_string(&s))
}

pub(super) fn install(vm: &mut Vm, ns: ObjId) {
    define_temporal_type(
        vm,
        ns,
        PROTO_ZONED_DATE_TIME,
        "ZonedDateTime",
        2,
        ctor,
        "Temporal.ZonedDateTime",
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
                Ok(alloc_temporal_default(cx.vm, PROTO_INSTANT, TemporalObj::Instant(ns)))
            }),
            ("toPlainDate", 0, |cx, t, _| {
                let (ns, tz, cal) = require_zdt(cx, t)?;
                Ok(alloc_temporal_default(cx.vm, PROTO_PLAIN_DATE, TemporalObj::PlainDate { date: local_dt(ns, tz).date, cal }))
            }),
            ("toPlainTime", 0, |cx, t, _| {
                let (ns, tz, _) = require_zdt(cx, t)?;
                Ok(alloc_temporal_default(cx.vm, PROTO_PLAIN_TIME, TemporalObj::PlainTime(local_dt(ns, tz).time)))
            }),
            ("toPlainDateTime", 0, |cx, t, _| {
                let (ns, tz, cal) = require_zdt(cx, t)?;
                Ok(alloc_temporal_default(cx.vm, PROTO_PLAIN_DATE_TIME, TemporalObj::PlainDateTime { dt: local_dt(ns, tz), cal }))
            }),
            ("toString", 0, to_string_m),
            ("toLocaleString", 0, |cx, t, args| {
                let (epoch_ns, tz, cal) = require_zdt(cx, t)?;
                crate::builtins::intl::datetime::temporal_to_locale_string(cx, &TemporalObj::ZonedDateTime { epoch_ns, tz, cal }, args)
            }),
            ("toJSON", 0, to_json),
            ("valueOf", 0, value_of_throw),
        ],
        &[
            ("calendarId", |cx, t, _| { let (_, _, c) = require_zdt(cx, t)?; Ok(cx.vm.new_string(c.as_str())) }),
            ("timeZoneId", |cx, t, _| { let (_, tz, _) = require_zdt(cx, t)?; Ok(cx.vm.new_string(&tz.id())) }),
            ("era", |cx, t, _| {
                let (n, z, c) = require_zdt(cx, t)?;
                Ok(match iso_to_cal(c, local_dt(n, z).date).era { Some(e) => cx.vm.new_string(e), None => JsValue::UNDEFINED })
            }),
            ("eraYear", |cx, t, _| {
                let (n, z, c) = require_zdt(cx, t)?;
                Ok(match iso_to_cal(c, local_dt(n, z).date).era_year { Some(y) => JsValue::from_i32(y), None => JsValue::UNDEFINED })
            }),
            ("year", |cx, t, _| { let (n, z, c) = require_zdt(cx, t)?; Ok(JsValue::from_i32(iso_to_cal(c, local_dt(n, z).date).year)) }),
            ("month", |cx, t, _| { let (n, z, c) = require_zdt(cx, t)?; Ok(JsValue::from_i32(iso_to_cal(c, local_dt(n, z).date).month as i32)) }),
            ("monthCode", |cx, t, _| { let (n, z, c) = require_zdt(cx, t)?; Ok(cx.vm.new_string(&iso_to_cal(c, local_dt(n, z).date).month_code())) }),
            ("day", |cx, t, _| { let (n, z, c) = require_zdt(cx, t)?; Ok(JsValue::from_i32(iso_to_cal(c, local_dt(n, z).date).day as i32)) }),
            ("hour", |cx, t, _| { let (n, z, _) = require_zdt(cx, t)?; Ok(JsValue::from_i32(local_dt(n, z).time.hour as i32)) }),
            ("minute", |cx, t, _| { let (n, z, _) = require_zdt(cx, t)?; Ok(JsValue::from_i32(local_dt(n, z).time.minute as i32)) }),
            ("second", |cx, t, _| { let (n, z, _) = require_zdt(cx, t)?; Ok(JsValue::from_i32(local_dt(n, z).time.second as i32)) }),
            ("millisecond", |cx, t, _| { let (n, z, _) = require_zdt(cx, t)?; Ok(JsValue::from_i32(local_dt(n, z).time.ms as i32)) }),
            ("microsecond", |cx, t, _| { let (n, z, _) = require_zdt(cx, t)?; Ok(JsValue::from_i32(local_dt(n, z).time.us as i32)) }),
            ("nanosecond", |cx, t, _| { let (n, z, _) = require_zdt(cx, t)?; Ok(JsValue::from_i32(local_dt(n, z).time.ns as i32)) }),
            ("epochMilliseconds", |cx, t, _| { let (n, _, _) = require_zdt(cx, t)?; Ok(JsValue::number(n.div_euclid(NS_PER_MS) as f64)) }),
            ("epochNanoseconds", |cx, t, _| { let (n, _, _) = require_zdt(cx, t)?; cx.vm.new_bigint(JsBigInt::from_i128(n)) }),
            ("dayOfWeek", |cx, t, _| { let (n, z, _) = require_zdt(cx, t)?; Ok(JsValue::from_i32(day_of_week(local_dt(n, z).date) as i32)) }),
            ("dayOfYear", |cx, t, _| { let (n, z, c) = require_zdt(cx, t)?; Ok(JsValue::from_i32(iso_to_cal(c, local_dt(n, z).date).day_of_year as i32)) }),
            ("weekOfYear", |cx, t, _| {
                let (n, z, c) = require_zdt(cx, t)?;
                Ok(if c == CalendarId::Iso8601 { JsValue::from_i32(iso_week_of_year(local_dt(n, z).date).0 as i32) } else { JsValue::UNDEFINED })
            }),
            ("yearOfWeek", |cx, t, _| {
                let (n, z, c) = require_zdt(cx, t)?;
                Ok(if c == CalendarId::Iso8601 { JsValue::from_i32(iso_week_of_year(local_dt(n, z).date).1) } else { JsValue::UNDEFINED })
            }),
            ("hoursInDay", |cx, t, _| {
                let (n, z, _) = require_zdt(cx, t)?;
                let d = local_dt(n, z).date;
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
            ("daysInMonth", |cx, t, _| { let (n, z, c) = require_zdt(cx, t)?; Ok(JsValue::from_i32(iso_to_cal(c, local_dt(n, z).date).days_in_month as i32)) }),
            ("daysInYear", |cx, t, _| { let (n, z, c) = require_zdt(cx, t)?; Ok(JsValue::from_i32(iso_to_cal(c, local_dt(n, z).date).days_in_year as i32)) }),
            ("monthsInYear", |cx, t, _| { let (n, z, c) = require_zdt(cx, t)?; Ok(JsValue::from_i32(iso_to_cal(c, local_dt(n, z).date).months_in_year as i32)) }),
            ("inLeapYear", |cx, t, _| { let (n, z, c) = require_zdt(cx, t)?; Ok(JsValue::from_bool(iso_to_cal(c, local_dt(n, z).date).in_leap_year)) }),
            ("offsetNanoseconds", |cx, t, _| { let (n, z, _) = require_zdt(cx, t)?; Ok(JsValue::number(z.offset_ns_at(n) as f64)) }),
            ("offset", |cx, t, _| { let (n, z, _) = require_zdt(cx, t)?; Ok(cx.vm.new_string(&format_offset_ns(z.offset_ns_at(n)))) }),
        ],
    );
}
