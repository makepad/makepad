//! The front lock and lowering and type checking ahead, off the unit lock.

use super::*;

pub(crate) fn front_epoch() -> u64 {
    FRONT_WRITES.load(Ordering::Acquire)
}

/// FRONT_RW's write lock if it is free now (no wait, no pump).
pub fn front_try_write() -> Option<std::sync::RwLockWriteGuard<'static, ()>> {
    let g = match FRONT_RW.try_write() {
        Ok(g) => g,
        Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => return None,
    };
    FRONT_WRITES.fetch_add(1, Ordering::AcqRel);
    Some(g)
}

/// The front end's write lock within `ms`, or None: the exit's last writes give up rather than
/// wait for a reader (an app thread that parked for good holding a type check's read lock:
/// EXITING parks every other thread that asks for the unit lock).
pub fn front_write_within(ms: u64) -> Option<std::sync::RwLockWriteGuard<'static, ()>> {
    front_write_unless(ms, &|| false)
}

/// `front_write_within`, which also gives up once `give_way` holds: an owner request that may be
/// tried again later steps aside for requests its wait would hold up (the pump serves only Job
/// and Publish requests: a program thread's request waits for the whole of it).
pub fn front_write_unless(ms: u64, give_way: &dyn Fn() -> bool) -> Option<std::sync::RwLockWriteGuard<'static, ()>> {
    owner::forbid_in_publish("a front write", u32::MAX);
    let _waiting = crate::preempt::WriterWaiting::new();
    let t0 = std::time::Instant::now();
    loop {
        if let Some(g) = front_try_write() {
            return Some(g);
        }
        if t0.elapsed().as_millis() as u64 >= ms || give_way() {
            return None;
        }
        if owner::is_owner() {
            // (a reader may wait for one of the owner's answers)
            owner::pump_wait(&|| FRONT_RW.try_write().is_ok() || t0.elapsed().as_millis() as u64 >= ms || give_way());
        } else {
            std::thread::sleep(std::time::Duration::from_micros(200));
        }
    }
}

pub fn front_write() -> std::sync::RwLockWriteGuard<'static, ()> {
    front_write_noted(None)
}

/// `front_write` whose wait says itself on the owner (a live edit's, which waits there for the
/// front's readers): `said` hears None once the wait passes `after`, then Some(the whole wait)
/// when the lock is taken. A wait that ends sooner says nothing.
pub fn front_write_noted(mut said: Option<(std::time::Duration, &mut dyn FnMut(Option<std::time::Duration>))>) -> std::sync::RwLockWriteGuard<'static, ()> {
    owner::forbid_in_publish("a front write", u32::MAX);
    // background checks that opted in (Gandalf's type checks) stop at their next preemption
    // point instead of finishing first (relax_types::preempt)
    let _waiting = crate::preempt::WriterWaiting::new();
    if !owner::is_owner() {
        let g = FRONT_RW.write().unwrap_or_else(|e| e.into_inner());
        FRONT_WRITES.fetch_add(1, Ordering::AcqRel);
        return g;
    }
    // the owner: a reader may be waiting for one of its answers (a constant for a type check),
    // so it serves them while it waits; a request served nested inside another's wait gives
    // way instead (that request's own readers may be what holds the front)
    owner::busy_if_nested();
    let t0 = std::time::Instant::now();
    let mut told = false;
    loop {
        match front_try_write() {
            Some(g) => {
                if let Some((_, say)) = said.as_mut().filter(|_| told) { say(Some(t0.elapsed())); }
                return g;
            }
            None => {
                if let Some((after, say)) = said.as_mut().filter(|_| !told) {
                    if t0.elapsed() >= *after {
                        told = true;
                        say(None);
                    }
                }
                // (a wait still to be said ends at its time to say it)
                let due = said.as_ref().filter(|_| !told).map(|(after, _)| *after);
                // (the wait names the longest-held read: makepad inspect `waits`)
                owner::pump_wait_for(front_holders::oldest(), &|| FRONT_RW.try_write().is_ok() || due.is_some_and(|d| t0.elapsed() >= d));
            }
        }
    }
}

#[cfg(not(test))]
#[inline(always)]
pub(super) fn front_read_between(_step: u32) {}

/// The front reads this thread holds now.
pub(crate) fn front_reads_held() -> u32 {
    FRONT_READS.try_with(|c| c.get()).unwrap_or(0)
}

pub struct FrontRead {
    /// given back first in `drop`, before this thread stops counting as a reader (front_read)
    pub(super) g: std::mem::ManuallyDrop<std::sync::RwLockReadGuard<'static, ()>>,
    pub(super) traced: Option<(&'static str, std::time::Instant)>,
    pub(super) row: Option<usize>,
}

impl Drop for FrontRead {
    fn drop(&mut self) {
        // SAFETY: dropped once, here; `g` is not used after
        unsafe { std::mem::ManuallyDrop::drop(&mut self.g) };
        std::sync::atomic::compiler_fence(Ordering::SeqCst);
        front_read_between(2);
        let _ = FRONT_READS.try_with(|c| c.set(c.get().saturating_sub(1)));
        if let Some(k) = self.row {
            front_holders::release(k);
        }
        if let Some((site, t)) = self.traced {
            let ms = t.elapsed().as_secs_f64() * 1e3;
            if ms > 50.0 {
                eprintln!("front-hold: {} ms by {} on {:?} (ended t={:.0} ms)", ms as u64, site, std::thread::current().name().unwrap_or("?"), wall_ns() as f64 / 1e6);
            }
        }
    }
}

impl FrontRead {
    /// The program and type context of unit `up` for as long as this front read is held. The
    /// settle rebuild replaces them under a front write (settle_rebuild.rs), so every thread but
    /// the owner reads them through a front read: the references cannot outlive it.
    pub(crate) fn unit(&self, up: *const Unit) -> (&Program, &Tcx) {
        unsafe { (&*std::ptr::addr_of!((*up).prog), &*std::ptr::addr_of!((*up).tcx)) }
    }

    /// `unit` through a front state's pointers (type checks ahead, lowering ahead, Gandalf).
    pub(crate) fn of<'g>(&'g self, f: &FrontShared) -> (&'g Program, &'g Tcx) {
        f.ptrs.get(self)
    }

    /// A queued read can start after a reload or rebuild retired its front.
    pub(crate) fn live<'g>(&'g self, f: &FrontShared) -> Option<(&'g Program, &'g Tcx)> {
        f.alive.load(Ordering::SeqCst).then(|| self.of(f))
    }

    /// A front state's unit, for as long as this front read is held (lowering ahead reads the
    /// program and type context through it).
    pub(crate) fn unit_of<'g>(&'g self, f: &FrontShared) -> &'g Unit {
        unsafe { &*f.unit.load(Ordering::Acquire) }
    }
}

/// The session of unit `up` (any thread).
pub(crate) unsafe fn unit_session(up: *const Unit) -> std::sync::Arc<crate::Session> {
    (*std::ptr::addr_of!((*up).session)).clone()
}

/// The program and type context of unit `up` on the owner thread: the only thread that replaces
/// them (the settle rebuild is an owner request), so its own reads need no front read.
pub(super) unsafe fn owner_front<'u>(up: *const Unit) -> (&'u Program, &'u Tcx) {
    debug_assert!(owner::is_owner());
    (&*std::ptr::addr_of!((*up).prog), &*std::ptr::addr_of!((*up).tcx))
}

pub fn front_read(site: &'static str) -> FrontRead {
    // This thread counts as a reader (its count, FRONT_READS; its row, front_holders) from before
    // it takes the read until after it gave it back (Drop): a pause for a report lets a reader run
    // on, and holds it once it has left the front end (inspect::instrument::
    // pause_lets_front_readers_go). Counted only while the lock was held, a thread the pause
    // stopped between taking the lock and counting itself, or between uncounting itself and
    // giving the lock back, was held with the read, and every front writer stayed out until the
    // resume. (A thread that waits for its read behind a writer counts too: it holds nothing, and
    // runs on.)
    let _ = FRONT_READS.try_with(|c| c.set(c.get() + 1));
    let row = front_holders::claim(site);
    std::sync::atomic::compiler_fence(Ordering::SeqCst);
    front_read_between(1);
    let g = match FRONT_RW.try_read() {
        Ok(g) => g,
        Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => {
            // behind a writer, the owner: what it waits for may need the token
            let _budget = crate::pool::suspend();
            // a wait the registry names (inspect `waits`, a hitch's waits, the timeline): a UI
            // thread's check ahead behind a graph load's or a live edit's front write
            let _w = crate::waits::begin(crate::waits::Kind::Futex, &FRONT_RW as *const _ as u64, 0, "front read");
            FRONT_RW.read().unwrap_or_else(|e| e.into_inner())
        }
    };
    if let Some(k) = row {
        front_holders::holding(k);
    }
    FrontRead { g: std::mem::ManuallyDrop::new(g), traced: front_trace().then(|| (site, std::time::Instant::now())), row }
}

impl FrontShared {
    /// The desktop owner, an instance and its closures can all supply the
    /// same body. The first publication in a collection fixes its identity.
    pub(super) fn share_parent(&self, id: u32, epoch: u64, body: std::sync::Arc<Body>) -> Option<std::sync::Arc<Body>> {
        let parents = self.desktop_parents.get()?;
        let matches = |b: &Body| b.file == body.file && b.def == body.def && *b.args == *body.args;
        let (generation, shared) = parents.insert_first(id, (epoch, body.clone()));
        if generation == epoch { return matches(&shared).then_some(shared); }
        // A front read pins the current epoch. Serialize only replacement
        // of a previous collection, rechecking after any racing publisher.
        let _claim = self.inprog.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((e, current)) = parents.get(&id) {
            if e == epoch { return matches(&current).then_some(current); }
        }
        parents.insert(id, (epoch, body.clone()));
        Some(body)
    }

    /// A settle rebuild retired this front state (the Unit has a new one): the bodies checked
    /// ahead and the lowerings it holds go by value, so a thread still holding the Arc (a queued
    /// borrow check) keeps only the shell.
    pub(crate) fn retire_memos(&self) {
        {
            let mut leaves = self.leaf_lowerings.lock().unwrap_or_else(|e| e.into_inner());
            *leaves = Default::default();
            self.leaf_lowering_bytes.store(0, Ordering::Relaxed);
        }
        self.ahead.clear();
        if self.desktop_parents.get().is_some() { reset_statics(); }
        let lowered = std::mem::take(&mut *self.lowered.lock().unwrap_or_else(|e| e.into_inner()));
        lowered_end();
        let post = std::mem::take(&mut *self.ahead_post.lock().unwrap_or_else(|e| e.into_inner()));
        drop((lowered, post));
    }

    /// A build took instance `key`'s checked body (the helpers check and lower it no more).
    pub(super) fn is_built(&self, key: &AheadKey) -> bool {
        self.built.get(key).unwrap_or(false)
    }

    /// The build's RIR and checked body were released since (settle): a background build that
    /// needs them again fronts the instance off the owner (rule I-PURE), as it would a new one.
    /// Owner only, with the slot compiled and no build open.
    pub(super) fn unbuild(&self, key: &AheadKey) {
        if self.is_built(key) {
            self.built.insert(key.clone(), false);
        }
    }

    /// Memory report for the shared slot index and the consumed instances.
    pub fn mem_lines(&self) -> Vec<(String, u64)> {
        let (sn, sb) = self.slot_keys.mem_stats(|_, _| 0);
        let (built, bytes) = self.built.mem_stats(|(_, args), _| args.capacity() * std::mem::size_of::<TyId>());
        vec![(format!("front: slot keys ({})", sn), sb as u64),
             (format!("front: consumed instances ({built})"), bytes as u64)]
    }
}

pub(super) fn set_shared_front(u: &mut Unit) {
    if !u.aux {
        *LAST_FRONT.lock().unwrap_or_else(|e| e.into_inner()) = std::sync::Arc::downgrade(&u.front);
    }
    let up = u as *mut Unit;
    let f = &u.front;
    f.unit.store(up, Ordering::SeqCst);
    f.ptrs.set(&u.prog, &u.tcx);
    f.alive.store(true, Ordering::SeqCst);
    queue::wake();
}

/// The ahead helpers run: the startup, and the warm-up after the first present (its burst of lazy
/// compiles on the UI thread type-checks each new body there, one at a time, unless a helper has
/// checked it since the slot was made -- when its caller was lowered).
pub(super) fn ahead_phase() -> bool {
    startup_phase() || FIRST_PRESENT.load(Ordering::Acquire)
}

/// After the first present the helpers serve bursts: the UI thread waited on the JIT within
/// AHEAD_BURST_QUIET_NS (a page's first visit compiles thousands of bodies in a row). Between
/// bursts the lowered bodies no build took are dropped (they are kept only for the next calls).
pub(super) const AHEAD_BURST_QUIET_NS: u64 = 2_000_000_000;

pub(super) fn ahead_burst() -> bool {
    crate::postframe::ui_idle_ns() < AHEAD_BURST_QUIET_NS
}

/// After the first present, the UI thread is in a burst of JIT waits (ahead_burst).
pub fn ui_burst() -> bool {
    FIRST_PRESENT.load(Ordering::Acquire) && ahead_burst()
}

pub(super) enum LoweredState {
    Running(u64),
    Failed,
    Ready(LoweredAhead),
}

/// A demand take can cancel a helper's reservation. Neither its completion nor
/// an unwind may replace the next reservation or a lowering given back by a take.
pub(super) struct LowerClaim<'a> {
    front: Option<&'a FrontShared>,
    id: u32,
    ticket: u64,
}

impl<'a> LowerClaim<'a> {
    pub(super) fn start(front: &'a FrontShared, id: u32, pending: &mut HashMap<u32, LoweredState>) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let ticket = NEXT.fetch_add(1, Ordering::Relaxed);
        debug_assert!(!pending.contains_key(&id));
        pending.insert(id, LoweredState::Running(ticket));
        Self { front: Some(front), id, ticket }
    }

    pub(super) fn finish(mut self, ready: Option<LoweredAhead>, why: u8) -> u8 {
        if transient_ahead_fail(why) { return why; }
        if self.release(Some(ready.map_or(LoweredState::Failed, LoweredState::Ready))) { why } else { AF_PENDING }
    }

    fn release(&mut self, next: Option<LoweredState>) -> bool {
        let Some(front) = self.front.take() else { return false };
        let mut pending = front.lowered.lock().unwrap_or_else(|e| e.into_inner());
        if !matches!(pending.get(&self.id), Some(LoweredState::Running(t)) if *t == self.ticket) { return false; }
        if let Some(next) = next { pending.insert(self.id, next); }
        else { pending.remove(&self.id); }
        drop(pending);
        lowered_slot_end(self.id);
        true
    }
}

impl Drop for LowerClaim<'_> {
    fn drop(&mut self) { self.release(None); }
}

pub(super) struct LoweredAhead {
    pub(super) patch: u64,
    /// Disjoint-index checks belong to this lowering until the owner takes it.
    pub(super) d3: bool,
    pub(super) epoch: u64,
    pub(super) file: u32,
    pub(super) func: relax_backend::rir::Func,
    /// Closures share their owner's body, installed only by the locked build.
    pub(super) body: Option<std::sync::Arc<Body>>,
    /// New callees in the order normal lowering would discover them. Helpers do not create
    /// their slots: doing that early changes check's traversal and inline preparation order.
    pub(super) callees: Vec<FnKey>,
    /// the constants it read from FrontShared::consts, with their values (checked at the take);
    /// false: a type's (const_eval_to_valtree), which the code does not hold
    pub(super) consts: Vec<(DefId, Vec<TyId>, u64, bool)>,
    /// what the body values it used were computed from (note_body_value)
    pub(super) reads: Vec<DefId>,
    /// the thread-local places it read from FrontShared::tls (checked at the take)
    pub(super) tls: Vec<(DefId, TlsPlace)>,
}

