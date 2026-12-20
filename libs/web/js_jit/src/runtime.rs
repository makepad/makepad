//! Native ABI and the only machine-code entry point. No Rust borrow of a VM slot
//! crosses a helper. Every value the collector must see is in the VM stack or a call
//! frame whenever a helper runs.
//!
//! Native functions call each other directly. Rust enters a chain of them with one
//! `JsJitCtx`, which always describes the innermost frame: a callee pushes its frame and
//! its caller pops it, by moving `frame` and `stack_ptr`. The lengths of `Vm::frames` and
//! `Vm::stack` stay behind until `sync` publishes them to a helper, and `bind` then hands
//! native code what the helper may have moved.
//!
//! Function entries and loop back-edges cost fuel. A frame's entry is paid for before
//! native code starts at pc 0, and whenever native code gives a frame back to the
//! interpreter everything up to its published pc is paid.
use crate::{stack, verify::Site, Allocation, Compiled, NativePool, Stats};
use makepad_js::error::JsResult;
use makepad_js::jit::{JitCaptureIds, JitHeapView};
use makepad_js::jit::{JitDenseSlot, JitGlobalSlots, JitObjectSlot, JitBuiltin, JitCall, JitCallee, JitArrayOp, JitFieldOp, JitFreeList, JitInit, JitInvoke, JitMonoIc, JitTailCall, JsJitFunc, PropAccess, POLL_MASK};
use makepad_js::object::{JsObject, TypedArrayInfo, TypedArrayKind};
use makepad_js::reg_bytecode::{Insn, Opcode};
use makepad_js::vm::{CallFrame, Vm};
use makepad_js::{JsContext, JsException, JsValue};
use relax_backend::rir::{Reloc, Sym};
use std::cell::{Cell, RefCell, UnsafeCell};
use std::mem::{offset_of, size_of};
use std::panic::resume_unwind;
#[cfg(any(panic = "unwind", relax))]
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::Ordering::Relaxed;
use std::rc::Rc;
use std::sync::{Arc, OnceLock};

pub(crate) const OK: u32 = 0;
pub(crate) const RETURN: u32 = 1;
pub(crate) const ERR: u32 = 3;
const CAUGHT: u32 = 4;
const TAIL: u32 = 5;
// A frame goes to the interpreter with its registers in VM storage.
pub(crate) const RESUME: u32 = 6;
/// A callee declined a direct call before it changed anything.
pub(crate) const MISS: u32 = 7;
pub(crate) const DEOPT: u32 = 8;

/// What native code returns: the value that goes with `RETURN`, and a status.
#[repr(C)]
#[derive(Default)]
pub(crate) struct Completion {
    value: u64,
    status: u64,
}

/// The second argument of native code is the pc to start at, or for a native caller this,
/// `CONSTRUCT` for `new`, and the argument count in the low 16 bits.
/// Set the unused high bits so the tag is a sign-extended immediate.
/// All VM entry pcs are zero-extended u32 values.
pub(crate) const DIRECT: u64 = !(CONSTRUCT | ARGC);
const _: () = assert!(DIRECT > u32::MAX as u64);
pub(crate) const CONSTRUCT: u64 = 1 << CONSTRUCT_SHIFT;
pub(crate) const CONSTRUCT_SHIFT: u32 = 16;
pub(crate) const ARGC: u64 = 0xffff;
/// Larger or nested argument saves go directly to the VM's arena.
pub(crate) const INLINE_ARGS: usize = 8;
/// Keep interleaved constructors hot across native calls in the same realm.
const INIT_SITES: usize = 4;

/// Weak, like the callee table. Only a matching key makes an entry usable.
#[derive(Default)]
struct InitPlans {
    keys: [u64; INIT_SITES],
    entries: [JitInit; INIT_SITES],
    realm: u64,
    proto_epoch: u64,
}

/// Native entry and all direct, nested and host calls pass a pointer to
/// the whole activation. Emitted code addresses only its context prefix.
/// The other field carries the Rust borrows for this synchronous entry.
#[repr(C)]
struct Activation<'a, 'vm> {
    ctx: JsJitCtx,
    rt: Runtime<'a, 'vm>,
}

const _: () = assert!(std::mem::offset_of!(Activation<'_, '_>, ctx) == 0);

#[repr(C)]
pub(crate) struct JsJitCtx {
    /// The running frame, and its register 0.
    pub frame: *mut CallFrame,
    pub stack_ptr: *mut JsValue,
    pub ops_left: u64,
    pub threshold: u32,
    pub index_guards: u32,
    /// Where a helper left a jump.
    pub pc: u32,
    pub panicked: u32,
    pub callees: *const CalleeSet,
    pub realm_key: u64,
    /// A callee's frame starts before this one, its registers end by `stack_end`, and its
    /// native frame starts at or above `native_floor`.
    pub frames_end: *mut CallFrame,
    pub stack_end: *mut JsValue,
    pub native_floor: usize,
    pub stack_base: *mut JsValue,
    frames: *mut CallFrame,
    pub globals: JitGlobalSlots,
    pub heap: JitHeapView,
    pub global_this: JsValue,
    pub proto_epoch: u64,
    pub global_epoch: u64,
    pub constant_mask: u64,
    /// Speculation sink for failed bounds checks, including zero-length views.
    pub sink: u64,
    pub shared_rows: *const JitMonoIc,
    /// `Vm::jit_constructor_header`.
    pub constructor: u64,
    /// What a property read finds where an object would be when its receiver is a string.
    pub string: [u64; size_of::<JsObject>() / 8],
    /// The `call` or `apply` whose window now is that of the function it calls, or the hole.
    pub forwarded: JsValue,
    pub result: JsValue,
    pub status: u32,
    /// Virtual frames materialized above the native callee on a side exit.
    inline_depth: usize,
    /// Rooted argument windows, indexed by CallFrame::args_start. Any push can grow the arena.
    pub saved_args: *const JsValue,
    pub saved_len: usize,
    /// One unpublished direct frame can retain its original arguments
    /// here. Publish exactly its args_len before every VM entry.
    pub pending_frame: *mut CallFrame,
    pub pending_args: [JsValue; INLINE_ARGS],
    pub literal: u64,
    /// The validated constructor header, consumed before any other host call.
    pub init_header: u64,
    pub free: JitFreeList,
}

/// Both selectors are always initialized. A shared image may run
/// with either kind of field in the current heap.
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct TargetOps {
    pub scalar: JitFieldOp,
    pub array: JitArrayOp,
    /// One past the largest argument count that needs no adaptation
    /// when replacing a frame. Zero leaves the transfer to the VM.
    pub tail_limit: u8,
}

/// The closure is already in the key. Its first cell ids are valid
/// under the same exact closure, realm and collection guards.
pub(crate) type NativeTarget = JitCallee<JitCaptureIds, TargetOps>;

const fn native_target(callee: JitCallee, array: JitArrayOp) -> NativeTarget {
    let JitCallee { key, entry, ics, tier2_data, closure: _, consts, frame_shape, field, field_op, builtin, mask } = callee;
    let field_op = TargetOps { scalar: field_op, array, tail_limit: 0 };
    NativeTarget { key, entry, ics, tier2_data, closure: [0; 4], consts, frame_shape, field, field_op, builtin, mask }
}

const EMPTY_TARGET: NativeTarget = native_target(JitCallee::NONE, JitArrayOp::None);

/// Two targets per set keep alternating closures with the same low id bits in native code.
pub(crate) const CALLEE_SETS: usize = 1024;
#[repr(C, align(32))]
#[derive(Clone, Copy)]
pub(crate) struct CalleeSet([NativeTarget; 2]);

const EMPTY_SET: CalleeSet = CalleeSet([EMPTY_TARGET; 2]);

/// A pool's callees. Generated code reads them; Rust writes between its runs.
pub(crate) struct Callees {
    slots: UnsafeCell<Box<[CalleeSet; CALLEE_SETS]>>,
    epoch: Cell<u64>,
    plans: RefCell<InitPlans>,
}

impl Default for Callees {
    fn default() -> Self {
        let slots = vec![EMPTY_SET; CALLEE_SETS].into_boxed_slice().try_into().ok().expect("callee sets");
        Self { slots: UnsafeCell::new(slots), epoch: Cell::new(0), plans: RefCell::default() }
    }
}

impl Callees {
    /// The slots, emptied if a closure in them can have died.
    #[inline]
    fn current(&self, epoch: u64) -> *mut [CalleeSet; CALLEE_SETS] {
        // SAFETY: the pool belongs to one VM, whose thread runs no generated code here, and
        // no reference to the slots outlives this call.
        let slots = unsafe { &mut **self.slots.get() };
        if self.epoch.get() != epoch {
            self.epoch.set(epoch);
            Self::clear(slots);
            self.plans.borrow_mut().keys.fill(0);
        }
        slots
    }

    #[cold]
    fn clear(slots: &mut [CalleeSet; CALLEE_SETS]) {
        slots.fill(EMPTY_SET);
    }
}

/// What code without a pool looks callees up in.
struct NoCallees([CalleeSet; CALLEE_SETS]);
// SAFETY: the slots hold null pointers and nothing writes them.
unsafe impl Sync for NoCallees {}
static NO_CALLEES: NoCallees = NoCallees([EMPTY_SET; CALLEE_SETS]);

struct Runtime<'a, 'vm> {
    cx: &'a mut JsContext<'vm>,
    stats: &'a Stats,
    pool: Option<ActivePool>,
    stack_bounds: Option<(usize, usize)>,
    error: Option<JsException>,
    panic: Option<Box<dyn std::any::Any + Send>>,
}

/// Frames native code can push before it needs the VM to grow their storage.
const SPARE_FRAMES: usize = 16;

/// Publishes the frames and registers native code runs on: everything up to the innermost
/// frame, whose index this returns.
#[inline]
fn sync(ctx: &mut JsJitCtx, rt: &mut Runtime<'_, '_>) -> usize {
    let vm = &mut *rt.cx.vm;
    assert!(std::ptr::eq(vm.frames.as_ptr(), ctx.frames), "the VM was replaced under native code");
    let fi = (ctx.frame as usize - ctx.frames as usize) / size_of::<CallFrame>();
    debug_assert!(fi < vm.frames.capacity());
    // SAFETY: native code pushes frames below `frames_end`, which is within the capacity,
    // and has written every field of a frame before it moves `frame` there. Frames have no drop.
    unsafe { vm.frames.set_len(fi + 1) };
    if !ctx.pending_frame.is_null() { publish_args(ctx, vm); }
    let frame = &vm.frames[fi];
    vm.stack.set_len(frame.base as usize + usize::from(frame.frame_size));
    vm.fuel = ctx.ops_left;
    fi
}

/// Like the frame itself, the pending window cannot cross a collection,
/// callback or stack move. The frame can be an ancestor of the caller.
#[inline]
fn publish_args(ctx: &mut JsJitCtx, vm: &mut Vm) {
    let owner = (ctx.pending_frame as usize - ctx.frames as usize) / size_of::<CallFrame>();
    let frame = &mut vm.frames[owner];
    debug_assert_eq!(frame.args_start, u32::MAX);
    frame.args_start = vm.saved_args.len() as u32;
    vm.saved_args.extend_from_slice(&ctx.pending_args[..frame.args_len as usize]);
    ctx.pending_frame = std::ptr::null_mut();
    bind_args(ctx, vm);
}

/// Hands native code the innermost frame `fi` and the VM state it keeps at hand.
#[inline(always)]
fn bind(ctx: &mut JsJitCtx, rt: &mut Runtime<'_, '_>, fi: usize) {
    let vm = &mut *rt.cx.vm;
    assert_eq!(vm.frames.len(), fi + 1, "native code resumes the innermost frame");
    vm.frames.reserve(SPARE_FRAMES);
    let (base, frame_size) = (vm.frames[fi].base as usize, usize::from(vm.frames[fi].frame_size));
    vm.stack.set_len(base + frame_size);
    ctx.frames = vm.frames.as_mut_ptr();
    ctx.frame = ctx.frames.wrapping_add(fi);
    ctx.frames_end = ctx.frames.wrapping_add(vm.frames.capacity().min(vm.budget.max_call_depth));
    // The host can lower the recursion allowance during any callback.
    ctx.native_floor = stack::callee_floor(rt.stack_bounds, vm.jit_native_stack_floor());
    bind_stack(ctx, vm, base);
    bind_args(ctx, vm);
    ctx.ops_left = vm.fuel;
    if let Some(ActivePool(pool)) = &rt.pool {
        // The per-VM pool clears both tables on collection. A nested call
        // may also have populated plans for another realm or prototype epoch.
        ctx.callees = pool.callees.current(vm.jit_callee_epoch()).cast();
        let mut plans = pool.callees.plans.borrow_mut();
        if plans.realm != vm.jit_realm_key() || plans.proto_epoch != vm.jit_proto_epoch() {
            plans.keys.fill(0);
            plans.realm = vm.jit_realm_key();
            plans.proto_epoch = vm.jit_proto_epoch();
        }
    } else {
        // No direct callee can reach a plan without a pool.
        ctx.callees = NO_CALLEES.0.as_ptr();
    }
    ctx.realm_key = vm.jit_realm_key();
    ctx.global_this = JsValue::from_obj(vm.global_this());
    ctx.proto_epoch = vm.jit_proto_epoch();
    ctx.global_epoch = vm.jit_global_epoch();
    ctx.shared_rows = vm.jit_shared_rows();
    ctx.constructor = vm.jit_constructor_header();
    ctx.literal = vm.jit_literal_header();
    ctx.string[0] = vm.jit_string_header();
    bind_budget(ctx, vm);
}

