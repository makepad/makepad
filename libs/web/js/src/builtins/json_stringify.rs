//! `JSON.stringify` and its zero-alloc plain-object / dense-array fast paths (ECMA-262 §25.5.2).

use super::json_raw;
use super::arg;
use crate::atom::Atom;
use crate::error::JsResult;
use crate::fast_hash::FastHashSet;
use crate::js_string::format_i32_buf;
use crate::object::{ObjectKind, PropFlags};
use crate::value::{write_number_to_buf, JsValue, ObjId, ShapeId};
use crate::vm::{JsContext, Vm};

fn quote(s: &str, out: &mut String) {
    out.push('"');
    let bytes = s.as_bytes();
    let mut run_start = 0;
    for (i, &b) in bytes.iter().enumerate() {
        if b < 0x20 || b == b'"' || b == b'\\' {
            if run_start < i {
                out.push_str(&s[run_start..i]);
            }
            escape_ascii(b, out);
            run_start = i + 1;
        }
    }
    if run_start < bytes.len() {
        out.push_str(&s[run_start..]);
    }
    out.push('"');
}

fn unicode_escape(unit: u16, out: &mut String) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digit = |shift: u32| HEX[((unit >> shift) & 15) as usize];
    let bytes = [b'\\', b'u', digit(12), digit(8), digit(4), digit(0)];
    out.push_str(std::str::from_utf8(&bytes).unwrap());
}

fn escape_ascii(b: u8, out: &mut String) {
    match b {
        b'"' => out.push_str("\\\""),
        b'\\' => out.push_str("\\\\"),
        0x08 => out.push_str("\\b"),
        0x0C => out.push_str("\\f"),
        b'\n' => out.push_str("\\n"),
        b'\r' => out.push_str("\\r"),
        b'\t' => out.push_str("\\t"),
        _ => unicode_escape(b as u16, out),
    }
}

fn quote_utf16(units: &[u16], out: &mut String) {
    out.push('"');
    for point in char::decode_utf16(units.iter().copied()) {
        match point {
            Ok(c @ ('"' | '\\' | '\0'..='\u{1f}')) => escape_ascii(c as u8, out),
            Ok(c) => out.push(c),
            Err(e) => unicode_escape(e.unpaired_surrogate(), out),
        }
    }
    out.push('"');
}

#[derive(Clone, Copy)]
enum KeyRef {
    Atom(Atom),
    Index(usize),
}

/// An array or object whose closing bracket is still to come. They nest on
/// the heap, so a value can nest as deeply as memory allows.
struct Frame {
    obj: ObjId,
    /// The indent length to close with.
    outer: usize,
    /// Nothing is written between the brackets yet.
    empty: bool,
    /// Roots above this one are the value's.
    mark: usize,
    walk: Walk,
}

/// What is left to write of a container. The fast walks run no script, so
/// nothing they visit needs a root.
enum Walk {
    FastObject { shape: ShapeId, next: usize, count: usize },
    FastArray { next: usize, len: usize },
    Object { keys: std::vec::IntoIter<Atom> },
    Array { next: usize, len: usize },
}

struct Stringifier {
    replacer: JsValue,
    has_replacer: bool,
    allow: Option<Vec<Atom>>,
    gap: String,
    indent: String,
    /// Only a literal gap can emit unescaped lone surrogates.
    gap_surrogates: Vec<(usize, u16)>,
    output_surrogates: Vec<(usize, u16)>,
    frames: Vec<Frame>,
    /// The objects of `frames` once they are too many to look through.
    nested: Option<FastHashSet<ObjId>>,
    /// No script ran yet; every frame is on a fast walk.
    fast: bool,
    out: String,
}

impl Stringifier {
    fn write_key(&mut self, vm: &Vm, key: Atom) {
        if let Some(s) = vm.atoms.as_str(key) {
            quote(s, &mut self.out);
        } else if let Some(u) = vm.atoms.as_utf16(key) {
            quote_utf16(u, &mut self.out);
        } else {
            let name = vm.atoms.to_rc(key);
            quote(&name, &mut self.out);
        }
    }

