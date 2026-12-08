//! Pure-Rust ECMA-402 `Intl` engine: BCP 47 / UTS 35 locale canonicalization,
//! `Intl.Locale`, `Intl.supportedValuesOf`, `Intl.NumberFormat`, `Intl.DateTimeFormat`,
//! `Intl.Collator`, `Intl.PluralRules`, `Intl.ListFormat`, `Intl.RelativeTimeFormat`,
//! `Intl.DisplayNames`, `Intl.DurationFormat`, and `Intl.Segmenter`.

pub(crate) mod bcp47_data;
pub(crate) mod collator;
pub(crate) mod data;
pub(crate) mod datetime;
pub(crate) mod datetime_fmt;
pub(crate) mod display_names;
pub(crate) mod duration_format;
pub(crate) mod list;
pub(crate) mod locale_obj;
pub(crate) mod locale_tag;
pub(crate) mod number;
pub(crate) mod number_dec;
pub(crate) mod plural;
pub(crate) mod relative;
pub(crate) mod segmenter;
pub(crate) mod tz_data;
pub(crate) mod tz_rules;
mod unit;

use super::{arg, methods};
use crate::atom::Atom;
use crate::error::JsResult;
use crate::object::{ObjectKind, PropFlags};
use crate::value::{JsValue, ObjId};
use crate::vm::{JsContext, NativeCallback, Vm};
use std::rc::Rc;

pub(crate) use locale_tag::locale_list;

#[derive(Clone)]
pub enum IntlData {
    Number(number::NumberFormat),
    Plural(plural::PluralRules),
    Relative(relative::RelativeFormat),
    List(list::ListFormat),
    Collator(collator::Collator),
    DateTime(datetime::DateTimeFormat),
    Locale(locale_obj::IntlLocale),
    DisplayNames(display_names::DisplayNames),
    DurationFormat(duration_format::DurationFormat),
    Segmenter(segmenter::Segmenter),
    Segments(segmenter::SegmentsData),
    SegmentIterator(segmenter::SegmentIteratorData),
}

pub struct IntlObject {
    pub data: IntlData,
    /// The bound `format` or `compare` function, made on its first get.
    pub bound: Option<ObjId>,
}

