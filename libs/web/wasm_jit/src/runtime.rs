//! Native entry, shared call scratch, and the standalone ABI host helpers.
use super::{Compiled, Epoch, RelaxWasmJitModule};
use crate::stack::{current_native_stack_budget, MIN_COMPILE_STACK_BYTES};
use makepad_web_wasm::{
    jit::{jit_operation, JitCallOutcome, JitFrame},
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

pub(crate) const SUSPEND: u32 = 0x8000_0002;
pub(crate) const TAIL: u32 = 0x8000_0001;
// Table indices are u32, so the shared indirect-call helper can distinguish a raw reference.
pub(crate) const REF_CALL: i64 = -1;
const TRAPS: [TrapKind; 20] = [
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
    TrapKind::NullFunction,
    TrapKind::NullReference,
    TrapKind::NullStruct,
    TrapKind::NullArray,
    TrapKind::NullI31,
    TrapKind::ArrayOutOfBounds,
    TrapKind::CastFailure,
    TrapKind::UncaughtException,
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

// Only populated by a successful same-instance signature and bounds check.
// The cache belongs to one activation. Any possible table mutation clears it.
#[derive(Clone, Copy, Default)]
#[repr(C)]
pub(crate) struct IndirectEntry {
    pub key: u64,
    pub elem: u64,
    pub slot: usize,
    pub need: u64,
    pub bound: u64,
}

pub(crate) const CACHE_LEN: usize = 4;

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
    pub globals_ptr: *const *mut u8,
    pub entry_ptr: usize,
    pub resume_pc: usize,
    pub indirect: [IndirectEntry; CACHE_LEN],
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
    assert!(size_of::<IndirectEntry>() == 40);
};

struct Scratch<T, const N: usize> {
    local: [T; N],
    spill: Vec<T>,
}

impl<T: Copy, const N: usize> Scratch<T, N> {
    fn new(zero: T) -> Self { Self { local: [zero; N], spill: Vec::new() } }
    fn ensure(&mut self, len: usize, zero: T) {
        if len <= self.len() { return; }
        if self.spill.is_empty() { self.spill.extend_from_slice(&self.local); }
        self.spill.resize(len, zero);
    }
}
impl<T, const N: usize> std::ops::Deref for Scratch<T, N> {
    type Target = [T];
    fn deref(&self) -> &[T] {
        if self.spill.is_empty() { &self.local } else { &self.spill }
    }
}
impl<T, const N: usize> std::ops::DerefMut for Scratch<T, N> {
    fn deref_mut(&mut self) -> &mut [T] {
        if self.spill.is_empty() { &mut self.local } else { &mut self.spill }
    }
}

struct Runtime<'a> {
    store: &'a mut WasmStore,
    owner: usize,
    // The entry guard lives across every nested call. Unlike owner, this
    // binding stays fixed when a call crosses an instance boundary.
    entry_owner: usize,
    entry_epoch: &'a Epoch,
    allow_growth: &'a mut dyn FnMut(usize) -> bool,
    words: Scratch<u64, 64>,
    globals: Scratch<*mut u8, 8>,
    pending: Option<JitCallOutcome>,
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

fn bind(ctx: &mut WasmJitCtx, rt: &mut Runtime<'_>, owner: usize) -> Result<()> {
    let inst = &rt.store.instances[owner];
    if rt.owner != owner {
        ctx.indirect.fill(IndirectEntry::default());
    }
    rt.owner = owner;
    ctx.inst_func_addrs = inst.funcs.as_ptr();
    ctx.io_words = rt.words.as_mut_ptr();
    let types = inst.module.global_types();
    if inst.globals.len() != types.len() { return Err(TrapKind::HostException.into()); }
    rt.globals.ensure(types.len(), std::ptr::null_mut());
    for (i, (&addr, ty)) in inst.globals.iter().zip(types).enumerate() {
        // Imports may alias. Take a single mutable borrow of each scalar payload.
        if i < inst.module.imported_globals() {
            if let Some(first) = inst.globals[..i].iter().position(|&a| a == addr) {
                if ty.value != types[first].value { return Err(TrapKind::HostException.into()); }
                rt.globals[i] = rt.globals[first];
                continue;
            }
        }
        let global = rt.store.globals.get_mut(addr).ok_or(TrapKind::HostException)?;
        if global.value.ty() != ty.value { return Err(TrapKind::HostException.into()); }
        rt.globals[i] = match &mut global.value {
            Val::I32(v) => std::ptr::from_mut(v).cast(),
            Val::I64(v) => std::ptr::from_mut(v).cast(),
            Val::F32(v) => std::ptr::from_mut(v).cast(),
            Val::F64(v) => std::ptr::from_mut(v).cast(),
            _ => std::ptr::null_mut(),
        };
    }
    ctx.globals_ptr = rt.globals.as_ptr();
    bind_memory(ctx, rt);
    Ok(())
}

fn bind_memory(ctx: &mut WasmJitCtx, rt: &mut Runtime<'_>) {
    let inst = &rt.store.instances[rt.owner];
    let mem = inst.memories.first().and_then(|&i| rt.store.memories.get_mut(i));
    // Shared memories are exclusively accessed by synchronized store helpers.
    // Derive the pointer and bound from the very same exclusive slice.
    (ctx.mem0_base, ctx.mem0_len) = mem.filter(|m| m.shared().is_none())
        .map_or((std::ptr::null_mut(), 0), |m| {
            let bytes: &mut [u8] = &mut m.bytes;
            (bytes.as_mut_ptr(), bytes.len() as u64)
        });
}

fn call_entry(ctx: &mut WasmJitCtx, rt: &mut Runtime<'_>, jit: &Epoch, idx: usize, code: &Compiled) {
    type Entry = relax_backend::host_fn_ptr!(fn(*mut WasmJitCtx) -> u32);
    jit.before_entry();
    let saved_runtime = ctx.runtime;
    ctx.runtime = std::ptr::from_mut(rt).cast();
    ctx.inst_funcs = jit.slots.as_ptr();
    ctx.entry_ptr = code.fast.unwrap_or_default();
    let fuel = ctx.fuel;
    jit.stats.jit_calls.fetch_add(1, Ordering::Relaxed);
    // Any thread that holds the module may have compiled this body (`has_func`).
    relax_backend::exec::sync_published();
    // SAFETY: lower emits this standalone signature for both thunks and io-only bodies. The
    // epoch pins both generations. The caller checked the frame and scratch requirements.
    unsafe {
        let entry: Entry = std::mem::transmute(code.entry);
        entry(ctx);
    }
    ctx.runtime = saved_runtime;
    if ctx.fuel < fuel && jit.cache[idx].kernel.get().is_none() {
        jit.cache[idx].heat.fetch_add(fuel - ctx.fuel, Ordering::Relaxed);
    }
}

pub(super) fn enter(
    backend: &RelaxWasmJitModule,
    store: &mut WasmStore,
    owner: usize,
    idx: usize,
    resume_pc: usize,
    args: &[Val],
    fuel: &mut u64,
    depth_left: usize,
    value_left: usize,
    allow_growth: &mut dyn FnMut(usize) -> bool,
) -> Result<JitCallOutcome> {
    let Some(epoch) = backend.pin() else { return Ok(JitCallOutcome::FallbackToInterpreter); };
    let jit = &*epoch;
    let Some(instance) = store.instances.get(owner) else { return Err(TrapKind::UndefinedElement.into()) };
    let code = jit.module.defined_funcs().get(idx).ok_or(TrapKind::UndefinedElement)?;
    let attached =
        instance.jit_module().and_then(|module| (module.as_ref() as &dyn Any).downcast_ref::<RelaxWasmJitModule>());
    if !attached.is_some_and(|module| std::ptr::eq(module, backend))
        || !Arc::ptr_eq(&instance.module, &jit.module)
        || !store.jit_eligible(owner, idx)
        || instance.funcs.len() != jit.module.imported_funcs() + jit.cache.len()
    {
        return Ok(JitCallOutcome::FallbackToInterpreter);
    }
    if resume_pc == 0 && !store.matches_arguments(owner, idx, args) {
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
    let Some(compiled) = jit.compiled(idx, budget >= MIN_COMPILE_STACK_BYTES) else { return Ok(JitCallOutcome::FallbackToInterpreter) };
    if budget < u64::from(compiled.entry_frame_bytes) {
        return Ok(JitCallOutcome::FallbackToInterpreter);
    }
    #[cfg(all(target_pointer_width = "64", any(target_os = "linux", target_os = "macos")))]
    if !crate::guard::prepare(store, owner) { return Ok(JitCallOutcome::FallbackToInterpreter); }
    let mut rt = Runtime {
        store, owner, entry_owner: owner, entry_epoch: jit, allow_growth,
        words: Scratch::new(0), globals: Scratch::new(std::ptr::null_mut()),
        pending: None, panic: None,
    };
    rt.words.ensure(jit.io_words, 0);
    if resume_pc != 0 {
        let Some(point) = compiled.resumes.iter().find(|r| r.pc == resume_pc) else {
            return Ok(JitCallOutcome::FallbackToInterpreter);
        };
        if !args.iter().map(|v| v.ty()).eq(point.types.iter().copied()) { return Err(TrapKind::HostException.into()); }
        rt.words.ensure(args.len() + args.iter().filter(|v| matches!(v, Val::V128(_))).count(), 0);
    }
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
        globals_ptr: std::ptr::null(),
        entry_ptr: 0,
        resume_pc,
        indirect: [IndirectEntry::default(); CACHE_LEN],
    };
    bind(&mut ctx, &mut rt, owner)?;
    call_entry(&mut ctx, &mut rt, jit, idx, compiled);
    ctx.native_stack_left = budget; // the entry thunk and body have both returned
    let result = finish_tail(&mut ctx, &mut rt);
    *fuel = ctx.fuel;
    if let Some(panic) = rt.panic {
        std::panic::resume_unwind(panic);
    }
    result?;
    if ctx.status == SUSPEND {
        // The interpreter re-enters the pending call through its usual metering edge.
        *fuel += 1;
        return rt.pending.ok_or_else(|| TrapKind::HostException.into());
    }
    if ctx.status != 0 {
        return Err(TRAPS[(ctx.status - 1) as usize].clone().into());
    }
    Ok(JitCallOutcome::Done(decode(&rt.words, &code.ty.results)))
}

fn pay(ctx: &mut WasmJitCtx) -> Result<()> {
    ctx.fuel = ctx.fuel.checked_sub(1).ok_or(TrapKind::BudgetExceeded)?;
    Ok(())
}

fn address(word: u64, ty: ValType) -> u64 {
    if ty == ValType::I32 { u64::from(word as u32) } else { word }
}

fn indirect(rt: &Runtime<'_>, sig: usize, table: i64, elem: u64) -> Result<FuncAddr> {
    let addr = if table == REF_CALL {
        if elem == u64::MAX { return Err(TrapKind::NullFunction.into()); }
        elem as FuncAddr
    } else {
        let inst = &rt.store.instances[rt.owner];
        let table = &rt.store.tables[inst.tables[table as usize]];
        let idx = address(elem, table.ty.limits.addr) as usize;
        let entry = table.elements.get(idx).ok_or(TrapKind::UndefinedElement)?;
        let Val::FuncRef(Some(addr)) = *entry else { return Err(TrapKind::UninitializedElement.into()) };
        addr
    };
    if !rt.store.matches_signature(addr, rt.owner, sig as u32) {
        return Err(TrapKind::IndirectCallTypeMismatch.into());
    }
    Ok(addr)
}

/// Replaces the current logical slot, with the call already billed. A native tail transfer
/// returns TAIL to the caller's iterative loop, including for transfers between instances.
fn dispatch(ctx: &mut WasmJitCtx, rt: &mut Runtime<'_>, addr: FuncAddr) -> Result<()> {
    let Some((owner, idx, code)) = rt.store.wasm_body(addr) else {
        return suspend(ctx, rt, addr);
    };
    let need = code.local_types.len() + code.max_operands;
    if code.local_types.len() as u64 > ctx.value_stack_left {
        return Err(TrapKind::CallStackExhausted.into());
    }
    if ctx.fuel == 0 {
        return Err(TrapKind::BudgetExceeded.into());
    }
    let instance = &rt.store.instances[owner];
    let (module, epoch);
    let jit = if owner == rt.entry_owner {
        Some(rt.entry_epoch)
    } else {
        module = instance.jit_module().cloned();
        epoch = module.as_deref().and_then(|j| (j as &dyn Any).downcast_ref::<RelaxWasmJitModule>())
            .and_then(|jit| jit.pin());
        epoch.as_deref()
    };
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
                if let Some(compiled) = jit.compiled(idx, budget >= MIN_COMPILE_STACK_BYTES) {
                    if budget >= u64::from(compiled.entry_frame_bytes) {
                        #[cfg(all(target_pointer_width = "64", any(target_os = "linux", target_os = "macos")))]
                        if rt.owner != owner && !crate::guard::prepare(rt.store, owner) {
                            // Hand this callee to the interpreter. Replaying a
                            // caller could duplicate effects that already ran.
                            return suspend(ctx, rt, addr);
                        }
                        ctx.native_stack_left = budget - u64::from(compiled.entry_frame_bytes);
                        rt.words.ensure(jit.io_words, 0);
                        if rt.owner != owner { bind(ctx, rt, owner)?; }
                        ctx.io_words = rt.words.as_mut_ptr();
                        ctx.globals_ptr = rt.globals.as_ptr();
                        call_entry(ctx, rt, jit, idx, compiled);
                        ctx.native_stack_left = saved_native;
                        return Ok(());
                    }
                }
            }
        }
    }
    if rt.store.has_resumable_calls() {
        // Only the interpreter can own a pending host call or unwind through
        // a catch. Its normal entry check will account for any actual decline.
        return suspend(ctx, rt, addr);
    }
    if let Some(jit) = jit {
        jit.stats.interpreter_fallbacks.fetch_add(1, Ordering::Relaxed);
    }
    ctx.indirect.fill(IndirectEntry::default());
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
    bind(ctx, rt, rt.owner)
}

