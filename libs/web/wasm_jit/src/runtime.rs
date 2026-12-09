//! Native entry, shared call scratch, and the standalone ABI host helpers.
use super::{Compiled, RelaxWasmJitModule, MAX_JIT_SLOTS};
use crate::stack::{current_native_stack_budget, MIN_COMPILE_STACK_BYTES};
use makepad_web_wasm::{
    jit::{jit_operation, JitCallOutcome},
    *,
};
use relax_backend::rir::{Reloc, Sym};
use std::any::Any;
use std::ffi::c_void;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{
    atomic::{AtomicU32, AtomicUsize, Ordering},
    Arc,
};

pub(crate) const TAIL: u32 = 0x8000_0001;
const TRAPS: [TrapKind; 12] = [
    TrapKind::Unreachable,
    TrapKind::IntDivideByZero,
    TrapKind::IntOverflow,
    TrapKind::InvalidConversionToInt,
    TrapKind::MemoryOutOfBounds,
    TrapKind::TableOutOfBounds,
    TrapKind::UndefinedElement,
    TrapKind::UninitializedElement,
    TrapKind::IndirectCallTypeMismatch,
    TrapKind::CallStackExhausted,
    TrapKind::BudgetExceeded,
    TrapKind::HostException,
];
pub(crate) fn status(trap: TrapKind) -> u32 {
    TRAPS.iter().position(|t| *t == trap).unwrap() as u32 + 1
}
type Result<T> = std::result::Result<T, WasmError>;

#[repr(C)]
pub(crate) struct JitFuncSlot {
    pub fast_ptr: AtomicUsize,
    pub frame_bytes: AtomicU32,
    _pad: u32,
}
impl Default for JitFuncSlot {
    fn default() -> Self {
        Self { fast_ptr: AtomicUsize::new(0), frame_bytes: AtomicU32::new(u32::MAX), _pad: 0 }
    }
}

#[repr(C)]
pub(crate) struct WasmJitCtx {
    pub mem0_base: *mut u8,
    pub mem0_len: u64,
    pub fuel: u64,
    pub depth_left: u64,
    pub value_stack_left: u64,
    pub native_stack_left: u64,
    pub status: u32,
    _pad: u32,
    runtime: *mut c_void,
    pub io_words: *mut u64,
    pub inst_funcs: *const JitFuncSlot,
    pub inst_func_addrs: *const usize,
    pub tail_addr: u64,
}

#[cfg(target_pointer_width = "64")]
const _: () = {
    use std::mem::{offset_of, size_of};
    assert!(size_of::<JitFuncSlot>() == 16);
    assert!(offset_of!(JitFuncSlot, fast_ptr) == 0);
    assert!(offset_of!(JitFuncSlot, frame_bytes) == 8);
    assert!(offset_of!(WasmJitCtx, mem0_base) == 0);
    assert!(offset_of!(WasmJitCtx, mem0_len) == 8);
    assert!(offset_of!(WasmJitCtx, fuel) == 16);
    assert!(offset_of!(WasmJitCtx, depth_left) == 24);
    assert!(offset_of!(WasmJitCtx, value_stack_left) == 32);
    assert!(offset_of!(WasmJitCtx, native_stack_left) == 40);
    assert!(offset_of!(WasmJitCtx, status) == 48);
    assert!(offset_of!(WasmJitCtx, runtime) == 56);
    assert!(offset_of!(WasmJitCtx, io_words) == 64);
    assert!(offset_of!(WasmJitCtx, inst_funcs) == 72);
    assert!(offset_of!(WasmJitCtx, inst_func_addrs) == 80);
    assert!(offset_of!(WasmJitCtx, tail_addr) == 88);
    assert!(size_of::<WasmJitCtx>() == 96);
};

struct Runtime<'a> {
    store: &'a mut WasmStore,
    owner: usize,
    allow_growth: &'a mut dyn FnMut(usize) -> bool,
    words: Box<[u64]>,
    panic: Option<Box<dyn Any + Send>>,
}

