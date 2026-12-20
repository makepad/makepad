//! `String` and `String.prototype` (ECMA-262 §22.1).
//!
//! Strings are stored as UTF-8 and indexed as UTF-16, as script sees them.
//! An ASCII string is indexed directly; anything else is transcoded for the
//! duration of the call.

use super::regexp::{get_method, is_regexp, regexp_create, require_global, try_dispatch};
use super::{arg, constructor, methods, relative_index};
use crate::atom::Atom;
use crate::error::JsResult;
use crate::js_string::len_u32;
use crate::object::ObjectKind;
use crate::value::{is_js_whitespace, JsValue, StrId};
use crate::vm::{JsContext, Vm};
use crate::wtf16::Utf16Builder;
use std::rc::Rc;

pub(super) fn install(vm: &mut Vm) {
    let proto = vm.realm.string_proto;
    let empty = vm.new_string("");
    vm.set_object_kind(proto, ObjectKind::BoxedPrimitive(empty));
    let ctor = constructor(vm, "String", 1, string_ctor, proto);
    methods(vm, ctor, &[("fromCodePoint", 1, from_code_point), ("fromCharCode", 1, from_char_code), ("raw",1,raw)]);
    methods(
        vm,
        proto,
        &[
            ("toString", 0, value_of),
            ("valueOf", 0, value_of),
            ("charAt", 1, char_at),
            ("charCodeAt", 1, char_code_at),
            ("codePointAt", 1, code_point_at),
            ("at", 1, at),
            ("indexOf", 1, index_of),
            ("lastIndexOf", 1, last_index_of),
            ("includes", 1, includes),
            ("startsWith", 1, starts_with),
            ("endsWith", 1, ends_with),
            ("slice", 2, slice),
            ("substring", 2, substring),
            ("substr", 2, substr),
            ("toUpperCase", 0, to_case::<true>),
            ("toLowerCase", 0, to_case::<false>),
            ("toLocaleUpperCase", 0, to_locale_case::<true>),
            ("toLocaleLowerCase", 0, to_locale_case::<false>),
            ("trim", 0, trim_ends::<true, true>),
            ("trimStart", 0, trim_ends::<true, false>),
            ("trimEnd", 0, trim_ends::<false, true>),
            ("isWellFormed", 0, is_well_formed),
            ("toWellFormed", 0, to_well_formed),
            ("normalize", 0, super::normalize::normalize),
            ("match", 1, match_string),
            ("matchAll", 1, |cx, this, args| match_or_search(cx, this, args, Atom::SYM_MATCH_ALL)),
            ("search", 1, |cx, this, args| match_or_search(cx, this, args, Atom::SYM_SEARCH)),
            ("split", 2, split),
            ("concat", 1, concat),
            ("repeat", 1, repeat),
            ("padStart", 1, |cx, this, args| pad(cx, this, args, true)),
            ("padEnd", 1, |cx, this, args| pad(cx, this, args, false)),
            ("replace", 2, |cx, this, args| replace_impl(cx, this, args, false)),
            ("replaceAll", 2, |cx, this, args| replace_impl(cx, this, args, true)),
            ("localeCompare", 1, locale_compare),
            // Annex B HTML methods (§B.2.2.2). The single argument fills the named attribute.
            ("anchor", 1, |cx, this, args| html(cx, this, args, "a", "name")),
            ("big", 0, |cx, this, args| html(cx, this, args, "big", "")),
            ("blink", 0, |cx, this, args| html(cx, this, args, "blink", "")),
            ("bold", 0, |cx, this, args| html(cx, this, args, "b", "")),
            ("fixed", 0, |cx, this, args| html(cx, this, args, "tt", "")),
            ("fontcolor", 1, |cx, this, args| html(cx, this, args, "font", "color")),
            ("fontsize", 1, |cx, this, args| html(cx, this, args, "font", "size")),
            ("italics", 0, |cx, this, args| html(cx, this, args, "i", "")),
            ("link", 1, |cx, this, args| html(cx, this, args, "a", "href")),
            ("small", 0, |cx, this, args| html(cx, this, args, "small", "")),
            ("strike", 0, |cx, this, args| html(cx, this, args, "strike", "")),
            ("sub", 0, |cx, this, args| html(cx, this, args, "sub", "")),
            ("sup", 0, |cx, this, args| html(cx, this, args, "sup", "")),
        ],
    );
    // Annex B: the same function objects under their old names.
    for (alias, name) in [("trimLeft", "trimStart"), ("trimRight", "trimEnd")] {
        let key = vm.atoms.intern(name);
        if let Some((crate::object::SlotValue::Data(f), _)) = vm.get_own(proto, key) {
            let alias = vm.atoms.intern(alias);
            vm.define_value(proto, alias, f, crate::object::PropFlags::HIDDEN);
        }
    }
}

fn raw(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let source = cx.get_v(arg(args,0), Atom::RAW)?;
    let raw = JsValue::from_obj(cx.to_object(source)?);
    cx.root(raw);
    let len = cx.length_of(raw)?;
    let mut out = Utf16Builder::new();
    for i in 0..len {
        cx.vm.tick()?;
        let text = cx.get_index(raw, i)?;
        let substitution = if i + 1 < len { args.get(i + 1).copied() } else { None };
        for value in std::iter::once(text).chain(substitution) {
            let part = cx.to_str_id(value)?;
            let extra = cx.vm.js_str(part).utf16_len().saturating_mul(2);
            cx.vm.check_alloc(out.approx_bytes().saturating_add(extra))?;
            out.push_js_str(cx.vm.js_str(part));
        }
    }
    Ok(out.finish_value(cx.vm))
}