    fn write_primitive(&mut self, vm: &Vm, value: JsValue) -> Option<bool> {
        if value.is_null() {
            self.out.push_str("null");
            Some(true)
        } else if let Some(b) = value.as_bool() {
            self.out.push_str(if b { "true" } else { "false" });
            Some(true)
        } else if let Some(i) = value.as_int() {
            let mut buf = [0u8; 16];
            self.out.push_str(format_i32_buf(i, &mut buf));
            Some(true)
        } else if let Some(s) = value.as_str_id() {
            if let Some(u) = vm.heap.ill_formed.get(&s.0) {
                quote_utf16(u, &mut self.out);
            } else {
                quote(vm.str_of(s), &mut self.out);
            }
            Some(true)
        } else if let Some(n) = value.as_number() {
            if n.is_finite() {
                write_number_to_buf(n, &mut self.out);
            } else {
                self.out.push_str("null");
            }
            Some(true)
        } else if value.is_undefined() || value.is_symbol() {
            Some(false)
        } else {
            None
        }
    }

    /// Script is about to run: roots what the fast walks visit and goes on
    /// with ordinary property reads.
    fn leave_fast(&mut self, cx: &mut JsContext<'_>) {
        if !std::mem::take(&mut self.fast) {
            return;
        }
        for frame in &mut self.frames {
            cx.root(JsValue::from_obj(frame.obj));
            frame.walk = match frame.walk {
                Walk::FastObject { shape, next, .. } => {
                    let keys: Vec<Atom> = cx.vm.heap.shapes.get(shape).props[next..].iter().map(|p| p.atom).collect();
                    cx.root_atoms(&keys);
                    Walk::Object { keys: keys.into_iter() }
                }
                Walk::FastArray { next, len } => Walk::Array { next, len },
                Walk::Object { .. } | Walk::Array { .. } => unreachable!("a slow walk before script ran"),
            };
        }
        let mark = cx.root_mark();
        self.frames.iter_mut().for_each(|frame| frame.mark = mark);
    }

    /// Writes `value`, or opens it when it is a container that `run` then
    /// writes; false when it has no JSON form.
    fn fast_value(&mut self, cx: &mut JsContext<'_>, holder: JsValue, key: KeyRef, value: JsValue) -> JsResult<bool> {
        if let Some(wrote) = self.write_primitive(cx.vm, value) {
            return Ok(wrote);
        }
        if let Some(o) = value.as_obj() {
            if cx.vm.json_fast_protos_clean() {
                let obj = cx.vm.heap.obj(o);
                let shape_id = obj.shape();
                let shape = cx.vm.heap.shapes.get(shape_id);
                if !shape.is_dictionary {
                    if matches!(obj.kind, ObjectKind::Ordinary) && obj.proto() == Some(cx.vm.realm.object_proto) {
                        let mut tag = shape.json_fast();
                        if tag == 0 {
                            let plain = shape.find(Atom::TO_JSON).is_none()
                                && shape.props.iter().all(|p| {
                                    p.flags.enumerable()
                                        && !p.flags.accessor()
                                        && !cx.vm.atoms.is_symbol(p.atom)
                                        && !cx.vm.atoms.is_private(p.atom)
                                        && p.atom.as_index().is_none()
                                        && cx.vm.atoms.array_index(p.atom).is_none()
                                });
                            tag = if plain { 1 } else { 2 };
                            shape.cache_json_fast(tag);
                        }
                        if tag == 1 {
                            let count = shape.props.len();
                            self.open(cx, o, 0, '{')?;
                            self.walk(Walk::FastObject { shape: shape_id, next: 0, count });
                            return Ok(true);
                        }
                    } else if obj.proto() == Some(cx.vm.realm.array_proto) && shape.find(Atom::TO_JSON).is_none() {
                        if let Some(elements) = cx.vm.dense_elements(o) {
                            let len = elements.len();
                            self.open(cx, o, 0, '[')?;
                            self.walk(Walk::FastArray { next: 0, len });
                            return Ok(true);
                        }
                    }
                }
            }
        }
        self.leave_fast(cx);
        let mark = cx.root_mark();
        let atom = match key {
            KeyRef::Atom(a) => a,
            KeyRef::Index(i) => cx.index_key(i),
        };
        self.property(cx, mark, holder, atom, value)
    }

