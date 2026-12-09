use crate::ir::*;
use crate::store::{region, Body};
use crate::{simd, FuncAddr, Result, TrapKind, Val, ValType, WasmStore, PAGE_SIZE};
use std::sync::Arc;
use TrapKind::*;

#[path = "flat_stack.rs"]
mod flat_stack;
use flat_stack::FlatStack;

struct WasmFrame {
    code: Arc<CompiledFunc>,
    owner: usize,
    locals_base: usize,
    op_base: usize,
    wide_base: usize,
    pc: usize,
}

pub enum Step { Host { id: u64, args: Vec<Val>, signature: Arc<FuncType> }, Done(Vec<Val>) }

pub struct Invocation {
    stack: FlatStack,
    frames: Vec<WasmFrame>,
    depth: usize,
    root: Arc<FuncType>,
    next_call: Option<FuncAddr>,
    awaiting: Option<Arc<FuncType>>,
}

fn check_values(args: &[Val], types: &[ValType]) -> Result<()> {
    if args.iter().map(|v| v.ty()).eq(types.iter().copied()) { Ok(()) } else { Err(HostException.into()) }
}

// A large embedder limit is permission to grow, not a minimum allocation requirement.
fn reserved<T>(capacity: usize) -> Vec<T> {
    let mut vec = Vec::new();
    let _ = vec.try_reserve_exact(capacity);
    vec
}

impl Invocation {
    pub fn new(store: &WasmStore, func: FuncAddr, args: &[Val]) -> Result<Self> {
        Self::with_limits(store, func, args, store.limits.max_call_depth, store.limits.max_value_stack)
    }

    fn with_limits(store: &WasmStore, func: FuncAddr, args: &[Val], depth: usize, limit: usize) -> Result<Self> {
        let f = store.functions.get(func).ok_or(HostException)?;
        check_values(args, &f.ty.params)?;
        let (slots, depth, tagged, vectors) = match &f.body {
            Body::Host(_) => (args.len().max(f.ty.results.len()), 0, true, true),
            Body::Wasm(_, _, code) if !code.can_call =>
                (code.local_types.len() + code.max_operands, 1, code.uses_tagged, code.uses_vectors),
            Body::Wasm(owner, _, _) => {
                let module = &store.instances[*owner].module;
                match module.closed_frame_slots {
                    Some(size) => (size.saturating_mul(depth), depth, module.uses_tagged, module.uses_vectors),
                    None => (limit, depth, true, true),
                }
            }
        };
        let slots = slots.min(limit);
        let mut stack = FlatStack::with_capacity(slots, if tagged { slots } else { 0 }, if vectors { slots } else { 0 });
        for &v in args { stack.push(v); }
        Ok(Self { stack, frames: reserved(depth), depth: 0, root: f.ty.clone(), next_call: Some(func), awaiting: None })
    }

    pub fn resume(&mut self, results: &[Val]) -> Result<()> {
        check_values(results, &self.awaiting.as_ref().ok_or(HostException)?.results)?;
        self.awaiting = None;
        for &v in results { self.stack.push(v); }
        Ok(())
    }