fn string_ctor(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let v = arg(args, 0);
    let s = if args.is_empty() {
        cx.vm.new_string("")
    } else if let (Some(sym), true) = (v.as_sym(), cx.vm.native_new_target.is_undefined()) {
        let d = cx.vm.atoms.symbol_description(Atom(sym.0));
        cx.vm.new_string(&format!("Symbol({})", d.as_deref().unwrap_or("")))
    } else {
        cx.to_string_value(v)?
    };
    let proto = cx.vm.realm.string_proto;
    super::number::box_if_constructing(cx, s, proto)
}

fn from_code_point(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let mut units = Vec::new();
    cx.vm.check_alloc(args.len().saturating_mul(4))?;
    for &arg in args {
        cx.vm.tick()?;
        let n = cx.to_number(arg)?;
        if n.fract() != 0.0 || !(0.0..=0x10ffff as f64).contains(&n) {
            return Err(cx.vm.range_error("Invalid code point"));
        }
        let cp = n as u32;
        if cp <= 0xffff { units.push(cp as u16); }
        else { units.extend_from_slice(char::from_u32(cp).unwrap().encode_utf16(&mut [0;2])); }
    }
    Ok(cx.vm.new_string_utf16(&units))
}

pub(super) fn from_ascii_code(vm: &mut Vm, _this: JsValue, args: &[JsValue]) -> Option<JsValue> {
    let &[code] = args else { return None };
    let code = u8::try_from(code.as_int()?).ok().filter(u8::is_ascii)?;
    Some(vm.ascii_char_val(code))
}

pub(super) fn from_char_code(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    if args.is_empty() {
        return Ok(JsValue::from_str_id(cx.vm.empty_str));
    }
    if args.len() == 1 {
        let u = cx.to_uint32(args[0])? as u16;
        return Ok(if u < 128 { cx.vm.ascii_char_val(u as u8) } else { cx.vm.new_string_utf16(&[u]) });
    }
    let mut units = Vec::with_capacity(args.len());
    let mut all_ascii = true;
    for &a in args {
        let u = cx.to_uint32(a)? as u16;
        if u >= 128 {
            all_ascii = false;
        }
        units.push(u);
    }
    if all_ascii {
        let bytes: Vec<u8> = units.into_iter().map(|u| u as u8).collect();
        let s = String::from_utf8(bytes).expect("ascii");
        let len = len_u32(s.len());
        return Ok(JsValue::from_str_id(cx.vm.heap.alloc_str_meta(&s, len, true)));
    }
    Ok(cx.vm.new_string_utf16(&units))
}

/// `CreateHTML(this, tag, attribute, value)`: the string inside the tag.
/// Only `"` is escaped, and only in the attribute.
fn html(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue], tag: &str, attribute: &str) -> JsResult<JsValue> {
    let text = this_str(cx, this)?;
    let mut out = format!("<{tag}");
    if !attribute.is_empty() {
        let value = cx.to_string(arg(args, 0))?;
        cx.vm.check_string_len(value.len().saturating_mul(6))?;
        out = format!("{out} {attribute}=\"{}\"", value.replace('"', "&quot;"));
    }
    cx.vm.check_string_len(out.len() + text.len() + 2 * tag.len() + 4)?;
    Ok(cx.vm.new_string(&format!("{out}>{text}</{tag}>")))
}

/// `ToString(RequireObjectCoercible(this))`
fn this_str(cx: &mut JsContext<'_>, this: JsValue) -> JsResult<Rc<str>> {
    if this.is_nullish() {
        return Err(cx.vm.type_error("String.prototype method called on null or undefined"));
    }
    cx.to_string(this)
}

/// The caller keeps a native receiver and arguments live. A conversion
/// can make a new string that must survive later calls into script.
#[inline]
fn argument_str_id(cx: &mut JsContext<'_>, v: JsValue) -> JsResult<StrId> {
    if let Some(id) = v.as_str_id() { return Ok(id); }
    let id = cx.to_str_id(v)?;
    cx.root(JsValue::from_str_id(id));
    Ok(id)
}

/// `ToString(RequireObjectCoercible(this))` preserving lone surrogates.
#[inline]
fn this_str_id(cx: &mut JsContext<'_>, this: JsValue) -> JsResult<StrId> {
    if this.is_nullish() {
        return Err(cx.vm.type_error("String.prototype method called on null or undefined"));
    }
    argument_str_id(cx, this)
}

fn value_of(cx: &mut JsContext<'_>, this: JsValue, _args: &[JsValue]) -> JsResult<JsValue> {
    if this.is_string() {
        return Ok(this);
    }
    if let Some(o) = this.as_obj() {
        if let ObjectKind::BoxedPrimitive(p) = &cx.vm.heap.obj(o).kind {
            if p.is_string() {
                return Ok(*p);
            }
        }
    }
    Err(cx.vm.type_error("Receiver is not a string"))
}