#[derive(Default)]
pub(super) struct AheadFnIds {
    pub(super) keys: Vec<FnKey>,
    pub(super) ids: crate::fxhash::HashMap<FnKey, u32>,
    /// constants read from FrontShared::consts (LoweredAhead::consts)
    pub(super) consts: Vec<(DefId, Vec<TyId>, u64, bool)>,
    /// (LoweredAhead::reads)
    pub(super) reads: Vec<DefId>,
    /// thread-local places read from FrontShared::tls (LoweredAhead::tls)
    pub(super) tls: Vec<(DefId, TlsPlace)>,
    /// the checked body being lowered (want_body_const hands it to the owner)
    pub(super) body: Option<std::sync::Arc<Body>>,
    /// a value of the body's the owner evaluates (want_body_const): the lowering is thrown away
    pub(super) wanted: bool,
}

impl AheadFnIds {
    // Most bodies discover only a handful of unpublished callees. The
    // discovery array is already their dense index. Hash just the overflow.
    const LINEAR: usize = 6;

    #[inline]
    fn temporary(&self, key: &FnKey) -> Option<u32> {
        if let Some(i) = self.keys.iter().take(Self::LINEAR).position(|k| k == key) {
            return Some(u32::MAX - i as u32);
        }
        if self.keys.len() <= Self::LINEAR { None } else { self.ids.get(key).copied() }
    }
}

pub(super) struct LowerAheadGuard;

impl Drop for LowerAheadGuard {
    fn drop(&mut self) {
        LOWERING_AHEAD.with(|a| a.set(false));
        LOWER_AHEAD_IDS.with(|a| {
            let mut a = a.borrow_mut();
            // Only the index belongs to the thread. The payloads move to
            // LoweredAhead or must die with a cancelled lowering's phase.
            a.keys = Vec::new();
            a.ids.clear();
            a.consts = Vec::new();
            a.reads = Vec::new();
            a.tls = Vec::new();
            a.body = None;
            a.wanted = false;
        });
    }
}

/// Temporary function references, descending from u32::MAX, exist only in a helper's raw
/// RIR. The locked front resolves them in discovery order before any optimiser sees it.
pub(super) fn lower_ahead_fn_id(u: &Unit, key: &FnKey) -> Option<u32> {
    if !LOWERING_AHEAD.try_with(|a| a.get()).unwrap_or(false) { return None; }
    // A real slot can be published during this lowering. Keep using its first temporary
    // identity so repeated calls and per-callee metadata stay identical to locked lowering.
    if let Some(id) = LOWER_AHEAD_IDS.with(|a| a.borrow().temporary(key)) { return Some(id); }
    if let Some(id) = u.fn_map.get(key) { return Some(id); }
    // Constructor and coroutine-poll keys can become a different kind of slot in fn_id.
    // Leave those rewrites (and their track_caller identity) on the ordinary path.
    if let FnKey::Inst(d, args) = key {
        if !matches!(u.prog.def(*d).kind, DefKind::Fn | DefKind::AssocFn)
            || args.first().is_some_and(|t| u.tcx.is_coroutine(*t))
        { lower_ahead_needs_unit(); }
        // Give a tiny baseline candidate its full caller's lowering to get ready.
        if u.can_name_ahead_slots() && !baseline_skip_inline(&u.session.options)
            && base_inline_source(u, *d, &u.session.options) && u.concrete_instance(key) {
            return Some(u.create_named_slot(key.clone(), SlotSource::Demand));
        }
    }
    Some(LOWER_AHEAD_IDS.with(|a| {
        let mut a = a.borrow_mut();
        if let Some(id) = a.temporary(key) { return id; }
        let id = u32::MAX - a.keys.len() as u32;
        if a.keys.len() >= AheadFnIds::LINEAR {
            if a.ids.len() == a.ids.capacity() {
                crate::zone_alloc::kept_with(|| a.ids.reserve(1));
            }
            a.ids.insert(key.clone(), id);
        }
        a.keys.push(key.clone());
        id
    }))
}

/// Resolve temporary callee metadata for caller tracking and RustCall argument spreading.
pub(crate) fn lower_ahead_fn_key(id: u32) -> Option<FnKey> {
    if !LOWERING_AHEAD.try_with(|a| a.get()).unwrap_or(false) { return None; }
    LOWER_AHEAD_IDS.with(|a| a.borrow().keys.get((u32::MAX - id) as usize).cloned())
}

/// Whether the current thread is inside an off-owner lowering pass.
#[inline]
pub(crate) fn lowering_ahead_active() -> bool {
    LOWERING_AHEAD.try_with(|a| a.get()).unwrap_or(false)
}

/// Whether off-owner lowering is actively queuing missing constants for the owner.
#[inline]
pub(crate) fn want_consts_active() -> bool {
    lowering_ahead_active() && WANT_CONSTS.try_with(|w| w.get()).unwrap_or(false)
}

/// Queue a missing promoted literal without touching the owner or recording
/// body-value reads on cache hits during the pre-scan.
pub(crate) fn want_promoted_literal(u: &Unit, body: &Body, e: crate::ast::ExprId, t: TyId, parent: u32) -> bool {
    let what = BodyConst::Promoted(e, t);
    if u.front.body_consts.get(&what.key(u, parent)).is_some() {
        return false;
    }
    want_body_const(u, body, parent, what)
}

/// FRONT_RW readers must never acquire the unit lock: its owner may be waiting for their
/// read guard to re-collect types. Abort *before* acquiring it, including when uncontended.
/// resume_unwind avoids the panic hook; the helper leaves the checked body for a normal build.
/// NeedsUnit is a cancellation: a constant evaluation it crosses (the solver normalizing an
/// array length) is not cached as that constant's failure.
#[inline]
#[track_caller]
pub(crate) fn lower_ahead_needs_unit() {
    lower_ahead_needs_unit_at(std::panic::Location::caller());
}

/// lower_ahead_needs_unit for the site that asked (an owner request's caller)
pub(crate) fn lower_ahead_needs_unit_at(site: &'static std::panic::Location<'static>) {
    if LOWERING_AHEAD.try_with(|a| a.get()).unwrap_or(false) {
        let _ = NEEDS_UNIT_AT.try_with(|a| a.set(Some(site)));
        if ahead_trace() {
            eprintln!("ahead-lower needs the unit at {}", site);
        }
        std::panic::resume_unwind(Box::new(crate::preempt::NeedsUnit));
    }
}

/// Lowers slot `id`'s checked body off the unit (its build takes the RIR, take_lowered_ahead): the
/// startup helpers' work, and after it the thread about to build `id` itself (`own`: the owner's
/// front then only takes the RIR, so lowering runs on the program's threads in parallel, not on
/// the one owner thread every lazy compile queues for).
pub(super) fn lower_ahead(f: &FrontShared, id: u32, own: bool) -> u8 {
    lower_under_read(f, id, own, None)
}

pub(super) fn lower_under_read(f: &FrontShared, id: u32, own: bool, mut read: Option<FrontRead>) -> u8 {
    // not inside another lowering ahead (a compile its constant evaluation reached): this one's
    // guard would end the outer one's temporary callee identities under it
    if LOWERING_AHEAD.try_with(|a| a.get()).unwrap_or(true) { return AF_NESTED; }
    loop {
        let r = read.take().unwrap_or_else(|| front_read("lower_ahead"));
        if !f.alive.load(Ordering::SeqCst) || !own && !ahead_phase() { return AF_OTHER; }
        let u = r.unit_of(f);
        let desktop = f.desktop_parents.get().is_some();
        let owned;
        let fn_key = if desktop {
            if id as usize >= u.fns.len() { return AF_STALE; }
            u.fns[id as usize].key()
        } else {
            let Some(k) = f.slot_keys.get(&id) else { return AF_NOT_BODY };
            owned = k;
            &owned
        };
        let FnKey::Inst(d, args) = fn_key else { return AF_NOT_BODY };
        let d = *d;
        let key = if desktop { check_key(d) } else { (d, args.clone()) };
        let built = || !desktop && f.is_built(&key);
        if built() { return AF_BUILT; }
        let checked = check_key(d);
        // Only deferred substitutions and CTFE handoffs are instance-specific.
        let instance = if key.1.is_empty() { None } else { f.ahead.get(&key) };
        let Some((epoch, body)) = instance.or_else(|| f.ahead.get(&checked)) else { return AF_UNCHECKED };
        // checked before the declarations were collected again (Tcx::collect_epoch: a crate a
        // cold demand load added, a module, an edit): no build takes that body (take_ahead checks
        // again), and the check ahead skips a key the map holds, so it leaves the map here and
        // the slot's next front checks it again (prefront_slot_once)
        let current = u.tcx.collect_epoch.load(Ordering::SeqCst);
        if epoch != current {
            discard_stale(f, &key, current);
            return AF_STALE;
        }
        // fn_map publishes after the slot's fields (including a decoded image identity).
        // A thread can hold the id before fn_id/name_slot finishes publishing it.
        if u.fn_map.get(fn_key) != Some(id) { return AF_STALE; }
        let prefetch = cold_start_front(f) && !u.aux && !u.staging && !u.interpreted_initializers_only();
        if !lowers_ahead(u, d, &body) { return AF_REFUSED; }
        let claim = {
            let mut pending = f.lowered.lock().unwrap_or_else(|e| e.into_inner());
            if built() { return AF_BUILT; }
            match pending.get(&id) {
                Some(LoweredState::Ready(_)) => return AF_OK,
                // (not while helpers may run at the idle policy: the front lowers it)
                Some(LoweredState::Running(_)) if own && !owner::is_owner() && queue::waits_on_helpers() => {
                    // the writer may need the front: hold neither lock while the helper finishes
                    drop(pending);
                    drop(r);
                    let _priority = queue::promote(f.unit.load(Ordering::Acquire) as usize, id, owner::waiter_class());
                    let _idle = JobIdle::enter();
                    let _budget = crate::pool::suspend();
                    let _w = AheadWait::begin(4);
                    let mut g = LOWER_AHEAD_DONE.0.lock().unwrap_or_else(|e| e.into_inner());
                    let _registration = AheadWaiter::register(&LOWER_WAITERS, id);
                    while matches!(f.lowered.lock().unwrap_or_else(|e| e.into_inner()).get(&id), Some(LoweredState::Running(_))) && f.alive.load(Ordering::SeqCst) {
                        g = LOWER_AHEAD_DONE.1.wait_timeout(g, std::time::Duration::from_millis(5)).map(|x| x.0).unwrap_or_else(|e| e.into_inner().0);
                    }
                    continue;
                }
                Some(_) => return AF_PENDING,
                None => {}
            }
            if own && !prefetch && WANT_CONSTS.try_with(|w| w.get()).unwrap_or(false) {
                // note every missing free constant before doing any lowering, outside the map lock
                drop(pending);
                if want_missing_body_consts(u, &body) { return AF_NEEDS_UNIT; }
                pending = f.lowered.lock().unwrap_or_else(|e| e.into_inner());
                if built() { return AF_BUILT; }
                if pending.contains_key(&id) { continue; }
            }
            LowerClaim::start(f, id, &mut pending)
        };
        let r = lower_ahead_as(u, id, id, d, args, epoch, None, Some(body));
        let why = r.as_ref().err().copied().unwrap_or(AF_OK);
        // the callees a baseline build inlines (Relax core's tiniest bodies, base_inline_wanted): their
        // slots are made now, off the owner, not by the take of this body's build
        // (makepad run's lazy compiles only: startup, and a program thread's own builds after it; not
        // a check's walk, whose order follows slot creation, nor a tier-up worker's speculative front)
        let small: Vec<FnKey> = match &r {
            Ok(l) if pipelined() && (startup_phase() || ahead_foreground()) && !baseline_skip_inline(&f.session.options) => l.callees.iter().filter(|k| matches!(k, FnKey::Inst(cd, _) if base_inline_source(u, *cd, &f.session.options) && u.fn_map.get(*k).is_none())).cloned().collect(),
            _ => Vec::new(),
        };
        let note = r.as_ref().ok().filter(|_| main_compile_log())
            .map(|l| relax_codegen::opt::inst_count(&l.func) as u32);
        let why = if built() { drop(claim); AF_BUILT } else { claim.finish(r.ok(), why) };
        if let Some(n) = note {
            slot_note(&SLOT_LOWERED, id, |e| if e.0 == 0 { *e = (wall_ns(), if own { 2 } else { 1 }, n, e.3) });
        }
        for k in small {
            u.canonical_slot(k, SlotSource::Demand, &|_| None);
        }
        return why;
    }
}

/// Apply the active baseline source-size policy to core function instances before slot creation.
pub(super) fn base_inline_source(u: &Unit, d: DefId, options: &crate::options::Options) -> bool {
    let def = u.prog.def(d);
    def.krate == u.core_crate && matches!(def.kind, DefKind::Fn | DefKind::AssocFn) && def_src_size(u, d) <= if baseline_leaf_only(options) { BASE_LEAF_SRC_TOKS } else { BASE_INLINE_SRC_TOKS }
}

/// A lowering ahead that failed only for what the owner makes between two requests (a constant, a
/// static, an item named for the first time): its slot keeps no failed entry in
/// FrontShared::lowered, so a later front (a take's next round, after const_drain) lowers it again
/// instead of finding "failed before" for the rest of the run
pub(super) fn transient_ahead_fail(why: u8) -> bool {
    why == AF_NEEDS_UNIT || why == AF_MISSING
}

/// Why a background build's front off the owner made nothing (prefront_slot; run summary)
pub(super) const AF_OK: u8 = 0;

pub(super) const AF_NOT_BODY: u8 = 1;

pub(super) const AF_BUILT: u8 = 2;

pub(super) const AF_UNCHECKED: u8 = 3;

pub(super) const AF_STALE: u8 = 4;

pub(super) const AF_REFUSED: u8 = 5;

pub(super) const AF_NEEDS_UNIT: u8 = 6;

pub(super) const AF_NO_PARENT: u8 = 7;

pub(super) const AF_OTHER: u8 = 8;

/// an earlier lowering ahead of the slot failed, or is running on another thread
pub(super) const AF_PENDING: u8 = 9;

/// inside another lowering ahead
pub(super) const AF_NESTED: u8 = 10;

/// the lowering named items not made yet (program::take_missing)
pub(super) const AF_MISSING: u8 = 11;

/// the lowering returned an error (a body that does not normalize, a lowering error)
pub(super) const AF_LOWER_ERR: u8 = 12;

pub(super) const AF_PANIC: u8 = 13;

/// a closure's parent body has errors, or names statics not initialized yet
pub(super) const AF_NOT_READY: u8 = 14;

pub const PREFRONT_FAIL_NAMES: [&str; 15] = ["", "no body", "built", "unchecked", "stale", "refused", "needs unit", "no parent body", "other", "failed before / in flight", "nested", "missing items", "lowering error", "panic", "statics/errors"];

/// Counts a prefront_slot that made nothing (`why`, AF_*) and notes it for this thread's take.
/// Returns false (the prefront's result).
pub(super) fn prefront_fail(why: u8) -> bool {
    PREFRONT_FAIL[why as usize].fetch_add(1, Ordering::Relaxed);
    let _ = PREFRONT_WHY.try_with(|w| w.set(why));
    false
}

