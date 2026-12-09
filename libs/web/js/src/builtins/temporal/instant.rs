//! `Temporal.Instant` and `Date.prototype.toTemporalInstant`.

use super::super::arg;
use super::calendars::CalendarId;
use super::iso::*;
use super::options::*;
use super::parse::*;
use super::rounding::*;
use super::{alloc_temporal, alloc_temporal_default, define_temporal_type, get_temporal, value_of_throw, TemporalObj, PROTO_INSTANT, PROTO_DURATION, PROTO_ZONED_DATE_TIME};
use crate::bigint::JsBigInt;
use crate::error::JsResult;
use crate::object::ObjectKind;
use crate::value::{JsValue, ObjId};
use crate::vm::{JsContext, Vm};

fn require_instant(cx: &mut JsContext<'_>, this: JsValue) -> JsResult<i128> {
    match get_temporal(cx.vm, this) {
        Some(TemporalObj::Instant(ns)) => Ok(*ns),
        _ => Err(cx.vm.type_error("Incompatible Temporal.Instant receiver")),
    }
}

pub(crate) fn to_temporal_instant(cx: &mut JsContext<'_>, v: JsValue) -> JsResult<i128> {
    if let Some(t) = get_temporal(cx.vm, v) {
        match *t {
            TemporalObj::Instant(ns) => return Ok(ns),
            TemporalObj::ZonedDateTime { epoch_ns, .. } => return Ok(epoch_ns),
            _ => {}
        }
    }
    let prim = cx.to_primitive(v, crate::value::Hint::String)?;
    if !prim.is_string() {
        return Err(cx.vm.type_error("Temporal.Instant.from expects an Instant, ZonedDateTime, or string"));
    }
    let s = cx.to_string(prim)?;
    parse_iso_instant(&s).map_err(|e| cx.vm.range_error(e))
}

fn ctor(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let nt = cx.vm.native_new_target;
    if nt.is_undefined() {
        return Err(cx.vm.type_error("Temporal.Instant requires 'new'"));
    }
    let ns = to_epoch_ns(cx, arg(args, 0))?;
    alloc_temporal(cx, PROTO_INSTANT, nt, TemporalObj::Instant(ns))
}

fn from(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let ns = to_temporal_instant(cx, arg(args, 0))?;
    Ok(alloc_temporal_default(cx.vm, PROTO_INSTANT, TemporalObj::Instant(ns)))
}

fn from_epoch_ms(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let ms = cx.to_number(arg(args, 0))?;
    if !ms.is_finite() || ms.fract() != 0.0 {
        return Err(cx.vm.range_error("epochMilliseconds must be a finite integer"));
    }
    let ns = (ms as i128) * NS_PER_MS;
    if !instant_within_limits(ns) {
        return Err(cx.vm.range_error("Instant out of range"));
    }
    Ok(alloc_temporal_default(cx.vm, PROTO_INSTANT, TemporalObj::Instant(ns)))
}

fn from_epoch_ns(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let ns = to_epoch_ns(cx, arg(args, 0))?;
    Ok(alloc_temporal_default(cx.vm, PROTO_INSTANT, TemporalObj::Instant(ns)))
}

fn compare(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let a = to_temporal_instant(cx, arg(args, 0))?;
    let b = to_temporal_instant(cx, arg(args, 1))?;
    Ok(JsValue::from_i32(match a.cmp(&b) {
        std::cmp::Ordering::Less => -1,
        std::cmp::Ordering::Equal => 0,
        std::cmp::Ordering::Greater => 1,
    }))
}

fn get_epoch_ms(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let ns = require_instant(cx, this)?;
    let ms = ns.div_euclid(NS_PER_MS);
    Ok(JsValue::number(ms as f64))
}

fn get_epoch_ns(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let ns = require_instant(cx, this)?;
    cx.vm.new_bigint(JsBigInt::from_i128(ns))
}