/// The substring of UTF-16 units `start..end` of `id`, preserving surrogates.
fn sub_id(vm: &mut Vm, id: StrId, start: usize, end: usize) -> JsValue {
    if start >= end { return JsValue::from_str_id(vm.empty_str); }
    if !vm.heap.is_ill_formed(id) {
        let (u16_len, is_ascii) = { let e = vm.heap.str_entry(id); (e.utf16_len(), e.is_ascii()) };
        let end = end.min(u16_len);
        if start >= end { return JsValue::from_str_id(vm.empty_str); }
        if start == 0 && end == u16_len { return JsValue::from_str_id(id); }
        let (first, last) = if is_ascii { (Ok(start), Ok(end)) }
            else { (vm.heap.unit_to_byte(id, start), vm.heap.unit_to_byte(id, end)) };
        if let (Ok(b0), Ok(b1)) = (first, last) {
            let text = vm.heap.str_buf(id);
            let slice = &text[b0..b1];
            if slice.len() == 1 && slice.as_bytes()[0] < 128 { return vm.ascii_char_val(slice.as_bytes()[0]); }
            let ascii = is_ascii || slice.is_ascii();
            let len = len_u32(end - start);
            return JsValue::from_str_id(vm.heap.alloc_str_meta(slice, len, ascii));
        }
        // An end inside a surrogate pair takes one half of its 4-byte char.
        let b0 = first.unwrap_or_else(|next| next - 4);
        let (Ok(b1) | Err(b1)) = last;
        let units: Vec<u16> = vm.heap.str(id)[b0..b1].encode_utf16().skip(first.is_err().into()).take(end - start).collect();
        return vm.new_string_utf16(&units);
    }
    let units = &vm.heap.ill_formed[&id.0];
    let units = units[start..end.min(units.len()).max(start)].to_vec();
    vm.new_string_utf16(&units)
}

/// The first occurrence of `needle` in `hay` at or after unit `from`.
fn find(hay: &[u16], needle: &[u16], from: usize) -> Option<usize> {
    if needle.is_empty() { return (from <= hay.len()).then_some(from); }
    if needle.len() > hay.len() { return None; }
    (from..=hay.len() - needle.len()).find(|&i| hay[i..i + needle.len()] == *needle)
}

fn position(cx: &mut JsContext<'_>, v: JsValue, len: usize) -> JsResult<usize> {
    if let Some(i) = v.as_int() { return Ok((i.max(0) as usize).min(len)); }
    if v.is_undefined() { return Ok(0); }
    Ok(cx.to_integer(v)?.clamp(0.0, len as f64) as usize)
}

/// The character of the ASCII string `this` at the index `args` holds.
fn ascii_at(vm: &Vm, this: JsValue, args: &[JsValue]) -> Option<u8> {
    let (id, &[index]) = (this.as_str_id()?, args) else { return None };
    if vm.heap.is_ill_formed(id) || !vm.heap.str_entry(id).is_ascii() { return None; }
    vm.heap.str_bytes(id).get(usize::try_from(index.as_int()?).ok()?).copied()
}

pub(super) fn ascii_char_at(vm: &mut Vm, this: JsValue, args: &[JsValue]) -> Option<JsValue> {
    ascii_at(vm, this, args).map(|c| vm.ascii_char_val(c))
}

pub(super) fn ascii_code_at(vm: &mut Vm, this: JsValue, args: &[JsValue]) -> Option<JsValue> {
    ascii_at(vm, this, args).map(|c| JsValue::from_i32(c.into()))
}

pub(super) fn char_at(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let id = this_str_id(cx, this)?;
    let i = cx.to_integer(arg(args, 0))?;
    if i < 0.0 { return Ok(JsValue::from_str_id(cx.vm.empty_str)); }
    Ok(cx.vm.string_char_at(id, i as usize).unwrap_or_else(|| JsValue::from_str_id(cx.vm.empty_str)))
}

pub(super) fn char_code_at(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let id = this_str_id(cx, this)?;
    let i = cx.to_integer(arg(args, 0))?;
    if i < 0.0 { return Ok(JsValue::NAN); }
    let idx = i as usize;
    let unit = if !cx.vm.heap.is_ill_formed(id) && cx.vm.heap.str_entry(id).is_ascii() {
        cx.vm.heap.str_bytes(id).get(idx).map(|&b| b as u16)
    } else {
        cx.vm.heap.code_unit_at(id, idx)
    };
    Ok(unit.map_or(JsValue::NAN, |u| JsValue::from_i32(u as i32)))
}

fn code_point_at(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let id = this_str_id(cx, this)?;
    let i = cx.to_integer(arg(args, 0))?;
    if i < 0.0 { return Ok(JsValue::UNDEFINED); }
    Ok(cx.vm.heap.code_point_at(id, i as usize).map_or(JsValue::UNDEFINED, |cp| JsValue::number(cp as f64)))
}

fn at(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let id = this_str_id(cx, this)?;
    let len = cx.vm.heap.str_entry(id).utf16_len() as f64;
    let i = cx.to_integer(arg(args, 0))?;
    let i = if i < 0.0 { len + i } else { i };
    if i < 0.0 { return Ok(JsValue::UNDEFINED); }
    Ok(cx.vm.string_char_at(id, i as usize).unwrap_or(JsValue::UNDEFINED))
}

fn search_ids(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue], reject_re: bool) -> JsResult<(StrId, StrId, usize)> {
    let id = this_str_id(cx, this)?;
    if reject_re && is_regexp(cx, arg(args, 0))? {
        return Err(cx.vm.type_error("Search string cannot be a RegExp"));
    }
    let needle_id = argument_str_id(cx, arg(args, 0))?;
    let hay_len = cx.vm.heap.str_entry(id).utf16_len();
    Ok((id, needle_id, hay_len))
}