    /// Starts the container `o`; `walk` says how it goes on.
    fn open(&mut self, cx: &mut JsContext<'_>, o: ObjId, mark: usize, bracket: char) -> JsResult<()> {
        /// How many frames a cycle check looks through one by one.
        const LINEAR: usize = 16;
        if self.nested.is_none() && self.frames.len() > LINEAR {
            self.nested = Some(self.frames.iter().map(|frame| frame.obj).collect());
        }
        let cycle = match &mut self.nested {
            Some(nested) => !nested.insert(o),
            None => self.frames.iter().any(|frame| frame.obj == o),
        };
        if cycle {
            return Err(cx.vm.type_error("Converting circular structure to JSON"));
        }
        cx.vm.check_alloc((self.frames.len() + 1) * std::mem::size_of::<Frame>())?;
        self.out.push(bracket);
        let outer = self.indent.len();
        self.indent.push_str(&self.gap);
        self.frames.push(Frame { obj: o, outer, empty: true, mark, walk: Walk::Array { next: 0, len: 0 } });
        Ok(())
    }

    fn walk(&mut self, walk: Walk) {
        self.frames.last_mut().expect("open container").walk = walk;
    }

    fn close(&mut self, cx: &mut JsContext<'_>) {
        let frame = self.frames.pop().expect("open container");
        if let Some(nested) = &mut self.nested {
            nested.remove(&frame.obj);
        }
        self.indent.truncate(frame.outer);
        if !frame.empty && !self.gap.is_empty() {
            self.new_line();
        }
        self.out.push(if matches!(frame.walk, Walk::FastObject { .. } | Walk::Object { .. }) { '}' } else { ']' });
        if !self.fast {
            cx.root_reset(frame.mark);
        }
    }

    /// Writes what the open containers still hold.
    fn run(&mut self, cx: &mut JsContext<'_>) -> JsResult<()> {
        while let Some(at) = self.frames.len().checked_sub(1) {
            let frame = &mut self.frames[at];
            let (o, value, empty) = (frame.obj, JsValue::from_obj(frame.obj), frame.empty);
            match &mut frame.walk {
                Walk::FastObject { next, count, .. } if next == count => self.close(cx),
                Walk::FastArray { next, len } | Walk::Array { next, len } if next == len => self.close(cx),
                Walk::FastObject { shape, next, .. } => {
                    let (shape, i) = (*shape, *next);
                    *next += 1;
                    self.step(cx)?;
                    let item = cx.vm.heap.obj(o).get_slot_raw(i);
                    if item.is_undefined() || item.is_symbol() {
                        continue;
                    }
                    let key = cx.vm.heap.shapes.get(shape).props[i].atom;
                    let before = self.entry(cx.vm, key, empty);
                    let wrote = self.fast_value(cx, value, KeyRef::Atom(key), item)?;
                    self.end_entry(at, wrote, before);
                }
                Walk::FastArray { next, .. } => {
                    let i = *next;
                    let item = cx.vm.array_data(o).unwrap().elements[i];
                    if item.is_hole() {
                        self.leave_fast(cx);
                        continue;
                    }
                    *next += 1;
                    frame.empty = false;
                    self.step(cx)?;
                    self.separator(empty);
                    if item.is_undefined() || item.is_symbol() || !self.fast_value(cx, value, KeyRef::Index(i), item)? {
                        self.out.push_str("null");
                    }
                }
                Walk::Object { keys } => {
                    let Some(key) = keys.next() else {
                        self.close(cx);
                        continue;
                    };
                    self.step(cx)?;
                    let mark = cx.root_mark();
                    let item = cx.get_prop(o, key, value)?;
                    let before = self.entry(cx.vm, key, empty);
                    let wrote = self.property(cx, mark, value, key, item)?;
                    self.end_entry(at, wrote, before);
                }
                Walk::Array { next, .. } => {
                    let i = *next;
                    *next += 1;
                    frame.empty = false;
                    self.step(cx)?;
                    self.separator(empty);
                    let mark = cx.root_mark();
                    let key = cx.index_key(i);
                    cx.root_atom(key);
                    let item = cx.get_v(value, key)?;
                    if !self.property(cx, mark, value, key, item)? {
                        self.out.push_str("null");
                    }
                }
            }
        }
        Ok(())
    }

