//! `Temporal.Duration`.

use super::super::arg;
use super::calendars::add_cal_date_time;
use super::iso::*;
use super::options::*;
use super::parse::*;
use super::rounding::*;
use super::{get_temporal, require_duration, value_of_throw, TemporalKind, TemporalObj};
use crate::error::JsResult;
use crate::value::{JsValue, ObjId};
use crate::vm::{JsContext, Vm};

pub(crate) const UNIT_NAMES: [&str; 10] = [
    "years", "months", "weeks", "days", "hours", "minutes", "seconds",
    "milliseconds", "microseconds", "nanoseconds",
];

/// ToTemporalDuration, Duration.with and Intl.DurationFormat read in alphabetical order.
/// Complete each coercion before asking the object for the next field.
pub(crate) fn read_duration_fields(
    cx: &mut JsContext<'_>,
    bag: JsValue,
    mut fields: [f64; 10],
    coerce: impl Fn(&mut JsContext<'_>, &'static str, JsValue) -> JsResult<f64>,
) -> JsResult<Option<IsoDuration>> {
    use Unit::*;
    let mut any = false;
    for unit in [Day, Hour, Microsecond, Millisecond, Minute, Month, Nanosecond, Second, Week, Year] {
        let name = UNIT_NAMES[unit as usize];
        let value = cx.get_named(bag, name)?;
        if !value.is_undefined() {
            fields[unit as usize] = coerce(cx, name, value)?;
            any = true;
        }
    }
    Ok(any.then(|| IsoDuration::from_fields(fields)))
}

fn duration_bag(cx: &mut JsContext<'_>, bag: JsValue, defaults: [f64; 10], empty: &str) -> JsResult<IsoDuration> {
    let duration = read_duration_fields(cx, bag, defaults, |cx, _, v| to_int_if_integral(cx, v))?
        .ok_or_else(|| cx.vm.type_error(empty))?;
    if !duration.is_valid() {
        return Err(cx.vm.range_error("Invalid Temporal.Duration"));
    }
    Ok(duration)
}

pub(crate) fn to_temporal_duration(cx: &mut JsContext<'_>, v: JsValue) -> JsResult<IsoDuration> {
    if let Some(TemporalObj::Duration(d)) = get_temporal(cx.vm, v) {
        return Ok(*d);
    }
    if v.is_string() {
        let s = cx.to_string(v)?;
        return parse_iso_duration(&s).map_err(|e| cx.vm.range_error(e));
    }
    if !v.is_object() {
        return Err(cx.vm.type_error("Temporal.Duration expects a Duration, object, or ISO string"));
    }
    duration_bag(cx, v, [0.0; 10], "Duration property bag must have at least one duration field")
}

fn ctor(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let nt = TemporalKind::Duration.new_target(cx)?;
    let mut f = [0.0f64; 10];
    for i in 0..10 {
        let v = arg(args, i);
        if !v.is_undefined() {
            f[i] = to_int_if_integral(cx, v)?;
        }
    }
    let d = IsoDuration::from_fields(f);
    if !d.is_valid() {
        return Err(cx.vm.range_error("Invalid Temporal.Duration"));
    }
    TemporalObj::Duration(d).construct(cx, nt)
}

fn from(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let d = to_temporal_duration(cx, arg(args, 0))?;
    Ok(TemporalObj::Duration(d).alloc(cx.vm))
}

fn compare(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let d1 = to_temporal_duration(cx, arg(args, 0))?;
    let d2 = to_temporal_duration(cx, arg(args, 1))?;
    let opts = get_options_obj(cx, arg(args, 2))?;
    let rel = get_relative_to(cx, opts)?;
    if d1 == d2 {
        return Ok(JsValue::from_i32(0));
    }
    let has_cal = d1.has_calendar_units() || d2.has_calendar_units();
    let has_days = d1.days != 0.0 || d2.days != 0.0;
    let mut endpoint = |d: IsoDuration| {
        match rel {
            None if has_cal => Err("relativeTo is required to compare calendar durations"),
            Some(RelativeTo::Plain(date, cal)) if has_cal => {
                let start = IsoDateTime { date, time: IsoTime::default() };
                add_cal_date_time(cal, start, d, Overflow::Constrain).map(epoch_ns_from_dt)
            }
            Some(RelativeTo::Zoned(ns, tz, cal)) if has_cal || has_days => {
                add_zdt_duration(ns, tz, cal, d, Overflow::Constrain)
            }
            Some(RelativeTo::Zoned(..)) => d.time_ns_exact().ok_or("Duration out of range"),
            _ => d.day_time_ns_exact().ok_or("Duration out of range"),
        }.map_err(|e| cx.vm.range_error(e))
    };
    let ord = endpoint(d1)?.cmp(&endpoint(d2)?);
    Ok(JsValue::from_i32(ord as i32))
}