/// Search for one surrogate in well-formed UTF-8. Repeated searches
/// advance through the unit index instead of transcoding the full text.
fn find_surrogate(heap: &mut crate::gc::GcHeap, id: StrId, needle: u16, from: usize, backwards: bool) -> Option<usize> {
    if backwards {
        let end = from.saturating_add(1).min(heap.str_entry(id).utf16_len());
        let bound = heap.unit_to_byte(id, end);
        let (Ok(byte) | Err(byte)) = bound;
        let reverse = heap.str(id)[..byte].chars().rev().flat_map(|c| {
            let mut units = [0; 2];
            let len = c.encode_utf16(&mut units).len();
            units.into_iter().take(len).rev()
        });
        // If the end cuts a pair, skip its low half on the way back.
        reverse.skip(usize::from(bound.is_err())).position(|u| u == needle).map(|i| end - 1 - i)
    } else {
        let bound = heap.unit_to_byte(id, from);
        let start = bound.unwrap_or_else(|next| next - 4);
        // Likewise, start at the low half if the high one precedes `from`.
        heap.str(id)[start..].encode_utf16().skip(usize::from(bound.is_err())).position(|u| u == needle).map(|i| from + i)
    }
}

fn find_forward(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue], reject_re: bool) -> JsResult<Option<usize>> {
    let (id, needle_id, hay_len) = search_ids(cx, this, args, reject_re)?;
    let from = position(cx, arg(args, 1), hay_len)?;
    let heap = &mut cx.vm.heap;
    if heap.str_entry(id).is_ascii() {
        let needle = heap.str_entry(needle_id);
        if !needle.is_ascii() || needle.byte_len() > hay_len - from { return Ok(None); }
        if needle.byte_len() == 0 { return Ok(Some(from)); }
        if needle.byte_len() <= 8 {
            let hay = &heap.str_bytes(id)[from..];
            return Ok(crate::regexp::scan::find_short(hay, heap.str_bytes(needle_id), false).map(|i| from + i));
        }
    }
    if heap.is_ill_formed(id) || heap.is_ill_formed(needle_id) {
        if !heap.is_ill_formed(id) {
            if let &[u] = &*heap.ill_formed[&needle_id.0] { return Ok(find_surrogate(heap, id, u, from, false)); }
        }
        return Ok(find(&heap.js_str(id).to_utf16(), &heap.js_str(needle_id).to_utf16(), from));
    }
    Ok(heap.find_str(id, needle_id, from))
}

fn index_of(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let found = find_forward(cx, this, args, false)?;
    Ok(found.map_or(JsValue::from_i32(-1), |i| JsValue::number(i as f64)))
}

fn last_index_of(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (id, needle_id, hay_len) = search_ids(cx, this, args, false)?;
    let n = cx.to_number(arg(args, 1))?;
    let from = if n.is_nan() { hay_len } else { n.clamp(0.0, hay_len as f64) as usize };
    let found = if !cx.vm.heap.is_ill_formed(id) && !cx.vm.heap.is_ill_formed(needle_id) {
        cx.vm.heap.rfind_str(id, needle_id, from)
    } else if !cx.vm.heap.is_ill_formed(id) && cx.vm.heap.str_entry(needle_id).utf16_len() == 1 {
        let u = cx.vm.heap.ill_formed[&needle_id.0][0];
        find_surrogate(&mut cx.vm.heap, id, u, from, true)
    } else {
        let (hay, needle) = (cx.vm.js_str(id).to_utf16(), cx.vm.js_str(needle_id).to_utf16());
        if needle.len() > hay.len() { None } else {
            let last = from.min(hay.len() - needle.len());
            (0..=last).rev().find(|&i| hay[i..i + needle.len()] == *needle)
        }
    };
    Ok(found.map_or(JsValue::from_i32(-1), |i| JsValue::number(i as f64)))
}

pub(super) fn includes(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    Ok(JsValue::from_bool(find_forward(cx, this, args, true)?.is_some()))
}

pub(super) fn plain_includes(vm: &mut Vm, this: JsValue, args: &[JsValue]) -> Option<JsValue> {
    let &[search] = args else { return None };
    let (text, part) = (this.as_str_id()?, search.as_str_id()?);
    if vm.heap.is_ill_formed(text) || vm.heap.is_ill_formed(part) { return None; }
    Some(JsValue::from_bool(vm.heap.str(text).contains(vm.heap.str(part))))
}

/// With no offset and well-formed strings, byte and UTF-16 boundaries
/// agree. Other inputs need the normal conversion and RegExp checks.
pub(super) fn string_boundary<const END: bool>(vm: &mut Vm, this: JsValue, args: &[JsValue]) -> Option<JsValue> {
    let &[search] = args else { return None };
    let (text, part) = (this.as_str_id()?, search.as_str_id()?);
    if vm.heap.is_ill_formed(text) || vm.heap.is_ill_formed(part) { return None; }
    let (text, part) = (vm.heap.str_bytes(text), vm.heap.str_bytes(part));
    Some(JsValue::from_bool(if END { text.ends_with(part) } else { text.starts_with(part) }))
}

pub(super) fn starts_with(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (id, needle_id, hay_len) = search_ids(cx, this, args, true)?;
    let from = position(cx, arg(args, 1), hay_len)?;
    let hit = if cx.vm.heap.str_entry(needle_id).is_empty() { true }
    else if cx.vm.heap.str_entry(id).is_ascii() {
        cx.vm.heap.str_bytes(id)[from..].starts_with(cx.vm.heap.str_bytes(needle_id))
    } else if !cx.vm.heap.is_ill_formed(id) && !cx.vm.heap.is_ill_formed(needle_id) {
        cx.vm.heap.starts_with_at(id, needle_id, from)
    } else if cx.vm.heap.str_entry(needle_id).utf16_len() == 1 {
        let needle = cx.vm.heap.code_unit_at(needle_id, 0);
        cx.vm.heap.code_unit_at(id, from) == needle
    } else {
        cx.vm.js_str(id).to_utf16()[from..].starts_with(&cx.vm.js_str(needle_id).to_utf16())
    };
    Ok(JsValue::from_bool(hit))
}

