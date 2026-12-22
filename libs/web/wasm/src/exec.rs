use crate::ir::*;
use crate::jit::JitCallOutcome;
use crate::threads::{self, ATOMIC};
use crate::store::{region, Body, ExecutionHost, Slots, WasmMemory};
use crate::{simd, FuncAddr, Result, TrapKind, Val, ValType, WasmStore, PAGE_SIZE};
use std::cell::Cell;
use std::sync::Arc;
use TrapKind::*;

#[path = "flat_stack.rs"]
mod flat_stack;
#[path = "gc.rs"]
pub(crate) mod gc;
use flat_stack::FlatStack;

struct WasmFrame {
    code: Arc<CompiledFunc>,
    owner: usize,
    locals_base: usize,
    op_base: usize,
    wide_base: usize,
    pc: usize,
    resume: Option<(usize, Arc<[ValType]>)>,
}

pub enum Step { Host { id: u64, args: Vec<Val>, signature: Arc<FuncType> }, Done(Vec<Val>) }

pub struct Invocation {
    stack: FlatStack,
    frames: Vec<WasmFrame>,
    depth: usize,
    root: Arc<FuncType>,
    next_call: Option<FuncAddr>,
    awaiting: Option<Arc<FuncType>>,
    uncaught: Option<Val>,
}

/// Owned continuation for a promise-returning host call. The embedder keeps
/// its frames rooted until settlement. Either settlement consumes the handle,
/// so no reaction can resume a second time or replay the call.
pub struct SuspendedInvocation(Invocation);

impl SuspendedInvocation {
    pub fn invocation(&self) -> &Invocation { &self.0 }
    pub fn resume(mut self, results: &[Val]) -> Result<Invocation> {
        self.0.resume(results)?;
        Ok(self.0)
    }
    pub fn resume_throw(mut self, store: &mut WasmStore, exception: Val) -> Result<Invocation> {
        self.0.resume_throw(store, exception)?;
        Ok(self.0)
    }
}

fn check_values(args: &[Val], types: &[ValType]) -> Result<()> {
    if args.iter().map(|v| v.ty()).eq(types.iter().copied()) { Ok(()) } else { Err(HostException.into()) }
}

// Check out buffers by value. Suspended and reentrant invocations each own
// their live frames. Keep one spare per thread even when calls move threads.
thread_local! {
    static SPARE_STACKS: Cell<Option<(FlatStack, Vec<WasmFrame>)>> = const { Cell::new(None) };
}

impl Drop for Invocation {
    fn drop(&mut self) {
        self.stack.clear();
        self.frames.clear();
        let _ = SPARE_STACKS.try_with(|spare| {
            spare.set(Some((std::mem::take(&mut self.stack), std::mem::take(&mut self.frames))));
        });
    }
}

impl Invocation {
    pub fn new(store: &WasmStore, func: FuncAddr, args: &[Val]) -> Result<Self> {
        Self::with_limits(store, func, args, store.limits.max_call_depth, store.limits.max_value_stack)
    }

    fn with_limits(store: &WasmStore, func: FuncAddr, args: &[Val], depth: usize, limit: usize) -> Result<Self> {
        let f = store.functions.get(func).ok_or(HostException)?;
        match &f.body {
            Body::Host(_) => check_values(args, &f.ty.params)?,
            Body::Wasm(owner, index, _) if !store.matches_arguments(*owner, *index, args) => return Err(HostException.into()),
            Body::Wasm(..) => {}
        }
        if args.len() > limit { return Err(CallStackExhausted.into()); }
        // Warm a short call chain. Reserve the actual frame on entry, so even an
        // open call graph doesn't allocate the entire stack budget up front.
        let (slots, depth, tagged, vectors) = match &f.body {
            Body::Host(_) => (args.len().max(f.ty.results.len()), 0, true, true),
            Body::Wasm(_, _, code) => {
                let frames = if code.can_call { depth.min(16) } else { 1 };
                let slots = code.local_types.len() + code.max_operands;
                (slots.saturating_mul(frames).min(4096), frames, code.uses_tagged, code.uses_vectors)
            }
        };
        let (mut stack, mut frames) = SPARE_STACKS.try_with(Cell::take).ok().flatten().unwrap_or_default();
        frames.try_reserve(depth).map_err(|_| CallStackExhausted)?;
        stack.reserve(slots.min(limit).max(args.len()), tagged, vectors)?;
        for &v in args { stack.push(v); }
        Ok(Self { stack, frames, depth: 0, root: f.ty.clone(), next_call: Some(func), awaiting: None, uncaught: None })
    }

    /// Only a call stopped at Step::Host may be transferred to a promise.
    pub fn suspend(self) -> Result<SuspendedInvocation> {
        if self.awaiting.is_none() { return Err(HostException.into()); }
        Ok(SuspendedInvocation(self))
    }

    pub fn resume(&mut self, results: &[Val]) -> Result<()> {
        check_values(results, &self.awaiting.as_ref().ok_or(HostException)?.results)?;
        self.stack.reserve(self.stack.words.len() + results.len(), results.iter().any(|v| v.ty().is_ref() || v.ty() == ValType::V128),
            results.iter().any(|v| v.ty() == ValType::V128))?;
        self.awaiting = None;
        for &v in results { self.stack.push(v); }
        Ok(())
    }

