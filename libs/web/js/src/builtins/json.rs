//! `JSON.parse` and `JSON.stringify` (ECMA-262 §25.5).

use super::json_raw::{self, Source};
use super::{arg, methods};
use crate::atom::Atom;
use crate::error::{ErrorKind, JsException, JsResult};
use crate::object::{ObjectKind, PropFlags};
use crate::value::{number_to_string, JsValue, ObjId};
use crate::vm::{JsContext, Vm};
use std::rc::Rc;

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
const MAX_DEPTH: usize = 400;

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
pub(super) fn parse_whole(cx: &mut JsContext<'_>, text: &str) -> JsResult<JsValue> {
    let mut p = JsonParser { cx, src: text.as_bytes(), text, pos: 0, depth: 0, sources: None };
    p.whole()
}

impl JsonParser<'_, '_, '_> {
    fn fail<T>(&mut self, what: &str) -> JsResult<T> {
        let message = format!("{what} in JSON at position {}", self.pos);
        Err(self.cx.vm.throw_error(ErrorKind::SyntaxError, &message))
    }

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
        if !value.is_object() {
            let span = start..self.pos;
            self.record(0, |_| Source::Leaf(span));
        }
        Ok(value)
    }

    fn token(&mut self) -> JsResult<JsValue> {
        match self.src.get(self.pos).copied() {
            Some(b'{') => self.object(),
            Some(b'[') => self.array(),
            Some(b'"') => {
                let s = self.string()?;
                Ok(self.cx.vm.new_string(&s))
            }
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
        if self.src.get(self.pos) == Some(&b'-') {
            self.pos += 1;
        }
        let digits = |p: &mut Self| {
            let from = p.pos;
            while matches!(p.src.get(p.pos), Some(b'0'..=b'9')) {
                p.pos += 1;
            }
            p.pos - from
        };
        let int_start = self.pos;
        let int_digits = digits(self);
        if int_digits == 0 || (int_digits > 1 && self.src[int_start] == b'0') {
            return self.fail("Invalid number");
        }
        if self.src.get(self.pos) == Some(&b'.') {
            self.pos += 1;
            if digits(self) == 0 {
                return self.fail("Invalid number");
            }
        }
        if matches!(self.src.get(self.pos), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.src.get(self.pos), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if digits(self) == 0 {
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

    fn string(&mut self) -> JsResult<String> {
        self.pos += 1;
        let mut out = String::new();
        loop {
            let start = self.pos;
            while matches!(self.src.get(self.pos), Some(b) if *b != b'"' && *b != b'\\' && *b >= 0x20) {
                self.pos += 1;
            }
            out.push_str(&self.text[start..self.pos]);
            match self.src.get(self.pos).copied() {
                Some(b'"') => {
                    self.pos += 1;
                    return Ok(out);
                }
                Some(b'\\') => {
                    self.pos += 1;
                    let e = self.src.get(self.pos).copied();
                    self.pos += 1;
                    match e {
                        Some(b'"') => out.push('"'),
                        Some(b'\\') => out.push('\\'),
                        Some(b'/') => out.push('/'),
                        Some(b'b') => out.push('\u{8}'),
                        Some(b'f') => out.push('\u{C}'),
                        Some(b'n') => out.push('\n'),
                        Some(b'r') => out.push('\r'),
                        Some(b't') => out.push('\t'),
                        Some(b'u') => {
                            let mut cp = self.hex4()?;
                            if (0xD800..0xDC00).contains(&cp) && self.text[self.pos..].starts_with("\\u") {
                                let save = self.pos;
                                self.pos += 2;
                                let low = self.hex4()?;
                                if (0xDC00..0xE000).contains(&low) {
                                    cp = 0x10000 + ((cp - 0xD800) << 10) + (low - 0xDC00);
                                } else {
                                    self.pos = save;
                                }
                            }
                            out.push(char::from_u32(cp).unwrap_or('\u{FFFD}'));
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
        let array = self.cx.vm.new_array(items);
        let count = self.cx.vm.dense_elements(array).map_or(0, Vec::len);
        self.record(count, |items| Source::Array(array, items));
        Ok(JsValue::from_obj(array))
    }

    fn object(&mut self) -> JsResult<JsValue> {
        self.nest()?;
        self.pos += 1;
        let obj = self.cx.vm.new_object();
        let mut keys = Vec::new();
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
                let key = self.string()?;
                self.skip_ws();
                if self.src.get(self.pos) != Some(&b':') {
                    return self.fail("Expected ':'");
                }
                self.pos += 1;
                let v = self.value()?;
                let key = self.cx.vm.atoms.intern(&key);
                self.cx.vm.define_value(obj, key, v, PropFlags::DEFAULT);
                if self.sources.is_some() {
                    keys.push(key);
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
        self.record(keys.len(), |values| Source::object(obj, keys, values));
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

/// What the parser recorded for the value a reviver call is about, if
/// anything, and the text its spans are in.
#[derive(Clone, Copy)]
struct Revived<'a> {
    source: Option<&'a Source>,
    text: &'a str,
}

/// `InternalizeJSONProperty`: revives the children of `holder[key]`, then the
/// value itself.
fn revive(cx: &mut JsContext<'_>, holder: ObjId, key: Atom, reviver: JsValue, depth: usize, from: Revived<'_>) -> JsResult<JsValue> {
    let mark = cx.root_mark();
    cx.root_atom(key);
    let holder_val = JsValue::from_obj(holder);
    let value = cx.get_prop(holder, key, holder_val)?;
    // A value the reviver put there has no source, and neither has anything in it.
    let source = from.source.filter(|source| source.is(cx, from.text, value));
    if let (Some(o), true) = (value.as_obj(), depth < MAX_DEPTH) {
        // The reviver may detach `value` from its holder while it is walked.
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
            // Index by index: a reviver can give the array any length.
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

fn quote(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{8}' => out.push_str("\\b"),
            '\u{C}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

struct Stringifier {
    replacer: JsValue,
    /// The property list of an array replacer.
    allow: Option<Vec<Atom>>,
    gap: String,
    indent: String,
    /// The objects being serialised, outermost first (cycle detection).
    stack: Vec<ObjId>,
    out: String,
}

impl Stringifier {
    /// `SerializeJSONProperty`: false when the value has no JSON form
    /// (`undefined`, a function, a symbol) and nothing was written.
    fn property(&mut self, cx: &mut JsContext<'_>, holder: JsValue, key: Atom, value: JsValue) -> JsResult<bool> {
        let mark = cx.vm.temp_roots.len();
        let r = self.property_inner(cx, holder, key, value);
        cx.vm.temp_roots.truncate(mark);
        r
    }

    fn property_inner(&mut self, cx: &mut JsContext<'_>, holder: JsValue, key: Atom, mut value: JsValue) -> JsResult<bool> {
        cx.root_atom(key);
        cx.root(value);
        if value.is_object() || value.is_bigint() {
            let to_json = cx.get_v(value, Atom::TO_JSON)?;
            if cx.vm.is_callable(to_json) {
                let name = cx.vm.atom_to_value(key);
                cx.root(name);
                value = cx.call(to_json, value, &[name])?;
                cx.root(value);
            }
        }
        if cx.vm.is_callable(self.replacer) {
            let name = cx.vm.atom_to_value(key);
            cx.root(name);
            value = cx.call(self.replacer, holder, &[name, value])?;
            cx.root(value);
        }
        if let Some(raw) = json_raw::raw_text(cx, value) {
            self.out.push_str(&raw);
            return Ok(true);
        }
        if let Some(o) = value.as_obj() {
            if let ObjectKind::BoxedPrimitive(p) = &cx.vm.heap.obj(o).kind {
                let p = *p;
                value = if p.is_number() {
                    JsValue::number(cx.to_number(value)?)
                } else if p.is_string() {
                    cx.to_string_value(value)?
                } else if p.is_symbol() {
                    value
                } else {
                    p
                };
                cx.root(value);
            }
        }
        if value.is_null() {
            self.out.push_str("null");
        } else if let Some(b) = value.as_bool() {
            self.out.push_str(if b { "true" } else { "false" });
        } else if let Some(s) = value.as_str_id() {
            let s: Rc<str> = cx.vm.str_of(s).clone();
            quote(&s, &mut self.out);
        } else if let Some(n) = value.as_number() {
            if n.is_finite() {
                self.out.push_str(&number_to_string(n));
            } else {
                self.out.push_str("null");
            }
        } else if let Some(o) = value.as_obj().filter(|_| !cx.vm.is_callable(value)) {
            if self.stack.contains(&o) || self.stack.len() >= MAX_DEPTH {
                let why = if self.stack.contains(&o) { "Converting circular structure to JSON" } else { "JSON nesting is too deep" };
                return Err(cx.vm.type_error(why));
            }
            self.stack.push(o);
            let r = if cx.mop_is_array(value)? { self.array(cx, value) } else { self.object(cx, o, value) };
            self.stack.pop();
            r?;
        } else if value.is_bigint() {
            return Err(cx.vm.type_error("Do not know how to serialize a BigInt"));
        } else {
            return Ok(false);
        }
        Ok(true)
    }

    fn open(&mut self, bracket: char) -> String {
        self.out.push(bracket);
        let outer = self.indent.clone();
        self.indent.push_str(&self.gap);
        outer
    }

    fn separator(&mut self, first: bool) {
        if !first {
            self.out.push(',');
        }
        if !self.gap.is_empty() {
            self.out.push('\n');
            self.out.push_str(&self.indent);
        }
    }

    fn close(&mut self, bracket: char, outer: String, empty: bool) {
        self.indent = outer;
        if !empty && !self.gap.is_empty() {
            self.out.push('\n');
            self.out.push_str(&self.indent);
        }
        self.out.push(bracket);
    }

    fn array(&mut self, cx: &mut JsContext<'_>, value: JsValue) -> JsResult<()> {
        let outer = self.open('[');
        let len = cx.length_of(value)?;
        for i in 0..len {
            cx.vm.tick()?;
            cx.vm.check_string_len(self.out.len())?;
            self.separator(i == 0);
            let mark = cx.root_mark();
            let key = cx.index_key(i);
            cx.root_atom(key);
            let item = cx.get_v(value, key)?;
            if !self.property(cx, value, key, item)? {
                self.out.push_str("null");
            }
            cx.root_reset(mark);
        }
        self.close(']', outer, len == 0);
        Ok(())
    }

    fn object(&mut self, cx: &mut JsContext<'_>, o: ObjId, value: JsValue) -> JsResult<()> {
        let outer = self.open('{');
        let keys = match &self.allow {
            Some(list) => list.clone(),
            None => super::object::enumerable_keys_cx(cx, o)?,
        };
        let mark = cx.root_mark();
        if self.allow.is_none() { cx.root_atoms(&keys); }
        let mut first = true;
        for key in keys {
            cx.vm.tick()?;
            cx.vm.check_string_len(self.out.len())?;
            let item = cx.get_prop(o, key, value)?;
            // Written speculatively: a value without a JSON form takes its
            // key back out.
            let rollback = self.out.len();
            self.separator(first);
            let name = cx.vm.atoms.to_rc(key);
            quote(&name, &mut self.out);
            self.out.push(':');
            if !self.gap.is_empty() {
                self.out.push(' ');
            }
            if self.property(cx, value, key, item)? {
                first = false;
            } else {
                self.out.truncate(rollback);
            }
        }
        cx.root_reset(mark);
        self.close('}', outer, first);
        Ok(())
    }
}

fn stringify(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (value, replacer, space) = (arg(args, 0), arg(args, 1), arg(args, 2));
    let mut allow = None;
    if !cx.vm.is_callable(replacer) && cx.mop_is_array(replacer)? {
        let mut list = Vec::new();
        for item in super::array_like_to_vec(cx, replacer)? {
            // A String or Number object names the key its string form is.
            let boxed = item.as_obj().is_some_and(|o| {
                matches!(&cx.vm.heap.obj(o).kind, ObjectKind::BoxedPrimitive(p) if p.is_string() || p.is_number())
            });
            if item.is_string() || item.is_number() || boxed {
                let item = if boxed { cx.to_string_value(item)? } else { item };
                let key = cx.to_property_key(item)?;
                if !list.contains(&key) {
                    list.push(key);
                }
            }
        }
        cx.root_atoms(&list);
        allow = Some(list);
    }
    // A Number or String object as `space` is unwrapped first.
    let space = match space.as_obj().map(|o| &cx.vm.heap.obj(o).kind) {
        Some(ObjectKind::BoxedPrimitive(p)) if p.is_number() => JsValue::number(cx.to_number(space)?),
        Some(ObjectKind::BoxedPrimitive(p)) if p.is_string() => cx.to_string_value(space)?,
        _ => space,
    };
    let gap = if let Some(n) = space.as_number() {
        " ".repeat(n.clamp(0.0, 10.0) as usize)
    } else if let Some(s) = space.as_str_id() {
        cx.vm.str_of(s).chars().take(10).collect()
    } else {
        String::new()
    };
    let mut s = Stringifier { replacer, allow, gap, indent: String::new(), stack: Vec::new(), out: String::new() };
    let wrapper = cx.vm.new_object();
    let holder = cx.root(JsValue::from_obj(wrapper));
    cx.vm.define_value(wrapper, Atom::EMPTY, value, PropFlags::DEFAULT);
    let written: Result<bool, JsException> = s.property(cx, holder, Atom::EMPTY, value);
    if written? {
        Ok(cx.vm.new_string(&s.out))
    } else {
        Ok(JsValue::UNDEFINED)
    }
}