pub(super) fn ends_with(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (id, needle_id, hay_len) = search_ids(cx, this, args, true)?;
    let end = if arg(args, 1).is_undefined() { hay_len } else { position(cx, arg(args, 1), hay_len)? };
    let hit = if cx.vm.heap.str_entry(needle_id).is_empty() { true }
    else if cx.vm.heap.str_entry(id).is_ascii() {
        cx.vm.heap.str_bytes(id)[..end].ends_with(cx.vm.heap.str_bytes(needle_id))
    } else if !cx.vm.heap.is_ill_formed(id) && !cx.vm.heap.is_ill_formed(needle_id) {
        cx.vm.heap.ends_with_at(id, needle_id, end)
    } else if cx.vm.heap.str_entry(needle_id).utf16_len() == 1 {
        let needle = cx.vm.heap.code_unit_at(needle_id, 0);
        end.checked_sub(1).and_then(|i| cx.vm.heap.code_unit_at(id, i)) == needle
    } else {
        cx.vm.js_str(id).to_utf16()[..end].ends_with(&cx.vm.js_str(needle_id).to_utf16())
    };
    Ok(JsValue::from_bool(hit))
}

fn slice(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let id = this_str_id(cx, this)?;
    let len = cx.vm.heap.str_entry(id).utf16_len();
    let range = super::slice_range(cx, args, len)?;
    Ok(sub_id(cx.vm, id, range.start, range.end))
}

fn substring(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let id = this_str_id(cx, this)?;
    let len = cx.vm.heap.str_entry(id).utf16_len();
    let a = position(cx, arg(args, 0), len)?;
    let b = if arg(args, 1).is_undefined() { len } else { position(cx, arg(args, 1), len)? };
    Ok(sub_id(cx.vm, id, a.min(b), a.max(b)))
}

fn substr(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let id = this_str_id(cx, this)?;
    let len = cx.vm.heap.str_entry(id).utf16_len();
    let start = relative_index(cx, arg(args, 0), len, 0)?;
    let count = if arg(args, 1).is_undefined() { len - start } else { position(cx, arg(args, 1), len - start)? };
    Ok(sub_id(cx.vm, id, start, start + count))
}

pub(super) fn ascii_case<const UPPER: bool>(vm: &mut Vm, this: JsValue, _: &[JsValue]) -> Option<JsValue> {
    let id = this.as_str_id()?;
    if vm.heap.is_ill_formed(id) || !vm.heap.str_entry(id).is_ascii() { return None; }
    let s = vm.str_of(id);
    let unchanged = if UPPER { !s.bytes().any(|b| b.is_ascii_lowercase()) } else { !s.bytes().any(|b| b.is_ascii_uppercase()) };
    if unchanged { return Some(this); }
    let out = if UPPER { s.to_ascii_uppercase() } else { s.to_ascii_lowercase() };
    Some(JsValue::from_str_id(vm.heap.alloc_str_meta(&out, len_u32(out.len()), true)))
}

pub(super) fn to_case<const UPPER: bool>(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let id = this_str_id(cx, this)?;
    if let Some(value) = ascii_case::<UPPER>(cx.vm, JsValue::from_str_id(id), &[]) { return Ok(value); }
    let out = if UPPER { cx.vm.str_of(id).to_uppercase() } else { cx.vm.str_of(id).to_lowercase() };
    Ok(cx.vm.new_string(&out))
}

/// `toLocaleUpperCase(locales)` and `toLocaleLowerCase(locales)`: ECMA-402 locale-aware
/// SpecialCasing (`tr`/`az` dotted/dotless I, `lt` Lithuanian combining dot above).
fn to_locale_case<const UPPER: bool>(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let s = this_str(cx, this)?;
    let requested = super::intl::locale_list(cx, arg(args, 0))?;
    let res = super::intl::locale_tag::resolve_locale(cx.vm.default_locale, &requested, &[]);
    let lang = res.data_locale.split('-').next().unwrap_or("en");
    let out = if matches!(lang, "tr" | "az") {
        locale_case_turkic::<UPPER>(&s)
    } else if lang == "lt" {
        locale_case_lithuanian::<UPPER>(&s)
    } else if UPPER {
        s.to_uppercase()
    } else {
        s.to_lowercase()
    };
    Ok(cx.vm.new_string(&out))
}

fn is_ccc_above(c: char) -> bool {
    super::normalize::combining_class(c as u32) == 230
}

fn is_combining_non_zero(c: char) -> bool {
    super::normalize::combining_class(c as u32) != 0
}

fn is_soft_dotted(c: char) -> bool {
    matches!(
        c as u32,
        0x0069 | 0x006A | 0x012F | 0x0249 | 0x0268 | 0x029D | 0x02B2 | 0x03F3 | 0x0456 | 0x0458
            | 0x1D62 | 0x1D96 | 0x1DA4 | 0x1DA8 | 0x1E2D | 0x1ECB | 0x2071 | 0x2148 | 0x2149
            | 0x2C7C | 0x1DF1A | 0x1E04C | 0x1E068 | 0x1D422..=0x1D423 | 0x1D456..=0x1D457
            | 0x1D48A..=0x1D48B | 0x1D4BE..=0x1D4BF | 0x1D4F2..=0x1D4F3 | 0x1D526..=0x1D527
            | 0x1D55A..=0x1D55B | 0x1D58E..=0x1D58F | 0x1D5C2..=0x1D5C3 | 0x1D5F6..=0x1D5F7
            | 0x1D62A..=0x1D62B | 0x1D65E..=0x1D65F | 0x1D692..=0x1D693
    )
}

