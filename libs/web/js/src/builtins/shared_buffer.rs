//! `SharedArrayBuffer` (ECMA-262 §25.2) including growable shared buffers
//! and pure-Rust thread-safe backing blocks for multi-agent `Atomics`.
//!
//! Shared buffers reuse `ObjectKind::ArrayBuffer` (with an empty inline `Vec`)
//! and store their `Arc<SharedBlock>` in `GcHeap::shared`. A shared buffer is
//! never detached and cannot shrink.

use super::typed_array::{index, proto, require_new, TypedArrayKind};
use super::{arg, constructor, getter, methods, relative_index, resizable};
use crate::atom::Atom;
use crate::error::JsResult;
use crate::gc::GcHeap;
use crate::object::{ObjectKind, PropFlags};
use crate::value::{JsValue, ObjId};
use crate::vm::{JsContext, Vm};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

static NEXT_WAITER_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_WAKE_SEQ: AtomicU64 = AtomicU64::new(1);

pub(crate) const ASYNC_PENDING: u8 = 0;
pub(crate) const ASYNC_WOKEN_OK: u8 = 1;
pub(crate) const ASYNC_TIMED_OUT: u8 = 2;

/// Outcome of an asynchronous `Atomics.waitAsync` waiter, shared between the
/// `SharedBlock` waiter list and the originating `Vm`.
pub(crate) struct AsyncWaitHandle {
    state: AtomicU8,
    wake_seq: AtomicU64,
}

impl AsyncWaitHandle {
    fn new() -> Self {
        Self { state: AtomicU8::new(ASYNC_PENDING), wake_seq: AtomicU64::new(0) }
    }

    pub(crate) fn status(&self) -> u8 {
        self.state.load(Ordering::SeqCst)
    }

    pub(crate) fn wake_seq(&self) -> u64 {
        self.wake_seq.load(Ordering::SeqCst)
    }

    fn try_transition(&self, to: u8) -> bool {
        if self.state.compare_exchange(ASYNC_PENDING, to, Ordering::SeqCst, Ordering::SeqCst).is_ok() {
            self.wake_seq.store(NEXT_WAKE_SEQ.fetch_add(1, Ordering::SeqCst), Ordering::SeqCst);
            true
        } else {
            false
        }
    }
}

/// An asynchronous `Atomics.waitAsync` entry tracked by a `Vm`.
pub(crate) struct PendingAsyncWaiter {
    pub buffer: ObjId,
    pub block: Arc<SharedBlock>,
    pub id: u64,
    pub promise: ObjId,
    pub handle: Arc<AsyncWaitHandle>,
    pub deadline: Option<Instant>,
}

enum WaiterKind {
    Sync(Arc<AtomicBool>),
    Async(Arc<AsyncWaitHandle>),
}

struct WaiterEntry {
    id: u64,
    byte_pos: usize,
    kind: WaiterKind,
}