fn read_value(words: &[u64], ty: ValType) -> Val {
    let w = words[0];
    match ty {
        ValType::I32 => Val::I32(w as i32),
        ValType::I64 => Val::I64(w as i64),
        ValType::F32 => Val::F32(f32::from_bits(w as u32)),
        ValType::F64 => Val::F64(f64::from_bits(w)),
        ValType::FuncRef => Val::FuncRef((w != u64::MAX).then_some(w as usize)),
        ValType::ExternRef => Val::ExternRef((w != u64::MAX).then_some(w as u32)),
        ValType::V128 => {
            let mut v = [0; 16];
            v[..8].copy_from_slice(&w.to_le_bytes());
            v[8..].copy_from_slice(&words[1].to_le_bytes());
            Val::V128(v)
        }
    }
}

fn values<'a>(mut words: &'a [u64], types: &'a [ValType]) -> impl Iterator<Item = Val> + 'a {
    types.iter().map(move |&ty| {
        let v = read_value(words, ty);
        words = &words[1 + usize::from(ty == ValType::V128)..];
        v
    })
}

fn decode(words: &[u64], types: &[ValType]) -> Vec<Val> {
    values(words, types).collect()
}

fn encode(words: &mut [u64], values: &[Val]) {
    let mut at = 0;
    for &v in values {
        match v {
            Val::V128(v) => {
                words[at] = u64::from_le_bytes(v[..8].try_into().unwrap());
                at += 1;
                words[at] = u64::from_le_bytes(v[8..].try_into().unwrap());
            }
            Val::I32(x) => words[at] = u64::from(x as u32),
            Val::I64(x) => words[at] = x as u64,
            Val::F32(x) => words[at] = u64::from(x.to_bits()),
            Val::F64(x) => words[at] = x.to_bits(),
            Val::FuncRef(f) => words[at] = f.map_or(u64::MAX, |a| a as u64),
            Val::ExternRef(r) => words[at] = r.map_or(u64::MAX, u64::from),
        }
        at += 1;
    }
}

fn bind(ctx: &mut WasmJitCtx, rt: &mut Runtime<'_>, owner: usize) {
    let inst = &rt.store.instances[owner];
    rt.owner = owner;
    ctx.inst_func_addrs = inst.funcs.as_ptr();
    ctx.io_words = rt.words.as_mut_ptr();
    let mem = inst.memories.first().and_then(|&i| rt.store.memories.get_mut(i));
    (ctx.mem0_base, ctx.mem0_len) = mem
        .filter(|m| !m.bytes.is_empty())
        .map_or((std::ptr::null_mut(), 0), |m| (m.bytes.as_mut_ptr(), m.bytes.len() as u64));
}

fn call_entry(ctx: &mut WasmJitCtx, rt: &mut Runtime<'_>, jit: &RelaxWasmJitModule, code: &Compiled) {
    type Entry = relax_backend::host_fn_ptr!(fn(*mut WasmJitCtx) -> u32);
    let saved_runtime = ctx.runtime;
    ctx.runtime = std::ptr::from_mut(rt).cast();
    ctx.inst_funcs = jit.slots.as_ptr();
    jit.stats.jit_calls.fetch_add(1, Ordering::Relaxed);
    // SAFETY: lower emits this standalone signature for both thunks and io-only bodies. The
    // borrowed code owns the mapping. The caller checked the frame and scratch requirements.
    unsafe {
        let entry: Entry = std::mem::transmute(code.entry.code.ptr());
        entry(ctx);
    }
    ctx.runtime = saved_runtime;
}

