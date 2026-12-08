//! `Temporal.Now`.

use super::super::{arg, methods};
use super::calendars::CalendarId;
use super::iso::*;
use super::options::to_timezone_id;
use super::{
    alloc_temporal_default, TemporalObj, PROTO_INSTANT, PROTO_PLAIN_DATE, PROTO_PLAIN_DATE_TIME,
    PROTO_PLAIN_TIME, PROTO_ZONED_DATE_TIME,
};
use crate::atom::Atom;
use crate::error::JsResult;
use crate::object::PropFlags;
use crate::value::{JsValue, ObjId};
use crate::vm::{JsContext, Vm};
use std::time::{SystemTime, UNIX_EPOCH};

fn now_epoch_ns(vm: &mut Vm) -> i128 {
    if let Some(clock) = vm.clock_hook.as_mut() {
        let ms = clock().trunc();
        return (ms as i128) * NS_PER_MS;
    }
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_nanos() as i128,
        Err(e) => -(e.duration().as_nanos() as i128),
    }
}

fn default_tz(vm: &Vm) -> TimeZone {
    let mins = vm.timezone_offset_east_minutes;
    if mins == 0 {
        TimeZone::Utc
    } else {
        TimeZone::Offset((mins as i64) * 60 * 1_000_000_000)
    }
}

fn tz_or_default(cx: &mut JsContext<'_>, args: &[JsValue]) -> JsResult<TimeZone> {
    let v = arg(args, 0);
    if v.is_undefined() {
        Ok(default_tz(cx.vm))
    } else {
        to_timezone_id(cx, v)
    }
}

fn time_zone_id(cx: &mut JsContext<'_>, _: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    Ok(cx.vm.new_string(&default_tz(cx.vm).id()))
}

fn instant(cx: &mut JsContext<'_>, _: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let ns = now_epoch_ns(cx.vm).clamp(NS_MIN_INSTANT, NS_MAX_INSTANT);
    Ok(alloc_temporal_default(cx.vm, PROTO_INSTANT, TemporalObj::Instant(ns)))
}

fn zoned_date_time_iso(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let tz = tz_or_default(cx, args)?;
    let ns = now_epoch_ns(cx.vm).clamp(NS_MIN_INSTANT, NS_MAX_INSTANT);
    Ok(alloc_temporal_default(cx.vm, PROTO_ZONED_DATE_TIME, TemporalObj::ZonedDateTime { epoch_ns: ns, tz, cal: CalendarId::Iso8601 }))
}

fn plain_date_time_iso(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let tz = tz_or_default(cx, args)?;
    let ns = now_epoch_ns(cx.vm).clamp(NS_MIN_INSTANT, NS_MAX_INSTANT);
    let dt = dt_from_epoch_ns(ns + tz.offset_ns_at(ns) as i128);
    Ok(alloc_temporal_default(cx.vm, PROTO_PLAIN_DATE_TIME, TemporalObj::PlainDateTime { dt, cal: CalendarId::Iso8601 }))
}

fn plain_date_iso(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let tz = tz_or_default(cx, args)?;
    let ns = now_epoch_ns(cx.vm).clamp(NS_MIN_INSTANT, NS_MAX_INSTANT);
    let dt = dt_from_epoch_ns(ns + tz.offset_ns_at(ns) as i128);
    Ok(alloc_temporal_default(cx.vm, PROTO_PLAIN_DATE, TemporalObj::PlainDate { date: dt.date, cal: CalendarId::Iso8601 }))
}

fn plain_time_iso(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let tz = tz_or_default(cx, args)?;
    let ns = now_epoch_ns(cx.vm).clamp(NS_MIN_INSTANT, NS_MAX_INSTANT);
    let dt = dt_from_epoch_ns(ns + tz.offset_ns_at(ns) as i128);
    Ok(alloc_temporal_default(cx.vm, PROTO_PLAIN_TIME, TemporalObj::PlainTime(dt.time)))
}

pub(super) fn install(vm: &mut Vm, ns: ObjId) {
    let now_obj = vm.new_object();
    let tag = vm.new_string("Temporal.Now");
    vm.define_value(now_obj, Atom::SYM_TO_STRING_TAG, tag, PropFlags(PropFlags::CONFIGURABLE));
    methods(
        vm,
        now_obj,
        &[
            ("timeZoneId", 0, time_zone_id),
            ("instant", 0, instant),
            ("plainDateTimeISO", 0, plain_date_time_iso),
            ("zonedDateTimeISO", 0, zoned_date_time_iso),
            ("plainDateISO", 0, plain_date_iso),
            ("plainTimeISO", 0, plain_time_iso),
        ],
    );
    let key = vm.atoms.intern("Now");
    vm.define_value(ns, key, JsValue::from_obj(now_obj), PropFlags::HIDDEN);
}