fn suspend(ctx: &mut WasmJitCtx, rt: &mut Runtime<'_>, addr: usize) -> Result<()> {
    let ty = rt.store.signature(addr).ok_or(TrapKind::UndefinedElement)?;
    rt.pending = Some(JitCallOutcome::Suspend { addr, args: decode(&rt.words, &ty.params), frames: Vec::new() });
    ctx.status = SUSPEND;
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
    if rt.owner != owner { bind(ctx, rt, owner)?; }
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
    if rt.owner != owner { bind(ctx, rt, owner)?; }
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
    ctx.globals_ptr = rt.globals.as_ptr();
}

relax_backend::host_fn! {
    unsafe fn save_frame(ctx: *mut WasmJitCtx, index: usize, pc: usize) {
        helper(ctx, |_, rt| {
            let guard;
            let epoch = if rt.owner == rt.entry_owner {
                rt.entry_epoch
            } else {
                let jit = rt.store.instances[rt.owner].jit_module()
                    .and_then(|j| (j.as_ref() as &dyn Any).downcast_ref::<RelaxWasmJitModule>()).ok_or(TrapKind::HostException)?;
                guard = jit.pin().ok_or(TrapKind::HostException)?;
                &*guard
            };
            let tiers = &epoch.cache[index];
            let code = tiers.kernel.get().and_then(Option::as_ref)
                .or_else(|| tiers.baseline.get().and_then(Option::as_ref)).ok_or(TrapKind::HostException)?;
            let point = code.resumes.iter().find(|p| p.pc == pc).unwrap();
            let Some(JitCallOutcome::Suspend { frames, .. }) = &mut rt.pending else {
                return Err(TrapKind::HostException.into());
            };
            frames.push(JitFrame { owner: rt.owner, index, pc, live: decode(&rt.words, &point.types[..point.live]),
                resume_types: point.types.clone() });
            Ok(())
        });
    }
}
relax_backend::host_fn! {
    unsafe fn reserve_words(ctx: *mut WasmJitCtx, n: usize) {
        helper(ctx, |_, rt| { rt.words.ensure(n, 0); Ok(()) });
    }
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
            let table = &rt.store.tables[addr];
            let idx = address(rt.words[0], table.ty.limits.addr) as usize;
            let value = table.elements.get(idx).ok_or(TrapKind::TableOutOfBounds)?;
            encode(&mut rt.words, &[*value]);
            Ok(())
        });
    }
}
relax_backend::host_fn! {
    unsafe fn helper_table_set(ctx: *mut WasmJitCtx, i: usize) {
        helper(ctx, |ctx, rt| {
            ctx.indirect.fill(IndirectEntry::default());
            let addr = rt.store.instances[rt.owner].tables[i];
            let table = &mut rt.store.tables[addr];
            let idx = address(rt.words[0], table.ty.limits.addr) as usize;
            let element = table.elements.get_mut(idx).ok_or(TrapKind::TableOutOfBounds)?;
            *element = read_value(&rt.words[1..], table.ty.element);
            Ok(())
        });
    }
}
relax_backend::host_fn! {
    unsafe fn helper_mem_size(ctx: *mut WasmJitCtx, i: usize) {
        helper(ctx, |ctx, rt| {
            let addr = rt.store.instances[rt.owner].memories[i];
            rt.words[0] = (rt.store.memories[addr].byte_len() / PAGE_SIZE) as u64;
            bind_memory(ctx, rt);
            Ok(())
        });
    }
}
relax_backend::host_fn! {
    unsafe fn helper_mem_grow(ctx: *mut WasmJitCtx, i: usize) {
        helper(ctx, |ctx, rt| {
            let addr = rt.store.instances[rt.owner].memories[i];
            let delta = address(rt.words[0], rt.store.memories[addr].limits.addr);
            let old = u32::try_from(delta).ok()
                .and_then(|n| rt.store.grow_memory(addr, n, &mut *rt.allow_growth));
            rt.words[0] = old.map_or(u64::MAX, u64::from);
            bind_memory(ctx, rt);
            Ok(())
        });
    }
}