pub(super) fn enter(
    jit: &RelaxWasmJitModule,
    store: &mut WasmStore,
    owner: usize,
    idx: usize,
    args: &[Val],
    fuel: &mut u64,
    depth_left: usize,
    value_left: usize,
    allow_growth: &mut dyn FnMut(usize) -> bool,
) -> Result<JitCallOutcome> {
    let Some(instance) = store.instances.get(owner) else { return Err(TrapKind::UndefinedElement.into()) };
    let code = jit.module.defined_funcs().get(idx).ok_or(TrapKind::UndefinedElement)?;
    let attached =
        instance.jit_module().and_then(|module| (module.as_ref() as &dyn Any).downcast_ref::<RelaxWasmJitModule>());
    if !attached.is_some_and(|module| std::ptr::eq(module, jit))
        || !Arc::ptr_eq(&instance.module, &jit.module)
        || !store.jit_eligible(owner, idx)
        || instance.funcs.len() != jit.module.imported_funcs() + jit.cache.len()
    {
        return Ok(JitCallOutcome::FallbackToInterpreter);
    }
    if !args.iter().map(|v| v.ty()).eq(code.ty.params.iter().copied()) {
        return Err(TrapKind::HostException.into());
    }
    if args.iter().any(|v| matches!(v, Val::FuncRef(Some(a)) if *a == usize::MAX)) {
        return Ok(JitCallOutcome::FallbackToInterpreter);
    }
    if depth_left == 0 || code.local_types.len() > value_left {
        return Err(TrapKind::CallStackExhausted.into());
    }
    if *fuel == 0 {
        return Err(TrapKind::BudgetExceeded.into());
    }
    if code.local_types.len() + code.max_operands > value_left {
        return Ok(JitCallOutcome::FallbackToInterpreter);
    }
    let budget = current_native_stack_budget();
    if !jit.is_cached(idx) && budget < MIN_COMPILE_STACK_BYTES {
        return Ok(JitCallOutcome::FallbackToInterpreter);
    }
    let Some(compiled) = jit.compiled(idx) else { return Ok(JitCallOutcome::FallbackToInterpreter) };
    if budget < u64::from(compiled.entry_frame_bytes) {
        return Ok(JitCallOutcome::FallbackToInterpreter);
    }
    // A validated native frame has at most MAX_JIT_SLOTS operands. Each occupies at most two words.
    let mut rt = Runtime { store, owner, allow_growth, words: vec![0; MAX_JIT_SLOTS * 2].into(), panic: None };
    encode(&mut rt.words, args);
    let mut ctx = WasmJitCtx {
        mem0_base: std::ptr::null_mut(),
        mem0_len: 0,
        fuel: *fuel,
        depth_left: (depth_left - 1) as u64,
        value_stack_left: value_left as u64,
        native_stack_left: budget - u64::from(compiled.entry_frame_bytes),
        status: 0,
        _pad: 0,
        runtime: std::ptr::null_mut(),
        io_words: std::ptr::null_mut(),
        inst_funcs: std::ptr::null(),
        inst_func_addrs: std::ptr::null(),
        tail_addr: 0,
    };
    bind(&mut ctx, &mut rt, owner);
    call_entry(&mut ctx, &mut rt, jit, compiled);
    ctx.native_stack_left = budget; // the entry thunk and body have both returned
    let result = finish_tail(&mut ctx, &mut rt);
    *fuel = ctx.fuel;
    if let Some(panic) = rt.panic {
        std::panic::resume_unwind(panic);
    }
    result?;
    if ctx.status != 0 {
        return Err(TRAPS[(ctx.status - 1) as usize].clone().into());
    }
    Ok(JitCallOutcome::Done(decode(&rt.words, &code.ty.results)))
}

fn pay(ctx: &mut WasmJitCtx) -> Result<()> {
    ctx.fuel = ctx.fuel.checked_sub(1).ok_or(TrapKind::BudgetExceeded)?;
    Ok(())
}

fn indirect(rt: &Runtime<'_>, sig: usize, table: usize, elem: u64) -> Result<FuncAddr> {
    let inst = &rt.store.instances[rt.owner];
    let entry =
        rt.store.tables[inst.tables[table]].elements.get(elem as u32 as usize).ok_or(TrapKind::UndefinedElement)?;
    let Val::FuncRef(Some(addr)) = *entry else { return Err(TrapKind::UninitializedElement.into()) };
    if rt.store.signature(addr) != inst.module.signature(sig as u32) {
        return Err(TrapKind::IndirectCallTypeMismatch.into());
    }
    Ok(addr)
}

