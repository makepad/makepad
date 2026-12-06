//! `Intl` (ECMA-402) without `DateTimeFormat`: number, plural, relative time
//! and list formatting, and collation, with English (`en-US`) data only.
//!
//! Every locale tag is validated and canonicalized, and the resolved locale
//! is always `en-US`. `Intl.DateTimeFormat` is left for the embedder to add.

pub(crate) mod number;
mod unit;
pub(crate) mod text;

use super::{arg, methods};
use crate::atom::Atom;
use crate::error::JsResult;
use crate::object::{ObjectKind, PropFlags};
use crate::value::{JsValue, ObjId};
use crate::vm::{JsContext, NativeCallback, Vm};
use std::collections::HashSet;

#[derive(Clone, Copy)]
pub enum IntlData {
    Number(number::NumberFormat),
    Plural(text::PluralRules),
    Relative(text::RelativeFormat),
    List(text::ListFormat),
    Collator(text::Collator),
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

/// The only locale with data.
const LOCALE: &str = "en-US";
/// Indices into `Realm::intl_protos`, in `IntlData` order.
pub(crate) const NUMBER: usize = 0;
pub(crate) const PLURAL: usize = 1;
pub(crate) const RELATIVE: usize = 2;
pub(crate) const LIST: usize = 3;
pub(crate) const COLLATOR: usize = 4;
const NAMES: [&str; 5] = ["NumberFormat", "PluralRules", "RelativeTimeFormat", "ListFormat", "Collator"];

pub(super) fn install(vm: &mut Vm) {
    let intl = vm.new_object();
    let key = vm.atoms.intern("Intl");
    vm.define_value(vm.global, key, JsValue::from_obj(intl), PropFlags::HIDDEN);
    let tag = vm.new_string("Intl");
    vm.define_value(intl, Atom::SYM_TO_STRING_TAG, tag, PropFlags(PropFlags::CONFIGURABLE));
    methods(vm, intl, &[("getCanonicalLocales", 1, get_canonical_locales)]);
    const CTORS: [(NativeCallback, NativeCallback); 5] = [
        (construct::<NUMBER>, resolved_options::<NUMBER>),
        (construct::<PLURAL>, resolved_options::<PLURAL>),
        (construct::<RELATIVE>, resolved_options::<RELATIVE>),
        (construct::<LIST>, resolved_options::<LIST>),
        (construct::<COLLATOR>, resolved_options::<COLLATOR>),
    ];
    for (k, (ctor, resolved)) in CTORS.into_iter().enumerate() {
        let proto = vm.new_object();
        vm.realm.intl_protos[k] = proto;
        let ctor = vm.new_native_fn(NAMES[k], 0, ctor, true);
        vm.define_value(ctor, Atom::PROTOTYPE, JsValue::from_obj(proto), PropFlags::NONE);
        vm.define_value(proto, Atom::CONSTRUCTOR, JsValue::from_obj(ctor), PropFlags::HIDDEN);
        let key = vm.atoms.intern(NAMES[k]);
        vm.define_value(intl, key, JsValue::from_obj(ctor), PropFlags::HIDDEN);
        methods(vm, ctor, &[("supportedLocalesOf", 1, supported_locales_of)]);
        methods(vm, proto, &[("resolvedOptions", 0, resolved)]);
        let tag = vm.new_string(&format!("Intl.{}", NAMES[k]));
        vm.define_value(proto, Atom::SYM_TO_STRING_TAG, tag, PropFlags(PropFlags::CONFIGURABLE));
    }
    number::install(vm);
    text::install(vm);
}

/// A structurally valid BCP 47 language tag with its case fixed
/// (`"EN-latn-us"` is `"en-Latn-US"`), or `None`.
pub(crate) fn canonical_tag(tag: &str) -> Option<String> {
    let alpha = |s: &str, lo: usize, hi: usize| (lo..=hi).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphabetic());
    let alnum = |s: &str, lo: usize, hi: usize| (lo..=hi).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric());
    let mut parts = tag.split('-').peekable();
    let language = parts.next()?;
    if !(alpha(language, 2, 3) || alpha(language, 5, 8)) {
        return None;
    }
    let mut out = vec![language.to_ascii_lowercase()];
    if let Some(script) = parts.next_if(|s| alpha(s, 4, 4)) {
        out.push(script[..1].to_ascii_uppercase() + &script[1..].to_ascii_lowercase());
    }
    if let Some(region) = parts.next_if(|s| alpha(s, 2, 2) || s.len() == 3 && s.bytes().all(|b| b.is_ascii_digit())) {
        out.push(region.to_ascii_uppercase());
    }
    // Variants are sorted; neither they nor extension singletons may repeat.
    let first_variant = out.len();
    while let Some(variant) = parts.next_if(|s| alnum(s, 5, 8) || alnum(s, 4, 4) && s.as_bytes()[0].is_ascii_digit()) {
        out.push(variant.to_ascii_lowercase());
    }
    out[first_variant..].sort();
    let mut seen: Vec<String> = out[first_variant..].to_vec();
    // An extension is a singleton and at least one subtag; `x` takes the rest.
    while let Some(singleton) = parts.next() {
        let singleton = singleton.to_ascii_lowercase();
        let shortest = if singleton == "x" { 1 } else { 2 };
        if !alnum(&singleton, 1, 1) || !parts.peek().is_some_and(|s| alnum(s, shortest, 8)) {
            return None;
        }
        out.push(singleton.clone());
        while let Some(subtag) = parts.next_if(|s| alnum(s, shortest, 8)) {
            out.push(subtag.to_ascii_lowercase());
        }
        seen.push(singleton);
    }
    seen.sort();
    seen.windows(2).all(|pair| pair[0] != pair[1]).then(|| out.join("-"))
}