fn locale_case_turkic<const UPPER: bool>(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if UPPER {
            if c == 'i' {
                out.push('\u{0130}'); // İ
            } else {
                for u in c.to_uppercase() {
                    out.push(u);
                }
            }
        } else if c == '\u{0130}' {
            out.push('i');
        } else if c == 'I' {
            // Check Before_Dot: followed by zero or more non-above combining marks then U+0307
            let mut j = i + 1;
            while j < chars.len() && is_combining_non_zero(chars[j]) && !is_ccc_above(chars[j]) {
                j += 1;
            }
            if j < chars.len() && chars[j] == '\u{0307}' {
                out.push('i');
                // Copy intervening marks and skip the U+0307
                for &m in &chars[i + 1..j] {
                    out.push(m);
                }
                i = j + 1;
                continue;
            } else {
                out.push('\u{0131}'); // ı (dotless i)
            }
        } else {
            for l in c.to_lowercase() {
                out.push(l);
            }
        }
        i += 1;
    }
    out
}

fn locale_case_lithuanian<const UPPER: bool>(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if UPPER {
            if c == '\u{0307}' {
                // Remove COMBINING DOT ABOVE after Soft_Dotted (with optional intervening non-above marks)
                let mut k = i;
                let mut after_soft = false;
                while k > 0 {
                    k -= 1;
                    if is_soft_dotted(chars[k]) {
                        after_soft = true;
                        break;
                    }
                    if !is_combining_non_zero(chars[k]) || is_ccc_above(chars[k]) {
                        break;
                    }
                }
                if after_soft {
                    i += 1;
                    continue;
                }
            }
            for u in c.to_uppercase() {
                out.push(u);
            }
        } else {
            // Lowercase Lithuanian:
            // Ì -> i + \u{0307} + \u{0300}, Í -> i + \u{0307} + \u{0301}, Ĩ -> i + \u{0307} + \u{0303}
            // I/J/Į followed by More_Above -> i/j/į + \u{0307}
            match c {
                '\u{00CC}' => out.push_str("i\u{0307}\u{0300}"),
                '\u{00CD}' => out.push_str("i\u{0307}\u{0301}"),
                '\u{0128}' => out.push_str("i\u{0307}\u{0303}"),
                'I' | 'J' | '\u{012E}' => {
                    let mut j = i + 1;
                    let mut more_above = false;
                    while j < chars.len() && is_combining_non_zero(chars[j]) {
                        if is_ccc_above(chars[j]) {
                            more_above = true;
                            break;
                        }
                        j += 1;
                    }
                    for l in c.to_lowercase() {
                        out.push(l);
                    }
                    if more_above {
                        out.push('\u{0307}');
                    }
                }
                _ => {
                    for l in c.to_lowercase() {
                        out.push(l);
                    }
                }
            }
        }
        i += 1;
    }
    out
}

fn trim_utf16(units: &[u16], start: bool, end: bool) -> &[u16] {
    let ws = |&u: &u16| char::from_u32(u as u32).is_some_and(is_js_whitespace);
    let lo = if start { units.iter().position(|u| !ws(u)).unwrap_or(units.len()) } else { 0 };
    let hi = if end { units[lo..].iter().rposition(|u| !ws(u)).map_or(lo, |i| lo + i + 1) } else { units.len() };
    &units[lo..hi]
}

/// `trim`, `trimStart` and `trimEnd`; a string with nothing to trim is itself.
fn trim_ends<const START: bool, const END: bool>(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let id = this_str_id(cx, this)?;
    if let Some(u) = cx.vm.heap.ill_formed.get(&id.0).cloned() {
        return Ok(cx.vm.new_string_utf16(trim_utf16(&u, START, END)));
    }
    let s = cx.vm.heap.str_buf(id);
    let mut part: &str = &s;
    if START { part = part.trim_start_matches(is_js_whitespace); }
    if END { part = part.trim_end_matches(is_js_whitespace); }
    if part.len() == s.len() { return Ok(JsValue::from_str_id(id)); }
    Ok(cx.vm.new_string(part))
}

fn is_well_formed(cx: &mut JsContext<'_>, this: JsValue, _args: &[JsValue]) -> JsResult<JsValue> {
    let id = this_str_id(cx, this)?;
    Ok(JsValue::from_bool(!cx.vm.heap.is_ill_formed(id)))
}

fn to_well_formed(cx: &mut JsContext<'_>, this: JsValue, _args: &[JsValue]) -> JsResult<JsValue> {
    let id = this_str_id(cx, this)?;
    if !cx.vm.heap.is_ill_formed(id) {
        Ok(JsValue::from_str_id(id))
    } else {
        let s = cx.vm.heap.str_rc(id);
        Ok(cx.vm.new_string_rc(s))
    }
}

