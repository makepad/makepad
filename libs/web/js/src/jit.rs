//! Optional baseline execution. Compiled code and weak shape caches belong to the
//! collecting heap, so reusing a function or shape index cannot reuse its old code.
use crate::bytecode::{FunctionBytecode, CALL_CONSTRUCTS, CALL_INLINE};
use crate::error::JsResult;
use crate::gc::GcHeap;
use crate::ic::IcSite;
use crate::object::{JsObject, ObjectKind};
use crate::object_data::ArrayStorage;
pub use crate::object_slots::{OBJ_FLAG_EXTENSIBLE, OVERFLOW_SLOTS};
use crate::reg_bytecode::Insn;
use crate::vm::Vm;
use crate::{Atom, JsContext, JsValue, ObjId};
use std::cell::{Cell, OnceCell};
use std::mem::size_of;
use std::rc::{Rc, Weak};
use std::sync::Arc;

pub use crate::gc::Upvalue;
pub use crate::object_data::{ArrayData, ArrayLiteral};
pub use crate::object_slots::{OBJ_FLAG_DENSE_PACKED, OBJ_FLAG_IS_PROTO, OverflowSlots, IC_ADD_MASK, IC_OWN_MASK, INLINE_SLOTS, SHAPE_ID_MASK};
pub use crate::value::{
    FuncId, CANON_NAN, FRACTION_BITS, TAG_BASE, TAG_BIGINT, TAG_CATCH, TAG_FULL, TAG_INT32, TAG_OBJ, TAG_SPECIAL, TAG_STR, TAG_SYM,
};
pub const INLINE_SLOTS_OFFSET: usize = std::mem::offset_of!(JsObject, inline_slots);
/// The tag byte of the repr(u8) object kind.
pub const KIND_OFFSET: usize = std::mem::offset_of!(JsObject, kind);
pub const OVERFLOW_OFFSET: usize = std::mem::offset_of!(JsObject, overflow);
pub const OVERFLOW_PTR_OFFSET: usize = std::mem::offset_of!(OverflowSlots, ptr);
pub const OVERFLOW_LEN_OFFSET: usize = std::mem::offset_of!(OverflowSlots, len);
pub const PAGE_SHIFT: u32 = crate::paged_arena::PAGE_SHIFT;
pub const POLL_MASK: u64 = crate::vm::SAFEPOINT_POLL_MASK;

/// Pure numeric fallback. The caller handles coercion on a miss.
#[inline]
pub fn numeric_pair(op: u8, a: JsValue, b: JsValue) -> Option<JsValue> {
    use crate::reg_bytecode::Opcode;
    let op = Opcode::from_u8(op)?;
    match op {
        Opcode::Add | Opcode::Sub | Opcode::Mul | Opcode::Div => crate::vm::fast_arith(op, a, b),
        Opcode::Neg => Some(JsValue::number(-b.as_number()?)),
        Opcode::Shl | Opcode::Shr | Opcode::UShr | Opcode::BitAnd | Opcode::BitOr | Opcode::BitXor => {
            let (x, y) = crate::vm::int_operands(a, b)?;
            crate::vm::ops::int_binop(op, x, y)
        }
        _ => None,
    }
}

/// The threshold belongs to one heap, including after a template is
/// instantiated. Holding its allocation distinguishes a heap replaced
/// by a callback even if the allocator recycles the object table.
pub struct AccessorSnapshot {
    owner: Rc<Cell<u32>>,
    objects: *const (),
    seq: u64,
    bytes: usize,
    stack_floor: usize,
}

impl AccessorSnapshot {
    #[inline]
    pub fn capture(vm: &mut Vm) -> Self {
        Self {
            owner: vm.heap.safepoint_threshold.clone(), objects: vm.heap.objects.table_identity(),
            seq: vm.jit_rebind_seq(), bytes: vm.heap.allocated_bytes, stack_floor: vm.jit_native_stack_floor(),
        }
    }

    #[inline]
    pub fn current(&self, vm: &Vm) -> bool {
        Rc::ptr_eq(&self.owner, &vm.heap.safepoint_threshold)
            && self.objects == vm.heap.objects.table_identity() && self.seq == vm.jit_rebind_seq()
            && self.bytes == vm.heap.allocated_bytes && self.stack_floor == vm.jit_native_stack_floor()
    }

    #[inline]
    pub fn unchanged(self, vm: &mut Vm) -> bool {
        self.current(vm)
    }
}

/// Native access to one live object. Rust resolves both optional slots.
/// Pointers expire at VM reentry. Only a write lookup permits stores.
#[repr(C)]
#[derive(Default)]
pub struct JitObjectSlot {
    pub object: *const u8,
    pub overflow: *const u8,
}

/// The active global object's overflow cells. The pointer names the
/// independent Cell allocation, never the object or its enclosing page.
#[repr(C)]
#[derive(Default)]
pub struct JitGlobalSlots {
    pub data: *const JsValue,
    pub first: u64,
    pub len: u32,
}

/// Read-only directories for generated code. Resolve payloads anew at
/// each read. Rebind the directories after allocation, GC or VM reentry.
#[repr(C)]
#[derive(Default)]
pub struct JitHeapView {
    pub pages: *const *const Option<JsObject>,
    pub allocated: *const u64,
    pub object_limit: u64,
    pub upvalues: *const Option<Upvalue>,
    pub lexical: *const (Atom, JsValue, bool),
    pub lexical_len: usize,
}

/// Cache cell identities, never a pointer into a closure or the value of
/// a mutable binding. Larger environments use the ordinary lookup too.
pub type JitCaptureIds = [u32; 4];

/// A dense prefix may be shorter than the logical length. A null
/// pointer denotes a failed lookup, including for a non-array object.
#[repr(C)]
#[derive(Default)]
pub struct JitDenseSlot {
    pub elements: *const JsValue,
    pub dense: u32,
    pub length: u32,
}

impl JitDenseSlot {
    #[inline(always)]
    fn read(data: &ArrayData) -> Option<Self> {
        let elements = data.elements.as_ptr();
        Some(Self { elements, dense: data.elements.len().try_into().ok()?, length: data.len })
    }

    #[inline(always)]
    fn write(data: &mut ArrayData) -> Option<Self> {
        data.has_gc_refs = true;
        let elements = data.elements.as_mut_ptr().cast_const();
        Some(Self { elements, dense: data.elements.len().try_into().ok()?, length: data.len })
    }
}

#[cfg(target_pointer_width = "64")]
const _: () = {
    use std::mem::offset_of;
    assert!(size_of::<JitObjectSlot>() == 16);
    assert!(offset_of!(JitObjectSlot, object) == 0 && offset_of!(JitObjectSlot, overflow) == 8);
    assert!(size_of::<JitDenseSlot>() == 16);
    assert!(offset_of!(JitDenseSlot, elements) == 0 && offset_of!(JitDenseSlot, dense) == 8);
    assert!(offset_of!(JitDenseSlot, length) == 12);
    assert!(INLINE_SLOTS_OFFSET == 8 && KIND_OFFSET == 48 && size_of::<JsObject>() == 64);
    assert!(size_of::<Option<JsObject>>() == 64 && OVERFLOW_OFFSET == 40);
    assert!(size_of::<Option<Upvalue>>() == 16 && size_of::<Upvalue>() == 16);
    assert!(OVERFLOW_PTR_OFFSET == 0 && OVERFLOW_LEN_OFFSET == 8);
};

/// How a native `TailCall` completes (`JsContext::jit_tail_call_kind`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JitTailCall {
    /// An ordinary call; the running frame returns its result.
    Call,
    /// The callee replaces the innermost frame (`JsContext::jit_tail_call_step`).
    Replace,
    /// The interpreter performs the transfer.
    Interpreter,
}

#[derive(Clone, Copy)]
pub enum JitInvoke {
    Call,
    CallOrLeaf,
    Construct,
}

/// A direct call either pushed a compiled frame or completed a guarded
/// expression, leaving the result in place of the call operands.
pub enum JitCall<T> {
    Frame(usize, T),
    Returned,
}

/// A short run of ordinary slots taken from the arena in allocation
/// order. The arena owns the page bitmap, free words and bump pointer.
/// Native allocation advances the cursor before publishing a value.
/// Reserve strictly below the next collection. Publish the exact charge
/// before other allocations, and return unused slots before VM reentry.
#[repr(C)]
#[derive(Default)]
pub struct JitFreeList {
    cursor: usize,
    end: usize,
    slots: [u32; 16],
    paid: usize,
    /// Bytes consumed by slot additions and the exclusive budget left
    /// to them after accounting for every reserved object.
    extra: usize,
    limit: usize,
    request: usize,
    owner: Option<Rc<Cell<u32>>>,
    epoch: u64,
}

impl JitFreeList {
    pub const CURSOR: usize = std::mem::offset_of!(Self, cursor);
    pub const END: usize = std::mem::offset_of!(Self, end);
    pub const SLOTS: usize = std::mem::offset_of!(Self, slots);
    pub const EXTRA: usize = std::mem::offset_of!(Self, extra);
    pub const LIMIT: usize = std::mem::offset_of!(Self, limit);

    pub fn refill(&mut self, vm: &mut Vm) {
        if self.cursor != self.end { return; }
        let heap = &mut vm.heap;
        let space = heap.next_gc_threshold.saturating_sub(heap.allocated_bytes).saturating_sub(1);
        let resident = heap.objects.resident_slots() - heap.objects.live_count();
        let n = (self.request + 1).min(self.slots.len()).min(space / crate::gc::OBJECT_BYTES).min(resident);
        if n == 0 || heap.safepoint_threshold.get() != 0 { return; }
        self.owner = Some(heap.safepoint_threshold.clone());
        self.epoch = heap.gc_runs;
        self.cursor = 0;
        self.end = n;
        self.paid = 0;
        self.request = n * 2;
        let ids = &mut self.slots[..n];
        heap.objects.insert_resident(ids, || JsObject::new(None, ObjectKind::Ordinary));
        for &id in ids.iter() {
            heap.alloc_objects.set_grow(id as usize);
        }
    }

    /// Peek without consuming the reservation. Native code advances
    /// the cursor only after its remaining frame and fuel checks pass.
    #[inline]
    pub fn reserved(&self) -> Option<JsValue> {
        (self.cursor < self.end).then(|| JsValue::from_obj(ObjId(self.slots[self.cursor])))
    }

    /// Nested initialization is atomic. Never consume a lone slot or
    /// start a second reservation before publishing the prior charges.
    #[inline]
    pub(crate) fn prepare_pair(&mut self, vm: &mut Vm) {
        self.publish(vm);
        if self.cursor + 2 <= self.end { return; }
        if self.cursor != self.end { self.release_tail(&mut vm.heap); }
        self.request |= 1;
        self.refill(vm);
    }

    #[inline]
    pub(crate) fn take_pair(&mut self) -> Option<(ObjId, ObjId)> {
        if self.cursor + 2 > self.end { return None; }
        let first = self.cursor;
        self.cursor += 2;
        Some((ObjId(self.slots[first]), ObjId(self.slots[first + 1])))
    }

    /// A frame that runs the constructor body needs just a fresh
    /// receiver. The caller has already checked frame and fuel limits.
    #[inline]
    pub fn receiver(&mut self, vm: &mut Vm, ctor: ObjId) -> Option<JsValue> {
        if self.cursor == self.end { return None; }
        let (proto, overflow) = vm.framed_prototype(ctor)?;
        let id = ObjId(self.slots[self.cursor]);
        let object = vm.heap.obj_mut(id);
        object.proto_raw = proto.0;
        if overflow != 0 { object.reserve_overflow(overflow); }
        self.cursor += 1;
        Some(JsValue::from_obj(id))
    }

    #[inline]
    pub fn array(&mut self, vm: &mut Vm, elements: Vec<JsValue>) -> ObjId {
        self.prepared_array(vm, elements.into())
    }

    /// Reuse an ordinary reservation for the array header. Its side entry
    /// and element storage still go through the heap's packed/GC checks.
    #[inline]
    pub fn prepared_array(&mut self, vm: &mut Vm, literal: ArrayLiteral) -> ObjId {
        let reserved = (self.cursor < self.end && vm.heap.obj(vm.realm.array_proto).is_proto()).then(|| {
            let id = ObjId(self.slots[self.cursor]);
            self.cursor += 1;
            id
        });
        self.publish(vm);
        vm.alloc_literal(literal, reserved)
    }

    /// Like the native fuel counter, the cursor advances between host
    /// calls. A helper that allocates must publish before it starts and
    /// check the remaining capacity against the new budget on return.
    #[inline]
    pub fn publish(&mut self, vm: &mut Vm) {
        if self.paid != self.cursor || self.extra != 0 {
            vm.heap.note_alloc((self.cursor - self.paid) * crate::gc::OBJECT_BYTES + self.extra);
            self.paid = self.cursor;
            self.limit -= self.extra;
            self.extra = 0;
        }
    }

    #[inline]
    pub fn check_budget(&mut self, vm: &mut Vm) {
        let heap = &mut vm.heap;
        let space = heap.next_gc_threshold.saturating_sub(heap.allocated_bytes);
        self.limit = if heap.safepoint_threshold.get() == 0 {
            space.saturating_sub((self.end - self.cursor) * crate::gc::OBJECT_BYTES)
        } else { 0 };
        if self.cursor < self.end && self.limit == 0 {
            self.release_tail(heap);
        }
    }

    #[inline]
    pub fn release(&mut self, vm: &mut Vm) {
        if (self.paid != self.end) | (self.extra != 0) | (self.limit != 0) {
            self.release_all(vm);
        }
    }

    #[inline(never)]
    fn release_all(&mut self, vm: &mut Vm) {
        self.publish(vm);
        if self.cursor != self.end { self.release_tail(&mut vm.heap); }
        // A callback may lower the budget. The next allocating helper
        // can acquire fresh overflow credit along with its reservations.
        self.limit = 0;
    }

    #[cold]
    fn release_tail(&mut self, heap: &mut GcHeap) {
        assert!(self.owner.as_ref().is_some_and(|owner| Rc::ptr_eq(owner, &heap.safepoint_threshold)));
        assert_eq!(self.epoch, heap.gc_runs);
        for &id in &self.slots[self.cursor..self.end] {
            let item = heap.objects.remove(id).expect("reserved slot");
            debug_assert!(matches!(item.kind, ObjectKind::Ordinary) && item.proto().is_none());
            heap.alloc_objects.unset(id as usize);
        }
        self.request = self.cursor;
        self.end = self.cursor;
    }
}

/// A direct initialization with one argument per slot, in order. Valid
/// only for the current realm, prototype epoch and live constructor.
#[repr(C)]
#[derive(Default)]
pub struct JitInit {
    pub argc: u32,
    pub func: u32,
    pub proto: u64,
    pub header: u64,
    /// A forwarding wrapper also needs two prototype slot IDs and the
    /// method's shape. The IDs have the same lifetime as inherited ICs.
    pub method_slot: u64,
    pub method: u64,
    pub method_header: u64,
    pub apply_slot: u64,
    pub apply: u64,
    pub zero_default: bool,
}

/// Shortcuts for calls with a live, realm-checked target. Function
/// addresses are not identities across Rust code generation units.
#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum JitBuiltin {
    Other,
    Numeric,
    InPlace,
    Call,
}

/// Pure method bodies that native callers can finish from one own field.
#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum JitFieldOp {
    None,
    Read,
    AddMasked,
    IsZero,
    IsNonzero,
}

/// A method whose own field must also pass an array guard.
#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum JitArrayOp {
    None,
    Length,
    Indexed,
}

impl JitArrayOp {
    fn for_leaf(code: &FunctionBytecode, leaf: Leaf) -> Option<(u16, Self)> {
        match leaf {
            Leaf::Nested(ic, next) if code.ic_atoms.get(usize::from(next)) == Some(&Atom::LENGTH) =>
                Some((ic, Self::Length)),
            Leaf::Indexed(ic, 0) => Some((ic, Self::Indexed)),
            _ => None,
        }
    }
}

impl JitFieldOp {
    fn for_leaf(code: &FunctionBytecode, leaf: Leaf) -> Option<(u16, Self, i32)> {
        Some(match leaf {
            Leaf::Field(ic) => (ic, Self::Read, 0),
            Leaf::FieldArithmetic { ic, op: NumericOp::Add, arg: 0, mask: Some(k) } =>
                (ic, Self::AddMasked, code.consts[k as usize].as_int()?),
            Leaf::FieldTest { ic, mask, rhs, negate } if code.const_reg(rhs.into())?.as_int() == Some(0) =>
                (ic, if negate { Self::IsNonzero } else { Self::IsZero }, mask),
            _ => return None,
        })
    }
}

/// A closure as native callers enter it: through the installed code, with its
/// call window already in place. Valid until a collection or a change of
/// backend (`Vm::jit_callee_epoch`).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct JitCallee<Closure = JsValue, Field = JitFieldOp> {
    /// The closure's bits with the realm it runs in above the object id
    /// (`Vm::jit_realm_key`): a call from another realm does not match.
    pub key: u64,
    pub entry: *const u8,
    pub ics: *const JitMonoIc,
    pub tier2_data: *const u64,
    /// The VM always returns a JsValue. A native cache may omit
    /// its redundant copy of the object bits already present in key.
    pub closure: Closure,
    pub consts: *const JsValue,
    /// The word at `CallFrame::func`, including frame size and a zero return register.
    pub frame_shape: u64,
    /// The installed callee's first cache row for the field, never an
    /// address or a shape embedded in shared executable code.
    pub field: *const JitMonoIc,
    pub field_op: Field,
    pub builtin: JitBuiltin,
    pub mask: i32,
}

impl JitCallee {
    /// Matches no value in any realm.
    pub const NONE: Self = Self {
        key: u64::MAX,
        entry: std::ptr::null(),
        ics: std::ptr::null(),
        tier2_data: std::ptr::null(),
        closure: JsValue::UNDEFINED,
        consts: std::ptr::null(),
        frame_shape: 0,
        field: std::ptr::null(),
        field_op: JitFieldOp::None,
        builtin: JitBuiltin::Other,
        mask: 0,
    };
}

pub trait JsJitBackend: Send + Sync {
    fn hot_threshold(&self) -> u32;
    /// Called once when the initial threshold is reached. Both function
    /// entries and taken loop backedges contribute to this count.
    fn compile_threshold(&self, _code: &FunctionBytecode) -> u32 {
        self.hot_threshold()
    }
    /// Each heap gets a private pool even when runtimes share this backend.
    fn new_pool(&self) -> Option<Rc<dyn JitPool>> {
        None
    }
    fn cached_func(&self, _func: FuncId, _code: &FunctionBytecode) -> Option<Arc<dyn JsJitFunc>> {
        None
    }
    fn compile_func(&self, func: FuncId, code: &FunctionBytecode) -> Option<Arc<dyn JsJitFunc>> {
        self.compile_func_with_budget(func, code, usize::MAX)
    }

