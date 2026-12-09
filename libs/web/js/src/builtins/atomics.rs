//! `Atomics` (ECMA-262 §25.4, including `waitAsync` and ES2025 `pause`).
//!
//! Pure-Rust, zero-`unsafe` implementation supporting both single-agent
//! (`CanBlock = false`) and multi-agent (`CanBlock = true`, real thread-safe
//! `SharedBlock` wait/notify/waitAsync) execution over `ArrayBuffer` and
//! `SharedArrayBuffer` (including resizable/growable views).

use super::shared_buffer::{PendingAsyncWaiter, WaitAsyncInit, WaitSyncOutcome, ASYNC_PENDING, ASYNC_WOKEN_OK};
use super::typed_array::{index, TypedArrayKind};
use super::{arg, immutable, methods};
use crate::atom::Atom;
use crate::bigint::JsBigInt;
use crate::error::JsResult;
use crate::object::{PropFlags, TypedArrayInfo};
use crate::value::{f64_to_int32, JsValue, ObjId};
use crate::vm::{JsContext, Vm};
use std::time::Instant;
use TypedArrayKind::*;

fn is_integer_kind(kind: TypedArrayKind) -> bool {
    matches!(kind, Int8 | Uint8 | Int16 | Uint16 | Int32 | Uint32 | BigInt64 | BigUint64)
}

fn is_waitable_kind(kind: TypedArrayKind) -> bool {
    matches!(kind, Int32 | BigInt64)
}

fn validate_integer_typed_array(
    cx: &mut JsContext,
    v: JsValue,
    waitable: bool,
) -> JsResult<(ObjId, TypedArrayKind, ObjId, usize, usize)> {
    let Some(o) = v.as_obj() else {
        return Err(cx.vm.type_error("Atomics target must be an integer TypedArray"));
    };
    let Some(TypedArrayInfo { kind, buffer, byte_offset, len }) = cx.vm.heap.obj(o).kind.typed_array() else {
        return Err(cx.vm.type_error("Atomics target must be an integer TypedArray"));
    };
    let ok = if waitable { is_waitable_kind(kind) } else { is_integer_kind(kind) };
    if !ok {
        return Err(cx.vm.type_error("Atomics target must be an integer TypedArray"));
    }
    if cx.vm.buffer_len(buffer).is_none() || (len == 0 && cx.vm.heap.out_of_bounds(buffer, o)) {
        return Err(cx.vm.type_error("The TypedArray buffer is detached or out of bounds"));
    }
    let eff_len = cx.vm.typed_effective_len(o, kind, buffer, byte_offset, len);
    Ok((o, kind, buffer, byte_offset, eff_len))
}

fn validate_atomic_access(cx: &mut JsContext, ta: ObjId, req_idx: JsValue) -> JsResult<(usize, usize)> {
    // ECMA-262 §25.4.3.2: read length before ToIndex, then compare.
    let Some(TypedArrayInfo { kind, buffer, byte_offset, len }) = cx.vm.heap.obj(ta).kind.typed_array() else { unreachable!() };
    let eff_len = cx.vm.typed_effective_len(ta, kind, buffer, byte_offset, len);
    let access_index = index(cx, req_idx)?;
    if access_index >= eff_len {
        return Err(cx.vm.range_error("Atomics index out of bounds"));
    }
    Ok((access_index, byte_offset + access_index * kind.elem_size()))
}

fn recheck_in_bounds(cx: &mut JsContext, ta: ObjId, access_index: usize) -> JsResult<(TypedArrayKind, ObjId, usize)> {
    let Some(TypedArrayInfo { kind, buffer, byte_offset, len }) = cx.vm.heap.obj(ta).kind.typed_array() else { unreachable!() };
    if cx.vm.buffer_len(buffer).is_none() || (len == 0 && cx.vm.heap.out_of_bounds(buffer, ta)) {
        return Err(cx.vm.type_error("The TypedArray buffer is detached or out of bounds"));
    }
    let eff_len = cx.vm.typed_effective_len(ta, kind, buffer, byte_offset, len);
    if access_index >= eff_len {
        return Err(cx.vm.type_error("The TypedArray shrunk out of bounds"));
    }
    Ok((kind, buffer, byte_offset + access_index * kind.elem_size()))
}

