//! Weak allocation sites for ordinary constructors. Only a sequence of
//! non-observable data writes may be replaced by final-shape allocations.

use super::*;
use crate::object::JsObject;
use crate::object_slots::{INLINE_SLOTS, OVERFLOW_SLOTS};
use crate::reg_bytecode::{special, Opcode as O, RegOp};

const SITES: usize = 256;
const SAMPLE_COUNT: u8 = 7;

#[derive(Clone, Copy, PartialEq)]
enum Source {
    Argument(u8),
    Constant(JsValue),
    Or(u8, JsValue),
}

impl Source {
    #[inline]
    fn value(self, vm: &Vm, args: &[JsValue]) -> JsValue {
        let arg = |i: u8| args.get(i as usize).copied().unwrap_or(JsValue::UNDEFINED);
        match self {
            Self::Argument(i) => arg(i),
            Self::Constant(v) => v,
            Self::Or(i, default) => {
                let v = arg(i);
                if vm.truthy(v) { v } else { default }
            }
        }
    }
}

struct DirectInit {
    shape: ShapeId,
    slots: [Source; INLINE_SLOTS],
}

fn constant(code: &FunctionBytecode, w: RegOp) -> Option<JsValue> {
    Some(match w.opcode() {
        O::LoadI16 => JsValue::from_i32(w.sbx() as i32),
        O::LoadConst => code.consts[w.bx() as usize],
        O::LoadSpecial => match w.b() {
            special::UNDEFINED => JsValue::UNDEFINED,
            special::NULL => JsValue::NULL,
            special::TRUE => JsValue::TRUE,
            special::FALSE => JsValue::FALSE,
            _ => return None,
        },
        _ => return None,
    })
}

fn can_initialize(vm: &Vm, proto: ObjId, key: Atom) -> bool {
    key != Atom::PROTO && vm.atoms.array_index(key).is_none() && !vm.atoms.is_private(key)
        && ic_ops::proto_chain_clear_for_add(vm, Some(proto), key)
}

impl DirectInit {
    fn recognize(vm: &mut Vm, proto: ObjId, func: FuncId) -> Option<Self> {
        let code = vm.heap.func(func);
        let (ret, mut ops) = code.ops.split_last()?;
        if ret.opcode() != O::RetUndef || ops.is_empty() { return None; }
        let mut keys = [Atom::PROTO; INLINE_SLOTS];
        let mut slots = [Source::Constant(JsValue::UNDEFINED); INLINE_SLOTS];
        let mut count = 0;
        // Narrow operands can only address these registers. Never infer a
        // value for a temporary we have not seen written.
        let mut regs: Vec<_> = (0..code.frame_size.min(256)).map(|r| {
            if r < code.param_count { Some(Source::Argument(r as u8)) }
            else { code.const_reg(r.into()).map(Source::Constant) }
        }).collect();
        while let Some((&w, rest)) = ops.split_first() {
            ops = rest;
            let a = w.a() as usize;
            match w.opcode() {
                O::Mov => regs[a] = regs[w.b() as usize],
                O::JmpTrue if w.sbx() == 1 => {
                    let (&load, rest) = ops.split_first()?;
                    let Source::Argument(arg) = regs[a]? else { return None };
                    let dst = load.a() as usize;
                    // Both arms write the same destination. The truthy
                    // arm already has the tested argument there.
                    if regs[dst] != regs[a] { return None; }
                    regs[dst] = Some(Source::Or(arg, constant(code, load)?));
                    ops = rest;
                }
                O::SetThisPropIC => {
                    let key = code.ic_atoms[w.bx() as usize];
                    if count == INLINE_SLOTS || keys[..count].contains(&key) || !can_initialize(vm, proto, key) {
                        return None;
                    }
                    keys[count] = key;
                    slots[count] = regs[a]?;
                    count += 1;
                }
                _ => regs[a] = Some(Source::Constant(constant(code, w)?)),
            }
        }
        if count == 0 { return None; }
        let mut shape = ShapeTable::ROOT;
        for &key in &keys[..count] {
            shape = vm.heap.shapes.add(shape, key, PropFlags::DEFAULT);
        }
        debug_assert!(!vm.heap.shapes.is_dictionary(shape));
        Some(Self { shape, slots })
    }

