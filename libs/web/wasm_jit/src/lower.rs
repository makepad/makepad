//! Forward operands in SSA registers until a merge. Locals and incoming
//! branch operands have stable mutable registers.
use super::{options, Compiled, Epoch, ResumePoint, MAX_JIT_FRAME_BYTES, MAX_JIT_SLOTS};
use crate::runtime::{self, Helper, IndirectEntry, JitFuncSlot, WasmJitCtx as Ctx};
use ir::{BrTarget, CompiledFunc, Instr as W};
use makepad_web_wasm::{jit::jit_ir as ir, CompiledModule, FuncType, TrapKind, ValType};
use relax_backend::{
    rir::*,
    standalone::{self, Passes},
};
#[cfg(target_arch = "aarch64")]
use relax_backend::arm64 as target;
#[cfg(not(target_arch = "aarch64"))]
use relax_backend::x64 as target;
use std::{
    collections::HashMap,
    mem::{offset_of, size_of},
};
use ValType::{ExternRef, FuncRef, F32, F64, I32 as WI32, I64 as WI64, V128};

fn class(t: ValType) -> Cls {
    match t {
        F32 => Cls::F32,
        F64 => Cls::F64,
        V128 => Cls::V128,
        _ => Cls::I,
    }
}
fn fast_abi(ty: &FuncType) -> bool {
    ty.params.len() <= 6
        && ty.results.len() <= 1
        && ty.params.iter().chain(&ty.results).all(|t| matches!(t, WI32 | WI64 | F32 | F64))
}
fn io_size(t: ValType) -> i32 {
    if t == V128 {
        16
    } else {
        8
    }
}

struct Builder {
    f: Func,
    block: u32,
    ctx: VReg,
}
impl Builder {
    fn new() -> Self {
        let mut f = Func::new("web_wasm".into(), 0);
        f.set_keep_frames(true);
        let block = f.block();
        let ctx = f.vreg(Cls::I);
        f.params.push(ctx.into());
        f.push_ret(Cls::I);
        Self { f, block, ctx }
    }
    fn emit(&mut self, inst: Inst) {
        self.f.blocks.at_mut(self.block as usize).push(inst, 0);
    }
    fn emit_call(&mut self, callee: Callee, args: impl AsRef<[VReg]>, rets: impl AsRef<[VReg]>) {
        let call = self.f.ops.call(callee, args, rets);
        self.emit(call);
    }
    fn term(&mut self, mut t: Term) {
        // Relax propagates a branch predicate as 0 or 1 on its outgoing edges. Fuel, depth
        // and Wasm i32 conditions remain full-width values after the test.
        if let Term::Branch(value, ..) = &mut t {
            if !matches!(self.f.blocks.insts(self.block as usize).last(),
                Some(Inst::ICmp(_, _, r, ..) | Inst::ICmpI(_, _, r, ..) | Inst::FCmp(_, _, r, ..)) if *r == *value) {
                let predicate = self.reg(Cls::I);
                self.emit(Inst::ICmpI(Cond::Ne, false, predicate, *value, 0));
                *value = predicate;
            }
        }
        self.f.blocks[self.block as usize].term = t;
    }
    /// Emit the branch and continue building its true arm.
    fn branch_into(&mut self, value: VReg, yes: u32, no: u32) {
        self.term(Term::Branch(value, yes, no));
        self.block = yes;
    }
    fn reg(&mut self, c: Cls) -> VReg {
        self.f.vreg(c)
    }
    fn int(&mut self, n: i64) -> VReg {
        let r = self.reg(Cls::I);
        self.emit(Inst::Iconst(r, n));
        r
    }
    fn load(&mut self, at: usize, width: u8) -> VReg {
        let r = self.reg(Cls::I);
        self.emit(Inst::Load(Mem::Int(width, false), r, self.ctx, at as i32));
        r
    }
    fn store(&mut self, at: usize, width: u8, value: VReg) {
        self.emit(Inst::Store(Mem::Int(width, false), self.ctx, at as i32, value));
    }
    fn op(&mut self, op: IOp, ty: IntTy, a: VReg, b: VReg) -> VReg {
        let r = self.reg(Cls::I);
        self.emit(Inst::IBin(op, ty, r, a, b));
        r
    }
    fn op_const(&mut self, op: IOp, ty: IntTy, a: VReg, value: i64) -> VReg {
        let b = self.int(value);
        self.op(op, ty, a, b)
    }
    fn cmp(&mut self, c: Cond, signed: bool, a: VReg, b: VReg) -> VReg {
        let r = self.reg(Cls::I);
        self.emit(Inst::ICmp(c, signed, r, a, b));
        r
    }
    fn cmp_const(&mut self, c: Cond, signed: bool, a: VReg, value: i64) -> VReg {
        let b = self.int(value);
        self.cmp(c, signed, a, b)
    }
    fn cast(&mut self, conv: Conv, c: Cls, v: VReg) -> VReg {
        let r = self.reg(c);
        self.emit(Inst::Conv(conv, r, v));
        r
    }
    fn as_bits(&mut self, t: ValType, v: VReg) -> VReg {
        match t {
            F32 | F64 => self.cast(Conv::FToBits(t == F64), Cls::I, v),
            _ => v,
        }
    }
    fn from_bits(&mut self, t: ValType, v: VReg) -> VReg {
        match t {
            F32 | F64 => self.cast(Conv::BitsToF(t == F64), class(t), v),
            _ => v,
        }
    }
    fn read_word(&mut self, io: VReg, off: i32, t: ValType) -> VReg {
        let r = self.reg(class(t));
        self.emit(match t {
            V128 => Inst::VLoad(r, io, off),
            F32 => Inst::Load(Mem::F32, r, io, off),
            F64 => Inst::Load(Mem::F64, r, io, off),
            _ => Inst::Load(Mem::Int(if t == WI32 { 4 } else { 8 }, false), r, io, off),
        });
        r
    }
    fn write_word(&mut self, io: VReg, off: i32, t: ValType, v: VReg) {
        if t == V128 {
            self.emit(Inst::VStore(io, off, v));
        } else {
            let w = self.as_bits(t, v);
            self.emit(Inst::Store(Mem::Int(8, false), io, off, w));
        }
    }
    fn spill_args(&mut self, vals: &[(ValType, VReg)]) {
        if vals.is_empty() {
            return;
        }
        let io = self.load(offset_of!(Ctx, io_words), 8);
        let mut off = 0;
        for &(t, v) in vals {
            self.write_word(io, off, t, v);
            off += io_size(t);
        }
    }
    fn host(&mut self, h: Helper, args: Vec<VReg>) {
        self.emit_call(Callee::Host(h.sym()), args, []);
    }
    fn finish(mut self, baseline: bool) -> Option<Vec<u8>> {
        self.f.set_baseline(baseline);
        self.f.verify().ok()?;
        if !baseline {
            standalone::optimise(options(), &mut self.f, Passes::Kernel);
            self.f.verify().ok()?;
        }
        // Standalone far relocations use the trailing pool. Link in ordinary
        // memory before asking CodePool to publish the complete body and thunk.
        let mut c = target::compile(options(), &self.f, &target::Env::standalone(!baseline)).ok()?;
        if c.relocs.iter().any(|r| runtime::resolve(r.target).is_none()) { return None; }
        link(&mut c.code, 0, &c.relocs, &|r| runtime::resolve(r).unwrap()).ok()?;
        Some(c.code)
    }
}

fn thunk(ty: &FuncType) -> Option<Vec<u8>> {
    let mut b = Builder::new();
    let mut args = vec![b.ctx];
    let io = b.load(offset_of!(Ctx, io_words), 8);
    for (i, _) in ty.params.iter().enumerate() {
        args.push(b.read_word(io, i as i32 * 8, WI64));
    }
    let ret = b.reg(Cls::I);
    let target = b.load(offset_of!(Ctx, entry_ptr), 8);
    b.emit_call(Callee::Indirect(target), args, [ret]);
    let status = b.load(offset_of!(Ctx, status), 4);
    if !ty.results.is_empty() {
        // A tail transfer has placed its next arguments in scratch. Preserve them.
        let (done, write) = (b.f.block(), b.f.block());
        b.term(Term::Branch(status, done, write));
        b.block = write;
        let io = b.load(offset_of!(Ctx, io_words), 8);
        b.write_word(io, 0, WI64, ret);
        b.term(Term::Jump(done));
        b.block = done;
    }
    b.term(Term::Ret1(status));
    b.finish(true)
}

type Values = Vec<(ValType, VReg)>;
struct Lower<'a> {
    b: Builder,
    module: &'a CompiledModule,
    code: &'a CompiledFunc,
    idx: usize,
    fast: bool,
    locals: Vec<VReg>,
    stack: Values,
    slots: HashMap<(usize, Cls), VReg>,
    leaders: Vec<bool>,
    targets: HashMap<usize, (u32, Values)>,
    work: Vec<usize>,
    traps: HashMap<u32, u32>,
    propagate: u32,
    init: u32,
    budget: VReg,
    memory: Option<(VReg, VReg)>,
    resumes: Vec<ResumePoint>,
    baseline: bool,
}

