//! Domain-local statics.
//!
//! Several apps ("domains") may run in one process on the same compiled code, so each needs its
//! own copy of every static. A domain symbol (`SymClass::Domain`: a static, a writable block
//! lowering placed) therefore has an OFFSET in the domain static block, not an address, and
//! code computes `domain base + offset`: the base is slot 0 of the running thread's
//! thread-local block (jit.rs `tls_alloc`), read by the back ends' `dom_addr` next to the block
//! pointer itself.
//!
//! - The compile domain (domain 0) is the unit's own writable region: statics are laid out in
//!   it as they are first named, initializers and constant evaluation run in it, and a
//!   thread that is in no other domain uses it. Nothing about a single-domain run differs from
//!   absolute addresses but the base load.
//! - Another domain's block is a same-sized range of its own, reserved once and never moved.
//!   Its bytes are the INITIAL images (`Syms::initial_data`, the snapshot taken right after the
//!   initializer, never the running state) at the same offsets as in domain 0; the pointer words
//!   in them that point into the block (statics naming statics, cycles, promoted writable
//!   data) are rebased, words that point into shared read-only data stay. The attribution of
//!   words and the image bytes are the sandbox's (`sandbox::provenance_words`, `initial_bytes`):
//!   the same "one data image, pointers relocated per copy" machinery, a second client.
//! - A late static is copied into the live blocks that use its unit's layout (`materialize`).
//! - Threads: a thread JIT code starts inherits its parent's base (std's thread start calls
//!   `relax_domain_base` / `relax_domain_enter`); `call_jit` runs in the unit's domain 0; a
//!   thread that native code starts gets the runtime unit's compile domain from `rt_tls_block`,
//!   and its calls into the program (`jit::app_call`) run in the run's app domain (`RUN_SCOPE`)
//!   unless a scope put it in a domain (`foreign_enter`).
//!
//! A constant's value is shared read-only data, but one that points at a static (`const C:
//! &AtomicU32 = &S`), or at other per-domain data, directly or through data it points to, would
//! hand every domain the compile domain's copy. `rehome_const` moves such a value (and each data
//! object on the way that reaches the block) into a writable per-domain object: every domain then
//! has its own copy with its pointers rebased, and code reaches it through its symbol like a
//! static. A scalar pointer constant needs nothing: lowering emits its target's symbol.

use crate::jit::{self, Unit, pool_link::{PoolLinkError, PoolLinkRequest}};
use crate::cache::pool_runtime::PoolGenerationLease;
use crate::cache::pool_identity::{CrateLogicalId, Input, Inputs, Node};
use relax_backend::rir::Sym;
use crate::sandbox::initial_bytes;
use crate::syms::SymKind;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use relax_session::sync::Mutex;

/// The address of constant data object `addr` as every domain must see it: unchanged when its
/// image (and the data it points to) holds no address inside the compile domain's block; else a
/// writable per-domain block (`Unit::rw_sym`: SymClass::Domain, never folded, so code reads it
/// through its symbol), its pointer words patched to the re-homed children, registered as initial data so
/// live and later domains get it rebased (`materialize`, `create`). Bottom-up; `seen` keeps shared
/// children (and cycles) to one copy.
pub(crate) fn rehome_const(u: &Unit, addr: u64) -> u64 {
    let mut seen = std::collections::HashMap::new();
    rehome(u, addr, &mut seen, false)
}

/// The per-domain copy of constant data object `addr` whatever its words hold (its children
/// re-homed as `rehome_const` does): what code compiled against such a copy addresses -- a
/// domain symbol -- when it is linked from the disk cache (cache.rs link_symbol tag 10).
/// `addr` itself when it cannot be copied (not the start of a read-only object).
pub(crate) fn const_copy(u: &Unit, addr: u64) -> u64 {
    let mut seen = std::collections::HashMap::new();
    rehome(u, addr, &mut seen, true)
}

/// Captures static `sym`'s initial image (just evaluated into its storage) and the image of
/// every anonymous mutable block its words point into, then (the caller) materializes it. A
/// static initializer that runs as code fills its promoted temporaries (`&CONST` /
/// `&[..]` borrows lowered as a per-domain block written by the initializer, lower.rs
/// promote_rvalue) in the compile domain only; without their images every other domain's copy
/// of the static pointed at zeroed blocks (a game's kit read each event payload's
/// FieldDefs as zeros: no names). `rehome` does the same for constants.
pub(crate) fn capture_static(u: &Unit, sym: Sym) {
    capture_static_image(u, sym, None);
}

pub(crate) fn capture_static_sized(u: &Unit, sym: Sym, size: usize) {
    capture_static_image(u, sym, Some(size));
}

fn capture_static_image(u: &Unit, sym: Sym, size: Option<usize>) {
    let mut seen = HashSet::new();
    for w in crate::sandbox::capture_initial_data_sized(u, sym, size) {
        if let Some(rw) = u.syms.rw_sym_at(w) {
            capture_rw(u, rw.id, &mut seen);
        }
    }
}

/// Gives anonymous mutable block `id` (made by constant evaluation: a promoted temporary) and
/// every such block its image points into an initial image, and copies them into the live
/// domains: they have none until something names them.
fn capture_rw(u: &Unit, id: u32, seen: &mut HashSet<u32>) {
    if !seen.insert(id) {
        return;
    }
    let sym = Sym::new(id);
    for w in crate::sandbox::capture_initial_data_sized(u, sym, None) {
        if let Some(rw) = u.syms.rw_sym_at(w) {
            capture_rw(u, rw.id, seen);
        }
    }
    materialize(u, sym);
}

fn rehome(u: &Unit, addr: u64, seen: &mut std::collections::HashMap<u64, u64>, force: bool) -> u64 {
    if let Some(&a) = seen.get(&addr) {
        return a;
    }
    let (lo, hi) = (u.syms.dom0(), u.syms.dom0() + BLOCK_SIZE as u64);
    let Some((start, len, align, mutable)) = u.syms.object_of(addr) else { return addr };
    if mutable || start != addr || (lo..hi).contains(&start) {
        return addr;
    }
    // a cycle back to this object keeps the shared address until the copy exists (patched below)
    seen.insert(addr, addr);
    let mut bytes = unsafe { std::slice::from_raw_parts(start as *const u8, len as usize).to_vec() };
    // only the words that are pointers by the object's type: an integer that happens to equal
    // an address inside the block (a char pair of unicode-segmentation's word_cat_table did, in
    // some runs) is not a reference to a static, and copying such a constant into a per-domain
    // block took it off the shared data for nothing (and the disk cache named the copy as a
    // fresh, zeroed block: the warm run read a length of 0). An object whose kind cannot tell
    // is scanned word by word, as before.
    let pw = u.ptr_bytes() as usize;
    let words: Vec<usize> = match crate::syms::pointer_offsets(u, start, &bytes) {
        Some(offs) => offs.into_iter().map(|o| o as usize).filter(|&o| o + pw <= bytes.len()).collect(),
        None => (0..bytes.len() / pw).map(|i| i * pw).collect(),
    };
    let mut reaches = false;
    for &k in &words {
        let w = crate::syms::word_in(u, &bytes, k);
        if (lo..hi).contains(&w) {
            // a static (materialized when laid out) or an anonymous mutable block: one constant
            // evaluation made (a promoted temporary) has no initial image yet -- every domain needs it
            if let Some(rw) = u.syms.rw_sym_at(w) {
                capture_rw(u, rw.id, &mut HashSet::new());
            }
            reaches = true;
            continue;
        }
        let Some((cs, _, _, cmut)) = u.syms.object_of(w) else { continue };
        if cmut || cs == start {
            continue;
        }
        let moved = rehome(u, cs, seen, false);
        if moved != cs {
            bytes[k..k + pw].copy_from_slice(&u.ptr_word(moved + (w - cs)));
            reaches = true;
        }
    }
    if !reaches && !force {
        seen.insert(addr, addr);
        return addr;
    }
    // an anonymous mutable block: per domain (SymClass::Domain), never folded
    let sym = u.rw_sym(len.max(1), align.max(1), match u.syms.kind_at(start) { crate::syms::DataKind::Typed(t) => Some(t), _ => None });
    let new = u.syms.addr(sym);
    unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), new as *mut u8, bytes.len()) };
    // a word pointing into the object itself (a self-referential constant) points at the copy
    for &k in &words {
        let w = crate::syms::word_in(u, &bytes, k);
        if (start..start + len).contains(&w) {
            unsafe { crate::syms::write_ptr(u, new + k as u64, new + (w - start)) };
        }
    }
    seen.insert(addr, new);
    crate::zone_alloc::kept_with(|| u.syms.const_copies.lock().unwrap_or_else(|e| e.into_inner()).insert(sym.id, start));
    crate::sandbox::capture_initial_data(u, sym);
    materialize(u, sym);
    new
}

/// Each block made by `create` and its creating unit's compile-domain base. Only that unit's
/// symbols describe the statics at offsets in the block.
static BLOCKS: Mutex<Vec<(u64, u64)>> = Mutex::new(Vec::new());
/// Of those blocks, the hold on the thread-local layout of the creating unit, where it has its own.
static BLOCK_LAYOUTS: Mutex<Vec<(u64, crate::jit::TlsLayout)>> = Mutex::new(Vec::new());

/// Bytes of a domain block (the unit's writable region; a block is address space until touched).
pub const BLOCK_SIZE: usize = crate::jit::UNIT_RW_SIZE as usize;

/// The domain a thread nothing assigned one to starts in (one native code started and calls
/// into JIT code, e.g. a platform callback): the compile domain of the runtime's unit (the
/// program's, `call_jit` / `set_runtime_unit`; a process can hold other units: the macro world's,
/// a linked child's, test units). The same on every thread: a child's thread runs its own
/// unit's code, and its domain is not the default one. 0 before any unit ran code.
pub fn default_base() -> u64 {
    let u = crate::jit::runtime_unit();
    if u.is_null() { 0 } else { unsafe { (&*u).syms.dom0() } }
}

/// The calling thread's domain block (slot 0 of its thread-local block).
pub fn current() -> u64 {
    unsafe { *(crate::jit::tls_block() as *const u64) }
}

/// Puts the calling thread in the domain whose block is `base`; returns the one it was in.
pub fn enter(base: u64) -> u64 {
    register_current(base);
    select(base)
}

/// Switches the static block and heap together, preserving the thread's registrations.
pub(crate) fn select(base: u64) -> u64 {
    let heap = domains().iter().find(|d| d.info.base == base && base != 0)
        .and_then(|d| d.heap.as_deref()).map_or(std::ptr::null(), |h| h as *const _);
    unsafe {
        crate::zone_alloc::domain::enter(heap);
    }
    crate::jit::enter_tls(base)
}

/// Where a thread is: its static block and its heap. A thread can name a block and be in no heap
/// (a new native thread names the default block, which can be the running app's own), so a scope
/// that switches puts back both as it found them. `select` of the block alone would leave such a
/// thread inside the app's heap with no registration for the app's teardown to wait for.
#[derive(Clone, Copy)]
pub(crate) struct Place {
    base: u64,
    heap: *const (),
}

impl Place {
    pub(crate) fn here() -> Self {
        Self { base: current(), heap: crate::zone_alloc::domain::current() }
    }

    pub(crate) fn put_back(self) {
        crate::jit::enter_tls(self.base);
        // SAFETY: `heap` is what this thread was in: its record is never freed, and one that went
        // takes no thread in.
        unsafe { crate::zone_alloc::domain::restore(self.heap); }
    }
}

struct ThreadRegistration {
    base: u64,
    previous: Place,
    token: u64,
    _thread: std::marker::PhantomData<*mut ()>,
}

impl Drop for ThreadRegistration {
    fn drop(&mut self) {
        self.previous.put_back();
        if self.token != 0 {
            let t = unsafe { crate::domain_threads::data(crate::jit::tls_block()) };
            t.registrations.retain(|&r| r != (self.base, self.token));
            thread_finished(self.base, self.token);
        }
    }
}

/// An initializer borrows the compiler thread. Its scope owns only a registration it added.
pub(crate) fn enter_initializer(base: u64, previous: u64) -> impl Drop {
    let scope = ThreadRegistration { base, previous: Place { base: previous, ..Place::here() }, token: register_current(base), _thread: std::marker::PhantomData };
    if base != previous { select(base); }
    scope
}

/// A domain's code as something native calls it back with (`foreign_scope`): its static block
/// and heap, read with no lock by `foreign_enter` on whatever thread the call comes. Records are
/// never freed (one per domain incarnation that registers a callback): a stale scope is marked
/// dead by `destroy` and enters nothing.
struct ForeignScope {
    base: std::sync::atomic::AtomicU64,
    /// the heap's arena (`zone_alloc::domain::raw`; null: the system heap)
    heap: *const (),
}
unsafe impl Send for ForeignScope {}
unsafe impl Sync for ForeignScope {}

static SCOPES: Mutex<Vec<&'static ForeignScope>> = Mutex::new(Vec::new());

/// What a callback that the calling thread's code hands to native code (an audio entry, a fence
/// notify, any function native code calls later on a thread of its own) must run in: the
/// calling thread's domain. Native code records it with the callback and calls `foreign_enter`
/// / `foreign_leave` around each call, so the callback sees this domain's statics and allocates
/// in its heap on whatever thread it is called (a thread nothing put in a domain is in the
/// default one: `rt_tls_block`). 0 for a thread that never ran JIT code. Takes a lock:
/// call it where the callback is registered, never on a realtime path.
pub fn foreign_scope() -> u64 {
    match crate::jit::tls_block_if_any() {
        0 => 0,
        // the thread's own heap is its domain's (`enter` puts it in both)
        b => scope_record(unsafe { *(b as *const u64) }, crate::zone_alloc::domain::current()),
    }
}

/// `foreign_scope` of the domain whose static block is at `base` (0: none), as native code that
/// is in no domain names it.
pub fn foreign_scope_of(base: u64) -> u64 {
    let heap = domains().iter().find(|d| d.info.base == base && base != 0)
        .and_then(|d| d.heap.as_deref()).map_or(std::ptr::null(), |h| crate::zone_alloc::domain::raw(h));
    scope_record(base, heap)
}

/// The run's app domain (`run::app_domain`) as a `foreign_scope` record, for a call native code
/// makes on a thread that is in no domain (`jit::app_call`: a waker, a UI router, any callback
/// passed on with no scope of its own). 0: no app domain launched, a program run directly is in
/// the compile domain itself. A record of a run that ended enters nothing (`destroy`).
static RUN_SCOPE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// `RUN_SCOPE`: no lock, a realtime thread reads it.
#[inline]
pub(crate) fn run_scope() -> u64 {
    RUN_SCOPE.load(std::sync::atomic::Ordering::Acquire)
}

fn scope_record(base: u64, heap: *const ()) -> u64 {
    if base == 0 {
        return 0;
    }
    let _kept = crate::zone_alloc::kept();
    let mut scopes = SCOPES.lock().unwrap_or_else(|e| e.into_inner());
    let found = scopes.iter().find(|s| s.base.load(std::sync::atomic::Ordering::Acquire) == base && s.heap == heap).copied();
    let s = found.unwrap_or_else(|| {
        let s: &'static ForeignScope = Box::leak(Box::new(ForeignScope { base: std::sync::atomic::AtomicU64::new(base), heap }));
        scopes.push(s);
        s
    });
    s as *const ForeignScope as u64
}

/// What `foreign_enter` found on the thread, for `foreign_leave`.
#[derive(Clone, Copy)]
pub struct ForeignSaved {
    base: u64,
    heap: *const (),
    entered: bool,
}

impl ForeignSaved {
    const NONE: Self = Self { base: 0, heap: std::ptr::null(), entered: false };

    /// As plain words (a host hook that cannot name this type carries it so).
    pub fn into_words(self) -> [u64; 3] {
        [self.base, self.heap as u64, self.entered as u64]
    }
    pub fn from_words(w: [u64; 3]) -> ForeignSaved {
        ForeignSaved { base: w[0], heap: w[1] as *const (), entered: w[2] != 0 }
    }
}

/// Puts the calling thread (any: a realtime audio thread, a driver's worker) in the domain of
/// `scope` (`foreign_scope`) for a call into its code. A switch of arenas
/// briefly takes their chunk locks. Staying in the same domain takes no lock or allocation.
/// A thread's first call into JIT code sets up its TLS. `foreign_leave` restores nested scopes.
#[inline]
pub fn foreign_enter(scope: u64) -> ForeignSaved {
    enter_foreign_scope(scope, false).unwrap_or(ForeignSaved::NONE)
}

/// An allocator call already in its owner's domain keeps the calling thread's current TLS.
/// An unpublished scope has no code to enter, even when the unit still hosts other domains.
pub(crate) fn enter_foreign_scope(scope: u64, keep_current: bool) -> Option<ForeignSaved> {
    if scope == 0 { return None; }
    let s = unsafe { &*(scope as *const ForeignScope) };
    let base = s.base.load(std::sync::atomic::Ordering::Acquire);
    if base == 0 { return None; }
    relax_base::test_point!("foreign-enter");
    if keep_current && crate::zone_alloc::domain::current() == s.heap {
        let slot = crate::jit::tls_block_if_any();
        if slot != 0 && unsafe { *(slot as *const u64) } == base { return Some(ForeignSaved::NONE); }
    }
    crate::jit::fresh_thread();
    let heap = crate::zone_alloc::domain::current();
    let prev = crate::jit::enter_tls(base);
    unsafe {
        if heap != s.heap {
            crate::zone_alloc::domain::restore(s.heap);
        }
        Some(ForeignSaved { base: prev, heap, entered: true })
    }
}

/// Ends the call `foreign_enter` began on this thread.
#[inline]
pub fn foreign_leave(saved: ForeignSaved) {
    if !saved.entered {
        return;
    }
    crate::jit::enter_tls(saved.base);
    unsafe {
        if crate::zone_alloc::domain::current() != saved.heap {
            crate::zone_alloc::domain::restore(saved.heap);
        }
    }
}

/// For Relax std (`__relax_domain_base`): the base a thread it starts inherits.
pub extern "C" fn relax_domain_base() -> u64 {
    current()
}

/// For Relax std (`std::relax::domain`): the id of the app domain the calling thread runs in
/// (0: the compile domain, or a non-HAL program running directly).
pub extern "C" fn relax_domain_id() -> u32 {
    current_app_domain().unwrap_or(0)
}

/// For Relax std (`__relax_domain_enter`): the first thing a started thread does.
pub extern "C" fn relax_domain_enter(base: u64, token: u64) {
    crate::jit::host_boundary("relax_domain_enter", move || {
        let _kept = crate::zone_alloc::kept();
        unsafe {
            let t = crate::domain_threads::data(crate::jit::tls_block());
            if token != 0 { t.registrations.push((base, token)); }
        }
        enter(base);
        if let Some(d) = domains().iter_mut().find(|d| d.info.base == base) {
            if let Some(t) = d.threads.iter_mut().find(|t| t.token == token) {
                t.os_id = crate::inspect::threads::self_os_id();
                t.handle = crate::os::thread::current();
                t.waiting = crate::os::thread::waiting_cell();
            }
        }
    })
}

fn register_current(base: u64) -> u64 {
    if base == 0 { return 0; }
    let _kept = crate::zone_alloc::kept();
    let t = unsafe { crate::domain_threads::data(crate::jit::tls_block()) };
    if t.registrations.iter().any(|r| r.0 == base) { return 0; }
    let token = relax_domain_reserve(base);
    if token != 0 {
        t.registrations.push((base, token));
        if let Some(d) = domains().iter_mut().find(|d| d.info.base == base) {
            if let Some(t) = d.threads.iter_mut().find(|t| t.token == token) {
                t.os_id = crate::inspect::threads::self_os_id();
                t.handle = crate::os::thread::current();
                t.waiting = crate::os::thread::waiting_cell();
            }
        }
    }
    token
}

static NEXT_THREAD: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Reserve before OS thread creation: main may return before a child reaches its entry.
pub extern "C" fn relax_domain_reserve(base: u64) -> u64 {
    crate::jit::host_boundary("relax_domain_reserve", move || {
        let token = NEXT_THREAD.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if let Some(d) = domains().iter_mut().find(|d| d.info.base == base && base != 0) {
            d.threads.push(DomainThread::new(token, format!("thread-{token}"), 0, 0));
            return token;
        }
        0
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Callback {
    id: DomainId,
    base: u64,
    started: std::time::Instant,
}

pub(crate) fn callback() -> Option<Callback> {
    let base = current();
    domains().iter().find(|d| d.info.base == base && base != 0).map(|d| Callback { id: d.info.id, base, started: d.started })
}

impl Callback {
    pub(crate) fn domain(self) -> DomainId { self.id }

    pub(crate) fn running(self) -> bool {
        domains().iter().any(|d| d.info.base == self.base && d.started == self.started && !d.cancel && matches!(d.info.state, DomainState::Running))
    }

    /// A host worker may call a domain's wake without becoming a permanent app thread. Reserve
    /// under the teardown lock, reject an outgoing incarnation, and retire its TLS after the call.
    pub(crate) fn call<R>(self, f: impl FnOnce() -> R) -> Option<R> {
        self.invoke(false, f)
    }

    /// Close a producer already owned by this incarnation, including during cooperative stop.
    pub(crate) fn cleanup<R>(self, f: impl FnOnce() -> R) -> Option<R> {
        self.invoke(true, f)
    }

    fn invoke<R>(self, cleanup: bool, f: impl FnOnce() -> R) -> Option<R> {
        let (token, unit) = {
            let mut ds = domains();
            let d = ds.iter_mut().find(|d| d.info.id == self.id && d.info.base == self.base && d.started == self.started)?;
            if d.info.id == 0 { drop(ds); return crate::jit::guarded(f); }
            if d.reclaiming || !cleanup && (d.cancel || !matches!(d.info.state, DomainState::Running)) { return None; }
            let token = NEXT_THREAD.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            d.threads.push(DomainThread::new(token, "host callback".into(), crate::inspect::threads::self_os_id(), crate::os::thread::current()));
            (token, d.owned.as_mut().map(|o| &raw mut *o.unit))
        };
        // (under a recovery point: a run's end that comes while it is in the program's code ends
        // the call, None, instead of leaving the thread in the ended code with what it holds)
        crate::jit::domain_callback(self.base, token, unit, || crate::jit::guarded(f))
    }
}

pub extern "C" fn relax_domain_name(name: *const u8) {
    crate::jit::host_boundary("relax_domain_name", move || {
        let base = current();
        let t = unsafe { crate::domain_threads::data(crate::jit::tls_block()) };
        let Some((_, token)) = t.registrations.iter().find(|r| r.0 == base) else { return };
        let name = unsafe { std::ffi::CStr::from_ptr(name.cast()) }.to_string_lossy().into_owned();
        if let Some(d) = domains().iter_mut().find(|d| d.info.base == base) {
            if let Some(entry) = d.threads.iter_mut().find(|e| e.token == *token) { entry.name = name; }
        }
    })
}

/// Releases one reservation when a thread finishes its TLS destructors, its spawn fails, or
/// the initializer that reserved it returns. The last release can complete domain teardown.
pub extern "C" fn thread_finished(base: u64, token: u64) {
    crate::jit::host_boundary("thread_finished", move || {
        if token == 0 { return; }
        let mut ds = domains();
        let Some(d) = ds.iter_mut().find(|d| d.info.base == base) else { return };
        let Some(i) = d.threads.iter().position(|e| e.token == token) else { return };
        d.threads.remove(i);
        // The host can shut down the linker once stop returns. A program
        // TLS destructor can still enter a lazy slot after main returns.
        if token == d.main { d.thread_done = true; }
        let id = d.info.id;
        teardown(ds, id);
        CHANGED.notify_all();
    })
}

/// The offset in a domain block of what `s` names, when its storage is per domain: a static, a
/// writable block, a writable data object (promoted inside an initializer).
fn offset_of(u: &Unit, s: Sym) -> Option<u64> {
    match u.syms.kind(s.id)? {
        SymKind::Static(_) | SymKind::Rw(_) => Some(u.syms.value(s)),
        SymKind::Data(i) => {
            let (start, _, _, mutable) = u.syms.obj_info(i)?;
            mutable.then(|| (start - u.syms.dom0()).wrapping_add(s.off as u64))
        }
        _ => None,
    }
}

/// Access the original bytes under the image lock. Symbol resolution and recursion run
/// after it is released. The domain owns the destination or has stopped its mutators.
/// `fresh_zero`: the destination is fresh zero pages (a new domain's block), so an all-zero image
/// needs no copy (nor a fault of its pages). `initial_meta` spares an all-zero image's comparison
/// the image's own pages, and an image without domain addresses the scan for them.
fn scan_initial(u: &Unit, sym: u32, at: u64, copy: bool, fresh_zero: bool) -> Option<(bool, Vec<(usize, u64)>)> {
    let meta = u.syms.initial_meta(sym);
    let images = u.syms.initial_data.lock().unwrap_or_else(|e| e.into_inner());
    let bytes = images.get(&sym)?;
    if meta & crate::syms::INITIAL_ALL_ZERO != 0 {
        if copy {
            if !fresh_zero {
                unsafe { std::ptr::write_bytes(at as *mut u8, 0, bytes.len()) };
            }
            return Some((false, Vec::new()));
        }
        let live = unsafe { std::slice::from_raw_parts(at as *const u8, bytes.len()) };
        return Some((!crate::syms::Syms::is_all_zero(live), Vec::new()));
    }
    let changed = if copy {
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), at as *mut u8, bytes.len()) };
        false
    } else {
        unsafe { std::slice::from_raw_parts(at as *const u8, bytes.len()) != bytes.as_slice() }
    };
    let mut words = Vec::new();
    if meta & crate::syms::INITIAL_NO_DOMAIN_PTR == 0 {
        crate::sandbox::domain_words(u, bytes, |off, word| words.push((off, word)));
    }
    Some((changed, words))
}

/// Writes the initial image of `sym` (and of the writable data it points to) into the block at
/// `base`, its in-block pointers rebased. `seen`: what this call already did.
fn materialize_in(u: &Unit, base: u64, sym: u32, seen: &mut HashSet<u32>, fresh_zero: bool) {
    let Some(own) = offset_of(u, Sym::new(sym)) else { return };
    if !seen.insert(sym) { return; }
    // no declared initializer: a block lowering fills by code when it runs stays zero
    let at = base + own;
    let Some((_, words)) = scan_initial(u, sym, at, true, fresh_zero) else { return };
    for (o, w) in words {
        let Some(t) = crate::syms::domain_target_at(u, w) else { continue };
        if let Some(to) = offset_of(u, t) {
            unsafe { crate::syms::write_ptr(u, at + o as u64, base + to) };
            if !matches!(u.syms.kind(t.id), Some(SymKind::Static(_) | SymKind::Rw(_))) {
                materialize_in(u, base, t.id, seen, fresh_zero);
            }
        }
    }
}

/// The statics of the definitions `ours` takes whose bytes in the compile domain (domain 0) are no
/// longer their initial images, counting the writable blocks and data each points to: how many
/// statics, and every symbol whose bytes differ (`restore_initial` writes them back). A live test
/// session's rerun reads it (harness_live.rs `fresh_statics`). Domain 0's images already hold its
/// own addresses, so no word needs rebasing.
pub(crate) fn changed_statics(u: &Unit, ours: impl Fn(crate::program::DefId) -> bool) -> (usize, Vec<u32>) {
    let ids: Vec<u32> = u.syms.initial_data.lock().unwrap_or_else(|e| e.into_inner()).keys().copied().collect();
    let mut seen = HashSet::new();
    let mut syms = Vec::new();
    let mut statics = 0;
    for id in ids {
        if matches!(u.syms.kind(id), Some(SymKind::Static(d)) if ours(d)) && changed_in(u, id, &mut seen, &mut syms) {
            statics += 1;
        }
    }
    (statics, syms)
}

/// `changed_statics` of one symbol and the writable storage its image points to (a static it
/// names is its own entry): whether any of it differs.
fn changed_in(u: &Unit, sym: u32, seen: &mut HashSet<u32>, syms: &mut Vec<u32>) -> bool {
    if !seen.insert(sym) {
        return false;
    }
    let Some(own) = offset_of(u, Sym::new(sym)) else { return false };
    let Some((mut changed, words)) = scan_initial(u, sym, u.syms.dom0() + own, false, false) else { return false };
    if changed {
        syms.push(sym);
    }
    for (_, w) in words {
        let Some(t) = crate::syms::domain_target_at(u, w) else { continue };
        if !matches!(u.syms.kind(t.id), Some(SymKind::Static(_))) {
            changed |= changed_in(u, t.id, seen, syms);
        }
    }
    changed
}

/// Writes the initial images of `syms` (`changed_statics`) back into the compile domain. The
/// caller makes sure no thread runs in it.
pub(crate) fn restore_initial(u: &Unit, syms: &[u32]) {
    for &sym in syms {
        let (Some(own), Ok(bytes)) = (offset_of(u, Sym::new(sym)), initial_bytes(u, sym)) else { continue };
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), (u.syms.dom0() + own) as *mut u8, bytes.len()) };
    }
}

/// The threads the domain whose block is at `base` counts on besides the one whose OS id is
/// `but` (a live test session's harness): their names. One reserved and not started yet counts.
pub(crate) fn threads_besides(base: u64, but: u64) -> Vec<String> {
    domains().iter().find(|d| d.info.base == base)
        .map_or_else(Vec::new, |d| d.threads.iter().filter(|t| t.os_id != but).map(|t| t.name.clone()).collect())
}

/// Makes a new domain's block: reserved once (it never moves), holding the initial image of
/// every static laid out so far. Returns its base. For a unit the front end built: only one that runs
/// slabs has a thread-local layout, which more domains can run out of.
pub fn create(u: &Unit) -> u64 {
    create_block(u, None).expect("a unit without a thread-local layout")
}

/// An error: the run has no room for one more domain with thread-locals of its own.
fn create_block(u: &Unit, root: Option<u32>) -> Result<u64, String> {
    let crates = root.map(|k| domain_crates(&u.prog, k));
    // a wasm32 program's statics are in its window (web32.rs)
    let base = if crate::web32::on() { crate::web32::alloc(BLOCK_SIZE) } else { crate::os::mem::alloc_rw(BLOCK_SIZE) };
    // Anonymous writable objects have no defining crate. Code can address them
    // directly (e.g. rehomed constants), even without a path from a named static.
    let ids: Vec<u32> = u.syms.initial_data.lock().unwrap_or_else(|e| e.into_inner()).keys().copied()
        .filter(|&id| match (&crates, u.syms.kind_ref(id)) {
            (Some(ours), Some(SymKind::Static(d))) => ours.contains(&u.prog.def(d.skeleton()).krate),
            _ => true,
        }).collect();
    let mut seen = HashSet::new();
    // (alloc_rw's block is fresh zero pages; a wasm32 window's may be reused)
    let fresh_zero = !crate::web32::on();
    for id in ids {
        materialize_in(u, base, id, &mut seen, fresh_zero);
    }
    {
        let _kept = crate::zone_alloc::kept();
        // Before anything names the block.
        let layout = match &u.tls_layout {
            Some(own) => match own.also_for(base) {
                Some(layout) => Some(layout),
                None => { release(base); return Err("too many domains with thread-locals of their own".into()); }
            },
            None => None,
        };
        BLOCKS.lock().unwrap_or_else(|e| e.into_inner()).push((base, u.syms.dom0()));
        if let Some(layout) = layout { BLOCK_LAYOUTS.lock().unwrap_or_else(|e| e.into_inner()).push((base, layout)); }
    }
    // (a program's signal handler then finds room in the resource table from its first create)
    crate::domain_res::make_room();
    Ok(base)
}

/// Gives a domain's block back (every thread of the domain is gone).
pub fn destroy(base: u64) {
    unpublish(base);
    release(base);
}

/// Only blocks allocated by create_block belong to the domain. A linked
/// launch borrows its Unit's writable segment until the last thread exits.
fn unpublish(base: u64) -> bool {
    for sc in SCOPES.lock().unwrap_or_else(|e| e.into_inner()).iter() {
        let _ = sc.base.compare_exchange(base, 0, std::sync::atomic::Ordering::AcqRel, std::sync::atomic::Ordering::Relaxed);
    }
    forget_tls_keys(base);
    let mut blocks = BLOCKS.lock().unwrap_or_else(|e| e.into_inner());
    let Some(i) = blocks.iter().position(|&(b, _)| b == base) else { return false };
    blocks.swap_remove(i);
    BLOCK_LAYOUTS.lock().unwrap_or_else(|e| e.into_inner()).retain(|l| l.0 != base);
    true
}

fn release(base: u64) {
    // (a use of an ended run's statics faults, and no later run gets their address)
    #[cfg(all(test, unix))]
    if relax_base::test_points::on() && !crate::web32::on() { return crate::os::mem::guard_page(base, BLOCK_SIZE); }
    if crate::web32::on() { crate::web32::free(base, BLOCK_SIZE) } else { crate::os::mem::free(base, BLOCK_SIZE) }
}

/// Copies a newly captured image into this unit's live blocks. Another unit can have an
/// unrelated static at the same offset, including while a live edit runs its proc macros.
pub(crate) fn materialize(u: &Unit, sym: Sym) {
    let blocks = BLOCKS.lock().unwrap_or_else(|e| e.into_inner());
    for &(base, owner) in blocks.iter() {
        if owner == u.syms.dom0() {
            materialize_in(u, base, sym.id, &mut HashSet::new(), false);
        }
    }
}

/// The live blocks other than domain 0 (tests, inspect).
pub fn blocks() -> Vec<u64> {
    BLOCKS.lock().unwrap_or_else(|e| e.into_inner()).iter().map(|&(base, _)| base).collect()
}

// ---------------------------------------------------------------------------------------------
// Apps as domains: load an app's crate graph into the running unit, run its main in a domain.
// ---------------------------------------------------------------------------------------------

/// A domain's id (the host's session id when a host names it: `AppSpec::id`). 0 is the app
/// `makepad run` booted.
pub type DomainId = u32;

// HAL ids grow across launches. Index by a reusable live slot, never by
// truncating an id. Registration and removal happen under the domain lock.
static COMPILES: [DomainCompileState; 256] = [const { DomainCompileState::new() }; 256];
static RETIRED_COMPILES: AtomicU64 = AtomicU64::new(0);

#[repr(align(64))]
struct DomainCompileState {
    key: AtomicU64, // id + 1, zero for a free slot
    base: AtomicU64,
    // Low word active, high word total. One RMW at entry and one at exit.
    counts: AtomicU64,
    since_ns: AtomicU64,
    presented: AtomicBool,
}

impl DomainCompileState {
    const fn new() -> Self {
        Self {
            key: AtomicU64::new(0), base: AtomicU64::new(0), counts: AtomicU64::new(0),
            since_ns: AtomicU64::new(0), presented: AtomicBool::new(false),
        }
    }

    fn snapshot(&self) -> (u32, u64, u32) {
        let counts = self.counts.load(Ordering::Acquire);
        let active = counts as u32;
        let since = if active == 0 { 0 } else { self.since_ns.load(Ordering::Acquire) };
        (active, since, (counts >> 32) as u32)
    }

    fn begin(&self) -> CompileGuard<'_> {
        if self.counts.fetch_add((1 << 32) | 1, Ordering::AcqRel) as u32 == 0 {
            self.since_ns.store(crate::clock::wall_ns().max(1), Ordering::Release);
            if let Some(wake) = COMPILE_WAKE.get() { wake(); }
        }
        CompileGuard(self)
    }

    fn retire(&self) {
        self.base.store(0, Ordering::Release);
        self.key.store(0, Ordering::Release);
        let counts = self.counts.swap(0, Ordering::Relaxed);
        RETIRED_COMPILES.fetch_add(counts >> 32, Ordering::Relaxed);
        self.since_ns.store(0, Ordering::Relaxed);
        self.presented.store(false, Ordering::Relaxed);
    }
}

// Prefer the id's slot so the common watcher scan costs one lookup per
// running app. A collision uses another free slot for the full lifetime.
fn compile_slot(id: DomainId, key: u64) -> Option<&'static DomainCompileState> {
    let slot = &COMPILES[id as usize % COMPILES.len()];
    if slot.key.load(Ordering::Acquire) == key { return Some(slot); }
    COMPILES.iter().find(|s| s.key.load(Ordering::Acquire) == key)
}

fn bind_compiles(id: DomainId, base: u64) {
    let Some(slot) = compile_slot(id, 0) else {
        eprintln!("relax: all domain telemetry slots in use, skipping counters for domain {id}");
        return;
    };
    slot.key.store(u64::from(id) + 1, Ordering::Release);
    slot.base.store(base, Ordering::Release);
}

static COMPILE_WAKE: std::sync::OnceLock<fn()> = std::sync::OnceLock::new();

/// The host's call as a domain's demand compiles begin after none were active, on the thread
/// that waits for the compile: it must not block.
pub fn set_compile_wake(wake: fn()) { let _ = COMPILE_WAKE.set(wake); }

thread_local! {
    /// The domain whose stored code this loader thread links.
    static LINKING: std::cell::Cell<Option<DomainId>> = const { std::cell::Cell::new(None) };
}

/// Names the loader thread's link steps after domain `id` until dropped.
struct Linking;

impl Linking {
    fn new(id: DomainId) -> Self {
        LINKING.set(Some(id));
        Self
    }
}

impl Drop for Linking {
    fn drop(&mut self) { LINKING.set(None); }
}

/// The link on this thread reached `phase`. The host hears it when the link is a child's; a
/// stopped launch ends at the link's own cancel checks.
pub(crate) fn link_phase(phase: &str) {
    if let Some(id) = LINKING.get() { let _ = compile_phase(id, phase); }
}

thread_local! {
    static LAST_COMPILES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn current_compiles() -> Option<&'static DomainCompileState> {
    let base = crate::jit::cached_domain_base();
    if base == 0 { return None; }
    // A native callback can temporarily change the base. Recheck it even
    // when the previous compile on this thread found a live domain.
    let last = LAST_COMPILES.get();
    if COMPILES[last].base.load(Ordering::Acquire) == base { return Some(&COMPILES[last]); }
    let i = COMPILES.iter().position(|s| s.base.load(Ordering::Acquire) == base)?;
    LAST_COMPILES.set(i);
    Some(&COMPILES[i])
}

pub(crate) fn foreground_domain() -> bool {
    // Admission must not depend on availability of a telemetry slot.
    crate::jit::cached_domain_base() != 0
}

pub(crate) struct CompileGuard<'a>(&'a DomainCompileState);

pub(crate) fn begin_compile() -> Option<CompileGuard<'static>> {
    current_compiles().map(DomainCompileState::begin)
}

impl Drop for CompileGuard<'_> {
    fn drop(&mut self) {
        let since = self.0.since_ns.load(Ordering::Acquire);
        if self.0.counts.fetch_sub(1, Ordering::AcqRel) as u32 == 1 {
            // A new first entrant may already have published its timestamp.
            let _ = self.0.since_ns.compare_exchange(since, 0, Ordering::Release, Ordering::Relaxed);
        }
    }
}

/// Active foreground compiles, start of the continuous interval (jit::wall_ns,
/// zero when idle), and total demand compiles of this incarnation.
pub fn compile_state(id: DomainId) -> (u32, u64, u32) {
    let key = u64::from(id) + 1;
    if let Some(slot) = compile_slot(id, key) {
        let snapshot = slot.snapshot();
        if slot.key.load(Ordering::Acquire) == key { return snapshot; }
    }
    (0, 0, 0)
}

/// Whether launch progress can still be shown for this domain.
pub fn awaiting_first_present(id: DomainId) -> bool {
    compile_slot(id, u64::from(id) + 1)
        .is_some_and(|s| !s.presented.load(Ordering::Relaxed))
}

/// Whether this domain's functions all come linked from the pool, and none is compiled.
pub fn links_from_pool(id: DomainId) -> bool {
    domains().iter().any(|d| d.info.id == id && d.owned.as_ref().is_some_and(|o| o.unit.pooled_child()))
}

/// Edges of a continuous demand stall. A short gap between samples can
/// start a fresh interval without an idle sample in between.
#[derive(Clone, Copy, Default)]
pub struct CompileStall {
    busy: bool,
}

impl CompileStall {
    pub fn busy(&self) -> bool { self.busy }

    pub fn update(&mut self, now_ns: u64, active: u32, since_ns: u64) -> Option<bool> {
        let busy = active != 0 && since_ns != 0 && now_ns.saturating_sub(since_ns) >= 200_000_000;
        if self.busy == busy { return None; }
        self.busy = busy;
        Some(busy)
    }
}

/// Active count, longest-waiting domain, its elapsed milliseconds and total
/// foreground compiles since boot (including domains that have exited).
pub fn fg_compile_snapshot() -> (u32, DomainId, u64, u64) {
    let mut total = RETIRED_COMPILES.load(Ordering::Relaxed);
    let (mut active, mut domain, mut oldest) = (0, 0, u64::MAX);
    for slot in &COMPILES {
        let key = slot.key.load(Ordering::Acquire);
        if key == 0 { continue; }
        let (n, since, count) = slot.snapshot();
        if slot.key.load(Ordering::Acquire) != key { continue; }
        total += u64::from(count);
        active += n;
        if since != 0 && since < oldest {
            oldest = since;
            domain = (key - 1) as u32;
        }
    }
    (active, domain, crate::clock::wall_ns().saturating_sub(oldest) / 1_000_000, total)
}

/// Where a domain is.
#[derive(Clone, Debug, PartialEq)]
pub enum DomainState {
    /// loading: the phase it is in
    Compiling(String),
    Running,
    /// main panicked (or faulted): the message
    Crashed(String),
    /// main returned (the exit code of `fn main() -> ExitCode`)
    Exited(i32),
    /// `stop` marked it
    Stopped,
}

/// Runs a closure on the calling thread, with whatever the host sets up around it (its
/// capabilities, the launch a HAL session is opened with): the host's hook around the app's `main`.
pub type Around = std::sync::Arc<dyn Fn(&mut dyn FnMut()) + Send + Sync>;

/// One harness per domain. The resolver selects the root and its dev-dependencies.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TestTarget { Lib, Bin(String), Integration(String) }

impl TestTarget {
    fn select(&self, flags: &mut Vec<String>) -> Result<String, String> {
        // The resolver takes the profile separately from the target flags.
        // A resident can load different profiles in the same process.
        let mut profile = None;
        let mut args = std::mem::take(flags).into_iter();
        while let Some(flag) = args.next() {
            let name = if flag == "--profile" { args.next().unwrap_or_default() }
                else if let Some(name) = flag.strip_prefix("--profile=") { name.to_string() }
                else { flags.push(flag); continue };
            if name.is_empty() || name.starts_with('-') { return Err("--profile needs a value".into()); }
            if profile.replace(name).is_some() { return Err("duplicate test profile".into()); }
        }
        match self {
            Self::Lib => {
                if !flags.iter().any(|a| a == "--lib") { flags.push("--lib".into()); }
            }
            // Without --bins the resolver selects an ordinary executable.
            Self::Bin(name) => flags.extend(["--bins".into(), "--bin".into(), name.clone()]),
            Self::Integration(name) => flags.extend(["--test".into(), name.clone()]),
        }
        Ok(profile.unwrap_or_else(|| "test".into()))
    }

    fn accepts(&self, root: &crate::crates::CrateUnit) -> bool {
        root.harness && root.bin == !matches!(self, Self::Lib)
    }
}

/// The app to start as a domain.
#[derive(Clone, Default)]
pub struct AppSpec {
    /// the cargo package (as `makepad run <package>`)
    pub package: String,
    /// cargo flags (features, ...) as `makepad run <package> <flags>`
    pub cargo_flags: Vec<String>,
    pub test: Option<TestTarget>,
    /// The triggering live save's group and workspace paths on a test rerun.
    pub test_edit: Option<(u64, Vec<String>)>,
    pub units_json: String,
    /// the app's arguments
    pub args: Vec<String>,
    /// A boot invocation's exact argv, including argv[0] and non-UTF8 arguments.
    pub argv: Option<Vec<Vec<u8>>>,
    /// the domain this one is embedded in
    pub parent: Option<DomainId>,
    /// the id the host allocated (its session id); None: the next free one
    pub id: Option<DomainId>,
    /// the host's hook around the app's whole run, on the domain's thread (host-native code,
    /// never JIT code; nothing app-specific)
    pub around: Option<Around>,
    /// A host worker loading an app alongside an interactive main program.
    pub background_load: bool,
}

/// One domain, as `list` / `state` report it.
#[derive(Clone, Debug)]
pub struct DomainInfo {
    pub id: DomainId,
    pub package: String,
    pub parent: Option<DomainId>,
    pub state: DomainState,
    /// the base of its static block
    pub base: u64,
    /// crates of its package graph / shared with the unit already / loaded for it
    pub crates: usize,
    pub reused: usize,
    pub loaded: usize,
    /// the crates loaded for it
    pub new_crates: Vec<String>,
    /// ms from the call of `start` to main being called, split: package graph + build scripts,
    /// loading the new crates, the rest (find main, block, thread)
    pub resolve_ms: f64,
    pub load_ms: f64,
    pub spawn_ms: f64,
    /// ms from `start` to the domain's first frame (None: not yet)
    pub first_frame_ms: Option<f64>,
    pub threads: usize,
    pub thread_tids: Vec<u64>,
    pub thread_names: Vec<String>,
    /// ms elapsed since this domain was created
    pub started_elapsed_ms: u64,
    pub arena_in_use: usize,
    pub arena_committed: usize,
    /// bytes touched in small chunks / in live slots / in large blocks (the arena's detail)
    pub arena_detail: (usize, usize, usize),
    /// address space the heap's regions reserved (a full region makes the heap reserve another)
    pub arena_reserved: usize,
    pub static_committed: u64,
}

/// A thread a domain counts on.
struct DomainThread {
    token: u64,
    name: String,
    os_id: u64,
    /// what `os::thread::kick` takes; 0 until the thread entered
    handle: u64,
    /// `os::thread::waiting_cell`, once it entered
    waiting: usize,
    /// no thread of the app: the host keeps the block (`Domain::hold`)
    hold: bool,
}

impl DomainThread {
    fn new(token: u64, name: String, os_id: u64, handle: u64) -> DomainThread {
        // (a handle here: made on the thread itself)
        DomainThread { token, name, os_id, handle, waiting: if handle != 0 { crate::os::thread::waiting_cell() } else { 0 }, hold: false }
    }
}

/// The heap and its owner leases keep this context alive. The unit can be retired while native
/// callers still hold blocks, so keep the end flag independently of the unit.
pub(crate) struct ProgramAllocatorCtx {
    alloc: unsafe extern "C" fn(usize, usize, bool) -> *mut u8,
    dealloc: unsafe extern "C" fn(*mut u8, usize, usize),
    path: String,
    heap: std::sync::atomic::AtomicPtr<crate::zone_alloc::domain::Heap>,
    scope: std::sync::atomic::AtomicU64,
    code_ended: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl ProgramAllocatorCtx {
    pub(crate) fn entries(u: &Unit) -> Result<Option<(crate::program::DefId, [crate::program::DefId; 2])>, String> {
        let Some(allocator) = u.global_allocator_static() else { return Ok(None) };
        if u.global_allocator().is_none() {
            return Err(format!("cannot resolve global allocator {}", u.prog.def_path(allocator)));
        }
        let entry = |name| {
            u.core_path(&["heap", name])
                .ok_or_else(|| format!("cannot make {name} entry for global allocator {}", u.prog.def_path(allocator)))
        };
        Ok(Some((allocator, [entry("__relax_program_alloc")?, entry("__relax_program_dealloc")?])))
    }

    fn resolve(u: &Unit) -> Result<Option<std::sync::Arc<Self>>, String> {
        let Some((allocator, defs)) = Self::entries(u)? else { return Ok(None) };
        let entries = defs.map(|d| u.entry(u.fn_id(crate::jit::FnKey::Inst(d, Vec::new()))) as usize);
        // SAFETY: entries() resolves the two core shims in ABI order.
        unsafe { Self::from_entries(u, entries, || u.prog.def_path(allocator)) }
    }

    /// The pair must be this unit's sealed core allocation and deallocation entries, in order.
    unsafe fn from_pool(u: &Unit, entries: Option<[usize; 2]>) -> Result<Option<std::sync::Arc<Self>>, String> {
        let Some(entries) = entries else { return Ok(None) };
        if !u.routes_allocator { return Err("unrouted pool allocator".into()); }
        // SAFETY: the desktop seal binds both compulsory roots to the core shim ABIs.
        unsafe { Self::from_entries(u, entries, || "<pooled>".into()) }
    }

    unsafe fn from_entries(u: &Unit, [alloc, dealloc]: [usize; 2], path: impl FnOnce() -> String) -> Result<Option<std::sync::Arc<Self>>, String> {
        if alloc == 0 || dealloc == 0 { return Err(format!("missing entries for global allocator {}", path())); }
        // SAFETY: both callers supply permanent extern "C" entries matching these signatures.
        Ok(Some(crate::zone_alloc::kept_with(|| unsafe {
            std::sync::Arc::new(Self {
                alloc: std::mem::transmute(alloc),
                dealloc: std::mem::transmute(dealloc),
                path: path(),
                heap: std::sync::atomic::AtomicPtr::new(std::ptr::null_mut()),
                scope: std::sync::atomic::AtomicU64::new(0),
                code_ended: u.code_ended.clone(),
            })
        })))
    }

    /// Both native trampolines dispatch without locking or allocating on a thread already
    /// in the block's domain. A cross-domain call switches arenas, taking their chunk locks
    /// briefly as a cross-domain free does. The recovery point lets the native op return even
    /// when the run ends inside the allocator.
    fn call<F: FnOnce()>(&self, f: F) -> bool {
        use std::sync::atomic::Ordering::Acquire;
        if self.code_ended.load(Acquire) { return false; }
        unsafe extern "C" fn thunk<F: FnOnce()>(data: *mut u8) {
            if let Some(f) = unsafe { &mut *data.cast::<Option<F>>() }.take() { f(); }
        }
        let mut call = Some(f);
        crate::jit::app_call_scoped(Some(self.scope.load(Acquire)), thunk::<F>, std::ptr::from_mut(&mut call).cast())
    }

    fn checked_alloc(&self, size: usize, align: usize, zeroed: bool, result: impl FnOnce(*mut u8, bool)) -> bool {
        self.call(|| unsafe {
            let p = (self.alloc)(size, align, zeroed);
            let valid = p.is_null() || crate::zone_alloc::domain::heap_owns(self.heap.load(std::sync::atomic::Ordering::Relaxed), p);
            result(p, valid);
        })
    }

    unsafe extern "C" fn alloc(ctx: usize, size: usize, align: usize, zeroed: bool, out: *mut *mut u8) -> bool {
        let ctx = unsafe { &*(ctx as *const Self) };
        ctx.checked_alloc(size, align, zeroed, |p, valid| {
            if !valid {
                unsafe { Self::outside(std::ptr::from_ref(ctx) as usize, p, size, align) };
            }
            unsafe { out.write(p) };
        })
    }

    unsafe extern "C" fn outside(ctx: usize, p: *mut u8, size: usize, align: usize) -> ! {
        let ctx = unsafe { &*(ctx as *const Self) };
        use std::io::Write;
        let _ = writeln!(std::io::stderr(), "relax: the program's #[global_allocator] `{}` returned {:#x} ({size} bytes, align {align}), outside the memory its domain owns (its heap, its statics and its tracked mappings): under `makepad run` an allocator must sit on `System`, a static, or tracked anonymous mappings; the process ends", ctx.path, p as usize);
        crate::os::fault::die_by(6)
    }

    unsafe extern "C" fn dealloc(ctx: usize, p: *mut u8, size: usize, align: usize) -> bool {
        let ctx = unsafe { &*(ctx as *const Self) };
        ctx.call(|| unsafe { (ctx.dealloc)(p, size, align) })
    }

    // A probe can expose an untracked source such as native C code, sbrk, a raw syscall,
    // or a file-backed mapping. Every later routed allocation still checks its own block.
    fn probe(&self) -> Result<Option<String>, String> {
        let interrupted = || format!("global allocator `{}` probe interrupted", self.path);
        for (size, align) in [(16, 8), (4096, 8), (4096, 4096), (256 << 10, 8), (4 << 20, 8)] {
            let mut block = std::ptr::null_mut();
            let mut owned = false;
            if !self.checked_alloc(size, align, false, |p, valid| { block = p; owned = valid; }) {
                return Err(interrupted());
            }
            if block.is_null() { continue; }
            // The allocator that made this probe block can free it directly, including on refusal.
            let freed = unsafe { Self::dealloc(std::ptr::from_ref(self) as usize, block, size, align) };
            if !freed { return Err(interrupted()); }
            if !owned {
                return Ok(Some(format!("relax: the program's #[global_allocator] `{}` returned {:#x} for a {size}-byte probe, outside the memory its domain owns (its heap, its statics and its tracked mappings) -- an untracked allocator (such as C code, sbrk, or a raw syscall): allocator routing is off for this domain, so provided crates' run ops use the domain's heap and any buffer freed or resized across the program/loader boundary may corrupt memory or abort", self.path, block as usize)));
            }
        }
        Ok(None)
    }
}

/// Field drop order unregisters the heap and drains owner leases before freeing their context,
/// including if a provided crate unwinds from its teardown hook.
struct ProgramHeap {
    heap: Box<crate::zone_alloc::domain::DomainHeap>,
    allocator: Option<std::sync::Arc<ProgramAllocatorCtx>>,
}

impl ProgramHeap {
    fn new(base: u64, allocator: Option<std::sync::Arc<ProgramAllocatorCtx>>) -> Option<Self> {
        use crate::zone_alloc::domain::{raw, DomainHeap, ProgramAllocator};
        let program = allocator.as_deref().map(|ctx| ProgramAllocator {
            ctx: std::ptr::from_ref(ctx) as usize,
            alloc: ProgramAllocatorCtx::alloc,
            dealloc: ProgramAllocatorCtx::dealloc,
            outside: ProgramAllocatorCtx::outside,
        });
        let heap = crate::zone_alloc::kept_with(|| unsafe { DomainHeap::new(program, (base as usize, BLOCK_SIZE)) })?;
        if let Some(ctx) = &allocator {
            ctx.heap.store(heap.as_ptr().cast_mut(), std::sync::atomic::Ordering::Relaxed);
            ctx.scope.store(scope_record(base, raw(&*heap)), std::sync::atomic::Ordering::Release);
        }
        Some(Self { heap, allocator })
    }

    fn install(self, loading: &Loading, base: u64, probe: bool) -> Result<DomainId, Vec<String>> {
        let allocator = self.allocator.as_ref().filter(|_| probe).cloned();
        {
            let mut ds = domains();
            let d = ds.iter_mut().find(|d| d.info.id == loading.0).expect("loading domain");
            d.info.base = base;
            d.heap = Some(self);
            bind_compiles(loading.0, base);
        }
        // Loading keeps the registered heap alive. A lazy probe entry can compile or call
        // native code, so run it outside the domain lock and the compiler owner request.
        if let Some(allocator) = allocator {
            match allocator.probe() {
                Err(error) => return fail(loading.0, vec![error]),
                // Tracked anonymous mappings pass the probe. Only an untracked source
                // takes this fallback, including allocations made inside native C bundles.
                Ok(Some(line)) => {
                    eprintln!("{line}");
                    let ds = domains();
                    if let Some(heap) = ds.iter().find(|d| d.info.id == loading.0).and_then(|d| d.heap.as_ref()) {
                        heap.stop_routing();
                    }
                }
                Ok(None) => {}
            }
        }
        Ok(loading.0)
    }
}

impl std::ops::Deref for ProgramHeap {
    type Target = crate::zone_alloc::domain::DomainHeap;
    fn deref(&self) -> &Self::Target { &self.heap }
}

impl Drop for ProgramHeap {
    fn drop(&mut self) {
        if self.heap.retains_statics_on_drop() {
            // A plain fork child keeps the heap registered, including its allocator entries.
            std::mem::forget(self.allocator.take());
        }
    }
}

struct DomainArgv {
    _bufs: Vec<Box<[u8]>>,
    ptrs: Box<[usize]>,
}

impl DomainArgv {
    fn new(args: &[Vec<u8>]) -> Self {
        let mut bufs = Vec::with_capacity(args.len());
        let mut ptrs = Vec::with_capacity(args.len() + 1);
        for a in args {
            let mut b = a.clone();
            b.push(0);
            let b = b.into_boxed_slice();
            ptrs.push(b.as_ptr() as usize);
            bufs.push(b);
        }
        ptrs.push(0);
        Self { _bufs: bufs, ptrs: ptrs.into_boxed_slice() }
    }

    fn raw(&self) -> (usize, usize) {
        (self.ptrs.len() - 1, self.ptrs.as_ptr() as usize)
    }
}

/// Resident apps retain their last result. A lease keeps it until the last
/// host handle and the last compiler registration have both gone away.
#[derive(Clone, Copy, PartialEq, Eq)]
enum History { Resident, Lease, Released }

struct Domain {
    info: DomainInfo,
    history: History,
    started: std::time::Instant,
    /// the app's argv (argv[0] first); empty: the process's (domain 0)
    args: Vec<Vec<u8>>,
    /// C-layout (argc, argv) backed by this domain's lifetime; freed on teardown after threads exit.
    c_argv: Option<DomainArgv>,
    /// the domain's main thread has completed its program TLS destructors
    thread_done: bool,
    /// the main's thread token (its row in `threads`; 0: none started)
    main: u64,
    /// the main is parked at a stale fault:
    /// it leaves only at its run's end, so a stop does not wait for it to return
    main_held: bool,
    compiling: bool,
    reclaiming: bool,
    cancel: bool,
    /// the host has another run take over (`begin_replace`)
    replaced: bool,
    /// the threads that still held the domain when a relaunch could not reuse it were reported
    /// (report_retained: once)
    reported: bool,
    /// The run this domain belongs to (0: not started on one yet).
    unit: usize,
    /// Sealed children and leased programs each own a private dispatch namespace.
    owned: Option<OwnedUnit>,
    /// The app's own unit, for a host that launches it again while this process goes on.
    app: Option<std::sync::Arc<AppUnit>>,
    /// A pooled child's startup cohort and background tail, or the host's work beside its app.
    tail: Option<ChildTail>,
    threads: Vec<DomainThread>,
    heap: Option<ProgramHeap>,
}

impl Domain {
    /// Keeps the block, the heap and the code until `thread_finished` gets the token back.
    fn hold(&mut self, name: &str) -> Hold {
        let token = NEXT_THREAD.fetch_add(1, Ordering::Relaxed);
        self.threads.push(DomainThread { hold: true, ..DomainThread::new(token, name.into(), 0, 0) });
        Hold { base: self.info.base, token }
    }
}

/// Keeps what an app runs on (its code, its heap, its block) mapped until it drops.
pub struct Hold { base: u64, token: u64 }

impl Drop for Hold {
    fn drop(&mut self) { thread_finished(self.base, self.token); }
}

/// For a host that closes what calls into app `id`: a call under way may finish while it holds this,
/// also when the app is ended meanwhile (`end_app` takes the code away and waits). None: it has ended.
pub fn hold(id: DomainId, why: &str) -> Option<Hold> {
    let _kept = crate::zone_alloc::kept();
    let mut ds = domains();
    let d = ds.iter_mut().find(|d| d.info.id == id && id != 0 && d.info.base != 0)?;
    Some(d.hold(why))
}

/// A pooled child's work beside its `main` and after its first frame
/// (`jit::pool_demand::ChildSettle`) on a thread of its own. Teardown stops it under the registry lock and joins it outside that lock, before the
/// child's memory and unit go.
struct ChildTail {
    stop: std::sync::Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    /// What a pooled child's tail linked, counted until the child goes.
    _code: Option<std::sync::Arc<jit::pool_demand::TailCode>>,
}

impl ChildTail {
    /// Links the startup cohort child `id`, running `app`, kept last time, as work a person waits
    /// for, on the cores its foreground leaves. Then it keeps this launch's, before the tail links
    /// a body the startup has not called yet: once at `CHILD_FIRST_SAVE`, for a child closed soon,
    /// and once the child settles or its startup is over. A child that settled first keeps what it
    /// called until `CHILD_STARTUP` too: its first page or view. What it calls later, for the pages
    /// or views opened then, it keeps apart, each time its links go quiet.
    fn spawn(id: DomainId, app: String, up: *mut Unit, mut settle: jit::pool_demand::ChildSettle) -> Option<Self> {
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let up = up as usize;
        let code = Some(settle.code());
        let thread = std::thread::Builder::new().name(format!("domain-{id}-pool-tail")).spawn(move || {
            let _kept = crate::zone_alloc::kept();
            {
                let _job = crate::pool::CurrentJob::new(makepad_cpu_budget::VISIBLE, "pool child startup");
                // SAFETY: teardown stops and joins this thread before the child's unit goes.
                unsafe { settle.stream(up as *mut Unit, &*flag) };
            }
            let save = |settle: &jit::pool_demand::ChildSettle, last| {
                let _job = crate::pool::CurrentJob::new(makepad_cpu_budget::BACKGROUND, "pool child cohort");
                // SAFETY: teardown stops and joins this thread before the child's unit goes.
                unsafe { settle.save(up as *mut Unit, &app, last, &*flag) };
            };
            // Nothing the first frame waits for: its cores and the store are the child's till then.
            if child_settled(id, &flag, CHILD_FIRST_SAVE, || settle.resume_tails()).is_none() || !child_shown(id, &flag, CHILD_FIRST_SAVE) { return; }
            save(&settle, false);
            let Some(quiet) = child_settled(id, &flag, CHILD_STARTUP, || ()) else { return };
            save(&settle, !quiet);
            {
                let _job = crate::pool::CurrentJob::new(makepad_cpu_budget::BACKGROUND, "pool child tail");
                settle.launched(&Yielding { id, stop: &flag });
                // SAFETY: as above.
                unsafe { settle.run(up as *mut Unit, &*flag) };
            }
            if quiet && child_shown(id, &flag, CHILD_STARTUP) { save(&settle, true); }
            let mut kept = 0;
            while settle.wait_for_calls(kept, &flag) {
                // One save for a page or view, not one for each of its parts.
                loop {
                    kept = settle.calls();
                    if !child_waited(id, &flag, CHILD_QUIET) { return; }
                    if settle.calls() == kept { break; }
                }
                let _job = crate::pool::CurrentJob::new(makepad_cpu_budget::BACKGROUND, "pool child cohort");
                // SAFETY: as above.
                unsafe { settle.save_calls(up as *mut Unit, &app, &*flag) };
            }
        });
        match thread {
            Ok(thread) => Some(Self { stop, thread: Some(thread), _code: code }),
            Err(e) => {
                eprintln!("relax: pooled child domain {id} links on demand only, no tail thread: {e}");
                None
            }
        }
    }
}

/// How long after its launch an app without a frame still counts as launching: one that shows none
/// holds up the others' tails no longer.
const LAUNCH_LATEST: std::time::Duration = jit::pool_demand::LAUNCH_QUIET.saturating_mul(4);

/// Whether a person may still wait for `d`: it presented no frame yet, or launched just now.
fn launching(d: &Domain) -> bool {
    let limit = if d.info.first_frame_ms.is_none() { LAUNCH_LATEST } else { jit::pool_demand::LAUNCH_QUIET };
    d.compiling || d.started.elapsed() < limit && !child_ended(d)
}

/// Stops with child `id`'s tail. Each time it is asked it first lets pass what a person may wait
/// for: the child's demand links, a program's request of the owner and the launch of an app.
struct Yielding<'a> {
    id: DomainId,
    stop: &'a AtomicBool,
}

impl Yielding<'_> {
    fn should_yield(&self) -> bool {
        compile_state(self.id).0 != 0 || crate::owner::main_waiting() || crate::owner::program_waiting()
            || jit::pool_demand::background_prelink_paused() || domains().iter().any(launching)
    }
}

impl relax_pool_wire::Cancel for Yielding<'_> {
    fn cancelled(&self) -> bool {
        while !self.stop.load(Ordering::Acquire) && self.should_yield() {
            jit::job_sleep(std::time::Duration::from_millis(5));
        }
        self.stop.load(Ordering::Acquire)
    }
}

impl Drop for ChildTail {
    /// Never under the registry lock: the tail waits on it.
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        CHANGED.notify_all();
        if let Some(thread) = self.thread.take() {
            // It may sleep until the child's next call (`ChildSettle::wait_for_calls`).
            thread.thread().unpark();
            let _ = thread.join();
        }
    }
}

/// How long a pooled child's demand links stay quiet before it counts as settled, and the
/// longest it waits for that after its first frame (the tail yields to demand either way).
const CHILD_QUIET: std::time::Duration = std::time::Duration::from_millis(if cfg!(test) { 20 } else { 1000 });
const CHILD_SETTLE_LATEST: std::time::Duration = std::time::Duration::from_secs(10);

/// How long after its first frame a pooled child keeps its startup demand for the first time, and
/// when its startup counts as over: what it calls by then links ahead in its next launch, and a
/// child still busy then has its tail link all the same.
const CHILD_FIRST_SAVE: std::time::Duration = std::time::Duration::from_millis(if cfg!(test) { 40 } else { 2000 });
const CHILD_STARTUP: std::time::Duration = std::time::Duration::from_millis(if cfg!(test) { 200 } else { 15_000 });

/// Whether child `d` ended, or is about to.
fn child_ended(d: &Domain) -> bool {
    d.cancel || d.reclaiming || d.thread_done || !d.compiling && d.threads.is_empty()
        || matches!(d.info.state, DomainState::Crashed(_) | DomainState::Exited(_) | DomainState::Stopped)
}

/// How long ago child `d` presented its first frame, None before it.
fn since_first_frame(d: &Domain) -> Option<std::time::Duration> {
    d.info.first_frame_ms.map(|ms| d.started.elapsed().saturating_sub(std::time::Duration::from_secs_f64(ms / 1e3)))
}

/// Waits until `time` after the first frame of child `id`: false when it ends or is stopped first.
fn child_shown(id: DomainId, stop: &AtomicBool, time: std::time::Duration) -> bool {
    let mut ds = domains();
    loop {
        if stop.load(Ordering::Acquire) || crate::run_threads::ending() { return false; }
        let Some(d) = ds.iter().find(|d| d.info.id == id).filter(|d| !child_ended(d)) else { return false };
        let left = since_first_frame(d).map(|since| time.saturating_sub(since));
        ds = match left {
            Some(left) if left.is_zero() => return true,
            Some(left) => ds.wait_timeout(left),
            None => ds.wait(),
        };
    }
}

/// Waits for `time`: false when child `id` ends or is stopped first.
fn child_waited(id: DomainId, stop: &AtomicBool, time: std::time::Duration) -> bool {
    let end = std::time::Instant::now() + time;
    let mut ds = domains();
    loop {
        if stop.load(Ordering::Acquire) || crate::run_threads::ending() { return false; }
        if !ds.iter().any(|d| d.info.id == id && !child_ended(d)) { return false; }
        let left = end.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() { return true; }
        ds = ds.wait_timeout(left);
    }
}

/// Waits until child `id` presented its first frame and its demand links (`compile_state`)
/// went quiet (true), or `latest` after that frame if they do not (false): None when it ends or its
/// tail is stopped first. `late` runs once if it has shown no frame by `CHILD_SETTLE_LATEST`:
/// other apps wait no longer for one that may never.
fn child_settled(id: DomainId, stop: &AtomicBool, latest: std::time::Duration, late: impl FnOnce()) -> Option<bool> {
    let mut ds = domains();
    let mut late = Some(late);
    let mut quiet: Option<(u32, std::time::Instant)> = None;
    loop {
        if stop.load(Ordering::Acquire) || crate::run_threads::ending() { return None; }
        let d = ds.iter().find(|d| d.info.id == id).filter(|d| !child_ended(d))?;
        let Some(presented) = since_first_frame(d) else {
            let left = CHILD_SETTLE_LATEST.saturating_sub(d.started.elapsed());
            if left.is_zero() {
                if let Some(late) = late.take() { late(); }
            }
            ds = if late.is_some() { ds.wait_timeout(left) } else { ds.wait() };
            continue;
        };
        let (active, _, total) = compile_state(id);
        let now = std::time::Instant::now();
        match quiet {
            Some((seen, since)) if seen == total && active == 0 => {
                if now - since >= CHILD_QUIET { return Some(true); }
            }
            _ => quiet = Some((total, now)),
        }
        if presented >= latest { return Some(false); }
        ds = ds.wait_timeout(CHILD_QUIET / 4);
    }
}

/// A private unit belongs to the loader until publication, then to the
/// domain's thread registrations. A failed check never publishes one.
struct OwnedUnit {
    unit: Box<Unit>,
    lease: Option<LeaseState>,
}

#[derive(Default)]
struct LeaseState {
    /// A non-owner thread is waiting to reclaim this incarnation.
    exit_waiter: bool,
    settling: bool,
    workspace: String,
    engine: std::sync::Arc<crate::inspect::engine_req::History>,
    registry: Option<std::sync::Arc<crate::macro_reg::Reg>>,
    lease_id: Option<String>,
    #[cfg(unix)]
    env: lease_env::Env,
    wake: usize,
    revision: u64,
    changes: std::collections::BTreeMap<String, u64>,
}

impl LeaseState {
    fn land(&mut self, paths: &[String]) {
        self.revision += 1;
        for path in paths { self.changes.insert(path.clone(), self.revision); }
    }

    // std::relax::patched's wire format. A lease gets whole paths from the
    // source sink, so invalidate derived values conservatively on code edits.
    fn since(&self, since: u64) -> String {
        if since >= self.revision { return format!("{} -\n", self.revision); }
        let paths = self.changes.iter().filter(|(_, n)| **n > since).map(|(p, _)| p);
        let code = paths.clone().any(|p| p.ends_with(".rs"));
        let mut record = format!("{} {}\n", self.revision, if code { "vlid" } else { "-" });
        for path in paths {
            if !path.ends_with(".rs") { record.push('\u{1e}'); }
            record.push_str(path);
            record.push('\n');
        }
        record
    }
}

impl Drop for OwnedUnit {
    fn drop(&mut self) {
        // SAFETY: the loader is finished and any registered threads have
        // drained. Retirement removes its queued slot IDs before Unit::drop.
        unsafe { jit::retire_unit(self.unit.as_mut()); }
    }
}

/// The unit of an app that its host links and starts any number of times in one process
/// (`run::start_linked_app`). It goes when the app's domain has ended and nobody holds it.
pub struct AppUnit {
    up: *mut Unit,
    /// Threads of the host use it for the rest of the process.
    resident: bool,
}

// SAFETY: a `Unit` is reached from every thread, under its owner's rules; this is its allocation.
unsafe impl Send for AppUnit {}
unsafe impl Sync for AppUnit {}

impl AppUnit {
    /// A unit fresh from a pool link. It does not count calls for a second build: the process has
    /// one unit that does.
    pub fn new(mut unit: Box<Unit>) -> std::sync::Arc<Self> {
        unit.tier1 = None;
        let _kept = crate::zone_alloc::kept();
        std::sync::Arc::new(Self { up: Box::into_raw(unit), resident: false })
    }

    /// A unit the host keeps.
    ///
    /// # Safety
    /// `up` stays alive for the rest of the process.
    pub unsafe fn resident(up: *mut Unit) -> std::sync::Arc<Self> {
        let _kept = crate::zone_alloc::kept();
        std::sync::Arc::new(Self { up, resident: true })
    }

    pub fn up(&self) -> *mut Unit { self.up }
}

impl Drop for AppUnit {
    fn drop(&mut self) {
        if self.resident { return; }
        // SAFETY: `new` made it of a box, and its last holder is gone: the domain lets go only
        // after its threads left.
        unsafe {
            let front = (*self.up).hydrate.is_ready();
            jit::retire_unit(self.up);
            drop(Box::from_raw(self.up));
            if front { jit::release_front_memory(); }
        }
    }
}

/// Domain `id` runs in `unit`, which stays until the domain's threads have left.
pub(crate) fn hold_unit(id: DomainId, unit: &std::sync::Arc<AppUnit>) {
    if let Some(d) = domains().iter_mut().find(|d| d.info.id == id) { d.app = Some(unit.clone()); }
}

/// Runs `task` on a thread of its own beside app `id`. The app's memory and unit stay until it
/// returns, which it does soon after its flag is set.
pub fn run_beside(id: DomainId, name: &str, task: impl FnOnce(&AtomicBool) + Send + 'static) -> Result<(), String> {
    let stop = std::sync::Arc::new(AtomicBool::new(false));
    let flag = stop.clone();
    let mut ds = domains();
    let d = ds.iter_mut().find(|d| d.info.id == id && d.info.base != 0 && !d.reclaiming && d.tail.is_none()).ok_or("the app has ended")?;
    let thread = std::thread::Builder::new().name(name.into()).stack_size(8 << 20).spawn(move || task(&flag)).map_err(|e| e.to_string())?;
    d.tail = Some(ChildTail { stop, thread: Some(thread), _code: None });
    Ok(())
}

/// The C-layout `(argc, argv)` of the domain whose block is at `base` (`None`: process's own).
pub(crate) fn c_args_of(base: u64) -> Option<(usize, usize)> {
    let mut ds = domains();
    let d = ds.iter_mut().find(|d| d.info.base == base && !d.args.is_empty())?;
    let argv = d.c_argv.get_or_insert_with(|| DomainArgv::new(&d.args));
    Some(argv.raw())
}

static DOMAINS: Mutex<Vec<Domain>> = Mutex::new(Vec::new());
static CHANGED: relax_session::sync::Condvar = relax_session::sync::Condvar::new();
type Observer = std::sync::Arc<dyn Fn(DomainId, &DomainState) + Send + Sync>;
static OBSERVER: Mutex<Option<Observer>> = Mutex::new(None);

/// The registry lock, held in the kept phase: the registry is process state, so whatever a
/// mutator allocates while holding it (records, names, strings) lands in the kept heap (the
/// program's), whichever phase the calling thread is in. Values built before the lock is taken are copied in with
/// `kept_clone`.
struct Registry {
    guard: relax_session::sync::MutexGuard<'static, Vec<Domain>>,
    _kept: crate::zone_alloc::PhaseGuard,
}
impl std::ops::Deref for Registry {
    type Target = Vec<Domain>;
    fn deref(&self) -> &Vec<Domain> { &self.guard }
}
impl std::ops::DerefMut for Registry {
    fn deref_mut(&mut self) -> &mut Vec<Domain> { &mut self.guard }
}
impl Registry {
    fn prune_lease(&mut self, index: usize) {
        let d = &self[index];
        if d.history == History::Released && d.thread_done && !d.compiling && !d.reclaiming
            && d.threads.is_empty() && d.info.base == 0 && d.owned.is_none() && d.heap.is_none() && d.tail.is_none() {
            self.remove(index);
        }
    }

    fn wait(self) -> Self {
        let Registry { guard, _kept } = self;
        Registry { guard: CHANGED.wait(guard).unwrap_or_else(|e| e.into_inner()), _kept }
    }
    fn wait_timeout(self, left: std::time::Duration) -> Self {
        let Registry { guard, _kept } = self;
        Registry { guard: CHANGED.wait_timeout(guard, left).unwrap_or_else(|e| e.into_inner()).0, _kept }
    }
}
fn domains() -> Registry {
    let kept = crate::zone_alloc::kept();
    Registry { guard: DOMAINS.lock().unwrap_or_else(|e| e.into_inner()), _kept: kept }
}

/// The program thread `os_id` as its domain knows it -- `<package> thread-<n>`, or the name it gave
/// itself -- for a thread the OS names by its creator (Linux: one spawned unnamed takes its
/// creator's name, often the binary's: a deadlock read `makepad.jit-e85 (T41)`). None: no domain
/// has it, or the registry is busy (a reader never waits for it).
pub fn program_thread_name(os_id: u64) -> Option<String> {
    let ds = match DOMAINS.try_lock() {
        Ok(ds) => ds,
        Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => return None,
    };
    ds.iter().find_map(|d| d.threads.iter().find(|t| t.os_id == os_id && os_id != 0).map(|t| format!("{} {}", d.info.package, t.name)))
}

/// The host's callback for state changes (compiling phases, running, crashed, exited).
pub fn set_observer(f: impl Fn(DomainId, &DomainState) + Send + Sync + 'static) {
    *OBSERVER.lock().unwrap_or_else(|e| e.into_inner()) = Some(std::sync::Arc::new(f));
}

static PANIC_OBSERVER: std::sync::OnceLock<fn(DomainId, &str)> = std::sync::OnceLock::new();

/// The host's callback for each panic and contained fault of an app domain, on the thread it is
/// on: the program may catch it and go on.
pub fn set_panic_observer(f: fn(DomainId, &str)) {
    let _ = PANIC_OBSERVER.set(f);
}

pub(crate) fn note_panic(p: &crate::jit::PanicInfo) {
    let Some(observer) = PANIC_OBSERVER.get() else { return };
    if let Some(id) = current_app_domain() { observer(id, &format!("{}: {} at {}", p.kind, p.message, p.location)); }
}

fn set_state(id: DomainId, st: DomainState) {
    {
        let mut d = domains();
        if let Some(x) = d.iter_mut().find(|x| x.info.id == id) {
            if x.cancel && matches!(st, DomainState::Compiling(_) | DomainState::Running) { return; }
            x.info.state = st.clone();
        }
    }
    notify_state(id, &st);
}

fn boot_domain(package: &str, base: u64, unit: usize) -> Domain {
    bind_compiles(0, base);
    Domain {
        history: History::Resident,
        info: DomainInfo { id: 0, package: package.to_string(), parent: None, state: DomainState::Running, base, crates: 0, reused: 0, loaded: 0, new_crates: Vec::new(), resolve_ms: 0.0, load_ms: 0.0, spawn_ms: 0.0, first_frame_ms: None, threads: 0, thread_tids: Vec::new(), thread_names: Vec::new(), started_elapsed_ms: 0, arena_in_use: 0, arena_committed: 0, arena_detail: (0, 0, 0), arena_reserved: 0, static_committed: 0 },
        started: std::time::Instant::now(),
        args: Vec::new(),
        c_argv: None,
        thread_done: false,
        main: 0,
        main_held: false,
        compiling: false, reclaiming: false, cancel: false, replaced: false, reported: false, unit, owned: None, app: None, tail: None, threads: Vec::new(), heap: None,
    }
}

/// A non-HAL `makepad run` booted `package` in the unit's own domain: domain 0.
pub(crate) fn register_boot(package: &str, base: u64) {
    domains().push(boot_domain(package, base, 0));
    let token = relax_domain_reserve(base);
    relax_domain_enter(base, token);
}

/// Collects pending query diagnostics before a boot host publishes or enters its unit.
pub fn boot_unit_errors(unit: &mut Unit) -> &[String] {
    unit.flush_query_errors(false);
    &unit.errors
}

/// Runs a single-app boot's constructors and main on a guarded program stack. Domain zero and
/// its callback scope remain live for detached threads after main returns or panics.
///
/// # Safety
/// `up` must point to a permanently live unit. The caller must own the boot main thread, and
/// `entry` must be the entry of `main_def` in `root_crate` of that unit.
pub unsafe fn run_boot_entry(
    up: *mut Unit,
    package: &str,
    root_crate: u32,
    main_def: crate::program::DefId,
    entry: u64,
) -> Result<(), String> {
    run_boot_main(up, package, |u| crate::run::main_call(u, main_def, entry),
        |base| crate::sections::run_constructors(up, root_crate, Some(base)))
}

/// Enters a code-only startup snapshot using its ordered constructor and entry slots.
///
/// # Safety
/// The caller owns the boot main thread and keeps the unit and its snapshot code live.
/// The slots must have the constructor, main, and lang-start ABIs of the recorded crate.
pub unsafe fn run_boot_entry_slots(
    up: *mut Unit, package: &str, root_crate: u32, ctor_slots: &[u32],
    main_slot: u32, lang_start_slot: Option<u32>,
) -> Result<(), String> {
    run_boot_main(up, package, |u| {
        for id in ctor_slots.iter().copied().chain([main_slot]).chain(lang_start_slot) {
            if id as usize >= u.fns.len() {
                return Err(format!("invalid boot slot {id} for root crate {root_crate}"));
            }
        }
        let main = u.entry(main_slot);
        Ok(match lang_start_slot { Some(start) => (u.entry(start), main), None => (main, 0) })
    }, |base| {
        for &id in ctor_slots {
            let entry = (&*up).entry(id);
            crate::jit::call_jit_in(up, base, entry, 0)
                .map_err(|p| format!("constructor slot {id} (before main) {}: {}", p.kind, p.message))?;
        }
        Ok(())
    })
}

unsafe fn run_boot_main(
    up: *mut Unit, package: &str,
    prepare: impl FnOnce(&mut Unit) -> Result<(u64, u64), String>,
    constructors: impl FnOnce(u64) -> Result<(), String>,
) -> Result<(), String> {
    let base = (&*up).syms.dom0();
    {
        let mut ds = domains();
        if let Some(d) = ds.iter_mut().find(|d| d.info.id == 0) {
            if d.info.base != base {
                return Err(format!("domain 0 already belongs to {} at {:#x}", d.info.package, d.info.base));
            }
            d.unit = up as usize;
            d.info.state = DomainState::Running;
            d.thread_done = false;
        } else {
            ds.push(boot_domain(package, base, up as usize));
        }
    }
    let token = relax_domain_reserve(base);
    let registration = ThreadRegistration { base, previous: Place::here(), token, _thread: std::marker::PhantomData };
    if let Some(d) = domains().iter_mut().find(|d| d.info.id == 0) {
        d.main = token;
        if let Some(t) = d.threads.iter_mut().find(|t| t.token == token) {
            t.name = format!("boot-main-{package}");
        }
    }
    relax_domain_enter(base, token);
    RUN_SCOPE.store(foreign_scope_of(base), std::sync::atomic::Ordering::Release);
    crate::jit::ensure_altstack();
    crate::jit::MAIN_TID.store(crate::jit::current_thread_id(), std::sync::atomic::Ordering::Relaxed);
    let program = crate::os::program_thread();

    let prepared = crate::owner::call(crate::owner::Class::Program, || {
        let errs = boot_unit_errors(&mut *up);
        if let Some(first) = errs.first() {
            for e in errs { eprintln!("[FAIL] jit-boot: {package} unit error: {e}"); }
            return Err(format!("{package} has {} unit error(s): {first}", errs.len()));
        }
        prepare(&mut *up).inspect_err(|e| eprintln!("[FAIL] jit-boot: {package} main: {e}"))
    });
    let run = |target, arg| {
        constructors(base)
            .inspect_err(|e| eprintln!("[FAIL] jit-boot: {package}: {e}"))?;
        match crate::jit::call_jit_in(up, base, target, arg) {
            Ok(_) => { end(0, DomainState::Exited(0)); Ok(()) }
            Err(p) if p.kind == EXIT_KIND => match state(0) {
                Some(DomainState::Crashed(why)) => Err(format!("{package} crashed: {why}")),
                _ => Ok(()),
            },
            Err(p) if p.kind == jit::RUN_ENDED_KIND => { end_on_quit(0); Ok(()) }
            Err(p) => {
                let report = crate::owner::call(crate::owner::Class::Job, || (&*up).report(&p));
                let errs = crate::owner::call(crate::owner::Class::Program, || boot_unit_errors(&mut *up).to_vec());
                eprintln!("[FAIL] jit-boot: {package} main {}: {}\n{report}", p.kind, p.message);
                for e in errs { eprintln!("[FAIL] jit-boot: {package} compile error: {e}"); }
                end(0, DomainState::Crashed(format!("{}: {}", p.kind, p.message)));
                Err(format!("{package} panicked: {} ({})", p.message, p.kind))
            }
        }
    };
    let result = prepared.and_then(|(target, arg)| {
        let mut result = Ok(());
        crate::stack::on_program_stack(crate::jit::program_stack_changed, || result = run(target, arg));
        result
    });
    // Preparation and constructor errors also end the main thread. end keeps its first reason.
    if let Err(e) = &result { end(0, DomainState::Crashed(e.clone())); }
    if let Some(d) = domains().iter_mut().find(|d| d.info.id == 0) { d.thread_done = true; }
    drop(registration);
    program.end_with_thread();
    result
}

/// The domain running on the calling thread presented its first frame (jit.rs `relax_first_present`).
pub(crate) fn first_present() {
    let base = current();
    if let Some(slot) = current_compiles() { slot.presented.store(true, Ordering::Release); }
    {
        let mut d = domains();
        if let Some(x) = d.iter_mut().find(|x| x.info.base == base && x.info.first_frame_ms.is_none()) {
            x.info.first_frame_ms = Some(x.started.elapsed().as_secs_f64() * 1e3);
            crate::run::domain_present(format!("{} (id {})", x.info.package, x.info.id));
        }
    }
    CHANGED.notify_all();
}

fn snapshot(d: &Domain) -> DomainInfo {
    let mut i = d.info.clone();
    i.threads = d.threads.len();
    i.thread_tids = d.threads.iter().filter(|t| t.os_id != 0).map(|t| t.os_id).collect();
    i.thread_names = d.threads.iter().map(|t| t.name.clone()).collect();
    i.started_elapsed_ms = d.started.elapsed().as_millis() as u64;
    (i.arena_in_use, i.arena_committed) = d.heap.as_ref().map_or((0, 0), |h| h.stats());
    i.arena_detail = d.heap.as_ref().map_or((0, 0, 0), |h| { let x = h.detail(); (x.0, x.1, x.2) });
    i.arena_reserved = d.heap.as_ref().map_or(0, |h| h.ranges().map(|r| r.1).sum());
    i
}
fn with_block_memory(mut i: DomainInfo) -> DomainInfo {
    // mincore may walk a large reservation. It needs no domain lock and returns failure if a
    // concurrent teardown removed the mapping; memory inspection is an independent snapshot.
    i.static_committed = if i.base == 0 { 0 } else { block_committed(i.base) };
    i
}
/// Each domain heap's chunk states with resident bytes (`memory`; walks every chunk header).
pub fn heap_states() -> Vec<(DomainId, [usize; 29])> {
    domains().iter().filter_map(|d| Some((d.info.id, d.heap.as_ref()?.states()))).collect()
}

pub fn list() -> Vec<DomainInfo> {
    let snapshots: Vec<_> = domains().iter().map(snapshot).collect();
    snapshots.into_iter().map(with_block_memory).collect()
}

/// The app domain's heap: (requested live bytes, committed bytes), without the block walk of
/// `info` (the flight recorder's 1-s counter).
pub fn app_heap_stats() -> Option<(usize, usize)> {
    let id = crate::run::app_domain()?;
    domains().iter().find(|d| d.info.id == id).and_then(|d| d.heap.as_ref().map(|h| h.stats()))
}

pub fn state(id: DomainId) -> Option<DomainState> {
    domains().iter().find(|d| d.info.id == id).map(|d| d.info.state.clone())
}

/// How long ago domain `id` presented its first frame (`first_present`: a window's frame, or a
/// tray app's first tray); None before it has. No snapshot: the run's window looks every turn.
pub fn presented_ago(id: DomainId) -> Option<std::time::Duration> {
    let d = domains();
    let d = d.iter().find(|d| d.info.id == id)?;
    let at = std::time::Duration::from_secs_f64(d.info.first_frame_ms? / 1e3);
    Some(d.started.elapsed().saturating_sub(at))
}

pub fn info(id: DomainId) -> Option<DomainInfo> {
    let snapshot = domains().iter().find(|d| d.info.id == id).map(snapshot);
    snapshot.map(with_block_memory)
}

/// Waits (up to `timeout`) until domain `id` presented its first frame, or ended: its first frame
/// time in ms since `start`.
pub fn wait_first_frame(id: DomainId, timeout: std::time::Duration) -> Option<f64> {
    let end = std::time::Instant::now() + timeout;
    let mut d = domains();
    loop {
        if crate::run_threads::ending() {
            return None;
        }
        match d.iter().find(|x| x.info.id == id) {
            Some(x) if x.info.first_frame_ms.is_some() => return x.info.first_frame_ms,
            Some(x) if matches!(x.info.state, DomainState::Crashed(_) | DomainState::Exited(_) | DomainState::Stopped) => return None,
            None => return None,
            _ => {}
        }
        let left = end.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return None;
        }
        d = d.wait_timeout(left);
    }
}

/// How a domain is to end.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Stop {
    /// through the app's own exit path (the host's window close): not Relax's to do
    Quit,
    /// now
    Kill,
}

/// The HAL already delivered quit (or freed the session). Close admission and
/// retire this run. Its thread registrations are the completion latch: the
/// last TLS exit reclaims the mapping, never a clock or a forced termination.
/// The host may launch a fresh id while this latch is still outstanding.
/// The threads still there now are on their way out (a pool's worker, a thread
/// in its TLS destructors): no report. One that holds the domain when it is
/// wanted again is (report_retained), as is one a run's end leaves (end_run).
pub fn retire(id: DomainId) -> Result<(), String> {
    if id == 0 { return Err("domain 0 is the process's own app".into()); }
    let mut ds = domains();
    let d = ds.iter_mut().find(|d| d.info.id == id).ok_or_else(|| format!("no domain {id}"))?;
    d.cancel = true;
    CHANGED.notify_all();
    teardown(ds, id);
    Ok(())
}

/// Release the host's final reference to a lease's result. The last worker
/// may still be reclaiming memory or reporting the terminal state.
pub fn release_lease(id: DomainId) {
    let mut ds = domains();
    let Some(i) = ds.iter().position(|d| d.info.id == id && d.history == History::Lease) else { return };
    ds[i].history = History::Released;
    ds.prune_lease(i);
}

/// A relaunch could not reuse domain `id` (still_owned): the threads that hold its mapping since
/// its stop are reported, once.
pub fn report_retained(id: DomainId) {
    let names = {
        let mut ds = domains();
        let Some(d) = ds.iter_mut().find(|d| d.info.id == id) else { return };
        if std::mem::replace(&mut d.reported, true) { return; }
        d.threads.iter().filter(|t| !t.hold).map(|t| t.name.clone()).collect::<Vec<_>>()
    };
    if !names.is_empty() { report_teardown_threads(id, &names); }
}

/// The app's end at quit: admission closes, its pools and workers are cancelled (`retire`),
/// and this waits for the app's own main to return (its quit handling is done: nothing of the
/// app runs on the caller's heap any more). A worker still alive after that (blocked in I/O the
/// app never cancels) keeps the domain's mapping and is reported; it never holds up the quit.
/// A relaunch uses `retire` and a fresh id instead.
pub fn stop(id: DomainId, _how: Stop) -> Result<(), String> {
    retire(id)?;
    wait_app_thread(id);
    Ok(())
}

/// Until the domain's main has released its reservation and no teardown is under way (or the domain is gone). A
/// main parked at a stale fault returns only at its run's end, which comes after this: it is not waited for.
/// (A quit waited for a main held at a stale access, and the access waited for the run's end: the
/// app ignored SIGTERM, 11-08.)
fn wait_app_thread(id: DomainId) {
    let mut d = domains();
    loop {
        match d.iter().find(|x| x.info.id == id) {
            // (a teardown already under way, started by the last worker's exit, completes first)
            Some(x) if x.reclaiming || !x.thread_done && !x.main_held && (x.compiling || x.info.base != 0) => {}
            _ => return,
        }
        d = d.wait();
    }
}

/// Thread `os_id` parked at a stale fault until its run ends. A domain's stop no longer waits
/// for its main once the main has parked there.
pub(crate) fn held_for_good(os_id: u64) {
    if os_id == 0 { return; }
    let mut ds = domains();
    for d in ds.iter_mut() {
        if d.main != 0 && d.threads.iter().any(|t| t.token == d.main && t.os_id == os_id) {
            d.main_held = true;
        }
    }
    drop(ds);
    CHANGED.notify_all();
}

/// What ending a run found (`end_run`).
#[derive(Debug, Default)]
pub struct RunEnd {
    /// the program's threads there were when it began
    pub threads: usize,
    /// ms from the code's end until the last of them left, or until the grace ran out
    pub ms: f64,
    /// still there when the grace ran out: (domain, name, OS id). Each leaves as soon as it gets
    /// back from whatever native call it is in; its domain's memory waits for it, nothing else does.
    pub left: Vec<(DomainId, String, u64)>,
    /// native frames left behind on the way, by name (jit::abandoned_frames, all runs so far)
    pub abandoned: Vec<(String, u32)>,
    /// threads that called into an ended run with no way out, all runs so far
    pub called_in: u64,
    /// what the run held of the OS, back
    pub released: crate::domain_res::Released,
}

impl RunEnd {
    /// The end's line for the run's ledger, the same on every platform.
    pub fn line(&self) -> String {
        let mut l = format!("run end: {} threads, {:.1} ms", self.threads, self.ms);
        if !self.left.is_empty() {
            let names: Vec<String> = self.left.iter().map(|t| format!("{} (tid {})", t.1, t.2)).collect();
            l += &format!("; left: {}", names.join(", "));
        }
        if !self.abandoned.is_empty() {
            let names: Vec<String> = self.abandoned.iter().map(|t| format!("{} x{}", t.0, t.1)).collect();
            l += &format!("; native frames left behind: {}", names.join(", "));
        }
        if self.called_in != 0 {
            l += &format!("; native threads that called in, held: {}", self.called_in);
        }
        l += &self.released.line();
        l
    }
}

/// Threads that called into a run that ended with no way out (`jit::end_on_fault`): native code the
/// host did not stop first. They stay where they are.
static CALLED_IN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// (signal context)
pub(crate) fn note_called_into_ended_run(_pc: u64) {
    CALLED_IN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

static RUN_END_WAKE: std::sync::OnceLock<fn()> = std::sync::OnceLock::new();

/// What wakes the host's own waits a thread of the program can be in: native code a kick does not
/// bring back (its condvar's wait goes on after the signal), which is the host's to wake.
pub fn set_run_end_wake(wake: fn()) {
    let _ = RUN_END_WAKE.set(wake);
}

static BLOCK_GOES: std::sync::OnceLock<fn(u64)> = std::sync::OnceLock::new();

/// Called before an app's block goes, once no thread of the app is left: what the host keeps for the
/// app under its block's address goes first.
pub fn set_block_goes(goes: fn(u64)) {
    let _ = BLOCK_GOES.set(goes);
}

/// Whose threads an end waits for.
#[derive(Clone, Copy)]
enum Ending {
    /// every app domain on this unit
    Run(usize),
    /// those but the leases, which run code of their own
    Residents(usize),
    /// the app in this block, its host's others go on (a later run of its id has another block)
    App(u64),
}

impl Ending {
    fn takes(self, d: &Domain) -> bool {
        d.info.id != 0 && match self {
            Ending::Run(unit) => d.unit == unit,
            Ending::Residents(unit) => d.unit == unit && d.history == History::Resident,
            Ending::App(base) => d.info.base == base,
        }
    }
}

/// Kicks the threads of the domains that end once: ends the waits they are in.
fn kick_threads(ending: Ending) {
    // (a kicked thread walks its native frames by these tables, which no signal handler can look for)
    if crate::jit::slab_load::shares_code() { crate::inspect::cfi::refresh(); }
    if let Some(wake) = RUN_END_WAKE.get() {
        wake();
    }
    let me = crate::os::thread::current();
    for d in domains().iter().filter(|d| ending.takes(d)) {
        for t in &d.threads {
            if t.handle != 0 && t.handle != me {
                crate::os::thread::end_kick(t.handle, t.waiting);
            }
        }
    }
}

/// Ends a run: every thread of every app domain on unit `up` ends, whatever it is doing, and its
/// domain's memory goes with the last of them (`teardown`).
///
/// The code goes first (`Unit::end_code`): a thread in it faults at its next instruction and leaves
/// (`jit::end_on_fault`). A thread in native code is left alone there, holding what it holds, and
/// faults when it gets back: no native frame above the fault is cut off. A kick ends the wait of a
/// thread blocked in a system call (EINTR); the system call's return is the way back. So a thread
/// ends with nothing of the runtime's on it, and the only memory its frames could have locked is
/// the domain's own, which goes with it.
///
/// A thread that does not leave within `grace` (a native wait nobody ends) does not hold up the
/// caller: it is named and kicked on until it goes.
///
/// `up` null: the run's boot ended before its unit was in (its build failed), so it has no code
/// and no program threads; nothing is ended.
pub fn end_run(up: *mut Unit, grace: std::time::Duration) -> RunEnd {
    end_unit_apps(up, Ending::Run(up as usize), grace)
}

/// [`end_run`] of a resident app the host starts again, with the apps it loaded: the leases beside
/// it (`start_prepared_lease`) go on, in code of their own.
pub fn end_residents(up: *mut Unit, grace: std::time::Duration) -> RunEnd {
    end_unit_apps(up, Ending::Residents(up as usize), grace)
}

/// The apps [`end_residents`] would end now.
pub fn residents(up: *mut Unit) -> Vec<DomainId> {
    let ending = Ending::Residents(up as usize);
    domains().iter().filter(|d| ending.takes(d) && d.info.base != 0).map(|d| d.info.id).collect()
}

fn end_unit_apps(up: *mut Unit, ending: Ending, grace: std::time::Duration) -> RunEnd {
    let _kept = crate::zone_alloc::kept();
    let mut threads = 0;
    let mut blocks = Vec::new();
    let mut children = Vec::new();
    {
        let mut ds = domains();
        for d in ds.iter_mut().filter(|d| ending.takes(d)) {
            d.cancel = true;
            threads += d.threads.iter().filter(|t| !t.hold).count();
            // (one that `end_app` ends already is its caller's; the wait below sees it out)
            if d.info.base == 0 || is_ending(d.info.base) { continue; }
            if let Some(child) = &d.owned { children.push(std::ptr::from_ref(child.unit.as_ref())); }
            blocks.push(Block::end(d));
        }
    }
    CHANGED.notify_all();
    let start = std::time::Instant::now();
    // (first: from here a signal, a fork or a thread's exit calls nothing of the run's)
    let callbacks = crate::domain_res::take_back_callbacks(&bases_of(&blocks));
    for child in children {
        // SAFETY: its block's hold keeps this Box.
        unsafe { (*child).end_code(); }
    }
    if !up.is_null() {
        unsafe { (*up).end_code() };
    }
    wait_ended(ending, blocks, threads, callbacks, start, grace)
}

/// Ends app `id`, which runs in a unit of its own (`run::start_linked_app`, a pooled child or a
/// lease), as [`end_run`] ends a run: its host and the host's other apps go on. As in a process,
/// its threads go once its main has returned, which has `quit` for that, after a launch still under
/// way has come to its own end. None: it has ended, another caller ends it, or it shares its
/// parent's code, which cannot end under the parent.
pub fn end_app(id: DomainId, quit: std::time::Duration, grace: std::time::Duration) -> Option<RunEnd> {
    enum Code {
        App(std::sync::Arc<AppUnit>),
        /// kept by its block's hold
        Child(*const Unit),
    }
    let _kept = crate::zone_alloc::kept();
    let (code, block, threads) = {
        let mut ds = domains();
        let until = std::time::Instant::now() + quit;
        // (a later run under the same id has another block)
        let run = ds.iter().find(|d| d.info.id == id).map_or(0, |d| d.info.base);
        while let Some(d) = ds.iter().find(|d| d.info.id == id && d.info.base != 0 && d.info.base == run) {
            if d.compiling { ds = ds.wait(); continue; }
            let left = until.saturating_duration_since(std::time::Instant::now());
            if d.thread_done || d.main_held || left.is_zero() { break; }
            ds = ds.wait_timeout(left);
        }
        let d = ds.iter_mut().find(|d| d.info.id == id && id != 0 && run != 0 && d.info.base == run && !is_ending(run))?;
        let code = match (&d.app, &d.owned) {
            (Some(unit), _) => Code::App(unit.clone()),
            (None, Some(child)) => Code::Child(std::ptr::from_ref(child.unit.as_ref())),
            (None, None) => return None,
        };
        d.cancel = true;
        let threads = d.threads.iter().filter(|t| !t.hold).count();
        (code, Block::end(d), threads)
    };
    CHANGED.notify_all();
    let start = std::time::Instant::now();
    let base = block.base();
    let callbacks = crate::domain_res::take_back_callbacks(&[base]);
    match code {
        // SAFETY: `unit` keeps it. The block's release takes the unit with it.
        Code::App(unit) => unsafe { (*unit.up()).end_code() },
        // SAFETY: the block's hold keeps this Box.
        Code::Child(unit) => unsafe { (*unit).end_code() },
    }
    Some(wait_ended(Ending::App(base), vec![block], threads, callbacks, start, grace))
}

/// The block of an app that ends. It is in `ENDING` from the moment the end claims it until its last
/// thread and its last caller have left and what it held has gone back, and the hold keeps it mapped
/// until after that: no address in `ENDING` is ever free for another run's block.
struct Block(Hold);

impl Block {
    /// Under the registry's lock, for a block not in `ENDING`: one caller ends it.
    fn end(d: &mut Domain) -> Block {
        note_ending(d.info.base, true);
        Block(d.hold("its end"))
    }

    fn base(&self) -> u64 { self.0.base }

    /// The registry has its domain still: a run's end that its threads outlast takes it out.
    fn is_held(&self, ds: &[Domain]) -> bool { ds.iter().any(|d| d.threads.iter().any(|t| t.token == self.0.token)) }

    /// Nothing but this end is left in it.
    fn is_left(&self, ds: &[Domain]) -> bool {
        self.is_held(ds)
            && ds.iter().filter(|d| d.info.base == self.base()).all(|d| !d.compiling && d.threads.iter().all(|t| t.token == self.0.token))
            && !crate::jit::has_app_caller(self.base())
    }
}

fn bases_of(blocks: &[Block]) -> Vec<u64> { blocks.iter().map(Block::base).collect() }

/// Releases the blocks everybody has left, after what they held of the OS.
fn release_left(blocks: &mut Vec<Block>, released: &mut crate::domain_res::Released) {
    let left: Vec<Block> = {
        let ds = domains();
        blocks.extract_if(.., |b| b.is_left(&ds)).collect()
    };
    if left.is_empty() { return; }
    *released += crate::domain_res::give_back_run(&bases_of(&left));
    for block in left {
        note_ending(block.base(), false);
        // (its hold goes, and the block with it: `teardown`)
        drop(block);
    }
}

/// The end from the code's on: the threads leave, and what they held goes back.
fn wait_ended(ending: Ending, mut blocks: Vec<Block>, threads: usize, callbacks: u32, start: std::time::Instant, grace: std::time::Duration) -> RunEnd {
    let mut backoff = std::time::Duration::from_millis(1);
    let mut released = crate::domain_res::Released { callbacks, ..Default::default() };
    let end = |left, ms, released| RunEnd {
        threads,
        ms,
        left,
        abandoned: crate::jit::abandoned_frames(),
        called_in: CALLED_IN.load(std::sync::atomic::Ordering::Relaxed),
        released,
    };
    loop {
        let spent = start.elapsed();
        kick_threads(ending);
        crate::jit::kick_app_callers();
        release_left(&mut blocks, &mut released);
        let ds = domains();
        if blocks.is_empty() && !ds.iter().any(|d| ending.takes(d) && (d.reclaiming || d.compiling || !d.threads.is_empty())) {
            drop(ds);
            return end(Vec::new(), start.elapsed().as_secs_f64() * 1e3, released);
        }
        if spent >= grace {
            let left: Vec<_> = ds
                .iter()
                .filter(|d| ending.takes(d))
                .flat_map(|d| d.threads.iter().filter(|t| blocks.iter().all(|b| b.0.token != t.token)).map(|t| (d.info.id, t.name.clone(), t.os_id)))
                .collect();
            drop(ds);
            for id in left.iter().map(|l| l.0).collect::<HashSet<_>>() {
                let names: Vec<String> = left.iter().filter(|l| l.0 == id).map(|l| l.1.clone()).collect();
                report_teardown_threads(id, &names);
            }
            released += crate::domain_res::give_back_run(&bases_of(&blocks));
            keep_kicking(ending, blocks);
            return end(left, spent.as_secs_f64() * 1e3, released);
        }
        drop(ds.wait_timeout(backoff.min(grace - spent)));
        backoff = (backoff * 2).min(std::time::Duration::from_millis(50));
    }
}

/// Kicks the threads a run's end left until the last has gone, on a thread of its own.
fn keep_kicking(ending: Ending, blocks: Vec<Block>) {
    if blocks.is_empty() { return; }
    let _kept = crate::zone_alloc::kept();
    // (without the thread the blocks stay as they are: their threads may still be in there)
    let blocks = std::mem::ManuallyDrop::new(blocks);
    let _ = std::thread::Builder::new().name("run-end-left".into()).spawn(move || {
        let mut blocks = std::mem::ManuallyDrop::into_inner(blocks);
        loop {
            kick_threads(ending);
            crate::jit::kick_app_callers();
            release_left(&mut blocks, &mut Default::default());
            // (those of `keep_left` are nobody's to release, and end for good)
            {
                let ds = domains();
                blocks.extract_if(.., |b| !b.is_held(&ds)).for_each(std::mem::forget);
            }
            if blocks.is_empty() { return; }
            drop(domains().wait_timeout(std::time::Duration::from_secs(1)));
        }
    });
}

/// Takes the domains that still have threads out of the registry, which the next run starts empty. What
/// those threads run on stays for good, as the run's own unit does: their code, its shared Base, their
/// heap and their block, which goes on counting as ending.
///
/// # Safety
/// The run has ended (`end_run`), and the owner thread still serves.
pub(crate) unsafe fn keep_left() {
    let left: Vec<Domain> = {
        let mut ds = domains();
        ds.extract_if(.., |d| !d.threads.is_empty()).collect()
    };
    let _kept = crate::zone_alloc::kept();
    for mut d in left {
        let names: Vec<&str> = d.threads.iter().map(|t| t.name.as_str()).collect();
        eprintln!("relax domain: {}: its memory stays, threads that did not end may use it: {}", d.info.id, names.join(", "));
        if let Some(tail) = &d.tail { tail.stop.store(true, Ordering::Release); }
        // SAFETY: nothing compiles for the run any more. The units stay in memory.
        if let Some(own) = &mut d.owned { unsafe { jit::retire_unit(own.unit.as_mut()); } }
        // SAFETY: as above.
        if let Some(app) = d.app.as_ref().filter(|a| !a.resident) { unsafe { jit::retire_unit(app.up()); } }
        let base = d.info.base;
        BLOCK_LAYOUTS.lock().unwrap_or_else(|e| e.into_inner()).extract_if(.., |l| l.0 == base).for_each(std::mem::forget);
        std::mem::forget(d);
    }
    CHANGED.notify_all();
}

/// The domain blocks of the runs ending now, for the fault handler (no lock there): see [`Block`].
/// Any number of them: a full table has a next one, which stays.
static ENDING: EndingBlocks = EndingBlocks::EMPTY;

struct EndingBlocks { blocks: [AtomicU64; 64], next: std::sync::atomic::AtomicPtr<EndingBlocks> }

impl EndingBlocks {
    const EMPTY: Self = Self { blocks: [const { AtomicU64::new(0) }; 64], next: std::sync::atomic::AtomicPtr::new(std::ptr::null_mut()) };

    /// Signal-safe. A table is never freed.
    fn next(&self) -> Option<&'static Self> { unsafe { self.next.load(Ordering::Acquire).as_ref() } }

    fn all() -> impl Iterator<Item = &'static AtomicU64> {
        std::iter::successors(Some(&ENDING), |t| t.next()).flat_map(|t| &t.blocks)
    }

    /// The table after this one, made if there is none.
    fn grow(&self) -> &'static Self {
        let made = crate::zone_alloc::kept_with(|| Box::into_raw(Box::new(Self::EMPTY)));
        match self.next.compare_exchange(std::ptr::null_mut(), made, Ordering::AcqRel, Ordering::Acquire) {
            // SAFETY: published, so it stays.
            Ok(_) => unsafe { &*made },
            Err(now) => {
                // SAFETY: nobody saw `made`. The other one stays.
                crate::zone_alloc::kept_with(|| drop(unsafe { Box::from_raw(made) }));
                unsafe { &*now }
            }
        }
    }
}

pub(crate) fn note_ending(base: u64, ending: bool) {
    let (from, to) = if ending { (0, base) } else { (base, 0) };
    let mut table = &ENDING;
    while !table.blocks.iter().any(|s| s.compare_exchange(from, to, Ordering::AcqRel, Ordering::Relaxed).is_ok()) {
        table = match table.next() {
            Some(next) => next,
            None if ending => table.grow(),
            None => return,
        };
    }
}

/// Is the calling thread in a run that is ending? (a fault handler may ask)
pub(crate) fn current_is_ending() -> bool {
    let b = crate::jit::tls_block_if_any();
    if b == 0 {
        return false;
    }
    let base = unsafe { *(b as *const u64) };
    is_ending(base)
}

/// Is the run whose domain block is at `base` ending? (a fault handler may ask)
pub(crate) fn is_ending(base: u64) -> bool {
    base != 0 && EndingBlocks::all().any(|s| s.load(Ordering::Acquire) == base)
}

/// The unit that the domain with its block at `base` runs in: a child's or a lease's own, else that of
/// its run. None: no such domain, or one that no unit runs in yet.
pub(crate) fn unit_of(base: u64) -> Option<*const Unit> {
    if base == 0 { return None; }
    domains().iter().find(|d| d.info.base == base).map(|d| d.owned.as_ref().map_or(d.unit as *const Unit, |o| std::ptr::from_ref(o.unit.as_ref()))).filter(|u| !u.is_null())
}

/// Close admission to app callbacks before the host cancels its producers and joins threads.
pub fn begin_stop(id: DomainId) {
    if let Some(d) = domains().iter_mut().find(|d| d.info.id == id && id != 0) { d.cancel = true; }
    CHANGED.notify_all();
}

/// `begin_stop` of an app's run that another one takes over from: its quit is not the process's.
pub fn begin_replace(id: DomainId) {
    if let Some(d) = domains().iter_mut().find(|d| d.info.id == id && id != 0) { (d.cancel, d.replaced) = (true, true); }
    CHANGED.notify_all();
}

pub(crate) fn replaced(id: DomainId) -> bool { domains().iter().any(|d| d.info.id == id && d.replaced) }

/// JIT-channel integration point: a teardown record, never an app failure.
/// Thread ids disambiguate repeated or OS-truncated names across incarnations.
pub fn report_teardown_threads(domain: DomainId, names: &[String]) {
    let threads = domains().iter().find(|d| d.info.id == domain)
        .map(|d| d.threads.iter().filter(|t| !t.hold).map(|t| (t.name.clone(), t.os_id)).collect::<Vec<_>>())
        .unwrap_or_default();
    if threads.is_empty() { return; }
    eprintln!("relax domain: {domain}: retaining mapping until thread exit: {}", names.join(", "));
    crate::inspect::say_teardown_threads(domain, &threads);
}

static FREED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub fn freed_by_teardown() -> u64 { FREED.load(std::sync::atomic::Ordering::Relaxed) }

fn notify_state(id: DomainId, state: &DomainState) {
    CHANGED.notify_all();
    // Closing a parent may join its children, whose teardown also notifies this observer.
    // No registry lock may span that callback.
    let observer = OBSERVER.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(f) = observer { f(id, state); }
}

// Claim the same incarnation whose last registration the caller released.
fn teardown(mut ds: Registry, id: DomainId) {
    let unit = ds.iter().find(|d| d.info.id == id).map_or(0, |d| d.unit);
    // (it runs in another app's code)
    let beside = unit != 0 && ds.iter().any(|d| d.info.id != id && d.unit == unit);
    let Some(d) = ds.iter_mut().find(|d| d.info.id == id) else { return };
    if id == 0 || d.compiling || !d.threads.is_empty() { return; }
    if d.reclaiming || d.thread_done && d.info.base == 0 { return; }
    // A final compiler callback may own the last registration. Retiring
    // the unit waits for compile jobs which still need the owner to run.
    if d.info.base != 0 && crate::owner::is_owner()
        && d.owned.as_ref().and_then(|o| o.lease.as_ref()).is_some_and(|l| l.exit_waiter) {
        return;
    }
    d.reclaiming = true;
    let base = std::mem::take(&mut d.info.base);
    // What an app beside another held goes with it. A program with its unit to itself keeps its own
    // until its run or its process ends. (An end that claimed the block has given it back: `Block`.)
    debug_assert!(!is_ending(base), "an ending block is held");
    let gives_back = base != 0
        && (d.app.is_some() || crate::run::app_domain() != Some(id) && (d.owned.is_some() || beside));
    if base != 0 {
        if let Some(slot) = COMPILES.iter().find(|s| s.base.load(Ordering::Relaxed) == base) {
            slot.retire();
        }
    }
    let heap = d.heap.take();
    let owned = (d.owned.take(), d.app.take());
    // Stopped under the lock its settle wait holds; joined below, outside it.
    let tail = d.tail.take();
    if let Some(tail) = &tail { tail.stop.store(true, Ordering::Release); }
    let args = std::mem::take(&mut d.args);
    let c_argv = d.c_argv.take();
    let threads = std::mem::take(&mut d.threads);
    let crates = std::mem::take(&mut d.info.new_crates);
    drop(ds);
    // A pooled child's tail links into its unit and storage: it ends before either goes.
    drop(tail);
    // (before the code goes: a signal or a process exit would call into it)
    if gives_back { crate::domain_res::take_back_callbacks(&[base]); }
    // Unmapping and dropping tables can take time. Registry readers (including the UI) must
    // not wait behind those operations, and stop must not report completion ahead of them.
    // An address the heap owns must stay mapped until the heap is unregistered and its
    // owner leases have drained. Otherwise a loader free could reach a reused static address.
    let mut freed = 0;
    let owns_block = base != 0 && unpublish(base);
    let ranges = heap.as_ref().map(|heap| heap.ranges().collect::<Vec<_>>()).unwrap_or_default();
    let mapped = heap.as_ref().map(|heap| heap.mapped_ranges()).unwrap_or_default();
    if let Some(heap) = heap.as_ref() {
        for &(base, size) in ranges.iter().chain(&mapped) {
            crate::run_end::heap_goes(base..base + size);
            crate::inspect::heap::forget_range(base, size);
        }
        freed += (heap.stats().1 + heap.metadata_bytes()) as u64;
        freed += mapped.iter().map(|&(_, size)| size as u64).sum::<u64>();
    }
    if base != 0 {
        crate::run_end::heap_goes(base as usize..base as usize + BLOCK_SIZE);
    }
    // A plain fork child keeps inherited PA heaps registered, including their static ranges.
    let retain_statics = heap.as_ref().is_some_and(|h| h.retains_statics_on_drop());
    drop(heap);
    // (before the block goes: the records name their domain by its address)
    if gives_back {
        let line = crate::domain_res::give_back_run(&[base]).line();
        if !line.is_empty() { eprintln!("relax domain: {id}: its end gave back{line}"); }
    }
    if let Some(goes) = BLOCK_GOES.get().filter(|_| base != 0) { goes(base); }
    if owns_block && !retain_statics {
        freed += block_committed(base);
        release(base);
    }
    drop(owned);
    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
    for (base, size) in ranges.into_iter().chain(mapped) {
        crate::run_end::leftovers::heap_gone(base, size);
    }
    drop((args, c_argv, threads, crates));
    // The process heap keeps what the domain's threads freed in their malloc arenas (free but
    // held, growing every cycle): hand it back before the stop completes.
    crate::memstat::trim();
    let mut ds = domains();
    let d = ds.iter_mut().find(|d| d.info.id == id).expect("reclaiming domain");
    d.thread_done = true;
    if matches!(d.info.state, DomainState::Compiling(_) | DomainState::Running) || d.cancel && !matches!(d.info.state, DomainState::Exited(_) | DomainState::Crashed(_)) {
        d.info.state = DomainState::Stopped;
    }
    let state = d.info.state.clone();
    FREED.fetch_add(freed, std::sync::atomic::Ordering::Relaxed);
    drop(ds);
    notify_state(id, &state);
    // A replacement must not start until the outgoing run's final observer returned. The
    // observer carries this id; delivering it later could close the replacement's HAL session.
    let mut ds = domains();
    if let Some(i) = ds.iter().position(|d| d.info.id == id) {
        ds[i].reclaiming = false;
        ds.prune_lease(i);
    }
    drop(ds);
    CHANGED.notify_all();
}

pub(crate) fn cancelled(id: DomainId) -> bool { domains().iter().find(|d| d.info.id == id).is_some_and(|d| d.cancel) }

/// The domains whose loader is at work (prepared, until its load ends: `compiling`), counted
/// where that flag changes.
static LOADING: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
fn count_loading(ds: &[Domain]) {
    LOADING.store(ds.iter().filter(|d| d.compiling).count(), std::sync::atomic::Ordering::Release);
}

/// Whether a domain is loading (its package graph to its main): background compiles that can
/// wait (MakepadOS's O3 prewarm) leave it the cores, the owner and the compiler front. Atomics only.
pub fn loading() -> bool {
    LOADING.load(std::sync::atomic::Ordering::Acquire) != 0
}

/// A background package load (the O3 prewarm's) leaves the program to the domains that load:
/// it takes its next crate once none is (Loading's drop wakes it). Idle as a compile job meanwhile.
fn wait_for_domain_loads() {
    if !loading() { return; }
    let _idle = crate::jit::JobIdle::enter();
    let mut ds = domains();
    while ds.iter().any(|d| d.compiling) { ds = ds.wait(); }
}
pub(crate) fn compile_phase(id: DomainId, phase: &str) -> Result<(), String> {
    if cancelled(id) { return Err("domain compilation cancelled".into()); }
    set_state(id, DomainState::Compiling(phase.into()));
    if cancelled(id) { return Err("domain compilation cancelled".into()); }
    Ok(())
}

// Keys are domain-local records, not OS keys that survive each restart. Domain 0 also owns
// keys for native callback threads; every ThreadData holds only its own values.
/// Per key: its destructor and whether it is late (domain_threads::key_create).
static TLS_KEYS: Mutex<Vec<(u64, Vec<Option<(usize, bool)>>)>> = Mutex::new(Vec::new());
pub(crate) fn tls_key_create(base: u64, dtor: usize, late: bool) -> u32 {
    let _kept = crate::zone_alloc::kept();
    let mut keys = TLS_KEYS.lock().unwrap_or_else(|e| e.into_inner());
    let i = match keys.iter().position(|k| k.0 == base) {
        Some(i) => i,
        None => { keys.push((base, Vec::new())); keys.len() - 1 }
    };
    let values = &mut keys[i].1;
    let key = values.len() as u32;
    values.push(Some((dtor, late)));
    key
}
pub(crate) fn tls_key_delete(base: u64, key: u32) {
    let mut keys = TLS_KEYS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, values)) = keys.iter_mut().find(|k| k.0 == base) {
        if let Some(k) = values.get_mut(key as usize) { *k = None; }
    }
}
pub(crate) fn tls_destructor(base: u64, key: u32) -> Option<(usize, bool)> {
    TLS_KEYS.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|k| k.0 == base)?.1.get(key as usize).copied().flatten()
}
pub(crate) fn forget_tls_keys(base: u64) {
    TLS_KEYS.lock().unwrap_or_else(|e| e.into_inner()).retain(|k| k.0 != base);
}

// ---- crate identity

/// A host with a revision covering the entire source tree and its writable
/// overlay installs this before boot reads any crate. Ordinary filesystems
/// without such a fence always revalidate the resident files.
type SourceVersions = fn() -> Option<(u64, u64)>;
static SOURCE_VERSIONS: std::sync::OnceLock<(SourceVersions, SourceEpoch)> = std::sync::OnceLock::new();

pub fn set_source_versions(read: SourceVersions) {
    SOURCE_VERSIONS.get_or_init(|| (read, SourceEpoch::new(read())));
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct SourceEpoch {
    versions: Option<(u64, u64)>,
    edits: u64,
    patch: u64,
}

impl SourceEpoch {
    fn new(versions: Option<(u64, u64)>) -> Self {
        Self { versions, edits: crate::reload::program_edits(), patch: crate::jit::patch_epoch() }
    }

    fn now() -> Self {
        Self::new(SOURCE_VERSIONS.get().and_then(|(read, _)| read()))
    }
}

/// Crates of the unit by identity: what loaded them (the boot, a domain start) recorded.
static LOADED: Mutex<Vec<LoadedCrate>> = Mutex::new(Vec::new());

struct LoadedCrate {
    ident: CrateLogicalId,
    sources: SourceEpoch,
    // What it read, as of the last load that shared it. Before the first only the
    // resident program owns the snapshot, and no consumer has accepted it.
    inputs: Option<Inputs>,
    krate: u32,
    /// The boot graph's: the program's own, shared with every load.
    boot: bool,
    /// No later load takes it (`retire_loaded`). The next revision still follows from its node.
    retired: bool,
    name: String,
    cfg: Vec<String>,
    path: String,
    // Dynamic declarations can share file paths with older revisions. Keep the
    // loader's diagnostics (including open imports) with the revision that owns them.
    errors: Option<Vec<String>>,
}

/// The boot graph's identities and their indices in the resident program. An embedded
/// host can prepare them alongside a recipe and discard them if the restore fails.
#[must_use]
pub struct BootCrates(Vec<LoadedCrate>);

impl BootCrates {
    /// `order` is topological. `crate_of` maps each graph node to its program index,
    /// or `u32::MAX` for a crate the program did not load.
    pub fn new(g: &crate::unitgraph::Graph, cfgs: &[crate::cfg::CfgSet], order: &[usize], crate_of: &[u32]) -> Self {
        // Embedded hosts prepare speculative records before loading a program.
        // On invalid input publish nothing. The package driver reports the error.
        Node::graph(g, cfgs, order).and_then(|nodes| Self::bind(g, cfgs, order, crate_of, nodes)).unwrap_or_else(|e| {
            eprintln!("relax: cannot register boot graph: {e}");
            Self(Vec::new())
        })
    }

    pub(crate) fn from_program(prog: &crate::program::Program, g: &crate::unitgraph::Graph, cfgs: &[crate::cfg::CfgSet],
        order: &[usize], crate_of: &[u32]) -> Result<Self, String> {
        let envs = crate_of.iter().map(|&k| prog.crates.get(k as usize)?.env().cloned())
            .collect::<Option<Vec<_>>>().ok_or("missing boot node environment")?;
        Self::bind(g, cfgs, order, crate_of, Node::from_envs(g, cfgs, order, envs)?)
    }

    fn bind(g: &crate::unitgraph::Graph, cfgs: &[crate::cfg::CfgSet], order: &[usize], crate_of: &[u32], nodes: Vec<Node>) -> Result<Self, String> {
        if crate_of.len() != nodes.len() { return Err("incomplete boot crate mapping".into()); }
        let mut seen = HashSet::new();
        let mut slots = HashSet::new();
        for &ci in order {
            if crate_of[ci] == u32::MAX { continue; }
            if !seen.insert(nodes[ci].logical) || !slots.insert(crate_of[ci]) {
                return Err("ambiguous boot crate binding".into());
            }
            if g.crates[ci].deps.iter().any(|(d, _)| crate_of[*d] == u32::MAX) {
                return Err(format!("unresolved boot dependencies of {}", g.crates[ci].name));
            }
        }
        let _kept = crate::zone_alloc::kept();
        let sources = SOURCE_VERSIONS.get().map_or_else(SourceEpoch::now, |&(_, boot)| boot);
        Ok(Self(order.iter().copied().filter(|&ci| crate_of[ci] != u32::MAX)
            .map(|ci| LoadedCrate { boot: true, ..loaded_crate(nodes[ci].logical, crate_of[ci], &g.crates[ci], &cfgs[ci], None, sources) }).collect()))
    }

    /// Publish once the program is loaded, before the first child can start.
    pub fn publish(self) {
        record_loaded(self.0);
    }
}

fn loaded_crate(ident: CrateLogicalId, krate: u32, c: &crate::crates::CrateUnit, cfg: &crate::cfg::CfgSet, errors: Option<&[String]>, sources: SourceEpoch) -> LoadedCrate {
    let mut set = cfg.set.clone();
    set.sort_unstable();
    LoadedCrate { ident, sources, inputs: None, krate, boot: false, retired: false, name: c.name.clone(), cfg: set, path: c.src_path.clone(), errors: errors.map(|e| e.to_vec()) }
}

fn record_loaded(records: impl IntoIterator<Item = LoadedCrate>) {
    let _kept = crate::zone_alloc::kept();
    let mut loaded = LOADED.lock().unwrap_or_else(|e| e.into_inner());
    for row in records {
        loaded.retain(|x| x.ident != row.ident);
        loaded.push(row);
    }
}

/// As if no app had run beside the boot app: every load from here on makes its own revision of each
/// crate the boot graph does not hold, so their functions compile again. What runs keeps the
/// revisions it has, and those stay in memory: code only grows. The boot graph's crates stay
/// shared, with the code apps had compiled of them. Returns how many crates it retired. Call it
/// off the owner, with no domain loading.
pub fn retire_loaded() -> usize {
    let retired = {
        let mut loaded = LOADED.lock().unwrap_or_else(|e| e.into_inner());
        loaded.iter_mut().filter(|row| !row.boot).map(|row| usize::from(!std::mem::replace(&mut row.retired, true))).sum()
    };
    let up = crate::run::running_unit() as usize;
    if up == 0 || retired == 0 { return retired; }
    // An instance over a new revision's type would else run the code its shape has already.
    crate::owner::call(crate::owner::Class::Program, || {
        // SAFETY: the running unit is pinned, and only the owner changes its shapes.
        let shapes = unsafe { &mut (*(up as *mut Unit)).shape_pool };
        let exemplars: Vec<_> = shapes.key_of_phys.keys().copied().collect();
        for slot in exemplars { shapes.evict_phys(slot); }
    });
    retired
}

/// Why a crate of the app's graph is loaded again when the unit has one of its name: the cfg
/// entries (features) that differ, a different source, or else a dependency (or env) that does.
fn namesake_diff(c: &crate::crates::CrateUnit, cfg: &crate::cfg::CfgSet) -> Option<String> {
    let mut set = cfg.set.clone();
    set.sort_unstable();
    let l = LOADED.lock().unwrap_or_else(|e| e.into_inner());
    let other = l.iter().rev().find(|x| x.name == c.name)?;
    if other.path != c.src_path {
        return Some(format!("{}: source {} vs {}", c.name, c.src_path, other.path));
    }
    let plus: Vec<&String> = set.iter().filter(|x| !other.cfg.contains(x)).collect();
    let minus: Vec<&String> = other.cfg.iter().filter(|x| !set.contains(x)).collect();
    if plus.is_empty() && minus.is_empty() {
        return Some(format!("{}: same cfg, a dependency or its env differs", c.name));
    }
    let f = |v: Vec<&String>| v.iter().map(|x| x.to_string()).collect::<Vec<_>>().join(" ");
    Some(format!("{}: cfg +[{}] -[{}]", c.name, f(plus), f(minus)))
}

// domain_tests keeps short handles to inspect the registry. Never use them
// for a production lookup, even when building the test harness.
#[cfg(test)]
fn test_handle(id: CrateLogicalId) -> u64 { u64::from_le_bytes(id.0.0[..8].try_into().unwrap()) }

#[cfg(test)]
impl PartialEq<u64> for CrateLogicalId {
    fn eq(&self, other: &u64) -> bool { test_handle(*self) == *other }
}

#[cfg(test)]
fn identities(g: &crate::unitgraph::Graph, cfgs: &[crate::cfg::CfgSet], order: &[usize]) -> Vec<u64> {
    Node::graph(g, cfgs, order).unwrap().iter().map(|n| test_handle(n.logical)).collect()
}

#[cfg(test)]
fn lookup_loaded(ident: u64) -> Option<u32> {
    let l = LOADED.lock().unwrap_or_else(|e| e.into_inner());
    let mut matches = l.iter().filter(|x| x.ident == ident);
    let krate = matches.next()?.krate;
    assert!(matches.next().is_none());
    Some(krate)
}

// ---- measurements

/// (resident set, proportional set) of the process in KB. Linux: /proc (statm, smaps_rollup);
/// macOS: the resident size and, as the proportional figure, the physical footprint (task_info,
/// what Activity Monitor shows); 0 where neither exists.
pub fn process_memory_kb() -> (u64, u64) {
    let rss = crate::memstat::resident() / 1024;
    let pss = std::fs::read_to_string("/proc/self/smaps_rollup")
        .ok()
        .and_then(|s| s.lines().find(|l| l.starts_with("Pss:")).and_then(|l| l.split_whitespace().nth(1).and_then(|x| x.parse::<u64>().ok())))
        .or_else(|| crate::memstat::footprint().map(|b| b / 1024))
        .unwrap_or(0);
    (rss, pss)
}

/// Where the process's memory sits, for the stop report: glibc malloc (in use / free but held /
/// mmapped), thread count, and the proportional set by mapping kind (the biggest ones).
pub fn process_breakdown() -> String {
    let mut out = String::new();
    #[cfg(target_os = "linux")]
    {
        #[repr(C)]
        struct MallInfo2 { arena: usize, ordblks: usize, smblks: usize, hblks: usize, hblkhd: usize, usmblks: usize, fsmblks: usize, uordblks: usize, fordblks: usize, keepcost: usize }
        extern "C" { fn mallinfo2() -> MallInfo2; }
        let m = unsafe { mallinfo2() };
        let kb = |x: usize| x / 1024;
        out.push_str(&format!("malloc_kb: arena={} in_use={} free_held={} mmapped={} | ", kb(m.arena), kb(m.uordblks), kb(m.fordblks), kb(m.hblkhd)));
        let (cc, cl, _) = crate::zone_alloc::compiler_stats();
        let (touched, slots, large, _) = crate::zone_alloc::compiler_detail();
        out.push_str(&format!("compiler_zone_kb: committed={} live={} small_touched={} small_slots={} large={} | ", cc / 1024, cl / 1024, touched / 1024, slots / 1024, large / 1024));
        let up = crate::run::running_unit();
        if !up.is_null() {
            let u = unsafe { &*up };
            out.push_str(&format!("unit: fns={} bodies={} consts={} statics={} body_deps={} files={} crates={} | ", u.fns.len(), u.bodies.len(), u.consts.len(), u.statics.len(), u.body_deps.len(), u.prog.files.len(), u.prog.crates.len()));
        }
        let threads = std::fs::read_to_string("/proc/self/status").ok()
            .and_then(|s| s.lines().find(|l| l.starts_with("Threads:")).and_then(|l| l.split_whitespace().nth(1).map(str::to_string)))
            .unwrap_or_default();
        let roll = std::fs::read_to_string("/proc/self/smaps_rollup").unwrap_or_default();
        let field = |n: &str| roll.lines().find(|l| l.starts_with(n)).and_then(|l| l.split_whitespace().nth(1).map(str::to_string)).unwrap_or_default();
        out.push_str(&format!("threads={threads} anon_kb={} file_rss_kb={} | pss_kb/size_kb x count by mapping: ", field("Anonymous:"), field("Rss:").parse::<u64>().unwrap_or(0).saturating_sub(field("Anonymous:").parse::<u64>().unwrap_or(0))));
        if let Ok(smaps) = std::fs::read_to_string("/proc/self/smaps") {
            let mut by: std::collections::HashMap<String, (u64, u64, u32)> = Default::default();
            let mut cur = String::new();
            // the unnamed anonymous regions (malloc arenas, thread stacks): size/resident kB, biggest resident first
            let mut anon: Vec<(u64, u64, String)> = Vec::new();
            let mut cur_size = 0u64;
            let mut cur_range = String::new();
            for l in smaps.lines() {
                let first = l.split_whitespace().next().unwrap_or("");
                if first.contains('-') && !first.ends_with(':') {
                    let mut it = l.split_whitespace();
                    let range = it.next().unwrap_or("");
                    let name = it.nth(4).unwrap_or("[anon]");
                    let (a, b) = range.split_once('-').unwrap_or(("0", "0"));
                    let size = u64::from_str_radix(b, 16).unwrap_or(0).saturating_sub(u64::from_str_radix(a, 16).unwrap_or(0)) / 1024;
                    cur = name.rsplit('/').next().unwrap_or(name).to_string();
                    cur_size = size;
                    cur_range = range.to_string();
                    let e = by.entry(cur.clone()).or_default();
                    e.1 += size;
                    e.2 += 1;
                } else if let Some(v) = l.strip_prefix("Pss:") {
                    let pss: u64 = v.split_whitespace().next().and_then(|x| x.parse().ok()).unwrap_or(0);
                    by.entry(cur.clone()).or_default().0 += pss;
                } else if let Some(v) = l.strip_prefix("Rss:") {
                    let rss: u64 = v.split_whitespace().next().and_then(|x| x.parse().ok()).unwrap_or(0);
                    if cur == "[anon]" && rss >= 1024 { anon.push((rss, cur_size, cur_range.clone())); }
                }
            }
            let mut v: Vec<_> = by.into_iter().collect();
            v.sort_unstable_by(|a, b| b.1 .0.cmp(&a.1 .0).then_with(|| a.0.cmp(&b.0)));
            for (n, (pss, size, count)) in v.into_iter().take(8) {
                out.push_str(&format!("{n}={pss}/{size}x{count} "));
            }
            anon.sort_by(|a, b| b.0.cmp(&a.0));
            out.push_str("| anon regions rss/size: ");
            for (rss, size, range) in anon.iter().take(24) { out.push_str(&format!("{rss}/{size}@{} ", range.split('-').next().unwrap_or(""))); }
        }
    }
    // elsewhere the OS's own figures (macOS: physical footprint, compressed, malloc zones)
    #[cfg(not(target_os = "linux"))]
    {
        out.push_str(&crate::memstat::process_rss().2);
    }
    out
}

/// Bytes resident on Unix (mincore), or committed on Windows (VirtualQuery).
pub fn block_committed(base: u64) -> u64 {
    if base == 0 { return 0; }
    #[cfg(unix)]
    {
        extern "C" {
            fn getpagesize() -> i32;
            fn mincore(addr: *mut u8, len: usize, vec: *mut u8) -> i32;
        }
        let page = unsafe { getpagesize() } as usize;
        let mut v = vec![0u8; BLOCK_SIZE / page];
        if unsafe { mincore(base as *mut u8, BLOCK_SIZE, v.as_mut_ptr()) } == 0 {
            return v.iter().filter(|b| **b & 1 != 0).count() as u64 * page as u64;
        }
    }
    #[cfg(windows)]
    {
        use crate::os::win32::{MemoryBasicInformation, VirtualQuery};
        let (mut at, end) = (base as usize, base as usize + BLOCK_SIZE);
        let mut committed = 0;
        while at < end {
            let mut info: MemoryBasicInformation = unsafe { std::mem::zeroed() };
            if unsafe { VirtualQuery(at as *const u8, &mut info, std::mem::size_of::<MemoryBasicInformation>()) } == 0 { break; }
            let next = (info.base as usize).saturating_add(info.region_size).min(end);
            if next <= at { break; }
            if info.state == crate::os::win32::MEM_COMMIT { committed += next - at; }
            at = next;
        }
        return committed as u64;
    }
    #[cfg(not(windows))]
    { let _ = base; 0 }
}

// ---- start

fn fail(id: DomainId, e: Vec<String>) -> Result<DomainId, Vec<String>> {
    if crate::run_state::observed() && !cancelled(id) {
        for error in &e { crate::run_state::diagnostic(Some(id), crate::diag::from_legacy(error, "run")); }
    }
    if cancelled(id) { set_state(id, DomainState::Stopped); return Ok(id); }
    else { set_state(id, DomainState::Crashed(e.first().cloned().unwrap_or_default())); }
    // The host can read these after the loader's compiler-thread guard has ended.
    Err(crate::zone_alloc::kept_clone(&e))
}

/// Starts an app as a domain of the running unit `up` (the `makepad run` unit, or any unit that
/// was set up as one): resolves its package with the code `makepad run` uses, loads the crates the
/// unit does not have yet (a crate is shared when its identity matches: `identities`), makes the
/// domain's static block, and runs the app's `main` on a thread of its own in that domain.
/// Returns once main is called; progress and the end are reported through `state` / the observer.
/// Host-native and privileged: only the host calls it.
pub fn start(up: *mut Unit, spec: AppSpec) -> Result<DomainId, Vec<String>> {
    let id = prepare(&spec)?;
    start_prepared(up, spec, id, None)
}

/// Registration is synchronous, so HAL stop cannot race ahead of the loader's first instruction.
pub fn prepare(spec: &AppSpec) -> Result<DomainId, Vec<String>> {
    register(spec, History::Resident)
}

/// Register a DevHub run before loading, including the case where loading
/// fails before a private unit can be attached. Pair with `release_lease`.
pub fn prepare_lease(spec: &AppSpec) -> Result<DomainId, Vec<String>> {
    register(spec, History::Lease)
}

fn register(spec: &AppSpec, history: History) -> Result<DomainId, Vec<String>> {
    let t0 = std::time::Instant::now();
    let id = {
        let mut d = domains();
        let id = spec.id.unwrap_or_else(|| d.iter().map(|x| x.info.id + 1).max().unwrap_or(1));
        // a relaunch starts the app again under its id: the ended run's record and block go
        if let Some(k) = d.iter().position(|x| x.info.id == id) {
            let old = &d[k];
            if id == 0 || old.compiling || old.reclaiming || !old.threads.is_empty() || old.info.base != 0 {
                return Err(vec![format!("domain {id} still owns its previous run ({})", owner_of(old))]);
            }
            d.remove(k);
        }
        d.push(Domain {
            history,
            info: DomainInfo { id, package: spec.package.clone(), parent: spec.parent, state: DomainState::Compiling("package graph".into()), base: 0, crates: 0, reused: 0, loaded: 0, new_crates: Vec::new(), resolve_ms: 0.0, load_ms: 0.0, spawn_ms: 0.0, first_frame_ms: None, threads: 0, thread_tids: Vec::new(), thread_names: Vec::new(), started_elapsed_ms: 0, arena_in_use: 0, arena_committed: 0, arena_detail: (0, 0, 0), arena_reserved: 0, static_committed: 0 },
            started: t0,
            args: spec.argv.clone().unwrap_or_else(|| std::iter::once(spec.package.clone().into_bytes()).chain(spec.args.iter().map(|a| a.clone().into_bytes())).collect()),
            c_argv: None,
            thread_done: false,
            main: 0,
            main_held: false,
            compiling: true, reclaiming: false, cancel: false, replaced: false, reported: false, threads: Vec::new(), unit: 0, owned: None, app: None, tail: None, heap: None,
        });
        count_loading(&d);
        id
    };
    Ok(id)
}

/// What a domain's previous run still holds, for the refusal to start it again.
fn owner_of(d: &Domain) -> String {
    let mut held = Vec::new();
    if d.compiling { held.push("its loader is still compiling".to_string()); }
    if d.reclaiming { held.push("its teardown is still running".to_string()); }
    if !d.threads.is_empty() {
        let names = d.threads.iter().take(8).map(|t| t.name.as_str()).collect::<Vec<_>>().join(", ");
        held.push(format!("{} threads still alive: {names}", d.threads.len()));
    }
    if held.is_empty() && d.info.base != 0 { held.push(format!("its memory is not reclaimed yet ({:?})", d.info.state)); }
    held.join("; ")
}

/// Why `id`'s previous run cannot hand over to a new one yet (None: it can, or there is none).
pub fn still_owned(id: DomainId) -> Option<String> {
    let d = domains();
    let old = d.iter().find(|x| x.info.id == id)?;
    (old.compiling || old.reclaiming || !old.threads.is_empty() || old.info.base != 0).then(|| owner_of(old))
}

pub fn loading_failed(id: DomainId, message: &str) {
    let _loading = Loading(id);
    let _ = fail(id, vec![message.into()]);
}
struct Loading(DomainId);
impl Drop for Loading {
    fn drop(&mut self) {
        let mut ds = domains();
        if let Some(d) = ds.iter_mut().find(|d| d.info.id == self.0) { d.compiling = false; }
        count_loading(&ds);
        teardown(ds, self.0);
        CHANGED.notify_all();
    }
}

fn start_prepared(up: *mut Unit, spec: AppSpec, id: DomainId, handoff: Option<crate::run::Handoff>) -> Result<DomainId, Vec<String>> {
    load_prepared(up, spec, id, handoff, None)
}

/// Start a prepared domain against the caller's pinned source view. Only the
/// resident session's compiler options cross into the new program.
pub fn start_prepared_lease(spec: AppSpec, id: DomainId, source_id: &str) -> Result<DomainId, Vec<String>> {
    let up = crate::run::running_unit();
    {
        let mut ds = domains();
        let Some(d) = ds.iter_mut().find(|d| id != 0 && d.info.id == id && d.compiling && d.info.base == 0
            && d.unit == 0 && d.owned.is_none() && d.info.package == spec.package && spec.id.is_none_or(|wanted| wanted == id))
            else { return Err(vec!["unprepared lease domain".into()]); };
        d.unit = up as usize;
    }
    if up.is_null() || !sealed_source(source_id) {
        let _loading = Loading(id);
        return fail(id, vec!["a lease needs a running host and a sealed source".into()]);
    }
    load_prepared(up, spec, id, None, Some(source_id))
}

fn load_prepared(up: *mut Unit, mut spec: AppSpec, id: DomainId, handoff: Option<crate::run::Handoff>, source_id: Option<&str>) -> Result<DomainId, Vec<String>> {
    let loading = Loading(id);
    // a loader is a compile job: it waits outside the compiler phase while an allocator swap or
    // a fork holds the job gate
    let _job = crate::jit::compile_job();
    let _z = crate::zone_alloc::compiler_thread();
    if crate::preload::trace() { eprintln!("boot-trace: domain {id} start_prepared at t={:.1} ms", crate::clock::ms_since_start()); }
    if let Some(d) = domains().iter_mut().find(|d| d.info.id == id) { d.unit = up as usize; }
    let t0 = std::time::Instant::now();
    if cancelled(id) { return Ok(id); }
    let (boot_resolved, desktop_write) = match handoff {
        Some(crate::run::Handoff::Linked { root, slots, allocator }) => {
            if compile_phase(id, "main").is_err() { return Ok(id); }
            let _kept = crate::zone_alloc::kept();
            let upn = up as usize;
            let prepared = crate::owner::load(|| {
                // SAFETY: the loader pins the run. The seal binds the two
                // allocator shims in ABI order and the linker checked each slot.
                let u = unsafe { &*(upn as *const Unit) };
                let allocator = unsafe { ProgramAllocatorCtx::from_pool(u, allocator) }?;
                let entry = MainEntry::linked(u, slots, None);
                Ok::<_, String>((u.syms.dom0(), entry, allocator))
            });
            let (base, entry, allocator) = match prepared {
                Ok(x) => x,
                Err(e) => return fail(id, vec![e]),
            };
            crate::domain_res::make_room();
            let Some(heap) = ProgramHeap::new(base, allocator) else { return fail(id, vec!["reserving domain heap".into()]) };
            heap.install(&loading, base, true)?;
            if cancelled(id) { return Ok(id); }
            crate::layout::set_root_crate(root);
            crate::run_state::emit(crate::run_state::Event::Warm { domain: Some(id), warm: true });
            crate::reload::domain_loaded(None);
            crate::hot_failure::restored();
            return match launch_main(upn, id, base, entry, None, &spec.package, spec.around) {
                Ok(_) => Ok(id),
                Err(e) => fail(id, vec![e]),
            };
        }
        Some(crate::run::Handoff::Resolved(r, write)) => (Some(r), write),
        None => (None, None),
    };
    set_state(id, DomainState::Compiling("package graph".into()));
    let resident = source_id.is_none().then(resident_graph);
    let graph = source_id.map(|_| lease_graph());
    let sess = unsafe { crate::jit::unit_session(up) };
    let (sess, workspace) = if source_id.is_some() {
        lease_session(&sess)
    } else { (sess, crate::run::workspace_dir()) };
    let target_dir = crate::dirs::relax_dir().display().to_string();
    let std_dir = crate::std_dir();
    let from_boot = boot_resolved.is_some();
    let test_profile = match spec.test.as_ref().map(|target| target.select(&mut spec.cargo_flags)).transpose() {
        Ok(profile) => profile,
        Err(e) => return fail(id, vec![e]),
    };
    let resolved = match boot_resolved {
        Some(r) => r,
        None => match crate::run::resolve_package(&sess, &workspace, &spec.package, &spec.cargo_flags, &spec.units_json, &target_dir, &std_dir, crate::run::ResolveFor::Domain(id), false, test_profile.as_deref()) {
            Ok(r) => r,
            Err(crate::run::ResolveError::ProvidedChanged(change)) => {
                if source_id.is_some() { return fail(id, vec![format!("provided crate mismatch: {change:?}")]); }
                set_state(id, DomainState::Stopped);
                crate::reload::host::offer_provided(change, Some(id));
                return Ok(id);
            }
            Err(crate::run::ResolveError::Failed(e)) => return fail(id, vec![e]),
        },
    };
    let resolve_ms = t0.elapsed().as_secs_f64() * 1e3;
    if crate::preload::trace() { eprintln!("boot-trace: domain {id} resolved at t={:.1} ms ({resolve_ms:.1} ms)", crate::clock::ms_since_start()); }
    if compile_phase(id, "loading crates").is_err() { return Ok(id); }
    let crate::run::Resolved { g, order, cfgs, live_inputs, .. } = resolved;
    let t1 = std::time::Instant::now();
    let purpose = if let Some(target) = &spec.test {
        if !target.accepts(&g.crates[g.root]) {
            return fail(id, vec![format!("{} has no test harness for {target:?}", spec.package)]);
        }
        LoadFor::Tests(id)
    } else { LoadFor::Domain(id) };
    let mut loader = Loader { purpose, background: spec.background_load, served: None };
    let loaded = if source_id.is_some() {
        match lease_front(&sess, &workspace, &g, &order, &cfgs, purpose) {
            Ok((unit, loaded)) => {
                #[cfg(feature = "makepados")]
                let unit = {
                    let mut unit = unit;
                    if let Err(e) = attach_lease_cache(&mut unit.unit, &spec.package, crate::store::makepados_pool().clone()) {
                        if sess.options.verbose { eprintln!("relax domain: {} cache skipped: {e}", spec.package); }
                    }
                    unit
                };
                let mut ds = domains();
                let d = ds.iter_mut().find(|d| d.info.id == id).expect("prepared domain");
                d.owned = Some(unit);
                Ok(loaded)
            }
            Err(e) => Err(vec![e]),
        }
    } else {
        unsafe { load_nodes(up, &g, &order, &cfgs, &mut loader, !from_boot) }
    };
    drop(graph);
    drop(resident);
    let LoadedPackage { unit: up, root_crate: root, reused: n_reused, new_crates: new_names, crates, mut load_errors, .. } = match loaded {
        Ok(x) => x,
        Err(e) => return fail(id, e),
    };
    let upn = up as usize;
    if compile_phase(id, "link").is_err() { return Ok(id); }
    // Bring dynamically loaded domain crates under the running unit's disk cache and prelink
    // any pre-warmed O3 startup image recorded for `root` before entering `main`.
    let t_graph = std::time::Instant::now();
    let has_cache = if source_id.is_some() { None } else {
        crate::owner::load(|| unsafe { (*up).cache.as_ref().map(|c| !c.covers_crate(root)) })
    };
    let t_covers = std::time::Instant::now();
    let (mut t_reg, mut t_reg_yield) = (t_covers, t_covers);
    if let Some(needs_reg) = has_cache {
        if needs_reg {
            loader.yield_to_ui();
            if cancelled(id) { return Ok(id); }
            t_reg_yield = std::time::Instant::now();
            if let Err(e) = unsafe { crate::cache::register_for_domain(up, root, Some(id)) } {
                if crate::run::VERBOSE.load(std::sync::atomic::Ordering::Relaxed) {
                    eprintln!("relax domain: cache registration for {} skipped: {e}", spec.package);
                }
            }
            t_reg = std::time::Instant::now();
        }
        loader.yield_to_ui();
        if cancelled(id) { return Ok(id); }
        let t_pre = std::time::Instant::now();
        let prelinked = unsafe { crate::jit::prelink_crate_startup(up, root) };
        if prelinked.prelinked_slots > 0 && crate::run::VERBOSE.load(std::sync::atomic::Ordering::Relaxed) {
            eprintln!("relax domain: {} prelinked {} cached slots before main", spec.package, prelinked.prelinked_slots);
        }
        if crate::preload::trace() {
            let ms = |a: std::time::Instant, b: std::time::Instant| (b - a).as_secs_f64() * 1e3;
            eprintln!("boot-trace: domain {id} after load: covers {:.1}, yield {:.1}, register {:.1}, yield {:.1}, prelink {:.1} ms ({} slots)",
                ms(t_graph, t_covers), ms(t_covers, t_reg_yield), ms(t_reg_yield, t_reg), ms(t_reg, t_pre), ms(t_pre, std::time::Instant::now()), prelinked.prelinked_slots);
        }
    }
    if spec.test.is_some() {
        if compile_phase(id, "checking tests").is_err() { return Ok(id); }
        // Check the whole subject and its workspace dependencies, including unused bodies.
        // SAFETY: this loader holds the compile job and just loaded these indices into up.
        load_errors.extend(unsafe { crate::check::check_domain_crates(up, &crates) });
        if !load_errors.is_empty() { return fail(id, load_errors); }
    }
    crate::run_state::emit(crate::run_state::Event::Warm { domain: Some(id), warm: new_names.is_empty() });
    let load_ms = t1.elapsed().as_secs_f64() * 1e3;
    if crate::preload::trace() { eprintln!("boot-trace: domain {id} loaded ({load_ms:.1} ms) at t={:.1} ms", crate::clock::ms_since_start()); }
    // (a test domain checked its crates since: back to linking)
    if cancelled(id) || spec.test.is_some() && compile_phase(id, "link").is_err() { return Ok(id); }
    let t2 = std::time::Instant::now();
    // the libraries the new crates link; the native library's callbacks are the fns of the
    // domain's crates (its root and what that depends on)
    // SAFETY: this domain's compile job keeps the running unit live.
    let linked = unsafe { crate::run::link_domain_libraries(up, root, &g) };
    let (_, missing, callbacks) = match linked {
        Ok(linked) => linked,
        Err(error) => {
            eprintln!("relax domain: {error}");
            return fail(id, vec![error]);
        }
    };
    let t_linked = std::time::Instant::now();
    if let Err(error) = crate::owner::load(|| crate::run::bind_native_callbacks(unsafe { &*(upn as *const Unit) }, &callbacks, Some(id))) {
        eprintln!("relax domain: {error}");
        return fail(id, vec![error]);
    }
    if !missing.is_empty() && crate::run::VERBOSE.load(std::sync::atomic::Ordering::Relaxed) {
        eprintln!("relax domain: libraries not found: {:?}", missing);
    }
    // the macro world only the load needed goes again (hot reload and later loads rebuild it). It
    // goes in a pause of the compile jobs, which the launch does not wait for
    if source_id.is_none() && crate::pmhost::world_alive() {
        let _ = crate::run_threads::spawn("run-trim", || {
            let _z = crate::zone_alloc::compiler_thread();
            if crate::jit::job_rows::after_long(std::time::Duration::from_millis(100)) && crate::pmhost::free_world() {
                crate::memstat::trim();
            }
        });
    }
    if compile_phase(id, "main").is_err() { return Ok(id); }
    let t_bound = std::time::Instant::now();
    let mut t_main = t_bound;
    let prepared = crate::owner::load(|| unsafe {
        if cancelled(id) { return Err("domain compilation cancelled".into()); }
        let u = &mut *(upn as *mut Unit);
        if crate::run::app_domain() == Some(id) { crate::layout::set_root_crate(root); }
        let entry = if spec.test.is_some() {
            MainEntry::Tests(crate::harness::prepare_entry(u, root, false)?, crate::zone_alloc::kept_clone(&spec.test_edit))
        } else {
            let main_def = crate::run::find_main(&u.prog, root).ok_or_else(|| format!("no `fn main` at the root of {}", spec.package))?;
            let fid = u.fn_id(crate::jit::FnKey::Inst(main_def, Vec::new()));
            crate::wasm_export::entry(u.wasm_export_id, fid);
            let entry = u.entry(fid);
            let (target, arg) = crate::run::main_call(u, main_def, entry)?;
            MainEntry::App(target, arg, desktop_write)
        };
        // Hosted domains share the unit's allocator shim. A different allocator in the hosted
        // package is already ignored by its JIT code.
        let allocator = ProgramAllocatorCtx::resolve(u)?;
        // Only a run op (`#[relax_api(run)]`) allocates in the program's heap, so only a program
        // that binds a crate with one is probed, or ever routes to its allocator. Any other
        // program, with whatever allocator, runs as it does without provided crates, and its
        // allocator shims check nothing (Unit::routes_allocator).
        let probe = u.routes_allocator;
        t_main = std::time::Instant::now();
        Ok::<_, String>((entry, create_block(u, Some(root))?, allocator, probe))
    });
    if crate::preload::trace() {
        let ms = |a: std::time::Instant, b: std::time::Instant| b.saturating_duration_since(a).as_secs_f64() * 1e3;
        eprintln!("boot-trace: domain {id} main prepared at t={:.1} ms (libraries {:.1}, callbacks {:.1}, main {:.1}, statics {:.1} ms)", crate::clock::ms_since_start(),
            ms(t2, t_linked), ms(t_linked, t_bound), ms(t_bound, t_main), ms(t_main, std::time::Instant::now()));
    }
    let (entry, base, allocator, probe) = match prepared {
        Ok(x) => x,
        Err(e) => return fail(id, vec![e]),
    };
    // the domain's arena is program memory: the kept heap
    let heap = match ProgramHeap::new(base, allocator.filter(|_| probe)) {
        Some(h) => h,
        None => { destroy(base); return fail(id, vec!["reserving domain heap".into()]); }
    };
    heap.install(&loading, base, probe)?;
    {
        let mut d = domains();
        if let Some(x) = d.iter_mut().find(|x| x.info.id == id) {
            x.info.crates = g.crates.len();
            x.info.reused = n_reused;
            x.info.loaded = new_names.len();
            x.info.new_crates = crate::zone_alloc::kept_clone(&new_names);
            x.info.resolve_ms = resolve_ms;
            x.info.load_ms = load_ms;
            x.info.spawn_ms = t2.elapsed().as_secs_f64() * 1e3;
        }
    }
    if cancelled(id) { return Ok(id); }
    if crate::run::app_domain() == Some(id) {
        crate::reload::domain_loaded(live_inputs.map(crate::reload::PendingInputs::finish));
        // a restarted run's app is in, its state handed over: the restart completed
        crate::hot_failure::restored();
    }
    // the domain's main thread (its name, its handle) is process state
    if crate::preload::trace() { eprintln!("boot-trace: domain {id} launching at t={:.1} ms", crate::clock::ms_since_start()); }
    let launched = crate::zone_alloc::kept_with(|| launch_main(upn, id, base, entry, Some(root), &spec.package, spec.around.clone()));
    if let Err(e) = launched {
        return fail(id, vec![e]);
    }
    Ok(id)
}

enum MainEntry {
    App(u64, u64, Option<crate::cache::pool_runtime::desktop::DesktopWrite>),
    Tests(Box<crate::harness::Prepared>, Option<(u64, Vec<String>)>),
    Pooled { token: Option<std::sync::mpsc::Receiver<u64>>, ctors: Vec<u64>, target: u64, arg: u64 },
}

// std::relax::test's C ABI. Only a host with a next callback gets the
// per-test results. A leased harness returns after one complete table so
// a new save can run in a fresh unit without the process-wide CLI session.
#[repr(C)]
struct HarnessTable {
    rows: *mut HarnessTest,
    len: usize,
    code: i32,
    next: usize,
}

#[repr(C)]
struct HarnessTest {
    name: *const u8,
    name_len: usize,
    run: usize,
    start: usize,
    ignore: u32,
    should_panic: u32,
    expected: *const u8,
    expected_len: usize,
    file: *const u8,
    file_len: usize,
    line: u32,
    col: u32,
    result: u32,
    selected: u32,
    eligible: u32,
}

extern "C" fn tests_done(_: *mut HarnessTable, _: f64) -> u32 { 0 }

impl HarnessTable {
    fn verdict(table: Option<&Self>, id: DomainId, token: u64, edit: Option<&(u64, Vec<String>)>, time: std::time::Duration, code: i32, unmatched: bool) {
        use crate::inspect::json_str;
        let rows = match table {
            // SAFETY: the completed harness's rows and their name buffers are
            // owned by Prepared, which outlives this call.
            Some(t) => unsafe { std::slice::from_raw_parts(t.rows, t.len) },
            // An early exit need not have joined the other test workers.
            None => &[],
        };
        let mut passed = 0usize;
        let mut ignored = 0usize;
        let mut failures = Vec::new();
        for row in rows {
            match row.result {
                1 => passed += 1,
                2 => {
                    // SAFETY: the same repr(C) table provides both name fields.
                    let name = unsafe { std::slice::from_raw_parts(row.name, row.name_len) };
                    failures.push(json_str(&String::from_utf8_lossy(name)));
                }
                3 => ignored += 1,
                _ => {}
            }
        }
        let ran = passed + failures.len();
        if table.is_none() {
            failures.push(json_str(&format!("test harness exited with status {code} before reporting results")));
        } else if code != 0 && failures.is_empty() {
            failures.push(json_str(&format!("test harness exited with status {code}")));
        }
        let failed = failures.len();
        let group = edit.map_or(0, |e| e.0);
        let restarted = edit.is_some();
        let paths = edit.map_or_else(|| json_str("initial"), |(_, files)| {
            format!("[{}]", files.iter().map(|p| json_str(p)).collect::<Vec<_>>().join(","))
        });
        let ms = time.as_secs_f64() * 1e3;
        let fields = format!(r#""domain":{id},"edit":{paths},"group":{group},"restarted":{restarted},"ran":{ran},"passed":{passed},"failed":{failed},"ignored":{ignored},"failures":[{}],"ms":{ms},"unmatched":{unmatched},"selected":"all","skipped":0"#, failures.join(","));
        crate::inspect::events::emit("testverdict", &format!("domain-{id}-{token}"), &fields);
        println!("testverdict group={group} ran={ran} passed={passed} failed={failed} ms={ms:.1} selected=all skipped=0 restarted={restarted} domain={id}");
    }
}

impl MainEntry {
    fn linked(u: &Unit, slots: jit::BootSlots, token: Option<std::sync::mpsc::Receiver<u64>>) -> Self {
        let main = u.entry(slots.main);
        let (target, arg) = slots.lang.map_or((main, 0), |lang| (u.entry(lang), main));
        let ctors = slots.ctors.into_iter().map(|slot| u.entry(slot)).collect();
        Self::Pooled { token, ctors, target, arg }
    }
}

fn reserve_main(d: &mut Domain, unit: usize, name: String) -> u64 {
    let token = NEXT_THREAD.fetch_add(1, Ordering::Relaxed);
    // A private child still belongs to the parent for end_run.
    if d.owned.is_none() { d.unit = unit; }
    d.main = token;
    d.threads.push(DomainThread::new(token, name, 0, 0));
    token
}

/// `root`: the program crate whose constructors run before its main (None: an entry that is no
/// program's main, or a sealed launch with its own constructor list).
fn launch_main(upn: usize, id: DomainId, base: u64, mut entry: MainEntry, root: Option<u32>, package: &str, around: Option<Around>) -> Result<std::thread::JoinHandle<()>, String> {
    if crate::run::app_domain() == Some(id) {
        // (its block and heap are in the registry: a native thread's call finds them from now)
        RUN_SCOPE.store(foreign_scope_of(base), std::sync::atomic::Ordering::Release);
    }
    let name = format!("domain-{id}-{package}");
    let (token, lease) = if matches!(entry, MainEntry::Pooled { token: Some(_), .. }) {
        (0, false)
    } else {
        let mut ds = domains();
        let d = ds.iter_mut().find(|d| d.info.id == id && d.info.base == base).ok_or("missing domain")?;
        (reserve_main(d, upn, name.clone()), d.owned.as_ref().is_some_and(|o| o.lease.is_some()))
    };
    let view = if lease { crate::vfs::source() } else { None };
    let spawned = std::thread::Builder::new().name(name).stack_size(64 << 20).spawn(move || {
        let _view = view.map(crate::vfs::bind_source);
        // A private launch can still roll back, including on thread creation
        // failure. No pointer into it may be used before the loader commits.
        let token = match &entry {
            MainEntry::Pooled { token: Some(token), .. } => match token.recv() { Ok(t) => t, Err(_) => return },
            _ => token,
        };
        crate::jit::ensure_altstack();
        if crate::run::app_domain() == Some(id) {
            crate::jit::MAIN_TID.store(crate::jit::current_thread_id(), std::sync::atomic::Ordering::Relaxed);
            // the app's main thread at the QoS a native app's main thread has (macOS: user-
            // interactive; AppKit gives it to the process main thread, which under makepad run
            // is the HAL's). At the default QoS the scheduler moved the race's UI thread to the
            // efficiency cores 20-25% of the time whenever the performance cores were busy
            // (ARMIPC, mini); a native app's never goes there.
            makepad_cpu_budget::set_ui_thread();
        }
        let up = upn as *mut Unit;
        relax_domain_enter(base, token);
        // the domain's main thread runs the program: its signal handlers run here (os/progsig.rs)
        let _program = crate::os::program_thread();
        let mut reported = false;
        let mut test_start = None;
        let mut run = || {
            // A stop between spawning and entry must never run app code.
            {
                let mut ds = domains();
                let d = ds.iter_mut().find(|d| d.info.id == id).expect("starting domain");
                if d.cancel { return; }
                d.info.state = DomainState::Running;
            }
            notify_state(id, &DomainState::Running);
            // the platform's start code runs the program's constructors before its main (sections.rs)
            if let Some(root) = root {
                if let Err(e) = unsafe { crate::sections::run_constructors(up, root, Some(base)) } {
                    end(id, DomainState::Crashed(e));
                    return;
                }
            }
            if let MainEntry::Pooled { ctors, .. } = &entry {
                for &ctor in ctors {
                    // SAFETY: the sealed entry list was validated before the
                    // registration that pins this Unit for the entire call.
                    if let Err(p) = unsafe { jit::call_jit_in(up, base, ctor, 0) } {
                        end(id, DomainState::Crashed(format!("constructor {}: {}", p.kind, p.message)));
                        return;
                    }
                }
            }
            if crate::run::app_domain() == Some(id) { crate::first_frame::main_entered(); }
            let (target, arg) = match &mut entry {
                MainEntry::App(target, arg, write) => {
                    // Constructors and the domain's graph handoff precede
                    // the background writer's read of the running front.
                    if let Some(write) = write.take() { write.start(); }
                    (*target, *arg)
                }
                MainEntry::Pooled { target, arg, .. } => (*target, *arg),
                MainEntry::Tests(tests, _) => {
                    let entry = tests.entry();
                    if lease {
                        // SAFETY: this is std::relax::test::main's table,
                        // exclusively held here before the JIT call.
                        unsafe { (*(entry.1 as *mut HarnessTable)).next = tests_done as *const () as usize; }
                    }
                    entry
                }
            };
            let started = std::time::Instant::now();
            if lease && matches!(entry, MainEntry::Tests(..)) { test_start = Some(started); }
            match unsafe { crate::jit::call_jit_in(up, base, target, arg) } {
                Ok(_) => {
                    let code = match &entry {
                        MainEntry::App(..) | MainEntry::Pooled { .. } => 0,
                        MainEntry::Tests(tests, edit) => {
                            let (code, unmatched) = tests.result();
                            if lease && matches!(state(id), Some(DomainState::Running)) {
                                // SAFETY: the JIT joined the test workers and
                                // returned. Prepared still owns every row.
                                let table = unsafe { &*(arg as *const HarnessTable) };
                                HarnessTable::verdict(Some(table), id, token, edit.as_ref(), started.elapsed(), code, unmatched);
                                reported = true;
                            }
                            code
                        }
                    };
                    end(id, DomainState::Exited(code));
                }
                // `process::exit` on the domain's thread (exit_current) already ended it
                Err(p) if p.kind == EXIT_KIND => {}
                Err(p) if p.kind == jit::RUN_ENDED_KIND => end_on_quit(id),
                Err(p) => end(id, DomainState::Crashed(format!("{}: {}", p.kind, p.message))),
            }
        };
        // the program's main runs on a program stack (large, lazily committed, guarded)
        crate::stack::on_program_stack(crate::jit::program_stack_changed, || {
            match &around {
                Some(a) => a(&mut run),
                None => run(),
            }
            if lease { drain_lease_tls(up, base); }
        });
        // A held lease parks after this thread ends. Its watcher needs a
        // terminal event even when the harness never returned its table.
        if let MainEntry::Tests(_, edit) = &entry {
            if lease && !reported && !cancelled(id) {
                match state(id) {
                    Some(DomainState::Exited(code)) => {
                        let time = test_start.map(|t| t.elapsed()).unwrap_or_default();
                        HarnessTable::verdict(None, id, token, edit.as_ref(), time, code, false);
                        if code == 0 { set_state(id, DomainState::Exited(101)); }
                    }
                    Some(DomainState::Crashed(why)) => {
                        let key = format!("domain-{id}-{token}");
                        let group = edit.as_ref().map_or(0, |e| e.0);
                        let reason = crate::inspect::json_str(&why);
                        crate::inspect::events::emit("jiterror", &key, &format!(r#""domain":{id},"group":{group},"record":"{key}","reason":{reason}"#));
                    }
                    _ => {}
                }
            }
        }
        _program.end_with_thread();
    });
    match spawned {
        Ok(h) => Ok(h),
        Err(e) => { thread_finished(base, token); Err(format!("starting the domain's thread: {e}")) }
    }
}

/// The kind of the `PanicInfo` a domain thread's `process::exit` leaves with (the code is its message).
pub(crate) const EXIT_KIND: &str = "domain exit";

// Shutdown can abandon a cold call before main returns. The host still needs
// the exit notification unless it initiated the stop and owns teardown.
fn end_on_quit(id: DomainId) {
    if jit::QUIT_SEEN.load(Ordering::Acquire) && !cancelled(id) {
        end(id, DomainState::Exited(0));
    }
}

/// The domain ends in `st` (exited or crashed); a domain that already ended keeps its first end.
fn end(id: DomainId, st: DomainState) {
    if crate::run::app_domain() == Some(id) {
        crate::first_frame::app_ended();
        if crate::hot_failure::replacement_running() {
            if let DomainState::Crashed(why) = &st { crate::hot_failure::restart_failed(why); }
        }
    }
    if matches!(state(id), Some(DomainState::Compiling(_) | DomainState::Running)) {
        set_state(id, st);
    }
}

/// The app domain whose block is `base` (None: the compile domain, or none).
pub(crate) fn id_of_base(base: u64) -> Option<DomainId> {
    if base == 0 {
        return None;
    }
    domains().iter().find(|d| d.info.base == base && d.info.id != 0).map(|d| d.info.id)
}

/// The id of the app domain whose block is the calling thread's (None: the compile domain, or a
/// thread that is in none).
pub(crate) fn current_app_domain() -> Option<DomainId> {
    let base = current();
    domains().iter().find(|d| d.info.base == base && d.info.id != 0).map(|d| d.info.id)
}

/// `std::process::exit(code)` on a thread of an app domain ends that domain, not the process:
/// the domain is Exited(code) and the thread leaves its run (the frames' cleanups do not run, as
/// for an exit). Every recovery point on the way (the program's catch_unwind, rt_catch_panic)
/// passes the exit on to the next one, up to the thread's start: an exit is never contained. The
/// run's own app domain ending ends the process from the host (with `code`), so the program's
/// atexit handlers run here first, as exit() runs them. False on any other thread: the caller
/// exits the process.
pub(crate) fn exit_current(code: i32) -> bool {
    let Some(id) = current_app_domain() else { return false };
    if crate::run::app_domain() == Some(id) {
        crate::os::proc::run_program_atexit();
    }
    // (the host keeps both longer than the app's heap is there)
    let _kept = crate::zone_alloc::kept();
    end(id, DomainState::Exited(code));
    crate::jit::leave_thread(EXIT_KIND, code.to_string())
}

/// `std::process::abort()` or a refused allocation on a thread of an app beside its host ends that
/// app, not the process: it crashed for `why`, and the thread leaves its run as for an exit. False
/// where the process is the app's own (a plain run, a fork's child) and on a thread in no app: the
/// caller aborts the process. The app a loader booted (domain 0 with a unit, `run_boot_main`) is
/// beside it too: the loader's services go on.
pub(crate) fn abort_current(why: &str) -> bool {
    if crate::owner::in_fork_child() { return false; }
    // The host keeps the reason longer than the app's heap is there, and that heap may be full.
    let _kept = crate::zone_alloc::kept();
    let (base, own) = (current(), crate::run::app_domain());
    let id = domains().iter().find(|d| base != 0 && d.info.base == base && match d.info.id {
        0 => d.unit != 0,
        id => d.app.is_some() || own != Some(id),
    }).map(|d| d.info.id);
    let Some(id) = id else { return false };
    end(id, DomainState::Crashed(why.to_string()));
    crate::jit::leave_thread(EXIT_KIND, "134".into())
}

/// A compile error or fault the run cannot go on past (`COMPILE_ERRORS_FATAL`): in an app domain
/// it crashes that domain only. False on any other thread: the caller ends the process.
pub(crate) fn crash_current(msg: &str) -> bool {
    let Some(id) = current_app_domain() else { return false };
    end(id, DomainState::Crashed(msg.to_string()));
    true
}

/// App `id` runs in a unit of its own (`run::start_linked_app`): it can crash alone, and its host ends
/// what is left of it (`end_app`).
pub(crate) fn runs_alone(id: DomainId) -> bool {
    domains().iter().any(|d| d.info.id == id && id != 0 && d.app.is_some())
}

/// App `id` cannot go on (`runs_alone`, or its host gives it up): its host hears why.
pub fn crash(id: DomainId, why: &str) {
    end(id, DomainState::Crashed(why.to_string()));
}

/// Whether the calling thread runs an app domain (not the process's own app).
pub(crate) fn in_app_domain() -> bool {
    current_app_domain().is_some()
}

/// Waits for compilation, all registered threads and reclamation to finish.
pub fn wait_thread_done(id: DomainId) {
    let mut ds = domains();
    let Some(started) = ds.iter().find(|d| d.info.id == id).map(|d| d.started) else { return };
    while let Some(d) = ds.iter_mut().find(|d| d.info.id == id && d.started == started) {
        let drained = !d.compiling && !d.reclaiming && d.threads.is_empty();
        if drained && d.info.base == 0 { return; }
        if let Some(lease) = d.owned.as_mut().and_then(|o| o.lease.as_mut()).filter(|_| !crate::owner::is_owner()) {
            lease.exit_waiter = true;
            if drained { return teardown(ds, id); }
        }
        ds = ds.wait();
    }
}

/// What a run holds for its pooled children: the generation it pinned and the
/// seal of the app it runs. A parent linked from the pool runs exactly this
/// launch; a cold parent compiled its front here and published it.
pub struct RunGeneration<'a, R: relax_pool_wire::PoolReader> {
    pub lease: &'a PoolGenerationLease<R>,
    pub seal: relax_pool_wire::recipe::AppSeal,
}

/// Start a prepared child from the running program's pool. The host supplies
/// the run's generation, the receiver seal for this package and a
/// source/overlay check. The child links from the newest generation under a
/// lease of its own; the run's hold stays as it is.
/// Before its entry the child links its startup pack. The startup cohort its last launch kept
/// under `cohort_root` (`<root>/startup/<app>.order`) links beside its `main`; every other body links on its own
/// demand, and after its first frame its tail links the rest in the background (`ChildTail`).
/// An error leaves the registration intact for `start_prepared_in_run`.
/// Run on the loader, outside owner and frontend locks.
pub fn start_pooled_in_run<R>(
    spec: &AppSpec, id: DomainId, run: RunGeneration<'_, R>, request: &PoolLinkRequest<'_>,
    demand: jit::PoolDemandRequest, cohort_root: Option<&std::path::Path>, source_current: impl Fn() -> bool,
) -> Result<DomainId, PoolLinkError>
where R: relax_pool_wire::PoolReader + Send + Sync + 'static, R::Lease: Send + Sync + 'static {
    use relax_pool_wire::PoolLease;
    let held = run.lease.selector().current;
    start_linked_in_run(spec, id, (run.seal, held), request, demand, cohort_root, source_current, |launched, demand| {
        // Background prewarm publishes children after the run pinned its
        // generation. The sealed recipe proves an image's sources and receiver.
        let newest = PoolGenerationLease::pin(run.lease.backend().0.clone())?
            .filter(|newest| newest.selector().current.generation > held.generation);
        jit::pool_link::stage_paged(newest.as_ref().unwrap_or(run.lease), launched, demand, || Ok(()))
    })
}

/// As [`start_pooled_in_run`], for a run that `seal`'s app of `archive` launched: the child is
/// another app of the same archive.
pub fn start_archived_in_run(
    spec: &AppSpec, id: DomainId, archive: &std::sync::Arc<crate::cache::pool_app::ReleaseArchive>, seal: relax_pool_wire::recipe::AppSeal,
    request: &PoolLinkRequest<'_>, demand: jit::PoolDemandRequest, cohort_root: Option<&std::path::Path>, source_current: impl Fn() -> bool,
) -> Result<DomainId, PoolLinkError> {
    start_linked_in_run(spec, id, (seal, jit::pool_link::archive_tuple(archive)), request, demand, cohort_root, source_current,
        |launched, demand| jit::pool_link::stage_archive(archive, launched, demand, || Ok(())))
}

/// `run`: the seal and generation of the run. `stage` maps the child's code.
fn start_linked_in_run<'r>(
    spec: &AppSpec, id: DomainId, run: (relax_pool_wire::recipe::AppSeal, relax_pool_wire::GenTuple), request: &PoolLinkRequest<'r>,
    demand: jit::PoolDemandRequest, cohort_root: Option<&std::path::Path>, source_current: impl Fn() -> bool,
    stage: impl FnOnce(&PoolLinkRequest<'r>, jit::PoolDemandRequest) -> Result<(jit::pool_link::PendingLaunch<'r>, ()), PoolLinkError>,
) -> Result<DomainId, PoolLinkError> {
    use PoolLinkError::{AppSealMismatch, Cancelled, Unsupported};
    let (run_seal, held) = run;
    let _pause = jit::pool_demand::pause_background_prelink();
    jit::pool_demand::quiet_after_launch();
    let _job = jit::compile_job();
    let _kept = crate::zone_alloc::kept();
    let parent = crate::run::running_unit();
    if parent.is_null() || id == 0 || crate::run::app_domain() == Some(id) || spec.test.is_some() || !spec.units_json.is_empty()
        || spec.id.is_some_and(|wanted| wanted != id) {
        return Err(Unsupported("pooled child domain"));
    }
    {
        let mut ds = domains();
        let d = ds.iter_mut().find(|d| d.info.id == id && d.compiling && d.info.base == 0
            && d.info.package == spec.package && d.info.parent == spec.parent).ok_or(Unsupported("unprepared domain"))?;
        if d.cancel { return Err(Cancelled); }
        d.unit = parent as usize;
    }
    // SAFETY: the loader registration keeps the run alive. Its session and
    // hydration gate are stable even while the parent attaches its front.
    let (gate, session) = unsafe { ((*std::ptr::addr_of!((*parent).hydrate)).clone(), jit::unit_session(parent)) };
    // A parent linked from the pool must run the run's own launch. A cold
    // parent has no bridge: its dispatch is this process's pool ABI.
    let parent_fence = match gate.pool_bridge() {
        Some(bridge) => {
            let launch = &bridge.boot.launch;
            if launch.seal != run_seal || launch.index != held || launch.source != request.source
                || launch.dispatch_abi != request.dispatch_abi || launch.routes_allocator != request.routes_allocator {
                return Err(AppSealMismatch);
            }
            Some(bridge.boot.current.clone())
        }
        None if request.dispatch_abi == crate::codegen_id::pool_abi().0 => None,
        None => return Err(AppSealMismatch),
    };
    let mut expected = run_seal;
    expected.key.app_id_digest = request.seal.key.app_id_digest;
    // Hold the parent's and the child's source clocks across each check and
    // the final commit, so an edit cannot land between them. The usual
    // receiver shares the parent's clock: one read avoids a recursive read
    // while an edit is queued. Other loaders can own a separate clock.
    let pin_source = || {
        let parent = parent_fence.as_ref().map(|f| f.try_read().map_err(|_| AppSealMismatch)).transpose()?;
        let child = if parent_fence.as_ref().is_some_and(|f| std::sync::Arc::ptr_eq(f, &request.current)) { None }
            else { Some(request.current.try_read().map_err(|_| AppSealMismatch)?) };
        if parent.as_deref().is_some_and(|s| *s != request.source) || child.as_deref().is_some_and(|s| *s != request.source)
            || !source_current() {
            return Err(AppSealMismatch);
        }
        Ok((parent, child))
    };
    if expected != request.seal || !std::sync::Arc::ptr_eq(&session, request.session)
        || request.host.abi_flags != demand.abi_flags || u64::from(demand.abi_flags) != expected.feature_flags {
        return Err(AppSealMismatch);
    }
    drop(pin_source()?);
    let started = std::time::Instant::now();
    let begun = jit::jit_obs().snapshot();
    let before = begun.counters;
    // Keep the pending TLS reservation until the heap, thread and final
    // source fence are ready. Never install a child as the default Unit.
    let stop = demand.cancel.clone();
    // The phases a linked child's launch shows between its package graph and its main: these
    // two, and the link's own between them (`link_phase`).
    compile_phase(id, "map").map_err(|_| Cancelled)?;
    let linking = Linking::new(id);
    // The child links from its launch's image for its whole run, as the image it entered: its
    // own source fence stays at the launch's (`pin_source` checks the shared one up to entry).
    let launched = PoolLinkRequest { current: std::sync::Arc::new(std::sync::RwLock::new(request.source)), ..*request };
    let (mut pending, ()) = stage(&launched, demand)?;
    drop(linking);
    compile_phase(id, "link").map_err(|_| Cancelled)?;
    pending.prelink_child(request.cancel)?;
    if stop.load(Ordering::Acquire) { return Err(Cancelled); }
    // Every root the child enters first (entry, main, lang item, constructors, callbacks) is
    // installed; an older or incomplete image falls back here, before any address escapes.
    pending.validate()?;
    let out = &mut pending.outcome;
    let u = &mut *out.unit;
    let bridge = u.hydrate.pool_bridge().ok_or(Unsupported("missing child bridge"))?;
    let installs = bridge.bodies().count();
    let generation = bridge.boot.launch.index.generation;
    let settle = jit::pool_demand::ChildSettle::prepare(u, cohort_root);
    let base = u.syms.dom0();
    let heap = ProgramHeap::new(base, None).ok_or(Unsupported("reserving domain heap"))?;
    crate::domain_res::make_room();
    let (release, token) = std::sync::mpsc::sync_channel(1);
    let slots = jit::BootSlots { main: out.main, lang: out.lang, ctors: std::mem::take(&mut out.ctors) };
    let entry = MainEntry::linked(u, slots, Some(token));
    let up = u as *mut Unit as usize;
    let thread = launch_main(up, id, base, entry, None, &spec.package, spec.around.clone()).map_err(PoolLinkError::Backend)?;
    let name = thread.thread().name().unwrap_or(&spec.package).to_owned();
    let token = {
        let _source = pin_source()?;
        let mut ds = domains();
        let d = ds.iter_mut().find(|d| d.info.id == id && d.compiling && d.info.base == 0).ok_or(Cancelled)?;
        if d.cancel || request.cancel.cancelled() || stop.load(Ordering::Acquire) || u.pool_stopped() { return Err(Cancelled); }
        d.owned = Some(OwnedUnit { unit: pending.commit().unit, lease: None });
        // (the unit's box moved, never the unit: `up` still names it)
        d.tail = settle.and_then(|settle| ChildTail::spawn(id, spec.package.clone(), up as *mut Unit, settle));
        d.heap = Some(heap);
        d.info.base = base;
        d.info.spawn_ms = started.elapsed().as_secs_f64() * 1e3;
        bind_compiles(id, base);
        reserve_main(d, parent as usize, name)
    };
    let loading = Loading(id);
    set_state(id, DomainState::Compiling("main".into()));
    let ended = jit::jit_obs().snapshot();
    let took = |t| ended.timing_ms(t) - begun.timing_ms(t);
    let after = ended.counters;
    eprintln!("[jit-obs] barrier=domain_entry domain={id} app={} boot_path=pool_v2 pool_gen={} source_gen={} frontend_requests={} frontend_hydrations={} fns_compiled={} legacy_reads={} legacy_mappings={} direct_installs={} link_ms={:.3} map_image_ms={:.3} place_ms={:.3} freeze_ms={:.3} prepare_ms={:.3} activate_ms={:.3}",
        spec.package, generation, request.source.sequence, after.frontend_requests.saturating_sub(before.frontend_requests),
        after.frontend_starts.saturating_sub(before.frontend_starts), after.fns_compiled.saturating_sub(before.fns_compiled),
        after.legacy_reads.saturating_sub(before.legacy_reads), after.legacy_mappings.saturating_sub(before.legacy_mappings),
        installs, started.elapsed().as_secs_f64() * 1e3, took(jit::ObsTiming::MapImage), took(jit::ObsTiming::Place),
        took(jit::ObsTiming::Freeze), took(jit::ObsTiming::Prepare), took(jit::ObsTiming::Activate));
    if release.send(token).is_err() { thread_finished(base, token); }
    drop(loading);
    Ok(id)
}

/// The host starts an app as a domain of the program `makepad run` booted (`start` on its unit).
pub fn start_prepared_in_run(spec: AppSpec, id: DomainId) -> Result<DomainId, Vec<String>> {
    // the run's boot, handed to its app domain's load, is over when this returns or unwinds: the
    // program started, or it will not (run.rs BOOT_IN_DOMAIN). Only the run's end clears the app
    // domain, and it waits for this.
    struct BootOver(DomainId);
    impl Drop for BootOver {
        fn drop(&mut self) {
            if crate::run::app_domain() == Some(self.0) { crate::run::domain_boot_over(); }
        }
    }
    let _boot = BootOver(id);
    let up = crate::run::running_unit();
    if up.is_null() { let _loading = Loading(id); return fail(id, vec!["no program is running".into()]); }
    // Take it before cancellation, so a relaunch always resolves its own package.
    let handoff = if crate::run::app_domain() == Some(id) { crate::run::take_handoff() } else { None };
    start_prepared(up, spec, id, handoff)
}
pub fn start_in_run(spec: AppSpec) -> Result<DomainId, Vec<String>> {
    let up = crate::run::running_unit();
    if up.is_null() {
        return Err(vec!["no program is running".to_string()]);
    }
    start(up, spec)
}

/// Package crates and entry roots resolved into a live unit for offline/background O3 cache
/// pre-warming without launching the app's `main`.
#[derive(Clone, Debug)]
pub struct PrewarmPackage {
    pub root_crate: u32,
    pub main_slot: u32,
    pub ctor_slots: Vec<u32>,
    pub crates_total: usize,
    pub crates_reused: usize,
    pub crates_loaded: usize,
}

/// A graph loaded into the resident program. The indices are valid only in that unit.
#[derive(Clone)]
pub struct LoadedPackage {
    pub root_crate: u32,
    pub(crate) unit: *mut Unit,
    pub(crate) crates: Vec<u32>,
    pub(crate) load_errors: Vec<String>,
    total: usize,
    reused: usize,
    new_crates: Vec<String>,
}

fn sealed_source(source_id: &str) -> bool {
    !source_id.is_empty() && crate::vfs::source().is_some_and(|view| view.identity() == source_id)
}

// Cargo configuration and the proc-macro registry are shared by the resolver.
// Resident loaders can share the graph. A lease gets a fresh registry even
// for macros with the same path and version. Release it before running main.
static GRAPHS: std::sync::RwLock<()> = std::sync::RwLock::new(());

/// Shares the resolver's state with the other resident loaders. Take it after a host lock
/// that serializes builds, and never twice on a thread. The caller's compile job is idle
/// while it waits.
pub fn resident_graph() -> std::sync::RwLockReadGuard<'static, ()> {
    let _idle = jit::JobIdle::enter();
    GRAPHS.read().unwrap_or_else(|e| e.into_inner())
}

/// Keeps every other loader and lease out while the resident registry itself is replaced.
/// Ordered as [`resident_graph`].
pub fn exclusive_graph() -> std::sync::RwLockWriteGuard<'static, ()> {
    let _idle = jit::JobIdle::enter();
    GRAPHS.write().unwrap_or_else(|e| e.into_inner())
}

struct LeaseGraph {
    _gate: std::sync::RwLockWriteGuard<'static, ()>,
    registry: Option<crate::macro_reg::Reg>,
    config: Vec<(String, String)>,
}

fn lease_graph() -> LeaseGraph {
    let gate = exclusive_graph();
    if crate::pmhost::world_alive() { crate::pmhost::free_world(); }
    LeaseGraph {
        _gate: gate,
        config: crate::crates::config_env(),
        registry: crate::macro_reg::REG.with(|cell| cell.take()),
    }
}

impl Drop for LeaseGraph {
    fn drop(&mut self) {
        if crate::pmhost::world_alive() { crate::pmhost::free_world(); }
        crate::crates::set_config_env(std::mem::take(&mut self.config));
        crate::macro_reg::REG.with(|cell| *cell.borrow_mut() = self.registry.take());
        // Revalidate native entries on the resident thread, outside the
        // caller's source scope. A failed verdict stays published as failed.
        if let Err(e) = crate::owner::load(crate::native_macros::prepare) {
            eprintln!("restoring resident proc macros: {e}");
        }
    }
}

fn lease_session(parent: &crate::Session) -> (std::sync::Arc<crate::Session>, String) {
    let workspace = crate::vfs::domain_env("RELAX_WORKSPACE").unwrap_or_else(crate::run::workspace_dir);
    let mut session = crate::Session { options: parent.options.clone(), runtime: parent.runtime.clone() };
    session.options.live = true;
    session.options.source_eager = true;
    (std::sync::Arc::new(session), workspace)
}

fn lease_config(workspace: &str) -> Result<Vec<(String, String)>, String> {
    let (mut config, _) = crate::resolve::cargo_env(workspace)?;
    // CrateEnv takes the first value, starting with Cargo metadata and
    // build-script outputs. Explicit launch variables are the last fallback.
    let view = crate::vfs::source().ok_or("missing lease source")?;
    config.extend(view.vars());
    Ok(config)
}

// Foreign symbols are interned once per Unit. The embedded host keeps its
// own environment and watcher, as does each other program in the process.
fn lease_imports(u: &Unit) {
    let bind = |name: &str, address: *const ()| {
        u.syms.intern(crate::syms::SymKind::Foreign(name.into()), address as usize as u64);
    };
    extern "C" fn live() -> bool { true }
    extern "C" fn on_patch(wake: usize) {
        jit::host_boundary("lease_on_patch", || {
            let base = current();
            if let Some(state) = domains().iter_mut().find(|d| d.info.base == base)
                .and_then(|d| d.owned.as_mut()?.lease.as_mut()) { state.wake = wake; }
        });
    }
    extern "C" fn patched(since: u64, buf: *mut u8, cap: usize) -> usize {
        jit::host_boundary("lease_patched", || {
            let base = current();
            let mut ds = domains();
            let Some(state) = ds.iter_mut().find(|d| d.info.base == base)
                .and_then(|d| d.owned.as_mut()?.lease.as_mut()) else { return 0 };
            let record = state.since(since);
            if !buf.is_null() && cap != 0 {
                // SAFETY: std::relax::patched supplies cap writable bytes.
                unsafe { std::ptr::copy_nonoverlapping(record.as_ptr(), buf, cap.min(record.len())); }
            }
            record.len()
        })
    }
    bind("__relax_live_edit_enabled", live as *const ());
    bind("__relax_on_patch", on_patch as *const ());
    bind("__relax_patched_files", patched as *const ());
    #[cfg(unix)]
    {
        bind("getenv", lease_env::getenv as *const ());
        bind("setenv", lease_env::setenv as *const ());
        bind("unsetenv", lease_env::unsetenv as *const ());
        bind("putenv", lease_env::putenv as *const ());
        bind("__relax_env_snapshot", lease_env::snapshot as *const ());
        bind("__relax_host_getenv", lease_env::host as *const ());
        bind("getcwd", lease_env::getcwd as *const ());
        bind("chdir", lease_env::chdir as *const ());
        bind("__relax_thread_spawn", lease_spawn as *const ());
    }
}

#[cfg(unix)]
mod lease_env {
    use std::ffi::{c_char, CStr, CString};
    use std::ptr::{null, null_mut};
    use relax_base::progenv;

    // As with libc, the caller's std::env lock spans copying a value.
    // Host and sibling writes cannot invalidate pointers into this table.
    #[derive(Default)]
    pub(super) struct Env {
        vars: std::collections::BTreeMap<Vec<u8>, CString>,
        snapshot: Option<Vec<u8>>,
        cwd: CString,
    }

    impl Env {
        pub(super) fn new(view: &dyn crate::vfs::ScopedVfs) -> Result<Self, String> {
            let cwd = CString::new(view.cwd()).map_err(|_| "invalid lease directory")?;
            let mut vars = std::collections::BTreeMap::new();
            for (name, value) in view.vars() {
                vars.insert(name.into_bytes(), CString::new(value).map_err(|_| "invalid lease environment")?);
            }
            Ok(Self { cwd, vars, snapshot: None })
        }

        fn change(&mut self, key: &[u8], value: Option<&[u8]>, overwrite: bool) -> i32 {
            if key.is_empty() || key.contains(&b'=') {
                crate::os::proc::set_last_error(22); // EINVAL
                return -1;
            }
            if overwrite || !self.vars.contains_key(key) {
                self.snapshot = None;
                match value {
                    Some(bytes) => { self.vars.insert(key.to_vec(), CString::new(bytes).expect("C string body")); }
                    None => { self.vars.remove(key); }
                }
            }
            0
        }
    }

    fn with<R>(missing: R, f: impl FnOnce(&mut Env) -> R) -> R {
        crate::jit::host_boundary("lease_env", || {
            let base = super::current();
            let mut ds = super::domains();
            ds.iter_mut().find(|d| d.info.base == base && base != 0)
                .and_then(|d| d.owned.as_mut()?.lease.as_mut()).map_or(missing, |state| f(&mut state.env))
        })
    }

    pub(super) extern "C" fn getenv(name: *const c_char) -> *const c_char {
        // SAFETY: the POSIX environment entry points receive C strings.
        with(null(), |env| env.vars.get(unsafe { CStr::from_ptr(name) }.to_bytes()).map_or(null(), |s| s.as_ptr()))
    }

    pub(super) extern "C" fn setenv(name: *const c_char, value: *const c_char, overwrite: i32) -> i32 {
        // SAFETY: both arguments are nul-terminated by the caller.
        with(-1, |env| unsafe { env.change(CStr::from_ptr(name).to_bytes(), Some(CStr::from_ptr(value).to_bytes()), overwrite != 0) })
    }

    pub(super) extern "C" fn unsetenv(name: *const c_char) -> i32 {
        // SAFETY: the caller passes a nul-terminated key.
        with(-1, |env| env.change(unsafe { CStr::from_ptr(name) }.to_bytes(), None, true))
    }

    pub(super) extern "C" fn putenv(entry: *mut c_char) -> i32 {
        // SAFETY: the caller supplies a nul-terminated NAME[=VALUE].
        let bytes = unsafe { CStr::from_ptr(entry) }.to_bytes();
        let Some(i) = bytes.iter().position(|&b| b == b'=') else { return unsetenv(entry) };
        with(-1, |env| env.change(&bytes[..i], Some(&bytes[i+1..]), true))
    }

    pub(super) extern "C" fn snapshot(out: *mut *const u8, len: *mut usize) {
        with((), |env| {
            let data = env.snapshot.get_or_insert_with(|| {
                let vars: Vec<_> = env.vars.iter().map(|(k, v)| (k.clone(), Some(v.as_bytes().to_vec()))).collect();
                progenv::encode(&vars)
            });
            // SAFETY: std provides writable slots and holds its read lock
            // through the copy, excluding the next set_var or remove_var.
            unsafe { *out = data.as_ptr(); *len = data.len(); }
        });
    }

    pub(super) extern "C" fn host(name: *const c_char) -> *const c_char {
        // std's virtual cwd is initialized separately from the program's
        // RELAX_WORKSPACE (the repository root) and from its mutable PWD.
        // SAFETY: host_var_os passes a nul-terminated key.
        if unsafe { CStr::from_ptr(name) }.to_bytes() == b"RELAX_WORKSPACE" {
            with(null(), |env| env.cwd.as_ptr())
        } else { getenv(name) }
    }

    pub(super) extern "C" fn getcwd(out: *mut c_char, len: usize) -> *mut c_char {
        extern "C" { fn malloc(n: usize) -> *mut std::ffi::c_void; }
        with(null_mut(), |env| {
            let bytes = env.cwd.as_bytes_with_nul();
            if len < bytes.len() && !(len == 0 && out.is_null()) {
                crate::os::proc::set_last_error(34); // ERANGE
                return null_mut();
            }
            // SAFETY: the caller supplied len writable bytes or asked the
            // runtime to allocate a buffer that can be released with free.
            unsafe {
                let out = if out.is_null() { malloc(bytes.len()).cast() } else { out };
                if !out.is_null() { std::ptr::copy_nonoverlapping(bytes.as_ptr(), out.cast(), bytes.len()); }
                out
            }
        })
    }

    pub(super) extern "C" fn chdir(_: *const c_char) -> i32 {
        // Virtual set_current_dir lives in the program's static block.
        // A real chdir would change the working directory of every lease.
        crate::os::proc::set_last_error(13); // EACCES
        -1
    }
}

// Keep CUR_UNIT selected through destructor dispatch. The ordinary thread
// exit hook still owns the registrations and releases them after the return.
fn drain_lease_tls(up: *mut Unit, base: u64) {
    extern "C" fn drain(_: u64) -> u64 {
        let base = current();
        let block = jit::tls_block();
        // SAFETY: this is the calling thread's block and no app frames remain.
        unsafe {
            let (registrations, _) = crate::domain_threads::finish_caught(block);
            // (the block it is in now: its first)
            crate::domain_threads::data(jit::tls_block()).registrations = registrations;
        }
        select(base);
        0
    }
    // SAFETY: the caller holds its thread registration until TLS exit.
    unsafe { let _ = jit::call_jit_in(up, base, drain as *const () as usize as u64, 0); }
}

#[cfg(unix)]
extern "C" fn lease_spawn(out: *mut u64, stack_size: usize, f: u64, arg: u64) -> i32 {
    struct Start {
        unit: *mut Unit,
        view: Option<std::sync::Arc<dyn crate::vfs::ScopedVfs>>,
        f: u64,
        arg: u64,
    }
    extern "C" fn run(start: *mut Start) {
        // SAFETY: spawn transferred this box to the registered thread.
        let Start { unit, view, f, arg } = *unsafe { Box::from_raw(start) };
        let _view = view.map(crate::vfs::bind_source);
        let base = current();
        // SAFETY: domain_threads registered the child in its parent's
        // domain before spawning. The registration pins the entry's Unit.
        if let Err(p) = unsafe { jit::call_jit_in(unit, base, f, arg) } {
            if p.kind != EXIT_KIND && p.kind != jit::RUN_ENDED_KIND {
                crash_current(&format!("{}: {}", p.kind, p.message));
            }
        }
        drain_lease_tls(unit, base);
    }
    let _kept = crate::zone_alloc::kept();
    let start = Box::into_raw(Box::new(Start { unit: jit::cur_unit(), view: crate::vfs::source(), f, arg }));
    let status = crate::domain_threads::spawn(out, stack_size, run as *const () as usize as u64, start as u64);
    if status != 0 {
        // SAFETY: no child took ownership when the native spawn failed.
        drop(unsafe { Box::from_raw(start) });
    }
    status
}

/// Graph identity covers Cargo metadata, cfg, aliases and dependency nodes.
/// The PoolV2 crate fingerprint supplies the source bytes. The view id only
/// authenticates the binding at admission. Launch variables are late inputs.
fn lease_envs(g: &crate::unitgraph::Graph, cfgs: &[crate::cfg::CfgSet], config: &[(String, String)],
    inputs: std::sync::Arc<crate::crates::LeaseInputs>) -> Result<Vec<std::sync::Arc<crate::crates::CrateEnv>>, String> {
    let mut envs = crate::crates::crate_envs(&g.crate_nodes(cfgs), config)?;
    for env in &mut envs {
        std::sync::Arc::get_mut(env).expect("new graph node").bind_lease(inputs.clone());
    }
    Ok(envs)
}

#[cfg(any(test, feature = "makepados"))]
pub mod lease_prewarm;

/// Build directly from the pinned graph. Neither LOADED nor a disk image
/// certified against the resident source fence can answer for this view.
fn lease_front(sess: &std::sync::Arc<crate::Session>, workspace: &str, g: &crate::unitgraph::Graph, order: &[usize],
    cfgs: &[crate::cfg::CfgSet], purpose: LoadFor) -> Result<(OwnedUnit, LoadedPackage), String> {
    let _fresh = crate::zone_alloc::compiler_fresh();
    let view = crate::vfs::source();
    if view.is_some() == matches!(purpose, LoadFor::Prewarm) { return Err("wrong source for lease graph".into()); }
    let simd = crate::std_simd_wanted(g.crates.iter().map(|c| c.src_path.as_str()));
    let overflow = cfgs.get(g.root).ok_or("missing lease root cfg")?.holds("overflow_checks");
    let std = crate::std_pre_crates(sess, simd, overflow);
    let std_count = std.len();
    let (pre, index) = crate::run::boot_crate_recipe(std, &g.crates, cfgs, order);
    let root = *index.get(g.root).filter(|&&k| k < pre.len()).ok_or("missing lease root")? as u32;
    let (mut config, _) = crate::resolve::cargo_env(workspace)?;
    let vars = view.as_ref().map(|v| v.vars()).unwrap_or_default();
    let inputs = std::sync::Arc::new(crate::crates::LeaseInputs::new(vars.clone()));
    let envs = lease_envs(g, cfgs, &config, inputs)?;
    config.extend(vars);
    crate::crates::set_config_env(config);
    let bindings: Vec<_> = order.iter().map(|&ci| (index[ci], envs[ci].clone())).collect();
    let prog = {
        let _single = crate::pmhost::SingleLoad::when(true);
        crate::cache::parse_boot_front(sess, &pre, &bindings, std_count, None, false, |_, _| {})?
    };
    let core = prog.prelude_crate.ok_or("missing core crate")?;
    let crates = crate::check::workspace_crates(&prog, root);
    let mut tcx = crate::tcx::Tcx::new();
    tcx.force_user_types = purpose.checking();
    tcx.collect_declarations(&prog);
    let lease = match view {
        Some(view) => Some(LeaseState {
            workspace: workspace.to_string(),
            registry: crate::macro_reg::REG.with(|r| r.borrow().clone().map(std::sync::Arc::new)),
            lease_id: view.env("MAKEPAD_DEVHUB_LEASE"),
            #[cfg(unix)]
            env: lease_env::Env::new(view.as_ref())?,
            ..Default::default()
        }),
        None => None,
    };
    let mut owned = OwnedUnit { unit: Unit::new_aux(prog, tcx, core), lease };
    let u = &mut owned.unit;
    u.hydrate.mark_ready();
    lease_imports(u);
    u.tcx.check_coherence(&u.prog);
    let mut load_errors = u.tcx.errors.clone();
    load_errors.extend_from_slice(boot_unit_errors(u));
    if !load_errors.is_empty() { return Err(load_errors.join("\n")); }
    let new_crates = order.iter().map(|&ci| g.crates[ci].name.clone()).collect();
    let loaded = LoadedPackage { root_crate: root, unit: u.as_mut(), crates, load_errors, total: order.len(), reused: 0, new_crates };
    Ok((owned, loaded))
}

/// Only the loader can attach pages, before the unit is shared with any
/// thread. A cold generation leaves ordinary demand compilation in place.
#[cfg(any(test, feature = "makepados"))]
fn attach_lease_cache<B: crate::cache::pool_runtime::LiveBackend>(u: &mut Unit, app: &str,
    publisher: std::sync::Arc<crate::cache::pool_publish::PoolPublisher<B>>) -> Result<(), String>
where B::Lease: Sync {
    let source = crate::vfs::source().ok_or("missing lease source")?;
    let config = crate::crates::config_env();
    if let Some(cache) = crate::cache::Cache::open_lease(u, publisher, app, source, &config)? {
        u.set_cache(cache);
    }
    Ok(())
}

/// The crates `makepad check` covers in a lease: the root, the other targets of its package and
/// the app crates of its graph (the scope run.rs sets for a check). The process's app scope and
/// workspace folder (check.rs `app_crates`, `workspace_crates`) are the resident program's.
fn lease_app_crates(prog: &crate::program::Program, root: u32, g: &crate::unitgraph::Graph, app_roots: &[String]) -> Vec<u32> {
    use crate::vfs::normalize_path as norm;
    let own_dir = &g.pkg[g.root].0;
    let own = (0..g.crates.len()).filter(|&c| g.bins.contains(&c) || g.pkg[c].0 == *own_dir).map(|c| norm(&g.crates[c].src_path));
    let roots: std::collections::HashSet<String> = app_roots.iter().cloned().chain(own).collect();
    (0..prog.crates.len() as u32).filter(|&k| {
        let c = &prog.crates[k as usize];
        k == root || (!c.proc_macro && !matches!(prog.syms.str(c.name), "core" | "alloc" | "std" | "proc_macro")
            && roots.contains(&norm(c.root_path())))
    }).collect()
}

/// Check a lease without handing an unpinned package or any compiler storage
/// to the caller. The private unit retires on success, error and unwind.
pub fn check_lease(package: &str, cargo_flags: &[String], source_id: &str) -> Result<Vec<String>, String> {
    let _job = jit::compile_job();
    let _z = crate::zone_alloc::compiler_thread();
    let parent = crate::run::running_unit();
    if parent.is_null() || !sealed_source(source_id) { return Err("a lease needs a running host and a sealed source".into()); }
    let graph = lease_graph();
    // SAFETY: the embedded host pins its resident unit for this job.
    let parent = unsafe { jit::unit_session(parent) };
    let (session, workspace) = lease_session(&parent);
    let result = (|| {
        let resolved = crate::run::resolve_package(&session, &workspace, package, cargo_flags, "",
            &crate::dirs::relax_dir().display().to_string(), &crate::std_dir(), crate::run::ResolveFor::Prewarm, true, None)
            .map_err(|why| match why {
                crate::run::ResolveError::ProvidedChanged(change) => format!("provided crate mismatch: {change:?}"),
                crate::run::ResolveError::Failed(e) => e,
            })?;
        let (owned, loaded) = lease_front(&session, &workspace, &resolved.g, &resolved.order, &resolved.cfgs, LoadFor::Check)?;
        drop(graph);
        let crates = lease_app_crates(&owned.unit.prog, loaded.root_crate, &resolved.g, &resolved.app_roots);
        // SAFETY: owned pins the unit and the crate indices belong to it.
        Ok(unsafe { crate::check::check_domain_crates(loaded.unit, &crates) })
    })();
    crate::zone_alloc::kept_clone(&result)
}

// The app may quit during a query or a patch. Register a hold on its code,
// heap and compiler front before dropping the registry lock.
struct LeasePin {
    up: *mut Unit,
    scope: Callback,
    token: u64,
    workspace: String,
    registry: Option<std::sync::Arc<crate::macro_reg::Reg>>,
    lease_id: Option<String>,
}

impl LeasePin {
    fn acquire(id: DomainId) -> Option<Self> {
        let mut ds = domains();
        let d = ds.iter_mut().find(|d| d.info.id == id && id != 0 && !d.cancel && !d.reclaiming
            && d.info.base != 0 && matches!(d.info.state, DomainState::Running))?;
        let owner = d.owned.as_mut()?;
        let lease = owner.lease.as_ref()?;
        let workspace = lease.workspace.clone();
        let registry = lease.registry.clone();
        let lease_id = lease.lease_id.clone();
        let up = &raw mut *owner.unit;
        let scope = Callback { id, base: d.info.base, started: d.started };
        let token = NEXT_THREAD.fetch_add(1, Ordering::Relaxed);
        d.threads.push(DomainThread::new(token, "lease inputs".into(), 0, 0));
        Some(Self { up, scope, token, workspace, registry, lease_id })
    }
}

impl Drop for LeasePin {
    fn drop(&mut self) { thread_finished(self.scope.base, self.token); }
}

/// Run one bounded pass on the job worker that will wait for this app to
/// exit. Keep the owner available while waiting for the first quiet frame.
/// Each compiler job ends before the registration can release the unit.
pub fn settle_lease(id: DomainId, stop: &AtomicBool, pressure: impl FnOnce() -> bool) -> usize {
    use jit::LeaseUpgrade;
    if crate::owner::is_owner() || stop.load(Ordering::Acquire) { return 0; }
    let started = {
        let mut ds = domains();
        let Some(d) = ds.iter_mut().find(|d| d.info.id == id && id != 0 && !d.cancel && !d.reclaiming) else { return 0 };
        let Some(lease) = d.owned.as_mut().and_then(|o| o.lease.as_mut()) else { return 0 };
        if std::mem::replace(&mut lease.settling, true) { return 0; }
        d.started
    };
    if child_settled(id, stop, CHILD_SETTLE_LATEST, || ()).is_none() || pressure() { return 0; }
    let Some(pin) = LeasePin::acquire(id) else { return 0 };
    if pin.scope.started != started { return 0; }
    let cancelled = || {
        // The baseline worker checks RAM and UI pressure for each body.
        // Leave the owner free to exit or reload, including under contention.
        if stop.load(Ordering::Acquire) { return true; }
        let Ok(ds) = DOMAINS.try_lock() else { return true };
        !ds.iter().any(|d| d.info.id == id && d.started == started && !d.cancel
            && matches!(d.info.state, DomainState::Running)
            && d.owned.as_ref().and_then(|o| o.lease.as_ref()).is_some_and(|l| l.revision == 0))
    };
    // SAFETY: this incarnation's registration pins compiler, dispatch and code
    // through all its owner turns. It is dropped after the pass, even on unwind.
    match unsafe { jit::upgrade_lease(pin.up, cancelled) } {
        LeaseUpgrade::Complete(n) | LeaseUpgrade::Interrupted(n) => n,
    }
}

/// Run a host operation against the private lease's dispatch table, statics
/// and heap. The registration pins all three through TLS destruction.
pub fn with_lease<R>(id: DomainId, f: impl FnOnce() -> R) -> Option<R> {
    let scope = {
        let ds = domains();
        let d = ds.iter().find(|d| d.info.id == id && id != 0 && d.info.base != 0)?;
        d.owned.as_ref()?.lease.as_ref()?;
        Callback { id, base: d.info.base, started: d.started }
    };
    scope.call(f)
}

/// The calling thread's private lease, excluding ordinary app and host domains.
/// Outside a domain it takes no lock: `inspect stacks` answers while a paused thread holds the registry.
pub fn current_lease() -> Option<DomainId> {
    let base = current();
    if base == 0 { return None; }
    domains().iter().find(|d| d.info.base == base && d.owned.as_ref().is_some_and(|o| o.lease.is_some()))
        .map(|d| d.info.id)
}

pub(crate) fn lease_engine() -> Option<(DomainId, std::sync::Arc<crate::inspect::engine_req::History>)> {
    let base = current();
    let ds = domains();
    let d = ds.iter().find(|d| d.info.base == base && base != 0)?;
    Some((d.info.id, d.owned.as_ref()?.lease.as_ref()?.engine.clone()))
}

/// OS thread id of the registered main thread, once it has entered.
pub fn main_tid(id: DomainId) -> Option<u64> {
    let ds = domains();
    let d = ds.iter().find(|d| d.info.id == id)?;
    d.threads.iter().find(|t| t.token == d.main && t.os_id != 0).map(|t| t.os_id)
}

/// The workspace-relative paths in this lease's running sources or includes.
pub fn lease_inputs(id: DomainId, paths: &[String]) -> Vec<String> {
    let Some(pin) = LeasePin::acquire(id) else { return Vec::new() };
    let _job = jit::compile_job();
    let front = jit::front_read("lease inputs");
    let prog = front.unit(pin.up).0;
    let asked: Vec<_> = paths.iter().map(|p| crate::vfs::normalize_path(&format!("{}/{p}", pin.workspace))).collect();
    let other: Vec<_> = asked.iter().filter(|p| prog.current_file_by_path(p, None).is_none()).cloned().collect();
    let missing = if other.is_empty() { other } else { crate::reload::include_unmatched(prog, &other) };
    paths.iter().zip(asked).filter(|(_, path)| !missing.contains(path)).map(|(p, _)| p.clone()).collect()
}

/// Apply a sealed ship-done delta. A host pins the new VFS around this call.
/// The desktop watcher and its process-wide current program remain untouched.
pub fn reload_lease(id: DomainId, paths: &[String]) -> Result<(), String> {
    let view = crate::vfs::source().ok_or("lease reload needs a source view")?;
    let _snapshot = view.snapshot().map(crate::vfs::bind_source);
    let mut changed = Vec::new();
    for path in paths {
        let path = std::path::Path::new(view.root()).join(path);
        let path = crate::vfs::normalize_path(&path.to_string_lossy());
        if crate::vfs::relative_path(&path, view.root()).is_none() || path.contains(['\n', '\r', '\0']) {
            return Err("invalid lease delta path".into());
        }
        if path.ends_with("/Cargo.toml") || path.ends_with("/Cargo.lock") {
            return Err("the package graph changed, restart the lease".into());
        }
        changed.push(path);
    }
    changed.sort_unstable();
    changed.dedup();
    if changed.is_empty() { return Ok(()); }
    let pin = LeasePin::acquire(id).ok_or("lease is not running")?;
    if pin.lease_id != view.env("MAKEPAD_DEVHUB_LEASE") || pin.workspace != view.root() {
        return Err("lease reload source mismatch".into());
    }
    let (up, scope) = (pin.up, pin.scope);
    let wake = {
        let _job = jit::compile_job();
        let _z = crate::zone_alloc::compiler_thread();
        let _graph = lease_graph();
        crate::macro_reg::REG.with(|r| *r.borrow_mut() = pin.registry.as_deref().cloned());
        crate::crates::set_config_env(lease_config(&pin.workspace)?);
        crate::native_macros::prepare()?;
        let (files, mut edits) = {
            let front = jit::front_read("lease reload");
            let prog = front.unit(up).0;
            let files = prog.current_source_files(|p| changed.binary_search_by(|s| s.as_str().cmp(p)).is_ok());
            let includes = crate::reload::include_edits(prog, &changed, &changed);
            (files, includes)
        };
        let mut sources = Vec::new();
        for path in &changed {
            if let Some(&file) = files.get(path) {
                let src = crate::vfs::read(path).map_err(|e| format!("reloading {path}: {e}"))?;
                edits.push(crate::reload::Edit { file, path: path.clone(), src });
            } else if path.ends_with(".rs") && crate::vfs::is_file(path) {
                let src = crate::vfs::read(path).map_err(|e| format!("reloading {path}: {e}"))?;
                sources.push(crate::reload::Edit { file: u32::MAX, path: path.clone(), src });
            }
        }
        if !edits.is_empty() {
            #[cfg(any(test, feature = "makepados"))]
            crate::owner::call(crate::owner::Class::Program, || {
                // SAFETY: the pin keeps this private unit alive through the owner turn.
                if let Some(cache) = unsafe { &mut (*up).cache } { cache.invalidate_lease(); }
            });
            // SAFETY: pin owns a registration and the file indices are from
            // this unit. Use the transaction without the global watcher log.
            let out = unsafe { crate::reload::apply_with_sources(up, edits, &sources) };
            if out.rung != crate::reload::Rung::Patch {
                return Err(crate::zone_alloc::kept_with(|| format!("{}: {}", out.rung.name(), out.lines.join("\n"))));
            }
        }
        let mut ds = domains();
        let state = ds.iter_mut().find(|d| d.info.id == id && !d.cancel)
            .and_then(|d| d.owned.as_mut()?.lease.as_mut()).ok_or("lease stopped during reload")?;
        state.land(&changed);
        state.wake
    };
    if wake != 0 {
        // SAFETY: the app registered this function with __relax_on_patch.
        // Callback::call scopes the foreign thread's TLS to this incarnation.
        let _ = scope.call(|| unsafe { jit::call_jit_in(up, scope.base, wake as u64, 0) });
    }
    Ok(())
}

/// Load without choosing a main or starting an app. The resident host publishes its
/// program for the lifetime of the process.
pub fn load_package_in_run(package: &str, cargo_flags: &[String]) -> Result<LoadedPackage, String> {
    // SAFETY: the host's running unit is live or null, which load_package rejects.
    unsafe { load_package(crate::run::running_unit(), package, cargo_flags, true) }
}

/// Resolve and load for a check or for background prewarming, without changing the app.
///
/// # Safety
/// `up` must be a live program unit. Call off the owner thread.
pub unsafe fn load_package(up: *mut Unit, package: &str, cargo_flags: &[String], check_only: bool) -> Result<LoadedPackage, String> {
    if up.is_null() { return Err("no program is running".into()); }
    let _job = crate::jit::compile_job();
    let _z = crate::zone_alloc::compiler_thread();
    let result = (|| {
        let sess = crate::jit::unit_session(up);
        let resident = resident_graph();
        let resolved = match crate::run::resolve_package(
            &sess, &crate::run::workspace_dir(), package, cargo_flags, "",
            &crate::dirs::relax_dir().display().to_string(), &crate::std_dir(),
            crate::run::ResolveFor::Prewarm, check_only, None,
        ) {
            Ok(r) => r,
            Err(crate::run::ResolveError::ProvidedChanged(c)) => {
                return Err(format!("provided crate mismatch while resolving {package}: {c:?}"));
            }
            Err(crate::run::ResolveError::Failed(e)) => return Err(e),
        };
        let crate::run::Resolved { g, order, cfgs, .. } = resolved;
        let purpose = if check_only { LoadFor::Check } else { LoadFor::Prewarm };
        let mut loader = Loader { purpose, background: false, served: None };
        drop(resident);
        let loaded = load_nodes(up, &g, &order, &cfgs, &mut loader, true);
        {
            let _resident = resident_graph();
            let _ = crate::pmhost::free_world();
        }
        let loaded = loaded.map_err(|errs| errs.join("\n"))?;
        let root = loaded.root_crate;
        let needs_reg = crate::owner::load(|| {
            (*up).cache.as_ref().is_some_and(|c| !c.covers_crate(root))
        });
        if needs_reg { crate::cache::register_dynamic_crate(up, root)?; }
        Ok(loaded)
    })();
    crate::zone_alloc::kept_clone(&result)
}

/// Resolves and loads `package` into the running unit `up` (reusing already-loaded shared crates),
/// brings any newly loaded crates under `up`'s attached disk cache, and returns its entry roots
/// (`main` plus crate constructors) ready for `jit::precompile_o3_parallel`.
///
/// # Safety
/// `up` must be a live `Unit` pointer; called off the owner thread.
pub unsafe fn load_package_for_prewarm(
    up: *mut Unit,
    package: &str,
    cargo_flags: &[String],
) -> Result<PrewarmPackage, String> {
    let _job = crate::jit::compile_job();
    let loaded = load_package(up, package, cargo_flags, false)?;
    let root = loaded.root_crate;
    let (main_slot, ctor_slots) = crate::owner::load(|| {
        let u = &mut *up;
        let main_def = crate::run::find_main(&u.prog, root)
            .ok_or_else(|| format!("no `fn main` at the root of {package}"))?;
        let main_slot = u.fn_id(crate::jit::FnKey::Inst(main_def, Vec::new()));
        let mut ctors = Vec::new();
        if let Ok(list) = crate::sections::constructors(u, root) {
            for (def, _) in list {
                ctors.push(u.fn_id(crate::jit::FnKey::Inst(def, Vec::new())));
            }
        }
        Ok::<_, String>((main_slot, ctors))
    })?;
    Ok(PrewarmPackage {
        root_crate: root,
        main_slot,
        ctor_slots,
        crates_total: loaded.total,
        crates_reused: loaded.reused,
        crates_loaded: loaded.new_crates.len(),
    })
}

/// The crates of a domain: its root and everything that depends on, std's included.
pub(crate) fn domain_crates(prog: &crate::program::Program, root: u32) -> HashSet<u32> {
    let mut seen = HashSet::from([root]);
    let mut todo = vec![root];
    while let Some(k) = todo.pop() {
        for &(_, d) in &prog.crates[k as usize].deps {
            if seen.insert(d) { todo.push(d); }
        }
    }
    seen
}

#[cfg(test)]
pub(crate) mod load_step_gate {
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Condvar, Mutex};
    use std::thread::ThreadId;

    #[derive(Debug, PartialEq, Eq, Clone, Copy)]
    pub(crate) enum Work { Read, Parse, Open }
    thread_local! {
        pub(super) static HOLD: std::cell::RefCell<Option<Box<dyn FnMut(Work)>>> = const { std::cell::RefCell::new(None) };
    }
    pub(crate) fn preparing(work: Work) {
        assert!(!crate::owner::is_owner(), "{work:?} on the owner");
        assert_eq!(crate::jit::front_reads_held(), 0, "holding a front read for {work:?}");
        HOLD.with_borrow_mut(|hook| if let Some(hook) = hook { hook(work); });
    }

    /// Called by every preparation with its crate's name, on the thread that prepares it.
    pub(super) static PREPARE: Mutex<Option<std::sync::Arc<dyn Fn(&str) + Send + Sync>>> = Mutex::new(None);
    pub(crate) fn preparing_crate(name: &str) {
        let hook = PREPARE.lock().unwrap().clone();
        if let Some(hook) = hook { hook(name); }
    }

    static ON: AtomicBool = AtomicBool::new(false);
    pub(super) static STEPS_BEGUN: AtomicUsize = AtomicUsize::new(0);
    // A loader occupies one place in arrival order until the test releases it.
    static HELD: Mutex<VecDeque<(ThreadId, usize)>> = Mutex::new(VecDeque::new());
    static CHANGED: Condvar = Condvar::new();

    pub(super) fn hold_load_steps(on: bool) {
        let mut held = HELD.lock().unwrap();
        if on { STEPS_BEGUN.store(0, Ordering::SeqCst); }
        ON.store(on, Ordering::Relaxed);
        if !on { held.clear(); }
        CHANGED.notify_all();
    }

    pub(super) fn before_step(k: usize) {
        if !ON.load(Ordering::Relaxed) { return; }
        let mut held = HELD.lock().unwrap();
        if !ON.load(Ordering::Relaxed) { return; }
        let loader = std::thread::current().id();
        held.push_back((loader, k));
        CHANGED.notify_all();
        drop(CHANGED.wait_while(held, |q| q.iter().any(|h| h.0 == loader)).unwrap());
    }

    pub(super) fn wait_for_loaders(n: usize) -> usize {
        let held = CHANGED.wait_while(HELD.lock().unwrap(), |q| q.len() < n).unwrap();
        held[0].1
    }

    pub(super) fn wait_load_step_held() -> usize { wait_for_loaders(1) }

    pub(super) fn release_load_step() {
        HELD.lock().unwrap().pop_front().expect("a loader at the gate");
        CHANGED.notify_all();
    }
}

/// Pin immutable file revisions. A background read can then run without
/// keeping a reference to the live program or holding its front lock.
#[derive(Default)]
struct SharedFiles {
    files: std::collections::BTreeMap<(u32, String), std::sync::Arc<crate::parser::ParsedFile>>,
    probes: Vec<(u32, String, bool)>,
    skipped: Vec<(u32, String)>,
    envs: Vec<(u32, std::sync::Arc<crate::crates::CrateEnv>)>,
}

fn shared_files(prog: &crate::program::Program, candidates: &HashSet<u32>) -> SharedFiles {
    let mut current = SharedFiles::default();
    if candidates.is_empty() { return current; }
    for &k in candidates {
        if let Some(env) = prog.crates[k as usize].env() { current.envs.push((k, env.clone())); }
        if let Some(probes) = prog.front_probes.get(k as usize) {
            current.probes.extend(probes.iter().map(|(p, exists)| (k, p.clone(), *exists)));
        }
    }
    for (m, (path, ..)) in &prog.skipped_files {
        let k = prog.mods[*m as usize].krate;
        if candidates.contains(&k) { current.skipped.push((k, path.clone())); }
    }
    for module in &prog.mods {
        let file = module.file as usize;
        let Some(&krate) = prog.file_crate.get(file) else { continue };
        if candidates.contains(&krate) {
            if let Some(path) = prog.file_paths.get(file) { current.files.insert((krate, path.clone()), prog.files[file].clone()); }
        }
    }
    current
}

fn loaded_indices(nodes: &[Node], sources: SourceEpoch) -> (std::collections::HashMap<CrateLogicalId, u32>, bool) {
    let wanted: HashSet<_> = nodes.iter().map(|n| n.logical).collect();
    let mut same = sources.versions.is_some();
    let candidates = LOADED.lock().unwrap_or_else(|e| e.into_inner()).iter()
        .filter(|row| wanted.contains(&row.ident)).map(|row| {
            same &= row.sources == sources;
            (row.ident, row.krate)
        }).collect();
    (candidates, same)
}

#[derive(Default)]
struct SourceChanges {
    changed: HashSet<u32>,
    fresh: Vec<(String, Vec<u8>)>,
    inputs: std::collections::HashMap<u32, Inputs>,
    producers: std::collections::HashMap<u32, u128>,
}

fn compare_sources(files: SharedFiles) -> Result<SourceChanges, Vec<String>> {
    // every changed file, with the bytes on disk now: the program's source registry keeps the
    // first snapshot of a path for good (source ids name paths across revisions), so the new
    // revision reads these through an overlay -- without it a second relaunch after an edit
    // loaded the first relaunch's text again
    let mut changes = SourceChanges::default();
    let anchors = crate::dirs::Anchors::current("");
    for (k, path, existed) in files.probes {
        if crate::vfs::exists(&path) != existed { changes.changed.insert(k); }
        changes.inputs.entry(k).or_default().file(&anchors, Input::Module, &path, existed.then_some(&[]));
    }
    for (k, path) in files.skipped {
        let bytes = crate::vfs::read(&path).ok();
        changes.inputs.entry(k).or_default().file(&anchors, Input::Skipped, &path, bytes.as_deref());
    }
    if !files.envs.is_empty() {
        let mut reads = std::collections::HashMap::<_, Vec<_>>::new();
        for (node, kind, name, hash) in crate::sip::node_late_inputs() {
            // (as for cargo, what a macro reads without saying so is no change of its crate)
            if kind == 0 && name == crate::pmhost::UNTRACKED_CALL { continue; }
            reads.entry(node).or_default().push((kind, name, hash));
        }
        for (k, env) in files.envs {
            changes.producers.insert(k, env.node());
            for (kind, name, hash) in reads.get(&env.node()).into_iter().flatten() {
                changes.inputs.entry(k).or_default().late(&anchors, &env, *kind, name, *hash);
            }
        }
    }
    for ((krate, path), pf) in files.files {
        if path.is_empty() { changes.changed.insert(krate); continue; }
        #[cfg(test)]
        load_step_gate::preparing(load_step_gate::Work::Read);
        match crate::vfs::read(&path) {
            Ok(src) if src.as_slice() == &pf.src[..pf.src_len as usize] => {
                // (not its generated text: that grows on demand, and follows from the authored
                // text, the late inputs and the macros' own crates)
                changes.inputs.entry(krate).or_default().file(&anchors, Input::Authored, &path, Some(&src));
            }
            Ok(src) => {
                changes.changed.insert(krate);
                if !changes.fresh.iter().any(|f| f.0 == path) { changes.fresh.push((path, src)); }
            }
            // The registry can still hold an older snapshot for a deleted
            // module. Never hand it back as a successful read.
            Err(e) => return Err(vec![format!("cannot revalidate {path}: {e}")]),
        }
    }
    Ok(changes)
}

/// The front serial covers other loaders and rebuilds. Edits also invalidate
/// the shortcut for a just-resolved boot graph.
#[derive(Clone, Copy, PartialEq, Eq)]
struct LoadEpoch { front: u64, sources: SourceEpoch }

impl LoadEpoch {
    fn now() -> Self {
        Self { front: crate::jit::front_epoch(), sources: SourceEpoch::now() }
    }

    /// Compete for the write only briefly on each turn. In particular a
    /// type checker holding a front read may itself need the owner.
    fn publish<T>(self, loader: &Loader, commit: impl FnOnce() -> Result<T, Vec<String>>) -> Result<Option<(Self, T)>, Vec<String>> {
        use std::ops::ControlFlow::{Break, Continue};
        let id = loader.id();
        // Keep preemptible readers out between retries. The owner still pumps
        // reader dependencies while waiting and returns to the queue each turn.
        let interactive = id.is_some() && !loader.background;
        let _waiting = interactive.then(crate::preempt::WriterWaiting::new);
        let mut commit = Some(commit);
        loop {
            let result = crate::owner::load(|| {
                if id.is_some_and(cancelled) { return Err(vec!["domain compilation cancelled".into()]); }
                if self != Self::now() { return Ok(Break(None)); }
                let write = if interactive {
                    crate::jit::front_write_within(25)
                } else {
                    crate::jit::front_write_unless(1, &crate::owner::request_waiting)
                };
                let Some(_write) = write else { return Ok(Continue(())) };
                let now = Self::now();
                if now != (Self { front: self.front.wrapping_add(1), ..self }) { return Ok(Break(None)); }
                let value = commit.take().unwrap()()?;
                Ok(Break(Some((now, value))))
            })?;
            if let Break(done) = result { return Ok(done); }
        }
    }
}

/// A one-crate preload, consumed exactly once, in the generation it was
/// parsed in. No on-disk identity or restore verdict comes from this image.
struct ParsedCrate {
    selection: Option<std::sync::Arc<crate::preload::DemandPlan>>,
    image: std::cell::Cell<Option<crate::crate_image::CrateImage>>,
    ahead: Vec<u8>,
    probes: Vec<(String, bool)>,
    files: Vec<(u32, usize, Vec<u8>)>,
}

impl crate::crate_image::CrateImages for ParsedCrate {
    fn crate_image(&self, _: &crate::preload::PreCrate, _: &[u128]) -> Option<crate::crate_image::CrateImage> {
        self.image.take()
    }
}

impl ParsedCrate {
    /// Run the normal loader with the live source IDs and macro scope of the generation
    /// it returns. Keep its file parses, never the temporary symbol or definition indices.
    /// None: the crate parses as it publishes.
    fn prepare(up: *mut Unit, plan: &CratePlan) -> (LoadEpoch, Result<Option<Self>, Vec<String>>) {
        use crate::crate_image::{decode, CrateImage, FileMeta};
        use crate::preload::{CrateAhead, Preparsed};
        let nc = &plan.nc;
        let (epoch, session, sources, macros, sink) = {
            let read = crate::jit::front_read("domain parse inputs");
            let epoch = LoadEpoch::now();
            let prog = read.unit(up).0;
            // Appending to a mapped list materializes its whole prefix. Decode
            // the entries on the reader so the writer only moves them.
            if prog.mods.heap_bytes() == 0 {
                for _ in prog.mods.iter() {}
                for _ in prog.imports.iter() {}
                for _ in prog.impls.iter() {}
                for _ in prog.traits.iter() {}
                for _ in prog.variants.iter() {}
                for f in 0..prog.files.len() { let _ = prog.body_blocks(f as u32); }
            }
            // The front end disallows image replay on overlay registries.
            if !prog.sources.overridden_paths().is_empty() { return (epoch, Ok(None)); }
            (epoch, prog.session.clone(), prog.sources.clone(), prog.macros.clone(), prog.front_sink.clone())
        };
        #[cfg(test)]
        load_step_gate::preparing_crate(&nc.name);
        let _single = crate::pmhost::SingleLoad::when(true);
        let mut stage = crate::program::Program::new(&session);
        stage.sources = sources;
        *stage.macros = macros;
        stage.record_front = true;
        stage.front_sink = sink;
        #[cfg(test)]
        load_step_gate::preparing(load_step_gate::Work::Parse);
        stage.set_crate_env(plan.recipe.key(), plan.env.clone());
        // A namesake's serial load selects modules. Carry that same selection
        // into publication so the owner replays exactly the prepared files.
        if plan.shared_key { stage.preload(vec![plan.recipe.clone()]); }
        else { stage.preload_images_eager(vec![plan.recipe.clone()], None); }
        if let Err(e) = stage.load_crate_deferred(&nc.name, &nc.path, nc.edition, nc.cfg.clone(), Vec::new()) { return (epoch, Err(vec![e])); }
        let selection = stage.demand_plan.take();
        let selection_hash = stage.crates[0].context.fingerprint();
        let ahead = stage.front_ahead.pop().unwrap();
        let probes = stage.front_probes.pop().unwrap();
        let files = std::mem::take(&mut stage.front_files);
        let mut parsed: Vec<_> = std::mem::take(&mut stage.files).into_iter().map(Some).collect();
        drop(stage);
        let Some(mut scan) = decode::<CrateAhead>(&ahead) else { return (epoch, Ok(None)) };
        let mut ready = Vec::with_capacity(files.len());
        let mut paths = HashSet::new();
        for (_, index, bytes) in &files {
            let Some(m) = decode::<FileMeta>(bytes) else { return (epoch, Ok(None)) };
            // One path declared as two modules needs two distinct parses.
            if !paths.insert(m.path.clone()) { return (epoch, Ok(None)); }
            let Ok(pf) = std::sync::Arc::try_unwrap(parsed[*index].take().unwrap()) else { return (epoch, Ok(None)) };
            ready.push((m.path, Preparsed { derive_failures: Vec::new(), error: None, verify: None,
                parsed: Some((pf, m.used)), prep: Some(m.prep), mod_path: m.module, src_len: m.src_len as usize, image_bytes: 0 }));
        }
        scan.files = ready.iter().map(|(path, _)| path.clone()).collect();
        let image = CrateImage { selection_hash, fingerprint: 0, ahead: scan, files: ready, fp_only: false };
        (epoch, Ok(Some(Self { selection, image: std::cell::Cell::new(Some(image)), ahead, probes, files })))
    }

    fn record(self, prog: &mut crate::program::Program, k: u32, first: usize) {
        debug_assert!(self.image.into_inner().is_none(), "prepared crate was not consumed");
        // A rejected image falls through to a fresh parse with its own records.
        if !prog.record_front || !prog.front_restored[k as usize] { return; }
        prog.front_ahead[k as usize] = self.ahead;
        prog.front_restored[k as usize] = false;
        prog.front_probes[k as usize] = self.probes;
        prog.front_files.extend(self.files.into_iter().map(|(_, i, bytes)| (k, first + i, bytes)));
    }
}

#[derive(Clone, Copy, Debug)]
enum LoadFor { Domain(DomainId), Tests(DomainId), Check, Prewarm }

impl LoadFor {
    fn checking(self) -> bool { matches!(self, Self::Check | Self::Tests(_)) }
}

struct Loader {
    purpose: LoadFor,
    background: bool,
    served: Option<u64>,
}

impl Loader {
    fn id(&self) -> Option<DomainId> {
        match self.purpose {
            LoadFor::Domain(id) | LoadFor::Tests(id) => Some(id),
            LoadFor::Check | LoadFor::Prewarm => None,
        }
    }

    fn yield_to_ui(&mut self) {
        if self.background {
            let id = self.id();
            crate::postframe::yield_to_ui(&mut self.served, || id.is_some_and(cancelled));
        }
    }
}

/// A separate load beside an incompatible revision needs its own nominal
/// namespace. Chain the previous runtime node into the resolver's version
/// discriminator only. The package metadata, visible variables, and portable
/// keys are unchanged. In-place edits never pass through this path.
fn replacement_env(node: &Node, previous: u128, unit: &crate::crates::CrateUnit, cfg: &crate::cfg::CfgSet,
    deps: &[u128]) -> Result<std::sync::Arc<crate::crates::CrateEnv>, String> {
    let version = format!("{}\0relax-incarnation-v1\0{:?}\0{previous:032x}", unit.version, node.logical.0);
    let vars: Vec<_> = node.env.vars().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    let mut spec = crate::crates::CrateNode::target(unit, &cfg.set, &vars);
    spec.version = &version;
    crate::crates::CrateEnv::new(&spec, deps, &[]).map(std::sync::Arc::new)
}

/// A pending slot takes its resolver directly, leaving every earlier
/// CrateInfo of the same (name, root, test) untouched.
fn preload_namesake(prog: &mut crate::program::Program, recipe: crate::preload::PreCrate, env: std::sync::Arc<crate::crates::CrateEnv>) {
    let _single = crate::pmhost::SingleLoad::when(true);
    let cfg = recipe.cfg.clone();
    let pool = prog.preload_images_streaming(vec![recipe], vec![true], None, false);
    pool.unlock_crate_with_env(0, cfg, Some(env));
    pool.macro_closure_done(Ok(()));
}

#[cfg(test)]
unsafe fn load_graph(up: *mut Unit, g: &crate::unitgraph::Graph, order: &[usize], cfgs: &[crate::cfg::CfgSet], handles: &[u64], loader: &mut Loader, reread: bool) -> Result<LoadedPackage, Vec<String>> {
    assert_eq!(handles, identities(g, cfgs, order));
    load_nodes(up, g, order, cfgs, loader, reread)
}

/// One crate's load as its loader plans it: what preparing it reads and what publishing it adds.
struct CratePlan {
    nc: crate::modules::NewCrate,
    recipe: crate::preload::PreCrate,
    /// A second incarnation sharing its preload key receives its own slot directly.
    shared_key: bool,
    env: std::sync::Arc<crate::crates::CrateEnv>,
}

/// A crate prepared for the pass of its load that planned it. A panic of its preparation
/// resumes on the loader.
struct PreparedCrate {
    ci: usize,
    pass: u64,
    plan: CratePlan,
    ms: f64,
    parsed: std::thread::Result<(LoadEpoch, Result<Option<ParsedCrate>, Vec<String>>)>,
}

/// The crates of one load waiting for their preparation, and those prepared. The loader plans
/// and publishes. Helper tasks on the JIT pool prepare whenever more than one crate is in flight;
/// a crate alone in flight the loader prepares itself.
struct Preparing {
    st: Mutex<PrepareState>,
    cv: relax_session::sync::Condvar,
}

#[derive(Default)]
struct PrepareState {
    queue: std::collections::VecDeque<(usize, u64, CratePlan)>,
    done: Vec<PreparedCrate>,
    /// helper tasks alive, and crates in preparation (the helpers' and the loader's)
    helpers: usize,
    busy: usize,
    stop: bool,
}

impl Preparing {
    fn state(&self) -> relax_session::sync::MutexGuard<'_, PrepareState> {
        self.st.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The next queued crate. A helper that finds none ends in the same turn of the lock in
    /// which the loader queues, so a queued crate always has a preparer counted for it. The loader
    /// takes one only while no helper is alive: a crate alone in flight, as along a chain.
    fn take(&self, helper: bool) -> Option<(usize, u64, CratePlan)> {
        let mut st = self.state();
        let job = if st.stop || (!helper && st.helpers > 0) { None } else { st.queue.pop_front() };
        match job {
            Some(_) => st.busy += 1,
            None if helper => st.helpers -= 1,
            None => {}
        }
        job
    }

    /// Prepares a taken crate on this thread as a compile job of its own: an allocator swap or a
    /// fork waits for it, and it waits for them.
    fn prepare(&self, up: usize, (ci, pass, plan): (usize, u64, CratePlan)) {
        let t = std::time::Instant::now();
        let parsed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _job = crate::jit::compile_job();
            ParsedCrate::prepare(up as *mut Unit, &plan)
        }));
        let ms = t.elapsed().as_secs_f64() * 1e3;
        let mut st = self.state();
        st.busy -= 1;
        st.done.push(PreparedCrate { ci, pass, plan, ms, parsed });
        self.cv.notify_all();
    }

    /// A helper task: prepares queued crates until none is left. A pool worker keeps its
    /// thread-locals between tasks, so it takes the loader's macro world for the task.
    fn help(&self, up: usize, in_world: bool, background: bool, id: Option<DomainId>) {
        let was = crate::macro_reg::in_world();
        crate::macro_reg::set_in_world(in_world);
        let mut served = None;
        while let Some(job) = self.take(true) {
            // (a background load lets main finish its frame first, as its loader does)
            if background { crate::postframe::yield_to_ui(&mut served, || id.is_some_and(cancelled)); }
            self.prepare(up, job);
        }
        crate::macro_reg::set_in_world(was);
    }
}

/// The helper tasks of one load, ended with it on every path. Its loader waits for them as an
/// idle job: a helper may wait at the job gate behind an allocator swap or a fork, which waits for
/// the running jobs.
struct Helpers<'p, 'scope> {
    preparing: &'p Preparing,
    tasks: Vec<crate::pool::ScopedJoinHandle<'scope, ()>>,
}

impl Drop for Helpers<'_, '_> {
    fn drop(&mut self) {
        self.preparing.state().stop = true;
        let _idle = crate::jit::JobIdle::enter();
        for task in self.tasks.drain(..) { let _ = task.join(); }
    }
}

/// Helper tasks that prepare a load's crates beside its loader: one per core but the one the
/// loader and the owner share (the loader plans, and waits while the owner publishes for it). A
/// prewarm load prepares one crate at a time on its loader: it leaves the cores and the front to
/// launching domains and waits for them before each crate.
fn prepare_helpers(purpose: LoadFor) -> usize {
    if matches!(purpose, LoadFor::Prewarm) { return 0; }
    (makepad_cpu_budget::cores() as usize).saturating_sub(1)
}

/// Crates of one graph that share a name resolve through that name in the macro table and the
/// program's crate list, in load order. Each of them, and each crate reaching one through its
/// dependencies, prepares only once every crate before it in `order` that reaches the same name
/// is in, as when a load took one crate at a time. Every other crate prepares as soon as its own
/// dependencies are in.
struct Namesakes {
    /// per graph crate: the shared names it reaches
    reach: Vec<Vec<usize>>,
    /// per shared name: the positions in `order` of the crates reaching it, ascending
    members: Vec<Vec<usize>>,
}

impl Namesakes {
    fn new(g: &crate::unitgraph::Graph, order: &[usize]) -> Self {
        let mut count = std::collections::HashMap::<&str, usize>::new();
        for &ci in order { *count.entry(g.crates[ci].name.as_str()).or_default() += 1; }
        let mut ids = std::collections::HashMap::<&str, usize>::new();
        let mut reach: Vec<Vec<usize>> = vec![Vec::new(); g.crates.len()];
        let mut members: Vec<Vec<usize>> = Vec::new();
        for (p, &ci) in order.iter().enumerate() {
            let c = &g.crates[ci];
            let mut names: Vec<usize> = c.deps.iter().filter_map(|(d, _)| reach.get(*d)).flatten().copied().collect();
            if count[c.name.as_str()] > 1 {
                let next = ids.len();
                names.push(*ids.entry(c.name.as_str()).or_insert_with(|| { members.push(Vec::new()); next }));
            }
            names.sort_unstable();
            names.dedup();
            for &n in &names { members[n].push(p); }
            reach[ci] = names;
        }
        Self { reach, members }
    }

    /// Whether every crate before position `p` that reaches a shared name `ci` reaches is in.
    fn clear(&self, ci: usize, p: usize, done: impl Fn(usize) -> bool) -> bool {
        self.reach[ci].iter().all(|&n| self.members[n].iter().take_while(|&&q| q < p).all(|&q| done(q)))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CrateStep { Open, Load, Planned, Done }

/// What one pass did with a crate of its graph, reported in `order`.
#[derive(Default)]
struct CrateOutcome {
    new: Option<String>,
    boot: Option<u32>,
    errs: Vec<String>,
}

/// The loader decides for each crate, once its dependencies are in, whether a loaded revision
/// serves. The others prepare at once wherever they are independent, on helper tasks and on the
/// loader, and each is published through the owner as one complete crate as soon as it is
/// prepared, in a dependency order. Between publications the crate indices belong to the loader
/// and the program can serve other domains. What the load reports keeps `order`.
unsafe fn load_nodes(up: *mut Unit, g: &crate::unitgraph::Graph, order: &[usize], cfgs: &[crate::cfg::CfgSet], loader: &mut Loader, reread: bool) -> Result<LoadedPackage, Vec<String>> {
    use crate::modules::{Dep, NewCrate};
    use crate::{jit, owner};
    let mut resident = matches!(loader.purpose, LoadFor::Check | LoadFor::Prewarm).then(resident_graph);
    let nodes = Node::graph(g, cfgs, order).map_err(|e| vec![e])?;
    let id = loader.id();
    let checking = loader.purpose.checking();
    // SAFETY: like the session, the loader gate is fixed for this live unit.
    // Hold its Arc on the worker, independent of owner borrows of the unit.
    let gate = (*std::ptr::addr_of!((*up).domain_load)).clone();
    let mut verify = reread;
    // A restart may rediscover this load's own completed prefix. Charge
    // additions only to the loader that published the selected revision.
    let mut published: Vec<Option<(u32, String)>> = vec![None; g.crates.len()];
    let mut at = vec![usize::MAX; g.crates.len()];
    for (p, &ci) in order.iter().enumerate() { at[ci] = p; }
    let namesakes = Namesakes::new(g, order);
    let helpers = prepare_helpers(loader.purpose);
    let preparing = Preparing { st: Mutex::new(PrepareState::default()), cv: relax_session::sync::Condvar::new() };
    let (upn, background, in_world) = (up as usize, loader.background, crate::macro_reg::in_world());
    let t_load = std::time::Instant::now();
    let (mut passes, mut prepared, mut prepare_ms, mut publish_ms, mut most) = (0u64, 0usize, 0.0f64, 0.0f64, 0usize);
    #[cfg(test)]
    let mut gated = 0;
    let loaded = crate::pool::scope(|scope| {
        let mut tasks = Helpers { preparing: &preparing, tasks: Vec::new() };
        'graph: loop {
            // What an earlier pass queued or prepared is of a generation gone by.
            {
                let mut st = preparing.state();
                st.queue.clear();
                for stale in st.done.drain(..) {
                    if let Err(panic) = stale.parsed { std::panic::resume_unwind(panic); }
                }
            }
            if id.is_some_and(cancelled) { return Err(vec!["domain compilation cancelled".into()]); }
            let (mut checked, candidates, files, mut sources, session, simd, overflow) = {
                let read = jit::front_read("domain source paths");
                let prog = read.unit(up).0;
                let before = LoadEpoch::now();
                let (candidates, unchanged) = loaded_indices(&nodes, before.sources);
                // Revalidate the whole candidate graph together when the fence
                // changes: a parent's revision incorporates its dependencies.
                let files = (verify && !unchanged).then(|| shared_files(prog, &candidates.values().copied().collect()));
                (before, candidates, files, prog.sources.clone(), prog.session.clone(), prog.std_simd, prog.std_overflow_checks)
            };
            verify = true;
            let trusted = files.is_none();
            let SourceChanges { changed, fresh, mut inputs, producers } = files.map(compare_sources).transpose()?.unwrap_or_default();
            // Publish the overlay with its first crate. Concurrent readers see
            // either the old sources or a complete new revision, even on cancel.
            let mut overlay = (!fresh.is_empty()).then(|| {
                for (path, src) in fresh { sources = std::sync::Arc::new(sources.overlay(&path, src.into())); }
                sources
            });
            let std_count = crate::std_pre_crates(&session, simd, overflow).len();
            let std_deps: Vec<_> = {
                let read = jit::front_read("domain standard dependencies");
                if checked != LoadEpoch::now() { continue; }
                let prog = read.unit(up).0;
                (0..std_count).map(|k| (prog.syms.str(prog.crates[k].name).to_string(), Dep::Existing(k as u32))).collect()
            };
            passes += 1;
            let pass = passes;
            // A crate prepared from a generation since `first` missed only this pass's own
            // publications, which add none of its dependencies' names.
            let first = checked;
            let mut crate_of = vec![u32::MAX; g.crates.len()];
            let mut step = vec![CrateStep::Open; g.crates.len()];
            let mut outcome: Vec<CrateOutcome> = order.iter().map(|_| CrateOutcome::default()).collect();
            let (mut resolved, mut low) = (0, 0);
            let mut held = None;
            let mut said_load = false;
            'crates: while resolved < order.len() {
                #[cfg(test)]
                if resolved == gated {
                    load_step_gate::before_step(gated);
                    gated += 1;
                }
                loader.yield_to_ui();
                if id.is_some_and(cancelled) { return Err(vec!["domain compilation cancelled".into()]); }
                let (ci, plan, parsed, ms) = 'publish: {
                    // A prepared crate first: crates waiting on it may be on the longest path.
                    let next = {
                        let mut st = preparing.state();
                        st.done.retain(|d| d.pass == pass || d.parsed.is_err());
                        let i = st.done.iter().enumerate().min_by_key(|(_, d)| (d.parsed.is_ok(), at[d.ci])).map(|(i, _)| i);
                        i.map(|i| st.done.swap_remove(i))
                    };
                    if let Some(PreparedCrate { ci, plan, ms, parsed, .. }) = next {
                        let (epoch, parsed) = parsed.unwrap_or_else(|panic| std::panic::resume_unwind(panic));
                        prepared += 1;
                        prepare_ms += ms;
                        // Prepared from a generation this pass's own publications do not account
                        // for: begin again, as for any front write before a publication.
                        if epoch.sources != checked.sources || epoch.front < first.front || epoch.front > checked.front { continue 'graph; }
                        break 'publish (ci, plan, parsed?, Some(ms));
                    }
                    // Decide the first open crate whose dependencies are in.
                    while low < order.len() && step[order[low]] == CrateStep::Done { low += 1; }
                    let open = order[low..].iter().copied().find(|&ci| step[ci] == CrateStep::Open
                        && g.crates[ci].deps.iter().all(|(d, _)| at[*d] == usize::MAX || crate_of[*d] != u32::MAX));
                    if let Some(ci) = open {
                        let p = at[ci];
                        let graph_deps = g.crates[ci].deps.iter();
                        let candidate = candidates.get(&nodes[ci].logical);
                        let current = candidate.and_then(|k| {
                            let producer = producers.get(k).copied().unwrap_or_else(|| nodes[ci].env.node());
                            inputs.remove(k).filter(|now| now.tracked(producer))
                        });
                        let read = jit::front_read("domain dependency revisions");
                        if checked != LoadEpoch::now() { continue 'graph; }
                        let mut loaded = LOADED.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(record) = loaded.iter_mut().find(|r| r.ident == nodes[ci].logical) {
                            let k = record.krate;
                            // A package identity may have been built against different
                            // revisions. Dependencies include std and extern aliases.
                            let prog = read.unit(up).0;
                            let deps = &prog.crates[k as usize].deps;
                            let stale = graph_deps.clone().any(|(d, alias)| !deps.iter().any(|&(name, dep)|
                                dep == crate_of[*d] && prog.syms.str(name) == alias));
                            let verified = current.as_ref().is_some_and(|now| record.inputs.as_ref().is_none_or(|was| was.holds_in(now)));
                            if !record.retired && !stale && !changed.contains(&k) && (verified || trusted) {
                                if verified {
                                    record.inputs = current;
                                    record.sources = checked.sources;
                                }
                                if checking {
                                    match &record.errors {
                                        Some(errors) => outcome[p].errs.extend(errors.iter().cloned()),
                                        None => outcome[p].boot = Some(k),
                                    }
                                }
                                crate_of[ci] = k;
                                step[ci] = CrateStep::Done;
                                resolved += 1;
                                outcome[p].new = published[ci].as_ref().filter(|(added, _)| *added == k).map(|(_, why)| why.clone());
                                continue 'crates;
                            }
                        }
                        step[ci] = CrateStep::Load;
                        continue 'crates;
                    }
                    // Plan the crates whose turn it is: two per helper in flight (one preparing, one
                    // to take while the loader publishes), or one when the loader prepares alone.
                    // The first crate of an overlay publishes it, unprepared and alone.
                    let room = {
                        let st = preparing.state();
                        (2 * helpers + 1).saturating_sub(st.queue.len() + st.busy + st.done.len())
                    };
                    let turn: Vec<usize> = order[low..].iter().copied().filter(|&ci| step[ci] == CrateStep::Load
                        && namesakes.clear(ci, at[ci], |q| step[order[q]] == CrateStep::Done))
                        .take(if overlay.is_some() { room.min(1) } else { room }).collect();
                    if !turn.is_empty() {
                        if held.is_none() {
                            if matches!(loader.purpose, LoadFor::Prewarm) && loading() {
                                // A prepared lease needs the exclusive registry to finish loading.
                                drop(resident.take());
                                wait_for_domain_loads();
                                resident = Some(resident_graph());
                            }
                            // Only another loader can contend here. The owner never takes
                            // this lock and can run a cold compile throughout preparation.
                            held = Some({
                                let _idle = jit::JobIdle::enter();
                                gate.lock().unwrap_or_else(|e| e.into_inner())
                            });
                            if checked != LoadEpoch::now() { continue 'graph; }
                        }
                        // (the crates' collection is part of their load: the phase goes on to "link")
                        if !said_load {
                            if let Some(id) = id { compile_phase(id, "load").map_err(|e| vec![e])?; }
                            said_load = true;
                        }
                        let mut unprepared = None;
                        for ci in turn {
                            let c = &g.crates[ci];
                            let mut deps = std_deps.clone();
                            deps.extend(c.deps.iter().map(|(d, ext)| (ext.clone(), Dep::Existing(crate_of[*d]))));
                            let nc = NewCrate { name: c.name.clone(), path: c.src_path.clone(), edition: c.edition, cfg: cfgs[ci].clone(), deps, proc_macro: c.proc_macro };
                            let key = crate::preload::crate_key(&nc.name, &nc.path, &nc.cfg);
                            // set_crate_env also updates restored crates. A second incarnation
                            // sharing its preload key must instead receive its own slot directly.
                            let (shared_key, replacement, deps) = {
                                let read = jit::front_read("domain preload key");
                                if checked != LoadEpoch::now() { continue 'graph; }
                                let prog = read.unit(up).0;
                                let mut shared = false;
                                let mut previous = candidates.get(&nodes[ci].logical).and_then(|&k| prog.crates[k as usize].node());
                                for old in prog.crates.iter().filter(|old| old.root_path() == key.1 && old.cfg.holds("test") == key.2
                                    && prog.syms.str(old.name) == key.0) {
                                    shared = true;
                                    if old.node() == Some(nodes[ci].env.node()) && previous.is_none() { previous = old.node(); }
                                }
                                let replacement = previous.map(|prev| {
                                    let ids = c.deps.iter().map(|(d, _)| prog.crates[crate_of[*d] as usize].node().unwrap_or_else(|| nodes[*d].env.node())).collect::<Vec<_>>();
                                    (prev, ids)
                                });
                                let deps = nc.deps.iter().map(|(alias, Dep::Existing(k))|
                                    (alias.clone(), prog.syms.str(prog.crates[*k as usize].name).to_string())).collect();
                                (shared, replacement, deps)
                            };
                            let env = match replacement {
                                Some((prev, ids)) => replacement_env(&nodes[ci], prev, c, &nc.cfg, &ids).map_err(|e| vec![e])?,
                                None => nodes[ci].env.clone(),
                            };
                            let recipe = crate::preload::PreCrate { name: nc.name.clone(), root: nc.path.clone(), edition: nc.edition,
                                cfg: nc.cfg.clone(), deps, proc_macro: nc.proc_macro, is_bin: shared_key && c.bin, harness: shared_key && c.harness,
                                image_deps: Vec::new(), image_dep_names: Vec::new() };
                            let plan = CratePlan { nc, recipe, shared_key, env };
                            step[ci] = CrateStep::Planned;
                            if overlay.is_some() {
                                unprepared = Some((ci, plan));
                                break;
                            }
                            preparing.state().queue.push_back((ci, pass, plan));
                        }
                        // A helper for each crate in flight once there is more than one.
                        let start = {
                            let mut st = preparing.state();
                            let flight = st.queue.len() + st.busy;
                            let want = if flight > 1 { helpers.min(flight) } else { 0 };
                            let start = want.saturating_sub(st.helpers);
                            st.helpers += start;
                            most = most.max(st.helpers);
                            start
                        };
                        for _ in 0..start {
                            let preparing = &preparing;
                            tasks.tasks.push(scope.spawn(move || preparing.help(upn, in_world, background, id)));
                        }
                        if let Some((ci, plan)) = unprepared { break 'publish (ci, plan, None, None); }
                        continue 'crates;
                    }
                    if let Some(job) = preparing.take(false) {
                        preparing.prepare(upn, job);
                        continue 'crates;
                    }
                    // (the wait runs a helper task the OS gave no thread)
                    let st = preparing.state();
                    if st.done.is_empty() && (st.busy > 0 || !st.queue.is_empty()) {
                        let _idle = jit::JobIdle::enter();
                        drop(crate::pool::wait(&preparing.cv, &preparing.st, st));
                        continue 'crates;
                    }
                    if !st.done.is_empty() { continue 'crates; }
                    return Err(vec![format!("{} crates of the package graph wait for crates outside its load order", order.len() - resolved)]);
                };
                let p = at[ci];
                let c = &g.crates[ci];
                let CratePlan { nc, recipe, shared_key, env } = plan;
                let inputs = owner::load(|| {
                    #[cfg(test)]
                    load_step_gate::STEPS_BEGUN.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let u = &*up;
                    if !crate::run::needs_collected_boot() || u.prog.front_graph.is_none() { return None; }
                    u.cache.as_ref()?.boot_inputs()
                });
                let frozen = if let Some(inputs) = &inputs {
                    let read = jit::front_read("domain boot image");
                    if checked != LoadEpoch::now() { continue 'graph; }
                    let (prog, tcx) = read.unit(up);
                    Some(inputs.freeze_boot(prog, tcx))
                } else { None };
                let why = namesake_diff(c, &cfgs[ci]).unwrap_or_else(|| c.name.clone());
                let t_publish = std::time::Instant::now();
                let Some((now, added)) = checked.publish(loader, || {
                    let u = &mut *up;
                    if let (Some(install), Some(cache)) = (frozen, u.cache.as_mut()) { install(cache); }
                    if let Some(sources) = overlay.take() { u.prog.sources = sources; }
                    if let Some(prepared) = &parsed {
                        let _single = crate::pmhost::SingleLoad::when(true);
                        if shared_key {
                            u.prog.preload_namesake_image(recipe, env, prepared, prepared.selection.clone());
                        } else {
                            u.prog.set_crate_env(recipe.key(), env);
                            u.prog.preload_images_eager(vec![recipe], Some(prepared));
                        }
                    } else if shared_key {
                        preload_namesake(&mut u.prog, recipe, env);
                    } else {
                        u.prog.set_crate_env(recipe.key(), env);
                    }
                    let added = crate::modules::add_crates_held(up, &[nc], true, id)?;
                    let k = added.crates[0];
                    if let Some(prepared) = parsed { prepared.record(&mut (*up).prog, k, added.f0); }
                    // Even when stop arrived during collection, publish the completed crate.
                    let record = crate::zone_alloc::kept_with(|| loaded_crate(nodes[ci].logical, k, c, &cfgs[ci], Some(&added.errs), checked.sources));
                    record_loaded([record]);
                    (*up).bind_added_provided(&added.crates);
                    Ok(added)
                })? else { continue 'graph };
                let publish = t_publish.elapsed().as_secs_f64() * 1e3;
                publish_ms += publish;
                if crate::preload::trace() {
                    let who = id.map_or_else(|| format!("{:?} load", loader.purpose), |id| format!("domain {id}"));
                    let prepare = ms.map_or_else(|| "none".to_string(), |ms| format!("{ms:.1}"));
                    eprintln!("boot-trace: {who} crate {}: prepare {prepare}, publish {publish:.1} ms", c.name);
                }
                checked = now;
                crate_of[ci] = added.crates[0];
                step[ci] = CrateStep::Done;
                resolved += 1;
                published[ci] = Some((crate_of[ci], why.clone()));
                outcome[p].new = Some(why);
                outcome[p].errs.extend(added.errs);
                // The gate goes back to other loaders once nothing of this load is in flight.
                let st = preparing.state();
                if st.queue.is_empty() && st.busy == 0 && st.done.is_empty() { held = None; }
            }
            let (mut reused, mut why_new, mut boot, mut errs) = (0, Vec::new(), Vec::new(), Vec::new());
            for o in outcome {
                match o.new {
                    Some(why) => why_new.push(why),
                    None => reused += 1,
                }
                boot.extend(o.boot);
                errs.extend(o.errs);
            }
            break Ok((crate_of, reused, why_new, boot, errs));
        }
    });
    let (crate_of, reused, why_new, boot, mut errs) = loaded?;
    if crate::preload::trace() {
        let who = id.map_or_else(|| format!("{:?} load", loader.purpose), |id| format!("domain {id}"));
        eprintln!("boot-trace: {who} crates: {prepared} prepared ({prepare_ms:.1} ms) on the loader and up to {most} of {helpers} helpers, publishing {publish_ms:.1} ms, {:.1} ms in {passes} passes",
            t_load.elapsed().as_secs_f64() * 1e3);
    }
    // As for boot, unresolved imports and signature errors are reported and the load goes on.
    if !checking && !errs.is_empty() {
        if crate::run_state::observed() {
            for e in &errs { crate::run_state::diagnostic(id, crate::diag::from_legacy(e, "typeck")); }
        }
        let max: usize = std::env::var("RELAX_ERRORS").ok().and_then(|v| v.parse().ok()).unwrap_or(20);
        eprintln!("relax domain: {} diagnostics in the loaded crates (first {}):", errs.len(), max.min(errs.len()));
        for e in errs.iter().take(max) { eprintln!("  {}", e); }
    }
    if id.is_some_and(cancelled) { return Err(vec!["domain compilation cancelled".into()]); }
    let root = crate_of[g.root];
    if root == u32::MAX {
        return Err(vec![format!("the package root {} did not load", g.crates[g.root].name)]);
    }
    let mut crates = Vec::new();
    let mut load_errors = Vec::new();
    if checking {
        let read = crate::jit::front_read("package diagnostics");
        let (prog, tcx) = read.unit(up);
        // Only this graph's revisions, never the WM or an earlier load of the same files.
        crates = crate::check::workspace_crates_in(prog, root, crate_of.into_iter().filter(|&k| k != u32::MAX));
        for k in boot {
            if !prog.errors.is_empty() { errs.extend(crate::check::own_errors(prog, k, &prog.errors, "resolve")); }
            if !tcx.errors.is_empty() { errs.extend(crate::check::own_errors(prog, k, &tcx.errors, "typeck")); }
        }
        if !errs.is_empty() {
            for &k in &crates {
                load_errors.extend(crate::check::own_errors(prog, k, &errs, "typeck"));
            }
            if !crate::check::foreign_errors(prog, &crates, errs.iter()).is_empty() {
                // Keep the actual diagnostics of dependencies outside the workspace.
                let own: HashSet<_> = load_errors.iter().cloned().collect();
                load_errors.extend(errs.into_iter().filter(|e| !own.contains(e)));
            }
        }
    }
    Ok(LoadedPackage { unit: up, root_crate: root, total: g.crates.len(), reused, new_crates: why_new, crates, load_errors })
}

// ---- the test vehicle: `makepad run <package> --domain <package2> ..`

/// Starts each of `packages` as a domain, one after the other, once the primary app presented its first
/// frame (or after 3 minutes), and reports on stderr for each: the crates shared and loaded, the
/// time to its first frame, the process's memory before the start, at its first frame and 10 s
/// later, and what its static block holds.
pub(crate) fn run_vehicle(up: *mut Unit, packages: Vec<String>) {
    let upn = up as usize;
    // The vehicle's package names, its thread (name) and what it prints are process state (kept
    // heap), whatever phase the caller is in.
    let _k = crate::zone_alloc::kept();
    let packages = packages.clone();
    let _ = crate::run_threads::spawn("run-domains", move || {
        let up = upn as *mut Unit;
        let wait = std::time::Duration::from_secs(180);
        let primary = crate::run::app_domain().unwrap_or(0);
        let ff0 = wait_first_frame(primary, wait);
        let (rss, pss) = process_memory_kb();
        eprintln!("relax domain: id={primary} first_frame_ms={} rss_kb={} pss_kb={}", ff0.map_or("none".to_string(), |x| format!("{x:.0}")), rss, pss);
        for pkg in packages {
            let (rss0, pss0) = process_memory_kb();
            let t = std::time::Instant::now();
            let id = match start(up, AppSpec { package: pkg.clone(), ..Default::default() }) {
                Ok(id) => id,
                Err(e) => {
                    eprintln!("relax domain: {pkg}: start failed: {}", e.join(" | "));
                    continue;
                }
            };
            let started_ms = t.elapsed().as_secs_f64() * 1e3;
            let ff = wait_first_frame(id, wait);
            let (rss1, pss1) = process_memory_kb();
            crate::run_threads::sleep(std::time::Duration::from_secs(10));
            let (rss2, pss2) = process_memory_kb();
            let i = info(id).unwrap();
            eprintln!(
                "relax domain: id={id} pkg={pkg} state={:?} crates={} reused={} new={} start_call_ms={started_ms:.0} resolve_ms={:.0} load_ms={:.0} spawn_ms={:.0} first_frame_ms={} block_committed_kb={} new_crates=[{}] rss_kb={rss0}/{rss1}/{rss2} pss_kb={pss0}/{pss1}/{pss2}",
                i.state, i.crates, i.reused, i.loaded, i.resolve_ms, i.load_ms, i.spawn_ms,
                ff.map_or("none".to_string(), |x| format!("{x:.0}")), block_committed(i.base) / 1024, i.new_crates.join(",")
            );
        }
        for d in list() {
            eprintln!("relax domain: list id={} pkg={} state={:?} first_frame_ms={:?}", d.id, d.package, d.state, d.first_frame_ms.map(|x| x.round()));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jit::FnKey;
    use crate::program::DefId;

    #[test]
    fn lease_targets_request_the_named_harness() {
        use crate::resolve::{parse_flags, TestSel};
        for (target, expected) in [
            (TestTarget::Lib, TestSel::Lib),
            (TestTarget::Bin("tool".into()), TestSel::Targets { bins: Some(vec!["tool".into()]), tests: None, examples: None }),
            (TestTarget::Integration("api".into()), TestSel::Targets { bins: None, tests: Some(vec!["api".into()]), examples: None }),
        ] {
            let mut flags = vec!["--features".into(), "extra".into()];
            assert_eq!(target.select(&mut flags).unwrap(), "test");
            for profile in ["--profile release-checks", "--profile=release-checks"] {
                let mut checked = vec!["--features".into(), "extra".into()];
                checked.extend(profile.split_whitespace().map(str::to_string));
                assert_eq!(target.select(&mut checked).unwrap(), "release-checks");
                assert_eq!(checked, flags);
            }
            let options = parse_flags(&flags).unwrap();
            assert_eq!(options.test, Some(expected));
            assert_eq!(options.bin, None);
            assert_eq!(options.features, ["extra"]);
        }
        for args in ["--profile", "--profile=", "--profile --lib", "--profile test --profile=release-checks"] {
            assert!(TestTarget::Lib.select(&mut args.split_whitespace().map(str::to_string).collect()).is_err());
        }
    }

    #[test]
    fn lease_nodes_follow_source_and_keep_cargo_metadata() {
        use crate::unitgraph::{GraphUnit, Units};
        let units = Units {
            roots: vec![0],
            units: vec![GraphUnit { pkg_id: "path+file:///fixture#fixture@0.1.0".into(), name: "fixture".into(),
                kind: vec!["lib".into()], src_path: "/fixture/src/lib.rs".into(), ..Default::default() }],
            ..Default::default()
        };
        let graph = crate::unitgraph::load_with_profile(&units, false, false, None).unwrap();
        let cfgs = [crate::program_cfg(&std::sync::Arc::new(crate::Session::default()), &[])];
        let node = |id: &str, cfgs: &[crate::cfg::CfgSet]| {
            let inputs = crate::crates::LeaseInputs::new(vec![("LEASE_MARK".into(), id.into()),
                ("CARGO_PKG_VERSION".into(), "override".into())]);
            lease_envs(&graph, cfgs, &[], std::sync::Arc::new(inputs)).unwrap().remove(0)
        };
        let a = node("tree", &cfgs);
        let b = node("tree+dirty", &cfgs);
        let other = [crate::program_cfg(&std::sync::Arc::new(crate::Session::default()), &["extra".into()])];
        assert_ne!(a.node(), node("tree", &other).node());
        assert_eq!(a.node(), b.node());
        assert_eq!(a.digest(), b.digest());
        assert_eq!(a.get("CARGO_PKG_VERSION"), Some("0.1.0"));
        assert_eq!(a.get("LEASE_MARK"), Some("tree"));
        assert_eq!(b.get("LEASE_MARK"), Some("tree+dirty"));
        assert_eq!(crate::crates::crate_env_in(Some(&a), "fixture", "PATH"), None);
        let read = |env: &crate::crates::CrateEnv, kind, value| {
            crate::crates::note_late_input_in(Some(env), "fixture", kind, "LEASE_MARK", value);
            env.lease_inputs().unwrap().snapshot()
        };
        let row = read(&a, crate::sip::LATE_ENV, Some(b"tree")).unwrap();
        assert_eq!(row, vec![("fixture".into(), crate::sip::LATE_ENV, "LEASE_MARK".into(), crate::sip::late_hash(Some(b"tree")))]);
        assert_eq!(b.lease_inputs().unwrap().snapshot(), Some(vec![]));
        assert!(read(&a, crate::sip::LATE_ENV, None).is_none());
        assert!(read(&b, 0, None).is_none());
    }

    #[test]
    #[cfg(all(unix, any(target_arch = "aarch64", target_arch = "x86_64")))]
    fn lease_prewarms_links_o3_and_reclaims_each_private_front() {
        isolated_test!(lease_prewarms_links_o3_and_reclaims_each_private_front);
        lease_store_fixture(LeaseFixture::App);
    }

    #[test]
    #[cfg(all(unix, any(target_arch = "aarch64", target_arch = "x86_64")))]
    fn lease_same_named_bin_and_lib_share_independent_o3_dependency() {
        isolated_test!(lease_same_named_bin_and_lib_share_independent_o3_dependency);
        lease_store_fixture(LeaseFixture::Paired);
    }

    #[test]
    #[cfg(all(unix, any(target_arch = "aarch64", target_arch = "x86_64")))]
    fn lease_std_o3_reuse_requires_matching_overflow_and_simd() {
        isolated_test!(lease_std_o3_reuse_requires_matching_overflow_and_simd);
        lease_store_fixture(LeaseFixture::Std);
    }

    #[cfg(all(unix, any(target_arch = "aarch64", target_arch = "x86_64")))]
    #[derive(PartialEq)]
    enum LeaseFixture { App, Paired, Std }

    #[cfg(all(unix, any(target_arch = "aarch64", target_arch = "x86_64")))]
    fn lease_store_fixture(fixture: LeaseFixture) {
        use crate::cache::{Mode, pool_desktop::DesktopPool, pool_publish::PoolPublisher};
        use crate::unitgraph::{GraphUnit, Units};
        use crate::vfs::{self, Metadata, ScopedVfs};
        use relax_pool_wire::{Digest32, PoolLease, SourceFence};
        use std::{io, sync::Arc};
        const PAIR: [(&str, &str); 2] = [
            ("lib.rs", "#![no_std] pub fn render(x: *mut u64) { fixture::main(x); }"),
            ("shell.rs", r#"#![no_std] pub extern "C" fn main(x: *mut u64) { shell::render(x); }"#),
        ];
        struct Tree { root: String, id: &'static str, text: &'static str, paired: bool }
        impl ScopedVfs for Tree {
            fn root(&self) -> &str { &self.root }
            fn identity(&self) -> String { self.id.into() }
            fn vars(&self) -> Vec<(String, String)> { vec![("MAKEPAD_DEVHUB_LEASE".into(), self.id.into())] }
            fn env(&self, key: &str) -> Option<String> { (key == "MAKEPAD_DEVHUB_LEASE").then(|| self.id.into()) }
            fn read(&self, rel: &str) -> io::Result<Arc<[u8]>> {
                match rel {
                    "main.rs" => Ok(Arc::from(self.text.as_bytes())),
                    _ if self.paired => PAIR.iter().find(|(path, _)| *path == rel)
                        .map(|(_, text)| Arc::from(text.as_bytes())).ok_or_else(|| io::ErrorKind::NotFound.into()),
                    _ => Err(io::ErrorKind::NotFound.into()),
                }
            }
            fn metadata(&self, rel: &str) -> io::Result<Metadata> {
                let is_dir = rel.is_empty();
                let len = if is_dir { 0 } else { self.read(rel)?.len() as u64 };
                Ok(Metadata { len, is_file: !is_dir, is_dir, is_symlink: false, modified: std::time::UNIX_EPOCH })
            }
            fn list(&self, rel: &str) -> io::Result<Vec<(String, bool)>> {
                if !rel.is_empty() { return Err(io::ErrorKind::NotFound.into()); }
                let mut files = vec![("main.rs".into(), false)];
                if self.paired { files.extend(PAIR.map(|(name, _)| (name.into(), false))); }
                Ok(files)
            }
        }
        let dir = std::env::temp_dir().join(format!("relax-lease-store-{}", std::process::id()));
        let root = dir.join("fixture");
        let pool = dir.join("pool");
        let out = dir.join("build/fixture/out");
        let paired = fixture == LeaseFixture::Paired;
        let src = if fixture == LeaseFixture::Std {
            r#"#![no_std] pub extern "C" fn main(x: *mut u64) { core::profile_probe(x); }"#
        } else if paired {
            r#"#![no_std] include!(concat!(env!("OUT_DIR"), "/meta.rs"));
            pub extern "C" fn main(x: *mut u64) { unsafe { *x ^= MASK; } }"#
        } else { r#"#![no_std] pub extern "C" fn main(x: *mut u64) { unsafe { *x ^= 42; } }"# };
        let dirty = r#"#![no_std] pub extern "C" fn main(x: *mut u64) { unsafe { *x ^= 49; } }"#;
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("main.rs"), src).unwrap();
        if fixture == LeaseFixture::Std {
            std::fs::write(root.join("Cargo.toml"), r#"
                [package]
                name = "fixture"
                version = "0.1.0"
                edition = "2021"
                [[bin]]
                name = "fixture"
                path = "main.rs"
                [workspace]
                [profile.release-checks]
                inherits = "release"
                debug-assertions = true
                overflow-checks = true
            "#).unwrap();
        }
        if paired {
            std::fs::create_dir_all(&out).unwrap();
            std::fs::write(out.join("meta.rs"), "pub const MASK: u64 = 42;").unwrap();
            for (file, text) in PAIR { std::fs::write(root.join(file), text).unwrap(); }
        }
        // This fixture uses only primitive arithmetic. Keep the isolated
        // loads small while exercising the same std and Cargo graph recipe.
        let std = dir.join("sysroot");
        for name in ["core", "std"] {
            std::fs::create_dir_all(std.join(name)).unwrap();
            let text = if fixture == LeaseFixture::Std && name == "core" {
                r#"#![no_std]
                #[inline(never)] pub extern "C" fn profile_probe(x: *mut u64) {
                    let mask = if cfg!(relax_overflow_checks) { 55 } else if cfg!(relax_portable_simd) { 61 } else { 42 };
                    unsafe { *x ^= mask; }
                }"#
            } else { "#![no_std]" };
            std::fs::write(std.join(name).join("lib.rs"), text).unwrap();
        }
        std::env::set_var("RELAX_STD", &std);
        std::env::set_var("RELAX_WORKSPACE", &root);
        crate::borrowck::lazy::disable_gandalf();
        let unit = |name: &str, kind: &str, file: &str, deps| GraphUnit {
            pkg_id: format!("path+file://{}#{name}@0.1.0", root.display()), name: name.into(),
            kind: vec![kind.into()], src_path: root.join(file).display().to_string(), edition: "2021".into(), deps, ..Default::default()
        };
        let mut units = vec![unit("fixture", if paired { "lib" } else { "bin" }, "main.rs", vec![])];
        if paired {
            units.push(unit("shell", "lib", "lib.rs", vec![(0, "fixture".into())]));
            units.push(unit("shell", "bin", "shell.rs", vec![(1, "shell".into())]));
        }
        let app = if paired { "shell" } else { "fixture" };
        let order: Vec<_> = (0..units.len()).collect();
        let mut graph = crate::unitgraph::load_with_profile(&Units {
            roots: vec![units.len() - 1], units, ..Default::default()
        }, false, false, None).unwrap();
        if paired { graph.env[0].push(("OUT_DIR".into(), out.display().to_string())); }
        let mut parent = crate::Session::default();
        parent.options.tier1 = true;
        let (sess, _) = lease_session(&parent);
        jit::set_upgrade_limits(jit::UpgradeLimits { min_free_ram_bytes: 0, ..Default::default() });
        let front = |purpose, checked: bool| {
            let _job = jit::compile_job();
            let _graph = lease_graph();
            if fixture == LeaseFixture::Std && matches!(purpose, LoadFor::Prewarm) {
                let resolved = lease_prewarm::resolve_installed(&sess, root.to_str().unwrap(), app,
                    root.join("Cargo.toml").to_str().unwrap(), &["--bin".into(), app.into(), "--offline".into()],
                    checked.then_some("release-checks")).unwrap();
                let g = &resolved.g;
                assert!(g.crates[g.root].bin && !g.crates[g.root].harness);
                assert_eq!(resolved.cfgs[g.root].holds("debug_assertions"), checked);
                assert_eq!(resolved.cfgs[g.root].holds("overflow_checks"), checked);
                return lease_front(&sess, root.to_str().unwrap(), g, &resolved.order, &resolved.cfgs, purpose).unwrap();
            }
            let mut cfgs = vec![crate::program_cfg(&sess, &[]); order.len()];
            if checked { cfgs[graph.root].set.extend(["debug_assertions".to_string(), "overflow_checks".to_string()]); }
            lease_front(&sess, root.to_str().unwrap(), &graph, &order, &cfgs, purpose).unwrap()
        };
        let open = |mode| Arc::new(PoolPublisher::new(DesktopPool::open(&pool, mode).unwrap()));
        let prewarm = |checked, interrupt| {
            let publisher = open(Mode::On);
            let fence = SourceFence { sequence: publisher.source_sequence(), seal: Digest32([7; 32]) };
            let (mut owner, loaded) = front(LoadFor::Prewarm, checked);
            let code = Arc::downgrade(&owner.unit.code);
            let inputs = Arc::downgrade(owner.unit.prog.crates[loaded.root_crate as usize].env().unwrap().lease_inputs().unwrap());
            // The compiler can yield to foreground work even when the OS pause
            // probe below has seen no lease, cancellation, or memory pressure.
            if interrupt { jit::set_upgrade_probes(|| true, || u64::MAX); }
            let result = lease_prewarm::prepare(&mut owner.unit, loaded.root_crate, app, publisher,
                fence, 0, Arc::new(move || (fence.sequence, 0)), 1, &|| Ok(false));
            if interrupt { jit::set_upgrade_probes(|| false, || u64::MAX); }
            drop(owner);
            assert!(code.upgrade().is_none() && inputs.upgrade().is_none());
            if interrupt {
                assert!(matches!(result, Err(lease_prewarm::PrepareError::Interrupted)));
                return;
            }
            let mut write = result.unwrap();
            assert!(write.o3_functions() > 0);
            if paired { assert_eq!(write.o3_functions(), 1, "only the independent dependency can publish"); }
            assert!(write.store().unwrap() > 0);
        };
        prewarm(false, false);
        let reader = open(Mode::ReadOnly);
        let generation = || *PoolGenerationLease::pin(reader.clone()).unwrap().unwrap().selector();
        let spec = AppSpec { package: app.into(), id: Some(1), ..Default::default() };
        let run = |lease, text, checked, expected: u64, hit| {
            let before = generation();
            let tree = Arc::new(Tree { root: root.display().to_string(), id: lease, text, paired });
            let source = Arc::downgrade(&tree);
            let binding = vfs::bind_source(tree);
            let id = prepare(&spec).unwrap();
            let (mut owned, loaded) = front(LoadFor::Domain(id), checked);
            let u = &mut owned.unit;
            attach_lease_cache(u, app, reader.clone()).unwrap();
            assert!(u.aux && u.tier1.is_none() && u.cache.is_some());
            let code = Arc::downgrade(&u.code);
            let inputs = Arc::downgrade(u.prog.crates[loaded.root_crate as usize].env().unwrap().lease_inputs().unwrap());
            let (slot, entry) = crate::owner::call(crate::owner::Class::Program, || {
                let leaf = u.prog.crates.iter().position(|c| u.prog.syms.str(c.name) == "fixture").unwrap() as u32;
                if paired {
                    assert_eq!(u.prog.crates.iter().filter(|c| u.prog.syms.str(c.name) == app).count(), 2);
                } else { assert_eq!(leaf, loaded.root_crate); }
                let slot = if fixture == LeaseFixture::Std {
                    assert_eq!(u.prog.std_overflow_checks, checked);
                    assert_eq!(u.prog.std_simd, lease == "simd");
                    crate::cache::tests::slot(u, u.prog.prelude_crate.unwrap(), "profile_probe")
                } else { crate::cache::tests::slot(u, leaf, "main") };
                (slot, u.entry(slot))
            });
            let mut value = 5u64;
            // SAFETY: this test owns the unpublished unit and its fixture takes one writable u64.
            unsafe { jit::call_jit(loaded.unit, entry, (&raw mut value) as u64) }.unwrap_or_else(|e| panic!("{}", e.message));
            assert_eq!(value, 5 ^ expected);
            let u = &owned.unit;
            let kind = u.code.read().unwrap().kind_of(u.fns[slot as usize].code);
            assert_eq!(u.cache.as_ref().unwrap().pool_view().linked_code_key(slot).is_some(), hit, "{lease} {kind:?}");
            assert_eq!(u.stats.tier1_cached, u32::from(hit), "{lease} {kind:?}");
            if hit { assert_eq!(kind, jit::CodeKind::new(jit::tier::O3, jit::origin::CACHE)); }
            else { assert_eq!(kind.origin, jit::origin::FRESH); }
            drop(binding);
            let base = u.syms.dom0();
            let token = {
                let mut ds = domains();
                let d = ds.iter_mut().find(|d| d.info.id == id).unwrap();
                d.compiling = false;
                d.info.base = base;
                d.info.state = DomainState::Running;
                d.owned = Some(owned);
                let token = reserve_main(d, 0, "lease".into());
                count_loading(&ds);
                token
            };
            assert!(source.upgrade().is_some());
            thread_finished(base, token);
            wait_thread_done(id);
            retire(id).unwrap();
            assert!(still_owned(id).is_none());
            assert!(source.upgrade().is_none() && code.upgrade().is_none() && inputs.upgrade().is_none());
            assert_eq!(generation(), before);
        };
        let release = generation();
        if fixture == LeaseFixture::Std {
            let simd = r#"#![no_std] #![feature(portable_simd)] pub extern "C" fn main(x: *mut u64) { core::profile_probe(x); }"#;
            run("release", src, false, 42, true);
            run("checked", src, true, 55, false);
            run("simd", simd, false, 61, false);
            assert_eq!(generation(), release);
            prewarm(true, true);
            assert_eq!(generation(), release);
            prewarm(true, false);
            let both = generation();
            assert!(both.current.generation > release.current.generation);
            run("checked-a", src, true, 55, true);
            run("checked-b", src, true, 55, true);
            run("again", src, false, 42, true);
            run("simd", simd, false, 61, false);
            assert_eq!(generation(), both);
        } else {
            run("alpha", src, false, 42, true);
            run("beta", src, false, 42, true);
            run("beta", dirty, false, 49, false);
            if paired {
                std::fs::write(out.join("meta.rs"), "pub const MASK: u64 = 55;").unwrap();
                run("changed-output", src, false, 55, false);
            }
            assert_eq!(generation(), release);
        }
        drop(reader);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_exclusive_graph_waits_for_resident_loaders_outside_its_job() {
        isolated_test!(an_exclusive_graph_waits_for_resident_loaders_outside_its_job);
        let shared = resident_graph();
        std::thread::spawn(|| drop(resident_graph())).join().unwrap();
        let (send, waiting) = std::sync::mpsc::channel();
        let writer = std::thread::spawn(move || {
            let _job = jit::compile_job();
            send.send(()).unwrap();
            let _graph = exclusive_graph();
            assert!(GRAPHS.try_read().is_err());
        });
        waiting.recv().unwrap();
        // Compile jobs park only once none counts as running: the waiting writer's must not.
        jit::allocator_swap(0);
        jit::allocator_swap(1);
        assert!(!writer.is_finished());
        drop(shared);
        writer.join().unwrap();
        assert!(GRAPHS.try_write().is_ok());
    }

    #[test]
    fn lease_history_drains_after_failed_load_and_final_observer() {
        isolated_test!(lease_history_drains_after_failed_load_and_final_observer);
        let mut spec = AppSpec { package: "fixture".into(), id: Some(1), ..Default::default() };
        let app = prepare(&spec).unwrap();
        loading_failed(app, "resident");
        let history = domains().len();
        let observed = std::sync::Arc::new(AtomicBool::new(false));
        let callback = observed.clone();
        set_observer(move |id, status| {
            if id != 3 { return; }
            let reporting = domains().iter().any(|d| d.info.id == id && d.reclaiming);
            if reporting {
                release_lease(id);
                assert_eq!(state(id).as_ref(), Some(status));
                callback.store(true, Ordering::Release);
            }
        });
        for id in 2..6 {
            spec.id = Some(id);
            assert_eq!(prepare_lease(&spec).unwrap(), id);
            if id == 2 {
                release_lease(id);
                assert!(still_owned(id).is_some());
            }
            loading_failed(id, "lease");
            if id >= 4 {
                assert_eq!(state(id), Some(DomainState::Crashed("lease".into())));
                retire(id).unwrap();
                release_lease(id);
            }
            assert_eq!(state(id), None);
            assert_eq!(domains().len(), history);
        }
        assert!(observed.load(Ordering::Acquire));
        release_lease(app);
        assert_eq!(state(app), Some(DomainState::Crashed("resident".into())));
    }

    #[test]
    fn lease_reclamation_can_leave_the_compiler_owner() {
        isolated_test!(lease_reclamation_can_leave_the_compiler_owner);
        use std::sync::{Arc, atomic::AtomicUsize};
        let spec = AppSpec { package: "fixture".into(), id: Some(1), ..Default::default() };
        let reaped = Arc::new(AtomicUsize::new(0));
        let count = reaped.clone();
        set_observer(move |id, _| {
            assert_eq!(id, 1);
            assert!(!crate::owner::is_owner());
            count.fetch_add(1, Ordering::SeqCst);
        });
        use crate::inspect::{self, Req, Out};
        use std::ffi::c_void;
        extern "C" fn query(_: *const u8, _: usize, sink: extern "C" fn(*const u8, usize, *mut c_void), ctx: *mut c_void) {
            let reply = format!("{} {:p}\n", relax_domain_id(), jit::cur_unit());
            sink(reply.as_ptr(), reply.len(), ctx);
        }
        extern "C" fn open(_: *const u8, _: usize, _: inspect::ServiceSink, _: *mut c_void) -> usize { 0 }
        extern "C" fn close(_: usize) {}
        let mut previous: Option<Callback> = None;
        let mut prior_request: Option<String> = None;
        for (i, exit_waiter) in [true, false].into_iter().enumerate() {
            let id = prepare_lease(&spec).unwrap();
            let (mut unit, _) = jit::tests::unit_of("lease_exit", "#![no_std] pub fn body() {}", &["body"], false);
            unit.aux = true;
            unit.tier1 = None;
            let base = unit.syms.dom0();
            let held = Arc::downgrade(&unit.domain_load);
            let private = &raw mut *unit;
            let (token, scope) = {
                let mut ds = domains();
                let d = ds.iter_mut().find(|d| d.info.id == id).unwrap();
                d.compiling = false;
                d.info.base = base;
                d.info.state = DomainState::Running;
                d.info.first_frame_ms = Some(0.0);
                let lease = Some(LeaseState { exit_waiter, ..Default::default() });
                d.owned = Some(OwnedUnit { unit, lease });
                let token = reserve_main(d, 0, "lease".into());
                let scope = Callback { id, base, started: d.started };
                count_loading(&ds);
                (token, scope)
            };
            let mut admissions = 0;
            assert_eq!(settle_lease(id, &AtomicBool::new(true), || panic!("stopped")), 0);
            assert_eq!(settle_lease(id, &AtomicBool::new(false), || { admissions += 1; true }), 0);
            assert_eq!(settle_lease(id, &AtomicBool::new(false), || panic!("already settled")), 0);
            assert_eq!(admissions, 1);
            if let Some(old) = previous.replace(scope) {
                assert!(old.call(|| panic!("old callback entered a new lease")).is_none());
            }
            let caller = jit::cur_unit();
            let commands = ["click", "move", "drag", "scroll", "key", "type", "resize", "quit", "close", "tweak", "log"];
            with_lease(id, || {
                assert_eq!(current_lease(), Some(id));
                for name in commands {
                    inspect::relax_register_inspect(name.as_ptr(), name.len(), query);
                }
                inspect::relax_register_remote_service(b"app".as_ptr(), 3, 1, open, close);
                if let Some(request) = &prior_request {
                    assert!(inspect::engine_req::reply(request, "working", "late").is_err());
                }
                prior_request = Some(inspect::engine_req::post("fixture\0command request").unwrap());
            }).unwrap();
            assert!(inspect::domain_service(id, "app").is_some());
            assert!(inspect::domain_service(id + 1, "app").is_none());
            for cmd in commands {
                let mut bytes = Vec::new();
                let req = Req::parse(cmd);
                let mut out = Out::new(&mut bytes);
                assert!(!inspect::domain_command(id + 1, &req, &mut out));
                assert!(inspect::domain_command(id, &req, &mut out));
                assert_eq!(String::from_utf8(bytes).unwrap(), format!("{id} {private:p}\n"));
                assert_eq!(jit::cur_unit(), caller);
            }
            with_lease(id, || {
                // A pause racing with the stop must not need a subsequent continue.
                begin_stop(id);
                inspect::instrument::park_here(u64::MAX, "P1", "fixture", "");
                assert!(inspect::instrument::parked_break(None).is_none());
            }).unwrap();
            inspect::stop_domain(id);
            assert!(inspect::domain_service(id, "app").is_none());
            assert!(!inspect::program_provides("click"));
            if exit_waiter {
                crate::owner::call(crate::owner::Class::Program, || thread_finished(base, token));
                assert!(held.upgrade().is_some());
                assert_eq!(reaped.load(Ordering::SeqCst), i);
            } else {
                thread_finished(base, token);
                assert!(held.upgrade().is_none(), "without a waiter release remains synchronous");
            }
            wait_thread_done(id);
            retire(id).unwrap();
            assert!(held.upgrade().is_none());
            assert!(still_owned(id).is_none());
            assert_eq!(reaped.load(Ordering::SeqCst), i + 1);
            assert_eq!(state(id), Some(DomainState::Stopped));
        }
        release_lease(1);
        assert_eq!(state(1), None);
    }

    #[test]
    fn lease_notifications_are_incremental_and_independent() {
        let mut a = LeaseState::default();
        let mut b = LeaseState::default();
        a.land(&["/src/main.rs".into()]);
        b.land(&["/src/ui.splash".into()]);
        assert_eq!(a.since(0), "1 vlid\n/src/main.rs\n");
        assert_eq!(a.since(1), "1 -\n");
        a.land(&["/src/resource".into()]);
        assert_eq!(a.since(1), "2 -\n\u{1e}/src/resource\n");
        assert_eq!(b.since(0), "1 -\n\u{1e}/src/ui.splash\n");
    }

    /// A MakepadOS receiver's code pool on this host's architecture, with a
    /// parent's seal and its child's on one source fence.
    #[cfg(all(unix, any(target_arch = "aarch64", target_arch = "x86_64")))]
    struct PoolRun {
        target: jit::cache_target::MakepadOsTarget,
        session: std::sync::Arc<crate::Session>,
        keys: Option<crate::codegen_id::TargetKeyOverride>,
        dir: std::path::PathBuf,
        pool: std::sync::Arc<crate::cache::pool_publish::PoolPublisher<crate::cache::pool_desktop::DesktopPool>>,
        parent: relax_pool_wire::recipe::AppSeal,
        child: relax_pool_wire::recipe::AppSeal,
        source: relax_pool_wire::SourceFence,
    }

    #[cfg(all(unix, any(target_arch = "aarch64", target_arch = "x86_64")))]
    impl PoolRun {
        const PARENT: &str = "#![no_std] pub fn main() {}";
        const CHILD: &str = "#![no_std] #[inline(never)] fn twice(x:u64)->u64{x*2} pub fn main(){let _x=twice(3);}";

        fn new(name: &str) -> Self {
            use crate::codegen_id::{set_target_key_override, TargetKeyOverride};
            use jit::cache_target::MakepadOsTarget;
            crate::borrowck::lazy::disable_gandalf();
            let target = if cfg!(target_arch = "x86_64") { MakepadOsTarget::X86_64 } else { MakepadOsTarget::Arm64Llsc };
            let mut session = crate::Session::default();
            session.options.live = false;
            target.configure(&mut session.options);
            let session = std::sync::Arc::new(session);
            let keys = set_target_key_override(Some(TargetKeyOverride::for_prewarm(&session, target, 11, 12).unwrap()));
            let dir = std::env::temp_dir().join(format!("relax-domain-{name}-{}", std::process::id()));
            let pool = crate::store::desktop_pool(&dir.join("code")).unwrap();
            let parent = target.test_seal();
            let mut child = parent;
            child.key.app_id_digest = relax_pool_wire::recipe::pool_app_digest("child");
            let source = relax_pool_wire::SourceFence { sequence: pool.source_sequence(), seal: parent.source_seal };
            Self { target, session, keys, dir, pool, parent, child, source }
        }

        /// Publishes `seal`'s image of `src` on the run's sources, with its
        /// FastPage sections when `paged`; `src` may import the host functions `exports`.
        /// Returns the generation it selected.
        fn publish(&self, seal: relax_pool_wire::recipe::AppSeal, src: &str, paged: bool, exports: &[&str]) -> u64 {
            use crate::cache::pool_publish::PublishRequest;
            use relax_pool_wire::PoolLease;
            let name = if seal == self.child { "child" } else { "parent" };
            let mut graph = self.target.test_graph(&self.dir.join(name), src);
            let exports = exports.iter().map(|e| e.to_string()).collect();
            let image = self.target.prepare_target_pool(&mut graph, &Default::default(), self.dir.join(name).join("rows"), seal, &exports, &[]).unwrap();
            let request = PublishRequest { source: self.source, overlay_gen: 0, attempts: 1, cancel: &relax_pool_wire::NeverCancel };
            if paged { return image.publish(&self.pool, request).unwrap().selector.current.generation; }
            image.publish_canonical(&self.pool, request);
            PoolGenerationLease::pin(self.pool.clone()).unwrap().unwrap().selector().current.generation
        }

        fn finish(self) {
            crate::codegen_id::set_target_key_override(self.keys);
            std::fs::remove_dir_all(self.dir).unwrap();
        }
    }

    #[cfg(all(unix, any(target_arch = "aarch64", target_arch = "x86_64")))]
    #[test]
    fn pooled_child_runs_on_the_parent_lease_and_rolls_back_before_entry() {
        isolated_test!(pooled_child_runs_on_the_parent_lease_and_rolls_back_before_entry);
        exercise_pooled_child(From::Canonical);
    }

    #[cfg(all(unix, any(target_arch = "aarch64", target_arch = "x86_64")))]
    #[test]
    fn fast_pool_parent_reopens_a_child_with_fresh_storage() {
        isolated_test!(fast_pool_parent_reopens_a_child_with_fresh_storage);
        exercise_pooled_child(From::Paged);
    }

    #[cfg(all(unix, any(target_arch = "aarch64", target_arch = "x86_64")))]
    #[test]
    fn an_archived_parent_reopens_a_child_of_its_archive() {
        isolated_test!(an_archived_parent_reopens_a_child_of_its_archive);
        exercise_pooled_child(From::Archive);
    }

    /// Where a run and its children link from.
    #[cfg(all(unix, any(target_arch = "aarch64", target_arch = "x86_64")))]
    #[derive(Clone, Copy, PartialEq)]
    enum From { Canonical, Paged, Archive }

    #[cfg(all(unix, any(target_arch = "aarch64", target_arch = "x86_64")))]
    fn exercise_pooled_child(from: From) {
        let paged = from != From::Canonical;
        use crate::cache::pool_runtime::AppFactEnv;
        use crate::codegen_id;
        use jit::{pool_link::PoolHost, PoolDemandRequest};
        use relax_pool_wire::{recipe::pool_app_digest, NeverCancel};
        use std::sync::{Arc, RwLock};

        let mut fx = PoolRun::new("pool");
        // An archive holds release builds.
        if from == From::Archive { for seal in [&mut fx.parent, &mut fx.child] { seal.key.profile_digest = crate::cache::pool_publish::release_profile(); } }
        let (session, parent, child, source) = (fx.session.clone(), fx.parent, fx.child, fx.source);
        // MakepadOS encodes the Linux TLS key, which also reaches domain statics. Darwin, and
        // Linux under Relax (a two-load key: `x64::TLS_TWO_LOAD`), execute the same sealed call
        // graph without the thread-pointer accesses.
        let program = if cfg!(all(target_os = "linux", not(relax))) {
            "#![no_std] #![feature(thread_local)] pub static mut VALUE:u64=3; #[thread_local] static mut LOCAL:u64=0;
             #[inline(never)] fn twice(x:u64)->u64{x*2} pub fn main(){unsafe{LOCAL+=VALUE; VALUE=twice(LOCAL)}}"
        } else {
            PoolRun::CHILD
        };
        fx.publish(parent, PoolRun::PARENT, paged, &[]);
        fx.publish(child, program, paged, &[]);
        let lease = PoolGenerationLease::pin(fx.pool.clone()).unwrap().unwrap();
        struct Held(Vec<u8>);
        impl AsRef<[u8]> for Held { fn as_ref(&self) -> &[u8] { &self.0 } }
        impl relax_pool_wire::MappedBytes for Held {}
        let archive = (from == From::Archive).then(|| {
            let bytes = crate::cache::pool_archive::release_archive(&*fx.pool, &NeverCancel).unwrap();
            let archive = crate::cache::pool_app::ReleaseArchive::open(Arc::new(Held(bytes)), None).unwrap();
            for seal in [&parent, &child] {
                assert_eq!(archive.app_state(&seal.key.app_id_digest).unwrap(), Some((Some(*seal), true)));
            }
            assert_eq!(archive.app_state(&pool_app_digest("absent")).unwrap(), None);
            archive
        });
        let abi = codegen_id::pool_abi().0;
        let facts = |seal| Arc::new(AppFactEnv::new(seal, abi).unwrap());
        let demand = |facts| PoolDemandRequest { facts, abi_flags: 0, reach: Default::default(), cancel: Arc::default() };
        let host = PoolHost::for_receiver(&parent, abi, 0, &[]).unwrap();
        let parent_facts = facts(&parent);
        let request = PoolLinkRequest { session: &session, seal: parent, source, current: Arc::new(RwLock::new(source)),
            dispatch_abi: abi, routes_allocator: false, host: &host, facts: &*parent_facts, callbacks: &[], workers: 1, cancel: &NeverCancel, slabs: None };
        let start = |spec: &AppSpec, id, req: &PoolLinkRequest<'_>, demand, check: &dyn Fn() -> bool| match &archive {
            Some(archive) => start_archived_in_run(spec, id, archive, parent, req, demand, None, check),
            None => start_pooled_in_run(spec, id, RunGeneration { lease: &lease, seal: parent }, req, demand, None, check),
        };
        let out = if let Some(archive) = &archive {
            jit::pool_link::launch_archive(archive, &request, demand(parent_facts.clone()), || Ok(()), || true).unwrap().0
        } else if paged {
            let (out, ()) = jit::pool_link::launch_paged(&lease, &request, demand(parent_facts.clone()), || Ok(())).unwrap();
            assert!(jit::jit_obs().snapshot().counters.mapped_o3_baseline > 0);
            out
        } else {
            jit::pool_launch(&lease, &request, demand(parent_facts.clone())).unwrap()
        };
        let mut wm = out.unit;
        wm.retired = true;
        let up = &mut *wm as *mut Unit;
        // SAFETY: this isolated process keeps the boot unit until the child
        // and its TLS destructors have exited, then clears both pointers.
        unsafe { jit::set_runtime_unit(up); crate::run::set_running_unit(up); }
        let before = jit::jit_obs().snapshot().counters;
        static DROPPED_WHILE_PINNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        extern "C" fn on_exit(_: *mut std::ffi::c_void) {
            let pinned = domains().iter().any(|d| d.info.id == 1 && !d.thread_done
                && d.threads.iter().any(|t| t.token == d.main));
            DROPPED_WHILE_PINNED.store(pinned, Ordering::Release);
        }
        let primary = AppSpec { package: "parent".into(), id: Some(1), around: Some(Arc::new(|run| {
            let key = tls_key_create(current(), on_exit as *const () as usize, false);
            crate::domain_threads::key_set(key, std::ptr::addr_of!(DROPPED_WHILE_PINNED).cast());
            run();
        })), ..Default::default() };
        let primary_id = prepare(&primary).unwrap();
        crate::run::set_app_domain(primary_id);
        let slots = jit::BootSlots { main: out.main, lang: out.lang, ctors: out.ctors };
        let handoff = crate::run::Handoff::Linked { root: 0, slots, allocator: None };
        start_prepared(up, primary, primary_id, Some(handoff)).unwrap();
        wait_thread_done(primary_id);
        assert!(DROPPED_WHILE_PINNED.load(Ordering::Acquire));
        assert_eq!(state(primary_id), Some(DomainState::Exited(0)));
        assert_eq!(wm.hydrate.state(), jit::HydrateState::Deferred);
        if archive.is_some() { jit::pool_demand::check_settled_archive(&wm); }
        assert_eq!(still_owned(primary_id), None);
        let child_facts = facts(&child);
        let child_host = PoolHost::for_receiver(&child, abi, 0, &[]).unwrap();
        let mut req = PoolLinkRequest { seal: child, host: &child_host, facts: &*child_facts, ..request };
        let result = Arc::new(AtomicU64::new(0));
        let seen = result.clone();
        let spec = AppSpec { package: "child".into(), id: Some(7), around: Some(Arc::new(move |run| {
            run();
            let ds = domains();
            let d = ds.iter().find(|d| d.info.id == 7).unwrap();
            let unit = &d.owned.as_ref().unwrap().unit;
            assert_eq!(unit.hydrate.state(), jit::HydrateState::Deferred);
            if cfg!(all(target_os = "linux", not(relax))) {
                let data = &unit.hydrate.pool_bridge().unwrap().boot.storage.statics[0];
                // SAFETY: main returned and this thread still pins its only u64 static.
                seen.store(unsafe { (data.address as *const u64).read_unaligned() }, Ordering::Release);
            }
        })), ..Default::default() };
        let id = prepare(&spec).unwrap();
        let try_start = |req: &PoolLinkRequest<'_>, check: &dyn Fn() -> bool| {
            start(&spec, id, req, demand(child_facts.clone()), check)
        };
        req.seal.host_provided_abi = child.abi;
        assert!(matches!(try_start(&req, &|| true), Err(PoolLinkError::AppSealMismatch)));
        req.seal = child;
        req.seal.key.app_id_digest = pool_app_digest("absent");
        // The child's facts cannot attest a different package. With the
        // right seal and receiver for that package, its absence is a miss.
        assert!(matches!(try_start(&req, &|| true), Err(PoolLinkError::AppSealMismatch)));
        let absent = facts(&req.seal);
        let host = PoolHost::for_receiver(&req.seal, abi, 0, &[]).unwrap();
        let other = PoolLinkRequest { facts: &*absent, host: &host, current: req.current.clone(), ..req };
        let miss = start(&spec, id, &other, demand(absent.clone()), &|| true);
        assert!(match miss { Err(PoolLinkError::MissingCompulsoryObject(_)) => archive.is_none(), Err(PoolLinkError::AppSealMismatch) => archive.is_some(), _ => false }, "{miss:?}");
        req.seal = child;
        let mut tls_used = || (wm.tls_alloc(0, 1), crate::os::tls::static_tls_arena().map(|(arena, _)| arena.in_use()));
        let tls = tls_used();
        // Source mutation at the last fence, after the thread was created.
        let checked = std::cell::Cell::new(false);
        let separate = PoolLinkRequest { current: Arc::new(RwLock::new(source)), ..req };
        let stale = try_start(&separate, &|| {
            assert!(jit::pool_demand::background_prelink_paused(), "background prelink reads beside the launch");
            if !checked.replace(true) { return true; }
            assert!(req.current.try_write().is_err(), "the parent source must still be pinned");
            assert!(separate.current.try_write().is_err(), "the child source must still be pinned");
            false
        });
        assert!(matches!(stale, Err(PoolLinkError::AppSealMismatch)), "{stale:?}");
        assert!(!jit::pool_demand::background_prelink_paused(), "a refused launch ends its pause");
        assert_eq!(tls_used(), tls);
        let rolled_back = jit::jit_obs().snapshot().counters;
        assert_eq!(rolled_back.linked_o3_baseline, before.linked_o3_baseline);
        assert_eq!(rolled_back.mapped_o3_baseline, before.mapped_o3_baseline);
        let pending = info(id).unwrap();
        assert_eq!((pending.base, pending.threads, result.load(Ordering::Acquire)), (0, 0, 0));
        assert!(matches!(pending.state, DomainState::Compiling(_)));
        // A child reuses slot numbers in its own dispatch table.
        let parent_decision = jit::ObsDecision::Selected(jit::SelectionReason::DemandLinked);
        jit::jit_obs().record_decision(0, parent_decision);
        assert_eq!(try_start(&req, &|| true).unwrap(), id);
        assert_eq!(jit::jit_obs().symbol_decision(0), Some(parent_decision));
        wait_thread_done(id);
        assert_eq!(state(id), Some(DomainState::Exited(0)));
        if cfg!(all(target_os = "linux", not(relax))) {
            assert_eq!(result.load(Ordering::Acquire), 6);
            assert_ne!(tls_used(), tls);
        }
        assert_eq!(still_owned(id), None);
        result.store(0, Ordering::Release);
        let reopened = prepare(&spec).unwrap();
        assert_eq!(reopened, id);
        assert_eq!(try_start(&req, &|| true).unwrap(), reopened);
        assert_eq!(jit::jit_obs().symbol_decision(0), Some(parent_decision));
        wait_thread_done(reopened);
        assert_eq!(state(reopened), Some(DomainState::Exited(0)));
        if cfg!(all(target_os = "linux", not(relax))) {
            assert_eq!(result.load(Ordering::Acquire), 6, "each launch owns its static and TLS initializers");
        }
        assert_eq!(still_owned(reopened), None);
        assert_eq!(jit::current_unit(), up);
        assert_eq!(wm.hydrate.state(), jit::HydrateState::Deferred);
        let after = jit::jit_obs().snapshot().counters;
        assert_eq!(after.frontend_requests, before.frontend_requests);
        assert_eq!(after.frontend_starts, before.frontend_starts);
        assert_eq!(after.fns_compiled, before.fns_compiled);
        assert_eq!(after.legacy_reads, before.legacy_reads);
        assert_eq!(after.legacy_mappings, before.legacy_mappings);
        assert!(after.linked_o3_baseline > before.linked_o3_baseline);
        if paged {
            assert_eq!(after.dict_rows_visited, before.dict_rows_visited, "mapped children never reopen the canonical dictionary");
            assert!(after.direct_installs > before.direct_installs, "the child links its callee on its own demand");
        } else {
            assert!(after.dict_rows_visited > before.dict_rows_visited);
        }
        let again = prepare(&spec).unwrap();
        begin_stop(again);
        assert!(matches!(try_start(&req, &|| true), Err(PoolLinkError::Cancelled)));
        loading_failed(again, "cancelled");
        assert_eq!(state(again), Some(DomainState::Stopped));
        // Another window of the run's own app links the record the run booted from.
        let own = PoolHost::for_receiver(&parent, abi, 0, &[]).unwrap();
        let twin = AppSpec { package: "parent".into(), id: Some(8), ..Default::default() };
        let twin_id = prepare(&twin).unwrap();
        let second = PoolLinkRequest { seal: parent, host: &own, facts: &*parent_facts, current: req.current.clone(), ..req };
        assert_eq!(start(&twin, twin_id, &second, demand(parent_facts.clone()), &|| true).unwrap(), twin_id);
        wait_thread_done(twin_id);
        assert_eq!(state(twin_id), Some(DomainState::Exited(0)));
        unsafe { crate::run::set_running_unit(std::ptr::null_mut()); jit::clear_runtime_unit_for_test(up); }
        drop((wm, lease));
        fx.finish();
    }

    #[cfg(all(unix, any(target_arch = "aarch64", target_arch = "x86_64")))]
    #[test]
    fn a_cold_parent_links_a_child_published_after_its_generation() {
        isolated_test!(a_cold_parent_links_a_child_published_after_its_generation);
        use crate::cache::pool_runtime::AppFactEnv;
        use jit::{pool_link::PoolHost, PoolDemandRequest};
        use relax_pool_wire::{Digest32, NeverCancel, PoolLease, TierRank};
        use std::sync::{Arc, RwLock};

        let fx = PoolRun::new("cold-pool");
        // A cold boot publishes its own generation and holds it for the run.
        let held = fx.publish(fx.parent, PoolRun::PARENT, true, &[]);
        let lease = PoolGenerationLease::pin(fx.pool.clone()).unwrap().unwrap();
        // Background prewarm then publishes the child on the same sources.
        let newer = fx.publish(fx.child, PoolRun::CHILD, true, &[]);
        assert!(lease.selector().current.generation == held && newer > held);
        let abi = crate::codegen_id::pool_abi().0;
        let facts = Arc::new(AppFactEnv::new(&fx.child, abi).unwrap());
        let host = PoolHost::for_receiver(&fx.child, abi, 0, &[]).unwrap();
        let request = PoolLinkRequest { session: &fx.session, seal: fx.child, source: fx.source, current: Arc::new(RwLock::new(fx.source)),
            dispatch_abi: abi, routes_allocator: false, host: &host, facts: &*facts, callbacks: &[], workers: 1, cancel: &NeverCancel, slabs: None };
        let absent = jit::pool_link::link_pending(&lease, &request).err();
        assert!(matches!(absent, Some(PoolLinkError::MissingCompulsoryObject(app)) if app == fx.child.key.app_id_digest), "{absent:?}");
        let path = fx.dir.join("cold.rs");
        std::fs::write(&path, PoolRun::PARENT).unwrap();
        let mut prog = crate::program::Program::new(&fx.session);
        prog.load_crate("cold", path.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&fx.session, &[]), vec![]).unwrap();
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        let mut wm = Unit::new(prog, tcx, 0);
        wm.retired = true;
        assert!(wm.hydrate.is_ready() && wm.hydrate.pool_bridge().is_none());
        let up = &mut *wm as *mut Unit;
        // SAFETY: this isolated process keeps the boot unit until the child
        // has exited, then clears both pointers.
        unsafe { jit::set_runtime_unit(up); crate::run::set_running_unit(up); }
        let linked = Arc::new(std::sync::Mutex::new(None));
        let seen = linked.clone();
        let spec = AppSpec { package: "child".into(), id: Some(7), around: Some(Arc::new(move |run| {
            run();
            let ds = domains();
            let bridge = ds.iter().find(|d| d.info.id == 7).unwrap().owned.as_ref().unwrap().unit.hydrate.pool_bridge().unwrap();
            let ranks: Vec<_> = bridge.bodies().map(|(_, hit)| hit.object.verdict().rank).collect();
            *seen.lock().unwrap() = Some((bridge.boot.launch.index.generation, ranks));
        })), ..Default::default() };
        let id = prepare(&spec).unwrap();
        let start = |seal, request: &PoolLinkRequest<'_>| {
            let demand = PoolDemandRequest { facts: facts.clone(), abi_flags: 0, reach: Default::default(), cancel: Arc::default() };
            start_pooled_in_run(&spec, id, RunGeneration { lease: &lease, seal }, request, demand, None, || true)
        };
        // Without a bridge the run's seal and this process's pool ABI still bind the child.
        let mut stranger = fx.parent;
        stranger.host_provided_abi = Digest32([0xcd; 32]);
        assert!(matches!(start(stranger, &request), Err(PoolLinkError::AppSealMismatch)));
        let foreign = PoolLinkRequest { dispatch_abi: Digest32([0xab; 32]), current: request.current.clone(), ..request };
        assert!(matches!(start(fx.parent, &foreign), Err(PoolLinkError::AppSealMismatch)));
        let before = jit::jit_obs().snapshot().counters;
        assert_eq!(start(fx.parent, &request).unwrap(), id);
        wait_thread_done(id);
        assert_eq!(state(id), Some(DomainState::Exited(0)));
        assert_eq!(still_owned(id), None);
        let (generation, ranks) = linked.lock().unwrap().take().unwrap();
        assert_eq!(generation, newer);
        assert!(!ranks.is_empty() && ranks.iter().all(|&rank| rank >= TierRank::O3Baseline), "{ranks:?}");
        let after = jit::jit_obs().snapshot().counters;
        assert!(after.linked_o3_baseline > before.linked_o3_baseline);
        assert_eq!(after.fns_compiled, before.fns_compiled);
        // The run keeps its own generation and front.
        assert_eq!(lease.selector().current.generation, held);
        assert!(wm.hydrate.is_ready() && wm.hydrate.pool_bridge().is_none());
        unsafe { crate::run::set_running_unit(std::ptr::null_mut()); jit::clear_runtime_unit_for_test(up); }
        drop((wm, lease));
        fx.finish();
    }

    /// A pooled child that links `twice` and `gate` on its own demand, then waits until the test
    /// creates `<dir>/go` (`GatedRun::open`); with `<dir>/cold` there too it first calls `cold`,
    /// which its image holds (reachable) but no launch links before entry. It reads the files with
    /// the host's `access`: no static or thread-local of its own, so a host that keys its TLS
    /// otherwise than MakepadOS (Darwin, Relax) runs it too.
    #[cfg(all(unix, any(target_arch = "aarch64", target_arch = "x86_64")))]
    fn gated_child(dir: &std::path::Path) -> String {
        let path = |name: &str| {
            let path = dir.join(name).into_os_string().into_string().unwrap();
            assert!(!path.contains(['"', '\\']), "{path}");
            format!("b\"{path}\\0\" as *const [u8; {}] as *const u8", path.len() + 1)
        };
        format!("#![no_std] extern \"C\" {{ fn access(path: *const u8, mode: i32) -> i32; }}
            #[inline(never)] fn twice(x:u64)->u64{{x*2}} #[inline(never)] fn cold(x:u64)->u64{{x+1}}
            #[inline(never)] fn gate(path: *const u8)->i32{{unsafe{{access(path,0)}}}}
            pub fn main(){{let x=twice(3); while gate({go})!=0 {{}} if gate({cold})==0 && cold(x)==0 {{loop{{}}}}}}",
            go = path("go"), cold = path("cold"))
    }

    /// A cold parent running beside `gated_child`'s pooled image, published after the run's
    /// generation (as background prewarm does).
    #[cfg(all(unix, any(target_arch = "aarch64", target_arch = "x86_64")))]
    struct GatedRun {
        fx: PoolRun,
        lease: PoolGenerationLease<crate::cache::pool_publish::PoolPublisher<crate::cache::pool_desktop::DesktopPool>>,
        wm: Box<Unit>,
        facts: std::sync::Arc<crate::cache::pool_runtime::AppFactEnv>,
        host: jit::pool_link::PoolHost,
    }

    #[cfg(all(unix, any(target_arch = "aarch64", target_arch = "x86_64")))]
    impl GatedRun {
        fn new(name: &str) -> Self {
            let fx = PoolRun::new(name);
            fx.publish(fx.parent, PoolRun::PARENT, true, &[]);
            let lease = PoolGenerationLease::pin(fx.pool.clone()).unwrap().unwrap();
            fx.publish(fx.child, &gated_child(&fx.dir), true, &["access"]);
            let abi = crate::codegen_id::pool_abi().0;
            let facts = std::sync::Arc::new(crate::cache::pool_runtime::AppFactEnv::new(&fx.child, abi).unwrap());
            let host = jit::pool_link::PoolHost::for_receiver(&fx.child, abi, 0, &[]).unwrap();
            let path = fx.dir.join("cold.rs");
            std::fs::write(&path, PoolRun::PARENT).unwrap();
            let mut prog = crate::program::Program::new(&fx.session);
            prog.load_crate("cold", path.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&fx.session, &[]), vec![]).unwrap();
            let mut tcx = crate::tcx::Tcx::new();
            tcx.collect(&prog);
            let mut wm = Unit::new(prog, tcx, 0);
            wm.retired = true;
            let up = &mut *wm as *mut Unit;
            // SAFETY: this isolated process keeps the boot unit until `finish`, after every
            // child has exited.
            unsafe { jit::set_runtime_unit(up); crate::run::set_running_unit(up); }
            Self { fx, lease, wm, facts, host }
        }

        fn request(&self) -> PoolLinkRequest<'_> {
            PoolLinkRequest { session: &self.fx.session, seal: self.fx.child, source: self.fx.source,
                current: std::sync::Arc::new(std::sync::RwLock::new(self.fx.source)), dispatch_abi: crate::codegen_id::pool_abi().0,
                routes_allocator: false, host: &self.host, facts: &*self.facts, callbacks: &[], workers: 2, cancel: &relax_pool_wire::NeverCancel, slabs: None }
        }

        /// Starts prepared child `spec` from the pool, keeping its cohort under `cohort`.
        fn start(&self, spec: &AppSpec, cohort: Option<&std::path::Path>) -> DomainId {
            let id = prepare(spec).unwrap();
            let demand = jit::PoolDemandRequest { facts: self.facts.clone(), abi_flags: 0, reach: Default::default(), cancel: Default::default() };
            let run = RunGeneration { lease: &self.lease, seal: self.fx.parent };
            assert_eq!(start_pooled_in_run(spec, id, run, &self.request(), demand, cohort, || true).unwrap(), id);
            id
        }

        /// Lets every running child past its gate (`gated_child`), through `cold` first if `cold`.
        fn open(&self, cold: bool) {
            if cold { std::fs::write(self.fx.dir.join("cold"), b"").unwrap(); }
            std::fs::write(self.fx.dir.join("go"), b"").unwrap();
        }

        /// Closes the gate for the next launch.
        fn close(&self) {
            for name in ["go", "cold"] {
                if let Err(e) = std::fs::remove_file(self.fx.dir.join(name)) { assert_eq!(e.kind(), std::io::ErrorKind::NotFound); }
            }
        }

        fn finish(self) {
            let Self { fx, lease, mut wm, .. } = self;
            // SAFETY: every child has exited; nothing runs in the boot unit.
            unsafe { crate::run::set_running_unit(std::ptr::null_mut()); jit::clear_runtime_unit_for_test(&mut *wm); }
            drop((wm, lease));
            fx.finish();
        }
    }

    /// `f` on running child `id`'s unit and the slot whose name ends with `name`.
    #[cfg(all(unix, any(target_arch = "aarch64", target_arch = "x86_64")))]
    fn child_slot<T>(id: DomainId, name: &str, f: impl FnOnce(&Unit, &crate::cache::pool_bind::Bridge, u32) -> T) -> T {
        let ds = domains();
        let unit = &ds.iter().find(|d| d.info.id == id).unwrap().owned.as_ref().unwrap().unit;
        let b = unit.hydrate.pool_bridge().unwrap();
        let slot = (0..b.slot_count() as u32)
            .find(|&i| jit::pool_demand::slot_diag_name(&unit.hydrate, i).is_some_and(|n| n.ends_with(name))).unwrap();
        f(unit, b, slot)
    }

    #[cfg(all(unix, any(target_arch = "aarch64", target_arch = "x86_64")))]
    fn child_installed(id: DomainId, name: &str) -> bool {
        child_slot(id, name, |_, b, slot| b.installed(slot).is_some())
    }

    /// Child `id` presented its first frame (as `first_present` on its own thread).
    #[cfg(all(unix, any(target_arch = "aarch64", target_arch = "x86_64")))]
    fn presented(id: DomainId) {
        {
            let mut ds = domains();
            let d = ds.iter_mut().find(|d| d.info.id == id).unwrap();
            d.info.first_frame_ms = Some(d.started.elapsed().as_secs_f64() * 1e3);
        }
        CHANGED.notify_all();
    }

    #[cfg(all(unix, any(target_arch = "aarch64", target_arch = "x86_64")))]
    fn wait_for(what: &str, ok: impl Fn() -> bool) {
        let end = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !ok() {
            assert!(std::time::Instant::now() < end, "timed out waiting for {what}");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    /// A pooled child enters with only its startup pack linked, links the rest on its own demand
    /// in its own unit, keeps that demand as its startup cohort once it presented and went
    /// quiet, then links its remaining bodies in the background. Its next launch enters without
    /// waiting for the cohort, which links beside its main. The run's unit, front, decisions and compiles are untouched.
    #[cfg(all(unix, any(target_arch = "aarch64", target_arch = "x86_64")))]
    #[test]
    fn a_pooled_child_links_on_demand_keeps_its_cohort_and_links_its_tail() {
        isolated_test!(a_pooled_child_links_on_demand_keeps_its_cohort_and_links_its_tail);
        use std::sync::{Arc, atomic::AtomicU8};
        let run = GatedRun::new("child-tail");
        let cohort = run.fx.dir.join("cache");
        let file = jit::pool_demand::cohort::path(&cohort, &run.fx.child.key);
        // Whether `twice` was installed when main began: 1 no, 2 yes.
        let entered = Arc::new(AtomicU8::new(0));
        // Whether the entered child waits for its startup stream before it runs.
        let streams = Arc::new(AtomicBool::new(false));
        let (seen, wait) = (entered.clone(), streams.clone());
        let spec = AppSpec { package: "child".into(), id: Some(7), around: Some(Arc::new(move |run| {
            seen.store(1 + child_installed(7, "twice") as u8, Ordering::Release);
            if wait.load(Ordering::Acquire) {
                assert!(jit::pool_demand::background_prelink_paused(), "a tail reads beside the startup stream");
                jit::pool_demand::HOLD_STREAM.store(false, Ordering::Release);
                wait_for("the startup stream", || child_installed(7, "twice") && child_installed(7, "gate"));
            }
            run();
        })), ..Default::default() };
        // The run's decisions, sized as a pool launch sizes them: the child's slots reuse its numbers.
        jit::jit_obs().reserve_symbols(8);
        let parent_decision = jit::ObsDecision::Selected(jit::SelectionReason::DemandLinked);
        jit::jit_obs().record_decision(0, parent_decision);
        let before = jit::jit_obs().snapshot().counters;
        let id = run.start(&spec, Some(&cohort));
        wait_for("the child's demand link", || child_installed(id, "twice"));
        assert_eq!(entered.load(Ordering::Acquire), 1, "a fresh child links twice on its first call");
        assert!(links_from_pool(id) && !links_from_pool(id + 1), "its progress says linking, not JIT");
        assert!(!child_installed(id, "cold"), "nothing links a cold body before the child settles");
        let linked = jit::jit_obs().snapshot().counters;
        assert!(linked.direct_installs > before.direct_installs);
        // With no cohort to stream the launch's pages still stay for the first frame's demand.
        std::thread::sleep(3 * CHILD_QUIET);
        let releases = || jit::pool_demand::LAUNCH_RELEASES.load(Ordering::Relaxed);
        assert_eq!(releases(), 0, "the launch's pages went before its first frame");
        assert!(jit::pool_demand::background_prelink_paused());
        presented(id);
        wait_for("the child's tail", || child_installed(id, "cold"));
        assert_eq!(releases(), 1);
        assert!(file.is_file(), "the settled child keeps its startup cohort");
        // The child spins in `gate`: its demand order (after its launch's) is complete, and only
        // the tail linked `cold`.
        let demanded = |name| child_slot(id, name, |u, _, slot| u.start_order[u.pool_order_len..].contains(&slot));
        assert!(demanded("twice") && demanded("gate"), "the child's own order");
        assert!(!demanded("cold"), "the tail is no demand");
        run.open(false);
        wait_thread_done(id);
        assert_eq!(state(id), Some(DomainState::Exited(0)));
        assert_eq!(still_owned(id), None);
        // The next launch enters before it links any of the kept cohort, which then links beside
        // its main: no call waits for a link.
        run.close();
        entered.store(0, Ordering::Release);
        streams.store(true, Ordering::Release);
        jit::pool_demand::HOLD_STREAM.store(true, Ordering::Release);
        let again = jit::jit_obs().snapshot().counters;
        assert_eq!(run.start(&spec, Some(&cohort)), id);
        run.open(false);
        wait_thread_done(id);
        assert_eq!(state(id), Some(DomainState::Exited(0)));
        assert_eq!(entered.load(Ordering::Acquire), 1, "entry waited for the kept cohort");
        let after = jit::jit_obs().snapshot().counters;
        assert_eq!(after.direct_installs, again.direct_installs, "a warm relaunch demand-linked");
        // A child links on demand while its stream has not come, and its exit ends the stream.
        run.close();
        streams.store(false, Ordering::Release);
        jit::pool_demand::HOLD_STREAM.store(true, Ordering::Release);
        assert_eq!(run.start(&spec, Some(&cohort)), id);
        run.open(true);
        wait_thread_done(id);
        assert_eq!(state(id), Some(DomainState::Exited(0)));
        assert_eq!(still_owned(id), None);
        assert!(!jit::pool_demand::background_prelink_paused(), "an ended child parks the other tails");
        jit::pool_demand::HOLD_STREAM.store(false, Ordering::Release);
        let after = jit::jit_obs().snapshot().counters;
        assert_eq!(jit::jit_obs().symbol_decision(0), Some(parent_decision));
        assert_eq!((after.frontend_requests, after.frontend_starts), (before.frontend_requests, before.frontend_starts));
        assert_eq!(after.fns_compiled, before.fns_compiled);
        assert!(run.wm.hydrate.is_ready() && run.wm.hydrate.pool_bridge().is_none());
        run.finish();
    }

    /// A child that never goes quiet keeps its whole startup before anything of its tail starts.
    #[cfg(all(unix, any(target_arch = "aarch64", target_arch = "x86_64")))]
    #[test]
    fn a_busy_child_keeps_its_startup_before_its_tail() {
        isolated_test!(a_busy_child_keeps_its_startup_before_its_tail);
        use std::sync::Arc;
        let run = GatedRun::new("child-busy");
        let busy = Arc::new(AtomicBool::new(true));
        let wait = busy.clone();
        let spec = AppSpec { package: "child".into(), id: Some(7), around: Some(Arc::new(move |run| {
            let compile = begin_compile();
            wait_for("the end of the child's busy startup", || !wait.load(Ordering::Acquire));
            drop(compile);
            run();
        })), ..Default::default() };
        let id = run.start(&spec, Some(&run.fx.dir.join("cache")));
        let closed = || child_slot(id, "twice", |_, b, _| jit::pool_demand::startup_closed(b));
        presented(id);
        wait_for("the other tails", || !jit::pool_demand::background_prelink_paused());
        assert!(closed(), "the tail began before the child's startup was kept");
        assert!(!child_installed(id, "cold"), "the tail yields to a busy child");
        busy.store(false, Ordering::Release);
        wait_for("the child's tail", || child_installed(id, "cold"));
        run.open(false);
        wait_thread_done(id);
        assert_eq!(state(id), Some(DomainState::Exited(0)));
        assert_eq!(still_owned(id), None);
        run.finish();
    }

    /// Where the board's memory is measured, a child's tail stops at the code budget and at the
    /// reserve. What it leaves still links on the child's demand.
    #[cfg(all(unix, any(target_arch = "aarch64", target_arch = "x86_64")))]
    #[test]
    fn a_childs_tail_keeps_to_the_boards_code_budget_and_reserve() {
        isolated_test!(a_childs_tail_keeps_to_the_boards_code_budget_and_reserve);
        static FREE: AtomicU64 = AtomicU64::new(0);
        let run = GatedRun::new("child-budget");
        let spec = AppSpec { package: "child".into(), id: Some(7), ..Default::default() };
        jit::set_upgrade_probes(|| false, || FREE.load(Ordering::Relaxed));
        // (free RAM, code budget, whether the tail links)
        for (free, max_code_bytes, links) in [(1 << 30, 0, false), (264 << 20, 1 << 20, false), (1 << 30, 1 << 20, true)] {
            FREE.store(free, Ordering::Relaxed);
            jit::set_upgrade_limits(jit::UpgradeLimits { max_code_bytes, ..Default::default() });
            let id = run.start(&spec, None);
            wait_for("the child's demand link", || child_installed(id, "twice"));
            presented(id);
            wait_for("the tail's end", || domains().iter().find(|d| d.info.id == id).unwrap()
                .tail.as_ref().unwrap().thread.as_ref().unwrap().is_finished());
            assert_eq!(child_installed(id, "cold"), links, "{free} free, {max_code_bytes} of code");
            run.open(true);
            wait_thread_done(id);
            assert_eq!(state(id), Some(DomainState::Exited(0)));
            assert_eq!(still_owned(id), None);
            run.close();
        }
        jit::set_upgrade_probes(|| false, || u64::MAX);
        run.finish();
    }

    /// Two children of one app at once (two windows): each links on its own demand into its
    /// own unit and code, in parallel, and both run to their ends.
    #[cfg(all(unix, any(target_arch = "aarch64", target_arch = "x86_64")))]
    #[test]
    fn concurrent_pooled_children_link_in_their_own_units() {
        isolated_test!(concurrent_pooled_children_link_in_their_own_units);
        let run = GatedRun::new("child-pair");
        let specs = [7, 8].map(|id| AppSpec { package: "child".into(), id: Some(id), ..Default::default() });
        let before = jit::jit_obs().snapshot().counters;
        let ids = std::thread::scope(|s| {
            let started = specs.each_ref().map(|spec| { let run = &run; s.spawn(move || run.start(spec, None)) });
            started.map(|t| t.join().unwrap())
        });
        assert_eq!(ids, [7, 8]);
        for id in ids { wait_for("each child's demand link", || child_installed(id, "twice")); }
        let code = ids.map(|id| child_slot(id, "twice", |_, b, slot| b.installed(slot).unwrap().code));
        assert_ne!(code[0], code[1], "each child links into its own code");
        // Both gates open together: each child links `cold` on its own demand.
        run.open(true);
        for id in ids {
            wait_thread_done(id);
            assert_eq!(state(id), Some(DomainState::Exited(0)));
            assert_eq!(still_owned(id), None);
        }
        let after = jit::jit_obs().snapshot().counters;
        assert!(after.direct_installs >= before.direct_installs + 4, "{} -> {}", before.direct_installs, after.direct_installs);
        assert_eq!(after.fns_compiled, before.fns_compiled);
        assert_eq!(after.frontend_requests, before.frontend_requests);
        run.finish();
    }

    #[test]
    fn child_compile_episodes_clear_once_and_reset_on_relaunch() {
        isolated_test!(child_compile_episodes_clear_once_and_reset_on_relaunch);
        let id = u32::MAX - 1;
        let base = 0x2100_0000;
        bind_compiles(id, base);
        let previous = select(base);
        let first = begin_compile().unwrap();
        let (active, start, total) = compile_state(id);
        assert_eq!((active, total), (1, 1));
        assert_ne!(start, 0);
        let mut stall = CompileStall::default();
        assert_eq!(stall.update(start + 199_999_999, active, start), None);
        let second = begin_compile().unwrap();
        assert_eq!(compile_state(id), (2, start, 2));
        let (n, oldest, _, total) = fg_compile_snapshot();
        assert_eq!((n, oldest, total), (2, id, 2));
        drop(first);
        assert_eq!(compile_state(id), (1, start, 2));
        assert_eq!(stall.update(start + 200_000_000, 1, start), Some(true));
        assert_eq!(stall.update(start + 250_000_000, 1, start), None);
        drop(second);
        assert_eq!(compile_state(id), (0, 0, 2));
        assert_eq!(stall.update(start + 300_000_000, 0, 0), Some(false));
        assert_eq!(stall.update(start + 350_000_000, 0, 0), None);
        current_compiles().unwrap().retire();
        bind_compiles(id, base);
        assert_eq!(compile_state(id), (0, 0, 0));
        assert_eq!(fg_compile_snapshot(), (0, 0, 0, 2));
        current_compiles().unwrap().retire();
        select(previous);
    }

    #[test]
    fn child_block_starts_with_its_transitive_statics_only() {
        isolated_test!(child_block_starts_with_its_transitive_statics_only);
        let session = std::sync::Arc::new(crate::Session::default());
        let cfg = crate::cfg::CfgSet::host(&session, &[]);
        let mut prog = crate::program::Program::new(&session);
        for (i, name) in ["other", "leaf", "middle", "child"].into_iter().enumerate() {
            let path = format!("{name}/lib.rs");
            let source = format!("#![no_std] pub static mut VALUE: u64 = {};", i + 10);
            prog.sources = std::sync::Arc::new(prog.sources.overlay(&path, source.into_bytes().into()));
            let deps = if i >= 2 { vec![(prog.syms.intern("dep"), i as u32 - 1)] } else { vec![] };
            prog.load_crate(name, &path, 2021, cfg.clone(), deps).unwrap();
        }
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        let mut unit = Unit::new(prog, tcx, 0);
        let offsets: Vec<_> = (0..4).map(|k| {
            let i = unit.prog.defs.iter().position(|d| d.krate == k && unit.prog.syms.str(d.name) == "VALUE").unwrap();
            let sym = unit.static_sym(DefId(i as u32));
            unit.syms.value(sym)
        }).collect();
        let base = create_block(&unit, Some(3)).unwrap();
        // SAFETY: the four u64 slots are live and exclusively owned by this test.
        let values: Vec<_> = offsets.iter().map(|off| unsafe { ((base + off) as *const u64).read_unaligned() }).collect();
        destroy(base);
        assert_eq!(values, [0, 11, 12, 13]);

        // With thread-locals of its own the block needs an entry for them: with none left there is no block.
        unit.tls_layout = crate::jit::TlsLayout::claim(unit.syms.dom0());
        let before = blocks();
        let mut taken = 0;
        let held: Vec<_> = std::iter::from_fn(|| { taken += 8; unit.tls_layout.as_ref().unwrap().also_for(taken) }).collect();
        assert!(create_block(&unit, Some(3)).is_err_and(|e| e.contains("too many domains")));
        assert_eq!(blocks(), before);
        drop(held);
        destroy(create_block(&unit, Some(3)).unwrap());
        assert_eq!(blocks(), before);
    }

    /// A worker of the host outlives the run whose thread-locals it has: their destructors are code
    /// that is gone.
    #[test]
    fn a_thread_that_stays_forgets_an_ended_runs_values_without_their_destructors() {
        isolated_test!(a_thread_that_stays_forgets_an_ended_runs_values_without_their_destructors);
        extern "C" fn gone(_: *mut std::ffi::c_void) { std::process::abort() }
        std::thread::spawn(|| {
            crate::jit::fresh_thread();
            let key = crate::domain_threads::key_create(gone as *const () as usize, 0);
            crate::domain_threads::key_set(key, 8 as *const std::ffi::c_void);
            // SAFETY: the calling thread's live block, whose word 1 is null or its record.
            let record = |block: u64| unsafe { *(block as *const u64).add(1) };
            assert_ne!(record(crate::jit::tls_block()), 0);
            crate::jit::thread_locals_end();
            crate::jit::fresh_thread();
            assert_eq!(crate::jit::tls_block_if_any(), 0);
            assert_eq!(record(crate::jit::tls_block()), 0);
            assert!(crate::domain_threads::key_get(key).is_null());
        }).join().unwrap();
    }

    #[test]
    fn unchanged_source_fence_reuses_shared_crates_without_file_reads() {
        isolated_test!(unchanged_source_fence_reuses_shared_crates_without_file_reads);
        static OVERLAY: AtomicU64 = AtomicU64::new(1);
        set_source_versions(|| Some((1, OVERLAY.load(Ordering::Acquire))));
        let session = std::sync::Arc::new(crate::Session::default());
        let cfg = crate::cfg::CfgSet::host(&session, &[]);
        let mut prog = crate::program::Program::new(&session);
        // In-memory files only: a revalidation through the VFS must fail.
        let mut load = |name: &str, path: &str| {
            prog.sources = std::sync::Arc::new(prog.sources.overlay(path, b"#![no_std]"[..].into()));
            prog.load_crate(name, path, 2021, cfg.clone(), vec![]).unwrap()
        };
        for c in crate::std_pre_crates(&session, false, false) {
            load(&c.name, &format!("fixture/{}/lib.rs", c.name));
        }
        let path = "fixture/child_shared/lib.rs";
        let k = load("child_shared", path);
        let unit = crate::crates::CrateUnit { name: "child_shared".into(), src_path: path.into(), edition: 2021, version: "1".into(),
            registry: false, host: None, host_only: false, proc_macro: false, bin: false, harness: false, build_script: false,
            features: vec![], deps: vec![] };
        let graph = crate::unitgraph::Graph {
            crates: vec![unit], root: 0, build_scripts: vec![], build_units: None, script_inputs: Default::default(), pkg: vec![("fixture".into(), "child_shared".into(), "1".into())],
            cfgs: vec![vec![]], env: vec![vec![]], link_libs: vec![], link_search: vec![], workspace_root: String::new(), native: None, raw: vec![], bins: vec![],
        };
        let cfgs = [cfg];
        BootCrates::new(&graph, &cfgs, &[0], &[k]).publish();
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        let mut u = Unit::new(prog, tcx, 0);
        let mut loader = Loader { purpose: LoadFor::Prewarm, background: false, served: None };
        // SAFETY: this test owns the resident unit for both loads.
        let mut launch = || unsafe { load_nodes(&mut *u, &graph, &[0], &cfgs, &mut loader, true) };
        let warm = launch().unwrap();
        assert_eq!((warm.root_crate, warm.reused), (k, 1));
        OVERLAY.fetch_add(1, Ordering::Release);
        let errors = launch().err().expect("a changed overlay must revalidate");
        assert!(errors.iter().any(|e| e.contains("cannot revalidate") && e.contains(path)), "{errors:?}");
    }

    #[test]
    fn pool_identity_namesakes_keep_their_types_and_expansion_inputs() {
        isolated_test!(pool_identity_namesakes_keep_their_types_and_expansion_inputs);
        use std::sync::Arc;
        use crate::types::{RegionArgsId, TyKind};
        let session = Arc::new(crate::Session::default());
        let mut prog = crate::program::Program::new(&session);
        let tcx = crate::tcx::Tcx::new();
        let name = "domain_twin";
        let path = "domain_twin/lib.rs";
        let src = br#"pub struct T; pub const VALUE: &str = env!("DOMAIN_VALUE");"#;
        prog.sources = Arc::new(prog.sources.overlay(path, Arc::from(&src[..])));
        let cfg = crate::cfg::CfgSet::host(&session, &[]);
        let mut types = Vec::new();
        let mut nodes = Vec::new();
        let unit = crate::crates::CrateUnit { name: name.into(), src_path: path.into(), edition: 2021, version: "1".into(),
            registry: false, host: None, host_only: false, proc_macro: false, bin: false, harness: false, build_script: false,
            features: vec![], deps: vec![] };
        let values = ["", "other", "other"];
        for (i, value) in values.iter().copied().enumerate() {
            let vars = [("DOMAIN_VALUE".into(), value.into())];
            let spec = crate::crates::CrateNode::target(&unit, &cfg.set, &vars);
            let graph = Node::from_nodes(&[spec], &[], &[0], &crate::dirs::Anchors::current("")).unwrap();
            let env = if i == 2 {
                assert_eq!(graph[0].env.node(), nodes[1]);
                replacement_env(&graph[0], nodes[1], &unit, &cfg, &[]).unwrap()
            } else { graph[0].env.clone() };
            nodes.push(env.node());
            let recipe = crate::preload::PreCrate { name: name.into(), root: path.into(), edition: 2021, cfg: cfg.clone(),
                deps: vec![], proc_macro: false, is_bin: false, harness: false, image_deps: vec![], image_dep_names: vec![] };
            if prog.crates.is_empty() { prog.set_crate_env(recipe.key(), env); }
            else { preload_namesake(&mut prog, recipe, env); }
            let k = prog.load_crate(name, path, 2021, cfg.clone(), vec![]).unwrap();
            let d = prog.defs.iter().position(|d| d.krate == k && d.kind == crate::program::DefKind::Struct).unwrap();
            types.push(tcx.tys.intern(TyKind::Adt(DefId(d as u32), tcx.tys.mk_list(&[]), RegionArgsId::EMPTY)));
        }
        let hashes: HashSet<_> = types.iter().map(|&ty| crate::stable::type_hash(&prog, &tcx, ty)).collect();
        assert_eq!(hashes.len(), values.len());
        // code holds TypeIds as constants, so its keys tell the crates apart where the ids do
        let idents: HashSet<_> = (0..values.len()).map(|c| crate::cache::cache_crate_ident(&prog, c)).collect();
        assert_eq!(idents.len(), values.len());
        for (i, value) in values.iter().enumerate() {
            assert_eq!(prog.crates[i].node(), Some(nodes[i]));
            assert_eq!(crate::sip::late_inputs_of_node(nodes[i]), [(crate::sip::LATE_ENV, "DOMAIN_VALUE".into(),
                crate::sip::late_hash(Some(value.as_bytes())))]);
        }
    }

    fn boot_fixture(source: &str) -> (*mut Unit, u32, DefId, u64) {
        std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
        let path = std::env::temp_dir().join(format!("relax-boot-{}.rs", std::process::id()));
        std::fs::write(&path, source).unwrap();
        let sess = std::sync::Arc::new(crate::Session::default());
        let (prog, core, root) = crate::load_with_std(&sess, path.to_str().unwrap(), "boot_fixture", false).unwrap();
        std::fs::remove_file(path).unwrap();
        let main = crate::run::find_main(&prog, root).unwrap();
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        let unit = Box::leak(Unit::new(prog, tcx, core));
        let up = unit as *mut Unit;
        unsafe { crate::jit::set_runtime_unit(up); }
        let entry = crate::owner::call(crate::owner::Class::Program, || unit.entry(unit.fn_id(FnKey::Inst(main, vec![]))));
        (up, root, main, entry)
    }

    #[test]
    #[cfg(unix)]
    fn lease_checks_and_tests_retire_without_growing_the_resident_program() {
        #[cfg(any(target_vendor = "apple", all(target_os = "linux", target_arch = "x86_64")))]
        if !crate::test_child::run_alone_within(module_path!(), "lease_checks_and_tests_retire_without_growing_the_resident_program", 90) { return; }
        #[cfg(not(any(target_vendor = "apple", all(target_os = "linux", target_arch = "x86_64"))))]
        isolated_test!(lease_checks_and_tests_retire_without_growing_the_resident_program);
        use crate::borrowck::event::{set_app_scope, user_types_wanted};
        use crate::vfs::{self, Metadata, ScopedVfs};
        use std::{io, sync::Arc};

        struct Tree(&'static str, &'static str);
        impl ScopedVfs for Tree {
            fn root(&self) -> &str { "/lease-fixture" }
            fn identity(&self) -> String { self.0.into() }
            fn env(&self, key: &str) -> Option<String> {
                match key {
                    "RELAX_WORKSPACE" => Some(self.root().into()),
                    "LEASE_MARK" => Some(self.0.into()),
                    _ => None,
                }
            }
            fn vars(&self) -> Vec<(String, String)> {
                ["RELAX_WORKSPACE", "LEASE_MARK"].map(|k| (k.into(), self.env(k).unwrap())).into()
            }
            fn read(&self, rel: &str) -> io::Result<Arc<[u8]>> {
                let text = match rel {
                    "Cargo.toml" => concat!("[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[lib]\npath = \"lib.rs\"\n[workspace]\n",
                        "[profile.test]\ndebug-assertions = false\noverflow-checks = false\n",
                        "[profile.release-checks]\ninherits = \"release\"\ndebug-assertions = true\noverflow-checks = true\n"),
                    "lib.rs" => self.1,
                    _ => return Err(io::ErrorKind::NotFound.into()),
                };
                Ok(Arc::from(text.as_bytes()))
            }
            fn metadata(&self, rel: &str) -> io::Result<Metadata> {
                let is_dir = rel.is_empty();
                let len = if is_dir { 0 } else { self.read(rel)?.len() as u64 };
                Ok(Metadata { len, is_file: !is_dir, is_dir, is_symlink: false, modified: std::time::UNIX_EPOCH })
            }
            fn list(&self, rel: &str) -> io::Result<Vec<(String, bool)>> {
                if !rel.is_empty() { return Err(io::ErrorKind::NotFound.into()); }
                Ok(vec![("Cargo.toml".into(), false), ("lib.rs".into(), false)])
            }
        }

        let (up, root, _, _) = boot_fixture("fn main() {}");
        // SAFETY: this isolated process keeps the boot fixture live until exit.
        unsafe { crate::run::set_running_unit(up); }
        {
            let front = jit::front_read("resident app scope");
            let prog = front.unit(up).0;
            set_app_scope(vec![prog.crates[root as usize].root_path().into()]);
        }
        let resident = || {
            let front = jit::front_read("resident lease test");
            let p = front.unit(up).0;
            (p.crates.len(), p.files.len(), p.defs.len())
        };
        let before = resident();
        let host_config = crate::crates::config_env();
        let host_macros = || crate::macro_reg::REG.with(|cell| cell.borrow().as_ref()
            .map(|r| (r.std_dir.clone(), r.units.len(), r.macros.len(), r.derives.len())));
        let before_macros = host_macros();
        let sentinel = vec![("HOST_GRAPH".to_string(), "resident".to_string())];
        crate::crates::set_config_env(sentinel.clone());
        let bad = vfs::bind_source(Arc::new(Tree("bad", "pub fn bad() -> i32 { false }")));
        // The resident app has already declined user types for this same source path.
        let session = Arc::new(crate::Session::default());
        let mut background = crate::program::Program::new(&session);
        let k = background.load_crate("fixture", "/lease-fixture/lib.rs", 2021, crate::cfg::CfgSet::host(&session, &[]), vec![]).unwrap();
        assert!(!user_types_wanted(&background, k));
        assert!(check_lease("fixture", &[], "stale").is_err());
        let errors = check_lease("fixture", &[], "bad").unwrap();
        assert!(errors.iter().any(|e| e.contains("mismatched types") || e.contains("E0308")), "{errors:?}");
        assert_eq!(crate::crates::config_env(), sentinel);
        assert_eq!(host_macros(), before_macros);
        drop(bad);
        let tree = Arc::new(Tree("fixed", r#"
            pub fn edit(out: &mut [u8], cell: &std::cell::RefCell<u8>) {
                let part = &mut out[0..4];
                *cell.borrow_mut() = part[0];
            }
            #[test] fn worker() {
                assert!(cfg!(debug_assertions));
                let past = std::panic::catch_unwind(|| {
                    let mut r = std::hint::black_box(255u8)..;
                    r.next();
                    r.start as usize
                });
                assert!(past.is_err());
                let cell = std::cell::RefCell::new(0);
                edit(&mut [7; 4], &cell);
                assert_eq!(*cell.borrow(), 7);
                assert_eq!(std::env::current_dir().unwrap().to_str().unwrap(), "/lease-fixture");
                assert!(std::env::var_os("PATH").is_none());
                assert_eq!(env!("LEASE_MARK"), "fixed");
                assert_eq!(std::env::var("LEASE_MARK").unwrap(), "fixed");
                std::env::set_var("LEASE_MARK", "worker");
                assert!(std::env::vars().any(|(k, v)| k == "LEASE_MARK" && v == "worker"));
                std::env::remove_var("LEASE_MARK");
                assert!(std::env::var_os("LEASE_MARK").is_none());
            }
            #[test] fn failure() { panic!("deliberate test failure"); }
        "#));
        let host_env = std::env::var_os("LEASE_MARK");
        let weak = Arc::downgrade(&tree);
        let guard = vfs::bind_source(tree);
        let errors = check_lease("fixture", &[], "fixed").unwrap();
        assert!(errors.is_empty(), "{errors:?}");
        assert!(!user_types_wanted(&background, k));
        let spec = AppSpec { package: "fixture".into(), test: Some(TestTarget::Lib),
            cargo_flags: vec!["--profile".into(), "release-checks".into()], ..Default::default() };
        let history = domains().len();
        let id = prepare_lease(&spec).unwrap();
        start_prepared_lease(spec.clone(), id, "fixed").unwrap();
        wait_thread_done(id);
        assert_eq!(state(id), Some(DomainState::Exited(101)));
        let event = crate::inspect::events::newest().unwrap();
        for field in [format!("\"domain\":{id}"), "\"ran\":2".into(), "\"passed\":1".into(), "\"failures\":[\"failure\"]".into()] {
            assert!(event.contains(&field), "{event}");
        }
        assert!(still_owned(id).is_none());
        assert!(!user_types_wanted(&background, k));
        assert_eq!(std::env::var_os("LEASE_MARK"), host_env);
        assert_eq!(jit::cur_unit(), up);
        assert_eq!(resident(), before);
        assert_eq!(crate::crates::config_env(), sentinel);
        assert_eq!(host_macros(), before_macros);
        crate::crates::set_config_env(host_config);
        drop(guard);
        assert!(weak.upgrade().is_none());

        // A source that exits even with status zero cannot report a pass.
        let guard = vfs::bind_source(Arc::new(Tree("early", "#[test] fn early() { std::process::exit(0); }")));
        let early = AppSpec { test_edit: Some((7, vec!["lib.rs".into()])), ..spec };
        let first = id;
        let id = prepare_lease(&early).unwrap();
        assert_ne!(first, id);
        release_lease(first);
        assert!(state(first).is_none());
        start_prepared_lease(early, id, "early").unwrap();
        wait_thread_done(id);
        assert_eq!(state(id), Some(DomainState::Exited(101)));
        let event = crate::inspect::events::newest().unwrap();
        for field in [format!(r#""domain":{id}"#), r#""group":7"#.into(), r#""failed":1"#.into(),
            r#""restarted":true"#.into(), "status 0 before reporting results".into()] {
            assert!(event.contains(&field), "{event}");
        }
        assert!(still_owned(id).is_none());
        assert_eq!(resident(), before);
        release_lease(id);
        assert!(state(id).is_none());
        assert_eq!(domains().len(), history);
        drop(guard);
    }

    /// A lease's program and its graph: (name, source path, package folder, proc macro) per crate,
    /// the last one the root.
    fn lease_scope_fixture(units: &[(&str, &str, &str, bool)]) -> (crate::program::Program, crate::unitgraph::Graph) {
        let mut p = crate::program::Program::new(&std::sync::Arc::new(crate::Session::default()));
        let cfg = crate::cfg::CfgSet::host(&p.session, &[]);
        let (mut crates, mut pkg) = (Vec::new(), Vec::new());
        for &(name, path, dir, proc_macro) in units {
            p.sources = std::sync::Arc::new(p.sources.overlay(path, b"pub fn f() {}".as_slice().into()));
            let k = p.load_crate(name, path, 2021, cfg.clone(), vec![]).unwrap();
            p.crates[k as usize].proc_macro = proc_macro;
            crates.push(crate::crates::CrateUnit { name: name.into(), src_path: path.into(), edition: 2021, version: "1".into(),
                registry: false, host: None, host_only: false, proc_macro, bin: path.contains("/bin/"), harness: false, build_script: false,
                features: vec![], deps: vec![] });
            pkg.push((dir.into(), name.into(), "1".into()));
        }
        let n = units.len();
        let graph = crate::unitgraph::Graph {
            crates, root: n - 1, build_scripts: vec![], build_units: None, script_inputs: Default::default(), pkg, cfgs: vec![vec![]; n],
            env: vec![vec![]; n], link_libs: vec![], link_search: vec![], workspace_root: String::new(), native: None, raw: vec![], bins: vec![],
        };
        (p, graph)
    }

    /// A framework package is no app crate, but its own check covers its lib and every bin.
    #[test]
    fn lease_check_covers_every_target_of_a_framework_package() {
        let (p, mut g) = lease_scope_fixture(&[
            ("dep", "/ws/libs/dep/src/lib.rs", "/ws/libs/dep", false),
            ("tool", "/ws/libs/tool/./src/lib.rs", "/ws/libs/tool", false),
            ("other", "/ws/libs/tool/src/bin/other.rs", "/ws/libs/tool", false),
            ("main", "/ws/libs/tool/src/bin/main.rs", "/ws/libs/tool", false),
        ]);
        g.bins = vec![3, 2];
        assert_eq!(lease_app_crates(&p, 3, &g, &[]), [1, 2, 3]);
    }

    /// A lease's workspace need not be the host's: its helper crates are checked all the same,
    /// its framework, macros and std are not.
    #[test]
    fn lease_check_covers_helpers_outside_the_host_workspace() {
        let (p, g) = lease_scope_fixture(&[
            ("core", "/lease/std/core/lib.rs", "/lease/std/core", false),
            ("framework", "/lease/libs/framework/lib.rs", "/lease/libs/framework", false),
            ("derive", "/lease/apps/app/derive/lib.rs", "/lease/apps/app/derive", true),
            ("helper", "/lease/apps/app/./helper/lib.rs", "/lease/apps/app/helper", false),
            ("app", "/lease/apps/app/lib.rs", "/lease/apps/app", false),
        ]);
        let roots: Vec<String> = ["std/core", "apps/app/derive", "apps/app/helper", "apps/app"].iter().map(|d| format!("/lease/{d}/lib.rs")).collect();
        assert_eq!(crate::check::workspace_crates(&p, 4), [4], "the host's workspace holds no lease crate");
        assert_eq!(lease_app_crates(&p, 4, &g, &roots), [3, 4]);
    }

    #[test]
    fn boot_entry_keeps_dom0_mapped_for_detached_child_threads() {
        isolated_test!(boot_entry_keeps_dom0_mapped_for_detached_child_threads);
        use std::sync::atomic::{AtomicU64, Ordering};
        let (up, root, main, entry) = boot_fixture(r#"
            use std::sync::atomic::{AtomicU64, Ordering};
            static MARK: AtomicU64 = AtomicU64::new(0);
            fn main() {
                let before = MARK.load(Ordering::Acquire);
                std::thread::Builder::new().name("makepad-log".into()).spawn(move || {
                    std::thread::sleep(std::time::Duration::from_millis(30));
                    while MARK.load(Ordering::Acquire) == before { std::thread::yield_now(); }
                    assert_eq!(std::thread::current().name(), Some("makepad-log"));
                    MARK.fetch_add(1, Ordering::Release);
                }).unwrap();
                if before == 0 { panic!("early boot panic"); }
            }
        "#);
        let base = unsafe { (&*up).syms.dom0() };
        let marker = crate::owner::call(crate::owner::Class::Program, || unsafe {
            let u = &mut *up;
            let def = (0..u.prog.defs.len() as u32).map(DefId)
                .find(|&d| u.prog.def(d).krate == root && u.prog.name(d) == "MARK").unwrap();
            &*(u.static_addr(def) as *const AtomicU64)
        });
        for before in [0, 2] {
            let unit = up as usize;
            let result = std::thread::spawn(move || unsafe {
                let result = run_boot_entry(unit as *mut Unit, "fixture", root, main, entry);
                let ds = domains();
                let d = ds.iter().find(|d| d.info.id == 0).unwrap();
                assert!(d.thread_done && d.threads.iter().all(|t| t.token != d.main), "boot main kept a reservation");
                result
            }).join().unwrap();
            let info = list().into_iter().find(|d| d.id == 0).unwrap();
            if before == 0 {
                assert!(result.unwrap_err().contains("early boot panic"));
                assert!(matches!(info.state, DomainState::Crashed(ref why) if why.contains("early boot panic")));
            } else {
                result.unwrap();
                assert_eq!(info.state, DomainState::Exited(0));
            }
            assert_eq!(info.base, base, "main left its unit's static block mapped");
            assert_ne!(run_scope(), 0, "native callbacks have a boot scope");
            // Release the child only after the runner has returned. Wait through its TLS
            // destructors so a fault there also fails the isolated process.
            marker.store(before + 1, Ordering::Release);
            let mut ds = domains();
            while !ds.iter().find(|d| d.info.id == 0).unwrap().threads.is_empty() { ds = ds.wait(); }
            assert_eq!(marker.load(Ordering::Acquire), before + 2, "detached child completed its static write");
        }
    }

    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    #[test]
    fn pooled_main_quitting_on_a_lazy_miss_exits_successfully() {
        isolated_test!(pooled_main_quitting_on_a_lazy_miss_exits_successfully);
        let mut u = jit::pool_demand::tests::warm_caller_with_missing_leaf();
        let spec = AppSpec { package: "fixture".into(), around: Some(std::sync::Arc::new(|run| {
            jit::QUIT_SEEN.store(true, Ordering::Release);
            run();
            jit::QUIT_SEEN.store(false, Ordering::Release);
        })), ..Default::default() };
        let id = prepare(&spec).unwrap();
        crate::run::set_app_domain(id);
        let slots = jit::BootSlots { main: 0, lang: None, ctors: vec![] };
        let handoff = crate::run::Handoff::Linked { root: 0, slots, allocator: None };
        start_prepared(&mut *u, spec, id, Some(handoff)).unwrap();
        wait_thread_done(id);
        assert_eq!(jit::pool_demand::stats(&u.hydrate).unwrap().misses, 1);
        assert!(!cancelled(id));
        assert_eq!(state(id), Some(DomainState::Exited(0)));
    }

    #[test]
    fn boot_entry_runs_constructors_and_main_result() {
        isolated_test!(boot_entry_runs_constructors_and_main_result);
        check_boot_constructors(false);
    }

    #[test]
    fn boot_entry_slots_run_recorded_constructors_and_main_result() {
        isolated_test!(boot_entry_slots_run_recorded_constructors_and_main_result);
        check_boot_constructors(true);
    }

    fn check_boot_constructors(by_slot: bool) {
        let section = if cfg!(target_vendor = "apple") { "__DATA,__mod_init_func" } else if cfg!(windows) { ".CRT$XCU" } else { ".init_array" };
        let (up, root, main, entry) = boot_fixture(&format!(r#"
            static mut COUNT: u64 = 0;
            extern "C" fn init() {{ unsafe {{ COUNT += 1; }} }}
            #[used]
            #[link_section = "{section}"]
            static CTOR: extern "C" fn() = init;
            fn main() -> std::process::ExitCode {{
                assert_eq!(unsafe {{ COUNT }}, 1);
                std::process::ExitCode::SUCCESS
            }}
        "#));
        if by_slot {
            let (ctor, main, start) = crate::owner::call(crate::owner::Class::Program, || unsafe {
                let u = &mut *up;
                let ctor = crate::cache::tests::slot(u, root, "init");
                (ctor, u.fn_id(FnKey::Inst(main, vec![])), crate::run::lang_start_slot(u, main).unwrap())
            });
            unsafe { run_boot_entry_slots(up, "fixture", root, &[ctor], main, start) }.unwrap();
        } else {
            unsafe { run_boot_entry(up, "fixture", root, main, entry) }.unwrap();
        }
        let base = unsafe { (&*up).syms.dom0() };
        assert_eq!(run_scope(), foreign_scope_of(base));
        crate::owner::call(crate::owner::Class::Program, || unsafe {
            let u = &mut *up;
            let slot = crate::run::lang_start_slot(u, main).unwrap().unwrap();
            assert!(u.fns[slot as usize].is_compiled(), "boot executed the Termination wrapper for main");
        });
    }

    /// A host worker's call into a domain (Callback::call, jit::domain_callback) runs on a block
    /// and a registration of its own; after it the worker is back in the domain it was in, with
    /// no registration there it did not have and none left in the domain it called.
    #[test]
    fn a_host_callback_leaves_the_worker_as_it_found_it() {
        isolated_test!(a_host_callback_leaves_the_worker_as_it_found_it);
        let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let (a, b) = (0x7100_0000u64, 0x7200_0000u64);
        // two running domains, booted on threads that end; b is an app domain (id 0 calls direct)
        for (name, base) in [("a", a), ("b", b)] {
            std::thread::spawn(move || register_boot(name, base)).join().unwrap();
        }
        domains().iter_mut().find(|d| d.info.base == b).unwrap().info.id = 7;
        std::thread::spawn(move || {
            let registered = |base: u64| unsafe { crate::domain_threads::data(crate::jit::tls_block()) }.registrations.iter().any(|r| r.0 == base);
            select(b);
            let into_b = callback().expect("b is a running domain");
            // the worker is in a, which it only selected (a native worker's domain)
            select(a);
            assert_eq!(into_b.call(current), Some(b), "the call runs in b");
            assert_eq!(current(), a, "the worker is back in a");
            assert!(!registered(a), "the call's return registered the worker in a");
            assert!(!registered(b) && threads_besides(b, 0).is_empty(), "the call's registration in b ended with it");
        }).join().unwrap();
        domains().retain(|d| d.info.base != a && d.info.base != b);
    }

    /// A new native thread names the default block, which is the app's own when it runs in its
    /// unit's (a pooled launch), and is in no heap. A callback must not leave it in the app's:
    /// it has no registration there for the app's teardown to wait for.
    #[test]
    fn a_host_callback_leaves_a_thread_in_no_heap_there() {
        isolated_test!(a_host_callback_leaves_a_thread_in_no_heap_there);
        let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let base = 0x7300_0000u64;
        std::thread::spawn(move || register_boot("app", base)).join().unwrap();
        let heap = ProgramHeap::new(base, None).unwrap();
        {
            let mut ds = domains();
            let d = ds.iter_mut().find(|d| d.info.base == base).unwrap();
            d.info.id = 7;
            d.heap = Some(heap);
        }
        // the app's own thread: the call's end is not its teardown
        relax_domain_reserve(base);
        std::thread::spawn(move || {
            select(base);
            let app = callback().expect("a running domain");
            unsafe { crate::zone_alloc::domain::enter(std::ptr::null()) };
            assert_eq!(app.call(|| !crate::zone_alloc::domain::current().is_null()), Some(true), "the call runs in the app's heap");
            assert_eq!(current(), base);
            assert!(crate::zone_alloc::domain::current().is_null(), "the call left the thread in the app's heap");
        }).join().unwrap();
        let app = { let mut ds = domains(); let i = ds.iter().position(|d| d.info.base == base).unwrap(); ds.remove(i) };
        drop(app);
    }

    #[test]
    fn initializer_scopes_only_retire_their_own_registration() {
        isolated_test!(initializer_scopes_only_retire_their_own_registration);
        let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let base = 0x7000_0000;
        let saved = current();
        register_boot("fixture", base);
        let harness = crate::inspect::threads::self_os_id();
        std::thread::spawn(move || {
            let previous = current();
            let count = || threads_besides(base, harness).len();
            {
                let _outer = enter_initializer(base, previous);
                assert_eq!(current(), base);
                assert_eq!(count(), 1, "outer initializer owns one reservation");
                {
                    let _inner = enter_initializer(base, base);
                    assert_eq!(count(), 1, "nested initializer shares the reservation");
                }
                assert_eq!(current(), base);
                assert_eq!(count(), 1, "outer initializer is still running");
            }
            assert_eq!(current(), previous);
            assert_eq!(count(), 0, "return releases the outer reservation");

            let panic = std::panic::catch_unwind(|| {
                let _scope = enter_initializer(base, previous);
                panic!("unwind through the initializer");
            });
            assert!(panic.is_err());
            assert_eq!(current(), previous);
            assert_eq!(count(), 0, "unwinding releases the reservation");

            select(base);
            {
                let _scope = enter_initializer(base, base);
                assert_eq!(count(), 1, "an already selected domain can still need a reservation");
            }
            assert_eq!(count(), 0, "the scope owned that reservation");
            { let _scope = enter_initializer(previous, base); }
            assert_eq!(current(), base);
            assert_eq!(count(), 0, "restoring a selected domain must leave it unregistered");
            enter(base);
            { let _scope = enter_initializer(base, base); }
            assert_eq!(count(), 1, "a plain entry lasts until thread exit");
        }).join().unwrap();
        assert!(threads_besides(base, harness).is_empty(), "the worker's TLS retired its plain entry");
        select(saved);
        let t = unsafe { crate::domain_threads::data(crate::jit::tls_block()) };
        t.registrations.retain(|&(b, _)| b != base);
        domains().retain(|d| d.info.base != base);
    }

    /// Two domains on the same compiled code: each has its own statics, a pointer inside a static
    /// image points into its own block, a static laid out after a domain exists is copied into it.
    #[test]
    fn domains_have_their_own_statics() {
        isolated_test!(domains_have_their_own_statics);
        let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        // initializers run as code (no CTFE), each through call_jit_initializer on this thread
        let mut session = crate::Session::default();
        session.options.ctfe = crate::options::Ctfe::Off;
        let sess = &std::sync::Arc::new(session);
        let root = std::env::temp_dir().join(format!("relax-domains-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let source = root.join("fixture.rs");
        std::fs::write(&source, r#"
            static mut COUNTER: u64 = 5;
            static mut CELL: u64 = 1;
            static PCELL: *mut u64 = unsafe { &CELL as *const u64 as *mut u64 };
            static mut LATE: u64 = 40;
            static mut ZEROS: [u64; 4] = [0; 4];
            fn bump(out: *mut u64) { unsafe { COUNTER += 1; *out = COUNTER; } }
            fn zeros(out: *mut u64) { unsafe { ZEROS[1] += 3; *out = ZEROS[1] + ZEROS[3]; } }
            fn through(out: *mut u64) { unsafe { *PCELL += 10; *out = CELL; } }
            fn late(out: *mut u64) { unsafe { LATE += 1; *out = LATE; } }
        "#).unwrap();
        let mut prog = crate::program::Program::new(sess);
        prog.load_crate("fixture", source.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(sess, &[]), Vec::new()).unwrap();
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        let mut u = Unit::new(prog, tcx, 0);
        let def = |u: &Unit, name: &str| DefId(u.prog.defs.iter().position(|d| u.prog.syms.str(d.name) == name).unwrap() as u32);
        let (bump, through, late, zeros) = (def(&u, "bump"), def(&u, "through"), def(&u, "late"), def(&u, "zeros"));
        let (counter, cell, pcell, late_static, zeros_static) = (def(&u, "COUNTER"), def(&u, "CELL"), def(&u, "PCELL"), def(&u, "LATE"), def(&u, "ZEROS"));
        let up = &mut *u as *mut Unit;
        let entry = |u: &mut Unit, d: DefId| { let id = u.fn_id(FnKey::Inst(d, Vec::new())); u.entry(id) };
        let call = |base: u64, entry: u64| -> u64 {
            let mut out = 0u64;
            unsafe { crate::jit::call_jit_in(up, base, entry, &mut out as *mut u64 as u64) }.unwrap_or_else(|p| panic!("{}", p.message));
            out
        };
        let dom0 = u.syms.dom0();
        let start = current();
        // the unit's domain as a booted program's (a thread that enters it takes a reservation),
        // booted on a thread that ends: this one starts outside it
        std::thread::spawn(move || register_boot("fixture", dom0)).join().unwrap();
        let registered = |base: u64| unsafe { crate::domain_threads::data(crate::jit::tls_block()) }.registrations.iter().any(|r| r.0 == base);
        assert!(!registered(dom0), "this thread starts outside the unit's domain");
        // the statics exist (and have offsets) before the second domain is made
        for d in [counter, cell, pcell, zeros_static] {
            let s = u.static_sym(d);
            assert!(u.syms.value(s) > 0 && u.syms.value(s) < BLOCK_SIZE as u64, "an offset, not an address");
            assert_eq!(u.syms.addr(s), dom0 + u.syms.value(s));
        }
        // their initializers ran in dom0 on this thread, each registering it for its call only
        assert!(!registered(dom0), "an initializer's call left this thread registered in the unit's domain");
        let (e_bump, e_through, e_zeros) = (entry(&mut u, bump), entry(&mut u, through), entry(&mut u, zeros));
        // what capture found: an all-zero image (its domain copy skipped on fresh zero pages), one
        // with no domain address, one holding a static's address
        let (zs, counter_sym, pcell_sym) = (u.static_sym(zeros_static).id, u.static_sym(counter).id, u.static_sym(pcell).id);
        use crate::syms::{INITIAL_ALL_ZERO, INITIAL_NO_DOMAIN_PTR};
        assert_eq!(u.syms.initial_meta(zs), INITIAL_ALL_ZERO | INITIAL_NO_DOMAIN_PTR);
        assert_eq!(u.syms.initial_meta(counter_sym), INITIAL_NO_DOMAIN_PTR);
        assert_eq!(u.syms.initial_meta(pcell_sym) & INITIAL_NO_DOMAIN_PTR, 0, "PCELL holds CELL's address");
        assert_eq!(call(dom0, e_bump), 6);
        assert_eq!(call(dom0, e_zeros), 3);
        let b = create(&u);
        // the all-zero static starts zero in the new domain (its fresh pages, not a copy)
        assert_eq!(call(b, e_zeros), 3);
        assert_ne!(b, dom0);
        // the new domain starts from the INITIAL image (5), not the running state (6)
        assert_eq!(call(b, e_bump), 6);
        assert_eq!(call(b, e_bump), 7);
        assert_eq!(call(dom0, e_bump), 7);
        assert_eq!(call(dom0, e_bump), 8);
        assert_eq!(call(b, e_bump), 8);
        // PCELL holds the address of CELL: in the domain's own block
        assert_eq!(call(dom0, e_through), 11);
        assert_eq!(call(b, e_through), 11);
        assert_eq!(call(b, e_through), 21);
        assert_eq!(call(dom0, e_through), 21);
        let ps = u.static_sym(pcell);
        let cs = u.static_sym(cell);
        let (pcell_off, cell_off) = (u.syms.value(ps), u.syms.value(cs));
        unsafe {
            assert_eq!(*((dom0 + pcell_off) as *const u64), dom0 + cell_off);
            assert_eq!(*((b + pcell_off) as *const u64), b + cell_off);
        }
        // a static first named after the domain exists is copied into it
        let e_late = entry(&mut u, late);
        assert!(u.statics.get(&late_static).is_none());
        assert_eq!(call(dom0, e_late), 41);
        assert_eq!(call(b, e_late), 41);
        assert_eq!(call(b, e_late), 42);
        assert_eq!(call(dom0, e_late), 42);
        // a changed all-zero static is found changed, and goes back to zero (changed_statics,
        // restore_initial: a live test session's rerun)
        let (_, changed) = changed_statics(&u, |d| d == zeros_static || d == counter);
        assert!(changed.contains(&zs) && changed.contains(&counter_sym), "both changed in dom0");
        restore_initial(&u, &changed);
        assert!(!changed_statics(&u, |d| d == zeros_static).1.contains(&zs), "restored to zero");
        assert_eq!(call(dom0, e_zeros), 3);
        assert_eq!(call(dom0, e_bump), 6, "COUNTER restored to its initial 5");
        // the thread is back in the domain it was in
        assert_eq!(current(), start);
        assert_eq!(enter(b), start);
        assert_eq!(enter(dom0), b);
        destroy(b);
        assert!(!blocks().contains(&b));
        select(start);
        let t = unsafe { crate::domain_threads::data(crate::jit::tls_block()) };
        t.registrations.retain(|&(r, _)| r != dom0);
        domains().retain(|d| d.info.base != dom0);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A static whose array length is a named constant (`[u8; N]`) is laid out and captured at its
    /// full size: a domain created afterwards starts from all N bytes of the initial image (the
    /// image was once sized by an unnormalized type, so a domain saw the first byte only).
    #[test]
    fn static_array_with_const_length_keeps_its_image_in_a_domain() {
        isolated_test!(static_array_with_const_length_keeps_its_image_in_a_domain);
        let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let sess = &std::sync::Arc::new(crate::Session::default());
        let root = std::env::temp_dir().join(format!("relax-domains-arr-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let source = root.join("fixture.rs");
        std::fs::write(&source, r#"
            const N: usize = 5;
            static TABLE: [u8; N] = [3, 1, 4, 1, 5];
            fn sum(out: *mut u64) { let mut s = 0u64; let mut i = 0; while i < N { s = s * 10 + TABLE[i] as u64; i += 1; } unsafe { *out = s; } }
        "#).unwrap();
        let mut prog = crate::program::Program::new(sess);
        prog.load_crate("fixture", source.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(sess, &[]), Vec::new()).unwrap();
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        let mut u = Unit::new(prog, tcx, 0);
        let def = |u: &Unit, name: &str| DefId(u.prog.defs.iter().position(|d| u.prog.syms.str(d.name) == name).unwrap() as u32);
        let (sum, table) = (def(&u, "sum"), def(&u, "TABLE"));
        let up = &mut *u as *mut Unit;
        let _ = u.static_sym(table);
        let id = u.fn_id(FnKey::Inst(sum, Vec::new()));
        let entry = u.entry(id);
        let b = create(&u);
        let mut out = 0u64;
        unsafe { crate::jit::call_jit_in(up, b, entry, &mut out as *mut u64 as u64) }.unwrap_or_else(|p| panic!("{}", p.message));
        assert_eq!(out, 31415);
        destroy(b);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A constant pointing at a static (directly or through data it points to) is per domain:
    /// each domain's copy points at its own static; a constant that reaches no static stays shared.
    #[test]
    fn const_pointing_at_static_is_per_domain() {
        isolated_test!(const_pointing_at_static_is_per_domain);
        let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let sess = &std::sync::Arc::new(crate::Session::default());
        let root = std::env::temp_dir().join(format!("relax-domains-const-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let source = root.join("fixture.rs");
        std::fs::write(&source, r#"
            static mut S: u64 = 3;
            const DIRECT: &[*mut u64; 1] = &[unsafe { &raw mut S }];
            const NESTED: &[&[*mut u64; 1]; 1] = &[&[unsafe { &raw mut S }]];
            const PLAIN: &[u64; 2] = &[4, 5];
            fn direct(out: *mut u64) { unsafe { *DIRECT[0] += 1; *out = *DIRECT[0]; } }
            fn nested(out: *mut u64) { unsafe { *NESTED[0][0] += 10; *out = *NESTED[0][0]; } }
            fn plain(out: *mut u64) { unsafe { *out = PLAIN[1]; } }
        "#).unwrap();
        let mut prog = crate::program::Program::new(sess);
        prog.load_crate("fixture", source.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(sess, &[]), Vec::new()).unwrap();
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        let mut u = Unit::new(prog, tcx, 0);
        let def = |u: &Unit, name: &str| DefId(u.prog.defs.iter().position(|d| u.prog.syms.str(d.name) == name).unwrap() as u32);
        let (direct, nested, plain) = (def(&u, "direct"), def(&u, "nested"), def(&u, "plain"));
        let up = &mut *u as *mut Unit;
        let entry = |u: &mut Unit, d: DefId| { let id = u.fn_id(FnKey::Inst(d, Vec::new())); u.entry(id) };
        let call = |base: u64, entry: u64| -> u64 {
            let mut out = 0u64;
            unsafe { crate::jit::call_jit_in(up, base, entry, &mut out as *mut u64 as u64) }.unwrap_or_else(|p| panic!("{}", p.message));
            out
        };
        let dom0 = u.syms.dom0();
        let (e_direct, e_nested, e_plain) = (entry(&mut u, direct), entry(&mut u, nested), entry(&mut u, plain));
        let b = create(&u);
        assert_eq!(call(dom0, e_direct), 4);
        assert_eq!(call(b, e_direct), 4);
        assert_eq!(call(b, e_nested), 14);
        assert_eq!(call(dom0, e_nested), 14);
        assert_eq!(call(dom0, e_direct), 15);
        assert_eq!(call(b, e_plain), 5);
        assert!(u.errors.is_empty(), "{:?}", u.errors);
        destroy(b);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A quit's stop waits for the app's main to return. A main parked at a fault (its stale access
    /// parked until the run's end, which comes after that wait) never does: the stop waits no more
    /// once it parks. (The quit waited for it and the app ignored SIGTERM, 11-08.)
    #[test]
    fn a_stop_does_not_wait_for_a_main_parked_at_a_fault() {
        isolated_test!(a_stop_does_not_wait_for_a_main_parked_at_a_fault);
        let (id, main_os_id): (DomainId, u64) = (77, 4242);
        domains().push(Domain {
            history: History::Resident,
            info: DomainInfo { id, package: "held".into(), parent: None, state: DomainState::Running, base: 0x7000_0000, crates: 0, reused: 0, loaded: 0, new_crates: Vec::new(), resolve_ms: 0.0, load_ms: 0.0, spawn_ms: 0.0, first_frame_ms: None, threads: 0, thread_tids: Vec::new(), thread_names: Vec::new(), started_elapsed_ms: 0, arena_in_use: 0, arena_committed: 0, arena_detail: (0, 0, 0), arena_reserved: 0, static_committed: 0 },
            started: std::time::Instant::now(),
            args: Vec::new(),
            c_argv: None,
            thread_done: false,
            main: 9,
            main_held: false,
            compiling: false, reclaiming: false, cancel: false, replaced: false, reported: false, unit: 0, owned: None, app: None, tail: None,
            threads: vec![DomainThread::new(9, "domain-77-held".into(), main_os_id, 0), DomainThread::new(10, "worker".into(), 4343, 0)],
            heap: None,
        });
        let stop = std::thread::spawn(move || wait_app_thread(id));
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(!stop.is_finished(), "the stop waits for a main that runs");
        // a worker parked at a fault leaves the main running: the stop still waits for the main
        held_for_good(4343);
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(!stop.is_finished(), "a parked worker is not the main");
        held_for_good(main_os_id);
        let t0 = std::time::Instant::now();
        while !stop.is_finished() && t0.elapsed().as_secs() < 10 {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(stop.is_finished(), "the stop no longer waits for the main parked at a fault");
        stop.join().unwrap();
        domains().retain(|d| d.info.id != id);
    }

    /// A supervising host replaces an app's run and goes on: the old run's quit must not end the
    /// compiles and links of the next one. A stop alone is the process's own.
    #[test]
    fn a_replaced_runs_quit_is_not_the_process_quit() {
        isolated_test!(a_replaced_runs_quit_is_not_the_process_quit);
        let quits = |replaced: bool| {
            let mut run = boot_domain("run", 0x7000_0000, 0);
            run.info.id = 77;
            domains().push(run);
            if replaced { begin_replace(77); } else { begin_stop(77); }
            assert!(cancelled(77));
            std::thread::spawn(|| {
                unsafe { *(crate::jit::tls_block() as *mut u64) = 0x7000_0000; }
                crate::run::relax_quit_started();
                unsafe { *(crate::jit::tls_block() as *mut u64) = 0; }
            }).join().unwrap();
            domains().retain(|d| d.info.id != 77);
            jit::QUIT_SEEN.load(Ordering::Acquire)
        };
        assert!(!quits(true));
        assert!(quits(false));
    }

    /// An abort and a refused allocation of an app beside its host end that app: the host hears why,
    /// ends what is left of it and goes on, and the files the app held are closed.
    #[cfg(unix)]
    #[test]
    fn an_abort_ends_the_app_and_not_its_host() {
        isolated_test!(an_abort_ends_the_app_and_not_its_host);
        use std::sync::atomic::AtomicU64;
        let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        const APP: &str = r#"
            use std::sync::atomic::{AtomicU64, Ordering};
            fn fixture(p: *mut u64) {
                let a = p as usize;
                let flags = move || unsafe { &*(a as *const [AtomicU64; 4]) };
                std::mem::forget(std::fs::File::open("/dev/null").unwrap());
                let _spins = std::thread::spawn(move || loop { flags()[1].fetch_add(1, Ordering::Relaxed); });
                while flags()[1].load(Ordering::Relaxed) == 0 { std::thread::yield_now(); }
                if flags()[0].load(Ordering::SeqCst) == 0 { std::process::abort(); }
                std::alloc::handle_alloc_error(std::alloc::Layout::new::<u64>());
            }
        "#;
        let wait = std::time::Duration::from_secs(10);
        for (kind, why) in [(0, "aborted"), (1, "out of memory")] {
            let flags: &'static [AtomicU64; 4] = Box::leak(Box::default());
            flags[0].store(kind, Ordering::SeqCst);
            let (mut u, entry, root) = teardown_tests::fixture_of(APP, "fixture");
            // the unit a pooled child owns: it goes before the process does and leaves tier-up alone
            (u.retired, u.tier1) = (true, None);
            let (id, base, main) = teardown_tests::launch_with(&mut u, entry, None, flags.as_ptr() as u64);
            domains().iter_mut().find(|d| d.info.id == id).unwrap().owned = Some(OwnedUnit { unit: u, lease: None });
            main.join().unwrap();
            assert_eq!(state(id), Some(DomainState::Crashed(why.into())));
            let end = end_app(id, wait, wait).expect("its thread spins on");
            assert!(end.left.is_empty(), "{:?}", end.left);
            assert_eq!((end.threads, end.released.files), (1, 1));
            assert!(!blocks().contains(&base));
            assert!(end_app(id, wait, wait).is_none(), "it has ended");
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    /// An app that ends by itself gives back what it held, as one its host ends does.
    #[cfg(unix)]
    #[test]
    fn an_app_that_returns_gives_back_what_it_held() {
        isolated_test!(an_app_that_returns_gives_back_what_it_held);
        let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let (mut u, entry, root) = teardown_tests::fixture_of(r#"
            use std::os::fd::IntoRawFd;
            use std::sync::atomic::{AtomicU64, Ordering};
            fn fixture(p: *mut u64) {
                let [go, fd] = unsafe { &*(p as *const [AtomicU64; 2]) };
                while go.load(Ordering::SeqCst) == 0 { std::thread::yield_now(); }
                fd.store(std::fs::File::open("/dev/null").unwrap().into_raw_fd() as u64, Ordering::SeqCst);
            }
        "#, "fixture");
        let [go, fd]: &'static [AtomicU64; 2] = Box::leak(Box::default());
        (u.retired, u.tier1) = (true, None);
        let (id, base, main) = teardown_tests::launch_with(&mut u, entry, None, go as *const AtomicU64 as u64);
        domains().iter_mut().find(|d| d.info.id == id).unwrap().owned = Some(OwnedUnit { unit: u, lease: None });
        go.store(1, Ordering::SeqCst);
        main.join().unwrap();
        retire(id).unwrap();
        wait_thread_done(id);
        extern "C" { fn fcntl(fd: i32, cmd: i32, ...) -> i32; }
        const F_GETFD: i32 = 1;
        assert_eq!(unsafe { fcntl(fd.load(Ordering::SeqCst) as i32, F_GETFD) }, -1, "its descriptor is closed");
        assert_eq!(crate::domain_res::give_back_run(&[base]).files, 0, "nothing is left on record");
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
#[path = "domain_tests.rs"]
pub(crate) mod teardown_tests;

#[cfg(test)]
static TEST_SERIAL: Mutex<()> = Mutex::new(());

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub(crate) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    for slot in &COMPILES { slot.retire(); }
    RETIRED_COMPILES.store(0, Ordering::Relaxed);
    reset(&BLOCKS, Mutex::new(Vec::new()));
    reset(&BLOCK_LAYOUTS, Mutex::new(Vec::new()));
    reset(&DOMAINS, Mutex::new(Vec::new()));
    reset(&LOADING, std::sync::atomic::AtomicUsize::new(0));
    reset(&TLS_KEYS, Mutex::new(Vec::new()));
    reset(&LOADED, Mutex::new(Vec::new()));
    reset(&RUN_SCOPE, std::sync::atomic::AtomicU64::new(0));
}
