//! Baseline RIR. Registers live in the running frame's VM stack slots. Small functions
//! keep each register in an RIR virtual register between calls: helpers,
//! the collector and the interpreter see VM storage, which every live cell is written
//! back to before a helper and read again after it. Slow paths enter with the
//! instruction unexecuted.
//!
//! A call finds its callee's native code in a cache and enters it directly. The callee
//! pushes its own frame, or declines before it has changed anything; the caller pops it.
use crate::runtime::{self, DenseView, NativeTarget, FastHost, Helper, JsJitCtx as Ctx, DENSE_VIEWS};
use crate::verify::{self, Flow, Layout, Site, MAX_TRACKED_REGS};
use makepad_js::bytecode::FunctionBytecode;
use makepad_js::jit::*;
use makepad_js::reg_bytecode::{bit_imm, class_op, convert, inc_dec, insns, special, unary_misc, Insn, Opcode};
use makepad_js::vm::CallFrame;
use makepad_js::object::{JsObject, ObjectKind};
use makepad_js::{value::f64_to_int32, Atom, JsValue, ObjId};
#[cfg(target_arch = "aarch64")]
use relax_backend::arm64 as target;
use relax_backend::rir::*;
use relax_backend::passes;
#[cfg(not(target_arch = "aarch64"))]
use relax_backend::x64 as target;
use std::collections::{BTreeMap, BTreeSet};
use std::mem::{offset_of, size_of};

#[path = "numeric_loop.rs"]
mod numeric_loop;
#[path = "tier2/mod.rs"]
pub(crate) mod tier2;

// A target key holds the realm in the otherwise unused bits between
// the object tag and the full object id. Captures use the tagged value.
const CALLEE_VALUE_MASK: u64 = TAG_FULL | u32::MAX as u64;

#[test]
fn callee_key_separates_realm_from_closure() {
    for id in [0, 1, 0x8000_0000, u32::MAX] {
        let closure = JsValue::from_obj(ObjId(id));
        for realm in 0..=u16::MAX {
            let key = closure.bits() | u64::from(realm) << 32;
            assert_eq!(key & CALLEE_VALUE_MASK, closure.bits());
            assert_eq!((key >> 32) as u16, realm);
        }
    }
}

#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(size_of::<JsObject>() == 64 && INLINE_SLOTS_OFFSET == 8 && KIND_OFFSET == 48);
    assert!(size_of::<JitObjectSlot>() == 16 && offset_of!(JitObjectSlot, object) == 0);
    assert!(offset_of!(JitObjectSlot, overflow) == 8);
    assert!(size_of::<JitDenseSlot>() == 16 && offset_of!(JitDenseSlot, elements) == 0);
    assert!(offset_of!(JitDenseSlot, dense) == 8 && offset_of!(JitDenseSlot, length) == 12);
    assert!(size_of::<NativeTarget>() == 80 && offset_of!(NativeTarget, key) == 0);
    assert!(size_of::<makepad_js::value::UpvalueId>() == 4 && offset_of!(makepad_js::value::UpvalueId, 0) == 0);
    assert!(offset_of!(NativeTarget, entry) == 8 && offset_of!(NativeTarget, ics) == 16);
    assert!(offset_of!(NativeTarget, tier2_data) == 24);
    assert!(offset_of!(NativeTarget, closure) == 32 && offset_of!(NativeTarget, consts) == 48);
    assert!(offset_of!(NativeTarget, frame_shape) == 56 && offset_of!(NativeTarget, field) == 64);
    assert!(offset_of!(NativeTarget, field_op) == 72);
    assert!(offset_of!(runtime::TargetOps, scalar) == 0 && offset_of!(runtime::TargetOps, array) == 1);
    assert!(offset_of!(NativeTarget, builtin) == 75 && offset_of!(NativeTarget, mask) == 76);
    assert!(size_of::<JitMonoIc>() == 32 && offset_of!(JitMonoIc, key) == 0);
    assert!(offset_of!(JitMonoIc, epoch) == 8 && offset_of!(JitMonoIc, slot) == 16);
    assert!(offset_of!(JitMonoIc, access) == 24 && offset_of!(JitMonoIc, next) == 28);
    assert!(size_of::<JitInit>() == 72 && offset_of!(JitInit, argc) == 0);
    assert!(offset_of!(JitInit, func) == 4 && offset_of!(JitInit, proto) == 8);
    assert!(offset_of!(JitInit, header) == 16 && offset_of!(JitInit, method_slot) == 24);
    assert!(offset_of!(JitInit, method) == 32 && offset_of!(JitInit, method_header) == 40);
    assert!(offset_of!(JitInit, apply_slot) == 48 && offset_of!(JitInit, apply) == 56);
    assert!(offset_of!(JitInit, zero_default) == 64);
    assert!(JitFreeList::CURSOR == 0 && JitFreeList::END == 8 && JitFreeList::SLOTS == 16);
    assert!(JitFreeList::EXTRA == 88 && JitFreeList::LIMIT == 96);
};

/// The two return registers of JitObjectSlot.
#[derive(Clone, Copy)]
struct ObjectView {
    object: VReg,
    overflow: VReg,
}

// The header of an object, which cache rows are checked against, has the shape in its upper half.
const SHAPE_FLAGS_OFFSET: usize = 4;

// A direct call writes a frame in 8-byte words.
const _: () = {
    assert!(size_of::<CallFrame>() == 48);
    assert!(offset_of!(CallFrame, kind) == 0);
    assert!(offset_of!(CallFrame, func) == 8 && offset_of!(CallFrame, frame_size) == 12);
    assert!(offset_of!(CallFrame, ret_reg) == 14);
    assert!(offset_of!(CallFrame, closure) == 16 && offset_of!(CallFrame, base) == 20);
    assert!(offset_of!(CallFrame, pc) == 24 && offset_of!(CallFrame, caller_realm) == 28);
    assert!(offset_of!(CallFrame, is_construct) == 30 && offset_of!(CallFrame, native_retired) == 31);
    assert!(offset_of!(CallFrame, args_start) == 32 && offset_of!(CallFrame, args_len) == 36);
};
const FRAME: usize = size_of::<CallFrame>();

/// An operand, with its value when that is the same on every execution.
#[derive(Clone, Copy)]
struct Val {
    v: VReg,
    k: Option<JsValue>,
}

/// What a fast path takes.
#[derive(Clone, Copy)]
enum Class {
    Int,
    Number,
}

#[derive(Clone, Copy)]
struct FieldPair {
    pc: usize,
    ic: u16,
    chain: bool,
}

#[derive(Clone, Copy)]
struct Returned {
    register: usize,
    value: VReg,
    ready: u32,
}

struct Builder<'a> {
    f: Func,
    bb: u32,
    ctx: VReg,
    stack: VReg,
    blocks: Vec<u32>,
    exit: u32,
    panic_exit: Option<u32>,
    /// Attached calls may supply the next VM entry's boxed result directly.
    returned: BTreeMap<usize, Returned>,
    /// The virtual register for each nonconstant cell, or None to keep
    /// them all in VM storage.
    cells: Option<Vec<Option<VReg>>>,
    dense: Option<VReg>,
    /// Operations that already have a specialized loop body.
    loop_fallback: BTreeSet<usize>,
    field_pairs: BTreeMap<usize, FieldPair>,
    prefetched: Option<(usize, VReg)>,
    /// The function's cache rows and its closure.
    ics: VReg,
    closure: VReg,
    /// Entry closure and immutable cell ids, copied before any reentry
    /// can replace the callee cache way. Inlined bodies use their own closure.
    captures: (VReg, Vec<Option<VReg>>),
    consts: VReg,
    /// The registers last given a method named `call`.
    call_methods: BTreeSet<u32>,
    /// Last method lookup for each call window. A hint only.
    methods: BTreeMap<u32, JitMethodHint>,
    profile: Option<JitProfile<'a>>,
    code: &'a FunctionBytecode,
    layout: &'a Layout,
    flow: &'a Flow,
}

/// Keep cell promotion for compact loops. In larger functions, spilling
/// all live locals around each potential helper inflates the native frame.
const MAX_CELL_INSNS: usize = 80;
pub(crate) const SHORT_BODY: usize = 24;

/// The element accesses of a function without a loop that find their array each time. More,
/// as in the matrix functions of a 3D library, repay setting up views.
const MAX_DIRECT_ELEMENTS: usize = 4;

/// Short methods can keep intermediate values off the VM stack for
/// most of the call. Longer bodies only repay promotion in loops.
pub(crate) fn wants_cells(layout: &Layout, flow: &Flow) -> bool {
    layout.frame_size <= MAX_TRACKED_REGS
        && flow.sites.len() <= MAX_CELL_INSNS
        && (flow.loops() || flow.sites.len() <= SHORT_BODY)
}

/// The registers in a tracked set, in order.
fn regs(mut set: u64) -> impl Iterator<Item = usize> {
    std::iter::from_fn(move || {
        if set == 0 { return None; }
        let r = set.trailing_zeros();
        set &= set - 1;
        Some(r as usize)
    })
}

fn comparison_condition(op: Opcode) -> Cond {
    use Opcode::*;
    match op {
        Lt | JmpFalseLt => Cond::Lt,
        Le | JmpFalseLe => Cond::Le,
        Gt | JmpFalseGt => Cond::Gt,
        Ge | JmpFalseGe => Cond::Ge,
        Eq | StrictEq | JmpFalseEq | JmpFalseStrictEq => Cond::Eq,
        _ => Cond::Ne,
    }
}

/// The operator and operand of a `BitImm`.
fn bit_operands(c: u32) -> (Opcode, i32) {
    let (op, k) = bit_imm::unpack(c as u8);
    let op = match op {
        bit_imm::SHL => Opcode::Shl,
        bit_imm::SHR => Opcode::Shr,
        bit_imm::USHR => Opcode::UShr,
        bit_imm::AND => Opcode::BitAnd,
        bit_imm::OR => Opcode::BitOr,
        _ => Opcode::BitXor,
    };
    (op, k)
}

/// Decode the arithmetic forms with a fixed operand. Negation consumes zero
/// on the left. The baseline uses `literal` for constant-pool operands since
/// their heap ids can differ when native code is shared.
fn arithmetic_constant(code: &FunctionBytecode, op: Opcode, c: u32) -> Option<(Opcode, JsValue)> {
    use Opcode::*;
    Some(match op {
        AddI8 => (Add, JsValue::from_i32(i32::from(c as u8 as i8))),
        AddK => (Add, code.consts[c as usize]),
        BitAndK => (BitAnd, code.consts[c as usize]),
        BitImm => {
            let (op, k) = bit_operands(c);
            (op, JsValue::from_i32(k))
        }
        IncDec => (if c as u8 & 1 == inc_dec::INC { Add } else { Sub }, JsValue::from_i32(1)),
        Neg => (Neg, JsValue::ZERO),
        _ => return None,
    })
}

