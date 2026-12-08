//! `String` and `String.prototype` (ECMA-262 §22.1).
//!
//! Strings are stored as UTF-8 and indexed as UTF-16, as script sees them.
//! An ASCII string is indexed directly; anything else is transcoded for the
//! duration of the call.

use super::intl::text::Collator;
use super::regexp::{get_method, is_regexp, regexp_create, require_global};
use super::{arg, constructor, methods, relative_index};
use crate::atom::Atom;
use crate::error::JsResult;
use crate::object::ObjectKind;
use crate::value::{is_js_whitespace, JsValue};
use crate::vm::{JsContext, Vm};
use std::rc::Rc;

pub(super) fn install(vm: &mut Vm) {
    let proto = vm.realm.string_proto;
    let empty = vm.new_string("");
    vm.heap.obj_mut(proto).kind = ObjectKind::BoxedPrimitive(empty);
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
            ("toUpperCase", 0, to_upper_case),
            ("toLowerCase", 0, to_lower_case),
            ("toLocaleUpperCase", 0, to_locale_case::<true>),
            ("toLocaleLowerCase", 0, to_locale_case::<false>),
            ("trim", 0, trim),
            ("trimStart", 0, trim_start),
            ("trimEnd", 0, trim_end),
            ("isWellFormed", 0, is_well_formed),
            ("toWellFormed", 0, to_well_formed),
            ("normalize", 0, super::normalize::normalize),
            ("match", 1, match_pattern),
            ("matchAll", 1, match_all),
            ("search", 1, search),
            ("split", 2, split),
            ("concat", 1, concat),
            ("repeat", 1, repeat),
            ("padStart", 1, pad_start),
            ("padEnd", 1, pad_end),
            ("replace", 2, replace),
            ("replaceAll", 2, replace_all),
            ("localeCompare", 1, locale_compare),
        ],
    );
    let html: [crate::vm::NativeCallback; 13] = [
        html::<0>, html::<1>, html::<2>, html::<3>, html::<4>, html::<5>, html::<6>, html::<7>, html::<8>, html::<9>,
        html::<10>, html::<11>, html::<12>,
    ];
    for ((name, _, attribute), f) in HTML.into_iter().zip(html) {
        methods(vm, proto, &[(name, u16::from(!attribute.is_empty()), f)]);
    }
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
    let mut out = String::new();
    for i in 0..len {
        cx.vm.tick()?;
        let v = cx.get_index(raw,i)?;
        let part = cx.to_string(v)?;
        cx.vm.check_alloc(out.len().saturating_add(part.len()))?; out.push_str(&part);
        if i+1 < len {
            if let Some(&v) = args.get(i+1) {
                let value = cx.to_string(v)?;
                cx.vm.check_alloc(out.len().saturating_add(value.len()))?; out.push_str(&value);
            }
        }
    }
    Ok(cx.vm.new_string(&out))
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
    Ok(cx.vm.new_string(&String::from_utf16_lossy(&units)))
}

fn from_char_code(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let mut units = Vec::with_capacity(args.len());
    for &a in args {
        units.push(cx.to_uint32(a)? as u16);
    }
    Ok(cx.vm.new_string(&String::from_utf16_lossy(&units)))
}

/// The Annex B HTML methods (§B.2.2.2): the name, the tag, and the
/// attribute that the argument fills.
const HTML: [(&str, &str, &str); 13] = [
    ("anchor", "a", "name"), ("big", "big", ""), ("blink", "blink", ""), ("bold", "b", ""), ("fixed", "tt", ""),
    ("fontcolor", "font", "color"), ("fontsize", "font", "size"), ("italics", "i", ""), ("link", "a", "href"),
    ("small", "small", ""), ("strike", "strike", ""), ("sub", "sub", ""), ("sup", "sup", ""),
];