    fn object(&self, vm: &Vm, proto: ObjId, args: &[JsValue]) -> JsObject {
        let mut obj = JsObject::new(Some(proto), ObjectKind::Ordinary);
        obj.set_shape(self.shape);
        obj.inline_slots = std::array::from_fn(|i| self.slots[i].value(vm, args));
        obj
    }
}

/// `this.field = new namespace.C(constants...)`. Only the access path
/// and the literal arguments belong to this body. The inner constructor
/// is looked up afresh, through the body's own data caches, on every hit.
struct NestedInit {
    shape: ShapeId,
    path_len: usize,
    argc: u8,
    args: [JsValue; INLINE_SLOTS],
}

impl NestedInit {
    #[cold]
    #[inline(never)]
    fn recognize(vm: &mut Vm, proto: ObjId, func: FuncId) -> Option<Self> {
        let code = vm.heap.func(func);
        let [global, middle @ .., new, store, ret] = &*code.ops else { return None };
        let argc = new.c() as usize;
        if global.opcode() != O::GetGlobalIC || new.opcode() != O::Construct || new.b() != global.a()
            || argc > INLINE_SLOTS || store.opcode() != O::SetThisPropIC || store.a() != new.a()
            || ret.opcode() != O::RetUndef
        {
            return None;
        }
        let (path, loads) = middle.split_at(middle.len().checked_sub(argc + 1)?);
        let (&dup, loads) = loads.split_first()?;
        let base = global.a();
        if path.iter().any(|w| w.opcode() != O::GetPropIC || w.b() != base || w.a() != base)
            || dup.opcode() != O::Mov || dup.b() != base || dup.a() as usize != base as usize + 1
        {
            return None;
        }
        let mut args = [JsValue::UNDEFINED; INLINE_SLOTS];
        for (i, &load) in loads.iter().enumerate() {
            if load.a() as usize != base as usize + 2 + i { return None; }
            args[i] = constant(code, load)?;
        }
        let key = code.ic_atoms[store.bx() as usize];
        if !can_initialize(vm, proto, key) { return None; }
        let path_len = path.len();
        let shape = vm.heap.shapes.add(ShapeTable::ROOT, key, PropFlags::DEFAULT);
        Some(Self { shape, path_len, argc: argc as u8, args })
    }

    #[cold]
    #[inline(never)]
    fn child<'a>(&self, vm: &'a Vm, func: FuncId) -> Option<&'a Entry> {
        let ops = &vm.heap.func(func).ops;
        let mut target = vm.jit_fast_get_global(func, ops[0].bx())?;
        for op in &ops[1..1 + self.path_len] {
            target = vm.jit_fast_get_prop(func, u16::from(op.c()), target)?;
        }
        let ctor = target.as_obj()?;
        let e = vm.heap.ctor_cache.entry(ctor)?;
        (e.epoch == vm.proto_epoch && vm.fn_realm(ctor) == vm.current_realm
            && vm.ordinary_constructor_slot(ctor)?.as_obj()? == e.proto).then_some(e)
    }
}

/// A wrapper that calls `this[method].apply(this, arguments)` and ignores
/// its return. Both properties must still have their original data values.
struct ForwardApplyMethod {
    holder: ObjId,
    method_slot: u16,
    target: ObjId,
    apply_slot: u16,
    apply: ObjId,
}

