//! TC39 `Temporal` standard library (ISO-8601 calendar & UTC/offset time zones).

pub(crate) mod calendar_data;
pub(crate) mod calendars;
pub(crate) mod calendars_arith;
pub(crate) mod calendars_lunisolar;
pub(crate) mod duration;
pub(crate) mod instant;
pub(crate) mod iso;
pub(crate) mod now;
pub(crate) mod options;
pub(crate) mod parse;
pub(crate) mod plain_date;
pub(crate) mod plain_date_time;
pub(crate) mod plain_time;
pub(crate) mod plain_ym_md;
pub(crate) mod rounding;
pub(crate) mod rounding_total;
pub(crate) mod zoned_date_time;

use crate::atom::Atom;
use crate::error::JsResult;
use crate::object::{ObjectKind, PropFlags};
use crate::value::{JsValue, ObjId};
use crate::vm::{JsContext, NativeCallback, Vm};
use calendars::CalendarId;
use iso::{IsoDate, IsoDateTime, IsoDuration, IsoTime, TimeZone};

pub const PROTO_INSTANT: usize = 0;
pub const PROTO_DURATION: usize = 1;
pub const PROTO_PLAIN_DATE: usize = 2;
pub const PROTO_PLAIN_TIME: usize = 3;
pub const PROTO_PLAIN_DATE_TIME: usize = 4;
pub const PROTO_PLAIN_YEAR_MONTH: usize = 5;
pub const PROTO_PLAIN_MONTH_DAY: usize = 6;
pub const PROTO_ZONED_DATE_TIME: usize = 7;

#[derive(Clone, Debug)]
pub enum TemporalObj {
    Instant(i128),
    Duration(IsoDuration),
    PlainDate { date: IsoDate, cal: CalendarId },
    PlainTime(IsoTime),
    PlainDateTime { dt: IsoDateTime, cal: CalendarId },
    PlainYearMonth { date: IsoDate, cal: CalendarId },
    PlainMonthDay { date: IsoDate, cal: CalendarId },
    ZonedDateTime { epoch_ns: i128, tz: TimeZone, cal: CalendarId },
}

pub(crate) fn get_temporal(vm: &Vm, v: JsValue) -> Option<&TemporalObj> {
    let o = v.as_obj()?;
    match &vm.heap.obj(o).kind {
        ObjectKind::Temporal(t) => Some(t),
        _ => None,
    }
}

pub(crate) fn alloc_temporal(cx: &mut JsContext<'_>, proto_idx: usize, nt: JsValue, data: TemporalObj) -> JsResult<JsValue> {
    let fallback = cx.vm.realm.temporal_protos[proto_idx];
    let proto = if nt.is_undefined() { fallback } else { cx.prototype_for_new(nt, fallback)? };
    let obj = cx.vm.alloc_object(Some(proto), ObjectKind::Temporal(Box::new(data)));
    Ok(JsValue::from_obj(obj))
}

pub(crate) fn alloc_temporal_default(vm: &mut Vm, proto_idx: usize, data: TemporalObj) -> JsValue {
    let proto = vm.realm.temporal_protos[proto_idx];
    let obj = vm.alloc_object(Some(proto), ObjectKind::Temporal(Box::new(data)));
    JsValue::from_obj(obj)
}

pub(crate) fn define_temporal_type(
    vm: &mut Vm,
    ns: ObjId,
    proto_idx: usize,
    name: &str,
    length: u16,
    ctor_fn: NativeCallback,
    tag: &str,
    statics: &[super::MethodDef],
    proto_methods: &[super::MethodDef],
    getters: &[(&str, NativeCallback)],
) -> (ObjId, ObjId) {
    let proto = vm.new_object();
    vm.realm.temporal_protos[proto_idx] = proto;
    let ctor = vm.new_native_fn(name, length, ctor_fn, true);
    vm.define_value(ctor, Atom::PROTOTYPE, JsValue::from_obj(proto), PropFlags::NONE);
    vm.define_value(proto, Atom::CONSTRUCTOR, JsValue::from_obj(ctor), PropFlags::HIDDEN);
    let tag_val = vm.new_string(tag);
    vm.define_value(proto, Atom::SYM_TO_STRING_TAG, tag_val, PropFlags(PropFlags::CONFIGURABLE));
    super::methods(vm, ctor, statics);
    super::methods(vm, proto, proto_methods);
    for &(gname, gfn) in getters {
        let key = vm.atoms.intern(gname);
        let label = format!("get {gname}");
        super::getter(vm, proto, key, &label, gfn);
    }
    let key = vm.atoms.intern(name);
    vm.define_value(ns, key, JsValue::from_obj(ctor), PropFlags::HIDDEN);
    (ctor, proto)
}

pub(crate) fn value_of_throw(cx: &mut JsContext<'_>, _: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    Err(cx.vm.type_error("Temporal objects cannot be converted to primitive values"))
}

pub(super) fn install(vm: &mut Vm) {
    let ns = vm.new_object();
    let tag = vm.new_string("Temporal");
    vm.define_value(ns, Atom::SYM_TO_STRING_TAG, tag, PropFlags(PropFlags::CONFIGURABLE));
    let key = vm.atoms.intern("Temporal");
    vm.define_value(vm.global, key, JsValue::from_obj(ns), PropFlags::HIDDEN);

    instant::install(vm, ns);
    duration::install(vm, ns);
    plain_time::install(vm, ns);
    plain_date::install(vm, ns);
    plain_date_time::install(vm, ns);
    plain_ym_md::install(vm, ns);
    zoned_date_time::install(vm, ns);
    now::install(vm, ns);
}
