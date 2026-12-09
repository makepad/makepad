//! Native ABI and the only machine-code entry point. No Rust borrow of a VM slot
//! crosses a helper. All values visible to GC are in the ordinary VM stack.
use crate::{stack, verify, Compiled};
use makepad_js::bytecode::Op;
use makepad_js::error::JsResult;
use makepad_js::jit::JitMonoIc;
use makepad_js::object::JsObject;
use makepad_js::{JsContext, JsException, JsValue};
use relax_backend::rir::{Reloc, Sym};
use std::mem::{offset_of, size_of};
use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
use std::sync::atomic::Ordering::Relaxed;

pub(crate) const OK: u32 = 0;
pub(crate) const RETURN: u32 = 1;
pub(crate) const BAIL: u32 = 2;
const ERR: u32 = 3;
const CAUGHT: u32 = 4;
const TAIL: u32 = 5;
// A helper handed the interpreter a frame with its live stack already restored.
const RESUME: u32 = 6;

#[repr(C)]
pub(crate) struct JsJitCtx {
    runtime: *mut std::ffi::c_void,
    pub stack_ptr: *mut JsValue,
    pub obj_pages: *mut *mut Option<JsObject>,
    pub obj_pages_len: usize,
    pub allocated: *const u64,
    pub allocated_len: usize,
    pub ics: *const JitMonoIc,
    pub ops_left: u64,
    pub this_val: JsValue,
    pub new_target: JsValue,
    pub closure: JsValue,
    pub result: JsValue,
    pub threshold: u32,
    pub pc: u32,
    pub live_slots: u32,
    pub status: u32,
}
#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(size_of::<JsJitCtx>() == 112);
    assert!(offset_of!(JsJitCtx, stack_ptr) == 8);
    assert!(offset_of!(JsJitCtx, ops_left) == 56);
    assert!(offset_of!(JsJitCtx, status) == 108);
};

struct Runtime<'a, 'vm> {
    cx: &'a mut JsContext<'vm>,
    code: &'a Compiled,
    fi: usize,
    base: usize,
    error: Option<JsException>,
    panic: Option<Box<dyn std::any::Any + Send>>,
}

fn bind(ctx: &mut JsJitCtx, rt: &mut Runtime<'_, '_>) {
    let vm = &mut *rt.cx.vm;
    vm.stack.resize(rt.base + rt.code.layout.slots, JsValue::UNDEFINED);
    ctx.ops_left = vm.fuel;
    ctx.threshold = vm.jit_safepoint_threshold();
    ctx.this_val = vm.frames[rt.fi].this_val;
    ctx.new_target = vm.frames[rt.fi].new_target;
    ctx.closure = JsValue::from_obj(vm.frames[rt.fi].closure);
    // Acquire the weak cache before borrowing the page table / stack for native access.
    let ics = vm.jit_mono_ics(rt.code.func);
    if ics.is_empty() {
        ctx.ics = std::ptr::null();
        ctx.obj_pages_len = 0;
    } else {
        ctx.ics = ics.as_ptr();
        let allocated = vm.jit_object_allocation_bits();
        (ctx.allocated, ctx.allocated_len) = (allocated.as_ptr(), allocated.len());
        (ctx.obj_pages, ctx.obj_pages_len) = vm.jit_object_pages();
    }
    ctx.stack_ptr = vm.stack.as_mut_ptr().wrapping_add(rt.base);
}

pub(crate) fn enter(code: &Compiled, cx: &mut JsContext<'_>, fi: usize, pc: u32) -> JsResult<Option<JsValue>> {
    let layout = &code.layout;
    if !cx.vm.jit_attached(code.func, fi, code)
        || layout.entries.get(pc as usize) != Some(&true)
        || cx.vm.frames[fi].pc != pc
        || layout.heights[pc as usize] == verify::UNREACHABLE
        || stack::current_native_stack_budget() < u64::from(code.frame_bytes) + stack::MIN_HELPER_HEADROOM
    {
        return Ok(None);
    }
    let base = cx.vm.frames[fi].base as usize;
    if cx.vm.stack.len() != base + layout.locals as usize + layout.heights[pc as usize] as usize {
        return Ok(None);
    }
    let mut rt = Runtime { cx, code, base, fi, panic: None, error: None };
    let mut ctx = JsJitCtx {
        runtime: std::ptr::null_mut(),
        stack_ptr: std::ptr::null_mut(),
        obj_pages: std::ptr::null_mut(),
        obj_pages_len: 0,
        allocated: std::ptr::null(),
        allocated_len: 0,
        ics: std::ptr::null(),
        ops_left: 0,
        this_val: JsValue::UNDEFINED,
        new_target: JsValue::UNDEFINED,
        closure: JsValue::UNDEFINED,
        result: JsValue::UNDEFINED,
        threshold: 0,
        pc,
        live_slots: 0,
        status: OK,
    };
    let entry_len = rt.cx.vm.stack.len();
    bind(&mut ctx, &mut rt);
    ctx.runtime = std::ptr::from_mut(&mut rt).cast();
    type Entry = relax_backend::host_fn_ptr!(fn(*mut JsJitCtx, u64) -> u32);
    code.stats.jit_calls.fetch_add(1, Relaxed);
    // SAFETY: this mapping is owned by code and was emitted for this ABI. Each reachable
    // stack access is within the padded frame. Helpers restore the live prefix before
    // reentering Rust and publish fresh pointers before returning OK.
    let entry: Entry = unsafe { std::mem::transmute(code.entry.ptr()) };
    let status = unsafe { entry(&mut ctx, u64::from(pc)) };
    if let Some(panic) = rt.panic {
        resume_unwind(panic);
    }
    match status {
        RETURN => {
            rt.cx.vm.frames[fi].pc = ctx.pc;
            rt.cx.vm.fuel = ctx.ops_left;
            rt.cx.vm.stack.truncate(base + ctx.live_slots as usize);
            Ok(Some(ctx.result))
        }
        ERR => Err(rt.error.expect("native error payload")),
        BAIL => {
            rt.cx.vm.stack.truncate(entry_len);
            Ok(None)
        }
        CAUGHT | RESUME | TAIL => Ok(None),
        _ => unreachable!("invalid native completion"),
    }
}

