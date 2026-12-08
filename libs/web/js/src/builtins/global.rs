#![forbid(unsafe_code)]
//! Global values and functions (ECMA-262 §19) and the `console` hook.

use super::{arg, constant, methods};
use crate::atom::Atom;
use crate::error::{ErrorKind, JsResult};
use crate::object::{ObjectKind, PropFlags};
use crate::value::{is_js_whitespace, number_to_string, JsValue};
use crate::vm::{JsContext, Vm};

pub(super) fn install(vm: &mut Vm) {
    let global = vm.global;
    vm.define_value(global, Atom::GLOBAL_THIS, JsValue::from_obj(global), PropFlags::HIDDEN);
    constant(vm, global, "NaN", JsValue::NAN);
    constant(vm, global, "Infinity", JsValue::from_f64(f64::INFINITY));
    constant(vm, global, "undefined", JsValue::UNDEFINED);
    methods(
        vm,
        global,
        &[
            ("isNaN", 1, is_nan),
            ("isFinite", 1, is_finite),
            ("encodeURIComponent", 1, encode_uri_component),
            ("encodeURI", 1, encode_uri),
            ("decodeURIComponent", 1, decode_uri_component),
            ("decodeURI", 1, decode_uri),
            ("escape", 1, escape),
            ("unescape", 1, unescape),
        ],
    );
    for (name, f) in [("parseInt", vm.realm.parse_int_fn), ("parseFloat", vm.realm.parse_float_fn)] {
        let key = vm.atoms.intern(name);
        vm.define_value(global, key, JsValue::from_obj(f), PropFlags::HIDDEN);
    }
    vm.realm.eval_fn = vm.new_native_fn("eval", 1, indirect_eval, false);
    vm.define_value(global, Atom::EVAL, JsValue::from_obj(vm.realm.eval_fn), PropFlags::HIDDEN);
    let console = vm.new_object();
    methods(
        vm,
        console,
        &[("log", 0, console_log), ("info", 0, console_info), ("debug", 0, console_debug), ("warn", 0, console_warn), ("error", 0, console_error)],
    );
    let key = vm.atoms.intern("console");
    vm.define_value(global, key, JsValue::from_obj(console), PropFlags::HIDDEN);
    // %AbstractModuleSource% (TC39 source-phase-imports §28.1)
    let ams_proto = vm.new_object();
    let ams_ctor = vm.new_native_fn(
        "AbstractModuleSource",
        0,
        |cx, _, _| Err(cx.vm.type_error("AbstractModuleSource cannot be constructed")),
        true,
    );
    vm.define_value(ams_ctor, Atom::PROTOTYPE, JsValue::from_obj(ams_proto), PropFlags::NONE);
    vm.define_value(ams_proto, Atom::CONSTRUCTOR, JsValue::from_obj(ams_ctor), PropFlags::HIDDEN);
    super::getter(vm, ams_proto, Atom::SYM_TO_STRING_TAG, "get [Symbol.toStringTag]", |cx, this, _| {
        if let Some(o) = this.as_obj() {
            if let ObjectKind::ModuleSource(tag) = cx.vm.heap.obj(o).kind {
                return Ok(JsValue::from_str_id(tag));
            }
        }
        Ok(JsValue::UNDEFINED)
    });
    vm.realm.abstract_module_source_ctor = ams_ctor;
    vm.realm.abstract_module_source_proto = ams_proto;
}

fn indirect_eval(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let value = arg(args, 0);
    let source = match cx.vm.compile_strings_hook {
        Some(hook) => hook(cx, value, "eval", true)?,
        None => value.as_str_id(),
    };
    let Some(s) = source else { return Ok(value) };
    let active_module = cx.vm.frames.last().and_then(|f| cx.vm.heap.func(f.func).module_id);
    let func = cx.compile_eval_id(s, false, false, crate::compiler::CompileMode::IndirectEval(active_module))?;
    let closure = cx.closure_object(func, Vec::new(), None);
    cx.call(closure, JsValue::from_obj(cx.vm.global), &[])
}