impl Builder<'_> {
    fn emit(&mut self, inst: Inst) {
        self.f.blocks.at_mut(self.bb as usize).push(inst, 0);
    }
    fn emit_call(&mut self, callee: Callee, args: impl AsRef<[VReg]>, rets: impl AsRef<[VReg]>) {
        let call = self.f.ops.call(callee, args, rets);
        self.emit(call);
    }
    fn term(&mut self, t: Term) {
        self.f.blocks[self.bb as usize].term = t;
    }
    fn int(&mut self, n: u64) -> VReg {
        let r = self.f.vreg(Cls::I);
        self.emit(Inst::Iconst(r, n as i64));
        r
    }
    /// Keep script-chosen bytes out of native immediates. The context
    /// provides the process key at execution, after optimization and linking.
    fn blinded(&mut self, n: u64) -> VReg {
        let hidden = self.int(n ^ runtime::constant_mask());
        let key = self.field(offset_of!(Ctx, constant_mask), 8);
        self.alu(IOp::Xor, U64, hidden, key)
    }
    fn load(&mut self, base: VReg, offset: usize, width: u8) -> VReg {
        let r = self.f.vreg(Cls::I);
        self.emit(Inst::Load(Mem::Int(width, false), r, base, offset as i32));
        r
    }
    fn field(&mut self, offset: usize, width: u8) -> VReg {
        self.load(self.ctx, offset, width)
    }
    fn store(&mut self, base: VReg, offset: usize, width: u8, value: VReg) {
        self.emit(Inst::Store(Mem::Int(width, false), base, offset as i32, value));
    }
    /// The word `back` slots below the frame's first register: 1 the receiver, 2 the closure.
    fn below(&mut self, back: i32) -> VReg {
        let r = self.f.vreg(Cls::I);
        self.emit(Inst::Load(Mem::Int(8, false), r, self.stack, -8 * back));
        r
    }
    fn mov(&mut self, to: VReg, from: VReg) {
        self.emit(Inst::Mov(to, from));
    }
    fn cell(&self, r: u32) -> Option<VReg> {
        self.cells.as_ref()?[r as usize]
    }
    fn local(&mut self, r: u32) -> VReg {
        self.read(r).v
    }
    fn read(&mut self, r: u32) -> Val {
        if self.code.const_reg(r).is_some() {
            let first = self.code.consts.len() - self.code.const_regs as usize;
            return self.literal(first + (r as usize - self.code.const_base as usize));
        }
        // A later destination can alias a source. Snapshot operands before
        // any write, just as a load would for an unpromoted register.
        let v = if let Some(cell) = self.cell(r) {
            let v = self.f.vreg(Cls::I);
            self.mov(v, cell);
            v
        } else {
            self.load(self.stack, r as usize * 8, 8)
        };
        Val { v, k: None }
    }
    /// Only immediate values have the same bits in every heap. String and
    /// BigInt ids come from the running function, even on a code-cache hit.
    fn literal(&mut self, index: usize) -> Val {
        let k = self.code.consts[index];
        if verify::immediate(k) {
            self.constant(k)
        } else {
            Val { v: self.load(self.consts, index * 8, 8), k: None }
        }
    }
    fn constant(&mut self, k: JsValue) -> Val {
        Val { v: self.blinded(k.bits()), k: Some(k) }
    }
    fn put(&mut self, r: u32, v: VReg) {
        if let Some(cell) = self.cell(r) {
            self.mov(cell, v);
        } else {
            self.store(self.stack, r as usize * 8, 8, v);
        }
    }
    fn live(&self, pc: usize) -> u64 {
        self.flow.live(pc).unwrap_or(0)
    }
    /// Writes the cells of `set` back to VM storage.
    fn flush(&mut self, set: u64) {
        for r in regs(set) {
            let Some(cell) = self.cell(r as u32) else { continue };
            self.store(self.stack, r * 8, 8, cell);
        }
    }
    /// Reads the cells of `set` from VM storage.
    fn reload(&mut self, set: u64) {
        for r in regs(set) {
            let Some(cell) = self.cell(r as u32) else { continue };
            self.emit(Inst::Load(Mem::Int(8, false), cell, self.stack, (r * 8) as i32));
        }
    }
    /// Continues at `pc` after VM storage may have changed.
    fn resume_at(&mut self, pc: usize) {
        self.reload(self.live(pc));
        self.jump(self.blocks[pc]);
    }
    fn alu(&mut self, op: IOp, ty: IntTy, a: VReg, b: VReg) -> VReg {
        let r = self.f.vreg(Cls::I);
        self.emit(Inst::IBin(op, ty, r, a, b));
        r
    }
    fn imm(&mut self, op: IOp, a: VReg, k: u64) -> VReg {
        let r = self.f.vreg(Cls::I);
        self.emit(Inst::IBinI(op, U64, r, a, k as i64));
        r
    }
    fn cmp(&mut self, c: Cond, signed: bool, a: VReg, b: VReg) -> VReg {
        let r = self.f.vreg(Cls::I);
        self.emit(Inst::ICmp(c, signed, r, a, b));
        r
    }
    fn cmpi(&mut self, c: Cond, a: VReg, k: u64) -> VReg {
        let r = self.f.vreg(Cls::I);
        self.emit(Inst::ICmpI(c, false, r, a, k as i64));
        r
    }
    fn conv(&mut self, conv: Conv, cls: Cls, v: VReg) -> VReg {
        let r = self.f.vreg(cls);
        self.emit(Inst::Conv(conv, r, v));
        r
    }
    fn select(&mut self, c: VReg, yes: VReg, no: VReg) -> VReg {
        let r = self.f.vreg(Cls::I);
        self.emit(Inst::Sel(r, c, yes, no));
        r
    }
    fn guard(&mut self, cond: VReg, fail: u32) {
        let ok = self.f.block();
        self.term(Term::Branch(cond, ok, fail));
        self.bb = ok;
    }
    fn guard_cmp(&mut self, c: Cond, signed: bool, a: VReg, b: VReg, fail: u32) {
        let condition = self.cmp(c, signed, a, b);
        self.guard(condition, fail);
    }
    fn guard_cmpi(&mut self, c: Cond, a: VReg, k: u64, fail: u32) {
        let condition = self.cmpi(c, a, k);
        self.guard(condition, fail);
    }
    /// A hole signals a missing element, an uninitialized binding or a failed lookup.
    fn guard_present(&mut self, value: VReg, fail: u32) {
        self.guard_cmpi(Cond::Ne, value, JsValue::HOLE.bits(), fail);
    }
    fn jump(&mut self, bb: u32) {
        self.term(Term::Jump(bb));
    }
    fn tag(&mut self, value: VReg) -> VReg {
        self.imm(IOp::And, value, TAG_FULL)
    }
    fn boxed(&mut self, i: VReg) -> VReg {
        let lo = self.conv(Conv::IntToInt(U32), Cls::I, i);
        self.imm(IOp::Or, lo, TAG_INT32)
    }
    /// The int32 in `val`, sign extended.
    fn word(&mut self, val: Val) -> VReg {
        match val.k.and_then(JsValue::as_int) {
            Some(k) => self.blinded(i64::from(k) as u64),
            None => self.conv(Conv::IntToInt(I32), Cls::I, val.v),
        }
    }
    /// The double a number holds.
    fn double(&mut self, val: Val) -> VReg {
        match val.k.and_then(JsValue::as_number) {
            Some(k) => {
                let bits = self.blinded(k.to_bits());
                self.conv(Conv::BitsToF(true), Cls::F64, bits)
            }
            None => self.float(val.v),
        }
    }
    /// Continues when every one of `vals` is of `class`, else leaves for `fail`. False
    /// when a constant is not: every path has left.
    fn guard_all(&mut self, vals: &[Val], class: Class, fail: u32) -> bool {
        let mut all = None;
        for val in vals {
            if let Some(k) = val.k {
                let is = match class {
                    Class::Int => k.is_int(),
                    Class::Number => k.is_number(),
                };
                if is {
                    continue;
                }
                self.jump(fail);
                return false;
            }
            let is = match class {
                Class::Int => {
                    let tag = self.tag(val.v);
                    self.cmpi(Cond::Eq, tag, TAG_INT32)
                }
                Class::Number => self.cmpi(Cond::Lt, val.v, TAG_SPECIAL),
            };
            all = Some(match all {
                Some(all) => self.alu(IOp::And, U64, all, is),
                None => is,
            });
        }
        if let Some(all) = all {
            self.guard(all, fail);
        }
        true
    }
    fn float(&mut self, v: VReg) -> VReg {
        self.float_core(v, None)
    }
    fn float_core(&mut self, v: VReg, fail: Option<u32>) -> VReg {
        // Only the tagged path needs to check for non-numbers.
        let (int, double, done) = (self.f.block(), self.f.block(), self.f.block());
        let out = self.f.vreg(Cls::F64);
        // Unboxed arithmetic expects a floating value. Place the
        // integer conversion and its tag check outside that path.
        let (cond, first, second) = if fail.is_some() {
            (Cond::Lt, double, int)
        } else {
            (Cond::Ge, int, double)
        };
        let test = self.cmpi(cond, v, TAG_INT32);
        self.term(Term::Branch(test, first, second));
        self.bb = double;
        let bits = self.conv(Conv::BitsToF(true), Cls::F64, v);
        self.mov(out, bits);
        self.jump(done);
        self.bb = int;
        if let Some(slow) = fail {
            let valid = self.cmpi(Cond::Lt, v, TAG_SPECIAL);
            self.guard(valid, slow);
        }
        // RIR integer-to-float converts an already extended machine word.
        let payload = self.conv(Conv::IntToInt(I32), Cls::I, v);
        let converted = self.conv(Conv::IntToF(I64, true), Cls::F64, payload);
        self.mov(out, converted);
        self.jump(done);
        self.bb = done;
        out
    }
    fn fcmp(&mut self, c: Cond, a: VReg, b: VReg) -> VReg {
        let r = self.f.vreg(Cls::I);
        self.emit(Inst::FCmp(c, true, r, a, b));
        r
    }
    /// NaN payloads become observable when an integer view aliases the buffer.
    fn canonical_bits(&mut self, v: VReg) -> (VReg, VReg) {
        let bits = self.conv(Conv::FToBits(true), Cls::I, v);
        // Discard the sign. Only a NaN has greater magnitude than infinity.
        let magnitude = self.imm(IOp::Shl, bits, 1);
        let ordered = self.cmpi(Cond::Le, magnitude, f64::INFINITY.to_bits() << 1);
        let nan = self.int(CANON_NAN);
        (bits, self.select(ordered, bits, nan))
    }

    /// A bitwise round trip also rejects negative zero and NaNs.
    fn exact_i32(&mut self, v: VReg, bits: VReg) -> (VReg, VReg) {
        let integer = self.conv(Conv::FToInt(true, I32), Cls::I, v);
        let back = self.conv(Conv::IntToF(I32, true), Cls::F64, integer);
        let back = self.conv(Conv::FToBits(true), Cls::I, back);
        let exact = self.cmp(Cond::Eq, false, bits, back);
        (integer, exact)
    }

    fn box_float(&mut self, v: VReg) -> VReg {
        let (bits, canonical) = self.canonical_bits(v);
        let out = self.f.vreg(Cls::I);
        self.mov(out, canonical);
        // JsValue::number packs exact int32 values, preserving the sign of -0.
        let (maybe_int, done) = (self.f.block(), self.f.block());
        let fraction = self.imm(IOp::And, bits, FRACTION_BITS);
        let fraction = self.cmpi(Cond::Ne, fraction, 0);
        self.term(Term::Branch(fraction, done, maybe_int));
        self.bb = maybe_int;
        let (integer, exact) = self.exact_i32(v, bits);
        let boxed = self.boxed(integer);
        let value = self.select(exact, boxed, canonical);
        self.mov(out, value);
        self.jump(done);
        self.bb = done;
        out
    }

    /// Reads the start of the registers again: every helper republishes it.
    fn rebase(&mut self) {
        self.emit(Inst::Load(Mem::Int(8, false), self.stack, self.ctx, offset_of!(Ctx, stack_ptr) as i32));
    }

    /// runtime::helper returns the new window only when this frame may continue.
    fn step(&mut self, sym: Sym, args: Vec<VReg>) {
        self.emit_call(Callee::Host(sym), args, [self.stack]);
        self.guard(self.stack, self.exit);
    }

    fn run_helper(&mut self, site: Site, kind: Helper) {
        let pc = self.int(site.pc as u64);
        let views = self.dense.unwrap_or_else(|| self.int(0));
        self.step(kind.sym(), vec![self.ctx, pc, views]);
    }

    fn helper(&mut self, site: Site, kind: Helper) {
        if let Some((_, value)) = self.prefetched {
            // A coercion or accessor can observe and change any field.
            self.emit(Inst::Iconst(value, JsValue::HOLE.bits() as i64));
        }
        self.flush(self.live(site.pc));
        self.run_helper(site, kind);
        let terminator = site.insn.op.is_terminator();
        let Some(target) = site.target() else {
            // A completed throw or tail call has left through its status.
            return if terminator { self.term(Term::Unreachable) } else { self.resume_at(site.next) };
        };
        if terminator {
            return self.resume_at(target);
        }
        let actual = self.field(offset_of!(Ctx, pc), 4);
        let taken = self.cmpi(Cond::Eq, actual, target as u64);
        let (yes, no) = (self.f.block(), self.f.block());
        self.term(Term::Branch(taken, yes, no));
        self.bb = yes;
        self.resume_at(target);
        self.bb = no;
        self.resume_at(site.next);
    }

    /// The caller and all entries must fit, including inlined calls without a physical frame.
    fn guard_frame_room(&mut self, entries: u64, fail: u32) -> VReg {
        let caller = self.field(offset_of!(Ctx, frame), 8);
        let last = self.imm(IOp::Add, caller, FRAME as u64 * entries);
        let end = self.field(offset_of!(Ctx, frames_end), 8);
        self.guard_cmp(Cond::Lt, false, last, end, fail);
        last
    }

    /// Pays for a loop iteration, or leaves for `slow` when a safepoint is due.
    fn charge(&mut self, slow: u32) {
        self.charge_entries(1, slow);
    }

    fn charge_entries(&mut self, entries: u64, slow: u32) {
        let fuel = self.field(offset_of!(Ctx, ops_left), 8);
        self.check_entries(fuel, entries, slow);
        self.debit(fuel, entries);
    }

    fn check_entries(&mut self, fuel: VReg, entries: u64, slow: u32) {
        let low = self.imm(IOp::And, fuel, POLL_MASK);
        let threshold = self.field(offset_of!(Ctx, threshold), 4);
        let threshold = if entries == 1 { threshold } else { self.imm(IOp::Add, threshold, entries - 1) };
        self.guard_cmp(Cond::Gt, false, low, threshold, slow);
    }

    fn debit(&mut self, fuel: VReg, entries: u64) {
        let new = self.imm(IOp::Sub, fuel, entries);
        self.store(self.ctx, offset_of!(Ctx, ops_left), 8, new);
    }

    /// Writes `v`, unless it is the hole a fast host answers a miss with, to the
    /// instruction's destination. A miss runs the whole instruction in a helper.
    fn deliver(&mut self, site: Site, v: VReg, kind: Helper) {
        let slow = self.f.block();
        self.guard_present(v, slow);
        self.put(site.insn.a, v);
        self.jump(self.blocks[site.next]);
        self.bb = slow;
        self.helper(site, kind);
    }

    /// Goes on when `ok`, else runs the instruction in a helper.
    fn check(&mut self, site: Site, ok: VReg) {
        let slow = self.f.block();
        self.term(Term::Branch(ok, self.blocks[site.next], slow));
        self.bb = slow;
        self.helper(site, Helper::Cold);
    }

    fn fast_host(&mut self, kind: FastHost, args: Vec<VReg>) -> VReg {
        // A named index can borrow the same bytes through another view, even
        // on a read. Indexed hosts refresh their own views after the borrow.
        if self.layout.index_keys && matches!(kind, FastHost::GetProp | FastHost::SetProp) {
            self.clear_dense_views();
        }
        let ret = self.f.vreg(Cls::I);
        let mut call_args = Vec::with_capacity(1 + args.len());
        call_args.push(self.ctx);
        call_args.extend(args);
        self.emit_call(Callee::Host(kind.sym()), call_args, [ret]);
        self.check_panic();
        ret
    }

    /// Drop every view before reentry, GC, or a call that can move backing
    /// storage. Zeroing both lengths prevents reading any expired pointer.
    fn clear_dense_views(&mut self) {
        let Some(views) = self.dense else { return };
        let zero = self.int(0);
        for i in 0..DENSE_VIEWS {
            self.store(views, i * size_of::<DenseView>() + offset_of!(DenseView, read_len), 8, zero);
        }
    }

    /// The view that may hold the receiver `obj`.
    fn view(&mut self, views: VReg, obj: VReg) -> VReg {
        // Match DenseView::publish, including its stride-two mixing.
        let high = self.imm(IOp::Shr, obj, 2);
        let mixed = self.alu(IOp::Add, U64, obj, high);
        let index = self.imm(IOp::And, mixed, (DENSE_VIEWS - 1) as u64);
        let off = self.imm(IOp::Mul, index, size_of::<DenseView>() as u64);
        self.alu(IOp::Add, U64, views, off)
    }

    /// Both slot descriptors return a null pointer on panic. Only a
    /// failed lookup needs to distinguish an ordinary miss from unwind.
    fn slot_view(&mut self, kind: FastHost, bits: VReg, packed: Option<bool>, fail: u32) -> (VReg, VReg) {
        let args = match packed {
            Some(packed) => vec![self.ctx, bits, self.int(packed.into())],
            None => vec![self.ctx, bits],
        };
        self.slot_call(kind, args, fail)
    }

    fn slot_call(&mut self, kind: FastHost, args: Vec<VReg>, fail: u32) -> (VReg, VReg) {
        let (ptr, extra) = (self.f.vreg(Cls::I), self.f.vreg(Cls::I));
        self.emit_call(Callee::Host(kind.sym()), args, [ptr, extra]);
        if cfg!(any(panic = "unwind", relax)) {
            let live = self.f.block();
            let miss = self.f.block();
            self.term(Term::Branch(ptr, live, miss));
            self.bb = miss;
            self.check_panic();
            self.jump(fail);
            self.bb = live;
        } else {
            self.guard(ptr, fail);
        }
        (ptr, extra)
    }

    fn array_length(&mut self, obj: VReg, fail: u32) -> VReg {
        let (_, lengths) = self.slot_view(FastHost::ReadDense, obj, Some(false), fail);
        self.imm(IOp::Shr, lengths, 32)
    }

    /// The low half of the length register is the initialized prefix.
    /// A signed int32 can reach at most 2^31 elements.
    fn ordinary_storage(&mut self, obj: VReg, write: bool, packed: bool, fail: u32) -> (VReg, VReg) {
        let kind = if write { FastHost::WriteDense } else { FastHost::ReadDense };
        let (data, lengths) = self.slot_view(kind, obj, Some(packed), fail);
        let len = self.conv(Conv::IntToInt(U32), Cls::I, lengths);
        let reach = self.int(i32::MAX as u64 + 1);
        let fits = self.cmp(Cond::Lt, false, len, reach);
        (data, self.select(fits, len, reach))
    }

    /// Preserve a data dependency even for bounds proven by a preheader.
    /// On a mispredicted guard, mask both the index and the base. The
    /// context supplies a safe word even when the real view is empty.
    fn masked_index(&mut self, data: VReg, idx: VReg, valid: VReg) -> (VReg, VReg) {
        let zero = self.int(0);
        let mask = self.alu(IOp::Sub, U64, zero, valid);
        let idx = self.alu(IOp::And, U64, idx, mask);
        let sink = self.imm(IOp::Add, self.ctx, offset_of!(Ctx, sink) as u64);
        let delta = self.alu(IOp::Xor, U64, data, sink);
        let delta = self.alu(IOp::And, U64, delta, mask);
        (self.alu(IOp::Xor, U64, delta, sink), idx)
    }

    /// Reads element `key` of `obj` into the instruction's destination, or writes it from
    /// register `from`. The rest is for the helper `general`.
    fn element(&mut self, site: Site, obj: VReg, key: VReg, from: Option<u32>, general: Helper) {
        let slow = self.f.block();
        if self.loop_fallback.contains(&site.pc) {
            return self.element_miss(site, obj, key, from, general, slow);
        }
        let write = from.is_some();
        let direct = self.f.block();
        let miss = self.f.block();
        let next = self.blocks[site.next];
        // For key = TAG_INT32 | n, an unsigned subtraction checks both the
        // tag and the index. Negative keys cannot be below the 2^31 limit.
        let idx = self.imm(IOp::Sub, key, TAG_INT32);
        let view = self.dense.map(|views| self.view(views, obj));
        let typed = if let Some(view) = view {
            let limit = if write { offset_of!(DenseView, write_len) } else { offset_of!(DenseView, read_len) };
            let len = self.load(view, limit, 4);
            let valid = self.cmp(Cond::Lt, false, idx, len);
            self.guard(valid, direct);
            let cached = self.load(view, offset_of!(DenseView, receiver), 8);
            let same = self.cmp(Cond::Eq, false, obj, cached);
            self.guard(same, direct);
            let data = self.load(view, offset_of!(DenseView, elements), 8);
            let typed = self.f.block();
            let kind = self.load(view, offset_of!(DenseView, kind), 4);
            let ordinary = self.cmpi(Cond::Eq, kind, u64::from(DenseView::ORDINARY));
            let matches = self.alu(IOp::And, U64, valid, same);
            let safe = self.alu(IOp::And, U64, matches, ordinary);
            let (base, index) = self.masked_index(data, idx, safe);
            self.guard(ordinary, typed);
            self.dense_element(site, base, index, from, slow);

            self.bb = typed;
            // Typed receivers that first appear after compilation use
            // the checked element host. Numeric loops have separate guards.
            if self.profile.is_none_or(|p| p.typed_elements) {
                Some((kind, matches, data))
            } else {
                self.jump(miss);
                None
            }
        } else {
            self.jump(direct);
            None
        };
        if let Some((kind, matches, data)) = typed {
            for (float, shift) in [(DenseView::FLOAT64, 3), (DenseView::FLOAT32, 2)] {
                let other = self.f.block();
                let is_float = self.cmpi(Cond::Eq, kind, float.into());
                let safe = self.alu(IOp::And, U64, matches, is_float);
                let (data, idx) = self.masked_index(data, idx, safe);
                self.guard(is_float, other);
                let offset = self.imm(IOp::Shl, idx, shift);
                let addr = self.alu(IOp::Add, U64, data, offset);
                let double = float == DenseView::FLOAT64;
                let mem = if double { Mem::F64 } else { Mem::F32 };
                if let Some(from) = from {
                    let val = self.local(from);
                    self.guard_cmpi(Cond::Lt, val, TAG_SPECIAL, slow);
                    let value = self.float(val);
                    let value = if double { value } else { self.conv(Conv::F64ToF32, Cls::F32, value) };
                    self.emit(Inst::Store(mem, addr, 0, value));
                } else {
                    // Typed bytes can contain any NaN payload, including a boxed tag.
                    let value = self.f.vreg(if double { Cls::F64 } else { Cls::F32 });
                    self.emit(Inst::Load(mem, value, addr, 0));
                    let number = if double { value } else { self.conv(Conv::F32ToF64, Cls::F64, value) };
                    let val = self.box_float(number);
                    self.put(site.insn.a, val);
                }
                self.jump(next);
                self.bb = other;
            }
            let input = from.map(|from| {
                let val = self.local(from);
                let tag = self.tag(val);
                self.guard_cmpi(Cond::Eq, tag, TAG_INT32, miss);
                val
            });
            for (integer, width) in [(DenseView::INT32, 4u8), (DenseView::UINT16, 2), (DenseView::UINT8, 1)] {
                let other = if width == 1 { miss } else { self.f.block() };
                let valid = self.cmpi(Cond::Eq, kind, integer.into());
                let safe = self.alu(IOp::And, U64, matches, valid);
                let (data, idx) = self.masked_index(data, idx, safe);
                self.guard(valid, other);
                let offset = if width > 1 { self.imm(IOp::Shl, idx, width.ilog2().into()) } else { idx };
                let addr = self.alu(IOp::Add, U64, data, offset);
                if let Some(val) = input {
                    self.store(addr, 0, width, val);
                } else {
                    let bits = self.load(addr, 0, width);
                    let val = self.boxed(bits);
                    self.put(site.insn.a, val);
                }
                self.jump(next);
                self.bb = other;
            }
        }

        self.bb = direct;
        // A computed name cannot hit dense storage. Skip the slot host.
        self.guard_cmpi(Cond::Le, idx, i32::MAX as u64, miss);
        let (data, len) = self.ordinary_storage(obj, write, false, miss);
        if let Some(view) = view {
            self.store(view, offset_of!(DenseView, receiver), 8, obj);
            self.store(view, offset_of!(DenseView, read_len), 4, len);
            let writable = if write { len } else { self.int(0) };
            self.store(view, offset_of!(DenseView, write_len), 4, writable);
            self.store(view, offset_of!(DenseView, elements), 8, data);
            let ordinary = self.int(DenseView::ORDINARY.into());
            self.store(view, offset_of!(DenseView, kind), 4, ordinary);
        }
        let valid = self.cmp(Cond::Lt, false, idx, len);
        let (base, index) = self.masked_index(data, idx, valid);
        self.guard(valid, miss);
        self.dense_element(site, base, index, from, miss);

        self.bb = miss;
        self.element_miss(site, obj, key, from, general, slow);
    }

    fn element_miss(&mut self, site: Site, obj: VReg, key: VReg, from: Option<u32>, general: Helper, slow: u32) {
        let views = match self.dense {
            Some(views) => views,
            None => self.int(0),
        };
        if let Some(from) = from {
            let val = self.local(from);
            let ok = self.fast_host(FastHost::SetElem, vec![obj, key, val, views]);
            self.guard_cmpi(Cond::Ne, ok, 0, slow);
        } else {
            let val = self.fast_host(FastHost::GetElem, vec![obj, key, views]);
            self.guard_present(val, slow);
            self.put(site.insn.a, val);
        }
        self.jump(self.blocks[site.next]);
        self.bb = slow;
        self.helper(site, general);
    }

    /// Reads or writes element `idx`, which is below the length, of the array elements at
    /// `data`, or leaves a hole for `hole`.
    fn dense_element(&mut self, site: Site, data: VReg, idx: VReg, from: Option<u32>, hole: u32) {
        let offset = self.imm(IOp::Shl, idx, 3);
        let addr = self.alu(IOp::Add, U64, data, offset);
        let old = self.load(addr, 0, 8);
        self.guard_present(old, hole);
        if let Some(from) = from {
            let val = self.local(from);
            self.guard_present(val, hole);
            self.store(addr, 0, 8, val);
        } else {
            self.put(site.insn.a, old);
        }
        self.jump(self.blocks[site.next]);
    }

    /// A writable descriptor is also the generational write barrier.
    fn object_view(&mut self, value: VReg, write: bool, fail: u32) -> ObjectView {
        let kind = if write { FastHost::WriteObject } else { FastHost::ReadObject };
        let (object, overflow) = self.slot_view(kind, value, None, fail);
        ObjectView { object, overflow }
    }

    fn masked_header(&mut self, object: VReg, mask: u64) -> VReg {
        let header = self.load(object, 0, 8);
        self.imm(IOp::And, header, mask)
    }

    fn object(&mut self, value: VReg, fail: u32) -> VReg {
        self.object_view(value, false, fail).object
    }

    /// Read the live directory rather than caching a page across a
    /// helper. An allocated id proves both the page and the slot exist.
    fn read_object(&mut self, value: VReg, fail: u32) -> ObjectView {
        // SAFETY: unsigned subtraction checks the tag and bitset range.
        // The live bit proves the slot is Some on a resident page. No host
        // call can move the directory or collect the object during this read.
        let heap = offset_of!(Ctx, heap);
        let limit = self.field(heap + offset_of!(JitHeapView, object_limit), 8);
        let id = self.imm(IOp::Sub, value, TAG_OBJ);
        let inside = self.cmp(Cond::Lt, false, id, limit);
        // The global is live even when the speculative receiver isn't.
        let global = self.field(offset_of!(Ctx, global_this), 4);
        let id = self.select(inside, id, global);
        self.guard(inside, fail);
        let bits = self.field(heap + offset_of!(JitHeapView, allocated), 8);
        let word = self.imm(IOp::Shr, id, 6);
        let offset = self.imm(IOp::Shl, word, 3);
        let at = self.alu(IOp::Add, U64, bits, offset);
        let bits = self.load(at, 0, 8);
        let shift = self.imm(IOp::And, id, 63);
        let shifted = self.alu(IOp::Shr, U64, bits, shift);
        let live = self.imm(IOp::And, shifted, 1);
        let id = self.select(live, id, global);
        self.guard(live, fail);
        let pages = self.field(heap + offset_of!(JitHeapView, pages), 8);
        let page = self.imm(IOp::Shr, id, PAGE_SHIFT.into());
        let offset = self.imm(IOp::Shl, page, 3);
        let at = self.alu(IOp::Add, U64, pages, offset);
        let base = self.load(at, 0, 8);
        let slot = self.imm(IOp::And, id, (1 << PAGE_SHIFT) - 1);
        let offset = self.imm(IOp::Shl, slot, 6);
        let object = self.alu(IOp::Add, U64, base, offset);
        let overflow = self.load(object, OVERFLOW_OFFSET, 8);
        ObjectView { object, overflow }
    }

    /// Method lookups on a string use its realm's synthetic IC header.
    fn object_or_string(&mut self, value: VReg, fail: u32) -> ObjectView {
        let (other, done) = (self.f.block(), self.f.block());
        let view = self.read_object(value, other);
        self.jump(done);
        self.bb = other;
        let tag = self.tag(value);
        self.guard_cmpi(Cond::Eq, tag, TAG_STR, fail);
        let place = self.imm(IOp::Add, self.ctx, offset_of!(Ctx, string) as u64);
        self.mov(view.object, place);
        self.emit(Inst::Iconst(view.overflow, 0));
        self.jump(done);
        self.bb = done;
        view
    }

    /// The overflow storage at `at`, which native code reaches only for a property in it.
    fn overflow(&mut self, at: VReg, offset: VReg) -> VReg {
        let slots = self.load(at, OVERFLOW_PTR_OFFSET, 8);
        self.alu(IOp::Add, U64, slots, offset)
    }

    /// Goes on when a row's access, `have`, is `access`. Returns the block for any other.
    fn access(&mut self, have: VReg, access: JitAccess) -> u32 {
        let other = self.f.block();
        self.guard_cmpi(Cond::Eq, have, access as u64, other);
        other
    }

    /// On a shape hit, `row` selects that receiver's way. Continue
    /// emitting at the miss block after the last comparison.
    fn probe_rows(&mut self, header: VReg, ic: u16, hit: u32, miss: u32) -> VReg {
        let row = self.f.vreg(Cls::I);
        for way in 0..JIT_IC_WAYS {
            let at = (ic as usize * JIT_IC_WAYS + way) * size_of::<JitMonoIc>();
            self.emit(Inst::IBinI(IOp::Add, U64, row, self.ics, at as i64));
            let key = self.load(row, offset_of!(JitMonoIc, key), 8);
            let same = self.cmp(Cond::Eq, false, header, key);
            let other = if way + 1 == JIT_IC_WAYS { miss } else { self.f.block() };
            self.term(Term::Branch(same, hit, other));
            self.bb = other;
        }
        row
    }

    /// Pair adjacent chained reads or same-receiver reads. No hot path
    /// between them may reenter or change an object. A VM step clears
    /// the saved bits, so a failed speculation restarts at the second read.
    fn pair_fields(&mut self, targets: &BTreeSet<usize>) {
        use Opcode::*;
        let Some(profile) = self.profile else { return };
        let mut starts = BTreeMap::new();
        let mut chained = None;
        for site in &self.flow.sites {
            // Specialized loop exits can enter the fallback at any
            // instruction. Never prefetch into, out of or across a loop.
            if self.loop_fallback.contains(&site.pc) {
                starts.clear();
                chained = None;
                continue;
            }
            if self.layout.entries[site.pc] || targets.contains(&site.pc) {
                starts.clear();
                chained = None;
            }
            let prior = chained.take();
            let Insn { op, a, b, .. } = site.insn;
            match op {
                GetThisPropIC | GetPropIC | GetMethodIC => {
                    let (ic, _) = prop_ic_site(&site.insn).expect("property read");
                    let atom = self.code.ic_atoms[usize::from(ic)];
                    if atom.as_index().is_some() || self.flow.reads_arguments(site.insn) {
                        starts.clear();
                        continue;
                    }
                    let base = (op != GetThisPropIC).then_some(b);
                    let access = profile.access(ic);
                    let data = matches!(access, Some(JitAccess::Own | JitAccess::Overflow))
                        || profile.inherited_data(ic);
                    if let Some((pc, _)) = prior.filter(|&(_, dst)| data && base == Some(dst)) {
                        self.field_pairs.insert(pc, FieldPair { pc: site.pc, ic, chain: true });
                        starts.clear();
                    } else if op == GetMethodIC || atom == Atom::LENGTH || !data {
                        starts.clear();
                    } else if let Some(&first) = starts.get(&base) {
                        self.field_pairs.insert(first, FieldPair { pc: site.pc, ic, chain: false });
                        starts.clear();
                    } else {
                        starts.insert(base, site.pc);
                        chained = Some((site.pc, a));
                    }
                }
                Mov | LoadConst | LoadI16 | GetGlobalIC | GetElem | Add | Sub | Mul | Div | Rem | AddI8
                | AddK | Neg | BitAnd | BitOr | BitXor | Shl | Shr | UShr | BitAndK | BitImm => {}
                _ => starts.clear(),
            }
            starts.remove(&Some(a));
        }
    }

    /// Retire the first read independently. The paired instruction
    /// consumes the saved value or retries its lookup after a miss.
    fn field_pair(&mut self, site: Site, bits: VReg, receiver: Option<VReg>, first: u16, pair: FieldPair) {
        let miss = self.f.block();
        let saved = self.f.vreg(Cls::I);
        self.prefetched = Some((pair.pc, saved));
        let frame = self.field(offset_of!(Ctx, frame), 8);
        let func = self.load(frame, offset_of!(CallFrame, func), 4);
        let indices = self.int(u64::from(first) | u64::from(pair.ic) << 16);
        let chained = self.int(pair.chain.into());
        let args = vec![self.ctx, bits, func, indices, chained];
        let value = self.f.vreg(Cls::I);
        self.emit_call(Callee::Host(FastHost::FieldChain.sym()), args, [value, saved]);
        self.check_panic();
        let hit = self.cmpi(Cond::Ne, value, JsValue::HOLE.bits());
        self.guard(hit, miss);
        self.loaded(site, value, receiver);
        self.bb = miss;
        self.property_miss(site, receiver, first, None, None);
    }

    /// A property access through the cache rows of site `ic`. `this` is the receiver of the
    /// `This` forms; a method read also leaves its receiver in the next register.
    fn property(&mut self, site: Site, ic: u16, kind: PropAccess) {
        use Opcode::*;
        let Insn { op, a, b, .. } = site.insn;
        let write = kind != PropAccess::Get;
        let next = self.blocks[site.next];
        let this = matches!(op, GetThisPropIC | GetThisMethodIC | SetThisPropIC);
        let receiver = (!this).then(|| self.local(if write { a } else { b }));
        let value = if this { a } else { b };
        let atom = self.code.ic_atoms[ic as usize];
        if let (Some(index), GetPropIC | GetThisPropIC | SetPropIC | SetThisPropIC) = (atom.as_index(), op) {
            let (from, general) = if write { (Some(value), Helper::SetProp) } else { (None, Helper::GetProp) };
            // No larger index is an element's.
            if let Ok(index) = i32::try_from(index) {
                let key = self.blinded(JsValue::from_i32(index).bits());
                let receiver = receiver.unwrap_or_else(|| self.below(1));
                return self.element(site, receiver, key, from, general);
            }
        }
        if matches!(op, GetMethodIC | GetThisMethodIC) {
            let method = if atom == Atom::EXEC {
                JitMethodHint::Known(JitMethod::Exec)
            } else {
                self.profile.map_or(JitMethodHint::Known(JitMethod::Field), |p| p.method_hint(ic))
            };
            self.methods.insert(a, method);
            if atom == Atom::CALL {
                self.call_methods.insert(a);
            } else {
                self.call_methods.remove(&a);
            }
        }
        let bits = receiver.unwrap_or_else(|| self.below(1));
        if let Some((_, value)) = self.prefetched.filter(|&(pc, _)| pc == site.pc) {
            self.prefetched = None;
            let (miss, slow) = (self.f.block(), self.f.block());
            let hit = self.cmpi(Cond::Ne, value, JsValue::HOLE.bits());
            self.guard(hit, miss);
            self.loaded(site, value, receiver);
            self.bb = miss;
            self.read_property(site, bits, ic, true, slow);
            self.bb = slow;
            return self.helper(site, Helper::GetProp);
        }
        if let Some(&pair) = self.field_pairs.get(&site.pc) {
            return self.field_pair(site, bits, receiver, ic, pair);
        }
        if kind == PropAccess::Define && self.profile.is_some_and(|p| p.vm_only_define(ic)) {
            // Pass the operands to the live VM IC directly. No native row
            // can perform this allocation, even after a successful refill.
            let frame = self.field(offset_of!(Ctx, frame), 8);
            let func = self.load(frame, offset_of!(CallFrame, func), 4);
            let args = vec![func, self.int(u64::from(ic)), bits, self.local(value)];
            self.host(FastHost::DefineProp, args);
            return self.jump(next);
        }
        let predicted = self.profile.and_then(|p| p.access(ic)).filter(|access| match access {
            JitAccess::Own | JitAccess::Overflow | JitAccess::Inherited | JitAccess::Getter => !write,
            _ => write,
        });
        if kind != PropAccess::Define && matches!(predicted, Some(JitAccess::Getter | JitAccess::Setter)) {
            // Resolve the receiver and holder while entering the callback.
            let index = self.int(u64::from(ic));
            return self.accessor(site, bits, index, true, write.then_some(value));
        }
        if predicted == Some(JitAccess::Inherited) || !write && self.profile.is_some_and(|p| p.vm_only_read(ic)) {
            let plain = self.profile.is_some_and(|p| p.inherited_data(ic));
            if plain {
                let miss = self.f.block();
                let offset = usize::from(ic) * JIT_IC_WAYS * size_of::<JitMonoIc>();
                let row = self.imm(IOp::Add, self.ics, offset as u64);
                let access = self.load(row, offset_of!(JitMonoIc, access), 4);
                let inherited = self.cmpi(Cond::Eq, access, JitAccess::Inherited as u64);
                self.guard(inherited, miss);
                self.same_epoch(row, offset_of!(Ctx, proto_epoch), miss);
                // Other heaps can use this row for an array or string.
                let key = self.load(row, offset_of!(JitMonoIc, key), 8);
                let exotic = self.imm(IOp::And, key, JIT_READ_MASK ^ JIT_SHAPE_MASK);
                let ordinary = self.cmpi(Cond::Eq, exotic, 0);
                self.guard(ordinary, miss);
                let slot = self.load(row, offset_of!(JitMonoIc, slot), 8);
                let array = self.int(0);
                let value = self.fast_host(FastHost::InheritedSlot, vec![bits, key, slot, array]);
                let present = self.cmpi(Cond::Ne, value, JsValue::HOLE.bits());
                self.guard(present, miss);
                self.loaded(site, value, receiver);
                self.bb = miss;
            }
            let slow = self.f.block();
            self.read_property(site, bits, ic, plain, slow);
            self.bb = slow;
            return self.helper(site, Helper::GetProp);
        }
        if matches!(op, GetPropIC | GetThisPropIC) && atom == Atom::LENGTH {
            let other = self.f.block();
            let len = self.array_length(bits, other);
            self.guard_cmpi(Cond::Le, len, i32::MAX as u64, other);
            let len = self.boxed(len);
            self.loaded(site, len, receiver);
            self.bb = other;
            if self.profile.is_some_and(|p| p.array_length(ic)) {
                let slow = self.f.block();
                self.read_property(site, bits, ic, true, slow);
                self.bb = slow;
                return self.helper(site, Helper::GetProp);
            }
        }
        // A site still unseen after warmup can use the live VM IC. Avoid
        // emitting every data and accessor case for an untaken branch.
        if kind != PropAccess::Define && self.profile.is_some_and(|p| p.cold(ic)) {
            return self.property_miss(site, receiver, ic, write.then_some(value), None);
        }
        let (miss, hit) = (self.f.block(), self.f.block());
        let ObjectView { object: obj, overflow } = if write {
            self.object_view(bits, true, miss)
        } else if op == GetMethodIC {
            self.object_or_string(bits, miss)
        } else {
            self.read_object(bits, miss)
        };
        let header = self.masked_header(obj, if write { JIT_WRITE_MASK } else { JIT_READ_MASK });
        // A monomorphic site can still acquire more receivers after
        // warm-up, or share code with a polymorphic site in another realm.
        let shared = if write || predicted.is_some() { miss } else { self.f.block() };
        let row = self.probe_rows(header, ic, hit, shared);
        if !write && predicted.is_none() {
            // Only a read row holds the running VM's atom in `next`. A cold
            // site or one shared with a write must first populate a read row.
            let access = self.load(row, offset_of!(JitMonoIc, access), 4);
            let kind = self.imm(IOp::Sub, access, JitAccess::Own as u64);
            self.guard_cmpi(Cond::Le, kind, JitAccess::Getter as u64 - JitAccess::Own as u64, miss);
            let atom = self.load(row, offset_of!(JitMonoIc, next), 4);
            let mixed = self.alu(IOp::Xor, U64, header, atom);
            let mix = self.int(JIT_SHARED_MIX);
            let mixed = self.alu(IOp::Mul, U64, mixed, mix);
            let place = self.imm(IOp::Shr, mixed, u64::from(64 - JIT_SHARED_BITS));
            let offset = self.imm(IOp::Shl, place, size_of::<JitMonoIc>().trailing_zeros().into());
            let rows = self.field(offset_of!(Ctx, shared_rows), 8);
            self.emit(Inst::IBin(IOp::Add, U64, row, rows, offset));
            let key = self.load(row, offset_of!(JitMonoIc, key), 8);
            self.guard_cmp(Cond::Eq, false, header, key, miss);
            let name = self.load(row, offset_of!(JitMonoIc, next), 4);
            self.guard_cmp(Cond::Eq, false, name, atom, miss);
            self.jump(hit);
        }
        // A bytecode producer can share a site between reads and writes: check every kind.
        self.bb = hit;
        let access = self.load(row, offset_of!(JitMonoIc, access), 4);
        let slot = self.load(row, offset_of!(JitMonoIc, slot), 8);
        if write {
            let v = self.local(value);
            for kind in [JitAccess::SetOwn, JitAccess::Add, JitAccess::SetOverflow, JitAccess::AddOverflow] {
                if predicted.is_some_and(|expected| expected != kind) { continue; }
                let other = self.access(access, kind);
                let add = matches!(kind, JitAccess::Add | JitAccess::AddOverflow);
                // Defining an own field ignores inherited descriptors.
                if add && op != DefinePropIC {
                    self.same_epoch(row, offset_of!(Ctx, proto_epoch), miss);
                }
                let at = if matches!(kind, JitAccess::SetOverflow | JitAccess::AddOverflow) {
                    let storage = overflow;
                    if add {
                        // The row bounds the offset to initialized cells.
                        // Allocation and a due collection stay with the VM.
                        self.guard_cmpi(Cond::Ne, storage, 0, miss);
                        let len = self.load(storage, OVERFLOW_LEN_OFFSET, 4);
                        let bytes = self.imm(IOp::Shl, len, 3);
                        self.guard_cmp(Cond::Eq, false, bytes, slot, miss);
                        let free = offset_of!(Ctx, free);
                        let used = self.field(free + JitFreeList::EXTRA, 8);
                        let limit = self.field(free + JitFreeList::LIMIT, 8);
                        let used = self.imm(IOp::Add, used, 8);
                        self.guard_cmp(Cond::Lt, false, used, limit, miss);
                        let len = self.imm(IOp::Add, len, 1);
                        self.store(self.ctx, free + JitFreeList::EXTRA, 8, used);
                        self.store(storage, OVERFLOW_LEN_OFFSET, 4, len);
                    }
                    self.overflow(storage, slot)
                } else {
                    self.alu(IOp::Add, U64, obj, slot)
                };
                self.store(at, 0, 8, v);
                if add {
                    let to = self.load(row, offset_of!(JitMonoIc, next), 4);
                    let flags = self.load(obj, SHAPE_FLAGS_OFFSET, 4);
                    let flags = self.imm(IOp::And, flags, u64::from(!SHAPE_ID_MASK));
                    let flags = self.alu(IOp::Or, U64, flags, to);
                    self.store(obj, SHAPE_FLAGS_OFFSET, 4, flags);
                }
                self.jump(next);
                self.bb = other;
            }
        } else {
            let v = self.f.vreg(Cls::I);
            let found = self.f.block();
            // Most methods are inherited, and most other properties are not.
            let order = if matches!(op, GetMethodIC | GetThisMethodIC) {
                [JitAccess::Inherited, JitAccess::Own, JitAccess::Overflow]
            } else {
                [JitAccess::Own, JitAccess::Inherited, JitAccess::Overflow]
            };
            for kind in order {
                if predicted.is_some_and(|expected| expected != kind) { continue; }
                let other = self.access(access, kind);
                if kind == JitAccess::Inherited {
                    self.same_epoch(row, offset_of!(Ctx, proto_epoch), miss);
                    let value = self.fast_host(FastHost::ReadSlot, vec![slot]);
                    self.mov(v, value);
                } else {
                    let at = if kind == JitAccess::Own {
                        self.alu(IOp::Add, U64, obj, slot)
                    } else {
                        self.overflow(overflow, slot)
                    };
                    self.emit(Inst::Load(Mem::Int(8, false), v, at, 0));
                }
                self.jump(found);
                self.bb = other;
            }
            let other = self.bb;
            self.bb = found;
            self.guard_present(v, miss);
            self.loaded(site, v, receiver);
            self.bb = other;
        }
        if kind == PropAccess::Define {
            self.jump(miss);
            self.bb = miss;
            return self.make(site);
        }
        let expected = if write { JitAccess::Setter } else { JitAccess::Getter };
        let callback = if predicted.is_some_and(|kind| kind != expected) {
            self.jump(miss);
            None
        } else {
            self.guard_cmpi(Cond::Eq, access, expected as u64, miss);
            self.same_epoch(row, offset_of!(Ctx, proto_epoch), miss);
            let invoke = self.f.block();
            self.jump(invoke);
            Some((slot, invoke))
        };

        self.bb = miss;
        self.property_miss(site, receiver, ic, write.then_some(value), callback);
    }

    fn property_miss(&mut self, site: Site, receiver: Option<VReg>, ic: u16, value: Option<u32>, callback: Option<(VReg, u32)>) {
        let slow = self.f.block();
        let bits = receiver.unwrap_or_else(|| self.below(1));
        if let Some(value) = value {
            let ic = self.int(u64::from(ic));
            let v = self.local(value);
            let ok = self.fast_host(FastHost::SetProp, vec![ic, bits, v]);
            self.guard_cmpi(Cond::Ne, ok, 0, slow);
            self.jump(self.blocks[site.next]);
        } else {
            self.read_property(site, bits, ic, true, slow);
        }
        // Misses and callbacks have the same register and reentry protocol.
        self.bb = slow;
        let Some((pair, invoke)) = callback else {
            return self.helper(site, if value.is_some() { Helper::SetProp } else { Helper::GetProp });
        };
        self.emit(Inst::Iconst(pair, JsValue::HOLE.bits() as i64));
        self.jump(invoke);
        self.bb = invoke;
        let receiver = receiver.unwrap_or_else(|| self.below(1));
        self.accessor(site, receiver, pair, false, value);
    }

    /// Two adjacent accessors can share a published window. A plain
    /// global load feeding the getter can be rechecked between calls.
    fn following_getter(&self, site: Site) -> Option<(Site, u64)> {
        let next = Site::at(&self.code.ops, site.next)?;
        let global = (next.insn.op == Opcode::GetGlobalIC).then_some(next);
        let getter = if global.is_some() { Site::at(&self.code.ops, next.next)? } else { next };
        let Insn { op: Opcode::GetPropIC, b, c, .. } = getter.insn else { return None };
        if self.profile?.access(c as u16) != Some(JitAccess::Getter)
            || self.flow.reads_arguments(getter.insn) || self.code.const_reg(b).is_some()
            || global.is_some_and(|g| g.insn.a != b)
        {
            return None;
        }
        Some((getter, runtime::accessor_pair(site, global, getter)?))
    }

    fn accessor(&mut self, site: Site, receiver: VReg, operand: VReg, lookup: bool, value: Option<u32>) {
        self.clear_dense_views();
        self.flush(self.live(site.pc));
        let pair = if lookup && value.is_some() { self.following_getter(site) } else { None };
        let info = self.int(pair.map_or_else(|| runtime::accessor_site(site, lookup), |(_, info)| info));
        let (slot, key) = if lookup {
            // The first way is already bound to this invocation. Copy only
            // its guarded key and pair, never a pointer across a callback.
            let stride = (JIT_IC_WAYS * size_of::<JitMonoIc>()) as u64;
            let offset = self.imm(IOp::Mul, operand, stride);
            let row = self.alu(IOp::Add, U64, self.ics, offset);
            let access = self.load(row, offset_of!(JitMonoIc, access), 4);
            let want = if value.is_some() { JitAccess::Setter } else { JitAccess::Getter };
            let matches = self.cmpi(Cond::Eq, access, want as u64);
            let epoch = self.load(row, offset_of!(JitMonoIc, epoch), 8);
            let current = self.field(offset_of!(Ctx, proto_epoch), 8);
            let valid = self.cmp(Cond::Eq, false, epoch, current);
            let hit = self.alu(IOp::And, U64, valid, matches);
            let pair = self.load(row, offset_of!(JitMonoIc, slot), 8);
            let key = self.load(row, offset_of!(JitMonoIc, key), 8);
            let hole = self.int(JsValue::HOLE.bits());
            (self.select(hit, pair, hole), key)
        } else {
            (operand, self.int(0))
        };
        let result = if let Some(value) = value {
            let arg = self.local(value);
            let host = if pair.is_some() { FastHost::SetterGetter } else { FastHost::Setter };
            self.fast_host(host, vec![info, slot, receiver, key, arg])
        } else {
            self.fast_host(FastHost::Getter, vec![info, slot, receiver, key])
        };
        let rebound = self.f.block();
        self.guard_present(result, rebound);
        if let Some((getter, _)) = pair {
            // Reentry can change captures. An intervening global read
            // also defines the receiver in the register window.
            let source = 1u64.checked_shl(getter.insn.b).unwrap_or(0);
            self.reload(self.flow.captured | (source & self.live(getter.next)));
            self.loaded(getter, result, None);
        } else {
            self.reload(self.flow.captured);
            if value.is_some() { self.jump(self.blocks[site.next]); } else { self.loaded(site, result, Some(receiver)); }
        }
        self.bb = rebound;
        let status = self.field(offset_of!(Ctx, status), 4);
        let ok = self.cmpi(Cond::Eq, status, runtime::OK as u64);
        self.guard(ok, self.exit);
        self.rebase();
        if let Some((getter, _)) = pair {
            let pc = self.field(offset_of!(Ctx, pc), 4);
            let first = self.cmpi(Cond::Eq, pc, site.next as u64);
            let second = self.f.block();
            self.guard(first, second);
            self.resume_at(site.next);
            self.bb = second;
            return self.resume_at(getter.next);
        }
        self.resume_at(site.next);
    }

    fn read_property(&mut self, site: Site, receiver: VReg, ic: u16, refresh: bool, slow: u32) {
        let ic = self.int(u64::from(ic));
        let refresh = self.int(refresh.into());
        let v = self.fast_host(FastHost::GetProp, vec![ic, receiver, refresh]);
        self.guard_present(v, slow);
        self.loaded(site, v, Some(receiver));
    }

    /// Leaves the instruction to `JsContext::jit_make`, which neither fails nor runs script.
    fn make(&mut self, site: Site) {
        self.flush(self.live(site.pc));
        let pc = self.int(site.pc as u64);
        if self.layout.index_keys {
            self.clear_dense_views();
        }
        self.host(FastHost::Make, vec![pc]);
        self.reload(self.live(site.next) & verify::writes(&site.insn));
        self.jump(self.blocks[site.next]);
    }

    /// OSR can enter with either the deferred marker or an object already
    /// exposed to a getter. Once materialized, all reads use the object.
    fn argument_read(&mut self, site: Site) {
        let Insn { op, a, b, c } = site.insn;
        if self.flow.loops() {
            let (fast, object) = (self.f.block(), self.f.block());
            let receiver = self.local(b);
            let deferred = self.cmpi(Cond::Eq, receiver, JsValue::HOLE.bits());
            self.term(Term::Branch(deferred, fast, object));
            self.bb = object;
            self.helper(site, Helper::Cold);
            self.bb = fast;
        }
        let frame = self.field(offset_of!(Ctx, frame), 8);
        let miss = self.f.block();
        let key = (op == Opcode::GetElem).then(|| self.local(c));
        let value = self.saved_argument(site, frame, key, miss);
        self.put(a, value);
        self.jump(self.blocks[site.next]);
        self.bb = miss;
        self.flush(self.live(site.pc));
        let pc = self.int(site.pc as u64);
        self.store(frame, offset_of!(CallFrame, pc), 4, pc);
        self.resume_interpreter();
    }

    /// Read a verified length or index from a deferred arguments object.
    /// No pointer to the saved argument arena crosses a call.
    fn saved_argument(&mut self, site: Site, frame: VReg, key: Option<VReg>, miss: u32) -> VReg {
        let Insn { op, c, .. } = site.insn;
        let len = self.load(frame, offset_of!(CallFrame, args_len), 4);
        self.guard_cmpi(Cond::Le, len, i32::MAX as u64, miss);
        if op == Opcode::GetPropIC && self.code.ic_atoms[c as usize] == Atom::LENGTH {
            self.imm(IOp::Or, len, TAG_INT32)
        } else {
            let idx = if let Some(key) = key {
                self.imm(IOp::Sub, key, TAG_INT32)
            } else {
                self.blinded(self.code.ic_atoms[c as usize].as_index().unwrap().into())
            };
            let valid = self.cmp(Cond::Lt, false, idx, len);
            self.guard(valid, miss);
            let start = self.load(frame, offset_of!(CallFrame, args_start), 4);
            let index = self.alu(IOp::Add, U64, start, idx);
            let end = self.field(offset_of!(Ctx, saved_len), 8);
            let base = self.field(offset_of!(Ctx, saved_args), 8);
            let (base, index, end) = if self.staged_args() != 0 {
                // A reentrant call publishes the window. Select its current
                // location for each read, including the first after a call.
                let owner = self.field(offset_of!(Ctx, pending_frame), 8);
                let own = self.cmp(Cond::Eq, false, owner, frame);
                let unsaved = self.cmpi(Cond::Eq, start, u32::MAX.into());
                let here = self.alu(IOp::And, U64, own, unsaved);
                let pending = self.imm(IOp::Add, self.ctx, offset_of!(Ctx, pending_args) as u64);
                let capacity = self.int(runtime::INLINE_ARGS as u64);
                (self.select(here, pending, base), self.select(here, idx, index), self.select(here, capacity, end))
            } else {
                (base, index, end)
            };
            let saved = self.cmp(Cond::Lt, false, index, end);
            let safe = self.alu(IOp::And, U64, valid, saved);
            let (base, index) = self.masked_index(base, index, safe);
            self.guard(saved, miss);
            let offset = self.imm(IOp::Shl, index, 3);
            let addr = self.alu(IOp::Add, U64, base, offset);
            self.load(addr, 0, 8)
        }
    }

    fn resume_interpreter(&mut self) {
        let status = self.int(runtime::RESUME.into());
        self.store(self.ctx, offset_of!(Ctx, status), 4, status);
        self.jump(self.exit);
    }

    /// Build the object once and restore all its aliases before the interpreter
    /// resumes. On a normal return or an uncaught throw it stays virtual.
    fn materialize_arguments(&mut self, start: VReg, status: VReg) {
        let done = self.f.block();
        self.guard_cmpi(Cond::Eq, status, runtime::RESUME.into(), done);
        self.guard_cmpi(Cond::Eq, start, 0, done);
        let pc = self.int(0);
        self.host(FastHost::Make, vec![pc]);
        let stack = self.field(offset_of!(Ctx, stack_ptr), 8);
        let root = self.flow.sites[0].insn.a as usize;
        let object = self.load(stack, root * 8, 8);
        for alias in regs(self.flow.arguments & !(1 << root)) {
            self.store(stack, alias * 8, 8, object);
        }
        self.jump(done);
        self.bb = done;
    }

    /// Goes on when `row` is of the epoch at `current` in the context.
    fn same_epoch(&mut self, row: VReg, current: usize, miss: u32) {
        let epoch = self.load(row, offset_of!(JitMonoIc, epoch), 8);
        let current = self.field(current, 8);
        self.guard_cmp(Cond::Eq, false, epoch, current, miss);
    }

    /// Resolve a packed holder and index in the current realm. Both
    /// kinds of binding can change value without an epoch change.
    fn global_value(&mut self, ic: u32, miss: u32) -> VReg {
        let row = self.imm(IOp::Add, self.ics, (ic as usize * JIT_IC_WAYS * size_of::<JitMonoIc>()) as u64);
        self.same_epoch(row, offset_of!(Ctx, global_epoch), miss);
        let access = self.load(row, offset_of!(JitMonoIc, access), 4);
        let global = self.cmpi(Cond::Eq, access, JitAccess::Global as u64);
        let slot = self.load(row, offset_of!(JitMonoIc, slot), 8);
        let (lexical, done) = (self.f.block(), self.f.block());
        self.guard(global, lexical);
        let globals = offset_of!(Ctx, globals);
        let first = self.field(globals + offset_of!(JitGlobalSlots, first), 8);
        let idx = self.alu(IOp::Sub, U64, slot, first);
        let len = self.field(globals + offset_of!(JitGlobalSlots, len), 4);
        let inside = self.cmp(Cond::Lt, false, idx, len);
        let data = self.field(globals + offset_of!(JitGlobalSlots, data), 8);
        let (data, idx) = self.masked_index(data, idx, inside);
        self.guard(inside, miss);
        let offset = self.imm(IOp::Shl, idx, 3);
        let at = self.alu(IOp::Add, U64, data, offset);
        let value = self.load(at, 0, 8);
        self.jump(done);
        self.bb = lexical;
        self.guard_cmpi(Cond::Eq, access, JitAccess::Lexical as u64, miss);
        let index = self.imm(IOp::Sub, slot, held_slot(ObjId::NONE, 0));
        let heap = offset_of!(Ctx, heap);
        let len = self.field(heap + offset_of!(JitHeapView, lexical_len), 8);
        let data = self.field(heap + offset_of!(JitHeapView, lexical), 8);
        let inside = self.cmp(Cond::Lt, false, index, len);
        type Binding = (Atom, JsValue, bool);
        let values = self.imm(IOp::Add, data, offset_of!(Binding, 1) as u64);
        let (values, index) = self.masked_index(values, index, inside);
        self.guard(inside, miss);
        let offset = self.imm(IOp::Mul, index, size_of::<Binding>() as u64);
        let at = self.alu(IOp::Add, U64, values, offset);
        self.emit(Inst::Load(Mem::Int(8, false), value, at, 0));
        self.jump(done);
        self.bb = done;
        value
    }

    /// Keep the global object's write barrier and lexical TDZ check in the VM.
    fn global(&mut self, site: Site, write: bool) {
        let Insn { a, b: ic, .. } = site.insn;
        if write {
            let v = self.local(a);
            let ic = self.int(u64::from(ic));
            let ok = self.fast_host(FastHost::SetGlobal, vec![ic, v]);
            let hit = self.cmpi(Cond::Ne, ok, 0);
            return self.check(site, hit);
        }
        let miss = self.f.block();
        let result = self.global_value(ic, miss);
        self.guard_present(result, miss);
        self.put(a, result);
        self.jump(self.blocks[site.next]);
        self.bb = miss;
        let ic = self.int(u64::from(ic));
        let v = self.fast_host(FastHost::GetGlobal, vec![ic]);
        self.deliver(site, v, Helper::Cold);
    }

    /// Completes a property read of `object`.
    fn loaded(&mut self, site: Site, v: VReg, object: Option<VReg>) {
        self.put(site.insn.a, v);
        if matches!(site.insn.op, Opcode::GetMethodIC | Opcode::GetThisMethodIC) {
            let object = object.unwrap_or_else(|| self.below(1));
            self.put(site.insn.a + 1, object);
        }
        self.jump(self.blocks[site.next]);
    }

    /// `x op y` of two sign-extended int32s. RIR keeps a narrow value extended as its type
    /// says, and may replace an operation that changes nothing by its operand.
    fn bit_word(&mut self, op: Opcode, x: VReg, y: VReg) -> VReg {
        use Opcode::*;
        let alu = match op {
            BitAnd => IOp::And,
            BitOr => IOp::Or,
            BitXor => IOp::Xor,
            Shl => IOp::Shl,
            _ => IOp::Shr,
        };
        let y = if matches!(op, Shl | Shr | UShr) { self.imm(IOp::And, y, 31) } else { y };
        if matches!(op, Shl | UShr) {
            let x = self.conv(Conv::IntToInt(U32), Cls::I, x);
            self.alu(alu, U32, x, y)
        } else {
            self.alu(alu, I32, x, y)
        }
    }

    fn bitwise(&mut self, op: Opcode, x: VReg, y: VReg) -> VReg {
        let z = self.bit_word(op, x, y);
        let mut v = self.boxed(z);
        if op == Opcode::UShr {
            let fits = self.cmpi(Cond::Le, z, i32::MAX as u64);
            let float = self.conv(Conv::IntToF(U32, true), Cls::F64, z);
            let bits = self.conv(Conv::FToBits(true), Cls::I, float);
            v = self.select(fits, v, bits);
        }
        v
    }

    /// ToInt32 truncates toward zero modulo 2^32. In a double with unbiased
    /// exponent e, the integer is significand * 2^(e-52). Outside 0..84
    /// its low word is zero (also covers subnormals, infinities and NaN).
    fn numeric_word(&mut self, val: Val) -> VReg {
        if let Some(k) = val.k.and_then(JsValue::as_number) {
            return self.blinded(i64::from(f64_to_int32(k)) as u64);
        }
        let bits = val.v;
        let abs = self.imm(IOp::And, bits, i64::MAX as u64);
        let exponent = self.imm(IOp::Shr, abs, 52);
        let fraction = self.imm(IOp::And, abs, (1 << 52) - 1);
        let significand = self.imm(IOp::Or, fraction, 1 << 52);
        let left_count = self.imm(IOp::Sub, exponent, 1075);
        let bias = self.int(1075);
        let right_count = self.alu(IOp::Sub, U64, bias, exponent);
        let left_count = self.imm(IOp::And, left_count, 63);
        let right_count = self.imm(IOp::And, right_count, 63);
        let left = self.alu(IOp::Shl, U64, significand, left_count);
        let right = self.alu(IOp::Shr, U64, significand, right_count);
        let wide = self.cmpi(Cond::Ge, exponent, 1075);
        let magnitude = self.select(wide, left, right);
        let zero = self.int(0);
        let negated = self.alu(IOp::Sub, U64, zero, magnitude);
        let negative = self.cmpi(Cond::Gt, bits, i64::MAX as u64);
        let signed = self.select(negative, negated, magnitude);
        let unbiased = self.imm(IOp::Sub, exponent, 1023);
        let valid = self.cmpi(Cond::Lt, unbiased, 84);
        let word = self.select(valid, signed, zero);
        let tagged = self.cmpi(Cond::Ge, bits, TAG_INT32);
        let word = self.select(tagged, bits, word);
        self.conv(Conv::IntToInt(I32), Cls::I, word)
    }

    /// The operator an arithmetic or bitwise instruction applies, and to what.
    fn operands(&mut self, insn: Insn) -> (Opcode, Val, Val) {
        use Opcode::*;
        let Insn { op, b, c, .. } = insn;
        match op {
            AddK => (Add, self.read(b), self.literal(c as usize)),
            BitAndK => (BitAnd, self.read(b), self.literal(c as usize)),
            Neg => (Sub, self.constant(JsValue::ZERO), self.read(b)),
            _ => match arithmetic_constant(self.code, op, c) {
                Some((op, k)) => (op, self.read(b), self.constant(k)),
                None => (op, self.read(b), self.read(c)),
            },
        }
    }

    /// The mask after the addition or subtraction at `site`, when nothing else reads the
    /// sum: it needs only the low word, even on overflow.
    fn mask_after(&self, site: Site) -> Option<(IOp, i32, Site)> {
        use Opcode::*;
        if !matches!(site.insn.op, Add | Sub | AddI8 | AddK) {
            return None;
        }
        let mask = Site::at(&self.code.ops, site.next)?;
        let Insn { op, a, b, c } = mask.insn;
        let (op, k) = match op {
            BitAnd | BitOr => (op, self.code.const_reg(c)?.as_int()?),
            BitAndK => (BitAnd, self.code.consts[c as usize].as_int()?),
            BitImm => bit_operands(c),
            _ => return None,
        };
        let op = match op {
            BitAnd => IOp::And,
            BitOr => IOp::Or,
            _ => return None,
        };
        let sum = site.insn.a;
        let dead = a == sum || self.flow.live(mask.next).is_some_and(|live| live >> sum & 1 == 0);
        (b == sum && dead).then_some((op, k, mask))
    }

    /// Writes the result of an arithmetic instruction whose first operand was `x`.
    fn computed(&mut self, site: Site, x: Val, v: VReg) {
        let Insn { op, a, b, c } = site.insn;
        if op == Opcode::IncDec && c >= u32::from(inc_dec::POST_INC) {
            self.put(b, v);
            self.put(a, x.v);
        } else {
            self.put(a, v);
        }
        self.jump(self.blocks[site.next]);
    }

    /// Keep a signed word only if it represents the full JS numeric result.
    fn guard_word(&mut self, op: Opcode, x: VReg, y: VReg, z: VReg, slow: u32) {
        let sx = self.conv(Conv::IntToInt(I32), Cls::I, z);
        self.guard_cmp(Cond::Eq, true, sx, z, slow);
        if matches!(op, Opcode::Mul | Opcode::Neg) {
            let nz = self.cmpi(Cond::Ne, z, 0);
            if op == Opcode::Neg {
                self.guard(nz, slow);
            } else {
                let (done, check_sign) = (self.f.block(), self.f.block());
                self.term(Term::Branch(nz, done, check_sign));
                self.bb = check_sign;
                let sign = self.alu(IOp::Or, I64, x, y);
                let zero = self.int(0);
                let positive = self.cmp(Cond::Ge, true, sign, zero);
                self.term(Term::Branch(positive, done, slow));
                self.bb = done;
            }
        }
    }

    fn word_rem(&mut self, x: VReg, y: VReg, slow: u32) -> VReg {
        let zero = self.int(0);
        let valid_x = self.cmp(Cond::Ge, true, x, zero);
        let valid_y = self.cmp(Cond::Gt, true, y, zero);
        let valid = self.alu(IOp::And, U64, valid_x, valid_y);
        self.guard(valid, slow);
        self.alu(IOp::Rem, U64, x, y)
    }

    fn arithmetic(&mut self, site: Site) {
        use Opcode::*;
        let slow = self.f.block();
        let floats = self.f.block();
        let negate = site.insn.op == Neg;
        let (op, a, b) = self.operands(site.insn);
        if op == Div || !negate && matches!(op, Add | Sub | Mul) && self.loop_fallback.contains(&site.pc) {
            self.jump(floats);
        } else if self.guard_all(&[a, b], Class::Int, floats) {
            let x = self.word(a);
            let y = self.word(b);
            match op {
                Add | Sub | Mul => {
                    let alu = match op {
                        Add => IOp::Add,
                        Sub => IOp::Sub,
                        _ => IOp::Mul,
                    };
                    // The sum or difference of two int32s is exact in a double.
                    let z = self.alu(alu, I64, x, y);
                    if let Some((op, k, mask)) = self.mask_after(site) {
                        // The mask keeps its own block for other predecessors and slow paths.
                        let key = self.blinded(u64::from(k as u32));
                        let masked = self.alu(op, U64, z, key);
                        let v = self.boxed(masked);
                        self.put(mask.insn.a, v);
                        self.jump(self.blocks[mask.next]);
                    } else {
                        self.guard_word(if negate { Neg } else { op }, x, y, z, floats);
                        let v = self.boxed(z);
                        self.computed(site, a, v);
                    }
                }
                Rem => {
                    let z = self.word_rem(x, y, slow);
                    let v = self.boxed(z);
                    self.computed(site, a, v);
                }
                _ => {
                    let v = self.bitwise(op, x, y);
                    self.computed(site, a, v);
                }
            }
        }
        self.bb = floats;
        if site.insn.op == Add && site.insn.a == site.insn.b
            && !self.f.baseline() && !self.loop_fallback.contains(&site.pc)
        {
            // A running total can exceed the word range early in a loop.
            // Non-numbers still take the original coercion path.
            let x = self.unbox_number(a.v, false, slow);
            let y = self.unbox_number(b.v, false, slow);
            let sum = self.loop_binary(Add, x, y, false, slow).double(self);
            let value = self.box_float(sum);
            self.computed(site, a, value);
        } else if op == Rem {
            self.jump(slow);
        } else {
            let code = self.int(if negate { Neg } else { op } as u64);
            let value = self.fast_host(FastHost::NumericPair, vec![code, a.v, b.v]);
            let number = self.cmpi(Cond::Ne, value, JsValue::HOLE.bits());
            self.guard(number, slow);
            self.computed(site, a, value);
        }
        self.bb = slow;
        let unary = matches!(site.insn.op, Neg | IncDec);
        if op == Add && !unary {
            let v = self.fast_host(FastHost::Concat, vec![a.v, b.v]);
            return self.deliver(site, v, Helper::Binary);
        }
        self.helper(site, if unary { Helper::Unary } else { Helper::Binary });
    }

    /// Leaves for `slow` unless `value` is an object of a kind that is always truthy.
    fn object_truthy(&mut self, value: VReg, slow: u32) -> VReg {
        let obj = self.object(value, slow);
        let kind = self.load(obj, KIND_OFFSET, 1);
        let rest = self.imm(IOp::Sub, kind, ObjectKind::HTML_DDA_TAG.into());
        self.guard_cmpi(Cond::Gt, rest, u64::from(ObjectKind::PROXY_TAG - ObjectKind::HTML_DDA_TAG), slow);
        self.int(1)
    }

    /// Strict comparison of two boxed values. Equal bits settle even the
    /// by-value cases, except for the one canonical NaN. Distinct numbers
    /// can only be equal across tags (int/double or opposite signed zeros).
    fn strict_compare(&mut self, cond: Cond, a: VReg, b: VReg) -> VReg {
        let result = self.f.vreg(Cls::I);
        let done = self.f.block();
        let distinct = self.f.block();
        self.guard_cmp(Cond::Eq, false, a, b, distinct);
        self.emit(Inst::ICmpI(cond.not(), false, result, a, CANON_NAN as i64));
        self.jump(done);

        self.bb = distinct;
        let mixed = self.f.block();
        let unequal = self.f.block();
        let ta = self.tag(a);
        let tb = self.tag(b);
        self.guard_cmp(Cond::Eq, false, ta, tb, mixed);
        let by_value = self.compares_contents(ta);
        self.guard(by_value, unequal);
        let equal = self.fast_host(FastHost::StrictEquals, vec![a, b]);
        self.emit(Inst::ICmpI(cond, false, result, equal, 1));
        self.jump(done);

        self.bb = mixed;
        let left = self.cmpi(Cond::Lt, a, TAG_SPECIAL);
        let right = self.cmpi(Cond::Lt, b, TAG_SPECIAL);
        let numbers = self.alu(IOp::And, U64, left, right);
        self.guard(numbers, unequal);
        let (x, y) = (self.float(a), self.float(b));
        self.emit(Inst::FCmp(cond, true, result, x, y));
        self.jump(done);

        self.bb = unequal;
        self.emit(Inst::Iconst(result, i64::from(cond == Cond::Ne)));
        self.jump(done);
        self.bb = done;
        result
    }

    fn compares_contents(&mut self, tag: VReg) -> VReg {
        let string = self.cmpi(Cond::Eq, tag, TAG_STR);
        let bigint = self.cmpi(Cond::Eq, tag, TAG_BIGINT);
        self.alu(IOp::Or, U64, string, bigint)
    }

    fn comparison(&mut self, site: Site) {
        use Opcode::*;
        let Insn { op, a, b, c } = site.insn;
        let cond = comparison_condition(op);
        let (x, y) = if site.target().is_some() { (self.read(a), self.read(b)) } else { (self.read(b), self.read(c)) };
        let (a, b) = (x.v, y.v);
        if matches!(op, StrictEq | StrictNeq | JmpFalseStrictEq | JmpFalseStrictNeq) {
            let unique = |val: Val| val.k.is_some_and(|k| !k.is_number() && !k.is_string() && !k.is_bigint());
            let result = if unique(x) || unique(y) { self.cmp(cond, false, a, b) }
                else { self.strict_compare(cond, a, b) };
            return self.compared(site, result, self.bb);
        }
        let loose = matches!(op, Eq | Neq | JmpFalseEq | JmpFalseNeq);
        let slow = self.f.block();
        let other = self.f.block();
        let floats = self.f.block();
        let finish = self.f.block();
        let result = self.f.vreg(Cls::I);
        if loose && (x.k.is_some_and(JsValue::is_nullish) || y.k.is_some_and(JsValue::is_nullish)) {
            // Only an object with [[IsHTMLDDA]] can join the two nullish values.
            let other = if x.k.is_some_and(JsValue::is_nullish) { b } else { a };
            let tag = self.tag(other);
            let object = self.cmpi(Cond::Eq, tag, TAG_OBJ);
            let primitive = self.f.block();
            self.guard(object, primitive);
            let truth = self.object_truthy(other, slow);
            self.emit(Inst::ICmpI(cond, false, result, truth, 0));
            self.jump(finish);
            self.bb = primitive;
            let nullish = self.nullish(other);
            self.emit(Inst::ICmpI(cond, false, result, nullish, 1));
            self.jump(finish);
            self.compared(site, result, finish);
            self.bb = slow;
            return self.helper(site, Helper::Binary);
        }
        if self.guard_all(&[x, y], Class::Int, floats) {
            let x = self.word(x);
            let y = self.word(y);
            self.emit(Inst::ICmp(cond, true, result, x, y));
            self.jump(finish);
        }
        self.bb = floats;
        if self.guard_all(&[x, y], Class::Number, other) {
            // The integer comparison above failed. Opposite a known
            // integer, the remaining numeric value must be a double.
            let number = |b: &mut Self, v: Val, other: Val| {
                if v.k.is_none() && other.k.is_some_and(JsValue::is_int) {
                    b.conv(Conv::BitsToF(true), Cls::F64, v.v)
                } else {
                    b.double(v)
                }
            };
            let (x, y) = (number(self, x, y), number(self, y, x));
            self.emit(Inst::FCmp(cond, true, result, x, y));
            self.jump(finish);
        }
        self.bb = other;
        if loose {
            // The VM handles both equal-by-value types and [[IsHTMLDDA]].
            let equal = self.fast_host(FastHost::LooseEquals, vec![a, b]);
            let known = self.cmpi(Cond::Ne, equal, 2);
            self.guard(known, slow);
            self.emit(Inst::ICmpI(cond, false, result, equal, 1));
            self.jump(finish);
        } else {
            self.jump(slow);
        }
        self.compared(site, result, finish);
        self.bb = slow;
        self.helper(site, Helper::Binary);
    }

    /// Branches on or boxes the 0 or 1 a comparison left in `result` at `finish`.
    fn compared(&mut self, site: Site, result: VReg, finish: u32) {
        self.bb = finish;
        let next = self.blocks[site.next];
        if let Some(target) = site.target() {
            self.term(Term::Branch(result, next, self.blocks[target]));
        } else {
            let v = self.imm(IOp::Or, result, JsValue::FALSE.bits());
            self.put(site.insn.a, v);
            self.jump(next);
        }
    }

    /// Whether `v` is null or undefined.
    fn nullish(&mut self, v: VReg) -> VReg {
        let bits = self.imm(IOp::And, v, !1);
        self.cmpi(Cond::Eq, bits, TAG_SPECIAL)
    }

    /// `JmpTrue`, `JmpFalse` and `!`.
    fn boolean(&mut self, site: Site) {
        let Insn { op, a, b, .. } = site.insn;
        let v = self.local(if op == Opcode::UnaryMisc { b } else { a });
        let (other, done) = (self.f.block(), self.f.block());
        let truth = self.f.vreg(Cls::I);
        let tag = self.tag(v);
        let special = self.cmpi(Cond::Eq, tag, TAG_SPECIAL);
        self.guard(special, other);
        let yes = self.cmpi(Cond::Eq, v, JsValue::TRUE.bits());
        self.mov(truth, yes);
        self.jump(done);
        self.bb = other;
        let result = self.fast_host(FastHost::Truthy, vec![v]);
        self.mov(truth, result);
        self.jump(done);
        self.bb = done;
        let next = self.blocks[site.next];
        match site.target() {
            Some(t) if op == Opcode::JmpTrue => self.term(Term::Branch(truth, self.blocks[t], next)),
            Some(t) => self.term(Term::Branch(truth, next, self.blocks[t])),
            None => {
                let v = self.imm(IOp::Xor, truth, JsValue::TRUE.bits());
                self.put(a, v);
                self.jump(next);
            }
        }
    }

    /// The fused loop back-edges: step, test and branch. The counter is written only
    /// once the iteration is paid for, so a helper always runs the whole instruction.
    fn counted(&mut self, site: Site) {
        let Insn { op, a, b, .. } = site.insn;
        let down = op == Opcode::DecJmpBackGe0;
        if !down && a == b {
            // The bound is read after the step: let the interpreter order it.
            return self.helper(site, Helper::Safepoint);
        }
        let slow = self.f.block();
        let floats = self.f.block();
        let commit = self.f.block();
        let (stepped, again) = (self.f.vreg(Cls::I), self.f.vreg(Cls::I));
        let cond = match op {
            Opcode::IncJmpBackLt => Cond::Lt,
            Opcode::IncJmpBackLe => Cond::Le,
            _ => Cond::Ge,
        };
        let i = self.read(a);
        let bound = if down { self.constant(JsValue::ZERO) } else { self.read(b) };
        if self.guard_all(&[i, bound], Class::Int, floats) {
            let i = self.word(i);
            let z = self.imm(if down { IOp::Sub } else { IOp::Add }, i, 1);
            let sx = self.conv(Conv::IntToInt(I32), Cls::I, z);
            self.guard_cmp(Cond::Eq, true, sx, z, floats);
            let v = self.boxed(z);
            self.emit(Inst::Mov(stepped, v));
            let bound = self.word(bound);
            self.emit(Inst::ICmp(cond, true, again, z, bound));
            self.jump(commit);
        }
        self.bb = floats;
        if self.guard_all(&[i, bound], Class::Number, slow) {
            let i = self.double(i);
            let one = self.constant(JsValue::from_i32(1));
            let one = self.double(one);
            let z = self.f.vreg(Cls::F64);
            self.emit(Inst::FBin(if down { FOp::Sub } else { FOp::Add }, true, z, i, one));
            let v = self.box_float(z);
            self.emit(Inst::Mov(stepped, v));
            let bound = self.double(bound);
            self.emit(Inst::FCmp(cond, true, again, z, bound));
            self.jump(commit);
        }
        self.bb = commit;
        let (header, next) = (self.blocks[site.target().expect("verified jump")], self.blocks[site.next]);
        if down {
            // Only an iteration that goes on is charged.
            let (taken, done) = (self.f.block(), self.f.block());
            self.term(Term::Branch(again, taken, done));
            self.bb = done;
            self.put(a, stepped);
            self.jump(next);
            self.bb = taken;
            self.charge(slow);
            self.put(a, stepped);
            self.jump(header);
        } else {
            self.charge(slow);
            self.put(a, stepped);
            self.term(Term::Branch(again, header, next));
        }
        self.bb = slow;
        self.helper(site, Helper::Safepoint);
    }

    /// The original argument window of a verified read-only arguments
    /// object or a sloppy function that mutates its parameters.
    fn staged_args(&self) -> usize {
        if self.flow.arguments != 0 && !self.layout.captures() {
            return self.layout.frame_size.min(runtime::INLINE_ARGS);
        }
        let params = usize::from(self.code.param_count);
        if self.code.keeps_args() && self.code.mutates_param() && !self.code.uses_arguments() && params <= runtime::INLINE_ARGS {
            params
        } else {
            0
        }
    }

    /// Returns `v` from the frame, which the caller pops.
    fn ret(&mut self, v: VReg) {
        let code = self.code;
        let staged = self.staged_args() != 0;
        if self.layout.captures() || code.uses_arguments() && !staged {
            // Closing upvalues reads captured locals from VM storage.
            self.flush(self.flow.captured);
            self.host(FastHost::LeaveFrame, vec![]);
        } else if staged || code.keeps_args() {
            let (leave, done) = (self.f.block(), self.f.block());
            let frame = self.field(offset_of!(Ctx, frame), 8);
            if staged {
                let owner = self.field(offset_of!(Ctx, pending_frame), 8);
                let pending = self.cmp(Cond::Eq, false, owner, frame);
                let published = self.f.block();
                self.guard(pending, published);
                let none = self.int(0);
                self.store(self.ctx, offset_of!(Ctx, pending_frame), 8, none);
                self.jump(done);
                self.bb = published;
            }
            let start = self.load(frame, offset_of!(CallFrame, args_start), 4);
            let plain = self.cmpi(Cond::Eq, start, u32::MAX.into());
            self.term(Term::Branch(plain, done, leave));
            self.bb = leave;
            self.host(FastHost::LeaveFrame, vec![]);
            self.jump(done);
            self.bb = done;
        }
        self.leave(v, runtime::RETURN);
    }

    fn leave(&mut self, v: VReg, status: u32) {
        let status = self.int(status.into());
        self.term(Term::Ret2([v, status]));
    }

    // A panic can leave every stack and heap pointer stale. Return directly
    // without materializing arguments, retrying a callback or rebinding.
    fn check_panic(&mut self) {
        if cfg!(any(panic = "unwind", relax)) {
            let flag = self.field(offset_of!(Ctx, panicked), 4);
            let fail = self.panic_exit.unwrap_or_else(|| {
                let block = self.bb;
                let fail = self.f.block();
                self.bb = fail;
                let none = self.int(0);
                self.leave(none, runtime::ERR);
                self.bb = block;
                self.panic_exit = Some(fail);
                fail
            });
            self.guard_cmpi(Cond::Eq, flag, 0, fail);
        }
    }

    /// A host call without a result.
    fn host(&mut self, kind: FastHost, args: Vec<VReg>) {
        let args: Vec<_> = std::iter::once(self.ctx).chain(args).collect();
        self.emit_call(Callee::Host(kind.sym()), args, []);
        self.check_panic();
    }

    /// The entry of native callers. They have put the call window in VM storage and published
    /// their frame; `call` is what runtime::DIRECT describes. Pushes the frame and starts at
    /// pc 0, or leaves with `MISS` and nothing changed when the call needs the general path.
    fn direct_entry(&mut self, call: VReg, target: VReg, ready: u32) {
        let (code, stack) = (self.code, self.stack);
        let miss = self.f.block();
        // Paying for the entry must not make a safepoint due.
        let fuel = self.field(offset_of!(Ctx, ops_left), 8);
        self.check_entries(fuel, 1, miss);
        let frame = self.guard_frame_room(1, miss);
        let top = self.imm(IOp::Add, stack, 8 * self.layout.frame_size as u64);
        let end = self.field(offset_of!(Ctx, stack_end), 8);
        self.guard_cmp(Cond::Le, false, top, end, miss);
        let slot = self.f.slot(8, 8);
        let here = self.f.vreg(Cls::I);
        self.emit(Inst::SlotAddr(here, slot));
        let floor = self.field(offset_of!(Ctx, native_floor), 8);
        self.guard_cmp(Cond::Ge, false, here, floor, miss);

        let construct = self.imm(IOp::And, call, runtime::CONSTRUCT);
        let (calls, constructs) = (code.calls_inline(), code.constructs_inline());
        if !(calls && constructs) {
            let cond = if constructs { Cond::Ne } else { Cond::Eq };
            self.guard_cmpi(cond, construct, 0, miss);
        }
        if constructs {
            // Only allocate a receiver once the frame fits. A declined
            // entry must leave the entire construction to the caller.
            let setup = self.f.block();
            let run = self.f.block();
            let ordinary = self.cmpi(Cond::Eq, construct, 0);
            self.term(Term::Branch(ordinary, run, setup));
            self.bb = setup;
            let base = self.field(offset_of!(Ctx, stack_ptr), 8);
            let offset = self.alu(IOp::Sub, U64, stack, base);
            let offset = self.imm(IOp::Shr, offset, 3);
            let window = self.imm(IOp::Sub, offset, 2);
            let argc = self.imm(IOp::And, call, runtime::ARGC);
            let result = self.fast_host(FastHost::Construct, vec![window, argc]);
            self.guard_present(result, miss);
            self.guard_cmpi(Cond::Ne, result, JsValue::UNDEFINED.bits(), run);
            // A leaf returns immediately. As for a numeric entry, the
            // caller pops the window without reading its frame.
            self.store(self.ctx, offset_of!(Ctx, frame), 8, frame);
            self.store(self.ctx, offset_of!(Ctx, stack_ptr), 8, stack);
            self.leave(result, runtime::RETURN);
            self.bb = run;
        }
        let this = self.below(1);
        if !code.strict() && !code.is_arrow() && self.uses_receiver() {
            // A sloppy callee sees the global object for no receiver, and needs a box for
            // a primitive one.
            let (other, ready) = (self.f.block(), self.f.block());
            let tag = self.tag(this);
            let object = self.cmpi(Cond::Eq, tag, TAG_OBJ);
            self.term(Term::Branch(object, ready, other));
            self.bb = other;
            let nullish = self.nullish(this);
            self.guard(nullish, miss);
            let global = self.field(offset_of!(Ctx, global_this), 8);
            self.mov(this, global);
            self.emit(Inst::Store(Mem::Int(8, false), stack, -8, this));
            self.jump(ready);
            self.bb = ready;
        }

        self.debit(fuel, 1);
        let closure = self.below(2);
        let zero = self.int(0);
        self.store(frame, offset_of!(CallFrame, kind), 8, zero);
        let shape = self.load(target, offset_of!(NativeTarget, frame_shape), 8);
        self.store(frame, offset_of!(CallFrame, func), 8, shape);
        let base = self.field(offset_of!(Ctx, stack_base), 8);
        let base = self.alu(IOp::Sub, U64, stack, base);
        let base = self.imm(IOp::Shl, base, 32 - 3);
        let id = self.conv(Conv::IntToInt(U32), Cls::I, closure);
        let place = self.alu(IOp::Or, U64, base, id);
        self.store(frame, offset_of!(CallFrame, closure), 8, place);
        let realm = self.field(offset_of!(Ctx, realm_key), 8);
        let undefined = self.int(JsValue::UNDEFINED.bits());
        let (origin, new_target) = if constructs {
            let flag = self.imm(IOp::Shl, construct, u64::from(48 - runtime::CONSTRUCT_SHIFT));
            (self.alu(IOp::Or, U64, realm, flag), self.select(construct, closure, undefined))
        } else {
            (realm, undefined)
        };
        self.store(frame, offset_of!(CallFrame, pc), 8, origin);
        let argc = self.imm(IOp::And, call, runtime::ARGC);
        let slots = self.staged_args();
        let args = if slots != 0 || code.keeps_args() {
            let len = self.imm(IOp::Shl, argc, 32);
            self.imm(IOp::Or, len, u32::MAX.into())
        } else {
            self.int(u32::MAX.into())
        };
        self.store(frame, offset_of!(CallFrame, args_start), 8, args);
        self.store(frame, offset_of!(CallFrame, new_target), 8, new_target);
        self.store(self.ctx, offset_of!(Ctx, frame), 8, frame);
        self.store(self.ctx, offset_of!(Ctx, stack_ptr), 8, stack);

        // `arguments` and `f.arguments` read what the parameters do not hold or no longer do.
        let params = u64::from(code.param_count);
        if slots != 0 {
            let (save, ready) = (self.f.block(), self.f.block());
            let arity = if self.flow.arguments != 0 { Cond::Le } else { Cond::Eq };
            let fits = self.cmpi(arity, argc, slots as u64);
            self.guard(fits, save);
            let owner = self.field(offset_of!(Ctx, pending_frame), 8);
            let free = self.cmpi(Cond::Eq, owner, 0);
            self.guard(free, save);
            // The whole frame is initialized stack storage. Only the
            // first argc slots are visible to reads and publication.
            for i in 0..slots {
                let arg = self.load(stack, i * 8, 8);
                self.store(self.ctx, offset_of!(Ctx, pending_args) + i * 8, 8, arg);
            }
            self.store(self.ctx, offset_of!(Ctx, pending_frame), 8, frame);
            self.jump(ready);
            self.bb = save;
            self.host(FastHost::SaveArgs, vec![argc]);
            self.jump(ready);
            self.bb = ready;
        } else if code.uses_arguments() || code.keeps_args() && code.mutates_param() {
            self.host(FastHost::SaveArgs, vec![argc]);
        } else if code.keeps_args() {
            let (extra, ready) = (self.f.block(), self.f.block());
            let plain = self.cmpi(Cond::Le, argc, params);
            self.term(Term::Branch(plain, ready, extra));
            self.bb = extra;
            self.host(FastHost::SaveArgs, vec![argc]);
            self.jump(ready);
            self.bb = ready;
        }
        // The registers read before they are written start undefined.
        if let Some(live) = self.flow.live(0) {
            let (missing, others): (Vec<_>, Vec<_>) = regs(live).partition(|&r| (r as u64) < params);
            for r in others {
                self.store(stack, 8 * r, 8, undefined);
            }
            if let Some(&last) = missing.last() {
                let (short, ready) = (self.f.block(), self.f.block());
                let all = self.cmpi(Cond::Gt, argc, last as u64);
                self.term(Term::Branch(all, ready, short));
                self.bb = short;
                for r in missing {
                    let old = self.load(stack, 8 * r, 8);
                    let passed = self.cmpi(Cond::Gt, argc, r as u64);
                    let v = self.select(passed, old, undefined);
                    self.store(stack, 8 * r, 8, v);
                }
                self.jump(ready);
                self.bb = ready;
            }
        } else {
            self.host(FastHost::ClearRegisters, vec![argc]);
        }
        // Share the initial register reload with
        // callers that already supplied a VM frame.
        self.emit(Inst::Iconst(call, 0));
        self.jump(ready);
        self.bb = miss;
        let none = self.int(0);
        self.leave(none, runtime::MISS);
    }

    /// Whether any instruction reads the frame's `this`, also one that only the interpreter
    /// gets to, such as in a handler.
    fn uses_receiver(&self) -> bool {
        insns(&self.code.ops).any(|(_, insn)| match insn.op {
            Opcode::GetThisPropIC | Opcode::GetThisMethodIC | Opcode::SetThisPropIC => true,
            Opcode::LoadSpecial => matches!(insn.b as u8, special::THIS | special::THIS_RAW),
            _ => false,
        })
    }

    /// A call of a `Math` function with numbers, which needs no frame. Goes on at `other` for
    /// any other call.
    fn numeric_call(&mut self, site: Site, callee: VReg, other: u32) {
        let Insn { op, a, b, c: argc } = site.insn;
        if !matches!(argc, 1 | 2) {
            return self.jump(other);
        }
        let x = self.read(b + 2);
        let y = if argc == 2 { self.read(b + 3) } else { self.constant(JsValue::UNDEFINED) };
        if self.guard_all(&[x, y][..argc as usize], Class::Number, other) {
            let argc = self.int(u64::from(argc));
            let val = self.fast_host(FastHost::NumericCall, vec![callee, x.v, y.v, argc]);
            self.guard_present(val, other);
            if op == Opcode::TailCall {
                self.ret(val);
            } else {
                self.put(a, val);
                self.jump(self.blocks[site.next]);
            }
        }
    }

    /// Only a side-effect-free prototype walk can finish here.
    fn prototype_test(&mut self, site: Site, test: FastHost) {
        let Insn { b, c, .. } = site.insn;
        let (value, target) = (self.local(b), self.local(c));
        let v = self.fast_host(test, vec![value, target]);
        self.deliver(site, v, Helper::Cold);
    }

    /// A strict tail call to this closure can reuse both frames. Arguments can overlap
    /// their old window, so copy live ones downwards in increasing register order.
    fn self_tail(&mut self, site: Site, callee: VReg, miss: u32) {
        let Some(live) = self.flow.live(0) else { return };
        if !self.code.strict() || !self.code.calls_inline() || self.code.uses_arguments() || self.layout.captures() {
            return;
        }
        let other = self.f.block();
        let closure = self.below(2);
        self.guard_cmp(Cond::Eq, false, closure, callee, other);
        let frame = self.field(offset_of!(Ctx, frame), 8);
        let construct = self.load(frame, offset_of!(CallFrame, is_construct), 1);
        self.guard_cmpi(Cond::Eq, construct, 0, miss);
        self.charge(miss);

        let Insn { b, c, .. } = site.insn;
        let this = self.local(b + 1);
        self.emit(Inst::Store(Mem::Int(8, false), self.stack, -8, this));
        let passed = c.min(self.code.param_count.into()) as usize;
        let undefined = self.int(JsValue::UNDEFINED.bits());
        for r in regs(live) {
            let v = if r < passed { self.local(b + 2 + r as u32) } else { undefined };
            self.put(r as u32, v);
        }
        let zero = self.int(0);
        self.store(frame, offset_of!(CallFrame, pc), 4, zero);
        self.store(frame, offset_of!(CallFrame, ret_reg), 2, zero);
        self.clear_dense_views();
        self.jump(self.blocks[0]);
        self.bb = other;
    }

    /// Replace a strict caller that has no saved arguments to release.
    /// The target accepts the receiver and argument prefix as-is.
    /// All guards precede the first write to the overlapping windows.
    fn linked_tail(&mut self, site: Site, callee: VReg, miss: u32) {
        let Insn { b, c, .. } = site.insn;
        if !self.code.strict() || !self.code.calls_inline() || self.code.uses_arguments()
            || self.code.keeps_args() || c >= u32::from(u8::MAX) {
            return;
        }
        let other = self.f.block();
        let target = self.find_callee(callee, other, None);
        let limit = self.load(target, offset_of!(NativeTarget, field_op) + offset_of!(runtime::TargetOps, tail_limit), 1);
        self.guard_cmpi(Cond::Gt, limit, c.into(), other);
        let frame = self.field(offset_of!(Ctx, frame), 8);
        let construct = self.load(frame, offset_of!(CallFrame, is_construct), 1);
        self.guard_cmpi(Cond::Eq, construct, 0, miss);
        let shape = self.load(target, offset_of!(NativeTarget, frame_shape), 8);
        let count = self.imm(IOp::Shr, shape, 32);
        let bytes = self.imm(IOp::Shl, count, 3);
        let top = self.alu(IOp::Add, U64, self.stack, bytes);
        let end = self.field(offset_of!(Ctx, stack_end), 8);
        self.guard_cmp(Cond::Le, false, top, end, miss);
        // Reserve headroom even if the backend emits a call and return.
        let slot = self.f.slot(8, 8);
        let here = self.f.vreg(Cls::I);
        self.emit(Inst::SlotAddr(here, slot));
        let floor = self.field(offset_of!(Ctx, native_floor), 8);
        let room = self.imm(IOp::Sub, here, u64::from(crate::MAX_JIT_FRAME_BYTES));
        self.guard_cmp(Cond::Ge, false, room, floor, miss);
        self.charge(miss);

        if self.layout.captures() {
            self.flush(self.flow.captured);
            self.host(FastHost::CloseFrameCells, vec![]);
        }
        let receiver = self.local(b + 1);
        self.emit(Inst::Store(Mem::Int(8, false), self.stack, -16, callee));
        self.emit(Inst::Store(Mem::Int(8, false), self.stack, -8, receiver));
        for i in 0..c {
            let arg = self.local(b + 2 + i);
            self.store(self.stack, i as usize * 8, 8, arg);
        }
        let cursor = self.imm(IOp::Add, self.stack, u64::from(c) * 8);
        let undefined = self.int(JsValue::UNDEFINED.bits());
        let (test, clear, run) = (self.f.block(), self.f.block(), self.f.block());
        self.jump(test);
        self.bb = test;
        let more = self.cmp(Cond::Lt, false, cursor, top);
        self.term(Term::Branch(more, clear, run));
        self.bb = clear;
        self.store(cursor, 0, 8, undefined);
        self.emit(Inst::IBinI(IOp::Add, U64, cursor, cursor, 8));
        self.jump(test);
        self.bb = run;
        // Keep base and caller_realm. The strict non-constructor frame
        // already has empty arguments and undefined new.target.
        self.store(frame, offset_of!(CallFrame, func), 8, shape);
        self.store(frame, offset_of!(CallFrame, closure), 4, callee);
        let zero = self.int(0);
        self.store(frame, offset_of!(CallFrame, pc), 4, zero);
        let entry = self.load(target, offset_of!(NativeTarget, entry), 8);
        let result = [self.f.vreg(Cls::I), self.f.vreg(Cls::I)];
        self.emit_call(Callee::Indirect(entry), [self.ctx, zero, self.stack, target], result);
        self.term(Term::Ret2(result));
        self.bb = other;
    }

    /// Both the shape and the slot storage must match the live descriptor.
    fn own_field(&mut self, receiver: VReg, row: VReg, overflow: bool, miss: u32) -> VReg {
        let access = self.load(row, offset_of!(JitMonoIc, access), 4);
        let expected = if overflow { JitAccess::Overflow } else { JitAccess::Own };
        self.guard_cmpi(Cond::Eq, access, expected as u64, miss);
        let obj = self.read_object(receiver, miss);
        let header = self.masked_header(obj.object, JIT_READ_MASK);
        let key = self.load(row, offset_of!(JitMonoIc, key), 8);
        self.guard_cmp(Cond::Eq, false, header, key, miss);
        let slot = self.load(row, offset_of!(JitMonoIc, slot), 8);
        let addr = if overflow {
            self.overflow(obj.overflow, slot)
        } else {
            self.alu(IOp::Add, U64, obj.object, slot)
        };
        self.load(addr, 0, 8)
    }

    /// The closure and realm already matched. Only a monomorphic own
    /// data read can finish here. Until every guard passes the original
    /// call window and fuel are intact, including on an accessor miss.
    fn inline_field(&mut self, site: Site, target: VReg, array: bool) {
        let Insn { a, b, c, .. } = site.insn;
        let call = self.f.block();
        let selector = if array { offset_of!(runtime::TargetOps, array) } else { offset_of!(runtime::TargetOps, scalar) };
        let op = self.load(target, offset_of!(NativeTarget, field_op) + selector, 1);
        let supported = if array {
            let need = if c == 0 { JitArrayOp::Length } else { JitArrayOp::Indexed };
            self.cmpi(Cond::Eq, op, need as u64)
        } else if c == 0 {
            let read = self.cmpi(Cond::Eq, op, JitFieldOp::Read as u64);
            let test = self.cmpi(Cond::Ge, op, JitFieldOp::IsZero as u64);
            self.alu(IOp::Or, U64, read, test)
        } else {
            self.cmpi(Cond::Eq, op, JitFieldOp::AddMasked as u64)
        };
        let ordinary = self.cmpi(Cond::Eq, supported, 0);
        let specialized = self.f.block();
        self.term(Term::Branch(ordinary, call, specialized));
        self.bb = specialized;
        let row = self.load(target, offset_of!(NativeTarget, field), 8);
        let receiver = self.local(b + 1);
        let field = self.own_field(receiver, row, false, call);
        let result = if array {
            if c == 0 {
                let len = self.array_length(field, call);
                let small = self.cmpi(Cond::Le, len, i32::MAX as u64);
                self.guard(small, call);
                self.boxed(len)
            } else {
                let key = self.local(b + 2);
                let idx = self.imm(IOp::Sub, key, TAG_INT32);
                let (data, len) = self.ordinary_storage(field, false, false, call);
                let valid = self.cmp(Cond::Lt, false, idx, len);
                let (base, index) = self.masked_index(data, idx, valid);
                self.guard(valid, call);
                let offset = self.imm(IOp::Shl, index, 3);
                let addr = self.alu(IOp::Add, U64, base, offset);
                let result = self.load(addr, 0, 8);
                let present = self.cmpi(Cond::Ne, result, JsValue::HOLE.bits());
                self.guard(present, call);
                result
            }
        } else {
            self.field_result(target, field, op, b, c, call)
        };
        let caller = self.field(offset_of!(Ctx, frame), 8);
        let frame = self.imm(IOp::Add, caller, FRAME as u64);
        let end = self.field(offset_of!(Ctx, frames_end), 8);
        let fits = self.cmp(Cond::Lt, false, frame, end);
        self.guard(fits, call);
        self.charge(call);
        self.put(a, result);
        self.jump(self.blocks[site.next]);
        self.bb = call;
    }

    fn field_result(&mut self, target: VReg, result: VReg, op: VReg, b: u32, c: u32, call: u32) -> VReg {
        let done = self.f.block();
        if c == 0 {
            self.guard_present(result, call);
            let test = self.f.block();
            let read = self.cmpi(Cond::Eq, op, JitFieldOp::Read as u64);
            self.term(Term::Branch(read, done, test));
            self.bb = test;
        }
        let mask = self.load(target, offset_of!(NativeTarget, mask), 4);
        let field = Val { v: result, k: None };
        if c == 0 {
            self.guard_all(&[field], Class::Int, call);
            let bits = self.alu(IOp::And, U64, result, mask);
            let nonzero = self.cmpi(Cond::Ne, bits, 0);
            let negate = self.cmpi(Cond::Eq, op, JitFieldOp::IsZero as u64);
            let truth = self.alu(IOp::Xor, U64, nonzero, negate);
            let value = self.imm(IOp::Or, truth, JsValue::FALSE.bits());
            self.mov(result, value);
        } else {
            let arg = Val { v: self.local(b + 2), k: None };
            self.guard_all(&[field, arg], Class::Int, call);
            // The mask consumes only the low 32 bits of the exact sum.
            let sum = self.alu(IOp::Add, U64, result, arg.v);
            let bits = self.alu(IOp::And, U64, sum, mask);
            let value = self.imm(IOp::Or, bits, TAG_INT32);
            self.mov(result, value);
        }
        self.jump(done);
        self.bb = done;
        result
    }

    /// Look up the next ordinary object and its writable storage together.
    /// The host can refill the pool but leaves the cursor untouched.
    fn fresh_object(&mut self, slow: u32) -> (VReg, VReg) {
        self.slot_call(FastHost::FreshObject, vec![self.ctx], slow)
    }

    /// Commit after the last guard, with no intervening host call.
    fn initialize_object(&mut self, at: VReg, header: VReg, values: &[VReg]) {
        assert!(values.len() <= INLINE_SLOTS);
        let free = offset_of!(Ctx, free);
        let cursor = self.field(free + JitFreeList::CURSOR, 8);
        let next = self.imm(IOp::Add, cursor, 1);
        self.store(self.ctx, free + JitFreeList::CURSOR, 8, next);
        self.store(at, 0, 8, header);
        for (i, &v) in values.iter().enumerate() {
            self.store(at, INLINE_SLOTS_OFFSET + i * 8, 8, v);
        }
    }

    fn allocate(&mut self, site: Site, ctor: Option<(VReg, VReg)>, slow: u32) {
        let Insn { a, b, c, .. } = site.insn;
        let object = if let Some((callee, target)) = ctor {
            let func = self.load(target, offset_of!(NativeTarget, frame_shape), 4);
            let argc = self.int(c.into());
            let mut values = [VReg(0); INLINE_SLOTS];
            let values = &mut values[..c as usize];
            let mut unchanged = self.int(1);
            // A number is unchanged by x || 0 except for -0 and NaN.
            for (i, value) in values.iter_mut().enumerate() {
                let arg = self.local(b + 2 + i as u32);
                *value = arg;
                let numeric = self.cmpi(Cond::Lt, arg, TAG_SPECIAL);
                let ordered = self.cmpi(Cond::Ne, arg, CANON_NAN);
                let nz = self.cmpi(Cond::Ne, arg, (-0.0f64).to_bits());
                let valid = self.alu(IOp::And, U64, numeric, ordered);
                let valid = self.alu(IOp::And, U64, valid, nz);
                unchanged = self.alu(IOp::And, U64, unchanged, valid);
            }
            let args = vec![self.ctx, callee, func, argc, unchanged];
            let (at, object) = self.slot_call(FastHost::InitSlot, args, slow);
            let header = self.field(offset_of!(Ctx, init_header), 8);
            self.initialize_object(at, header, values);
            object
        } else {
            let header = self.field(offset_of!(Ctx, literal), 8);
            let (at, object) = self.fresh_object(slow);
            self.initialize_object(at, header, &[]);
            object
        };
        self.put(a, object);
        self.jump(self.blocks[site.next]);
        self.bb = slow;
    }

    fn call(&mut self, site: Site, try_init: bool) {
        let Insn { op, b, c, .. } = site.insn;
        let hint = self.methods.remove(&b);
        let method = match hint { Some(JitMethodHint::Known(m)) => Some(m), _ => None };
        let constants = u32::from(self.code.const_base);
        let native = matches!(method, Some(JitMethod::Exec | JitMethod::Native))
            || op == Opcode::TailCall && method == Some(JitMethod::Array);
        let plain_window = b >= constants + u32::from(self.code.const_regs) || b + 2 + c <= constants;
        if matches!(op, Opcode::Call | Opcode::TailCall) && native && plain_window {
            if op == Opcode::Call && method == Some(JitMethod::Exec) && c == 1 {
                let miss = self.int(u64::from(u32::MAX));
                // Only an unobserved temporary can lose the match array.
                // Liveness includes all reachable closures and handlers.
                let dropped = site.insn.a == b && b >= constants + u32::from(self.code.const_regs)
                    && b >= u32::from(self.code.param_count)
                    && self.flow.live(site.next).is_some_and(|live| live >> b & 1 == 0);
                let slot = if dropped {
                    let frame = self.field(offset_of!(Ctx, frame), 8);
                    let base = self.load(frame, offset_of!(CallFrame, base), 4);
                    let len = self.load(frame, offset_of!(CallFrame, args_len), 4);
                    let clear = self.cmpi(Cond::Le, len, u64::from(b));
                    let at = self.imm(IOp::Add, base, u64::from(b));
                    self.select(clear, at, miss)
                } else {
                    miss
                };
                let args = vec![self.local(b), self.local(b + 1), self.local(b + 2), slot];
                let v = self.fast_host(FastHost::RegExp, args);
                return self.deliver(site, v, Helper::NativeCall);
            }
            if c <= 1 {
                // A primitive method hint can outlive a prototype change.
                // The in-place host checks the live callback and arguments.
                self.clear_dense_views();
                let args = vec![self.local(b), self.local(b + 1), self.local(b + 1 + c), self.int(c.into())];
                let v = self.fast_host(FastHost::InPlace, args);
                if op == Opcode::TailCall {
                    let miss = self.f.block();
                    self.guard_present(v, miss);
                    self.ret(v);
                    self.bb = miss;
                    return self.helper(site, Helper::NativeCall);
                }
                return self.deliver(site, v, Helper::NativeCall);
            }
            return self.helper(site, Helper::NativeCall);
        }
        let construct = op == Opcode::Construct;
        let forward = op == Opcode::ForwardCall;
        let window = b as usize * 8;
        let miss = self.f.block();
        let (callee, argc) = if forward {
            self.clear_dense_views();
            self.flush(self.live(site.pc));
            let operands = vec![self.int(b.into()), self.int(c.into())];
            let argc = self.fast_host(FastHost::ForwardArguments, operands);
            self.rebase();
            // The `arguments` object, if it was needed.
            self.reload(self.live(site.next) & verify::writes(&site.insn));
            self.guard_cmpi(Cond::Le, argc, runtime::ARGC, miss);
            (self.load(self.stack, window, 8), argc)
        } else {
            (self.local(b), self.int(c.into()))
        };
        let through_call = self.call_methods.contains(&b) && c > 0;
        if op == Opcode::TailCall || !forward && u64::from(c) > runtime::ARGC {
            if op == Opcode::TailCall {
                self.self_tail(site, callee, miss);
                self.linked_tail(site, callee, miss);
            }
            self.numeric_call(site, callee, miss);
            self.bb = miss;
            let native = op == Opcode::TailCall && plain_window && through_call;
            return self.helper(site, if native { Helper::NativeCall } else { Helper::Call });
        }
        let refill = (op == Opcode::Call && !through_call).then_some(site.pc as u32);
        let target = self.find_callee(callee, miss, refill);
        if construct && try_init && c as usize <= INLINE_SLOTS {
            let slow = self.f.block();
            self.allocate(site, Some((callee, target)), slow);
        }
        if op == Opcode::Call && c <= 1 && method == Some(JitMethod::Array) {
            // Call a known builtin without spilling the frame. The builtin
            // checks its receiver, and push may move element storage.
            let plain = self.f.block();
            let kind = self.load(target, offset_of!(NativeTarget, builtin), 1);
            self.guard_cmpi(Cond::Eq, kind, JitBuiltin::InPlace as u64, plain);
            self.clear_dense_views();
            let this = self.local(b + 1);
            let arg = self.local(b + 1 + c);
            let v = self.fast_host(FastHost::InPlace, vec![callee, this, arg, argc]);
            self.guard_present(v, miss);
            self.put(site.insn.a, v);
            self.jump(self.blocks[site.next]);
            self.bb = plain;
        }
        if op == Opcode::Call && c <= 1 && matches!(hint, Some(JitMethodHint::Known(JitMethod::Field) | JitMethodHint::ArrayField)) {
            self.inline_field(site, target, hint == Some(JitMethodHint::ArrayField));
        }
        if let (Opcode::Call, 0..=1, Some(JitMethodHint::LeafCall(entries))) = (op, c, hint) {
            let plain = self.f.block();
            let receiver = self.local(b + 1);
            let arg = if c == 0 { self.int(JsValue::UNDEFINED.bits()) } else { self.local(b + 2) };
            let count = self.int(entries.into());
            // A forwarded lookup can borrow indexed storage.
            self.clear_dense_views();
            let v = self.fast_host(FastHost::LeafCall, vec![callee, receiver, arg, count]);
            let hit = self.cmpi(Cond::Ne, v, JsValue::HOLE.bits());
            self.guard(hit, plain);
            let caller = self.field(offset_of!(Ctx, frame), 8);
            let frame = self.imm(IOp::Add, caller, FRAME as u64 * u64::from(entries));
            let end = self.field(offset_of!(Ctx, frames_end), 8);
            let fits = self.cmp(Cond::Lt, false, frame, end);
            self.guard(fits, plain);
            self.charge_entries(entries.into(), plain);
            self.put(site.insn.a, v);
            self.jump(self.blocks[site.next]);
            self.bb = plain;
        }
        let entry = self.load(target, offset_of!(NativeTarget, entry), 8);
        if op == Opcode::Call && through_call {
            let (through, plain) = (self.f.block(), self.f.block());
            let kind = self.load(target, offset_of!(NativeTarget, builtin), 1);
            let is = self.cmpi(Cond::Eq, kind, JitBuiltin::Call as u64);
            self.term(Term::Branch(is, through, plain));
            self.bb = through;
            // `f.call(this, args..)` is the call whose window starts at the next register.
            let function = self.local(b + 1);
            let target = self.find_callee(function, miss, None);
            let entry = self.load(target, offset_of!(NativeTarget, entry), 8);
            self.clear_dense_views();
            self.flush(self.live(site.pc));
            for at in 0..=c as usize {
                let v = self.load(self.stack, window + 8 * at + 8, 8);
                self.store(self.stack, window + 8 * at, 8, v);
            }
            self.store(self.ctx, offset_of!(Ctx, forwarded), 8, callee);
            let argc = self.int(u64::from(c - 1));
            let general = self.f.block();
            self.enter(site, target, entry, argc, general);
            self.bb = general;
            self.call_forwarded(site, argc);
            self.bb = plain;
        }
        if op == Opcode::Call && matches!(c, 1 | 2) && (self.cells.is_some() || self.dense.is_some()) {
            // Spares cells a trip through VM storage, and keeps the dense views.
            let (numeric, direct) = (self.f.block(), self.f.block());
            let kind = self.load(target, offset_of!(NativeTarget, builtin), 1);
            let ordinary = self.cmpi(Cond::Ne, kind, JitBuiltin::Numeric as u64);
            self.term(Term::Branch(ordinary, direct, numeric));
            self.bb = numeric;
            self.numeric_call(site, callee, direct);
            self.bb = direct;
        }
        if !forward {
            self.clear_dense_views();
            self.flush(self.live(site.pc));
        }
        let general = self.f.block();
        self.enter(site, target, entry, argc, general);
        self.bb = miss;
        if construct && c == 0 {
            // The realm's Array is a builtin, so it has no closure entry.
            let array = self.fast_host(FastHost::EmptyArray, vec![callee]);
            let accepted = self.cmpi(Cond::Ne, array, JsValue::HOLE.bits());
            let other = self.f.block();
            self.guard(accepted, other);
            self.put(site.insn.a, array);
            self.jump(self.blocks[site.next]);
            self.bb = other;
        }
        if !forward {
            self.flush(self.live(site.pc));
        }
        self.jump(general);
        self.bb = general;
        if forward {
            self.call_forwarded(site, argc);
        } else {
            let native = op == Opcode::Call && plain_window && through_call;
            self.run_helper(site, if native { Helper::NativeCall } else { Helper::Call });
            self.resume_at(site.next);
        }
    }

    /// The row of `JsJitCtx::callees` that holds `callee`, or leaves for `miss`.
    fn find_callee(&mut self, callee: VReg, miss: u32, refill: Option<u32>) -> VReg {
        // Check the second way only on a collision. Both compare the full closure and realm.
        let realm = self.field(offset_of!(Ctx, realm_key), 8);
        let key = self.alu(IOp::Or, U64, callee, realm);
        let index = self.imm(IOp::And, callee, runtime::CALLEE_SETS as u64 - 1);
        let offset = self.imm(IOp::Mul, index, size_of::<runtime::CalleeSet>() as u64);
        let callees = self.field(offset_of!(Ctx, callees), 8);
        let target = self.alu(IOp::Add, U64, callees, offset);
        let (found, other) = (self.f.block(), self.f.block());
        let cached = self.load(target, offset_of!(NativeTarget, key), 8);
        let hit = self.cmp(Cond::Eq, false, key, cached);
        self.term(Term::Branch(hit, found, other));
        self.bb = other;
        self.emit(Inst::IBinI(IOp::Add, U64, target, target, size_of::<NativeTarget>() as i64));
        let cached = self.load(target, offset_of!(NativeTarget, key), 8);
        let hit = self.cmp(Cond::Eq, false, key, cached);
        if let Some(pc) = refill {
            let resolve = self.f.block();
            self.term(Term::Branch(hit, found, resolve));
            self.bb = resolve;
            let pc = self.int(pc.into());
            let linked = self.fast_host(FastHost::LinkClosure, vec![callee, pc]);
            self.mov(target, linked);
            let valid = self.cmpi(Cond::Ne, linked, 0);
            self.term(Term::Branch(valid, found, miss));
        } else {
            self.term(Term::Branch(hit, found, miss));
        }
        self.bb = found;
        target
    }

    /// Has the VM call the window of `argc` arguments that replaced the one of the instruction.
    fn call_forwarded(&mut self, site: Site, argc: VReg) {
        let pc = self.int(site.pc as u64);
        self.step(FastHost::CallForwarded.sym(), vec![self.ctx, pc, argc]);
        self.resume_at(site.next);
    }

    /// Enters `entry`, of the callee that `target` describes, on the window of `argc` arguments
    /// in VM storage, and completes the instruction unless the callee declines the call, for
    /// `general`.
    fn enter(&mut self, site: Site, target: VReg, entry: VReg, argc: VReg, general: u32) {
        let Insn { op, a, b, .. } = site.insn;
        let construct = op == Opcode::Construct;
        let window = b as usize * 8;
        let (left, slow) = (self.f.vreg(Cls::I), self.f.block());
        // The VM sees this frame waiting after the call, as the interpreter leaves it.
        let frame = self.field(offset_of!(Ctx, frame), 8);
        let next = self.int(site.next as u64);
        self.store(frame, offset_of!(CallFrame, pc), 4, next);
        let to = self.int(a.into());
        self.store(frame, offset_of!(CallFrame, ret_reg), 2, to);
        let how = self.imm(IOp::Or, argc, runtime::DIRECT | if construct { runtime::CONSTRUCT } else { 0 });
        let registers = self.imm(IOp::Add, self.stack, window as u64 + 16);
        let value = self.f.vreg(Cls::I);
        self.emit_call(Callee::Indirect(entry), [self.ctx, how, registers, target], [value, left]);
        self.check_panic();
        self.guard_cmpi(Cond::Eq, left, runtime::RETURN.into(), slow);
        // Pop the callee. Its helpers may have moved both stacks.
        let frame = self.field(offset_of!(Ctx, frame), 8);
        let frame = self.imm(IOp::Sub, frame, FRAME as u64);
        self.store(self.ctx, offset_of!(Ctx, frame), 8, frame);
        let registers = self.field(offset_of!(Ctx, stack_ptr), 8);
        let registers = self.imm(IOp::Sub, registers, window as u64 + 16);
        self.mov(self.stack, registers);
        self.store(self.ctx, offset_of!(Ctx, stack_ptr), 8, registers);
        if construct {
            let tag = self.tag(value);
            let object = self.cmpi(Cond::Eq, tag, TAG_OBJ);
            let receiver = self.load(self.stack, window + 8, 8);
            let made = self.select(object, value, receiver);
            self.mov(value, made);
        }
        let retired = self.load(frame, offset_of!(CallFrame, native_retired), 1);
        let attached = self.cmpi(Cond::Eq, retired, 0);
        let detached = self.f.block();
        self.guard(attached, detached);
        // An uncaptured result returned immediately need not round-trip
        // through a stack slot. Preserve argument cleanup in ret.
        if !self.layout.captures() && !self.code.uses_arguments()
            && Site::at(&self.code.ops, site.next).is_some_and(|s| s.insn.op == Opcode::Ret && s.insn.a == a)
        {
            self.ret(value);
        } else {
            // Only captured registers can have changed under the callee.
            self.reload(self.flow.captured);
            self.put(a, value);
            if let Some(&out) = self.returned.get(&site.next) {
                self.mov(out.value, value);
                self.jump(out.ready);
            } else {
                self.jump(self.blocks[site.next]);
            }
        }

        self.bb = detached;
        self.store(self.stack, a as usize * 8, 8, value);
        if self.flow.arguments != 0 {
            self.resume_interpreter();
        } else {
            self.leave(value, runtime::RESUME);
        }

        // The callee left for the interpreter or threw.
        self.bb = slow;
        let finish = self.f.block();
        let declined = self.cmpi(Cond::Eq, left, runtime::MISS.into());
        self.term(Term::Branch(declined, general, finish));
        self.bb = finish;
        let pc = self.int(site.pc as u64);
        self.step(FastHost::FinishCall.sym(), vec![self.ctx, pc, left]);
        self.resume_at(site.next);
    }

    /// Resolve two adjacent reads together. Preserve load/store order
    /// and the second site's own entry for other predecessors and TDZ.
    fn capture_pair(&mut self, site: Site, next: Site) {
        let (x, y) = (self.f.vreg(Cls::I), self.f.vreg(Cls::I));
        let ready = self.f.block();
        if let (Some(a), Some(b)) = (self.capture_id(site.insn.b), self.capture_id(next.insn.b)) {
            let miss = self.f.block();
            let first = self.read_cell(a, miss);
            let second = self.read_cell(b, miss);
            self.mov(x, first);
            self.mov(y, second);
            self.jump(ready);
            self.bb = miss;
        }
        let a = self.int(site.insn.b.into());
        let b = self.int(next.insn.b.into());
        self.emit_call(Callee::Host(FastHost::UpvaluePair.sym()), [self.ctx, self.closure, a, b], [x, y]);
        self.check_panic();
        self.jump(ready);
        self.bb = ready;
        let slow = self.f.block();
        let first = self.load(x, 0, 8);
        let hit = self.cmpi(Cond::Ne, first, JsValue::HOLE.bits());
        self.guard(hit, slow);
        self.put(site.insn.a, first);
        let second = self.load(y, 0, 8);
        let hit = self.cmpi(Cond::Ne, second, JsValue::HOLE.bits());
        self.guard(hit, self.blocks[next.pc]);
        self.put(next.insn.a, second);
        self.jump(self.blocks[next.next]);
        self.bb = slow;
        self.helper(site, Helper::Cold);
    }

    /// Fetch the capture and its own data field together. The normal
    /// property instruction handles misses with the capture committed.
    fn capture_field(&mut self, site: Site, next: Site) -> bool {
        let Insn { op: Opcode::GetPropIC | Opcode::GetMethodIC, b, c, .. } = next.insn else { return false };
        let access = self.profile.and_then(|p| p.access(c as u16));
        if b != site.insn.a || self.code.const_reg(b).is_some() || self.flow.reads_arguments(next.insn)
            || self.code.ic_atoms[c as usize].as_index().is_some() || self.field_pairs.contains_key(&next.pc)
            || self.loop_fallback.contains(&site.pc) || self.loop_fallback.contains(&next.pc)
            || self.profile.is_some() && !matches!(access, Some(JitAccess::Own | JitAccess::Overflow))
        {
            return false;
        }
        let (receiver, field) = (self.f.vreg(Cls::I), self.f.vreg(Cls::I));
        let ready = self.f.block();
        if let Some(id) = self.capture_id(site.insn.b) {
            let (miss, refill) = (self.f.block(), self.f.block());
            let slot = self.read_cell(id, miss);
            let base = self.load(slot, 0, 8);
            self.mov(receiver, base);
            let row = self.imm(IOp::Add, self.ics, (c as usize * JIT_IC_WAYS * size_of::<JitMonoIc>()) as u64);
            let value = self.own_field(base, row, access == Some(JitAccess::Overflow), refill);
            self.mov(field, value);
            self.jump(ready);
            // The receiver is known. Let the property instruction fill its
            // native row even when the VM's own-data cache is already hot.
            self.bb = refill;
            self.emit(Inst::Iconst(field, JsValue::HOLE.bits() as i64));
            self.jump(ready);
            self.bb = miss;
        }
        let index = self.int(site.insn.b.into());
        let ic = self.int(c.into());
        let host = Callee::Host(FastHost::UpvalueField.sym());
        self.emit_call(host, [self.ctx, self.closure, index, ic], [receiver, field]);
        self.check_panic();
        self.jump(ready);
        self.bb = ready;
        self.prefetched = Some((next.pc, field));
        self.deliver(site, receiver, Helper::Cold);
        true
    }

    fn capture_id(&self, index: u32) -> Option<VReg> {
        if self.closure != self.captures.0 { return None; }
        *self.captures.1.get(index as usize)?
    }

    /// The active closure roots the validated id. Re-read the directory
    /// and tag after every call, since either can change during reentry.
    /// Upvalue is repr(u64), tag followed by a single word.
    fn read_cell(&mut self, id: VReg, miss: u32) -> VReg {
        // SAFETY: the entry copied only ids checked by jit_capture_ids
        // or host_capture_ids. The frame keeps its closure and cells alive, and
        // no payload address crosses a call or a collection.
        let base = self.field(offset_of!(Ctx, heap) + offset_of!(JitHeapView, upvalues), 8);
        let offset = self.imm(IOp::Shl, id, 4);
        let cell = self.alu(IOp::Add, U64, base, offset);
        let tag = self.load(cell, 0, 8);
        let payload = self.imm(IOp::Add, cell, 8);
        let (open, ready) = (self.f.block(), self.f.block());
        let closed = self.cmpi(Cond::Eq, tag, 1);
        self.term(Term::Branch(closed, ready, open));
        self.bb = open;
        self.guard_cmpi(Cond::Eq, tag, 0, miss);
        // An open binding names a stack index. Reentry can grow or shrink
        // the stack, so use the current bounds before scaling the index.
        let index = self.load(payload, 0, 8);
        let start = self.field(offset_of!(Ctx, stack_base), 8);
        let end = self.field(offset_of!(Ctx, stack_end), 8);
        let bytes = self.alu(IOp::Sub, U64, end, start);
        let len = self.imm(IOp::Shr, bytes, 3);
        let valid = self.cmp(Cond::Lt, false, index, len);
        let (base, index) = self.masked_index(start, index, valid);
        self.guard(valid, miss);
        let offset = self.imm(IOp::Shl, index, 3);
        self.emit(Inst::IBin(IOp::Add, U64, payload, base, offset));
        self.jump(ready);
        self.bb = ready;
        payload
    }

    /// Writes still need the VM's remembered set.
    fn captured(&mut self, index: u32, write: bool) -> VReg {
        let Some(id) = self.capture_id(index).filter(|_| !write) else { return self.capture_slot(index, write) };
        let (other, done) = (self.f.block(), self.f.block());
        let payload = self.read_cell(id, other);
        self.jump(done);
        self.bb = other;
        let at = self.capture_slot(index, false);
        self.mov(payload, at);
        self.jump(done);
        self.bb = done;
        payload
    }

    fn capture_slot(&mut self, index: u32, write: bool) -> VReg {
        let index = self.int(index.into());
        let write = self.int(write.into());
        self.fast_host(FastHost::UpvalueSlot, vec![self.closure, index, write])
    }

    /// Lowers the instruction at `site` into its block.
    fn instruction(&mut self, site: Site) {
        use Opcode::*;
        let Insn { op, a, b, c } = site.insn;
        if self.flow.reads_arguments(site.insn) {
            return self.argument_read(site);
        }
        if let Some((ic, kind)) = prop_ic_site(&site.insn) {
            return self.property(site, ic, kind);
        }
        match op {
            BuildArguments if self.flow.arguments != 0 => {
                let deferred = self.int(JsValue::HOLE.bits());
                self.put(a, deferred);
            }
            Mov => {
                let v = self.local(b);
                self.put(a, v);
            }
            LoadConst | LoadI16 => {
                let v = if op == LoadConst { self.literal(b as usize).v } else { self.blinded(JsValue::from_i32(site.insn.offset()).bits()) };
                self.put(a, v);
            }
            LoadSpecial => {
                let v = match b as u8 {
                    special::UNDEFINED => self.int(JsValue::UNDEFINED.bits()),
                    special::NULL => self.int(JsValue::NULL.bits()),
                    special::TRUE => self.int(JsValue::TRUE.bits()),
                    special::FALSE => self.int(JsValue::FALSE.bits()),
                    special::HOLE => self.int(JsValue::HOLE.bits()),
                    special::THIS => {
                        let this = self.below(1);
                        return self.deliver(site, this, Helper::Cold);
                    }
                    special::THIS_RAW => self.below(1),
                    special::NEW_TARGET => {
                        let frame = self.field(offset_of!(Ctx, frame), 8);
                        self.load(frame, offset_of!(CallFrame, new_target), 8)
                    }
                    _ => self.below(2),
                };
                self.put(a, v);
            }
            CheckTdz | CheckThis => {
                let v = self.local(a);
                let init = self.cmpi(Cond::Ne, v, JsValue::HOLE.bits());
                return self.check(site, init);
            }
            Convert => {
                let slow = self.f.block();
                let v = self.local(b);
                let out = match c as u8 {
                    convert::CHECK_DEFINED => {
                        let nullish = self.nullish(v);
                        self.guard_cmpi(Cond::Eq, nullish, 0, slow);
                        v
                    }
                    convert::TO_OBJECT | convert::CHECK_ITERATOR_RESULT => {
                        let tag = self.tag(v);
                        self.guard_cmpi(Cond::Eq, tag, TAG_OBJ, slow);
                        v
                    }
                    convert::TO_PROPERTY_KEY => {
                        // Symbol IDs are their property atoms.
                        let tag = self.tag(v);
                        self.guard_cmpi(Cond::Eq, tag, TAG_SYM, slow);
                        self.imm(IOp::Xor, v, TAG_SYM ^ JsValue::private_key(Atom(0)).bits())
                    }
                    convert::TO_STRING => {
                        let tag = self.tag(v);
                        let number = self.f.block();
                        self.guard_cmpi(Cond::Eq, tag, TAG_STR, number);
                        self.put(a, v);
                        self.jump(self.blocks[site.next]);
                        self.bb = number;
                        let text = self.fast_host(FastHost::NumberString, vec![v]);
                        self.guard_present(text, slow);
                        text
                    }
                    _ => return self.helper(site, Helper::Cold),
                };
                self.put(a, out);
                self.jump(self.blocks[site.next]);
                self.bb = slow;
                return self.helper(site, Helper::Cold);
            }
            ToElemKey => {
                // Both element helpers accept a nonnegative int32 directly.
                // Coercion and nullish errors must precede the RHS evaluation.
                let slow = self.f.block();
                let obj = self.local(b);
                let key = self.local(c);
                let tag = self.tag(obj);
                let object = self.cmpi(Cond::Eq, tag, TAG_OBJ);
                let idx = self.imm(IOp::Sub, key, TAG_INT32);
                let index = self.cmpi(Cond::Le, idx, i32::MAX as u64);
                let ready = self.alu(IOp::And, U64, object, index);
                self.guard(ready, slow);
                self.put(a, key);
                self.jump(self.blocks[site.next]);
                self.bb = slow;
                return self.helper(site, Helper::Cold);
            }
            Add | Sub | Mul | Div | Rem | AddI8 | AddK | IncDec | Neg | BitAnd | BitOr | BitXor | Shl | Shr | UShr
            | BitAndK | BitImm => return self.arithmetic(site),
            UnaryMisc => match c as u8 {
                unary_misc::NOT => return self.boolean(site),
                unary_misc::TYPEOF => {
                    let v = self.local(b);
                    let name = self.fast_host(FastHost::TypeOf, vec![v]);
                    self.put(a, name);
                }
                sub => {
                    let slow = self.f.block();
                    let x = self.read(b);
                    if self.guard_all(&[x], Class::Number, slow) {
                        let v = if sub == unary_misc::BIT_NOT {
                            let word = self.numeric_word(x);
                            let n = self.imm(IOp::Xor, word, u32::MAX as u64);
                            self.boxed(n)
                        } else {
                            x.v
                        };
                        self.put(a, v);
                        self.jump(self.blocks[site.next]);
                    }
                    self.bb = slow;
                    return self.helper(site, Helper::Unary);
                }
            },
            StrictEq | StrictNeq | Eq | Neq | Lt | Le | Gt | Ge | JmpFalseLt | JmpFalseLe | JmpFalseGt | JmpFalseGe
            | JmpFalseEq | JmpFalseNeq | JmpFalseStrictEq | JmpFalseStrictNeq => return self.comparison(site),
            JmpFalse | JmpTrue => return self.boolean(site),
            JmpNullish | JmpNotNullish | JmpNotUndef => {
                let (target, next) = (self.blocks[site.target().expect("verified jump")], self.blocks[site.next]);
                let v = self.local(a);
                let pred = match op {
                    JmpNotUndef => self.cmpi(Cond::Ne, v, JsValue::UNDEFINED.bits()),
                    _ => self.nullish(v),
                };
                let (yes, no) = if op == JmpNotNullish { (next, target) } else { (target, next) };
                return self.term(Term::Branch(pred, yes, no));
            }
            Jmp => return self.jump(self.blocks[site.target().expect("verified jump")]),
            JmpBack => {
                let slow = self.f.block();
                self.charge(slow);
                self.jump(self.blocks[site.target().expect("verified jump")]);
                self.bb = slow;
                return self.helper(site, Helper::Safepoint);
            }
            IncJmpBackLt | IncJmpBackLe | DecJmpBackGe0 => return self.counted(site),
            GetElem => {
                let (obj, key) = (self.local(b), self.local(c));
                return self.element(site, obj, key, None, Helper::Cold);
            }
            SetElem => {
                let (obj, key) = (self.local(a), self.local(b));
                return self.element(site, obj, key, Some(c), Helper::Cold);
            }
            DeleteElem => {
                let (obj, key) = (self.local(b), self.local(c));
                let ok = self.fast_host(FastHost::DeleteElem, vec![obj, key]);
                let slow = self.f.block();
                self.guard_cmpi(Cond::Ne, ok, 0, slow);
                let yes = self.int(JsValue::TRUE.bits());
                self.put(a, yes);
                self.jump(self.blocks[site.next]);
                self.bb = slow;
                return self.helper(site, Helper::Cold);
            }
            CopyDataProps => {
                let (dst, src) = (self.local(a), self.local(b));
                let excluded = self.int(u64::from(c));
                let ok = self.fast_host(FastHost::Spread, vec![dst, src, excluded]);
                let slow = self.f.block();
                self.guard_cmpi(Cond::Ne, ok, 0, slow);
                self.jump(self.blocks[site.next]);
                self.bb = slow;
                return self.helper(site, Helper::Cold);
            }
            GetIterator | IteratorNext if c == 0 => {
                let obj = self.local(b);
                let (host, args) = if op == GetIterator {
                    (FastHost::GetIterator, vec![self.ctx, obj])
                } else {
                    (FastHost::IteratorNext, vec![self.ctx, obj, self.local(b + 1)])
                };
                let (first, second) = (self.f.vreg(Cls::I), self.f.vreg(Cls::I));
                self.emit_call(Callee::Host(host.sym()), args, [first, second]);
                self.check_panic();
                let slow = self.f.block();
                self.guard_present(first, slow);
                self.put(a, first);
                self.put(a + 1, second);
                self.jump(self.blocks[site.next]);
                self.bb = slow;
                return self.helper(site, Helper::Cold);
            }
            ClassOp if c == u32::from(class_op::INIT_INSTANCE_FIELDS) => {
                let ctor = self.local(b);
                let empty = self.fast_host(FastHost::NoInstanceFields, vec![ctor]);
                return self.check(site, empty);
            }
            IteratorClose => {
                // Only a proven absence can skip GetMethod. A proxy or
                // even a present undefined slot takes the normal close.
                let key = self.int(JsValue::private_key(Atom::RETURN).bits());
                let iter = self.local(a);
                let has = self.fast_host(FastHost::HasProperty, vec![key, iter]);
                let absent = self.cmpi(Cond::Eq, has, JsValue::FALSE.bits());
                return self.check(site, absent);
            }
            ForInInit => {
                let obj = self.local(b);
                let keys = self.fast_host(FastHost::ForInInit, vec![obj]);
                return self.deliver(site, keys, Helper::Cold);
            }
            ForInNext => {
                let (obj, keys, index) = (self.local(b), self.local(b + 1), self.local(b + 2));
                let (slow, found) = (self.f.block(), self.f.block());
                let key = self.fast_host(FastHost::ForInNext, vec![obj, keys, index]);
                self.guard_present(key, slow);
                let done = self.cmpi(Cond::Eq, key, JsValue::UNDEFINED.bits());
                self.term(Term::Branch(done, self.blocks[site.target().unwrap()], found));
                self.bb = found;
                // The helper checked that the tagged int can advance in place.
                let next = self.imm(IOp::Add, index, 1);
                self.put(b + 2, next);
                self.put(a, key);
                self.jump(self.blocks[site.next]);
                self.bb = slow;
                return self.helper(site, Helper::Cold);
            }
            GetGlobalIC => return self.global(site, false),
            SetGlobalIC => return self.global(site, true),
            GetUpval | GetUpvalRaw => {
                let at = self.captured(b, false);
                let v = self.load(at, 0, 8);
                return self.deliver(site, v, Helper::Cold);
            }
            InitUpval => {
                let at = self.captured(b, true);
                let v = self.local(a);
                self.store(at, 0, 8, v);
            }
            SetUpval => {
                let slow = self.f.block();
                let at = self.captured(b, true);
                let old = self.load(at, 0, 8);
                self.guard_present(old, slow);
                let v = self.local(a);
                self.store(at, 0, 8, v);
                self.jump(self.blocks[site.next]);
                self.bb = slow;
                return self.helper(site, Helper::Cold);
            }
            NewObject => {
                let slow = self.f.block();
                self.allocate(site, None, slow);
                let obj = self.fast_host(FastHost::NewObject, vec![]);
                self.put(a, obj);
            }
            NewArray => {
                // Only the literal's input window is read. In a direct
                // callee constant registers have no stack copy yet.
                if self.cells.is_some() {
                    self.flush(verify::span(b, c));
                }
                let first = u32::from(self.code.const_base);
                let end = first + u32::from(self.code.const_regs);
                for r in b.max(first)..(b + c).min(end) {
                    let v = self.local(r);
                    self.store(self.stack, r as usize * 8, 8, v);
                }
                let start = self.int(u64::from(b));
                let count = self.int(u64::from(c));
                let array = self.fast_host(FastHost::NewArray, vec![start, count]);
                self.put(a, array);
            }
            MakeClosure | CloseUpval | NewRegExp | RestArgs | LoadKey | DefineComputedProp => return self.make(site),
            Ret => {
                let v = self.local(a);
                return self.ret(v);
            }
            RetUndef => {
                let v = self.int(JsValue::UNDEFINED.bits());
                return self.ret(v);
            }
            Instanceof => return self.prototype_test(site, FastHost::InstanceOf),
            In => return self.prototype_test(site, FastHost::HasProperty),
            Call | TailCall | Construct | ForwardCall => return self.call(site, true),
            CallSpread | ConstructSpread => return self.helper(site, Helper::Call),
            Pow => return self.helper(site, Helper::Binary),
            _ => return self.helper(site, Helper::Cold),
        }
        self.jump(self.blocks[site.next]);
    }
}