fn bind_args(ctx: &mut JsJitCtx, vm: &Vm) {
    ctx.saved_args = vm.saved_args.as_ptr();
    ctx.saved_len = vm.saved_args.len();
}

/// The register stack, where the innermost frame starts at `base`.
fn bind_stack(ctx: &mut JsJitCtx, vm: &mut Vm, base: usize) {
    let end = vm.stack.capacity();
    ctx.stack_base = vm.stack.slots().as_mut_ptr();
    ctx.stack_end = ctx.stack_base.wrapping_add(end);
    ctx.stack_ptr = ctx.stack_base.wrapping_add(base);
}

/// A non-reentrant host can retain unused slots if they still fit
/// after charging the host's own allocations.
#[inline]
fn bind_budget(ctx: &mut JsJitCtx, vm: &mut Vm) {
    ctx.free.check_budget(vm);
    bind_views(ctx, vm);
}

#[inline]
fn bind_views(ctx: &mut JsJitCtx, vm: &Vm) {
    // Includes getter/setter shortcuts and property transitions. A
    // pointer-returning host never runs this between lookup and store.
    ctx.globals = vm.jit_global_slots();
    ctx.heap = vm.jit_heap_view();
    ctx.threshold = vm.jit_safepoint_threshold();
    ctx.index_guards = vm.jit_index_guards().into();
}

/// Shared images stay within this process. The key is loaded through
/// the execution context, so code generation cannot fold the XOR.
pub(crate) fn constant_mask() -> u64 {
    use std::hash::{BuildHasher, RandomState};
    static KEY: OnceLock<u64> = OnceLock::new();
    *KEY.get_or_init(|| RandomState::new().hash_one(0u64) | 1)
}

// A callback can replace the entire heap. Keep the actual pool alive and
// exclude page reopening even if its owner is detached during the call.
struct ActivePool(Rc<NativePool>);

impl Drop for ActivePool {
    fn drop(&mut self) {
        self.0.executing.set(self.0.executing.get() - 1);
    }
}

type Entry = relax_backend::host_fn_ptr!(fn(*mut Activation<'_, '_>, u64, *mut JsValue, *const NativeTarget) -> Completion);

fn new_context(pc: u32) -> JsJitCtx {
    JsJitCtx {
        frame: std::ptr::null_mut(),
        stack_ptr: std::ptr::null_mut(),
        ops_left: 0,
        threshold: 0,
        index_guards: 0,
        pc,
        panicked: 0,
        callees: std::ptr::null(),
        realm_key: 0,
        frames_end: std::ptr::null_mut(),
        stack_end: std::ptr::null_mut(),
        native_floor: usize::MAX,
        stack_base: std::ptr::null_mut(),
        saved_args: std::ptr::null(),
        saved_len: 0,
        pending_frame: std::ptr::null_mut(),
        pending_args: [JsValue::UNDEFINED; INLINE_ARGS],
        globals: JitGlobalSlots::default(),
        heap: JitHeapView::default(),
        frames: std::ptr::null_mut(),
        global_this: JsValue::UNDEFINED,
        forwarded: JsValue::HOLE,
        proto_epoch: 0,
        global_epoch: 0,
        constant_mask: constant_mask(),
        sink: 0,
        shared_rows: std::ptr::null(),
        constructor: 0,
        string: [u64::MAX; size_of::<JsObject>() / 8],
        result: JsValue::UNDEFINED,
        status: OK,
        inline_depth: 0,
        literal: 0,
        init_header: 0,
        free: JitFreeList::default(),
    }
}

pub(crate) fn enter_with_bounds(
    code: &Compiled,
    cx: &mut JsContext<'_>,
    fi: usize,
    pc: u32,
    stack_bounds: Option<(usize, usize)>,
) -> JsResult<Option<JsValue>> {
    let layout = &code.layout;
    if !cx.vm.jit_attached(code.func, fi, code)
        || layout.entries.get(pc as usize) != Some(&true)
        || cx.vm.frames[fi].pc != pc
        || stack::stack_budget(stack_bounds) < u64::from(code.frame_bytes) + stack::MIN_HELPER_HEADROOM
    {
        return Ok(None);
    }
    let vm = &mut *cx.vm;
    let frame = &mut vm.frames[fi];
    let base = frame.base as usize;
    let rows = vm.jit_mono_ics(code.func);
    if vm.stack.len() != base + layout.frame_size || rows.len() < layout.ic_rows {
        return Ok(None);
    }
    let ics = rows.as_ptr();
    if vm.fuel & POLL_MASK == POLL_MASK && stack::stack_budget(stack_bounds) >= stack::MIN_COMPILE_STACK_BYTES {
        if vm.jit_tier2_tick(fi) { return Ok(None); }
    }
    let (entry, pool) = if let Some(mapping) = &code.standalone {
        (mapping.ptr(), None)
    } else {
        let Some(allocation) = vm.jit_allocation(code.func).and_then(|a| a.downcast_ref::<Allocation>()) else {
            return Ok(None);
        };
        let entry = vm.jit_dispatch()[code.func.0 as usize].fast_entry;
        if !std::ptr::eq(allocation.owner.as_ptr(), code) || allocation.mapping.slice.ptr != entry {
            return Ok(None);
        }
        let pool = allocation.mapping.pool.clone();
        pool.executing.set(pool.executing.get().checked_add(1).expect("too many active native calls"));
        (entry, Some(ActivePool(pool)))
    };
    vm.frames[fi].native_retired = false;
    let closure = JsValue::from_obj(vm.frames[fi].closure);
    let target = NativeTarget {
        key: closure.bits() | vm.jit_realm_key(),
        closure: vm.jit_capture_ids(closure, vm.heap.func(code.func)),
        tier2_data: vm.jit_dispatch().get(code.func.0 as usize).map_or(std::ptr::null(), |d| d.tier2_data),
        entry,
        ics,
        consts: vm.heap.func(code.func).consts.as_ptr(),
        ..EMPTY_TARGET // A Rust caller has already pushed the frame.
    };
    let mut active = Activation {
        ctx: new_context(pc),
        rt: Runtime { cx, stats: &code.stats, pool, stack_bounds, panic: None, error: None },
    };
    bind(&mut active.ctx, &mut active.rt, fi);
    crate::bump(&code.stats.jit_calls);
    if !target.tier2_data.is_null() { crate::bump(&code.stats.tier2_entries); }
    let stack = active.ctx.stack_ptr;
    // SAFETY: the entry was validated against its private allocation, whose pool (or
    // standalone mapping) is pinned until return. This ABI is emitted for the verified
    // register frame. The complete activation stays live through the synchronous call.
    let done = unsafe {
        let entry: Entry = std::mem::transmute(entry);
        entry(&mut active, u64::from(pc), stack, &target)
    };
    let Activation { ctx, rt } = &mut active;
    ctx.free.release(rt.cx.vm);
    if let Some(panic) = rt.panic.take() {
        resume_unwind(panic);
    }
    sync(ctx, rt);
    match done.status as u32 {
        RETURN => Ok(Some(JsValue::from_jit_bits(done.value))),
        ERR => Err(rt.error.take().expect("native error payload")),
        DEOPT | RESUME => {
            if done.status == u64::from(DEOPT) {
                crate::bump(&rt.stats.tier2_deopts);
                rt.cx.vm.jit_tier2_deopt(fi);
            }
            rt.cx.vm.jit_load_const_regs();
            Ok(None)
        }
        CAUGHT | TAIL => Ok(None),
        _ => unreachable!("invalid native completion"),
    }
}

/// Pays for the entry of the innermost frame, which is at pc 0. False when its
/// safepoint is due: the interpreter runs that and pays.
fn pay_entry(cx: &mut JsContext<'_>) -> bool {
    let vm = &mut *cx.vm;
    let due = vm.fuel & POLL_MASK <= u64::from(vm.jit_safepoint_threshold());
    if !due {
        vm.fuel -= 1;
    }
    !due
}

/// Runs the callee frame `fi` that native code gave back, to its return.
fn run_paid(cx: &mut JsContext<'_>, fi: usize) -> JsResult<JsValue> {
    // Dispatch charges a frame it finds at pc 0.
    if cx.vm.frames.last().is_some_and(|f| f.pc == 0) {
        cx.vm.fuel += 1;
    }
    cx.jit_run_callee(fi)
}

/// Publishes the running frame before the VM runs its instruction at `pc`. False when the
/// native stack is too short for that, which leaves the frame to the interpreter.
#[inline(always)]
fn publish(rt: &mut Runtime<'_, '_>, fi: usize, pc: u32, next: u32, required: u64) -> bool {
    let vm = &mut *rt.cx.vm;
    // Even on a large OS or managed stack, helpers share the interpreter's
    // per-host-entry recursion allowance with all enclosing Rust callbacks.
    let enough = stack::stack_budget(rt.stack_bounds).min(vm.native_stack_remaining() as u64) >= required;
    vm.frames[fi].pc = if enough { next } else { pc };
    if !enough {
        rt.stats.helper_stack_bailouts.fetch_add(1, Relaxed);
    }
    enough
}

/// Runs the instruction at `pc`, no call, that generated code could not finish.
fn step(ctx: &mut JsJitCtx, rt: &mut Runtime<'_, '_>, fi: usize, pc: u32) -> JsResult<u32> {
    let vm = &*rt.cx.vm;
    let func = vm.frames[fi].func;
    let site = Site::at(&vm.heap.func(func).ops, pc as usize).expect("verified instruction");
    let next = site.next as u32;
    // Any JS helper (getter, valueOf/toString, Proxy) can compile a lazy stub; only
    // pure fuel/GC safepoints avoid reentering JS/lazy parsing.
    let mut required = stack::MIN_HELPER_HEADROOM;
    if site.insn.op != Opcode::JmpBack {
        required += stack::MIN_COMPILE_STACK_BYTES;
    }
    if !publish(rt, fi, pc, next, required) {
        return Ok(RESUME);
    }
    let cx = &mut *rt.cx;
    let poll = crate::verify::is_back_edge(site.insn.op)
        && cx.vm.fuel & POLL_MASK <= u64::from(cx.vm.jit_safepoint_threshold());
    if let Err(e) = cx.jit_step(pc) {
        cx.jit_catch(fi, e)?;
        return Ok(CAUGHT);
    }
    let frame = &cx.vm.frames[fi];
    let reached = frame.pc;
    if frame.native_retired || (reached != next && site.target() != Some(reached as usize)) {
        return Ok(RESUME);
    }
    if poll && site.target() == Some(reached as usize)
        && stack::stack_budget(rt.stack_bounds) >= stack::MIN_COMPILE_STACK_BYTES
        && cx.vm.jit_tier2_tick(fi)
    {
        return Ok(RESUME);
    }
    ctx.pc = reached;
    Ok(OK)
}

/// The `Call`, `Construct` or `TailCall` at `pc` of frame `fi`, and the pc after it.
#[inline]
fn call_site(rt: &Runtime<'_, '_>, fi: usize, pc: u32) -> (Insn, u32) {
    let vm = &*rt.cx.vm;
    let ops = &vm.heap.func(vm.frames[fi].func).ops;
    let word = ops[pc as usize];
    if word.opcode() == Opcode::Wide {
        let site = Site::at(ops, pc as usize).expect("verified instruction");
        (site.insn, site.next as u32)
    } else {
        (Insn { op: word.opcode(), a: word.a().into(), b: word.b().into(), c: word.c().into() }, pc + 1)
    }
}

/// A method expected to be native. Its window excludes the
/// constant registers. The actual callback may reenter, throw or retire us.
fn native_step(ctx: &mut JsJitCtx, rt: &mut Runtime<'_, '_>, fi: usize, pc: u32) -> JsResult<u32> {
    let (Insn { op, a, b, c }, next) = call_site(rt, fi, pc);
    if !publish(rt, fi, pc, next, stack::MIN_HELPER_HEADROOM + stack::MIN_COMPILE_STACK_BYTES) {
        return Ok(RESUME);
    }
    let base = rt.cx.vm.frames[fi].base as usize;
    let Some(result) = rt.cx.call_native_window(base + b as usize, c as usize) else {
        rt.cx.vm.jit_load_const_regs();
        return call_step(ctx, rt, fi, pc);
    };
    if op == Opcode::TailCall {
        return called(ctx, rt, fi, result, None);
    }
    match result {
        Ok(value) => {
            rt.cx.vm.stack[base + a as usize] = value;
            let frame = &rt.cx.vm.frames[fi];
            Ok(if frame.native_retired || frame.pc != next { RESUME } else { OK })
        }
        Err(e) => {
            rt.cx.jit_catch(fi, e)?;
            Ok(CAUGHT)
        }
    }
}