    /// Check the full retained size against this allowance before mapping executable memory.
    fn compile_func_with_budget(
        &self,
        func: FuncId,
        code: &FunctionBytecode,
        remaining_bytes: usize,
    ) -> Option<Arc<dyn JsJitFunc>>;
}

impl std::fmt::Debug for dyn JsJitBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JsJitBackend").field("hot_threshold", &self.hot_threshold()).finish()
    }
}

pub trait JsJitFunc: Send + Sync {
    /// Bytes retained by this compiled function, including executable mappings.
    fn estimated_bytes(&self) -> usize {
        0
    }

    /// Checked once at installation, including when a backend supplies cached code.
    fn matches_bytecode(&self, _code: &FunctionBytecode) -> bool {
        true
    }

    /// Some returns from the frame, None resumes dispatch at its published PC.
    fn call(&self, cx: &mut JsContext<'_>, fi: usize, entry_pc: u32) -> JsResult<Option<JsValue>>;

    /// Variant for nested JIT->JIT calls reusing caller's already-resolved stack bounds.
    #[doc(hidden)]
    fn call_with_bounds(
        &self,
        cx: &mut JsContext<'_>,
        fi: usize,
        entry_pc: u32,
        _stack_bounds: Option<(usize, usize)>,
    ) -> JsResult<Option<JsValue>> {
        self.call(cx, fi, entry_pc)
    }
}

/// A straight-line return or one forwarding call to such a return.
/// Neither path may trigger hooks, use captured variables or allocate.
/// IC indices are local to the installed code. Cache the operation only:
/// every call still checks the receiver and reads the current data.
#[derive(Clone, Copy)]
pub(crate) enum Leaf {
    Bool(bool),
    Undefined,
    Early { branch: crate::reg_bytecode::RegOp, result: Option<u8> },
    Arg(u16),
    ArgProp(u16, u16),
    TypeTest { arg: u8, constant: u8, negate: bool },
    Field(u16),
    Expression(Option<u8>),
    Projection { entries: u8 },
    Assign { ic: u16, input: u8 },
    Update { read: u16, global: u16, op: crate::reg_bytecode::Opcode, write: u16 },
    FieldArithmetic { ic: u16, arg: u8, op: NumericOp, mask: Option<u8> },
    FieldTest { ic: u16, mask: i32, rhs: u8, negate: bool },
    FieldCompare { ic: u16, global: u16, member: Option<u8>, negate: bool, arms: Option<[u16; 2]> },
    FlagOrEqual { ic: u16, mask: u16, other: u16, rhs: u16 },
    Nested(u16, u16),
    Indexed(u16, u16),
    Forward(u16, u16),
    ForwardArg(u16, u16, u16),
    Binary { lhs: u16, rhs: u16, op: NumericOp, int32: bool },
    Offset { lhs: u16, amount: i32, int32: bool },
    Masked { arg: u8, scale: Option<u8>, offset: i8, mask: i32 },
    MaskTest { arg: u8, mask: i32, rhs: u8, negate: bool },
}

#[derive(Clone, Copy)]
pub(crate) enum NumericOp {
    Add,
    Sub,
    Mul,
    Div,
}

impl NumericOp {
    fn opcode(self) -> crate::reg_bytecode::Opcode {
        use crate::reg_bytecode::Opcode;
        match self {
            Self::Add => Opcode::Add,
            Self::Sub => Opcode::Sub,
            Self::Mul => Opcode::Mul,
            Self::Div => Opcode::Div,
        }
    }
}

pub(crate) enum LeafResult {
    Returned { value: JsValue, entries: u8 },
    NonLeafTarget,
    // The final operation is the only possible effect. A caller that
    // cannot perform this store must enter the original function.
    Store { ic: u16, target: JsValue, value: JsValue, entries: u8 },
}

impl Leaf {
    /// Compare a field with a global or a member of one. A conditional
    /// expression can return a field from the selected arm. All reads must
    /// hit data ICs, so a failed speculation can restart at the first word.
    fn field_compare(code: &FunctionBytecode) -> Option<Self> {
        use crate::reg_bytecode::Opcode::*;
        let [field, global, next, rest @ ..] = &*code.ops else { return None };
        let (ic, lhs, g) = (field.bx(), field.a(), global.a());
        if g == lhs { return None; }
        if let [store, ret, ..] = rest {
            if matches!(next.opcode(), BitAnd | BitOr | BitXor | Add | Sub | Mul | Div)
                && next.b() == lhs && next.c() == g && store.opcode() == SetThisPropIC
                && store.a() == next.a() && ret.opcode() == RetUndef
            {
                return Some(Self::Update { read: ic, global: global.bx(), op: next.opcode(), write: store.bx() });
            }
        }
        if next.opcode() == BitAnd && next.b() == lhs && next.c() == g {
            // A short-circuit test of flags followed by another comparison.
            let [branch, yes, other, rhs, cmp, ret, ..] = rest else { return None };
            if matches!(branch.opcode(), JmpFalseNeq | JmpFalseStrictNeq)
                && branch.a() == next.a() && branch.c() == 1
                && code.const_reg(branch.b().into())?.as_int()? == 0
                && yes.opcode() == Ret && code.const_reg(yes.a().into())?.as_bool()?
                && other.opcode() == GetThisPropIC && rhs.opcode() == GetGlobalIC && other.a() != rhs.a()
                && matches!(cmp.opcode(), Eq | StrictEq) && cmp.b() == other.a() && cmp.c() == rhs.a()
                && ret.opcode() == Ret && ret.a() == cmp.a()
            {
                return Some(Self::FlagOrEqual { ic, mask: global.bx(), other: other.bx(), rhs: rhs.bx() });
            }
            return None;
        }
        let (member, rhs, ops) = match next.opcode() {
            GetPropIC if next.b() == g && next.a() != lhs => (Some(next.c()), next.a(), rest),
            _ => (None, g, &code.ops[2..]),
        };
        let (cmp, tail) = ops.split_first()?;
        let (negate, arms) = match cmp.opcode() {
            Eq | Neq | StrictEq | StrictNeq if cmp.b() == lhs && cmp.c() == rhs => {
                let ret = tail.first()?;
                if ret.opcode() != Ret || ret.a() != cmp.a() { return None; }
                (matches!(cmp.opcode(), Neq | StrictNeq), None)
            }
            JmpFalseEq | JmpFalseNeq | JmpFalseStrictEq | JmpFalseStrictNeq
                if cmp.a() == lhs && cmp.b() == rhs && cmp.c() == 2 =>
            {
                let [yes, r1, no, r2, ..] = tail else { return None };
                if yes.opcode() != GetThisPropIC || no.opcode() != GetThisPropIC
                    || r1.opcode() != Ret || r1.a() != yes.a() || r2.opcode() != Ret || r2.a() != no.a()
                {
                    return None;
                }
                (matches!(cmp.opcode(), JmpFalseNeq | JmpFalseStrictNeq), Some([no.bx(), yes.bx()]))
            }
            _ => return None,
        };
        Some(Self::FieldCompare { ic, global: global.bx(), member, negate, arms })
    }

    /// `lhs op rhs` of two parameters, or a parameter plus a small
    /// constant, then `Ret`, optionally through `| 0`. The first word is one
    /// of the narrow instructions matched here.
    fn arithmetic(code: &FunctionBytecode) -> Option<Self> {
        use crate::reg_bytecode::{bit_imm, Opcode::*};
        const OR_ZERO: u8 = bit_imm::pack(bit_imm::OR, 0);
        let [first, next, rest @ ..] = &*code.ops else { return None };
        let int32 = match (next.opcode(), rest) {
            (Ret, _) if next.a() == first.a() => false,
            (BitImm, [ret, ..]) if next.b() == first.a() && next.c() == OR_ZERO
                && ret.opcode() == Ret && ret.a() == next.a() => true,
            _ => return None,
        };
        let param = |r: u8| (u16::from(r) < code.param_count).then_some(u16::from(r));
        let lhs = param(first.b())?;
        let op = match first.opcode() {
            AddI8 => return Some(Self::Offset { lhs, amount: first.c() as i8 as i32, int32 }),
            Add => NumericOp::Add,
            Sub => {
                if let Some(k) = code.const_reg(first.c() as u32) {
                    // Subtracting zero can preserve a negative zero that adding zero would lose.
                    let n = k.as_int().filter(|&n| n != 0)?;
                    return Some(Self::Offset { lhs, amount: n.checked_neg()?, int32 });
                }
                NumericOp::Sub
            }
            Mul => NumericOp::Mul,
            _ => NumericOp::Div,
        };
        Some(Self::Binary { lhs, rhs: param(first.c())?, op, int32 })
    }

    /// An integer projection or predicate on one argument. Only constants
    /// and the preceding result may feed the operations after the argument.
    fn masked_argument(code: &FunctionBytecode) -> Option<Self> {
        use crate::reg_bytecode::{bit_imm, Opcode::*};
        let mut ops = code.ops.iter().copied();
        let mut op = ops.next()?;
        let arg = op.b();
        if u16::from(arg) >= code.param_count { return None; }
        let mut src = arg;
        let scale = if op.opcode() == Mul {
            code.const_reg(op.c().into())?.as_int()?;
            let k = op.c();
            src = op.a();
            op = ops.next()?;
            Some(k)
        } else { None };
        let mut offset = 0;
        if op.opcode() == AddI8 && op.b() == src {
            offset = op.c() as i8;
            src = op.a();
            op = ops.next()?;
        }
        if op.b() != src { return None; }
        let mask = match op.opcode() {
            BitAndK => code.consts.get(op.c() as usize)?.as_int()?,
            BitImm => {
                let (bit_imm::AND, mask) = bit_imm::unpack(op.c()) else { return None };
                mask
            }
            _ => return None,
        };
        let next = ops.next()?;
        if next.opcode() == Ret && next.a() == op.a() {
            return Some(Self::Masked { arg, scale, offset, mask });
        }
        if scale.is_some() || offset != 0 || next.b() != op.a()
            || !matches!(next.opcode(), Eq | Neq | StrictEq | StrictNeq)
        {
            return None;
        }
        let ret = ops.next()?;
        code.const_reg(next.c().into())?.as_int()?;
        let negate = matches!(next.opcode(), Neq | StrictNeq);
        (ret.opcode() == Ret && ret.a() == next.a()).then_some(Self::MaskTest { arg, mask, rhs: next.c(), negate })
    }

    /// A leaf is a few narrow words up to its first return.
    pub(crate) fn recognize(code: &FunctionBytecode) -> Option<Self> {
        use crate::bytecode::FuncKind;

        if !matches!(code.kind, FuncKind::Normal | FuncKind::Method | FuncKind::Arrow)
            || code.is_async() || code.is_generator() || code.uses_arguments()
        {
            return None;
        }
        Self::simple(code).or_else(|| Self::expression(code)).or_else(|| Self::projection(code))
    }

    fn simple(code: &FunctionBytecode) -> Option<Self> {
        use crate::reg_bytecode::Opcode::*;
        let ops = &*code.ops;
        let param = |r: u8| u16::from(r) < code.param_count;
        let returns = |at: usize, r: u8| ops.get(at).is_some_and(|w| w.opcode() == Ret && w.a() == r);
        // A forwarding call returns the callee's result, directly or as a
        // tail call.
        let forwards = |at: usize, window: u8, argc: u8| ops.get(at).is_some_and(|w| {
            w.b() == window && w.c() == argc
                && (w.opcode() == TailCall || w.opcode() == Call && returns(at + 1, w.a()))
        });
        let first = ops.first()?;
        let r = first.a();
        Some(match first.opcode() {
            RetUndef => Self::Undefined,
            SetThisPropIC if !code.is_arrow() && param(r) && ops.get(1)?.opcode() == RetUndef => {
                Self::Assign { ic: first.bx(), input: r }
            }
            JmpFalseLt | JmpFalseLe | JmpFalseGt | JmpFalseGe | JmpFalseEq | JmpFalseNeq
            | JmpFalseStrictEq | JmpFalseStrictNeq | JmpTrue | JmpFalse | JmpNullish | JmpNotNullish | JmpNotUndef => {
                let input = |r: u8| param(r) || code.const_reg(r.into()).is_some();
                let unary = matches!(first.opcode(), JmpTrue | JmpFalse | JmpNullish | JmpNotNullish | JmpNotUndef);
                if !input(r) || !unary && !input(first.b()) { return None; }
                let ret = ops.get(1)?;
                let result = match ret.opcode() {
                    Ret if input(ret.a()) => Some(ret.a()),
                    RetUndef => None,
                    _ => return None,
                };
                Self::Early { branch: *first, result }
            }
            Ret if param(r) => Self::Arg(r.into()),
            Ret => Self::Bool(code.const_reg(r.into())?.as_bool()?),
            GetPropIC if param(first.b()) && returns(1, r) => Self::ArgProp(first.b().into(), first.c().into()),
            GetThisPropIC if !code.is_arrow() => {
                let (ic, next) = (first.bx(), ops.get(1)?);
                // The load may have written directly into a parameter.
                let argument = |index| param(index) && index != r;
                match next.opcode() {
                    Ret if next.a() == r => Self::Field(ic),
                    GetGlobalIC => return Self::field_compare(code),
                    Add | Sub | Mul | Div if next.b() == r && argument(next.c()) => {
                        let op = match next.opcode() {
                            Add => NumericOp::Add,
                            Sub => NumericOp::Sub,
                            Mul => NumericOp::Mul,
                            _ => NumericOp::Div,
                        };
                        let mask = if returns(2, next.a()) {
                            None
                        } else {
                            let and = ops.get(2)?;
                            if and.opcode() != BitAndK || and.b() != next.a() || !returns(3, and.a()) { return None; }
                            code.consts[and.c() as usize].as_int()?;
                            Some(and.c())
                        };
                        Self::FieldArithmetic { ic, arg: next.c(), op, mask }
                    }
                    Eq | Neq | StrictEq | StrictNeq | BitImm | BitAndK => {
                        use crate::reg_bytecode::bit_imm;
                        let (mask, lhs, cmp_at) = match next.opcode() {
                            BitImm if next.b() == r => {
                                let (bit_imm::AND, k) = bit_imm::unpack(next.c()) else { return None };
                                (k, next.a(), 2)
                            }
                            BitAndK if next.b() == r => (code.consts[next.c() as usize].as_int()?, next.a(), 2),
                            _ => (-1, r, 1),
                        };
                        let cmp = ops.get(cmp_at)?;
                        if !matches!(cmp.opcode(), Eq | Neq | StrictEq | StrictNeq)
                            || cmp.b() != lhs || !returns(cmp_at + 1, cmp.a()) { return None; }
                        code.const_reg(cmp.c().into())?.as_int()?;
                        Self::FieldTest { ic, mask, rhs: cmp.c(), negate: matches!(cmp.opcode(), Neq | StrictNeq) }
                    }
                    GetPropIC if next.b() == r && returns(2, next.a()) => Self::Nested(ic, next.c().into()),
                    GetElem if next.b() == r && argument(next.c()) && returns(2, next.a()) => Self::Indexed(ic, next.c().into()),
                    GetMethodIC if next.b() == r => {
                        let (window, method) = (next.a(), next.c().into());
                        if forwards(2, window, 0) {
                            return Some(Self::Forward(ic, method));
                        }
                        let arg = ops.get(2)?;
                        if arg.opcode() != Mov || u16::from(arg.a()) != u16::from(window) + 2
                            || !argument(arg.b()) || arg.b() == window || arg.b().checked_sub(1) == Some(window)
                            || !forwards(3, window, 1) {
                            return None;
                        }
                        Self::ForwardArg(ic, method, arg.b().into())
                    }
                    _ => return None,
                }
            }
            UnaryMisc if first.c() == crate::reg_bytecode::unary_misc::TYPEOF && param(first.b()) => {
                let test = ops.get(1)?;
                if !matches!(test.opcode(), Eq | Neq | StrictEq | StrictNeq) || !returns(2, test.a()) {
                    return None;
                }
                let constant = if test.b() == r { test.c() } else if test.c() == r { test.b() } else { return None };
                if !code.const_reg(constant.into())?.is_string() { return None; }
                Self::TypeTest { arg: first.b(), constant, negate: matches!(test.opcode(), Neq | StrictNeq) }
            }
            BitImm | BitAndK => return Self::masked_argument(code),
            AddI8 | Mul => return Self::arithmetic(code).or_else(|| Self::masked_argument(code)),
            Add | Sub | Div => return Self::arithmetic(code),
            _ => return None,
        })
    }

    // A chain of data reads and parameterless method calls, with at
    // most one final write. Only use temporaries defined by this code.
    // A call invalidates the entire overlapping part of the window.
    fn projection(code: &FunctionBytecode) -> Option<Self> {
        use crate::reg_bytecode::Opcode::*;
        if code.is_arrow() { return None; }
        let mut entries = 1u8;
        let mut defined = 0u8;
        let mut words = code.ops.iter();
        while let Some(w) = words.next() {
            let bit = |r: u8| 1u8.checked_shl(r.into());
            let read = |r: u8| (defined & bit(r)? != 0).then_some(());
            match w.opcode() {
                GetThisPropIC | GetPropIC => {
                    if w.opcode() == GetPropIC { read(w.b())?; }
                    defined |= bit(w.a())?;
                }
                GetThisMethodIC | GetMethodIC => {
                    if w.opcode() == GetMethodIC { read(w.b())?; }
                    let call = words.next()?;
                    if call.opcode() != Call || call.b() != w.a() || call.c() != 0 { return None; }
                    entries = entries.checked_add(1)?;
                    defined = (defined & (bit(w.a())? - 1)) | bit(call.a())?;
                }
                Ret => {
                    read(w.a())?;
                    return (entries > 1).then_some(Self::Projection { entries });
                }
                SetThisPropIC | SetPropIC => {
                    read(w.a())?;
                    if w.opcode() == SetPropIC { read(w.b())?; }
                    return (words.next()?.opcode() == RetUndef).then_some(Self::Projection { entries });
                }
                _ => return None,
            }
        }
        None
    }