    fn step(&mut self, cx: &mut JsContext<'_>) -> JsResult<()> {
        cx.vm.tick()?;
        cx.vm.check_string_len(self.out.len())
    }

    /// Writes an entry up to its value; returns the length before it.
    fn entry(&mut self, vm: &Vm, key: Atom, first: bool) -> usize {
        let before = self.out.len();
        self.separator(first);
        self.write_key(vm, key);
        self.out.push(':');
        if !self.gap.is_empty() {
            self.out.push(' ');
        }
        before
    }

    /// Takes an entry whose value has no JSON form back.
    fn end_entry(&mut self, at: usize, wrote: bool, before: usize) {
        if wrote {
            self.frames[at].empty = false;
        } else {
            self.out.truncate(before);
            while self.output_surrogates.last().is_some_and(|&(at, _)| at >= before) {
                self.output_surrogates.pop();
            }
        }
    }

    /// SerializeJSONProperty (§25.5.2.2). Roots from `mark` up are this
    /// property's: they go when its value is written.
    fn property(&mut self, cx: &mut JsContext<'_>, mark: usize, holder: JsValue, key: Atom, value: JsValue) -> JsResult<bool> {
        let depth = self.frames.len();
        let wrote = self.property_inner(cx, mark, holder, key, value)?;
        if self.frames.len() == depth {
            cx.root_reset(mark);
        }
        Ok(wrote)
    }

