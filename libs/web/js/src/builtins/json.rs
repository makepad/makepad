//! `JSON.parse` (ECMA-262 §25.5.1) and `JSON` object installation.

use super::json_raw::{self, Source, Sources};
use super::json_stringify::stringify;
use super::{arg, methods};
use crate::atom::Atom;
use crate::error::{ErrorKind, JsResult};
use crate::js_string::len_u32;
use crate::object::PropFlags;
use crate::value::{JsValue, ObjId};
use crate::vm::{JsContext, Vm};
use crate::wtf16::{encode_source_utf16, slice_with_surrogates, LiteralStr};

pub(super) fn install(vm: &mut Vm) {
    let json = vm.new_object();
    methods(vm, json, &[
        ("parse", 2, parse), ("stringify", 3, stringify), ("rawJSON", 1, json_raw::raw_json), ("isRawJSON", 1, json_raw::is_raw_json),
    ]);
    vm.define_tag(json, "JSON");
    let key = vm.atoms.intern("JSON");
    vm.define_value(vm.global, key, JsValue::from_obj(json), PropFlags::HIDDEN);
}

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
    surrogates: &'b [(usize, u16)],
    pos: usize,
    /// With a reviver: the records of the values read so far.
    sources: Option<Sources>,
    /// The elements of every array still open, so each array allocates once,
    /// at its own length.
    items: Vec<JsValue>,
}

/// An array or object whose closing bracket is still to come. They nest on
/// the heap, so the text can nest as deeply as memory allows.
enum Open<'b> {
    /// Its elements start at `first` in `items`.
    Array { first: usize },
    /// `key` belongs to the value being read; `keys` lists them for a reviver.
    Object { obj: ObjId, key: ParsedStr<'b>, keys: Option<Vec<Atom>> },
}

