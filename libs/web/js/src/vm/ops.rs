use super::*;

pub(super) const TDZ_MESSAGE: &str = "Cannot access a lexical variable before initialization";
pub(super) const THIS_MESSAGE: &str =
    "Must call super constructor in derived class before accessing 'this' or returning from derived constructor";

fn int_binop(op: Op, x: i32, y: i32) -> Option<JsValue> {
    let v = match op {
        Op::Add => x.checked_add(y)?,
        Op::Sub => x.checked_sub(y)?,
        Op::Mul => {
            let r = x.checked_mul(y)?;
            if r == 0 && (x < 0 || y < 0) {
                return None; // -0
            }
            r
        }
        Op::Rem => {
            if y <= 0 || x < 0 {
                return None;
            }
            x % y
        }
        Op::BitAnd => x & y,
        Op::BitOr => x | y,
        Op::BitXor => x ^ y,
        Op::Shl => x.wrapping_shl(y as u32 & 31),
        Op::Shr => x >> (y as u32 & 31),
        Op::UShr => {
            let r = (x as u32) >> (y as u32 & 31);
            return Some(JsValue::number(r as f64));
        }
        _ => return None,
    };
    Some(JsValue::from_i32(v))
}

pub(super) fn float_binop(op: Op, x: f64, y: f64) -> JsValue {
    let int = |f: fn(i32, i32) -> i32| JsValue::from_i32(f(f64_to_int32(x), f64_to_int32(y)));
    match op {
        Op::Add => JsValue::number(x + y),
        Op::Sub => JsValue::number(x - y),
        Op::Mul => JsValue::number(x * y),
        Op::Div => JsValue::number(x / y),
        Op::Rem => JsValue::number(x % y),
        Op::Pow => {
            if y.is_nan() || (x.abs() == 1.0 && y.is_infinite()) {
                JsValue::NAN
            } else {
                JsValue::number(x.powf(y))
            }
        }
        Op::BitAnd => int(|a, b| a & b),
        Op::BitOr => int(|a, b| a | b),
        Op::BitXor => int(|a, b| a ^ b),
        Op::Shl => int(|a, b| a.wrapping_shl(b as u32 & 31)),
        Op::Shr => int(|a, b| a >> (b as u32 & 31)),
        _ => JsValue::number(((f64_to_int32(x) as u32) >> (f64_to_int32(y) as u32 & 31)) as f64),
    }
}