/// `CreateHTML(this, tag, attribute, value)`: the string inside the tag.
/// Only `"` is escaped, and only in the attribute.
fn html<const I: usize>(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (_, tag, attribute) = HTML[I];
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

/// The UTF-16 code units of `s`.
fn units(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

fn unit_len(s: &str) -> usize {
    crate::object::utf16_len(s)
}

fn unit_at(s: &str, i: usize) -> Option<u16> {
    if s.is_ascii() {
        s.as_bytes().get(i).map(|b| *b as u16)
    } else {
        s.encode_utf16().nth(i)
    }
}

/// The substring of UTF-16 units `start..end`.
fn sub(s: &str, start: usize, end: usize) -> String {
    if start >= end {
        return String::new();
    }
    if s.is_ascii() {
        return s[start..end.min(s.len())].to_string();
    }
    let u: Vec<u16> = s.encode_utf16().skip(start).take(end - start).collect();
    String::from_utf16_lossy(&u)
}

/// The first occurrence of `needle` in `hay` at or after unit `from`.
fn find(hay: &[u16], needle: &[u16], from: usize) -> Option<usize> {
    if needle.is_empty() {
        return (from <= hay.len()).then_some(from);
    }
    if needle.len() > hay.len() {
        return None;
    }
    (from..=hay.len() - needle.len()).find(|&i| hay[i..i + needle.len()] == *needle)
}

fn position(cx: &mut JsContext<'_>, v: JsValue, len: usize) -> JsResult<usize> {
    Ok(cx.to_integer(v)?.clamp(0.0, len as f64) as usize)
}

fn char_at(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let s = this_str(cx, this)?;
    let i = cx.to_integer(arg(args, 0))?;
    let text = match unit_at(&s, i as usize) {
        Some(u) if i >= 0.0 => String::from_utf16_lossy(&[u]),
        _ => String::new(),
    };
    Ok(cx.vm.new_string(&text))
}

fn char_code_at(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let s = this_str(cx, this)?;
    let i = cx.to_integer(arg(args, 0))?;
    Ok(match unit_at(&s, i as usize) {
        Some(u) if i >= 0.0 => JsValue::from_i32(u as i32),
        _ => JsValue::NAN,
    })
}

fn code_point_at(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let s = this_str(cx, this)?;
    let i = cx.to_integer(arg(args, 0))?;
    if i < 0.0 {
        return Ok(JsValue::UNDEFINED);
    }
    let u = units(&s);
    let i = i as usize;
    let Some(&first) = u.get(i) else { return Ok(JsValue::UNDEFINED) };
    let cp = match u.get(i + 1) {
        Some(&low) if (0xD800..0xDC00).contains(&first) && (0xDC00..0xE000).contains(&low) => {
            0x10000 + ((first as u32 - 0xD800) << 10) + (low as u32 - 0xDC00)
        }
        _ => first as u32,
    };
    Ok(JsValue::number(cp as f64))
}

fn at(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let s = this_str(cx, this)?;
    let len = unit_len(&s) as f64;
    let i = cx.to_integer(arg(args, 0))?;
    let i = if i < 0.0 { len + i } else { i };
    match unit_at(&s, i as usize) {
        Some(u) if i >= 0.0 => Ok(cx.vm.new_string(&String::from_utf16_lossy(&[u]))),
        _ => Ok(JsValue::UNDEFINED),
    }
}

fn index_of(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let s = this_str(cx, this)?;
    let needle = cx.to_string(arg(args, 0))?;
    let hay = units(&s);
    let from = position(cx, arg(args, 1), hay.len())?;
    Ok(find(&hay, &units(&needle), from).map_or(JsValue::from_i32(-1), |i| JsValue::number(i as f64)))
}

fn last_index_of(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let s = this_str(cx, this)?;
    let needle = units(&cx.to_string(arg(args, 0))?);
    let hay = units(&s);
    let n = cx.to_number(arg(args, 1))?;
    let from = if n.is_nan() { hay.len() } else { n.clamp(0.0, hay.len() as f64) as usize };
    if needle.len() > hay.len() {
        return Ok(JsValue::from_i32(-1));
    }
    let last = from.min(hay.len() - needle.len());
    let found = (0..=last).rev().find(|&i| hay[i..i + needle.len()] == *needle);
    Ok(found.map_or(JsValue::from_i32(-1), |i| JsValue::number(i as f64)))
}

fn includes(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let s = this_str(cx, this)?;
    if is_regexp(cx,arg(args,0))? { return Err(cx.vm.type_error("Search string cannot be a RegExp")); }
    let needle = cx.to_string(arg(args, 0))?;
    let hay = units(&s);
    let from = position(cx, arg(args, 1), hay.len())?;
    Ok(JsValue::from_bool(find(&hay, &units(&needle), from).is_some()))
}

fn starts_with(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let s = this_str(cx, this)?;
    if is_regexp(cx,arg(args,0))? { return Err(cx.vm.type_error("Search string cannot be a RegExp")); }
    let needle = units(&cx.to_string(arg(args, 0))?);
    let hay = units(&s);
    let from = position(cx, arg(args, 1), hay.len())?;
    Ok(JsValue::from_bool(hay[from..].starts_with(&needle)))
}

fn ends_with(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let s = this_str(cx, this)?;
    if is_regexp(cx,arg(args,0))? { return Err(cx.vm.type_error("Search string cannot be a RegExp")); }
    let needle = units(&cx.to_string(arg(args, 0))?);
    let hay = units(&s);
    let end = if arg(args, 1).is_undefined() { hay.len() } else { position(cx, arg(args, 1), hay.len())? };
    Ok(JsValue::from_bool(hay[..end].ends_with(&needle)))
}

fn slice(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let s = this_str(cx, this)?;
    let len = unit_len(&s);
    let start = relative_index(cx, arg(args, 0), len, 0)?;
    let end = relative_index(cx, arg(args, 1), len, len)?;
    Ok(cx.vm.new_string(&sub(&s, start, end)))
}

fn substring(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let s = this_str(cx, this)?;
    let len = unit_len(&s);
    let a = position(cx, arg(args, 0), len)?;
    let b = if arg(args, 1).is_undefined() { len } else { position(cx, arg(args, 1), len)? };
    Ok(cx.vm.new_string(&sub(&s, a.min(b), a.max(b))))
}

fn substr(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let s = this_str(cx, this)?;
    let len = unit_len(&s);
    let start = relative_index(cx, arg(args, 0), len, 0)?;
    let count = if arg(args, 1).is_undefined() { len - start } else { position(cx, arg(args, 1), len - start)? };
    Ok(cx.vm.new_string(&sub(&s, start, start + count)))
}

fn to_upper_case(cx: &mut JsContext<'_>, this: JsValue, _args: &[JsValue]) -> JsResult<JsValue> {
    let s = this_str(cx, this)?;
    Ok(cx.vm.new_string(&s.to_uppercase()))
}

fn to_lower_case(cx: &mut JsContext<'_>, this: JsValue, _args: &[JsValue]) -> JsResult<JsValue> {
    let s = this_str(cx, this)?;
    Ok(cx.vm.new_string(&s.to_lowercase()))
}

/// `toLocaleUpperCase(locales)` and `toLocaleLowerCase(locales)`: the locale
/// is validated; the mappings are the locale-independent ones.
fn to_locale_case<const UPPER: bool>(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let s = this_str(cx, this)?;
    super::intl::locale_list(cx, arg(args, 0))?;
    Ok(cx.vm.new_string(&if UPPER { s.to_uppercase() } else { s.to_lowercase() }))
}

fn trim(cx: &mut JsContext<'_>, this: JsValue, _args: &[JsValue]) -> JsResult<JsValue> {
    let s = this_str(cx, this)?;
    Ok(cx.vm.new_string(s.trim_matches(is_js_whitespace)))
}

// The engine's strings are UTF-8: a lone surrogate became U+FFFD when the
// string was made, so every string is well formed and these two are exact.
fn is_well_formed(cx: &mut JsContext<'_>, this: JsValue, _args: &[JsValue]) -> JsResult<JsValue> {
    this_str(cx, this)?;
    Ok(JsValue::TRUE)
}

fn to_well_formed(cx: &mut JsContext<'_>, this: JsValue, _args: &[JsValue]) -> JsResult<JsValue> {
    let s = this_str(cx, this)?;
    Ok(cx.vm.new_string_rc(s))
}

fn trim_start(cx: &mut JsContext<'_>, this: JsValue, _args: &[JsValue]) -> JsResult<JsValue> {
    let s = this_str(cx, this)?;
    Ok(cx.vm.new_string(s.trim_start_matches(is_js_whitespace)))
}

fn trim_end(cx: &mut JsContext<'_>, this: JsValue, _args: &[JsValue]) -> JsResult<JsValue> {
    let s = this_str(cx, this)?;
    Ok(cx.vm.new_string(s.trim_end_matches(is_js_whitespace)))
}

fn dispatch(cx: &mut JsContext, this: JsValue, args: &[JsValue], key: Atom, global: bool) -> JsResult<Option<JsValue>> {
    if this.is_nullish() { return Err(cx.vm.type_error("String method called on null or undefined")); }
    let pattern = arg(args,0);
    // Only an object can carry the method: a primitive's prototype is not asked.
    if !pattern.is_object() { return Ok(None); }
    if global { require_global(cx,pattern)?; }
    let Some(f) = get_method(cx,pattern,key)? else { return Ok(None) };
    let arguments = [this,arg(args,1)];
    let count = if key == Atom::SYM_REPLACE || key == Atom::SYM_SPLIT { 2 } else { 1 };
    Ok(Some(cx.call(f,pattern,&arguments[..count])?))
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
fn match_pattern(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> { match_or_search(cx,t,a,Atom::SYM_MATCH) }
fn match_all(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> { match_or_search(cx,t,a,Atom::SYM_MATCH_ALL) }
fn search(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> { match_or_search(cx,t,a,Atom::SYM_SEARCH) }

fn split(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    if let Some(r) = dispatch(cx,this,args,Atom::SYM_SPLIT,false)? { return Ok(r); }
    let s = cx.to_string(this)?;
    let limit = arg(args, 1);
    let limit = if limit.is_undefined() { u32::MAX } else { cx.to_uint32(limit)? } as usize;
    let sep = arg(args, 0);
    let mut values = Vec::new();
    if sep.is_undefined() {
        if limit != 0 { values.push(cx.vm.new_string_rc(s)); }
    } else {
        let sep = cx.to_string(sep)?;
        if sep.is_empty() {
            for unit in s.encode_utf16().take(limit) {
                cx.vm.tick()?;
                values.push(cx.vm.new_string(&String::from_utf16_lossy(&[unit])));
            }
        } else {
            for part in s.split(&*sep).take(limit) {
                cx.vm.tick()?;
                values.push(cx.vm.new_string(part));
            }
        }
    }
    Ok(JsValue::from_obj(cx.vm.new_array(values)))
}

fn concat(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let mut out = this_str(cx, this)?.to_string();
    for &a in args {
        let piece = cx.to_string(a)?;
        cx.vm.check_string_len(out.len() + piece.len())?;
        out.push_str(&piece);
    }
    Ok(cx.vm.new_string(&out))
}

fn repeat(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let s = this_str(cx, this)?;
    let n = cx.to_integer(arg(args, 0))?;
    if n < 0.0 || n.is_infinite() {
        return Err(cx.vm.range_error("Invalid count value"));
    }
    if s.is_empty() {
        return Ok(cx.vm.new_string(""));
    }
    cx.vm.check_string_len((n * s.len() as f64).min(usize::MAX as f64) as usize)?;
    Ok(cx.vm.new_string(&s.repeat(n as usize)))
}

fn pad(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue], at_start: bool) -> JsResult<JsValue> {
    let s = this_str(cx, this)?;
    let target = cx.to_integer(arg(args, 0))?;
    let filler = if arg(args, 1).is_undefined() { " ".into() } else { cx.to_string(arg(args, 1))? };
    let len = unit_len(&s);
    if target <= len as f64 || filler.is_empty() {
        return Ok(cx.vm.new_string_rc(s));
    }
    // A UTF-16 unit is at most three UTF-8 bytes.
    cx.vm.check_string_len((target * 3.0).min(usize::MAX as f64) as usize)?;
    let fill_units = units(&filler);
    let padding: Vec<u16> = fill_units.iter().copied().cycle().take(target as usize - len).collect();
    let padding = String::from_utf16_lossy(&padding);
    let out = if at_start { format!("{padding}{s}") } else { format!("{s}{padding}") };
    Ok(cx.vm.new_string(&out))
}

fn pad_start(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    pad(cx, this, args, true)
}

fn pad_end(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    pad(cx, this, args, false)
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
    let s = cx.to_string(this)?;
    let pattern = cx.to_string(arg(args, 0))?;
    let replacement = arg(args, 1);
    let template = if cx.vm.is_callable(replacement) { None } else { Some(cx.to_string(replacement)?) };
    let mut out = String::new();
    let mut rest: &str = &s;
    let mut offset = 0usize;
    loop {
        let Some(at) = rest.find(&*pattern) else { break };
        cx.vm.tick()?;
        cx.vm.check_string_len(out.len() + at)?;
        out.push_str(&rest[..at]);
        match &template {
            Some(t) => substitution(cx.vm, &mut out, t, &s[..offset + at], &pattern, &rest[at + pattern.len()..])?,
            None => {
                let position = unit_len(&s[..offset + at]);
                let mark = cx.root_mark();
                let matched = cx.vm.new_string_rc(pattern.clone());
                cx.root(matched);
                let subject = if this.is_string() { this } else { cx.vm.new_string_rc(s.clone()) };
                let r = cx.call(replacement, JsValue::UNDEFINED, &[matched, JsValue::number(position as f64), subject])?;
                let piece = cx.to_string(r)?;
                cx.vm.check_string_len(out.len().saturating_add(piece.len()))?;
                out.push_str(&piece);
                cx.root_reset(mark);
            }
        }
        let step = at + pattern.len();
        if pattern.is_empty() {
            // An empty pattern matches between every character.
            match rest[at..].chars().next() {
                Some(c) => {
                    out.push(c);
                    offset += at + c.len_utf8();
                    rest = &rest[at + c.len_utf8()..];
                    if !all {
                        break;
                    }
                    continue;
                }
                None => {
                    rest = "";
                    break;
                }
            }
        }
        offset += step;
        rest = &rest[step..];
        if !all {
            break;
        }
    }
    cx.vm.check_string_len(out.len().saturating_add(rest.len()))?;
    out.push_str(rest);
    Ok(cx.vm.new_string(&out))
}

fn replace(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    replace_impl(cx, this, args, false)
}

fn replace_all(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    replace_impl(cx, this, args, true)
}

fn locale_compare(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let a = this_str(cx, this)?;
    let b = cx.to_string(arg(args, 0))?;
    // One argument: the default collator, with nothing allocated.
    let collator = if args.len() > 1 { super::intl::text::collator_for(cx, &args[1..])? } else { Collator::DEFAULT };
    Ok(JsValue::from_i32(collator.compare(&a, &b) as i32))
}