fn to_atomic_bits(cx: &mut JsContext, kind: TypedArrayKind, v: JsValue) -> JsResult<(u64, JsValue)> {
    if kind.is_bigint() {
        let val = cx.to_bigint(v)?;
        let bits = cx.vm.bigint_of(val).map_or(0, JsBigInt::to_u64_wrapping);
        Ok((bits, val))
    } else {
        let n = cx.to_integer(v)?;
        let bits = f64_to_int32(n) as u64;
        let out = if n == 0.0 { 0.0 } else { n };
        Ok((bits, JsValue::number(out)))
    }
}

fn mask_for(kind: TypedArrayKind) -> u64 {
    match kind.elem_size() {
        1 => 0xFF,
        2 => 0xFFFF,
        4 => 0xFFFF_FFFF,
        _ => u64::MAX,
    }
}

fn load_bits(vm: &Vm, buffer: ObjId, byte_pos: usize, kind: TypedArrayKind) -> u64 {
    if let Some(block) = vm.heap.shared_block(buffer) {
        block.load_elem(byte_pos, kind, cfg!(target_endian = "little")).unwrap_or(0)
    } else {
        kind.load(&vm.bytes(buffer)[byte_pos..], cfg!(target_endian = "little"))
    }
}

fn store_bits(vm: &mut Vm, buffer: ObjId, byte_pos: usize, kind: TypedArrayKind, bits: u64) {
    if let Some(block) = vm.heap.shared_block(buffer).cloned() {
        block.store_elem(byte_pos, kind, bits, cfg!(target_endian = "little"));
    } else {
        kind.store(bits, &mut vm.bytes_mut(buffer)[byte_pos..], cfg!(target_endian = "little"));
    }
}

fn atomics_load(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let (ta, _, _, _, _) = validate_integer_typed_array(cx, arg(a, 0), false)?;
    let (idx, _) = validate_atomic_access(cx, ta, arg(a, 1))?;
    let (kind, buffer, byte_pos) = recheck_in_bounds(cx, ta, idx)?;
    let bits = load_bits(cx.vm, buffer, byte_pos, kind);
    if cx.vm.wait_cancel.is_some() && cx.vm.heap.is_shared(buffer) {
        std::thread::yield_now();
    }
    Ok(cx.vm.typed_value(kind, bits))
}

fn atomics_store(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let (ta, kind, buffer, _, _) = validate_integer_typed_array(cx, arg(a, 0), false)?;
    immutable::require_mutable(cx, buffer)?;
    let (idx, _) = validate_atomic_access(cx, ta, arg(a, 1))?;
    let (bits, ret) = to_atomic_bits(cx, kind, arg(a, 2))?;
    cx.root(ret);
    let (kind, buffer, byte_pos) = recheck_in_bounds(cx, ta, idx)?;
    store_bits(cx.vm, buffer, byte_pos, kind, bits);
    Ok(ret)
}

#[derive(Clone, Copy)]
enum RmwOp {
    Add,
    And,
    Exchange,
    Or,
    Sub,
    Xor,
}

fn apply_rmw(op: RmwOp, old: u64, rhs: u64) -> u64 {
    match op {
        RmwOp::Add => old.wrapping_add(rhs),
        RmwOp::And => old & rhs,
        RmwOp::Exchange => rhs,
        RmwOp::Or => old | rhs,
        RmwOp::Sub => old.wrapping_sub(rhs),
        RmwOp::Xor => old ^ rhs,
    }
}

fn atomics_rmw(cx: &mut JsContext, a: &[JsValue], op: RmwOp) -> JsResult<JsValue> {
    let (ta, kind, buffer, _, _) = validate_integer_typed_array(cx, arg(a, 0), false)?;
    immutable::require_mutable(cx, buffer)?;
    let (idx, _) = validate_atomic_access(cx, ta, arg(a, 1))?;
    let (rhs, _) = to_atomic_bits(cx, kind, arg(a, 2))?;
    let (kind, buffer, byte_pos) = recheck_in_bounds(cx, ta, idx)?;
    let old = if let Some(block) = cx.vm.heap.shared_block(buffer).cloned() {
        block.atomic_rmw(byte_pos, kind, |cur| apply_rmw(op, cur, rhs)).unwrap_or(0)
    } else {
        let old = load_bits(cx.vm, buffer, byte_pos, kind);
        store_bits(cx.vm, buffer, byte_pos, kind, apply_rmw(op, old, rhs));
        old
    };
    Ok(cx.vm.typed_value(kind, old))
}

fn atomics_add(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    atomics_rmw(cx, a, RmwOp::Add)
}
fn atomics_and(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    atomics_rmw(cx, a, RmwOp::And)
}
fn atomics_exchange(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    atomics_rmw(cx, a, RmwOp::Exchange)
}
fn atomics_or(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    atomics_rmw(cx, a, RmwOp::Or)
}
fn atomics_sub(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    atomics_rmw(cx, a, RmwOp::Sub)
}
fn atomics_xor(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    atomics_rmw(cx, a, RmwOp::Xor)
}

