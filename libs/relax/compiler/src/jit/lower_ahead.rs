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
    /// A build took instance `key`'s checked body (the helpers check and lower it no more).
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
        let lowered = std::mem::take(&mut *self.lowered.lock().unwrap_or_else(|e| e.into_inner()));
        lowered_end();
        let post = std::mem::take(&mut *self.ahead_post.lock().unwrap_or_else(|e| e.into_inner()));
        drop((lowered, post));
    }

    pub(super) fn is_built(&self, key: &AheadKey) -> bool {
        self.built.get(key).unwrap_or(false)
    }

    pub(super) fn mark_built(&self, key: &AheadKey) {
        // (MemoMap::insert prepends: the newest value of a key wins)
        if !self.is_built(key) {
            self.built.insert(key.clone(), true);
        }
    }

    /// The build's RIR and checked body were released since (settle): a background build that
    /// needs them again fronts the instance off the owner (rule I-PURE), as it would a new one.
    /// Owner only, with the slot compiled and no build open.
    pub(super) fn unbuild(&self, key: &AheadKey) {
        if self.is_built(key) {
            self.built.insert(key.clone(), false);
        }
    }

    /// Memory report for the shared slot index and pending ahead-work queue.
    pub fn mem_lines(&self) -> Vec<(String, u64)> {
        let (sn, sb) = self.slot_keys.mem_stats(|_, _| 0);
        let queued = queue::counts()[0];
        vec![(format!("front: slot keys ({})", sn), sb as u64),
             (format!("front: queued slots ({})", queued), (queued * std::mem::size_of::<u32>()) as u64)]
    }
}