fn builder<'a>(code: &'a FunctionBytecode, layout: &'a Layout, flow: &'a Flow, profile: Option<JitProfile<'a>>)
    -> (Builder<'a>, VReg, VReg)
{
    let mut f = Func::new("web_js".into(), 0);
    f.set_keep_frames(true);
    let bb = f.block();
    let [ctx, start, registers, target] = std::array::from_fn(|_| f.vreg(Cls::I));
    f.set_params([ctx, start, registers, target]);
    f.set_rets([Cls::I, Cls::I]);
    let [stack, ics, closure, consts] = std::array::from_fn(|_| f.vreg(Cls::I));
    let exit = f.block();
    let mut blocks = vec![exit; layout.ops.len()];
    for site in &flow.sites {
        blocks[site.pc] = f.block();
    }
    let mut b = Builder {
        f,
        bb,
        ctx,
        stack,
        blocks,
        exit,
        panic_exit: None,
        returned: BTreeMap::new(),
        cells: None,
        dense: None,
        loop_fallback: BTreeSet::new(),
        field_pairs: BTreeMap::new(),
        prefetched: None,
        ics,
        closure,
        captures: (closure, vec![None; JitCaptureIds::default().len()]),
        consts,
        call_methods: BTreeSet::new(),
        methods: BTreeMap::new(),
        profile,
        code,
        layout,
        flow,
    };
    b.mov(stack, registers);
    let key = b.load(target, offset_of!(NativeTarget, key), 8);
    b.emit(Inst::IBinI(IOp::And, U64, closure, key, CALLEE_VALUE_MASK as i64));
    for site in &flow.sites {
        if matches!(site.insn.op, Opcode::GetUpval | Opcode::GetUpvalRaw) {
            let i = site.insn.b as usize;
            if b.captures.1.get(i) == Some(&None) {
                b.captures.1[i] = Some(b.load(target, offset_of!(NativeTarget, closure) + i * 4, 4));
            }
        }
    }
    for (to, offset) in [(ics, offset_of!(NativeTarget, ics)), (consts, offset_of!(NativeTarget, consts))] {
        b.emit(Inst::Load(Mem::Int(8, false), to, target, offset as i32));
    }
    (b, start, target)
}

fn prologue(b: &mut Builder<'_>, start: VReg, target: VReg) {
    let (direct, resumed) = (b.f.block(), b.f.block());
    let from_native = b.cmpi(Cond::Ge, start, runtime::DIRECT);
    b.term(Term::Branch(from_native, direct, resumed));
    b.bb = direct;
    b.direct_entry(start, target, resumed);
    b.bb = resumed;

    // Amortize a single closure lookup over several reads beyond the
    // target's inline ids. Sparse or wider accesses keep the usual helpers.
    let first = b.captures.1.len();
    if b.code.upvalue_descs.len() <= first { return; }
    let mut extra = 0u64;
    for site in &b.flow.sites {
        let Insn { op: Opcode::GetUpval | Opcode::GetUpvalRaw, b: index, .. } = site.insn else { continue };
        if (first..u64::BITS as usize).contains(&(index as usize)) { extra |= 1u64 << index; }
    }
    let count = u64::BITS - extra.leading_zeros();
    let used = extra.count_ones();
    if used < 3 || used * 2 + (first as u32) < count { return; }
    let limit = b.int(count.into());
    let ids = b.fast_host(FastHost::CaptureIds, vec![b.closure, limit]);
    // SAFETY: the host validated this prefix of the active closure. Copy
    // only ids, immediately, while no mutation or collection can intervene.
    b.captures.1.resize(count as usize, None);
    for i in regs(extra) {
        b.captures.1[i] = Some(b.load(ids, i * 4, 4));
    }
}

fn dispatch(b: &mut Builder<'_>, start: VReg) {
    let (layout, flow, exit) = (b.layout, b.flow, b.exit);
    // Rust validates start against layout.entries before calling. Only
    // functions with an OSR entry need to dispatch on the start pc.
    let mut entries = layout.entries.iter().enumerate().filter(|(_, entry)| **entry).peekable();
    while let Some((pc, _)) = entries.next() {
        if entries.peek().is_none() {
            b.resume_at(pc);
        } else {
            let (entry, next) = (b.f.block(), b.f.block());
            let matches = b.cmpi(Cond::Eq, start, pc as u64);
            b.term(Term::Branch(matches, entry, next));
            b.bb = entry;
            b.resume_at(pc);
            b.bb = next;
        }
    }
    b.bb = exit;
    let result = b.field(offset_of!(Ctx, result), 8);
    let status = b.field(offset_of!(Ctx, status), 4);
    if flow.arguments != 0 {
        b.materialize_arguments(start, status);
    }
    b.term(Term::Ret2([result, status]));
}

/// Generate a linked image only if its unwind metadata describes a frame
/// within the native stack limit. The caller budgets executable storage.
/// With `cells`, liveness at every entry defines the initial register reload.
pub(crate) fn compile(
    code: &FunctionBytecode,
    layout: &Layout,
    flow: &Flow,
    cells: bool,
    profile: Option<JitProfile<'_>>,
) -> Option<(Box<[u8]>, u32)> {
    let opts = crate::options();
    if opts.no_codegen {
        return None;
    }
    let mut f = baseline(code, layout, flow, cells, profile)?;
    let env = target::Env::standalone(false);
    let generate = |f: &Func| finish_code(target::compile(opts, f, &env).ok()?);
    // Stream straight-line bodies. Keep the register allocator for loops
    // and as a fallback if streaming needed too much spill space.
    if f.baseline() {
        if let Some(image) = generate(&f) { return Some(image); }
        f.set_baseline(false);
    }
    generate(&f)
}

/// Link only known helpers and enforce the same native frame limit in both tiers.
fn finish_code(mut emitted: target::Compiled) -> Option<(Box<[u8]>, u32)> {
    let frame_bytes = crate::stack::frame_bytes(&emitted.code)?;
    if frame_bytes > crate::MAX_JIT_FRAME_BYTES || emitted.relocs.iter().any(|r| runtime::resolve(r.target).is_none()) {
        return None;
    }
    link(&mut emitted.code, 0, &emitted.relocs, &|r| runtime::resolve(r).expect("checked relocation")).ok()?;
    Some((emitted.code.into_boxed_slice(), frame_bytes))
}

fn baseline(code: &FunctionBytecode, layout: &Layout, flow: &Flow, cells: bool, profile: Option<JitProfile<'_>>) -> Option<Func> {
    let (mut b, start, target) = builder(code, layout, flow, profile);
    b.f.set_baseline(!flow.loops());
    let elements = flow.sites.iter().filter(|site| {
        matches!(site.insn.op, Opcode::GetElem | Opcode::SetElem) && !flow.reads_arguments(site.insn)
    }).count();
    if elements > MAX_DIRECT_ELEMENTS || elements > 0 && !b.f.baseline() {
        let slot = b.f.slot((DENSE_VIEWS * size_of::<DenseView>()) as u32, 8);
        let views = b.f.vreg(Cls::I);
        b.emit(Inst::SlotAddr(views, slot));
        b.dense = Some(views);
        b.clear_dense_views();
    }
    if cells {
        // Long-lived values pay a store and a load at each helper.
        // Keep only temporaries consumed directly after their definition.
        let mut written = 0;
        let mut carried = 0;
        for site in &flow.sites {
            let (reads, writes) = verify::effects(&site.insn)?;
            written |= writes;
            carried |= b.live(site.pc) & !reads;
        }
        let promote = written & !carried & !flow.captured;
        if promote != 0 {
            b.cells = Some((0..layout.frame_size as u32)
                .map(|r| (promote >> r & 1 != 0 && code.const_reg(r).is_none()).then(|| b.f.vreg(Cls::I)))
                .collect());
        }
    }
    prologue(&mut b, start, target);
    dispatch(&mut b, start);
    let lowering = numeric_loop::headers(&mut b, flow);
    let targets = flow.sites.iter().filter_map(Site::target).collect::<BTreeSet<_>>();
    b.pair_fields(&targets);
    let capture = |s: Site| matches!(s.insn.op, Opcode::GetUpval | Opcode::GetUpvalRaw);
    let mut second = None;
    for (i, &site) in flow.sites.iter().enumerate() {
        b.bb = lowering.as_ref().unwrap_or(&b.blocks)[site.pc];
        // With only a comparison as predecessor, even a slow instanceof
        // puts a boolean here. A handler or OSR entry needs the full test.
        if matches!(site.insn.op, Opcode::JmpFalse | Opcode::JmpTrue)
            && i != 0 && !layout.entries[site.pc] && !targets.contains(&site.pc)
            && !b.loop_fallback.contains(&site.pc) && code.handlers().is_empty()
        {
            use Opcode::*;
            let prev = flow.sites[i - 1];
            if prev.next == site.pc && prev.insn.a == site.insn.a
                && matches!(prev.insn.op, StrictEq | StrictNeq | Eq | Neq | Lt | Le | Gt | Ge | Instanceof)
            {
                let v = b.local(site.insn.a);
                let test = b.cmpi(Cond::Eq, v, JsValue::from_bool(site.insn.op == JmpTrue).bits());
                b.term(Term::Branch(test, b.blocks[site.target()?], b.blocks[site.next]));
                continue;
            }
        }
        if capture(site) && second != Some(site.pc) && layout.entries.get(site.next) == Some(&false) {
            if let Some(&next) = flow.sites.get(i + 1).filter(|s| s.pc == site.next) {
                if capture(next) {
                    b.capture_pair(site, next);
                    second = Some(next.pc);
                    continue;
                }
                if !targets.contains(&next.pc) && b.capture_field(site, next) { continue; }
            }
        }
        b.instruction(site);
    }
    b.f.verify().ok()?;
    passes::merge_blocks(&mut b.f);
    if b.f.baseline() {
        passes::dce(&mut b.f);
    } else {
        passes::simplify_fold_dce(&mut b.f, None, true);
    }
    passes::relayout(&mut b.f);
    if !b.f.baseline() { passes::addr_modes(&mut b.f); }
    b.f.verify().ok()?;
    Some(b.f)
}

#[test]
fn prefetched_chain_keeps_both_property_boundaries() {
    use std::sync::{atomic::Ordering::Relaxed, Arc};
    let jit = Arc::new(crate::RelaxJsJit::with_threshold(2));
    for (field, padding) in [("value", ""), ("other", "x:1, y:2,")] {
        let mut rt = makepad_js::JsRuntime::new();
        rt.set_lazy_functions(false);
        rt.eval(&format!(r#"
            function read(o) {{ return o.child.{field}+1; }}
            var target={{{padding}{field}:7}}, root={{{padding}child:target}}, calls=0;
            read(root);
        "#), "chain.js").unwrap();
        let read = rt.get_global("read").as_obj().unwrap();
        let root = rt.get_global("root");
        rt.set_jit_backend(Some(jit.clone()));
        let hits = jit.stats().cache_hits;
        let before = jit.stats.prefetched_chains.load(Relaxed);
        for _ in 0..4 {
            let v = rt.call_function(read, JsValue::UNDEFINED, &[root], None).unwrap();
            assert_eq!(v.as_int(), Some(8));
        }
        assert!(jit.stats.prefetched_chains.load(Relaxed) > before);
        if !padding.is_empty() { assert!(jit.stats().cache_hits > hits); }
        let v = rt.eval(&format!(r#"
            Object.defineProperty(target, "{field}", {{get() {{ ++calls; return 10; }} }});
            let a=read(root);
            Object.defineProperty(root, "child", {{get() {{ ++calls; return {{{field}:31}}; }} }});
            let b=read(root);
            let caught=false;
            try {{ read({{child:null}}); }} catch (e) {{ caught=e instanceof TypeError; }}
            [a,b,calls,caught].join();
        "#), "replace.js").unwrap();
        assert_eq!(rt.to_rust_string(v).unwrap(), "11,32,2,true");
    }
}

#[test]
fn forwarded_initializer_checks_every_inline_argument() {
    use std::sync::{atomic::Ordering::Relaxed, Arc};
    let mut rt = makepad_js::JsRuntime::new();
    rt.set_lazy_functions(false);
    rt.eval(r#"
        function Wrap() { this.init.apply(this, arguments); }
        function init(a,b,c,d) {
            if (!a) a=0;
            if (!b) b=0;
            if (!c) c=0;
            if (!d) d=0;
            this.a=a; this.b=b; this.c=c; this.d=d;
        }
        Wrap.prototype={init};
        function make(a,b,c,d) {return new Wrap(a,b,c,d);}
        make(1,2,3,4);
    "#, "init.js").unwrap();
    let jit = Arc::new(crate::RelaxJsJit::with_threshold(1));
    rt.set_jit_backend(Some(jit.clone()));
    let output = rt.eval(r#"
        let x;
        for (let i=0; i<128; ++i) x=make(1,2,3,4);
        let y=make(-0,NaN,false,-0), z=make(3,4,5,NaN);
        [x.a,x.b,x.c,x.d,1/y.a,y.b,typeof y.c,1/y.d,z.d].join();
    "#, "init-run.js").unwrap();
    assert_eq!(rt.to_rust_string(output).unwrap(), "1,2,3,4,Infinity,0,number,Infinity,0");
    assert!(jit.stats.inline_initializers.load(Relaxed) > 0);
}

#[test]
fn chains_on_either_side_of_a_numeric_loop_are_independent() {
    use std::sync::{atomic::Ordering::Relaxed, Arc};
    let mut rt = makepad_js::JsRuntime::new();
    rt.set_lazy_functions(false);
    rt.eval(r#"
        function sum(o,a) {
            let total = o.child.n;
            for (let i=0; i<3; i++) total += a[i];
            return total + o.child.n;
        }
        var root = {child:{n:7}}, values = [1,2,3], hits=0;
        sum(root, values);
    "#, "sum.js").unwrap();
    let jit = Arc::new(crate::RelaxJsJit::with_threshold(2));
    rt.set_jit_backend(Some(jit.clone()));
    let sum = rt.get_global("sum").as_obj().unwrap();
    let args = [rt.get_global("root"), rt.get_global("values")];
    for _ in 0..4 {
        let v = rt.call_function(sum, JsValue::UNDEFINED, &args, None).unwrap();
        assert_eq!(v.as_int(), Some(20));
    }
    assert!(jit.stats.prefetched_chains.load(Relaxed) >= 2);
    let v = rt.eval(r#"
        Object.defineProperty(values, "1", {
            get() { ++hits; root.child = {n:12}; return 4; }
        });
        sum(root, values) + ":" + hits
    "#, "change.js").unwrap();
    assert_eq!(rt.to_rust_string(v).unwrap(), "27:1");
}

#[test]
fn consecutive_captures_share_a_host_lookup() {
    let mut rt = makepad_js::JsRuntime::new();
    rt.set_lazy_functions(false);
    rt.eval("function make(a,b){return function(){return a+b;};} var pair=make(2,3);", "pair.js").unwrap();
    let pair = rt.get_global("pair").as_obj().unwrap();
    rt.with_context(None, |cx| {
        let code = cx.vm.heap.func(cx.vm.closure_func(pair).unwrap());
        let (layout, flow) = Layout::verify(code).unwrap();
        let ir = baseline(code, &layout, &flow, true, None).unwrap();
        let pair = FastHost::UpvaluePair.sym();
        assert!(ir.blocks.iter().flat_map(|b| b.insts).any(|i| matches!(ir.ops.as_call(i), Some(CallRef { callee: Callee::Host(c), .. }) if c == pair)));
        Ok(())
    }).unwrap();
}

#[test]
fn wide_closures_copy_ids_once_and_reload_their_values_after_reentry() {
    let mut rt = makepad_js::JsRuntime::new();
    rt.set_lazy_functions(false);
    let gc = rt.register_native_fn("gc", 0, |cx, _, _| {
        cx.collect_garbage();
        Ok(JsValue::UNDEFINED)
    });
    rt.set_global("gc", JsValue::from_obj(gc));
    rt.set_jit_backend(Some(std::sync::Arc::new(crate::RelaxJsJit::with_threshold(1))));
    let result = rt.eval(r#"
        function make(a) {
            let b=1, c=2, d=3, e=4, f=5, g=6, h=7;
            function shift() { ++h; gc(); }
            function read(change) {
                let before = a+b+c+d+e+f+g+h;
                change();
                return before * 100 + (a+b+c+d+e+f+g+h);
            }
            return {read, shift, open: read(shift)};
        }
        var x = make(1), y = make(11), wide = x.read;
        [x.open, y.open, wide(() => { y.read(y.shift); x.shift(); }), y.read(y.shift)].join()
    "#, "wide.js").unwrap();
    assert_eq!(rt.to_rust_string(result).unwrap(), "2930,3940,3031,4142");
    let wide = rt.get_global("wide").as_obj().unwrap();
    rt.with_context(None, |cx| {
        let func = cx.vm.closure_func(wide).unwrap();
        assert!(cx.vm.jit_compiled_func(func).is_some());
        let code = cx.vm.heap.func(func);
        let (layout, flow) = Layout::verify(code).unwrap();
        let ir = baseline(code, &layout, &flow, true, None).unwrap();
        let fetch = FastHost::CaptureIds.sym();
        let reads = ir.blocks.iter().flat_map(|b| b.insts).filter(|i| matches!(ir.ops.as_call(i), Some(CallRef { callee: Callee::Host(c), .. }) if c == fetch));
        assert_eq!(reads.count(), 1);
        Ok(())
    }).unwrap();
}

#[test]
fn captured_field_uses_live_cells_and_retries_accessors() {
    let mut rt = makepad_js::JsRuntime::new();
    rt.set_lazy_functions(false);
    rt.eval(r#"
        function make(o) {
            return {read(){ return o.x + 1; }, replace(v){ o = v; }};
        }
        var cell = make({x:4}), read = cell.read;
        read();
    "#, "captured.js").unwrap();
    let read = rt.get_global("read").as_obj().unwrap();
    rt.with_context(None, |cx| {
        let code = cx.vm.heap.func(cx.vm.closure_func(read).unwrap());
        let (layout, flow) = Layout::verify(code).unwrap();
        let ir = baseline(code, &layout, &flow, true, None).unwrap();
        let pair = FastHost::UpvalueField.sym();
        assert!(ir.blocks.iter().flat_map(|b| b.insts).any(|i| matches!(ir.ops.as_call(i), Some(CallRef { callee: Callee::Host(c), .. }) if c == pair)));
        Ok(())
    }).unwrap();
    let jit = std::sync::Arc::new(crate::RelaxJsJit::with_threshold(1));
    rt.set_jit_backend(Some(jit.clone()));
    let v = rt.eval(r#"
        var hits = 0, out = [read()];
        cell.replace({x:8});
        out.push(read());
        cell.replace({get x() { ++hits; cell.replace({x:20}); return 10; }});
        out.push(read(), read(), hits);
        cell.replace(null);
        try { read(); } catch (e) { out.push(e instanceof TypeError); }
        out.join();
    "#, "replaced.js").unwrap();
    assert_eq!(rt.to_rust_string(v).unwrap(), "5,9,11,21,1,true");
    assert!(jit.stats().jit_calls > 0);
}

#[test]
fn optimized_index_is_masked_and_script_literals_are_blinded() {
    let mut rt = makepad_js::JsRuntime::new();
    rt.set_lazy_functions(false);
    rt.eval("function f(a,i){ return a[i] ^ 123456789; }", "index.js").unwrap();
    let f = rt.get_global("f").as_obj().unwrap();
    rt.with_context(None, |cx| {
        let code = cx.vm.heap.func(cx.vm.closure_func(f).unwrap());
        let (layout, flow) = Layout::verify(code).unwrap();
        let ir = baseline(code, &layout, &flow, true, None).unwrap();
        let insts = || ir.blocks.iter().flat_map(|b| b.insts);
        let immediates = insts().filter_map(|inst| match inst {
            Inst::Iconst(_, k) | Inst::IBinI(_, _, _, _, k) => Some(*k as u64),
            _ => None,
        }).collect::<Vec<_>>();
        let literal = 123456789;
        let words = [literal as u64, JsValue::from_i32(literal).bits()];
        assert!(words.iter().all(|w| !immediates.contains(w)));
        assert!(words.iter().any(|w| immediates.contains(&(w ^ runtime::constant_mask()))));

        // The same unsigned comparison must mask both the pointer and index.
        assert!(insts().any(|inst| {
            let Inst::ICmp(Cond::Lt, false, valid, index, _) = inst else { return false };
            insts().any(|inst| {
                let (Inst::IBin(IOp::Sub, _, mask, _, input) | Inst::INeg(_, mask, input)) = inst else { return false };
                if input != valid { return false; }
                let masked = insts().filter_map(|inst| match inst {
                    Inst::IBin(IOp::And, _, _, x, y) if y == mask => Some(x),
                    Inst::IBin(IOp::And, _, _, x, y) if x == mask => Some(y),
                    _ => None,
                }).collect::<Vec<_>>();
                masked.contains(&index) && masked.len() >= 2
            })
        }));
        Ok(())
    }).unwrap();
}