fn add_sub(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue], sign: i128) -> JsResult<JsValue> {
    let ns = require_instant(cx, this)?;
    let dur = super::duration::to_temporal_duration(cx, arg(args, 0))?;
    if dur.years != 0.0 || dur.months != 0.0 || dur.weeks != 0.0 || dur.days != 0.0 {
        return Err(cx.vm.range_error("Cannot add calendar or day units to Temporal.Instant"));
    }
    let delta = dur.time_ns_exact().ok_or_else(|| cx.vm.range_error("Duration out of range"))?;
    let out = ns.checked_add(sign * delta).ok_or_else(|| cx.vm.range_error("Instant out of range"))?;
    if !instant_within_limits(out) {
        return Err(cx.vm.range_error("Instant out of range"));
    }
    Ok(alloc_temporal_default(cx.vm, PROTO_INSTANT, TemporalObj::Instant(out)))
}

fn diff(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue], is_since: bool) -> JsResult<JsValue> {
    let ns1 = require_instant(cx, this)?;
    let ns2 = to_temporal_instant(cx, arg(args, 0))?;
    let opts = get_options_obj(cx, arg(args, 1))?;
    let ds = get_difference_settings(cx, opts, UnitGroup::Time, Unit::Second, Unit::Nanosecond, is_since)?;
    let raw = ns2 - ns1;
    let inc_ns = ds.smallest.ns().unwrap() * (ds.increment as i128);
    let rounded = round_to_increment(raw, inc_ns, ds.mode);
    let mut dur = balance_time_duration(rounded, ds.largest);
    if is_since {
        dur = dur.negated();
    }
    Ok(alloc_temporal_default(cx.vm, PROTO_DURATION, TemporalObj::Duration(dur)))
}

fn round(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let ns = require_instant(cx, this)?;
    let arg0 = arg(args, 0);
    let (opts, unit_direct) = if arg0.is_string() {
        (None, Some(arg0))
    } else if arg0.is_object() {
        (Some(arg0), None)
    } else {
        return Err(cx.vm.type_error("round requires a unit string or options object"));
    };
    let inc = get_rounding_increment_option(cx, opts)?;
    let mode = get_rounding_mode_option(cx, opts, RoundingMode::HalfExpand)?;
    let su = if let Some(sv) = unit_direct {
        let s = cx.to_string(sv)?;
        let u = Unit::parse(&s).ok_or_else(|| cx.vm.range_error("Invalid smallestUnit"))?;
        if u.is_date() {
            return Err(cx.vm.range_error("Invalid smallestUnit for Instant.round"));
        }
        u
    } else {
        get_unit_option(cx, opts, "smallestUnit", UnitGroup::Time, false, true)?.unwrap()
    };
    let max_inc: u64 = match su {
        Unit::Hour => 24,
        Unit::Minute => 1440,
        Unit::Second => 86_400,
        Unit::Millisecond => 86_400_000,
        Unit::Microsecond => 86_400_000_000,
        Unit::Nanosecond => 86_400_000_000_000,
        _ => return Err(cx.vm.range_error("Invalid unit")),
    };
    validate_rounding_increment(cx, inc, max_inc, true)?;
    let r = round_instant(ns, su, inc as i128, mode).map_err(|e| cx.vm.range_error(e))?;
    Ok(alloc_temporal_default(cx.vm, PROTO_INSTANT, TemporalObj::Instant(r)))
}

fn equals(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let a = require_instant(cx, this)?;
    let b = to_temporal_instant(cx, arg(args, 0))?;
    Ok(JsValue::from_bool(a == b))
}

fn format_instant_str(ns: i128, tz: Option<TimeZone>, prec: Precision, mode: RoundingMode) -> String {
    let rounded = match precision_round_inc_ns(prec) {
        Some(inc) => round_to_increment_as_if_positive(ns, inc, mode),
        None => ns,
    };
    let (offset_ns, suffix) = match tz {
        None => (0i128, "Z".to_string()),
        Some(t) => {
            let off = t.offset_ns_at(rounded);
            let rounded_off = round_to_increment(off as i128, NS_PER_MIN, RoundingMode::HalfExpand) as i64;
            (off as i128, format_offset_ns(rounded_off))
        }
    };
    let dt = dt_from_epoch_ns(rounded + offset_ns);
    format!("{}T{}{suffix}", format_iso_date(dt.date), format_iso_time(dt.time, prec))
}