struct SharedState {
    bytes: Vec<u8>,
    waiters: Vec<WaiterEntry>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum WaitSyncOutcome {
    NotEqual,
    TimedOut,
    Ok,
}

pub(crate) enum WaitAsyncInit {
    NotEqual,
    TimedOut,
    Pending { id: u64, handle: Arc<AsyncWaitHandle>, deadline: Option<Instant> },
}

/// Pure-Rust, zero-`unsafe`, thread-safe backing store and WaiterList for a
/// `SharedArrayBuffer`.
pub struct SharedBlock {
    state: Mutex<SharedState>,
    condvar: Condvar,
    byte_len: AtomicUsize,
    max_len: Option<usize>,
}

fn compute_deadline(timeout_ms: f64) -> Option<Instant> {
    if !timeout_ms.is_finite() || timeout_ms > 1.0e12 {
        return None;
    }
    let secs = (timeout_ms / 1000.0).max(0.0);
    Duration::try_from_secs_f64(secs).ok().and_then(|d| Instant::now().checked_add(d))
}

impl SharedBlock {
    pub(crate) fn new(len: usize, max_len: Option<usize>) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(SharedState { bytes: vec![0; len], waiters: Vec::new() }),
            condvar: Condvar::new(),
            byte_len: AtomicUsize::new(len),
            max_len,
        })
    }

    #[inline]
    pub fn byte_len(&self) -> usize {
        self.byte_len.load(Ordering::SeqCst)
    }

    #[inline]
    pub fn max_byte_length(&self) -> Option<usize> {
        self.max_len
    }

    pub(crate) fn grow(&self, new_len: usize) -> Result<usize, ()> {
        let Some(max) = self.max_len else { return Err(()) };
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let old = st.bytes.len();
        if new_len < old || new_len > max {
            return Err(());
        }
        let growth = new_len - old;
        if growth > 0 {
            st.bytes.resize(new_len, 0);
            self.byte_len.store(new_len, Ordering::SeqCst);
        }
        Ok(growth)
    }

    pub(crate) fn snapshot_range(&self, start: usize, len: usize) -> Vec<u8> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let end = start.saturating_add(len).min(st.bytes.len());
        if start >= end {
            Vec::new()
        } else {
            st.bytes[start..end].to_vec()
        }
    }

    pub(crate) fn write_range(&self, start: usize, src: &[u8]) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let end = start.saturating_add(src.len());
        if end <= st.bytes.len() {
            st.bytes[start..end].copy_from_slice(src);
        }
    }

    pub(crate) fn copy_within(&self, src: usize, len: usize, dst: usize) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let n = st.bytes.len();
        if src.saturating_add(len) <= n && dst.saturating_add(len) <= n {
            st.bytes.copy_within(src..src + len, dst);
        }
    }

    pub(crate) fn load_elem(&self, byte_pos: usize, kind: TypedArrayKind, little: bool) -> Option<u64> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let slice = st.bytes.get(byte_pos..byte_pos.checked_add(kind.elem_size())?)?;
        Some(kind.load(slice, little))
    }

    pub(crate) fn store_elem(&self, byte_pos: usize, kind: TypedArrayKind, bits: u64, little: bool) -> bool {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(end) = byte_pos.checked_add(kind.elem_size()) else { return false };
        let Some(slice) = st.bytes.get_mut(byte_pos..end) else { return false };
        kind.store(bits, slice, little);
        true
    }

    pub(crate) fn atomic_rmw(&self, byte_pos: usize, kind: TypedArrayKind, f: impl FnOnce(u64) -> u64) -> Option<u64> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let end = byte_pos.checked_add(kind.elem_size())?;
        let slice = st.bytes.get_mut(byte_pos..end)?;
        let little = cfg!(target_endian = "little");
        let old = kind.load(slice, little);
        let new = f(old);
        kind.store(new, slice, little);
        Some(old)
    }

    pub(crate) fn atomic_compare_exchange(
        &self,
        byte_pos: usize,
        kind: TypedArrayKind,
        expected: u64,
        replacement: u64,
        mask: u64,
    ) -> Option<u64> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let end = byte_pos.checked_add(kind.elem_size())?;
        let slice = st.bytes.get_mut(byte_pos..end)?;
        let little = cfg!(target_endian = "little");
        let old = kind.load(slice, little);
        if (old & mask) == (expected & mask) {
            kind.store(replacement, slice, little);
        }
        Some(old)
    }

    pub(crate) fn wait_sync(
        &self,
        byte_pos: usize,
        kind: TypedArrayKind,
        expected: u64,
        mask: u64,
        timeout_ms: f64,
        cancel: Option<&Arc<AtomicBool>>,
    ) -> WaitSyncOutcome {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(end) = byte_pos.checked_add(kind.elem_size()) else { return WaitSyncOutcome::NotEqual };
        let Some(slice) = st.bytes.get(byte_pos..end) else { return WaitSyncOutcome::NotEqual };
        let cur = kind.load(slice, cfg!(target_endian = "little"));
        if (cur & mask) != (expected & mask) {
            return WaitSyncOutcome::NotEqual;
        }
        if timeout_ms == 0.0 {
            return WaitSyncOutcome::TimedOut;
        }
        let id = NEXT_WAITER_ID.fetch_add(1, Ordering::SeqCst);
        let woken = Arc::new(AtomicBool::new(false));
        st.waiters.push(WaiterEntry { id, byte_pos, kind: WaiterKind::Sync(Arc::clone(&woken)) });
        let deadline = compute_deadline(timeout_ms);
        loop {
            if woken.load(Ordering::SeqCst) {
                return WaitSyncOutcome::Ok;
            }
            if cancel.is_some_and(|c| c.load(Ordering::SeqCst)) {
                st.waiters.retain(|w| w.id != id);
                return WaitSyncOutcome::TimedOut;
            }
            let slice_wait = match deadline {
                Some(dl) => {
                    let now = Instant::now();
                    if now >= dl {
                        st.waiters.retain(|w| w.id != id);
                        return if woken.load(Ordering::SeqCst) { WaitSyncOutcome::Ok } else { WaitSyncOutcome::TimedOut };
                    }
                    (dl - now).min(Duration::from_millis(25))
                }
                None => Duration::from_millis(25),
            };
            let (guard, _) = self.condvar.wait_timeout(st, slice_wait).unwrap_or_else(|e| e.into_inner());
            st = guard;
        }
    }

    pub(crate) fn wait_async(
        &self,
        byte_pos: usize,
        kind: TypedArrayKind,
        expected: u64,
        mask: u64,
        timeout_ms: f64,
    ) -> WaitAsyncInit {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(end) = byte_pos.checked_add(kind.elem_size()) else { return WaitAsyncInit::NotEqual };
        let Some(slice) = st.bytes.get(byte_pos..end) else { return WaitAsyncInit::NotEqual };
        let cur = kind.load(slice, cfg!(target_endian = "little"));
        if (cur & mask) != (expected & mask) {
            return WaitAsyncInit::NotEqual;
        }
        if timeout_ms == 0.0 {
            return WaitAsyncInit::TimedOut;
        }
        let id = NEXT_WAITER_ID.fetch_add(1, Ordering::SeqCst);
        let handle = Arc::new(AsyncWaitHandle::new());
        let deadline = compute_deadline(timeout_ms);
        st.waiters.push(WaiterEntry { id, byte_pos, kind: WaiterKind::Async(Arc::clone(&handle)) });
        WaitAsyncInit::Pending { id, handle, deadline }
    }

    pub(crate) fn notify(&self, byte_pos: usize, count: usize) -> usize {
        if count == 0 {
            return 0;
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut woken = 0usize;
        let mut woke_sync = false;
        let mut remaining = Vec::with_capacity(st.waiters.len());
        for entry in std::mem::take(&mut st.waiters) {
            if entry.byte_pos == byte_pos && woken < count {
                match &entry.kind {
                    WaiterKind::Sync(flag) => {
                        flag.store(true, Ordering::SeqCst);
                        woken += 1;
                        woke_sync = true;
                    }
                    WaiterKind::Async(handle) => {
                        if handle.try_transition(ASYNC_WOKEN_OK) {
                            woken += 1;
                        }
                    }
                }
            } else {
                // Drop already-timed-out async waiters passively.
                if let WaiterKind::Async(handle) = &entry.kind {
                    if handle.status() != ASYNC_PENDING {
                        continue;
                    }
                }
                remaining.push(entry);
            }
        }
        st.waiters = remaining;
        if woke_sync {
            self.condvar.notify_all();
        }
        woken
    }

    pub(crate) fn try_timeout_async(&self, id: u64, handle: &Arc<AsyncWaitHandle>) -> u8 {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if handle.try_transition(ASYNC_TIMED_OUT) {
            st.waiters.retain(|w| w.id != id);
            ASYNC_TIMED_OUT
        } else {
            handle.status()
        }
    }
}

