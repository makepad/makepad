//! `JSON.parse` (ECMA-262 §25.5.1) and `JSON` object installation.

use super::json_raw::{self, Source};
use super::json_stringify::stringify;
use super::{arg, methods};
use crate::atom::Atom;
use crate::error::{ErrorKind, JsResult};
use crate::js_string::len_u32;
use crate::object::PropFlags;
use crate::value::{JsValue, ObjId};
use crate::vm::{JsContext, Vm};
use crate::wtf16::LiteralStr;

pub(super) fn install(vm: &mut Vm) {
    let json = vm.new_object();
    methods(vm, json, &[
        ("parse", 2, parse), ("stringify", 3, stringify), ("rawJSON", 1, json_raw::raw_json), ("isRawJSON", 1, json_raw::is_raw_json),
    ]);
    let tag = vm.new_string("JSON");
    vm.define_value(json, Atom::SYM_TO_STRING_TAG, tag, PropFlags(PropFlags::CONFIGURABLE));
    let key = vm.atoms.intern("JSON");
    vm.define_value(vm.global, key, JsValue::from_obj(json), PropFlags::HIDDEN);
}

/// Nesting depth `parse` and `stringify` accept before reporting an error
/// instead of overflowing the native stack.
pub(super) const MAX_DEPTH: usize = 400;

const POW10: [f64; 16] = [
    1.0, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9, 1e10, 1e11, 1e12, 1e13, 1e14, 1e15,
];

enum ParsedStr<'a> {
    Borrowed(&'a str, bool),
    Owned(LiteralStr),
}

struct JsonParser<'a, 'b, 'c> {
    cx: &'a mut JsContext<'c>,
    src: &'b [u8],
    text: &'b str,
    pos: usize,
    depth: usize,
    /// With a reviver: a stack that every value read leaves its record on.
    sources: Option<Vec<Source>>,
}

/// The value of `text`, which is one JSON value and nothing else.
pub(crate) fn parse_whole(cx: &mut JsContext<'_>, text: &str) -> JsResult<JsValue> {
    let mut p = JsonParser { cx, src: text.as_bytes(), text, pos: 0, depth: 0, sources: None };
    p.whole()
}

impl<'b> JsonParser<'_, 'b, '_> {
    fn fail<T>(&mut self, what: &str) -> JsResult<T> {
        let message = format!("{what} in JSON at position {}", self.pos);
        Err(self.cx.vm.throw_error(ErrorKind::SyntaxError, &message))
    }

    #[inline]
    fn skip_ws(&mut self) {
        while matches!(self.src.get(self.pos), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.pos += 1;
        }
    }

    fn eat(&mut self, word: &str) -> bool {
        if self.text[self.pos..].starts_with(word) {
            self.pos += word.len();
            true
        } else {
            false
        }
    }

    fn whole(&mut self) -> JsResult<JsValue> {
        let value = self.value()?;
        self.skip_ws();
        if self.pos != self.src.len() {
            return self.fail("Unexpected token");
        }
        Ok(value)
    }

    /// Takes the records of the last `count` values read and leaves `make`
    /// of them in their place.
    fn record(&mut self, count: usize, make: impl FnOnce(Vec<Source>) -> Source) {
        if let Some(stack) = &mut self.sources {
            let children = stack.split_off(stack.len() - count);
            stack.push(make(children));
            self.cx.vm.heap.note_alloc(std::mem::size_of::<Source>());
        }
    }

    fn value(&mut self) -> JsResult<JsValue> {
        self.skip_ws();
        let start = self.pos;
        let value = self.token()?;
        if self.sources.is_some() && !value.is_object() {
            let span = start..self.pos;
            self.record(0, |_| Source::Leaf(span));
        }
        Ok(value)
    }