    // Child calls are resolved each time and may only return a value
    // without reentry or effects. Reserve depth and fuel for the original
    // sequence so no safepoint or observable call can be skipped.
    #[inline(never)]
    fn project(vm: &Vm, func: FuncId, code: &FunctionBytecode, receiver: JsValue, entries: u8) -> Option<LeafResult> {
        use crate::reg_bytecode::Opcode::*;
        if entries > 1 && (vm.frames.len() + 1 >= vm.budget.max_call_depth
            || (vm.fuel & POLL_MASK) < u64::from(vm.jit_safepoint_threshold()) + u64::from(entries))
        {
            return None;
        }
        let mut values = [JsValue::UNDEFINED; u8::BITS as usize];
        let sites = &vm.heap.ic_tables[func.0 as usize];
        let mut words = code.ops.iter();
        while let Some(w) = words.next() {
            let (a, b, c) = (w.a() as usize, w.b() as usize, u16::from(w.c()));
            let (obj, ic) = match w.opcode() {
                GetThisPropIC | GetThisMethodIC => (receiver, w.bx()),
                GetPropIC | GetMethodIC => (values[b], c),
                SetPropIC => return Some(LeafResult::Store { ic: c, target: values[a], value: values[b], entries }),
                SetThisPropIC => return Some(LeafResult::Store { ic: w.bx(), target: receiver, value: values[a], entries }),
                Ret => return Some(LeafResult::Returned { value: values[a], entries }),
                _ => return None,
            };
            let field = vm.get_prop_at(func, sites, ic, obj)?;
            if matches!(w.opcode(), GetThisMethodIC | GetMethodIC) {
                let oid = field.as_obj()?;
                let ObjectKind::Closure { func, .. } = vm.heap.obj(oid).kind else { return None };
                let leaf = vm.heap.func(func).leaf()?;
                if matches!(leaf, Self::Projection { .. } | Self::Forward(..) | Self::ForwardArg(..)) { return None; }
                let LeafResult::Returned { value, entries: 1 } = leaf.result(vm, func, None, oid, obj, &[])? else {
                    return None;
                };
                values[words.next()?.a() as usize] = value;
            } else {
                values[a] = field;
            }
        }
        None
    }

    // Track the initialized temporaries of a short arithmetic expression
    // with one mask. Larger expressions use their ordinary call frame.
    fn expression(code: &FunctionBytecode) -> Option<Self> {
        use crate::reg_bytecode::Opcode::*;
        let mut assigned = 0u16;
        let mut object = None;
        let mut last = None;
        for w in &*code.ops {
            let dst = w.a();
            if w.opcode() == Ret {
                return (last == Some(dst)).then_some(Self::Expression(object));
            }
            if u16::from(dst) < code.param_count { return None; }
            let bit = 1u16.checked_shl(dst.into())?;
            last = None;
            match w.opcode() {
                GetThisPropIC if !code.is_arrow() => {}
                GetPropIC if u16::from(w.b()) < code.param_count => {
                    if object.replace(w.b()).is_some_and(|old| old != w.b()) { return None; }
                }
                Add | Sub | Mul | Div => {
                    let both = 1u16.checked_shl(w.b().into())? | 1u16.checked_shl(w.c().into())?;
                    if assigned & both != both { return None; }
                    last = Some(dst);
                }
                _ => return None,
            }
            assigned |= bit;
        }
        None
    }

    // No receiver can change during data-only reads. A non-number or
    // missing IC abandons the entire expression before any effect.
    #[inline(never)]
    fn eval_expression(vm: &Vm, func: FuncId, code: &FunctionBytecode, receiver: JsValue, arg: Option<JsValue>) -> Option<JsValue> {
        use crate::reg_bytecode::hot_op as op;
        let obj = |v: JsValue| vm.heap.objects.get(v.as_obj()?.0);
        let this = obj(receiver);
        let other = arg.and_then(obj);
        let sites = &vm.heap.ic_tables[func.0 as usize];
        let read = |object, ic| crate::ic::ic_get_object_fast(&vm.heap, sites, ic, object, vm.proto_epoch)?.as_number();
        let mut values = [0.0; u16::BITS as usize];
        for w in &*code.ops {
            let (a, b, c) = (w.a() as usize, w.b() as usize, w.c() as usize);
            values[a] = match w.op_u8() {
                op::GET_THIS_PROP_IC => read(this?, w.bx())?,
                op::GET_PROP_IC => read(other?, w.c().into())?,
                op::ADD => values[b] + values[c],
                op::SUB => values[b] - values[c],
                op::MUL => values[b] * values[c],
                op::DIV => values[b] / values[c],
                op::RET => return Some(JsValue::number(values[a])),
                _ => return None,
            };
        }
        None
    }

    // A guard followed by an immediate return. Only the fallthrough
    // path is a leaf. Coercion, an uninitialized local or a taken jump
    // re-enters the original function before any effect.
    #[inline(never)]
    fn early(vm: &Vm, code: &FunctionBytecode, args: &[JsValue], branch: crate::reg_bytecode::RegOp,
        result: Option<u8>,
    ) -> Option<JsValue> {
        use crate::reg_bytecode::Opcode::*;
        let input = |r: u8| {
            if u16::from(r) < code.param_count {
                Some(args.get(usize::from(r)).copied().unwrap_or(JsValue::UNDEFINED))
            } else {
                code.const_reg(r.into())
            }
        };
        let lhs = input(branch.a())?;
        let rhs = || input(branch.b());
        let matched = match branch.opcode() {
            JmpFalse => vm.truthy(lhs),
            JmpTrue => !vm.truthy(lhs),
            JmpNullish => !lhs.is_nullish(),
            JmpNotNullish => lhs.is_nullish(),
            JmpNotUndef => lhs.is_undefined(),
            JmpFalseEq => vm.loose_equals_plain(lhs, rhs()?)?,
            JmpFalseNeq => !vm.loose_equals_plain(lhs, rhs()?)?,
            JmpFalseStrictEq => vm.strict_equals(lhs, rhs()?),
            JmpFalseStrictNeq => !vm.strict_equals(lhs, rhs()?),
            JmpFalseLt => lhs.as_number()? < rhs()?.as_number()?,
            JmpFalseLe => lhs.as_number()? <= rhs()?.as_number()?,
            JmpFalseGt => lhs.as_number()? > rhs()?.as_number()?,
            JmpFalseGe => lhs.as_number()? >= rhs()?.as_number()?,
            _ => return None,
        };
        if !matched { return None; }
        match result { Some(slot) => input(slot), None => Some(JsValue::UNDEFINED) }
    }

    fn forward(vm: &Vm, receiver: JsValue, target: JsValue, args: &[JsValue], native: bool) -> Option<LeafResult> {
        // Fit both entries before the next safepoint. Any miss must still be
        // able to enter the wrapper with its original arguments.
        if vm.frames.len() + 1 >= vm.budget.max_call_depth
            || (vm.fuel & POLL_MASK) <= u64::from(vm.jit_safepoint_threshold()) + 1 {
            return None;
        }
        let oid = target.as_obj()?;
        let ObjectKind::Closure { func, .. } = vm.heap.obj(oid).kind else { return None };
        let (source, slot) = if native {
            let (_, source, slot) = vm.jit_compiled_slot(func)?;
            (Some(source), slot)
        } else {
            (None, vm.heap.func(func).leaf())
        };
        // Resolve the current target every time and never follow a chain.
        let leaf = match slot {
            None | Some(Self::Forward(..) | Self::ForwardArg(..) | Self::Projection { .. }) => return Some(LeafResult::NonLeafTarget),
            Some(leaf) => leaf,
        };
        let LeafResult::Returned { value, .. } = leaf.result(vm, func, source, oid, receiver, args)? else { return None };
        Some(LeafResult::Returned { value, entries: 2 })
    }

    /// The caller checks stack and frame limits. Leave the call untouched
    /// on a cache miss, a pending safepoint or a receiver that needs boxing.
    /// `source` is the bytecode installed native code was compiled from,
    /// which must still be current; the interpreter passes `None`, as it
    /// recognized the operation from the current bytecode itself.
    pub(crate) fn result(
        self,
        vm: &Vm,
        func: FuncId,
        source: Option<&Weak<FunctionBytecode>>,
        oid: ObjId,
        receiver: JsValue,
        args: &[JsValue],
    ) -> Option<LeafResult> {
        let code = vm.heap.func(func);
        if source.is_some_and(|source| source.as_ptr() != Rc::as_ptr(code))
            || (vm.fuel & POLL_MASK) <= u64::from(vm.jit_safepoint_threshold())
            || vm.fn_realm(oid) != vm.current_realm
        {
            return None;
        }
        let original = receiver;
        let receiver = vm.inline_receiver(receiver, code.strict() || code.is_arrow())?;
        let arg = |i: u16| args.get(i as usize).copied().unwrap_or(JsValue::UNDEFINED);
        let sites = vm.heap.ic_tables.get(func.0 as usize)?;
        macro_rules! prop {
            ($obj:expr, $ic:expr) => { vm.get_prop_at(func, sites, $ic, $obj) };
        }
        macro_rules! global_value {
            ($ic:expr) => { crate::ic::ic_get_global_fast(
                &vm.heap, &vm.global_lex, vm.global, vm.global_epoch, sites, $ic,
            ) };
        }
        macro_rules! field {
            ($obj:expr, $ic:expr) => { crate::ic::ic_get_object_fast(&vm.heap, sites, $ic, $obj, vm.proto_epoch) };
        }
        let numeric = |op, a, b, int32| {
            let v = crate::vm::fast_arith(op, a, b)?;
            if int32 {
                Some(JsValue::from_i32(v.as_int().or_else(|| v.as_number().map(crate::value::f64_to_int32))?))
            } else {
                Some(v)
            }
        };
        use crate::reg_bytecode::Opcode;
        let value = match self {
            Self::Binary { lhs, rhs, op, int32 } => numeric(op.opcode(), arg(lhs), arg(rhs), int32),
            Self::FieldArithmetic { ic, arg: i, op, mask } => {
                let v = numeric(op.opcode(), prop!(receiver, ic)?, arg(i.into()), mask.is_some())?;
                Some(match mask {
                    Some(k) => JsValue::from_i32(v.as_int()? & code.consts[k as usize].as_int()?),
                    None => v,
                })
            }
            Self::FieldTest { ic, mask, rhs, negate } => {
                let field = prop!(receiver, ic)?.as_int()?;
                let expected = code.const_reg(rhs.into())?.as_int()?;
                Some(JsValue::from_bool(((field & mask) == expected) ^ negate))
            }
            Self::FieldCompare { ic, global, member, negate, arms } => {
                let obj = vm.heap.objects.get(receiver.as_obj()?.0)?;
                let lhs = field!(obj, ic)?.as_int()?;
                let base = global_value!(global)?;
                let rhs = match member { Some(k) => prop!(base, k.into())?, None => base };
                let test = (lhs == rhs.as_int()?) ^ negate;
                match arms {
                    Some(slots) => field!(obj, slots[test as usize]),
                    None => Some(JsValue::from_bool(test)),
                }
            }
            Self::FlagOrEqual { ic, mask, other, rhs } => {
                let obj = vm.heap.objects.get(receiver.as_obj()?.0)?;
                let bits = field!(obj, ic)?.as_int()? & global_value!(mask)?.as_int()?;
                Some(JsValue::from_bool(bits != 0
                    || field!(obj, other)?.as_int()? == global_value!(rhs)?.as_int()?))
            }
            Self::Offset { lhs, amount, int32 } => numeric(Opcode::Add, arg(lhs), JsValue::from_i32(amount), int32),
            Self::Masked { arg: i, scale, offset, mask } => {
                let mut n = arg(i.into()).as_int()?;
                if let Some(k) = scale {
                    n = n.checked_mul(code.const_reg(k.into())?.as_int()?)?;
                }
                Some(JsValue::from_i32(n.wrapping_add(i32::from(offset)) & mask))
            }
            Self::MaskTest { arg: i, mask, rhs, negate } => {
                let n = arg(i.into()).as_int()?;
                let expected = code.const_reg(rhs.into())?.as_int()?;
                Some(JsValue::from_bool(((n & mask) == expected) ^ negate))
            }
            Self::Projection { entries } => {
                if source.is_some() || !original.is_object() { return None; }
                return Self::project(vm, func, code, receiver, entries);
            }
            Self::Assign { ic, input } => {
                return Some(LeafResult::Store { ic, target: original, value: arg(input.into()), entries: 1 });
            }
            Self::Update { read, global, op, write } => {
                let (x, y) = (prop!(receiver, read)?, global_value!(global)?);
                let value = match op {
                    Opcode::BitAnd => JsValue::from_i32(x.as_int()? & y.as_int()?),
                    Opcode::BitOr => JsValue::from_i32(x.as_int()? | y.as_int()?),
                    Opcode::BitXor => JsValue::from_i32(x.as_int()? ^ y.as_int()?),
                    _ => crate::vm::fast_arith(op, x, y)?,
                };
                return Some(LeafResult::Store { ic: write, target: original, value, entries: 1 });
            }
            Self::Early { branch, result } => Self::early(vm, code, args, branch, result),
            Self::Bool(b) => Some(JsValue::from_bool(b)),
            Self::Undefined => Some(JsValue::UNDEFINED),
            Self::Arg(i) => Some(arg(i)),
            Self::ArgProp(i, ic) => prop!(arg(i), ic),
            Self::TypeTest { arg: i, constant, negate } => {
                let kind = vm.jit_typeof(arg(i.into()));
                Some(JsValue::from_bool(vm.strict_equals(kind, code.const_reg(constant.into())?) ^ negate))
            }
            Self::Field(ic) => prop!(receiver, ic),
            Self::Expression(i) => Self::eval_expression(vm, func, code, receiver, i.map(|i| arg(i.into()))),
            Self::Nested(ic, next) => prop!(prop!(receiver, ic)?, next),
            Self::Indexed(ic, i) => vm.jit_fast_get_elem(prop!(receiver, ic)?, arg(i)),
            Self::Forward(field, method) => {
                let inner = prop!(receiver, field)?;
                return Self::forward(vm, inner, prop!(inner, method)?, &[], source.is_some());
            }
            Self::ForwardArg(field, method, i) => {
                let inner = prop!(receiver, field)?;
                return Self::forward(vm, inner, prop!(inner, method)?, &[arg(i)], source.is_some());
            }
        }?;
        Some(LeafResult::Returned { value, entries: 1 })
    }
}

/// What an instruction does with the property its cache names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PropAccess {
    Get,
    Set,
    /// Makes an own property, whatever the prototypes hold.
    Define,
}

/// The property IC an instruction uses.
pub fn prop_ic_site(insn: &Insn) -> Option<(u16, PropAccess)> {
    use crate::reg_bytecode::Opcode::*;
    use PropAccess::*;
    match insn.op {
        GetPropIC | GetMethodIC => Some((insn.c as u16, Get)),
        SetPropIC => Some((insn.c as u16, Set)),
        DefinePropIC => Some((insn.c as u16, Define)),
        GetThisPropIC | GetThisMethodIC => Some((insn.b as u16, Get)),
        SetThisPropIC => Some((insn.b as u16, Set)),
        _ => None,
    }
}

/// The cache rows of native code for `code`: `JIT_IC_WAYS` for each of its sites.
pub fn jit_ic_rows(code: &FunctionBytecode) -> usize {
    use crate::reg_bytecode::Opcode::{GetGlobalIC, SetGlobalIC};
    let cached = |insn: &Insn| prop_ic_site(insn).is_some() || matches!(insn.op, GetGlobalIC | SetGlobalIC);
    if crate::reg_bytecode::insns(&code.ops).any(|(_, insn)| cached(&insn)) {
        code.ic_atoms.len() * JIT_IC_WAYS
    } else {
        0
    }
}

pub const JIT_FN_STRICT: u16 = 1 << 0;
pub const JIT_FN_ARROW: u16 = 1 << 1;
pub const JIT_FN_USES_ARGS: u16 = 1 << 2;
pub const JIT_FN_MUTATES_PARAM: u16 = 1 << 3;
pub const JIT_FN_FAST_CALL: u16 = 1 << 4;
pub const JIT_FN_FAST_CTOR: u16 = 1 << 5;
pub const JIT_FN_TIER2: u16 = 1 << 6;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct JitDispatchEntry {
    pub fast_entry: *const u8,
    pub osr_entry: *const u8,
    pub ics: *const JitMonoIc,
    pub tier2_data: *const u64,
    pub param_count: u16,
    pub frame_size: u16,
    pub max_slots: u16,
    pub flags: u16,
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(size_of::<JitDispatchEntry>() == 40);

impl JitDispatchEntry {
    fn new(code: &FunctionBytecode, native: &JitInstallation, ics: &[JitMonoIc]) -> Self {
        use crate::bytecode::FuncKind;
        let mut flags = 0;
        if code.strict() { flags |= JIT_FN_STRICT; }
        if code.is_arrow() { flags |= JIT_FN_ARROW; }
        if code.uses_arguments() { flags |= JIT_FN_USES_ARGS; }
        if code.mutates_param() { flags |= JIT_FN_MUTATES_PARAM; }
        if !code.is_async() && !code.is_generator() {
            if matches!(code.kind, FuncKind::Normal | FuncKind::Method) { flags |= JIT_FN_FAST_CALL; }
            if code.kind == FuncKind::Normal && !code.is_arrow() { flags |= JIT_FN_FAST_CTOR; }
        }
        Self {
            fast_entry: native.entry,
            osr_entry: std::ptr::null(),
            tier2_data: std::ptr::null(),
            ics: if ics.is_empty() { std::ptr::null() } else { ics.as_ptr() },
            param_count: code.param_count,
            frame_size: code.frame_size,
            max_slots: native.max_slots,
            flags,
        }
    }
}

/// A hint for selecting the call sequence after a method load. The
/// register may be reassigned, and other heaps may use different methods.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum JitMethod {
    General,
    Field,
    Array,
    Native,
    Exec,
}

/// A candidate method body. The caller must still check the live target.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum JitMethodHint {
    Known(JitMethod),
    ArrayField,
    LeafCall(u8),
}

/// Warming interpreter sites guide code layout only. A shared image must
/// still check the running heap's rows on every access.
#[derive(Clone, Copy)]
pub struct JitProfile<'a> {
    heap: &'a GcHeap,
    func: FuncId,
    /// An active register held a typed view, or there is no frame sample.
    pub typed_elements: bool,
}

impl<'a> JitProfile<'a> {
    /// Only these locals can be accessed by a child during reentry.
    /// Lazy compilation preserves the stub's capture descriptors. The
    /// parent instructions alone cannot prove this across heaps.
    pub fn captured_locals(self) -> Option<u64> {
        let code = self.heap.func(self.func);
        if code.children.is_empty() || !code.mapped_params().is_empty()
            || usize::from(code.frame_size) > crate::reg_bytecode::MAX_TRACKED_REGS {
            return None;
        }
        let mut mask = 0;
        for &child in &code.children {
            for d in &self.heap.func(child).upvalue_descs {
                if d.is_local {
                    if d.index >= code.const_base { return None; }
                    mask |= 1u64 << d.index;
                }
            }
        }
        Some(mask)
    }