fn dispatch(cx: &mut JsContext, this: JsValue, args: &[JsValue], key: Atom, global: bool) -> JsResult<Option<JsValue>> {
    if this.is_nullish() { return Err(cx.vm.type_error("String method called on null or undefined")); }
    let pattern = arg(args,0);
    // Only an object can carry the method: a primitive's prototype is not asked.
    if !pattern.is_object() { return Ok(None); }
    if let Some(result) = try_dispatch(cx,this,pattern,arg(args,1),key,global)? { return Ok(Some(result)); }
    if global { require_global(cx,pattern)?; }
    let Some(f) = get_method(cx,pattern,key)? else { return Ok(None) };
    let arguments = [this,arg(args,1)];
    let count = if key == Atom::SYM_REPLACE || key == Atom::SYM_SPLIT { 2 } else { 1 };
    Ok(Some(cx.call(f,pattern,&arguments[..count])?))
}
pub(super) fn match_string(cx: &mut JsContext, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    match_or_search(cx, this, args, Atom::SYM_MATCH)
}
fn match_or_search(cx: &mut JsContext, this: JsValue, args: &[JsValue], key: Atom) -> JsResult<JsValue> {
    let global = key == Atom::SYM_MATCH_ALL;
    if let Some(r) = dispatch(cx,this,args,key,global)? { return Ok(r); }
    let s = cx.to_string_value(this)?;
    cx.root(s);
    let f = if global { cx.vm.new_string("g") } else { JsValue::UNDEFINED };
    cx.root(f);
    let rx = regexp_create(cx,arg(args,0),f)?;
    cx.root(rx);
    let method = cx.get_v(rx,key)?;
    cx.call(method,rx,&[s])
}
fn split(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    if let Some(r) = dispatch(cx,this,args,Atom::SYM_SPLIT,false)? { return Ok(r); }
    let id = argument_str_id(cx, this)?;
    let limit = arg(args, 1);
    let limit = if limit.is_undefined() { u32::MAX } else { cx.to_uint32(limit)? } as usize;
    let sep = arg(args, 0);
    let mut values = Vec::new();
    if sep.is_undefined() {
        if limit != 0 { values.push(JsValue::from_str_id(id)); }
    } else {
        let sep_id = argument_str_id(cx, sep)?;
        if cx.vm.heap.str_entry(sep_id).is_empty() {
            if !cx.vm.heap.is_ill_formed(id) && cx.vm.heap.str_entry(id).is_ascii() {
                let s = cx.vm.heap.str_buf(id);
                let n = s.len().min(limit);
                values.reserve(n.min(1 << 16));
                for (k, &b) in s.as_bytes()[..n].iter().enumerate() {
                    if (k & 63) == 0 { cx.vm.tick()?; }
                    values.push(cx.vm.ascii_char_val(b));
                }
            } else {
                let hay = cx.vm.js_str(id).to_utf16().into_owned();
                for unit in hay.into_iter().take(limit) {
                    cx.vm.tick()?;
                    values.push(cx.vm.new_string_utf16(&[unit]));
                }
            }
        } else if !cx.vm.heap.is_ill_formed(id) && !cx.vm.heap.is_ill_formed(sep_id) {
            let s = cx.vm.heap.str_buf(id);
            let sep = cx.vm.heap.str_buf(sep_id);
            let ascii = cx.vm.heap.str_entry(id).is_ascii();
            match sep.as_bytes() {
                &[b] => split_parts(cx.vm, id, s.len(), ascii, s.split(b as char).take(limit), &mut values)?,
                _ => split_parts(cx.vm, id, s.len(), ascii, s.split(&*sep).take(limit), &mut values)?,
            }
        } else {
            let hay = cx.vm.js_str(id).to_utf16().into_owned();
            let needle = cx.vm.js_str(sep_id).to_utf16().into_owned();
            let mut pos = 0;
            while values.len() < limit {
                cx.vm.tick()?;
                match find(&hay, &needle, pos) {
                    Some(at) => {
                        values.push(cx.vm.new_string_utf16(&hay[pos..at]));
                        pos = at + needle.len();
                    }
                    None => {
                        values.push(cx.vm.new_string_utf16(&hay[pos..]));
                        break;
                    }
                }
            }
        }
    }
    Ok(JsValue::from_obj(cx.vm.new_array(values)))
}

/// The parts of a split of `id`, `whole` bytes long, as string values.
fn split_parts<'a>(
    vm: &mut Vm,
    id: StrId,
    whole: usize,
    ascii: bool,
    parts: impl Iterator<Item = &'a str>,
    values: &mut Vec<JsValue>,
) -> JsResult<()> {
    for part in parts {
        vm.tick()?;
        values.push(match part.len() {
            n if n == whole => JsValue::from_str_id(id),
            n if ascii && n > 1 => JsValue::from_str_id(vm.heap.alloc_str_meta(part, len_u32(n), true)),
            _ => vm.new_string(part),
        });
    }
    Ok(())
}

fn concat(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let id = this_str_id(cx, this)?;
    // Two strings join as `+` does: a long result is a rope, not a copy.
    if let &[a] = args {
        let piece = cx.to_str_id(a)?;
        return cx.vm.concat_str_ids(id, piece);
    }
    let mut out = Utf16Builder::new();
    out.push_js_str(cx.vm.js_str(id));
    for &a in args {
        let piece = cx.to_str_id(a)?;
        let extra = cx.vm.js_str(piece).utf16_len().saturating_mul(2);
        cx.vm.check_string_len(out.approx_bytes().saturating_add(extra))?;
        out.push_js_str(cx.vm.js_str(piece));
    }
    Ok(out.finish_value(cx.vm))
}

fn repeat(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let id = this_str_id(cx, this)?;
    let n = cx.to_integer(arg(args, 0))?;
    if n < 0.0 || n.is_infinite() {
        return Err(cx.vm.range_error("Invalid count value"));
    }
    if cx.vm.js_str(id).is_empty() || n == 0.0 {
        return Ok(cx.vm.new_string(""));
    }
    if let Some(u) = cx.vm.heap.ill_formed.get(&id.0).cloned() {
        let count = n as usize;
        cx.reserve_string((n * (u.len() * 2) as f64).min(usize::MAX as f64) as usize)?;
        let mut out = Vec::with_capacity(u.len().saturating_mul(count));
        for _ in 0..count { out.extend_from_slice(&u); }
        return Ok(cx.vm.new_string_utf16(&out));
    }
    let s = cx.vm.heap.str_buf(id);
    cx.reserve_string((n * s.len() as f64).min(usize::MAX as f64) as usize)?;
    Ok(cx.vm.new_string(&s.repeat(n as usize)))
}