/// Whether instance `d`'s body (`body`, checked) may be lowered off the unit: not a sandbox
/// wrapper's or a provided crate's fn (the locked path's bridge selection), and every static it
/// names initialized already (the owner evaluates them before ordinary lowering, also those on
/// unreachable paths: FrontShared::consts has the initialized ones). Constants come from
/// FrontShared::consts too (evaluated by the owner already, else the lowering bails: NeedsUnit);
/// the take checks both.
///
/// A trait's provided method lowers ahead too, on the helpers as well as for a build's own front:
/// its build takes the lowering only where it would lower that same source body (a selection above
/// take_lowered_ahead -- a shim, a bridge, a provided type's fmt/hash -- leaves it untaken, never
/// used). (Left to the owner, the provided methods
/// of a large app on a cold start -- `Iterator::collect`, `PartialEq::ne`, the script hooks' defaults --
/// were lowered in its fronts: 2.2k bodies before the first present.) A provided crate's fn lowers ahead only
/// when the owner's build lowers its source body too (provided_source_body); its bridge and
/// opaque-type forwards are the owner's. (A lowering ahead that fails a provided-crate check is
/// deferred, never an error: an app incident, ScriptHeap::resolve_fields failing
/// check_provided_field ahead, predates that.)
pub(super) fn lowers_ahead(u: &Unit, d: DefId, body: &Body) -> bool {
    let def = u.prog.def(d);
    !(!matches!(def.kind, DefKind::Fn | DefKind::AssocFn)
        || crate::sandbox::is_wrapper_crate(u, def.krate)
        || !provided_source_body(u, d)
        || !statics_ready(u, body))
}

/// Whether the owner's build of `d` lowers its source body. False for a provided crate's bound
/// fn (provided_bridge: a shim under its key, unbound_reason none) and for a method of a trait
/// impl for an opaque provided type that provided_fmt_hash bridges or forwards (opaque_impl_op).
/// True for everything else, also for the fns a provided crate does not mark (LiveId::from_bytes,
/// the tokenizers' hashing). Those are the program's hot code like any other: refused here, their
/// O3 builds bailed on their own front (owner step 2) and they ran baseline code for the whole run
/// (rust_tokenize: 41% of samples). The inherent methods of an opaque type are such fns too: when
/// they were refused as if every impl's method were bridged, O3 builds of their hot callers kept
/// ScriptHeap::heap_key, ::value and their kind as calls for the rest of the run.
pub(super) fn provided_source_body(u: &Unit, d: DefId) -> bool {
    if opaque_impl_op(u, d).is_some() {
        return false;
    }
    let def = u.prog.def(d);
    let Some((_, pc)) = u.provided.iter().find(|(k, _)| *k == def.krate) else { return true };
    crate::provided::unbound_reason(&u.prog, &u.tcx, def.krate, d, &|a| u.provided_types.contains_key(&a)).is_some()
        || !pc.shims.contains_key(crate::provided::key(&u.prog, &u.tcx, d).as_str())
}

/// Every static named by the checked body is initialized in FrontShared::consts or shared
/// with the loader. Shared statics lower directly to provided symbols. In a background
/// build's front (WANT_CONSTS) the missing ones are noted for the owner's const_drain, which
/// initializes them as its own lowering would: a warm run's disk-cache code initializes none of
/// them, so a body naming one never lowered off the owner (race: ModelDraw::set_material's closure
/// stayed baseline, its O3 take bailing on its own front every time).
pub(super) fn statics_ready(u: &Unit, body: &Body) -> bool {
    let want_them = WANT_CONSTS.try_with(|w| w.get()).unwrap_or(false);
    let epoch = u.tcx.collect_epoch.load(Ordering::SeqCst);
    let mut ready = true;
    for r in body.res.values().chain(body.pat_res.values()).chain(body.fmt_named.values()) {
        if let Res::Def(d) = r {
            if u.prog.def(*d).kind == DefKind::Static && u.front.consts.get(&(*d, Vec::new())).is_none() && !u.static_is_shared(*d) {
                ready = false;
                if !want_them {
                    break;
                }
                want(u, Wanted::Static(*d), epoch);
            }
        }
    }
    ready
}

/// A conservative subset of constant aggregates. Only constructors are calls
/// here. In particular a method call or an overloaded operator can run user code.
fn static_operand(u: &Unit, body: &Body, e: crate::ast::ExprId) -> bool {
    use crate::ast::{ExprKind, OptExprId, UnOp};
    let ast = &u.prog.files[body.file as usize].ast;
    // A reference can be Freeze even when its referent needs a destructor.
    // Check each operand before requesting an evaluation for the aggregate.
    if !body.has_expr(e) || !body.expr_typed.get(body.expr_ix(e)) { return false; }
    let env = crate::tcx::TypingEnv::fully_monomorphized(&u.prog);
    let t = u.tcx.normalize_erasing_regions(&u.prog, env, body.ty(e));
    if !u.tcx.tys.is_concrete(t) || u.lay.is_unsized(&crate::layout::LayoutCx::new(&u.prog), &u.tcx, t)
        || !u.tcx.is_freeze(&u.prog, env, t) || u.tcx.needs_drop(&u.prog, env, t) { return false; }
    let known = |x| static_operand(u, body, x);
    match ast.expr(e).kind() {
        ExprKind::Lit(_) => true,
        ExprKind::Path(_) => matches!(body.res.get(&e.0), Some(Res::Def(d)) if matches!(u.prog.def(*d).kind,
            DefKind::Const | DefKind::AssocConst | DefKind::Variant | DefKind::Struct | DefKind::Fn | DefKind::AssocFn | DefKind::ForeignFn)),
        ExprKind::Paren(x) | ExprKind::Repeat(x, _) | ExprKind::AddrOf(false, false, x) => known(x),
        ExprKind::Unary(UnOp::Neg | UnOp::Not, x) => !body.binops.contains_key(&e.0) && known(x),
        ExprKind::Array(xs) | ExprKind::Tuple(xs) => ast.list(xs).iter().copied().all(known),
        ExprKind::Call(f, args) => matches!(body.res.get(&f.0), Some(Res::Def(d)) if matches!(u.prog.def(*d).kind, DefKind::Variant | DefKind::Struct))
            && ast.list(args).iter().copied().all(known),
        ExprKind::Struct(row) => {
            let r = ast.row(row);
            r.base == OptExprId::NONE && !r.rest() && ast.list(r.fields()).iter().all(|f| known(f.expr))
        }
        _ => false,
    }
}

/// Before emitting RIR, identify direct literal promotions and concrete
/// constant dependencies. Only a requesting front can start an initializer.
pub(super) fn ahead_values_ready(u: &Unit, slot: u32, body: &std::sync::Arc<Body>) -> bool {
    use crate::ast::ExprKind;
    if !cold_start_front(&u.front) || u.aux || u.staging || u.interpreted_initializers_only() {
        want_body_consts(u, body);
        return true;
    }
    // A parent and its closures share their checked tables. Evaluate only
    // expressions belonging to this slot. An inline const has its own mode.
    let shared = !body.closures.is_empty() || !body.inline_const_types.as_slice().is_empty();
    let ast = &u.prog.files[body.file as usize].ast;
    let mut local = Vec::new();
    if shared {
        use crate::ast::{Ast, ExprId};
        use relax_types::ast_visit::{walk_expr, Visitor};
        struct Sites<'a>(&'a Ast, &'a mut Vec<ExprId>);
        impl<'a> Visitor<'a> for Sites<'a> {
            fn ast(&self) -> &'a Ast { self.0 }
            fn expr(&mut self, e: ExprId) {
                match self.0.expr(e).kind() {
                    ExprKind::Closure(_) | ExprKind::Async(..) => return,
                    ExprKind::ConstBlock(_) => { self.1.push(e); return; }
                    ExprKind::AddrOf(false, false, _) | ExprKind::MethodCall(..) | ExprKind::Path(_) => self.1.push(e),
                    _ => {}
                }
                walk_expr(self, e);
            }
        }
        let mut sites = Sites(ast, &mut local);
        match *u.fns[slot as usize].key() {
            FnKey::Closure(_, ce, _) if ce & crate::tcx::ASYNC_FN_BODY == 0 => {
                if let ExprKind::Closure(row) = ast.expr(ExprId(ce)).kind() { sites.expr(ast.row(row).body); }
            }
            FnKey::Inst(..) => if let Some(b) = body.body {
                // An async function builds a future. Its body runs when polled.
                if !body.closures.contains(&(crate::tcx::ASYNC_FN_BODY | b.0)) { sites.block(b); }
            },
            _ => {}
        }
    }
    let noted = want_notes();
    if !shared { want_body_consts(u, body); }
    let defer = || {
        AHEAD_VALUE_DEFERS.fetch_add(1, Ordering::Relaxed);
        false
    };
    let request = WANT_CONSTS.try_with(|w| w.get()).unwrap_or(false);
    let epoch = u.tcx.collect_epoch.load(Ordering::SeqCst);
    for i in 0..if shared { local.len() } else { body.expr_ty.len() } {
        let e = if shared { local[i] } else { body.expr_at(i) };
        if !body.has_expr(e) || !body.expr_typed.get(body.expr_ix(e)) { continue; }
        let ty = body.ty(e);
        let expr = ast.expr(e);
        let what = match expr.kind() {
            ExprKind::Path(_) if !request || shared => {
                let Some(Res::Def(d)) = body.res.get(&e.0).copied() else { continue };
                if !matches!(u.prog.def(d).kind, DefKind::Const | DefKind::AssocConst) { continue; }
                let tys = body.res_args.get(&e.0).map_or(&[][..], |&l| u.tcx.tys.list(l));
                use crate::types::TypeFlags;
                // As in want_missing_body_consts, only erase regions on paths
                // whose arguments need no substitution or normalization.
                if tys.iter().any(|&t| u.tcx.tys.flags(t).intersects(TypeFlags::HAS_PARAM | TypeFlags::HAS_ALIAS | TypeFlags::HAS_INFER)) {
                    continue;
                }
                let key = (d, tys.iter().map(|&t| u.tcx.tys.erase_regions(t)).collect());
                if !u.front.consts.contains_key(&key) {
                    if !request { return defer(); }
                    want(u, Wanted::Const(d, key.1), epoch);
                }
                continue;
            }
            ExprKind::ConstBlock(b) if ty == u.tcx.tys.usize_ && crate::ctfe::in_offset_of(&u.prog, body.file, ast.block(b).lo) => BodyConst::Block(b, ty),
            ExprKind::AddrOf(false, false, x) | ExprKind::MethodCall(x, _) => {
                if matches!(expr.kind(), ExprKind::MethodCall(..))
                    && !body.methods.get(&e.0).is_some_and(|m| m.autoref == 1 && m.derefs == 0) { continue; }
                if !body.has_expr(x) || !body.expr_typed.get(body.expr_ix(x)) { continue; }
                match ast.expr(x).kind() {
                    ExprKind::Lit(_) => {}
                    ExprKind::Array(xs) | ExprKind::Tuple(xs) if !ast.list(xs).is_empty()
                        && static_operand(u, body, x) => {}
                    ExprKind::Path(_) if matches!(body.res.get(&x.0), Some(Res::Def(d)) if matches!(u.prog.def(*d).kind, DefKind::Variant | DefKind::Struct)) => {}
                    _ => continue,
                }
                let env = crate::tcx::TypingEnv::fully_monomorphized(&u.prog);
                let t = u.tcx.normalize_erasing_regions(&u.prog, env, body.ty(x));
                if !u.tcx.tys.is_concrete(t) || u.layout_of(t).size == 0
                    || !u.tcx.is_freeze(&u.prog, env, t) || u.tcx.needs_drop(&u.prog, env, t) { continue; }
                BodyConst::Promoted(x, t)
            }
            _ => continue,
        };
        if !u.front.body_consts.contains_key(&what.key(u, slot)) {
            if !request { return defer(); }
            want(u, Wanted::Body(slot, what, BodyArc(body.clone())), epoch);
        }
    }
    want_notes() == noted || defer()
}

/// Thread CPU time for the counters that only `--verbose` and RELAX_AHEAD_TRACE print, else 0:
/// the clock is a system call, and a build would make several per function.
pub(super) fn diag_cpu_ns() -> u64 {
    if crate::run::VERBOSE.load(Ordering::Relaxed) || ahead_trace() { cpu_ns() } else { 0 }
}

/// The CPU time since `t0`, a `diag_cpu_ns` (0 when it was not taken).
pub(super) fn diag_cpu_since(t0: u64) -> u64 {
    if t0 == 0 { 0 } else { diag_cpu_ns().saturating_sub(t0) }
}