    /// An imported function threw an exception instead of returning values.
    pub fn resume_throw(&mut self, store: &mut WasmStore, exception: Val) -> Result<()> {
        let tag = store.gc.thrown(exception)?.0.clone();
        self.awaiting.take().ok_or(HostException)?;
        self.unwind(store, tag, Some(exception), store.limits.max_value_stack)
    }

    /// Reference carried by the last UncaughtException trap, valid until the next collection.
    pub fn uncaught(&self) -> Option<Val> { self.uncaught }

    fn unwind(&mut self, store: &mut WasmStore, thrown: Arc<crate::WasmTag>, mut reference: Option<Val>, limit: usize) -> Result<()> {
        let stack = &mut self.stack;
        // A direct throw leaves its payload on the stack. Materialize the exception
        // only for a reference catch or when the value escapes to the host.
        while self.depth != 0 {
            let f = &mut self.frames[self.depth - 1];
            let inst = &store.instances[f.owner];
            // The saved PC follows the throwing instruction or suspended call.
            let handler = f.code.handlers.iter().rev()
                .filter(|h| h.start < f.pc && f.pc <= h.end)
                .flat_map(|h| &h.catches)
                .find(|(tag, _, _)| tag.is_none_or(|t| Arc::ptr_eq(&thrown, &inst.tags[t as usize])));
            if let Some((tag, target, with_ref)) = handler {
                let base = f.op_base + target.height;
                if base + target.arity > limit { return Err(CallStackExhausted.into()); }
                if let Some(r) = reference {
                    stack.keep(base, 0, None);
                    if tag.is_some() {
                        for &v in store.gc.thrown(r)?.1 { stack.push(v); }
                    }
                } else {
                    if *with_ref {
                        let payload = stack.peek_values(thrown.params());
                        reference = Some(store.gc.exception(thrown, payload, store.limits)?);
                    }
                    stack.keep(base, target.arity - usize::from(*with_ref), None);
                }
                if *with_ref { stack.push(reference.unwrap()); }
                f.pc = target.pc as usize;
                f.resume = None;
                return Ok(());
            }
            self.depth -= 1;
        }
        self.uncaught = Some(match reference {
            Some(r) => r,
            None => {
                let payload = stack.peek_values(thrown.params());
                store.gc.exception(thrown, payload, store.limits)?
            }
        });
        stack.clear();
        Err(UncaughtException.into())
    }