impl<'a> Lower<'a> {
    fn new(module: &'a CompiledModule, idx: usize) -> Self {
        let code = module.defined_funcs()[idx].as_ref();
        let mut b = Builder::new();
        let propagate = b.f.block();
        let init = b.f.block();
        let mut leaders = vec![false; code.code.len()];
        leaders[0] = true;
        for &ins in &code.code {
            match ins {
                W::If(d) | W::Jump(d) | W::JumpIf(d) => leaders[d as usize] = true,
                W::Br(i) | W::BrIf(i) | W::BrOnNull(i) | W::BrOnNonNull(i) => {
                    leaders[code.branches[i as usize].pc as usize] = true;
                }
                W::BrTableIdx(i) => {
                    for t in &code.br_tables[i as usize] {
                        leaders[t.pc as usize] = true;
                    }
                }
                _ => {}
            }
        }
        let budget = b.load(offset_of!(Ctx, fuel), 8);
        let memory = code.code.iter().any(|op| matches!(op, W::Memory(0x28..=0x3e, _) | W::Memory(0x3f, 0)
            | W::I32Load(_) | W::I32Store(_) | W::I32Load8U(_) | W::I32Store8(_) | W::SimdImm(..)))
            .then(|| (b.load(offset_of!(Ctx, mem0_base), 8), b.load(offset_of!(Ctx, mem0_len), 8)));
        let locals = code.local_types.iter().map(|&t| b.reg(class(t))).collect();
        Self {
            b,
            module,
            code,
            idx,
            fast: fast_abi(&code.ty),
            locals,
            stack: vec![],
            slots: HashMap::new(),
            targets: HashMap::new(),
            work: vec![],
            traps: HashMap::new(),
            leaders,
            init,
            propagate,
            budget,
            memory,
            resumes: Vec::new(),
            baseline: true,
        }
    }
    fn trap(&mut self, t: TrapKind) -> u32 {
        let n = runtime::status(t);
        if let Some(&block) = self.traps.get(&n) {
            return block;
        }
        let old = self.b.block;
        let block = self.b.f.block();
        self.b.block = block;
        let v = self.b.int(n as i64);
        self.b.store(offset_of!(Ctx, status), 4, v);
        self.b.term(Term::Jump(self.propagate));
        self.b.block = old;
        self.traps.insert(n, block);
        block
    }
    fn guard(&mut self, success: VReg, trap: TrapKind) {
        let err = self.trap(trap);
        let ok = self.b.f.block();
        self.b.branch_into(success, ok, err);
    }
    fn fuel(&mut self, charge: bool) {
        let f = self.budget;
        self.guard(f, TrapKind::BudgetExceeded);
        if charge {
            let new = self.b.op_const(IOp::Sub, U64, f, 1);
            self.b.emit(Inst::Mov(f, new));
        }
    }
    fn flush(&mut self) {
        self.b.store(offset_of!(Ctx, fuel), 8, self.budget);
    }
    fn reload(&mut self, memory: bool) {
        self.b.emit(Inst::Load(Mem::Int(8, false), self.budget, self.b.ctx, offset_of!(Ctx, fuel) as i32));
        if let Some((base, len)) = self.memory.filter(|_| memory) {
            self.b.emit(Inst::Load(Mem::Int(8, false), base, self.b.ctx, offset_of!(Ctx, mem0_base) as i32));
            self.b.emit(Inst::Load(Mem::Int(8, false), len, self.b.ctx, offset_of!(Ctx, mem0_len) as i32));
        }
    }
    fn checked_status(&mut self) {
        let s = self.b.load(offset_of!(Ctx, status), 4);
        let ok = self.b.f.block();
        self.b.term(Term::Branch(s, self.propagate, ok));
        self.b.block = ok;
    }
    fn slot(&mut self, i: usize, t: ValType) -> VReg {
        *self.slots.entry((i, class(t))).or_insert_with(|| self.b.reg(class(t)))
    }
    fn push(&mut self, t: ValType, v: VReg) {
        self.stack.push((t, v));
    }
    fn pop(&mut self) -> VReg {
        self.stack.pop().unwrap().1
    }
    /// Return the two operands in instruction order.
    fn pop_pair(&mut self) -> (VReg, VReg) {
        let rhs = self.pop();
        (self.pop(), rhs)
    }
    fn target(&mut self, pc: usize, mut vals: Values) -> Option<u32> {
        // Only branch destinations have multiple predecessors. Kept operands
        // move downwards, so ascending destination order preserves all sources.
        if self.leaders[pc] {
            for (i, (ty, v)) in vals.iter_mut().enumerate() {
                let r = self.slot(i, *ty);
                if *v != r { self.b.emit(Inst::Mov(r, *v)); }
                *v = r;
            }
        }
        if let Some((id, existing)) = self.targets.get(&pc) {
            return (existing == &vals).then_some(*id);
        }
        let id = self.b.f.block();
        self.targets.insert(pc, (id, vals));
        self.work.push(pc);
        Some(id)
    }
    fn edge(&mut self, pc: usize, dest: usize, unwind: Option<BrTarget>) -> Option<()> {
        if dest <= pc {
            self.fuel(true);
        }
        let mut vals = self.stack.clone();
        if let Some(t) = unwind {
            let src = vals.len().checked_sub(t.arity)?;
            if t.height > src {
                return None;
            }
            vals.truncate(t.height);
            vals.extend_from_slice(&self.stack[src..]);
        }
        let block = self.target(dest, vals)?;
        self.b.term(Term::Jump(block));
        Some(())
    }
    fn locals_init(&mut self) {
        for (i, &ty) in self.code.local_types.iter().enumerate().skip(self.code.ty.params.len()) {
            let dst = self.locals[i];
            self.b.emit(match ty {
                V128 => Inst::VConst(dst, 0),
                F32 | F64 => Inst::Fconst(dst, 0, ty == F64),
                FuncRef | ExternRef => Inst::Iconst(dst, -1),
                _ => Inst::Iconst(dst, 0),
            });
        }
    }
    fn build(mut self, baseline: bool, resumes: &mut Vec<ResumePoint>) -> Option<Vec<u8>> {
        self.baseline = baseline;
        let io = if !self.fast { Some(self.b.load(offset_of!(Ctx, io_words), 8)) } else { None };
        let mut off = 0;
        for (i, &ty) in self.code.ty.params.iter().enumerate() {
            let v = if let Some(io) = io {
                self.b.read_word(io, off, ty)
            } else {
                let r = self.b.reg(Cls::I);
                self.b.f.params.push(r.into());
                self.b.from_bits(ty, r)
            };
            self.b.emit(Inst::Mov(self.locals[i], v));
            off += io_size(ty);
        }
        let entry = self.b.block;
        self.b.block = self.init;
        self.fuel(false);
        self.locals_init();
        let first = self.target(0, vec![])?;
        self.b.term(Term::Jump(first));
        self.b.block = self.propagate;
        self.flush();
        let v = self.b.load(offset_of!(Ctx, status), 4);
        self.b.term(Term::Ret1(v));
        while let Some(mut pc) = self.work.pop() {
            let (block, vals) = self.targets[&pc].clone();
            self.stack = vals;
            self.b.block = block;
            loop {
                if self.instruction(pc)? {
                    break;
                }
                pc += 1;
                if *self.leaders.get(pc)? {
                    let target = self.target(pc, self.stack.clone())?;
                    self.b.term(Term::Jump(target));
                    break;
                }
            }
        }
        self.b.block = entry;
        if !self.resumes.is_empty() {
            let pc = self.b.load(offset_of!(Ctx, resume_pc), 8);
            let dispatch = self.b.f.block();
            self.b.branch_into(pc, dispatch, self.init);
            let zero = self.b.int(0);
            self.b.store(offset_of!(Ctx, resume_pc), 8, zero);
            let io = self.b.load(offset_of!(Ctx, io_words), 8);
            let mut off = 0;
            for (&ty, &dst) in self.code.local_types.iter().zip(&self.locals) {
                let v = self.b.read_word(io, off, ty);
                self.b.emit(Inst::Mov(dst, v));
                off += io_size(ty);
            }
            for point in &self.resumes {
                let (load, next) = (self.b.f.block(), self.b.f.block());
                let is = self.b.cmp_const(Cond::Eq, false, pc, point.pc as i64);
                self.b.branch_into(is, load, next);
                let (target, values) = &self.targets[&point.pc];
                let mut at = off;
                for &(ty, dst) in values {
                    let v = self.b.read_word(io, at, ty);
                    self.b.emit(Inst::Mov(dst, v));
                    at += io_size(ty);
                }
                self.b.term(Term::Jump(*target));
                self.b.block = next;
            }
            let invalid = self.trap(TrapKind::HostException);
            self.b.term(Term::Jump(invalid));
        } else {
            self.b.term(Term::Jump(self.init));
        }
        *resumes = self.resumes;
        self.b.finish(baseline)
    }
    fn results(&mut self, tys: &[ValType]) {
        if tys.is_empty() {
            return;
        }
        let io = self.b.load(offset_of!(Ctx, io_words), 8);
        let mut off = 0;
        for &ty in tys {
            let v = self.b.read_word(io, off, ty);
            self.push(ty, v);
            off += io_size(ty);
        }
    }
    fn shared_op(&mut self, pc: usize, ins: W) -> Option<()> {
        let sig = makepad_web_wasm::threads::operation_signature(self.module, ins)?;
        let args = self.stack.split_off(self.stack.len().checked_sub(sig.params().len())?);
        self.b.spill_args(&args);
        let (h, first, second) = match ins {
            W::Global(0x23, i) => (Helper::GlobalGet, i as usize, 0),
            W::Global(0x24, i) => (Helper::GlobalSet, i as usize, 0),
            W::Table(0x25, i) => (Helper::TableGet, i as usize, 0),
            W::Table(0x26, i) => (Helper::TableSet, i as usize, 0),
            W::Memory(0x3f, i) => (Helper::MemSize, i as usize, 0),
            W::Memory(0x40, i) => (Helper::MemGrow, i as usize, 0),
            W::MemoryAt(0x28..=0x35, ..) => (Helper::MemLoad, self.idx, pc),
            W::MemoryAt(0x36..=0x3e, ..) => (Helper::MemStore, self.idx, pc),
            W::MemoryAt(0x80.., ..) => (Helper::Atomic, self.idx, pc),
            W::Bulk(..) => (Helper::Bulk, self.idx, pc),
            W::SimdImm(..) => (Helper::Simd, self.idx, pc),
            W::Numeric(..) => (Helper::Numeric, self.idx, pc),
            _ => return None,
        };
        let first = self.b.int(first as i64);
        let mut args = vec![self.b.ctx, first];
        let operation = matches!(h, Helper::MemLoad | Helper::MemStore | Helper::Atomic | Helper::Bulk | Helper::Simd | Helper::Numeric);
        if operation {
            args.push(self.b.int(second as i64));
        }
        // A store helper may reborrow the backing slice. Reload its freshly
        // bound pointer and length before the next direct access.
        let rebind = operation || matches!(h, Helper::MemGrow | Helper::MemSize);
        if rebind { self.flush(); }
        self.b.host(h, args);
        if rebind { self.reload(true); }
        self.checked_status();
        self.results(sig.result.as_slice());
        Some(())
    }
    fn instruction(&mut self, pc: usize) -> Option<bool> {
        let ins = self.code.code[pc];
        match ins {
            W::Trap => {
                let trap = self.trap(TrapKind::Unreachable);
                self.b.term(Term::Jump(trap));
                return Some(true);
            }
            W::Jump(d) => {
                self.edge(pc, d as usize, None)?;
                return Some(true);
            }
            W::Br(i) => {
                let t = self.code.branches[i as usize];
                self.edge(pc, t.pc as usize, Some(t))?;
                return Some(true);
            }
            W::If(_) | W::JumpIf(_) | W::BrIf(_) => {
                let cond = self.pop();
                let taken = self.b.f.block();
                let fall = self.target(pc + 1, self.stack.clone())?;
                self.b.term(if matches!(ins, W::If(_)) {
                    Term::Branch(cond, fall, taken)
                } else {
                    Term::Branch(cond, taken, fall)
                });
                self.b.block = taken;
                match ins {
                    W::If(d) | W::JumpIf(d) => self.edge(pc, d as usize, None)?,
                    W::BrIf(i) => {
                        let t = self.code.branches[i as usize];
                        self.edge(pc, t.pc as usize, Some(t))?;
                    }
                    _ => unreachable!(),
                }
                return Some(true);
            }
            W::BrOnNull(i) | W::BrOnNonNull(i) => {
                let reference = self.stack.pop()?;
                let null = self.b.int(-1);
                let on_null = matches!(ins, W::BrOnNull(_));
                let cond = self.b.cmp(if on_null { Cond::Eq } else { Cond::Ne }, false, reference.1, null);
                // Only the non-null edge keeps the reference, in its original operand slot.
                let mut fall = self.stack.clone();
                if on_null {
                    fall.push(reference);
                } else {
                    self.stack.push(reference);
                }
                let fall = self.target(pc + 1, fall)?;
                let taken = self.b.f.block();
                self.b.branch_into(cond, taken, fall);
                let t = self.code.branches[i as usize];
                self.edge(pc, t.pc as usize, Some(t))?;
                return Some(true);
            }
            W::BrTableIdx(i) => {
                let index = self.pop();
                let table = &self.code.br_tables[i as usize];
                let (default, arms) = table.split_last()?;
                for (n, &t) in arms.iter().enumerate() {
                    let is = self.b.cmp_const(Cond::Eq, false, index, n as i64);
                    let (yes, no) = (self.b.f.block(), self.b.f.block());
                    self.b.branch_into(is, yes, no);
                    self.edge(pc, t.pc as usize, Some(t))?;
                    self.b.block = no;
                }
                self.edge(pc, default.pc as usize, Some(*default))?;
                return Some(true);
            }
            W::Return => {
                self.flush();
                let ret = if self.fast {
                    match self.stack.last().copied() {
                        Some((t, v)) => self.b.as_bits(t, v),
                        None => self.b.int(0),
                    }
                } else {
                    self.b.spill_args(&self.stack);
                    self.b.int(0)
                };
                self.b.term(Term::Ret1(ret));
                return Some(true);
            }
            W::Call(_) | W::Indirect(..) | W::CallRef(_) | W::TailCall(_) | W::TailIndirect(..) | W::TailCallRef(_) => {
                return self.call(pc, ins);
            }
            W::Drop => {
                self.pop();
            }
            W::Select => {
                let c = self.pop();
                let y = self.pop();
                let (t, x) = self.stack.pop()?;
                let r = self.b.reg(class(t));
                if t == V128 {
                    let (yes, no, done) = (self.b.f.block(), self.b.f.block(), self.b.f.block());
                    self.b.branch_into(c, yes, no);
                    self.b.emit(Inst::Mov(r, x));
                    self.b.term(Term::Jump(done));
                    self.b.block = no;
                    self.b.emit(Inst::Mov(r, y));
                    self.b.term(Term::Jump(done));
                    self.b.block = done;
                } else {
                    self.b.emit(Inst::Sel(r, c, x, y));
                }
                self.push(t, r);
            }
            W::LocalGet(i) | W::LocalRef(0x20, i) | W::LocalVector(0x20, i) => {
                // A later local.set must not change an outstanding operand.
                let ty = self.code.local_types[i as usize];
                let value = self.b.reg(class(ty));
                self.b.emit(Inst::Mov(value, self.locals[i as usize]));
                self.push(ty, value)
            }
            W::LocalSet(i) | W::LocalRef(0x21, i) | W::LocalVector(0x21, i) => {
                let v = self.pop();
                self.b.emit(Inst::Mov(self.locals[i as usize], v));
            }
            W::LocalTee(i) | W::LocalRef(0x22, i) | W::LocalVector(0x22, i) => {
                self.b.emit(Inst::Mov(self.locals[i as usize], self.stack.last()?.1));
            }
            W::ConstI32(n) => {
                let v = self.b.int(n as u32 as i64);
                self.push(WI32, v);
            }
            W::ConstI64Idx(i) => {
                let v = self.b.int(self.code.consts_u64[i as usize] as i64);
                self.push(WI64, v);
            }
            W::ConstF32(_) | W::ConstF64Idx(_) => {
                let (t, bits) = match ins {
                    W::ConstF32(n) => (F32, n as u64),
                    W::ConstF64Idx(i) => (F64, self.code.consts_u64[i as usize]),
                    _ => unreachable!(),
                };
                let v = self.b.reg(class(t));
                self.b.emit(Inst::Fconst(v, bits, t == F64));
                self.push(t, v);
            }
            W::ConstV128Idx(i) => {
                let bytes = &self.code.consts_v128[i as usize];
                let v = self.b.reg(Cls::V128);
                let first = u32::from_le_bytes(bytes[..4].try_into().unwrap());
                if bytes.chunks_exact(4).all(|word| word == &bytes[..4]) {
                    self.b.emit(Inst::VConst(v, first));
                } else {
                    // The JIT module owns the immutable, boxed constant pool for the code's lifetime.
                    let ptr = self.b.int(bytes.as_ptr() as usize as i64);
                    self.b.emit(Inst::VLoad(v, ptr, 0));
                }
                self.push(V128, v);
            }
            W::RefNull(t) => {
                let v = self.b.int(-1);
                self.push(t, v);
            }
            W::Gc(28, ..) => {
                let bits = self.pop();
                let value = self.b.op_const(IOp::Or, U64, bits, i64::from(ir::I31_TAG));
                self.push(ExternRef, value);
            }
            W::Gc(op @ (29 | 30), ..) => {
                let value = self.pop();
                let valid = self.b.cmp_const(Cond::Ne, false, value, -1);
                self.guard(valid, TrapKind::NullI31);
                let one = self.b.int(1);
                let bits = self.b.op(IOp::Shl, U32, value, one);
                let t = if op == 29 { I32 } else { U32 };
                let bits = self.b.cast(Conv::IntToInt(t), Cls::I, bits);
                let result = self.b.op(IOp::Shr, t, bits, one);
                let result = self.b.cast(Conv::IntToInt(U32), Cls::I, result);
                self.push(WI32, result);
            }
            W::RefEq => {
                let (a, b) = self.pop_pair();
                let r = self.b.cmp(Cond::Eq, false, a, b);
                self.push(WI32, r);
            }
            W::IsNull => {
                let v = self.pop();
                let r = self.b.cmp_const(Cond::Eq, false, v, -1);
                self.push(WI32, r);
            }
            W::AsNonNull => {
                let null = self.b.int(-1);
                let valid = self.b.cmp(Cond::Ne, false, self.stack.last()?.1, null);
                self.guard(valid, TrapKind::NullReference);
            }
            W::RefFunc(i) => {
                let r = self.func_addr(i);
                self.push(FuncRef, r);
            }
            W::Global(op, i) if matches!(self.module.global_types()[i as usize].value, WI32 | WI64 | F32 | F64) => {
                let ty = self.module.global_types()[i as usize].value;
                if let Some(value) = self.module.constant_global(i as usize) {
                    let v = self.b.reg(class(ty));
                    use makepad_web_wasm::Val;
                    self.b.emit(match value {
                        Val::I32(x) => Inst::Iconst(v, x as u32 as i64),
                        Val::I64(x) => Inst::Iconst(v, x),
                        Val::F32(x) => Inst::Fconst(v, u64::from(x.to_bits()), false),
                        Val::F64(x) => Inst::Fconst(v, x.to_bits(), true),
                        _ => return None,
                    });
                    self.push(ty, v);
                } else {
                    let table = self.b.load(offset_of!(Ctx, globals_ptr), 8);
                    let ptr = self.b.read_word(table, i32::try_from(i.checked_mul(8)?).ok()?, WI64);
                    if op == 0x23 {
                        let v = self.b.read_word(ptr, 0, ty);
                        self.push(ty, v);
                    } else {
                        let v = self.pop();
                        let mem = match ty {
                            F32 => Mem::F32, F64 => Mem::F64,
                            _ => Mem::Int(if ty == WI32 { 4 } else { 8 }, false),
                        };
                        self.b.emit(Inst::Store(mem, ptr, 0, v));
                    }
                }
            }
            W::Memory(0x3f, 0) if !self.module.memory_is_shared(0) => {
                let len = self.memory?.1;
                let pages = self.b.op_const(IOp::Shr, U64, len, 16);
                self.push(self.module.memory_types()[0].addr, pages);
            }
            W::Memory(n @ 0x28..=0x3e, off) => self.memory(n, off),
            W::I32Load(off) => self.memory(0x28, off),
            W::I32Store(off) => self.memory(0x36, off),
            W::I32Load8U(off) => self.memory(0x2d, off),
            W::I32Store8(off) => self.memory(0x3a, off),
            W::I32Add => self.numeric(0x6a, pc)?,
            W::I32Sub => self.numeric(0x6b, pc)?,
            W::I32Mul => self.numeric(0x6c, pc)?,
            W::I32Shl => self.numeric(0x74, pc)?,
            W::I32LtS => self.numeric(0x48, pc)?,
            W::I32GeS => self.numeric(0x4e, pc)?,
            W::I32Eqz => self.numeric(0x45, pc)?,
            W::Numeric(n) => self.numeric(n, pc)?,
            W::Bulk(n @ 0..=7, ..) => self.trunc_int(n, true),
            // The validator uses MemoryAt for every shared SIMD access, even
            // for memory zero. Never lower these to plain native loads/stores.
            W::SimdImm(op, _) if matches!(op.form, ir::SimdForm::MemoryAt | ir::SimdForm::Memory64) => {
                self.shared_op(pc, ins)?;
            }
            W::SimdImm(op, imm) if matches!(op.opcode, 0 | 11) => {
                let value = (op.opcode == 11).then(|| self.pop());
                let addr = self.address(imm, 16);
                if let Some(v) = value {
                    self.b.emit(Inst::VStore(addr, 0, v));
                } else {
                    let v = self.b.reg(Cls::V128);
                    self.b.emit(Inst::VLoad(v, addr, 0));
                    self.push(V128, v);
                }
            }
            W::SimdImm(op, imm) if self.vector(op, imm) => {}
            _ => self.shared_op(pc, ins)?,
        }
        Some(false)
    }
    fn func_addr(&mut self, index: u32) -> VReg {
        let table = self.b.load(offset_of!(Ctx, inst_func_addrs), 8);
        let slot = self.b.op_const(IOp::Add, U64, table, i64::from(index) * 8);
        let addr = self.b.reg(Cls::I);
        self.b.emit(Inst::Load(Mem::Int(8, false), addr, slot, 0));
        addr
    }
    fn address(&mut self, off: u32, width: u8) -> VReg {
        let idx = self.pop();
        let idx = self.b.cast(Conv::IntToInt(U32), Cls::I, idx);
        // A zero-extended address, u32 offset and access width always fit
        // in u64, including a zero-length memory and the last byte of 4 GiB.
        let (base, len) = self.memory.unwrap();
        let end = self.b.op_const(IOp::Add, U64, idx, i64::from(off) + i64::from(width));
        // Derive the speculative index independently of the branch condition.
        // Both lengths fit in i64, so the high bit signals unsigned underflow.
        let remaining = self.b.op(IOp::Sub, U64, len, end);
        let oob = self.b.op_const(IOp::Shr, U64, remaining, 63);
        let mask = self.b.op_const(IOp::Sub, U64, oob, 1);
        let index = self.b.op_const(IOp::Add, U64, idx, i64::from(off));
        let safe = self.b.op(IOp::And, U64, index, mask);
        let fits = self.b.cmp(Cond::Le, false, end, len);
        self.guard(fits, TrapKind::MemoryOutOfBounds);
        self.b.op(IOp::Add, U64, base, safe)
    }
    fn memory(&mut self, n: u8, off: u32) {
        let (ty, log) = ir::memory_type(n);
        let width = 1u8 << log;
        let mem = match ty {
            F32 => Mem::F32,
            F64 => Mem::F64,
            _ => Mem::Int(width, matches!(n, 0x2c | 0x2e | 0x30 | 0x32 | 0x34)),
        };
        let value = (n >= 0x36).then(|| self.pop());
        let addr = self.address(off, width);
        if let Some(v) = value {
            self.b.emit(Inst::Store(mem, addr, 0, v));
        } else {
            let r = self.b.reg(class(ty));
            self.b.emit(Inst::Load(mem, r, addr, 0));
            let r = if ty == WI32 { self.b.cast(Conv::IntToInt(U32), Cls::I, r) } else { r };
            self.push(ty, r);
        }
    }
    fn trunc_int(&mut self, n: u8, saturating: bool) {
        let x = self.pop();
        let double = n & 2 != 0;
        let to = IntTy { bits: if n < 4 { 32 } else { 64 }, signed: n & 1 == 0 };
        if !saturating {
            let ordered = self.b.reg(Cls::I);
            self.b.emit(Inst::FCmp(Cond::Eq, double, ordered, x, x));
            self.guard(ordered, TrapKind::InvalidConversionToInt);
            let upper = 2f64.powi(i32::from(to.bits) - i32::from(to.signed));
            // Fractions down to (but excluding) MIN - 1 truncate to MIN. Only f64 -> i32
            // represents these among signed conversions, and -1 < x < 0 is valid unsigned.
            let (cmp, lower) = if !to.signed {
                (Cond::Gt, -1.0)
            } else if double && to == I32 {
                (Cond::Gt, -upper - 1.0)
            } else {
                (Cond::Ge, -upper)
            };
            for (cond, bound) in [(cmp, lower), (Cond::Lt, upper)] {
                let bits = if double { bound.to_bits() } else { u64::from((bound as f32).to_bits()) };
                let value = self.b.reg(if double { Cls::F64 } else { Cls::F32 });
                self.b.emit(Inst::Fconst(value, bits, double));
                let valid = self.b.reg(Cls::I);
                self.b.emit(Inst::FCmp(cond, double, valid, x, value));
                self.guard(valid, TrapKind::IntOverflow);
            }
        }
        let r = self.b.cast(Conv::FToInt(double, to), Cls::I, x);
        if to.bits == 32 {
            let r = self.b.cast(Conv::IntToInt(U32), Cls::I, r);
            self.push(WI32, r);
        } else {
            self.push(WI64, r);
        }
    }
    fn numeric(&mut self, op: u8, _pc: usize) -> Option<()> {
        let (t, ret, binary) = ir::numeric_type(op);
        if matches!(op, 0xa8..=0xab | 0xae..=0xb1) {
            self.trunc_int(if op < 0xae { op - 0xa8 } else { op - 0xae + 4 }, false);
            return Some(());
        }
        #[cfg(target_arch = "x86_64")]
        if matches!(op, 0x8d..=0x90 | 0x9b..=0x9e) && !std::is_x86_feature_detected!("sse4.1") {
            return self.shared_op(_pc, W::Numeric(op));
        }
        let y = self.pop();
        let x = if binary { self.pop() } else { y };
        let wide = t == WI64 || t == F64;
        let ui = if wide { U64 } else { U32 };
        let si = if wide { I64 } else { I32 };
        let r = match op {
            0x45 | 0x50 => {
                let z = self.b.int(0);
                self.b.cmp(Cond::Eq, false, y, z)
            }
            0x46..=0x4f | 0x51..=0x5a => {
                let k = op - if wide { 0x51 } else { 0x46 };
                let signed = matches!(k, 2 | 4 | 6 | 8);
                let (x, y) = if signed && !wide {
                    (self.b.cast(Conv::IntToInt(I32), Cls::I, x), self.b.cast(Conv::IntToInt(I32), Cls::I, y))
                } else {
                    (x, y)
                };
                self.b.cmp(
                    [
                        Cond::Eq,
                        Cond::Ne,
                        Cond::Lt,
                        Cond::Lt,
                        Cond::Gt,
                        Cond::Gt,
                        Cond::Le,
                        Cond::Le,
                        Cond::Ge,
                        Cond::Ge,
                    ][k as usize],
                    signed,
                    x,
                    y,
                )
            }
            0x5b..=0x66 => {
                let r = self.b.reg(Cls::I);
                let k = (op - 0x5b) % 6;
                self.b.emit(Inst::FCmp(
                    [Cond::Eq, Cond::Ne, Cond::Lt, Cond::Gt, Cond::Le, Cond::Ge][k as usize],
                    wide,
                    r,
                    x,
                    y,
                ));
                r
            }
            0x67..=0x69 | 0x79..=0x7b => {
                let k = op - if wide { 0x79 } else { 0x67 };
                let y = if k == 1 && !wide {
                    let mask = self.b.int(1i64 << 32);
                    self.b.op(IOp::Or, U64, y, mask)
                } else {
                    y
                };
                let r = self.b.reg(Cls::I);
                self.b.emit(Inst::IBit([BitOp::Clz, BitOp::Ctz, BitOp::Popcnt][k as usize], r, y));
                if k == 0 && !wide {
                    let n = self.b.int(32);
                    self.b.op(IOp::Sub, U32, r, n)
                } else {
                    r
                }
            }
            0x6a..=0x78 | 0x7c..=0x8a => {
                let k = op - if wide { 0x7c } else { 0x6a };
                let y = if matches!(k, 3..=6) {
                    self.guard(y, TrapKind::IntDivideByZero);
                    if k == 3 || k == 5 {
                        let min = self.b.int(if wide { i64::MIN } else { i64::from(1u32 << 31) });
                        let neg = self.b.int(if wide { -1 } else { i64::from(u32::MAX) });
                        let xm = self.b.cmp(Cond::Eq, false, x, min);
                        let yn = self.b.cmp(Cond::Eq, false, y, neg);
                        let both = self.b.op(IOp::And, U64, xm, yn);
                        if k == 3 {
                            let ok = self.b.cmp_const(Cond::Eq, false, both, 0);
                            self.guard(ok, TrapKind::IntOverflow);
                            y
                        } else {
                            let one = self.b.int(1);
                            let safe = self.b.reg(Cls::I);
                            self.b.emit(Inst::Sel(safe, both, one, y));
                            safe
                        }
                    } else {
                        y
                    }
                } else if k >= 10 {
                    let mask = self.b.int(if wide { 63 } else { 31 });
                    self.b.op(IOp::And, U64, y, mask)
                } else {
                    y
                };
                let y = if k == 14 {
                    let z = self.b.int(0);
                    self.b.op(IOp::Sub, ui, z, y)
                } else {
                    y
                };
                let cmd = [
                    IOp::Add,
                    IOp::Sub,
                    IOp::Mul,
                    IOp::Div,
                    IOp::Div,
                    IOp::Rem,
                    IOp::Rem,
                    IOp::And,
                    IOp::Or,
                    IOp::Xor,
                    IOp::Shl,
                    IOp::Shr,
                    IOp::Shr,
                    IOp::Rotl,
                    IOp::Rotl,
                ][k as usize];
                let signed = matches!(k, 3 | 5 | 11);
                let x = if signed && !wide { self.b.cast(Conv::IntToInt(I32), Cls::I, x) } else { x };
                let y = if matches!(k, 3 | 5) && !wide { self.b.cast(Conv::IntToInt(I32), Cls::I, y) } else { y };
                self.b.op(cmd, if signed { si } else { ui }, x, y)
            }
            0x8b..=0x95 | 0x99..=0xa3 => {
                let k = op - if wide { 0x99 } else { 0x8b };
                let r = self.b.reg(class(t));
                if k <= 6 {
                    self.b.emit(Inst::FUnary(
                        [FUn::Abs, FUn::Neg, FUn::Ceil, FUn::Floor, FUn::Trunc, FUn::RoundEven, FUn::Sqrt][k as usize],
                        wide,
                        r,
                        y,
                    ));
                } else {
                    self.b.emit(Inst::FBin([FOp::Add, FOp::Sub, FOp::Mul, FOp::Div][(k - 7) as usize], wide, r, x, y));
                }
                r
            }
            0x96 | 0x97 | 0xa4 | 0xa5 => {
                // MinLt/MaxGt pick the second operand for equal or unordered inputs. Both
                // orders agree except for zero signs (combine the bits) and NaNs (canonical).
                let min = op & 1 == 0;
                let f = if min { FOp::MinLt } else { FOp::MaxGt };
                let (a, b) = (self.b.reg(class(t)), self.b.reg(class(t)));
                self.b.emit(Inst::FBin(f, wide, a, x, y));
                self.b.emit(Inst::FBin(f, wide, b, y, x));
                let ordered = self.b.reg(Cls::I);
                self.b.emit(Inst::FCmp(Cond::Eq, wide, ordered, a, b));
                let (a, b) = (self.b.as_bits(t, a), self.b.as_bits(t, b));
                let bits = self.b.op(if min { IOp::Or } else { IOp::And }, ui, a, b);
                let nan = self.b.int(if wide { f64::NAN.to_bits() as i64 } else { i64::from(f32::NAN.to_bits()) });
                let r = self.b.reg(Cls::I);
                self.b.emit(Inst::Sel(r, ordered, bits, nan));
                self.b.from_bits(t, r)
            }
            0x98 | 0xa6 => {
                let (a, b) = (self.b.as_bits(t, x), self.b.as_bits(t, y));
                let sign = self.b.int(if wide { i64::MIN } else { 1 << 31 });
                let diff = self.b.op(IOp::Xor, ui, a, b);
                let flip = self.b.op(IOp::And, ui, diff, sign);
                let bits = self.b.op(IOp::Xor, ui, a, flip);
                self.b.from_bits(t, bits)
            }
            0xa7 | 0xad => self.b.cast(Conv::IntToInt(U32), Cls::I, y),
            0xac => self.b.cast(Conv::IntToInt(I32), Cls::I, y),
            0xb2..=0xb5 | 0xb7..=0xba => {
                let i = op - if ret == F32 { 0xb2 } else { 0xb7 };
                let from = [I32, U32, I64, U64][i as usize];
                let y = if from == I32 { self.b.cast(Conv::IntToInt(I32), Cls::I, y) } else { y };
                self.b.cast(Conv::IntToF(from, ret == F64), class(ret), y)
            }
            0xb6 => self.b.cast(Conv::F64ToF32, Cls::F32, y),
            0xbb => self.b.cast(Conv::F32ToF64, Cls::F64, y),
            0xbc | 0xbd => self.b.as_bits(t, y),
            0xbe | 0xbf => self.b.from_bits(ret, y),
            0xc0..=0xc4 => self.b.cast(
                Conv::IntToInt(IntTy { bits: [8, 16, 8, 16, 32][(op - 0xc0) as usize], signed: true }),
                Cls::I,
                y,
            ),
            _ => return None,
        };
        let r = if ret == WI32 && !matches!(op, 0x45..=0x66) {
            self.b.cast(Conv::IntToInt(U32), Cls::I, r)
        } else { r };
        self.push(ret, r);
        Some(())
    }
    fn vx(&mut self, op: VX, a: VReg, b: VReg) -> VReg {
        let d = self.b.reg(if op.scalar_result() { Cls::I } else { Cls::V128 });
        self.b.emit(Inst::VX(op, d, a, b));
        d
    }
    fn canonical_lanes(&mut self, dst: VReg, value: VReg, w: VW, ordered: VReg) {
        let nan = self.b.reg(Cls::V128);
        if w == VW::S {
            self.b.emit(Inst::VConst(nan, f32::NAN.to_bits()));
        } else {
            let bits = self.b.int(f64::NAN.to_bits() as i64);
            self.b.emit(Inst::VX(VX::Splat(w), nan, bits, bits));
        }
        self.b.emit(Inst::VSel(dst, ordered, value, nan));
    }
    fn vector(&mut self, op: ir::SimdOp, imm: u32) -> bool {
        #[cfg(target_arch = "x86_64")]
        if !(std::is_x86_feature_detected!("ssse3")
            && std::is_x86_feature_detected!("sse4.1")
            && std::is_x86_feature_detected!("sse4.2"))
        {
            return false;
        }
        let n = op.opcode;
        let widths = [VW::B, VW::H, VW::S, VW::D];
        let width = widths[(n.saturating_sub(0x60) as usize / 32).min(3)];
        let dst = self.b.reg(Cls::V128);
        match n {
            1..=10 | 0x54..=0x5d => {
                let log = ir::alignment(n).unwrap();
                let w = widths[log as usize];
                let bytes = 1u8 << log;
                let lane = (0x54..=0x5b).contains(&n).then(|| self.pop());
                let addr = self.address(imm, bytes);
                let mem = Mem::Int(bytes, false);
                if let Some(v) = lane.filter(|_| n >= 0x58) {
                    let bits = self.vx(VX::Extract(w, op.lane), v, v);
                    self.b.emit(Inst::Store(mem, addr, 0, bits));
                    return true;
                }
                let bits = self.b.reg(Cls::I);
                self.b.emit(Inst::Load(mem, bits, addr, 0));
                if let Some(v) = lane {
                    self.b.emit(Inst::VX(VX::Insert(w, op.lane), dst, v, bits));
                } else if n <= 6 {
                    let src = widths[((n - 1) / 2) as usize];
                    let extend = if n & 1 == 1 { VX::WidenLoS(src) } else { VX::WidenLoU(src) };
                    let lo = self.vx(VX::FromLo64, bits, bits);
                    self.b.emit(Inst::VX(extend, dst, lo, lo));
                } else {
                    let cmd = if n <= 10 { VX::Splat(w) } else { VX::FromLo64 };
                    self.b.emit(Inst::VX(cmd, dst, bits, bits));
                }
            }
            13 => {
                let (x, y) = self.pop_pair();
                let mask = self.code.consts_v128[imm as usize];
                // Interleaving either half is a single zip/unpack, without a mask load.
                let zip = widths.into_iter().find(|w| {
                    let size = (w.bits() / 8) as u8;
                    matches!(mask[0], 0 | 8) && (0..16u8).all(|i| {
                        let lane = i / size;
                        mask[i as usize] == mask[0] + (lane % 2) * 16 + (lane / 2) * size + i % size
                    })
                });
                if let Some(w) = zip {
                    let cmd = if mask[0] == 0 { VX::ZipLo(w) } else { VX::ZipHi(w) };
                    self.b.emit(Inst::VX(cmd, dst, x, y));
                } else {
                    let mask = self.b.f.ops.new_shuffle(mask);
                    self.b.emit(Inst::VShuffle(dst, x, y, mask));
                }
            }
            0x105..=0x108 => {
                #[cfg(target_arch = "x86_64")]
                if !options().cpu.fma {
                    return false;
                }
                let c = self.pop();
                let (a, b) = self.pop_pair();
                let w = if n < 0x107 { VW::S } else { VW::D };
                let result = self.b.reg(Cls::V128);
                self.b.emit(Inst::VFma(n & 1 == 0, false, true, w == VW::D, result, a, b, c));
                let ordered = self.vx(VX::FCmp(Cond::Eq, w), result, result);
                self.canonical_lanes(dst, result, w, ordered);
            }
            0x63 | 0x83 | 0xa3 | 0xc3 => {
                let v = self.pop();
                let zero = self.b.reg(Cls::V128);
                self.b.emit(Inst::VConst(zero, 0));
                let zeros = self.vx(VX::CmpEq(width), v, zero);
                let any = self.b.reg(Cls::I);
                self.b.emit(Inst::VAny(any, zeros));
                let all = self.b.cmp_const(Cond::Eq, false, any, 0);
                self.push(WI32, all);
                return true;
            }
            0x64 | 0x84 | 0xa4 | 0xc4 => {
                let v = self.pop();
                let mask = self.vx(VX::MoveMask(width), v, v);
                self.push(WI32, mask);
                return true;
            }
            0x7c | 0x7e => {
                let x = self.pop();
                let ones = self.b.reg(Cls::V128);
                // Signed pairwise extension-add. A pair of signed bytes never saturates i16.
                let (bits, cmd) = if n == 0x7c { (0x01010101, VX::MaddUbs) } else { (0x00010001, VX::MaddH) };
                self.b.emit(Inst::VConst(ones, bits));
                self.b.emit(Inst::VX(cmd, dst, ones, x));
            }
            0x87..=0x8a | 0xa7..=0xaa | 0xc7..=0xca | 0x9c..=0x9f | 0xbc..=0xbf => {
                let src = widths[((n - 0x80) / 32) as usize];
                let mul = n & 31 >= 28;
                let k = if mul { n & 3 } else { (n & 31) - 7 };
                let extend = [VX::WidenLoS(src), VX::WidenHiS(src), VX::WidenLoU(src), VX::WidenHiU(src)][k as usize];
                let y = self.pop();
                if mul {
                    let x = self.pop();
                    let a = self.vx(extend, x, x);
                    let b = self.vx(extend, y, y);
                    self.b.emit(Inst::VX(VX::MulLo(width), dst, a, b));
                } else {
                    self.b.emit(Inst::VX(extend, dst, y, y));
                }
            }
            0x5e | 0x5f | 0x67..=0x6a | 0x74 | 0x75 | 0x7a | 0x94 => {
                let x = self.pop();
                let w = if matches!(n, 0x5e | 0x67..=0x6a) { VW::S } else { VW::D };
                let result = match n {
                    0x5e => {
                        let zero = self.b.reg(Cls::V128);
                        self.b.emit(Inst::VConst(zero, 0));
                        self.vx(VX::FCvtNarrow, x, zero)
                    }
                    0x5f => self.vx(VX::FCvtLo, x, x),
                    _ => {
                        let round = match n {
                            0x67 | 0x74 => RoundTo::Ceil,
                            0x68 | 0x75 => RoundTo::Floor,
                            0x69 | 0x7a => RoundTo::Trunc,
                            _ => RoundTo::Even,
                        };
                        self.vx(VX::FRound(w, round), x, x)
                    }
                };
                let ordered = self.vx(VX::FCmp(Cond::Eq, w), result, result);
                self.canonical_lanes(dst, result, w, ordered);
            }
            0xe8..=0xeb | 0xf4..=0xf7 => {
                let w = if n < 0xf4 { VW::S } else { VW::D };
                let (x, y) = self.pop_pair();
                let min = n & 1 == 0;
                let cmd = if min { VX::FMinLt(w) } else { VX::FMaxGt(w) };
                if n & 2 != 0 {
                    // pmin and pmax retain x on a tie or unordered comparison.
                    self.b.emit(Inst::VX(cmd, dst, y, x));
                } else {
                    let a = self.vx(cmd, x, y);
                    let b = self.vx(cmd, y, x);
                    let ordered = self.vx(VX::FCmp(Cond::Eq, w), a, b);
                    let bits = self.vx(if min { VX::Or } else { VX::And }, a, b);
                    self.canonical_lanes(dst, bits, w, ordered);
                }
            }
            0x4d => {
                let x = self.pop();
                let ones = self.b.reg(Cls::V128);
                self.b.emit(Inst::VConst(ones, u32::MAX));
                self.b.emit(Inst::VX(VX::Xor, dst, x, ones));
            }
            0x52 => {
                let mask = self.pop();
                let (x, y) = self.pop_pair();
                self.b.emit(Inst::VSel(dst, mask, x, y));
            }
            0x53 => {
                let x = self.pop();
                let r = self.b.reg(Cls::I);
                self.b.emit(Inst::VAny(r, x));
                self.push(WI32, r);
                return true;
            }
            14 => {
                let (x, indices) = self.pop_pair();
                let limit = self.b.reg(Cls::V128);
                self.b.emit(Inst::VConst(limit, 0x0f0f0f0f));
                let mask = self.b.reg(Cls::V128);
                self.b.emit(Inst::VX(VX::UCmp(Cond::Gt, VW::B), mask, indices, limit));
                let normalized = self.b.reg(Cls::V128);
                self.b.emit(Inst::VX(VX::Or, normalized, indices, mask));
                self.b.emit(Inst::VX(VX::ByteShuffle, dst, x, normalized));
            }
            15..=20 => {
                let (t, v) = self.stack.pop().unwrap();
                let bits = self.b.as_bits(t, v);
                let w = [VW::B, VW::H, VW::S, VW::D, VW::S, VW::D][(n - 15) as usize];
                self.b.emit(Inst::VX(VX::Splat(w), dst, bits, bits));
            }
            21..=34 => {
                let w = match ir::lane_count(n).unwrap() {
                    16 => VW::B,
                    8 => VW::H,
                    4 => VW::S,
                    _ => VW::D,
                };
                if matches!(n, 23 | 26 | 28 | 30 | 32 | 34) {
                    let (t, v) = self.stack.pop().unwrap();
                    let x = self.pop();
                    let b = self.b.as_bits(t, v);
                    self.b.emit(Inst::VX(VX::Insert(w, op.lane), dst, x, b));
                } else {
                    let x = self.pop();
                    let r = self.b.reg(Cls::I);
                    self.b.emit(Inst::VX(VX::Extract(w, op.lane), r, x, x));
                    let t = ir::signature(n).unwrap().1[0];
                    let r = if matches!(n, 21 | 24) {
                        let s = self.b.cast(Conv::IntToInt(IntTy { bits: w.bits() as u8, signed: true }), Cls::I, r);
                        self.b.cast(Conv::IntToInt(U32), Cls::I, s)
                    } else {
                        self.b.from_bits(t, r)
                    };
                    self.push(t, r);
                    return true;
                }
            }
            0x6b..=0x6d | 0x8b..=0x8d | 0xab..=0xad | 0xcb..=0xcd => {
                if let Some(&Inst::Iconst(r, k)) = self.b.f.blocks.insts(self.b.block as usize).last() {
                    if self.stack.last().unwrap().1 == r {
                        let k = k as u8 & (width.bits() as u8 - 1);
                        let cmd = match n & 15 {
                            11 => VX::ShlI(width, k),
                            12 => VX::ShrSI(width, k),
                            _ => VX::ShrUI(width, k),
                        };
                        self.pop();
                        let x = self.pop();
                        self.b.emit(Inst::VX(cmd, dst, x, x));
                        self.push(V128, dst);
                        return true;
                    }
                }
                let shift = match n & 15 {
                    11 => VX::ShlV(width),
                    12 => VX::ShrSV(width),
                    _ => VX::ShrUV(width),
                };
                #[cfg(target_arch = "x86_64")]
                if !relax_backend::x64::vx_native(options(), shift) {
                    return false;
                }
                let (x, k) = self.pop_pair();
                let k = self.b.op_const(IOp::And, U64, k, i64::from(width.bits() - 1));
                let ks = self.b.reg(Cls::V128);
                self.b.emit(Inst::VX(VX::Splat(width), ks, k, k));
                self.b.emit(Inst::VX(shift, dst, x, ks));
            }
            _ => {
                let cmd = match n {
                    0xba => VX::MaddH,
                    0x4e => VX::And,
                    0x4f => VX::AndNot,
                    0x50 => VX::Or,
                    0x51 => VX::Xor,
                    0x6e | 0x8e | 0xae | 0xce => VX::Add(width),
                    0x6f | 0x8f => VX::AddSatS(width),
                    0x70 | 0x90 => VX::AddSatU(width),
                    0x71 | 0x91 | 0xb1 | 0xd1 => VX::Sub(width),
                    0x72 | 0x92 => VX::SubSatS(width),
                    0x73 | 0x93 => VX::SubSatU(width),
                    0x7b | 0x9b => VX::AvgU(width),
                    0x65 => VX::PackSsH,
                    0x66 => VX::PackUsH,
                    0x85 => VX::PackSsS,
                    0x86 => VX::PackUsS,
                    0x7d => VX::PairAddLongU(VW::B),
                    0x7f => VX::PairAddLongU(VW::H),
                    0xf8 => VX::FToI(VW::S),
                    0xfa => VX::IToF(VW::S),
                    0x95 | 0xb5 => VX::MulLo(width),
                    0x60 | 0x80 | 0xa0 | 0xc0 => VX::Abs(width),
                    0x61 | 0x81 | 0xa1 | 0xc1 => VX::Neg(width),
                    0x76 | 0x96 | 0xb6 => VX::MinS(width),
                    0x77 | 0x97 | 0xb7 => VX::MinU(width),
                    0x78 | 0x98 | 0xb8 => VX::MaxS(width),
                    0x79 | 0x99 | 0xb9 => VX::MaxU(width),
                    0x23..=0x40 | 0xd6..=0xdb => {
                        let (w, k) = if n >= 0xd6 {
                            (VW::D, [0, 1, 2, 4, 6, 8][(n - 0xd6) as usize])
                        } else {
                            ([VW::B, VW::H, VW::S][((n - 0x23) / 10) as usize], (n - 0x23) % 10)
                        };
                        let cmp = [
                            Cond::Eq,
                            Cond::Ne,
                            Cond::Lt,
                            Cond::Lt,
                            Cond::Gt,
                            Cond::Gt,
                            Cond::Le,
                            Cond::Le,
                            Cond::Ge,
                            Cond::Ge,
                        ][k as usize];
                        if k > 2 && k % 2 == 1 {
                            VX::UCmp(cmp, w)
                        } else {
                            VX::ICmp(cmp, w)
                        }
                    }
                    0x41..=0x4c => VX::FCmp(
                        [Cond::Eq, Cond::Ne, Cond::Lt, Cond::Gt, Cond::Le, Cond::Ge][((n - 0x41) % 6) as usize],
                        if n < 0x47 { VW::S } else { VW::D },
                    ),
                    0xe0 | 0xec => VX::FAbs(if n == 0xe0 { VW::S } else { VW::D }),
                    0xe1 | 0xed => VX::FNeg(if n == 0xe1 { VW::S } else { VW::D }),
                    0xe3 | 0xef => VX::FSqrt(if n == 0xe3 { VW::S } else { VW::D }, NanBits::Host),
                    0xe4..=0xe7 | 0xf0..=0xf3 => {
                        let w = if n < 0xf0 { VW::S } else { VW::D };
                        match n % 4 {
                            0 => VX::FAdd(w, NanBits::Host),
                            1 => VX::FSub(w, NanBits::Host),
                            2 => VX::FMul(w, NanBits::Host),
                            _ => VX::FDiv(w, NanBits::Host),
                        }
                    }
                    _ => return false,
                };
                let y = self.pop();
                let x = if ir::signature(n).unwrap().0.len() == 2 { self.pop() } else { y };
                self.b.emit(Inst::VX(cmd, dst, x, y));
            }
        }
        self.push(V128, dst);
        true
    }
    fn call(&mut self, pc: usize, ins: W) -> Option<bool> {
        let (index, table, indirect, tail) = match ins {
            W::Call(i) => (i, 0, false, false),
            W::TailCall(i) => (i, 0, false, true),
            W::Indirect(i, t) => (i, i64::from(t), true, false),
            W::TailIndirect(i, t) => (i, i64::from(t), true, true),
            W::CallRef(i) => (i, runtime::REF_CALL, true, false),
            W::TailCallRef(i) => (i, runtime::REF_CALL, true, true),
            _ => unreachable!(),
        };
        let ty = if indirect { self.module.signature(index)? } else { self.module.func_type(index)? };
        let elem = indirect.then(|| self.pop());
        let args = self.stack.split_off(self.stack.len().checked_sub(ty.params.len())?);
        let live = self.code.local_types.len() + self.stack.len();
        if tail {
            if !indirect && index as usize == self.module.imported_funcs() + self.idx {
                self.fuel(true);
                // Operand registers are disjoint from all locals, including the parameters.
                for (i, &(_, v)) in args.iter().enumerate() {
                    self.b.emit(Inst::Mov(self.locals[i], v));
                }
                self.b.term(Term::Jump(self.init));
            } else {
                self.b.spill_args(&args);
                if let Some(elem) = elem {
                    let sig = self.b.int(i64::from(index));
                    let t = self.b.int(table);
                    self.b.host(Helper::ResolveTail, vec![self.b.ctx, sig, t, elem]);
                } else {
                    let addr = self.func_addr(index);
                    self.b.store(offset_of!(Ctx, tail_addr), 8, addr);
                    let s = self.b.int(i64::from(runtime::TAIL));
                    self.b.store(offset_of!(Ctx, status), 4, s);
                }
                self.b.term(Term::Jump(self.propagate));
            }
            return Some(true);
        }
        if !indirect { self.fuel(true); }
        self.flush();
        let slow = self.b.f.block();
        let join = self.b.f.block();
        let status = self.b.reg(Cls::I);
        let ret = self.b.reg(Cls::I);
        let defined = (index as usize).checked_sub(self.module.imported_funcs());
        let fast = !self.baseline && fast_abi(ty) && (indirect || defined.is_some());
        if fast {
            let (slot, cost) = if let Some(elem) = elem {
                // A cached target is scoped to the current native activation.
                // All table mutations and instance changes invalidate it.
                let which = self.b.op_const(IOp::And, U64, elem, (runtime::CACHE_LEN - 1) as i64);
                let off = self.b.op_const(IOp::Mul, U64, which, size_of::<IndirectEntry>() as i64);
                let base = self.b.op(IOp::Add, U64, self.b.ctx, off);
                let mut field = |at| self.b.read_word(base, (offset_of!(Ctx, indirect) + at) as i32, WI64);
                let bound = field(offset_of!(IndirectEntry, bound));
                let key = field(offset_of!(IndirectEntry, key));
                let cached = field(offset_of!(IndirectEntry, elem));
                let slot = field(offset_of!(IndirectEntry, slot));
                let cost = field(offset_of!(IndirectEntry, need));
                let want = self.b.int(((i64::from(index)) << 32) | i64::from(table as u32));
                let fits = self.b.cmp(Cond::Lt, false, elem, bound);
                let same = self.b.cmp(Cond::Eq, false, key, want);
                let hit = self.b.cmp(Cond::Eq, false, cached, elem);
                let valid = self.b.op(IOp::And, U64, fits, same);
                let valid = self.b.op(IOp::And, U64, valid, hit);
                let check = self.b.f.block();
                self.b.branch_into(valid, check, slow);
                (slot, cost)
            } else {
                let d = defined?;
                let body = &self.module.defined_funcs()[d];
                let table = self.b.load(offset_of!(Ctx, inst_funcs), 8);
                let slot = self.b.op_const(IOp::Add, U64, table, (d * size_of::<JitFuncSlot>()) as i64);
                (slot, self.b.int((body.local_types.len() + body.max_operands) as i64))
            };
            self.fast_call(slot, cost, &args, live, indirect, ret, status, slow);
            self.b.term(Term::Jump(join));
        } else {
            self.b.term(Term::Jump(slow));
        }
        self.b.block = slow;
        self.b.spill_args(&args);
        let i = self.b.int(i64::from(index));
        let h = self.b.int(live as i64);
        if let Some(elem) = elem {
            let t = self.b.int(table);
            self.b.host(Helper::Indirect, vec![self.b.ctx, i, t, elem, h]);
        } else {
            self.b.host(Helper::Call, vec![self.b.ctx, i, h]);
        }
        self.b.emit(Inst::Load(Mem::Int(4, false), status, self.b.ctx, offset_of!(Ctx, status) as i32));
        if fast && !ty.results.is_empty() {
            let io = self.b.load(offset_of!(Ctx, io_words), 8);
            let v = self.b.read_word(io, 0, WI64);
            self.b.emit(Inst::Mov(ret, v));
        }
        self.b.term(Term::Jump(join));
        self.b.block = join;
        self.reload(true);
        self.call_status(status, pc + 1, &ty.results);
        if fast {
            if let Some(&t) = ty.results.first() {
                let v = self.b.from_bits(t, ret);
                self.push(t, v);
            }
        } else {
            self.results(&ty.results);
        }
        self.leaders[pc + 1] = true;
        self.edge(pc, pc + 1, None)?;
        Some(true)
    }