pub(super) fn parse_int(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let text = cx.to_string(arg(args, 0))?;
    let mut radix = cx.to_int32(arg(args, 1))?;
    let mut s = text.trim_start_matches(is_js_whitespace);
    let mut negative = false;
    if let Some(rest) = s.strip_prefix('-') {
        negative = true;
        s = rest;
    } else if let Some(rest) = s.strip_prefix('+') {
        s = rest;
    }
    if radix == 0 || radix == 16 {
        if let Some(rest) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
            s = rest;
            radix = 16;
        }
    }
    if radix == 0 {
        radix = 10;
    }
    if !(2..=36).contains(&radix) {
        return Ok(JsValue::NAN);
    }
    let mut value = 0.0f64;
    let mut any = false;
    for c in s.chars() {
        let Some(d) = c.to_digit(radix as u32) else { break };
        value = value * radix as f64 + d as f64;
        any = true;
    }
    if !any {
        return Ok(JsValue::NAN);
    }
    Ok(JsValue::number(if negative { -value } else { value }))
}

pub(super) fn parse_float(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let text = cx.to_string(arg(args, 0))?;
    let s = text.trim_start_matches(is_js_whitespace);
    for (word, v) in [("Infinity", f64::INFINITY), ("+Infinity", f64::INFINITY), ("-Infinity", f64::NEG_INFINITY)] {
        if s.starts_with(word) {
            return Ok(JsValue::from_f64(v));
        }
    }
    // The longest prefix that is a decimal literal.
    let b = s.as_bytes();
    let mut i = 0;
    if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
        i += 1;
    }
    let digits = |i: &mut usize| {
        let start = *i;
        while *i < b.len() && b[*i].is_ascii_digit() {
            *i += 1;
        }
        *i - start
    };
    let mut count = digits(&mut i);
    if i < b.len() && b[i] == b'.' {
        let save = i;
        i += 1;
        let frac = digits(&mut i);
        if count + frac == 0 {
            i = save;
        }
        count += frac;
    }
    if count == 0 {
        return Ok(JsValue::NAN);
    }
    if i < b.len() && (b[i] == b'e' || b[i] == b'E') {
        let save = i;
        i += 1;
        if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
            i += 1;
        }
        if digits(&mut i) == 0 {
            i = save;
        }
    }
    Ok(JsValue::number(s[..i].parse::<f64>().unwrap_or(f64::NAN)))
}

fn is_nan(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    Ok(JsValue::from_bool(cx.to_number(arg(args, 0))?.is_nan()))
}

fn is_finite(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    Ok(JsValue::from_bool(cx.to_number(arg(args, 0))?.is_finite()))
}

const URI_UNRESERVED: &str = "-_.!~*'()";
const URI_RESERVED: &str = ";/?:@&=+$,#";

fn encode(cx: &mut JsContext<'_>, v: JsValue, keep: &str) -> JsResult<JsValue> {
    let id = cx.to_str_id(v)?;
    if cx.vm.heap.is_ill_formed(id) {
        return Err(cx.vm.throw_error(ErrorKind::UriError, "URI malformed"));
    }
    let text = cx.vm.str_of(id).clone();
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c.is_ascii_alphanumeric() || keep.contains(c) {
            out.push(c);
        } else {
            let mut buf = [0u8; 4];
            for b in c.encode_utf8(&mut buf).bytes() {
                out.push_str(&format!("%{b:02X}"));
            }
        }
    }
    Ok(cx.vm.new_string(&out))
}

fn encode_uri_component(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    encode(cx, arg(args, 0), URI_UNRESERVED)
}

fn encode_uri(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    encode(cx, arg(args, 0), "-_.!~*'();/?:@&=+$,#")
}