/// Runs the `Call`, `Construct` or `TailCall` at `pc`, which found no direct callee.
fn call_step(ctx: &mut JsJitCtx, rt: &mut Runtime<'_, '_>, fi: usize, pc: u32) -> JsResult<u32> {
    let (Insn { op, a, b, c }, next) = call_site(rt, fi, pc);
    if rt.cx.vm.fuel & POLL_MASK == 0 && stack::stack_budget(rt.stack_bounds) >= stack::MIN_COMPILE_STACK_BYTES {
        rt.cx.vm.frames[fi].pc = pc;
        // The call has not run. Resume there so the next taken backedge
        // can enter the new image instead of finishing the loop in Tier 1.
        if rt.cx.vm.jit_tier2_tick(fi) { return Ok(RESUME); }
    }
    if !publish(rt, fi, pc, next, stack::MIN_HELPER_HEADROOM + stack::MIN_COMPILE_STACK_BYTES) {
        return Ok(RESUME);
    }
    // The window is `[callee, this, args..]` at `b`.
    let base = rt.cx.vm.frames[fi].base as usize;
    let (window, argc) = (base + b as usize, c as usize);
    rt.cx.vm.jit_record_call(fi, pc, rt.cx.vm.stack[window]);
    let tail = op == Opcode::TailCall;
    if tail {
        let end = window + 2 + argc;
        let cx = &mut *rt.cx;
        let kind = cx.jit_padded_tail_call_kind(fi, end, argc);
        if kind != JitTailCall::Call {
            let vm = &*cx.vm;
            let due = vm.fuel & POLL_MASK <= u64::from(vm.jit_safepoint_threshold());
            let target = vm.stack[window].as_obj().and_then(|f| vm.closure_func(f));
            // The interpreter compiles, and makes the new frame's safepoint. Both cost fuel.
            let Some(compiled) = target.filter(|_| kind == JitTailCall::Replace && !due).and_then(|f| vm.jit_compiled_func(f)) else {
                cx.vm.frames[fi].pc = pc;
                return Ok(TAIL);
            };
            if let Some(ActivePool(pool)) = &rt.pool {
                remember(pool, cx, cx.vm.stack[window], CacheRequest::Call);
            }
            cx.vm.stack.truncate(end);
            return tail_replace(ctx, rt, fi, argc, &*compiled);
        }
    }
    let argc = if matches!(op, Opcode::CallSpread | Opcode::ConstructSpread) {
        rt.cx.spread_call_window(window)?
    } else { argc };
    let construct = matches!(op, Opcode::Construct | Opcode::ConstructSpread);
    let result = call(rt, fi, construct, next, window, argc);
    called(ctx, rt, fi, result, if tail { None } else { Some(base + a as usize) })
}

/// Calls the window of `argc` arguments that stands for the one of the instruction at `pc`.
fn forwarded_step(ctx: &mut JsJitCtx, rt: &mut Runtime<'_, '_>, fi: usize, pc: u32, argc: usize) -> JsResult<u32> {
    let (Insn { op, a, b, .. }, next) = call_site(rt, fi, pc);
    let base = rt.cx.vm.frames[fi].base as usize;
    let window = base + b as usize;
    if !publish(rt, fi, pc, next, stack::MIN_HELPER_HEADROOM + stack::MIN_COMPILE_STACK_BYTES) {
        // The interpreter starts the instruction over.
        if !ctx.forwarded.is_hole() {
            // The arguments of an `apply` are no part of its window.
            let moved = if op == Opcode::ForwardCall { 2 } else { 2 + argc };
            let stack = &mut rt.cx.vm.stack;
            stack.copy_within(window..window + moved, window + 1);
            stack[window] = ctx.forwarded;
        }
        return Ok(RESUME);
    }
    let stack = &mut rt.cx.vm.stack;
    stack.set_len(stack.len().max(window + 2 + argc));
    let result = call(rt, fi, false, next, window, argc);
    called(ctx, rt, fi, result, Some(base + a as usize))
}

/// Finishes the call at `pc` of frame `fi - 1`, whose direct callee `fi` left with `status`.
fn finish_step(ctx: &mut JsJitCtx, rt: &mut Runtime<'_, '_>, fi: usize, pc: u32, status: u32) -> JsResult<u32> {
    // Finish the direct call, including any interpreter continuations
    // above it. Only that frame was entered by this native caller.
    let fi = fi - std::mem::take(&mut ctx.inline_depth);
    let caller = fi - 1;
    let (Insn { a, .. }, _) = call_site(rt, caller, pc);
    let base = rt.cx.vm.frames[caller].base as usize;
    let cx = &mut *rt.cx;
    if status == DEOPT || status == RESUME {
        if status == DEOPT {
            crate::bump(&rt.stats.tier2_deopts);
            cx.vm.jit_tier2_deopt(fi);
        }
        cx.vm.jit_load_const_regs();
    }
    let result = if status == ERR {
        let e = rt.error.take().expect("native error payload");
        cx.jit_unwind_and_resume(e, fi)
    } else {
        crate::bump(&rt.stats.interpreter_fallbacks);
        run_paid(cx, fi)
    };
    called(ctx, rt, caller, result, Some(base + a as usize))
}

/// Delivers the result of a call of frame `fi` to stack slot `to`; without one, the frame
/// returns it.
fn called(
    ctx: &mut JsJitCtx,
    rt: &mut Runtime<'_, '_>,
    fi: usize,
    result: JsResult<JsValue>,
    to: Option<usize>,
) -> JsResult<u32> {
    // The callee's registers lay over those after the window's first two.
    let vm = &mut *rt.cx.vm;
    let frame = &vm.frames[fi];
    let retired = frame.native_retired;
    vm.stack.set_len(frame.base as usize + usize::from(frame.frame_size));
    vm.jit_load_const_regs();
    let value = match result {
        Ok(value) => value,
        Err(e) => {
            rt.cx.jit_catch(fi, e)?;
            return Ok(CAUGHT);
        }
    };
    let Some(to) = to else {
        vm.jit_leave_frame();
        ctx.result = value;
        return Ok(RETURN);
    };
    vm.stack[to] = value;
    Ok(if retired { RESUME } else { OK })
}