/// One part of a formatted value, by its ECMA-402 type name.
pub type Part = &'static str;
/// A property list in the making: `resolvedOptions` and the part records.
pub(crate) type Props = Vec<(&'static str, JsValue)>;

/// Indices into `Realm::intl_protos`.
pub(crate) const NUMBER: usize = 0;
pub(crate) const PLURAL: usize = 1;
pub(crate) const RELATIVE: usize = 2;
pub(crate) const LIST: usize = 3;
pub(crate) const COLLATOR: usize = 4;
pub(crate) const DATETIME: usize = 5;
pub(crate) const LOCALE_KIND: usize = 6;
pub(crate) const DISPLAY_NAMES: usize = 7;
pub(crate) const DURATION_FORMAT: usize = 8;
pub(crate) const SEGMENTER: usize = 9;
pub(crate) const SEGMENTS: usize = 10;
pub(crate) const SEGMENT_ITER: usize = 11;

const NAMES: [&str; 10] = [
    "NumberFormat", "PluralRules", "RelativeTimeFormat", "ListFormat", "Collator",
    "DateTimeFormat", "Locale", "DisplayNames", "DurationFormat", "Segmenter",
];

pub(super) fn install(vm: &mut Vm) {
    vm.realm.intl_fallback_symbol =
        vm.atoms.new_symbol(Some(Rc::from("IntlLegacyConstructedSymbol")));
    let intl = vm.new_object();
    let key = vm.atoms.intern("Intl");
    vm.define_value(vm.global, key, JsValue::from_obj(intl), PropFlags::HIDDEN);
    let tag = vm.new_string("Intl");
    vm.define_value(intl, Atom::SYM_TO_STRING_TAG, tag, PropFlags(PropFlags::CONFIGURABLE));
    methods(
        vm,
        intl,
        &[
            ("getCanonicalLocales", 1, get_canonical_locales),
            ("supportedValuesOf", 1, supported_values_of),
        ],
    );
    const CTORS: [(NativeCallback, NativeCallback); 5] = [
        (construct::<NUMBER>, resolved_options::<NUMBER>),
        (construct::<PLURAL>, resolved_options::<PLURAL>),
        (construct::<RELATIVE>, resolved_options::<RELATIVE>),
        (construct::<LIST>, resolved_options::<LIST>),
        (construct::<COLLATOR>, resolved_options::<COLLATOR>),
    ];
    for (k, (ctor_fn, resolved)) in CTORS.into_iter().enumerate() {
        let proto = vm.new_object();
        vm.realm.intl_protos[k] = proto;
        let ctor = vm.new_native_fn(NAMES[k], 0, ctor_fn, true);
        if k == NUMBER {
            vm.realm.intl_ctors[0] = ctor;
        }
        vm.define_value(ctor, Atom::PROTOTYPE, JsValue::from_obj(proto), PropFlags::NONE);
        vm.define_value(proto, Atom::CONSTRUCTOR, JsValue::from_obj(ctor), PropFlags::HIDDEN);
        let key = vm.atoms.intern(NAMES[k]);
        vm.define_value(intl, key, JsValue::from_obj(ctor), PropFlags::HIDDEN);
        methods(vm, ctor, &[("supportedLocalesOf", 1, supported_locales_of)]);
        methods(vm, proto, &[("resolvedOptions", 0, resolved)]);
        let tag = vm.new_string(&format!("Intl.{}", NAMES[k]));
        vm.define_value(proto, Atom::SYM_TO_STRING_TAG, tag, PropFlags(PropFlags::CONFIGURABLE));
    }
    datetime::install(vm, intl);
    locale_obj::install(vm, intl);
    display_names::install(vm, intl);
    duration_format::install(vm, intl);
    segmenter::install(vm, intl);
    number::install(vm);
    plural::install(vm);
    relative::install(vm);
    list::install(vm);
    collator::install(vm);
}

/// `CoerceOptionsToObject`, or `GetOptionsObject` when `strict`: `None`
/// stands for an absent options argument. The object is rooted.
pub(crate) fn options_object(cx: &mut JsContext<'_>, v: JsValue, strict: bool) -> JsResult<Option<ObjId>> {
    if v.is_undefined() {
        return Ok(None);
    }
    if strict && !v.is_object() {
        return Err(cx.vm.type_error("Options must be an object"));
    }
    let o = cx.to_object(v)?;
    cx.root(JsValue::from_obj(o));
    Ok(Some(o))
}

pub(crate) fn option_value(cx: &mut JsContext<'_>, o: Option<ObjId>, name: &str) -> JsResult<JsValue> {
    match o {
        Some(o) => cx.get_named(JsValue::from_obj(o), name),
        None => Ok(JsValue::UNDEFINED),
    }
}

/// `GetOption` for a string: the allowed value `o[name]` spells, or `default`.
pub(crate) fn get_option(
    cx: &mut JsContext<'_>, o: Option<ObjId>, name: &str, allowed: &[&'static str], default: Option<&'static str>,
) -> JsResult<Option<&'static str>> {
    let v = option_value(cx, o, name)?;
    if v.is_undefined() {
        return Ok(default);
    }
    let text = cx.to_string(v)?;
    match allowed.iter().find(|a| ***a == *text) {
        Some(a) => Ok(Some(a)),
        None => Err(cx.vm.range_error(&format!("Invalid value for option {name}"))),
    }
}

/// `GetNumberOption`: `o[name]` floored, a RangeError outside `min..=max`.
pub(crate) fn get_number_option(cx: &mut JsContext<'_>, o: Option<ObjId>, name: &str, min: u32, max: u32) -> JsResult<Option<u32>> {
    let v = option_value(cx, o, name)?;
    if v.is_undefined() {
        return Ok(None);
    }
    let n = cx.to_number(v)?;
    if !(f64::from(min)..=f64::from(max)).contains(&n) {
        return Err(cx.vm.range_error(&format!("{name} value is out of range")));
    }
    Ok(Some(n.floor() as u32))
}

pub(crate) fn get_bool_option(cx: &mut JsContext<'_>, o: Option<ObjId>, name: &str) -> JsResult<bool> {
    let v = option_value(cx, o, name)?;
    Ok(cx.vm.truthy(v))
}

/// `ChainDateTimeFormat` / `ChainNumberFormat` legacy `FallbackSymbol` wrapping:
/// When `Intl.NumberFormat.call(this, ...)` or `Intl.DateTimeFormat.call(this, ...)` is called
/// without `new` and `this` is an instance of `ctor` (and not already an Intl object), attach
/// `created` onto `this` via `%Intl%.[[FallbackSymbol]]` (non-writable, non-enumerable, non-configurable).
pub(crate) fn wrap_legacy_this(
    cx: &mut JsContext<'_>,
    this: JsValue,
    ctor: ObjId,
    created: ObjId,
) -> JsResult<JsValue> {
    if let Some(this_id) = this.as_obj() {
        if this_id != cx.vm.global {
            let is_inst = cx.ordinary_has_instance(JsValue::from_obj(ctor), this)?;
            if is_inst {
                let sym = cx.vm.realm.intl_fallback_symbol;
                let desc = super::object::PropDesc {
                    value: Some(JsValue::from_obj(created)),
                    writable: Some(false),
                    enumerable: Some(false),
                    configurable: Some(false),
                    ..Default::default()
                };
                if !cx.mop_define_own_prop(this_id, sym, desc)? {
                    return Err(cx.vm.type_error("Cannot define Intl legacy fallback property"));
                }
                return Ok(this);
            }
        }
    }
    Ok(JsValue::from_obj(created))
}