/// The value of `text`, which is one JSON value and nothing else.
pub(crate) fn parse_whole(cx: &mut JsContext<'_>, text: &str) -> JsResult<JsValue> {
    let mut p = JsonParser { cx, src: text.as_bytes(), text, surrogates: &[], pos: 0, sources: None, items: Vec::new() };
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

    fn peek(&self) -> Option<u8> {
        self.src.get(self.pos).copied()
    }

    fn value(&mut self) -> JsResult<JsValue> {
        let mut open: Vec<Open<'b>> = Vec::new();
        loop {
            self.skip_ws();
            let mut value = match self.peek() {
                Some(b'[') => {
                    self.cx.vm.tick()?;
                    self.pos += 1;
                    let first = self.items.len();
                    self.skip_ws();
                    if self.peek() != Some(b']') {
                        self.nest(&mut open, Open::Array { first })?;
                        continue;
                    }
                    self.pos += 1;
                    self.close_array(first)
                }
                Some(b'{') => {
                    self.cx.vm.tick()?;
                    self.pos += 1;
                    let obj = self.cx.vm.new_object();
                    let keys = self.sources.is_some().then(Vec::new);
                    self.skip_ws();
                    if self.peek() != Some(b'}') {
                        let key = self.key()?;
                        self.nest(&mut open, Open::Object { obj, key, keys })?;
                        continue;
                    }
                    self.pos += 1;
                    self.close_object(obj, keys)
                }
                _ => {
                    let start = self.pos;
                    let value = self.token()?;
                    if self.sources.is_some() {
                        self.record(Source::Leaf(start..self.pos, value));
                    }
                    value
                }
            };
            // The value may end the containers it is the last entry of.
            loop {
                let Some(container) = open.last_mut() else { return Ok(value) };
                match container {
                    Open::Array { first } => {
                        let first = *first;
                        self.items.push(value);
                        self.skip_ws();
                        match self.peek() {
                            Some(b',') => {
                                self.cx.vm.tick()?;
                                self.pos += 1;
                                break;
                            }
                            Some(b']') => {
                                self.pos += 1;
                                open.pop();
                                value = self.close_array(first);
                            }
                            _ => return self.fail("Expected ',' or ']'"),
                        }
                    }
                    Open::Object { obj, key, keys } => {
                        let obj = *obj;
                        let key_text = std::mem::replace(key, ParsedStr::Borrowed("", true));
                        let name = self.define(obj, key_text, value);
                        if let Some(list) = keys {
                            list.push(name);
                        }
                        self.skip_ws();
                        match self.peek() {
                            Some(b',') => {
                                self.pos += 1;
                                self.cx.vm.tick()?;
                                self.skip_ws();
                                *key = self.key()?;
                                break;
                            }
                            Some(b'}') => {
                                self.pos += 1;
                                let keys = keys.take();
                                open.pop();
                                value = self.close_object(obj, keys);
                            }
                            _ => return self.fail("Expected ',' or '}'"),
                        }
                    }
                }
            }
        }
    }

    /// An open container has no object charged to the heap yet.
    fn nest(&mut self, open: &mut Vec<Open<'b>>, container: Open<'b>) -> JsResult<()> {
        self.cx.vm.check_alloc((open.len() + 1) * std::mem::size_of::<Open<'b>>())?;
        open.push(container);
        Ok(())
    }

    fn record(&mut self, source: Source) {
        if let Some(sources) = &mut self.sources {
            sources.push(source);
            self.cx.vm.heap.note_alloc(std::mem::size_of::<Source>());
        }
    }

    fn close_array(&mut self, first: usize) -> JsValue {
        let items: Vec<JsValue> = self.items.drain(first..).collect();
        let count = items.len();
        let array = self.cx.vm.new_array(items);
        if let Some(sources) = &mut self.sources {
            let source = Source::Array(array, sources.take(count));
            self.record(source);
        }
        JsValue::from_obj(array)
    }

    fn close_object(&mut self, obj: ObjId, keys: Option<Vec<Atom>>) -> JsValue {
        if let (Some(sources), Some(keys)) = (&mut self.sources, keys) {
            let values = sources.take(keys.len());
            self.record(Source::object(obj, keys, values));
        }
        JsValue::from_obj(obj)
    }

    /// A property name and its colon.
    fn key(&mut self) -> JsResult<ParsedStr<'b>> {
        if self.peek() != Some(b'"') {
            return self.fail("Expected a property name");
        }
        let key = self.string()?;
        self.skip_ws();
        if self.peek() != Some(b':') {
            return self.fail("Expected ':'");
        }
        self.pos += 1;
        Ok(key)
    }

    fn define(&mut self, obj: ObjId, key: ParsedStr<'_>, v: JsValue) -> Atom {
        let k = match key {
            ParsedStr::Borrowed(s, _) => {
                let cur_shape = self.cx.vm.heap.obj(obj).shape();
                if let Some((k, next_shape)) = self.cx.vm.heap.shapes.match_default_transition(cur_shape, s, &self.cx.vm.atoms) {
                    let slot = self.cx.vm.heap.shapes.prop_count(cur_shape);
                    let o = self.cx.vm.heap.obj_mut(obj);
                    o.set_shape(next_shape);
                    o.push_slot_raw(slot, v);
                    if slot >= crate::object_slots::INLINE_SLOTS {
                        self.cx.vm.heap.note_alloc(8);
                    }
                    return k;
                }
                self.cx.vm.atoms.intern(s)
            }
            ParsedStr::Owned(LiteralStr::Utf8(s)) => self.cx.vm.atoms.intern_rc(&s),
            ParsedStr::Owned(LiteralStr::Utf16(u)) => self.cx.vm.atoms.intern_utf16(&u),
        };
        self.cx.vm.define_value(obj, k, v, PropFlags::DEFAULT);
        k
    }

    fn token(&mut self) -> JsResult<JsValue> {
        match self.src.get(self.pos).copied() {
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
                if or_bits >= 0x80 && !self.surrogates.is_empty() {
                    return Ok(ParsedStr::Owned(slice_with_surrogates(self.text, self.surrogates, start, self.pos - 1)));
                }
                return Ok(ParsedStr::Borrowed(s, or_bits < 0x80));
            }
            if b == b'\\' || b < 0x20 {
                break;
            }
            or_bits |= b;
            self.pos += 1;
        }
        let mut out = crate::wtf16::Utf16Builder::new();
        out.push_source(self.text, self.surrogates, start, self.pos);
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
            out.push_source(self.text, self.surrogates, seg, self.pos);
        }
    }
}

fn parse(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let input = cx.to_string_value(arg(args, 0))?.as_str_id().unwrap();
    let (text, surrogates) = if let Some(units) = cx.vm.heap.ill_formed.get(&input.0) {
        let (text, offsets) = encode_source_utf16(units);
        (std::rc::Rc::<str>::from(text), offsets)
    } else {
        (cx.vm.heap.str_rc(input), Vec::new())
    };
    // No script runs while parsing, so the values built here need no roots.
    let reviver = arg(args, 1);
    let revives = cx.vm.is_callable(reviver);
    let mut p = JsonParser { cx, src: text.as_bytes(), text: &text, surrogates: &surrogates, pos: 0, sources: revives.then(Sources::default), items: Vec::new() };
    let value = p.whole()?;
    let Some(sources) = p.sources.take() else { return Ok(value) };
    let root = cx.vm.new_object();
    cx.root(JsValue::from_obj(root));
    cx.vm.define_value(root, Atom::EMPTY, value, PropFlags::DEFAULT);
    sources.root(cx);
    Reviver { reviver, sources, text: &text, surrogates: &surrogates, base_mark: cx.root_mark(), open: Vec::new() }.run(cx, root)
}

/// InternalizeJSONProperty (§25.5.1.1) on a heap stack: its depth is the
/// value's, which the reviver can also grow.
struct Reviver<'a> {
    reviver: JsValue,
    sources: Sources,
    text: &'a str,
    surrogates: &'a [(usize, u16)],
    /// Roots below this belong to the caller and the parsed source records.
    base_mark: usize,
    open: Vec<Reviving>,
}