/// Calls or constructs the window of `argc` arguments at `window`, natively when the
/// callee is compiled. The caller's frame waits at `next`.
fn call(rt: &mut Runtime<'_, '_>, fi: usize, construct: bool, next: u32, window: usize, mut argc: usize) -> JsResult<JsValue> {
    let cx = &mut *rt.cx;
    let callee = fi + 1;
    let dispatch = |cx: &mut JsContext<'_>, argc| {
        cx.vm.stack.truncate(window + 2 + argc);
        cx.jit_call_step(argc, construct)?;
        if cx.vm.frames.len() > callee { cx.jit_run_callee(callee) } else { Ok(cx.vm.stack[window]) }
    };
    if let Some(ActivePool(pool)) = &rt.pool {
        // A warming or unsupported closure cannot hit a builtin or a linked
        // entry. The dispatcher owns tiering and derived construction.
        let target = cx.vm.stack[window];
        if let Some(func) = target.as_obj().and_then(|o| cx.vm.closure_func(o)) {
            if cx.vm.jit_dispatch().get(func.0 as usize).is_none_or(|d| d.fast_entry.is_null()) {
                return dispatch(cx, argc);
            }
        }
        match remember(pool, cx, target, CacheRequest::Call) {
            Some(JitBuiltin::Call) if !construct => {
                let target = cx.vm.stack[window + 1];
                if remember(pool, cx, target, CacheRequest::Call) == Some(JitBuiltin::Other) {
                    // Even on the first hit the linked JS target can use
                    // the padded call path. Keep the original result slot.
                    if argc == 0 {
                        cx.vm.stack[window] = target;
                        cx.vm.stack[window + 1] = JsValue::UNDEFINED;
                    } else {
                        cx.vm.stack.copy_within(window + 1..window + 2 + argc, window);
                        argc -= 1;
                    }
                } else if let Some(result) = cx.call_native_window(window, argc) {
                    return result;
                }
            }
            Some(JitBuiltin::InPlace) | None if !construct => {
                // A plain host function has no JS entry to compile. Like
                // the interpreter, call it with the original window rooted.
                if let Some(result) = cx.call_native_window(window, argc) {
                    return result;
                }
            }
            _ => {}
        }
    }
    let mode = if construct { JitInvoke::Construct } else { JitInvoke::CallOrLeaf };
    let end = window + 2 + argc;
    let compiled = match cx.jit_padded_invoke_with(fi, next, end, argc, mode, Arc::clone) {
        Some(JitCall::Returned) => return Ok(cx.vm.stack[window]),
        Some(JitCall::Frame(_, compiled)) => compiled,
        None => return dispatch(cx, argc),
    };
    if !pay_entry(cx) {
        return cx.jit_run_callee(callee);
    }
    match compiled.call_with_bounds(cx, callee, 0, rt.stack_bounds) {
        Ok(Some(value)) => {
            cx.jit_pop_padded_frame(value);
            Ok(cx.vm.stack[window])
        }
        Ok(None) => run_paid(cx, callee),
        Err(e) => cx.jit_unwind_and_resume(e, callee),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CacheRequest { Call, Fresh, Refill }

/// Caches the native target. A forwarding call also needs its receiver's target.
fn remember(pool: &NativePool, cx: &JsContext<'_>, callee: JsValue, request: CacheRequest) -> Option<JitBuiltin> {
    let vm = &*cx.vm;
    let entry = if let Some((target, array)) = vm.jit_callee_plan(callee) {
        let code = vm.heap.func(makepad_js::jit::FuncId(target.frame_shape as u32));
        // Factory results share code but churn identities. Stable functions
        // can use the dispatcher's first, profiled invocation.
        if request == CacheRequest::Refill && code.upvalue_descs.is_empty() { return None; }
        let mut entry = native_target(target, array);
        entry.closure = vm.jit_capture_ids(callee, code);
        if code.calls_inline() && (code.strict() || code.is_arrow()) && !code.uses_arguments() && !code.keeps_args() {
            entry.field_op.tail_limit = u8::try_from(code.param_count).unwrap_or(u8::MAX).saturating_add(1);
        }
        entry
    } else {
        if request != CacheRequest::Call { return None; }
        let (entry, builtin) = if vm.jit_is_numeric_callee(callee) {
            (numeric_entry::entry as *const u8, JitBuiltin::Numeric)
        } else if vm.jit_is_in_place_callee(callee) {
            (in_place_entry::entry as *const u8, JitBuiltin::InPlace)
        } else if vm.jit_is_call_callee(callee) {
            (forwarding_entry::entry as *const u8, JitBuiltin::Call)
        } else {
            return None;
        };
        NativeTarget { key: callee.bits() | vm.jit_realm_key(), entry, builtin, ..EMPTY_TARGET }
    };
    let slots = pool.callees.current(vm.jit_callee_epoch());
    // SAFETY: as `Callees::current`; the index is below `CALLEE_SETS`.
    let set = unsafe { &mut (*slots)[callee.bits() as usize & (CALLEE_SETS - 1)].0 };
    // A stream of fresh closures can otherwise evict both ways without
    // ever being called. Preserve the most recent demand hit in way zero.
    if request == CacheRequest::Fresh {
        set[1] = entry;
    } else {
        if set[0].key != entry.key { set[1] = set[0]; }
        set[0] = entry;
    }
    Some(entry.builtin)
}

/// The callee, whose native code is `compiled`, replaces this frame, as the interpreter's
/// `TailCall` does. Its return is this frame's: the caller finds it as if this frame had
/// returned the value.
fn tail_replace(ctx: &mut JsJitCtx, rt: &mut Runtime<'_, '_>, fi: usize, argc: usize, compiled: &dyn JsJitFunc) -> JsResult<u32> {
    let cx = &mut *rt.cx;
    if let Err(e) = cx.jit_tail_call_step(argc) {
        cx.jit_catch(fi, e)?;
        return Ok(CAUGHT);
    }
    // No safepoint was due before the transfer; one it asked for can wait for the next.
    cx.vm.fuel -= 1;
    match compiled.call_with_bounds(cx, fi, 0, rt.stack_bounds) {
        Ok(Some(value)) => {
            cx.vm.jit_leave_frame();
            ctx.result = value;
            Ok(RETURN)
        }
        Ok(None) => {
            // The replacement ran in a separate activation. A deopt there
            // can leave inlined callees above the frame we replaced.
            // finish_step must resume them through that frame's caller.
            ctx.inline_depth = cx.vm.frames.len() - (fi + 1);
            Ok(RESUME)
        }
        Err(e) => {
            cx.jit_catch(fi, e)?;
            Ok(CAUGHT)
        }
    }
}

/// Runs `step` on the frames native code published in `ctx`, whose innermost one goes on
/// in native code or, as the status says, the interpreter. That reads constant registers,
/// which direct calls leave unwritten.
#[inline(always)]
fn helper(
    ctx: &mut JsJitCtx,
    rt: &mut Runtime<'_, '_>,
    pc: u32,
    needs_constants: bool,
    step: impl FnOnce(&mut JsJitCtx, &mut Runtime<'_, '_>, usize, u32) -> JsResult<u32>,
) -> u64 {
    // guarded_host catches unwinds and sets ERR before returning
    // through native frames. Never resume the VM with a pending panic.
    if rt.panic.is_some() {
        ctx.status = ERR;
        return 0;
    }
    ctx.free.release(rt.cx.vm);
    let fi = sync(ctx, rt);
    if needs_constants { rt.cx.vm.jit_load_const_regs(); }
    let status = step(ctx, rt, fi, pc);
    if !needs_constants && !matches!(status, Ok(OK)) {
        rt.cx.vm.jit_load_const_regs();
    }
    let fi = rt.cx.vm.frames.len() - 1;
    bind(ctx, rt, fi);
    ctx.status = match status {
        Ok(status) => status,
        Err(e) => {
            rt.error = Some(e);
            ERR
        }
    };
    // The rebound register window is non-null, even when empty. On every
    // other outcome the exit reads status and result from the context.
    if ctx.status == OK { ctx.stack_ptr as u64 } else { 0 }
}

/// The running frame need not be published. Copy its function ID
/// before the helper borrows the VM, keeping no reference to the frame.
#[inline(always)]
unsafe fn running_func(ctx: &JsJitCtx) -> makepad_js::jit::FuncId {
    // SAFETY: native entry and direct calls initialize the frame before
    // using these hosts. No stack growth or reentry precedes this read.
    unsafe { (*ctx.frame).func }
}

#[cfg(all(test, any(panic = "unwind", relax)))]
fn probe_host(name: &'static str, call: impl FnOnce(*mut Activation<'_, '_>)) {
    let mut js = makepad_js::JsRuntime::new();
    js.with_context(None, |cx| {
        let mut active = Activation {
            ctx: new_context(0),
            rt: Runtime { cx, stats: &Stats::default(), pool: None, stack_bounds: None, panic: None, error: None },
        };
        active.ctx.panicked = u32::MAX;
        call(&mut active);
        assert_eq!((active.ctx.panicked, active.ctx.status), (1, ERR));
        assert_eq!(active.rt.panic.unwrap().downcast_ref::<&str>(), Some(&name));
        Ok(())
    }).unwrap();
}

// Relax supplies catch_unwind even when its target reports panic=abort.
// Return through the generated frames before unwinding Rust. The caller
// branches out before it uses either the dummy result or a VM pointer.
macro_rules! guarded_host {
    (fn $name:ident($rt:ident: &Runtime $(, $arg:ident: $ty:ty)*) -> $ret:ty $body:block) => {
        guarded_host! {
            unsafe fn $name(ctx: *mut Activation $(, $arg: $ty)*) -> $ret {
                #[inline(always)]
                fn read($rt: &Runtime<'_, '_> $(, $arg: $ty)*) -> $ret $body
                // SAFETY: the caller keeps the activation alive during this synchronous
                // read. Slot pointers expire before reentry or mutation by the VM.
                let active = unsafe { &*ctx };
                read(&active.rt $(, $arg)*)
            }
        }
    };
    ($(#[$m:meta])* fn $name:ident($ctx:ident: &mut JsJitCtx, $rt:ident: &mut Runtime $(, $arg:ident: $ty:ty)*) $(-> $ret:ty)? $body:block) => {
        guarded_host! {
            $(#[$m])* unsafe fn $name(raw: *mut Activation $(, $arg: $ty)*) $(-> $ret)? {
                #[inline(always)]
                fn invoke($ctx: &mut JsJitCtx, $rt: &mut Runtime<'_, '_> $(, $arg: $ty)*) $(-> $ret)? $body
                // SAFETY: suspended native code grants this host exclusive
                // access to the activation. A host that can reenter publishes
                // the frame and rebinds its views.
                let Activation { ctx, rt } = unsafe { &mut *raw };
                invoke(ctx, rt $(, $arg)*)
            }
        }
    };
    ($(#[$m:meta])* unsafe fn $name:ident($ctx:ident: *mut Activation $(, $arg:ident: $ty:ty)*) $(-> $ret:ty)? $body:block) => {
        mod $name {
            use super::*;

            #[cfg(all(test, any(panic = "unwind", relax)))]
            #[test]
            fn catches_unwind() {
                // SAFETY: the probe owns a live runtime. The test marker
                // injects the panic before any placeholder argument is used.
                probe_host(stringify!($name), |ctx| unsafe {
                    entry(ctx $(, <$ty>::default())*);
                });
            }

            relax_backend::host_fn! {
                $(#[$m])* pub(super) unsafe fn entry($ctx: *mut Activation<'_, '_> $(, $arg: $ty)*) $(-> $ret)? {
                    #[cfg(all(panic = "abort", not(relax)))]
                    { $body }
                    #[cfg(any(panic = "unwind", relax))]
                    match catch_unwind(AssertUnwindSafe(|| {
                        #[cfg(test)]
                        // SAFETY: every synchronous entry receives a live activation.
                        if unsafe { (*$ctx).ctx.panicked } == u32::MAX {
                            resume_unwind(Box::new(stringify!($name)));
                        }
                        $body
                    })) {
                        Ok(value) => value,
                        Err(payload) => {
                            // SAFETY: the activation is exclusive to this entry until
                            // return. No pointers into movable VM storage are used.
                            let Activation { ctx, rt } = unsafe { &mut *$ctx };
                            ctx.panicked = 1;
                            ctx.status = ERR;
                            rt.panic = Some(payload);
                            Default::default()
                        }
                    }
                }
            }
        }
    };
}

guarded_host! {
    fn host_read_object(rt: &Runtime, bits: u64) -> JitObjectSlot {
        rt.cx.vm.jit_read_object_slot(JsValue::from_jit_bits(bits)).unwrap_or_default()
    }
}

guarded_host! {
    fn host_write_object(_ctx: &mut JsJitCtx, rt: &mut Runtime, bits: u64) -> JitObjectSlot {
        rt.cx.vm.jit_object_slot(JsValue::from_jit_bits(bits), true).unwrap_or_default()
    }
}

guarded_host! {
    fn host_constructor_proto(rt: &Runtime, callee: u64) -> u64 {
        rt.cx.vm.jit_constructor_proto(JsValue::from_jit_bits(callee)).unwrap_or(JsValue::HOLE).bits()
    }
}

guarded_host! {
    fn host_forward_apply(rt: &Runtime, slot: u64, expected: u64, header: u64, apply: u64) -> u64 {
        rt.cx.vm.jit_forward_apply(slot, expected, header, apply).unwrap_or(JsValue::HOLE).bits()
    }
}

guarded_host! {
    fn host_init_slot(
        ctx: &mut JsJitCtx, rt: &mut Runtime,
        callee: u64, func: u32, argc: u32, unchanged: u32
    ) -> Completion {
        let Some(object) = ctx.free.reserved() else { return Completion::default() };
        let Some(ActivePool(pool)) = &rt.pool else { return Completion::default() };
        let plans = pool.callees.plans.borrow();
        let index = callee as usize % INIT_SITES;
        let init = &plans.entries[index];
        if plans.keys[index] != callee || init.func != func || init.argc != argc
            || (init.method != 0 && init.zero_default && unchanged == 0)
        {
            return Completion::default();
        }
        let entries = if init.method == 0 { 1 } else { 2 };
        if ctx.frame.wrapping_add(entries) >= ctx.frames_end
            || ctx.ops_left & POLL_MASK < u64::from(ctx.threshold) + entries as u64
        {
            return Completion::default();
        }
        // No refill or callback between the fuel check and construction.
        let Some(slot) = rt.cx.vm.jit_init_slot(JsValue::from_jit_bits(callee), init, object)
            else { return Completion::default() };
        #[cfg(test)]
        { crate::bump(&rt.stats.inline_initializers); }
        ctx.init_header = init.header;
        ctx.ops_left -= entries as u64;
        Completion { value: slot.object as usize as u64, status: object.bits() }
    }
}

guarded_host! {
    fn host_inherited_slot(rt: &Runtime, bits: u64, header: u64, operand: u64, array: u32) -> u64 {
        rt.cx.vm.jit_inherited_slot(JsValue::from_jit_bits(bits), header, operand, array != 0).bits()
    }
}

guarded_host! {
    fn host_read_slot(rt: &Runtime, operand: u64) -> u64 {
        rt.cx.vm.jit_read_slot(operand).bits()
    }
}

guarded_host! {
    fn host_field_chain(rt: &Runtime, bits: u64, func: u32, indices: u32, chain: u32) -> Completion {
        let vm = &*rt.cx.vm;
        let func = makepad_js::jit::FuncId(func);
        let [first, second] = vm.jit_field_pair(JsValue::from_jit_bits(bits), func, indices as u16, (indices >> 16) as u16, chain != 0);
        #[cfg(test)]
        if chain != 0 && !second.is_hole() { crate::bump(&rt.stats.prefetched_chains); }
        Completion { value: first.bits(), status: second.bits() }
    }
}

guarded_host! {
    fn host_own_chain(rt: &Runtime, bits: u64, shape: u32, slot: u32, target: u32, field: u32) -> Completion {
        let child = rt.cx.vm.jit_own_slot(JsValue::from_jit_bits(bits), shape, slot);
        let value = rt.cx.vm.jit_own_slot(child, target, field);
        #[cfg(test)]
        if !value.is_hole() { crate::bump(&rt.stats.data_chains); }
        Completion { value: child.bits(), status: value.bits() }
    }
}

guarded_host! {
    fn host_inherited_chain(rt: &Runtime, bits: u64, shape: u32, slot: u32, header: u64, operand: u64) -> Completion {
        let child = rt.cx.vm.jit_own_slot(JsValue::from_jit_bits(bits), shape, slot);
        let value = rt.cx.vm.jit_inherited_chain(child, header, operand, None);
        #[cfg(test)]
        if !value.is_hole() { crate::bump(&rt.stats.data_chains); }
        Completion { value: child.bits(), status: value.bits() }
    }
}

guarded_host! {
    fn host_inherited_field(rt: &Runtime, bits: u64, row: u64, header: u64, operand: u64, callee: u64) -> Completion {
        let (shape, slot, field) = ((row >> 32) as u32, row as u16, (row >> 16) as u16);
        let child = rt.cx.vm.jit_own_slot(JsValue::from_jit_bits(bits), shape, slot.into());
        let value = rt.cx.vm.jit_inherited_chain(child, header, operand, Some((callee, field)));
        #[cfg(test)]
        if !value.is_hole() { crate::bump(&rt.stats.data_chains); }
        Completion { value: child.bits(), status: value.bits() }
    }
}

guarded_host! {
    fn host_empty_init(ctx: &mut JsJitCtx, rt: &mut Runtime, callee: u64) -> u64 {
        let vm = &mut *rt.cx.vm;
        let result = vm.jit_empty_init(JsValue::from_jit_bits(callee), ctx.ops_left, &mut ctx.free);
        ctx.free.publish(vm);
        bind_budget(ctx, vm);
        let Some((value, entries)) = result else { return JsValue::HOLE.bits() };
        ctx.ops_left -= u64::from(entries);
        value.bits()
    }
}

guarded_host! {
    fn host_live_method(rt: &Runtime, bits: u64, func: u32, child: u32, pair: u32) -> Completion {
        let receiver = JsValue::from_jit_bits(bits);
        let [method, field] = rt.cx.vm.jit_method_field(receiver, makepad_js::jit::FuncId(func), pair as u16,
            makepad_js::jit::FuncId(child), (pair >> 16) as u16);
        Completion { value: method.bits(), status: field.bits() }
    }
}

guarded_host! {
    fn host_copy_own(_ctx: &mut JsJitCtx, rt: &mut Runtime, func: u32, pair: u64, from: u64, to: u64) -> u64 {
        let sites = [pair as u16, (pair >> 16) as u16];
        rt.cx.vm.jit_copy_own(makepad_js::jit::FuncId(func), sites, (pair >> 32) as u16,
            JsValue::from_jit_bits(from), JsValue::from_jit_bits(to)).bits()
    }
}

guarded_host! {
    fn host_live_own(rt: &Runtime, func: u32, ic: u32, bits: u64) -> u64 {
        let vm = &*rt.cx.vm;
        let (func, obj) = (makepad_js::jit::FuncId(func), JsValue::from_jit_bits(bits));
        let value = vm.jit_current_own(func, ic as u16, obj);
        if !value.is_hole() { return value.bits(); }
        vm.jit_fast_get_prop(func, ic as u16, obj).unwrap_or(JsValue::HOLE).bits()
    }
}

guarded_host! {
    fn host_inline_prop(rt: &Runtime, func: u32, ic: u32, bits: u64) -> u64 {
        rt.cx.vm.jit_fast_get_prop(makepad_js::jit::FuncId(func), ic as u16, JsValue::from_jit_bits(bits))
            .unwrap_or(JsValue::HOLE).bits()
    }
}

guarded_host! {
    fn host_method_field(rt: &Runtime, bits: u64, header: u64, operand: u64, callee: u64, field: u32) -> u64 {
        rt.cx.vm.jit_inherited_chain(JsValue::from_jit_bits(bits), header, operand, Some((callee, field as u16))).bits()
    }
}

guarded_host! {
    fn host_own_slot(rt: &Runtime, bits: u64, shape: u32, slot: u32) -> u64 {
        rt.cx.vm.jit_own_slot(JsValue::from_jit_bits(bits), shape, slot).bits()
    }
}

guarded_host! {
    fn host_write_inline(_ctx: &mut JsJitCtx, rt: &mut Runtime, bits: u64, offset: u64) -> u64 {
        rt.cx.vm.jit_write_inline(JsValue::from_jit_bits(bits), offset as usize) as usize as u64
    }
}

guarded_host! {
    fn host_read_dense(rt: &Runtime, bits: u64, packed: u32) -> JitDenseSlot {
        rt.cx.vm.jit_read_dense_slot(JsValue::from_jit_bits(bits), packed != 0).unwrap_or_default()
    }
}

guarded_host! {
    fn host_write_dense(_ctx: &mut JsJitCtx, rt: &mut Runtime, bits: u64, packed: u32) -> JitDenseSlot {
        rt.cx.vm.jit_write_dense_slot(JsValue::from_jit_bits(bits), packed != 0).unwrap_or_default()
    }
}

guarded_host! {
    /// Refill a displaced closure without releasing the caller's window.
    /// Keep polling, tier changes and uncompiled callees on the dispatcher.
    fn host_link_closure(ctx: &mut JsJitCtx, rt: &mut Runtime, bits: u64, pc: u32) -> u64 {
        let Some(ActivePool(pool)) = &rt.pool else { return 0 };
        let callee = JsValue::from_jit_bits(bits);
        if ctx.ops_left & POLL_MASK == 0 || remember(pool, rt.cx, callee, CacheRequest::Refill).is_none() {
            return 0;
        }
        // The demand entry is way zero. Refresh the view after mutating
        // the set, as in host_make. Recording can charge profile storage
        // but cannot run script or collect.
        ctx.callees = pool.callees.current(rt.cx.vm.jit_callee_epoch()).cast();
        let fi = sync(ctx, rt);
        ctx.free.publish(rt.cx.vm);
        rt.cx.vm.jit_record_call(fi, pc, callee);
        bind_budget(ctx, rt.cx.vm);
        ctx.callees.wrapping_add(bits as usize & (CALLEE_SETS - 1)) as u64
    }
}

guarded_host! {
    fn host_capture_ids(rt: &Runtime, bits: u64, count: u32) -> u64 {
        let vm = &*rt.cx.vm;
        let cells = &vm.jit_capture_cells(JsValue::from_jit_bits(bits))[..count as usize];
        for &id in &cells[JitCaptureIds::default().len()..] { vm.heap.upvalue(id); }
        // The native prologue copies these ids before any other host call.
        cells.as_ptr() as usize as u64
    }
}

guarded_host! {
    fn host_upvalue_field(ctx: &mut JsJitCtx, rt: &mut Runtime, bits: u64, index: u32, ic: u32) -> Completion {
        let vm = &*rt.cx.vm;
        let [slot] = vm.jit_read_upvalues(JsValue::from_jit_bits(bits), [index as usize], ctx.stack_base);
        // SAFETY: As in UpvalueSlot, the verified cell belongs to this
        // active closure. No reentry, collection or stack growth intervenes.
        let (receiver, func) = unsafe { (*slot, running_func(ctx)) };
        let value = vm.jit_current_own(func, ic as u16, receiver);
        Completion { value: receiver.bits(), status: value.bits() }
    }
}

guarded_host! {
    fn host_upvalue_pair(ctx: &mut JsJitCtx, rt: &mut Runtime, bits: u64, a: u32, b: u32) -> Completion {
        let vm = &*rt.cx.vm;
        let [x, y] = vm.jit_read_upvalues(JsValue::from_jit_bits(bits), [a as usize, b as usize], ctx.stack_base);
        Completion { value: x as usize as u64, status: y as usize as u64 }
    }
}

guarded_host! {
    fn host_upvalue_slot(ctx: &mut JsJitCtx, rt: &mut Runtime, bits: u64, index: u32, write: u32) -> u64 {
        let vm = &mut *rt.cx.vm;
        vm.jit_upvalue_slot(JsValue::from_jit_bits(bits), index as usize, write != 0, ctx.stack_base) as usize as u64
    }
}

guarded_host! {
    /// The native entry of a `Math` function. Its caller pops a frame, which this one needs
    /// no contents for.
    unsafe fn numeric_entry(ctx: *mut Activation, call: u64, window: *mut JsValue, _callee: *const NativeTarget) -> Completion {
        // SAFETY: a native caller passes its live activation and call window.
        let (active, callee, args) = unsafe {
            (&mut *ctx, *window.sub(2), std::slice::from_raw_parts(window, (call & ARGC) as usize))
        };
        match active.rt.cx.vm.jit_fast_numeric_call(callee, args) {
            Some(value) if call & CONSTRUCT == 0 => {
                let ctx = &mut active.ctx;
                ctx.frame = ctx.frame.wrapping_add(1);
                ctx.stack_ptr = window;
                Completion { value: value.bits(), status: RETURN.into() }
            }
            _ => Completion { value: 0, status: MISS.into() },
        }
    }
}

#[inline]
fn in_place(ctx: &mut JsJitCtx, vm: &mut Vm, callee: JsValue, this: JsValue, args: &[JsValue]) -> Option<JsValue> {
    ctx.free.publish(vm);
    let result = vm.jit_builtin_call(callee, this, args, ctx.ops_left);
    bind_budget(ctx, vm);
    let (value, ticks) = result?;
    ctx.ops_left -= u64::from(ticks);
    Some(value)
}

guarded_host! {
    fn host_regexp(ctx: &mut JsJitCtx, rt: &mut Runtime, callee: u64, this: u64, arg: u64, slot: u32) -> u64 {
        let [callee, this, arg] = [callee, this, arg].map(JsValue::from_jit_bits);
        let vm = &mut *rt.cx.vm;
        if vm.jit_regexp_reject(callee, this, arg) { return JsValue::NULL.bits(); }
        if slot == u32::MAX || stack::stack_budget(rt.stack_bounds).min(vm.native_stack_remaining() as u64)
            < stack::MIN_HELPER_HEADROOM + stack::MIN_COMPILE_STACK_BYTES {
            return JsValue::HOLE.bits();
        }
        // The intrinsic cannot call script, collect, or grow the VM stack.
        // Settle allocation charges before its heap headroom check.
        ctx.free.publish(vm);
        let result = vm.jit_discarded_regexp(callee, this, arg, slot);
        bind_budget(ctx, vm);
        result.unwrap_or(JsValue::HOLE).bits()
    }
}

guarded_host! {
    fn host_in_place(ctx: &mut JsJitCtx, rt: &mut Runtime, callee: u64, this: u64, arg: u64, argc: u32) -> u64 {
        let vm = &mut *rt.cx.vm;
        let [callee, this, arg] = [callee, this, arg].map(JsValue::from_jit_bits);
        in_place(ctx, vm, callee, this, &[arg][..argc as usize]).unwrap_or(JsValue::HOLE).bits()
    }
}

guarded_host! {
    /// The native entry of another builtin that some calls complete in place, as `numeric_entry`.
    unsafe fn in_place_entry(ctx: *mut Activation, call: u64, window: *mut JsValue, _callee: *const NativeTarget) -> Completion {
        let argc = (call & ARGC) as usize;
        if argc > 2 || call & CONSTRUCT != 0 {
            return Completion { value: 0, status: MISS.into() };
        }
        // SAFETY: a native caller passes its live activation and call window.
        // The last two words always exist, even for an empty argument
        // list. Copy before the builtin takes a mutable VM.
        let (callee, this, pair, active) = unsafe {
            let end = window.add(argc);
            (*window.sub(2), *window.sub(1), [*end.sub(2), *end.sub(1)], &mut *ctx)
        };
        let Activation { ctx, rt } = active;
        let Some(value) = in_place(ctx, rt.cx.vm, callee, this, &pair[2 - argc..]) else {
            return Completion { value: 0, status: MISS.into() };
        };
        ctx.frame = ctx.frame.wrapping_add(1);
        ctx.stack_ptr = window;
        Completion { value: value.bits(), status: RETURN.into() }
    }
}

guarded_host! {
    /// The native entry of `Function.prototype.call`, for a site that does not know it.
    unsafe fn forwarding_entry(_ctx: *mut Activation, _call: u64, _window: *mut JsValue, _callee: *const NativeTarget) -> Completion {
        Completion { value: JsValue::HOLE.bits(), status: MISS.into() }
    }
}

const FAST_HOST_BASE: u32 = 100;

// Only entries emitted by guarded_host! can be registered. Keep symbol
// numbers, relocation targets and coverage checks in exactly the same order.
macro_rules! fast_hosts {
    ($($kind:ident => $name:ident,)+) => {
        #[derive(Clone, Copy)]
        pub(crate) enum FastHost { $($kind),+ }

        impl FastHost {
            fn address(index: usize) -> Option<u64> {
                let entries = [$($name::entry as *const ()),+];
                entries.get(index).map(|p| *p as usize as u64)
            }
        }

        #[test]
        fn fast_host_boundaries() {
            let registered = [$(FastHost::$kind),+];
            let registered_total = registered.len();
            let covered = registered.into_iter().zip([$($name::entry as *const ()),+])
                .filter(|(kind, address)| resolve(Reloc::Sym(kind.sym())) == Some(*address as usize as u64))
                .count();
            eprintln!("FastHost covered={covered} registered_total={registered_total}");
            assert!(registered_total >= 35);
            assert_eq!(covered, registered_total);
            assert!(FastHost::address(registered_total).is_none());
        }
    };
}

fast_hosts! {
    GetProp => host_fast_get_prop,
    SetProp => host_fast_set_prop,
    DefineProp => host_define_prop,
    Getter => host_getter,
    Setter => host_setter,
    SetterGetter => host_setter_getter,
    TypedView => host_typed_view,
    GetElem => host_fast_get_elem,
    DeleteElem => host_delete_elem,
    ForInInit => host_for_in_init,
    ForInNext => host_for_in_next,
    NoInstanceFields => host_no_instance_fields,
    GetIterator => host_get_iterator,
    IteratorNext => host_iterator_next,
    NumberString => host_number_string,
    Spread => host_spread,
    SetElem => host_fast_set_elem,
    GetGlobal => host_fast_get_global,
    SetGlobal => host_fast_set_global,
    NumericCall => host_fast_numeric_call,
    LeafCall => host_leaf_call,
    InPlace => host_in_place,
    RegExp => host_regexp,
    InstanceOf => host_fast_instance_of,
    InstanceField => host_instance_field,
    Construct => host_construct,
    FreshObject => host_fresh_object,
    NewObject => host_new_object,
    EmptyArray => host_empty_array,
    EmptyInit => host_empty_init,
    SaveArgs => host_save_args,
    ClearRegisters => host_clear_registers,
    LeaveFrame => host_leave_frame,
    CloseFrameCells => host_close_frame_cells,
    ForwardArguments => host_forward_arguments,
    CallForwarded => host_call_forwarded,
    FinishCall => host_finish_call,
    Make => host_make,
    NewArray => host_new_array,
    Concat => host_concat,
    StrictEquals => host_strict_equals,
    TypeOf => host_typeof,
    Sin => host_sin,
    Cos => host_cos,
    DeoptPushFrame => host_deopt_push_frame,
    ClosureEnvironment => host_closure_environment,
    InlineGlobal => host_inline_global,
    InlineProp => host_inline_prop,
    LiveOwn => host_live_own,
    LiveMethod => host_live_method,
    LooseEquals => host_loose_equals,
    Truthy => host_truthy,
    BoxNumber => host_box_number,
    NumericPair => host_numeric_pair,
    ReadObject => host_read_object,
    WriteObject => host_write_object,
    InitSlot => host_init_slot,
    ConstructorProto => host_constructor_proto,
    ForwardApply => host_forward_apply,
    InheritedSlot => host_inherited_slot,
    ReadSlot => host_read_slot,
    WriteInline => host_write_inline,
    ReadDense => host_read_dense,
    WriteDense => host_write_dense,
    OwnChain => host_own_chain,
    FieldChain => host_field_chain,
    InheritedChain => host_inherited_chain,
    InheritedField => host_inherited_field,
    MethodField => host_method_field,
    OwnSlot => host_own_slot,
    CopyOwn => host_copy_own,
    LinkClosure => host_link_closure,
    CaptureIds => host_capture_ids,
    UpvalueSlot => host_upvalue_slot,
    UpvalueField => host_upvalue_field,
    UpvaluePair => host_upvalue_pair,
    HasProperty => host_has_property,
}

guarded_host! {
    fn host_numeric_pair(_rt: &Runtime, op: u32, a: u64, b: u64) -> u64 {
        makepad_js::jit::numeric_pair(op as u8, JsValue::from_jit_bits(a), JsValue::from_jit_bits(b))
            .unwrap_or(JsValue::HOLE).bits()
    }
}

guarded_host! {
    unsafe fn host_box_number(_ctx: *mut Activation, value: f64) -> u64 { JsValue::number(value).bits() }
}

guarded_host! {
    fn host_deopt_push_frame(ctx: &mut JsJitCtx, rt: &mut Runtime, next: u32, dest: u32, window: u32, argc: u32) {
        // The prologue reserved both stacks. No script or collection
        // runs between publication and the last inline frame's stores.
        let fi = sync(ctx, rt);
        if ctx.inline_depth == 0 { crate::bump(&rt.stats.tier2_inline_deopts); }
        ctx.inline_depth += 1;
        let vm = &mut *rt.cx.vm;
        vm.jit_load_const_regs();
        vm.jit_restore_call(next, dest as u16, window as u16, argc as u16);
        ctx.frames = vm.frames.as_mut_ptr();
        ctx.frame = ctx.frames.wrapping_add(fi + 1);
        bind_stack(ctx, vm, vm.frames[fi + 1].base as usize);
    }
}

guarded_host! {
    fn host_closure_environment(rt: &Runtime, bits: u64, func: u32) -> u64 {
        let vm = &*rt.cx.vm;
        let Some(id) = JsValue::from_jit_bits(bits).as_obj() else { return 0 };
        if !vm.heap.is_live_obj(id) || vm.closure_func(id) != Some(makepad_js::jit::FuncId(func))
            || !vm.jit_closure_ready(id) || vm.fn_realm_of(id) != vm.current_realm() { return 0; }
        bits
    }
}

guarded_host! {
    fn host_loose_equals(rt: &Runtime, a: u64, b: u64) -> u64 {
        rt.cx.vm.loose_equals_plain(JsValue::from_jit_bits(a), JsValue::from_jit_bits(b)).map_or(2, u64::from)
    }
}

guarded_host! {
    fn host_truthy(rt: &Runtime, v: u64) -> u64 {
        u64::from(rt.cx.vm.truthy(JsValue::from_jit_bits(v)))
    }
}

/// Lexical bindings and inline slots use the same host as a cache refill.
#[inline]
fn read_global(vm: &mut Vm, func: makepad_js::jit::FuncId, ic: u16) -> u64 {
    use makepad_js::jit::{JitAccess, JIT_IC_WAYS};
    if let Some(row) = vm.jit_mono_ics(func).get(usize::from(ic) * JIT_IC_WAYS) {
        if matches!(row.access, JitAccess::Lexical | JitAccess::Global) && row.epoch == vm.jit_global_epoch() {
            return vm.jit_read_slot(row.slot).bits();
        }
    }
    let Some(value) = vm.jit_read_global(func, ic) else { return JsValue::HOLE.bits() };
    vm.jit_refresh_global(func, ic, false);
    value.bits()
}

guarded_host! {
    fn host_inline_global(_ctx: &mut JsJitCtx, rt: &mut Runtime, func: u32, ic: u32) -> u64 {
        read_global(rt.cx.vm, makepad_js::jit::FuncId(func), ic as u16)
    }
}

guarded_host! {
    unsafe fn host_sin(_ctx: *mut Activation, x: f64) -> f64 { x.sin() }
}
guarded_host! {
    unsafe fn host_cos(_ctx: *mut Activation, x: f64) -> f64 { x.cos() }
}

impl FastHost {
    pub fn sym(self) -> Sym {
        Sym::new(FAST_HOST_BASE + self as u32)
    }
}

guarded_host! {
    fn host_fast_get_prop(ctx: &mut JsJitCtx, rt: &mut Runtime, ic: u32, obj_bits: u64, refresh: u32) -> u64 {
        // SAFETY: native code entered with an initialized current frame.
        let func = unsafe { running_func(ctx) };
        let vm = &mut *rt.cx.vm;
        let obj = JsValue::from_jit_bits(obj_bits);
        if refresh != 0 { vm.jit_refresh_ic(func, ic as u16, PropAccess::Get, obj); }
        vm.jit_fast_get_prop(func, ic as u16, obj).unwrap_or(JsValue::HOLE).bits()
    }
}
guarded_host! {
    fn host_define_prop(ctx: &mut JsJitCtx, rt: &mut Runtime, func: u32, ic: u32, obj: u64, value: u64) {
        let obj = JsValue::from_jit_bits(obj).as_obj().expect("literal object");
        ctx.free.publish(rt.cx.vm);
        rt.cx.jit_define_prop(makepad_js::jit::FuncId(func), ic as u16, obj, JsValue::from_jit_bits(value));
        bind_budget(ctx, rt.cx.vm);
    }
}
guarded_host! {
    fn host_fast_set_prop(ctx: &mut JsJitCtx, rt: &mut Runtime, ic: u32, obj_bits: u64, val_bits: u64) -> u64 {
        // SAFETY: native code entered with an initialized current frame.
        let func = unsafe { running_func(ctx) };
        let vm = &mut *rt.cx.vm;
        let obj = JsValue::from_jit_bits(obj_bits);
        // Storing can give the object another shape.
        vm.jit_refresh_ic(func, ic as u16, PropAccess::Set, obj);
        ctx.free.publish(vm);
        let ok = vm.jit_fast_set_prop(func, ic as u16, obj, JsValue::from_jit_bits(val_bits));
        if ok || obj.as_obj() == Some(vm.global) {
            bind_budget(ctx, vm);
        }
        u64::from(ok)
    }
}

// Pass the continuation and destination from the verified instruction.
// Resolving a hot accessor need not look up or decode bytecode again.
const METHOD: u64 = 1 << 40;
const LOOKUP_PAIR: u64 = 1 << 41;

pub(crate) fn accessor_site(site: Site, lookup: bool) -> u64 {
    let kind = match site.insn.op {
        Opcode::GetMethodIC | Opcode::GetThisMethodIC => METHOD,
        _ => 0,
    };
    let width = site.next - site.pc;
    debug_assert!(width <= u8::MAX as usize && site.insn.a <= u16::MAX as u32);
    let source = if lookup { LOOKUP_PAIR } else { 0 };
    site.next as u64 | (width as u64) << 32 | kind | source | u64::from(site.insn.a) << 48
}

/// One-word instructions leave enough space for both IC indices,
/// the getter's registers and the first continuation in one argument.
pub(crate) fn accessor_pair(setter: Site, global: Option<Site>, getter: Site) -> Option<u64> {
    if setter.next != setter.pc + 1 || getter.next != getter.pc + 1 { return None; }
    let global = match global {
        Some(g) if g.next == g.pc + 1 && g.insn.b < u16::MAX as u32 => g.insn.b,
        Some(_) => return None,
        None => u16::MAX.into(),
    };
    Some(u64::from(u16::try_from(setter.next).ok()?)
        | u64::from(u8::try_from(getter.insn.b).ok()?) << 16
        | u64::from(u8::try_from(getter.insn.a).ok()?) << 24
        | u64::from(global) << 32 | u64::from(getter.insn.c) << 48)
}

guarded_host! {
    fn host_getter(ctx: &mut JsJitCtx, rt: &mut Runtime, info: u64, slot: u64, receiver: u64, key: u64) -> u64 {
        accessor_direct::<false>(ctx, rt, info, slot, receiver, key, 0, None)
    }
}

guarded_host! {
    fn host_setter(ctx: &mut JsJitCtx, rt: &mut Runtime, info: u64, slot: u64, receiver: u64, key: u64, value: u64) -> u64 {
        accessor_direct::<true>(ctx, rt, info, slot, receiver, key, value, None)
    }
}

guarded_host! {
    fn host_setter_getter(ctx: &mut JsJitCtx, rt: &mut Runtime, pair: u64, slot: u64, receiver: u64, key: u64, value: u64) -> u64 {
        let info = u64::from(pair as u16) | (1 << 32) | LOOKUP_PAIR;
        // Both continuations belong to verified instructions in this frame.
        accessor_direct::<true>(ctx, rt, info, slot, receiver, key, value, Some(pair))
    }
}

/// A callback loop can repeatedly expose the same published frame. A
/// direct call may instead have moved either stack or deferred arguments.
#[inline(always)]
fn sync_accessor(ctx: &mut JsJitCtx, rt: &mut Runtime<'_, '_>) -> usize {
    let vm = &mut *rt.cx.vm;
    if let Some(frame) = vm.frames.last() {
        let current = ctx.pending_frame.is_null() & std::ptr::eq(vm.frames.as_ptr(), ctx.frames)
            & std::ptr::eq(frame, ctx.frame) & (vm.stack.len() == frame.base as usize + usize::from(frame.frame_size));
        if current {
            vm.fuel = ctx.ops_left;
            return vm.frames.len() - 1;
        }
    }
    sync(ctx, rt)
}

/// Specialize the pair lookup and argument slice for each call signature.
/// No pointer into the holder or its pair survives a self-replacing getter.
#[inline(always)]
fn accessor_direct<const WRITE: bool>(
    ctx: &mut JsJitCtx, rt: &mut Runtime<'_, '_>, mut info: u64, slot: u64, receiver: u64, key: u64, value: u64, after: Option<u64>,
) -> u64 {
    // Generated callers have flushed the live window and dropped dense views.
    ctx.free.release(rt.cx.vm);
    let fi = sync_accessor(ctx, rt);
    let mut next = info as u32;
    let marker = 0u8;
    let vm = &mut *rt.cx.vm;
    if (std::ptr::addr_of!(marker) as usize) < ctx.native_floor {
        vm.frames[fi].pc = next - ((info >> 32) as u8 as u32);
        rt.stats.helper_stack_bailouts.fetch_add(1, Relaxed);
        return rebind_accessor(ctx, rt, Ok(RESUME));
    }
    vm.frames[fi].pc = next;
    let snapshot = makepad_js::jit::AccessorSnapshot::capture(vm);
    let mut receiver = JsValue::from_jit_bits(receiver);
    let mut slot = JsValue::from_jit_bits(slot);
    if info & LOOKUP_PAIR != 0 && (slot.is_hole() || vm.jit_proto_epoch() != ctx.proto_epoch
        || vm.jit_accessor_key(receiver, WRITE) != Some(key))
    {
        slot = lookup_accessor(vm, fi, info, receiver, WRITE);
    }
    let arg = WRITE.then(|| JsValue::from_jit_bits(value));
    let mut getter = false;
    let v = rt.cx.jit_plain_accessors(slot, receiver, arg, |vm| {
        let pair = after?;
        if !snapshot.current(vm) || vm.frames.len() != fi + 1 || vm.frames[fi].native_retired
            || vm.frames[fi].pc != next
            || vm.stack.len() != vm.frames[fi].base as usize + usize::from(vm.frames[fi].frame_size)
        {
            return None;
        }
        // Read the current binding and the current getter even for an
        // apparently identical receiver. Neither lookup runs script.
        let func = vm.frames[fi].func;
        let source = vm.frames[fi].base as usize + usize::from((pair >> 16) as u8);
        let global = (pair >> 32) as u16;
        let current = if global == u16::MAX { vm.stack[source] } else { receiver };
        let Some((object, new_slot)) = next_accessor(vm, func, global, (pair >> 48) as u16, current) else {
            return None;
        };
        slot = new_slot;
        receiver = object;
        if global != u16::MAX {
            vm.stack[source] = receiver;
            next += 1;
        }
        next += 1;
        info = u64::from(next) | (1 << 32) | u64::from((pair >> 24) as u8) << 48;
        vm.frames[fi].pc = next;
        getter = true;
        Some((slot, receiver))
    });
    let v = match v {
        Some(Ok(v)) => v,
        Some(Err(e)) => return accessor_exception(ctx, rt, fi, e),
        None => return slow_accessor(ctx, rt, fi, info, slot, receiver, if getter { None } else { arg }),
    };
    if after.is_some() && !getter {
        return finish_accessor(ctx, rt, fi, info, receiver, true, v);
    }
    let vm = &mut *rt.cx.vm;
    // Allocation covers arena growth. Host code can also reserve
    // the public stacks without running any JavaScript.
    if snapshot.unchanged(vm)
        && vm.frames.as_ptr() == ctx.frames && vm.frames.len() == fi + 1
        && !vm.frames[fi].native_retired && vm.frames[fi].pc == next && !v.is_hole()
        && (vm.stack.as_ptr() == ctx.stack_base) & (vm.stack.as_ptr().wrapping_add(vm.stack.capacity()) == ctx.stack_end)
        & (vm.saved_args.as_ptr() == ctx.saved_args) & (vm.saved_args.len() == ctx.saved_len)
        & (vm.frames.as_ptr().wrapping_add(vm.frames.capacity().min(vm.budget.max_call_depth)) == ctx.frames_end)
    {
        ctx.ops_left = vm.fuel;
        // release() revoked all unused allocation credit before the call.
        bind_views(ctx, vm);
        return v.bits();
    }
    finish_accessor(ctx, rt, fi, info, receiver, WRITE && after.is_none(), v)
}

/// After the setter the getter and its receiver can both have changed.
/// A miss resumes before the intervening load, if there is one.
#[inline(always)]
fn next_accessor(vm: &Vm, func: makepad_js::jit::FuncId, global: u16, getter: u16, receiver: JsValue)
    -> Option<(JsValue, JsValue)>
{
    use makepad_js::jit::{JitAccess, JIT_IC_WAYS};
    let rows = vm.jit_mono_ics(func);
    let at = |ic: u16| rows.get(usize::from(ic) * JIT_IC_WAYS);
    let row = at(getter)?;
    if row.access != JitAccess::Getter || row.epoch != vm.jit_proto_epoch() { return None; }
    let key = vm.jit_accessor_key(receiver, false)?;
    let obj = if global == u16::MAX {
        receiver
    } else {
        let binding = at(global)?;
        if binding.epoch != vm.jit_global_epoch() || !matches!(binding.access, JitAccess::Global | JitAccess::Lexical) { return None; }
        vm.jit_read_slot(binding.slot)
    };
    (obj == receiver && row.key == key).then_some((obj, JsValue::from_jit_bits(row.slot)))
}

#[cold]
fn lookup_accessor(vm: &mut Vm, fi: usize, info: u64, receiver: JsValue, write: bool) -> JsValue {
    let func = vm.frames[fi].func;
    let pc = info as u32 - ((info >> 32) as u8 as u32);
    let site = Site::at(&vm.heap.func(func).ops, pc as usize).expect("verified instruction");
    let (ic, _) = makepad_js::jit::prop_ic_site(&site.insn).expect("accessor site");
    vm.jit_accessor_slot(func, ic, receiver, write)
}

/// Only a miss can execute the original bytecode.
#[cold]
fn slow_accessor(
    ctx: &mut JsJitCtx,
    rt: &mut Runtime<'_, '_>,
    fi: usize,
    info: u64,
    slot: JsValue,
    receiver: JsValue,
    arg: Option<JsValue>,
) -> u64 {
    match rt.cx.jit_accessor(slot, receiver, arg) {
        None => {
            rt.cx.vm.jit_load_const_regs();
            let pc = info as u32 - ((info >> 32) as u8 as u32);
            let status = step(ctx, rt, fi, pc);
            rebind_accessor(ctx, rt, status)
        }
        Some(Err(e)) => accessor_exception(ctx, rt, fi, e),
        Some(Ok(v)) => finish_accessor(ctx, rt, fi, info, receiver, arg.is_some(), v),
    }
}

#[cold]
fn accessor_exception(ctx: &mut JsJitCtx, rt: &mut Runtime<'_, '_>, fi: usize, e: JsException) -> u64 {
    let status = rt.cx.jit_catch(fi, e).map(|()| CAUGHT);
    rebind_accessor(ctx, rt, status)
}

/// A completed callback must never be retried, even when it invalidated its own row.
#[cold]
fn finish_accessor(ctx: &mut JsJitCtx, rt: &mut Runtime<'_, '_>, fi: usize, info: u64, receiver: JsValue, write: bool, v: JsValue) -> u64 {
    let vm = &mut *rt.cx.vm;
    let frame = &vm.frames[fi];
    if !write {
        let dst = frame.base as usize + (info >> 48) as usize;
        vm.stack[dst] = v;
        if info & METHOD != 0 { vm.stack[dst + 1] = receiver; }
    }
    // As in step(), only the rebound path needs a continuation.
    ctx.pc = frame.pc;
    let status = if frame.native_retired || frame.pc != info as u32 { RESUME } else { OK };
    rebind_accessor(ctx, rt, Ok(status))
}

#[cold]
fn rebind_accessor(ctx: &mut JsJitCtx, rt: &mut Runtime<'_, '_>, status: JsResult<u32>) -> u64 {
    if !matches!(status, Ok(OK)) { rt.cx.vm.jit_load_const_regs(); }
    bind(ctx, rt, rt.cx.vm.frames.len() - 1);
    ctx.status = match status {
        Ok(status) => status,
        Err(e) => { rt.error = Some(e); ERR }
    };
    JsValue::HOLE.bits()
}

/// A direct-mapped view in the native frame. Only a successful VM write
/// publishes a writable pointer. An indexed helper replaces its receiver's
/// entry after borrowing or growing storage. Named index helpers, reentry
/// and safepoints invalidate all views before they can touch that storage.
/// A zero length forbids access even when the receiver still matches.
#[repr(C)]
#[derive(Default)]
pub(crate) struct DenseView {
    pub receiver: u64,
    pub read_len: u32,
    pub write_len: u32,
    pub elements: *const u8,
    pub kind: u32,
    pub buffer: u32,
}

pub(crate) const DENSE_VIEWS: usize = 8;

// Lowering clears both lengths with one aligned 64-bit store.
#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(size_of::<Completion>() == 16 && offset_of!(Completion, value) == 0 && offset_of!(Completion, status) == 8);
    assert!(size_of::<DenseView>() == 32 && offset_of!(DenseView, receiver) == 0);
    assert!(offset_of!(DenseView, read_len) == 8 && offset_of!(DenseView, write_len) == 12);
    assert!(offset_of!(DenseView, elements) == 16 && offset_of!(DenseView, kind) == 24);
    assert!(offset_of!(DenseView, buffer) == 28);
};

/// Only the lengths are initialized in unused native stack slots.
#[repr(transparent)]
struct Views([std::mem::MaybeUninit<DenseView>; DENSE_VIEWS]);

impl DenseView {
    pub const ORDINARY: u32 = 0;
    pub const FLOAT64: u32 = 1;
    pub const INT32: u32 = 2;
    pub const UINT8: u32 = 3;
    pub const FLOAT32: u32 = 4;
    pub const UINT16: u32 = 5;

    pub(crate) fn kind(kind: TypedArrayKind) -> Option<u32> {
        Some(match kind {
            TypedArrayKind::Float64 => Self::FLOAT64,
            TypedArrayKind::Int32 => Self::INT32,
            TypedArrayKind::Uint8 => Self::UINT8,
            TypedArrayKind::Float32 => Self::FLOAT32,
            TypedArrayKind::Uint16 => Self::UINT16,
            _ => return None,
        })
    }

    fn new(receiver: u64, elements: *const u8, len: usize, write: bool) -> Self {
        // Only nonnegative int32 keys can use a view. Other keys use the VM.
        let read_len = len.min(i32::MAX as usize + 1) as u32;
        Self { receiver, elements, read_len, write_len: if write { read_len } else { 0 }, kind: Self::ORDINARY, buffer: 0 }
    }

    fn publish(views: &mut Views, view: Self) {
        // Mix in the next two bits: typed arrays usually allocate a buffer
        // and a view together, giving successive receivers a stride of two.
        let id = view.receiver as usize;
        let index = id.wrapping_add(id >> 2) & (DENSE_VIEWS - 1);
        views.0[index].write(view);
    }

    /// A successful typed access already excluded detached, shared, resizable
    /// and immutable buffers. Any new borrow, even through another typed kind,
    /// retires all earlier pointers into the same allocation.
    fn typed(
        views: &mut Views,
        receiver: u64,
        info: TypedArrayInfo,
        bytes: *const u8,
        size: usize,
        write: bool,
    ) {
        for slot in &mut views.0 {
            let view = slot.as_mut_ptr();
            // SAFETY: Lowering initializes both lengths before calling us.
            // Nonempty views have a kind, and typed views have a buffer id.
            unsafe {
                if (*view).read_len != 0 && (*view).kind != Self::ORDINARY && (*view).buffer == info.buffer.0 {
                    (*view).read_len = 0;
                    (*view).write_len = 0;
                }
            }
        }
        let Some(kind) = Self::kind(info.kind) else { return };
        if info.len > size.saturating_sub(info.byte_offset) / info.kind.elem_size() { return; }
        let mut view = Self::new(receiver, bytes.wrapping_add(info.byte_offset), info.len, write);
        view.kind = kind;
        view.buffer = info.buffer.0;
        Self::publish(views, view);
    }
}

guarded_host! {
    /// Returns zero length on a failed guard. This helper cannot allocate,
    /// call script, borrow a byte slice or trigger collection.
    fn host_typed_view(_ctx: &mut JsJitCtx, rt: &mut Runtime, bits: u64, kind: u32) -> Completion {
        if let Some((info, ptr)) = rt.cx.vm.jit_typed_storage(JsValue::from_jit_bits(bits)) {
            if DenseView::kind(info.kind) == Some(kind) {
                return Completion { value: ptr as usize as u64, status: info.len as u64 };
            }
        }
        Completion { value: 0, status: 0 }
    }
}

guarded_host! {
    fn host_fast_get_elem(_ctx: &mut JsJitCtx, rt: &mut Runtime, obj_bits: u64, key_bits: u64, views: *mut Views) -> u64 {
        let obj = JsValue::from_jit_bits(obj_bits);
        let Some(value) = rt.cx.vm.jit_fast_get_elem(obj, JsValue::from_jit_bits(key_bits)) else {
            return JsValue::HOLE.bits();
        };
        // SAFETY: the JIT passes null or its exclusive native frame cache.
        let Some(views) = (unsafe { views.as_mut() }) else { return value.bits() };
        if let Some(data) = rt.cx.vm.jit_dense_slot(obj, false) {
            DenseView::publish(views, DenseView::new(obj_bits, data.elements.cast(), data.dense as usize, false));
        } else if let Some(info) = obj.as_obj().and_then(|id| rt.cx.vm.typed_array_info(id)) {
            if let Some(bytes) = rt.cx.vm.array_buffer_bytes(info.buffer) {
                DenseView::typed(views, obj_bits, info, bytes.as_ptr(), bytes.len(), false);
            }
        }
        value.bits()
    }
}
guarded_host! {
    fn host_delete_elem(ctx: &mut JsJitCtx, rt: &mut Runtime, obj: u64, key: u64) -> u64 {
        let vm = &mut *rt.cx.vm;
        ctx.free.publish(vm);
        let ok = vm.plain_delete_elem(JsValue::from_jit_bits(obj), JsValue::from_jit_bits(key));
        if ok { bind_budget(ctx, vm); }
        ok.into()
    }
}
guarded_host! {
    fn host_fast_set_elem(ctx: &mut JsJitCtx, rt: &mut Runtime, obj_bits: u64, key_bits: u64, val_bits: u64, views: *mut Views) -> u64 {
        ctx.free.publish(rt.cx.vm);
        let ok = rt.cx.vm.jit_fast_set_elem(
            JsValue::from_jit_bits(obj_bits),
            JsValue::from_jit_bits(key_bits),
            JsValue::from_jit_bits(val_bits),
        );
        if ok {
            bind_budget(ctx, rt.cx.vm);
        }
        // SAFETY: the JIT passes null or its exclusive native frame cache.
        if let Some(views) = unsafe { views.as_mut() }.filter(|_| ok) {
            // An append may have moved the allocation.
            let obj = JsValue::from_jit_bits(obj_bits);
            if let Some(data) = rt.cx.vm.jit_dense_slot(obj, true) {
                DenseView::publish(views, DenseView::new(obj_bits, data.elements.cast(), data.dense as usize, true));
            } else if let Some(info) = obj.as_obj().and_then(|id| rt.cx.vm.typed_array_info(id)) {
                if let Some(bytes) = rt.cx.vm.attached_buffer_vec_mut(info.buffer) {
                    DenseView::typed(views, obj_bits, info, bytes.as_mut_ptr(), bytes.len(), true);
                }
            }
        }
        u64::from(ok)
    }
}
guarded_host! {
    fn host_fast_get_global(ctx: &mut JsJitCtx, rt: &mut Runtime, ic: u32) -> u64 {
        // SAFETY: native code entered with an initialized current frame.
        let func = unsafe { running_func(ctx) };
        let vm = &mut *rt.cx.vm;
        read_global(vm, func, ic as u16)
    }
}
guarded_host! {
    fn host_fast_set_global(ctx: &mut JsJitCtx, rt: &mut Runtime, ic: u32, val_bits: u64) -> u64 {
        // SAFETY: native code entered with an initialized current frame.
        let func = unsafe { running_func(ctx) };
        let vm = &mut *rt.cx.vm;
        // Stores always use the VM barrier. Only reads need a native row.
        u64::from(vm.jit_fast_set_global(func, ic as u16, JsValue::from_jit_bits(val_bits)))
    }
}
guarded_host! {
    fn host_leaf_call(rt: &Runtime, callee: u64, receiver: u64, arg: u64, entries: u32) -> u64 {
        rt.cx.vm.jit_leaf_call(
            JsValue::from_jit_bits(callee), JsValue::from_jit_bits(receiver),
            JsValue::from_jit_bits(arg), entries as u8,
        ).unwrap_or(JsValue::HOLE).bits()
    }
}

guarded_host! {
    fn host_fast_numeric_call(rt: &Runtime, callee_bits: u64, a_bits: u64, b_bits: u64, argc: u32) -> u64 {
        let args = [JsValue::from_jit_bits(a_bits), JsValue::from_jit_bits(b_bits)];
        let Some(args) = args.get(..argc as usize) else { return JsValue::HOLE.bits() };
        rt.cx.vm.jit_fast_numeric_call(JsValue::from_jit_bits(callee_bits), args)
            .map_or(JsValue::HOLE.bits(), JsValue::bits)
    }
}

#[inline(always)]
fn test_instance(ctx: &mut JsJitCtx, rt: &mut Runtime<'_, '_>, value: JsValue, target: u64) -> JsValue {
    let vm = &mut *rt.cx.vm;
    // Each prototype tick checks heap as well as fuel.
    ctx.free.publish(vm);
    vm.plain_instance_of(value, JsValue::from_jit_bits(target), &mut ctx.ops_left)
        .map_or(JsValue::HOLE, JsValue::from_bool)
}

guarded_host! {
    fn host_number_string(ctx: &mut JsJitCtx, rt: &mut Runtime, value: u64) -> u64 {
        let v = JsValue::from_jit_bits(value);
        if !v.is_number() { return JsValue::HOLE.bits(); }
        ctx.free.publish(rt.cx.vm);
        let text = rt.cx.to_string_value(v).expect("number conversion cannot run script or throw");
        bind_budget(ctx, rt.cx.vm);
        text.bits()
    }
}

guarded_host! {
    fn host_spread(ctx: &mut JsJitCtx, rt: &mut Runtime, target: u64, source: u64, excluded: u32) -> u64 {
        let vm = &mut *rt.cx.vm;
        ctx.free.publish(vm);
        vm.plain_spread(JsValue::from_jit_bits(target), JsValue::from_jit_bits(source), excluded, &mut ctx.ops_left).into()
    }
}

guarded_host! {
    fn host_get_iterator(ctx: &mut JsJitCtx, rt: &mut Runtime, source: u64) -> Completion {
        let vm = &mut *rt.cx.vm;
        ctx.free.publish(vm);
        let Some((iter, next)) = vm.plain_array_iterator(JsValue::from_jit_bits(source)) else {
            return Completion { value: JsValue::HOLE.bits(), status: 0 };
        };
        bind_budget(ctx, vm);
        Completion { value: iter.bits(), status: next.bits() }
    }
}

guarded_host! {
    fn host_iterator_next(ctx: &mut JsJitCtx, rt: &mut Runtime, obj: u64, next: u64) -> Completion {
        let vm = &mut *rt.cx.vm;
        ctx.free.publish(vm);
        let Some(value) = vm.jit_iterator_next(JsValue::from_jit_bits(obj), JsValue::from_jit_bits(next), &mut ctx.ops_left) else {
            return Completion { value: JsValue::HOLE.bits(), status: 0 };
        };
        ctx.threshold = vm.jit_safepoint_threshold();
        Completion { value: value.unwrap_or(JsValue::UNDEFINED).bits(), status: JsValue::from_bool(value.is_none()).bits() }
    }
}

guarded_host! {
    fn host_no_instance_fields(rt: &Runtime, ctor: u64) -> u64 {
        rt.cx.vm.jit_no_instance_fields(JsValue::from_jit_bits(ctor)).into()
    }
}

guarded_host! {
    fn host_for_in_init(ctx: &mut JsJitCtx, rt: &mut Runtime, obj: u64) -> u64 {
        let vm = &mut *rt.cx.vm;
        ctx.free.publish(vm);
        let keys = vm.plain_for_in_keys(JsValue::from_jit_bits(obj), &mut ctx.ops_left);
        bind_budget(ctx, vm);
        keys.unwrap_or(JsValue::HOLE).bits()
    }
}

guarded_host! {
    fn host_for_in_next(ctx: &mut JsJitCtx, rt: &mut Runtime, obj: u64, keys: u64, index: u64) -> u64 {
        let vm = &mut *rt.cx.vm;
        ctx.free.publish(vm);
        let [obj, keys, index] = [obj, keys, index].map(JsValue::from_jit_bits);
        let result = vm.plain_for_in_next(obj, keys, index, &mut ctx.ops_left);
        ctx.threshold = vm.jit_safepoint_threshold();
        result.unwrap_or(JsValue::HOLE).bits()
    }
}

guarded_host! {
    fn host_has_property(rt: &Runtime, key: u64, obj: u64) -> u64 {
        rt.cx.vm.jit_fast_in(JsValue::from_jit_bits(key), JsValue::from_jit_bits(obj))
            .unwrap_or(JsValue::HOLE).bits()
    }
}

guarded_host! {
    fn host_fast_instance_of(ctx: &mut JsJitCtx, rt: &mut Runtime, value: u64, target: u64) -> u64 {
        test_instance(ctx, rt, JsValue::from_jit_bits(value), target).bits()
    }
}

guarded_host! {
    fn host_instance_field(ctx: &mut JsJitCtx, rt: &mut Runtime, value: u64, target: u64, shape: u32, slots: u32) -> Completion {
        let object = JsValue::from_jit_bits(value);
        let found = test_instance(ctx, rt, object, target);
        // The hole is never a successful own read. Either return the
        // fields of a matching receiver, or the bare result of the test.
        if found == JsValue::TRUE {
            let (a, b) = (slots & 0xffff, slots >> 16);
            let first = rt.cx.vm.jit_own_slot(object, shape, a);
            if first != JsValue::HOLE {
                let other = if a == b { first } else { rt.cx.vm.jit_own_slot(object, shape, b) };
                return Completion { value: first.bits(), status: other.bits() };
            }
        }
        Completion { value: JsValue::HOLE.bits(), status: found.bits() }
    }
}

guarded_host! {
    /// `a + b` that joins strings, or the hole.
    fn host_concat(ctx: &mut JsJitCtx, rt: &mut Runtime, a: u64, b: u64) -> u64 {
        let vm = &mut *rt.cx.vm;
        ctx.free.publish(vm);
        let joined = vm.jit_concat(JsValue::from_jit_bits(a), JsValue::from_jit_bits(b));
        bind_budget(ctx, vm);
        joined.unwrap_or(JsValue::HOLE).bits()
    }
}

guarded_host! {
    fn host_strict_equals(rt: &Runtime, a: u64, b: u64) -> u64 {
        u64::from(rt.cx.vm.jit_equal_contents(JsValue::from_jit_bits(a), JsValue::from_jit_bits(b)))
    }
}

guarded_host! {
    fn host_typeof(rt: &Runtime, v: u64) -> u64 {
        rt.cx.vm.jit_typeof(JsValue::from_jit_bits(v)).bits()
    }
}

guarded_host! {
    /// A final-shape result, undefined to run the body, or the hole for a miss.
    fn host_construct(ctx: &mut JsJitCtx, rt: &mut Runtime, window: u32, argc: u32) -> u64 {
        // SAFETY: the caller flushed this verified window. The direct entry
        // checked the closure, realm, fuel, frame capacity and stack space.
        let slot = unsafe { ctx.stack_ptr.add(window as usize) };
        let ctor = unsafe { *slot }.as_obj().expect("direct constructor");
        if let Some(receiver) = ctx.free.receiver(rt.cx.vm, ctor) {
            // SAFETY: receiver() cannot move the stack or reenter script.
            unsafe { slot.add(1).write(receiver); }
            return JsValue::UNDEFINED.bits();
        }
        ctx.free.publish(rt.cx.vm);
        let fi = sync(ctx, rt);
        let vm = &mut *rt.cx.vm;
        let at = vm.frames[fi].base as usize + window as usize;
        let result = vm.jit_construct(at, argc as usize);
        if result == Some(JsValue::UNDEFINED) {
            ctx.free.refill(vm);
        } else if result.is_some_and(|value| value.is_object()) {
            let callee = vm.stack[at];
            let slot = callee.bits() as usize % INIT_SITES;
            let pool = &rt.pool.as_ref().expect("direct constructor").0;
            let mut plans = pool.callees.plans.borrow_mut();
            if plans.keys[slot] != callee.bits() || plans.entries[slot].argc != argc {
                if let Some(init) = callee.as_obj().and_then(|ctor| vm.jit_init(ctor, argc as usize)) {
                    plans.entries[slot] = init;
                    plans.keys[slot] = callee.bits();
                }
            }
            if plans.keys[slot] == callee.bits() {
                ctx.free.refill(vm);
            }
        }
        ctx.ops_left = vm.fuel;
        bind_budget(ctx, vm);
        result.unwrap_or(JsValue::HOLE).bits()
    }
}

guarded_host! {
    fn host_empty_array(ctx: &mut JsJitCtx, rt: &mut Runtime, callee: u64) -> u64 {
        let vm = &mut *rt.cx.vm;
        let array = vm.jit_empty_array(JsValue::from_jit_bits(callee), &mut ctx.free);
        if array.is_some() { bind_budget(ctx, vm); }
        array.unwrap_or(JsValue::HOLE).bits()
    }
}

guarded_host! {
    fn host_fresh_object(ctx: &mut JsJitCtx, rt: &mut Runtime) -> Completion {
        let vm = &mut *rt.cx.vm;
        let object = ctx.free.reserved().or_else(|| {
            ctx.free.publish(vm);
            ctx.free.refill(vm);
            bind_budget(ctx, vm);
            ctx.free.reserved()
        });
        let Some(object) = object else { return Completion::default() };
        let Some(slot) = vm.jit_object_slot(object, true) else { return Completion::default() };
        Completion { value: slot.object as usize as u64, status: object.bits() }
    }
}

guarded_host! {
    fn host_new_object(ctx: &mut JsJitCtx, rt: &mut Runtime) -> u64 {
        let vm = &mut *rt.cx.vm;
        ctx.free.publish(vm);
        let object = vm.new_object();
        ctx.free.refill(vm);
        bind_budget(ctx, vm);
        JsValue::from_obj(object).bits()
    }
}

guarded_host! {
    /// Literal elements are materialized in a contiguous register window.
    fn host_new_array(ctx: &mut JsJitCtx, rt: &mut Runtime, start: u32, count: u32) -> u64 {
        let elements = {
            let heap = &mut rt.cx.vm.heap;
            // SAFETY: the verifier bounds this span in the running frame.
            // Slots are initialized even above the published length. The
            // heap borrow excludes the stack. No JS or collection can run.
            let values = unsafe { std::slice::from_raw_parts(ctx.stack_ptr.add(start as usize), count as usize) };
            heap.prepare_array_literal(values)
        };
        let vm = &mut *rt.cx.vm;
        let id = ctx.free.prepared_array(vm, elements);
        bind_budget(ctx, vm);
        JsValue::from_obj(id).bits()
    }
}

guarded_host! {
    /// Runs the instruction at `pc` that `JsContext::jit_make` takes.
    fn host_make(ctx: &mut JsJitCtx, rt: &mut Runtime, pc: u32) {
        ctx.free.publish(rt.cx.vm);
        let fi = sync(ctx, rt);
        let ops = &rt.cx.vm.heap.func(rt.cx.vm.frames[fi].func).ops;
        let insn = Site::at(ops, pc as usize).expect("verified instruction").insn;
        let made = rt.cx.jit_make(insn);
        if insn.op == Opcode::MakeClosure {
            // A factory often returns a fresh closure that runs just once.
            // Cache it while its identity and captures are already available.
            if let Some(ActivePool(pool)) = &rt.pool {
                let vm = &*rt.cx.vm;
                let dst = vm.frames[fi].base as usize + insn.a as usize;
                remember(pool, rt.cx, vm.stack[dst], CacheRequest::Fresh);
                // Refresh the raw view after the cache's mutable borrow.
                ctx.callees = pool.callees.current(vm.jit_callee_epoch()).cast();
            }
        }
        debug_assert!(made, "{insn:?} makes nothing");
        bind_budget(ctx, rt.cx.vm);
    }
}

/// Changes to the innermost frame that its native code leaves to Rust.
macro_rules! frame_hosts {
    ($($(#[$m:meta])* $name:ident($($arg:ident)?) => $method:ident;)+) => {
        $(guarded_host! {
            $(#[$m])* fn $name(ctx: &mut JsJitCtx, rt: &mut Runtime $(, $arg: u32)?) {
                // Saving arguments can relocate their arena.
                sync(ctx, rt);
                rt.cx.vm.$method($($arg as usize)?);
                bind_args(ctx, rt.cx.vm);
            }
        })+
    };
}
frame_hosts! {
    host_save_args(argc) => jit_save_args;
    host_clear_registers(argc) => jit_clear_registers;
    host_leave_frame() => jit_leave_frame;
    host_close_frame_cells() => jit_close_frame_cells;
}

guarded_host! {
    /// Lays out the window of the `ForwardCall` with operands `b` and `c`. Returns its
    /// argument count.
    fn host_forward_arguments(ctx: &mut JsJitCtx, rt: &mut Runtime, b: u32, c: u32) -> u64 {
        ctx.free.publish(rt.cx.vm);
        let fi = sync(ctx, rt);
        let vm = &mut *rt.cx.vm;
        let base = vm.frames[fi].base as usize;
        let (at, object) = (base + b as usize, base + c as usize);
        let apply = vm.stack[at];
        let argc = vm.forward_arguments(fi, at, object);
        ctx.forwarded = if vm.stack[object].is_hole() { apply } else { JsValue::HOLE };
        bind_stack(ctx, vm, base);
        bind_budget(ctx, vm);
        argc as u64
    }
}

guarded_host! {
    /// Calls the window of `argc` arguments that replaced the one of the instruction at `pc`.
    fn host_call_forwarded(ctx: &mut JsJitCtx, rt: &mut Runtime, pc: u32, argc: u64) -> u64 {
        helper(ctx, rt, pc, true, |ctx, rt, fi, pc| forwarded_step(ctx, rt, fi, pc, argc as usize))
    }
}

guarded_host! {
    /// Finishes the call at `pc` of the running frame's caller. The running frame left native
    /// code with `status`.
    fn host_finish_call(ctx: &mut JsJitCtx, rt: &mut Runtime, pc: u32, status: u32) -> u64 {
        helper(ctx, rt, pc, true, |ctx, rt, fi, pc| finish_step(ctx, rt, fi, pc, status))
    }
}

macro_rules! host_helpers {
    ($($kind:ident => $name:ident, $step:ident;)+) => {
        #[derive(Clone, Copy)]
        pub(crate) enum Helper { $($kind),+ }
        impl Helper {
            pub fn sym(self) -> Sym { Sym::new(self as u32) }
        }
        $(guarded_host! {
            fn $name(ctx: &mut JsJitCtx, rt: &mut Runtime, pc: u32, views: *mut Views) -> u64 {
                // SAFETY: the caller passes null or its exclusive, aligned native
                // stack slot. Discard all views before the helper can reenter.
                if let Some(views) = unsafe { views.as_mut() } {
                    for slot in &mut views.0 { slot.write(DenseView::default()); }
                }
                helper(ctx, rt, pc, !matches!(Helper::$kind, Helper::NativeCall), $step)
            }
        })+
        pub(crate) fn resolve(reloc: Reloc) -> Option<u64> {
            match reloc {
                Reloc::Sym(Sym { id, off: 0 }) if id >= FAST_HOST_BASE => {
                    FastHost::address((id - FAST_HOST_BASE) as usize)
                }
                Reloc::Sym(Sym { id, off: 0 }) => {
                    let funcs = [$($name::entry as *const ()),+];
                    Some(*funcs.get(id as usize)? as usize as u64)
                }
                Reloc::Value(v) => Some(v),
                _ => None,
            }
        }
    }
}
host_helpers! {
    Binary => helper_binary, step;
    Unary => helper_unary, step;
    Safepoint => helper_safepoint, step;
    GetProp => helper_get_prop_ic, step;
    SetProp => helper_set_prop_ic, step;
    Call => helper_call, call_step;
    NativeCall => helper_native_call, native_step;
    Cold => helper_cold, step;
}