impl GcHeap {
    pub(crate) fn set_shared_block(&mut self, buffer: ObjId, block: Arc<SharedBlock>) {
        self.shared.insert(buffer.0, block);
        self.buffer_flags |= crate::gc::HAS_SHARED;
    }

    #[inline]
    pub(crate) fn is_shared(&self, buffer: ObjId) -> bool {
        !self.shared.is_empty() && self.shared.contains_key(&buffer.0)
    }

    #[inline]
    pub(crate) fn shared_block(&self, buffer: ObjId) -> Option<&Arc<SharedBlock>> {
        if self.shared.is_empty() { None } else { self.shared.get(&buffer.0) }
    }
}

impl Vm {
    /// Creates a `SharedArrayBuffer` in the current realm backed by `block`.
    pub(crate) fn wrap_shared_buffer(&mut self, block: Arc<SharedBlock>) -> ObjId {
        let len = block.byte_len();
        let max = block.max_byte_length();
        self.heap.note_alloc(len);
        let b = self.alloc_object(Some(self.realm.shared_buffer_proto), ObjectKind::ArrayBuffer { data: Vec::new(), detached: false });
        self.heap.set_shared_block(b, block);
        if let Some(max) = max {
            self.heap.make_resizable(b, max);
        }
        b
    }

    pub(crate) fn typed_effective_len(&self, o: ObjId, kind: TypedArrayKind, buffer: ObjId, byte_offset: usize, len: usize) -> usize {
        if let Some(block) = self.heap.shared_block(buffer) {
            if self.heap.length_tracking(buffer, o) {
                return block.byte_len().saturating_sub(byte_offset) / kind.elem_size();
            }
        }
        len
    }