    fn call_status(&mut self, status: VReg, next: usize, results: &[ValType]) {
        let (cold, ok, save) = (self.b.f.block(), self.b.f.block(), self.b.f.block());
        self.b.branch_into(status, cold, ok);
        let suspend = self.b.int(i64::from(runtime::SUSPEND));
        let suspended = self.b.cmp(Cond::Eq, false, status, suspend);
        self.b.branch_into(suspended, save, self.propagate);
        // Only the suspension edge materializes locals and live operands.
        // On resume the host results follow the saved prefix in the same ABI.
        let mut values: Values = self.code.local_types.iter().copied().zip(self.locals.iter().copied()).collect();
        values.extend_from_slice(&self.stack);
        let n = values.iter().map(|(t, _)| io_size(*t) / 8).sum::<i32>();
        if n > 64 {
            let words = self.b.int(i64::from(n));
            self.b.host(Helper::ReserveWords, vec![self.b.ctx, words]);
            let status = self.b.load(offset_of!(Ctx, status), 4);
            let ready = self.b.cmp(Cond::Eq, false, status, suspend);
            let spill = self.b.f.block();
            self.b.branch_into(ready, spill, self.propagate);
        }
        self.b.spill_args(&values);
        let index = self.b.int(self.idx as i64);
        let pc = self.b.int(next as i64);
        self.b.host(Helper::SaveFrame, vec![self.b.ctx, index, pc]);
        self.b.term(Term::Jump(self.propagate));
        self.resumes.push(ResumePoint {
            pc: next,
            live: values.len(),
            types: values.iter().map(|&(t, _)| t).chain(results.iter().copied()).collect(),
        });
        self.b.block = ok;
    }

