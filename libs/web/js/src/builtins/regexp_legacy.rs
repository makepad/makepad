//! `RegExp.escape`, the legacy static properties of `%RegExp%` and
//! `RegExp.prototype.compile` (ECMA-262 Annex B.2.4 and the legacy RegExp
//! features proposal).
use super::regexp::{compiled, num, pattern_string, set_last, OwnedInput};
use super::{arg, getter, methods};
use crate::error::{ErrorKind, JsResult};
use crate::object::{ObjectKind, PropFlags};
use crate::regexp::compile;
use crate::value::{is_js_whitespace, JsValue, StrId};
use crate::vm::{JsContext, LegacyMatch, NativeCallback, Vm};
use std::fmt::Write;

pub(super) fn install(vm: &mut Vm) {
    let ctor = vm.realm.regexp_ctor;
    methods(vm, ctor, &[("escape", 1, escape)]);
    methods(vm, vm.realm.regexp_proto, &[("compile", 2, compile_method)]);
    let statics: [(&[&str], NativeCallback); 14] = [
        (&["input", "$_"], legacy::<0>), (&["lastMatch", "$&"], legacy::<1>), (&["lastParen", "$+"], legacy::<2>),
        (&["leftContext", "$`"], legacy::<3>), (&["rightContext", "$'"], legacy::<4>),
        (&["$1"], legacy::<5>), (&["$2"], legacy::<6>), (&["$3"], legacy::<7>), (&["$4"], legacy::<8>), (&["$5"], legacy::<9>),
        (&["$6"], legacy::<10>), (&["$7"], legacy::<11>), (&["$8"], legacy::<12>), (&["$9"], legacy::<13>),
    ];
    for (names, f) in statics {
        for name in names {
            let key = vm.atoms.intern(name);
            getter(vm, ctor, key, &format!("get {name}"), f);
        }
    }
    for name in ["input", "$_"] {
        let key = vm.atoms.intern(name);
        let setter = vm.new_native_fn(&format!("set {name}"), 1, set_input, false);
        vm.define_accessor(ctor, key, setter, false, PropFlags(PropFlags::CONFIGURABLE));
    }
}

/// `RegExp.escape(S)`: `S` with every character that could change the
/// meaning of a pattern escaped, so it matches itself anywhere in one.
fn escape(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let Some(id) = arg(a, 0).as_str_id() else { return Err(cx.vm.type_error("RegExp.escape requires a string")) };
    let cps = cx.vm.js_str(id).code_points();
    cx.vm.charge_fuel(cps.len() as u64 / 64 + 1)?;
    cx.vm.check_string_len(cps.len())?;
    let mut out = String::with_capacity(cps.len());
    for (i, cp) in cps.into_iter().enumerate() {
        let Some(c) = char::from_u32(cp) else {
            write!(out, "\\u{:04x}", cp).unwrap_or(());
            continue;
        };
        match c {
            // A leading letter or digit could extend an escape before it (`\0`, `\c`).
            _ if i == 0 && c.is_ascii_alphanumeric() => write!(out, "\\x{:02x}", c as u32).unwrap_or(()),
            '^' | '$' | '\\' | '.' | '*' | '+' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '|' | '/' => {
                out.push('\\');
                out.push(c);
            }
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\u{B}' => out.push_str("\\v"),
            '\u{C}' => out.push_str("\\f"),
            '\r' => out.push_str("\\r"),
            ',' | '-' | '=' | '<' | '>' | '#' | '&' | '!' | '%' | ':' | ';' | '@' | '~' | '\'' | '`' | '"' => {
                write!(out, "\\x{:02x}", c as u32).unwrap_or(())
            }
            _ if is_js_whitespace(c) && c as u32 <= 0xFF => write!(out, "\\x{:02x}", c as u32).unwrap_or(()),
            _ if is_js_whitespace(c) => write!(out, "\\u{:04x}", c as u32).unwrap_or(()),
            _ => out.push(c),
        }
    }
    cx.vm.check_string_len(out.len())?;
    Ok(cx.vm.new_string(&out))
}

fn empty_record(text: StrId) -> LegacyMatch {
    LegacyMatch { input: text, text, spans: [None; 11], span_count: 0 }
}

/// A successful match by a subclass invalidates the legacy statics.
pub(super) fn record(vm: &mut Vm, regexp: JsValue, string: JsValue) {
    if vm.heap.obj(regexp.as_obj().unwrap()).proto() != Some(vm.realm.regexp_proto) {
        vm.realm.regexp_legacy_valid = false;
        return;
    }
    record_plain(vm,string.as_str_id().unwrap());
}