impl ForwardApplyMethod {
    fn recognize(code: &FunctionBytecode) -> Option<Atom> {
        if code.param_count != 0 || !code.keeps_args() || !code.handlers().is_empty() { return None; }
        let [args, method, apply, copy, this, call, ret] = &*code.ops else { return None };
        let base = apply.a();
        (args.opcode() == O::LoadSpecial && args.b() == special::HOLE
            && method.opcode() == O::GetThisPropIC && method.a() != args.a()
            && apply.opcode() == O::GetMethodIC && apply.b() == method.a()
            && code.ic_atoms[apply.c() as usize] == Atom::APPLY
            && args.a() < base && base <= u8::MAX - 3
            && copy.opcode() == O::Mov && copy.a() == base + 3 && copy.b() == args.a()
            && this.opcode() == O::LoadSpecial && this.b() == special::THIS && this.a() == base + 2
            && call.opcode() == O::ForwardCall && call.b() == base && call.c() == args.a()
            && ret.opcode() == O::RetUndef).then(|| code.ic_atoms[method.bx() as usize])
    }

    fn resolve(vm: &Vm, proto: ObjId, method: Atom) -> Option<(Self, FuncId)> {
        let (holder, method_slot) = ic_ops::find_proto_holder(vm, Some(proto), method)?;
        let target = vm.heap.obj(holder).get_slot_raw(method_slot as usize).as_obj()?;
        let ObjectKind::Closure { func, .. } = vm.heap.obj(target).kind else { return None };
        if vm.fn_realm(target) != vm.current_realm { return None; }
        let fp = vm.heap.obj(vm.realm.function_proto);
        let shape = vm.heap.shapes.get(fp.shape());
        let apply_slot = u16::try_from(shape.find(Atom::APPLY)?).ok()?;
        if shape.is_dictionary || shape.props[apply_slot as usize].flags.accessor() { return None; }
        let value = fp.get_slot_raw(apply_slot as usize);
        if !vm.is_forwarder(value, 1) { return None; }
        let guard = Self { holder, method_slot, target, apply_slot, apply: value.as_obj()? };
        guard.valid(vm).then_some((guard, func))
    }

    #[inline]
    fn valid(&self, vm: &Vm) -> bool {
        let target = vm.heap.obj(self.target);
        let fp = vm.realm.function_proto;
        target.proto_raw == fp.0 && (target.shape() == vm.realm.fn_shape || target.shape() == vm.realm.ctor_shape)
            && vm.heap.obj(self.holder).slot_or_hole(self.method_slot as usize) == JsValue::from_obj(self.target)
            && vm.heap.obj(fp).slot_or_hole(self.apply_slot as usize) == JsValue::from_obj(self.apply)
    }
}

enum Plan {
    Direct(DirectInit, Option<ForwardApplyMethod>),
    Nested(NestedInit, Option<ForwardApplyMethod>),
    Framed { remaining: u8, overflow: u16 },
}

impl Plan {
    fn recognize(vm: &mut Vm, proto: ObjId, func: FuncId, guard: Option<ForwardApplyMethod>) -> Option<Self> {
        let code = vm.heap.func(func);
        if !code.calls_inline() || code.is_arrow() || code.uses_arguments() || !code.handlers().is_empty() {
            return None;
        }
        if code.ops.first()?.opcode() == O::GetGlobalIC {
            NestedInit::recognize(vm, proto, func).map(|init| Self::Nested(init, guard))
        } else {
            DirectInit::recognize(vm, proto, func).map(|init| Self::Direct(init, guard))
        }
    }

    #[inline]
    fn entries(&self, vm: &Vm) -> Option<u8> {
        let guard = match self {
            Self::Direct(_, guard) | Self::Nested(_, guard) => guard,
            Self::Framed { .. } => return None,
        };
        match guard {
            Some(g) => g.valid(vm).then_some(2),
            None => Some(1),
        }
    }
}

struct Entry {
    ctor: ObjId,
    proto: ObjId,
    epoch: u64,
    plan: Plan,
}

#[derive(Default)]
pub(crate) struct CtorCache(Box<[Option<Entry>]>);

impl CtorCache {
    fn entry(&self, ctor: ObjId) -> Option<&Entry> {
        self.0.get(ctor.0 as usize % SITES)?.as_ref().filter(|e| e.ctor == ctor)
    }