/// `UnwrapNumberFormat` / `UnwrapDateTimeFormat`: checks `this` directly, or if `this` is an
/// instance of `ctor`, unwraps `this[%Intl%.[[FallbackSymbol]]]`.
pub(crate) fn unwrap_legacy_this(
    cx: &mut JsContext<'_>,
    this: JsValue,
    k: usize,
    ctor: ObjId,
) -> JsResult<(ObjId, IntlData)> {
    if let Ok(res) = this_data(cx, this, k) {
        return Ok(res);
    }
    if let Some(this_id) = this.as_obj() {
        if cx.ordinary_has_instance(JsValue::from_obj(ctor), this)? {
            let sym = cx.vm.realm.intl_fallback_symbol;
            let val = cx.get_prop(this_id, sym, this)?;
            return this_data(cx, val, k);
        }
    }
    Err(cx.vm.type_error(&format!("Receiver is not an Intl.{}", NAMES[k])))
}

fn construct<const K: usize>(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let nt = cx.vm.native_new_target;
    if nt.is_undefined() && K != NUMBER && K != COLLATOR {
        return Err(cx.vm.type_error(&format!("Intl.{} requires new", NAMES[K])));
    }
    let default = cx.vm.realm.intl_protos[K];
    let proto = if nt.is_undefined() { default } else { cx.prototype_for_new(nt, default)? };
    cx.root(JsValue::from_obj(proto));
    let requested = locale_list(cx, arg(args, 0))?;
    let strict = K == LIST;
    let o = options_object(cx, arg(args, 1), strict)?;
    if K != COLLATOR {
        get_option(cx, o, "localeMatcher", &["lookup", "best fit"], None)?;
    }
    let data = match K {
        NUMBER => IntlData::Number(number::options_with_locales(cx, &requested, o)?),
        PLURAL => IntlData::Plural(plural::options(cx, &requested, o)?),
        RELATIVE => IntlData::Relative(relative::options(cx, &requested, o)?),
        LIST => IntlData::List(list::options(cx, &requested, o)?),
        _ => IntlData::Collator(collator::options(cx, &requested, o)?),
    };
    cx.vm.heap.note_alloc(std::mem::size_of::<IntlObject>());
    let created = cx.vm.alloc_object(Some(proto), ObjectKind::Intl(Box::new(IntlObject { data, bound: None })));
    if nt.is_undefined() && K == NUMBER {
        let ctor = cx.vm.realm.intl_ctors[0];
        return wrap_legacy_this(cx, this, ctor, created);
    }
    Ok(JsValue::from_obj(created))
}

/// The data of `this` when it is an `Intl` object of kind `k`.
pub(crate) fn this_data(cx: &mut JsContext<'_>, this: JsValue, k: usize) -> JsResult<(ObjId, IntlData)> {
    if let Some(id) = this.as_obj() {
        if let ObjectKind::Intl(object) = &cx.vm.heap.obj(id).kind {
            let kind = match object.data {
                IntlData::Number(_) => NUMBER,
                IntlData::Plural(_) => PLURAL,
                IntlData::Relative(_) => RELATIVE,
                IntlData::List(_) => LIST,
                IntlData::Collator(_) => COLLATOR,
                IntlData::DateTime(_) => DATETIME,
                IntlData::Locale(_) => LOCALE_KIND,
                IntlData::DisplayNames(_) => DISPLAY_NAMES,
                IntlData::DurationFormat(_) => DURATION_FORMAT,
                IntlData::Segmenter(_) => SEGMENTER,
                IntlData::Segments(_) => SEGMENTS,
                IntlData::SegmentIterator(_) => SEGMENT_ITER,
            };
            if kind == k {
                return Ok((id, object.data.clone()));
            }
        }
    }
    Err(cx.vm.type_error(&format!("Receiver is not an Intl.{}", NAMES.get(k).copied().unwrap_or("Object"))))
}