fn shared_operation(ctx: &mut WasmJitCtx, rt: &mut Runtime<'_>, idx: usize, pc: usize) -> Result<()> {
    let module = &rt.store.instances[rt.owner].module;
    let ins = module.defined_funcs()[idx].code[pc];
    if matches!(ins, jit::jit_ir::Instr::Bulk(12 | 14 | 15 | 17, ..)) {
        ctx.indirect.fill(IndirectEntry::default());
    }
    let signature = threads::operation_signature(module, ins).ok_or(TrapKind::HostException)?;
    let mut args = [Val::I32(0); 3];
    for (dst, v) in args.iter_mut().zip(values(&rt.words, signature.params())) {
        *dst = v;
    }
    let result = jit_operation(rt.store, rt.owner, idx, pc, &args[..signature.params().len()], &mut ctx.fuel);
    bind_memory(ctx, rt);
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
operation_helper!(helper_atomic);
operation_helper!(helper_bulk);
operation_helper!(helper_simd_op);
operation_helper!(helper_numeric);
relax_backend::host_fn! {
    unsafe fn helper_call_wasm(ctx: *mut WasmJitCtx, index: usize, live: u64) {
        helper(ctx, |ctx, rt| nested(ctx, rt, rt.store.instances[rt.owner].funcs[index], live));
    }
}
relax_backend::host_fn! {
    unsafe fn helper_call_indirect(ctx: *mut WasmJitCtx, sig: usize, table: i64, elem: u64, live: u64) {
        helper(ctx, |ctx, rt| {
            let addr = indirect(rt, sig, table, elem)?;
            // A cache hit must prove the same table, signature and element in
            // this instance. Cross-instance calls always go through bind.
            if let Some((owner, idx, code)) = rt.store.wasm_body(addr) {
                if owner == rt.owner {
                    let bound = if table == REF_CALL { u64::MAX } else {
                        let t = rt.store.instances[owner].tables[table as usize];
                        rt.store.tables[t].elements.len() as u64
                    };
                    ctx.indirect[elem as usize % CACHE_LEN] = IndirectEntry {
                        key: ((sig as u64) << 32) | u64::from(table as u32),
                        elem, bound, slot: ctx.inst_funcs.wrapping_add(idx) as usize,
                        need: (code.local_types.len() + code.max_operands) as u64,
                    };
                }
            }
            pay(ctx)?;
            nested(ctx, rt, addr, live)
        });
    }
}
relax_backend::host_fn! {
    unsafe fn resolve_tail(ctx: *mut WasmJitCtx, sig: usize, table: i64, elem: u64) {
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
    SaveFrame => save_frame,
    ReserveWords => reserve_words,
    GlobalGet => helper_global_get,
    GlobalSet => helper_global_set,
    TableGet => helper_table_get,
    TableSet => helper_table_set,
    MemSize => helper_mem_size,
    MemGrow => helper_mem_grow,
    MemLoad => helper_mem_at_load,
    MemStore => helper_mem_at_store,
    Atomic => helper_atomic,
    Bulk => helper_bulk,
    Simd => helper_simd_op,
    Numeric => helper_numeric,
    Call => helper_call_wasm,
    Indirect => helper_call_indirect,
    ResolveTail => resolve_tail,
    Finish => finish,
}