/// Lowers instance `d<args>`'s checked body off the unit (FRONT_RW read held) for slot `into`:
/// the instance's own slot `base`, or its unverified-mode twin (`plain`: lowered as the owner
/// lowers a twin, PLAIN_LOWER). None: it does not normalize, or the lowering needs the unit.
pub(super) fn lower_ahead_as(u: &Unit, into: u32, base: u32, d: DefId, args: &[TyId], epoch: u64, plain: Option<u32>, checked: Option<std::sync::Arc<Body>>) -> Result<LoweredAhead, u8> {
    let t0 = diag_cpu_ns();
    let _cost_lower = relax_codegen::fncost::phase(3);
    let _mem = crate::memstat::tag(crate::memstat::Tag::Lower);
    let _ = crate::program::take_missing();
    let fn_key = u.fns[base as usize].key();
    let patch = patch_epoch();
    let desktop = u.cache_target_only && u.session.options.check_target == crate::options::CheckTarget::Host;
    let reuse = checked.is_some() && (desktop || cold_start_front(&u.front));
    let mut deferred = None;
    // its panic is caught below and becomes a deferral (the locked build lowers the body again and
    // reports it): silent, as a build's, on whichever thread lowers ahead (a program thread about to
    // build the slot printed it)
    install_ice_hook();
    let scope = IceScope::enter();
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        LOWERING_AHEAD.with(|a| a.set(true));
        let _guard = LowerAheadGuard;
        let _plain = PlainLower::enter(plain.map(|t| (base, t)));
        // an instance that does not normalize is the locked build's to report
        let save = reuse && checked.as_ref().is_some_and(|b| *b.args != *args);
        let kept = u.front.desktop_parents.get().filter(|_| save).and_then(|p| p.get(&base))
            .filter(|(e, b)| *e == epoch && b.def == d && *b.args == *args);
        let body = match kept.map(|(_, b)| b).or(checked) {
            Some(b) if reuse && *b.args == *args => {
                if !args.is_empty() { SPEC_OUTCOMES[8].fetch_add(1, Ordering::Relaxed); }
                Some(b)
            }
            Some(b) if desktop && b.def == d => crate::typeck::try_codegen_from_checked(&u.prog, &u.tcx, d, b, args),
            _ => crate::typeck::try_codegen_body(&u.prog, &u.tcx, d, args),
        };
        let Some(body) = body else { return Err("body does not normalize".to_string()) };
        if !body.errors.is_empty() || !body.deferred_misses.is_empty() || !crate::program::missing_since(0).is_empty() {
            return Err("incomplete body for lowering".to_string());
        }
        // Publish the normalized parent before its first possible deferral.
        // A closure racing this lowering must agree on the very same Arc.
        let body = if !body.closure_sigs.is_empty() && plain.is_none() && u.front.desktop_parents.get().is_some() {
            u.front.share_parent(base, epoch, body).ok_or_else(|| "stale closure parent".to_string())?
        } else { body };
        if plain.is_some() && !lowers_ahead(u, d, &body) { return Err("not lowered ahead".to_string()) }
        if !ahead_values_ready(u, base, &body) {
            if save && *body.args == *args { deferred = Some(body); }
            return Ok(None);
        }
        LOWER_AHEAD_IDS.with(|a| a.borrow_mut().body = Some(body.clone()));
        let (mut func, closures, d3) = lower_checked_body(u, base, fn_key, &body)?;
        if !crate::coverage::on() { func.digest = Some(crate::gate::take(&func)); }
        crate::lower::rt_check_notes(u, into, &func);
        let (callees, consts, reads, tls) = LOWER_AHEAD_IDS.with(|a| { let mut a = a.borrow_mut(); (std::mem::take(&mut a.keys), std::mem::take(&mut a.consts), std::mem::take(&mut a.reads), std::mem::take(&mut a.tls)) });
        // a twin's closures are its base's (their bodies come with the base's own lowering)
        Ok::<_, String>(Some(LoweredAhead { patch, epoch, file: body.file, func, d3, body: (closures && plain.is_none()).then_some(body), callees, consts, reads, tls }))
    }));
    drop(scope);
    let missing = !crate::program::take_missing().is_empty();
    // A caller whose value is still being evaluated will use this very
    // instance again. Replace only the matching outstanding check.
    if let Some(body) = deferred.filter(|_| !missing && epoch == u.tcx.collect_epoch.load(Ordering::SeqCst)) {
        let f = &u.front;
        if f.desktop_parents.get().is_some() {
            if body.closure_sigs.is_empty() { let _ = f.share_parent(base, epoch, body); }
            SPEC_OUTCOMES[9].fetch_add(1, Ordering::Relaxed);
        } else {
            let key = (d, args.to_vec());
            let _claim = f.inprog.lock().unwrap_or_else(|e| e.into_inner());
            if !f.is_built(&key) && f.ahead.get(&check_key(d)).is_some_and(|(e, _)| e == epoch) {
                SPEC_OUTCOMES[9].fetch_add(1, Ordering::Relaxed);
                insert_ahead(f, key, epoch, body);
            }
        }
    }
    let ready = match r {
        Ok(Ok(Some(r))) if !missing => Ok(r),
        Ok(Ok(None)) => Err(AF_NEEDS_UNIT),
        Err(p) => {
            if p.is::<crate::preempt::NeedsUnit>() {
                owner::pure_note(owner::PURE_AHEAD_BAIL);
                Err(AF_NEEDS_UNIT)
            } else if is_off_owner_statics_panic(&*p) || crate::cache::is_off_owner_cache_panic(&*p) || is_shape_verify_panic(&*p) {
                std::panic::resume_unwind(p);
            } else {
                if ahead_trace() {
                    eprintln!("ahead-lower panic: {}", u.prog.def_path(d));
                }
                Err(AF_PANIC)
            }
        }
        Ok(Err(_)) if missing => Err(AF_MISSING),
        Ok(Err(_)) if plain.is_some() => Err(AF_REFUSED),
        Ok(Ok(_)) => Err(AF_MISSING),
        Ok(Err(e)) => {
            if tier1_trace() || ahead_trace() {
                eprintln!("ahead-lower error: {}: {}", u.prog.def_path(d), e.lines().next().unwrap_or(""));
            }
            Err(AF_LOWER_ERR)
        }
    };
    if ahead_trace() {
        eprintln!("ahead-lower {} {} us: {}", if ready.is_ok() { "ready" } else { "deferred" }, diag_cpu_since(t0) / 1000, u.prog.def_path(d));
    }
    AHEAD_STATS[7].fetch_add(diag_cpu_since(t0), Ordering::Relaxed);
    if ready.is_ok() { AHEAD_STATS[5].fetch_add(1, Ordering::Relaxed); }
    ready
}

/// Sets PLAIN_LOWER for one lowering and restores it after.
pub(super) struct PlainLower(pub(super) Option<(u32, u32)>);

impl PlainLower {
    pub(super) fn enter(p: Option<(u32, u32)>) -> PlainLower {
        PlainLower(PLAIN_LOWER.with(|c| c.replace(p)))
    }
}

impl Drop for PlainLower {
    fn drop(&mut self) {
        PLAIN_LOWER.with(|c| c.set(self.0));
    }
}

/// `prefront_slot` of an unverified-mode twin (SPEC-V): its base's body lowered here as the owner
/// lowers a twin; its build takes it (build_rir_lowered). False: lowering ahead refuses the body.
pub(super) fn prefront_twin(front: &FrontShared, twin: u32, base: u32) -> bool {
    if LOWERING_AHEAD.try_with(|a| a.get()).unwrap_or(true) {
        return prefront_fail(AF_NESTED);
    }
    // a closure's twin: the closure lowered from its parent's checked body, in twin mode
    if let Some(FnKey::Closure(..)) = front.slot_keys.get(&base) {
        return prefront_closure_as(front, twin, base, Some(twin));
    }
    let Some(FnKey::Inst(d, args)) = front.slot_keys.get(&base) else { return prefront_fail(AF_NOT_BODY) };
    // the base body's check takes its own front reads: none may be held around it (a preempted
    // check waits for the front writer to finish, and the writer waits for every read)
    {
        let _preemptible = crate::preempt::Preemptible::on();
        check_definition(front, d);
    }
    let r = front_read("lower_ahead");
    if !front.alive.load(Ordering::SeqCst) {
        return prefront_fail(AF_OTHER);
    }
    let u = r.unit_of(front);
    let claim = {
        let mut pending = front.lowered.lock().unwrap_or_else(|e| e.into_inner());
        if pending.contains_key(&twin) {
            return matches!(pending.get(&twin), Some(LoweredState::Ready(_))) || prefront_fail(AF_PENDING);
        }
        LowerClaim::start(front, twin, &mut pending)
    };
    let t0 = diag_cpu_ns();
    let ready = {
        let _preemptible = crate::preempt::Preemptible::on();
        lower_ahead_as(u, twin, base, d, &args, u.tcx.collect_epoch.load(Ordering::SeqCst), Some(twin), None)
    };
    prefront_count(t0);
    let why = ready.as_ref().err().copied().unwrap_or(AF_OK);
    let why = claim.finish(ready.ok(), why);
    why == AF_OK || prefront_fail(why)
}

/// (in a take that bails) slot `id`'s lowering, taken by this take, goes back to the lowered-ahead
/// table for the take's next round (its callees resolved, its constants checked already).
pub(super) fn give_back_lowered(u: &Unit, id: u32, func: relax_backend::rir::Func) {
    if !queue::takes_jobs() { return; }
    let epoch = u.tcx.collect_epoch.load(Ordering::SeqCst);
    // A plain twin uses its base's syntax and parent body.
    let source = match *u.fns[id as usize].key() { FnKey::Plain(base) => base, _ => id };
    let key = u.fns[source as usize].key();
    let body = match *key {
        FnKey::Closure(cfile, _, parent) => u.body_of(parent, cfile).cloned(),
        _ => None,
    };
    let d3 = u.fns[id as usize].is_d3_lowered(Ordering::Relaxed);
    let back = LoweredAhead { patch: patch_epoch(), epoch, file: u.key_file(key), func, body, d3, callees: Vec::new(), consts: Vec::new(), reads: Vec::new(), tls: Vec::new() };
    u.front.lowered.lock().unwrap_or_else(|e| e.into_inner()).insert(id, LoweredState::Ready(back));
    lowered_slot_end(id);
}

/// Portability of a TLS reference uses the owner's placement table. A front read pins the
/// immutable objects a body names (gate::Resolver::resolve_front), and no body naming a mutable
/// one is portable, whichever thread asks.
pub(super) fn front_inline_symbols(u: &Unit, d: &relax_backend::rir::BodyDigest) -> bool {
    use crate::syms::SymKind;
    d.syms.iter().all(|&s| u.syms.kind_ref(s)
        .is_some_and(|k| !matches!(k, SymKind::ThreadLocal(_) | SymKind::SbPlace(_) | SymKind::SbTls(_))))
}

/// The desktop walk has one immutable collection and never installs a
/// body. A worker can consume a simple source lowering under its front read:
/// the slot map publishes through fn_create and the verdict is shared.
/// Reads needing confirmation and intrinsics stay on the owner.
pub(super) fn take_desktop_lowered(u: &Unit, id: u32, inline: bool, gate: Option<&crate::cache::TargetGate>) -> Option<relax_backend::rir::Func> {
    let entry = &u.fns[id as usize];
    if !u.cache_target_only || !queue::takes_jobs() || entry.name().starts_with("core::arch::") { return None; }
    let parents = u.front.desktop_parents.get();
    let parent = match *entry.key() {
        FnKey::Inst(d, _) if !matches!(u.prog.name(d), "__relax_opaque_hash_into" | "__relax_opaque_fmt_into") => None,
        FnKey::Closure(file, expr, parent) if gate?.fresh_closure(u, file, expr) => Some(parents?.get(&parent)?),
        FnKey::Shim(_) | FnKey::Glue(..) => None,
        _ => return None,
    };
    let lowered = {
        let mut pending = u.front.lowered.lock().unwrap_or_else(|e| e.into_inner());
        let Some(LoweredState::Ready(l)) = pending.get(&id) else { return None };
        if !l.tls.is_empty() || l.func.plain_calls() { return None; }
        if let Some((epoch, body)) = &parent {
            if *epoch != l.epoch || l.body.as_ref().is_none_or(|b| !std::sync::Arc::ptr_eq(b, body)) { return None; }
        } else if l.body.is_some() && parents.is_none() { return None; }
        // Inline portability also inspects TLS placements. They require
        // the owner even when ready.
        if inline && l.func.digest.as_ref().is_none_or(|d| !front_inline_symbols(u, d)) { return None; }
        if l.consts.iter().any(|(d, ..)| matches!(u.prog.def(*d).kind, DefKind::Static | DefKind::ForeignStatic)) {
            return None;
        }
        let LoweredState::Ready(l) = pending.remove(&id)? else { unreachable!() };
        l
    };
    let caller = lowered.current_source(u, id).ok()?;
    // Only completed constant evaluations enter this collection's shared
    // table. The record of this body names them for a live edit.
    let mut lowered = lowered;
    for (d, args, value, read) in lowered.consts.drain(..) {
        let key = (d, args);
        if u.front.consts.get(&key) != Some(value) { return None; }
        if !read { continue; }
        note_const_reader(u, d, id);
        let (item, mut args) = u.const_item(d, key.1);
        args.iter_mut().for_each(|t| *t = u.tcx.tys.erase_regions(*t));
        note_const_value(u, item, &args, id);
    }
    note_const_reads(u, &lowered.reads, id);
    // Keep this instance's normalized body for its closures. All such
    // readers are in this wave and must agree on the parent and epoch.
    if parent.is_none() {
        if let Some(body) = lowered.body.take().filter(|b| b.closure_sigs.is_empty()) {
            let _ = u.front.share_parent(id, lowered.epoch, body);
        }
    }
    Some(finish_lowered(u, id, caller, lowered))
}

impl LoweredAhead {
    fn current_source(&self, u: &Unit, id: u32) -> Result<u32, &'static str> {
        if crate::boundary::on() { return Err("boundary"); }
        if self.patch != patch_epoch() { return Err("patch"); }
        if self.epoch != u.tcx.collect_epoch.load(Ordering::SeqCst) { return Err("epoch"); }
        // the file the slot's body is in now (a patch moves an edited file's definitions to its new
        // version; the slot's own `file` stays the one it was named in)
        let caller = match *u.fns[id as usize].key() { FnKey::Plain(base) => base, _ => id };
        if self.file != u.key_file(u.fns[caller as usize].key()) { return Err("file"); }
        if !self.d3 && u.disjoint_checks(id).is_some() { return Err("disjoint checks"); }
        Ok(caller)
    }
}

/// Unit lock held. Never wait for lowering: taking an unfinished reservation cancels its
/// publication, and this build uses the already checked body through the ordinary path.
pub(super) fn take_lowered_ahead(u: &mut Unit, id: u32) -> Option<relax_backend::rir::Func> {
    let timed = main_compile_log() && PREP_DEPTH.with(|d| d.get()) == 1;
    let t = timed.then(wall_ns);
    let r = take_lowered_ahead_in(u, id);
    if let Some(t) = t {
        let dt = wall_ns() - t;
        main_rec(|m| m.take[r.is_none() as usize] += dt);
    }
    r
}

pub(super) fn take_lowered_ahead_in(u: &mut Unit, id: u32) -> Option<relax_backend::rir::Func> {
    if !queue::takes_jobs() { return None; }
    // A verified body calls its actual slots. An explicit plain twin
    // remains unverified even when the checker is off.
    let accepts = |f: &relax_backend::rir::Func| !f.plain_calls()
        || matches!(u.fns[id as usize].key(), FnKey::Plain(_)) || !u.verdict_clean(id);
    let pending = {
        let mut pending = u.front.lowered.lock().unwrap_or_else(|e| e.into_inner());
        // A speculative take cannot lower a missing candidate itself. Do not
        // cancel the helper whose result the demand front may need next.
        if owner::bailing() && matches!(pending.get(&id), Some(LoweredState::Running(_)))
            && cold_start_front(&u.front) {
            return None;
        }
        pending.remove(&id)
    };
    let Some(lowered) = pending else {
        let copy = TakenBack::copy(u, id).filter(accepts);
        if copy.is_some() && ahead_trace() {
            eprintln!("ahead-lower taken again (a copy): {}", u.fns[id as usize].name());
        }
        return copy;
    };
    if matches!(lowered, LoweredState::Running(_)) { lowered_slot_end(id); }
    let LoweredState::Ready(mut lowered) = lowered else { return None };
    let name = if ahead_trace() && !FIRST_PRESENT.load(Ordering::Relaxed) { Some(u.fns[id as usize].name().to_string()) } else { None };
    let refuse = |why: &str| {
        if let Some(name) = &name {
            eprintln!("relax: lowering ahead of #{} {} not taken: {}", id, name, why);
        }
    };
    let caller = lowered.current_source(u, id).map_err(refuse).ok()?;
    if !accepts(&lowered.func) { refuse("verified calls"); return None; }
    // the constants it read, as the unit has them now (and this build noted as their reader, as
    // its own lowering would): a value that changed since (a patch) discards the lowering. A
    // constant the unit lost meanwhile is evaluated again here, as the build would have. A static
    // read ahead (FrontShared::consts) is the same when it is still initialized there; an extern
    // one (a link section's bound, a symbol) is a static too: it has no initializer to evaluate.
    for (d, args, a, read) in std::mem::take(&mut lowered.consts) {
        let same = if matches!(u.prog.def(d).kind, DefKind::Static | DefKind::ForeignStatic) {
            if let Some(r) = building_slot(u) { note_static_value(u, d, r); }
            u.static_ready(d, a)
        } else {
            let _unread = (!read).then(Unread::enter);
            u.const_addr(d, args) == Some(a)
        };
        if !same {
            refuse("constant changed");
            return None;
        }
    }
    if let Some(r) = building_slot(u) {
        note_const_reads(u, &lowered.reads, r);
        for (d, _) in &lowered.tls { note_static_value(u, *d, r); }
    }
    // the thread-local places it read, as the unit has them now (a reset since: the build lowers
    // its own)
    if lowered.tls.iter().any(|(d, p)| u.tls_places.get(d) != Some(p)) {
        refuse("thread-local place");
        return None;
    }
    // a closure lowered off the owner (prefront_closure): from the body its parent has now, and
    // the closure identity the disk cache's links agree with
    // (a parent whose body was gone: prefront_closure made it again for this epoch -- the epoch is
    // checked above -- and it is the parent's body from now on)
    if let FnKey::Closure(cfile, ce, parent) = *u.fns[caller as usize].key() {
        let Some(b) = lowered.body.take() else { refuse("closure without body"); return None };
        let same = match u.body_of(parent, cfile) {
            Some(p) => std::sync::Arc::ptr_eq(p, &b),
            None => b.file == cfile && (parent as usize) < u.fns.len(),
        };
        if !same || !crate::cache::closure_identity_ok(u, cfile, ce) {
            refuse(if same { "closure identity" } else { "closure parent body differs" });
            return None;
        }
        if u.body_of(parent, cfile).is_none() {
            u.put_body(parent, b);
        }
    }
    if let Some(body) = lowered.body.take() { u.put_body(id, body); }
    Some(finish_lowered(u, id, caller, lowered))
}