/// `get format` and `get compare`: one function bound to the object, made
/// on the first read and the same one afterwards.
pub(crate) fn bound_getter(cx: &mut JsContext<'_>, this: JsValue, k: usize, length: u16) -> JsResult<JsValue> {
    let (id, _) = if k == NUMBER {
        let ctor = cx.vm.realm.intl_ctors[0];
        unwrap_legacy_this(cx, this, k, ctor)?
    } else if k == DATETIME {
        let ctor = cx.vm.realm.intl_ctors[1];
        unwrap_legacy_this(cx, this, k, ctor)?
    } else {
        this_data(cx, this, k)?
    };
    fn slot(vm: &mut Vm, id: ObjId) -> &mut Option<ObjId> {
        let ObjectKind::Intl(object) = &mut vm.heap.obj_mut(id).kind else { unreachable!() };
        &mut object.bound
    }
    if let Some(bound) = *slot(cx.vm, id) {
        return Ok(JsValue::from_obj(bound));
    }
    let bound_idx = match k {
        NUMBER => 0,
        COLLATOR => 1,
        _ => 2,
    };
    let target = cx.vm.realm.intl_bound[bound_idx];
    let bound = cx.vm.helper(
        ObjectKind::BoundFn { target, bound_this: JsValue::from_obj(id), bound_args: Vec::new() },
        i32::from(length),
    );
    *slot(cx.vm, id) = Some(bound);
    Ok(JsValue::from_obj(bound))
}

/// An ordinary object with `props` as enumerable data properties, in order.
pub(crate) fn record(vm: &mut Vm, props: &[(&str, JsValue)]) -> JsValue {
    let o = vm.new_object();
    for &(name, v) in props {
        let key = vm.atoms.intern(name);
        vm.define_value(o, key, v, PropFlags::DEFAULT);
    }
    JsValue::from_obj(o)
}

pub(crate) fn text_of(parts: &[(Part, String)]) -> String {
    parts.iter().map(|(_, text)| text.as_str()).collect()
}

/// The result of a `format` or `formatToParts` method.
pub(crate) fn parts_result(vm: &mut Vm, parts: &[(Part, String)], as_parts: bool, unit: Option<&str>) -> JsValue {
    if !as_parts {
        return vm.new_string(&text_of(parts));
    }
    let mut items = Vec::with_capacity(parts.len());
    for (kind, value) in parts {
        let mut props: Props = vec![("type", vm.new_string(kind)), ("value", vm.new_string(value))];
        if let Some(unit) = unit.filter(|_| *kind != "literal") {
            props.push(("unit", vm.new_string(unit)));
        }
        items.push(record(vm, &props));
    }
    JsValue::from_obj(vm.new_array(items))
}

pub(crate) fn strings(vm: &mut Vm, tags: &[String]) -> JsValue {
    let items = tags.iter().map(|tag| vm.new_string(tag)).collect();
    JsValue::from_obj(vm.new_array(items))
}

pub(crate) fn str_slice_array(vm: &mut Vm, items: &[&str]) -> JsValue {
    let vals = items.iter().map(|s| vm.new_string(s)).collect();
    JsValue::from_obj(vm.new_array(vals))
}

fn get_canonical_locales(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let tags = locale_list(cx, arg(args, 0))?;
    Ok(strings(cx.vm, &tags))
}

/// `Intl.supportedValuesOf(key)` (ECMA-402 §8.3.2).
fn supported_values_of(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let key = cx.to_string(arg(args, 0))?;
    let list: Vec<&str> = match &*key {
        "calendar" => data::SUPPORTED_CALENDARS.to_vec(),
        "collation" => data::SUPPORTED_COLLATIONS.to_vec(),
        "currency" => data::SUPPORTED_CURRENCIES.to_vec(),
        "numberingSystem" => data::NUMBERING_SYSTEMS.iter().map(|&(k, _)| k).collect(),
        "timeZone" => tz_rules::supported_time_zones(),
        "unit" => data::SUPPORTED_UNITS.to_vec(),
        _ => return Err(cx.vm.range_error(&format!("Invalid key for Intl.supportedValuesOf: {key}"))),
    };
    Ok(str_slice_array(cx.vm, &list))
}

/// `SupportedLocalesOf(locales, options)`: shared by all Intl service constructors.
pub(crate) fn supported_locales_of(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let tags = locale_list(cx, arg(args, 0))?;
    let o = options_object(cx, arg(args, 1), false)?;
    get_option(cx, o, "localeMatcher", &["lookup", "best fit"], None)?;
    let supported = locale_tag::supported_locales(&tags);
    Ok(strings(cx.vm, &supported))
}

fn resolved_options<const K: usize>(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (_, data) = if K == NUMBER {
        let ctor = cx.vm.realm.intl_ctors[0];
        unwrap_legacy_this(cx, this, K, ctor)?
    } else {
        this_data(cx, this, K)?
    };
    let mut props: Props = Vec::new();
    match &data {
        IntlData::Number(format) => {
            props.push(("locale", cx.vm.new_string(&format.locale)));
            format.resolved(cx.vm, &mut props, true);
        }
        IntlData::Plural(rules) => plural::resolved(cx.vm, rules, &mut props),
        IntlData::Relative(rf) => relative::resolved(cx.vm, rf, &mut props),
        IntlData::List(lf) => list::resolved(cx.vm, lf, &mut props),
        IntlData::Collator(col) => collator::resolved(cx.vm, col, &mut props),
        _ => {}
    }
    Ok(record(cx.vm, &props))
}