fn atomics_compare_exchange(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let (ta, kind, buffer, _, _) = validate_integer_typed_array(cx, arg(a, 0), false)?;
    immutable::require_mutable(cx, buffer)?;
    let (idx, _) = validate_atomic_access(cx, ta, arg(a, 1))?;
    let (expected, _) = to_atomic_bits(cx, kind, arg(a, 2))?;
    let (replacement, _) = to_atomic_bits(cx, kind, arg(a, 3))?;
    let (kind, buffer, byte_pos) = recheck_in_bounds(cx, ta, idx)?;
    let mask = mask_for(kind);
    let old = if let Some(block) = cx.vm.heap.shared_block(buffer).cloned() {
        block.atomic_compare_exchange(byte_pos, kind, expected, replacement, mask).unwrap_or(0)
    } else {
        let old = load_bits(cx.vm, buffer, byte_pos, kind);
        if (old & mask) == (expected & mask) {
            store_bits(cx.vm, buffer, byte_pos, kind, replacement);
        }
        old
    };
    Ok(cx.vm.typed_value(kind, old))
}

fn atomics_is_lock_free(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let n = cx.to_integer(arg(a, 0))?;
    Ok(JsValue::from_bool(matches!(n as i64, 1 | 2 | 4 | 8) && n.fract() == 0.0 && n.is_finite()))
}

fn atomics_notify(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let (ta, _, buffer, _, _) = validate_integer_typed_array(cx, arg(a, 0), true)?;
    let (_, byte_pos) = validate_atomic_access(cx, ta, arg(a, 1))?;
    let count = arg(a, 2);
    let c = if count.is_undefined() {
        usize::MAX
    } else {
        let n = cx.to_integer(count)?;
        if n <= 0.0 {
            0
        } else if n >= usize::MAX as f64 {
            usize::MAX
        } else {
            n as usize
        }
    };
    let Some(block) = cx.vm.heap.shared_block(buffer).cloned() else {
        return Ok(JsValue::from_i32(0));
    };
    if c == 0 {
        return Ok(JsValue::from_i32(0));
    }
    let n = block.notify(byte_pos, c);
    // Settle any same-agent `Atomics.waitAsync` waiters immediately so their
    // promise jobs enter the microtask queue in FIFO order.
    cx.vm.poll_async_waiters();
    Ok(JsValue::number(n as f64))
}

fn do_wait(cx: &mut JsContext, a: &[JsValue], is_async: bool) -> JsResult<JsValue> {
    let (ta, kind, buffer, _, _) = validate_integer_typed_array(cx, arg(a, 0), true)?;
    let Some(block) = cx.vm.heap.shared_block(buffer).cloned() else {
        return Err(cx.vm.type_error("Atomics wait requires a SharedArrayBuffer"));
    };
    let (idx, _) = validate_atomic_access(cx, ta, arg(a, 1))?;
    let expected = if kind == BigInt64 {
        let b = cx.to_bigint(arg(a, 2))?;
        cx.vm.bigint_of(b).map_or(0, JsBigInt::to_u64_wrapping)
    } else {
        f64_to_int32(cx.to_number(arg(a, 2))?) as u32 as u64
    };
    let q = cx.to_number(arg(a, 3))?;
    let timeout = if q.is_nan() { f64::INFINITY } else { q.max(0.0) };
    if !is_async && !cx.vm.can_block {
        // Browser / single-agent host: [[CanBlock]] is false (ECMA-262 §25.4.3.15).
        return Err(cx.vm.type_error("Atomics.wait cannot be called in this context"));
    }
    let (kind, buffer, byte_pos) = recheck_in_bounds(cx, ta, idx)?;
    let mask = mask_for(kind);
    if !is_async {
        let cancel = cx.vm.wait_cancel.clone();
        let out = block.wait_sync(byte_pos, kind, expected, mask, timeout, cancel.as_ref());
        let text = match out {
            WaitSyncOutcome::NotEqual => "not-equal",
            WaitSyncOutcome::TimedOut => "timed-out",
            WaitSyncOutcome::Ok => "ok",
        };
        return Ok(cx.vm.new_string(text));
    }
    let obj = cx.vm.new_object();
    cx.root(JsValue::from_obj(obj));
    let async_key = cx.vm.atoms.intern("async");
    let value_key = cx.vm.atoms.intern("value");
    match block.wait_async(byte_pos, kind, expected, mask, timeout) {
        WaitAsyncInit::NotEqual => {
            let val = cx.vm.new_string("not-equal");
            cx.vm.define_value(obj, async_key, JsValue::FALSE, PropFlags::DEFAULT);
            cx.vm.define_value(obj, value_key, val, PropFlags::DEFAULT);
        }
        WaitAsyncInit::TimedOut => {
            let val = cx.vm.new_string("timed-out");
            cx.vm.define_value(obj, async_key, JsValue::FALSE, PropFlags::DEFAULT);
            cx.vm.define_value(obj, value_key, val, PropFlags::DEFAULT);
        }
        WaitAsyncInit::Pending { id, handle, deadline } => {
            let promise = cx.vm.pending_promise(cx.vm.realm.promise_proto);
            cx.vm.atomic_waiters.push(PendingAsyncWaiter { buffer, block, id, promise, handle, deadline });
            cx.vm.define_value(obj, async_key, JsValue::TRUE, PropFlags::DEFAULT);
            cx.vm.define_value(obj, value_key, JsValue::from_obj(promise), PropFlags::DEFAULT);
        }
    }
    Ok(JsValue::from_obj(obj))
}