    pub(crate) fn bytes(&self) -> usize {
        std::mem::size_of_val(&*self.0)
    }

    pub(crate) fn sweep(&mut self, shape_live: &impl Fn(ShapeId) -> bool, live: &impl Fn(ObjId) -> bool) {
        for slot in &mut self.0 {
            let Some(e) = slot else { continue };
            let valid = live(e.ctor) && live(e.proto) && match &e.plan {
                Plan::Direct(DirectInit { shape, .. }, guard) | Plan::Nested(NestedInit { shape, .. }, guard) =>
                    shape_live(*shape) && guard.as_ref().is_none_or(|g| {
                        live(g.holder) && live(g.target) && live(g.apply)
                    }),
                Plan::Framed { .. } => true,
            };
            if !valid { *slot = None; }
        }
    }
}

impl Vm {
    #[cold]
    fn cache_constructor(&mut self, ctor: ObjId, proto: ObjId, func: FuncId) {
        let code = self.heap.func(func);
        if !code.constructs_inline() || code.ops.is_empty() { return; }
        let forward = ForwardApplyMethod::recognize(code);
        let direct = if let Some(method) = forward {
            if let Some((guard, target)) = ForwardApplyMethod::resolve(self, proto, method) {
                if self.heap.func(target).ops.is_empty() { return; }
                Plan::recognize(self, proto, target, Some(guard))
            } else {
                None
            }
        } else {
            Plan::recognize(self, proto, func, None)
        };
        let plan = direct.unwrap_or(Plan::Framed { remaining: SAMPLE_COUNT, overflow: 0 });
        if self.heap.ctor_cache.0.is_empty() {
            self.heap.ctor_cache.0 = std::iter::repeat_with(|| None).take(SITES).collect();
            self.heap.table_bytes += self.heap.ctor_cache.bytes();
            self.heap.note_alloc(self.heap.ctor_cache.bytes());
        }
        self.heap.ctor_cache.0[ctor.0 as usize % SITES] = Some(Entry { ctor, proto, epoch: self.proto_epoch, plan });
    }

    /// One parent and one nested initializer, each optionally forwarded.
    pub const MAX_INIT_ENTRIES: u64 = 4;

    /// A zero-argument site can finish a nested initializer in SSA.
    pub fn has_nested_init(&self, ctor: ObjId) -> bool {
        self.heap.ctor_cache.entry(ctor).is_some_and(|e|
            e.epoch == self.proto_epoch && matches!(e.plan, Plan::Nested(..)))
    }

    /// No argument window or physical frame is needed on a known hit.
    /// The caller checks native frame capacity before entering the host.
    #[inline]
    pub fn jit_empty_init(&mut self, callee: JsValue, fuel: u64, free: &mut crate::jit::JitFreeList) -> Option<(JsValue, u8)> {
        let ctor = callee.as_obj()?;
        let e = self.heap.ctor_cache.entry(ctor)?;
        if e.epoch != self.proto_epoch || self.ordinary_constructor_slot(ctor)?.as_obj()? != e.proto {
            return None;
        }
        free.prepare_pair(self);
        self.construct_reserved(ctor, self.closure_func(ctor)?, 0, 0, fuel, Some(free))
    }

    /// The first invocation still runs the original code. On later ones
    /// elide only entries that cannot poll, throw or call user code.
    #[inline]
    pub(super) fn construct_leaf(
        &mut self, ctor: ObjId, func: FuncId, base: usize, argc: usize, fuel: u64,
    ) -> Option<(JsValue, u8)> {
        self.construct_reserved(ctor, func, base, argc, fuel, None)
    }

