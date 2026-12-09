//! Lower only reachable validated instructions. Locals and operand positions have stable
//! mutable RIR registers. Each branch copies its kept operands into the target positions.
use super::{emitted_frame_bytes, options, Compiled, MAX_JIT_FRAME_BYTES, MAX_JIT_SLOTS};
use crate::runtime::{self, Helper, JitFuncSlot, WasmJitCtx as Ctx};
use ir::{BrTarget, CompiledFunc, Instr as W};
use makepad_web_wasm::{jit::jit_ir as ir, CompiledModule, FuncType, TrapKind, ValType};
use relax_backend::{
    rir::*,
    standalone::{self, Alloc, Emitted, Passes},
};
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
        f.keep_frames = true;
        let block = f.block();
        let ctx = f.vreg(Cls::I);
        f.params.push(ctx);
        f.rets.push(Cls::I);
        Self { f, block, ctx }
    }
    fn emit(&mut self, inst: Inst) {
        let b = &mut self.f.blocks[self.block as usize];
        b.insts.push(inst);
        b.pos.push(0);
    }
    fn term(&mut self, t: Term) {
        // Relax propagates a branch predicate as 0 or 1 on its outgoing edges. Fuel, depth
        // and Wasm i32 conditions remain full-width values after the test.
        let t = if let Term::Branch(value, yes, no) = t {
            let predicate = self.reg(Cls::I);
            self.emit(Inst::ICmpI(Cond::Ne, false, predicate, value, 0));
            Term::Branch(predicate, yes, no)
        } else {
            t
        };
        self.f.blocks[self.block as usize].term = t;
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
    fn cmp(&mut self, c: Cond, signed: bool, a: VReg, b: VReg) -> VReg {
        let r = self.reg(Cls::I);
        self.emit(Inst::ICmp(c, signed, r, a, b));
        r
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
        self.emit(Inst::Call(Callee::Host(h.sym()), args, vec![]));
    }
    fn finish(mut self, fast_ptr: Option<usize>) -> Option<Emitted> {
        let n: usize = self.f.blocks.iter().map(|b| b.insts.len() + 1).sum();
        let alloc = if n > 2000 { Alloc::Quick } else { Alloc::Thorough };
        let passes = if n > 8000 { Passes::Blocks } else { Passes::Kernel };
        standalone::compile(options(), &mut self.f, passes, alloc, &|r| match r {
            Reloc::Sym(Sym { id: THUNK_TARGET, off: 0 }) => fast_ptr.map(|p| p as u64),
            _ => runtime::resolve(r),
        })
    }
}
const THUNK_TARGET: u32 = u32::MAX - 1;

