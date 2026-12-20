use super::*;

pub(super) const TDZ_MESSAGE: &str = "Cannot access a lexical variable before initialization";
pub(super) const THIS_MESSAGE: &str =
    "Must call super constructor in derived class before accessing 'this' or returning from derived constructor";

#[inline]
pub(crate) fn int_binop(op: Opcode, x: i32, y: i32) -> Option<JsValue> {
    if op == Opcode::UShr {
        return Some(JsValue::number(((x as u32) >> (y as u32 & 31)) as f64));
    }
    int_result(op, x, y).map(JsValue::from_i32)
}

#[inline(always)]
pub(super) fn int_result(op: Opcode, x: i32, y: i32) -> Option<i32> {
    let v = match op {
        Opcode::Add => x.checked_add(y)?,
        Opcode::Sub => x.checked_sub(y)?,
        Opcode::Mul => {
            let r = x.checked_mul(y)?;
            if r == 0 && (x | y) < 0 {
                return None; // -0
            }
            r
        }
        Opcode::Rem => {
            if y <= 0 || x < 0 {
                return None;
            }
            x % y
        }
        Opcode::BitAnd => x & y,
        Opcode::BitOr => x | y,
        Opcode::BitXor => x ^ y,
        Opcode::Shl => x.wrapping_shl(y as u32 & 31),
        Opcode::Shr => x >> (y as u32 & 31),
        _ => return None,
    };
    Some(v)
}

#[inline]
pub(super) fn float_binop(op: Opcode, x: f64, y: f64) -> JsValue {
    let int = |f: fn(i32, i32) -> i32| JsValue::from_i32(f(f64_to_int32(x), f64_to_int32(y)));
    match op {
        Opcode::Add => JsValue::number(x + y),
        Opcode::Sub => JsValue::number(x - y),
        Opcode::Mul => JsValue::number(x * y),
        Opcode::Div => JsValue::number(x / y),
        Opcode::Rem => JsValue::number(x % y),
        Opcode::Pow => {
            if y.is_nan() || (x.abs() == 1.0 && y.is_infinite()) {
                JsValue::NAN
            } else {
                JsValue::number(x.powf(y))
            }
        }
        Opcode::BitAnd => int(|a, b| a & b),
        Opcode::BitOr => int(|a, b| a | b),
        Opcode::BitXor => int(|a, b| a ^ b),
        Opcode::Shl => int(|a, b| a.wrapping_shl(b as u32 & 31)),
        Opcode::Shr => int(|a, b| a >> (b as u32 & 31)),
        _ => JsValue::number(((f64_to_int32(x) as u32) >> (f64_to_int32(y) as u32 & 31)) as f64),
    }
}