    fn site(self, ic: u16) -> Option<&'a IcSite> {
        self.heap.ic_tables.get(self.func.0 as usize)?.get(ic as usize)
    }

    /// Before the first execution an empty site has no predictive value.
    pub fn cold(self, ic: u16) -> bool {
        matches!(self.site(ic), Some(IcSite::Empty))
            && self.heap.jit_meta.get(self.func.0 as usize).is_some_and(|meta| meta.hot_count > 1)
    }

    pub fn access(self, ic: u16) -> Option<JitAccess> {
        let site = self.site(ic)?;
        let IcSite::Poly { len, entries } = site else { return Self::access_kind(site) };
        let (first, rest) = entries.get(..*len as usize)?.split_first()?;
        let kind = Self::access_kind(first)?;
        rest.iter().all(|e| Self::access_kind(e) == Some(kind)).then_some(kind)
    }

    fn access_kind(site: &IcSite) -> Option<JitAccess> {
        use JitAccess::*;
        Some(match *site {
            IcSite::OwnData { slot, .. } => if usize::from(slot) < INLINE_SLOTS { Own } else { Overflow },
            IcSite::SetOwnWritable { slot, .. } => if usize::from(slot) < INLINE_SLOTS { SetOwn } else { SetOverflow },
            IcSite::SetTransitionAdd { slot, .. } if usize::from(slot) < INLINE_SLOTS + OVERFLOW_SLOTS =>
                if usize::from(slot) < INLINE_SLOTS { Add } else { AddOverflow },
            IcSite::ProtoData { .. } | IcSite::ArrayProto { .. }
            | IcSite::PrimProto { prim_kind: crate::ic::STRING_KIND, .. } => Inherited,
            IcSite::ProtoGetter { .. } => Getter,
            IcSite::ProtoSetter { .. } => Setter,
            _ => return None,
        })
    }

    pub fn array_length(self, ic: u16) -> bool {
        matches!(self.site(ic), Some(IcSite::ArrayLength))
    }

    pub fn inherited_data(self, ic: u16) -> bool {
        matches!(self.site(ic), Some(IcSite::ProtoData { .. }))
    }

    /// The VM guards these reads without a corresponding native slot.
    pub fn vm_only_read(self, ic: u16) -> bool {
        matches!(self.site(ic), Some(IcSite::Absent { .. } | IcSite::DictionaryData { .. }))
    }

    /// The first overflow property must allocate storage. Later additions
    /// beyond the initialized cells must grow the backing vector in Rust.
    pub fn vm_only_define(self, ic: u16) -> bool {
        matches!(self.site(ic), Some(&IcSite::SetTransitionAdd { slot, .. })
            if usize::from(slot) == INLINE_SLOTS || usize::from(slot) >= INLINE_SLOTS + OVERFLOW_SLOTS)
    }

    /// Predicted byte displacement only. Check it against the live row.
    pub fn inline_offset(self, ic: u16) -> Option<usize> {
        let (IcSite::OwnData { slot, .. } | IcSite::SetOwnWritable { slot, .. }) = *self.site(ic)? else { return None };
        let slot = usize::from(slot);
        (slot < INLINE_SLOTS).then_some(INLINE_SLOTS_OFFSET + slot * size_of::<JsValue>())
    }

    pub fn method(self, ic: u16) -> JitMethod {
        match self.method_hint(ic) {
            JitMethodHint::Known(method) => method,
            _ => JitMethod::General,
        }
    }

    pub fn method_hint(self, ic: u16) -> JitMethodHint {
        let Some(site) = self.site(ic) else { return JitMethodHint::Known(JitMethod::Field) };
        let IcSite::Poly { len, entries } = site else { return self.method_for(site) };
        let mut hints = entries[..*len as usize].iter().map(|e| self.method_for(e));
        if let Some(first) = hints.next() {
            if hints.all(|other| other == first) { return first; }
        }
        JitMethodHint::Known(JitMethod::Field)
    }

    fn method_for(self, site: &IcSite) -> JitMethodHint {
        use JitMethod::*;
        use JitMethodHint::*;
        let (holder, slot) = match *site {
            IcSite::ProtoData { holder, holder_slot, .. } => (holder, holder_slot),
            IcSite::ArrayProto { kind: crate::ic::ReceiverKind::Array, .. } => return Known(Array),
            IcSite::PrimProto { .. } => return Known(Native),
            _ => return Known(Field),
        };
        let Some(o) = self.heap.objects.get(holder.0) else { return Known(General) };
        let Some(target) = o.slot_or_hole(slot.into()).as_obj() else { return Known(General) };
        match self.heap.objects.get(target.0).map(|o| &o.kind) {
            // The native helper checks the live function. Leave forwarding
            // methods on the path that can link their JS receiver directly.
            Some(ObjectKind::NativeFn { name, .. }) if !matches!(*name, Atom::CALL | Atom::APPLY) => Known(Native),
            Some(ObjectKind::Closure { func, .. }) => {
                let code = self.heap.func(*func);
                let leaf = code.leaf();
                match leaf.and_then(|leaf| JitFieldOp::for_leaf(code, leaf)) {
                    Some(_) => Known(Field),
                    None if leaf.and_then(|leaf| JitArrayOp::for_leaf(code, leaf)).is_some() => ArrayField,
                    None => match leaf {
                        Some(Leaf::FieldCompare { .. } | Leaf::FlagOrEqual { .. }) => LeafCall(1),
                        Some(Leaf::Forward(..) | Leaf::ForwardArg(..)) => LeafCall(2),
                        _ => Known(General),
                    },
                }
            }
            _ => Known(General),
        }
    }
}

/// Heap-local operands of a specialization. A shared image retains only
/// the kinds of the checks and the offsets into this table.
#[derive(Default)]
pub struct Tier2WeakDeps {
    pub shapes: Box<[crate::value::ShapeId]>,
    pub objects: Box<[ObjId]>,
    pub funcs: Box<[FuncId]>,
}

pub struct Tier2Data {
    pub words: Box<[u64]>,
    pub deps: Tier2WeakDeps,
}

impl Tier2Data {
    pub fn bytes(&self) -> usize {
        size_of::<Self>() + 8 * self.words.len()
            + 4 * (self.deps.shapes.len() + self.deps.objects.len() + self.deps.funcs.len())
    }
}

/// A snapshot borrowed only for the synchronous compilation request.
#[derive(Clone, Copy)]
pub struct Tier2Profile<'a> {
    pub vm: &'a Vm,
    pub registers: &'a [JsValue],
    pub pc: u32,
    pub widened: bool,
    pub retrying: bool,
    closure: ObjId,
    sites: JitProfile<'a>,
}

pub enum Tier2Property {
    Own { shape: crate::value::ShapeId, slot: u16, write: bool },
    Poly(Vec<(crate::value::ShapeId, u16)>),
    Prototypes(Vec<(crate::value::ShapeId, ObjId, ObjId, u16)>),
    Inherited { shape: crate::value::ShapeId, proto: ObjId, holder: ObjId, slot: u16, array: bool },
    Length,
}

impl<'a> Tier2Profile<'a> {
    /// The operand window is virtual until the child takes a side exit.
    pub fn child(self, closure: ObjId) -> Option<Self> {
        let vm = self.vm;
        if !vm.heap.is_live_obj(closure) || vm.fn_realm(closure) != vm.current_realm { return None; }
        let func = vm.closure_func(closure)?;
        if !vm.jit_closure_ready(closure) { return None; }
        let sites = JitProfile { heap: &vm.heap, func, typed_elements: true };
        if vm.heap.ic_tables.get(func.0 as usize)?.len() != vm.heap.func(func).ic_atoms.len() { return None; }
        Some(Self { vm, sites, closure, registers: &[], pc: 0, widened: self.widened, retrying: self.retrying })
    }

    /// Predict a native string method from the VM site even when the
    /// baseline image has not installed a native row for this access.
    pub fn string_method(self, ic: u16) -> Option<ObjId> {
        let vm = self.vm;
        let IcSite::PrimProto { prim_kind: crate::ic::STRING_KIND, realm, epoch, holder, holder_slot } =
            *self.sites.site(ic)? else { return None };
        if realm != vm.current_realm.0 || epoch != vm.jit_proto_epoch() { return None; }
        let callee = vm.heap.objects.get(holder.0)?.slot_or_hole(holder_slot.into());
        let target = callee.as_obj()?;
        (vm.heap.is_live_obj(target) && vm.fn_realm(target) == vm.current_realm && vm.jit_is_in_place_callee(callee))
            .then_some(target)
    }

    pub fn method_targets(self, ic: u16) -> impl Iterator<Item = ObjId> + 'a {
        let entries = match self.sites.site(ic) {
            Some(IcSite::Poly { len, entries }) => &entries[..*len as usize],
            Some(site) => std::slice::from_ref(site),
            None => &[],
        };
        entries.iter().filter_map(move |site| {
            let IcSite::ProtoData { holder, holder_slot, epoch, .. } = *site else { return None };
            if epoch != self.vm.jit_proto_epoch() { return None; }
            self.vm.heap.objects.get(holder.0)?.slot_or_hole(holder_slot.into()).as_obj()
        })
    }

    pub fn upvalue(self, index: usize) -> Option<JsValue> {
        let id = *self.vm.heap.capture_cells(self.closure).get(index)?;
        match self.vm.heap.upvalue(id) {
            Upvalue::Closed(v) => Some(v),
            Upvalue::Open(slot) => self.vm.stack.get(slot).copied(),
        }
    }

    pub fn call_targets(self, pc: usize) -> impl Iterator<Item = (ObjId, bool)> + 'a {
        self.vm.heap.jit_meta.get(self.func().0 as usize)
            .and_then(|meta| meta.call_targets.as_deref()).into_iter().flatten()
            .filter(move |t| t.pc as usize == pc).map(|t| (t.closure, t.by_func))
    }

    pub fn func(self) -> FuncId { self.sites.func }

    pub fn has_direct_init(self, callee: JsValue) -> bool {
        callee.as_obj().is_some_and(|ctor| self.vm.has_direct_init(ctor))
    }

    /// Only a site with an explicit writable proof in every way
    /// can use the polymorphic store path.
    pub fn poly_write(self, ic: u16) -> Option<Vec<(crate::value::ShapeId, u16)>> {
        let IcSite::Poly { len, entries } = self.sites.site(ic)? else { return None };
        entries[..usize::from(*len)].iter().map(|entry| match *entry {
            IcSite::SetOwnWritable { shape, slot } => Some((shape, slot)),
            _ => None,
        }).collect()
    }

    pub fn property(self, ic: u16) -> Option<Tier2Property> {
        use Tier2Property::*;
        let entry = self.sites.site(ic)?;
        Some(match *entry {
            IcSite::OwnData { shape, slot } => Own { shape, slot, write: false },
            IcSite::Poly { len, ref entries } => {
                let entries = &entries[..len as usize];
                let mut ways = Vec::with_capacity(len.into());
                let mut protos = Vec::new();
                for entry in entries {
                    match *entry {
                        IcSite::OwnData { shape, slot } => ways.push((shape, slot)),
                        IcSite::ProtoData { receiver_shape, receiver_proto, epoch, holder, holder_slot }
                            if epoch == self.vm.jit_proto_epoch() && self.vm.heap.objects.get(holder.0)?.is_proto() =>
                            protos.push((receiver_shape, receiver_proto, holder, holder_slot)),
                        _ => return None,
                    }
                }
                if protos.is_empty() { Poly(ways) }
                else if ways.is_empty() { Prototypes(protos) }
                else { return None; }
            }
            IcSite::SetOwnWritable { shape, slot } => Own { shape, slot, write: true },
            IcSite::ArrayLength => Length,
            IcSite::ProtoData { receiver_shape, receiver_proto, epoch, holder, holder_slot }
            | IcSite::ArrayProto { receiver_shape, receiver_proto, epoch, holder, holder_slot, kind: crate::ic::ReceiverKind::Array }
                if epoch == self.vm.jit_proto_epoch() && self.vm.heap.objects.get(holder.0)?.is_proto() =>
                Inherited { shape: receiver_shape, proto: receiver_proto, holder, slot: holder_slot,
                    array: matches!(entry, IcSite::ArrayProto { .. }) },
            _ => return None,
        })
    }

    /// Only a live, same-realm JS leaf with a monomorphic own field.
    /// Its closure, shape and realm must all be checked by the caller.
    pub fn masked_field(self, holder: ObjId, slot: u16) -> Option<(ObjId, crate::value::ShapeId, u16, i32)> {
        let vm = self.vm;
        let callee = vm.heap.obj(holder).slot_or_hole(slot.into());
        let id = callee.as_obj().filter(|id| vm.heap.is_live_obj(*id))?;
        let target = vm.jit_callee(callee)?;
        if target.field_op != JitFieldOp::AddMasked { return None; }
        let func = vm.closure_func(id)?;
        let Leaf::FieldArithmetic { ic, .. } = vm.heap.func(func).leaf()? else { return None };
        let sites = JitProfile { heap: &vm.heap, func, typed_elements: true };
        let IcSite::OwnData { shape, slot } = *sites.site(ic)? else { return None };
        Some((id, shape, slot, target.mask))
    }

    /// The loaded callee must still compare equal at the call instruction.
    pub fn intrinsic(self, ic: u16, property: &Tier2Property) -> Option<(&'static str, ObjId)> {
        self.intrinsic_hint(ic, Some(property))
    }

    /// Include methods whose interpreter sites have not observed a read yet.
    pub fn intrinsic_hint(self, ic: u16, property: Option<&Tier2Property>) -> Option<(&'static str, ObjId)> {
        let vm = self.vm;
        let key = *vm.heap.func(self.sites.func).ic_atoms.get(ic as usize)?;
        let own = |id: ObjId, key: Atom| {
            let obj = vm.heap.objects.get(id.0)?;
            let slot = vm.heap.shapes.get(obj.shape()).find(key)?;
            obj.slot_or_hole(slot).as_obj()
        };
        let (target, array) = match property {
            Some(&Tier2Property::Inherited { holder, slot, array: true, .. }) =>
                (vm.heap.obj(holder).slot_or_hole(slot.into()).as_obj()?, true),
            Some(Tier2Property::Own { write: false, .. }) =>
                (own(own(vm.global, vm.atoms.lookup("Math")?)?, key)?, false),
            None if matches!(self.sites.site(ic), Some(IcSite::Empty)) =>
                (own(vm.realm.array_proto, key)?, true),
            _ => return None,
        };
        if !vm.heap.is_live_obj(target) || vm.fn_realm(target) != vm.current_realm { return None; }
        let callee = JsValue::from_obj(target);
        let name = if array { crate::builtins::in_place::array_method(vm, callee)? }
            else { crate::builtins::math::numeric_name(vm, callee)? };
        Some((name, target))
    }
}