    pub fn frame_owners(&self) -> impl Iterator<Item = usize> + '_ {
        self.frames[..self.depth].iter().map(|frame| frame.owner)
    }
    pub fn visit_references(&self, visit: impl FnMut(Val)) { self.stack.visit_references(visit); }

    pub fn run(&mut self, store: &mut WasmStore, fuel: &mut u64, mut allow_growth: impl FnMut(usize) -> bool) -> Result<Step> {
        if self.awaiting.is_some() { return Err(HostException.into()); }
        let mut local_fuel = *fuel;
        let result = self.run_metered_inner(store, &mut local_fuel, store.limits.max_call_depth,
            store.limits.max_value_stack, true, &mut allow_growth);
        *fuel = local_fuel;
        result
    }

    /// Executes a closed Wasm subtree on heap-backed frames using the caller's remaining limits.
    pub fn run_sub_interp(store: &mut WasmStore, func: FuncAddr, args: &[Val], fuel: &mut u64,
        max_call_depth: usize, max_value_stack: usize, allow_growth: &mut dyn FnMut(usize) -> bool) -> Result<Vec<Val>> {
        let mut invocation = Self::with_limits(store, func, args, max_call_depth, max_value_stack)?;
        match invocation.run_metered_inner(store, fuel, max_call_depth, max_value_stack, false, allow_growth)? {
            Step::Done(values) => Ok(values),
            Step::Host { .. } => Err(HostException.into()),
        }
    }

    fn run_metered_inner(&mut self, store: &mut WasmStore, local_fuel: &mut u64, max_call_depth: usize,
        limit: usize, allow_jit: bool, allow_growth: &mut dyn FnMut(usize) -> bool) -> Result<Step> {
        let stack = &mut self.stack;
        loop {
            if stack.words.len() > limit { return Err(CallStackExhausted.into()); }
            if let Some(addr) = self.next_call {
                charge(local_fuel, 1)?;
                self.next_call = None;
                let f = store.functions.get(addr).ok_or(UndefinedElement)?;
                if self.depth >= max_call_depth { return Err(CallStackExhausted.into()); }
                match &f.body {
                    Body::Host(id) => {
                        let args = stack.take_values(&f.ty.params);
                        self.awaiting = Some(f.ty.clone());
                        return Ok(Step::Host { id: *id, args, signature: f.ty.clone() });
                    }
                    Body::Wasm(owner, defined_idx, code) => {
                        let locals_base = stack.words.len() - code.ty.params.len();
                        let jit = if allow_jit && store.jit_backend.is_some() && store.jit_eligible(*owner, *defined_idx) {
                            store.instances[*owner].jit_module.clone()
                        } else { None };
                        let (owner, code) = if let Some(jit) = jit {
                            let ty = code.ty.clone();
                            let args = stack.peek_values(&ty.params);
                            if let crate::jit::JitCallOutcome::Done(results) = jit.call_func(store, *owner,
                                *defined_idx, &args, local_fuel, max_call_depth - self.depth,
                                limit - locals_base, allow_growth)? {
                                check_values(&results, &ty.results)?;
                                stack.keep(locals_base, 0, None);
                                for value in results { stack.push(value); }
                                continue;
                            }
                            // The backend held the exclusive store reference during the call.
                            match &store.functions.get(addr).ok_or(UndefinedElement)?.body {
                                Body::Wasm(owner, _, code) => (owner, code),
                                Body::Host(_) => return Err(HostException.into()),
                            }
                        } else { (owner, code) };
                        let count = code.non_param_locals as usize;
                        if count > limit - stack.words.len() { return Err(CallStackExhausted.into()); }
                        let wide_base = if code.has_v128_locals { stack.wide_base(locals_base) } else { stack.wide.len() };
                        let op_base = stack.words.len() + count;
                        if count != 0 {
                            if code.has_ref_locals || code.has_v128_locals {
                                for ty in &code.local_types[code.ty.params.len()..] { stack.push(ty.zero()); }
                            } else { stack.words.resize(op_base, 0); }
                        }
                        // The activation at this depth can reuse its code reference. Hot
                        // recursion otherwise increments and decrements an Arc on every call.
                        if let Some(frame) = self.frames.get_mut(self.depth) {
                            if !Arc::ptr_eq(&frame.code, code) { frame.code = code.clone(); }
                            frame.owner = *owner;
                            frame.locals_base = locals_base;
                            frame.op_base = op_base;
                            frame.wide_base = wide_base;
                            frame.pc = 0;
                        } else {
                            self.frames.push(WasmFrame { code: code.clone(), owner: *owner, locals_base, op_base, wide_base, pc: 0 });
                        }
                        self.depth += 1;
                    }
                }
            }
            if self.depth == 0 {
                let values = if stack.words.is_empty() { Vec::new() } else { stack.take_values(&self.root.results) };
                return Ok(Step::Done(values));
            }
            let frame = &mut self.frames[self.depth - 1];
            if *local_fuel == 0 { return Err(BudgetExceeded.into()); }

            // Stop before the first unaffordable opcode, including in the middle of a
            // straight-line block. Only bill instructions actually entered on traps.
            let within_limit = frame.code.max_operands <= limit - frame.op_base;
            let edge = if within_limit { execute::<false>(frame, stack, store, local_fuel, limit) }
                else { execute::<true>(frame, stack, store, local_fuel, limit) };
            match edge? {
                Edge::Call(addr) => self.next_call = Some(addr),
                // The callee's arguments replace this frame, which leaves the depth unchanged.
                Edge::TailCall(addr) => {
                    let params = store.signature(addr).ok_or(UndefinedElement)?.params.len();
                    stack.keep(frame.locals_base, params, Some(frame.wide_base));
                    self.depth -= 1;
                    self.next_call = Some(addr);
                }
                Edge::Return => {
                    if frame.code.word_result {
                        stack.return_word(frame.locals_base, frame.wide_base);
                    } else {
                        stack.keep(frame.locals_base, frame.code.ty.results.len(), Some(frame.wide_base));
                    }
                    self.depth -= 1;
                }
                Edge::Bulk(op, a, b) => bulk(stack, store, frame.owner, op, a as usize, b as usize, local_fuel)?,
                Edge::Grow(addr) => {
                    let pages = stack.n() as u32;
                    let old = store.grow_memory(addr, pages, &mut *allow_growth);
                    stack.words.push(u64::from(old.unwrap_or(u32::MAX)));
                }
            }
        }
    }
}

