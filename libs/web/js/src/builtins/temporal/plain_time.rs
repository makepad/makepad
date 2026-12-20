//! `Temporal.PlainTime`.

use super::super::arg;
use super::calendars::CalendarId;
use super::iso::*;
use super::options::*;
use super::parse::*;
use super::rounding::*;
use super::{get_temporal, require_time, value_of_throw, TemporalKind, TemporalObj};
use crate::error::JsResult;
use crate::value::{JsValue, ObjId};
use crate::vm::{JsContext, Vm};

pub(crate) fn to_temporal_time(cx: &mut JsContext<'_>, v: JsValue, overflow: Overflow) -> JsResult<IsoTime> {
    if let Some(t) = get_temporal(cx.vm, v) {
        match *t {
            TemporalObj::PlainTime(tm) => return Ok(tm),
            TemporalObj::PlainDateTime { dt, .. } => return Ok(dt.time),
            TemporalObj::ZonedDateTime { epoch_ns, tz, .. } => {
                return Ok(tz.local_datetime(epoch_ns).time);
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
    let (_, fields) = FieldSet::PlainTime.from_bag(cx, v)?;
    fields.time(cx, IsoTime::default(), overflow)
}

fn ctor(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let nt = TemporalKind::PlainTime.new_target(cx)?;
    let mut vals = [0i64; 6];
    for i in 0..6 {
        let v = arg(args, i);
        if !v.is_undefined() {
            vals[i] = to_int_trunc(cx, v)?;
        }
    }
    let t = regulate_iso_time(vals[0], vals[1], vals[2], vals[3], vals[4], vals[5], Overflow::Reject)
        .map_err(|e| cx.vm.range_error(e))?;
    TemporalObj::PlainTime(t).construct(cx, nt)
}

fn from(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let item = arg(args, 0);
    let opts_v = arg(args, 1);
    let t = if item.is_string() || get_temporal(cx.vm, item).is_some() {
        let t = to_temporal_time(cx, item, Overflow::Constrain)?;
        overflow_from_options(cx, opts_v)?;
        t
    } else {
        if !item.is_object() {
            return Err(cx.vm.type_error("Temporal.PlainTime.from requires an object or string"));
        }
        // Read fields before options, then regulate with overflow.
        let (_, fields) = FieldSet::PlainTime.from_bag(cx, item)?;
        let overflow = overflow_from_options(cx, opts_v)?;
        fields.time(cx, IsoTime::default(), overflow)?
    };
    Ok(TemporalObj::PlainTime(t).alloc(cx.vm))
}

fn compare(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let a = to_temporal_time(cx, arg(args, 0), Overflow::Constrain)?;
    let b = to_temporal_time(cx, arg(args, 1), Overflow::Constrain)?;
    Ok(JsValue::from_i32(a.cmp(&b) as i32))
}

fn add_sub(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue], sign: i128) -> JsResult<JsValue> {
    let t = require_time(cx, this)?;
    let dur = super::duration::to_temporal_duration(cx, arg(args, 0))?;
    let delta = dur.time_ns_exact().ok_or_else(|| cx.vm.range_error("Duration out of range"))?;
    let (_, out) = balance_time(0, 0, 0, 0, 0, t.total_ns() + sign * delta);
    Ok(TemporalObj::PlainTime(out).alloc(cx.vm))
}

fn with_m(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let t = require_time(cx, this)?;
    let fields = FieldSet::PlainTime.partial(cx, arg(args, 0), CalendarId::Iso8601)?;
    let overflow = overflow_from_options(cx, arg(args, 1))?;
    let out = fields.time(cx, t, overflow)?;
    Ok(TemporalObj::PlainTime(out).alloc(cx.vm))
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
    Ok(TemporalObj::Duration(dur).alloc(cx.vm))
}

fn round(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let t = require_time(cx, this)?;
    let (su, inc, mode) = RoundTarget::PlainTime.settings(cx, arg(args, 0))?;
    let (_, out) = round_time(t, su, inc as i128, mode);
    Ok(TemporalObj::PlainTime(out).alloc(cx.vm))
}

fn equals(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let a = require_time(cx, this)?;
    let b = to_temporal_time(cx, arg(args, 0), Overflow::Constrain)?;
    Ok(JsValue::from_bool(a == b))
}

fn to_string_m(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let t = require_time(cx, this)?;
    let opts = get_options_obj(cx, arg(args, 0))?;
    let (prec, mode) = to_string_precision(cx, opts, true)?;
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
    TemporalKind::PlainTime.define(
        vm,
        ns,
        0,
        ctor,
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
            ("toLocaleString", 0, |cx, t, args| TemporalKind::PlainTime.to_locale_string(cx, t, args)),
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
