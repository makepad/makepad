//! `Temporal.PlainTime`.

use super::super::arg;
use super::iso::*;
use super::options::*;
use super::parse::*;
use super::rounding::*;
use super::{
    alloc_temporal, alloc_temporal_default, define_temporal_type, get_temporal, value_of_throw,
    TemporalObj, PROTO_DURATION, PROTO_PLAIN_TIME,
};
use crate::error::JsResult;
use crate::value::{JsValue, ObjId};
use crate::vm::{JsContext, Vm};

fn require_time(cx: &mut JsContext<'_>, this: JsValue) -> JsResult<IsoTime> {
    match get_temporal(cx.vm, this) {
        Some(TemporalObj::PlainTime(t)) => Ok(*t),
        _ => Err(cx.vm.type_error("Incompatible Temporal.PlainTime receiver")),
    }
}

pub(crate) fn to_temporal_time(cx: &mut JsContext<'_>, v: JsValue, overflow: Overflow) -> JsResult<IsoTime> {
    if let Some(t) = get_temporal(cx.vm, v) {
        match *t {
            TemporalObj::PlainTime(tm) => return Ok(tm),
            TemporalObj::PlainDateTime { dt, .. } => return Ok(dt.time),
            TemporalObj::ZonedDateTime { epoch_ns, tz, .. } => {
                return Ok(dt_from_epoch_ns(epoch_ns + tz.offset_ns_at(epoch_ns) as i128).time);
            }
            _ => return Err(cx.vm.type_error("Cannot convert this Temporal object to PlainTime")),
        }
    }
    if v.is_string() {
        let s = cx.to_string(v)?;
        return parse_iso_plain_time(&s).map_err(|e| cx.vm.range_error(e));
    }
    if !v.is_object() {
        return Err(cx.vm.type_error("Temporal.PlainTime expects a PlainTime, object, or string"));
    }
    // Alphabetical property read + immediate coercion order: hour, microsecond, millisecond, minute, nanosecond, second
    let h_v = cx.get_named(v, "hour")?;
    let h = if h_v.is_undefined() { None } else { Some(to_int_trunc(cx, h_v)?) };
    let us_v = cx.get_named(v, "microsecond")?;
    let us = if us_v.is_undefined() { None } else { Some(to_int_trunc(cx, us_v)?) };
    let ms_v = cx.get_named(v, "millisecond")?;
    let ms = if ms_v.is_undefined() { None } else { Some(to_int_trunc(cx, ms_v)?) };
    let m_v = cx.get_named(v, "minute")?;
    let m = if m_v.is_undefined() { None } else { Some(to_int_trunc(cx, m_v)?) };
    let ns_v = cx.get_named(v, "nanosecond")?;
    let ns = if ns_v.is_undefined() { None } else { Some(to_int_trunc(cx, ns_v)?) };
    let s_v = cx.get_named(v, "second")?;
    let s = if s_v.is_undefined() { None } else { Some(to_int_trunc(cx, s_v)?) };
    if [h, us, ms, m, ns, s].iter().all(|x| x.is_none()) {
        return Err(cx.vm.type_error("PlainTime property bag has no recognized time fields"));
    }
    regulate_iso_time(
        h.unwrap_or(0),
        m.unwrap_or(0),
        s.unwrap_or(0),
        ms.unwrap_or(0),
        us.unwrap_or(0),
        ns.unwrap_or(0),
        overflow,
    )
    .map_err(|e| cx.vm.range_error(e))
}

fn ctor(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let nt = cx.vm.native_new_target;
    if nt.is_undefined() {
        return Err(cx.vm.type_error("Temporal.PlainTime requires 'new'"));
    }
    let mut vals = [0i64; 6];
    for i in 0..6 {
        let v = arg(args, i);
        if !v.is_undefined() {
            vals[i] = to_int_trunc(cx, v)?;
        }
    }
    let t = regulate_iso_time(vals[0], vals[1], vals[2], vals[3], vals[4], vals[5], Overflow::Reject)
        .map_err(|e| cx.vm.range_error(e))?;
    alloc_temporal(cx, PROTO_PLAIN_TIME, nt, TemporalObj::PlainTime(t))
}