    pub fn frame_owners(&self) -> impl Iterator<Item = usize> + '_ {
        self.frames[..self.depth].iter().map(|frame| frame.owner)
    }
    pub fn visit_references(&self, mut visit: impl FnMut(Val)) {
        if let Some(v) = self.uncaught { visit(v); }
        self.stack.visit_references(visit);
    }

    pub fn run(&mut self, store: &mut WasmStore, fuel: &mut u64, mut allow_growth: impl FnMut(usize) -> bool) -> Result<Step> {
        self.run_with_host(store, fuel, &mut allow_growth)
    }

    pub fn run_with_host(&mut self, store: &mut WasmStore, fuel: &mut u64, host: &mut impl ExecutionHost) -> Result<Step> {
        if self.awaiting.is_some() { return Err(HostException.into()); }
        let mut local_fuel = *fuel;
        let result = self.run_metered_inner(store, &mut local_fuel, store.limits.max_call_depth,
            store.limits.max_value_stack, true, host);
        *fuel = local_fuel;
        result
    }

    /// Executes a closed Wasm subtree on heap-backed frames using the caller's remaining limits.
    pub fn run_sub_interp(store: &mut WasmStore, func: FuncAddr, args: &[Val], fuel: &mut u64,
        max_call_depth: usize, max_value_stack: usize, allow_growth: &mut dyn FnMut(usize) -> bool) -> Result<Vec<Val>> {
        let mut invocation = Self::with_limits(store, func, args, max_call_depth, max_value_stack)?;
        match invocation.run_metered_inner(store, fuel, max_call_depth, max_value_stack, false, &mut |extra| allow_growth(extra))? {
            Step::Done(values) => Ok(values),
            Step::Host { .. } => Err(HostException.into()),
        }
    }

    fn run_metered_inner(&mut self, store: &mut WasmStore, local_fuel: &mut u64, max_call_depth: usize,
        limit: usize, allow_jit: bool, host: &mut impl ExecutionHost) -> Result<Step> {
        loop {
            let stack = &mut self.stack;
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
                            let mut scratch = [Val::I32(0); 6];
                            let args = stack.call_args(&ty.params, &mut scratch);
                            let outcome = jit.call_func(store, *owner, *defined_idx, &args, local_fuel,
                                max_call_depth - self.depth, limit - locals_base, &mut |extra| host.allow_growth(extra))?;
                            if !matches!(outcome, JitCallOutcome::FallbackToInterpreter) {
                                stack.keep(locals_base, 0, None);
                                if let Some(step) = self.restore_jit(store, outcome, &ty.results, local_fuel)? { return Ok(step); }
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
                        stack.reserve(op_base.saturating_add(code.max_operands).min(limit.saturating_add(1)),
                            code.uses_tagged, code.uses_vectors)?;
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
                            frame.resume = None;
                        } else {
                            self.frames.try_reserve(1).map_err(|_| CallStackExhausted)?;
                            self.frames.push(WasmFrame { code: code.clone(), owner: *owner, locals_base, op_base, wide_base, pc: 0, resume: None });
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

            if self.depth > max_call_depth { return Err(CallStackExhausted.into()); }
            if let Some((idx, types)) = frame.resume.take() {
                if let Some(jit) = store.instances[frame.owner].jit_module.clone().filter(|_| store.jit_eligible(frame.owner, idx)) {
                    let mut scratch = [Val::I32(0); 8];
                    let values = stack.call_args(&types, &mut scratch);
                    let outcome = jit.resume_func(store, frame.owner, idx, frame.pc, &values, local_fuel,
                        max_call_depth - self.depth + 1, limit - frame.locals_base, &mut |extra| host.allow_growth(extra))?;
                    if !matches!(outcome, JitCallOutcome::FallbackToInterpreter) {
                        let ty = frame.code.ty.clone();
                        stack.keep(frame.locals_base, 0, Some(frame.wide_base));
                        self.depth -= 1;
                        if let Some(step) = self.restore_jit(store, outcome, &ty.results, local_fuel)? { return Ok(step); }
                        continue;
                    }
                }
            }

            // Stop before the first unaffordable opcode, including in the middle of a
            // straight-line block. Only bill instructions actually entered on traps.
            let within_limit = frame.code.max_operands <= limit - frame.op_base;
            let edge = if within_limit { execute::<false>(frame, stack, store, local_fuel, limit, host) }
                else { execute::<true>(frame, stack, store, local_fuel, limit, host) };
            match edge? {
                Edge::Throw(tag) => {
                    let (thrown, reference) = if let Some(i) = tag {
                        let thrown = store.instances[frame.owner].tag(i);
                        // A catch_ref loop can allocate exceptions without any GC instructions.
                        if store.gc.due() { host.collect(store, self); }
                        (thrown, None)
                    } else {
                        let r = stack.pop(ValType::ExternRef);
                        (store.gc.thrown(r)?.0.clone(), Some(r))
                    };
                    self.unwind(store, thrown, reference, limit)?;
                }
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
                Edge::Gc(op, a, b) => {
                    let owner = frame.owner;
                    // Collect before consuming operands. The tagged stack still owns
                    // every intermediate, including the constructor's fields.
                    if store.gc.due() { host.collect(store, self); }
                    gc::execute(&mut self.stack, &store.instances[owner], &mut store.gc, store.limits,
                        local_fuel, op, a, b)?;
                }
                Edge::Bulk(op, a, b) => bulk(stack, store, frame.owner, op, a as usize, b as usize, local_fuel, host)?,
                Edge::Grow(addr) => {
                    let old = store.grow_with_host(addr, stack.pop_scalar(), host);
                    stack.words.push(grow_result(old, store.memories[addr].limits.addr));
                }
            }
        }
    }

    fn restore_jit(&mut self, store: &WasmStore, outcome: JitCallOutcome, results: &[ValType],
        fuel: &mut u64) -> Result<Option<Step>> {
        match outcome {
            JitCallOutcome::Done(values) => {
                check_values(&values, results)?;
                if self.depth == 0 { return Ok(Some(Step::Done(values))); }
                for v in values { self.stack.push(v); }
            }
            JitCallOutcome::Suspend { addr, args, frames } => {
                self.frames.truncate(self.depth);
                self.frames.try_reserve(frames.len()).map_err(|_| CallStackExhausted)?;
                for f in frames.into_iter().rev() {
                    let code = store.instances[f.owner].module.defined_funcs()[f.index].clone();
                    let locals_base = self.stack.words.len();
                    let op_base = locals_base + code.local_types.len();
                    self.stack.reserve(op_base + code.max_operands, code.uses_tagged, code.uses_vectors)?;
                    self.frames.push(WasmFrame { code, owner: f.owner, locals_base, op_base, wide_base: self.stack.wide.len(),
                        pc: f.pc, resume: Some((f.index, f.resume_types)) });
                    for v in f.live { self.stack.push(v); }
                }
                self.depth = self.frames.len();
                let f = store.functions.get(addr).ok_or(UndefinedElement)?;
                if let Body::Host(id) = f.body {
                    // Transfer the owned arguments straight to the host.
                    charge(fuel, 1)?;
                    self.awaiting = Some(f.ty.clone());
                    return Ok(Some(Step::Host { id, args, signature: f.ty.clone() }));
                }
                for v in args { self.stack.push(v); }
                self.next_call = Some(addr);
            }
            JitCallOutcome::FallbackToInterpreter => unreachable!(),
        }
        Ok(None)
    }
}

enum Edge { Throw(Option<u32>), Gc(u8, u32, u32), Call(FuncAddr), TailCall(FuncAddr), Return, Bulk(u8, u32, u32), Grow(usize) }

/// The callee of call_indirect: past the table end is an undefined element, null is uninitialized.
fn indirect(stack: &mut FlatStack, store: &WasmStore, owner: usize, ty: u32, table: u32) -> Result<FuncAddr> {
    let inst = &store.instances[owner];
    let entry = store.tables[inst.tables[table as usize]].elements.get(stack.n()).ok_or(UndefinedElement)?;
    let Val::FuncRef(Some(addr)) = *entry else { return Err(UninitializedElement.into()) };
    if !store.matches_signature(addr, owner, ty) { return Err(IndirectCallTypeMismatch.into()); }
    Ok(addr)
}