fn thunk(ty: &FuncType, fast: &Emitted) -> Option<Emitted> {
    let mut b = Builder::new();
    let mut args = vec![b.ctx];
    let io = b.load(offset_of!(Ctx, io_words), 8);
    for (i, _) in ty.params.iter().enumerate() {
        args.push(b.read_word(io, i as i32 * 8, WI64));
    }
    let ret = b.reg(Cls::I);
    b.emit(Inst::Call(Callee::Host(Sym::new(THUNK_TARGET)), args, vec![ret]));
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
    b.term(Term::Ret(vec![status]));
    b.finish(Some(fast.code.ptr() as usize))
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
                W::Br(i) | W::BrIf(i) => leaders[code.branches[i as usize].pc as usize] = true,
                W::BrTableIdx(i) => {
                    for t in &code.br_tables[i as usize] {
                        leaders[t.pc as usize] = true;
                    }
                }
                _ => {}
            }
        }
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
        self.b.term(Term::Branch(success, ok, err));
        self.b.block = ok;
    }
    fn fuel(&mut self, charge: bool) {
        let f = self.b.load(offset_of!(Ctx, fuel), 8);
        self.guard(f, TrapKind::BudgetExceeded);
        if charge {
            let one = self.b.int(1);
            let new = self.b.op(IOp::Sub, U64, f, one);
            self.b.store(offset_of!(Ctx, fuel), 8, new);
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
        let r = self.slot(self.stack.len(), t);
        if v != r {
            self.b.emit(Inst::Mov(r, v));
        }
        self.stack.push((t, r));
    }
    fn pop(&mut self) -> VReg {
        self.stack.pop().unwrap().1
    }
    fn target(&mut self, pc: usize, vals: Values) -> Option<u32> {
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
            for k in 0..t.arity {
                let (ty, v) = self.stack[src + k];
                let r = self.slot(t.height + k, ty);
                if v != r {
                    self.b.emit(Inst::Mov(r, v));
                }
                vals.push((ty, r));
            }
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
    fn build(mut self) -> Option<Emitted> {
        let io = if !self.fast { Some(self.b.load(offset_of!(Ctx, io_words), 8)) } else { None };
        let mut off = 0;
        for (i, &ty) in self.code.ty.params.iter().enumerate() {
            let v = if let Some(io) = io {
                self.b.read_word(io, off, ty)
            } else {
                let r = self.b.reg(Cls::I);
                self.b.f.params.push(r);
                self.b.from_bits(ty, r)
            };
            self.b.emit(Inst::Mov(self.locals[i], v));
            off += io_size(ty);
        }
        self.b.term(Term::Jump(self.init));
        self.b.block = self.init;
        self.fuel(false);
        self.locals_init();
        let first = self.target(0, vec![])?;
        self.b.term(Term::Jump(first));
        self.b.block = self.propagate;
        let v = self.b.load(offset_of!(Ctx, status), 4);
        self.b.term(Term::Ret(vec![v]));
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
        self.b.finish(None)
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
        let sig = makepad_web_wasm::jit::helper_signature(self.module, ins)?;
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
            W::Bulk(..) => (Helper::Bulk, self.idx, pc),
            W::SimdImm(..) => (Helper::Simd, self.idx, pc),
            W::Numeric(..) => (Helper::Numeric, self.idx, pc),
            _ => return None,
        };
        let first = self.b.int(first as i64);
        let mut args = vec![self.b.ctx, first];
        if matches!(h, Helper::MemLoad | Helper::MemStore | Helper::Bulk | Helper::Simd | Helper::Numeric) {
            args.push(self.b.int(second as i64));
        }
        self.b.host(h, args);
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
            W::BrTableIdx(i) => {
                let index = self.pop();
                let table = &self.code.br_tables[i as usize];
                let (default, arms) = table.split_last()?;
                for (n, &t) in arms.iter().enumerate() {
                    let k = self.b.int(n as i64);
                    let is = self.b.cmp(Cond::Eq, false, index, k);
                    let (yes, no) = (self.b.f.block(), self.b.f.block());
                    self.b.term(Term::Branch(is, yes, no));
                    self.b.block = yes;
                    self.edge(pc, t.pc as usize, Some(t))?;
                    self.b.block = no;
                }
                self.edge(pc, default.pc as usize, Some(*default))?;
                return Some(true);
            }
            W::Return => {
                let ret = if self.fast {
                    match self.stack.last().copied() {
                        Some((t, v)) => self.b.as_bits(t, v),
                        None => self.b.int(0),
                    }
                } else {
                    self.b.spill_args(&self.stack);
                    self.b.int(0)
                };
                self.b.term(Term::Ret(vec![ret]));
                return Some(true);
            }
            W::Call(_) | W::Indirect(..) | W::TailCall(_) | W::TailIndirect(..) => return self.call(ins),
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
                    self.b.term(Term::Branch(c, yes, no));
                    self.b.block = yes;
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
                self.push(self.code.local_types[i as usize], self.locals[i as usize])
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
                let bytes = self.code.consts_v128[i as usize];
                let v = self.b.reg(Cls::V128);
                let first = u32::from_le_bytes(bytes[..4].try_into().unwrap());
                self.b.emit(Inst::VConst(v, first));
                for (k, chunk) in bytes.chunks_exact(4).enumerate().skip(1) {
                    let word = u32::from_le_bytes(chunk.try_into().unwrap());
                    if word != first {
                        let w = self.b.int(i64::from(word));
                        self.b.emit(Inst::VInsert(v, v, k as u8, w));
                    }
                }
                self.push(V128, v);
            }
            W::RefNull(t) => {
                let v = self.b.int(-1);
                self.push(t, v);
            }
            W::IsNull => {
                let v = self.pop();
                let null = self.b.int(-1);
                let r = self.b.cmp(Cond::Eq, false, v, null);
                self.push(WI32, r);
            }
            W::RefFunc(i) => {
                let r = self.func_addr(i);
                self.push(FuncRef, r);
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
            W::SimdImm(op, imm) if !matches!(op.form, ir::SimdForm::MemoryAt) && matches!(op.opcode, 0 | 11) => {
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
            W::SimdImm(op, _) if self.vector(op) => {}
            _ => self.shared_op(pc, ins)?,
        }
        Some(false)
    }
    fn func_addr(&mut self, index: u32) -> VReg {
        let table = self.b.load(offset_of!(Ctx, inst_func_addrs), 8);
        let off = self.b.int(i64::from(index) * 8);
        let slot = self.b.op(IOp::Add, U64, table, off);
        let addr = self.b.reg(Cls::I);
        self.b.emit(Inst::Load(Mem::Int(8, false), addr, slot, 0));
        addr
    }
    fn address(&mut self, off: u32, width: u8) -> VReg {
        let idx = self.pop();
        let idx = self.b.cast(Conv::IntToInt(U32), Cls::I, idx);
        let off = self.b.int(i64::from(off));
        let start = self.b.op(IOp::Add, U64, idx, off);
        let w = self.b.int(i64::from(width));
        let end = self.b.op(IOp::Add, U64, start, w);
        let len = self.b.load(offset_of!(Ctx, mem0_len), 8);
        let fits = self.b.cmp(Cond::Le, false, end, len);
        self.guard(fits, TrapKind::MemoryOutOfBounds);
        let base = self.b.load(offset_of!(Ctx, mem0_base), 8);
        self.b.op(IOp::Add, U64, base, start)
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
    fn numeric(&mut self, op: u8, pc: usize) -> Option<()> {
        let (t, ret, binary) = ir::numeric_type(op);
        // Keep the interpreter's exact signed-zero/NaN, trapping conversion and copysign rules.
        if matches!(op, 0x96..=0x98 | 0xa4..=0xa6 | 0xa8..=0xab | 0xae..=0xb1) {
            return self.shared_op(pc, W::Numeric(op));
        }
        #[cfg(target_arch = "x86_64")]
        if matches!(op, 0x8d..=0x90 | 0x9b..=0x9e) && !std::is_x86_feature_detected!("sse4.1") {
            return self.shared_op(pc, W::Numeric(op));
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
                            let z = self.b.int(0);
                            let ok = self.b.cmp(Cond::Eq, false, both, z);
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
        let r = if ret == WI32 { self.b.cast(Conv::IntToInt(U32), Cls::I, r) } else { r };
        self.push(ret, r);
        Some(())
    }
    fn vector(&mut self, op: ir::SimdOp) -> bool {
        #[cfg(target_arch = "x86_64")]
        if !(std::is_x86_feature_detected!("ssse3")
            && std::is_x86_feature_detected!("sse4.1")
            && std::is_x86_feature_detected!("sse4.2"))
        {
            return false;
        }
        let n = op.opcode;
        let width = [VW::B, VW::H, VW::S, VW::D][(n.saturating_sub(0x60) as usize / 32).min(3)];
        let dst = self.b.reg(Cls::V128);
        match n {
            0x4d => {
                let x = self.pop();
                let ones = self.b.reg(Cls::V128);
                self.b.emit(Inst::VConst(ones, u32::MAX));
                self.b.emit(Inst::VX(VX::Xor, dst, x, ones));
            }
            0x52 => {
                let mask = self.pop();
                let y = self.pop();
                let x = self.pop();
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
                let indices = self.pop();
                let x = self.pop();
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
                let shift = match n & 15 {
                    11 => VX::ShlV(width),
                    12 => VX::ShrSV(width),
                    _ => VX::ShrUV(width),
                };
                #[cfg(target_arch = "x86_64")]
                if !relax_backend::x64::vx_native(options(), shift) {
                    return false;
                }
                let k = self.pop();
                let x = self.pop();
                let m = self.b.int(i64::from(width.bits() - 1));
                let k = self.b.op(IOp::And, U64, k, m);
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
                    0x71 | 0x91 | 0xb1 | 0xd1 => VX::Sub(width),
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
    fn call(&mut self, ins: W) -> Option<bool> {
        let (index, table, indirect, tail) = match ins {
            W::Call(i) => (i, 0, false, false),
            W::TailCall(i) => (i, 0, false, true),
            W::Indirect(i, t) => (i, t, true, false),
            W::TailIndirect(i, t) => (i, t, true, true),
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
                    let t = self.b.int(i64::from(table));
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
        if let Some(elem) = elem {
            self.b.spill_args(&args);
            let sig = self.b.int(i64::from(index));
            let t = self.b.int(i64::from(table));
            let h = self.b.int(live as i64);
            self.b.host(Helper::Indirect, vec![self.b.ctx, sig, t, elem, h]);
            self.checked_status();
            self.results(&ty.results);
            return Some(false);
        }
        self.fuel(true);
        let depth = self.b.load(offset_of!(Ctx, depth_left), 8);
        self.guard(depth, TrapKind::CallStackExhausted);
        if let Some(d) = (index as usize).checked_sub(self.module.imported_funcs()).filter(|_| fast_abi(ty)) {
            self.fast_call(index, d, ty, &args, live, depth);
        } else {
            self.b.spill_args(&args);
            let i = self.b.int(i64::from(index));
            let h = self.b.int(live as i64);
            self.b.host(Helper::Call, vec![self.b.ctx, i, h]);
            self.checked_status();
            self.results(&ty.results);
        }
        Some(false)
    }
    fn fast_call(&mut self, index: u32, d: usize, ty: &FuncType, args: &[(ValType, VReg)], live: usize, depth: VReg) {
        let slow = self.b.f.block();
        let check = self.b.f.block();
        let fast = self.b.f.block();
        let done = self.b.f.block();
        let body = &self.module.defined_funcs()[d];
        let vs = self.b.load(offset_of!(Ctx, value_stack_left), 8);
        let need = self.b.int((live + body.local_types.len() + body.max_operands) as i64);
        let fits = self.b.cmp(Cond::Ge, false, vs, need);
        self.b.term(Term::Branch(fits, check, slow));
        self.b.block = check;
        let table = self.b.load(offset_of!(Ctx, inst_funcs), 8);
        let off = self.b.int((d * size_of::<JitFuncSlot>()) as i64);
        let slot = self.b.op(IOp::Add, U64, table, off);
        let off = self.b.int(offset_of!(JitFuncSlot, frame_bytes) as i64);
        let at = self.b.op(IOp::Add, U64, slot, off);
        let frame = self.b.reg(Cls::I);
        self.b.emit(Inst::AtomicLoad(Mem::Int(4, false), AtomOrd::Acquire, frame, at));
        let ns = self.b.load(offset_of!(Ctx, native_stack_left), 8);
        let fits = self.b.cmp(Cond::Ge, false, ns, frame);
        self.b.term(Term::Branch(fits, fast, slow));
        self.b.block = fast;
        let ptr = self.b.reg(Cls::I);
        self.b.emit(Inst::AtomicLoad(Mem::Int(8, false), AtomOrd::Relaxed, ptr, slot));
        let one = self.b.int(1);
        let new = self.b.op(IOp::Sub, U64, depth, one);
        self.b.store(offset_of!(Ctx, depth_left), 8, new);
        let h = self.b.int(live as i64);
        let new = self.b.op(IOp::Sub, U64, vs, h);
        self.b.store(offset_of!(Ctx, value_stack_left), 8, new);
        let new = self.b.op(IOp::Sub, U64, ns, frame);
        self.b.store(offset_of!(Ctx, native_stack_left), 8, new);
        let mut words = vec![self.b.ctx];
        for &(t, v) in args {
            words.push(self.b.as_bits(t, v));
        }
        let ret = self.b.reg(Cls::I);
        self.b.emit(Inst::Call(Callee::Indirect(ptr), words, vec![ret]));
        self.b.store(offset_of!(Ctx, native_stack_left), 8, ns);
        let s = self.b.load(offset_of!(Ctx, status), 4);
        let cold = self.b.f.block();
        let restore = self.b.f.block();
        self.b.term(Term::Branch(s, cold, restore));
        self.b.block = cold;
        let bounce = self.b.f.block();
        let t = self.b.int(i64::from(runtime::TAIL));
        let tail = self.b.cmp(Cond::Eq, false, s, t);
        self.b.term(Term::Branch(tail, bounce, restore));
        self.b.block = bounce;
        self.b.host(Helper::Finish, vec![self.b.ctx]);
        if !ty.results.is_empty() {
            let io = self.b.load(offset_of!(Ctx, io_words), 8);
            let v = self.b.read_word(io, 0, WI64);
            self.b.emit(Inst::Mov(ret, v));
        }
        self.b.term(Term::Jump(restore));
        self.b.block = restore;
        self.b.store(offset_of!(Ctx, value_stack_left), 8, vs);
        self.b.store(offset_of!(Ctx, depth_left), 8, depth);
        self.checked_status();
        self.b.term(Term::Jump(done));
        self.b.block = slow;
        let locals = self.b.int((live + body.local_types.len()) as i64);
        let fits = self.b.cmp(Cond::Ge, false, vs, locals);
        self.guard(fits, TrapKind::CallStackExhausted);
        self.b.spill_args(args);
        let i = self.b.int(i64::from(index));
        let h = self.b.int(live as i64);
        self.b.host(Helper::Call, vec![self.b.ctx, i, h]);
        self.checked_status();
        if !ty.results.is_empty() {
            let io = self.b.load(offset_of!(Ctx, io_words), 8);
            let v = self.b.read_word(io, 0, WI64);
            self.b.emit(Inst::Mov(ret, v));
        }
        self.b.term(Term::Jump(done));
        self.b.block = done;
        if let Some(&t) = ty.results.first() {
            let v = self.b.from_bits(t, ret);
            self.push(t, v);
        }
    }
}

pub(super) fn compile(module: &CompiledModule, idx: usize, stats: &std::sync::Arc<crate::WasmJitStats>) -> Option<Compiled> {
    let code = module.defined_funcs().get(idx)?;
    if !cfg!(all(any(target_arch = "aarch64", target_arch = "x86_64"), target_endian = "little"))
        || code.local_types.len().checked_add(code.max_operands)? > MAX_JIT_SLOTS
        || code.ty.results.len() > MAX_JIT_SLOTS
        || options().no_codegen
    {
        return None;
    }
    let body = Lower::new(module, idx).build()?;
    let frame = emitted_frame_bytes(&body)?;
    if frame > MAX_JIT_FRAME_BYTES {
        stats.code_mappings_created.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        return None;
    }
    if fast_abi(&code.ty) {
        let Some(entry) = thunk(&code.ty, &body) else {
            stats.code_mappings_created.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return None;
        };
        let thunk_frame = emitted_frame_bytes(&entry)?;
        if thunk_frame > MAX_JIT_FRAME_BYTES {
            stats.code_mappings_created.fetch_add(2, std::sync::atomic::Ordering::Relaxed);
            return None;
        }
        stats.code_mappings_created.fetch_add(2, std::sync::atomic::Ordering::Relaxed);
        stats.live_code_mappings.fetch_add(2, std::sync::atomic::Ordering::Relaxed);
        Some(Compiled {
            entry,
            fast: Some(body),
            fast_frame_bytes: frame,
            entry_frame_bytes: frame + thunk_frame,
            mappings: 2,
            stats: stats.clone(),
        })
    } else {
        stats.code_mappings_created.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        stats.live_code_mappings.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Some(Compiled {
            entry: body,
            fast: None,
            fast_frame_bytes: u32::MAX,
            entry_frame_bytes: frame,
            mappings: 1,
            stats: stats.clone(),
        })
    }
}