/// Replaces the current logical slot, with the call already billed. A native tail transfer
/// returns TAIL to the caller's iterative loop, including for transfers between instances.
fn dispatch(ctx: &mut WasmJitCtx, rt: &mut Runtime<'_>, addr: FuncAddr) -> Result<()> {
    let (owner, idx, code) = rt.store.wasm_body(addr).ok_or(TrapKind::UndefinedElement)?;
    let need = code.local_types.len() + code.max_operands;
    if code.local_types.len() as u64 > ctx.value_stack_left {
        return Err(TrapKind::CallStackExhausted.into());
    }
    if ctx.fuel == 0 {
        return Err(TrapKind::BudgetExceeded.into());
    }
    let instance = &rt.store.instances[owner];
    let module = instance.jit_module().cloned();
    let jit = module.as_deref().and_then(|j| (j as &dyn Any).downcast_ref::<RelaxWasmJitModule>());
    if let Some(jit) = jit {
        if rt.store.jit_eligible(owner, idx)
            && need as u64 <= ctx.value_stack_left
            && Arc::ptr_eq(&jit.module, &instance.module)
            && instance.funcs.len() == jit.module.imported_funcs() + jit.cache.len()
            && matches!(jit.module.defined_funcs().get(idx), Some(f) if Arc::ptr_eq(f, code))
        {
            // Re-measure for the helper's Rust frame without replenishing the one-MiB
            // allowance already consumed by native callers on larger host stacks.
            let saved_native = ctx.native_stack_left;
            let budget = current_native_stack_budget().min(saved_native);
            if jit.is_cached(idx) || budget >= MIN_COMPILE_STACK_BYTES {
                if let Some(compiled) = jit.compiled(idx) {
                    if budget >= u64::from(compiled.entry_frame_bytes) {
                        ctx.native_stack_left = budget - u64::from(compiled.entry_frame_bytes);
                        bind(ctx, rt, owner);
                        call_entry(ctx, rt, jit, compiled);
                        ctx.native_stack_left = saved_native;
                        return Ok(());
                    }
                }
            }
        }
        jit.stats.interpreter_fallbacks.fetch_add(1, Ordering::Relaxed);
    }
    let args = decode(&rt.words, &code.ty.params);
    ctx.fuel += 1;
    let vals = Invocation::run_sub_interp(
        rt.store,
        addr,
        &args,
        &mut ctx.fuel,
        ctx.depth_left as usize + 1,
        ctx.value_stack_left as usize,
        rt.allow_growth,
    )?;
    encode(&mut rt.words, &vals);
    Ok(())
}

fn finish_tail(ctx: &mut WasmJitCtx, rt: &mut Runtime<'_>) -> Result<()> {
    if ctx.status != TAIL {
        return Ok(());
    }
    let (owner, slots, ns) = (rt.owner, ctx.inst_funcs, ctx.native_stack_left);
    let result = (|| {
        while ctx.status == TAIL {
            ctx.status = 0;
            pay(ctx)?;
            dispatch(ctx, rt, ctx.tail_addr as usize)?;
        }
        Ok(())
    })();
    bind(ctx, rt, owner);
    ctx.inst_funcs = slots;
    ctx.native_stack_left = ns;
    result
}

fn nested(ctx: &mut WasmJitCtx, rt: &mut Runtime<'_>, addr: usize, live: u64) -> Result<()> {
    let (owner, slots, vs, ns) = (rt.owner, ctx.inst_funcs, ctx.value_stack_left, ctx.native_stack_left);
    if ctx.depth_left == 0 {
        return Err(TrapKind::CallStackExhausted.into());
    }
    ctx.value_stack_left = vs.checked_sub(live).ok_or(TrapKind::CallStackExhausted)?;
    ctx.depth_left -= 1;
    let result = dispatch(ctx, rt, addr).and_then(|()| finish_tail(ctx, rt));
    ctx.depth_left += 1;
    ctx.value_stack_left = vs;
    ctx.native_stack_left = ns;
    bind(ctx, rt, owner);
    ctx.inst_funcs = slots;
    result
}