fn memory_zero<'a>(memories: &'a mut Slots<WasmMemory>, addr: Option<usize>,
    host: &'a mut impl ExecutionHost) -> Result<&'a mut [u8]> {
    match addr {
        Some(addr) => memories[addr].data(host, addr),
        None => Ok(&mut []),
    }
}

fn execute<const CHECK_LIMIT: bool>(frame: &mut WasmFrame, stack: &mut FlatStack,
    store: &mut WasmStore, fuel: &mut u64, limit: usize, host: &mut impl ExecutionHost) -> Result<Edge> {
    let func = &frame.code;
    // Consume a fuel-bounded slice. Its remaining length gives the next
    // PC on a branch, call or trap without a second per-instruction cursor.
    let mut start = frame.pc;
    let mut end = start;
    let mut ops: &[Instr] = &[];
    let result = (|| {
        let inst = &store.instances[frame.owner];
        // Calls and growth leave execute. Reborrow after a whole-store lookup
        // or an access to another memory, which may alias this one via imports.
        let addr0 = func.uses_memory_zero.then(|| inst.memories[0]);
        let mut mem0 = memory_zero(&mut store.memories, addr0, host)?;
        'blocks: loop {
            end = (start + (*fuel).min(256) as usize).min(func.code.len());
            ops = &func.code[start..end];
            if ops.is_empty() { return Err(BudgetExceeded.into()); }
            macro_rules! branch {
                ($dest:expr) => {{
                    let dest = $dest;
                    *fuel -= (end - start - ops.len()) as u64;
                    start = dest;
                    continue 'blocks;
                }};
            }
            while let Some((&ins, tail)) = ops.split_first() {
                ops = tail;
                match ins {
                    Instr::Trap => return Err(Unreachable.into()),
                    Instr::TryTable(_) => {}
                    Instr::Throw(i) => return Ok(Edge::Throw(Some(i))),
                    Instr::ThrowRef => return Ok(Edge::Throw(None)),
                    Instr::Gc(op, a, b) => return Ok(Edge::Gc(op, a, b)),
                    Instr::Cast(op, i, branch) => {
                        let ty = func.cast_types[i as usize];
                        let value = stack.pop(ty.storage(&inst.module.types));
                        let matched = store.matches_value(value, &inst.module.types, ty);
                        mem0 = memory_zero(&mut store.memories, addr0, host)?;
                        if op < 22 {
                            stack.words.push(u64::from(matched));
                        } else {
                            if op < 24 && !matched { return Err(CastFailure.into()); }
                            stack.push(value);
                            if op >= 24 && matched == (op == 24) {
                                let target = func.branches[branch as usize];
                                stack.keep(frame.op_base + target.height, target.arity, None);
                                branch!(target.pc as usize);
                            }
                        }
                    }
                    Instr::If(dest) | Instr::JumpIf(dest) => {
                        if (stack.n() == 0) == matches!(ins, Instr::If(_)) { branch!(dest as usize); }
                    }
                    Instr::Jump(dest) => branch!(dest as usize),
                    Instr::Br(i) | Instr::BrIf(i) | Instr::BrOnNull(i) | Instr::BrOnNonNull(i) => {
                        if matches!(ins, Instr::BrOnNull(_) | Instr::BrOnNonNull(_)) {
                            let null = stack.ref_is_null();
                            if null { stack.drop_slot(); }
                            if null != matches!(ins, Instr::BrOnNull(_)) { continue; }
                        }
                        if matches!(ins, Instr::BrIf(_)) && stack.n() == 0 { continue; }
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
                    Instr::CallRef(ty) | Instr::TailCallRef(ty) => {
                        let Val::FuncRef(Some(addr)) = stack.pop(ValType::FuncRef) else { return Err(NullFunction.into()) };
                        if !store.matches_signature(addr, frame.owner, ty) { return Err(IndirectCallTypeMismatch.into()); }
                        return Ok(if matches!(ins, Instr::CallRef(_)) { Edge::Call(addr) } else { Edge::TailCall(addr) });
                    }
                    Instr::AsNonNull => if stack.ref_is_null() { return Err(NullReference.into()); },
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
                    Instr::RefEq => {
                        let b = stack.pop(ValType::ExternRef);
                        let a = stack.pop(ValType::ExternRef);
                        stack.words.push(u64::from(a == b));
                    }
                    Instr::IsNull => { let null = stack.pop_ref_is_null(); stack.words.push(u64::from(null)); }
                    Instr::Table(op, i) => {
                        let table = &mut store.tables[inst.tables[i as usize]];
                        let val = (op == 0x26).then(|| stack.pop(table.ty.element));
                        let entry = table.elements.get_mut(stack.n()).ok_or(TableOutOfBounds)?;
                        if let Some(v) = val { *entry = v; } else { stack.push(*entry); }
                    }
                    Instr::I32Load(offset) => {
                        let slot = stack.words.last_mut().unwrap();
                        *slot = u32::from_le_bytes(load(mem0, *slot, u64::from(offset))?) as u64;
                    }
                    Instr::I32Store(offset) => {
                        let value = stack.pop_scalar() as u32;
                        let addr = stack.pop_scalar();
                        save(mem0, addr, u64::from(offset), value.to_le_bytes())?;
                    }
                    Instr::I32Load8U(offset) => {
                        let top = stack.words.last_mut().unwrap();
                        let at = address(*top, u64::from(offset), 1, mem0.len())?.start;
                        *top = u64::from(mem0[at]);
                    }
                    Instr::I32Store8(offset) => {
                        let value = stack.pop_scalar() as u8;
                        let at = address(stack.pop_scalar(), u64::from(offset), 1, mem0.len())?.start;
                        mem0[at] = value;
                    }
                    Instr::Memory(op, imm) => match op {
                        0x3f => {
                            stack.words.push((store.memories[inst.memories[imm as usize]].byte_len() / PAGE_SIZE) as u64);
                            mem0 = memory_zero(&mut store.memories, addr0, host)?;
                        }
                        0x40 => return Ok(Edge::Grow(inst.memories[imm as usize])),
                        _ => memory(stack, mem0, op, u64::from(imm))?,
                    },
                    Instr::MemoryAt(op @ ATOMIC.., mem, i) => {
                        let signature = threads::atomic_signature(&inst.module, ins).ok_or(HostException)?;
                        let base = stack.words.len() - signature.params().len();
                        let result = threads::execute(&mut store.memories, inst, host, op, mem, func.consts_u64[i as usize],
                            &stack.words[base..])?;
                        stack.words.truncate(base);
                        if let Some(word) = result { stack.words.push(word); }
                        mem0 = memory_zero(&mut store.memories, addr0, host)?;
                    }
                    Instr::MemoryAt(op, mem, i) => {
                        let addr = inst.memories[mem as usize];
                        scalar_at(stack, &mut store.memories[addr], host, addr, op, func.consts_u64[i as usize])?;
                        mem0 = memory_zero(&mut store.memories, addr0, host)?;
                    }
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
                                let vector = load(mem0, *stack.words.last().unwrap(), u64::from(imm))?;
                                stack.replace_address_with_vector(vector);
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
                            SimdForm::Other | SimdForm::MemoryAt | SimdForm::Memory64 => {
                                let (mem, imm) = func.simd_immediate(op, imm);
                                let types = simd::signature_for(op.opcode, matches!(op.form, SimdForm::Memory64)).unwrap().0;
                                let mut args = [Val::I32(0); 3];
                                for (dst, &ty) in args.iter_mut().zip(types).rev() { *dst = stack.pop(ty); }
                                let args = &args[..types.len()];
                                let result = if matches!(op.form, SimdForm::Other) {
                                    simd::execute(op.opcode, imm, op.lane, &[0;16], args, mem0)?
                                } else {
                                    let addr = inst.memories[mem as usize];
                                    let v = vector_at(&mut store.memories[addr], host, addr, op, imm, args)?;
                                    mem0 = memory_zero(&mut store.memories, addr0, host)?;
                                    v
                                };
                                if let Some(v) = result { stack.push(v); }
                            }
                        }
                    }
                }
                if CHECK_LIMIT && stack.words.len() > limit { return Err(CallStackExhausted.into()); }
            }
            branch!(end);
        }
    })();
    frame.pc = end - ops.len();
    *fuel -= (frame.pc - start) as u64;
    result
}