impl JsContext<'_> {
    pub(super) fn is_strict(&self) -> bool {
        self.vm.frames.last().is_some_and(|f| {
            let code = self.vm.heap.func(f.func);
            code.strict
                || (!code.strict_ranges.is_empty() && {
                    let pc = f.pc.saturating_sub(1);
                    code.strict_ranges.iter().any(|&(lo, hi)| pc >= lo && pc < hi)
                })
        })
    }

    pub(super) fn get_global(&mut self, name: Atom) -> JsResult<JsValue> {
        let vm = &mut *self.vm;
        if !vm.global_lex.is_empty() {
            if let Some((v, _)) = vm.global_lex.get(&name) {
                if v.is_hole() {
                    return Err(vm.reference_error(TDZ_MESSAGE));
                }
                return Ok(v);
            }
        }
        let g = vm.global;
        if let Some((SlotValue::Data(v), _)) = vm.get_own(g, name) { return Ok(v); }
        if self.mop_has(g, name)? { return self.get_prop(g, name, JsValue::from_obj(g)); }
        let text = self.vm.atoms.to_rc(name);
        Err(self.vm.reference_error(&format!("{text} is not defined")))
    }

    pub(super) fn set_global(&mut self, name: Atom, v: JsValue) -> JsResult<()> {
        let strict = self.is_strict();
        let vm = &mut *self.vm;
        if let Some((slot, is_const)) = vm.global_lex.get_mut(&name) {
            if slot.is_hole() {
                return Err(vm.reference_error(TDZ_MESSAGE));
            }
            if is_const {
                return Err(vm.type_error("Assignment to constant variable."));
            }
            *slot = v;
            return Ok(());
        }
        let g = vm.global;
        if strict && !self.mop_has(g, name)? {
            let text = self.vm.atoms.to_rc(name);
            return Err(self.vm.reference_error(&format!("{text} is not defined")));
        }
        if !self.set_prop(g, name, v, JsValue::from_obj(g))? && strict {
            let name = self.vm.atoms.to_rc(name);
            return Err(self.vm.type_error(&format!("Cannot assign to read only property '{name}'")));
        }
        Ok(())
    }

    /// Replaces the two operands on top of the stack with `op`'s result.
    pub(super) fn binary(&mut self, op: Op) -> JsResult<()> {
        let len = self.vm.stack.len();
        let (a, b) = (self.vm.stack[len - 2], self.vm.stack[len - 1]);
        let fast = match (a.as_int(), b.as_int()) {
            (Some(x), Some(y)) => int_binop(op, x, y),
            _ => None,
        };
        let r = match fast {
            Some(r) => r,
            None if op == Op::Add => self.add_slow(a, b)?,
            None => match (a.as_number(), b.as_number()) {
                (Some(x), Some(y)) => float_binop(op, x, y),
                _ => self.binary_slow(op, a, b)?,
            },
        };
        self.vm.stack.truncate(len - 1);
        self.vm.stack[len - 2] = r;
        Ok(())
    }

    pub(super) fn compare(&mut self, op: Op) -> JsResult<()> {
        let len = self.vm.stack.len();
        let (a, b) = (self.vm.stack[len - 2], self.vm.stack[len - 1]);
        let r = if let (Some(x), Some(y)) = (a.as_int(), b.as_int()) {
            match op {
                Op::Lt => x < y,
                Op::Le => x <= y,
                Op::Gt => x > y,
                _ => x >= y,
            }
        } else {
            match op {
                Op::Lt => self.less_than(a, b, true)? == Some(true),
                Op::Gt => self.less_than(b, a, false)? == Some(true),
                Op::Le => self.less_than(b, a, false)? == Some(false),
                _ => self.less_than(a, b, true)? == Some(false),
            }
        };
        self.vm.stack.truncate(len - 1);
        self.vm.stack[len - 2] = JsValue::from_bool(r);
        Ok(())
    }

    pub(super) fn equality(&mut self, op: Op) -> JsResult<()> {
        let len = self.vm.stack.len();
        let (a, b) = (self.vm.stack[len - 2], self.vm.stack[len - 1]);
        let r = match op {
            Op::StrictEq => self.vm.strict_equals(a, b),
            Op::StrictNeq => !self.vm.strict_equals(a, b),
            Op::Eq => self.loose_equals(a, b)?,
            _ => !self.loose_equals(a, b)?,
        };
        self.vm.stack.truncate(len - 1);
        self.vm.stack[len - 2] = JsValue::from_bool(r);
        Ok(())
    }

    /// `f` of the number on top of the stack; any other operand takes
    /// `op`'s slow path.
    pub(super) fn unary_number(&mut self, op: Op, f: fn(f64) -> f64) -> JsResult<()> {
        let v = *self.vm.stack.last().expect("operand");
        let Some(n) = v.as_number() else { return self.unary_numeric(op) };
        *self.vm.stack.last_mut().expect("operand") = JsValue::number(f(n));
        Ok(())
    }

    pub(super) fn get_elem(&mut self) -> JsResult<()> {
        let len = self.vm.stack.len();
        let (obj, key) = (self.vm.stack[len - 2], self.vm.stack[len - 1]);
        let mut fast = None;
        if let (Some(o), Some(i)) = (obj.as_obj(), key.as_int()) {
            if let ObjectKind::Array { elements, .. } = &self.vm.heap.obj(o).kind {
                fast = elements.get(i as usize).copied().filter(|v| i >= 0 && !v.is_hole());
            }
        }
        let v = match fast {
            Some(v) => v,
            None => {
                if obj.is_nullish() {
                    return Err(self.nullish_base_error(obj, key, "read", "reading"));
                } else if let Some(atom) = self.property_key_for(obj.as_obj().or_else(|| self.vm.proto_of_primitive(obj)).unwrap(), key, false)? {
                    self.get_v(obj, atom)?
                } else {
                    JsValue::UNDEFINED
                }
            }
        };
        self.vm.stack.truncate(len - 1);
        self.vm.stack[len - 2] = v;
        Ok(())
    }

    pub(super) fn set_elem(&mut self) -> JsResult<()> {
        let len = self.vm.stack.len();
        let (obj, key, val) = (self.vm.stack[len - 3], self.vm.stack[len - 2], self.vm.stack[len - 1]);
        let mut done = false;
        if let (Some(o), Some(i)) = (obj.as_obj(), key.as_int()) {
            if let ObjectKind::Array { elements, .. } = &mut self.vm.heap.obj_mut(o).kind {
                if let Some(slot) = elements.get_mut(i as usize).filter(|slot| !slot.is_hole()) {
                    *slot = val;
                    done = true;
                }
            }
        }
        if !done {
            if obj.is_nullish() {
                return Err(self.nullish_base_error(obj, key, "set", "setting"));
            }
            let atom = self.to_property_key(key)?;
            self.put(obj, atom, val)?;
        }
        self.vm.stack.truncate(len - 2);
        self.vm.stack[len - 3] = val;
        Ok(())
    }

    /// `null[key]` / `undefined[key]`: RequireObjectCoercible(base) throws
    /// before ToPropertyKey(key) runs, so only a primitive key (whose
    /// conversion has no side effects) is named in the message.
    pub(super) fn nullish_base_error(&mut self, obj: JsValue, key: JsValue, verb: &str, ing: &str) -> JsException {
        // Names the key without interning it: an error path adds no atom.
        let name: Option<Rc<str>> = if let Some(a) = key.as_private_key() {
            (!self.vm.atoms.is_symbol(a)).then(|| self.vm.atoms.to_rc(a))
        } else if let Some(s) = key.as_str_id() {
            Some(self.vm.heap.str(s).clone())
        } else if let Some(n) = key.as_number() {
            Some(Rc::from(crate::value::number_to_string(n)))
        } else if let Some(b) = key.as_bool() {
            Some(Rc::from(if b { "true" } else { "false" }))
        } else if key.is_nullish() {
            Some(Rc::from(if key.is_null() { "null" } else { "undefined" }))
        } else {
            None
        };
        self.vm.nullish_prop_error(obj, verb, ing, name.as_deref())
    }

    /// An assignment as script writes it: a refused write throws in strict
    /// code and is ignored otherwise.
    pub(super) fn put(&mut self, obj: JsValue, key: Atom, val: JsValue) -> JsResult<()> {
        if !self.set_v(obj, key, val)? && self.is_strict() {
            let name = self.vm.atoms.to_rc(key);
            return Err(self.vm.type_error(&format!("Cannot assign to read only property '{name}'")));
        }
        Ok(())
    }

    pub(super) fn delete(&mut self, obj: JsValue, key: Atom) -> JsResult<bool> {
        let Some(o) = obj.as_obj() else {
            if obj.is_nullish() {
                return Err(self.vm.type_error("Cannot convert undefined or null to object"));
            }
            if let Some(s) = obj.as_str_id() {
                if key == Atom::LENGTH || key.as_index().is_some_and(|i| (i as usize) < self.vm.heap.str_entry(s).utf16_len()) {
                    if self.is_strict() {
                        let name = self.vm.atoms.to_rc(key);
                        return Err(self.vm.type_error(&format!("Cannot delete property '{name}'")));
                    }
                    return Ok(false);
                }
            }
            return Ok(true);
        };
        let ok = self.mop_delete(o, key)?;
        if !ok && self.is_strict() {
            let name = self.vm.atoms.to_rc(key);
            return Err(self.vm.type_error(&format!("Cannot delete property '{name}'")));
        }
        Ok(ok)
    }

    pub(crate) fn is_constructor(&self, v: JsValue) -> bool {
        let Some(mut o) = v.as_obj() else { return false };
        loop {
            match &self.vm.heap.obj(o).kind {
                ObjectKind::Closure { func, .. } => return self.vm.heap.func(*func).is_constructor(),
                ObjectKind::NativeFn { is_ctor, .. } => return *is_ctor,
                ObjectKind::Proxy { constructable, .. } => return *constructable,
                ObjectKind::BoundFn { target, .. } => o = *target,
                _ => return false,
            }
        }
    }

    /// `[superclass? ctor] -> [ctor prototype]`
    pub(super) fn make_class(&mut self, has_super: bool) -> JsResult<()> {
        let len = self.vm.stack.len();
        let ctor_val = self.vm.stack[len - 1];
        let ctor = ctor_val.as_obj().expect("class constructor");
        let (proto_parent, ctor_parent) = if has_super {
            let sup = self.vm.stack[len - 2];
            if sup.is_null() {
                (None, self.vm.realm.function_proto)
            } else if !self.is_constructor(sup) {
                return Err(self.vm.type_error("Class extends value is not a constructor or null"));
            } else {
                let pp = self.get_v(sup, Atom::PROTOTYPE)?;
                if !pp.is_object() && !pp.is_null() {
                    return Err(self.vm.type_error("Class extends value does not have valid prototype property"));
                }
                (pp.as_obj(), sup.as_obj().expect("constructor object"))
            }
        } else {
            (Some(self.vm.realm.object_proto), self.vm.realm.function_proto)
        };
        let vm = &mut *self.vm;
        let proto = vm.alloc_object(proto_parent, ObjectKind::Ordinary);
        vm.define_value(proto, Atom::CONSTRUCTOR, ctor_val, PropFlags::HIDDEN);
        vm.define_value(ctor, Atom::PROTOTYPE, JsValue::from_obj(proto), PropFlags::NONE);
        vm.set_object_proto(ctor, Some(ctor_parent));
        if let ObjectKind::Closure { home_object, .. } = &mut vm.heap.obj_mut(ctor).kind {
            *home_object = Some(proto);
        }
        if has_super {
            vm.stack.remove(len - 2);
        }
        vm.stack.push(JsValue::from_obj(proto));
        Ok(())
    }

    /// `[target fn] -> [target]`
    /// Defines a method or accessor; a class's `static ["prototype"]`
    /// member meets the constructor's read-only `prototype` and throws.
    pub(super) fn define_method(&mut self, key: Atom, kind: u8) -> JsResult<()> {
        let vm = &mut *self.vm;
        // The closure stays on the stack (rooted) until it is defined.
        let f = *vm.stack.last().expect("method");
        let target = vm.stack[vm.stack.len() - 2].as_obj().expect("method target");
        let fid = f.as_obj().expect("method closure");
        if let ObjectKind::Closure { home_object, .. } = &mut vm.heap.obj_mut(fid).kind {
            *home_object = Some(target);
        }
        let enumerable = kind & 0x80 != 0;
        let kind = kind & 0x7f;
        // A plain method compiled under its own key already carries that
        // name; only accessors, symbol and computed keys need a new string.
        let named = kind == 0 && !vm.atoms.is_symbol(key) && match &vm.heap.obj(fid).kind {
            ObjectKind::Closure { func, .. } => vm.heap.func(*func).name == key,
            _ => false,
        };
        if !named {
            set_function_name(vm, fid, key, match kind { 1 => Some("get"), 2 => Some("set"), _ => None });
        }
        let mut desc = crate::builtins::object::PropDesc { enumerable: Some(enumerable), configurable: Some(true), ..Default::default() };
        match kind {
            0 => {
                desc.value = Some(f);
                desc.writable = Some(true);
            }
            1 => desc.get = Some(Some(fid)),
            _ => desc.set = Some(Some(fid)),
        }
        let ok = crate::builtins::object::ordinary_define_own_prop(self, target, key, desc);
        self.vm.stack.pop();
        if !ok? {
            let name = self.vm.atoms.to_rc(key);
            return Err(self.vm.type_error(&format!("Cannot redefine property: {name}")));
        }
        Ok(())
    }

    pub(super) fn super_base(&mut self) -> JsResult<Option<ObjId>> {
        let closure = self.vm.frames.last().expect("frame").closure;
        let home = match &self.vm.heap.obj(closure).kind {
            ObjectKind::Closure { home_object, .. } => *home_object,
            _ => None,
        };
        match home {
            Some(h) => self.mop_get_proto(h),
            None => Err(self.vm.throw_error(ErrorKind::SyntaxError, "'super' keyword unexpected here")),
        }
    }

    pub(super) fn super_construct(&mut self, argc: usize) -> JsResult<()> {
        let start = self.vm.stack.len() - argc - 2;
        if !self.is_constructor(self.vm.stack[start]) {
            return Err(self.vm.type_error("Super constructor is not a constructor"));
        }
        self.invoke(argc, Some(self.vm.stack[start + 1]))?;
        Ok(())
    }

    /// The enumerable string keys of `v` and its prototypes, as an array.
    pub(super) fn for_in_keys(&mut self, v: JsValue) -> JsResult<JsValue> {
        self.with_roots(|cx| {
            let arr = cx.vm.new_array(Vec::new());
            cx.root(JsValue::from_obj(arr));
            if !v.is_nullish() {
                let mut cur = Some(cx.to_object(v)?);
                let mut seen = std::collections::HashSet::new();
                while let Some(o) = cur {
                    cx.vm.tick()?;
                    let mark = cx.root_mark();
                    cx.root(JsValue::from_obj(o));
                    let keys = cx.mop_own_keys(o)?;
                    cx.root_atoms(&keys);
                    let mut new_seen = Vec::new();
                    for key in keys {
                        cx.vm.tick()?;
                        if cx.vm.atoms.is_symbol(key) || seen.contains(&key) { continue; }
                        if let Some(d) = cx.mop_get_own_prop(o, key)? {
                            seen.insert(key);
                            new_seen.push(key);
                            if d.enumerable == Some(true) {
                                let v = cx.vm.atom_to_value(key);
                                cx.vm.push_literal_item(arr, v)?;
                            }
                        }
                    }
                    cur = cx.mop_get_proto(o)?;
                    cx.root_reset(mark);
                    cx.root_atoms(&new_seen);
                }
            }
            Ok(JsValue::from_obj(arr))
        })
    }

    pub(super) fn for_in_present(&mut self, o: ObjId, k: JsValue) -> JsResult<bool> {
        if !self.vm.has_proxy_in_chain(o) {
            let atom = k.as_str_id().and_then(|s| self.vm.atoms.lookup(self.vm.heap.str(s)));
            return Ok(atom.is_some_and(|a| self.vm.has_property(o, a)));
        }
        self.with_roots(|cx| {
            let key = cx.to_property_key(k)?;
            cx.root_atom(key);
            let mut cur = Some(o);
            while let Some(obj) = cur {
                cx.vm.tick()?;
                let mark = cx.root_mark();
                cx.root(JsValue::from_obj(obj));
                if let Some(d) = cx.mop_get_own_prop(obj, key)? { return Ok(d.enumerable == Some(true)); }
                cur = cx.mop_get_proto(obj)?;
                cx.root_reset(mark);
            }
            Ok(false)
        })
    }

    /// A sloppy function with simple parameters maps each index below the
    /// parameter count to its parameter's cell; `unmapped` copies only.
    pub(super) fn build_arguments(&mut self, unmapped: bool) -> JsValue {
        let idx = self.vm.frames.len() - 1;
        build_frame_arguments(self.vm, idx, unmapped, unmapped)
    }
}