fn finish_lowered(u: &Unit, id: u32, caller: u32, mut lowered: LoweredAhead) -> relax_backend::rir::Func {
    AHEAD_STATS[6].fetch_add(1, Ordering::Relaxed);
    if let FnKey::Inst(d, args) = u.fns[id as usize].key() {
        if u.front.desktop_parents.get().is_none() {
            let key = (*d, args.clone());
            mark_built(u, &key);
            u.front.ahead.remove(&key);
        } else if args.is_empty() {
            // A non-generic has no other substitutions. Its closure
            // consumers already hold their own parent reference.
            u.front.ahead.remove(&check_key(*d));
        }
    }
    if !lowered.callees.is_empty() {
        let mut ids = Vec::with_capacity(lowered.callees.len());
        let resolved = |id: u32, ids: &[u32]| ids.get((u32::MAX - id) as usize).copied().unwrap_or(id);
        // (a twin's lowering notes its callees' twins under the base: note_twin_user)
        for mut key in lowered.callees {
            if let FnKey::Closure(_, _, parent) | FnKey::Sandbox(parent) | FnKey::Plain(parent) | FnKey::Ctfe(parent) = &mut key {
                *parent = resolved(*parent, &ids);
            }
            let twin = matches!(key, FnKey::Plain(_));
            let c = u.canonical_slot(key, SlotSource::Demand, &|_| None);
            // a twin the lowering named by a temporary reference: its user noted now
            if twin {
                note_twin_user(u, caller, c);
            }
            ids.push(c);
        }
        for blocki in 0..lowered.func.blocks.len() {
            let mut block = lowered.func.blocks.at_mut(blocki);
            for inst in &mut *block.insts_mut() {
                if let Some(c) = lowered.func.ops.fn_slot(inst) {
                    lowered.func.ops.set_fn_slot(inst, resolved(c, &ids));
                }
            }
        }
        for (callee, _) in lowered.func.aux_if().into_iter().flat_map(|a| &mut a.nounwind_inputs) {
            *callee = resolved(*callee, &ids);
        }
        if let Some(digest) = &mut lowered.func.digest {
            // The raw hash uses first-seen ordinals. Renaming preserves those ordinals
            // unless two distinct names resolve to the same slot.
            let digest = crate::zone_alloc::kept_with(|| std::sync::Arc::make_mut(digest));
            let mut seen = crate::fxhash::HashSet::default();
            for slot in &mut digest.slots {
                *slot = resolved(*slot, &ids);
                if !seen.insert(*slot) {
                    lowered.func.digest = None;
                    break;
                }
            }
        }
    }
    if ahead_trace() {
        eprintln!("ahead-lower taken: {}", u.fns[id as usize].name());
    }
    if main_compile_log() { slot_note(&SLOT_LOWERED, id, |e| if e.3 == 0 { e.3 = wall_ns() }); }
    u.fns[id as usize].set_d3_lowered(lowered.d3, Ordering::Relaxed);
    lowered.func
}

pub(super) type AheadKey = (DefId, Vec<TyId>);

/// No substitutions belong to a definition's identity check. An empty
/// argument list also names the only instance of a non-generic definition.
#[inline]
fn check_key(d: DefId) -> AheadKey { (d, Vec::new()) }

// An old deferred instance must not mask a stale definition on the retry.
// A concurrent publisher may already have replaced either one.
fn discard_stale(f: &FrontShared, key: &AheadKey, current: u64) {
    let claim = f.inprog.lock().unwrap_or_else(|e| e.into_inner());
    let remove = |k: &AheadKey| {
        if f.ahead.get(k).is_some_and(|(e, _)| e != current) { f.ahead.remove(k) } else { None }
    };
    let checked = remove(&check_key(key.0));
    let instance = if key.1.is_empty() { None } else { remove(key) };
    drop(claim);
    drop((checked, instance));
}

/// Readiness is a hint only. Overlapping fronts and sparse body-local IDs
/// may share a bit. The front's sharded table and collection epoch are
/// authoritative, and a missing entry takes the ordinary check path.
static AHEAD_READY: [AtomicU64; 4096] = [const { AtomicU64::new(0) }; 4096];

pub(super) fn reset_statics() {
    for word in &AHEAD_READY { word.store(0, Ordering::Relaxed); }
}

#[inline]
fn ready_bit(d: DefId) -> (&'static AtomicU64, u64) {
    (&AHEAD_READY[d.0 as usize / 64 % AHEAD_READY.len()], 1 << (d.0 % 64))
}

#[inline]
pub(super) fn ahead_ready(d: DefId) -> bool {
    let (word, bit) = ready_bit(d);
    word.load(Ordering::Acquire) & bit != 0
}

/// Under the claim lock. Exact substitutions are one-use handoffs. Only
/// an identity check can make the other instances of a definition ready.
fn insert_ahead(f: &FrontShared, key: AheadKey, epoch: u64, body: std::sync::Arc<Body>) {
    if f.ahead_enabled && FIRST_PRESENT.load(Ordering::Acquire) {
        crate::zone_alloc::kept_with(|| f.ahead_post.lock().unwrap_or_else(|e| e.into_inner()).push(key.clone()));
    }
    let identity = key.1.is_empty().then_some(key.0);
    f.ahead.insert(key, (epoch, body));
    if let Some(d) = identity {
        let (word, bit) = ready_bit(d);
        word.fetch_or(bit, Ordering::Release);
    }
}

pub(super) fn publish_ahead(f: &FrontShared, key: AheadKey, epoch: u64, body: std::sync::Arc<Body>) {
    if !queue::takes_jobs() { return; }
    let before = crate::memstat::live_total();
    let claim = f.inprog.lock().unwrap_or_else(|e| e.into_inner());
    if !f.is_built(&key) {
        insert_ahead(f, key, epoch, body);
    } else {
        // The build took over. Drop outside the claim lock, including large bodies.
        drop(claim);
        if FIRST_PRESENT.load(Ordering::Relaxed) { AHEAD_LATE.fetch_add(1, Ordering::Relaxed); }
        drop(body);
        DONE_BODY_BYTES.fetch_add(freed_since(before), Ordering::Relaxed);
    }
}

pub(super) fn ahead_on(options: &crate::options::Options) -> bool {
    options.tyck_ahead
}

// An unlinked walk can evict a callee before its own turn or revisit it
// from another caller. Let the next worker front it again on either path.
fn mark_built(u: &Unit, key: &AheadKey) {
    if !u.cache_target_only && !u.front.is_built(key) {
        u.front.built.insert(key.clone(), true);
    }
}

/// The checked-ahead body of an instance, if one waits (unit lock held).
pub(super) fn take_ahead(u: &Unit, d: DefId, args: &[TyId]) -> Result<std::sync::Arc<Body>, &'static str> {
    let (prog, f, tcx) = (&u.prog, &u.front, &u.tcx);
    if !queue::takes_jobs() || !ahead_on(&prog.session.options) {
        return Err("off");
    }
    let key = (d, args.to_vec());
    let claim = f.inprog.lock().unwrap_or_else(|e| e.into_inner());
    mark_built(u, &key);
    let checked = check_key(d);
    let result = f.ahead.remove(&key).or_else(|| if args.is_empty() { None } else { f.ahead.get(&checked) })
        .ok_or_else(|| if claim.contains(&checked) { "inprog" } else { "absent" });
    drop(claim);
    let (epoch, b) = result?;
    // checked before signatures were re-collected: check again
    let current = tcx.collect_epoch.load(Ordering::SeqCst);
    if epoch != current {
        discard_stale(f, &key, current);
        return Err("epoch");
    }
    AHEAD_STATS[1].fetch_add(1, Ordering::Relaxed);
    if ahead_trace() && FIRST_PRESENT.load(Ordering::Relaxed) {
        eprintln!("ahead-taken {}", prog.def_path(d));
    }
    if *b.args == *args { return Ok(b); }
    Ok(crate::typeck::codegen_body(prog, tcx, d, args))
}

/// CTFE's existing const-fn body can also supply code generation.
pub(super) fn ctfe_checked_body(u: &Unit, d: DefId, args: &[TyId]) -> Option<std::sync::Arc<Body>> {
    let cached = u.ctfe_fn_bodies.lock().unwrap_or_else(|e| e.into_inner()).get(&(d, args.to_vec())).cloned();
    let (epoch, b) = cached?;
    (epoch == u.tcx.collect_epoch.load(Ordering::SeqCst)).then_some(b)
}

/// An initializer outside the interpreter's subset still has a checked body for its JIT
/// fallback. Keep the check's original epoch: evaluation may have re-collected signatures.
pub(crate) fn ctfe_fallback_body(u: &Unit, epoch: Option<u64>, b: std::sync::Arc<Body>) {
    let Some(epoch) = epoch else { return };
    if ahead_on(&u.prog.session.options) && b.deferred_misses.is_empty() {
        publish_ahead(&u.front, (b.def, b.args.to_vec()), epoch, b);
    }
}

/// Type-checks slot `id`'s body ahead (no unit lock held). `up` only reaches the unit's
/// FrontShared (a field never written after the unit is set up).
pub unsafe fn typeck_ahead_slot(up: *mut Unit, id: u32) {
    if !queue::takes_jobs() || up.is_null() { return; }
    let _census_context = (&*up).exec_context(relax_codegen::exec_census::active() && crate::exec_profile::is_call(up as usize, id));

    let _cost = relax_codegen::fncost::Record::ensure(id, 0, "ahead");
    let session = unsafe { crate::jit::unit_session(up) };
    let options = &session.options;
    if !ahead_on(options) {
        return;
    }
    let f: std::sync::Arc<FrontShared> = (*std::ptr::addr_of!((*up).front)).clone();
    if cold_start_front(&f) && matches!(f.lowered.lock().unwrap_or_else(|e| e.into_inner()).get(&id), Some(LoweredState::Ready(_))) { return; }
    // an unverified-mode twin (SPEC-V) is built from its base slot's body: that body is checked
    let mut key = f.slot_keys.get(&id);
    for _ in 0..32 {
        let parent = match key {
            Some(FnKey::Plain(base)) => base,
            Some(FnKey::Closure(_, _, parent)) => parent,
            _ => break,
        };
        key = f.slot_keys.get(&parent);
    }
    if let Some(FnKey::Inst(d, args)) = key {
        let t0 = cpu_ns();
        let key = check_key(d);
        typeck_ahead(&f, d, args);
        // a helper is checking this very body: wait for its result rather than check it again
        // under the unit lock (not while holding that lock: a constant evaluation's call). Not
        // while helpers may run at the idle policy (queue::waits_on_helpers): the front checks it
        if !owner::is_owner() && queue::waits_on_helpers() && f.inprog.lock().unwrap_or_else(|e| e.into_inner()).contains(&key) {
            let _priority = queue::promote(up as usize, id, owner::waiter_class());
            let _budget = crate::pool::suspend();
            // (a wait for another thread: not a running job meanwhile, job_sleep's reason)
            let _idle = JobIdle::enter();
            let _w = AheadWait::begin(0);
            let w0 = wall_ns();
            let mut g = AHEAD_DONE.0.lock().unwrap_or_else(|e| e.into_inner());
            let _registration = AheadWaiter::register(&CHECK_WAITERS, d.0);
            while f.inprog.lock().unwrap_or_else(|e| e.into_inner()).contains(&key) && f.alive.load(Ordering::SeqCst) {
                g = AHEAD_DONE.1.wait_timeout(g, std::time::Duration::from_millis(5)).map(|x| x.0).unwrap_or_else(|e| e.into_inner().0);
            }
            drop(g);
            // RELAX_MAIN_COMPILE_LOG: a long wait, against the helper's check (its front read
            // waited behind a writer, or the check itself took that long)
            let w1 = wall_ns();
            if main_compile_log() && w1 - w0 >= 5_000_000 {
                let t = CHECK_TIMES.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|m| m.get(&key).copied());
                let ms = |ns: u64| ns as f64 / 1e6;
                let what = t.map_or("no check of it published".to_string(), |t| format!("its check claimed it {:.1} ms before the wait, waited {:.1} ms for the front read, ran {:.1} ms wall ({:.1} ms cpu) and published {:.1} ms after the wait began",
                    ms(w0.saturating_sub(t[0])), ms(t[1] - t[0]), ms(t[3] - t[1]), ms(t[2]), ms(t[3].saturating_sub(w0))));
                eprintln!("relax ahead: #{} waited {:.1} ms for a helper's check: {}", id, ms(w1 - w0), what);
            }
        }
        let w = IS_WORKER.try_with(|w| w.get()).unwrap_or(false);
        let mut t1 = cpu_ns();
        AHEAD_STATS[if w { 4 } else { 3 }].fetch_add(t1 - t0, Ordering::Relaxed);
        // the thread about to build the slot lowers it (off the owner: the owner's front then only
        // takes the RIR), also during the startup, when the helpers have not got to it yet
        if !owner::is_owner() && pipelined() {
            // (what it notes waits for the owner's drain between requests, which drains the
            // program unit's front: an auxiliary unit's builds note only in their own fronts'
            // rounds, prefront_slot)
            let aux = *std::ptr::addr_of!((*up).aux);
            let _want = (!aux && (!cold_start_front(&f) || !w)).then(WantConsts::on);
            let why = match f.slot_keys.get(&id) {
                Some(FnKey::Closure(..) | FnKey::Plain(_)) => {
                    PREFRONT_WHY.with(|w| w.set(AF_OTHER));
                    if prefront_slot_once(&f, id) { AF_OK } else { PREFRONT_WHY.with(|w| w.get()) }
                }
                _ => lower_ahead(&f, id, true),
            };
            if ahead_trace() && !FIRST_PRESENT.load(Ordering::Relaxed) {
                let site = NEEDS_UNIT_AT.try_with(|a| a.get()).ok().flatten().map_or(String::new(), |l| format!("{}:{}", l.file().rsplit('/').next().unwrap_or(""), l.line()));
                eprintln!("own-lower af{} #{} main={} at={} {}", why, id, MAIN_TID.load(Ordering::Relaxed) == me(), site, f.slot_keys.get(&id).map_or(0, |_| 1));
            }
            if MAIN_TID.load(Ordering::Relaxed) == me() {
                let t = t1;
                t1 = cpu_ns();
                MAIN_AHEAD_WAIT[2].fetch_add(t1 - t, Ordering::Relaxed);
                if !FIRST_PRESENT.load(Ordering::Relaxed) {
                    MAIN_LOWER_WHY[(why as usize).min(MAIN_LOWER_WHY.len() - 1)].fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        if MAIN_TID.load(Ordering::Relaxed) == me() {
            MAIN_AHEAD_WAIT[3].fetch_add(t1 - t0, Ordering::Relaxed);
        }
    }
}


pub(super) struct AheadWait(pub(super) u64, pub(super) usize);

impl AheadWait {
    pub(super) fn begin(at: usize) -> AheadWait {
        AheadWait(if MAIN_TID.load(Ordering::Relaxed) == me() { wall_ns().max(1) } else { 0 }, at)
    }
}

impl Drop for AheadWait {
    fn drop(&mut self) {
        if self.0 != 0 {
            MAIN_AHEAD_WAIT[self.1].fetch_add(1, Ordering::Relaxed);
            MAIN_AHEAD_WAIT[self.1 + 1].fetch_add(wall_ns() - self.0, Ordering::Relaxed);
        }
    }
}

// The last predicate check happens after registration, under the same map
// lock as the publisher's change. If that check still sees a running job,
// publication must see the registration. Collisions only cause extra wakes.
type Waiters = [AtomicU32; 64];
static CHECK_WAITERS: Waiters = [const { AtomicU32::new(0) }; 64];
static LOWER_WAITERS: Waiters = [const { AtomicU32::new(0) }; 64];
struct AheadWaiter(&'static AtomicU32);

impl AheadWaiter {
    fn register(waiters: &'static Waiters, index: u32) -> Self {
        let n = &waiters[index as usize % waiters.len()];
        n.fetch_add(1, Ordering::Relaxed);
        Self(n)
    }
}

impl Drop for AheadWaiter {
    fn drop(&mut self) { self.0.fetch_sub(1, Ordering::Relaxed); }
}

pub(super) fn lowered_slot_end(id: u32) {
    if LOWER_WAITERS[id as usize % LOWER_WAITERS.len()].load(Ordering::Relaxed) != 0 {
        lowered_end();
    }
}

pub(super) fn lowered_end() {
    let _g = LOWER_AHEAD_DONE.0.lock().unwrap_or_else(|e| e.into_inner());
    LOWER_AHEAD_DONE.1.notify_all();
}

struct CheckClaim<'a>(&'a FrontShared, DefId);

impl Drop for CheckClaim<'_> {
    fn drop(&mut self) {
        let (f, d) = (self.0, self.1);
        f.inprog.lock().unwrap_or_else(|e| e.into_inner()).remove(&check_key(d));
        if CHECK_WAITERS[d.0 as usize % CHECK_WAITERS.len()].load(Ordering::Relaxed) == 0 { return; }
        let _g = AHEAD_DONE.0.lock().unwrap_or_else(|e| e.into_inner());
        AHEAD_DONE.1.notify_all();
    }
}

/// A queued instance may already have been consumed by its build.
pub(super) fn typeck_ahead(f: &FrontShared, d: DefId, args: Vec<TyId>) {
    if !args.is_empty() && f.is_built(&(d, args)) { return; }
    if ahead_ready(d) && f.ahead.contains_key(&check_key(d)) { return; }
    check_definition(f, d);
}

/// Substitutions belong to lowering. A check and its claim name just the definition.
pub(super) fn check_definition(f: &FrontShared, d: DefId) {
    let key = check_key(d);
    let _census_context = relax_codegen::exec_census::Context::new(f.census_id, false);
    loop {
        {
            let mut claim = f.inprog.lock().unwrap_or_else(|e| e.into_inner());
            if f.is_built(&key) || f.ahead.contains_key(&key) || !claim.insert(check_key(d)) {
                return;
            }
        }
        let claim = CheckClaim(f, d);
        let tclaim = if main_compile_log() { wall_ns() } else { 0 };
        // the program and its types stay unchanged while the read guard is held
        let fr = front_read("typeck_ahead");
        let tread = if tclaim != 0 { wall_ns() } else { 0 };
        let tcpu = if tclaim != 0 { cpu_ns() } else { 0 };
        if !f.alive.load(Ordering::SeqCst) {
            return;
        }
        if f.is_built(&key) {
            return;
        }
        let (prog, tcx) = fr.of(f);
        if !matches!(prog.def(d).kind, DefKind::Fn | DefKind::AssocFn) {
            return;
        }
        let epoch = tcx.collect_epoch.load(Ordering::SeqCst);
        let _o = crate::clock::origin("ahead");
        let t_trace = if ahead_trace() && FIRST_PRESENT.load(Ordering::Relaxed) { cpu_ns() } else { 0 };
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _p = crate::preempt::Preemptible::on();
            crate::preempt::point();
            tcx.typeck(prog, d)
        }));
        if t_trace != 0 {
            eprintln!("ahead-checked {} {}", cpu_ns() - t_trace, prog.def_path(d));
        }
        if r.as_ref().is_err_and(|p| crate::preempt::is_preempted(&**p)) {
            drop(claim);
            if crate::preempt::is_stopped() { return; }
            drop(fr);
            // a writer waits: this check waits for it to finish and is done again -- unless this
            // thread holds another front read, which the writer waits for, or a pause of the
            // compile jobs (a fork, an allocator swap, a unit retired) waits for this one, while
            // the writer may wait for a thread the pause holds: then the check is given up (its
            // build checks the body itself), never waited for. (A test's fork waited for a job in
            // this retry, the job for a writer that never came, about 1 run in 8, 11-17.)
            if front_reads_held() > 0 || BG_PAUSE.load(Ordering::SeqCst) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
            continue;
        }
        if ahead_trace() {
            match &r {
                Err(p) => eprintln!("ahead-panic {} : {}", prog.def_path(d), p.downcast_ref::<&str>().map(|s| s.to_string()).or_else(|| p.downcast_ref::<String>().cloned()).unwrap_or_default()),
                Ok(b) if !b.errors.is_empty() => eprintln!("ahead-error {} : {}", prog.def_path(d), b.errors.join(" | ").chars().take(1500).collect::<String>()),
                _ => {}
            }
        }
        let b = match r {
            Ok(b) if b.errors.is_empty() && b.deferred_misses.is_empty() => b,
            _ => {
                AHEAD_STATS[2].fetch_add(1, Ordering::Relaxed);
                return;
            }
        };
        AHEAD_STATS[0].fetch_add(1, Ordering::Relaxed);
        if tclaim != 0 {
            let t = [tclaim, tread, cpu_ns() - tcpu, wall_ns()];
            CHECK_TIMES.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(Default::default).insert(check_key(d), t);
        }
        publish_ahead(f, key, epoch, b);
        return;
    }
}