fn with_m(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let d = require_duration(cx, this)?;
    let bag = arg(args, 0);
    if !bag.is_object() {
        return Err(cx.vm.type_error("Duration.prototype.with requires an object"));
    }
    let out = duration_bag(cx, bag, d.fields(), "Duration.prototype.with requires at least one duration field")?;
    Ok(TemporalObj::Duration(out).alloc(cx.vm))
}

fn add_sub(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue], negate: bool) -> JsResult<JsValue> {
    let d1 = require_duration(cx, this)?;
    let mut d2 = to_temporal_duration(cx, arg(args, 0))?;
    if negate {
        d2 = d2.negated();
    }
    if d1.has_calendar_units() || d2.has_calendar_units() {
        return Err(cx.vm.range_error("Duration.prototype.add/subtract does not support calendar units"));
    }
    let lu = default_temporal_largest_unit(d1).min(default_temporal_largest_unit(d2));
    let n1 = d1.day_time_ns_exact().ok_or_else(|| cx.vm.range_error("Duration out of range"))?;
    let n2 = d2.day_time_ns_exact().ok_or_else(|| cx.vm.range_error("Duration out of range"))?;
    let sum = n1.checked_add(n2).ok_or_else(|| cx.vm.range_error("Duration out of range"))?;
    if sum.abs() >= MAX_TIME_DURATION_NS {
        return Err(cx.vm.range_error("Duration out of range"));
    }
    let out = checked_duration(balance_time_duration(sum, lu)).map_err(|e| cx.vm.range_error(e))?;
    Ok(TemporalObj::Duration(out).alloc(cx.vm))
}

fn round(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let d = require_duration(cx, this)?;
    let arg0 = arg(args, 0);
    let (opts, direct_su) = if arg0.is_string() {
        (None, Some(arg0))
    } else if arg0.is_object() {
        (Some(arg0), None)
    } else {
        return Err(cx.vm.type_error("Duration.prototype.round requires a unit or options object"));
    };
    // Exact alphabetical option read order: largestUnit, relativeTo, roundingIncrement, roundingMode, smallestUnit
    let lu_raw = get_unit_opt_raw(cx, opts, "largestUnit", true)?;
    let rel = get_relative_to(cx, opts)?;
    let inc = get_rounding_increment_option(cx, opts)?;
    let mode = get_rounding_mode_option(cx, opts, RoundingMode::HalfExpand)?;
    let su_raw = if let Some(sv) = direct_su {
        let s = cx.to_string(sv)?;
        UnitOpt::Unit(Unit::parse(&s).ok_or_else(|| cx.vm.range_error("Invalid smallestUnit"))?)
    } else {
        get_unit_opt_raw(cx, opts, "smallestUnit", false)?
    };
    if matches!(lu_raw, UnitOpt::Undefined) && matches!(su_raw, UnitOpt::Undefined) {
        return Err(cx.vm.range_error("Duration.prototype.round requires largestUnit or smallestUnit"));
    }
    let default_lu = default_temporal_largest_unit(d);
    let smallest = match su_raw {
        UnitOpt::Unit(u) => u,
        _ => Unit::Nanosecond,
    };
    let largest = match lu_raw {
        UnitOpt::Unit(u) => u,
        UnitOpt::Undefined | UnitOpt::Auto => default_lu.min(smallest),
    };
    if largest > smallest {
        return Err(cx.vm.range_error("largestUnit cannot be smaller than smallestUnit"));
    }
    if let Some(max) = smallest.max_time_increment() {
        validate_rounding_increment(cx, inc, max as u64, false)?;
    } else if smallest.is_date() && largest != smallest && inc != 1 {
        return Err(cx.vm.range_error("Cannot round to an increment of date units while balancing to a larger unit"));
    }
    let out = match rel {
        Some(RelativeTo::Zoned(zdt_ns, tz, cal)) => {
            let end_ns = add_zdt_duration(zdt_ns, tz, cal, d, Overflow::Constrain).map_err(|e| cx.vm.range_error(e))?;
            difference_zoned_date_times(zdt_ns, end_ns, tz, cal, largest, smallest, inc as i128, mode)
                .map_err(|e| cx.vm.range_error(e))?
        }
        Some(RelativeTo::Plain(date, cal)) => {
            if d.sign() == 0 {
                IsoDuration::default()
            } else {
                let start = IsoDateTime { date, time: IsoTime::default() };
                if !iso_dt_within_limits(start) {
                    return Err(cx.vm.range_error("relativeTo out of range"));
                }
                round_relative_duration(d, Some((start, cal)), largest, smallest, inc as i128, mode)
                    .map_err(|e| cx.vm.range_error(e))?
            }
        }
        None => {
            round_relative_duration(d, None, largest, smallest, inc as i128, mode)
                .map_err(|e| cx.vm.range_error(e))?
        }
    };
    Ok(TemporalObj::Duration(out).alloc(cx.vm))
}