fn decode(cx: &mut JsContext<'_>, v: JsValue, keep_escaped: &str) -> JsResult<JsValue> {
    let id = cx.to_str_id(v)?;
    if let Some(units) = cx.vm.heap.ill_formed.get(&id.0).cloned() {
        return decode_utf16(cx, &units, keep_escaped);
    }
    let text = cx.vm.str_of(id).clone();
    let b = text.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(b.len());
    let mut i = 0;
    let hex = |at: usize| -> Option<u8> {
        // `from_str_radix` takes a leading sign: "%+1" must not decode.
        let s = text.get(at..at + 2).filter(|s| s.bytes().all(|c| c.is_ascii_hexdigit()))?;
        u8::from_str_radix(s, 16).ok()
    };
    while i < b.len() {
        if b[i] != b'%' {
            out.push(b[i]);
            i += 1;
            continue;
        }
        let Some(byte) = hex(i + 1) else {
            return Err(cx.vm.throw_error(ErrorKind::UriError, "URI malformed"));
        };
        if byte < 0x80 && keep_escaped.contains(byte as char) {
            out.extend_from_slice(&b[i..i + 3]);
        } else {
            out.push(byte);
        }
        i += 3;
    }
    match String::from_utf8(out) {
        Ok(s) => Ok(cx.vm.new_string(&s)),
        Err(_) => Err(cx.vm.throw_error(ErrorKind::UriError, "URI malformed")),
    }
}

fn decode_utf16(cx: &mut JsContext<'_>, units: &[u16], keep_escaped: &str) -> JsResult<JsValue> {
    let hex = |at: usize| -> Option<u8> {
        let hi = char::from_u32(*units.get(at)? as u32)?.to_digit(16)?;
        let lo = char::from_u32(*units.get(at + 1)? as u32)?.to_digit(16)?;
        Some((hi * 16 + lo) as u8)
    };
    let mut out: Vec<u16> = Vec::with_capacity(units.len());
    let mut bytes: Vec<u8> = Vec::new();
    let mut i = 0;
    while i < units.len() {
        if units[i] != b'%' as u16 {
            if !bytes.is_empty() {
                let s = std::str::from_utf8(&bytes)
                    .map_err(|_| cx.vm.throw_error(ErrorKind::UriError, "URI malformed"))?;
                out.extend(s.encode_utf16());
                bytes.clear();
            }
            out.push(units[i]);
            i += 1;
            continue;
        }
        let Some(byte) = hex(i + 1) else {
            return Err(cx.vm.throw_error(ErrorKind::UriError, "URI malformed"));
        };
        if byte < 0x80 && keep_escaped.contains(byte as char) {
            bytes.extend_from_slice(&[b'%', units[i + 1] as u8, units[i + 2] as u8]);
        } else {
            bytes.push(byte);
        }
        i += 3;
    }
    if !bytes.is_empty() {
        let s = std::str::from_utf8(&bytes)
            .map_err(|_| cx.vm.throw_error(ErrorKind::UriError, "URI malformed"))?;
        out.extend(s.encode_utf16());
    }
    Ok(cx.vm.new_string_utf16(&out))
}

fn decode_uri_component(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    decode(cx, arg(args, 0), "")
}

fn decode_uri(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    decode(cx, arg(args, 0), URI_RESERVED)
}

/// Annex B `escape` (§B.2.1.1), over UTF-16 code units.
fn escape(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let id = cx.to_str_id(arg(args, 0))?;
    let units = cx.vm.js_str(id).to_utf16().into_owned();
    let mut out = String::with_capacity(units.len());
    for u in units {
        match char::from_u32(u as u32) {
            Some(c) if c.is_ascii_alphanumeric() || "@*_+-./".contains(c) => out.push(c),
            _ if u < 256 => out.push_str(&format!("%{u:02X}")),
            _ => out.push_str(&format!("%u{u:04X}")),
        }
    }
    Ok(cx.vm.new_string(&out))
}