    pub(super) fn load_buffer_elem(&self, b: ObjId, byte_pos: usize, kind: TypedArrayKind, little: bool) -> u64 {
        if let Some(block) = self.heap.shared_block(b) {
            block.load_elem(byte_pos, kind, little).unwrap_or(0)
        } else {
            kind.load(&self.bytes(b)[byte_pos..], little)
        }
    }

    pub(super) fn store_buffer_elem(&mut self, b: ObjId, byte_pos: usize, kind: TypedArrayKind, bits: u64, little: bool) {
        if let Some(block) = self.heap.shared_block(b).cloned() {
            block.store_elem(byte_pos, kind, bits, little);
        } else {
            kind.store(bits, &mut self.bytes_mut(b)[byte_pos..], little);
        }
    }

    pub(super) fn read_buffer_range(&self, b: ObjId, start: usize, len: usize) -> Vec<u8> {
        if let Some(block) = self.heap.shared_block(b) {
            block.snapshot_range(start, len)
        } else {
            self.bytes(b)[start..start + len].to_vec()
        }
    }

    pub(super) fn write_buffer_range(&mut self, b: ObjId, start: usize, src: &[u8]) {
        if let Some(block) = self.heap.shared_block(b).cloned() {
            block.write_range(start, src);
        } else {
            self.bytes_mut(b)[start..start + src.len()].copy_from_slice(src);
        }
    }

    pub(super) fn copy_buffer_within(&mut self, b: ObjId, src: usize, len: usize, dst: usize) {
        if let Some(block) = self.heap.shared_block(b).cloned() {
            block.copy_within(src, len, dst);
        } else {
            self.bytes_mut(b).copy_within(src..src + len, dst);
        }
    }
}

fn require_shared(cx: &mut JsContext, v: JsValue) -> JsResult<(ObjId, Arc<SharedBlock>, usize)> {
    if let Some(b) = v.as_obj() {
        if let Some(block) = cx.vm.heap.shared_block(b).cloned() {
            let n = block.byte_len();
            return Ok((b, block, n));
        }
    }
    Err(cx.vm.type_error("Expected a SharedArrayBuffer"))
}

fn shared_buffer_ctor(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    require_new(cx)?;
    let n = index(cx, arg(a, 0))?;
    let max = resizable::max_length_option(cx, arg(a, 1))?;
    if max.is_some_and(|max| n > max) {
        return Err(cx.vm.range_error("The length is beyond maxByteLength"));
    }
    let p = proto(cx, cx.vm.realm.shared_buffer_proto)?;
    cx.vm.check_block_len(max.unwrap_or(n))?;
    cx.vm.check_alloc(n.saturating_add(crate::gc::OBJECT_BYTES))?;
    let block = SharedBlock::new(n, max);
    cx.vm.heap.note_alloc(n);
    let b = cx.vm.alloc_object(Some(p), ObjectKind::ArrayBuffer { data: Vec::new(), detached: false });
    cx.vm.heap.set_shared_block(b, block);
    if let Some(max) = max {
        cx.vm.heap.make_resizable(b, max);
    }
    Ok(JsValue::from_obj(b))
}

fn byte_length(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (_, _, n) = require_shared(cx, t)?;
    Ok(JsValue::number(n as f64))
}

fn growable(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (_, block, _) = require_shared(cx, t)?;
    Ok(JsValue::from_bool(block.max_byte_length().is_some()))
}