fn to_string_m(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let ns = require_instant(cx, this)?;
    let opts = get_options_obj(cx, arg(args, 0))?;
    // Exact alphabetical order: fractionalSecondDigits, roundingMode, smallestUnit, timeZone
    let digits = get_frac_digits_option(cx, opts)?;
    let mode = get_rounding_mode_option(cx, opts, RoundingMode::Trunc)?;
    let su = get_unit_opt_raw(cx, opts, "smallestUnit", false)?;
    let tz = match opts {
        Some(o) => {
            let v = cx.get_named(o, "timeZone")?;
            if v.is_undefined() { None } else { Some(to_timezone_id(cx, v)?) }
        }
        None => None,
    };
    let (prec, _) = resolve_to_string_precision(cx, digits, su, true)?;
    let s = format_instant_str(ns, tz, prec, mode);
    Ok(cx.vm.new_string(&s))
}

fn to_json(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let ns = require_instant(cx, this)?;
    let s = format_instant_str(ns, None, Precision::Auto, RoundingMode::Trunc);
    Ok(cx.vm.new_string(&s))
}

fn to_zoned_dt_iso(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let ns = require_instant(cx, this)?;
    let tz = to_timezone_id(cx, arg(args, 0))?;
    Ok(alloc_temporal_default(cx.vm, PROTO_ZONED_DATE_TIME, TemporalObj::ZonedDateTime { epoch_ns: ns, tz, cal: CalendarId::Iso8601 }))
}

fn date_to_temporal_instant(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let t = match this.as_obj().map(|o| &cx.vm.heap.obj(o).kind) {
        Some(ObjectKind::Date(t)) => *t,
        _ => return Err(cx.vm.type_error("Incompatible Date receiver")),
    };
    if !t.is_finite() {
        return Err(cx.vm.range_error("Invalid Date cannot be converted to Temporal.Instant"));
    }
    let ns = (t as i128) * NS_PER_MS;
    if !instant_within_limits(ns) {
        return Err(cx.vm.range_error("Instant out of range"));
    }
    Ok(alloc_temporal_default(cx.vm, PROTO_INSTANT, TemporalObj::Instant(ns)))
}

pub(super) fn install(vm: &mut Vm, ns: ObjId) {
    define_temporal_type(
        vm,
        ns,
        PROTO_INSTANT,
        "Instant",
        1,
        ctor,
        "Temporal.Instant",
        &[
            ("from", 1, from),
            ("fromEpochMilliseconds", 1, from_epoch_ms),
            ("fromEpochNanoseconds", 1, from_epoch_ns),
            ("compare", 2, compare),
        ],
        &[
            ("add", 1, |cx, t, a| add_sub(cx, t, a, 1)),
            ("subtract", 1, |cx, t, a| add_sub(cx, t, a, -1)),
            ("until", 1, |cx, t, a| diff(cx, t, a, false)),
            ("since", 1, |cx, t, a| diff(cx, t, a, true)),
            ("round", 1, round),
            ("equals", 1, equals),
            ("toString", 0, to_string_m),
            ("toLocaleString", 0, |cx, t, args| {
                let ns = require_instant(cx, t)?;
                crate::builtins::intl::datetime::temporal_to_locale_string(cx, &TemporalObj::Instant(ns), args)
            }),
            ("toJSON", 0, to_json),
            ("valueOf", 0, value_of_throw),
            ("toZonedDateTimeISO", 1, to_zoned_dt_iso),
        ],
        &[
            ("epochMilliseconds", get_epoch_ms),
            ("epochNanoseconds", get_epoch_ns),
        ],
    );
    // Date.prototype.toTemporalInstant
    let dp = vm.realm.date_proto;
    super::super::methods(vm, dp, &[("toTemporalInstant", 0, date_to_temporal_instant)]);
}