pub(crate) fn build_frame_arguments(vm: &mut Vm, frame_idx: usize, unmapped: bool, strict_callee: bool) -> JsValue {
    let (args, callee, base, func) = {
        let frame = &vm.frames[frame_idx];
        (vm.frame_args(frame).to_vec(), Some(frame.closure), frame.base as usize, frame.func)
    };
    let mut map = Vec::new();
    if !unmapped {
        let code = vm.heap.func(func).clone();
        let limit = args.len().min(code.param_count as usize);
        map = vec![None; limit];
        for &pi in &code.mapped_params {
            if (pi as usize) < limit {
                map[pi as usize] = Some(vm.capture_upvalue(base + pi as usize));
            }
        }
        vm.heap.note_alloc(map.len() * std::mem::size_of::<Option<UpvalueId>>());
    }
    let obj = vm.alloc_object(Some(vm.realm.object_proto), ObjectKind::Arguments { map });
    for (i, v) in args.iter().enumerate() {
        if let Some(key) = Atom::from_index(i as u32) {
            vm.define_value(obj, key, *v, PropFlags::DEFAULT);
        }
    }
    vm.define_value(obj, Atom::LENGTH, JsValue::number(args.len() as f64), PropFlags::HIDDEN);
    vm.define_value(obj, Atom::SYM_ITERATOR, JsValue::from_obj(vm.realm.array_values), PropFlags::HIDDEN);
    if strict_callee {
        let tte = Some(vm.realm.throw_type_error);
        vm.define_own(obj, Atom::CALLEE, SlotValue::Accessor { get: tte, set: tte }, PropFlags(PropFlags::ACCESSOR));
    } else if let Some(callee) = callee {
        vm.define_value(obj, Atom::CALLEE, JsValue::from_obj(callee), PropFlags::HIDDEN);
    }
    JsValue::from_obj(obj)
}