    fn token(&mut self) -> JsResult<JsValue> {
        match self.src.get(self.pos).copied() {
            Some(b'{') => self.object(),
            Some(b'[') => self.array(),
            Some(b'"') => match self.string()? {
                ParsedStr::Borrowed(s, true) => {
                    if s.is_empty() {
                        Ok(JsValue::from_str_id(self.cx.vm.empty_str))
                    } else if s.len() == 1 {
                        Ok(JsValue::from_str_id(self.cx.vm.ascii_chars[s.as_bytes()[0] as usize]))
                    } else {
                        let len = len_u32(s.len());
                        let id = self.cx.vm.heap.alloc_str_meta(s, len, true);
                        Ok(JsValue::from_str_id(id))
                    }
                }
                ParsedStr::Borrowed(s, false) => Ok(self.cx.vm.new_string(s)),
                ParsedStr::Owned(LiteralStr::Utf8(s)) => Ok(self.cx.vm.new_string_rc(s)),
                ParsedStr::Owned(LiteralStr::Utf16(u)) => Ok(self.cx.vm.new_string_utf16(&u)),
            },
            Some(b't') if self.eat("true") => Ok(JsValue::TRUE),
            Some(b'f') if self.eat("false") => Ok(JsValue::FALSE),
            Some(b'n') if self.eat("null") => Ok(JsValue::NULL),
            Some(b'-' | b'0'..=b'9') => self.number(),
            Some(_) => self.fail("Unexpected token"),
            None => self.fail("Unexpected end of input"),
        }
    }