fn atomics_wait(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    do_wait(cx, a, false)
}

fn atomics_wait_async(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    do_wait(cx, a, true)
}

fn atomics_pause(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let iter = arg(a, 0);
    if !iter.is_undefined() {
        let Some(n) = iter.as_number() else {
            return Err(cx.vm.type_error("Atomics.pause argument must be an integral number"));
        };
        if !n.is_finite() || n.trunc() != n {
            return Err(cx.vm.type_error("Atomics.pause argument must be an integral number"));
        }
    }
    Ok(JsValue::UNDEFINED)
}

impl Vm {
    /// Polls all pending `Atomics.waitAsync` entries for notifications or
    /// expired timeouts and settles their promises in FIFO wakeup order.
    /// Returns `true` if at least one promise settled.
    pub(crate) fn poll_async_waiters(&mut self) -> bool {
        if self.atomic_waiters.is_empty() {
            return false;
        }
        let now = Instant::now();
        let mut settled: Vec<(u64, ObjId, bool)> = Vec::new();
        let mut remaining = Vec::with_capacity(self.atomic_waiters.len());
        for waiter in std::mem::take(&mut self.atomic_waiters) {
            let mut status = waiter.handle.status();
            if status == ASYNC_PENDING && waiter.deadline.is_some_and(|dl| now >= dl) {
                status = waiter.block.try_timeout_async(waiter.id, &waiter.handle);
            }
            if status == ASYNC_PENDING {
                remaining.push(waiter);
            } else {
                settled.push((waiter.handle.wake_seq(), waiter.promise, status == ASYNC_WOKEN_OK));
            }
        }
        self.atomic_waiters = remaining;
        if settled.is_empty() {
            return false;
        }
        settled.sort_by_key(|&(seq, _, _)| seq);
        for (_, promise, is_ok) in settled {
            let text = self.new_string(if is_ok { "ok" } else { "timed-out" });
            self.settle(promise, Ok(text));
        }
        true
    }

    pub(crate) fn next_atomic_waiter_deadline(&self) -> Option<Instant> {
        self.atomic_waiters.iter().filter_map(|w| w.deadline).min()
    }
}

pub(super) fn install(vm: &mut Vm) {
    let atomics = vm.new_object();
    methods(
        vm,
        atomics,
        &[
            ("add", 3, atomics_add),
            ("and", 3, atomics_and),
            ("compareExchange", 4, atomics_compare_exchange),
            ("exchange", 3, atomics_exchange),
            ("isLockFree", 1, atomics_is_lock_free),
            ("load", 2, atomics_load),
            ("notify", 3, atomics_notify),
            ("or", 3, atomics_or),
            ("pause", 0, atomics_pause),
            ("store", 3, atomics_store),
            ("sub", 3, atomics_sub),
            ("wait", 4, atomics_wait),
            ("waitAsync", 4, atomics_wait_async),
            ("xor", 3, atomics_xor),
        ],
    );
    let tag = vm.new_string("Atomics");
    vm.define_value(atomics, Atom::SYM_TO_STRING_TAG, tag, PropFlags(PropFlags::CONFIGURABLE));
    let key = vm.atoms.intern("Atomics");
    vm.define_value(vm.global, key, JsValue::from_obj(atomics), PropFlags::HIDDEN);
}