#[inline]
pub(super) fn record_plain(vm: &mut Vm, text: StrId) {
    vm.realm.regexp_legacy_valid = true;
    let last = vm.realm.regexp_last.get_or_insert_with(|| empty_record(text));
    last.input = text;
    last.text = text;
    let spans = vm.regexp_scratch.captures.legacy();
    last.span_count = spans.len() as u8;
    last.spans[..spans.len()].copy_from_slice(spans);
}

/// The receiver of a legacy static accessor must be `%RegExp%` itself.
fn receiver(cx: &mut JsContext, this: JsValue, needs_valid: bool) -> JsResult<()> {
    if this.as_obj() != Some(cx.vm.realm.regexp_ctor) {
        return Err(cx.vm.type_error("RegExp legacy static properties require the RegExp constructor"));
    }
    if needs_valid && !cx.vm.realm.regexp_legacy_valid {
        return Err(cx.vm.type_error("RegExp legacy static properties are not available after a subclass match"));
    }
    Ok(())
}

/// `N`: 0 `input`, 1 `lastMatch`, 2 `lastParen`, 3 `leftContext`,
/// 4 `rightContext`, 5..=13 `$1`..`$9`. Before any match each reads `""`.
fn legacy<const N: usize>(cx: &mut JsContext, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    receiver(cx, this, true)?;
    let Some(last) = &cx.vm.realm.regexp_last else { return Ok(cx.vm.new_string("")) };
    if N == 0 {
        return Ok(JsValue::from_str_id(last.input));
    }
    let spans = &last.spans[..last.span_count as usize];
    let Some((start, end)) = spans.first().copied().flatten() else { return Ok(cx.vm.new_string("")) };
    let text = OwnedInput::from_str_id(cx.vm, last.text);
    let input = text.as_input();
    let span = match N {
        1 => Some((start, end)),
        2 => spans.last().copied().flatten().filter(|_| spans.len() > 1),
        3 => Some((0, start)),
        4 => Some((end, input.len() as u32)),
        n => spans.get(n - 4).copied().flatten(),
    };
    match span {
        Some((lo, hi)) => input.slice_value(cx.vm, lo as usize, hi as usize),
        None => Ok(cx.vm.new_string("")),
    }
}

/// `set RegExp.input` / `set RegExp.$_`
fn set_input(cx: &mut JsContext, this: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    receiver(cx, this, false)?;
    let value = cx.to_string_value(arg(a, 0))?;
    let Some(input) = value.as_str_id() else { return Ok(JsValue::UNDEFINED) };
    match &mut cx.vm.realm.regexp_last {
        Some(last) => last.input = input,
        None => cx.vm.realm.regexp_last = Some(empty_record(input)),
    }
    Ok(JsValue::UNDEFINED)
}

/// `RegExp.prototype.compile(pattern, flags)` (Annex B.2.4.1): replaces the
/// receiver's compiled program in place and resets `lastIndex`.
fn compile_method(cx: &mut JsContext, this: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let own = this.as_obj().filter(|o| {
        let obj = cx.vm.heap.obj(*o);
        matches!(obj.kind, ObjectKind::RegExp(_)) && obj.proto() == Some(cx.vm.realm.regexp_proto)
    });
    let Some(obj) = own else { return Err(cx.vm.type_error("RegExp.prototype.compile requires a RegExp of this realm")) };
    let (pattern, flags) = match compiled(cx.vm, arg(a, 0)) {
        Some(_) if !arg(a, 1).is_undefined() => {
            return Err(cx.vm.type_error("RegExp.prototype.compile takes no flags with a RegExp pattern"));
        }
        Some(re) => (re.pattern.clone(), re.flags_str.clone()),
        None => (pattern_string(cx, arg(a, 0))?, pattern_string(cx, arg(a, 1))?),
    };
    let re = compile(&pattern, &flags).map_err(|e| cx.vm.throw_error(ErrorKind::SyntaxError, &e.message))?;
    cx.vm.check_alloc(re.approx_bytes())?;
    cx.vm.heap.note_alloc(re.approx_bytes());
    cx.vm.set_object_kind(obj, ObjectKind::RegExp(re));
    set_last(cx, this, num(0))?;
    Ok(this)
}