enum Edge { Call(FuncAddr), TailCall(FuncAddr), Return, Bulk(u8, u32, u32), Grow(usize) }

/// The callee of call_indirect: past the table end is an undefined element, null is uninitialized.
fn indirect(stack: &mut FlatStack, store: &WasmStore, owner: usize, ty: u32, table: u32) -> Result<FuncAddr> {
    let inst = &store.instances[owner];
    let entry = store.tables[inst.tables[table as usize]].elements.get(stack.n()).ok_or(UndefinedElement)?;
    let Val::FuncRef(Some(addr)) = *entry else { return Err(UninitializedElement.into()) };
    if store.signature(addr) != inst.module.signature(ty) { return Err(IndirectCallTypeMismatch.into()); }
    Ok(addr)
}

fn execute<const CHECK_LIMIT: bool>(frame: &mut WasmFrame, stack: &mut FlatStack,
    store: &mut WasmStore, fuel: &mut u64, limit: usize) -> Result<Edge> {
    let func = &frame.code;
    let mut pc = frame.pc;
    let mut start = pc;
    let result = (|| {
        let inst = &store.instances[frame.owner];
        'blocks: loop {
            let end = start + (*fuel).min(256) as usize;
            if pc == end { return Err(BudgetExceeded.into()); }
            macro_rules! branch {
                ($dest:expr) => {{
                    let dest = $dest;
                    *fuel -= (pc - start) as u64;
                    start = dest;
                    pc = dest;
                    continue 'blocks;
                }};
            }
            let ops = &func.code[pc..end.min(func.code.len())];
            for &ins in ops {
                pc += 1;
                match ins {
                    Instr::Trap => return Err(Unreachable.into()),
                    Instr::If(dest) | Instr::JumpIf(dest) => {
                        if (stack.n() == 0) == matches!(ins, Instr::If(_)) { branch!(dest as usize); }
                        *fuel -= (pc - start) as u64;
                        start = pc;
                    }
                    Instr::Jump(dest) => branch!(dest as usize),
                    Instr::Br(i) | Instr::BrIf(i) => {
                        if matches!(ins, Instr::BrIf(_)) && stack.n() == 0 { branch!(pc); }
                        let t = func.branches[i as usize];
                        stack.keep(frame.op_base + t.height, t.arity, None);
                        branch!(t.pc as usize);
                    }
                    Instr::BrTableIdx(i) => {
                        let targets = &func.br_tables[i as usize];
                        let t = targets[stack.n().min(targets.len() - 1)];
                        stack.keep(frame.op_base + t.height, t.arity, None);
                        branch!(t.pc as usize);
                    }
                    Instr::Return => return Ok(Edge::Return),
                    Instr::Call(i) => return Ok(Edge::Call(inst.funcs[i as usize])),
                    Instr::Indirect(ty, table) => return Ok(Edge::Call(indirect(stack, store, frame.owner, ty, table)?)),
                    Instr::TailCall(i) => return Ok(Edge::TailCall(inst.funcs[i as usize])),
                    Instr::TailIndirect(ty, table) => return Ok(Edge::TailCall(indirect(stack, store, frame.owner, ty, table)?)),
                    Instr::Drop => stack.drop_slot(),
                    Instr::Select => {
                        if stack.n() != 0 { stack.drop_slot(); }
                        else { stack.keep(stack.words.len() - 2, 1, None); }
                    }
                    Instr::LocalGet(i) => stack.words.push(stack.words[frame.locals_base + i as usize]),
                    Instr::LocalSet(i) => stack.words[frame.locals_base + i as usize] = stack.pop_scalar(),
                    Instr::LocalTee(i) => stack.words[frame.locals_base + i as usize] = *stack.words.last().unwrap(),
                    Instr::LocalRef(op, i) => stack.local_ref(op, frame.locals_base + i as usize),
                    Instr::LocalVector(op, i) => stack.local_vector(op, frame.locals_base + i as usize),
                    Instr::Global(op, i) => {
                        let g = &mut store.globals[inst.globals[i as usize]];
                        if op == 0x23 { stack.push(g.value); } else { g.value = stack.pop(g.ty.value); }
                    }
                    Instr::RefFunc(i) => stack.push(Val::FuncRef(Some(inst.funcs[i as usize]))),
                    Instr::RefNull(t) => stack.push(t.zero()),
                    Instr::IsNull => { let null = stack.pop_ref_is_null(); stack.words.push(u64::from(null)); }
                    Instr::Table(op, i) => {
                        let table = &mut store.tables[inst.tables[i as usize]];
                        let val = (op == 0x26).then(|| stack.pop(table.ty.element));
                        let entry = table.elements.get_mut(stack.n()).ok_or(TableOutOfBounds)?;
                        if let Some(v) = val { *entry = v; } else { stack.push(*entry); }
                    }
                    Instr::I32Load(offset) => {
                        let slot = stack.words.last_mut().unwrap();
                        let mem = &store.memories[inst.memories[0]].bytes;
                        let range = address(*slot, offset, 4, mem.len())?;
                        *slot = u32::from_le_bytes(mem[range].try_into().unwrap()) as u64;
                    }
                    Instr::I32Store(offset) => {
                        let value = stack.pop_scalar() as u32;
                        let addr = stack.pop_scalar();
                        let mem = &mut store.memories[inst.memories[0]].bytes;
                        let range = address(addr, offset, 4, mem.len())?;
                        mem[range].copy_from_slice(&value.to_le_bytes());
                    }
                    Instr::I32Load8U(offset) => {
                        let top = stack.words.last_mut().unwrap();
                        let mem = &store.memories[inst.memories[0]].bytes;
                        let at = address(*top, offset, 1, mem.len())?.start;
                        *top = u64::from(mem[at]);
                    }
                    Instr::I32Store8(offset) => {
                        let value = stack.pop_scalar() as u8;
                        let mem = &mut store.memories[inst.memories[0]].bytes;
                        let at = address(stack.pop_scalar(), offset, 1, mem.len())?.start;
                        mem[at] = value;
                    }
                    Instr::Memory(op, imm) => match op {
                        0x3f => stack.words.push((store.memories[inst.memories[imm as usize]].bytes.len() / PAGE_SIZE) as u64),
                        0x40 => return Ok(Edge::Grow(inst.memories[imm as usize])),
                        _ => memory(stack, &mut store.memories[inst.memories[0]].bytes, op, imm)?,
                    },
                    Instr::MemoryAt(op, mem, offset) => memory(stack, &mut store.memories[inst.memories[mem as usize]].bytes, op, offset)?,
                    Instr::ConstI32(n) => stack.words.push(n as u32 as u64),
                    Instr::ConstF32(n) => stack.words.push(u64::from(n)),
                    Instr::ConstI64Idx(i) | Instr::ConstF64Idx(i) => stack.words.push(func.consts_u64[i as usize]),
                    Instr::ConstV128Idx(i) => stack.push_vector(func.consts_v128[i as usize]),
                    Instr::I32Eqz => { let top = stack.words.last_mut().unwrap(); *top = u64::from(*top as u32 == 0); }
                    Instr::I32Add => binary32(stack, i32::wrapping_add),
                    Instr::I32Sub => binary32(stack, i32::wrapping_sub),
                    Instr::I32Mul => binary32(stack, i32::wrapping_mul),
                    Instr::I32Shl => binary32(stack, |a,b| a.wrapping_shl(b as u32)),
                    Instr::I32LtS => binary32(stack, |a,b| i32::from(a < b)),
                    Instr::I32GeS => binary32(stack, |a,b| i32::from(a >= b)),
                    Instr::Numeric(op) => numeric(stack, op)?,
                    Instr::Bulk(op, a, b) => return Ok(Edge::Bulk(op, a, b)),
                    Instr::SimdImm(op, imm) => {
                        match op.form {
                            SimdForm::Load => {
                                let mem = &store.memories[inst.memories[0]].bytes;
                                let range = address(*stack.words.last().unwrap(), imm, 16, mem.len())?;
                                stack.replace_address_with_vector(mem[range].try_into().unwrap());
                            }
                            SimdForm::UnaryVector | SimdForm::BinaryVector => {
                                let b = if matches!(op.form, SimdForm::BinaryVector) {
                                    stack.pop_bits();
                                    stack.wide.pop().unwrap()
                                } else { [0;16] };
                                let a = stack.wide.last_mut().unwrap();
                                let mask = if op.opcode == 13 { &func.consts_v128[imm as usize] } else { &[0;16] };
                                *a = simd::arithmetic(op.opcode, a, &b, mask);
                            }
                            SimdForm::Other | SimdForm::MemoryAt => {
                                let (mem, imm) = if matches!(op.form, SimdForm::MemoryAt) { func.mem_args[imm as usize] } else { (0, imm) };
                                let types = simd::signature(op.opcode).unwrap().0;
                                let mut args = [Val::I32(0); 3];
                                for (dst, &ty) in args.iter_mut().zip(types).rev() { *dst = stack.pop(ty); }
                                let mem = if simd::alignment(op.opcode).is_some() { &mut store.memories[inst.memories[mem as usize]].bytes[..] } else { &mut [][..] };
                                if let Some(v) = simd::execute(op.opcode, imm, op.lane, &[0;16], &args[..types.len()], mem)? { stack.push(v); }
                            }
                        }
                    }
                }
                if CHECK_LIMIT && stack.words.len() > limit { return Err(CallStackExhausted.into()); }
            }
            branch!(pc);
        }
    })();
    *fuel -= (pc - start) as u64;
    frame.pc = pc;
    result
}

