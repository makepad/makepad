//! `JSON.stringify` and its zero-alloc plain-object / dense-array fast paths (ECMA-262 §25.5.2).

use super::json::MAX_DEPTH;
use super::json_raw;
use super::arg;
use crate::atom::Atom;
use crate::error::{JsException, JsResult};
use crate::js_string::{format_i32_buf, write_number_to_buf};
use crate::object::{ObjectKind, PropFlags};
use crate::value::{JsValue, ObjId, ShapeId};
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
            match b {
                b'"' => out.push_str("\\\""),
                b'\\' => out.push_str("\\\\"),
                0x08 => out.push_str("\\b"),
                0x0C => out.push_str("\\f"),
                b'\n' => out.push_str("\\n"),
                b'\r' => out.push_str("\\r"),
                b'\t' => out.push_str("\\t"),
                _ => {
                    const HEX: &[u8; 16] = b"0123456789abcdef";
                    let esc = [b'\\', b'u', b'0', b'0', HEX[(b >> 4) as usize], HEX[(b & 0xF) as usize]];
                    out.push_str(std::str::from_utf8(&esc).unwrap());
                }
            }
            run_start = i + 1;
        }
    }
    if run_start < bytes.len() {
        out.push_str(&s[run_start..]);
    }
    out.push('"');
}

