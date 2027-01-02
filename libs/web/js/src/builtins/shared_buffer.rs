//! `SharedArrayBuffer` (ECMA-262 §25.2) including growable shared buffers
//! and pure-Rust thread-safe backing blocks for multi-agent `Atomics`.
//!
//! Shared buffers reuse `ObjectKind::ArrayBuffer` (with an empty byte vector)
//! and store their `Arc<SharedBlock>` in `GcHeap::shared`. A shared buffer is
//! never detached and cannot shrink.

use super::typed_array::{index, proto, require_new, TypedArrayKind};
use super::{arg, constructor, getter, methods, resizable};
use crate::atom::Atom;
use crate::error::JsResult;
use crate::gc::GcHeap;
use crate::object::{ObjectKind, PropFlags};
use crate::value::{JsValue, ObjId};
use crate::vm::{JsContext, Vm};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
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

/// Fixed Wasm views keep the length at publication and share the words
/// and waiter list with all future views.
pub struct SharedBlock {
    storage: Arc<Storage>,
    fixed: Option<usize>,
    max_len: Option<usize>,
}

// Published words never move. An aligned typed load, including Atomics.load,
// takes one SeqCst snapshot without entering the waiter/writer lock.
// Growth publishes the length last. Extensions group pages geometrically so
// the directory is sparse even for an enormous Memory64 maximum.
const PAGE_WORDS: usize = 65536 / 8;
type Page = OnceLock<Vec<AtomicU64>>;
struct Storage {
    state: Mutex<SharedState>,
    condvar: Condvar,
    byte_len: AtomicUsize,
    initial: Vec<AtomicU64>,
    extensions: OnceLock<Vec<OnceLock<Vec<Page>>>>,
}

fn words(n: usize) -> Option<Vec<AtomicU64>> {
    let mut v = Vec::new();
    v.try_reserve_exact(n).ok()?;
    v.resize_with(n, || AtomicU64::new(0));
    Some(v)
}

fn page_location(page: usize) -> (usize, usize) {
    let group = (page + 1).ilog2() as usize;
    (group, page + 1 - (1 << group))
}

impl Storage {
    fn extend(&self, len: usize) -> Option<()> {
        let pages = |len: usize| len.div_ceil(8).saturating_sub(self.initial.len()).div_ceil(PAGE_WORDS);
        for page in pages(self.byte_len.load(Ordering::SeqCst))..pages(len) {
            let (group, index) = page_location(page);
            let dir = self.extensions.get_or_init(|| (0..usize::BITS).map(|_| OnceLock::new()).collect());
            let chunk = &dir[group];
            if chunk.get().is_none() {
                let mut slots = Vec::new();
                slots.try_reserve_exact(1 << group).ok()?;
                slots.resize_with(1 << group, Page::new);
                chunk.set(slots).ok()?;
            }
            let slot = &chunk.get()?[index];
            if slot.get().is_none() { slot.set(words(PAGE_WORDS)?).ok()?; }
        }
        Some(())
    }

    fn word(&self, pos: usize) -> &AtomicU64 {
        let i = pos / 8;
        if let Some(word) = self.initial.get(i) { return word; }
        let offset = i - self.initial.len();
        let (group, index) = page_location(offset / PAGE_WORDS);
        &self.extensions.get().unwrap()[group].get().unwrap()[index].get().unwrap()[offset % PAGE_WORDS]
    }
}

fn compute_deadline(timeout_ms: f64) -> Option<Instant> {
    if !timeout_ms.is_finite() || timeout_ms > 1.0e12 {
        return None;
    }
    let secs = (timeout_ms / 1000.0).max(0.0);
    Duration::try_from_secs_f64(secs).ok().and_then(|d| Instant::now().checked_add(d))
}

impl SharedBlock {
    pub fn try_new(len: usize, max_len: Option<usize>) -> Option<Arc<Self>> {
        if max_len.is_some_and(|max| len > max) { return None; }
        let storage = Storage {
            state: Mutex::new(SharedState { waiters: Vec::new() }),
            condvar: Condvar::new(),
            byte_len: AtomicUsize::new(len),
            initial: words(len.div_ceil(8))?,
            extensions: OnceLock::new(),
        };
        Some(Arc::new(Self { storage: Arc::new(storage), fixed: None, max_len }))
    }