pub(super) fn set_shared_front(u: &mut Unit, core_crate: u32) {
    let options = &u.prog.session.clone().options;
    *LAST_FRONT.lock().unwrap_or_else(|e| e.into_inner()) = Some(u.front.clone());
    let tier1 = u.tier1.is_some();
    let up = u as *mut Unit;
    let f = &u.front;
    f.unit.store(up, Ordering::SeqCst);
    f.ptrs.set(&u.prog, &u.tcx);
    f.core_crate.store(core_crate, Ordering::SeqCst);
    f.src_toks.store(inline_src_toks(options, tier1).max(inline_src_toks(options, !tier1)), Ordering::SeqCst);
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

/// One ahead job while its front remains live: checks and lowers a queued slot's body, or checks a
/// callee the startup's look-ahead found (look_ahead); either looks below the body it checked.
pub(super) fn run_ahead(f: std::sync::Arc<FrontShared>, work: AheadWork) {
    // (past the startup of a program that never presents -- a test, a bench, a CLI tool -- what
    // the startup queued is not checked: its threads' lazy compiles check their own bodies)
    if !f.alive.load(Ordering::Acquire) || !ahead_phase() { return; }
    // A linked start checks missing bodies on demand, without speculative helpers.
    if f.linked_start.load(Ordering::Relaxed) && crate::reload::edited_crates().is_empty() { return; }
    let direct_only = matches!(work, AheadWork::Look(..) | AheadWork::Body(_, false));
    let (d, args, slot, normal, look) = match work {
        AheadWork::Slot(id) => match f.slot_keys.get(&id) {
            Some(FnKey::Inst(d, args)) => (d, args, Some(id), false, LOOK_LEVELS),
            _ => return,
        },
        AheadWork::Body((d, args), normal) => (d, args, None, normal, 0),
        // the startup is over, or a build or a check ahead took it meanwhile (its slot was made)
        AheadWork::Look(key, _) if !startup_phase() || f.is_built(&key) || f.ahead.contains_key(&key) => return,
        AheadWork::Look((d, args), levels) => (d, args, None, false, levels),
    };
    let _job = compile_job();
    let _census_context = relax_codegen::exec_census::Context::new(f.census_id, false);
    let _cost = slot.map(|id| relax_codegen::fncost::Record::new(id, 0, "ahead"));
    let t0 = cpu_ns();
    let bodies = typeck_ahead(&f, d, args.clone(), u32::from(!direct_only), true, normal);
    AHEAD_STATS[4].fetch_add(cpu_ns() - t0, Ordering::Relaxed);
    queue::ahead_found(&f, bodies);
    if let Some(id) = slot {
        lower_ahead(&f, id, false);
    }
    look_ahead(&f, d, &args, if queue::counts()[0] >= ahead_cap() { 0 } else { look });
}

pub(super) enum LoweredState {
    Running,
    Failed,
    Ready(LoweredAhead),
}

pub(super) struct LoweredAhead {
    pub(super) epoch: u64,
    pub(super) file: u32,
    pub(super) func: relax_backend::rir::Func,
    /// Closures share their owner's body, installed only by the locked build.
    pub(super) body: Option<std::sync::Arc<Body>>,
    /// New callees in the order normal lowering would discover them. Helpers do not create
    /// their slots: doing that early changes check's traversal and inline preparation order.
    pub(super) callees: Vec<FnKey>,
    /// the constants it read from FrontShared::consts, with their values (checked at the take)
    pub(super) consts: Vec<(DefId, Vec<TyId>, u64)>,
    /// the thread-local places it read from FrontShared::tls (checked at the take)
    pub(super) tls: Vec<(DefId, TlsPlace)>,
}

#[derive(Default)]
pub(super) struct AheadFnIds {
    pub(super) keys: Vec<FnKey>,
    pub(super) ids: HashMap<FnKey, u32>,
    /// constants read from FrontShared::consts (LoweredAhead::consts)
    pub(super) consts: Vec<(DefId, Vec<TyId>, u64)>,
    /// thread-local places read from FrontShared::tls (LoweredAhead::tls)
    pub(super) tls: Vec<(DefId, TlsPlace)>,
    /// the checked body being lowered (want_body_const hands it to the owner)
    pub(super) body: Option<std::sync::Arc<Body>>,
    /// a value of the body's the owner evaluates (want_body_const): the lowering is thrown away
    pub(super) wanted: bool,
}

pub(super) struct LowerAheadGuard;

impl Drop for LowerAheadGuard {
    fn drop(&mut self) {
        LOWERING_AHEAD.with(|a| a.set(false));
        LOWER_AHEAD_IDS.with(|a| *a.borrow_mut() = AheadFnIds::default());
    }
}

/// Temporary function references, descending from u32::MAX, exist only in a helper's raw
/// RIR. The locked front resolves them in discovery order before any optimiser sees it.
pub(super) fn lower_ahead_fn_id(u: &Unit, key: &FnKey) -> Option<u32> {
    if !LOWERING_AHEAD.try_with(|a| a.get()).unwrap_or(false) { return None; }
    // A real slot can be published during this lowering. Keep using its first temporary
    // identity so repeated calls and per-callee metadata stay identical to locked lowering.
    if let Some(id) = LOWER_AHEAD_IDS.with(|a| a.borrow().ids.get(key).copied()) { return Some(id); }
    if let Some(id) = u.fn_map.get(key) { return Some(id); }
    // Constructor and coroutine-poll keys can become a different kind of slot in fn_id.
    // Leave those rewrites (and their track_caller identity) on the ordinary path.
    if let FnKey::Inst(d, args) = key {
        if !matches!(u.prog.def(*d).kind, DefKind::Fn | DefKind::AssocFn)
            || args.first().is_some_and(|t| u.tcx.is_coroutine(*t))
        { lower_ahead_needs_unit(); }
    }
    Some(LOWER_AHEAD_IDS.with(|a| {
        let mut a = a.borrow_mut();
        if let Some(&id) = a.ids.get(key) { return id; }
        let id = u32::MAX - a.keys.len() as u32;
        a.keys.push(key.clone());
        a.ids.insert(key.clone(), id);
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
    // not inside another lowering ahead (a compile its constant evaluation reached): this one's
    // guard would end the outer one's temporary callee identities under it
    if LOWERING_AHEAD.try_with(|a| a.get()).unwrap_or(true) { return AF_NESTED; }
    loop {
        let r = front_read("lower_ahead");
        if !f.alive.load(Ordering::SeqCst) || !own && !ahead_phase() { return AF_OTHER; }
        let Some(FnKey::Inst(d, args)) = f.slot_keys.get(&id) else { return AF_NOT_BODY; };
        let key = (d, args);
        if f.is_built(&key) { return AF_BUILT; }
        let Some((epoch, body)) = f.ahead.get(&key) else { return AF_UNCHECKED; };
        let u = r.unit_of(f);
        let fn_key = FnKey::Inst(d, key.1.clone());
        // checked before the declarations were collected again (Tcx::collect_epoch: a crate a
        // cold demand load added, a module, an edit): no build takes that body (take_ahead checks
        // again), and the check ahead skips a key the map holds, so it leaves the map here and
        // the slot's next front checks it again (prefront_slot_once)
        if epoch != u.tcx.collect_epoch.load(Ordering::SeqCst) {
            let gone = {
                let _claim = f.inprog.lock().unwrap_or_else(|e| e.into_inner());
                if f.ahead.get(&key).is_some_and(|(e, _)| e == epoch) { f.ahead.remove(&key) } else { None }
            };
            drop(gone);
            return AF_STALE;
        }
        // fn_map publishes after the slot's fields (including a decoded image identity).
        // The ahead queue can contain the id before fn_id/name_slot finishes publishing it.
        if u.fn_map.get(&fn_key) != Some(id) { return AF_STALE; }
        if !lowers_ahead(u, d, &body) { return AF_REFUSED; }
        {
            let mut pending = f.lowered.lock().unwrap_or_else(|e| e.into_inner());
            if f.is_built(&key) { return AF_BUILT; }
            match pending.get(&id) {
                Some(LoweredState::Ready(_)) => return AF_OK,
                // (not while helpers may run at the idle policy: the front lowers it)
                Some(LoweredState::Running) if own && !owner::is_owner() && queue::waits_on_helpers() => {
                    // the writer may need the front: hold neither lock while the helper finishes
                    drop(pending);
                    drop(r);
                    let _priority = queue::promote(f.unit.load(Ordering::Acquire) as usize, id, owner::waiter_class());
                    let _idle = JobIdle::enter();
                    let _budget = crate::pool::suspend();
                    let _w = AheadWait::begin(4);
                    let mut g = LOWER_AHEAD_DONE.0.lock().unwrap_or_else(|e| e.into_inner());
                    while matches!(f.lowered.lock().unwrap_or_else(|e| e.into_inner()).get(&id), Some(LoweredState::Running)) && f.alive.load(Ordering::SeqCst) {
                        g = LOWER_AHEAD_DONE.1.wait_timeout(g, std::time::Duration::from_millis(5)).map(|x| x.0).unwrap_or_else(|e| e.into_inner().0);
                    }
                    continue;
                }
                Some(_) => return AF_PENDING,
                None => {}
            }
            if own {
                // note every missing free constant before doing any lowering, outside the map lock
                drop(pending);
                if want_missing_body_consts(u, &body) { return AF_NEEDS_UNIT; }
                pending = f.lowered.lock().unwrap_or_else(|e| e.into_inner());
                if f.is_built(&key) { return AF_BUILT; }
                if pending.contains_key(&id) { continue; }
            }
            pending.insert(id, LoweredState::Running);
        }
        let r = lower_ahead_as(u, id, id, d, &key.1, epoch, None);
        let why = r.as_ref().err().copied().unwrap_or(AF_OK);
        // the callees a baseline build inlines (Relax core's tiniest bodies, base_inline_wanted): their
        // slots are made now, so the helpers check and lower them ahead (slot_ahead) like any slot.
        // Made later, by the take of this body's build, they were lowered on the owner inside that
        // build's front (20k bodies, 1 s of a large app's owner fronts on a cold start before the present)
        // (makepad run's lazy compiles only: startup, and a program thread's own builds after it; not
        // a check's walk, whose order follows slot creation, nor a tier-up worker's speculative front)
        let small: Vec<FnKey> = match &r {
            Ok(l) if pipelined() && (startup_phase() || ahead_foreground()) && !baseline_skip_inline(&f.session.options) => l.callees.iter().filter(|k| matches!(k, FnKey::Inst(cd, _) if base_inline_source(u, *cd, &f.session.options) && u.fn_map.get(*k).is_none())).cloned().collect(),
            _ => Vec::new(),
        };
        {
            let mut pending = f.lowered.lock().unwrap_or_else(|e| e.into_inner());
            if f.is_built(&key) || transient_ahead_fail(why) {
                pending.remove(&id);
            } else if let Some(slot) = pending.get_mut(&id) {
                *slot = r.ok().map_or(LoweredState::Failed, LoweredState::Ready);
            }
        }
        lowered_end();
        if main_compile_log() {
            if let Some(LoweredState::Ready(l)) = f.lowered.lock().unwrap_or_else(|e| e.into_inner()).get(&id) {
                let n = relax_codegen::opt::inst_count(&l.func) as u32;
                slot_note(&SLOT_LOWERED, id, |e| if e.0 == 0 { *e = (wall_ns(), if own { 2 } else { 1 }, n, 0) });
            }
        }
        for k in small {
            u.fn_id(k);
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

/// Every static checked body `body` names is initialized (FrontShared::consts). In a background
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
            if u.prog.def(*d).kind == DefKind::Static && u.front.consts.get(&(*d, Vec::new())).is_none() {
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

/// Lowers instance `d<args>`'s checked body off the unit (FRONT_RW read held) for slot `into`:
/// the instance's own slot `base`, or its unverified-mode twin (`plain`: lowered as the owner
/// lowers a twin, PLAIN_LOWER). None: it does not normalize, or the lowering needs the unit.
pub(super) fn lower_ahead_as(u: &Unit, into: u32, base: u32, d: DefId, args: &[TyId], epoch: u64, plain: Option<u32>) -> Result<LoweredAhead, u8> {
    let t0 = cpu_ns();
    let _cost_lower = relax_codegen::fncost::phase(3);
    let _mem = crate::memstat::tag(crate::memstat::Tag::Lower);
    let _ = crate::program::take_missing();
    let fn_key = FnKey::Inst(d, args.to_vec());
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
        let Some(body) = crate::typeck::try_codegen_body(&u.prog, &u.tcx, d, args) else { return Err("body does not normalize".to_string()) };
        if plain.is_some() && !lowers_ahead(u, d, &body) { return Err("not lowered ahead".to_string()) }
        LOWER_AHEAD_IDS.with(|a| a.borrow_mut().body = Some(body.clone()));
        let (mut func, closures) = lower_checked_body(u, base, &fn_key, &body)?;
        if !crate::coverage::on() { func.digest = Some(crate::gate::take(&func)); }
        crate::lower::rt_check_notes(u, into, &func);
        let (callees, consts, tls) = LOWER_AHEAD_IDS.with(|a| { let mut a = a.borrow_mut(); (std::mem::take(&mut a.keys), std::mem::take(&mut a.consts), std::mem::take(&mut a.tls)) });
        // a twin's closures are its base's (their bodies come with the base's own lowering)
        Ok::<_, String>(LoweredAhead { epoch, file: if plain.is_some() { u.fns[into as usize].file } else { body.file }, func, body: (closures && plain.is_none()).then_some(body), callees, consts, tls })
    }));
    drop(scope);
    let missing = !crate::program::take_missing().is_empty();
    let ready = match r {
        Ok(Ok(r)) if !missing => Ok(r),
        Err(p) => {
            if p.is::<crate::preempt::NeedsUnit>() {
                owner::pure_note(owner::PURE_AHEAD_BAIL);
                Err(AF_NEEDS_UNIT)
            } else if is_off_owner_statics_panic(&*p) || crate::cache::is_off_owner_cache_panic(&*p) {
                std::panic::resume_unwind(p);
            } else {
                if ahead_trace() {
                    eprintln!("ahead-lower panic: {}", u.prog.def_path(d));
                }
                Err(AF_PANIC)
            }
        }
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
        eprintln!("ahead-lower {} {} us: {}", if ready.is_ok() { "ready" } else { "deferred" }, (cpu_ns() - t0) / 1000, u.prog.def_path(d));
    }
    AHEAD_STATS[7].fetch_add(cpu_ns() - t0, Ordering::Relaxed);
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
        typeck_ahead(front, d, args.clone(), 0, false, false);
    }
    let r = front_read("lower_ahead");
    if !front.alive.load(Ordering::SeqCst) {
        return prefront_fail(AF_OTHER);
    }
    let u = r.unit_of(front);
    {
        let mut pending = front.lowered.lock().unwrap_or_else(|e| e.into_inner());
        if pending.contains_key(&twin) {
            return matches!(pending.get(&twin), Some(LoweredState::Ready(_))) || prefront_fail(AF_PENDING);
        }
        pending.insert(twin, LoweredState::Running);
    }
    let t0 = cpu_ns();
    let ready = {
        let _preemptible = crate::preempt::Preemptible::on();
        lower_ahead_as(u, twin, base, d, &args, u.tcx.collect_epoch.load(Ordering::SeqCst), Some(twin))
    };
    prefront_count(t0);
    let why = ready.as_ref().err().copied();
    let ok = ready.is_ok();
    {
        let mut pending = front.lowered.lock().unwrap_or_else(|e| e.into_inner());
        if why.is_some_and(transient_ahead_fail) {
            pending.remove(&twin);
        } else if let Some(slot) = pending.get_mut(&twin) {
            *slot = ready.ok().map_or(LoweredState::Failed, LoweredState::Ready);
        }
    }
    lowered_end();
    if let Some(why) = why {
        prefront_fail(why);
    }
    ok
}

/// (in a take that bails) slot `id`'s lowering, taken by this take, goes back to the lowered-ahead
/// table for the take's next round (its callees resolved, its constants checked already).
pub(super) fn give_back_lowered(u: &Unit, id: u32, func: relax_backend::rir::Func) {
    if !queue::takes_jobs() { return; }
    let epoch = u.tcx.collect_epoch.load(Ordering::SeqCst);
    // (a closure's names the parent body it was lowered from, as prefront_closure's)
    let body = match u.fns[id as usize].key {
        FnKey::Closure(cfile, _, parent) => u.body_of(parent, cfile).cloned(),
        _ => None,
    };
    let back = LoweredAhead { epoch, file: u.key_file(&u.fns[id as usize].key), func, body, callees: Vec::new(), consts: Vec::new(), tls: Vec::new() };
    u.front.lowered.lock().unwrap_or_else(|e| e.into_inner()).insert(id, LoweredState::Ready(back));
    lowered_end();
}

/// Unit lock held. Never wait for lowering: taking an unfinished reservation cancels its
/// publication, and this build uses the already checked body through the ordinary path.
pub(super) fn take_lowered_ahead(u: &mut Unit, id: u32) -> Option<relax_backend::rir::Func> {
    // (RELAX_MAIN_COMPILE_LOG: the take's own cost, for a build's own preparation)
    if !(main_compile_log() && PREP_DEPTH.with(|d| d.get()) == 1) {
        return take_lowered_ahead_in(u, id);
    }
    let t = wall_ns();
    let r = take_lowered_ahead_in(u, id);
    let dt = wall_ns() - t;
    main_rec(|m| m.take[r.is_none() as usize] += dt);
    r
}

pub(super) fn take_lowered_ahead_in(u: &mut Unit, id: u32) -> Option<relax_backend::rir::Func> {
    if !queue::takes_jobs() { return None; }
    let Some(lowered) = u.front.lowered.lock().unwrap_or_else(|e| e.into_inner()).remove(&id) else {
        let copy = TakenBack::copy(u, id);
        if copy.is_some() && ahead_trace() {
            eprintln!("ahead-lower taken again (a copy): {}", u.fns[id as usize].name);
        }
        return copy;
    };
    lowered_end();
    let LoweredState::Ready(mut lowered) = lowered else { return None };
    // (RELAX_O2_TRACE: why a take could not use a lowering made ahead for it)
    let name = if o2_trace() && owner::bailing() || ahead_trace() && !FIRST_PRESENT.load(Ordering::Relaxed) { Some(u.fns[id as usize].name.to_string()) } else { None };
    let refuse = |why: &str| {
        if let Some(name) = &name {
            eprintln!("relax O2: lowering ahead of #{} {} not taken: {}", id, name, why);
        }
    };
    if crate::boundary::on() { refuse("boundary"); return None; }
    if lowered.epoch != u.tcx.collect_epoch.load(Ordering::SeqCst) { refuse("epoch"); return None; }
    // the file the slot's body is in now (a patch moves an edited file's definitions to its new
    // version; the slot's own `file` stays the one it was named in)
    if lowered.file != u.key_file(&u.fns[id as usize].key) { refuse("file"); return None; }
    // the constants it read, as the unit has them now (and this build noted as their reader, as
    // its own lowering would): a value that changed since (a patch) discards the lowering. A
    // constant the unit lost meanwhile is evaluated again here, as the build would have. A static
    // read ahead (FrontShared::consts) is the same when it is still initialized there; an extern
    // one (a link section's bound, a symbol) is a static too: it has no initializer to evaluate.
    for (d, args, a) in std::mem::take(&mut lowered.consts) {
        let same = if matches!(u.prog.def(d).kind, DefKind::Static | DefKind::ForeignStatic) { u.static_ready(d, a) } else { u.const_addr(d, args) == Some(a) };
        if !same {
            refuse("constant changed");
            return None;
        }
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
    if let FnKey::Closure(cfile, ce, parent) = u.fns[id as usize].key {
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
    AHEAD_STATS[6].fetch_add(1, Ordering::Relaxed);
    if let FnKey::Inst(d, args) = &u.fns[id as usize].key {
        let key = (*d, args.clone());
        u.front.mark_built(&key);
        u.front.ahead.remove(&key);
    }
    if let Some(body) = lowered.body { u.put_body(id, body); }
    if !lowered.callees.is_empty() {
        let mut ids = Vec::with_capacity(lowered.callees.len());
        let resolved = |id: u32, ids: &[u32]| ids.get((u32::MAX - id) as usize).copied().unwrap_or(id);
        // (a twin's lowering notes its callees' twins under the base: note_twin_user)
        let caller = match u.fns[id as usize].key { FnKey::Plain(base) => base, _ => id };
        for mut key in lowered.callees {
            if let FnKey::Closure(_, _, parent) | FnKey::Sandbox(parent) | FnKey::Plain(parent) | FnKey::Ctfe(parent) = &mut key {
                *parent = resolved(*parent, &ids);
            }
            let twin = matches!(key, FnKey::Plain(_));
            let c = u.fn_id(key);
            // a twin the lowering named by a temporary reference: its user noted now
            if twin {
                note_twin_user(u, caller, c);
            }
            ids.push(c);
        }
        for block in &mut lowered.func.blocks {
            for inst in &mut block.insts {
                use relax_backend::rir::{Inst, Callee};
                if let Inst::Call(Callee::Fn(c) | Callee::CFn(c, _), _, _) | Inst::FnAddr(_, c) = inst {
                    *c = resolved(*c, &ids);
                }
            }
        }
        for callee in &mut lowered.func.sret_callees {
            *callee = resolved(*callee, &ids);
        }
        for (callee, _) in &mut lowered.func.nounwind_inputs {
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
        eprintln!("ahead-lower taken: {}", u.fns[id as usize].name);
    }
    if main_compile_log() { slot_note(&SLOT_LOWERED, id, |e| if e.3 == 0 { e.3 = wall_ns() }); }
    Some(lowered.func)
}

pub(super) type AheadKey = (DefId, Vec<TyId>);

/// What an ahead job (queue::Job::Ahead) checks.
pub(super) enum AheadWork {
    /// A slot's body, checked and lowered.
    Slot(u32),
    /// An inline candidate a checked body calls (normal O1: its own candidates by the normal
    /// source-size rule), before lowering creates its slot: checked ahead of the queue's slots.
    Body(AheadKey, bool),
    /// A callee a checked body calls (look_ahead), before lowering creates its slot: checked,
    /// then its own callees looked at `levels` more calls deep.
    Look(AheadKey, u8),
}

/// Cold startup speculation is bounded both per caller and across the whole run.
pub(super) const LOOK_LEVELS: u8 = 2;
pub(super) const LOOK_FANOUT: usize = 16;
pub(super) const LOOK_BUDGET: u64 = 24_000;
pub(super) const MAX_LOOK_QUEUE: usize = 256;

fn ahead_cap() -> usize {
    static CAP: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *CAP.get_or_init(|| std::env::var("RELAX_AHEAD_CAP").ok().and_then(|v| v.parse().ok()).unwrap_or(MAX_LOOK_QUEUE))
}

/// A checked body's callees -- the slots its lowering will make -- go to the queue behind the
/// slots already made (startup only, within LOOK_BUDGET): the main thread finds them checked when
/// it gets there instead of waiting on a check in flight or checking them itself.
pub(super) fn look_ahead(f: &std::sync::Arc<FrontShared>, d: DefId, args: &[TyId], levels: u8) {
    if levels == 0 || !startup_phase() || (f.linked_start.load(Ordering::Relaxed) && crate::reload::edited_crates().is_empty())
        || LOOK_QUEUED.load(Ordering::Relaxed) >= LOOK_BUDGET || queue::counts()[0] >= ahead_cap()
    {
        return;
    }
    let fr = front_read("look_ahead");
    if !f.alive.load(Ordering::SeqCst) {
        return;
    }
    let (prog, tcx) = fr.of(f);
    // the body typeck_ahead checked a moment ago (a query hit): a writer preempting it, an error
    // or a panic leave its callees to the slots lowering makes
    let mut next = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _p = crate::preempt::Preemptible::on();
        let b = tcx.typeck(prog, d);
        if !b.errors.is_empty() || !b.deferred_misses.is_empty() {
            return Vec::new();
        }
        let mut next = Vec::new();
        for (c, cargs) in body_callees(prog, tcx, &b, args, true, None) {
            if next.len() == LOOK_FANOUT { break; }
            if !matches!(prog.def(c).kind, DefKind::Fn | DefKind::AssocFn) || is_cold_def(prog, tcx, c) || is_cold_name(&prog.def_path(c)) {
                continue;
            }
            let key = (c, cargs);
            if !f.is_built(&key) && !f.ahead.contains_key(&key) {
                next.push(AheadWork::Look(key, levels - 1));
            }
        }
        next
    })).unwrap_or_default();
    drop(fr);
    if next.is_empty() {
        return;
    }
    let booked = LOOK_QUEUED.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
        (n < LOOK_BUDGET).then(|| (n + next.len() as u64).min(LOOK_BUDGET))
    });
    let Ok(previous) = booked else { return };
    next.truncate((LOOK_BUDGET - previous) as usize);
    queue::ahead_found(f, next);
}

pub(super) fn publish_ahead(f: &FrontShared, key: AheadKey, epoch: u64, body: std::sync::Arc<Body>) {
    if !queue::takes_jobs() { return; }
    let before = crate::memstat::live_total();
    let claim = f.inprog.lock().unwrap_or_else(|e| e.into_inner());
    if !f.is_built(&key) {
        if f.ahead_enabled && FIRST_PRESENT.load(Ordering::Acquire) {
            crate::zone_alloc::kept_with(|| f.ahead_post.lock().unwrap_or_else(|e| e.into_inner()).push(key.clone()));
        }
        f.ahead.insert(key, (epoch, body));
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

/// The checked-ahead body of an instance, if one waits (unit lock held).
pub(super) fn take_ahead(prog: &Program, f: &FrontShared, tcx: &Tcx, d: DefId, args: &[TyId]) -> Result<std::sync::Arc<Body>, &'static str> {
    if !queue::takes_jobs() || !ahead_on(&prog.session.options) {
        return Err("off");
    }
    let key = (d, args.to_vec());
    let claim = f.inprog.lock().unwrap_or_else(|e| e.into_inner());
    // (MemoMap::insert does not replace: a rebuild's insert would add a duplicate node)
    f.mark_built(&key);
    let result = f.ahead.remove(&key).ok_or_else(|| if claim.contains(&key) { "inprog" } else { "absent" });
    drop(claim);
    let (epoch, b) = result?;
    // checked before signatures were re-collected: check again
    if epoch != tcx.collect_epoch.load(Ordering::SeqCst) {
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
    let linked = f.linked_start.load(Ordering::Relaxed) && crate::reload::edited_crates().is_empty();
    // an unverified-mode twin (SPEC-V) is built from its base slot's body: that body is checked
    let mut key = f.slot_keys.get(&id);
    let mut closure = false;
    for _ in 0..32 {
        let parent = match key {
            Some(FnKey::Plain(base)) => base,
            Some(FnKey::Closure(_, _, parent)) => { closure = true; parent }
            _ => break,
        };
        key = f.slot_keys.get(&parent);
    }
    if let Some(FnKey::Inst(d, args)) = key {
        let t0 = cpu_ns();
        let key = (d, args.clone());
        typeck_ahead(&f, d, args, if linked || closure { 0 } else { 2 }, false, false);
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
        if !closure && !owner::is_owner() && pipelined() {
            let _want = WantConsts::on();
            let why = lower_ahead(&f, id, true);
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

pub(super) fn lowered_end() {
    let _g = LOWER_AHEAD_DONE.0.lock().unwrap_or_else(|e| e.into_inner());
    LOWER_AHEAD_DONE.1.notify_all();
}

pub(super) fn inprog_end(f: &FrontShared, key: &AheadKey) {
    f.inprog.lock().unwrap_or_else(|e| e.into_inner()).remove(key);
    let _g = AHEAD_DONE.0.lock().unwrap_or_else(|e| e.into_inner());
    AHEAD_DONE.1.notify_all();
}

/// Checks body `d` with `args` ahead (and, `depth` > 0, its inline candidates). `queued` (an ahead
/// job): the candidates are not checked here but returned, for the queue (run_ahead).
pub(super) fn typeck_ahead(f: &FrontShared, d: DefId, args: Vec<TyId>, depth: u32, queued: bool, normal: bool) -> Vec<AheadWork> {
    let mut next = Vec::new();
    let _census_context = relax_codegen::exec_census::Context::new(f.census_id, false);
    let core = f.core_crate.load(Ordering::Relaxed);
    let src_toks = f.src_toks.load(Ordering::Relaxed);
    let mut todo = vec![(d, args, depth, normal)];
    while let Some((d, args, depth, normal)) = todo.pop() {
        let key = (d, args);
        {
            let mut claim = f.inprog.lock().unwrap_or_else(|e| e.into_inner());
            if f.is_built(&key) || f.ahead.contains_key(&key) || !claim.insert(key.clone()) {
                continue;
            }
        }
        let tclaim = if main_compile_log() { wall_ns() } else { 0 };
        // the program and its types stay unchanged while the read guard is held
        let fr = front_read("typeck_ahead");
        let tread = if tclaim != 0 { wall_ns() } else { 0 };
        let tcpu = if tclaim != 0 { cpu_ns() } else { 0 };
        if !f.alive.load(Ordering::SeqCst) {
            inprog_end(f, &key);
            return next;
        }
        if f.is_built(&key) {
            inprog_end(f, &key);
            continue;
        }
        let (prog, tcx) = fr.of(f);
        if !matches!(prog.def(key.0).kind, DefKind::Fn | DefKind::AssocFn) {
            inprog_end(f, &key);
            continue;
        }
        let epoch = tcx.collect_epoch.load(Ordering::SeqCst);
        let _o = crate::clock::origin("ahead");
        let t_trace = if ahead_trace() && FIRST_PRESENT.load(Ordering::Relaxed) { cpu_ns() } else { 0 };
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _p = crate::preempt::Preemptible::on();
            crate::preempt::point();
            tcx.typeck(prog, key.0)
        }));
        if t_trace != 0 {
            eprintln!("ahead-checked {} {}", cpu_ns() - t_trace, prog.def_path(key.0));
        }
        if r.as_ref().is_err_and(|p| crate::preempt::is_preempted(&**p)) {
            inprog_end(f, &key);
            if crate::preempt::is_stopped() { return next; }
            drop(fr);
            // a writer waits: this check waits for it to finish and is done again -- unless this
            // thread holds another front read, which the writer waits for, or a pause of the
            // compile jobs (a fork, an allocator swap, a unit retired) waits for this one, while
            // the writer may wait for a thread the pause holds: then the check is given up (its
            // build checks the body itself), never waited for. (A test's fork waited for a job in
            // this retry, the job for a writer that never came, about 1 run in 8, 11-17.)
            if front_reads_held() > 0 || BG_PAUSE.load(Ordering::SeqCst) {
                return next;
            }
            todo.push((key.0, key.1, depth, normal));
            std::thread::sleep(std::time::Duration::from_millis(5));
            continue;
        }
        if ahead_trace() {
            match &r {
                Err(p) => eprintln!("ahead-panic {} : {}", prog.def_path(key.0), p.downcast_ref::<&str>().map(|s| s.to_string()).or_else(|| p.downcast_ref::<String>().cloned()).unwrap_or_default()),
                Ok(b) if !b.errors.is_empty() => eprintln!("ahead-error {} {:?} : {}", prog.def_path(key.0), key.1, b.errors.join(" | ").chars().take(1500).collect::<String>()),
                _ => {}
            }
        }
        let b = match r {
            Ok(b) if b.errors.is_empty() && b.deferred_misses.is_empty() => b,
            _ => {
                AHEAD_STATS[2].fetch_add(1, Ordering::Relaxed);
                inprog_end(f, &key);
                continue;
            }
        };
        // Discover only direct inline candidates; publish before checking any of them.
        let callees = if depth > 0 {
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| body_callees(prog, tcx, &b, &key.1, true, Some(core)))) {
                Ok(c) => c,
                Err(_) => Vec::new(),
            }
        } else { Vec::new() };
        AHEAD_STATS[0].fetch_add(1, Ordering::Relaxed);
        if tclaim != 0 {
            let t = [tclaim, tread, cpu_ns() - tcpu, wall_ns()];
            CHECK_TIMES.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(Default::default).insert(key.clone(), t);
        }
        publish_ahead(f, key.clone(), epoch, b);
        inprog_end(f, &key);
        for (c, mut cargs) in callees {
            let cd = prog.def(c);
            if cd.krate != core || !matches!(cd.kind, DefKind::Fn | DefKind::AssocFn) {
                continue;
            }
            // what prepare_rir_from does not take as an inline candidate is not checked ahead
            if inline_never(prog, c) || is_cold_def(prog, tcx, c) || is_cold_name(&prog.def_path(c)) {
                continue;
            }
            let attr = inline_attrs(prog, c);
            let it = prog.files[cd.file as usize].ast.item(cd.item);
            let toks = &prog.files[cd.file as usize].toks;
            let src = (toks.partition_point(|t| t.lo < it.hi) - toks.partition_point(|t| t.lo < it.lo)) as u32;
            let baseline = !normal && (startup_phase() || ahead_foreground()) && f.session.options.t0_baseline != crate::options::Tier0Baseline::Off;
            let leaf_only = baseline && baseline_leaf_only(&f.session.options);
            let want = if leaf_only { src <= BASE_LEAF_SRC_TOKS } else if baseline { src <= BASE_INLINE_SRC_TOKS && !baseline_skip_inline(&f.session.options) } else {
                attr & relax_codegen::opt::ATTR_ALWAYS != 0 || src <= src_toks || (attr & relax_codegen::opt::ATTR_HINT != 0 && src <= INLINE_HINT_SRC_TOKS)
            };
            if want {
                // fn_id keys codegen instances with erased regions too.
                cargs.iter_mut().for_each(|t| *t = tcx.tys.erase_regions(*t));
                if queued {
                    next.push(AheadWork::Body((c, cargs), !leaf_only));
                } else {
                    todo.push((c, cargs, if leaf_only { 0 } else { depth - 1 }, !leaf_only));
                }
            }
        }
    }
    next
}

/// The fn instances a checked body calls, as lowering will most likely key them (trait
/// methods resolved to their impls); open or erroneous instances are left out. A guess: a
/// miss only means the build checks that body itself. `inst`: the instance's own args (compact),
/// substituted into the calls' (a generic body's callees are then that instance's); empty: none.
/// `warm_only`: calls inside a diverging call's expression (`panic!(..)`'s formatting,
/// `unwrap_failed(..)`) are left out, as prepare_rir_from leaves the callees of cold blocks out of
/// its inline candidates.
pub(crate) fn body_callees(prog: &Program, tcx: &Tcx, b: &Body, inst: &[TyId], warm_only: bool, only_krate: Option<u32>) -> Vec<(DefId, Vec<TyId>)> {
    use crate::ast::ExprKind;
    let ast = &prog.files[b.file as usize].ast;
    let cold: Vec<(u32, u32)> = if warm_only {
        (0..b.expr_ty.len())
            .filter(|&i| b.expr_ty[i] == tcx.tys.never)
            .filter_map(|i| {
                let id = b.expr_at(i);
                matches!(ast.expr(id).kind(), ExprKind::Call(..) | ExprKind::MethodCall { .. } | ExprKind::Mac(..)).then(|| ast.expr_span(id))
            })
            .collect()
    } else {
        Vec::new()
    };
    let in_cold = |k: u32| {
        !cold.is_empty() && b.has_expr(crate::ast::ExprId(k)) && {
            let (e_lo, e_hi) = ast.expr_span(crate::ast::ExprId(k));
            cold.iter().any(|&(lo, hi)| lo <= e_lo && e_hi <= hi)
        }
    };
    // the instance's full args (its lifetimes erased), when they are exactly its generics
    let indices = tcx.generic_indices_of(prog, b.def);
    let full = (!inst.is_empty() && inst.len() == indices.types_consts.len()).then(|| {
        let regions = tcx.tys.intern_region_args(&vec![crate::types::RegionId::ERASED; indices.lifetimes.len()]);
        tcx.complete_args(prog, b.def, inst, regions)
    });
    let mut out: Vec<(DefId, Vec<TyId>)> = Vec::new();
    let mut add = |k: u32, d: DefId, args: &[TyId]| {
        // `only_krate`: an instance in that crate is reached through a declaration in it (an impl
        // of a trait sits in the trait's crate or the type's, never in a crate below both), so
        // the other declarations are not resolved at all
        if only_krate.is_some_and(|kr| prog.def(d).krate != kr) {
            return;
        }
        // rustc_ty_utils/src/instance.rs:187-198 @8d1a764: instance
        // discovery is a codegen boundary, including non-trait callees.
        let mut erased = Vec::with_capacity(args.len());
        for &ty in args {
            let ty = match &full {
                Some(full) if !tcx.tys.is_concrete(ty) => crate::types::fold::EarlyBinder::bind(&tcx.tys, ty).instantiate(&tcx.tys, indices, full),
                _ => ty,
            };
            let Ok(ty) = tcx.try_normalize_after_erasing_regions(prog, crate::tcx::TypingEnv::fully_monomorphized(&prog), ty) else { return };
            erased.push(ty);
        }
        let args = erased.as_slice();
        if !args.iter().all(|t| tcx.tys.is_concrete(*t)) || in_cold(k) {
            return;
        }
        let Ok(instance) = tcx.resolve_instance_raw(prog, crate::tcx::TypingEnv::fully_monomorphized(&prog), d, args) else { return };
        // Ahead checking handles source bodies only; generated bodies are built at their slots.
        let InstanceKind::Item(rd) = instance.def else { return };
        if prog.def(rd).kind == DefKind::Closure { return; }
        let ra = instance.compact_args(tcx);
        if !out.iter().any(|x| x.0 == rd && x.1 == ra) {
            out.push((rd, ra));
        }
    };
    for (k, r) in &b.res {
        if let Res::Def(d) = r {
            if matches!(prog.def(*d).kind, DefKind::Fn | DefKind::AssocFn) {
                let a = b.res_args.get(k).map_or(&[][..], |&v| tcx.tys.list(v));
                add(*k, *d, a);
            }
        }
    }
    for (k, m) in b.methods.iter().chain(b.binops.iter()) {
        add(*k, m.def, tcx.tys.list(m.args));
    }
    for (k, _, (d, a)) in b.overloaded_derefs() {
        add(k, d, tcx.tys.list(a));
    }
    for (k, (d, a)) in b.ov_index.iter().chain(b.for_next.iter()) {
        add(*k, *d, tcx.tys.list(*a));
    }
    for (k, (d, a, _)) in &b.for_into {
        add(*k, *d, tcx.tys.list(*a));
    }
    out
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
    fn typeck_ahead_slot_checks_closure_parent_off_owner() {
        isolated_test!(typeck_ahead_slot_checks_closure_parent_off_owner);
        crate::borrowck::lazy::disable_gandalf();
        let (mut u, ids) = unit_of("closure_ahead", "#![no_std] pub fn body() { let _ = || || 7; }", &["body"], false);
        let FnKey::Inst(def, _) = u.fns[ids[0] as usize].key else { unreachable!() };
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
            assert!(take_ahead(&u.prog, &u.front, &u.tcx, def, &[]).is_ok(), "parent body missing for slot {id}");
        }
    }

    #[test]
    fn look_ahead_respects_queue_cap_and_allows_slots() {
        isolated_test!(look_ahead_respects_queue_cap_and_allows_slots);
        crate::borrowck::lazy::disable_gandalf();
        std::env::set_var("RELAX_AHEAD_CAP", "1");
        let (u, ids) = unit_of("look_queue", "#![no_std] pub fn caller() { child() } pub fn child() {} pub fn other() {}", &["caller", "child", "other"], false);
        let f = &u.front;
        let key = |id| match f.slot_keys.get(&id).unwrap() {
            FnKey::Inst(d, args) => (d, args),
            _ => panic!("expected function instance"),
        };
        let (caller, args) = key(ids[0]);
        // Keep the real queue stationary in this isolated process while we exercise its boundary.
        queue::stop_workers(std::time::Duration::from_secs(1));
        STARTUP_PHASE.store(1, Ordering::Release);
        CODE_CACHE_EMPTY.store(false, Ordering::Relaxed);
        LOOK_QUEUED.store(0, Ordering::Relaxed);
        f.linked_start.store(true, Ordering::Relaxed);
        look_ahead(f, caller, &args, LOOK_LEVELS);
        assert_eq!(LOOK_QUEUED.load(Ordering::Relaxed), 0, "linked startup skips look-ahead");
        f.linked_start.store(false, Ordering::Relaxed);
        LOOK_QUEUED.store(LOOK_BUDGET, Ordering::Relaxed);
        look_ahead(f, caller, &args, LOOK_LEVELS);
        queue::retain(|_| true); // flush the ahead inbox into the queue
        assert_eq!(queue::counts()[0], 0, "exhausted budget enqueued work");
        LOOK_QUEUED.store(0, Ordering::Relaxed);
        look_ahead(f, caller, &args, LOOK_LEVELS);
        queue::retain(|_| true);
        assert_eq!(queue::counts()[0], ahead_cap(), "cache-off startup enqueued the direct child");
        look_ahead(f, caller, &args, LOOK_LEVELS);
        assert_eq!(LOOK_QUEUED.load(Ordering::Relaxed), 1, "full queue admitted more look-ahead");

        for id in ids {
            let (d, args) = key(id);
            run_ahead(f.clone(), AheadWork::Slot(id));
            assert!(f.ahead.contains_key(&(d, args)), "slot at capacity was starved");
        }
        assert!(f.ahead.len() > ahead_cap());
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