#[inline]
fn binary32(stack: &mut FlatStack, op: impl FnOnce(i32, i32) -> i32) {
    let b = stack.pop_scalar() as i32;
    let a = stack.words.last_mut().unwrap();
    *a = op(*a as i32, b) as u32 as u64;
}

fn address(base: u64, offset: u32, len: usize, max: usize) -> Result<std::ops::Range<usize>> {
    let addr = (base as u32 as usize).checked_add(offset as usize).ok_or(MemoryOutOfBounds)?;
    region(addr, len, max, MemoryOutOfBounds)
}


fn as_i32(v: Val) -> i32 { if let Val::I32(n) = v { n } else { unreachable!() } }
fn as_i64(v: Val) -> i64 { if let Val::I64(n) = v { n } else { unreachable!() } }
fn as_f32(v: Val) -> f32 { if let Val::F32(n) = v { n } else { unreachable!() } }
fn as_f64(v: Val) -> f64 { if let Val::F64(n) = v { n } else { unreachable!() } }

fn charge(fuel: &mut u64, amount: u64) -> Result<()> {
    if *fuel < amount { *fuel=0; return Err(BudgetExceeded.into()); }
    *fuel-=amount; Ok(())
}
fn memory(stack: &mut FlatStack, bytes: &mut [u8], op: u8, offset: u32) -> Result<()> {
    let len = 1 << crate::validate::memory_type(op).1;
    if op >= 0x36 {
        let w = stack.pop_scalar();
        let r = address(stack.pop_scalar(), offset, len, bytes.len())?;
        match len {
            1 => bytes[r.start] = w as u8,
            2 => bytes[r].copy_from_slice(&(w as u16).to_le_bytes()),
            4 => bytes[r].copy_from_slice(&(w as u32).to_le_bytes()),
            _ => bytes[r].copy_from_slice(&w.to_le_bytes()),
        }
    } else {
        let slot = stack.words.last_mut().unwrap();
        let r = address(*slot, offset, len, bytes.len())?;
        let bits = match len {
            1 => u64::from(bytes[r.start]),
            2 => u64::from(u16::from_le_bytes(bytes[r].try_into().unwrap())),
            4 => u64::from(u32::from_le_bytes(bytes[r].try_into().unwrap())),
            _ => u64::from_le_bytes(bytes[r].try_into().unwrap()),
        };
        *slot = match op {
            0x2c => bits as i8 as i32 as u32 as u64, 0x2e => bits as i16 as i32 as u32 as u64,
            0x30 => bits as i8 as i64 as u64, 0x32 => bits as i16 as i64 as u64,
            0x34 => bits as i32 as i64 as u64, _ => bits,
        };
    }
    Ok(())
}
/// Every bulk operation checks its bounds before it is charged, so an out-of-bounds operation
/// traps with its spec trap whatever the remaining budget.
fn bulk(s:&mut FlatStack, store:&mut WasmStore, id:usize, op:u8, a:usize, b:usize, fuel:&mut u64) -> Result<()> {
    let inst=&mut store.instances[id];
    match op {
        0..=7=>{
            let v=s.pop(if op&2==0 {ValType::F32} else {ValType::F64}); let n=if op&2==0 {as_f32(v) as f64} else {as_f64(v)};
            s.push(convert(n,op,true)?);
        }
        8=>{
            let n=s.n(); let src=s.n(); let dst=s.n();
            let mem=&mut store.memories[inst.memories[b]].bytes;
            let data=inst.data[a].as_deref().unwrap_or(&[]);
            let (to,from)=(region(dst,n,mem.len(),MemoryOutOfBounds)?,region(src,n,data.len(),MemoryOutOfBounds)?);
            charge(fuel,n as u64/64)?;
            mem[to].copy_from_slice(&data[from]);
        }
        10=>{
            let n=s.n(); let src=s.n(); let dst=s.n();
            let (to,from)=(inst.memories[a],inst.memories[b]);
            let dest=region(dst,n,store.memories[to].bytes.len(),MemoryOutOfBounds)?;
            let source=region(src,n,store.memories[from].bytes.len(),MemoryOutOfBounds)?;
            charge(fuel,n as u64/64)?;
            if from==to {store.memories[to].bytes.copy_within(source,dst);} else {
                let (out,input)=store.memories.pair(to,from);
                out.bytes[dest].copy_from_slice(&input.bytes[source]);
            }
        }
        11=>{
            let n=s.n(); let val=s.n(); let dst=s.n();
            let mem=&mut store.memories[inst.memories[a]].bytes;
            let to=region(dst,n,mem.len(),MemoryOutOfBounds)?;
            charge(fuel,n as u64/64)?;
            mem[to].fill(val as u8);
        }
        9=>inst.data[a]=None,
        12=>{
            let n=s.n(); let src=s.n(); let dst=s.n();
            let elem=inst.elements[a].as_deref().unwrap_or(&[]);
            let tab=&mut store.tables[inst.tables[b]].elements;
            let (to,from)=(region(dst,n,tab.len(),TableOutOfBounds)?,region(src,n,elem.len(),TableOutOfBounds)?);
            charge(fuel,n as u64)?;
            tab[to].copy_from_slice(&elem[from]);
        }
        13=>inst.elements[a]=None,
        14=>{
            let n=s.n(); let src=s.n(); let dst=s.n();
            let (to,from)=(inst.tables[a],inst.tables[b]);
            let source=region(src,n,store.tables[from].elements.len(),TableOutOfBounds)?;
            let dest=region(dst,n,store.tables[to].elements.len(),TableOutOfBounds)?;
            charge(fuel,n as u64)?;
            if from==to {store.tables[to].elements.copy_within(source,dst);} else {
                let (out,input)=store.tables.pair(to,from);
                out.elements[dest].copy_from_slice(&input.elements[source]);
            }
        }
        15=>{
            let n=s.n(); let tab=inst.tables[a]; let v=s.pop(store.tables[tab].ty.element);
            s.push(Val::I32(store.grow_table(tab,n as u32,v).map_or(-1, |x|x as i32)));
        }
        16=>s.push(Val::I32(store.tables[inst.tables[a]].elements.len() as i32)),
        17=>{
            let n=s.n(); let val=s.pop(store.tables[inst.tables[a]].ty.element); let dst=s.n();
            let tbl=&mut store.tables[inst.tables[a]].elements;
            let to=region(dst,n,tbl.len(),TableOutOfBounds)?;
            charge(fuel,n as u64)?;
            tbl[to].fill(val);
        }
        _=>unreachable!(),
    }
    Ok(())
}
fn convert(n:f64, op:u8, saturating:bool) -> Result<Val> {
    let n=n.trunc(); let wide=op>=4; let unsigned=op&1!=0;
    if !saturating {
        if n.is_nan() {return Err(InvalidConversionToInt.into());}
        let pow=if wide {64}else{32};
        let upper=2f64.powi(pow-i32::from(!unsigned));
        if n>=upper || n<(if unsigned {0.0}else{-upper}) {return Err(IntOverflow.into());}
    }
    Ok(match (wide,unsigned) {
        (true,true)=>Val::I64(n as u64 as i64),(true,false)=>Val::I64(n as i64),
        (false,true)=>Val::I32(n as u32 as i32),(false,false)=>Val::I32(n as i32),
    })
}
fn numeric(s:&mut FlatStack,op:u8) -> Result<()> {
    let input=crate::validate::numeric_type(op).0;
    let b=s.pop(input);
    macro_rules! integer {
        ($ty:ty,$u:ty,$val:ident,$get:ident,$un:literal,$bin:literal) => {{
            let y=$get(b);
            let z=if op<$bin {
                (match op-$un {0=>y.leading_zeros(),1=>y.trailing_zeros(),_=>y.count_ones()}) as $ty
            } else {
                let x=$get(s.pop(input)); let (u,v)=(x as $u,y as $u);
                match op-$bin {
                    0=>x.wrapping_add(y),1=>x.wrapping_sub(y),2=>x.wrapping_mul(y),
                    3..=6 if y==0=>return Err(IntDivideByZero.into()),
                    3=>x.checked_div(y).ok_or(IntOverflow)?,4=>(u/v) as $ty,5=>x.wrapping_rem(y),6=>(u%v) as $ty,
                    7=>x&y,8=>x|y,9=>x^y,10=>x.wrapping_shl(y as u32),11=>x.wrapping_shr(y as u32),
                    12=>u.wrapping_shr(y as u32) as $ty,13=>x.rotate_left(y as u32),_=>x.rotate_right(y as u32),
                }
            }; Val::$val(z)
        }}
    }
    macro_rules! floats {
        ($ty:ty,$val:ident,$get:ident,$base:literal) => {{
            let y=$get(b);
            let z=match op-$base {
                0=>y.abs(),1=>-y,2=>y.ceil(),3=>y.floor(),4=>y.trunc(),5=>y.round_ties_even(),6=>y.sqrt(),
                k=>{let x=$get(s.pop(input)); match k {
                    7=>x+y,8=>x-y,9=>x*y,10=>x/y,11|12 if x.is_nan()||y.is_nan()=><$ty>::NAN,
                    11 if x==y=><$ty>::from_bits(x.to_bits()|y.to_bits()),
                    12 if x==y=><$ty>::from_bits(x.to_bits()&y.to_bits()),
                    11=>x.min(y),12=>x.max(y),_=>x.copysign(y),
                }}
            }; Val::$val(z)
        }}
    }
    let out=match op {
        0x45=>Val::I32((as_i32(b)==0) as i32),0x50=>Val::I32((as_i64(b)==0) as i32),
        0x46..=0x4f|0x51..=0x5a=>{
            let a=s.pop(input); let (x,y,k)=if op<0x50 {(as_i32(a) as i64,as_i32(b) as i64,op-0x46)}
                else {(as_i64(a),as_i64(b),op-0x51)};
            let (u,v)=(x as u64,y as u64);
            Val::I32((match k {0=>x==y,1=>x!=y,2=>x<y,3=>u<v,4=>x>y,5=>u>v,6=>x<=y,7=>u<=v,8=>x>=y,_=>u>=v}) as i32)
        }
        0x5b..=0x66=>{
            let a=s.pop(input); let (x,y,k)=if op<0x61 {(as_f32(a) as f64,as_f32(b) as f64,op-0x5b)}
                else {(as_f64(a),as_f64(b),op-0x61)};
            Val::I32((match k {0=>x==y,1=>x!=y,2=>x<y,3=>x>y,4=>x<=y,_=>x>=y}) as i32)
        }
        0x67..=0x78=>integer!(i32,u32,I32,as_i32,0x67,0x6a),0x79..=0x8a=>integer!(i64,u64,I64,as_i64,0x79,0x7c),
        0x8b..=0x98=>floats!(f32,F32,as_f32,0x8b),0x99..=0xa6=>floats!(f64,F64,as_f64,0x99),
        0xa7=>Val::I32(as_i64(b) as i32),0xa8..=0xab|0xae..=0xb1=>{
            let k=if op<0xac {op-0xa8}else{op-0xae+4}; convert(if k&2==0 {as_f32(b) as f64}else{as_f64(b)},k,false)?
        }
        0xac=>Val::I64(as_i32(b) as i64),0xad=>Val::I64(as_i32(b) as u32 as i64),
        0xb2=>Val::F32(as_i32(b) as f32),0xb3=>Val::F32(as_i32(b) as u32 as f32),
        0xb4=>Val::F32(as_i64(b) as f32),0xb5=>Val::F32(as_i64(b) as u64 as f32),0xb6=>Val::F32(as_f64(b) as f32),
        0xb7=>Val::F64(as_i32(b) as f64),0xb8=>Val::F64(as_i32(b) as u32 as f64),
        0xb9=>Val::F64(as_i64(b) as f64),0xba=>Val::F64(as_i64(b) as u64 as f64),0xbb=>Val::F64(as_f32(b) as f64),
        0xbc=>Val::I32(as_f32(b).to_bits() as i32),0xbd=>Val::I64(as_f64(b).to_bits() as i64),
        0xbe=>Val::F32(f32::from_bits(as_i32(b) as u32)),0xbf=>Val::F64(f64::from_bits(as_i64(b) as u64)),
        0xc0=>Val::I32(as_i32(b) as i8 as i32),0xc1=>Val::I32(as_i32(b) as i16 as i32),
        0xc2=>Val::I64(as_i64(b) as i8 as i64),0xc3=>Val::I64(as_i64(b) as i16 as i64),0xc4=>Val::I64(as_i64(b) as i32 as i64),
        _=>unreachable!(),
    };
    s.push(out); Ok(())
}