/// A property whose value's own properties are being revived.
struct Reviving {
    holder: ObjId,
    key: Atom,
    value: JsValue,
    /// The value's record, while it is still the one parsed.
    source: Option<u32>,
    children: Children,
    /// Roots above this one are this property's.
    mark: usize,
}

enum Children {
    None,
    Elements(std::ops::Range<usize>),
    Entries(std::vec::IntoIter<Atom>),
}

impl Reviver<'_> {
    fn run(mut self, cx: &mut JsContext<'_>, root: ObjId) -> JsResult<JsValue> {
        self.enter(cx, root, Atom::EMPTY, self.sources.whole())?;
        loop {
            let Some(top) = self.open.last_mut() else { unreachable!("the root returns") };
            let next = match &mut top.children {
                Children::None => None,
                Children::Elements(range) => range.next().map(|i| {
                    (cx.index_key(i), top.source.and_then(|s| self.sources.element(s, i)))
                }),
                Children::Entries(keys) => keys.next().map(|k| {
                    (k, top.source.and_then(|s| self.sources.entry(s, k)))
                }),
            };
            if let (Some((key, source)), Some(object)) = (next, top.value.as_obj()) {
                cx.vm.tick()?;
                self.enter(cx, object, key, source)?;
                continue;
            }
            let Reviving { holder, key, value, source, mark, .. } = self.open.pop().unwrap();
            let name = cx.vm.atom_to_value(key);
            let context = json_raw::context(cx, source.map(|s| self.sources.get(s)), self.text, self.surrogates);
            let revived = cx.call(self.reviver, JsValue::from_obj(holder), &[name, value, context])?;
            cx.root_reset(mark);
            if self.open.is_empty() {
                return Ok(revived);
            }
            cx.root_atom(key);
            if revived.is_undefined() {
                cx.mop_delete(holder, key)?;
            } else {
                cx.root(revived);
                cx.mop_define_own_prop(holder, key, super::object::PropDesc::data(revived))?;
            }
            cx.root_reset(mark);
        }
    }

    fn enter(&mut self, cx: &mut JsContext<'_>, holder: ObjId, key: Atom, source: Option<u32>) -> JsResult<()> {
        let mark = cx.root_mark();
        cx.root_atom(key);
        // A reviver can make a value part of itself. Probe only when the
        // stack grows, so siblings reuse the same reservation.
        if self.open.len() == self.open.capacity() {
            let frames = (self.open.len() + 1) * std::mem::size_of::<Reviving>();
            let roots = mark.saturating_sub(self.base_mark) * std::mem::size_of::<JsValue>();
            if let Err(e) = cx.reserve_alloc(frames.saturating_add(roots), "Maximum call stack size exceeded") {
                cx.root_reset(mark);
                return Err(e);
            }
        }
        let value = cx.get_prop(holder, key, JsValue::from_obj(holder))?;
        let source = source.filter(|&source| self.sources.get(source).is(cx, value));
        let mut children = Children::None;
        if let Some(o) = value.as_obj() {
            cx.root(value);
            children = if cx.mop_is_array(value)? {
                Children::Elements(0..cx.length_of(value)?)
            } else {
                let keys = super::object::enumerable_keys_cx(cx, o)?;
                cx.root_atoms(&keys);
                Children::Entries(keys.into_iter())
            };
        }
        self.open.push(Reviving { holder, key, value, source, children, mark });
        Ok(())
    }
}

#[test]
fn reviver_roots_a_large_array_index_before_collecting() {
    let mut rt = crate::JsRuntime::new();
    let array = rt.eval("const a = []; a[0] = a; a", "index.js").unwrap().as_obj().unwrap();
    rt.with_context(None, |cx| {
        let mut walk = Reviver {
            reviver: JsValue::UNDEFINED, sources: Sources::default(), text: "", surrogates: &[],
            base_mark: cx.root_mark(), open: Vec::new(),
        };
        // Fill a real walk stack, then jump to the first non-inline index
        // without visiting two billion holes.
        for _ in 0..2048 {
            walk.enter(cx, array, Atom::from_index(0).unwrap(), None)?;
        }
        let mark = cx.root_mark();
        let index = Atom::INDEX_BIT as usize;
        let key = cx.index_key(index);
        cx.vm.budget.max_heap_bytes = 1;
        assert!(walk.enter(cx, array, key, None).is_err());
        assert_eq!(cx.root_mark(), mark);

        cx.vm.budget.max_heap_bytes = cx.vm.heap.allocated_bytes + (1 << 20);
        cx.vm.new_string(&"x".repeat(1 << 20));
        let before = cx.vm.heap.gc_runs;
        walk.enter(cx, array, key, None)?;
        assert!(cx.vm.heap.gc_runs > before);
        assert_eq!(cx.lookup_index_key(index), Some(key));
        cx.root_reset(walk.base_mark);
        Ok(())
    }).unwrap();
}