impl JsContext<'_> {
    pub(super) fn is_strict(&self) -> bool {
        self.vm.frames.last().is_some_and(|f| {
            let code = self.vm.heap.func(f.func);
            code.strict()
                || (!code.strict_ranges().is_empty() && {
                    let pc = f.pc.saturating_sub(1);
                    code.strict_ranges().iter().any(|&(lo, hi)| pc >= lo && pc < hi)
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

    /// `a op b` for an arithmetic or bitwise `op`. These value helpers serve
    /// both the stack and the register interpreter; the caller keeps the
    /// operands rooted (in stack slots or registers) while conversions run.
    #[inline(always)]
    pub(super) fn binary_vals(&mut self, op: Opcode, a: JsValue, b: JsValue) -> JsResult<JsValue> {
        let fast = match (a.as_int(), b.as_int()) {
            (Some(x), Some(y)) => int_binop(op, x, y),
            _ => None,
        };
        Ok(match fast {
            Some(r) => r,
            None if op == Opcode::Add => self.add_slow(a, b)?,
            None => match (a.as_number(), b.as_number()) {
                (Some(x), Some(y)) => float_binop(op, x, y),
                _ => self.binary_slow(op, a, b)?,
            },
        })
    }

    /// `a op b` for `Lt`, `Le`, `Gt` or `Ge`, converting the operands left first.
    #[inline(always)]
    pub(super) fn compare_vals(&mut self, op: Opcode, a: JsValue, b: JsValue) -> JsResult<bool> {
        if let (Some(x), Some(y)) = (a.as_int(), b.as_int()) {
            return Ok(match op {
                Opcode::Lt => x < y,
                Opcode::Le => x <= y,
                Opcode::Gt => x > y,
                _ => x >= y,
            });
        }
        Ok(match op {
            Opcode::Lt => self.less_than(a, b, true)? == Some(true),
            Opcode::Gt => self.less_than(b, a, false)? == Some(true),
            Opcode::Le => self.less_than(b, a, false)? == Some(false),
            _ => self.less_than(a, b, true)? == Some(false),
        })
    }

    /// `a op b` for `StrictEq`, `StrictNeq`, `Eq` or `Neq`.
    #[inline(always)]
    pub(super) fn equality_vals(&mut self, op: Opcode, a: JsValue, b: JsValue) -> JsResult<bool> {
        Ok(match op {
            Opcode::StrictEq => self.vm.strict_equals(a, b),
            Opcode::StrictNeq => !self.vm.strict_equals(a, b),
            Opcode::Eq => self.loose_equals(a, b)?,
            _ => !self.loose_equals(a, b)?,
        })
    }

    /// `obj[key]`
    #[inline(always)]
    pub(super) fn get_elem_val(&mut self, obj: JsValue, key: JsValue) -> JsResult<JsValue> {
        if let (Some(o), Some(i)) = (obj.as_obj(), key.as_int()) {
            if let Some(v) = self.vm.heap.array(o).and_then(|a| a.elements.get(i as usize).copied()).filter(|v| i >= 0 && !v.is_hole()) {
                return Ok(v);
            }
        }
        if obj.is_nullish() {
            return Err(self.nullish_base_error(obj, key, "read", "reading"));
        }
        match self.property_key_for(obj.as_obj().or_else(|| self.vm.proto_of_primitive(obj)).unwrap(), key, false)? {
            Some(atom) => self.get_v(obj, atom),
            None => Ok(JsValue::UNDEFINED),
        }
    }

    /// `obj[key] = val`
    #[inline(always)]
    pub(super) fn set_elem_val(&mut self, obj: JsValue, key: JsValue, val: JsValue) -> JsResult<()> {
        if let (Some(o), Some(i)) = (obj.as_obj(), key.as_int()) {
            if let Some(a) = self.vm.heap.array_mut_for_value(o, val) {
                if let Some(slot) = a.elements.get_mut(i as usize).filter(|slot| !slot.is_hole()) {
                    *slot = val;
                    return Ok(());
                }
            }
        }
        if obj.is_nullish() {
            return Err(self.nullish_base_error(obj, key, "set", "setting"));
        }
        let atom = self.to_property_key(key)?;
        self.put(obj, atom, val)
    }

    /// `delete obj[key]`
    pub(super) fn delete_elem_val(&mut self, obj: JsValue, key: JsValue) -> JsResult<bool> {
        if obj.is_nullish() {
            return Err(self.vm.type_error("Cannot convert undefined or null to object"));
        }
        let atom = match obj.as_obj() {
            Some(o) => self.property_key_for(o, key, true)?,
            None => self.lookup_property_key(key)?,
        };
        match atom {
            Some(atom) => self.delete(obj, atom),
            None => Ok(true),
        }
    }

    /// `ToPropertyKey(key)` once for both halves of `obj[key] op= v` or
    /// `obj[key]++`, after checking that `obj` is not null or undefined.
    pub(super) fn to_elem_key_val(&mut self, obj: JsValue, key: JsValue) -> JsResult<JsValue> {
        if obj.is_nullish() {
            return Err(self.nullish_base_error(obj, key, "read", "reading"));
        }
        Ok(JsValue::private_key(self.to_property_key(key)?))
    }

    /// `key in obj`
    pub(super) fn in_val(&mut self, key: JsValue, obj: JsValue) -> JsResult<bool> {
        let Some(o) = obj.as_obj() else {
            return Err(self.vm.type_error("Cannot use 'in' operator to search for a key in a non-object"));
        };
        match self.property_key_for(o, key, false)? {
            Some(atom) => self.mop_has(o, atom),
            None => Ok(false),
        }
    }

    /// `null[key]` / `undefined[key]`: RequireObjectCoercible(base) throws
    /// before ToPropertyKey(key) runs, so only a primitive key (whose
    /// conversion has no side effects) is named in the message.
    pub(super) fn nullish_base_error(&mut self, obj: JsValue, key: JsValue, verb: &str, ing: &str) -> JsException {
        // Names the key without interning it: an error path adds no atom.
        let name: Option<Rc<str>> = if let Some(a) = key.as_private_key() {
            (!self.vm.atoms.is_symbol(a)).then(|| self.vm.atoms.to_rc(a))
        } else if let Some(s) = key.as_str_id() {
            Some(self.vm.heap.str_rc(s))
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
        vm.heap.set_closure_home(ctor, Some(proto));
        if has_super {
            vm.stack.remove_range(len - 2..len - 1);
        }
        vm.stack.push(JsValue::from_obj(proto));
        Ok(())
    }

    /// Defines method `f` (`kind` from `method_kind`) of `target`, or an
    /// accessor; a class's `static ["prototype"]` member meets the
    /// constructor's read-only `prototype` and throws. The caller keeps
    /// `f` rooted until it is defined.
    pub(super) fn define_method(&mut self, target: JsValue, key: Atom, f: JsValue, kind: u8) -> JsResult<()> {
        use crate::reg_bytecode::method_kind;
        let vm = &mut *self.vm;
        let target = target.as_obj().expect("method target");
        let fid = f.as_obj().expect("method closure");
        vm.heap.set_closure_home(fid, Some(target));
        let enumerable = kind >= method_kind::ENUMERABLE;
        let kind = kind % method_kind::ENUMERABLE;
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
        if !ok? {
            let name = self.vm.atoms.to_rc(key);
            return Err(self.vm.type_error(&format!("Cannot redefine property: {name}")));
        }
        Ok(())
    }

    pub(super) fn super_base(&mut self) -> JsResult<Option<ObjId>> {
        let closure = self.vm.frames.last().expect("frame").closure;
        let home = self.vm.heap.closure_home(closure);
        match home {
            Some(h) => self.mop_get_proto(h),
            None => Err(self.vm.throw_error(ErrorKind::SyntaxError, "'super' keyword unexpected here")),
        }
    }

    /// `super(...)` on the stack as `[parent new.target a0 .. an-1]`; as `invoke`.
    pub(super) fn super_construct(&mut self, argc: usize) -> JsResult<bool> {
        let start = self.vm.stack.len() - argc - 2;
        if !self.is_constructor(self.vm.stack[start]) {
            return Err(self.vm.type_error("Super constructor is not a constructor"));
        }
        self.invoke(argc, Some(self.vm.stack[start + 1]))
    }

    /// Snapshot the enumerable names as GC-traced keys. Only surviving
    /// entries need strings, and the loop may exit after its first key.
    pub(super) fn for_in_keys(&mut self, v: JsValue) -> JsResult<JsValue> {
        self.with_temp_roots(|cx| {
            let arr = cx.vm.new_array(Vec::new());
            cx.root(JsValue::from_obj(arr));
            if !v.is_nullish() {
                let first = cx.to_object(v)?;
                let mut cur = Some(first);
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
                                cx.vm.push_literal_item(arr, JsValue::private_key(key))?;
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

    pub(super) fn for_in_present(&mut self, o: ObjId, key: Atom) -> JsResult<bool> {
        if let Some(present) = self.vm.plain_for_in_present(o, key) { return Ok(present); }
        self.with_temp_roots(|cx| {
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
    let (mut args, callee, base, func) = {
        let frame = &vm.frames[frame_idx];
        (vm.frame_args(frame).to_vec(), Some(frame.closure), frame.base as usize, frame.func)
    };
    let mut map = Vec::new();
    if !unmapped {
        let code = vm.heap.func(func).clone();
        let limit = args.len().min(code.param_count as usize);
        map = vec![None; limit];
        for &pi in code.mapped_params() {
            if (pi as usize) < limit {
                map[pi as usize] = Some(vm.capture_upvalue(base + pi as usize));
                // Defining the element below writes the parameter too.
                args[pi as usize] = vm.stack[base + pi as usize];
            }
        }
        vm.heap.note_alloc(map.len() * std::mem::size_of::<Option<UpvalueId>>());
    }
    let obj = vm.alloc_object(Some(vm.realm.object_proto), ObjectKind::Arguments(Box::new(map)));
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
    pub(super) fn define_computed_prop(&mut self, target: usize, field: usize, infer_name: bool) {
        let obj = self.stack[target].as_obj().expect("literal object");
        let key = self.stack[field].as_private_key().expect("property key");
        let val = self.stack[field + 1];
        if infer_name {
            if let Some(fid) = val.as_obj().filter(|&f| self.has_empty_name(f)) {
                set_function_name(self, fid, key, None);
            }
        }
        self.define_value(obj, key, val, PropFlags::DEFAULT);
    }

    /// Spreading ordinary inline data into a fresh literal can reuse its
    /// immutable layout. No property lookup or getter can observe the copy.
    pub fn plain_spread(&mut self, target: JsValue, source: JsValue, excluded: u32, fuel: &mut u64) -> bool {
        if source.is_nullish() { return true; }
        let (Some(dst), Some(src)) = (target.as_obj(), source.as_obj()) else { return false };
        let src = self.heap.obj(src);
        if !matches!(src.kind, ObjectKind::Ordinary) { return false; }
        let shape = src.shape();
        let layout = self.heap.shapes.get(shape);
        let count = layout.props.len();
        if count == 0 { return true; }
        let obj = self.heap.obj(dst);
        if excluded != 0 || count > src.inline_slots.len() || layout.is_dictionary || !matches!(obj.kind, ObjectKind::Ordinary)
            || obj.is_proto() || !obj.extensible() || obj.shape() != ShapeTable::ROOT
            || *fuel < count as u64 || self.atoms.unbilled_bytes != 0 || self.tick_heap_exceeded()
            || layout.props.iter().any(|p| p.flags != PropFlags::DEFAULT || self.atoms.is_private(p.atom))
        {
            return false;
        }
        let values = src.inline_slots;
        *fuel -= count as u64;
        let obj = self.heap.obj_mut(dst);
        obj.set_shape(shape);
        obj.inline_slots[..count].copy_from_slice(&values[..count]);
        true
    }

    /// With no indexed keys and no enumerable prototype properties,
    /// for-in needs neither sorting nor a set of shadowed names.
    fn own_enumeration(&self, obj: ObjId) -> Option<(ShapeId, usize)> {
        let o = self.heap.obj(obj);
        if !matches!(o.kind, ObjectKind::Ordinary) { return None; }
        let shape = o.shape();
        if self.heap.shapes.get(shape).props.iter().any(|p| self.atoms.is_private(p.atom) || self.atoms.array_index(p.atom).is_some()) {
            return None;
        }
        let Some(proto) = o.proto() else { return Some((shape, 0)) };
        let p = self.heap.obj(proto);
        if !matches!(p.kind, ObjectKind::Ordinary) || p.proto().is_some() { return None; }
        let props = &self.heap.shapes.get(p.shape()).props;
        if props.iter().any(|p| p.flags.enumerable() || self.atoms.is_private(p.atom)) { return None; }
        Some((shape, 1 + props.len()))
    }

    /// Shape order is property order here. Charge hidden properties and
    /// the unenumerated prototype too. Near a limit, use individual ticks.
    pub fn plain_for_in_keys(&mut self, obj: JsValue, fuel: &mut u64) -> Option<JsValue> {
        let (shape, inherited) = self.own_enumeration(obj.as_obj()?)?;
        let props = &self.heap.shapes.get(shape).props;
        let ticks = 1 + props.len() as u64 + inherited as u64;
        let bytes = crate::gc::OBJECT_BYTES + crate::object_data::ARRAY_DATA_BYTES + props.len() * size_of::<JsValue>();
        if ticks > *fuel || self.atoms.unbilled_bytes != 0
            || self.heap.total_allocated_bytes().saturating_add(bytes) > self.budget.max_heap_bytes
        { return None; }
        let mut keys = Vec::with_capacity(props.len());
        for prop in props.iter() {
            if prop.flags.enumerable() && !self.atoms.is_symbol(prop.atom) {
                keys.push(JsValue::private_key(prop.atom));
            }
        }
        *fuel -= ticks;
        Some(JsValue::from_obj(self.new_array(keys)))
    }

    fn plain_for_in_present(&self, obj: ObjId, key: Atom) -> Option<bool> {
        if self.has_proxy_in_chain(obj) { return None; }
        Some(self.has_property(obj, key))
    }

    /// Advance one surviving key or report exhaustion with undefined.
    /// Deleted keys, coercions and traps restart with the original index
    /// and fuel so that each candidate still pays exactly one tick.
    pub fn plain_for_in_next(&mut self, obj: JsValue, keys: JsValue, index: JsValue, fuel: &mut u64) -> Option<JsValue> {
        let obj = obj.as_obj()?;
        let i = index.as_int()?;
        if !(0..i32::MAX).contains(&i) || *fuel == 0 || self.atoms.unbilled_bytes != 0 || self.tick_heap_exceeded() {
            return None;
        }
        let keys = self.dense_elements(keys.as_obj()?)?;
        let value = match keys.get(i as usize).copied() {
            None => JsValue::UNDEFINED,
            Some(k) => {
                let atom = k.as_private_key()?;
                if !self.plain_for_in_present(obj, atom)? { return None; }
                self.atom_to_value(atom)
            }
        };
        *fuel -= 1;
        Some(value)
    }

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
        if let Some(a) = self.heap.array_mut_for_value(arr, val) {
            if let Some(next) = a.len.checked_add(1) {
                a.elements.push(val);
                a.len = next;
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
    /// Copies the own enumerable properties of `source` but `excluded` to
    /// `target` (object rest); the caller keeps the operands rooted.
    pub(super) fn copy_data_props(&mut self, target: JsValue, source: JsValue, excluded: &[Atom]) -> JsResult<()> {
        let target = target.as_obj().unwrap();
        if !source.is_nullish() {
            self.with_temp_roots(|cx| {
                let o = cx.to_object(source)?;
                cx.root(JsValue::from_obj(o));
                let keys = cx.mop_own_keys(o)?;
                cx.root_atoms(&keys);
                for k in keys {
                    cx.vm.tick()?;
                    if excluded.contains(&k) {
                        continue;
                    }
                    if cx.mop_get_own_prop(o, k)?.is_some_and(|d| d.enumerable == Some(true)) {
                        let value = cx.get_prop(o, k, source)?;
                        cx.vm.define_value(target, k, value, PropFlags::DEFAULT);
                    }
                }
                Ok(())
            })?;
        }
        Ok(())
    }
}

impl JsContext<'_> {
    /// `PrivateOp` `sub` on `receiver[key]` with `value` (unused by a
    /// read); the caller keeps the three rooted in registers.
    pub(super) fn private_op(&mut self, sub: u8, receiver: JsValue, key: JsValue, value: JsValue) -> JsResult<JsValue> {
        use crate::reg_bytecode::private_op as p;
        if sub == p::HAS {
            let obj = receiver.as_obj().ok_or_else(|| self.vm.type_error("Private brand check needs an object"))?;
            let key = key.as_private_key().unwrap();
            return Ok(JsValue::from_bool(self.vm.own_flags(obj, key).is_some()));
        }
        let id = receiver.as_obj().ok_or_else(|| self.vm.type_error("Private member receiver must be an object"))?;
        let key = key.as_private_key().unwrap();
        let existing = self.vm.get_own(id, key);
        Ok(match sub {
            p::GET | p::SET => {
                let (slot, flags) =
                    existing.ok_or_else(|| self.vm.type_error("Receiver does not have this private member"))?;
                match (sub, slot) {
                    (p::GET, SlotValue::Data(v)) => v,
                    (p::GET, SlotValue::Accessor { get: Some(f), .. }) => self.call(JsValue::from_obj(f), receiver, &[])?,
                    (p::SET, SlotValue::Data(_)) if flags.writable() => {
                        self.vm.define_value(id, key, value, flags);
                        value
                    }
                    (p::SET, SlotValue::Accessor { set: Some(f), .. }) => {
                        self.call(JsValue::from_obj(f), receiver, &[value])?;
                        value
                    }
                    _ => return Err(self.vm.type_error("Private member does not support this access")),
                }
            }
            p::DEFINE_PUBLIC | p::DEFINE_PUBLIC_NAMED => {
                if sub == p::DEFINE_PUBLIC_NAMED {
                    if let Some(fid) = value.as_obj().filter(|&f| self.vm.has_empty_name(f)) {
                        set_function_name(self.vm, fid, key, None);
                    }
                }
                let desc = crate::builtins::object::PropDesc::data(value);
                if !self.mop_define_own_prop(id, key, desc)? { return Err(self.vm.type_error("Cannot define class field")); }
                receiver
            }
            _ => {
                let (getter, setter) = (sub == p::DEFINE_GETTER, sub == p::DEFINE_SETTER);
                let completing_accessor = (getter && matches!(existing, Some((SlotValue::Accessor { get: None, .. }, _))))
                    || (setter && matches!(existing, Some((SlotValue::Accessor { set: None, .. }, _))));
                if !completing_accessor && !self.mop_is_extensible(id)? {
                    return Err(self.vm.type_error("Cannot add private member to non-extensible object"));
                }
                let existing = self.vm.get_own(id, key);
                if existing.is_some() && !completing_accessor {
                    return Err(self.vm.type_error("Private member already initialized"));
                }
                if getter || setter {
                    self.vm.define_accessor(id, key, value.as_obj().unwrap(), getter, PropFlags::NONE);
                } else {
                    let flags = if sub == p::DEFINE_FIELD { PropFlags(PropFlags::WRITABLE) } else { PropFlags::NONE };
                    self.vm.define_value(id, key, value, flags);
                }
                receiver
            }
        })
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
        let out = self.with_temp_roots(|cx| {
            let name_val = match raw_name.as_private_key() {
                Some(a) => cx.vm.atom_to_value(a),
                None => raw_name,
            };
            cx.root(name_val);
            let ctx = cx.vm.new_object();
            cx.root(JsValue::from_obj(ctx));
            let kv = cx.vm.new_string(kind_str);
            let k_kind = cx.vm.atoms.intern("kind");
            cx.vm.define_value(ctx, k_kind, kv, PropFlags::DEFAULT);
            cx.vm.define_value(ctx, Atom::NAME, name_val, PropFlags::DEFAULT);
            if kind_code != 0 {
                cx.vm.define_value(ctx, Atom::STATIC, JsValue::from_bool(is_static), PropFlags::DEFAULT);
                let k_priv = cx.vm.atoms.intern("private");
                cx.vm.define_value(ctx, k_priv, JsValue::from_bool(is_private), PropFlags::DEFAULT);
            }
            let add_fn = cx.vm.new_native_fn("addInitializer", 1, decor_add_initializer, false);
            let bound = cx.vm.alloc_object(
                Some(cx.vm.realm.function_proto),
                ObjectKind::new_bound_fn(add_fn, init_arr, Vec::new()),
            );
            let k_add = cx.vm.atoms.intern("addInitializer");
            cx.vm.define_value(ctx, k_add, JsValue::from_obj(bound), PropFlags::DEFAULT);
            let arg0 = if kind_code == 4 { JsValue::UNDEFINED } else { target_val };
            let ret = cx.call(dec, JsValue::UNDEFINED, &[arg0, JsValue::from_obj(ctx)])?;
            cx.root(ret);
            if ret.is_undefined() {
                return Ok(target_val);
            }
            match kind_code {
                0 if !cx.is_constructor(ret) => {
                    Err(cx.vm.type_error("Class decorator must return a constructor or undefined"))
                }
                1..=3 if !cx.vm.is_callable(ret) => {
                    Err(cx.vm.type_error("Method decorator must return a function or undefined"))
                }
                0..=3 => Ok(ret),
                4 => {
                    if !cx.vm.is_callable(ret) {
                        return Err(cx.vm.type_error("Field decorator must return a function or undefined"));
                    }
                    if let Some(arr) = target_val.as_obj() {
                        cx.vm.push_literal_item(arr, ret)?;
                    }
                    Ok(target_val)
                }
                _ => {
                    if !ret.is_object() {
                        return Err(cx.vm.type_error("Accessor decorator must return an object or undefined"));
                    }
                    for (key, error) in [
                        (Atom::GET, "Accessor decorator get must be a function"),
                        (Atom::SET, "Accessor decorator set must be a function"),
                    ] {
                        let method = cx.get_v(ret, key)?;
                        if method.is_undefined() {
                            continue;
                        }
                        if !cx.vm.is_callable(method) {
                            return Err(cx.vm.type_error(error));
                        }
                        if let Some(t) = target_val.as_obj() {
                            cx.vm.define_value(t, key, method, PropFlags::DEFAULT);
                        }
                    }
                    let k_init = cx.vm.atoms.intern("init");
                    let init = cx.get_v(ret, k_init)?;
                    if !init.is_undefined() {
                        if !cx.vm.is_callable(init) {
                            return Err(cx.vm.type_error("Accessor decorator init must be a function"));
                        }
                        if let Some(arr) = init_arr.as_obj() {
                            cx.vm.push_literal_item(arr, init)?;
                        }
                    }
                    Ok(target_val)
                }
            }
        })?;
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
        let val = self.with_temp_roots(|cx| {
            cx.root(this_val);
            for &f in &fns {
                cx.root(f);
            }
            for f in fns {
                val = cx.call(f, this_val, &[val])?;
                cx.root(val);
            }
            Ok(val)
        })?;
        self.vm.stack.truncate(base);
        self.vm.stack.push(val);
        Ok(())
    }
}