fn total(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let d = require_duration(cx, this)?;
    let arg0 = arg(args, 0);
    let (opts, direct_u) = if arg0.is_string() {
        (None, Some(arg0))
    } else if arg0.is_object() {
        (Some(arg0), None)
    } else {
        return Err(cx.vm.type_error("Duration.prototype.total requires a unit or options object"));
    };
    let rel = get_relative_to(cx, opts)?;
    let unit = if let Some(uv) = direct_u {
        let s = cx.to_string(uv)?;
        Unit::parse(&s).ok_or_else(|| cx.vm.range_error("Invalid unit"))?
    } else {
        get_unit_option(cx, opts, "unit", UnitGroup::DateTime, false, true)?.unwrap()
    };
    let v = total_duration(d, unit, rel).map_err(|e| cx.vm.range_error(e))?;
    Ok(JsValue::number(v))
}

fn to_string_m(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let d = require_duration(cx, this)?;
    let opts = get_options_obj(cx, arg(args, 0))?;
    let (prec, mode) = to_string_precision(cx, opts, false)?;
    let mut out_d = d;
    if let Some(inc_ns) = precision_round_inc_ns(prec) {
        let time_ns = d.time_ns_exact().ok_or_else(|| cx.vm.range_error("Duration out of range"))?;
        let rounded = round_to_increment(time_ns, inc_ns, mode);
        let day_ns = (d.days as i128) * NS_PER_DAY;
        let combined = day_ns + rounded;
        if combined.abs() >= MAX_TIME_DURATION_NS {
            return Err(cx.vm.range_error("Duration out of range"));
        }
        let bal_largest = default_temporal_largest_unit(d).max(Unit::Day).min(Unit::Second);
        let ns = if bal_largest == Unit::Day { combined } else { rounded };
        out_d = checked_duration(IsoDuration {
            years: d.years,
            months: d.months,
            weeks: d.weeks,
            ..balance_time_duration(ns, bal_largest)
        }).map_err(|e| cx.vm.range_error(e))?;
    }
    let s = format_duration(out_d, prec);
    Ok(cx.vm.new_string(&s))
}

fn to_json(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let d = require_duration(cx, this)?;
    Ok(cx.vm.new_string(&format_duration(d, Precision::Auto)))
}

fn get_field<const I: usize>(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let d = require_duration(cx, this)?;
    Ok(JsValue::number(d.fields()[I]))
}

pub(super) fn install(vm: &mut Vm, ns: ObjId) {
    TemporalKind::Duration.define(
        vm,
        ns,
        0,
        ctor,
        &[("from", 1, from), ("compare", 2, compare)],
        &[
            ("with", 1, with_m),
            ("negated", 0, |cx, t, _| {
                let d = require_duration(cx, t)?;
                Ok(TemporalObj::Duration(d.negated()).alloc(cx.vm))
            }),
            ("abs", 0, |cx, t, _| {
                let d = require_duration(cx, t)?;
                Ok(TemporalObj::Duration(d.abs()).alloc(cx.vm))
            }),
            ("add", 1, |cx, t, a| add_sub(cx, t, a, false)),
            ("subtract", 1, |cx, t, a| add_sub(cx, t, a, true)),
            ("round", 1, round),
            ("total", 1, total),
            ("toString", 0, to_string_m),
            ("toLocaleString", 0, |cx, t, args| TemporalKind::Duration.to_locale_string(cx, t, args)),
            ("toJSON", 0, to_json),
            ("valueOf", 0, value_of_throw),
        ],
        &[
            ("years", get_field::<0>),
            ("months", get_field::<1>),
            ("weeks", get_field::<2>),
            ("days", get_field::<3>),
            ("hours", get_field::<4>),
            ("minutes", get_field::<5>),
            ("seconds", get_field::<6>),
            ("milliseconds", get_field::<7>),
            ("microseconds", get_field::<8>),
            ("nanoseconds", get_field::<9>),
            ("sign", |cx, t, _| Ok(JsValue::from_i32(require_duration(cx, t)?.sign() as i32))),
            ("blank", |cx, t, _| Ok(JsValue::from_bool(require_duration(cx, t)?.sign() == 0))),
        ],
    );
}