    #[inline(always)]
    fn construct_reserved(&mut self, ctor: ObjId, func: FuncId, base: usize, argc: usize, fuel: u64,
        free: Option<&mut crate::jit::JitFreeList>) -> Option<(JsValue, u8)>
    {
        let proto = self.ordinary_constructor_slot(ctor)?.as_obj()?;
        if self.fn_realm(ctor) != self.current_realm { return None; }
        let Some(e) = self.heap.ctor_cache.entry(ctor).filter(|e| e.proto == proto && e.epoch == self.proto_epoch) else {
            self.cache_constructor(ctor, proto, func);
            return None;
        };
        let mut entries = e.plan.entries(self)?;
        let (init, owner, args) = match &e.plan {
            Plan::Direct(init, _) => (init, proto, &self.stack[base..base + argc]),
            Plan::Nested(init, guard) => {
                let body = if let Some(g) = guard { self.closure_func(g.target)? } else { func };
                let child = init.child(self, body)?;
                let Plan::Direct(inner, _) = &child.plan else { return None };
                entries += child.plan.entries(self)?;
                (inner, child.proto, &init.args[..init.argc as usize])
            }
            Plan::Framed { .. } => return None,
        };
        let bytes = crate::gc::OBJECT_BYTES * (1 + usize::from(matches!(e.plan, Plan::Nested(..))));
        if u64::from(entries) > Self::MAX_INIT_ENTRIES
            || (fuel & SAFEPOINT_POLL_MASK) < u64::from(self.heap.safepoint_threshold.get()) + u64::from(entries)
            || self.frames.len() + usize::from(entries) > self.budget.max_call_depth
            || self.heap.allocated_bytes.saturating_add(bytes) >= self.heap.next_gc_threshold
        {
            return None;
        }
        debug_assert!(self.heap.obj(proto).is_proto() && self.heap.obj(owner).is_proto());
        let leaf = init.object(self, owner, args);
        let obj = if let Plan::Nested(outer, _) = &e.plan {
            // Preserve allocation order. No poll or script can observe the
            // outer receiver between allocation and publication of its field.
            let mut receiver = JsObject::new(Some(proto), ObjectKind::Ordinary);
            receiver.set_shape(outer.shape);
            if let Some((id, child)) = free.and_then(crate::jit::JitFreeList::take_pair) {
                receiver.inline_slots[0] = JsValue::from_obj(child);
                *self.heap.obj_mut(id) = receiver;
                *self.heap.obj_mut(child) = leaf;
                id
            } else {
                let id = self.heap.alloc_object(receiver);
                let child = self.heap.alloc_object(leaf);
                self.heap.obj_mut(id).inline_slots[0] = JsValue::from_obj(child);
                id
            }
        } else {
            self.heap.alloc_object(leaf)
        };
        Some((JsValue::from_obj(obj), entries))
    }

    /// A code size hint only. The native allocation checks the current plan.
    pub(crate) fn has_direct_init(&self, ctor: ObjId) -> bool {
        self.heap.ctor_cache.entry(ctor).is_some_and(|e|
            e.epoch == self.proto_epoch && matches!(e.plan, Plan::Direct(..)))
    }

    /// Project the argument sources of a pure direct initialization. A
    /// caller forwarding these fields must recheck the constructor identity,
    /// realm, epoch and mutable prototype slot before eliding the receiver.
    pub fn jit_init_fields(&self, ctor: ObjId) -> Option<(ObjId, Vec<(Atom, u8)>)> {
        let entry = self.heap.ctor_cache.entry(ctor)?;
        let Plan::Direct(init, None) = &entry.plan else { return None };
        if entry.epoch != self.proto_epoch || self.fn_realm(ctor) != self.current_realm
            || self.ordinary_constructor_slot(ctor)?.as_obj()? != entry.proto
            || !self.heap.obj(entry.proto).is_proto()
        { return None; }
        let mut fields = Vec::new();
        for prop in self.heap.shapes.get(init.shape).props.iter() {
            let Source::Argument(arg) = init.slots[prop.slot as usize] else { return None };
            fields.push((prop.atom, arg));
        }
        Some((entry.proto, fields))
    }

    /// Export a verified plan after a successful leaf construction. A
    /// forwarding wrapper can also normalize numeric arguments to zero.
    pub fn jit_init(&mut self, ctor: ObjId, argc: usize) -> Option<crate::jit::JitInit> {
        self.jit_init_plan(ctor, argc)
    }