#[inline]
fn binary32(stack: &mut FlatStack, op: impl FnOnce(i32, i32) -> i32) {
    let b = stack.pop_scalar() as i32;
    let a = stack.words.last_mut().unwrap();
    *a = op(*a as i32, b) as u32 as u64;
}

fn grow_result(old: Option<u64>, addr: ValType) -> u64 {
    old.unwrap_or(if addr == ValType::I64 { u64::MAX } else { u64::from(u32::MAX) })
}

#[inline(always)]
#[cfg_attr(relax, relax::no_panic, relax::no_alloc)]
#[cfg_attr(relax, relax::ensures(Ok(r) => r.start <= r.end && r.end <= max && r.end - r.start == len))]
pub(crate) fn address(base: u64, offset: u64, len: usize, max: usize) -> Result<std::ops::Range<usize>> {
    match base.checked_add(offset) {
        Some(addr) if addr <= max as u64 => region(addr as usize, len, max, MemoryOutOfBounds),
        _ => Err(MemoryOutOfBounds.into()),
    }
}

/// The `N` bytes at `base + offset`, or an out-of-bounds trap.
/// Inlined with `address`, so the slice needs no second check.
#[inline(always)]
#[cfg_attr(relax, relax::no_panic, relax::no_alloc)]
fn load<const N: usize>(bytes: &[u8], base: u64, offset: u64) -> Result<[u8; N]> {
    let range = address(base, offset, N, bytes.len())?;
    Ok(bytes[range].try_into().unwrap())
}

/// Write `value` at `base + offset`, all of it or an out-of-bounds trap.
#[inline(always)]
#[cfg_attr(relax, relax::no_panic, relax::no_alloc)]
fn save<const N: usize>(bytes: &mut [u8], base: u64, offset: u64, value: [u8; N]) -> Result<()> {
    let range = address(base, offset, N, bytes.len())?;
    bytes[range].copy_from_slice(&value);
    Ok(())
}

fn as_i32(v: Val) -> i32 { if let Val::I32(n) = v { n } else { unreachable!() } }