fn from(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let item = arg(args, 0);
    let opts_v = arg(args, 1);
    if get_temporal(cx.vm, item).is_some() {
        let t = to_temporal_time(cx, item, Overflow::Constrain)?;
        let opts = get_options_obj(cx, opts_v)?;
        let _ = get_overflow_option(cx, opts)?;
        return Ok(alloc_temporal_default(cx.vm, PROTO_PLAIN_TIME, TemporalObj::PlainTime(t)));
    }
    if item.is_string() {
        let t = to_temporal_time(cx, item, Overflow::Constrain)?;
        let opts = get_options_obj(cx, opts_v)?;
        let _ = get_overflow_option(cx, opts)?;
        return Ok(alloc_temporal_default(cx.vm, PROTO_PLAIN_TIME, TemporalObj::PlainTime(t)));
    }
    if !item.is_object() {
        return Err(cx.vm.type_error("Temporal.PlainTime.from requires an object or string"));
    }
    // Read fields BEFORE options per spec, then regulate with overflow option.
    let h_v = cx.get_named(item, "hour")?;
    let h = if h_v.is_undefined() { None } else { Some(to_int_trunc(cx, h_v)?) };
    let us_v = cx.get_named(item, "microsecond")?;
    let us = if us_v.is_undefined() { None } else { Some(to_int_trunc(cx, us_v)?) };
    let ms_v = cx.get_named(item, "millisecond")?;
    let ms = if ms_v.is_undefined() { None } else { Some(to_int_trunc(cx, ms_v)?) };
    let m_v = cx.get_named(item, "minute")?;
    let m = if m_v.is_undefined() { None } else { Some(to_int_trunc(cx, m_v)?) };
    let ns_v = cx.get_named(item, "nanosecond")?;
    let ns = if ns_v.is_undefined() { None } else { Some(to_int_trunc(cx, ns_v)?) };
    let s_v = cx.get_named(item, "second")?;
    let s = if s_v.is_undefined() { None } else { Some(to_int_trunc(cx, s_v)?) };
    if [h, us, ms, m, ns, s].iter().all(|x| x.is_none()) {
        return Err(cx.vm.type_error("PlainTime property bag has no recognized time fields"));
    }
    let opts = get_options_obj(cx, opts_v)?;
    let overflow = get_overflow_option(cx, opts)?;
    let t = regulate_iso_time(
        h.unwrap_or(0),
        m.unwrap_or(0),
        s.unwrap_or(0),
        ms.unwrap_or(0),
        us.unwrap_or(0),
        ns.unwrap_or(0),
        overflow,
    )
    .map_err(|e| cx.vm.range_error(e))?;
    Ok(alloc_temporal_default(cx.vm, PROTO_PLAIN_TIME, TemporalObj::PlainTime(t)))
}

fn compare(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let a = to_temporal_time(cx, arg(args, 0), Overflow::Constrain)?;
    let b = to_temporal_time(cx, arg(args, 1), Overflow::Constrain)?;
    Ok(JsValue::from_i32(match a.cmp(&b) {
        std::cmp::Ordering::Less => -1,
        std::cmp::Ordering::Equal => 0,
        std::cmp::Ordering::Greater => 1,
    }))
}

fn add_sub(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue], sign: i128) -> JsResult<JsValue> {
    let t = require_time(cx, this)?;
    let dur = super::duration::to_temporal_duration(cx, arg(args, 0))?;
    let delta = dur.time_ns_exact().ok_or_else(|| cx.vm.range_error("Duration out of range"))?;
    let (_, out) = balance_time(0, 0, 0, 0, 0, t.total_ns() + sign * delta);
    Ok(alloc_temporal_default(cx.vm, PROTO_PLAIN_TIME, TemporalObj::PlainTime(out)))
}

fn with_m(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let t = require_time(cx, this)?;
    let bag = arg(args, 0);
    if !bag.is_object() {
        return Err(cx.vm.type_error("PlainTime.prototype.with requires an object"));
    }
    reject_temporal_like_object(cx, bag)?;
    let h_v = cx.get_named(bag, "hour")?;
    let h = if h_v.is_undefined() { None } else { Some(to_int_trunc(cx, h_v)?) };
    let us_v = cx.get_named(bag, "microsecond")?;
    let us = if us_v.is_undefined() { None } else { Some(to_int_trunc(cx, us_v)?) };
    let ms_v = cx.get_named(bag, "millisecond")?;
    let ms = if ms_v.is_undefined() { None } else { Some(to_int_trunc(cx, ms_v)?) };
    let m_v = cx.get_named(bag, "minute")?;
    let m = if m_v.is_undefined() { None } else { Some(to_int_trunc(cx, m_v)?) };
    let ns_v = cx.get_named(bag, "nanosecond")?;
    let ns = if ns_v.is_undefined() { None } else { Some(to_int_trunc(cx, ns_v)?) };
    let s_v = cx.get_named(bag, "second")?;
    let s = if s_v.is_undefined() { None } else { Some(to_int_trunc(cx, s_v)?) };
    if [h, us, ms, m, ns, s].iter().all(|x| x.is_none()) {
        return Err(cx.vm.type_error("PlainTime.prototype.with requires at least one time field"));
    }
    let opts = get_options_obj(cx, arg(args, 1))?;
    let overflow = get_overflow_option(cx, opts)?;
    let out = regulate_iso_time(
        h.unwrap_or(t.hour as i64),
        m.unwrap_or(t.minute as i64),
        s.unwrap_or(t.second as i64),
        ms.unwrap_or(t.ms as i64),
        us.unwrap_or(t.us as i64),
        ns.unwrap_or(t.ns as i64),
        overflow,
    )
    .map_err(|e| cx.vm.range_error(e))?;
    Ok(alloc_temporal_default(cx.vm, PROTO_PLAIN_TIME, TemporalObj::PlainTime(out)))
}