// ---------------------------------------------------------------- borrowck lane: lazy hooks

/// The background borrow checker's view of a unit: its program and type context under the
/// front end's read lock (as the type checks ahead read them), the compile-quiet gate of
/// O3, and the background workers' priority.
pub(super) struct BorrowckFront(pub(super) std::sync::Arc<FrontShared>);

impl crate::borrowck::lazy::FrontSource for BorrowckFront {
    fn owner_verdict(&self, prog: &Program, def: DefId, epoch: u64) -> (Option<u128>, Option<crate::borrowck::lazy::StoredVerdict>) {
        let found = self.0.owner_verdicts.get(&epoch).map_or((None, None), |v| v.lookup(prog, def, epoch));
        trace_stored_verdict(prog, def, "owner", found.1.as_ref());
        found
    }
    /// Gandalf's hot ranks wait for the end of startup (first present, release_base) in a GUI
    /// app; a headless program (CLI, bench, test) has no first present, so they run from main()
    /// on, as startup_holds_tier1 and past_startup read it: a hot closure is verified before the
    /// O3 build of its caller snapshots it (a bench's 250 ms PGO window).
    fn started(&self) -> bool {
        STARTUP_PHASE.load(Ordering::Acquire) == 0
            || HEADLESS.load(Ordering::Acquire)
            || SPEC_STOP.load(Ordering::SeqCst)
    }
    fn identity(&self) -> usize {
        self.0.checker_id
    }
    fn with_front(&self, f: &mut dyn FnMut(&Program, &Tcx, &crate::tcx::EvalCx<'_>)) -> bool {
        let _job = compile_job();
        let r = front_read("gandalf");
        if !self.0.alive.load(Ordering::SeqCst) {
            return false;
        }
        let (prog, tcx) = r.of(&self.0);
        let cx_state = crate::tcx::EvalState::new();
        let cx = crate::tcx::EvalCx::new(prog, &tcx, crate::tcx::TypingEnv::fully_monomorphized(prog), &cx_state);
        f(prog, tcx, &cx);
        true
    }
    fn quiet_ns(&self) -> u64 {
        wall_ns().saturating_sub(COMPILE_LAST.load(Ordering::Relaxed))
    }
    fn alive(&self) -> bool {
        self.0.alive.load(Ordering::SeqCst)
    }
    fn lower_priority(&self) {
        makepad_cpu_budget::set_thread_class(makepad_cpu_budget::BACKGROUND);
    }
}

/// Lead decision 53.2: a run's coherence check (orphan rules, overlapping impls: E0116/E0117/
/// E0210/E0390, E0119, E0592) is not on its startup path. It runs once, in the background, after
/// the first present (as Gandalf's checks: after the startup phase, at worker priority, under
/// the front end's read lock, preempted by a live patch's writer and then run again); its errors
/// go to the diagnostics context and are reported with the run's other compile errors.
/// Selection never reads coherence verdicts, so nothing waits for it (`makepad check` checks it
/// synchronously, Tcx::check_coherence).
pub fn start_background_coherence(u: &Unit) {
    if std::env::var("RELAX_COHERENCE").is_ok_and(|v| v == "0") { return; }
    let front = u.front.clone();
    let up = u.self_ptr.0 as usize;
    { let _k = crate::zone_alloc::kept();
    let _ = crate::run_threads::spawn("run-coherence", move || { let _z = crate::zone_alloc::compiler_thread();
        let _mem = crate::memstat::tag(crate::memstat::Tag::Borrowck);
        makepad_cpu_budget::set_thread_class(makepad_cpu_budget::BACKGROUND);
        while (STARTUP_PHASE.load(Ordering::Acquire) != 0 || !(past_startup() || FIRST_TEST_PASS.load(Ordering::Acquire)))
            && !SPEC_STOP.load(Ordering::SeqCst) {
            if !crate::run_threads::sleep(std::time::Duration::from_millis(20)) { return; }
        }
        if SPEC_STOP.load(Ordering::SeqCst) || crate::preempt::is_stopped() || crate::run_threads::ending() || !front.alive.load(Ordering::SeqCst) {
            return;
        }
        // A validated warm start whose cache holds this program's clean verdict (the same crate
        // texts, cfg, Relax build and impl files) does not check again: the check type-checks and
        // collects the signatures of the whole impl set, 300+ ms and tens of MB for nothing it can
        // find. Without errors and warnings this run, the verdict is stored for the next one. The
        // key (10+ ms over every impl's file) is taken here, after the first present, on the owner:
        // a live edit since the start names other texts, so its run checks and stores nothing.
        let (key, clean) = crate::owner::call(crate::owner::Class::Publish, || {
            if !front.alive.load(Ordering::SeqCst) || crate::reload::program_edits() != 0 {
                return (None, false);
            }
            let u = unsafe { &*(up as *const Unit) };
            let key = u.cache.as_ref().and_then(|c| c.coherence_key(&u.prog));
            let clean = key.zip(u.cache.as_ref()).is_some_and(|(k, c)| {
                u.front.linked_start.load(Ordering::Relaxed)
                    && matches!(c.borrowck_stored(k), Some(crate::borrowck::lazy::StoredVerdict::Clean))
            });
            (key, clean)
        });
        if !front.alive.load(Ordering::SeqCst) { return; }
        if clean {
            if front.session.options.verbose { eprintln!("relax coherence: clean verdict from the cache"); }
            return;
        }
        let mut orphan_done = false;
        let emitted = crate::infer::diagnostics::DiagCtxt::thread_emitted();
        let mut loads_seen = DEFERRED_LOADS.load(Ordering::Relaxed);
        loop {
            if SPEC_STOP.load(Ordering::SeqCst) || crate::preempt::is_stopped() || crate::run_threads::ending() { return; }
            let r = {
                let _job = compile_job();
                let r = front_read("coherence");
                if !front.alive.load(Ordering::SeqCst) { return; }
                let (prog, tcx) = r.of(&front);
                let t0 = std::time::Instant::now();
                let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let _p = crate::preempt::Preemptible::on();
                    crate::preempt::point();
                    tcx.report_coherence(prog, &mut orphan_done);
                }));
                if r.is_ok() && front.session.options.verbose { eprintln!("relax coherence: checked in {:.1} ms (background)", t0.elapsed().as_secs_f64() * 1e3); }
                r
            };
            match r {
                Ok(()) => {
                    if let Some(k) = key {
                        // no live edit's versions in the tables it read (a refused or undone
                        // one's too): the key names the text this run started with
                        if crate::infer::diagnostics::DiagCtxt::thread_emitted() == emitted && crate::reload::program_edits() == 0 {
                            crate::borrowck::lazy::push_verdict_key(k, crate::borrowck::lazy::StoredVerdict::Clean);
                        }
                    }
                    return;
                }
                Err(p) if crate::preempt::is_preempted(&*p) => std::thread::sleep(std::time::Duration::from_millis(50)),
                // a constant it asked for needs a module the file selection skipped, which the
                // owner does not load while this check holds its read (load_deferred): loaded now
                // that the read has ended, and the check runs again. Each round takes a module
                // off the skipped list; one after which none came off would only repeat itself:
                // the check ends unfinished, says so, and stores no verdict (the next run checks)
                Err(p) if p.is::<crate::preempt::NeedsLoad>() => {
                    let wanted = unsafe { load_wanted(up as *mut Unit) };
                    let loads = DEFERRED_LOADS.load(Ordering::Relaxed);
                    if loads == loads_seen {
                        let what = if wanted.is_empty() { "no module was named".to_string() } else { format!("wanted: {}", wanted.join(", ")) };
                        eprintln!("relax coherence: could not finish, the impls are not checked: a constant they need is in a skipped module that did not load ({what})");
                        return;
                    }
                    loads_seen = loads;
                }
                Err(p) => {
                    let m = p.downcast_ref::<String>().cloned().or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string())).unwrap_or_default();
                    eprintln!("relax coherence: checker failure (Relax bug, please report): {}", m);
                    return;
                }
            }
        }
    });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jit::tests::unit_of;

    #[test]
    fn temporary_callee_gets_one_permanent_address() {
        isolated_test!(temporary_callee_gets_one_permanent_address);
        crate::borrowck::lazy::disable_gandalf();
        // This fixture's crate is its own core. Keep the target outside the
        // eagerly materialized inline candidates to exercise a temporary key.
        let (mut u, _) = crate::jit::tests::unit_of_opt("entry_ahead", "#![no_std] pub fn target() {}", &[], false, &["+basenoinl_all"]);
        queue::stop_workers(std::time::Duration::from_secs(1));
        let d = (0..u.prog.defs.len() as u32).map(DefId).find(|&d| u.prog.name(d) == "target").unwrap();
        let key = FnKey::Inst(d, Vec::new());
        PIPELINE.store(true, Ordering::Release);
        CODE_CACHE_EMPTY.store(true, Ordering::Release);
        STARTUP_PHASE.store(1, Ordering::Release);
        SPEC_UNIT.store(&mut *u, Ordering::Release);
        let addr = {
            let _read = front_read("lower_ahead");
            LOWERING_AHEAD.with(|a| a.set(true));
            let _guard = LowerAheadGuard;
            let temp = u.fn_id(key.clone());
            assert_eq!(temp, u32::MAX);
            // A caller which interns the input slot alongside the address must
            // never pair a temporary id with a real thunk.
            let old = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| u.entry(temp))).unwrap_err();
            assert!(old.is::<crate::preempt::NeedsUnit>());
            let addr = u.entry(u.addressable_slot(temp));
            assert_eq!(u.fn_id(key.clone()), temp, "keep one identity inside the lowering");
            assert_eq!(u.entry(u.addressable_slot(temp)), addr);
            addr
        };
        owner::call(owner::Class::Program, || {
            let slot = u.fn_id(key);
            assert_eq!(u.thunk_slot(addr), Some(slot));
            assert_eq!(u.entry(slot), addr);
            assert!(u.fns[slot as usize].is_entry_ref(Ordering::Acquire));
        });
        queue::retain(|_| false);
        SPEC_UNIT.store(std::ptr::null_mut(), Ordering::Release);
    }

    #[test]
    fn startup_vtable_uses_permanent_method_slots() {
        isolated_test!(startup_vtable_uses_permanent_method_slots);
        crate::borrowck::lazy::disable_gandalf();
        // The coercion uses the language items for Unsize and CoerceUnsized.
        std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
        let path = std::env::temp_dir().join(format!("relax-vtable-ahead-{}.rs", std::process::id()));
        std::fs::write(&path, r#"
            pub trait T { fn read(&self) -> u32; }
            pub struct S(pub u32);
            impl T for S { fn read(&self) -> u32 { self.0 } }
            pub fn cast(s: &S) -> &dyn T { s }
        "#).unwrap();
        let session = std::sync::Arc::new(crate::Session::default());
        let (prog, core, krate) = crate::load_with_std(&session, path.to_str().unwrap(), "vtable_ahead", false).unwrap();
        std::fs::remove_file(path).unwrap();
        let d = (0..prog.defs.len() as u32).map(DefId).find(|&d| prog.def(d).krate == krate && prog.name(d) == "cast").unwrap();
        let mut tcx = Tcx::new();
        tcx.collect(&prog);
        assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
        let mut u = Unit::new(prog, tcx, core);
        queue::stop_workers(std::time::Duration::from_secs(1));
        let id = owner::call(owner::Class::Program, || u.fn_id(FnKey::Inst(d, Vec::new())));
        PIPELINE.store(true, Ordering::Release);
        CODE_CACHE_EMPTY.store(true, Ordering::Release);
        STARTUP_PHASE.store(1, Ordering::Release);
        SPEC_UNIT.store(&mut *u, Ordering::Release);
        let _want = WantConsts::on();
        let checked = u.tcx.typeck(&u.prog, d);
        assert!(checked.errors.is_empty(), "{:?}", checked.errors);
        assert!(prefront_slot_once(&u.front, id), "vtable required an owner retry: {} {:?}",
            PREFRONT_WHY.with(|w| w.get()), NEEDS_UNIT_AT.with(|a| a.get()));
        let func = owner::call(owner::Class::Program, || take_lowered_ahead(&mut u, id)).unwrap();
        let mut thunks = Vec::new();
        for inst in func.blocks.iter().flat_map(|b| b.insts) {
            if let relax_backend::rir::Inst::Addr(_, sym) = inst {
                if let Some(crate::syms::SymKind::Data(d)) = u.syms.kind(sym.id) {
                    crate::syms::obj_thunks_seen(&u, vec![d], &mut thunks, true, &mut Default::default());
                }
            }
        }
        assert!(!thunks.is_empty());
        assert!(thunks.iter().all(|&s| (s as usize) < u.fns.len() && u.thunk_slot(u.entry(s)) == Some(s)));
        assert!(thunks.iter().any(|&s| matches!(u.fns[s as usize].key(), FnKey::Inst(d, _) if u.prog.name(*d) == "read")));
        queue::retain(|_| false);
        SPEC_UNIT.store(std::ptr::null_mut(), Ordering::Release);
    }

    #[test]
    fn verified_slot_cannot_take_a_plain_call_lowering() {
        isolated_test!(verified_slot_cannot_take_a_plain_call_lowering);
        crate::borrowck::lazy::disable_gandalf();
        let (mut u, ids) = unit_of("plain_verdict", "#![no_std] pub fn caller() { child() } fn child() {}", &["caller"], false);
        let id = ids[0];
        assert!(prefront_slot(&u.front, id));
        {
            let mut lowered = u.front.lowered.lock().unwrap();
            let Some(LoweredState::Ready(l)) = lowered.get_mut(&id) else { panic!("no lowering") };
            l.func.set_plain_calls(true);
        }
        owner::call(owner::Class::Program, || {
            assert!(u.verdict_clean(id));
            assert!(take_lowered_ahead(&mut u, id).is_none());
        });
    }

    #[test]
    fn cancelled_lowerings_cannot_replace_the_next_claim() {
        isolated_test!(cancelled_lowerings_cannot_replace_the_next_claim);
        crate::borrowck::lazy::disable_gandalf();
        let (mut u, ids) = unit_of("lower_claim", "#![no_std] pub fn body() -> u32 { 4 }", &["body"], false);
        queue::stop_workers(std::time::Duration::from_secs(1));
        let id = ids[0];
        let f = u.front.clone();
        let start = || LowerClaim::start(&f, id, &mut f.lowered.lock().unwrap());
        let lost = start();
        assert!(owner::call(owner::Class::Program, || take_lowered_ahead(&mut u, id)).is_none());
        let current = start();
        assert_eq!(lost.finish(None, AF_OTHER), AF_PENDING);
        assert!(matches!(f.lowered.lock().unwrap().get(&id), Some(LoweredState::Running(t)) if *t == current.ticket));
        let unwind = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _claim = current;
            std::panic::resume_unwind(Box::new(crate::preempt::NeedsUnit));
        }));
        assert!(unwind.is_err());
        assert!(!f.lowered.lock().unwrap().contains_key(&id));
        assert!(prefront_slot_once(&f, id));
        owner::call(owner::Class::Program, || {
            let func = take_lowered_ahead(&mut u, id).unwrap();
            let older = start();
            give_back_lowered(&u, id, func);
            drop(older);
            assert!(matches!(f.lowered.lock().unwrap().get(&id), Some(LoweredState::Ready(_))));
            bump_patch_epoch();
            assert!(take_lowered_ahead(&mut u, id).is_none());
        });
    }

    #[test]
    fn an_auxiliary_unit_keeps_its_wanted_values_and_builds_to_itself() {
        isolated_test!(an_auxiliary_unit_keeps_its_wanted_values_and_builds_to_itself);
        crate::borrowck::lazy::disable_gandalf();
        let (mut program, _) = unit_of("aux_program", "#![no_std]\npub fn small() -> u32 { 1 }\n", &["small"], false);
        queue::stop_workers(std::time::Duration::from_secs(1));
        let main = &mut *program as *mut Unit;
        // SAFETY: this isolated test owns both units throughout.
        unsafe { UNIT = main; }
        // a child recorded beside the running program: more defs than the program has, so its
        // ids mean nothing there (an evaluation in the program's tables would index past them)
        let filler: String = (0..64).map(|i| format!("pub const F{i}: u32 = {i};\n")).collect();
        let source = format!("#![no_std]\n{filler}const ACTIVE: u32 = 23;\npub fn reads() -> u32 {{ ACTIVE }}\n");
        let mut session = crate::Session::default();
        session.options.ctfe = crate::options::Ctfe::Off;
        let (prog, tcx, defs) = crate::jit::tests::program_of("aux_child", &source, &["reads"], session);
        let active = (0..prog.defs.len() as u32).map(DefId).find(|&d| prog.name(d) == "ACTIVE").unwrap();
        assert!(active.0 as usize >= program.prog.defs.len());
        let tier1 = !TIER1_ENABLED.load(Ordering::Relaxed);
        TIER1_ENABLED.store(tier1, Ordering::Relaxed);
        let mut child = Unit::new_aux(prog, tcx, 0);
        assert!(child.aux && child.tier1.is_none() && child.wasm_export_id == 0);
        assert_eq!(TIER1_ENABLED.load(Ordering::Relaxed), tier1, "an auxiliary unit set the program's tiering");
        assert!(std::ptr::eq(LAST_FRONT.lock().unwrap().as_ptr(), std::sync::Arc::as_ptr(&program.front)));
        let up = &mut *child as *mut Unit;
        let reads = owner::call(owner::Class::Program, || child.fn_id(FnKey::Inst(defs[0], Vec::new())));
        PIPELINE.store(true, Ordering::Release);
        CODE_CACHE_EMPTY.store(true, Ordering::Release);
        STARTUP_PHASE.store(1, Ordering::Release);
        SPEC_UNIT.store(up, Ordering::Release);
        {
            let _want = WantConsts::on();
            assert!(!prefront_slot_once(&child.front, reads));
        }
        assert_eq!(PREFRONT_WHY.with(|w| w.get()), AF_NEEDS_UNIT);
        let pending = |u: &Unit| u.front.consts_wanted.lock().unwrap().len();
        assert_eq!((pending(&child), pending(&program)), (1, 0));
        // the owner's drain between requests is the program's: the child's value stays its own
        owner::call(owner::Class::Program, const_drain);
        assert_eq!(pending(&child), 1);
        owner::call(owner::Class::Program, || const_drain_front(&child.front));
        assert_eq!(pending(&child), 0);
        assert!(child.front.consts.contains_key(&(active, vec![])));
        assert!(!program.front.consts.contains_key(&(active, vec![])));
        assert!(prefront_slot_once(&child.front, reads));
        // a build a panic left open closes in its own unit, never the current one
        owner::call(owner::Class::Program, || unsafe {
            let frame = frame_enter(std::ptr::null());
            begin_build(up, reads).unwrap();
            frame_leave(frame);
            assert!(!child.fns[reads as usize].is_building());
        });
        queue::retain(|_| false);
        SPEC_UNIT.store(std::ptr::null_mut(), Ordering::Release);
        // SAFETY: all work belonging to these isolated units has ended.
        unsafe { UNIT = std::ptr::null_mut(); }
    }

    #[test]
    fn startup_literal_borrow_requests_the_value_before_lowering() {
        isolated_test!(startup_literal_borrow_requests_the_value_before_lowering);
        crate::borrowck::lazy::disable_gandalf();
        let (mut u, ids) = unit_of("literal_ahead", r#"#![no_std]
            pub fn borrow() -> &'static u32 { &12345u32 }
            pub fn array() -> &'static [u32; 2] { &[1u32, 2u32] }
            const UNREQUESTED: u32 = 2345;
            pub fn uses_const() -> u32 { UNREQUESTED }
            const ACTIVE: u32 = 23;
            pub fn nested() -> u32 {
                let _unused = || UNREQUESTED;
                ACTIVE
            }
            #[lang = "drop"] pub trait Drop { fn drop(&mut self); }
            struct D(u32);
            impl Drop for D { fn drop(&mut self) {} }
            pub fn temporary() { let _x = &(&D(1u32),); }
            pub fn inline() -> &'static u32 { const { &12345u32 } }
            pub async fn future() -> &'static u32 { &456u32 }
            pub fn outer() -> &'static u32 {
                let _unused = || &321u32;
                &456u32
            }
        "#, &["borrow", "array", "uses_const", "temporary", "inline", "outer", "nested", "future"], false);
        queue::stop_workers(std::time::Duration::from_secs(1));
        let up = &mut *u as *mut Unit;
        // SAFETY: this isolated test owns the only unit throughout the drain.
        unsafe { UNIT = up; }
        PIPELINE.store(true, Ordering::Release);
        CODE_CACHE_EMPTY.store(true, Ordering::Release);
        STARTUP_PHASE.store(1, Ordering::Release);
        SPEC_UNIT.store(up, Ordering::Release);
        let &[borrow, array, uses_const, temporary, inline, outer, nested, future] = ids.as_slice() else { unreachable!() };
        let before = want_notes();
        assert!(!prefront_slot_once(&u.front, uses_const));
        assert_eq!(PREFRONT_WHY.with(|w| w.get()), AF_NEEDS_UNIT);
        assert_eq!(want_notes(), before, "a helper must not start an unrequested initializer");
        let _want = WantConsts::on();
        for id in [temporary, inline, future] {
            let FnKey::Inst(def, _) = *u.fns[id as usize].key() else { unreachable!() };
            let body = crate::typeck::codegen_body(&u.prog, &u.tcx, def, &[]);
            assert!(body.errors.is_empty(), "{:?}", body.errors);
            assert!(ahead_values_ready(&u, id, &body));
            assert_eq!(want_notes(), before, "a temporary, inline const or async body must not be evaluated ahead");
        }
        assert!(!prefront_slot_once(&u.front, nested));
        assert_eq!(PREFRONT_WHY.with(|w| w.get()), AF_NEEDS_UNIT);
        assert_eq!(want_notes(), before.wrapping_add(1));
        owner::call(owner::Class::Program, || const_drain());
        let evaluated = |name| {
            let d = (0..u.prog.defs.len() as u32).map(DefId).find(|&d| u.prog.name(d) == name).unwrap();
            u.front.consts.contains_key(&(d, vec![]))
        };
        assert!(evaluated("ACTIVE"));
        assert!(!evaluated("UNREQUESTED"));
        assert!(prefront_slot_once(&u.front, nested));
        for id in [borrow, array, outer] {
            let n = want_notes();
            NEEDS_UNIT_AT.with(|a| a.set(None));
            assert!(!prefront_slot_once(&u.front, id));
            assert_eq!(PREFRONT_WHY.with(|w| w.get()), AF_NEEDS_UNIT);
            assert!(NEEDS_UNIT_AT.with(|a| a.get()).is_none(), "must not unwind a completed lowering");
            assert_eq!(want_notes(), n.wrapping_add(1));
            owner::call(owner::Class::Program, || const_drain());
            assert!(prefront_slot_once(&u.front, id));
            let func = owner::call(owner::Class::Program, || take_lowered_ahead(&mut u, id)).unwrap();
            assert!(func.blocks.iter().flat_map(|b| b.insts).any(|i| {
                matches!(i, relax_backend::rir::Inst::Addr(_, s) if u.syms.addr(*s) != 0)
            }));
        }
        queue::retain(|_| false);
        SPEC_UNIT.store(std::ptr::null_mut(), Ordering::Release);
        // SAFETY: all work belonging to this isolated unit has ended.
        unsafe { UNIT = std::ptr::null_mut(); }
    }

    #[test]
    fn a_slot_reads_the_same_consts_whoever_evaluated_or_lowered_them_first() {
        isolated_test!(a_slot_reads_the_same_consts_whoever_evaluated_or_lowered_them_first);
        crate::borrowck::lazy::disable_gandalf();
        // each kind: lowered on the owner before and after a lowering ahead of the same body
        let source = ["own", "ahead", "late"].map(|by| format!(r#"
            pub fn borrow_{by}() -> &'static ([u32; 1],) {{ &(MID,) }}
            pub fn block_{by}() -> V {{ const {{ V([MID[0], MID[0], MID[0], MID[0]]) }} }}
            pub fn held_{by}() -> &'static [u32; 1] {{ &HELD }}
            pub fn dead_{by}() -> u32 {{ if false {{ let _never = &(MID,); }} OTHER }}
            pub fn parent_{by}() {{ let _own = OTHER; let _f = || MID; }}
        "#)).concat();
        let source = format!("#![no_std]\n#![feature(repr_simd)]\n#[repr(simd)] pub struct V([u32; 4]);\nconst BASE: u32 = 5; const MID: [u32; 1] = [BASE]; const OTHER: u32 = 9; static HELD: [u32; 1] = MID;\n{source}");
        let kinds = ["borrow", "block", "held", "dead", "parent"];
        let names: Vec<String> = ["own", "ahead", "late"].iter().flat_map(|by| kinds.map(|k| format!("{k}_{by}"))).collect();
        let (mut u, ids) = crate::jit::tests::unit_of_session("same_reads", &source, &names.iter().map(|n| n.as_str()).collect::<Vec<_>>(), crate::Session::default());
        queue::stop_workers(std::time::Duration::from_secs(1));
        let up = &mut *u as *mut Unit;
        // SAFETY: this isolated test owns the only unit throughout.
        unsafe { UNIT = up; }
        PIPELINE.store(true, Ordering::Release);
        CODE_CACHE_EMPTY.store(true, Ordering::Release);
        STARTUP_PHASE.store(1, Ordering::Release);
        SPEC_UNIT.store(up, Ordering::Release);
        let _want = WantConsts::on();
        let own = |id: u32| owner::call(owner::Class::Program, || unsafe {
            let _reads = SourceReads::enter(up, id);
            source_rir(up, id).unwrap();
        });
        let ahead = |id: u32| {
            // SAFETY: the owner runs only while this thread waits for it.
            let front = unsafe { &(*up).front };
            let done = (0..8).any(|_| prefront_slot_once(front, id) || { owner::call(owner::Class::Program, const_drain); false });
            assert!(done, "{:?}", PREFRONT_WHY.with(|w| w.get()));
            owner::call(owner::Class::Program, || {
                let _reads = SourceReads::enter(up, id);
                assert!(take_lowered_ahead(unsafe { &mut *up }, id).is_some());
            });
        };
        let reads = |id: u32| {
            let u = unsafe { &*up };
            let mut n: Vec<String> = u.const_readers.lock().unwrap().of_slot(id).iter().map(|&d| u.prog.name(d).to_string()).collect();
            n.sort_unstable();
            n
        };
        let n = kinds.len();
        for (i, &id) in ids.iter().enumerate() {
            let lower: &dyn Fn(u32) = if i / n == 1 { &ahead } else { &own };
            lower(id);
            let (def, file) = match u.fns[id as usize].key() { FnKey::Inst(d, _) => (*d, u.prog.def(*d).file), _ => unreachable!() };
            if kinds[i % n] == "parent" {
                assert_eq!(reads(id), ["OTHER"], "{}", names[i]);
                let ce = crate::program::closure_exprs(&u.prog, def)[0];
                let closure = owner::call(owner::Class::Program, || unsafe { (&mut *up).fn_id(FnKey::Closure(file, ce, id)) });
                lower(closure);
                assert_eq!(reads(closure), ["BASE", "MID"], "the closure of {}", names[i]);
                continue;
            }
            let want: &[&str] = if kinds[i % n] == "dead" { &["OTHER"] } else { &["BASE", "MID"] };
            assert_eq!(reads(id), want, "{}", names[i]);
            // its unverified twin uses the values evaluated for the base slot
            let twin = owner::call(owner::Class::Program, || unsafe { (&mut *up).fn_id(FnKey::Plain(id)) });
            lower(twin);
            assert_eq!(reads(twin), want, "the twin of {}", names[i]);
        }
        // (the promoted tuples and the inline const blocks were values, not code)
        let u = unsafe { &*up };
        let values = u.front.body_consts.snapshot();
        for (i, &id) in ids.iter().enumerate().filter(|(i, _)| i % n < 2) {
            assert!(values.iter().any(|(k, v)| k.1 == id && k.3 == (i % n == 1) && v.addr != 0), "{} has no evaluated value", names[i]);
        }
        queue::retain(|_| false);
        SPEC_UNIT.store(std::ptr::null_mut(), Ordering::Release);
        // SAFETY: all work belonging to this isolated unit has ended.
        unsafe { UNIT = std::ptr::null_mut(); }
    }

    /// A slot's reads do not depend on what was evaluated before it was lowered: an array length,
    /// a cycle of statics entered at either end, a static whose first evaluation was put off.
    #[test]
    fn const_reads_do_not_depend_on_the_order_of_evaluation() {
        isolated_test!(const_reads_do_not_depend_on_the_order_of_evaluation);
        crate::borrowck::lazy::disable_gandalf();
        let source = ["a", "b"].map(|by| format!(r#"
            const LEN_{by}: usize = 4; const X_{by}: u32 = 1; const Y_{by}: u32 = 2;
            pub fn user_{by}() -> &'static [u8; LEN_{by}] {{ &[0; LEN_{by}] }}
            pub fn other_{by}() -> [u8; LEN_{by}] {{ [0; LEN_{by}] }}
            static ONE_{by}: Link = Link(&TWO_{by}, X_{by}); static TWO_{by}: Link = Link(&ONE_{by}, Y_{by});
            pub fn one_{by}() -> &'static Link {{ &ONE_{by} }}
            pub fn two_{by}() -> &'static Link {{ &TWO_{by} }}
        "#)).concat();
        let source = format!("#![no_std]\npub struct Link(&'static Link, u32);\nconst LATE: u32 = 3; static HELD: [u32; 1] = [LATE]; pub fn held() -> &'static [u32; 1] {{ &HELD }}\n{source}");
        // the same fns in two orders
        let order = ["user_a", "other_a", "one_a", "two_a", "other_b", "user_b", "two_b", "one_b", "held"];
        let (mut u, ids) = crate::jit::tests::unit_of_session("order_reads", &source, &order, crate::Session::default());
        queue::stop_workers(std::time::Duration::from_secs(1));
        let up = &mut *u as *mut Unit;
        let lower = |id: u32| owner::call(owner::Class::Program, || {
            let _reads = SourceReads::enter(up, id);
            // SAFETY: the owner of this isolated test's only unit.
            unsafe { source_rir(up, id) }.unwrap();
        });
        let reads = |id: u32| {
            // SAFETY: as above; the owner is idle.
            let u = unsafe { &*up };
            let mut n: Vec<String> = u.const_readers.lock().unwrap().of_slot(id).iter().map(|&d| u.prog.name(d).trim_end_matches("_a").trim_end_matches("_b").to_string()).collect();
            n.sort_unstable();
            n
        };
        for &id in &ids[..8] { lower(id); }
        for (a, b) in [(0, 5), (1, 4), (2, 7), (3, 6)] { assert_eq!(reads(ids[a]), reads(ids[b]), "{} and {}", order[a], order[b]); }
        for i in [2, 3, 6, 7] { assert_eq!(reads(ids[i]), ["X", "Y"], "{}: every const of the cycle", order[i]); }
        // as a first evaluation leaves it when a module it needs is not loaded yet
        owner::call(owner::Class::Program, || {
            // SAFETY: as above.
            let u = unsafe { &mut *up };
            let d = (0..u.prog.defs.len() as u32).map(DefId).find(|&d| u.prog.name(d) == "HELD").unwrap();
            assert_ne!(u.static_addr(d), 0);
            u.const_certs.remove(&(d, Vec::new()));
            *u.const_readers.lock().unwrap() = Default::default();
            DEFERRED_STATICS.lock().unwrap().insert((up as usize, d.0));
        });
        lower(ids[8]);
        assert_eq!(reads(ids[8]), ["LATE"], "a static evaluated again");
        // another request served inside an evaluation is none of its reads
        let cert = CertGuard::reads();
        let frame = frame_enter(std::ptr::null());
        CertGuard::begin(FnKey::Plain(0)).finish();
        cert_note_body(|| FnKey::Plain(1));
        cert_note_code();
        frame_leave(frame);
        let cert = cert.finish();
        assert!(cert.keys.is_empty() && cert.complete, "{cert:?}");
    }

    #[test]
    fn desktop_instances_share_only_the_identity_check() {
        isolated_test!(desktop_instances_share_only_the_identity_check);
        crate::borrowck::lazy::disable_gandalf();
        let (mut u, _) = unit_of("shared_check", r#"#![no_std]
            pub fn generic<T>(x: T) -> T { let _ = || 7; x }
        "#, &[], false);
        queue::stop_workers(std::time::Duration::from_secs(1));
        u.cache_target_only = true;
        let f = &u.front;
        let parents = f.desktop_parents.get_or_init(Default::default);
        let d = (0..u.prog.defs.len() as u32).map(DefId).find(|&d| u.prog.name(d) == "generic").unwrap();
        let ce = crate::program::closure_exprs(&u.prog, d)[0];
        let before = AHEAD_STATS[0].load(Ordering::Relaxed);
        // Simulate a ready bit left by another front with the same DefId.
        let (word, bit) = ready_bit(d);
        word.fetch_or(bit, Ordering::Release);
        let ids = [u.tcx.tys.u32_, u.tcx.tys.u64_].map(|ty| {
            let id = u.fn_id(FnKey::Inst(d, vec![ty]));
            assert!(prefront_slot_once(f, id));
            let (_, body) = parents.get(&id).expect("the parent precedes its take");
            assert_eq!(body.args.as_ref(), &[ty]);
            let closure = u.fn_id(FnKey::Closure(body.file, ce, id));
            assert!(prefront_slot_once(f, closure));
            let lowered = f.lowered.lock().unwrap();
            let Some(LoweredState::Ready(l)) = lowered.get(&closure) else { unreachable!() };
            assert!(std::sync::Arc::ptr_eq(&body, l.body.as_ref().unwrap()));
            id
        });
        assert_eq!(f.ahead.len(), 1);
        assert_eq!(AHEAD_STATS[0].load(Ordering::Relaxed), before + 1);
        {
            // In this isolated process count only the calling thread. A
            // repeat through the real front must borrow the argument list.
            thread_local! { static ALLOCS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }
            struct Tracking;
            impl Drop for Tracking {
                fn drop(&mut self) { crate::memstat::set_tracker(None); }
            }
            let _tracking = Tracking;
            crate::memstat::set_tracker(Some((|_, _| _ = ALLOCS.try_with(|n| n.set(n.get() + 1)), |_| {})));
            let start = ALLOCS.get();
            drop(std::hint::black_box(vec![u.tcx.tys.u32_]));
            assert_eq!(ALLOCS.get(), start + 1);
            for id in ids { assert!(prefront_slot_once(f, id)); }
            assert_eq!(ALLOCS.get(), start + 1);
        }
        f.lowered.lock().unwrap().clear();
        let next = u.tcx.collect_epoch.fetch_add(1, Ordering::SeqCst) + 1;
        for id in ids {
            assert!(prefront_slot_once(f, id));
            assert_eq!(parents.get(&id).unwrap().0, next);
        }
        assert_eq!(AHEAD_STATS[0].load(Ordering::Relaxed), before + 2);
        assert_eq!(f.ahead.get(&check_key(d)).unwrap().0, next);
        f.retire_memos();
        assert_eq!(f.ahead.len(), 0);
        assert!(!ahead_ready(d));
    }

    #[test]
    fn deferred_instances_keep_their_own_arguments_until_recollection() {
        isolated_test!(deferred_instances_keep_their_own_arguments_until_recollection);
        crate::borrowck::lazy::disable_gandalf();
        let (mut u, _) = unit_of("deferred_instances", r#"#![no_std]
            pub fn generic<T>(_x: &T) -> &'static [u32; 2] { &[1u32, 2u32] }
        "#, &[], false);
        queue::stop_workers(std::time::Duration::from_secs(1));
        let d = (0..u.prog.defs.len() as u32).map(DefId).find(|&d| u.prog.name(d) == "generic").unwrap();
        PIPELINE.store(true, Ordering::Release);
        CODE_CACHE_EMPTY.store(true, Ordering::Release);
        STARTUP_PHASE.store(1, Ordering::Release);
        SPEC_UNIT.store(&mut *u, Ordering::Release);
        let instances = [u.tcx.tys.u32_, u.tcx.tys.u64_].map(|ty| {
            let id = u.fn_id(FnKey::Inst(d, vec![ty]));
            let _want = WantConsts(WANT_CONSTS.with(|w| w.replace(false)));
            let n = want_notes();
            assert!(!prefront_slot_once(&u.front, id));
            assert_eq!(PREFRONT_WHY.with(|w| w.get()), AF_NEEDS_UNIT);
            assert_eq!(n, want_notes(), "a front that wants no values must not start an initializer");
            (ty, id)
        });
        for (ty, _) in instances {
            let (_, body) = u.front.ahead.get(&(d, vec![ty])).unwrap();
            assert_eq!(body.args.as_ref(), &[ty]);
        }
        u.tcx.collect_epoch.fetch_add(1, Ordering::SeqCst);
        for (ty, id) in instances {
            assert_eq!(lower_ahead(&u.front, id, true), AF_STALE);
            assert!(!u.front.ahead.contains_key(&(d, vec![ty])));
        }
        queue::retain(|_| false);
        SPEC_UNIT.store(std::ptr::null_mut(), Ordering::Release);
    }

    #[test]
    fn plain_closure_rechecks_its_parent_and_keeps_the_base_checks() {
        isolated_test!(plain_closure_rechecks_its_parent_and_keeps_the_base_checks);
        crate::borrowck::lazy::disable_gandalf();
        let (mut u, ids) = unit_of("plain_closure", "#![no_std] pub fn body() { let _ = || 7; }", &["body"], false);
        let parent = ids[0];
        let FnKey::Inst(def, _) = *u.fns[parent as usize].key() else { unreachable!() };
        let file = u.prog.def(def).file;
        let ce = crate::program::closure_exprs(&u.prog, def)[0];
        let closure = u.fn_id(FnKey::Closure(file, ce, parent));
        let twin = u.fn_id(FnKey::Plain(closure));
        u.fns[closure as usize].set_d3_lowered(true, Ordering::Relaxed);
        assert!(prefront_slot_once(&u.front, twin));
        let other = {
            let g = u.front.lowered.lock().unwrap();
            let Some(LoweredState::Ready(l)) = g.get(&twin) else { unreachable!() };
            std::sync::Arc::new((**l.body.as_ref().unwrap()).clone())
        };
        owner::call(owner::Class::Program, || {
            u.put_body(parent, other);
            assert!(take_lowered_ahead(&mut u, twin).is_none());
        });
        assert!(prefront_slot_once(&u.front, twin));
        owner::call(owner::Class::Program, || {
            assert!(take_lowered_ahead(&mut u, twin).is_some());
            assert!(u.fns[closure as usize].is_d3_lowered(Ordering::Relaxed));
        });
    }

    #[test]
    fn typeck_ahead_slot_checks_closure_parent_off_owner() {
        isolated_test!(typeck_ahead_slot_checks_closure_parent_off_owner);
        crate::borrowck::lazy::disable_gandalf();
        let (mut u, ids) = unit_of("closure_ahead", "#![no_std] pub fn body() { let _ = || || 7; }", &["body"], false);
        let FnKey::Inst(def, _) = *u.fns[ids[0] as usize].key() else { unreachable!() };
        let file = u.prog.def(def).file;
        let exprs = crate::program::closure_exprs(&u.prog, def);
        let closure = u.fn_id(FnKey::Closure(file, exprs[0], ids[0]));
        let nested = u.fn_id(FnKey::Closure(file, exprs[1], closure));
        let twin = u.fn_id(FnKey::Plain(nested));
        u.front.linked_start.store(true, Ordering::Relaxed);
        assert!(!owner::is_owner());
        for id in [closure, nested, twin] {
            u.front.unbuild(&(def, Vec::new()));
            u.front.ahead.remove(&(def, Vec::new()));
            unsafe { typeck_ahead_slot(&mut *u, id); }
            assert!(take_ahead(&u, def, &[]).is_ok(), "parent body missing for slot {id}");
        }
    }

    #[test]
    fn borrowck_front_started_releases_when_headless() {
        isolated_test!(borrowck_front_started_releases_when_headless);
        use crate::borrowck::lazy::FrontSource;
        crate::borrowck::lazy::disable_gandalf();
        let (u, _) = unit_of("started_headless", "#![no_std] pub fn f() {}", &["f"], false);
        let front = BorrowckFront(u.front.clone());
        let (phase, headless) = (STARTUP_PHASE.load(Ordering::Acquire), HEADLESS.load(Ordering::Acquire));
        STARTUP_PHASE.store(1, Ordering::Release);
        HEADLESS.store(false, Ordering::Release);
        assert!(!BorrowckFront::started(&front), "a GUI app's startup holds Gandalf's hot ranks");
        HEADLESS.store(true, Ordering::Release);
        assert!(BorrowckFront::started(&front), "a headless program releases them at main(), startup phase still 1");
        STARTUP_PHASE.store(phase, Ordering::Release);
        HEADLESS.store(headless, Ordering::Release);
    }
}