/// Shared semantics for individual operations on the JIT helper path. Control transfers
/// are always handled by the invoking engine. All indices come from a validated body.
pub fn jit_operation(store: &mut WasmStore, owner: usize, defined_idx: usize, pc: usize,
    args: &[Val], fuel: &mut u64) -> Result<Option<Val>> {
    let inst = store.instances.get(owner).ok_or(UndefinedElement)?;
    let code = inst.module.code.get(defined_idx).ok_or(UndefinedElement)?;
    let ins = *code.code.get(pc).ok_or(HostException)?;
    let signature = crate::jit::helper_signature(&inst.module, ins).ok_or(HostException)?;
    check_values(args, signature.params())?;
    match ins {
        Instr::Numeric(op) => {
            let mut s = FlatStack::default();
            for &v in args { s.push(v); }
            numeric(&mut s, op)?;
            Ok(Some(s.pop(crate::validate::numeric_type(op).1)))
        }
        Instr::Bulk(op, a, b) => {
            let mut s = FlatStack::default();
            for &v in args { s.push(v); }
            bulk(&mut s, store, owner, op, a as usize, b as usize, fuel)?;
            let ty = match op { 0..=3 | 15 | 16 => ValType::I32, 4..=7 => ValType::I64, _ => return Ok(None) };
            Ok(Some(s.pop(ty)))
        }
        Instr::MemoryAt(op, i, offset) => {
            let mut s = FlatStack::default();
            for &v in args { s.push(v); }
            memory(&mut s, &mut store.memories[inst.memories[i as usize]].bytes, op, offset)?;
            Ok((op < 0x36).then(|| s.pop(crate::validate::memory_type(op).0)))
        }
        Instr::SimdImm(op, imm) => {
            let (i, offset) = if matches!(op.form, SimdForm::MemoryAt) { code.mem_args[imm as usize] } else { (0, imm) };
            let mask = if op.opcode == 13 { &code.consts_v128[imm as usize] } else { &[0; 16] };
            let mem = if simd::alignment(op.opcode).is_some() { &mut store.memories[inst.memories[i as usize]].bytes[..] } else { &mut [] };
            simd::execute(op.opcode, offset, op.lane, mask, args, mem)
        }
        _ => Err(HostException.into())
    }
}