    pub fn fixed_view(&self) -> Arc<Self> {
        Arc::new(Self { storage: self.storage.clone(), fixed: Some(self.byte_len()), max_len: None })
    }

    #[inline]
    pub fn byte_len(&self) -> usize {
        self.fixed.unwrap_or_else(|| self.storage.byte_len.load(Ordering::SeqCst))
    }

    #[inline]
    pub fn max_byte_length(&self) -> Option<usize> { self.max_len }

    fn grow(&self, expected: Option<usize>, new_len: usize) -> Result<usize, ()> {
        let max = self.max_len.ok_or(())?;
        let _guard = self.storage.state.lock().unwrap_or_else(|e| e.into_inner());
        let old = self.byte_len();
        if expected.is_some_and(|e| old != e) || new_len < old || new_len > max { return Err(()); }
        self.storage.extend(new_len).ok_or(())?;
        self.storage.byte_len.store(new_len, Ordering::SeqCst);
        Ok(new_len - old)
    }

    pub fn grow_if_length(&self, old: usize, new_len: usize) -> bool {
        self.grow(Some(old), new_len).is_ok()
    }

    fn read(&self, mut pos: usize, mut dst: &mut [u8]) {
        while !dst.is_empty() {
            let word = self.storage.word(pos).load(Ordering::SeqCst).to_le_bytes();
            let at = pos % 8;
            let n = dst.len().min(8 - at);
            dst[..n].copy_from_slice(&word[at..at + n]);
            pos += n;
            dst = &mut dst[n..];
        }
    }

    // All writers serialize with compare/exchange, wait enrollment and growth.
    fn write_locked(&self, mut pos: usize, mut src: &[u8]) {
        while !src.is_empty() {
            let word = self.storage.word(pos);
            let mut bytes = word.load(Ordering::SeqCst).to_le_bytes();
            let at = pos % 8;
            let n = src.len().min(8 - at);
            if bytes[at..at + n] != src[..n] {
                bytes[at..at + n].copy_from_slice(&src[..n]);
                word.store(u64::from_le_bytes(bytes), Ordering::SeqCst);
            }
            pos += n;
            src = &src[n..];
        }
    }

    /// Access one checked range. Scalar Wasm operations use stack storage.
    /// The visitor must not re-enter this block.
    pub fn access(&self, range: std::ops::Range<usize>, f: &mut dyn FnMut(&mut [u8])) -> bool {
        if range.end > self.byte_len() || range.start > range.end { return false; }
        let mut scalar = [0; 16];
        let mut bulk = Vec::new();
        let bytes = if range.len() <= scalar.len() { &mut scalar[..range.len()] } else {
            if bulk.try_reserve_exact(range.len()).is_err() { return false; }
            bulk.resize(range.len(), 0);
            &mut bulk[..]
        };
        let _guard = self.storage.state.lock().unwrap_or_else(|e| e.into_inner());
        self.read(range.start, bytes);
        f(bytes);
        self.write_locked(range.start, bytes);
        true
    }

    pub(crate) fn snapshot_range(&self, start: usize, len: usize) -> Vec<u8> {
        let mut bytes = vec![0; len.min(self.byte_len().saturating_sub(start))];
        self.read(start, &mut bytes);
        bytes
    }

    /// Write a whole byte range, leaving the block alone if it does not fit.
    pub fn write_range(&self, start: usize, src: &[u8]) {
        let _guard = self.storage.state.lock().unwrap_or_else(|e| e.into_inner());
        if start.checked_add(src.len()).is_some_and(|end| end <= self.byte_len()) {
            self.write_locked(start, src);
        }
    }

    pub(crate) fn copy_within(&self, src: usize, len: usize, dst: usize) {
        let _guard = self.storage.state.lock().unwrap_or_else(|e| e.into_inner());
        if len <= self.byte_len().saturating_sub(src.max(dst)) {
            let mut buf = [0; 1024];
            let mut remaining = len;
            while remaining != 0 {
                let n = remaining.min(buf.len());
                let off = if dst > src { remaining - n } else { len - remaining };
                self.read(src + off, &mut buf[..n]);
                self.write_locked(dst + off, &buf[..n]);
                remaining -= n;
            }
        }
    }

    pub(crate) fn load_elem(&self, pos: usize, kind: TypedArrayKind, little: bool) -> Option<u64> {
        let size = kind.elem_size();
        if pos.checked_add(size)? > self.byte_len() { return None; }
        let mut bytes = [0; 8];
        self.read(pos, &mut bytes[..size]);
        Some(kind.load(&bytes[..size], little))
    }