fn pad(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue], at_start: bool) -> JsResult<JsValue> {
    let id = this_str_id(cx, this)?;
    let target = cx.to_integer(arg(args, 0))?;
    let filler = if arg(args, 1).is_undefined() {
        cx.vm.new_string(" ").as_str_id().unwrap()
    } else {
        cx.to_str_id(arg(args, 1))?
    };
    cx.root(JsValue::from_str_id(filler));
    let len = cx.vm.js_str(id).utf16_len();
    if target <= len as f64 || cx.vm.js_str(filler).is_empty() {
        return Ok(JsValue::from_str_id(id));
    }
    // A UTF-16 unit is at most three UTF-8 bytes.
    cx.reserve_string((target * 3.0).min(usize::MAX as f64) as usize)?;
    let fill_units = cx.vm.js_str(filler).to_utf16().into_owned();
    let pad_len = target as usize - len;
    let mut units = Vec::with_capacity(target as usize);
    if at_start {
        units.extend(fill_units.iter().copied().cycle().take(pad_len));
        cx.vm.js_str(id).push_to_utf16(&mut units);
    } else {
        cx.vm.js_str(id).push_to_utf16(&mut units);
        units.extend(fill_units.iter().copied().cycle().take(pad_len));
    }
    Ok(cx.vm.new_string_utf16(&units))
}

/// Expands the GetSubstitution forms available to string patterns.
fn substitution(vm: &mut Vm, out: &mut String, mut text: &str, before: &str, matched: &str, after: &str) -> JsResult<()> {
    while let Some(at) = text.find('$') {
        vm.tick()?;
        vm.check_string_len(out.len().saturating_add(at))?;
        out.push_str(&text[..at]);
        text = &text[at + 1..];
        let piece = match text.as_bytes().first() {
            Some(b'$') => "$",
            Some(b'&') => matched,
            Some(b'`') => before,
            Some(b'\'') => after,
            _ => {
                vm.check_string_len(out.len().saturating_add(1))?;
                out.push('$');
                continue;
            }
        };
        vm.check_string_len(out.len().saturating_add(piece.len()))?;
        out.push_str(piece);
        text = &text[1..];
    }
    vm.check_string_len(out.len().saturating_add(text.len()))?;
    out.push_str(text);
    Ok(())
}

/// `replace` and `replaceAll` with a string pattern; the replacement is a
/// string (with `$&` and `$$`) or a function.
fn replace_impl(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue], all: bool) -> JsResult<JsValue> {
    if let Some(r) = dispatch(cx,this,args,Atom::SYM_REPLACE,all)? { return Ok(r); }
    let id = this_str_id(cx, this)?;
    let pattern_id = argument_str_id(cx, arg(args, 0))?;
    let replacement = arg(args, 1);
    let template = if cx.vm.is_callable(replacement) {
        None
    } else {
        let t = argument_str_id(cx, replacement)?;
        Some(cx.vm.heap.str_buf(t))
    };
    let ascii = cx.vm.heap.str_entry(id).is_ascii();
    // Read each text once: an inline string is checked as UTF-8 per read.
    let (s, pattern) = (cx.vm.heap.str_buf(id), cx.vm.heap.str_buf(pattern_id));
    let (s, pattern): (&str, &str) = (&s, &pattern);
    // Matches do not overlap; an empty pattern matches between all characters.
    let mut matches = s.match_indices(pattern).map(|(start, _)| start).peekable();
    if matches.peek().is_none() { return Ok(JsValue::from_str_id(id)); }
    let mut out = String::new();
    // Bytes of `s` already replaced or copied into `out`.
    let mut done = 0;
    let (mut previous_byte, mut previous_unit) = (0, 0);
    for start in matches {
        cx.vm.tick()?;
        cx.vm.check_string_len(out.len() + (start - done))?;
        out.push_str(&s[done..start]);
        done = start + pattern.len();
        match &template {
            Some(t) => substitution(cx.vm, &mut out, t, &s[..start], pattern, &s[done..])?,
            None => {
                // Matches arrive in order. Count each UTF-16 unit once,
                // even when a callback replaces every character.
                let position = if ascii { start } else {
                    previous_unit += crate::object::utf16_len(&s[previous_byte..start]);
                    previous_byte = start;
                    previous_unit
                };
                let mark = cx.root_mark();
                let call_args = [JsValue::from_str_id(pattern_id), JsValue::number(position as f64), JsValue::from_str_id(id)];
                let r = cx.call(replacement, JsValue::UNDEFINED, &call_args)?;
                let piece = cx.to_str_id(r)?;
                let piece = cx.vm.heap.str_buf(piece);
                cx.vm.check_string_len(out.len().saturating_add(piece.len()))?;
                out.push_str(&piece);
                cx.root_reset(mark);
            }
        }
        if !all { break; }
    }
    let rest = &s[done..];
    cx.vm.check_string_len(out.len().saturating_add(rest.len()))?;
    out.push_str(rest);
    Ok(cx.vm.new_string(&out))
}

fn locale_compare(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let a = this_str(cx, this)?;
    let b = cx.to_string(arg(args, 0))?;
    let collator = super::intl::collator::collator_for(cx, args.get(1..).unwrap_or_default())?;
    Ok(JsValue::from_i32(collator.compare(&a, &b) as i32))
}