fn quote_utf16(units: &[u16], out: &mut String) {
    out.push('"');
    let mut i = 0;
    while i < units.len() {
        let u = units[i];
        if crate::wtf16::is_high_surrogate(u) {
            if let Some(&lo) = units.get(i + 1) {
                if crate::wtf16::is_low_surrogate(lo) {
                    if let Some(c) = char::from_u32(crate::wtf16::combine_surrogates(u, lo)) {
                        out.push(c);
                        i += 2;
                        continue;
                    }
                }
            }
            out.push_str(&format!("\\u{u:04x}"));
            i += 1;
            continue;
        }
        if crate::wtf16::is_low_surrogate(u) {
            out.push_str(&format!("\\u{u:04x}"));
            i += 1;
            continue;
        }
        match char::from_u32(u as u32).unwrap() {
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
        i += 1;
    }
    out.push('"');
}

#[derive(Clone, Copy)]
enum KeyRef {
    Atom(Atom),
    Index(usize),
}

struct FastObjFrame {
    obj: ObjId,
    shape: ShapeId,
    cur_idx: usize,
    promoted_keys: Option<Vec<Atom>>,
}

struct FastArrFrame {
    obj: ObjId,
    promoted: bool,
}

struct Stringifier {
    replacer: JsValue,
    has_replacer: bool,
    allow: Option<Vec<Atom>>,
    gap: String,
    indent: String,
    stack: Vec<ObjId>,
    fast_objs: Vec<FastObjFrame>,
    fast_arrs: Vec<FastArrFrame>,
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

    fn promote_fast_frames(&mut self, cx: &mut JsContext<'_>) {
        for f in &mut self.fast_objs {
            if f.promoted_keys.is_none() {
                cx.root(JsValue::from_obj(f.obj));
                let shape = cx.vm.heap.shapes.get(f.shape);
                let mut rem = Vec::new();
                for p in &shape.props[f.cur_idx + 1..] {
                    if p.flags.enumerable() && !cx.vm.atoms.is_symbol(p.atom) && !cx.vm.atoms.is_private(p.atom) {
                        rem.push(p.atom);
                    }
                }
                cx.root_atoms(&rem);
                f.promoted_keys = Some(rem);
            }
        }
        for f in &mut self.fast_arrs {
            if !f.promoted {
                cx.root(JsValue::from_obj(f.obj));
                f.promoted = true;
            }
        }
    }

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
                        let mut tag = shape.json_fast.get();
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
                            shape.json_fast.set(tag);
                        }
                        if tag == 1 {
                            self.fast_object(cx, o, shape_id, value)?;
                            return Ok(true);
                        }
                    } else if obj.proto() == Some(cx.vm.realm.array_proto) && shape.find(Atom::TO_JSON).is_none() {
                        if let ObjectKind::Array { elements, len, .. } = &obj.kind {
                            if elements.len() == *len as usize {
                                self.fast_array(cx, o, *len as usize, value)?;
                                return Ok(true);
                            }
                        }
                    }
                }
            }
        }
        self.promote_fast_frames(cx);
        let atom = match key {
            KeyRef::Atom(a) => a,
            KeyRef::Index(i) => cx.index_key(i),
        };
        self.property(cx, holder, atom, value)
    }

    fn check_cycle(&self, cx: &mut JsContext<'_>, o: ObjId) -> JsResult<()> {
        if self.stack.contains(&o) || self.stack.len() >= MAX_DEPTH {
            let why = if self.stack.contains(&o) { "Converting circular structure to JSON" } else { "JSON nesting is too deep" };
            return Err(cx.vm.type_error(why));
        }
        Ok(())
    }

    fn fast_object(&mut self, cx: &mut JsContext<'_>, o: ObjId, shape_id: ShapeId, value: JsValue) -> JsResult<()> {
        self.check_cycle(cx, o)?;
        self.stack.push(o);
        let outer = self.open('{');
        let prop_count = cx.vm.heap.shapes.get(shape_id).props.len();
        let frame_idx = self.fast_objs.len();
        self.fast_objs.push(FastObjFrame { obj: o, shape: shape_id, cur_idx: 0, promoted_keys: None });
        let mut first = true;
        let res: JsResult<()> = (|| {
            for i in 0..prop_count {
                cx.vm.tick()?;
                cx.vm.check_string_len(self.out.len())?;
                self.fast_objs[frame_idx].cur_idx = i;
                let key = cx.vm.heap.shapes.get(shape_id).props[i].atom;
                let item = cx.vm.heap.obj(o).get_slot_raw(i);
                if item.is_undefined() || item.is_symbol() {
                    continue;
                }
                let rollback = self.out.len();
                self.separator(first);
                self.write_key(cx.vm, key);
                self.out.push(':');
                if !self.gap.is_empty() {
                    self.out.push(' ');
                }
                if self.fast_value(cx, value, KeyRef::Atom(key), item)? {
                    first = false;
                } else {
                    self.out.truncate(rollback);
                }
                if let Some(remaining) = self.fast_objs[frame_idx].promoted_keys.take() {
                    self.object_keys_loop(cx, o, value, &remaining, &mut first)?;
                    break;
                }
            }
            Ok(())
        })();
        self.fast_objs.pop();
        self.stack.pop();
        res?;
        self.close('}', outer, first);
        Ok(())
    }

    fn fast_array(&mut self, cx: &mut JsContext<'_>, o: ObjId, len: usize, value: JsValue) -> JsResult<()> {
        self.check_cycle(cx, o)?;
        self.stack.push(o);
        let outer = self.open('[');
        let frame_idx = self.fast_arrs.len();
        self.fast_arrs.push(FastArrFrame { obj: o, promoted: false });
        let res: JsResult<()> = (|| {
            for i in 0..len {
                cx.vm.tick()?;
                cx.vm.check_string_len(self.out.len())?;
                self.separator(i == 0);
                let item = match &cx.vm.heap.obj(o).kind {
                    ObjectKind::Array { elements, .. } => elements[i],
                    _ => unreachable!(),
                };
                if item.is_hole() {
                    self.promote_fast_frames(cx);
                    self.array_slow_tail(cx, value, i, len, true)?;
                    break;
                }
                if item.is_undefined() || item.is_symbol() {
                    self.out.push_str("null");
                } else if !self.fast_value(cx, value, KeyRef::Index(i), item)? {
                    self.out.push_str("null");
                }
                if self.fast_arrs[frame_idx].promoted {
                    self.array_slow_tail(cx, value, i + 1, len, false)?;
                    break;
                }
            }
            Ok(())
        })();
        self.fast_arrs.pop();
        self.stack.pop();
        res?;
        self.close(']', outer, len == 0);
        Ok(())
    }

    fn array_slow_tail(&mut self, cx: &mut JsContext<'_>, value: JsValue, start: usize, len: usize, sep_written: bool) -> JsResult<()> {
        for j in start..len {
            cx.vm.tick()?;
            cx.vm.check_string_len(self.out.len())?;
            if !(sep_written && j == start) {
                self.separator(j == 0);
            }
            let mark = cx.root_mark();
            let key = cx.index_key(j);
            cx.root_atom(key);
            let item = cx.get_v(value, key)?;
            if !self.property(cx, value, key, item)? {
                self.out.push_str("null");
            }
            cx.root_reset(mark);
        }
        Ok(())
    }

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
            self.check_cycle(cx, o)?;
            self.stack.push(o);
            let r = if cx.mop_is_array(value)? { self.array(cx, value) } else { self.object(cx, o, value) };
            self.stack.pop();
            r?;
            return Ok(true);
        }
        if value.is_bigint() {
            return Err(cx.vm.type_error("Do not know how to serialize a BigInt"));
        }
        Ok(false)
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
        self.array_slow_tail(cx, value, 0, len, false)?;
        self.close(']', outer, len == 0);
        Ok(())
    }

    fn object_keys_loop(&mut self, cx: &mut JsContext<'_>, o: ObjId, value: JsValue, keys: &[Atom], first: &mut bool) -> JsResult<()> {
        for &key in keys {
            cx.vm.tick()?;
            cx.vm.check_string_len(self.out.len())?;
            let item = cx.get_prop(o, key, value)?;
            let rollback = self.out.len();
            self.separator(*first);
            self.write_key(cx.vm, key);
            self.out.push(':');
            if !self.gap.is_empty() {
                self.out.push(' ');
            }
            if self.property(cx, value, key, item)? {
                *first = false;
            } else {
                self.out.truncate(rollback);
            }
        }
        Ok(())
    }

    fn object(&mut self, cx: &mut JsContext<'_>, o: ObjId, value: JsValue) -> JsResult<()> {
        let outer = self.open('{');
        let keys = match &self.allow {
            Some(list) => list.clone(),
            None => super::object::enumerable_keys_cx(cx, o)?,
        };
        let mark = cx.root_mark();
        if self.allow.is_none() {
            cx.root_atoms(&keys);
        }
        let mut first = true;
        self.object_keys_loop(cx, o, value, &keys, &mut first)?;
        cx.root_reset(mark);
        self.close('}', outer, first);
        Ok(())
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
            if item.is_string() || item.is_number() || boxed {
                let item = if boxed { cx.to_string_value(item)? } else { item };
                let key = cx.to_property_key(item)?;
                if !list.contains(&key) {
                    list.push(key);
                }
            }
            cx.root_reset(mark);
        }
        cx.root_atoms(&list);
        allow = Some(list);
    }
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
    let fast_mode = !has_replacer && allow.is_none();
    let mut s = Stringifier {
        replacer,
        has_replacer,
        allow,
        gap,
        indent: String::new(),
        stack: Vec::new(),
        fast_objs: Vec::new(),
        fast_arrs: Vec::new(),
        out: if value.is_object() { String::with_capacity(64) } else { String::new() },
    };
    let root_mark = cx.root_mark();
    let written: Result<bool, JsException> = if fast_mode {
        s.fast_value(cx, JsValue::UNDEFINED, KeyRef::Atom(Atom::EMPTY), value)
    } else {
        let holder = if has_replacer {
            let wrapper = cx.vm.new_object();
            let h = cx.root(JsValue::from_obj(wrapper));
            cx.vm.define_value(wrapper, Atom::EMPTY, value, PropFlags::DEFAULT);
            h
        } else {
            JsValue::UNDEFINED
        };
        s.property(cx, holder, Atom::EMPTY, value)
    };
    cx.root_reset(root_mark);
    if written? {
        Ok(cx.vm.new_string(&s.out))
    } else {
        Ok(JsValue::UNDEFINED)
    }
}