/// No executable-memory operations are performed by the interpreter. A pool
/// belongs to just one heap and is never part of a cloned realm template.
pub trait JitPool {
    fn compile(self: Rc<Self>, func: FuncId, code: &FunctionBytecode, active: bool, remaining: usize)
        -> Option<JitInstallation>;
    fn compile_profiled(self: Rc<Self>, func: FuncId, code: &FunctionBytecode, active: bool, remaining: usize,
        _profile: JitProfile<'_>) -> Option<JitInstallation>
    {
        self.compile(func, code, active, remaining)
    }
    /// False only for a permanent property of the bytecode. Stack and
    /// memory pressure can change between attempts.
    fn retry_compile(&self, _code: &FunctionBytecode) -> bool { true }
    fn compile_tier2(self: Rc<Self>, _func: FuncId, _code: &FunctionBytecode, _active: bool, _remaining: usize,
        _profile: Tier2Profile<'_>) -> Option<JitInstallation> { None }
    fn tier2_threshold(&self) -> u16 { 4 }
    /// Growth of the re-sampling interval after a declined promotion.
    fn tier2_retry_factor(&self) -> u32 { 2 }
    fn mapped_bytes(&self) -> usize;
    fn reclaim_retired(&self);
}

/// The backend-private allocation owns the slab registration. The public,
/// shareable function handle alone cannot keep a stale entry executable.
pub struct JitInstallation {
    counted: Cell<bool>,
    /// Keep a short call in the current interpreter register window.
    /// A native caller can still link directly to the entry.
    pub prefer_window: bool,
    pub tier2: Option<Box<Tier2Data>>,
    pub func: Arc<dyn JsJitFunc>,
    allocation: Option<Box<dyn std::any::Any>>,
    entry: *const u8,
    max_slots: u16,
}

impl JitInstallation {
    pub fn new(func: Arc<dyn JsJitFunc>, allocation: Option<Box<dyn std::any::Any>>, entry: *const u8, max_slots: u16) -> Self {
        Self { func, allocation, entry, max_slots, prefer_window: false, tier2: None, counted: Cell::new(false) }
    }

    fn bytes(&self) -> usize {
        self.func.estimated_bytes() + self.tier2.as_ref().map_or(0, |d| d.bytes())
    }

    /// Retire the last registration now. Keep the handle until accounting is
    /// published because a custom backend's destructor can unwind.
    fn release(self: Rc<Self>) -> Option<Arc<dyn JsJitFunc>> {
        let entry = Rc::try_unwrap(self).ok()?;
        drop(entry.allocation);
        Some(entry.func)
    }
}

struct CallTarget {
    pc: u32,
    func: FuncId,
    closure: ObjId,
    by_func: bool,
}

#[derive(Default)]
pub(crate) struct JitFuncMeta {
    call_targets: Option<Box<Vec<CallTarget>>>,
    installed: Option<Rc<JitInstallation>>,
    tier1_fallback: Option<Rc<JitInstallation>>,
    tier2_ticks: u16,
    deopt_count: u16,
    deopt_pc: u32,
    failed_profiles: u8,
    unsupported: bool,
    retired: bool,
    source: Weak<FunctionBytecode>,
    pub(crate) leaf: Option<Leaf>,
    hot_count: u32,
    compile_at: u32,
    /// Age is measured in collection epochs. A cached direct callee must
    /// be looked up again after every collection.
    last_entry: Cell<u64>,
    retry_epoch: u64,
    retry_delay: u32,
    retry_in: u32,
}

impl JitFuncMeta {
    /// Count a cold entry in the interpreter's register window. The entry
    /// that reaches a threshold belongs to the dispatcher, which can compile.
    #[inline]
    pub(crate) fn warming(&mut self, backend: &dyn JsJitBackend, epoch: u64) -> bool {
        if self.unsupported { return true; }
        if let Some(native) = &self.installed { return native.prefer_window; }
        if self.retry_in != 0 && self.retry_epoch == epoch {
            self.retry_in -= 1;
            return true;
        }
        let next = self.hot_count.saturating_add(1);
        let threshold = if self.compile_at == 0 { backend.hot_threshold() } else { self.compile_at };
        if next >= threshold { return false; }
        self.hot_count = next;
        true
    }

    fn guard_miss(&mut self, pc: u32) -> bool {
        let repeated = self.deopt_count != 0 && self.deopt_pc == pc;
        self.deopt_pc = pc;
        self.deopt_count += 1;
        if !repeated && self.deopt_count < 16 { return false; }
        self.failed_profiles += 1;
        self.deopt_count = 0;
        self.retry_delay = 0;
        true
    }

    fn retire_profile(&mut self, epoch: u64) {
        self.retired = true;
        self.tier2_ticks = 0;
        // A dead weak operand says nothing about the guards. Keep the
        // profile and its misses. Back off if images die on the first GC.
        if self.retry_epoch != epoch { self.retry_delay = 0; }
        self.retry_in = self.retry_delay;
    }
}

#[derive(Default)]
pub(crate) struct JitEpoch {
    jit_activation_depth: OnceCell<Rc<Cell<u32>>>,
    pool: Option<Rc<dyn JitPool>>,
    detached: Vec<Rc<JitInstallation>>,
    retired_pools: Vec<Rc<dyn JitPool>>,
    pending: bool,
    dispatch_changes: u64,
}

impl JitEpoch {
    fn depth(&self) -> u32 {
        self.jit_activation_depth.get().map_or(0, |depth| depth.get())
    }
}

pub(crate) struct JitActivation(Rc<Cell<u32>>);

impl Drop for JitActivation {
    fn drop(&mut self) {
        self.0.set(self.0.get() - 1);
    }
}

/// What native code does once a cache row matches the receiver.
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JitAccess {
    Empty,
    /// Reads the receiver at byte `slot`.
    Own,
    /// Reads the receiver's overflow storage at byte `slot`.
    Overflow,
    /// Reads a property of a prototype by holder and slot ID.
    Inherited,
    /// Reads the live getter from the prototype's guarded accessor pair.
    Getter,
    /// Reads the setter from the same kind of guarded pair.
    Setter,
    SetOwn,
    SetOverflow,
    /// Gives the receiver the shape `next` and writes it at byte `slot`.
    Add,
    /// Appends at byte `slot` of the initialized overflow prefix.
    AddOverflow,
    /// Reads a script-level lexical binding by index.
    Lexical,
    /// Reads a property of the global object by holder and slot ID.
    Global,
    SetLexical,
    SetGlobal,
}

/// Four receiver shapes per site. Further reads use the shared table.
pub const JIT_IC_WAYS: usize = 4;

/// Rows that the sites with more kinds of receivers than that share, for reads. Each has the
/// property's name in `next`, and its place is `jit_shared_row`.
pub const JIT_SHARED_ROWS: usize = 1 << JIT_SHARED_BITS;
pub const JIT_SHARED_BITS: u32 = 9;
pub const JIT_SHARED_MIX: u64 = 0x9E37_79B9_7F4A_7C15;

fn jit_shared_row(key: u64, atom: Atom) -> usize {
    ((key ^ u64::from(atom.0)).wrapping_mul(JIT_SHARED_MIX) >> (64 - JIT_SHARED_BITS)) as usize
}

/// The first word of an object: its prototype, and `shape_flags` above it.
const fn header(proto: u32, shape_flags: u32) -> u64 {
    (shape_flags as u64) << 32 | proto as u64
}

const _: () = assert!(std::mem::offset_of!(JsObject, proto_raw) == 0 && std::mem::offset_of!(JsObject, shape_flags) == 4);

/// Stands for the header of a string in the realm `realm`. No object has that shape.
const fn string_header(realm: u16) -> u64 {
    header(realm as u32, u32::MAX)
}

/// The part of a header that names an object's prototype and shape, and nothing else.
pub const JIT_SHAPE_MASK: u64 = header(u32::MAX, SHAPE_ID_MASK);

pub(crate) fn shape_header(proto: ObjId, shape: crate::value::ShapeId) -> u64 {
    header(proto.0, shape.0)
}

/// What the key of a row that reads, or one that writes, holds of the receiver's header.
pub const JIT_READ_MASK: u64 = header(u32::MAX, IC_OWN_MASK);
pub const JIT_WRITE_MASK: u64 = header(u32::MAX, IC_ADD_MASK);

/// Pack a holder and slot into a single operand. Lexical bindings use
/// ObjId::NONE. No cached row borrows storage from an arena or binding table.
pub fn held_slot(holder: ObjId, slot: u32) -> u64 {
    (u64::from(holder.0) << 32) | u64::from(slot)
}

/// The receiver's masked header must match `key` and any nonzero epoch
/// must match the VM's. Own properties use byte displacements. Inherited
/// data and globals use `held_slot` IDs. Getter and setter rows hold the
/// tagged accessor ID, never a callback or pointer into the pair.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct JitMonoIc {
    pub key: u64,
    /// `Vm::jit_proto_epoch`, or for a global `Vm::jit_global_epoch`.
    pub epoch: u64,
    pub slot: u64,
    pub access: JitAccess,
    /// The VM's atom on reads, or the destination shape on a transition.
    pub next: u32,
}

impl JitMonoIc {
    /// Matches no object.
    const EMPTY: Self = Self { key: u64::MAX, epoch: 0, slot: 0, access: JitAccess::Empty, next: 0 };

    /// A row for the receiver's slot `slot`.
    fn own(key: u64, slot: u16, [inline, overflow]: [JitAccess; 2]) -> Self {
        let slot = usize::from(slot);
        let (access, slot) = if slot < INLINE_SLOTS {
            (inline, INLINE_SLOTS_OFFSET + slot * size_of::<JsValue>())
        } else {
            (overflow, (slot - INLINE_SLOTS) * size_of::<JsValue>())
        };
        Self { key, access, slot: slot as u64, ..Self::EMPTY }
    }

    /// The shape of its receivers.
    fn shape(&self) -> usize {
        ((self.key >> 32) as u32 & SHAPE_ID_MASK) as usize
    }
}

impl Default for JitMonoIc {
    fn default() -> Self {
        Self::EMPTY
    }
}

/// Stage capacity growth outside the VM tables until the entire candidate fits. A failed
/// compilation drops these buffers without changing the resident IC tables.
struct TableGrowth<T> {
    storage: Vec<T>,
    len: usize,
    added: usize,
}

impl<T: Default> TableGrowth<T> {
    fn prepare(old_cap: usize, len: usize, available: usize) -> Option<Self> {
        let mut storage = Vec::new();
        let mut added = 0;
        if len > old_cap {
            let size = std::mem::size_of::<T>();
            let max_cap = old_cap.saturating_add(available / size);
            if len > max_cap {
                return None;
            }
            storage.try_reserve_exact(old_cap.saturating_mul(2).max(len).min(max_cap)).ok()?;
            if storage.capacity() > max_cap {
                return None;
            }
            added = (storage.capacity() - old_cap) * size;
        }
        Some(Self { storage, len, added })
    }

    fn install(mut self, table: &mut Vec<T>) {
        if self.added != 0 {
            self.storage.append(table);
            *table = self.storage;
        }
        if table.len() < self.len {
            table.resize_with(self.len, T::default);
        }
    }
}

impl GcHeap {
    pub(crate) fn jit_table_bytes(&self) -> usize {
        self.jit_table.capacity() * size_of::<JitDispatchEntry>()
            + self.jit_meta.capacity() * size_of::<JitFuncMeta>()
            + self.jit_meta.iter().filter_map(|m| m.call_targets.as_deref())
                .map(|v| size_of::<Vec<CallTarget>>() + v.capacity() * size_of::<CallTarget>()).sum::<usize>()
            + self.jit_ic_caches.capacity() * size_of::<Vec<JitMonoIc>>()
            + self.jit_ic_row_bytes
            + self.jit_shared_rows.capacity() * size_of::<JitMonoIc>()
            + self.jit_epoch.detached.capacity() * size_of::<Rc<JitInstallation>>()
            + self.jit_epoch.retired_pools.capacity() * size_of::<Rc<dyn JitPool>>()
    }

    fn installations(&self) -> impl Iterator<Item = &Rc<JitInstallation>> {
        self.jit_meta.iter().flat_map(|m| m.installed.iter().chain(&m.tier1_fallback)).chain(&self.jit_epoch.detached)
    }

    fn recompute_jit_bytes(&mut self) {
        // Only a cached backend can share a single installation across slots.
        // Count it once, including when a callback has detached the backend.
        for native in self.installations() {
            native.counted.set(false);
        }
        let code = self.installations().filter(|n| !n.counted.replace(true))
            .map(|n| n.bytes()).sum::<usize>();
        self.jit_bytes = self.jit_table_bytes() + code + self.jit_mapped_bytes();
    }

    pub fn jit_mapped_bytes(&self) -> usize {
        self.jit_epoch.pool.iter().chain(&self.jit_epoch.retired_pools)
            .map(|p| p.mapped_bytes()).sum()
    }

    #[inline]
    pub(crate) fn push_active_jit(&self, _: &Arc<dyn JsJitFunc>) -> JitActivation {
        let depth = self.jit_epoch.jit_activation_depth.get_or_init(Rc::default);
        depth.set(depth.get().checked_add(1).expect("too many JIT activations"));
        JitActivation(depth.clone())
    }

    #[inline]
    pub(crate) fn pop_active_jit(&mut self, activation: JitActivation) {
        drop(activation);
        if self.jit_epoch.pending && self.jit_epoch.depth() == 0 {
            self.finish_jit_epoch();
        }
    }

    fn finish_jit_epoch(&mut self) {
        let epoch = &mut self.jit_epoch;
        debug_assert_eq!(epoch.depth(), 0);
        epoch.pending = false;
        let removed: Vec<_> = std::mem::take(&mut epoch.detached).into_iter()
            .filter_map(JitInstallation::release).collect();
        if let Some(pool) = &epoch.pool {
            pool.reclaim_retired();
        }
        epoch.retired_pools.retain(|p| {
            p.reclaim_retired();
            p.mapped_bytes() != 0
        });
        epoch.retired_pools.shrink_to_fit();
        self.recompute_jit_bytes();
        drop(removed);
    }

    pub(crate) fn clear_jit_slots(&mut self) {
        let cleared = std::mem::take(&mut self.jit_meta);
        self.jit_table = Vec::new();
        self.jit_ic_caches = Vec::new();
        self.jit_ic_row_bytes = 0;
        self.jit_shared_rows = Vec::new();
        let epoch = &mut self.jit_epoch;
        if let Some(pool) = epoch.pool.take() {
            epoch.retired_pools.push(pool);
        }
        epoch.detached.extend(cleared.into_iter().flat_map(|m| m.installed.into_iter().chain(m.tier1_fallback)));
        if epoch.depth() == 0 {
            self.finish_jit_epoch();
        } else {
            // A reentrant backend can reinstall a cached function in this epoch.
            epoch.pending = true;
            self.recompute_jit_bytes();
        }
    }

    fn charge_jit(&mut self, bytes: usize, limit: usize) {
        self.jit_bytes += bytes;
        // next_gc_threshold is expressed in ordinary heap bytes.
        self.next_gc_threshold = self.next_gc_threshold.min(limit.saturating_sub(self.jit_bytes));
    }

    fn retire_tier2(&mut self, i: usize) {
        let meta = &mut self.jit_meta[i];
        let Some(fallback) = meta.tier1_fallback.take() else { return };
        let entry = &mut self.jit_table[i];
        entry.fast_entry = fallback.entry;
        entry.osr_entry = std::ptr::null();
        entry.tier2_data = std::ptr::null();
        entry.flags &= !JIT_FN_TIER2;
        let retired = meta.installed.replace(fallback).expect("promoted");
        meta.retire_profile(self.gc_runs);
        let epoch = &mut self.jit_epoch;
        epoch.dispatch_changes = epoch.dispatch_changes.wrapping_add(1);
        epoch.detached.push(retired);
        epoch.pending = true;
    }

    /// Only newly filled rows, new targets and new specializations can
    /// contain references to nursery objects. Shapes and functions survive
    /// a minor GC. A backend detach may have removed the rows already.
    pub(crate) fn sweep_young_jit(&mut self) {
        for &(func, ic) in &self.marks.gen.dirty_ics {
            if let Some(ways) = self.jit_ic_caches.get_mut(func.0 as usize)
                .and_then(|rows| rows.as_chunks_mut::<JIT_IC_WAYS>().0.get_mut(ic as usize))
            {
                for row in ways {
                    if row.epoch != 0 { *row = JitMonoIc::EMPTY; }
                }
            }
        }
        for &i in &self.marks.gen.dirty_shared_rows {
            if let Some(row) = self.jit_shared_rows.get_mut(i) { *row = JitMonoIc::EMPTY; }
        }
        let mut dirty = std::mem::take(&mut self.marks.gen.dirty_jit);
        for i in dirty.drain() {
            let Some(meta) = self.jit_meta.get_mut(i) else { continue };
            let live = &self.marks.objects;
            if let Some(targets) = &mut meta.call_targets {
                targets.retain(|t| live.get(t.closure.0 as usize));
            }
            if let Some(data) = meta.installed.as_ref().and_then(|n| n.tier2.as_deref()) {
                if data.deps.objects.iter().any(|id| !live.get(id.0 as usize)) {
                    self.retire_tier2(i);
                }
            }
        }
        self.marks.gen.dirty_jit = dirty;
        if self.jit_epoch.pending && self.jit_epoch.depth() == 0 { self.finish_jit_epoch(); }
    }

    pub(crate) fn sweep_jit(&mut self) {
        if self.jit_meta.is_empty() {
            return;
        }
        let mut swept = Vec::new();
        for i in 0..self.jit_meta.len() {
            let meta = &mut self.jit_meta[i];
            if let Some(targets) = &mut meta.call_targets {
                targets.retain(|t| self.marks.objects.get(t.closure.0 as usize));
            }
            // Leave all return addresses and borrowed IC rows intact during
            // reentry. Four idle epochs give a function a full nursery cycle.
            let cold = meta.installed.is_some() && self.jit_epoch.depth() == 0
                && self.gc_runs.saturating_sub(meta.last_entry.get()) >= 4;
            if cold || !self.marks.funcs.get(i) {
                if cold {
                    if let Some(rows) = self.jit_ic_caches.get_mut(i) {
                        self.jit_ic_row_bytes -= rows.capacity() * size_of::<JitMonoIc>();
                        *rows = Vec::new();
                    }
                }
                self.jit_table[i] = JitDispatchEntry::default();
                let old = std::mem::take(meta);
                for native in old.installed.into_iter().chain(old.tier1_fallback) {
                    if let Some(func) = native.release() { swept.push(func); }
                }
            } else if let Some(data) = meta.installed.as_ref().and_then(|n| n.tier2.as_deref()) {
                let deps = &data.deps;
                if deps.shapes.iter().any(|id| !self.marks.shapes.get(id.0 as usize))
                    || deps.objects.iter().any(|id| !self.marks.objects.get(id.0 as usize))
                    || deps.funcs.iter().any(|id| !self.marks.funcs.get(id.0 as usize))
                {
                    self.retire_tier2(i);
                }
            }
        }
        while self.jit_meta.last().is_some_and(|m| m.hot_count == 0) {
            self.jit_meta.pop();
            self.jit_table.pop();
        }
        // Own slots refer only to their shape. A surviving shape keeps
        // its slot layout; all other rows are filled again after GC.
        let sweep = |rows: &mut [JitMonoIc]| {
            for row in rows {
                if row.epoch != 0 || !self.marks.shapes.get(row.shape()) {
                    *row = JitMonoIc::EMPTY;
                }
            }
        };
        sweep(&mut self.jit_shared_rows);
        for (i, table) in self.jit_ic_caches.iter_mut().enumerate() {
            if self.marks.funcs.get(i) {
                sweep(table);
            } else {
                self.jit_ic_row_bytes -= table.capacity() * size_of::<JitMonoIc>();
                *table = Vec::new();
            }
        }
        while self.jit_ic_caches.last().is_some_and(Vec::is_empty) {
            self.jit_ic_caches.pop();
        }
        if self.jit_ic_caches.is_empty() {
            self.jit_shared_rows = Vec::new();
        }
        self.jit_meta.shrink_to_fit();
        self.jit_table.shrink_to_fit();
        self.jit_ic_caches.shrink_to_fit();
        if self.jit_epoch.depth() == 0 {
            self.finish_jit_epoch();
        } else {
            self.jit_epoch.pending = true;
            self.recompute_jit_bytes();
        }
        drop(swept);
    }