fn max_byte_length(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (_, block, len) = require_shared(cx, t)?;
    Ok(JsValue::number(block.max_byte_length().unwrap_or(len) as f64))
}

fn grow(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let (b, block, _) = require_shared(cx, t)?;
    if block.max_byte_length().is_none() {
        return Err(cx.vm.type_error("Expected a growable SharedArrayBuffer"));
    }
    let n = index(cx, arg(a, 0))?;
    let (_, block, old) = require_shared(cx, t)?;
    let Some(max) = block.max_byte_length() else {
        return Err(cx.vm.type_error("Expected a growable SharedArrayBuffer"));
    };
    if n < old || n > max {
        return Err(cx.vm.range_error("The new length is outside the SharedArrayBuffer bounds"));
    }
    let growth = n - old;
    if growth > 0 {
        cx.vm.check_alloc(growth)?;
        cx.vm.charge_fuel(growth as u64 / 64 + 1)?;
    }
    match block.grow(n) {
        Ok(actual_growth) => {
            if actual_growth > 0 {
                cx.vm.heap.note_alloc(actual_growth);
            }
            cx.vm.heap.refit(b);
            Ok(JsValue::UNDEFINED)
        }
        Err(()) => Err(cx.vm.range_error("The new length is outside the SharedArrayBuffer bounds")),
    }
}

fn slice(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let (b, src_block, n) = require_shared(cx, t)?;
    let first = relative_index(cx, arg(a, 0), n, 0)?;
    let last = relative_index(cx, arg(a, 1), n, n)?;
    let len = last.saturating_sub(first);
    let intrinsic = cx.vm.realm.shared_buffer_ctor;
    let ctor = cx.get_v(t, Atom::CONSTRUCTOR)?;
    let mut species = JsValue::from_obj(intrinsic);
    if ctor.is_object() {
        let s = cx.get_v(ctor, Atom::SYM_SPECIES)?;
        if !s.is_nullish() {
            if !cx.is_constructor(s) {
                return Err(cx.vm.type_error("object.constructor[Symbol.species] is not a constructor"));
            }
            species = cx.root(s);
        }
    } else if !ctor.is_undefined() {
        return Err(cx.vm.type_error("object.constructor is not an object"));
    }
    let (out, dst_block) = if species.as_obj() == Some(intrinsic) {
        cx.vm.check_block_len(len)?;
        cx.vm.check_alloc(len.saturating_add(crate::gc::OBJECT_BYTES))?;
        let block = SharedBlock::new(len, None);
        let out = cx.vm.wrap_shared_buffer(Arc::clone(&block));
        (out, block)
    } else {
        let made = cx.construct(species, &[JsValue::number(len as f64)], species)?;
        cx.root(made);
        let (out, dst_block, made_len) = require_shared(cx, made)?;
        if out == b {
            return Err(cx.vm.type_error("The species constructor returned the same SharedArrayBuffer"));
        }
        if made_len < len {
            return Err(cx.vm.type_error("The constructed SharedArrayBuffer is too short"));
        }
        (out, dst_block)
    };
    if len == 0 {
        return Ok(JsValue::from_obj(out));
    }
    cx.vm.charge_fuel(len as u64 / 64 + 1)?;
    let snap = src_block.snapshot_range(first, len);
    dst_block.write_range(0, &snap);
    Ok(JsValue::from_obj(out))
}

pub(super) fn install(vm: &mut Vm) {
    let sp = vm.new_object();
    vm.realm.shared_buffer_proto = sp;
    let sc = constructor(vm, "SharedArrayBuffer", 1, shared_buffer_ctor, sp);
    vm.realm.shared_buffer_ctor = sc;
    super::species(vm, sc);
    methods(vm, sp, &[("grow", 1, grow), ("slice", 2, slice)]);
    let key = vm.atoms.intern("byteLength");
    getter(vm, sp, key, "get byteLength", byte_length);
    let key = vm.atoms.intern("growable");
    getter(vm, sp, key, "get growable", growable);
    let key = vm.atoms.intern("maxByteLength");
    getter(vm, sp, key, "get maxByteLength", max_byte_length);
    let tag = vm.new_string("SharedArrayBuffer");
    vm.define_value(sp, Atom::SYM_TO_STRING_TAG, tag, PropFlags(PropFlags::CONFIGURABLE));
}
