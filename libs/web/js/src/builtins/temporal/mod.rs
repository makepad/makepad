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

struct TemporalNames {
    constructor: &'static str,
    tag: &'static str,
    requires_new: &'static str,
    incompatible: &'static str,
}

// Declaration order fixes the slots in Realm::temporal_protos. Each brand
// check returns its stored field or, for a record, its fields in this order.
macro_rules! temporal_objects {
    ($($kind:ident $fields:tt => $require:ident,)+) => {
        #[derive(Clone, Debug)]
        pub enum TemporalObj {
            $($kind $fields,)+
        }

        #[derive(Clone, Copy, PartialEq, Eq)]
        enum TemporalKind {
            $($kind,)+
        }

        pub(crate) const TYPE_COUNT: usize = [$(TemporalKind::$kind,)+].len();

        impl TemporalObj {
            fn kind(&self) -> TemporalKind {
                match self { $(Self::$kind { .. } => TemporalKind::$kind,)+ }
            }
        }

        impl TemporalKind {
            fn names(self) -> &'static TemporalNames {
                match self {
                    $(Self::$kind => &TemporalNames {
                        constructor: stringify!($kind),
                        tag: concat!("Temporal.", stringify!($kind)),
                        requires_new: concat!("Temporal.", stringify!($kind), " requires 'new'"),
                        incompatible: concat!("Incompatible Temporal.", stringify!($kind), " receiver"),
                    },)+
                }
            }
        }

        $(temporal_objects!(@require $require $kind $fields);)+
    };
    (@require $require:ident $kind:ident ($ty:ty)) => {
        fn $require(cx: &mut JsContext<'_>, this: JsValue) -> JsResult<$ty> {
            match get_temporal(cx.vm, this) {
                Some(TemporalObj::$kind(value)) => Ok(*value),
                _ => Err(cx.vm.type_error(TemporalKind::$kind.names().incompatible)),
            }
        }
    };
    (@require $require:ident $kind:ident { $($field:ident: $ty:ty),+ }) => {
        fn $require(cx: &mut JsContext<'_>, this: JsValue) -> JsResult<($($ty,)+)> {
            match get_temporal(cx.vm, this) {
                Some(TemporalObj::$kind { $($field,)+ }) => Ok(($(*$field,)+)),
                _ => Err(cx.vm.type_error(TemporalKind::$kind.names().incompatible)),
            }
        }
    };
}

temporal_objects! {
    Instant(i128) => require_instant,
    Duration(IsoDuration) => require_duration,
    PlainDate { date: IsoDate, cal: CalendarId } => require_date,
    PlainTime(IsoTime) => require_time,
    PlainDateTime { dt: IsoDateTime, cal: CalendarId } => require_dt,
    PlainYearMonth { date: IsoDate, cal: CalendarId } => require_ym,
    PlainMonthDay { date: IsoDate, cal: CalendarId } => require_md,
    ZonedDateTime { epoch_ns: i128, tz: TimeZone, cal: CalendarId } => require_zdt,
}

pub(crate) fn get_temporal(vm: &Vm, v: JsValue) -> Option<&TemporalObj> {
    let o = v.as_obj()?;
    match &vm.heap.obj(o).kind {
        ObjectKind::Temporal(t) => Some(t),
        _ => None,
    }
}

impl TemporalObj {
    fn with_prototype(self, vm: &mut Vm, proto: ObjId) -> JsValue {
        JsValue::from_obj(vm.alloc_object(Some(proto), ObjectKind::Temporal(Box::new(self))))
    }

    fn construct(self, cx: &mut JsContext<'_>, new_target: JsValue) -> JsResult<JsValue> {
        let fallback = cx.vm.realm.temporal_protos[self.kind() as usize];
        let proto = cx.prototype_for_new(new_target, fallback)?;
        Ok(self.with_prototype(cx.vm, proto))
    }

    #[inline]
    fn alloc(self, vm: &mut Vm) -> JsValue {
        let proto = vm.realm.temporal_protos[self.kind() as usize];
        self.with_prototype(vm, proto)
    }
}

impl TemporalKind {
    fn new_target(self, cx: &mut JsContext<'_>) -> JsResult<JsValue> {
        let nt = cx.vm.native_new_target;
        if nt.is_undefined() {
            return Err(cx.vm.type_error(self.names().requires_new));
        }
        Ok(nt)
    }

    fn to_locale_string(self, cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
        let Some(value) = get_temporal(cx.vm, this).filter(|v| v.kind() == self).cloned() else {
            return Err(cx.vm.type_error(self.names().incompatible));
        };
        match value {
            TemporalObj::Duration(d) => super::intl::duration_format::duration_to_locale_string(cx, &d, args),
            _ => super::intl::datetime::temporal_to_locale_string(cx, &value, args),
        }
    }

    fn define(
        self,
        vm: &mut Vm,
        ns: ObjId,
        length: u16,
        ctor_fn: NativeCallback,
        statics: &[super::MethodDef],
        proto_methods: &[super::MethodDef],
        getters: &[(&str, NativeCallback)],
    ) {
        let names = self.names();
        let proto = vm.new_object();
        vm.realm.temporal_protos[self as usize] = proto;
        let ctor = vm.new_native_fn(names.constructor, length, ctor_fn, true);
        vm.define_value(ctor, Atom::PROTOTYPE, JsValue::from_obj(proto), PropFlags::NONE);
        vm.define_value(proto, Atom::CONSTRUCTOR, JsValue::from_obj(ctor), PropFlags::HIDDEN);
        vm.define_tag(proto, names.tag);
        super::methods(vm, ctor, statics);
        super::methods(vm, proto, proto_methods);
        for &(gname, gfn) in getters {
            let key = vm.atoms.intern(gname);
            let label = format!("get {gname}");
            super::getter(vm, proto, key, &label, gfn);
        }
        let key = vm.atoms.intern(names.constructor);
        vm.define_value(ns, key, JsValue::from_obj(ctor), PropFlags::HIDDEN);
    }
}

pub(crate) fn value_of_throw(cx: &mut JsContext<'_>, _: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    Err(cx.vm.type_error("Temporal objects cannot be converted to primitive values"))
}

pub(super) fn install(vm: &mut Vm) {
    let ns = vm.new_object();
    vm.define_tag(ns, "Temporal");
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