impl Vm {
    /// An anonymous function or class: its own `name` is the empty string
    /// (a class with a static `name` member keeps it).
    pub(super) fn has_empty_name(&mut self, f: ObjId) -> bool {
        match self.get_own(f, Atom::NAME) {
            Some((SlotValue::Data(v), _)) => v.as_str_id().is_some_and(|s| self.heap.str_entry(s).is_empty()),
            None => true,
            _ => false,
        }
    }

    pub(super) fn upvalue_value(&self, index: u16) -> JsValue {
        match self.heap.upvalue(self.upvalue_id(index)) {
            Upvalue::Closed(v) => v,
            Upvalue::Open(slot) => self.stack[slot],
        }
    }
}

impl Vm {
    fn append_dense_literal(&mut self, arr: ObjId, val: JsValue) -> bool {
        if let ObjectKind::Array { elements, len, .. } = &mut self.heap.obj_mut(arr).kind {
            if let Some(next) = len.checked_add(1) {
                elements.push(val);
                *len = next;
                return true;
            }
        }
        false
    }

    pub(crate) fn push_literal_item(&mut self, arr: ObjId, val: JsValue) -> JsResult<()> {
        self.check_alloc(8)?;
        if !self.append_dense_literal(arr, val) {
            return Err(self.range_error("Invalid array length"));
        }
        self.heap.note_alloc(8);
        Ok(())
    }
}