    /// The compiler can inspect the same plan under a shared borrow.
    pub fn jit_init_plan(&self, ctor: ObjId, argc: usize) -> Option<crate::jit::JitInit> {
        let entry = self.heap.ctor_cache.entry(ctor)?;
        let Plan::Direct(init, guard) = &entry.plan else { return None };
        if entry.epoch != self.proto_epoch || argc > INLINE_SLOTS { return None; }
        let zero_default = guard.is_some() && matches!(init.slots[0], Source::Or(..));
        for (i, &source) in init.slots.iter().enumerate() {
            if i >= argc {
                if source != Source::Constant(JsValue::UNDEFINED) { return None; }
            } else if zero_default {
                let Source::Or(arg, value) = source else { return None };
                if arg as usize != i || value.as_number()?.to_bits() != 0 { return None; }
            } else if source != Source::Argument(i as u8) { return None; }
        }
        let header = crate::jit::shape_header(entry.proto, init.shape)
            | (u64::from(crate::object_slots::OBJ_FLAG_EXTENSIBLE) << 32);
        let mut plan = crate::jit::JitInit {
            argc: argc as u32,
            func: self.closure_func(ctor)?.0,
            proto: JsValue::from_obj(entry.proto).bits(),
            header,
            zero_default,
            ..Default::default()
        };
        if let Some(g) = guard {
            if !g.valid(self) || !self.heap.obj(g.holder).is_proto() { return None; }
            let fp = self.realm.function_proto;
            plan.method = JsValue::from_obj(g.target).bits();
            plan.method_header = crate::jit::shape_header(fp, self.heap.obj(g.target).shape());
            plan.apply = JsValue::from_obj(g.apply).bits();
            plan.method_slot = crate::jit::held_slot(g.holder, g.method_slot.into());
            plan.apply_slot = crate::jit::held_slot(fp, g.apply_slot.into());
        }
        Some(plan)
    }

    /// Recheck the mutable prototype before using a reserved receiver.
    #[inline]
    pub(crate) fn framed_prototype(&self, ctor: ObjId) -> Option<(ObjId, usize)> {
        let e = self.heap.ctor_cache.entry(ctor)?;
        let Plan::Framed { remaining, overflow } = e.plan else { return None };
        if usize::from(overflow) > OVERFLOW_SLOTS || e.epoch != self.proto_epoch
            || self.ordinary_constructor_slot(ctor)?.as_obj()? != e.proto || !self.heap.obj(e.proto).is_proto()
        {
            return None;
        }
        Some((e.proto, if remaining == 0 { overflow.into() } else { 0 }))
    }

    /// Sample actual overflow use, including writes through other functions.
    /// Dictionary objects have private, mutable layouts and are not predictors.
    pub(super) fn observe_constructor(&mut self, ctor: ObjId, this: JsValue) {
        let Some(Some(e)) = self.heap.ctor_cache.0.get_mut(ctor.0 as usize % SITES) else { return };
        let Plan::Framed { remaining, overflow } = &mut e.plan else { return };
        if *remaining == 0 || e.ctor != ctor { return; }
        *remaining -= 1;
        let Some(o) = this.as_obj() else { return };
        let object = self.heap.objects.get_live(o.0);
        if object.proto_raw == e.proto.0 && !self.heap.shapes.is_dictionary(object.shape()) {
            *overflow = (*overflow).max(object.overflow_len() as u16);
        }
    }