    pub(crate) fn store_elem(&self, pos: usize, kind: TypedArrayKind, bits: u64, little: bool) -> bool {
        let Some(end) = pos.checked_add(kind.elem_size()) else { return false };
        self.access(pos..end, &mut |bytes| kind.store(bits, bytes, little))
    }

    pub(crate) fn atomic_rmw(&self, pos: usize, kind: TypedArrayKind, f: impl FnOnce(u64) -> u64) -> Option<u64> {
        let _guard = self.storage.state.lock().unwrap_or_else(|e| e.into_inner());
        let little = cfg!(target_endian = "little");
        let old = self.load_elem(pos, kind, little)?;
        let mut bytes = [0; 8];
        let data = &mut bytes[..kind.elem_size()];
        kind.store(f(old), data, little);
        self.write_locked(pos, data);
        Some(old)
    }

    pub(crate) fn atomic_compare_exchange(
        &self, pos: usize, kind: TypedArrayKind, expected: u64, replacement: u64, mask: u64,
    ) -> Option<u64> {
        self.atomic_rmw(pos, kind, |old| if old & mask == expected & mask { replacement } else { old })
    }

    pub fn wait_word(&self, pos: usize, width: usize, expected: u64, ns: i64, cancel: Option<&Arc<AtomicBool>>) -> u32 {
        let (kind, mask) = if width == 4 { (TypedArrayKind::Int32, u32::MAX as u64) }
            else { (TypedArrayKind::BigInt64, u64::MAX) };
        let timeout = if ns < 0 { f64::INFINITY } else { ns as f64 / 1e6 };
        match self.wait_sync(pos, kind, expected, mask, timeout, cancel) {
            WaitSyncOutcome::Ok => 0,
            WaitSyncOutcome::NotEqual => 1,
            WaitSyncOutcome::TimedOut => 2,
        }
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
        let mut st = self.storage.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(cur) = self.load_elem(byte_pos, kind, cfg!(target_endian = "little")) else {
            return WaitSyncOutcome::NotEqual;
        };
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
            let (guard, _) = self.storage.condvar.wait_timeout(st, slice_wait).unwrap_or_else(|e| e.into_inner());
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
        let mut st = self.storage.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(cur) = self.load_elem(byte_pos, kind, cfg!(target_endian = "little")) else {
            return WaitAsyncInit::NotEqual;
        };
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

    pub fn notify(&self, byte_pos: usize, count: usize) -> usize {
        if count == 0 {
            return 0;
        }
        let mut st = self.storage.state.lock().unwrap_or_else(|e| e.into_inner());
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
            self.storage.condvar.notify_all();
        }
        woken
    }