impl JsContext<'_> {
    pub(super) fn copy_data_props(&mut self, count: usize) -> JsResult<()> {
        let at = self.vm.stack.len() - count - 2;
        let target = self.vm.stack[at].as_obj().unwrap();
        let source = self.vm.stack[at + 1];
        if !source.is_nullish() {
            let mark = self.root_mark();
            let result = (|| {
                let o = self.to_object(source)?;
                self.root(JsValue::from_obj(o));
                let keys = self.mop_own_keys(o)?;
                self.root_atoms(&keys);
                for k in keys {
                    self.vm.tick()?;
                    if self.vm.stack[at + 2..].iter().any(|v| v.as_private_key() == Some(k)) {
                        continue;
                    }
                    if self.mop_get_own_prop(o, k)?.is_some_and(|d| d.enumerable == Some(true)) {
                        let value = self.get_prop(o, k, source)?;
                        self.vm.define_value(target, k, value, PropFlags::DEFAULT);
                    }
                }
                Ok(())
            })();
            self.root_reset(mark);
            result?;
        }
        self.vm.stack.truncate(at + 1);
        Ok(())
    }
}

impl JsContext<'_> {
    pub(super) fn private_property(&mut self, op: Op) -> JsResult<()> {
        let n = self.vm.stack.len();
        let base = n - if matches!(op, Op::GetPrivate) { 2 } else { 3 };
        let receiver = self.vm.stack[base];
        let id = receiver.as_obj().ok_or_else(|| self.vm.type_error("Private member receiver must be an object"))?;
        let key = self.vm.stack[base + 1].as_private_key().unwrap();
        let existing = self.vm.get_own(id, key);
        let value = self.vm.stack[n - 1];
        let result = match op {
            Op::GetPrivate | Op::SetPrivate => {
                let (slot, flags) =
                    existing.ok_or_else(|| self.vm.type_error("Receiver does not have this private member"))?;
                match (op, slot) {
                    (Op::GetPrivate, SlotValue::Data(v)) => v,
                    (Op::GetPrivate, SlotValue::Accessor { get: Some(f), .. }) => {
                        self.call(JsValue::from_obj(f), receiver, &[])?
                    }
                    (Op::SetPrivate, SlotValue::Data(_)) if flags.writable() => {
                        self.vm.define_value(id, key, value, flags);
                        value
                    }
                    (Op::SetPrivate, SlotValue::Accessor { set: Some(f), .. }) => {
                        self.call(JsValue::from_obj(f), receiver, &[value])?;
                        value
                    }
                    _ => return Err(self.vm.type_error("Private member does not support this access")),
                }
            }
            Op::DefineField(named) => {
                if named {
                    if let Some(fid) = value.as_obj().filter(|&f| self.vm.has_empty_name(f)) {
                        set_function_name(self.vm, fid, key, None);
                    }
                }
                let desc = crate::builtins::object::PropDesc::data(value);
                if !self.mop_define_own_prop(id, key, desc)? { return Err(self.vm.type_error("Cannot define class field")); }
                receiver
            }
            _ => {
                let accessor = matches!(op, Op::DefinePrivateAccessor(1 | 2));
                let completing_accessor = accessor
                    && ((op == Op::DefinePrivateAccessor(1)
                        && matches!(existing, Some((SlotValue::Accessor { get: None, .. }, _))))
                        || (op == Op::DefinePrivateAccessor(2)
                            && matches!(existing, Some((SlotValue::Accessor { set: None, .. }, _)))));
                if !completing_accessor && !self.mop_is_extensible(id)? {
                    return Err(self.vm.type_error("Cannot add private member to non-extensible object"));
                }
                let existing = self.vm.get_own(id, key);
                if existing.is_some() && !completing_accessor {
                    return Err(self.vm.type_error("Private member already initialized"));
                }
                if accessor {
                    self.vm.define_accessor(
                        id,
                        key,
                        value.as_obj().unwrap(),
                        op == Op::DefinePrivateAccessor(1),
                        PropFlags::NONE,
                    );
                } else {
                    self.vm.define_value(
                        id,
                        key,
                        value,
                        if op == Op::DefinePrivate { PropFlags(PropFlags::WRITABLE) } else { PropFlags::NONE },
                    );
                }
                receiver
            }
        };
        self.vm.stack.truncate(base);
        self.vm.stack.push(result);
        Ok(())
    }
}