    fn fast_call(&mut self, slot: VReg, cost: VReg, args: &[(ValType, VReg)], live: usize,
        indirect: bool, ret: VReg, status: VReg, slow: u32) {
        let check = self.b.f.block();
        let fast = self.b.f.block();
        let vs = self.b.load(offset_of!(Ctx, value_stack_left), 8);
        let need = self.b.op_const(IOp::Add, U64, cost, live as i64);
        let fits = self.b.cmp(Cond::Ge, false, vs, need);
        self.b.branch_into(fits, check, slow);
        let at = self.b.op_const(IOp::Add, U64, slot, offset_of!(JitFuncSlot, frame_bytes) as i64);
        let frame = self.b.reg(Cls::I);
        self.b.emit(Inst::AtomicLoad(Mem::Int(4, false), AtomOrd::Acquire, frame, at));
        let ns = self.b.load(offset_of!(Ctx, native_stack_left), 8);
        let fits = self.b.cmp(Cond::Ge, false, ns, frame);
        self.b.branch_into(fits, fast, slow);
        if indirect {
            self.fuel(true);
            self.flush();
        }
        let depth = self.b.load(offset_of!(Ctx, depth_left), 8);
        self.guard(depth, TrapKind::CallStackExhausted);
        let ptr = self.b.reg(Cls::I);
        self.b.emit(Inst::AtomicLoad(Mem::Int(8, false), AtomOrd::Relaxed, ptr, slot));
        let new = self.b.op_const(IOp::Sub, U64, depth, 1);
        self.b.store(offset_of!(Ctx, depth_left), 8, new);
        let new = self.b.op_const(IOp::Sub, U64, vs, live as i64);
        self.b.store(offset_of!(Ctx, value_stack_left), 8, new);
        let new = self.b.op(IOp::Sub, U64, ns, frame);
        self.b.store(offset_of!(Ctx, native_stack_left), 8, new);
        let mut words = vec![self.b.ctx];
        for &(t, v) in args {
            words.push(self.b.as_bits(t, v));
        }
        self.b.emit_call(Callee::Indirect(ptr), words, [ret]);
        self.b.store(offset_of!(Ctx, native_stack_left), 8, ns);
        self.b.emit(Inst::Load(Mem::Int(4, false), status, self.b.ctx, offset_of!(Ctx, status) as i32));
        let restore = self.b.f.block();
        let bounce = self.b.f.block();
        let tail = self.b.cmp_const(Cond::Eq, false, status, i64::from(runtime::TAIL));
        self.b.branch_into(tail, bounce, restore);
        self.b.host(Helper::Finish, vec![self.b.ctx]);
        self.b.emit(Inst::Load(Mem::Int(4, false), status, self.b.ctx, offset_of!(Ctx, status) as i32));
        let io = self.b.load(offset_of!(Ctx, io_words), 8);
        let v = self.b.read_word(io, 0, WI64);
        self.b.emit(Inst::Mov(ret, v));
        self.b.term(Term::Jump(restore));
        self.b.block = restore;
        self.b.store(offset_of!(Ctx, value_stack_left), 8, vs);
        self.b.store(offset_of!(Ctx, depth_left), 8, depth);
    }
}