    pub(crate) fn hot_function(
        &mut self,
        id: FuncId,
        code: &Rc<FunctionBytecode>,
        backend: &dyn JsJitBackend,
        limit: usize,
        registers: &[JsValue],
    ) -> Option<Arc<dyn JsJitFunc>> {
        let i = id.0 as usize;
        if self.jit_meta.len() <= i {
            let available = limit.checked_sub(self.total_allocated_bytes())?;
            let table = TableGrowth::prepare(self.jit_table.capacity(), i + 1, available)?;
            let meta = TableGrowth::prepare(self.jit_meta.capacity(), i + 1, available - table.added)?;
            self.charge_jit(table.added + meta.added, limit);
            table.install(&mut self.jit_table);
            meta.install(&mut self.jit_meta);
        }
        let meta = &mut self.jit_meta[i];
        if let Some(native) = &meta.installed {
            meta.last_entry.set(self.gc_runs);
            return Some(native.func.clone());
        }
        if meta.warming(backend, self.gc_runs) { return None; }
        meta.hot_count = meta.hot_count.saturating_add(1);
        if meta.compile_at == 0 {
            meta.compile_at = backend.compile_threshold(code);
        }
        if meta.hot_count < meta.compile_at {
            return None;
        }
        // Stage the backoff before fallible allocations. A new collection
        // epoch can have reclaimed the entire spike, so retry immediately.
        meta.retry_epoch = self.gc_runs;
        meta.retry_delay = meta.retry_delay.saturating_mul(2).max(1);
        meta.retry_in = meta.retry_delay;
        let mut remaining = limit.checked_sub(self.total_allocated_bytes())?;
        let rows = jit_ic_rows(code);
        let ic_tables = if rows != 0 {
            let row = TableGrowth::prepare(0, rows, remaining)?;
            remaining -= row.added;
            let outer = TableGrowth::prepare(self.jit_ic_caches.capacity(), i + 1, remaining)?;
            remaining -= outer.added;
            let shared = TableGrowth::prepare(self.jit_shared_rows.capacity(), JIT_SHARED_ROWS, remaining)?;
            remaining -= shared.added;
            Some((row, outer, shared))
        } else {
            None
        };
        let mut added = 0;
        let native = if let Some(cached) = backend.cached_func(id, code) {
            if !cached.matches_bytecode(code) {
                return None;
            }
            // Only cached imports need an identity lookup. A freshly compiled
            // function always has its own layout and one slab registration.
            let shared = self.installations().find(|n| Arc::ptr_eq(&n.func, &cached)).cloned();
            if let Some(shared) = shared {
                shared
            } else {
                added = cached.estimated_bytes();
                remaining.checked_sub(added)?;
                Rc::new(JitInstallation::new(cached, None, std::ptr::null(), 0))
            }
        } else {
            if self.jit_epoch.pool.is_none() {
                self.jit_epoch.pool = backend.new_pool();
            }
            let entry = if let Some(pool) = &self.jit_epoch.pool {
                let before = pool.mapped_bytes();
                let active = self.jit_epoch.depth() != 0;
                let typed_elements = registers.is_empty() || registers.iter().any(|v| {
                    v.as_obj().and_then(|id| self.objects.get(id.0))
                        .is_some_and(|obj| matches!(obj.kind, ObjectKind::TypedArray { .. }))
                });
                let profile = JitProfile { heap: self, func: id, typed_elements };
                let Some(entry) = pool.clone().compile_profiled(id, code, active, remaining, profile) else {
                    self.jit_meta[i].unsupported = !pool.retry_compile(code);
                    return None;
                };
                added = pool.mapped_bytes() - before;
                entry
            } else {
                let compiled = backend.compile_func_with_budget(id, code, remaining)?;
                JitInstallation::new(compiled, None, std::ptr::null(), 0)
            };
            added = added.checked_add(entry.func.estimated_bytes())?;
            if added > remaining || !entry.func.matches_bytecode(code) {
                drop(entry);
                if self.jit_epoch.depth() == 0 {
                    self.finish_jit_epoch();
                } else {
                    self.jit_epoch.pending = true;
                    self.recompute_jit_bytes();
                }
                return None;
            }
            Rc::new(entry)
        };
        if let Some((row, outer, shared)) = ic_tables {
            added += row.added + outer.added + shared.added;
            self.jit_ic_row_bytes += row.added;
            outer.install(&mut self.jit_ic_caches);
            row.install(&mut self.jit_ic_caches[i]);
            shared.install(&mut self.jit_shared_rows);
        }
        let compiled = native.func.clone();
        let ics = self.jit_ic_caches.get(i).map_or(&[][..], Vec::as_slice);
        self.jit_table[i] = JitDispatchEntry::new(code, &native, ics);
        let meta = &mut self.jit_meta[i];
        meta.installed = Some(native);
        meta.source = Rc::downgrade(code);
        // A guarded early return can still enter the body on another
        // path. Preserve the native entry that links direct calls.
        meta.leaf = code.leaf().filter(|leaf| !matches!(leaf,
            Leaf::Early { .. } | Leaf::Projection { .. } | Leaf::Assign { .. } | Leaf::Update { .. }));
        meta.last_entry.set(self.gc_runs);
        meta.retry_delay = 0;
        meta.retry_in = 0;
        self.charge_jit(added, limit);
        Some(compiled)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CODE_BYTES: usize = 4096;

    #[test]
    fn guard_misses_survive_expiry_but_a_new_profile_starts_clean() {
        let mut meta = JitFuncMeta { retry_epoch: 7, retry_delay: 8, ..Default::default() };
        assert!(!meta.guard_miss(17));
        meta.retire_profile(7);
        assert_eq!((meta.failed_profiles, meta.retry_in), (0, 8));
        assert!(meta.guard_miss(17));
        meta.retire_profile(7);
        assert_eq!((meta.failed_profiles, meta.retry_in), (1, 0));
        meta.retry_delay = 4;
        for i in 0..15 { assert!(!meta.guard_miss(17 + i)); }
        meta.retire_profile(8);
        assert_eq!((meta.failed_profiles, meta.retry_in), (1, 0));
        assert!(meta.guard_miss(32));
        assert_eq!(meta.failed_profiles, 2);
    }

    /// Compiles `f` of `source` and returns the runtime with its id.
    fn compiled(source: &str) -> (crate::JsRuntime, FuncId) {
        let mut rt = crate::JsRuntime::new();
        rt.eval(source, "rows.js").unwrap();
        let f = rt.get_global("f").as_obj().unwrap();
        let func = rt.vm.closure_func(f).unwrap();
        let code = rt.vm.heap.func(func).clone();
        rt.vm.heap.hot_function(func, &code, &TestBackend { cached: None }, usize::MAX, &[]).unwrap();
        (rt, func)
    }

    #[test]
    fn captured_own_fields_follow_megamorphic_layouts_and_live_descriptors() {
        let (mut rt, func) = compiled(r#"
            function f(o) { return o.x; }
            var objects = [];
            for (let i=0; i<12; ++i) {
                let o = {['p' + i]: 0, x: i};
                objects.push(o);
                f(o);
            }
            var obj = objects[11];
        "#);
        let obj = rt.get_global("obj");
        assert!(matches!(rt.vm.heap.ic_site(func, 0), IcSite::Megamorphic));
        assert_eq!(rt.vm.jit_current_own(func, 0, obj).as_int(), Some(11));
        rt.eval("Object.defineProperty(obj, 'x', {get() { throw 7; }})", "replace.js").unwrap();
        assert!(rt.vm.jit_current_own(func, 0, obj).is_hole());
    }

    #[test]
    fn accessor_refill_uses_only_the_live_pair() {
        let (mut rt, func) = compiled(r#"
            function f(o) { return o.x; }
            var proto = { get x() { return 1; } }, o = Object.create(proto);
            f(o);
        "#);
        let o = rt.get_global("o");
        assert!(!rt.vm.jit_accessor_slot(func, 0, o, false).is_hole());
        assert!(rt.vm.jit_accessor_slot(func, 0, o, true).is_hole());
        rt.eval("Object.defineProperty(proto, 'x', {value: 2})", "change.js").unwrap();
        assert!(rt.vm.jit_accessor_slot(func, 0, o, false).is_hole());
        assert_eq!(rt.eval("f(o)", "read.js").unwrap().as_int(), Some(2));
    }

    #[test]
    fn rows_hold_the_matching_entry_of_a_polymorphic_site() {
        use JitAccess::*;
        let (mut rt, func) = compiled(r#"
            function f(o) { return o.x; }
            var own = {x: 1}, wide = {a: 1, b: 2, c: 3, d: 4, e: 5, x: 6}, heir = Object.create({x: 7});
            for (const o of [own, wide, heir, own]) f(o);
        "#);
        let mut refresh = |name: &str, kind| {
            // Caches an inherited property again after the epoch moved.
            rt.eval(&format!("f({name})"), "again.js").unwrap();
            let v = rt.get_global(name);
            rt.vm.jit_refresh_ic(func, 0, kind, v);
            let (obj, epoch) = (rt.vm.heap.obj(v.as_obj().unwrap()), rt.vm.proto_epoch);
            let key = header(obj.proto_raw, obj.shape_flags) & JIT_READ_MASK;
            let mut rows = rt.vm.heap.jit_ic_caches[func.0 as usize][..JIT_IC_WAYS].to_vec();
            let atom = rt.vm.heap.func(func).ic_atoms[0];
            for entry in rt.vm.heap.jit_shared_rows.iter().filter(|row| row.access != Empty) {
                assert_eq!(entry.next, atom.0);
                assert_eq!(entry.key, rt.vm.heap.jit_shared_rows[jit_shared_row(entry.key, atom)].key);
                rows.push(*entry);
            }
            if name == "wide" {
                rt.vm.bump_proto_epoch();
            }
            (key, rows, epoch)
        };
        let row = |row: &JitMonoIc| (row.key, row.access, row.epoch);
        let (heir, rows, epoch) = refresh("heir", PropAccess::Get);
        assert_eq!(row(&rows[0]), (heir, Inherited, epoch));
        let (own, rows, _) = refresh("own", PropAccess::Get);
        assert_eq!((row(&rows[1]), rows[1].slot), ((own, Own, 0), INLINE_SLOTS_OFFSET as u64));
        let (wide, rows, _) = refresh("wide", PropAccess::Get);
        assert_eq!((row(&rows[2]), rows[2].slot), ((wide, Overflow, 0), size_of::<JsValue>() as u64));
        // A store finds no entry of a read, and an expired row goes first.
        let (_, rows, _) = refresh("own", PropAccess::Set);
        assert_eq!(rows.iter().map(|row| row.key).collect::<Vec<_>>(), [heir, own, wide, JitMonoIc::EMPTY.key]);
        let (_, rows, epoch) = refresh("heir", PropAccess::Get);
        assert_eq!((row(&rows[0]), rows.len()), ((heir, Inherited, epoch), 4));
        let inherited = rows[0].slot;
        assert_eq!(rt.vm.jit_read_slot(inherited).as_number(), Some(7.0));
        rt.eval("Object.getPrototypeOf(heir).x = 42", "again.js").unwrap();
        assert_eq!(rt.vm.jit_read_slot(inherited).as_number(), Some(42.0));
    }

    #[test]
    fn minor_drops_weak_native_rows_before_reusing_an_id() {
        let (mut rt, func) = compiled("function f(o) { return o.x; } f({x:1});");
        rt.vm.heap.stress_minor_gc(true);
        rt.collect_garbage(None);
        let before = rt.vm.heap.minor_gc_runs();
        let id = rt.vm.new_object();
        let weak = JitMonoIc { epoch: 1, access: JitAccess::Inherited, slot: held_slot(id, 0), ..Default::default() };
        rt.vm.jit_ways(func, 0, weak.epoch).unwrap()[0] = weak;
        let heap = &mut rt.vm.heap;
        heap.jit_shared_rows[1] = weak;
        heap.marks.gen.dirty_shared_rows.insert(1);
        rt.collect_garbage(None);
        let heap = &rt.vm.heap;
        assert_eq!(heap.minor_gc_runs(), before + 1);
        assert!(!heap.is_live_obj(id));
        assert_eq!(heap.jit_shared_rows[1].access, JitAccess::Empty);
        assert_eq!(heap.jit_ic_caches[func.0 as usize][0].access, JitAccess::Empty);
    }

    #[test]
    fn sweep_preserves_only_own_slots_with_live_shapes() {
        let mut heap = GcHeap::new();
        let [id] = scripts(&mut heap, "obj.a; obj.b; obj.c; obj.d;");
        let code = heap.func(id).clone();
        heap.hot_function(id, &code, &TestBackend { cached: None }, usize::MAX, &[]).unwrap();
        let row = |shape, access, epoch| JitMonoIc { key: header(0, shape), access, epoch, ..Default::default() };
        let kept = [row(7, JitAccess::Own, 0), row(7, JitAccess::SetOverflow, 0)];
        let dropped = [row(8, JitAccess::Own, 0), row(7, JitAccess::Inherited, 1)];
        heap.jit_ic_caches[id.0 as usize][..4].copy_from_slice(&[kept, dropped].concat());
        heap.marks.funcs.set_grow(id.0 as usize);
        heap.marks.shapes.set_grow(7);
        heap.sweep_jit();
        let access: Vec<_> = heap.jit_ic_caches[id.0 as usize][..4].iter().map(|row| row.access).collect();
        assert_eq!(access, [JitAccess::Own, JitAccess::SetOverflow, JitAccess::Empty, JitAccess::Empty]);
    }

    struct TestMapping {
        panic_on_drop: bool,
    }

    impl JsJitFunc for TestMapping {
        fn estimated_bytes(&self) -> usize {
            CODE_BYTES
        }

        fn call(&self, _: &mut JsContext<'_>, _: usize, _: u32) -> JsResult<Option<JsValue>> {
            unreachable!("these tests only install mappings")
        }
    }

    impl Drop for TestMapping {
        fn drop(&mut self) {
            if self.panic_on_drop && !std::thread::panicking() {
                panic!("test mapping destructor");
            }
        }
    }

    struct TestBackend {
        cached: Option<Arc<dyn JsJitFunc>>,
    }

    impl JsJitBackend for TestBackend {
        fn hot_threshold(&self) -> u32 {
            1
        }

        fn cached_func(&self, _: FuncId, _: &FunctionBytecode) -> Option<Arc<dyn JsJitFunc>> {
            self.cached.clone()
        }

        fn compile_func_with_budget(
            &self,
            _: FuncId,
            _: &FunctionBytecode,
            remaining: usize,
        ) -> Option<Arc<dyn JsJitFunc>> {
            assert!(self.cached.is_none(), "cached code should bypass compilation");
            (remaining >= CODE_BYTES).then(|| Arc::new(TestMapping { panic_on_drop: false }) as Arc<dyn JsJitFunc>)
        }
    }

    fn scripts<const N: usize>(heap: &mut GcHeap, source: &str) -> [FuncId; N] {
        let mut atoms = crate::atom::AtomTable::new();
        let filename = heap.alloc_string("mapping.js".into());
        let (ast, root) = crate::parser::parse_script(source, &mut atoms).unwrap();
        std::array::from_fn(|_| crate::compiler::compile_script(&ast, root, &atoms, heap, filename).unwrap())
    }

    #[test]
    fn transient_decline_retries_and_idle_live_code_retires() {
        let mut heap = GcHeap::new();
        let [id] = scripts::<1>(&mut heap, "obj.x;");
        let code = heap.func(id).clone();
        let backend = TestBackend { cached: None };
        let limit = heap.total_allocated_bytes() + CODE_BYTES - 1;
        assert!(heap.hot_function(id, &code, &backend, limit, &[]).is_none());
        assert!(heap.jit_meta[id.0 as usize].retry_in > 0);
        heap.gc_runs += 1;
        heap.hot_function(id, &code, &backend, usize::MAX, &[]).expect("retry after collection");
        assert_eq!(heap.installations().count(), 1);
        heap.marks.funcs.set_grow(id.0 as usize);
        heap.gc_runs += 4;
        heap.sweep_jit();
        assert_eq!(heap.installations().count(), 0);
        assert_eq!(heap.jit_bytes, 0);
        heap.hot_function(id, &code, &backend, usize::MAX, &[]).expect("hot again");
    }

    #[test]
    fn hot_function_accepts_exact_fit_for_fifth_cached_or_fresh_mapping() {
        for cached in [false, true] {
            let mut heap = GcHeap::new();
            let ids = scripts::<5>(&mut heap, "1;");
            let fresh = TestBackend { cached: None };
            // Install the highest ID first so the fifth slot already has storage.
            for &id in ids[1..].iter().rev() {
                let code = heap.func(id).clone();
                heap.hot_function(id, &code, &fresh, usize::MAX, &[]).expect("install initial mapping");
            }
            assert_eq!(heap.installations().count(), 4);
            let tables = heap.jit_table_bytes();
            let limit = heap.total_allocated_bytes() + CODE_BYTES;
            let backend = TestBackend {
                cached: cached.then(|| Arc::new(TestMapping { panic_on_drop: false }) as Arc<dyn JsJitFunc>),
            };
            let id = ids[0];
            let code = heap.func(id).clone();
            assert!(heap.hot_function(id, &code, &backend, limit, &[]).is_some(), "exact fit, cached={cached}");
            assert_eq!(heap.installations().count(), 5);
            assert_eq!(heap.jit_table_bytes(), tables);
            assert_eq!(heap.total_allocated_bytes(), limit);
        }
    }

    #[test]
    fn clear_and_sweep_finish_accounting_before_a_backend_destructor_panics() {
        for cleanup in [GcHeap::clear_jit_slots as fn(&mut GcHeap), GcHeap::sweep_jit] {
            let mut heap = GcHeap::new();
            for (i, id) in scripts::<2>(&mut heap, "obj.x;").into_iter().enumerate() {
                let code = heap.func(id).clone();
                let backend = TestBackend { cached: Some(Arc::new(TestMapping { panic_on_drop: i == 0 })) };
                heap.hot_function(id, &code, &backend, usize::MAX, &[]).expect("install mapping with IC row");
            }
            assert_eq!(heap.installations().count(), 2);
            assert!(heap.jit_ic_row_bytes > 0);

            let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| cleanup(&mut heap))).unwrap_err();
            assert_eq!(panic.downcast_ref::<&str>(), Some(&"test mapping destructor"));
            assert!(heap.jit_table.is_empty() && heap.jit_meta.is_empty());
            assert!(heap.jit_ic_caches.is_empty());
            assert_eq!(heap.jit_ic_row_bytes, 0);
            assert_eq!(heap.jit_table_bytes(), 0);
            assert_eq!(heap.jit_bytes, 0);
        }
    }

    #[test]
    fn dispatch_sweep_preserves_live_indices_and_releases_shared_code_once() {
        let mut heap = GcHeap::new();
        let ids = scripts::<4>(&mut heap, "obj.x;");
        let backend = TestBackend { cached: Some(Arc::new(TestMapping { panic_on_drop: false })) };
        for id in ids {
            let code = heap.func(id).clone();
            heap.hot_function(id, &code, &backend, usize::MAX, &[]).unwrap();
        }
        let mut live = [true; 4];
        for i in [0, 2, 1, 3] {
            live[i] = false;
            heap.marks.funcs.reset(heap.funcs.len());
            for (id, alive) in ids.into_iter().zip(live) {
                if alive { heap.marks.funcs.set_grow(id.0 as usize); }
            }
            heap.sweep_jit();
            for (id, alive) in ids.into_iter().zip(live) {
                let idx = id.0 as usize;
                assert_eq!(heap.jit_meta.get(idx).is_some_and(|m| m.installed.is_some()), alive);
                if alive {
                    assert_eq!(heap.jit_table[idx].ics, heap.jit_ic_caches[idx].as_ptr());
                } else if let Some(slot) = heap.jit_table.get(idx) {
                    assert!(slot.ics.is_null() && slot.fast_entry.is_null());
                }
            }
            assert_eq!(heap.jit_bytes - heap.jit_table_bytes(), if live.contains(&true) { CODE_BYTES } else { 0 });
        }
        assert_eq!(heap.jit_table_bytes(), 0);
    }
}

impl Vm {
    /// Native entry requires the installed code, the original immutable bytecode
    /// allocation, and the innermost active frame.
    #[inline]
    pub fn jit_attached(&self, id: FuncId, fi: usize, compiled: &dyn JsJitFunc) -> bool {
        self.jit_backend().is_some()
            && self.frames.len().checked_sub(1) == Some(fi)
            && self.frames[fi].func == id
            && self.jit_compiled_slot(id).is_some_and(|(f, source, _)|
                std::ptr::addr_eq(Arc::as_ptr(f), compiled) && source.as_ptr() == Rc::as_ptr(self.heap.func(id)))
    }

    #[inline]
    pub fn jit_safepoint_threshold(&self) -> u32 {
        self.heap.safepoint_threshold.get()
    }

    #[inline]
    pub fn jit_literal_header(&self) -> u64 {
        header(self.realm.object_proto.0, crate::shape::ShapeTable::ROOT.0 | OBJ_FLAG_EXTENSIBLE)
    }

    /// Existing slot writes go through Cell. Rebind this view after any
    /// operation that can add or remove a slot, switch realms or collect.
    #[inline]
    pub fn jit_global_slots(&self) -> JitGlobalSlots {
        let Some(slots) = self.heap.objects.get(self.global.0).and_then(|o| o.overflow.as_deref()) else {
            return JitGlobalSlots::default();
        };
        // GlobalSlot indices are u16. Keeping the span in that domain
        // also excludes every other holder by unsigned subtraction.
        JitGlobalSlots {
            data: slots.ptr.cast_const(),
            first: held_slot(self.global, INLINE_SLOTS as u32),
            len: slots.len.min(u32::from(u16::MAX) + 1 - INLINE_SLOTS as u32),
        }
    }

    /// The caller checks the prototype epoch of this inherited data row.
    /// The holder's value is mutable even when the epoch is unchanged.
    #[inline(always)]
    pub fn jit_inherited_slot(&self, receiver: JsValue, expected: u64, operand: u64, array: bool) -> JsValue {
        let Some(_) = self.inherited_receiver(receiver, expected, array) else { return JsValue::HOLE };
        self.jit_read_slot(operand)
    }

    /// A successful chain proves the intermediate object is truthy.
    /// A guarded inline method can request its first own field in place
    /// of the already checked closure. No borrowed address escapes.
    #[inline(always)]
    pub fn jit_inherited_chain(&self, receiver: JsValue, expected: u64, operand: u64, field: Option<(u64, u16)>) -> JsValue {
        let Some(obj) = self.inherited_receiver(receiver, expected, false) else { return JsValue::HOLE };
        if matches!(obj.kind, ObjectKind::HtmlDda | ObjectKind::Proxy { .. }) { return JsValue::HOLE; }
        let value = self.jit_read_slot(operand);
        match field {
            Some((callee, slot)) if value.bits() == callee => obj.slot_or_hole(slot.into()),
            Some(_) => JsValue::HOLE,
            None => value,
        }
    }

    #[inline(always)]
    fn inherited_receiver(&self, receiver: JsValue, expected: u64, array: bool) -> Option<&JsObject> {
        let obj = self.heap.objects.get(receiver.as_obj()?.0)?;
        let mask = if array {
            if !matches!(obj.kind, ObjectKind::Array(_)) { return None; }
            JIT_SHAPE_MASK
        } else { JIT_READ_MASK };
        (header(obj.proto_raw, obj.shape_flags) & mask == expected).then_some(obj)
    }

    /// Read a guarded prototype or global binding without caching an address.
    #[inline]
    pub fn jit_read_slot(&self, operand: u64) -> JsValue {
        let (holder, slot) = (ObjId((operand >> 32) as u32), operand as u32);
        if holder == ObjId::NONE {
            return self.global_lex.get_slot(slot).0;
        }
        self.heap.objects.get(holder.0).map_or(JsValue::HOLE, |obj| obj.slot_or_hole(slot as usize))
    }

    #[inline(always)]
    pub fn jit_accessor_key(&self, receiver: JsValue, write: bool) -> Option<u64> {
        let obj = self.heap.objects.get(receiver.as_obj()?.0)?;
        Some(header(obj.proto_raw, obj.shape_flags) & if write { JIT_WRITE_MASK } else { JIT_READ_MASK })
    }

    /// Resolve a predicted callback in one VM borrow. A shared compilation
    /// predicts only the kind: the current receiver, row and pair can differ.
    #[inline]
    pub fn jit_accessor_slot(&mut self, func: FuncId, ic: u16, receiver: JsValue, write: bool) -> JsValue {
        let Some(key) = self.jit_accessor_key(receiver, write) else { return JsValue::HOLE };
        let kind = if write { JitAccess::Setter } else { JitAccess::Getter };
        let rows = self.jit_mono_ics(func).as_chunks::<JIT_IC_WAYS>().0;
        if let Some(ways) = rows.get(usize::from(ic)) {
            for row in ways {
                if row.key == key && row.access == kind && row.epoch == self.proto_epoch {
                    return JsValue::from_jit_bits(row.slot);
                }
            }
        }
        let access = if write { PropAccess::Set } else { PropAccess::Get };
        // A newly checked row may have gone to the shared table. Use it
        // for this invocation even when all local ways are occupied.
        self.refresh_row(func, ic, access, receiver).filter(|row| row.access == kind)
            .map_or(JsValue::HOLE, |row| JsValue::from_jit_bits(row.slot))
    }

    /// The numeric loop checked an own, writable inline displacement.
    /// Borrow just this slot for one immediate store, after the barrier.
    #[inline]
    pub fn jit_write_inline(&mut self, value: JsValue, offset: usize) -> *mut JsValue {
        let Some(idx) = offset.checked_sub(INLINE_SLOTS_OFFSET) else { return std::ptr::null_mut() };
        if idx >= INLINE_SLOTS * size_of::<JsValue>() || idx % size_of::<JsValue>() != 0 {
            return std::ptr::null_mut();
        }
        let Some(obj) = value.as_obj().and_then(|id| self.heap.objects.get_mut(id.0)) else { return std::ptr::null_mut() };
        obj.slot_ptr(idx / size_of::<JsValue>())
    }

    /// One own data field. The shape identifies the slot and excludes
    /// accessors for the atom at this site.
    #[inline]
    pub fn jit_current_own(&self, func: FuncId, ic: u16, receiver: JsValue) -> JsValue {
        let Some(obj) = receiver.as_obj().and_then(|id| self.heap.objects.get(id.0)) else { return JsValue::HOLE };
        let Some(site) = self.heap.ic_tables.get(func.0 as usize).and_then(|sites| sites.get(ic as usize)) else {
            return JsValue::HOLE;
        };
        let rows = match site {
            IcSite::Poly { len, entries } => &entries[..*len as usize],
            IcSite::Megamorphic => {
                let name = self.heap.func(func).ic_atoms[usize::from(ic)];
                let Some(row) = self.mega_cache.ic_entry(obj, name, false) else { return JsValue::HOLE };
                std::slice::from_ref(row)
            }
            one => std::slice::from_ref(one),
        };
        for row in rows {
            let IcSite::OwnData { shape, slot } = *row else { continue };
            if obj.shape_flags & IC_OWN_MASK == shape.0 { return obj.slot_or_hole(slot.into()); }
        }
        JsValue::HOLE
    }

    #[inline]
    pub fn jit_own_slot(&self, receiver: JsValue, shape: u32, slot: u32) -> JsValue {
        let Some(obj) = receiver.as_obj().and_then(|id| self.heap.objects.get(id.0)) else { return JsValue::HOLE };
        if obj.shape_flags & IC_OWN_MASK != shape { return JsValue::HOLE; }
        obj.slot_or_hole(slot as usize)
    }

    /// Two live data rows from different functions on the same
    /// receiver. The caller still checks the exact closure before
    /// entering the second function. Neither lookup invokes a getter.
    #[inline]
    pub fn jit_method_field(&self, receiver: JsValue, func: FuncId, method: u16, child: FuncId, field: u16) -> [JsValue; 2] {
        let Some(obj) = receiver.as_obj().and_then(|id| self.heap.objects.get(id.0)) else { return [JsValue::HOLE; 2] };
        let read = |f: FuncId, ic| {
            let sites = self.heap.ic_tables.get(f.0 as usize)?;
            crate::ic::ic_get_object_fast(&self.heap, sites, ic, obj, self.proto_epoch)
        };
        let Some(callee) = read(func, method) else { return [JsValue::HOLE; 2] };
        [callee, read(child, field).unwrap_or(JsValue::HOLE)]
    }

    /// Copy an own data field into an existing writable field. Validate
    /// both live rows before mutation. The source and target may alias.
    #[inline]
    pub fn jit_copy_own(&mut self, func: FuncId, indices: [u16; 2], dest: u16, from: JsValue, to: JsValue) -> JsValue {
        let Some(rows) = self.heap.ic_tables.get(func.0 as usize) else { return JsValue::HOLE };
        let Some(&IcSite::OwnData { shape, slot }) = rows.get(usize::from(indices[0])) else { return JsValue::HOLE };
        let value = self.jit_own_slot(from, shape.0, slot.into());
        if value.is_hole() { return value; }
        let Some(&IcSite::SetOwnWritable { shape, slot }) = rows.get(usize::from(indices[1])) else { return JsValue::HOLE };
        if slot != dest { return JsValue::HOLE; }
        let Some(obj) = to.as_obj().and_then(|id| self.heap.objects.get_mut(id.0)) else { return JsValue::HOLE };
        if obj.shape_flags & IC_OWN_MASK != shape.0 { return JsValue::HOLE; }
        obj.set_slot_raw(slot.into(), value);
        value
    }

    /// Each row belongs to the running function. The first read may
    /// succeed even if its value needs the ordinary second lookup.
    #[inline]
    pub fn jit_field_pair(&self, receiver: JsValue, func: FuncId, first: u16, second: u16, chain: bool) -> [JsValue; 2] {
        let Some(sites) = self.heap.ic_tables.get(func.0 as usize) else { return [JsValue::HOLE; 2] };
        let read = |ic, base| self.get_prop_at(func, sites, ic, base).unwrap_or(JsValue::HOLE);
        let child = read(first, receiver);
        if child.is_hole() { return [JsValue::HOLE; 2]; }
        [child, read(second, if chain { child } else { receiver })]
    }

    #[inline]
    pub fn jit_read_object_slot(&self, value: JsValue) -> Option<JitObjectSlot> {
        let obj = self.heap.objects.get(value.as_obj()?.0)?;
        let overflow = obj.overflow.as_deref().map_or(std::ptr::null(), std::ptr::from_ref);
        Some(JitObjectSlot { object: std::ptr::from_ref(obj).cast(), overflow: overflow.cast() })
    }

    /// The ordinary constructor header guarantees a data prototype
    /// in slot two. Its value may change without an epoch change.
    #[inline]
    pub fn jit_constructor_proto(&self, callee: JsValue) -> Option<JsValue> {
        let obj = self.inherited_receiver(callee, self.jit_constructor_header(), false)?;
        Some(obj.slot_or_hole(2))
    }

    /// Check the forwarded method and its header before reading apply.
    /// Both slots remain mutable even under a current prototype epoch.
    #[inline]
    pub fn jit_forward_apply(&self, slot: u64, expected: u64, header: u64, apply: u64) -> Option<JsValue> {
        let method = self.jit_read_slot(slot);
        if method.bits() != expected { return None; }
        Some(self.jit_inherited_slot(method, header, apply, false))
    }

    /// The caller matched the current realm, closure and plan. Validate
    /// every mutable dependency before borrowing the fresh object.
    #[inline]
    pub fn jit_init_slot(&mut self, callee: JsValue, plan: &JitInit, object: JsValue) -> Option<JitObjectSlot> {
        if self.jit_constructor_proto(callee)?.bits() != plan.proto { return None; }
        if plan.method != 0 {
            let apply = self.jit_forward_apply(plan.method_slot, plan.method, plan.method_header, plan.apply_slot)?;
            if apply.bits() != plan.apply { return None; }
        }
        self.jit_object_slot(object, true)
    }

    /// Hand out only live payloads. get_mut runs the arena write barrier
    /// before a native store can reach an inline or overflow slot.
    #[inline]
    pub fn jit_object_slot(&mut self, value: JsValue, write: bool) -> Option<JitObjectSlot> {
        if !write { return self.jit_read_object_slot(value); }
        let obj = self.heap.objects.get_mut(value.as_obj()?.0)?;
        let overflow = obj.overflow.as_deref_mut().map_or(std::ptr::null_mut(), std::ptr::from_mut);
        Some(JitObjectSlot { object: std::ptr::from_mut(obj).cast(), overflow: overflow.cast() })
    }

    #[inline(always)]
    fn dense_id(&self, value: JsValue, packed: bool) -> Option<u32> {
        let obj = self.heap.objects.get(value.as_obj()?.0)?;
        let ObjectKind::Array(id) = obj.kind else { return None };
        (!packed || obj.shape_flags & OBJ_FLAG_DENSE_PACKED != 0).then_some(id.0)
    }

    #[inline(always)]
    pub fn jit_read_dense_slot(&self, value: JsValue, packed: bool) -> Option<JitDenseSlot> {
        let id = self.dense_id(value, packed)?;
        let ArrayStorage::Owned(data) = self.heap.arrays.get(id)? else { return None };
        JitDenseSlot::read(data)
    }

    /// The barrier covers all stores through this view until the next
    /// collection. No view may survive reentry or a length change.
    #[inline(always)]
    pub fn jit_write_dense_slot(&mut self, value: JsValue, packed: bool) -> Option<JitDenseSlot> {
        let id = self.dense_id(value, packed)?;
        let ArrayStorage::Owned(data) = self.heap.arrays.get_mut(id)? else { return None };
        JitDenseSlot::write(data)
    }

    #[inline]
    pub fn jit_dense_slot(&mut self, value: JsValue, write: bool) -> Option<JitDenseSlot> {
        if !write {
            if let Some(slot) = self.jit_read_dense_slot(value, false) { return Some(slot); }
        }
        // Detach shared backing before publishing a stable address.
        let id = self.dense_id(value, false)?;
        let data: &mut ArrayData = self.heap.arrays.get_mut(id)?;
        if write { JitDenseSlot::write(data) } else { JitDenseSlot::read(data) }
    }

    #[inline]
    pub fn jit_object_allocation_bits(&self) -> &[u64] {
        &self.heap.alloc_objects.words
    }

    #[inline]
    pub fn jit_heap_view(&self) -> JitHeapView {
        let bits = &self.heap.alloc_objects.words;
        JitHeapView {
            pages: self.heap.objects.page_table(),
            allocated: bits.as_ptr(),
            object_limit: bits.len() as u64 * 64,
            upvalues: self.heap.upvalues.as_ptr(),
            lexical: self.global_lex.slots_ptr(),
            lexical_len: self.global_lex.len(),
        }
    }

    /// Native access must reject holes and discard this view before running
    /// JS or writing to the array. Even an overwrite can detach its backing.
    #[inline]
    pub fn jit_dense_elements(&self, obj: JsValue) -> Option<&[JsValue]> {
        Some(&self.heap.array(obj.as_obj()?)?.elements)
    }

    /// Obtain the current allocation after a successful VM element write.
    /// Another borrow of the elements, including a read, invalidates the pointer.
    #[inline]
    pub fn jit_dense_storage_mut(&mut self, obj: JsValue) -> Option<(*mut JsValue, usize)> {
        let elements = &mut self.heap.array_mut(obj.as_obj()?)?.elements;
        Some((elements.as_mut_ptr(), elements.len()))
    }

    #[inline]
    pub fn jit_mono_ics(&self, func: FuncId) -> &[JitMonoIc] {
        if self.jit_backend().is_none() {
            return &[];
        }
        self.heap.jit_ic_caches.get(func.0 as usize).map_or(&[], Vec::as_slice)
    }

    #[inline]
    pub(crate) fn jit_compiled_slot(&self, func: FuncId) -> Option<(&Arc<dyn JsJitFunc>, &Weak<FunctionBytecode>, Option<Leaf>)> {
        self.jit_backend()?;
        let meta = self.heap.jit_meta.get(func.0 as usize)?;
        let native = meta.installed.as_ref()?;
        meta.last_entry.set(self.heap.gc_runs);
        Some((&native.func, &meta.source, meta.leaf))
    }

    pub fn jit_compiled_func(&self, func: FuncId) -> Option<Arc<dyn JsJitFunc>> {
        Some(self.jit_compiled_slot(func)?.0.clone())
    }

    /// Resolve the current closure and any forwarded method. The native
    /// caller checks depth and fuel for the expected number of entries
    /// before accepting this side-effect-free result.
    pub fn jit_leaf_call(&self, callee: JsValue, receiver: JsValue, arg: JsValue, expected: u8) -> Option<JsValue> {
        let id = callee.as_obj()?;
        let ObjectKind::Closure { func, .. } = self.heap.objects.get(id.0)?.kind else { return None };
        let (_, source, leaf) = self.jit_compiled_slot(func)?;
        let LeafResult::Returned { value, entries } =
            leaf?.result(self, func, Some(source), id, receiver, &[arg])? else { return None };
        (entries == expected).then_some(value)
    }

    /// What native code caches of callees is dropped when this changes.
    #[inline]
    pub fn jit_callee_epoch(&self) -> u64 {
        self.heap.gc_runs.wrapping_add(self.heap.jit_epoch.dispatch_changes)
    }

    /// Only call misses come here. A warm direct call and an interpreter
    /// call neither probe nor update this table.
    pub fn jit_record_call(&mut self, fi: usize, pc: u32, callee: JsValue) {
        let i = self.frames[fi].func.0 as usize;
        let Some(meta) = self.heap.jit_meta.get(i) else { return };
        if meta.failed_profiles >= 2 || meta.tier1_fallback.is_some() { return; }
        let Some(closure) = callee.as_obj() else { return };
        if !self.heap.is_live_obj(closure) { return; }
        let Some(func) = self.closure_func(closure) else { return };
        if self.fn_realm(closure) != self.current_realm { return; }
        let limit = self.budget.max_heap_bytes;
        let available = limit.saturating_sub(self.heap.total_allocated_bytes());
        let meta = &mut self.heap.jit_meta[i];
        let mut added = 0;
        if meta.call_targets.is_none() {
            added = size_of::<Vec<CallTarget>>();
            if available < added + size_of::<CallTarget>() { return; }
        }
        if self.heap.objects.tracking() { self.heap.marks.gen.dirty_jit.insert(i); }
        let targets = meta.call_targets.get_or_insert_with(Box::default);
        let mut ways = 0;
        for t in targets.iter_mut().filter(|t| t.pc == pc) {
            if t.func == func {
                t.by_func |= t.closure != closure;
                t.closure = closure;
                return;
            }
            ways += 1;
        }
        if ways == 4 { return; }
        if targets.len() == targets.capacity() {
            if available < added + size_of::<CallTarget>() { return; }
            targets.reserve_exact(1);
            added += size_of::<CallTarget>();
        }
        targets.push(CallTarget { pc, func, closure, by_func: false });
        self.heap.charge_jit(added, limit);
    }

    /// A native entry, helper or poll already published this frame.
    pub fn jit_tier2_tick(&mut self, fi: usize) -> bool {
        let frame = &self.frames[fi];
        if frame.native_retired { return false; }
        let id = frame.func;
        let i = id.0 as usize;
        let Some(meta) = self.heap.jit_meta.get_mut(i) else { return false };
        // There are two numeric profiles, narrow and widened. Do not
        // recompile the same widened guards after repeated failures.
        if meta.installed.is_none() || meta.tier1_fallback.is_some() || meta.failed_profiles >= 2 { return false; }
        let Some(pool) = self.heap.jit_epoch.pool.as_ref() else { return false };
        // A collection can free space for baseline code. It gives an
        // already compiled body no new type feedback. Count its execution
        // between promotion attempts, even on allocation-heavy paths.
        if meta.retry_in != 0 {
            meta.retry_in -= 1;
            return false;
        }
        meta.tier2_ticks = meta.tier2_ticks.saturating_add(1);
        if meta.tier2_ticks < pool.tier2_threshold() { return false; }
        meta.tier2_ticks = 0;
        let widened = meta.failed_profiles != 0;
        let retrying = meta.retired;
        meta.retry_delay = meta.retry_delay.saturating_mul(pool.tier2_retry_factor()).max(u32::from(pool.tier2_threshold()));
        meta.retry_in = meta.retry_delay;
        let code = self.heap.func(id);
        let limit = self.budget.max_heap_bytes;
        let remaining = limit.saturating_sub(self.heap.total_allocated_bytes());
        let base = frame.base as usize;
        let profile = Tier2Profile {
            vm: self, registers: &self.stack[base..base + usize::from(frame.frame_size)],
            sites: JitProfile { heap: &self.heap, func: id, typed_elements: true }, closure: frame.closure, pc: frame.pc, widened, retrying,
        };
        let before = pool.mapped_bytes();
        let Some(native) = pool.clone().compile_tier2(id, code, true, remaining, profile) else {
            // Widen on evidence of a failed speculation, never on a decline.
            return false;
        };
        let added = native.bytes().saturating_add(pool.mapped_bytes() - before);
        let Some(data) = native.tier2.as_ref().filter(|_| added <= remaining && native.func.matches_bytecode(code)) else {
            drop(native);
            self.heap.jit_epoch.pending = true;
            self.heap.recompute_jit_bytes();
            return false;
        };
        let entry = &mut self.heap.jit_table[i];
        entry.fast_entry = native.entry;
        entry.osr_entry = native.entry;
        if self.heap.objects.tracking() && !data.deps.objects.is_empty() {
            self.heap.marks.gen.dirty_jit.insert(i);
        }
        entry.tier2_data = data.words.as_ptr();
        entry.flags |= JIT_FN_TIER2;
        let meta = &mut self.heap.jit_meta[i];
        meta.retry_epoch = self.heap.gc_runs;
        meta.retry_in = 0;
        meta.tier1_fallback = meta.installed.replace(Rc::new(native));
        meta.retired = false;
        let epoch = &mut self.heap.jit_epoch;
        epoch.dispatch_changes = epoch.dispatch_changes.wrapping_add(1);
        self.heap.charge_jit(added, limit);
        true
    }

    pub fn jit_tier2_deopt(&mut self, fi: usize) {
        let frame = &self.frames[fi];
        if frame.native_retired { return; }
        let i = frame.func.0 as usize;
        let Some(meta) = self.heap.jit_meta.get_mut(i) else { return };
        if meta.tier1_fallback.is_some() && meta.guard_miss(frame.pc) {
            self.heap.retire_tier2(i);
            self.jit_mark_retired();
        }
    }

    pub(crate) fn jit_mark_retired(&mut self) {
        if self.heap.jit_epoch.detached.is_empty() { return; }
        for frame in &mut self.frames {
            if self.heap.jit_meta.get(frame.func.0 as usize).is_some_and(|meta| meta.retired) {
                frame.native_retired = true;
            }
        }
    }

    /// Fixed-length, ordinary buffers only. No slice borrow or JS
    /// reentry can intervene between taking the pointer and using it.
    pub fn jit_typed_storage(&mut self, value: JsValue) -> Option<(crate::object::TypedArrayInfo, *mut u8)> {
        let info = self.heap.objects.get(value.as_obj()?.0)?.kind.typed_array()?;
        let data = self.heap.objects.get_mut(info.buffer.0)?.kind.buffer_mut()?;
        if data.specialized || data.detached
            || info.len > data.data.len().checked_sub(info.byte_offset)? / info.kind.elem_size()
        { return None; }
        Some((info, data.data.as_mut_ptr().wrapping_add(info.byte_offset)))
    }

    pub fn jit_packed(&self, id: ObjId) -> bool {
        self.heap.objects.get(id.0).is_some_and(|o| o.shape_flags & OBJ_FLAG_DENSE_PACKED != 0)
    }

    #[inline]
    pub fn jit_index_guards(&self) -> bool {
        self.index_guards || self.has_proxy_proto || self.native_depth >= crate::vm::MAX_NATIVE_DEPTH
    }

    /// The running realm as `JitCallee::key` holds it.
    #[inline]
    pub fn jit_realm_key(&self) -> u64 {
        u64::from(self.current_realm.0) << 32
    }

    /// How native code in the running realm enters the closure `callee`.
    /// None when it has no native entry or its calls need the general path.
    pub fn jit_callee(&self, callee: JsValue) -> Option<JitCallee> {
        let (mut target, array) = self.jit_callee_plan(callee)?;
        if array != JitArrayOp::None { target.field = std::ptr::null(); }
        Some(target)
    }

    /// Extended field hints for callers that also lower array operations.
    pub fn jit_callee_plan(&self, callee: JsValue) -> Option<(JitCallee, JitArrayOp)> {
        let id = callee.as_obj()?;
        let ObjectKind::Closure { func, .. } = self.heap.obj(id).kind else { return None };
        let (_, source, leaf) = self.jit_compiled_slot(func)?;
        let code = self.heap.func(func);
        let entry = self.heap.jit_table[func.0 as usize].fast_entry;
        if entry.is_null() || source.as_ptr() != Rc::as_ptr(code) || !self.jit_closure_ready(id)
            || code.call & (CALL_INLINE | CALL_CONSTRUCTS) == 0
            || self.fn_realm(id) != self.current_realm
        {
            return None;
        }
        let rows = self.jit_mono_ics(func);
        let mut target = JitCallee {
            key: callee.bits() | self.jit_realm_key(),
            entry,
            ics: rows.as_ptr(),
            tier2_data: self.heap.jit_table[func.0 as usize].tier2_data,
            closure: callee,
            consts: code.consts.as_ptr(),
            frame_shape: u64::from(func.0) | (u64::from(code.frame_size) << 32),
            ..JitCallee::NONE
        };
        let mut array = JitArrayOp::None;
        if let Some(leaf) = leaf.filter(|_| code.calls_inline() && !code.is_arrow() && code.handlers().is_empty()) {
            let field = |ic: u16| rows.get(usize::from(ic) * JIT_IC_WAYS);
            if let Some((ic, op, mask)) = JitFieldOp::for_leaf(code, leaf) {
                target.field = field(ic)?;
                target.field_op = op;
                target.mask = mask;
            } else if let Some((ic, op)) = JitArrayOp::for_leaf(code, leaf) {
                target.field = field(ic)?;
                array = op;
            }
        }
        Some((target, array))
    }

    /// Direct native entry cannot allocate the cells of a dormant arrow.
    #[inline]
    pub fn jit_closure_ready(&self, id: ObjId) -> bool {
        !matches!(self.heap.closure_data(id), Some(crate::object::ClosureData::Deferred { .. }))
    }

    #[inline(always)]
    pub fn jit_capture_cells(&self, closure: JsValue) -> &[crate::value::UpvalueId] {
        let id = closure.as_obj().expect("verified closure");
        self.heap.capture_cells(id)
    }

    /// The caller has verified the closure's function and uses these
    /// indices only for that function's verified upvalue operands.
    #[inline]
    pub fn jit_capture_ids(&self, closure: JsValue, code: &FunctionBytecode) -> JitCaptureIds {
        let mut ids = JitCaptureIds::default();
        if !code.upvalue_descs.is_empty() {
            let cells = self.jit_capture_cells(closure);
            assert!(cells.len() >= code.upvalue_descs.len());
            for (dst, cell) in ids.iter_mut().zip(cells) {
                assert!(self.heap.upvalues[cell.0 as usize].is_some());
                *dst = cell.0;
            }
        }
        ids
    }

    /// Resolve adjacent loads with one closure lookup. Both slots can
    /// be the same cell. The native caller consumes them before reentry.
    #[inline(always)]
    pub fn jit_read_upvalues<const N: usize>(&self, closure: JsValue, indices: [usize; N], stack: *const JsValue) -> [*const JsValue; N] {
        let cells = self.jit_capture_cells(closure);
        let mut slots = [std::ptr::null(); N];
        for i in 0..N {
            let cell = cells[indices[i]].0 as usize;
            slots[i] = match self.heap.upvalues[cell].as_ref().expect("live capture") {
                Upvalue::Open(slot) => {
                    assert!(*slot < self.stack.capacity());
                    stack.wrapping_add(*slot)
                }
                Upvalue::Closed(value) => std::ptr::from_ref(value),
            };
        }
        slots
    }

    /// Consume the pointer immediately. Only write=true permits stores. Open
    /// captures refer to the current register stack, closed ones use the
    /// same remembered set as an interpreter write.
    #[inline(always)]
    pub fn jit_upvalue_slot(&mut self, closure: JsValue, index: usize, write: bool, stack: *mut JsValue) -> *mut JsValue {
        if !write { return self.jit_read_upvalues(closure, [index], stack)[0].cast_mut(); }
        let cell = self.jit_capture_cells(closure)[index].0 as usize;
        match self.heap.upvalues[cell].as_mut().expect("live capture") {
            Upvalue::Open(slot) => {
                assert!(*slot < self.stack.capacity());
                stack.wrapping_add(*slot)
            }
            Upvalue::Closed(value) => {
                if self.heap.objects.tracking() && self.heap.marks.upvalues.get(cell) {
                    self.heap.marks.gen.dirty_upvalues.insert(cell);
                }
                std::ptr::from_mut(value)
            }
        }
    }

    /// A class with no field initializer has no script to run at this step.
    pub fn jit_no_instance_fields(&self, ctor: JsValue) -> bool {
        ctor.as_obj().is_some_and(|id| self.heap.closure_field_init(id).is_none())
    }

    pub fn jit_dispatch(&self) -> &[JitDispatchEntry] {
        &self.heap.jit_table
    }

    pub fn jit_activation_depth(&self) -> u32 {
        self.heap.jit_epoch.depth()
    }

    #[doc(hidden)]
    pub fn jit_allocation(&self, func: FuncId) -> Option<&dyn std::any::Any> {
        self.heap.jit_meta.get(func.0 as usize)?.installed.as_ref()?.allocation.as_deref()
    }

    /// Where native code finds what `entry` caches for `receiver`, if it can use that.
    fn jit_row(heap: &GcHeap, proto_epoch: u64, entry: &IcSite, kind: PropAccess, receiver: ObjId) -> Option<JitMonoIc> {
        use JitAccess::*;
        let objects = &heap.objects;
        let obj = objects.get_live(receiver.0);
        let (flags, proto) = (obj.shape_flags, obj.proto_raw);
        let write = kind != PropAccess::Get;
        let key = header(proto, flags) & if write { JIT_WRITE_MASK } else { JIT_READ_MASK };
        let inherits = |epoch: u64, from: ObjId| proto == from.0 && epoch == proto_epoch;
        Some(match *entry {
            IcSite::OwnData { shape, slot } if !write && flags & IC_OWN_MASK == shape.0 => JitMonoIc::own(key, slot, [Own, Overflow]),
            IcSite::SetOwnWritable { shape, slot } if write && flags & IC_OWN_MASK == shape.0 => {
                JitMonoIc::own(key, slot, [SetOwn, SetOverflow])
            }
            // A native row only tests the exotic bit. Arrays and typed
            // arrays need the exact receiver kind from the VM site.
            IcSite::ProtoData { receiver_shape, receiver_proto, epoch, holder, holder_slot }
                if !write && flags & IC_OWN_MASK == receiver_shape.0
                    && inherits(epoch, receiver_proto) && objects.get_live(holder.0).is_proto() =>
            {
                let slot = held_slot(holder, holder_slot.into());
                JitMonoIc { key, epoch, slot, access: Inherited, next: 0 }
            }
            IcSite::ProtoGetter { receiver_shape, receiver_proto, epoch, holder, holder_slot, kind: crate::ic::ReceiverKind::Plain }
            | IcSite::ProtoSetter { receiver_shape, receiver_proto, epoch, holder, holder_slot, kind: crate::ic::ReceiverKind::Plain }
                if kind != PropAccess::Define && write == matches!(entry, IcSite::ProtoSetter { .. })
                    && flags & IC_OWN_MASK == receiver_shape.0 && inherits(epoch, receiver_proto)
                    && objects.get_live(holder.0).is_proto() =>
            {
                // Changing or removing this descriptor bumps the prototype
                // epoch. Updating either half in place preserves the ID.
                // Collection clears these weak rows before reusing IDs.
                let holder = objects.get_live(holder.0);
                let idx = usize::from(holder_slot);
                if epoch == 0 || !heap.shapes.get(holder.shape()).props.get(idx)?.flags.accessor() {
                    return None;
                }
                let pair = holder.slot_or_hole(idx);
                heap.accessors.get(pair.as_accessor()?.0 as usize)?.as_ref()?;
                let slot = pair.bits();
                let access = if write { Setter } else { Getter };
                JitMonoIc { key, epoch, slot, access, next: 0 }
            }
            IcSite::SetTransitionAdd { old_shape, receiver_proto, epoch, new_shape, slot }
                if write && flags & IC_ADD_MASK == old_shape.0 | OBJ_FLAG_EXTENSIBLE && usize::from(slot) < INLINE_SLOTS + OVERFLOW_SLOTS
                    && (kind == PropAccess::Define || inherits(epoch, receiver_proto)) =>
            {
                JitMonoIc { epoch: proto_epoch, next: new_shape.0, ..JitMonoIc::own(key, slot, [Add, AddOverflow]) }
            }
            _ => return None,
        })
    }

    /// Where native code finds what `entry` caches for strings.
    fn jit_string_row(proto_epoch: u64, current_realm: u16, entry: &IcSite) -> Option<JitMonoIc> {
        let IcSite::PrimProto { prim_kind: crate::ic::STRING_KIND, realm, epoch, holder, holder_slot } = *entry else { return None };
        (realm == current_realm && epoch == proto_epoch).then(|| JitMonoIc {
            key: string_header(realm) & JIT_READ_MASK,
            epoch,
            slot: held_slot(holder, holder_slot.into()),
            access: JitAccess::Inherited,
            next: 0,
        })
    }

    /// What native code reads as the header of a string.
    #[inline]
    pub fn jit_string_header(&self) -> u64 {
        string_header(self.current_realm.0)
    }

    /// The table of `JIT_SHARED_ROWS`, which native code with property sites has.
    #[inline]
    pub fn jit_shared_rows(&self) -> *const JitMonoIc {
        self.heap.jit_shared_rows.as_ptr()
    }

    /// Gives native code the entry of property site `ic` that matches `receiver`.
    pub fn jit_refresh_ic(&mut self, func: FuncId, ic: u16, kind: PropAccess, receiver: JsValue) {
        self.refresh_row(func, ic, kind, receiver);
    }

    fn refresh_row(&mut self, func: FuncId, ic: u16, kind: PropAccess, receiver: JsValue) -> Option<JitMonoIc> {
        let id = receiver.as_obj().filter(|&id| self.heap.is_live_obj(id));
        if id.is_none() && !(receiver.is_string() && kind == PropAccess::Get) {
            return None;
        }
        let atom = self.heap.func(func).ic_atoms[ic as usize];
        let entries = match &self.heap.ic_tables[func.0 as usize][ic as usize] {
            IcSite::Poly { len, entries } => &entries[..*len as usize],
            IcSite::Megamorphic => {
                let id = id.filter(|_| kind != PropAccess::Define)?;
                let obj = self.heap.objects.get_live(id.0);
                let entry = self.mega_cache.ic_entry(obj, atom, kind == PropAccess::Set)?;
                std::slice::from_ref(entry)
            }
            entry => std::slice::from_ref(entry),
        };
        let mut row = entries.iter().find_map(|entry| match id {
            Some(id) => Self::jit_row(&self.heap, self.proto_epoch, entry, kind, id),
            None => Self::jit_string_row(self.proto_epoch, self.current_realm.0, entry),
        })?;
        let epoch = self.proto_epoch;
        if kind == PropAccess::Get {
            row.next = atom.0;
        }
        let ways = self.jit_ways(func, ic, row.epoch)?;
        let free = |old: &JitMonoIc| old.key == row.key || old.access == JitAccess::Empty || old.epoch != 0 && old.epoch != epoch;
        if let Some(place) = ways.iter_mut().find(|old| free(old)) {
            *place = row;
        } else if kind == PropAccess::Get {
            let index = jit_shared_row(row.key, atom);
            if row.epoch != 0 && self.heap.objects.tracking() {
                self.heap.marks.gen.dirty_shared_rows.insert(index);
            }
            self.heap.jit_shared_rows[index] = row;
        } else {
            ways[JIT_IC_WAYS - 1] = row;
        }
        Some(row)
    }

    /// Gives native code the binding global site `ic` has cached.
    pub fn jit_refresh_global(&mut self, func: FuncId, ic: u16, write: bool) {
        let row = match *self.heap.ic_site(func, ic) {
            IcSite::GlobalLex { epoch, lex_idx, is_const } if !(write && is_const) => JitMonoIc {
                epoch,
                access: if write { JitAccess::SetLexical } else { JitAccess::Lexical },
                slot: held_slot(ObjId::NONE, lex_idx),
                ..JitMonoIc::EMPTY
            },
            IcSite::GlobalSlot { epoch, slot, writable } if writable || !write => JitMonoIc {
                epoch,
                access: if write { JitAccess::SetGlobal } else { JitAccess::Global },
                slot: held_slot(self.global, slot.into()),
                ..JitMonoIc::EMPTY
            },
            _ => return,
        };
        if row.epoch != self.global_epoch {
            return;
        }
        if let Some(ways) = self.jit_ways(func, ic, row.epoch) {
            ways[0] = row;
        }
    }

    /// The rows of site `ic`, when `func` is compiled.
    fn jit_ways(&mut self, func: FuncId, ic: u16, epoch: u64) -> Option<&mut [JitMonoIc; JIT_IC_WAYS]> {
        let ways = self.heap.jit_ic_caches.get_mut(func.0 as usize)?.as_chunks_mut().0.get_mut(ic as usize)?;
        // Epoch-free own rows contain only a shape and a displacement.
        if epoch != 0 && self.heap.objects.tracking() { self.heap.marks.gen.dirty_ics.insert((func, ic)); }
        Some(ways)
    }
}