/// SetFunctionName (ECMA-262 §10.2.9): a symbol key names the function
/// `[description]` (or `""`), and accessors take a `get `/`set ` prefix.
pub(crate) fn set_function_name(vm: &mut Vm, func_obj: ObjId, key: Atom, prefix: Option<&str>) {
    let base = if vm.atoms.is_symbol(key) {
        match vm.atoms.symbol_description(key) {
            Some(d) => format!("[{d}]"),
            None => String::new(),
        }
    } else {
        vm.atoms.to_rc(key).to_string()
    };
    let full = match prefix {
        Some(p) => format!("{p} {base}"),
        None => base,
    };
    let name = vm.new_string(&full);
    vm.define_value(func_obj, Atom::NAME, name, PropFlags(PropFlags::CONFIGURABLE));
}

fn decor_add_initializer(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let f = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    if !cx.vm.is_callable(f) {
        return Err(cx.vm.type_error("Decorator initializer must be a function"));
    }
    if let Some(arr) = this.as_obj() {
        cx.vm.push_literal_item(arr, f)?;
    }
    Ok(JsValue::UNDEFINED)
}

impl JsContext<'_> {
    pub(super) fn apply_decorator(&mut self, flags: u8) -> JsResult<()> {
        let n = self.vm.stack.len();
        let base = n - 4;
        let (target_val, dec, raw_name, init_arr) =
            (self.vm.stack[base], self.vm.stack[base + 1], self.vm.stack[base + 2], self.vm.stack[base + 3]);
        if !self.vm.is_callable(dec) {
            return Err(self.vm.type_error("Decorator must be a function"));
        }
        let kind_code = flags & 7;
        let is_static = (flags & 8) != 0;
        let is_private = (flags & 16) != 0;
        let kind_str = match kind_code {
            0 => "class",
            1 => "method",
            2 => "getter",
            3 => "setter",
            4 => "field",
            _ => "accessor",
        };
        let mark = self.root_mark();
        let res = (|| {
            let name_val = match raw_name.as_private_key() {
                Some(a) => self.vm.atom_to_value(a),
                None => raw_name,
            };
            self.root(name_val);
            let ctx = self.vm.new_object();
            self.root(JsValue::from_obj(ctx));
            let kv = self.vm.new_string(kind_str);
            let k_kind = self.vm.atoms.intern("kind");
            self.vm.define_value(ctx, k_kind, kv, PropFlags::DEFAULT);
            self.vm.define_value(ctx, Atom::NAME, name_val, PropFlags::DEFAULT);
            if kind_code != 0 {
                self.vm.define_value(ctx, Atom::STATIC, JsValue::from_bool(is_static), PropFlags::DEFAULT);
                let k_priv = self.vm.atoms.intern("private");
                self.vm.define_value(ctx, k_priv, JsValue::from_bool(is_private), PropFlags::DEFAULT);
            }
            let add_fn = self.vm.new_native_fn("addInitializer", 1, decor_add_initializer, false);
            let bound = self.vm.alloc_object(
                Some(self.vm.realm.function_proto),
                ObjectKind::BoundFn { target: add_fn, bound_this: init_arr, bound_args: Vec::new() },
            );
            let k_add = self.vm.atoms.intern("addInitializer");
            self.vm.define_value(ctx, k_add, JsValue::from_obj(bound), PropFlags::DEFAULT);
            let arg0 = if kind_code == 4 { JsValue::UNDEFINED } else { target_val };
            let ret = self.call(dec, JsValue::UNDEFINED, &[arg0, JsValue::from_obj(ctx)])?;
            self.root(ret);
            let out = match kind_code {
                0 => {
                    if ret.is_undefined() {
                        target_val
                    } else if self.is_constructor(ret) {
                        ret
                    } else {
                        return Err(self.vm.type_error("Class decorator must return a constructor or undefined"));
                    }
                }
                1..=3 => {
                    if ret.is_undefined() {
                        target_val
                    } else if self.vm.is_callable(ret) {
                        ret
                    } else {
                        return Err(self.vm.type_error("Method decorator must return a function or undefined"));
                    }
                }
                4 => {
                    if !ret.is_undefined() {
                        if !self.vm.is_callable(ret) {
                            return Err(self.vm.type_error("Field decorator must return a function or undefined"));
                        }
                        if let Some(arr) = target_val.as_obj() {
                            self.vm.push_literal_item(arr, ret)?;
                        }
                    }
                    target_val
                }
                _ => {
                    if !ret.is_undefined() {
                        if !ret.is_object() {
                            return Err(self.vm.type_error("Accessor decorator must return an object or undefined"));
                        }
                        let g = self.get_v(ret, Atom::GET)?;
                        if !g.is_undefined() {
                            if !self.vm.is_callable(g) {
                                return Err(self.vm.type_error("Accessor decorator get must be a function"));
                            }
                            if let Some(t) = target_val.as_obj() {
                                self.vm.define_value(t, Atom::GET, g, PropFlags::DEFAULT);
                            }
                        }
                        let s = self.get_v(ret, Atom::SET)?;
                        if !s.is_undefined() {
                            if !self.vm.is_callable(s) {
                                return Err(self.vm.type_error("Accessor decorator set must be a function"));
                            }
                            if let Some(t) = target_val.as_obj() {
                                self.vm.define_value(t, Atom::SET, s, PropFlags::DEFAULT);
                            }
                        }
                        let k_init = self.vm.atoms.intern("init");
                        let init = self.get_v(ret, k_init)?;
                        if !init.is_undefined() {
                            if !self.vm.is_callable(init) {
                                return Err(self.vm.type_error("Accessor decorator init must be a function"));
                            }
                            if let Some(arr) = init_arr.as_obj() {
                                self.vm.push_literal_item(arr, init)?;
                            }
                        }
                    }
                    target_val
                }
            };
            Ok(out)
        })();
        self.root_reset(mark);
        let out = res?;
        self.vm.stack.truncate(base);
        self.vm.stack.push(out);
        Ok(())
    }

    pub(super) fn run_decor_initializers(&mut self) -> JsResult<()> {
        let n = self.vm.stack.len();
        let base = n - 3;
        let mut val = self.vm.stack[base];
        let this_val = self.vm.stack[base + 1];
        let arr = self.vm.stack[base + 2];
        let fns = arr.as_obj().and_then(|o| self.vm.dense_elements(o)).cloned().unwrap_or_default();
        let mark = self.root_mark();
        self.root(this_val);
        for &f in &fns {
            self.root(f);
        }
        let res = (|| {
            for f in fns {
                val = self.call(f, this_val, &[val])?;
                self.root(val);
            }
            Ok(val)
        })();
        self.root_reset(mark);
        let val = res?;
        self.vm.stack.truncate(base);
        self.vm.stack.push(val);
        Ok(())
    }
}