    fn property_inner(&mut self, cx: &mut JsContext<'_>, mark: usize, holder: JsValue, key: Atom, mut value: JsValue) -> JsResult<bool> {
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
        if self.has_replacer {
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
        if let Some(wrote) = self.write_primitive(cx.vm, value) {
            return Ok(wrote);
        }
        if let Some(o) = value.as_obj().filter(|_| !cx.vm.is_callable(value)) {
            if cx.mop_is_array(value)? {
                self.open(cx, o, mark, '[')?;
                let len = cx.length_of(value)?;
                self.walk(Walk::Array { next: 0, len });
            } else {
                self.open(cx, o, mark, '{')?;
                let keys = match &self.allow {
                    Some(list) => list.clone(),
                    None => {
                        let keys = super::object::enumerable_keys_cx(cx, o)?;
                        cx.root_atoms(&keys);
                        keys
                    }
                };
                self.walk(Walk::Object { keys: keys.into_iter() });
            }
            return Ok(true);
        }
        if value.is_bigint() {
            return Err(cx.vm.type_error("Do not know how to serialize a BigInt"));
        }
        Ok(false)
    }

    fn separator(&mut self, first: bool) {
        if !first {
            self.out.push(',');
        }
        if !self.gap.is_empty() {
            self.new_line();
        }
    }

    fn new_line(&mut self) {
        self.out.push('\n');
        if !self.gap_surrogates.is_empty() {
            let start = self.out.len();
            for base in (start..start + self.indent.len()).step_by(self.gap.len()) {
                self.output_surrogates.extend(self.gap_surrogates.iter().map(|&(at, unit)| (base + at, unit)));
            }
        }
        self.out.push_str(&self.indent);
    }
}

pub(super) fn stringify(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (value, replacer, space) = (arg(args, 0), arg(args, 1), arg(args, 2));
    let has_replacer = cx.vm.is_callable(replacer);
    let mut allow = None;
    if !has_replacer && cx.mop_is_array(replacer)? {
        let mut list = Vec::new();
        let len = cx.length_of(replacer)?;
        for i in 0..len {
            cx.vm.tick()?;
            let mark = cx.root_mark();
            let item = cx.get_index(replacer, i)?;
            cx.root(item);
            let boxed = item.as_obj().is_some_and(|o| {
                matches!(&cx.vm.heap.obj(o).kind, ObjectKind::BoxedPrimitive(p) if p.is_string() || p.is_number())
            });
            let key = if item.is_string() || item.is_number() || boxed {
                let item = if boxed { cx.to_string_value(item)? } else { item };
                Some(cx.to_property_key(item)?)
            } else { None };
            cx.root_reset(mark);
            // Getting or converting the next item can run script and collect.
            if let Some(key) = key.filter(|k| !list.contains(k)) {
                list.push(cx.root_atom(key));
            }
        }
        allow = Some(list);
    }
    let space = match space.as_obj().map(|o| &cx.vm.heap.obj(o).kind) {
        Some(ObjectKind::BoxedPrimitive(p)) if p.is_number() => JsValue::number(cx.to_number(space)?),
        Some(ObjectKind::BoxedPrimitive(p)) if p.is_string() => cx.to_string_value(space)?,
        _ => space,
    };
    let (gap, gap_surrogates) = if let Some(n) = space.as_number() {
        (" ".repeat(n.clamp(0.0, 10.0) as usize), Vec::new())
    } else if let Some(s) = space.as_str_id() {
        // §25.5.2 truncates at ten code units, even inside a surrogate pair.
        let units: Vec<_> = match cx.vm.heap.ill_formed.get(&s.0) {
            Some(units) => units.iter().copied().take(10).collect(),
            None => cx.vm.str_of(s).encode_utf16().take(10).collect(),
        };
        crate::wtf16::encode_source_utf16(&units)
    } else {
        (String::new(), Vec::new())
    };
    let mut s = Stringifier {
        replacer,
        has_replacer,
        gap,
        gap_surrogates,
        output_surrogates: Vec::new(),
        indent: String::new(),
        frames: Vec::new(),
        nested: None,
        fast: !has_replacer && allow.is_none(),
        allow,
        out: if value.is_object() { String::with_capacity(64) } else { String::new() },
    };
    let root_mark = cx.root_mark();
    let written = if s.fast {
        s.fast_value(cx, JsValue::UNDEFINED, KeyRef::Atom(Atom::EMPTY), value)?
    } else {
        let holder = if has_replacer {
            let wrapper = cx.vm.new_object();
            let h = cx.root(JsValue::from_obj(wrapper));
            cx.vm.define_value(wrapper, Atom::EMPTY, value, PropFlags::DEFAULT);
            h
        } else {
            JsValue::UNDEFINED
        };
        let mark = cx.root_mark();
        s.property(cx, mark, holder, Atom::EMPTY, value)?
    };
    s.run(cx)?;
    cx.root_reset(root_mark);
    if !s.output_surrogates.is_empty() {
        let mut out = crate::wtf16::Utf16Builder::new();
        out.push_source(&s.out, &s.output_surrogates, 0, s.out.len());
        Ok(out.finish_value(cx.vm))
    } else if written {
        Ok(cx.vm.new_string(&s.out))
    } else {
        Ok(JsValue::UNDEFINED)
    }
}