fn step(ctx: &mut JsJitCtx, rt: &mut Runtime<'_, '_>, pc: u32) -> JsResult<u32> {
    let layout = &rt.code.layout;
    let op = layout.ops[pc as usize];
    let h = layout.heights[pc as usize];
    let cx = &mut *rt.cx;
    cx.vm.frames[rt.fi].pc = pc + 1;
    cx.vm.fuel = ctx.ops_left;
    cx.vm.stack.truncate(rt.base + layout.locals as usize + h as usize);
    if matches!(op, Op::TailCall(_)) {
        // Leave the call operands live. The outer dispatcher performs the transfer
        // exactly once and counts the new entry even for a self-tail call at PC 0.
        cx.vm.frames[rt.fi].pc = pc;
        return Ok(TAIL);
    }
    // Any JS helper (call, construct, getter, valueOf/toString, Proxy) can compile a
    // lazy stub; only pure fuel/GC safepoints avoid reentering JS/lazy parsing.
    let mut required = stack::MIN_HELPER_HEADROOM;
    if !matches!(op, Op::CheckFuel | Op::JumpBack(_)) {
        required += stack::MIN_COMPILE_STACK_BYTES;
    }
    // Even on a large OS or managed stack, helpers share the interpreter's
    // per-host-entry recursion allowance with all enclosing Rust callbacks.
    let available = stack::current_native_stack_budget().min(cx.vm.native_stack_remaining() as u64);
    if available < required {
        cx.vm.frames[rt.fi].pc = pc;
        rt.code.stats.helper_stack_bailouts.fetch_add(1, Relaxed);
        return Ok(RESUME);
    }
    if let Err(e) = cx.jit_step(pc) {
        cx.jit_catch(rt.fi, e)?;
        return Ok(CAUGHT);
    }
    if !cx.vm.jit_attached(rt.code.func, rt.fi, rt.code) {
        return Ok(RESUME);
    }
    let frame = &cx.vm.frames[rt.fi];
    let next = frame.pc;
    if frame.base as usize != rt.base || (next != pc + 1 && verify::branch(op) != Some(next)) {
        return Ok(RESUME);
    }
    let Some(&next_height) = layout.heights.get(next as usize) else { return Ok(RESUME) };
    if next_height == verify::UNREACHABLE
        || cx.vm.stack.len() != rt.base + layout.locals as usize + next_height as usize
    {
        return Ok(RESUME);
    }
    match op {
        Op::GetPropIC(ic) | Op::GetLocalPropIC(_, ic) => cx.vm.jit_refresh_ic(rt.code.func, ic, false),
        Op::SetPropIC(ic) => cx.vm.jit_refresh_ic(rt.code.func, ic, true),
        _ => {}
    }
    ctx.pc = next;
    bind(ctx, rt);
    Ok(OK)
}

unsafe fn helper(raw: *mut JsJitCtx, pc: u32) {
    // SAFETY: enter owns both records for this synchronous invocation. Generated
    // code neither reads nor writes the VM during its Rust callout.
    let ctx = unsafe { &mut *raw };
    let rt = unsafe { &mut *ctx.runtime.cast::<Runtime<'_, '_>>() };
    ctx.status = match catch_unwind(AssertUnwindSafe(|| step(ctx, rt, pc))) {
        Ok(Ok(status)) => status,
        Ok(Err(e)) => {
            rt.error = Some(e);
            ERR
        }
        Err(payload) => {
            rt.panic = Some(payload);
            ERR
        }
    };
}

macro_rules! host_helpers {
    ($($kind:ident => $name:ident),+ $(,)?) => {
        #[derive(Clone, Copy)]
        pub(crate) enum Helper { $($kind),+ }
        impl Helper {
            pub fn sym(self) -> Sym { Sym::new(self as u32) }
        }
        $(relax_backend::host_fn! {
            unsafe fn $name(ctx: *mut JsJitCtx, pc: u32) { unsafe { helper(ctx, pc) } }
        })+
        pub(crate) fn resolve(reloc: Reloc) -> Option<u64> {
            match reloc {
                Reloc::Sym(Sym { id, off: 0 }) => {
                    let funcs = [$($name as *const ()),+];
                    Some(*funcs.get(id as usize)? as usize as u64)
                }
                Reloc::Value(v) => Some(v),
                _ => None,
            }
        }
    }
}
host_helpers! {
    Binary => helper_binary, Unary => helper_unary, Safepoint => helper_safepoint,
    GetProp => helper_get_prop_ic, SetProp => helper_set_prop_ic, Call => helper_call, Cold => helper_cold,
}