fn diff(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue], is_since: bool) -> JsResult<JsValue> {
    let t1 = require_time(cx, this)?;
    let t2 = to_temporal_time(cx, arg(args, 0), Overflow::Constrain)?;
    let opts = get_options_obj(cx, arg(args, 1))?;
    let ds = get_difference_settings(cx, opts, UnitGroup::Time, Unit::Hour, Unit::Nanosecond, is_since)?;
    let raw = t2.total_ns() - t1.total_ns();
    let inc_ns = ds.smallest.ns().unwrap() * (ds.increment as i128);
    let rounded = round_to_increment(raw, inc_ns, ds.mode);
    let mut dur = balance_time_duration(rounded, ds.largest);
    if is_since {
        dur = dur.negated();
    }
    Ok(alloc_temporal_default(cx.vm, PROTO_DURATION, TemporalObj::Duration(dur)))
}

fn round(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let t = require_time(cx, this)?;
    let arg0 = arg(args, 0);
    let (opts, direct_u) = if arg0.is_string() {
        (None, Some(arg0))
    } else if arg0.is_object() {
        (Some(arg0), None)
    } else {
        return Err(cx.vm.type_error("PlainTime.prototype.round requires a unit or options object"));
    };
    let inc = get_rounding_increment_option(cx, opts)?;
    let mode = get_rounding_mode_option(cx, opts, RoundingMode::HalfExpand)?;
    let su = if let Some(uv) = direct_u {
        let s = cx.to_string(uv)?;
        let u = Unit::parse(&s).ok_or_else(|| cx.vm.range_error("Invalid smallestUnit"))?;
        if u.is_date() {
            return Err(cx.vm.range_error("Invalid smallestUnit for PlainTime.round"));
        }
        u
    } else {
        get_unit_option(cx, opts, "smallestUnit", UnitGroup::Time, false, true)?.unwrap()
    };
    let max = su.max_time_increment().unwrap() as u64;
    validate_rounding_increment(cx, inc, max, false)?;
    let (_, out) = round_time(t, su, inc as i128, mode);
    Ok(alloc_temporal_default(cx.vm, PROTO_PLAIN_TIME, TemporalObj::PlainTime(out)))
}

fn equals(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let a = require_time(cx, this)?;
    let b = to_temporal_time(cx, arg(args, 0), Overflow::Constrain)?;
    Ok(JsValue::from_bool(a == b))
}

fn to_string_m(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let t = require_time(cx, this)?;
    let opts = get_options_obj(cx, arg(args, 0))?;
    let (prec, _, mode) = to_string_precision(cx, opts, true)?;
    let rounded = match precision_round_inc_ns(prec) {
        Some(inc) => {
            let r = round_to_increment(t.total_ns(), inc, mode).rem_euclid(NS_PER_DAY);
            IsoTime::from_ns_of_day(r)
        }
        None => t,
    };
    let s = format_iso_time(rounded, prec);
    Ok(cx.vm.new_string(&s))
}

fn to_json(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let t = require_time(cx, this)?;
    Ok(cx.vm.new_string(&format_iso_time(t, Precision::Auto)))
}

pub(super) fn install(vm: &mut Vm, ns: ObjId) {
    define_temporal_type(
        vm,
        ns,
        PROTO_PLAIN_TIME,
        "PlainTime",
        0,
        ctor,
        "Temporal.PlainTime",
        &[("from", 1, from), ("compare", 2, compare)],
        &[
            ("add", 1, |cx, t, a| add_sub(cx, t, a, 1)),
            ("subtract", 1, |cx, t, a| add_sub(cx, t, a, -1)),
            ("with", 1, with_m),
            ("until", 1, |cx, t, a| diff(cx, t, a, false)),
            ("since", 1, |cx, t, a| diff(cx, t, a, true)),
            ("round", 1, round),
            ("equals", 1, equals),
            ("toString", 0, to_string_m),
            ("toLocaleString", 0, |cx, t, args| {
                let tm = require_time(cx, t)?;
                crate::builtins::intl::datetime::temporal_to_locale_string(cx, &TemporalObj::PlainTime(tm), args)
            }),
            ("toJSON", 0, to_json),
            ("valueOf", 0, value_of_throw),
        ],
        &[
            ("hour", |cx, t, _| Ok(JsValue::from_i32(require_time(cx, t)?.hour as i32))),
            ("minute", |cx, t, _| Ok(JsValue::from_i32(require_time(cx, t)?.minute as i32))),
            ("second", |cx, t, _| Ok(JsValue::from_i32(require_time(cx, t)?.second as i32))),
            ("millisecond", |cx, t, _| Ok(JsValue::from_i32(require_time(cx, t)?.ms as i32))),
            ("microsecond", |cx, t, _| Ok(JsValue::from_i32(require_time(cx, t)?.us as i32))),
            ("nanosecond", |cx, t, _| Ok(JsValue::from_i32(require_time(cx, t)?.ns as i32))),
        ],
    );
}