pub(super) fn compile(jit: &Epoch, idx: usize, baseline: bool) -> Option<Compiled> {
    let module = &jit.module;
    let code = module.defined_funcs().get(idx)?;
    if !cfg!(all(any(target_arch = "aarch64", target_arch = "x86_64"), target_pointer_width = "64", target_endian = "little"))
        || code.local_types.len().checked_add(code.max_operands)? > MAX_JIT_SLOTS
        || code.ty.results.len() > MAX_JIT_SLOTS
        // Keep casts, heap operations and exception unwinding on interpreter frames.
        || code.code.iter().any(|op| matches!(op, W::Gc(0..=27, ..) | W::Cast(..) | W::TryTable(_) | W::Throw(_) | W::ThrowRef))
        || options().no_codegen
    {
        return None;
    }
    let mut resumes = Vec::new();
    let mut bytes = Lower::new(module, idx).build(baseline, &mut resumes)?;
    let frame = crate::stack::frame_bytes(&bytes)?;
    if frame > MAX_JIT_FRAME_BYTES {
        return None;
    }
    let mut entry_offset = 0;
    let mut entry_frame_bytes = frame;
    if fast_abi(&code.ty) {
        let thunk = thunk(&code.ty)?;
        let thunk_frame = crate::stack::frame_bytes(&thunk)?;
        if thunk_frame > MAX_JIT_FRAME_BYTES { return None; }
        entry_frame_bytes += thunk_frame;
        entry_offset = bytes.len().next_multiple_of(16);
        bytes.resize(entry_offset, 0);
        bytes.extend(thunk);
    }
    let ptr = jit.install(idx, baseline, &bytes)?;
    Some(Compiled {
        entry: ptr + entry_offset,
        fast: (entry_offset != 0).then_some(ptr),
        fast_frame_bytes: frame,
        entry_frame_bytes,
        resumes,
    })
}
