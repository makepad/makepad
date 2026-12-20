//! `Temporal.Now`.

use super::super::{arg, methods};
use super::calendars::CalendarId;
use super::iso::*;
use super::options::to_timezone_id;
use super::TemporalObj;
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
    Ok(TemporalObj::Instant(ns).alloc(cx.vm))
}

fn zoned_date_time_iso(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let tz = tz_or_default(cx, args)?;
    let ns = now_epoch_ns(cx.vm).clamp(NS_MIN_INSTANT, NS_MAX_INSTANT);
    Ok(TemporalObj::ZonedDateTime { epoch_ns: ns, tz, cal: CalendarId::Iso8601 }.alloc(cx.vm))
}

fn local_now(cx: &mut JsContext<'_>, args: &[JsValue]) -> JsResult<IsoDateTime> {
    let tz = tz_or_default(cx, args)?;
    let ns = now_epoch_ns(cx.vm).clamp(NS_MIN_INSTANT, NS_MAX_INSTANT);
    Ok(tz.local_datetime(ns))
}

fn plain_date_time_iso(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let dt = local_now(cx, args)?;
    Ok(TemporalObj::PlainDateTime { dt, cal: CalendarId::Iso8601 }.alloc(cx.vm))
}

fn plain_date_iso(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let dt = local_now(cx, args)?;
    Ok(TemporalObj::PlainDate { date: dt.date, cal: CalendarId::Iso8601 }.alloc(cx.vm))
}

fn plain_time_iso(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let dt = local_now(cx, args)?;
    Ok(TemporalObj::PlainTime(dt.time).alloc(cx.vm))
}

pub(super) fn install(vm: &mut Vm, ns: ObjId) {
    let now_obj = vm.new_object();
    vm.define_tag(now_obj, "Temporal.Now");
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