fn charge(fuel: &mut u64, amount: u64) -> Result<()> {
    if *fuel < amount { *fuel=0; return Err(BudgetExceeded.into()); }
    *fuel-=amount; Ok(())
}
fn scalar_at(stack: &mut FlatStack, mem: &mut WasmMemory, host: &mut impl ExecutionHost, addr: usize,
    op: u8, offset: u64) -> Result<()> {
    if mem.shared().is_none() { return memory(stack, mem.data(host, addr)?, op, offset); }
    let base = stack.words.len() - 1 - usize::from(op >= 0x36);
    let len = 1 << crate::validate::memory_type(op).1;
    let range = address(stack.words[base], offset, len, mem.byte_len())?;
    stack.words[base] = 0;
    mem.access(host, addr, range, |bytes| memory(stack, bytes, op, 0))
}

fn vector_at(mem: &mut WasmMemory, host: &mut impl ExecutionHost, addr: usize,
    op: SimdOp, offset: u64, args: &[Val]) -> Result<Option<Val>> {
    if mem.shared().is_none() {
        return simd::execute(op.opcode, offset, op.lane, &[0;16], args, mem.data(host, addr)?);
    }
    let base = match args[0] {
        Val::I32(n) => n as u32 as u64, Val::I64(n) => n as u64, _ => return Err(HostException.into()),
    };
    let len = 1 << simd::alignment(op.opcode).ok_or(HostException)?;
    let range = address(base, offset, len, mem.byte_len())?;
    let mut local = [Val::I32(0); 2];
    local[..args.len()].copy_from_slice(args);
    local[0] = args[0].ty().zero();
    mem.access(host, addr, range, |bytes| simd::execute(op.opcode, 0, op.lane, &[0;16], &local[..args.len()], bytes))
}