    #[inline]
    pub(super) fn new_constructor_this(&mut self, ctor: ObjId, proto: ObjId) -> JsValue {
        let id = self.alloc_object(Some(proto), ObjectKind::Ordinary);
        if let Some(&Entry { proto: expected, plan: Plan::Framed { remaining: 0, overflow }, .. }) = self.heap.ctor_cache.entry(ctor) {
            if expected == proto && overflow != 0
                && (overflow as usize > crate::object_slots::OVERFLOW_SLOTS || self.jit_backend.is_some())
            {
                self.heap.obj_mut(id).reserve_overflow(overflow as usize);
            }
        }
        JsValue::from_obj(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::JsRuntime;

    fn eval(rt: &mut JsRuntime, source: &str) -> String {
        let v = rt.eval(source, "construct.js").unwrap_or_else(|e| panic!("{}", rt.describe_exception(&e)));
        rt.to_rust_string(v).unwrap()
    }

    #[test]
    fn final_shape_is_shared_and_weak() {
        let mut rt = JsRuntime::new();
        rt.set_lazy_functions(false);
        eval(&mut rt, r#"
            function Pair(a,b) { this.left=a; this.right=b; this.tag='pair'; }
            var p = new Pair(1,2), q = new Pair('second');
        "#);
        let ctor = rt.get_global("Pair").as_obj().unwrap();
        let p = rt.get_global("p").as_obj().unwrap();
        let q = rt.get_global("q").as_obj().unwrap();
        let Some(Entry { plan: Plan::Direct(init, None), .. }) = rt.vm.heap.ctor_cache.entry(ctor) else {
            panic!("expected direct initialization");
        };
        assert_eq!(init.shape, rt.vm.heap.obj(p).shape());
        assert_eq!(init.shape, rt.vm.heap.obj(q).shape());
        rt.collect_garbage(None);
        assert_eq!(eval(&mut rt, r#"
            const keys = Object.keys(q);
            delete q.left;
            [keys, q.left, q.right, q.tag, p.left, p.right].join('|')
        "#), "left,right,tag|||pair|1|2");
        eval(&mut rt, "Pair = p = q = null");
        rt.collect_garbage(None);
        assert!(rt.vm.heap.ctor_cache.entry(ctor).is_none());
    }

    #[test]
    fn forwarded_default_values_and_overwritten_methods() {
        let mut rt = JsRuntime::new();
        rt.set_lazy_functions(false);
        let out = eval(&mut rt, r#"
            function C(){ this.build.apply(this, arguments); }
            function init(x,y) { if (!x) x=7; this.x=x; this.y=y || 9; }
            C.prototype = {build:init};
            function create(x,y) { return new C(x,y); }
            for(let i=0;i<5;i++) create(i,i);
            [create(1,2).y,create(0,'').x,create(NaN,0n).y,create(-0,false).x].join()
        "#);
        assert_eq!(out, "2,7,9,7");
        let ctor = rt.get_global("C").as_obj().unwrap();
        assert!(matches!(rt.vm.heap.ctor_cache.entry(ctor).map(|e| &e.plan), Some(Plan::Direct(_, Some(_)))));
        let out = eval(&mut rt, r#"
            const a = create(11,12), apply = Function.prototype.apply;
            Function.prototype.apply = function(o){o.x=20};
            const b = create(1,2);
            Function.prototype.apply = apply;
            init.apply = function(o){o.x=30};
            const c = create(1,2);
            delete init.apply;
            C.prototype.build = function(){this.x=40;return {x:-1}};
            const d = create(1,2);
            C.prototype = {build:init,set x(v){this.z=v}};
            const e = create(50,2);
            [a.x,b.x,c.x,d.x,e.z,Object.hasOwn(e,'x')].join()
        "#);
        assert_eq!(out, "11,20,30,40,50,false");
    }

    #[test]
    fn nested_initializers_check_all_entries_before_allocation() {
        let mut rt = JsRuntime::new();
        rt.set_lazy_functions(false);
        eval(&mut rt, r#"
            function Outer() { this.init.apply(this, arguments); }
            function Inner() { this.init.apply(this, arguments); }
            var ns = {types:{Inner}};
            function build() { this.child = new ns.types.Inner(2, 0, 7); }
            Outer.prototype = {child:null, init:build};
            Inner.prototype = {init:function(x,y,z){ this.x=x; this.y=y || 4; this.z=z }};
            for(let i=0; i<10; i++) new Outer();
        "#);
        let ctor = rt.get_global("Outer").as_obj().unwrap();
        let func = rt.vm.closure_func(ctor).unwrap();
        let invoke = |rt: &mut JsRuntime, fuel| rt.vm.construct_leaf(ctor, func, 0, 0, fuel);
        let before = rt.heap_stats().objects;
        for fuel in [0, 1, 2, 3, SAFEPOINT_POLL_MASK + 2] {
            assert!(invoke(&mut rt, fuel).is_none());
        }
        rt.set_budget(crate::JsBudget { max_call_depth: 3, ..rt.budget() });
        assert!(invoke(&mut rt, 4).is_none());
        assert_eq!(rt.heap_stats().objects, before);
        rt.set_budget(crate::JsBudget { max_call_depth: 4, ..rt.budget() });
        let (obj, entries) = invoke(&mut rt, 4).expect("nested initializer hit");
        assert_eq!(entries, 4);
        assert_eq!(rt.heap_stats().objects, before + 2);
        rt.set_global("obj", obj);
        rt.set_budget(crate::JsBudget::default());
        assert_eq!(eval(&mut rt, "[obj.child.x,obj.child.y,obj.child.z].join()"), "2,4,7");
        eval(&mut rt, "ns.types.Inner = Outer");
        assert!(invoke(&mut rt, 4).is_none());
    }

    #[test]
    fn framed_constructors_reserve_overflow_without_exposing_extra_keys() {
        let mut rt = JsRuntime::new();
        let out = eval(&mut rt, r#"
            function Many(n) {
                this.n=n;
                if(n) { this.a=this.b=this.c=this.d=this.e=this.f=this.g=this.h=this.i=n; }
            }
            for(let i=1;i<=12;++i) new Many(i);
            [Object.keys(new Many(0)), new Many(42).i].join(',')
        "#);
        assert_eq!(out, "n,42");
        let ctor = rt.get_global("Many").as_obj().unwrap();
        assert!(matches!(rt.vm.heap.ctor_cache.entry(ctor).map(|e| &e.plan),
            Some(Plan::Framed { remaining: 0, overflow: 6 })));
    }

    #[test]
    fn field_leaves_observe_conversion_and_accessor_effects() {
        let mut rt = JsRuntime::new();
        let out = eval(&mut rt, r#"
            const o = {x: 4, test(){return (this.x & 4) != 0}, add(y){return (this.x+y) & 255}};
            for(let i=0;i<20;i++){o.test();o.add(i)}
            let reads=0;
            const a=o.add(255), b=o.test();
            Object.defineProperty(o,'x',{get(){++reads;return '8'}});
            [a,b,o.test(),o.add(2),reads].join()
        "#);
        assert_eq!(out, "3,true,false,82,2");
    }

    #[test]
    fn conditional_leaves_reread_globals_and_only_touch_the_selected_arm() {
        let mut rt = JsRuntime::new();
        let out = eval(&mut rt, r#"
            let flags = { first: 2 }, mask = 1, equal = 2, reads = 0;
            const o = {
                kind: 2, x: 7, y: 8,
                choose(){return this.kind === flags.first ? this.x : this.y},
                test(){return (this.kind & mask) !== 0 || this.kind == equal},
                valid(){return this.kind != flags.first}
            };
            for(let i=0;i<30;i++){o.kind = i%3; o.choose(); o.valid(); o.test()}
            const a = o.choose(), b = o.test(), c = o.valid();
            flags.first = 0; equal = 0;
            const d = o.choose(), e = o.test(), f = o.valid();
            Object.defineProperty(o,'y',{get(){++reads;return 9}});
            const g = o.choose();
            flags.first = 2;
            const h = o.choose();
            Object.defineProperty(o,'kind',{get(){++reads;return 1}});
            [a,b,c,d,e,f,g,h,o.test(),reads].join()
        "#);
        assert_eq!(out, "7,true,false,8,false,true,9,7,true,2");
    }
}