    fn number(&mut self) -> JsResult<JsValue> {
        let start = self.pos;
        let neg = self.src.get(self.pos) == Some(&b'-');
        if neg {
            self.pos += 1;
        }
        let int_start = self.pos;
        let mut acc: u64 = 0;
        while let Some(&b) = self.src.get(self.pos) {
            if !b.is_ascii_digit() {
                break;
            }
            if self.pos - int_start < 18 {
                acc = acc * 10 + (b - b'0') as u64;
            }
            self.pos += 1;
        }
        let int_digits = self.pos - int_start;
        if int_digits == 0 || (int_digits > 1 && self.src[int_start] == b'0') {
            return self.fail("Invalid number");
        }
        let mut frac_digits = 0usize;
        let mut has_dot = false;
        if self.src.get(self.pos) == Some(&b'.') {
            has_dot = true;
            self.pos += 1;
            let frac_start = self.pos;
            while let Some(&b) = self.src.get(self.pos) {
                if !b.is_ascii_digit() {
                    break;
                }
                if int_digits + (self.pos - frac_start) < 16 {
                    acc = acc * 10 + (b - b'0') as u64;
                }
                self.pos += 1;
            }
            frac_digits = self.pos - frac_start;
            if frac_digits == 0 {
                return self.fail("Invalid number");
            }
        }
        let has_exp = matches!(self.src.get(self.pos), Some(b'e' | b'E'));
        if !has_exp {
            if !has_dot && int_digits <= 18 {
                if neg {
                    if acc == 0 {
                        return Ok(JsValue::from_f64(-0.0));
                    }
                    if acc <= (i32::MAX as u64) + 1 {
                        return Ok(JsValue::from_i32(0i64.wrapping_sub(acc as i64) as i32));
                    }
                    return Ok(JsValue::from_f64(-(acc as f64)));
                }
                if acc <= i32::MAX as u64 {
                    return Ok(JsValue::from_i32(acc as i32));
                }
                return Ok(JsValue::from_f64(acc as f64));
            }
            if has_dot && int_digits + frac_digits <= 15 && frac_digits < POW10.len() {
                if acc == 0 {
                    return Ok(if neg { JsValue::from_f64(-0.0) } else { JsValue::ZERO });
                }
                let f = (acc as f64) / POW10[frac_digits];
                return Ok(JsValue::number(if neg { -f } else { f }));
            }
        }
        if has_exp {
            self.pos += 1;
            if matches!(self.src.get(self.pos), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            let exp_start = self.pos;
            while matches!(self.src.get(self.pos), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
            if self.pos == exp_start {
                return self.fail("Invalid number");
            }
        }
        match self.text[start..self.pos].parse::<f64>() {
            Ok(n) => Ok(JsValue::number(n)),
            Err(_) => self.fail("Invalid number"),
        }
    }

    fn hex4(&mut self) -> JsResult<u32> {
        let digits = self.text.get(self.pos..self.pos + 4).filter(|h| h.bytes().all(|b| b.is_ascii_hexdigit()));
        let v = digits.and_then(|h| u32::from_str_radix(h, 16).ok());
        match v {
            Some(v) => {
                self.pos += 4;
                Ok(v)
            }
            None => self.fail("Bad Unicode escape"),
        }
    }

    fn string(&mut self) -> JsResult<ParsedStr<'b>> {
        self.pos += 1;
        let start = self.pos;
        let mut or_bits = 0u8;
        while let Some(&b) = self.src.get(self.pos) {
            if b == b'"' {
                let s = &self.text[start..self.pos];
                self.pos += 1;
                return Ok(ParsedStr::Borrowed(s, or_bits < 0x80));
            }
            if b == b'\\' || b < 0x20 {
                break;
            }
            or_bits |= b;
            self.pos += 1;
        }
        let mut out = crate::wtf16::Utf16Builder::new();
        out.push_str(&self.text[start..self.pos]);
        loop {
            match self.src.get(self.pos).copied() {
                Some(b'"') => {
                    self.pos += 1;
                    return Ok(ParsedStr::Owned(out.finish()));
                }
                Some(b'\\') => {
                    self.pos += 1;
                    let e = self.src.get(self.pos).copied();
                    self.pos += 1;
                    match e {
                        Some(b'"') => out.push_char('"'),
                        Some(b'\\') => out.push_char('\\'),
                        Some(b'/') => out.push_char('/'),
                        Some(b'b') => out.push_char('\u{8}'),
                        Some(b'f') => out.push_char('\u{C}'),
                        Some(b'n') => out.push_char('\n'),
                        Some(b'r') => out.push_char('\r'),
                        Some(b't') => out.push_char('\t'),
                        Some(b'u') => {
                            let cp = self.hex4()?;
                            out.push_code_unit(cp as u16);
                        }
                        _ => {
                            self.pos -= 1;
                            return self.fail("Bad escaped character");
                        }
                    }
                }
                Some(_) => return self.fail("Bad control character in string literal"),
                None => return self.fail("Unterminated string"),
            }
            let seg = self.pos;
            while matches!(self.src.get(self.pos), Some(&b) if b != b'"' && b != b'\\' && b >= 0x20) {
                self.pos += 1;
            }
            out.push_str(&self.text[seg..self.pos]);
        }
    }

    fn nest(&mut self) -> JsResult<()> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return self.fail("Nesting is too deep");
        }
        Ok(())
    }

    fn array(&mut self) -> JsResult<JsValue> {
        self.nest()?;
        self.pos += 1;
        let mut items = Vec::new();
        self.skip_ws();
        if self.src.get(self.pos) == Some(&b']') {
            self.pos += 1;
        } else {
            loop {
                items.push(self.value()?);
                self.skip_ws();
                match self.src.get(self.pos) {
                    Some(b',') => self.pos += 1,
                    Some(b']') => {
                        self.pos += 1;
                        break;
                    }
                    _ => return self.fail("Expected ',' or ']'"),
                }
            }
        }
        self.depth -= 1;
        let count = items.len();
        let array = self.cx.vm.new_array(items);
        if self.sources.is_some() {
            self.record(count, |items| Source::Array(array, items));
        }
        Ok(JsValue::from_obj(array))
    }

    fn object(&mut self) -> JsResult<JsValue> {
        self.nest()?;
        self.pos += 1;
        let obj = self.cx.vm.new_object();
        let mut keys = self.sources.is_some().then(Vec::new);
        self.skip_ws();
        if self.src.get(self.pos) == Some(&b'}') {
            self.pos += 1;
        } else {
            loop {
                self.cx.vm.tick()?;
                self.skip_ws();
                if self.src.get(self.pos) != Some(&b'"') {
                    return self.fail("Expected a property name");
                }
                let raw_key = self.string()?;
                self.skip_ws();
                if self.src.get(self.pos) != Some(&b':') {
                    return self.fail("Expected ':'");
                }
                self.pos += 1;
                let v = self.value()?;
                let key = if let ParsedStr::Borrowed(s, _) = raw_key {
                    let cur_shape = self.cx.vm.heap.obj(obj).shape();
                    if let Some((k, next_shape)) = self.cx.vm.heap.shapes.match_default_transition(cur_shape, s, &self.cx.vm.atoms) {
                        let slot = self.cx.vm.heap.shapes.prop_count(cur_shape);
                        let o = self.cx.vm.heap.obj_mut(obj);
                        o.set_shape(next_shape);
                        o.push_slot_raw(slot, v);
                        if slot >= crate::object_slots::INLINE_SLOTS {
                            self.cx.vm.heap.note_alloc(8);
                        }
                        k
                    } else {
                        let k = self.cx.vm.atoms.intern(s);
                        self.cx.vm.define_value(obj, k, v, PropFlags::DEFAULT);
                        k
                    }
                } else {
                    let k = match raw_key {
                        ParsedStr::Owned(LiteralStr::Utf8(s)) => self.cx.vm.atoms.intern_rc(&s),
                        ParsedStr::Owned(LiteralStr::Utf16(u)) => self.cx.vm.atoms.intern_utf16(&u),
                        ParsedStr::Borrowed(..) => unreachable!(),
                    };
                    self.cx.vm.define_value(obj, k, v, PropFlags::DEFAULT);
                    k
                };
                if let Some(list) = &mut keys {
                    list.push(key);
                }
                self.skip_ws();
                match self.src.get(self.pos) {
                    Some(b',') => self.pos += 1,
                    Some(b'}') => {
                        self.pos += 1;
                        break;
                    }
                    _ => return self.fail("Expected ',' or '}'"),
                }
            }
        }
        self.depth -= 1;
        if let Some(keys) = keys {
            self.record(keys.len(), |values| Source::object(obj, keys, values));
        }
        Ok(JsValue::from_obj(obj))
    }
}