fn memory(stack: &mut FlatStack, bytes: &mut [u8], op: u8, offset: u64) -> Result<()> {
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
fn bulk(s:&mut FlatStack, store:&mut WasmStore, id:usize, op:u8, a:usize, b:usize, fuel:&mut u64,
    host: &mut impl ExecutionHost) -> Result<()> {
    let inst=&mut store.instances[id];
    match op {
        0..=7=>{
            let top=s.words.last_mut().unwrap();
            *top=convert(*top,op,true)?;
        }
        8=>{
            let n=s.n(); let src=s.n(); let dst=s.n();
            let addr = inst.memories[b];
            let mem = &mut store.memories[addr];
            let data=inst.data_segment(a);
            let (to,from)=(region(dst,n,mem.byte_len(),MemoryOutOfBounds)?,region(src,n,data.len(),MemoryOutOfBounds)?);
            charge(fuel,n as u64/64)?;
            let source = &data[from];
            mem.write_chunks(host, addr, to, |off, out| out.copy_from_slice(&source[off..off+out.len()]))?;
        }
        10=>{
            let n=s.n(); let src=s.n(); let dst=s.n();
            let (to,from)=(inst.memories[a],inst.memories[b]);
            let dest=region(dst,n,store.memories[to].byte_len(),MemoryOutOfBounds)?;
            let source=region(src,n,store.memories[from].byte_len(),MemoryOutOfBounds)?;
            charge(fuel,n as u64/64)?;
            let shared = store.memories[from].shared().is_some() || store.memories[to].shared().is_some();
            if !shared && from == to {
                store.memories[to].data(host, to)?.copy_within(source, dst);
            } else if !shared && store.memories[from].external_len.is_none() {
                let (out, input) = store.memories.pair(to, from);
                out.data(host, to)?[dest].copy_from_slice(&input.bytes[source]);
            } else if !shared && store.memories[to].external_len.is_none() {
                let bytes = host.buffer(from).ok_or(HostException)?;
                store.memories[to].bytes[dest].copy_from_slice(&bytes[source]);
            } else {
                // Hold at most one memory lock/host borrow. Copy backwards on
                // overlap even when two import slots point to one shared block.
                let mut scratch = [0; 4096];
                for done in (0..n).step_by(scratch.len()) {
                    let len = (n - done).min(scratch.len());
                    let at = if dst > src { n - done - len } else { done };
                    store.memories[from].access(host, from, src+at..src+at+len,
                        |bytes| { scratch[..len].copy_from_slice(bytes); Ok(()) })?;
                    store.memories[to].access(host, to, dst+at..dst+at+len,
                        |bytes| { bytes.copy_from_slice(&scratch[..len]); Ok(()) })?;
                }
            }
        }
        11=>{
            let n=s.n(); let val=s.n(); let dst=s.n();
            let addr = inst.memories[a];
            let mem = &mut store.memories[addr];
            let to=region(dst,n,mem.byte_len(),MemoryOutOfBounds)?;
            charge(fuel,n as u64/64)?;
            mem.write_chunks(host, addr, to, |_, out| out.fill(val as u8))?;
        }
        9=>inst.live_data[a]=false,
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
            let n=u32::try_from(s.pop_scalar()).ok();
            let tab=inst.tables[a]; let ty=store.tables[tab].ty;
            let v=s.pop(ty.element);
            let old=n.and_then(|delta| store.grow_table_with_host(tab,delta,v,host));
            s.words.push(grow_result(old.map(u64::from),ty.limits.addr));
        }
        16=>s.words.push(store.tables[inst.tables[a]].elements.len() as u64),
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
fn convert(bits:u64, op:u8, saturating:bool) -> Result<u64> {
    let n=if op&2==0 {f32::from_bits(bits as u32) as f64}else{f64::from_bits(bits)};
    let n=n.trunc(); let wide=op>=4; let unsigned=op&1!=0;
    if !saturating {
        if n.is_nan() {return Err(InvalidConversionToInt.into());}
        let pow=if wide {64}else{32};
        let upper=2f64.powi(pow-i32::from(!unsigned));
        if n>=upper || n<(if unsigned {0.0}else{-upper}) {return Err(IntOverflow.into());}
    }
    Ok(match (wide,unsigned) {
        (true,true)=>n as u64,(true,false)=>n as i64 as u64,
        (false,true)=>n as u32 as u64,(false,false)=>n as i32 as u32 as u64,
    })
}
fn numeric(s:&mut FlatStack,op:u8) -> Result<()> {
    // Both operands are validated scalar words. Binary operations consume
    // the right word, and all results overwrite the remaining top slot.
    let b=*s.words.last().unwrap();
    let mut left=|| {s.pop_scalar(); *s.words.last().unwrap()};
    macro_rules! integer {
        ($ty:ty,$u:ty,$un:literal,$bin:literal) => {{
            let y=b as $ty;
            let z=if op<$bin {
                (match op-$un {0=>y.leading_zeros(),1=>y.trailing_zeros(),_=>y.count_ones()}) as $ty
            } else {
                let x=left() as $ty; let (u,v)=(x as $u,y as $u);
                match op-$bin {
                    0=>x.wrapping_add(y),1=>x.wrapping_sub(y),2=>x.wrapping_mul(y),
                    3..=6 if y==0=>return Err(IntDivideByZero.into()),
                    3=>x.checked_div(y).ok_or(IntOverflow)?,4=>(u/v) as $ty,5=>x.wrapping_rem(y),6=>(u%v) as $ty,
                    7=>x&y,8=>x|y,9=>x^y,10=>x.wrapping_shl(y as u32),11=>x.wrapping_shr(y as u32),
                    12=>u.wrapping_shr(y as u32) as $ty,13=>x.rotate_left(y as u32),_=>x.rotate_right(y as u32),
                }
            }; u64::from(z as $u)
        }}
    }
    macro_rules! floats {
        ($ty:ty,$u:ty,$base:literal) => {{
            let y=<$ty>::from_bits(b as $u);
            let z=match op-$base {
                0=>y.abs(),1=>-y,
                // Host rounding can preserve signaling NaNs. Wasm requires a quiet result.
                2..=5 if y.is_nan()=><$ty>::NAN,
                2=>y.ceil(),3=>y.floor(),4=>y.trunc(),5=>y.round_ties_even(),6=>y.sqrt(),
                k=>{let x=<$ty>::from_bits(left() as $u); match k {
                    7=>x+y,8=>x-y,9=>x*y,10=>x/y,11|12 if x.is_nan()||y.is_nan()=><$ty>::NAN,
                    11 if x==y=><$ty>::from_bits(x.to_bits()|y.to_bits()),
                    12 if x==y=><$ty>::from_bits(x.to_bits()&y.to_bits()),
                    11=>x.min(y),12=>x.max(y),_=>x.copysign(y),
                }}
            }; u64::from(z.to_bits())
        }}
    }
    let out=match op {
        0x45|0x50=>u64::from(b==0),
        0x46..=0x4f|0x51..=0x5a=>{
            let a=left(); let (x,y,k)=if op<0x50 {(a as i32 as i64,b as i32 as i64,op-0x46)}
                else {(a as i64,b as i64,op-0x51)};
            let (u,v)=(x as u64,y as u64);
            u64::from(match k {0=>x==y,1=>x!=y,2=>x<y,3=>u<v,4=>x>y,5=>u>v,6=>x<=y,7=>u<=v,8=>x>=y,_=>u>=v})
        }
        0x5b..=0x66=>{
            let a=left(); let (x,y,k)=if op<0x61 {(f32::from_bits(a as u32) as f64,f32::from_bits(b as u32) as f64,op-0x5b)}
                else {(f64::from_bits(a),f64::from_bits(b),op-0x61)};
            u64::from(match k {0=>x==y,1=>x!=y,2=>x<y,3=>x>y,4=>x<=y,_=>x>=y})
        }
        0x67..=0x78=>integer!(i32,u32,0x67,0x6a),0x79..=0x8a=>integer!(i64,u64,0x79,0x7c),
        0x8b..=0x98=>floats!(f32,u32,0x8b),0x99..=0xa6=>floats!(f64,u64,0x99),
        0xa7=>b as u32 as u64,
        0xa8..=0xab=>convert(b,op-0xa8,false)?,0xae..=0xb1=>convert(b,op-0xae+4,false)?,
        0xac=>b as i32 as i64 as u64,0xad=>b,
        0xb2=>(b as i32 as f32).to_bits() as u64,0xb3=>(b as u32 as f32).to_bits() as u64,
        0xb4=>(b as i64 as f32).to_bits() as u64,0xb5=>(b as f32).to_bits() as u64,
        0xb6=>(f64::from_bits(b) as f32).to_bits() as u64,
        0xb7=>(b as i32 as f64).to_bits(),0xb8=>(b as u32 as f64).to_bits(),
        0xb9=>(b as i64 as f64).to_bits(),0xba=>(b as f64).to_bits(),0xbb=>(f32::from_bits(b as u32) as f64).to_bits(),
        0xbc..=0xbf=>b,
        0xc0=>b as i8 as i32 as u32 as u64,0xc1=>b as i16 as i32 as u32 as u64,
        0xc2=>b as i8 as i64 as u64,0xc3=>b as i16 as i64 as u64,0xc4=>b as i32 as i64 as u64,
        _=>unreachable!(),
    };
    *s.words.last_mut().unwrap()=out; Ok(())
}

/// Shared semantics for individual operations on the JIT helper path. Control transfers
/// are always handled by the invoking engine. All indices come from a validated body.
pub fn jit_operation(store: &mut WasmStore, owner: usize, defined_idx: usize, pc: usize,
    args: &[Val], fuel: &mut u64) -> Result<Option<Val>> {
    let inst = store.instances.get(owner).ok_or(UndefinedElement)?;
    let code = inst.module.code.get(defined_idx).ok_or(UndefinedElement)?;
    let ins = *code.code.get(pc).ok_or(HostException)?;
    let signature = threads::operation_signature(&inst.module, ins).ok_or(HostException)?;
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
            bulk(&mut s, store, owner, op, a as usize, b as usize, fuel, &mut |_| true)?;
            Ok(signature.result.map(|ty| s.pop(ty)))
        }
        Instr::MemoryAt(op @ ATOMIC.., i, offset) => {
            let mut words = [0; 3];
            for (dst, &v) in words.iter_mut().zip(args) {
                *dst = match v {
                    Val::I32(n) => n as u32 as u64, Val::I64(n) => n as u64, _ => return Err(HostException.into()),
                };
            }
            let value = threads::execute(&mut store.memories, inst, &mut |_| true, op, i, code.consts_u64[offset as usize], &words)?;
            Ok(value.map(|word| match signature.result {
                Some(ValType::I64) => Val::I64(word as i64), _ => Val::I32(word as i32),
            }))
        }
        Instr::MemoryAt(op, i, offset) => {
            let mut s = FlatStack::default();
            for &v in args { s.push(v); }
            let addr = inst.memories[i as usize];
            scalar_at(&mut s, &mut store.memories[addr], &mut |_| true, addr, op, code.consts_u64[offset as usize])?;
            Ok(signature.result.map(|ty| s.pop(ty)))
        }
        Instr::SimdImm(op, imm) => {
            let (i, offset) = code.simd_immediate(op, imm);
            let mask = if op.opcode == 13 { &code.consts_v128[imm as usize] } else { &[0; 16] };
            if simd::alignment(op.opcode).is_some() {
                let addr = inst.memories[i as usize];
                vector_at(&mut store.memories[addr], &mut |_| true, addr, op, offset, args)
            } else {
                simd::execute(op.opcode, offset, op.lane, mask, args, &mut [])
            }
        }
        _ => Err(HostException.into())
    }
}