/// Annex B `unescape` (§B.2.1.2): `%uXXXX` and `%XX` with exact hex digits.
fn unescape(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let id = cx.to_str_id(arg(args, 0))?;
    let units = cx.vm.js_str(id).to_utf16().into_owned();
    let hex = |at: usize, n: usize| -> Option<u16> {
        let digits = units.get(at..at + n)?;
        digits.iter().try_fold(0u16, |acc, &d| Some(acc * 16 + char::from_u32(d as u32)?.to_digit(16)? as u16))
    };
    let mut out = Vec::with_capacity(units.len());
    let mut i = 0;
    while i < units.len() {
        let u = units[i];
        if u == b'%' as u16 {
            if units.get(i + 1) == Some(&(b'u' as u16)) {
                if let Some(v) = hex(i + 2, 4) {
                    out.push(v);
                    i += 6;
                    continue;
                }
            } else if let Some(v) = hex(i + 1, 2) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(u);
        i += 1;
    }
    Ok(cx.vm.new_string_utf16(&out))
}

/// A short, side-effect-free rendering of a value for `console`.
fn inspect(cx: &mut JsContext<'_>, v: JsValue, depth: usize) -> String {
    if let Some(s) = v.as_str_id() {
        let s = cx.vm.str_of(s);
        return if depth == 0 { s.to_string() } else { format!("'{s}'") };
    }
    if let Some(n) = v.as_number() {
        return if n == 0.0 && n.is_sign_negative() { "-0".into() } else { number_to_string(n) };
    }
    if let Some(sym) = v.as_sym() {
        let d = cx.vm.atoms.symbol_description(Atom(sym.0));
        return format!("Symbol({})", d.as_deref().unwrap_or(""));
    }
    let Some(o) = v.as_obj() else {
        return if v.is_null() { "null" } else if v == JsValue::TRUE { "true" } else if v == JsValue::FALSE { "false" } else { "undefined" }.into();
    };
    let data = |cx: &mut JsContext<'_>, key: Atom| match cx.vm.get_own(o, key) {
        Some((crate::object::SlotValue::Data(v), _)) => Some(v),
        _ => None,
    };
    match &cx.vm.heap.obj(o).kind {
        ObjectKind::Proxy { target, .. } => return if target.is_some() { "[Proxy]" } else { "[Revoked Proxy]" }.into(),
        _ if cx.vm.is_callable(v) => {
            let name = data(cx, Atom::NAME).and_then(|n| n.as_str_id()).map(|s| cx.vm.str_of(s).to_string());
            return format!("[Function: {}]", name.filter(|n| !n.is_empty()).unwrap_or_else(|| "(anonymous)".into()));
        }
        ObjectKind::Error => {
            let own = data(cx, Atom::STACK).or_else(|| cx.vm.error_stack(o));
            if let Some(stack) = own.and_then(|s| s.as_str_id()) {
                return cx.vm.str_of(stack).to_string();
            }
        }
        _ => {}
    }
    if depth >= 3 {
        return if cx.vm.is_array(v) { "[Array]" } else { "[Object]" }.into();
    }
    let is_array = cx.vm.is_array(v);
    let mut parts = Vec::new();
    for key in cx.vm.own_keys(o) {
        let Some((slot, flags)) = cx.vm.get_own(o, key) else { continue };
        if !flags.enumerable() {
            continue;
        }
        let shown = match slot {
            crate::object::SlotValue::Data(v) => inspect(cx, v, depth + 1),
            crate::object::SlotValue::Accessor { .. } => "[Getter/Setter]".into(),
        };
        if is_array && key.as_index().is_some() {
            parts.push(shown);
        } else {
            parts.push(format!("{}: {shown}", cx.vm.atoms.to_rc(key)));
        }
    }
    match (is_array, parts.is_empty()) {
        (true, _) => format!("[{}]", parts.join(", ")),
        (false, true) => "{}".into(),
        (false, false) => format!("{{ {} }}", parts.join(", ")),
    }
}

fn console(cx: &mut JsContext<'_>, level: &str, args: &[JsValue]) -> JsResult<JsValue> {
    let line = args.iter().map(|v| inspect(cx, *v, 0)).collect::<Vec<_>>().join(" ");
    cx.vm.console_write(level, &line);
    Ok(JsValue::UNDEFINED)
}

fn console_log(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    console(cx, "log", args)
}

fn console_info(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    console(cx, "info", args)
}

fn console_debug(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    console(cx, "debug", args)
}

fn console_warn(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    console(cx, "warn", args)
}

fn console_error(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    console(cx, "error", args)
}