/// `CanonicalizeLocaleList`: the tags of `v`, canonical and without repeats.
pub(crate) fn locale_list(cx: &mut JsContext<'_>, v: JsValue) -> JsResult<Vec<String>> {
    if v.is_undefined() {
        return Ok(Vec::new());
    }
    let items = if v.is_string() {
        vec![v]
    } else {
        cx.to_object(v)?;
        super::array_like_to_vec(cx, v)?
    };
    let mut tags = Vec::new();
    let mut seen = HashSet::new();
    for item in items {
        cx.vm.tick()?;
        if !item.is_string() && !item.is_object() {
            return Err(cx.vm.type_error("A locale must be a string or an object"));
        }
        let text = cx.to_string(item)?;
        let Some(tag) = canonical_tag(&text) else {
            let shown: String = text.chars().take(32).collect();
            return Err(cx.vm.range_error(&format!("Invalid language tag: {shown}")));
        };
        if seen.insert(tag.clone()) {
            tags.push(tag);
        }
    }
    Ok(tags)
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

/// What every constructor and locale-aware method does first: validates the
/// `locales` argument and `localeMatcher`, and returns the options object.
pub(crate) fn setup(cx: &mut JsContext<'_>, args: &[JsValue], strict: bool) -> JsResult<Option<ObjId>> {
    locale_list(cx, arg(args, 0))?;
    let o = options_object(cx, arg(args, 1), strict)?;
    get_option(cx, o, "localeMatcher", &["lookup", "best fit"], None)?;
    Ok(o)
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

fn construct<const K: usize>(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let nt = cx.vm.native_new_target;
    if nt.is_undefined() && K != NUMBER && K != COLLATOR {
        return Err(cx.vm.type_error(&format!("Intl.{} requires new", NAMES[K])));
    }
    let default = cx.vm.realm.intl_protos[K];
    let proto = if nt.is_undefined() { default } else { cx.prototype_for_new(nt, default)? };
    cx.root(JsValue::from_obj(proto));
    let o = setup(cx, args, K == LIST)?;
    let data = match K {
        NUMBER => IntlData::Number(number::options(cx, o)?),
        PLURAL => IntlData::Plural(text::plural_options(cx, o)?),
        RELATIVE => IntlData::Relative(text::relative_options(cx, o)?),
        LIST => IntlData::List(text::list_options(cx, o)?),
        _ => IntlData::Collator(text::collator_options(cx, o)?),
    };
    cx.vm.heap.note_alloc(std::mem::size_of::<IntlObject>());
    Ok(JsValue::from_obj(cx.vm.alloc_object(Some(proto), ObjectKind::Intl(Box::new(IntlObject { data, bound: None })))))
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
            };
            if kind == k {
                return Ok((id, object.data));
            }
        }
    }
    Err(cx.vm.type_error(&format!("Receiver is not an Intl.{}", NAMES[k])))
}

/// `get format` and `get compare`: one function bound to the object, made
/// on the first read and the same one afterwards. Its target is the realm's
/// one `format` or `compare` native (`Realm::intl_bound`), so a read makes
/// one bound function and no native.
pub(crate) fn bound_getter(cx: &mut JsContext<'_>, this: JsValue, k: usize, length: u16) -> JsResult<JsValue> {
    let (id, _) = this_data(cx, this, k)?;
    fn slot(vm: &mut Vm, id: ObjId) -> &mut Option<ObjId> {
        let ObjectKind::Intl(object) = &mut vm.heap.obj_mut(id).kind else { unreachable!() };
        &mut object.bound
    }
    if let Some(bound) = *slot(cx.vm, id) {
        return Ok(JsValue::from_obj(bound));
    }
    let target = cx.vm.realm.intl_bound[usize::from(k == COLLATOR)];
    let bound = cx.vm.helper(ObjectKind::BoundFn { target, bound_this: this, bound_args: Vec::new() }, i32::from(length));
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

/// The result of a `format` or `formatToParts` method: the text, or an array
/// of `{ type, value }` records with `unit` on every part that is no literal.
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

fn strings(vm: &mut Vm, tags: &[String]) -> JsValue {
    let items = tags.iter().map(|tag| vm.new_string(tag)).collect();
    JsValue::from_obj(vm.new_array(items))
}

fn get_canonical_locales(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let tags = locale_list(cx, arg(args, 0))?;
    Ok(strings(cx.vm, &tags))
}

/// The requested tags whose language is English.
fn supported_locales_of(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let mut tags = locale_list(cx, arg(args, 0))?;
    let o = options_object(cx, arg(args, 1), false)?;
    get_option(cx, o, "localeMatcher", &["lookup", "best fit"], None)?;
    tags.retain(|tag| tag.split('-').next() == Some("en"));
    Ok(strings(cx.vm, &tags))
}

fn resolved_options<const K: usize>(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (_, data) = this_data(cx, this, K)?;
    let mut props: Props = vec![("locale", cx.vm.new_string(LOCALE))];
    match &data {
        IntlData::Number(format) => format.resolved(cx.vm, &mut props, true),
        other => text::resolved(cx.vm, other, &mut props),
    }
    Ok(record(cx.vm, &props))
}