    pub(crate) fn try_timeout_async(&self, id: u64, handle: &Arc<AsyncWaitHandle>) -> u8 {
        let mut st = self.storage.state.lock().unwrap_or_else(|e| e.into_inner());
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
        self.note_buffer_kind(buffer, crate::gc::HAS_SHARED);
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
    /// WebIDL `AllowSharedBufferSource` without `[AllowResizable]`. A detached
    /// buffer still passes the brand check but contributes no bytes.
    pub fn is_fixed_buffer_source(&self, v: JsValue) -> bool {
        v.as_obj().is_some_and(|o| self.is_buffer_source(o) && !self.is_resizable_buffer_source(o))
    }

    /// Append the bytes of a fixed-length buffer or view. Shared reads take
    /// one atomic snapshot per word and never read the object's placeholder.
    pub fn append_fixed_buffer_source(&mut self, v: JsValue, out: &mut Vec<u8>) -> JsResult<()> {
        if !self.is_fixed_buffer_source(v) { return Err(self.type_error("Expected a fixed-length BufferSource")); }
        let obj = v.as_obj().unwrap();
        let (buffer, range) = if let Some(view) = self.byte_view_range(obj) {
            view
        } else {
            (obj, 0..self.buffer_len(obj).unwrap_or(0))
        };
        let Some(size) = self.buffer_len(buffer) else { return Ok(()) };
        if range.end > size { return Err(self.type_error("Invalid buffer range")); }
        self.check_alloc(out.len().saturating_add(range.len()))?;
        out.try_reserve_exact(range.len()).map_err(|_| self.range_error("Cannot copy buffer source"))?;
        if let Some(block) = self.heap.shared_block(buffer) {
            let at = out.len();
            out.resize(at + range.len(), 0);
            block.read(range.start, &mut out[at..]);
        } else {
            out.extend_from_slice(&self.bytes(buffer)[range]);
        }
        Ok(())
    }

    /// Creates a `SharedArrayBuffer` in the current realm backed by `block`.
    pub fn wrap_shared_buffer(&mut self, block: Arc<SharedBlock>) -> ObjId {
        let len = block.byte_len();
        let max = block.max_byte_length();
        self.heap.note_alloc(len);
        let b = self.alloc_object(Some(self.realm.shared_buffer_proto), ObjectKind::new_array_buffer(Vec::new()));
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
    // Isolation controls global exposure and inter-agent sharing. A Wasm
    // memory still exposes its buffer's intrinsic constructor in this realm.
    require_new(cx)?;
    let n = index(cx, arg(a, 0))?;
    let max = resizable::max_length_option(cx, arg(a, 1))?;
    if max.is_some_and(|max| n > max) {
        return Err(cx.vm.range_error("The length is beyond maxByteLength"));
    }
    let p = proto(cx, cx.vm.realm.shared_buffer_proto)?;
    cx.vm.check_block_len(max.unwrap_or(n))?;
    cx.reserve_block(n)?;
    let block = SharedBlock::try_new(n, max).ok_or_else(|| cx.vm.range_error("Cannot allocate shared memory"))?;
    cx.vm.heap.note_alloc(n);
    let b = cx.vm.alloc_object(Some(p), ObjectKind::new_array_buffer(Vec::new()));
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
        cx.reserve_alloc(growth, crate::error::BLOCK_FAILED)?;
        cx.vm.charge_fuel(growth as u64 / 64 + 1)?;
    }
    match block.grow(None, n) {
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
    let range = super::slice_range(cx, a, n)?;
    let len = range.len();
    let intrinsic = cx.vm.realm.shared_buffer_ctor;
    let (out, dst_block) = if let Some(made) = super::array_buffer::custom_slice(cx, t, intrinsic, len)? {
        let (out, dst_block, made_len) = require_shared(cx, made)?;
        if out == b {
            return Err(cx.vm.type_error("The species constructor returned the same SharedArrayBuffer"));
        }
        if made_len < len {
            return Err(cx.vm.type_error("The constructed SharedArrayBuffer is too short"));
        }
        (out, dst_block)
    } else {
        cx.reserve_block(len)?;
        let block = SharedBlock::try_new(len, None).ok_or_else(|| cx.vm.range_error("Cannot allocate shared memory"))?;
        let out = cx.vm.wrap_shared_buffer(Arc::clone(&block));
        (out, block)
    };
    if len == 0 {
        return Ok(JsValue::from_obj(out));
    }
    cx.vm.charge_fuel(len as u64 / 64 + 1)?;
    let snap = src_block.snapshot_range(range.start, len);
    dst_block.write_range(0, &snap);
    Ok(JsValue::from_obj(out))
}

pub(super) fn install(vm: &mut Vm) {
    let sp = vm.new_object();
    vm.realm.shared_buffer_proto = sp;
    let sc = if vm.budget.enable_shared_array_buffer {
        constructor(vm, "SharedArrayBuffer", 1, shared_buffer_ctor, sp)
    } else {
        let ctor = vm.new_native_fn("SharedArrayBuffer", 1, shared_buffer_ctor, true);
        vm.define_value(ctor, Atom::PROTOTYPE, JsValue::from_obj(sp), PropFlags::NONE);
        vm.define_value(sp, Atom::CONSTRUCTOR, JsValue::from_obj(ctor), PropFlags::HIDDEN);
        ctor
    };
    vm.realm.shared_buffer_ctor = sc;
    super::species(vm, sc);
    methods(vm, sp, &[("grow", 1, grow), ("slice", 2, slice)]);
    let key = vm.atoms.intern("byteLength");
    getter(vm, sp, key, "get byteLength", byte_length);
    let key = vm.atoms.intern("growable");
    getter(vm, sp, key, "get growable", growable);
    let key = vm.atoms.intern("maxByteLength");
    getter(vm, sp, key, "get maxByteLength", max_byte_length);
    vm.define_tag(sp, "SharedArrayBuffer");
}