// SAFETY: called only by emitted code between call_entry's installation and removal of the
// runtime pointer. Re-entry reborrows the runtime. Never let a user growth callback unwind
// through machine code. Re-raise its panic once all native frames have returned.
unsafe fn helper(ctx: *mut WasmJitCtx, f: impl FnOnce(&mut WasmJitCtx, &mut Runtime<'_>) -> Result<()>) {
    let ctx = unsafe { &mut *ctx };
    let rt = unsafe { &mut *ctx.runtime.cast::<Runtime<'_>>() };
    match catch_unwind(AssertUnwindSafe(|| f(ctx, rt))) {
        Ok(Ok(())) => {}
        Ok(Err(WasmError::Trap(trap))) => ctx.status = status(trap),
        Ok(Err(_)) => ctx.status = status(TrapKind::HostException),
        Err(panic) => {
            rt.panic = Some(panic);
            ctx.status = status(TrapKind::HostException);
        }
    }
    // A Rust helper may have taken an exclusive scratch slice while native execution was
    // suspended. Publish a fresh pointer after that borrow ends and before native loads resume.
    ctx.io_words = rt.words.as_mut_ptr();
}

relax_backend::host_fn! {
    unsafe fn helper_global_get(ctx: *mut WasmJitCtx, i: usize) {
        helper(ctx, |_, rt| {
            let addr = rt.store.instances[rt.owner].globals[i];
            encode(&mut rt.words, &[rt.store.globals[addr].value]);
            Ok(())
        });
    }
}
relax_backend::host_fn! {
    unsafe fn helper_global_set(ctx: *mut WasmJitCtx, i: usize) {
        helper(ctx, |_, rt| {
            let addr = rt.store.instances[rt.owner].globals[i];
            let g = &mut rt.store.globals[addr];
            g.value = read_value(&rt.words, g.ty.value);
            Ok(())
        });
    }
}
relax_backend::host_fn! {
    unsafe fn helper_table_get(ctx: *mut WasmJitCtx, i: usize) {
        helper(ctx, |_, rt| {
            let addr = rt.store.instances[rt.owner].tables[i];
            let value = rt.store.tables[addr].elements.get(rt.words[0] as u32 as usize)
                .ok_or(TrapKind::TableOutOfBounds)?;
            encode(&mut rt.words, &[*value]);
            Ok(())
        });
    }
}
relax_backend::host_fn! {
    unsafe fn helper_table_set(ctx: *mut WasmJitCtx, i: usize) {
        helper(ctx, |_, rt| {
            let addr = rt.store.instances[rt.owner].tables[i];
            let table = &mut rt.store.tables[addr];
            let element = table.elements.get_mut(rt.words[0] as u32 as usize)
                .ok_or(TrapKind::TableOutOfBounds)?;
            *element = read_value(&rt.words[1..], table.ty.element);
            Ok(())
        });
    }
}
relax_backend::host_fn! {
    unsafe fn helper_mem_size(ctx: *mut WasmJitCtx, i: usize) {
        helper(ctx, |_, rt| {
            let addr = rt.store.instances[rt.owner].memories[i];
            rt.words[0] = (rt.store.memories[addr].bytes.len() / PAGE_SIZE) as u64;
            Ok(())
        });
    }
}
relax_backend::host_fn! {
    unsafe fn helper_mem_grow(ctx: *mut WasmJitCtx, i: usize) {
        helper(ctx, |ctx, rt| {
            let addr = rt.store.instances[rt.owner].memories[i];
            let old = rt.store.grow_memory(addr, rt.words[0] as u32, &mut *rt.allow_growth);
            rt.words[0] = u64::from(old.unwrap_or(u32::MAX));
            bind(ctx, rt, rt.owner);
            Ok(())
        });
    }
}

fn shared_operation(ctx: &mut WasmJitCtx, rt: &mut Runtime<'_>, idx: usize, pc: usize) -> Result<()> {
    let module = &rt.store.instances[rt.owner].module;
    let ins = module.defined_funcs()[idx].code[pc];
    let signature = makepad_web_wasm::jit::helper_signature(module, ins).ok_or(TrapKind::HostException)?;
    let mut args = [Val::I32(0); 3];
    for (dst, v) in args.iter_mut().zip(values(&rt.words, signature.params())) {
        *dst = v;
    }
    let result = jit_operation(rt.store, rt.owner, idx, pc, &args[..signature.params().len()], &mut ctx.fuel);
    bind(ctx, rt, rt.owner);
    if let Some(v) = result? {
        encode(&mut rt.words, &[v]);
    }
    Ok(())
}

macro_rules! operation_helper {
    ($name:ident) => {
        relax_backend::host_fn! {
            unsafe fn $name(ctx: *mut WasmJitCtx, idx: usize, pc: usize) {
                helper(ctx, |ctx, rt| shared_operation(ctx, rt, idx, pc));
            }
        }
    };
}
operation_helper!(helper_mem_at_load);
operation_helper!(helper_mem_at_store);
operation_helper!(helper_bulk);
operation_helper!(helper_simd_op);
operation_helper!(helper_numeric);
relax_backend::host_fn! {
    unsafe fn helper_call_wasm(ctx: *mut WasmJitCtx, index: usize, live: u64) {
        helper(ctx, |ctx, rt| nested(ctx, rt, rt.store.instances[rt.owner].funcs[index], live));
    }
}
relax_backend::host_fn! {
    unsafe fn helper_call_indirect(ctx: *mut WasmJitCtx, sig: usize, table: usize, elem: u64, live: u64) {
        helper(ctx, |ctx, rt| {
            let addr = indirect(rt, sig, table, elem)?;
            pay(ctx)?;
            nested(ctx, rt, addr, live)
        });
    }
}
relax_backend::host_fn! {
    unsafe fn resolve_tail(ctx: *mut WasmJitCtx, sig: usize, table: usize, elem: u64) {
        helper(ctx, |ctx, rt| {
            ctx.tail_addr = indirect(rt, sig, table, elem)? as u64;
            ctx.status = TAIL;
            Ok(())
        });
    }
}
relax_backend::host_fn! {
    unsafe fn finish(ctx: *mut WasmJitCtx) { helper(ctx, finish_tail); }
}

// Keep symbol assignment and resolution together. A mismatched address would call the
// wrong Rust signature from generated code.
macro_rules! host_helpers {
    ($($variant:ident => $function:ident),+ $(,)?) => {
        #[derive(Clone, Copy)]
        pub(super) enum Helper { $($variant),+ }
        impl Helper {
            pub fn sym(self) -> Sym { Sym::new(self as u32) }
        }
        pub(super) fn resolve(reloc: Reloc) -> Option<u64> {
            match reloc {
                Reloc::Sym(Sym { id, off: 0 }) => {
                    let funcs = [$($function as *const ()),+];
                    Some(*funcs.get(id as usize)? as usize as u64)
                }
                Reloc::Value(v) => Some(v),
                _ => None,
            }
        }
    };
}

host_helpers! {
    GlobalGet => helper_global_get,
    GlobalSet => helper_global_set,
    TableGet => helper_table_get,
    TableSet => helper_table_set,
    MemSize => helper_mem_size,
    MemGrow => helper_mem_grow,
    MemLoad => helper_mem_at_load,
    MemStore => helper_mem_at_store,
    Bulk => helper_bulk,
    Simd => helper_simd_op,
    Numeric => helper_numeric,
    Call => helper_call_wasm,
    Indirect => helper_call_indirect,
    ResolveTail => resolve_tail,
    Finish => finish,
}