fn parse(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let text = cx.to_string(arg(args, 0))?;
    // No script runs while parsing, so the values built here need no roots.
    let reviver = arg(args, 1);
    let revives = cx.vm.is_callable(reviver);
    let mut p = JsonParser { cx, src: text.as_bytes(), text: &text, pos: 0, depth: 0, sources: revives.then(Vec::new) };
    let value = p.whole()?;
    let source = p.sources.take().and_then(|mut stack| stack.pop());
    if !revives {
        return Ok(value);
    }
    let root = cx.vm.new_object();
    cx.root(JsValue::from_obj(root));
    cx.vm.define_value(root, Atom::EMPTY, value, PropFlags::DEFAULT);
    if let Some(source) = &source {
        source.root(cx);
    }
    revive(cx, root, Atom::EMPTY, reviver, 0, Revived { source: source.as_ref(), text: &text })
}

#[derive(Clone, Copy)]
struct Revived<'a> {
    source: Option<&'a Source>,
    text: &'a str,
}

fn revive(cx: &mut JsContext<'_>, holder: ObjId, key: Atom, reviver: JsValue, depth: usize, from: Revived<'_>) -> JsResult<JsValue> {
    let mark = cx.root_mark();
    cx.root_atom(key);
    let holder_val = JsValue::from_obj(holder);
    let value = cx.get_prop(holder, key, holder_val)?;
    let source = from.source.filter(|source| source.is(cx, from.text, value));
    if let (Some(o), true) = (value.as_obj(), depth < MAX_DEPTH) {
        cx.root(value);
        let child = |cx: &mut JsContext<'_>, k: Atom, source: Option<&Source>| -> JsResult<()> {
            cx.vm.tick()?;
            let child_mark = cx.root_mark();
            cx.root_atom(k);
            let revived = revive(cx, o, k, reviver, depth + 1, Revived { source, ..from })?;
            if revived.is_undefined() {
                cx.mop_delete(o, k)?;
            } else {
                cx.mop_define_own_prop(o, k, super::object::PropDesc::data(revived))?;
            }
            cx.root_reset(child_mark);
            Ok(())
        };
        if cx.mop_is_array(value)? {
            for i in 0..cx.length_of(value)? {
                let k = cx.index_key(i);
                child(cx, k, source.and_then(|s| s.element(i)))?;
            }
        } else {
            let keys = super::object::enumerable_keys_cx(cx, o)?;
            cx.root_atoms(&keys);
            for k in keys {
                child(cx, k, source.and_then(|s| s.entry(k)))?;
            }
        }
    }
    let name = cx.vm.atom_to_value(key);
    let context = json_raw::context(cx, source, from.text);
    let result = cx.call(reviver, holder_val, &[name, value, context]);
    cx.root_reset(mark);
    result
}