#[cfg(test)]
mod tests {
    use crate::{compile, wast, Invocation, Step, TrapKind, Val, WasmError, WasmStore};
    use std::sync::Arc;

    #[test]
    fn rounding_quiets_signaling_nans() {
        for (ty, pattern) in [("f32", "nan:0x200000"), ("f64", "nan:0x4000000000000")] {
            for op in ["floor", "ceil", "trunc", "nearest"] {
                let script = format!(r#"(module (func (export "round") (result {ty})
                    {ty}.const {pattern} {ty}.{op}))
                    (assert_return (invoke "round") ({ty}.const nan:arithmetic))"#);
                let result = wast::run_script(script.as_bytes());
                assert!(result.fatal.is_none());
                assert_eq!(result.checks.len(), 2);
                assert!(result.checks.iter().all(|c| c.status == wast::Status::Pass), "{ty}.{op}");
            }
        }
    }

    #[test]
    fn branch_fallthrough_preserves_fuel_and_operands_after_growth() {
        // The extra operand below the branch result requires BrIf with stack
        // unwinding on the taken path. Fall through across a fuel chunk.
        let guards = "i32.const 0 br_if 0 ".repeat(128);
        let bytes = wast::wat_to_wasm(&format!("(module (memory 1 2) (func (result i32)
            i32.const 0 i32.const 5 i32.store i32.const 7 i32.const 1 memory.grow
            {guards} drop i32.const 65536 i32.const 0 i32.load i32.store
            i32.const 65536 i32.load i32.add))")).unwrap();
        let mut store = WasmStore::default();
        let module = Arc::new(compile(&bytes, store.limits).unwrap());
        // Entry, six instructions, 128 guard pairs, then four instructions up to the store.
        let before_store = 1 + 6 + 2 * 128 + 4;
        for extra in [0, 5] {
            let id = store.instantiate(module.clone(), &[]).unwrap();
            let mut call = Invocation::new(&store, store.instances[id].funcs[0], &[]).unwrap();
            let mut fuel = before_store + extra;
            let result = call.run(&mut store, &mut fuel, |_| true);
            assert_eq!(fuel, 0);
            if extra == 0 {
                assert!(matches!(result, Err(WasmError::Trap(TrapKind::BudgetExceeded))));
                assert_eq!(store.memories[store.instances[id].memories[0]].bytes[65536], 0);
            } else {
                assert!(matches!(result, Ok(Step::Done(v)) if v == [Val::I32(12)]));
            }
        }
    }
}
