//! Startup: the manifest install and prelinking, startup phases, the first present.

use super::*;

/// Explicit backend selection for embedded readers. Legacy callers keep their own
/// manifest and prelink path. A v2 miss is returned before entering the domain.
pub fn pool_startup<R: relax_pool_wire::PoolReader + Sync>(
    backend: crate::cache::PoolBackendMode, reader: &R, request: &pool_link::PoolLinkRequest<'_>,
) -> Result<Option<pool_link::PoolLinkOutcome>, pool_link::PoolLinkError>
where R::Lease: Send + Sync + 'static {
    match backend {
        crate::cache::PoolBackendMode::LegacyV1 => Ok(None),
        crate::cache::PoolBackendMode::PoolV2 => pool_link::link(reader, request).map(Some),
    }
}

/// What `pool_launch` gives cold demand: the fact provider (answering from resident launch inputs
/// and taking part in the source fence), this CPU's features, the receiver's closed reach and the
/// launch's cancellation.
pub struct PoolDemandRequest {
    pub facts: std::sync::Arc<dyn crate::cache::pool_cert::FactEnv + Send + Sync>,
    pub abi_flags: u32,
    pub reach: pool_demand::ClosedReach,
    pub cancel: std::sync::Arc<AtomicBool>,
}

/// The whole PoolV2 launch on one generation hold, on a loader thread: link the private Unit
/// (`pool_link::link_pending`), enable cold demand on the same hold, check every compulsory root
/// runs installed code, and only then commit the launch's thread-local places and hand the Unit
/// out. Any failure gives every place back and drops the Unit with its code. The frontend later
/// attaches on the same `lease` (`LivePoolSession::attach_leased`).
pub fn pool_launch<R>(lease: &crate::cache::pool_runtime::PoolGenerationLease<R>, request: &pool_link::PoolLinkRequest<'_>,
    demand: PoolDemandRequest) -> Result<pool_link::PoolLinkOutcome, pool_link::PoolLinkError>
where R: relax_pool_wire::PoolReader + Send + Sync + 'static, R::Lease: Send + Sync + 'static {
    let pending = stage_pool_launch(lease, request, demand)?;
    pending.validate()?;
    Ok(pending.commit())
}

pub(super) fn stage_pool_launch<'r, R>(lease: &crate::cache::pool_runtime::PoolGenerationLease<R>, request: &pool_link::PoolLinkRequest<'r>,
    demand: PoolDemandRequest) -> Result<pool_link::PendingLaunch<'r>, pool_link::PoolLinkError>
where R: relax_pool_wire::PoolReader + Send + Sync + 'static, R::Lease: Send + Sync + 'static {
    let mut pending = pool_link::link_pending(lease, request)?;
    pool_demand::enable(&mut pending.outcome.unit, std::sync::Arc::new(lease.clone()), demand.facts, demand.abi_flags,
        demand.reach, demand.cancel)?;
    Ok(pending)
}

/// `checkout`: the physical checkout the program is built from, whose partition of the cache's
/// folder holds its code (DesktopPool::for_cache).
pub fn pool_startup_for_cache(view: crate::cache::CacheView<'_>, checkout: &std::path::Path, request: &pool_link::PoolLinkRequest<'_>)
    -> Result<Option<pool_link::PoolLinkOutcome>, pool_link::PoolLinkError> {
    let Some(reader) = crate::cache::pool_desktop::DesktopPool::for_cache(view, checkout)
        .map_err(pool_link::PoolLinkError::Backend)? else { return Ok(None) };
    pool_startup(view.pool_backend(), &reader, request)
}

/// Non-recursive O3 code that inlined other bodies is recorded up to this frame (one frame per
/// call on any stack).
pub(super) const TIER1_CACHE_FRAME_MAX_FLAT: u32 = 256 * 1024;

/// Slot `id` joins the session's install order (Unit::start_order); while the startup image's
/// window is open, the order's startup part ends with it (ORDER_PRESENT_LEN). Nothing joins it
/// once the run is quitting (QUIT_SEEN): the app's shutdown code (a large app's 2,000-2,900 slots
/// of drop glue and teardown) is cached code that the next quit links from the cache. It went
/// into the session's tail only when the quit write's pass came after it (4 of 20 cold runs of
/// a large app, 11-26), and every later start of that cache linked ~2,300 more slots ahead.
pub(super) fn order_install(u: &mut Unit, id: u32) {
    let mut pending = 0;
    order_install_fast(u, id, &mut pending);
    if pending != 0 { ORDER_PRESENT_LEN.store(pending, Ordering::Relaxed); }
}

/// Before the first present a batch can publish its last open-window length once.
fn order_install_fast(u: &mut Unit, id: u32, pending: &mut usize) {
    if QUIT_SEEN.load(Ordering::Relaxed) { return; }
    if u.start_order.len() < u.start_order.capacity() {
        u.start_order.push(id);
    } else {
        crate::zone_alloc::kept_with(|| u.start_order.push(id));
    }
    let len = u.start_order.len();
    if test_harness_mode() {
        *pending = len;
        return;
    }
    if FIRST_PRESENT.load(Ordering::Acquire) {
        ORDER_AT_PRESENT.fetch_min(len - 1, Ordering::Relaxed);
    }
    if FIRST_PRESENT_NS.load(Ordering::Relaxed) == 0 {
        *pending = len;
    } else if crate::postframe::image_window_open() {
        ORDER_PRESENT_LEN.store(len, Ordering::Relaxed);
        *pending = 0;
    } else if *pending != 0 {
        ORDER_PRESENT_LEN.store(std::mem::take(pending), Ordering::Relaxed);
    }
}

/// Slot `id`, armed by the startup image (PRELINKED_AHEAD), has not been called since: its count
/// record is still as arm_counters left it. Every call reaches a slot through its thunk, which
/// jumps where the table word points (calls.DESIGN.md; a fn pointer or vtable entry is the thunk
/// too), and the armed word is the count stub, whose calls spend the record's budget; calls
/// between image slots included. A slot in another tier state (queued, final, never armed) counts
/// as called. Atomics only.
pub(super) unsafe fn not_called_since_armed(u: &Unit, id: u32) -> bool {
    let Some(threshold) = u.tier1.as_ref().map(|t| t.threshold) else { return false };
    let rec = tier_rec(&u.slots, id);
    (*rec.add(3)).load(Ordering::Acquire) == T_COUNTING && (*rec.add(9)).load(Ordering::Acquire) == 0 && (*rec).load(Ordering::Relaxed) == tier_refill(threshold, 0)
}

/// Slot `id` has been called since its counter was armed. (false: not so, or it counts none)
unsafe fn called_since_armed(u: &Unit, id: u32) -> bool {
    u.tier1.is_some() && (*tier_rec(&u.slots, id).add(3)).load(Ordering::Acquire) == T_COUNTING && !not_called_since_armed(u, id)
}

/// The slots the startup image or the seed walk installed ahead that no call has reached (yet), and
/// those a walk of the whole program did: add_called follows call edges to called slots only.
pub(crate) fn prelinked_not_called(u: &Unit) -> crate::fxhash::HashSet<u32> {
    let ids = PRELINKED_AHEAD.lock().unwrap_or_else(|e| e.into_inner());
    let seeded = SEEDED.lock().unwrap_or_else(|e| e.into_inner());
    let walked = WALKED.lock().unwrap_or_else(|e| e.into_inner());
    // (final code counts no calls, so one that came later is not seen)
    let installed = |&id: &u32| {
        let f = &u.fns[id as usize];
        f.is_compiled() && !f.is_first_by_call(Ordering::Acquire) && !unsafe { called_since_armed(u, id) }
    };
    ids.iter().chain(seeded.iter()).copied().filter(|&id| unsafe { not_called_since_armed(u, id) })
        .chain(walked.iter().copied().filter(installed)).collect()
}

/// A walk of the whole program is about to install the code of those of the slots `ids` without any.
pub(crate) fn note_walked(u: &Unit, ids: &[u32]) {
    let mut walked = WALKED.lock().unwrap_or_else(|e| e.into_inner());
    crate::zone_alloc::kept_with(|| walked.extend(ids.iter().filter(|&&id| !u.fns[id as usize].is_compiled())));
}

#[cfg(test)]
pub(crate) fn with_test_present(u: &Unit, prefix: usize, ahead: &[u32], late: &[u32], check: impl FnOnce(Vec<u32>, usize)) {
    let first = FIRST_PRESENT.swap(true, Ordering::AcqRel);
    let len = ORDER_PRESENT_LEN.swap(prefix, Ordering::Relaxed);
    let count = NOT_CALLED_IMAGE.swap(late.len(), Ordering::Relaxed);
    let old_ahead = std::mem::replace(&mut *PRELINKED_AHEAD.lock().unwrap(), ahead.to_vec());
    let old_late = NOT_CALLED_AT_PRESENT.lock().unwrap().replace(late.to_vec());
    let (order, present) = startup_set_called(u, u.start_order.clone(), prefix);
    check(order, present);
    *NOT_CALLED_AT_PRESENT.lock().unwrap() = old_late;
    *PRELINKED_AHEAD.lock().unwrap() = old_ahead;
    NOT_CALLED_IMAGE.store(count, Ordering::Relaxed);
    ORDER_PRESENT_LEN.store(len, Ordering::Relaxed);
    FIRST_PRESENT.store(first, Ordering::Release);
}

/// Slot `id` was installed by the seed walk from the manifest's startup part (owner thread): the
/// window's close judges it with the image's slots. One installed as the window closed, after that
/// judgement, is judged now: just installed, no call has reached it.
pub(super) unsafe fn note_seeded(u: &Unit, id: u32) {
    let mut out = NOT_CALLED_AT_PRESENT.lock().unwrap_or_else(|e| e.into_inner());
    crate::zone_alloc::kept_with(|| SEEDED.lock().unwrap_or_else(|e| e.into_inner()).push(id));
    if let Some(v) = out.as_mut() {
        if not_called_since_armed(u, id) {
            crate::zone_alloc::kept_with(|| v.push(id));
        }
    }
}

/// The slots the startup image installed ahead this run (PRELINKED_AHEAD): a manifest written
/// as the union of recent startups keeps them in its image (cache.rs record_manifest).
pub(crate) fn prelinked_ahead() -> Vec<u32> {
    PRELINKED_AHEAD.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// NOT_CALLED_AT_PRESENT, once the startup image's window has closed (run_tick: atomics and the
/// two locks; a brief pass over the image's slots, once per run).
pub(super) fn note_startup_calls() {
    if NOT_CALLED_TAKEN.load(Ordering::Relaxed) || !FIRST_PRESENT.load(Ordering::Acquire) || crate::postframe::image_window_open() {
        return;
    }
    let up = TIER_UNIT.load(Ordering::Acquire);
    if up.is_null() {
        return;
    }
    take_not_called(unsafe { &*up });
}

/// How many of the slots the startup image installed ahead no call reached while its window was
/// open (0 until known; the seeded ones are not the image's): the image is rewritten when they are
/// more than a few.
pub(crate) fn not_called_at_present() -> usize {
    let out = NOT_CALLED_AT_PRESENT.lock().unwrap_or_else(|e| e.into_inner());
    if out.is_none() { 0 } else { NOT_CALLED_IMAGE.load(Ordering::Relaxed) }
}

pub(super) fn take_not_called(u: &Unit) {
    let mut out = NOT_CALLED_AT_PRESENT.lock().unwrap_or_else(|e| e.into_inner());
    if out.is_none() {
        let ids = PRELINKED_AHEAD.lock().unwrap_or_else(|e| e.into_inner());
        let seeded = SEEDED.lock().unwrap_or_else(|e| e.into_inner());
        let not_called = |&id: &u32| unsafe { not_called_since_armed(u, id) };
        let v: Vec<u32> = crate::zone_alloc::kept_with(|| {
            let mut v: Vec<u32> = ids.iter().copied().filter(not_called).collect();
            NOT_CALLED_IMAGE.store(v.len(), Ordering::Relaxed);
            v.extend(seeded.iter().copied().filter(not_called));
            v
        });
        *out = Some(v);
        NOT_CALLED_TAKEN.store(true, Ordering::Relaxed);
    }
}

/// The startup set takes the slots that were called while the startup image's window was open. A
/// slot the image installed ahead is one of them only when a call reached it by the time the window
/// closed (not_called_since_armed): every slot of an image, called or not, used to be a startup
/// slot of the next one, so an image only grew (the callees add_called puts in became startup slots
/// in turn, and theirs after them) and its prelink before main with it. One called later goes
/// behind the startup set, as a later first install would; one never called is left out.
/// An image slot whose calls the window cannot see -- final from its stored verdict (its count
/// stub is out of the slot) or without a count stub (glue, shims) -- stays only if the loaded
/// manifest had it in its startup set (Cache::was_startup_slot); the image's callees among them
/// go behind it (a warm start kept ~18,000 such slots, ~12,000 of them callees no startup code
/// called, and each next image prelinked them before main). A slot the seed walk installed from the
/// manifest's startup part (SEEDED) is judged as the image's are, by its count stub at the window's
/// close (one without a count stub was a startup slot of the loaded manifest: it stays). A slot first
/// installed after the first present stays only if a call reached it (first_by_call): the window
/// stays open through the burst after the present, and an install ahead in it (seeded, speculative)
/// is no call.
pub(super) fn startup_set_called(u: &Unit, order: Vec<u32>, present: usize) -> (Vec<u32>, usize) {
    take_not_called(u);
    let late: crate::fxhash::HashSet<u32> = NOT_CALLED_AT_PRESENT.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map_or_else(Default::default, |v| v.iter().copied().collect());
    let (p0, p1) = (PRELINKED_ORDER[0].load(Ordering::Relaxed), PRELINKED_ORDER[1].load(Ordering::Relaxed));
    let at_present = ORDER_AT_PRESENT.load(Ordering::Relaxed);
    if late.is_empty() && p0 == p1 && at_present >= present {
        return (order, present);
    }
    // (a seeded slot's count stub says whether a call reached it: no first call compiled it)
    let seeded: crate::fxhash::HashSet<u32> = SEEDED.lock().unwrap_or_else(|e| e.into_inner()).iter().copied().collect();
    let cache = u.cache.as_ref();
    let unseen = |i: usize, id: u32| {
        if i < p0 || i >= p1 {
            return false;
        }
        let st = unsafe { (*tier_rec(&u.slots, id).add(3)).load(Ordering::Acquire) };
        (st == 0 || st == T_FINAL) && !cache.is_some_and(|c| c.was_startup_slot(id))
    };
    let mut out = Vec::with_capacity(order.len());
    let mut later = Vec::new();
    for (i, &id) in order[..present].iter().enumerate() {
        if late.contains(&id) {
            if !unsafe { not_called_since_armed(u, id) } {
                later.push(id);
            }
        } else if unseen(i, id) || i >= at_present && !seeded.contains(&id) && !u.fns[id as usize].is_first_by_call(Ordering::Acquire) {
            later.push(id);
        } else {
            out.push(id);
        }
    }
    let n = out.len();
    out.extend(later);
    out.extend_from_slice(&order[present..]);
    (out, n)
}

pub(super) struct InstallingManifest { pub(super) previous: bool, pub(super) wall: u64, pub(super) cpu: u64 }

impl InstallingManifest {
    pub(super) fn enter() -> Self {
        Self { previous: INSTALLING_MANIFEST.with(|f| f.replace(true)), wall: wall_ns(), cpu: cpu_ns() }
    }
}

impl Drop for InstallingManifest {
    fn drop(&mut self) {
        INSTALL_AHEAD_OWNER_NS.fetch_add(wall_ns().saturating_sub(self.wall), Ordering::Relaxed);
        INSTALL_AHEAD_CPU_NS.fetch_add(cpu_ns().saturating_sub(self.cpu), Ordering::Relaxed);
        INSTALLING_MANIFEST.with(|f| f.set(self.previous));
    }
}

/// Full-manifest indices are exclusive: how many entries the walk has visited, including the
/// pre-present prefix. Captured on main before its request, not when the owner eventually serves it.
pub(super) fn install_ahead_main_request() {
    if INSTALL_AHEAD_ENABLED.load(Ordering::Relaxed) && FIRST_PRESENT.load(Ordering::Acquire) && INSTALL_AHEAD_FIRST_MAIN.load(Ordering::Relaxed) == u64::MAX {
        let _ = INSTALL_AHEAD_FIRST_MAIN.compare_exchange(u64::MAX, INSTALL_AHEAD_INDEX.load(Ordering::Relaxed), Ordering::Relaxed, Ordering::Relaxed);
    }
}

pub(crate) fn install_ahead_line() -> String {
    let n = |c: &AtomicU64| c.load(Ordering::Relaxed);
    let first = n(&INSTALL_AHEAD_FIRST_MAIN);
    // (the seeded slots no call had reached at the window's close: no startup slots of the next image)
    let seeded_late = NOT_CALLED_AT_PRESENT.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map_or(0, |v| v.len().saturating_sub(NOT_CALLED_IMAGE.load(Ordering::Relaxed)));
    format!("[installahead] enabled={} installed={} startup_installed={} startup_not_called={} skipped_ready={} bails={} left_lazy={} batches={} main_yields={} first_main_index={} end_index={} owner_ns={} owner_cpu_ns={}",
        INSTALL_AHEAD_ENABLED.load(Ordering::Relaxed), n(&INSTALL_AHEAD_INSTALLED), n(&INSTALL_AHEAD_STARTUP), seeded_late, n(&INSTALL_AHEAD_SKIPPED), n(&INSTALL_AHEAD_BAILS), n(&INSTALL_AHEAD_LAZY), n(&INSTALL_AHEAD_BATCHES), n(&INSTALL_AHEAD_MAIN_YIELDS),
        if first == u64::MAX { "none".to_string() } else { first.to_string() }, n(&INSTALL_AHEAD_INDEX), n(&INSTALL_AHEAD_OWNER_NS), n(&INSTALL_AHEAD_CPU_NS))
}

/// How long one batch of the manifest's tail holds the owner at most (spec_seed_manifest), as a
/// record batch's (RECORD_BATCH_NS); its next batch goes on where it stopped.
pub(super) const SEED_BATCH_NS: u64 = 2_000_000;

pub(super) fn manifest_install_stopped() -> bool {
    SPEC_STOP.load(Ordering::SeqCst) || crate::run_threads::ending() || crate::reload::program_edits() != 0
}

pub(super) unsafe fn manifest_install_allowed(up: *mut Unit) -> bool {
    ahead_policy().spec_cached && (&*up).cache.as_ref().is_some_and(|c| c.mode != crate::cache::Mode::Verify) && !manifest_install_stopped()
}

/// Installs the manifest's slots ahead of their calls, in manifest order, on a background thread.
/// A start the image prelinked walks the manifest's startup part first, from the prelink's end and
/// beside main: the slots the image did not install -- left out of it, or stale (their entries
/// replaced since it was built) -- each cost main a cache link on its own thread before its first
/// present (a large app: ~600 a warm start, 1,000-2,000 after an edit). These go through `note_seeded`:
/// one no call reaches by the window's close is no startup slot of the next image. A test binary's
/// manifest is walked from its present, as before: its run never presents, so its startup part is
/// its whole order, made of other tests' bodies (the exit's union), and walked ahead it linked a
/// median 12,349 slots and 312 ms of owner time a test child for few calls (relax-compiler's lib
/// tests under the JIT). The tail
/// follows after the startup image window. Each guarded link is the preemption grain; a batch gives
/// the owner back as soon as main queues a request, after a link once another thread's request
/// waits (owner::request_waiting) and SEED_BATCH_NS after it began, as the record batches do
/// (record_cache_batch). Given back to main only, a warm launch of a large app linked 17-28 k slots
/// a batch in 0.7-1.0 s each: an app pool thread's lazy call waited for all of it, and every
/// background publish (the O3 takes, the startup's) with it.
pub unsafe fn spec_seed_manifest(up: *mut Unit) {
    // Verify mode compiles what it checks, and an edited program's identities are not the
    // manifest's: neither installs ahead
    let (list, image_ids, from, startup) = owner::call(owner::Class::Program, || {
        if !manifest_install_allowed(up) { return Default::default(); }
        // (no image prelinked: its startup part stays with the calls, as before the image)
        let imaged = PRELINKED_ORDER[1].load(Ordering::Relaxed) > PRELINKED_ORDER[0].load(Ordering::Relaxed);
        // (a test binary: a libtest harness never presents; its root crate holds cfg(test), the
        // mark preload::crate_key tells a test crate by)
        let test_binary = (&*up).prog.crates.get(crate::layout::root_crate() as usize).is_some_and(|c| c.cfg.holds("test"));
        (&*up).cache.as_ref().map(|c| {
            let present = c.manifest_present.min(c.manifest.len());
            let from = if imaged && !test_binary { 0 } else { present };
            (c.manifest.clone(), c.image_ids_arc(), from, present)
        }).unwrap_or_default()
    });
    if from >= list.len() || !pipelined() || test_harness_mode() {
        return;
    }
    INSTALL_AHEAD_INDEX.store(from as u64, Ordering::Relaxed);
    INSTALL_AHEAD_ENABLED.store(true, Ordering::Relaxed);
    struct P(*mut Unit);
    unsafe impl Send for P {}
    let p = P(up);
    { let _k = crate::zone_alloc::kept();
    let _ = crate::run_threads::spawn("run-seed", move || { let _z = crate::zone_alloc::compiler_thread();
        let p = p;
        let up = p.0;
        set_worker(true);
        makepad_cpu_budget::set_thread_class(makepad_cpu_budget::BACKGROUND);
        let mut at = from;
        seed_walk(up, &list, image_ids.as_deref(), &mut at, startup, true);
        if !crate::postframe::wait_image_window_closed(&manifest_install_stopped) { return; }
        seed_walk(up, &list, image_ids.as_deref(), &mut at, list.len(), false);
    });
    }
}

/// spec_seed_manifest's walk of `list[*at..end]`;
/// `startup`: slots of the manifest's startup part (note_seeded).
pub(super) unsafe fn seed_walk(up: *mut Unit, list: &crate::cache::ManifestList, ids: Option<&crate::cache::ImageIds>, at: &mut usize, end: usize, startup: bool) {
    while *at < end && !manifest_install_stopped() {
        if let Some(ids) = ids {
            let start = *at;
            while *at < end && !manifest_install_stopped() {
                let ready = ids.slot_of(list.get(*at).unwrap()).and_then(|id| slot_ready_fast(&*up, id));
                if ready.is_none() { break; }
                *at += 1;
            }
            if *at > start {
                INSTALL_AHEAD_SKIPPED.fetch_add((*at - start) as u64, Ordering::Relaxed);
                INSTALL_AHEAD_INDEX.store(*at as u64, Ordering::Relaxed);
            }
            if *at == end || manifest_install_stopped() { break; }
        }
        let _job = compile_job();
        let result = owner::publish_or_bail(|| {
            let _install = InstallingManifest::enter();
            if !manifest_install_allowed(up) { return false; }
            INSTALL_AHEAD_BATCHES.fetch_add(1, Ordering::Relaxed);
            let (t0, first) = (wall_ns(), *at);
            let twinlink = !relax_backend::stats::opt_off(&(&*up).prog.session.options, "-twinlink");
            while *at < end {
                if manifest_install_stopped() { return false; }
                if owner::main_waiting() {
                    INSTALL_AHEAD_MAIN_YIELDS.fetch_add(1, Ordering::Relaxed);
                    return true;
                }
                // (always after one link: a stream of requests does not stop the walk)
                if ids.is_some() && *at > first && !FIRST_PRESENT.load(Ordering::Acquire) { return true; }
                if *at > first && (owner::request_waiting() || wall_ns() - t0 >= SEED_BATCH_NS) {
                    return true;
                }
                // Advance before the guarded link: a bail leaves this slot lazy and the
                // next publish continues with its successor, never retries a front here.
                let bytes = list.get(*at).unwrap();
                *at += 1;
                INSTALL_AHEAD_INDEX.store(*at as u64, Ordering::Relaxed);
                let Some(id) = crate::cache::slot_for_bytes_unit(up, bytes) else {
                    INSTALL_AHEAD_LAZY.fetch_add(1, Ordering::Relaxed);
                    continue;
                };
                let u = &*up;
                let f = &u.fns[id as usize];
                let dead_twin = twinlink && matches!(*f.key(), FnKey::Plain(b) if (b as usize) < u.fns.len() && {
                    let base = &u.fns[b as usize];
                    base.is_compiled() && !base.is_borrowed() && base.meta().build_err.is_none() && !matches!(u.verdict_state(b), Verdict::Failed(_))
                });
                if f.is_compiled() || dead_twin {
                    INSTALL_AHEAD_SKIPPED.fetch_add(1, Ordering::Relaxed);
                } else if f.is_building() || f.is_inflight(Ordering::Acquire) || skip_initializer_seed(u, id) {
                    // A build already owns this slot, or it is an initializer: retain
                    // the seed path's demand boundary instead of racing that build.
                    INSTALL_AHEAD_LAZY.fetch_add(1, Ordering::Relaxed);
                } else if ready_code_locked(up, id).is_some() {
                    INSTALL_AHEAD_INSTALLED.fetch_add(1, Ordering::Relaxed);
                    if startup {
                        INSTALL_AHEAD_STARTUP.fetch_add(1, Ordering::Relaxed);
                        note_seeded(&*up, id);
                    }
                } else {
                    INSTALL_AHEAD_LAZY.fetch_add(1, Ordering::Relaxed);
                }
            }
            false
        });
        match result {
            Ok(false) => break,
            Ok(true) => {} // the owner's next pick serves main before this thread's publish
            Err(_) => { INSTALL_AHEAD_BAILS.fetch_add(1, Ordering::Relaxed); }
        }
    }
}

pub(super) fn image_code_kind(s: &crate::cache::PrelinkedSlot) -> CodeKind {
    let tier = if s.o3 { tier::O3 } else if s.base { tier::BASELINE } else if s.o2 { tier::O2 } else { tier::O1 };
    CodeKind::new(tier, origin::IMAGE)
}

/// Publishes one already-indexed startup image slot on the owner, as install_compiled does for code
/// from the disk cache. The caller collects deferred counter work and borrow-check notes.
unsafe fn publish_prelinked_slot(
    up: *mut Unit, s: crate::cache::PrelinkedSlot, inlined: &[u32], kept: &[u32],
    copies: &mut PrelinkCopyBatch, now_unix_ns: u64, pending_order: &mut usize,
    order_open: bool, perf: bool, trace: bool, flags: crate::jit::PublishFlags,
) {
    let tier1 = s.o3;
    if tier1 {
        cached_tier1_with_copy(up, s.id, inlined, kept, true, |u, c, host| copies.note_inlined_copy(u, c, host));
    } else {
        // below O3 too (as a disk-cache link registers them): a live patch of a slot this code
        // took in builds it again (reload), which the copies it inlined unguarded rely on
        let u = &mut *up;
        for &c in inlined {
            if c != s.id && (c as usize) < u.fns.len() {
                copies.note_inlined_copy(u, c, s.id);
            }
        }
    }
    if s.base {
        note_base(up, s.id);
    }
    let u = &mut *up;
    // the startup set of the next manifest (install_compiled's rule: before the first present;
    // startup_set_called keeps it there only if a call reaches it while the image's window is open)
    if u.fns[s.id as usize].patch_gen() == 0 && order_open {
        order_install_fast(u, s.id, pending_order);
    }
    {
        let _as = code_as(image_code_kind(&s));
        copies.note_guard_reads(u, &s.guards);
        // A slot arm_prelinked gives a count stub gets its word once, there (no caller can run
        // it before: the prelink holds the owner, ahead of the program's start).
        let write_word = !u.prelinked_needs_stub(&s);
        u.publish_prelinked_at_fast(s.id, s.at, s.len, s.pc, now_unix_ns, write_word, flags);
    }
    // (perf maps and the cache trace name the slot: prelink_startup decoded the identities first)
    if perf {
        let tier = if tier1 { " [O3]" } else if s.base { " [B]" } else if s.o2 { " [O2]" } else { " [O1]" };
        perf_map(s.at, s.len as usize, &format!("{}{}", perf_name(u, s.id), tier));
    }
    if trace {
        crate::cache::trace_lookup(u, s.id, "prelink");
        crate::cache::trace_lookup(u, s.id, if tier1 { "hit1" } else { "hit" });
    }
}

/// Whether a prelinked batch publishes and arms on workers (`publish_prelinked_fused`): a large
/// batch of distinct slots, with nothing that wants each install seen in turn on the owner (perf
/// maps, the cache trace, the census, the execution profile, aliases). (A field watch learns of
/// each install on the owner after the workers, in batch order, before any code runs.)
pub(super) fn fused_publish_ok(u: &Unit, slots: &[crate::cache::PrelinkedSlot], perf: bool, trace: bool, flags: crate::jit::PublishFlags) -> bool {
    if slots.len() < 2048 || perf || trace || flags.census || flags.profile
        || !u.aliased_by.is_empty() || u.prog.session.options.no_codegen || u.tier1.is_none() {
        return false;
    }
    let mut seen = vec![0u64; u.fns.len().div_ceil(64)];
    slots.iter().all(|s| {
        let Some(w) = seen.get_mut(s.id as usize / 64) else { return false };
        let b = 1u64 << (s.id % 64);
        let fresh = *w & b == 0;
        *w |= b;
        fresh
    })
}

/// The stage times (wall ns) of `publish_prelinked_fused`.
pub(super) struct FusedTimes {
    pub serial: u64,
    /// serial's parts: the per-slot notes, the copies' finish, the O2 and provisional batches
    pub serial_parts: [u64; 3],
    pub publish: u64,
    pub twins: u64,
    pub stubs: u64,
    pub o2: usize,
    pub provisional: usize,
    pub twins_n: usize,
    pub armed: usize,
}

/// publish_prelinked_slot over a whole batch, then arm_prelinked_words, in three steps. (A) on
/// the owner, in batch order: what each slot's install records beside its code (copy hosts,
/// baseline and O3 notes, the start order, guard reads, O2 and provisional notes). (B) on the
/// image workers, each slot once (distinct: `fused_publish_ok`): its tier record armed (reading
/// entries only), then after a join its entry's code and its word (its code, unless it gets a
/// count stub), Release. (C) twins followed and
/// stored on the owner, then the count stubs built and published on workers
/// (`emit_count_stubs_par`, one full fence after). Nothing runs JIT code meanwhile: the prelink
/// holds the owner ahead of the program's start.
/// One chunk of a prelinked batch as `publish_prelinked_fused`'s first step reads it (on a worker,
/// read-only): its id lists in batch order, its O3 slots (positions in the batch), and its copy
/// edges by callee shard: (callee, host, the host is a copy host too) and (flag, version).
#[derive(Default)]
struct PrelinkScatter {
    o2_ids: Vec<u32>,
    provisional_ids: Vec<(u32, u8)>,
    hot_twins: Vec<u32>,
    plain_ids: Vec<u32>,
    counted: Vec<u32>,
    notes: Vec<u32>,
    base_ids: Vec<u32>,
    o3: Vec<usize>,
    order_ids: Vec<u32>,
    inlined: Vec<Vec<(u32, u32, bool)>>,
    guards: Vec<Vec<(u32, u32)>>,
}

/// `publish_prelinked_fused`'s first step: `batch` read on `shards` workers in contiguous chunks
/// (each chunk's results in batch order). Reads entries only: keys, patch generations and the
/// callees' files (patchable_with_files), and the symbols' tier slots.
unsafe fn scatter_prelinked(u: &Unit, batch: &crate::cache::PrelinkBatch, copies: &PrelinkCopyBatch, gandalf: bool, order_open: bool, shards: usize) -> Vec<PrelinkScatter> {
    struct Shared<'a>(&'a Unit);
    unsafe impl Sync for Shared<'_> {}
    let me = Shared(u);
    let (guard_live, own_files) = (copies.guard_live(), copies.own_files());
    let per = batch.slots.len().div_ceil(shards).max(1);
    std::thread::scope(|scope| {
        let me = &me;
        let handles: Vec<_> = batch.slots.chunks(per).enumerate().map(|(k, part)| scope.spawn(move || {
            let _thread = crate::zone_alloc::compiler_thread();
            let u = me.0;
            let mut out = PrelinkScatter {
                inlined: (0..shards).map(|_| Vec::new()).collect(),
                guards: (0..shards).map(|_| Vec::new()).collect(),
                ..Default::default()
            };
            let (mut flags, mut vers) = (Vec::new(), Vec::new());
            for (j, s) in part.iter().enumerate() {
                let id = s.id;
                if s.o2 { out.o2_ids.push(id); }
                if let Some(level) = s.provisional { out.provisional_ids.push((id, level)); }
                let plain = matches!(*u.fns[id as usize].key(), FnKey::Plain(_));
                if s.o3 && plain { out.hot_twins.push(id); }
                if plain { out.plain_ids.push(id); }
                if gandalf && s.kind == Some(crate::cache::KeyKind::Inst) { out.notes.push(id); }
                if s.counted() { out.counted.push(id); }
                if s.o3 { out.o3.push(k * per + j); }
                if s.base { out.base_ids.push(id); }
                if u.fns[id as usize].patch_gen() == 0 && order_open { out.order_ids.push(id); }
                for &c in &batch.inlined_pool[s.inlined.0 as usize..s.inlined.1 as usize] {
                    if c != id && (c as usize) < u.fns.len() {
                        let copy = guard_live && u.patchable_with_files(c, own_files);
                        out.inlined[c as usize % shards].push((c, id, copy));
                    }
                }
                if !s.guards.is_empty() {
                    collect_guard_reads_into(u, &s.guards, &mut flags, &mut vers);
                    if vers.is_empty() { continue; }
                    for &flag in &flags {
                        // (as the copy edges above: an edge names a slot of this unit, `apply_sharded`'s contract)
                        if (flag as usize) >= u.fns.len() { continue; }
                        for &v in &vers { out.guards[flag as usize % shards].push((flag, v)); }
                    }
                }
            }
            out
        })).collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    })
}

pub(super) unsafe fn publish_prelinked_fused(up: *mut Unit, batch: &mut crate::cache::PrelinkBatch, copy_batch: PrelinkCopyBatch,
    notes: &mut Vec<u32>, gandalf: bool, now_unix_ns: u64, order_open: bool) -> FusedTimes {
    let t0 = wall_ns();
    let mut o2_ids = Vec::new();
    let mut provisional_ids = Vec::new();
    let mut hot_twins = Vec::new();
    let mut plain_ids = Vec::new();
    let mut counted = Vec::new();
    let mut pending_order = 0;
    let mut copies = copy_batch;
    let t_loop;
    let t_finish;
    let shards = crate::cache::image_workers();
    if batch.slots.len() >= 1024 && shards > 1 {
        // three steps: (1) on workers, over contiguous chunks of the batch, read-only: each chunk's
        // id lists and its copy edges, scattered by callee (`callee % shards`) with whether the
        // host is a copy host too (patchable_with_files reads other entries: only here); (2) one
        // worker per shard writes its callees' host lists (PrelinkCopyBatch::apply_sharded);
        // (3) on the owner, in batch order, what stays serial (the install order, the O3 links'
        // kept users, the profiles).
        let mut fused = scatter_prelinked(&*up, batch, &copies, gandalf, order_open, shards);
        t_loop = wall_ns();
        let (inlined, guards): (Vec<_>, Vec<_>) = fused.iter_mut().map(|c| (std::mem::take(&mut c.inlined), std::mem::take(&mut c.guards))).unzip();
        copies.apply_sharded(&mut *up, &inlined, &guards, shards);
        crate::run::drop_later(Box::new((inlined, guards)));
        t_finish = wall_ns();
        let _slots = crate::zone_alloc::slots();
        let profiles = !(&*up).frequency_profiles.is_empty();
        for c in fused {
            o2_ids.extend(c.o2_ids);
            provisional_ids.extend(c.provisional_ids);
            hot_twins.extend(c.hot_twins);
            plain_ids.extend(c.plain_ids);
            counted.extend(c.counted);
            notes.extend(c.notes);
            for id in c.base_ids { note_base(up, id); }
            for &j in &c.o3 {
                let s = &batch.slots[j];
                let inlined = &batch.inlined_pool[s.inlined.0 as usize..s.inlined.1 as usize];
                let kept = &batch.kept_pool[s.kept.0 as usize..s.kept.1 as usize];
                // (its copies were noted in step 2)
                cached_tier1_with_copy(up, s.id, inlined, kept, true, |_, _, _| {});
            }
            let u = &mut *up;
            for id in c.order_ids { order_install_fast(u, id, &mut pending_order); }
        }
        if profiles {
            let u = &mut *up;
            for s in &batch.slots { u.frequency_profiles.remove(&s.id); }
        }
    } else {
        let _slots = crate::zone_alloc::slots();
        let profiles = !(&*up).frequency_profiles.is_empty();
        for s in &batch.slots {
            let id = s.id;
            if s.o2 { o2_ids.push(id); }
            if let Some(level) = s.provisional { provisional_ids.push((id, level)); }
            let plain = matches!(*(&*up).fns[id as usize].key(), FnKey::Plain(_));
            if s.o3 && plain { hot_twins.push(id); }
            if plain { plain_ids.push(id); }
            if gandalf && s.kind == Some(crate::cache::KeyKind::Inst) { notes.push(id); }
            if s.counted() { counted.push(id); }
            if profiles { (&mut *up).frequency_profiles.remove(&id); }
            let inlined = &batch.inlined_pool[s.inlined.0 as usize..s.inlined.1 as usize];
            let kept = &batch.kept_pool[s.kept.0 as usize..s.kept.1 as usize];
            if s.o3 {
                cached_tier1_with_copy(up, id, inlined, kept, true, |u, c, host| copies.note_inlined_copy(u, c, host));
            } else {
                let u = &mut *up;
                for &c in inlined {
                    if c != id && (c as usize) < u.fns.len() {
                        copies.note_inlined_copy(u, c, id);
                    }
                }
            }
            if s.base {
                note_base(up, id);
            }
            let u = &mut *up;
            if u.fns[id as usize].patch_gen() == 0 && order_open {
                order_install_fast(u, id, &mut pending_order);
            }
            if !s.guards.is_empty() {
                let _as = code_as(image_code_kind(s));
                copies.note_guard_reads(u, &s.guards);
            }
        }
        t_loop = wall_ns();
        copies.finish(&mut *up);
        t_finish = wall_ns();
    }
    o2_cached_batch(up, &o2_ids);
    note_linked_provisional_batch(up, &provisional_ids);
    if pending_order != 0 { ORDER_PRESENT_LEN.store(pending_order, Ordering::Relaxed); }
    let t_serial = wall_ns();
    let (threshold, now, wall) = (&*up).prelink_arm_clock().expect("fused_publish_ok: tier-up on");
    struct PublishUnit<'a>(&'a Unit);
    // Two steps on the image workers, each over contiguous shares of the batch. (A) arms the
    // counted slots' tier records: it reads entries only (keys, `rir`, hot hints, closure
    // parents' keys in any share) and writes only its own slots' records. (B), after the scope's
    // join, writes its own slots' entries and words and reads no other entry. So no entry is
    // written while another thread reads it.
    unsafe impl Sync for PublishUnit<'_> {}
    let me = PublishUnit(&*up);
    let n = batch.slots.len();
    let per = n.div_ceil(crate::cache::image_workers()).max(1);
    // per share: each slot's word waits for its count stub (1), the slots that need one, finals
    let armed: Vec<(Vec<u8>, Vec<(u32, u64)>, u64)> = std::thread::scope(|scope| {
        let me = &me;
        let handles: Vec<_> = batch.slots.chunks(per).map(|part| scope.spawn(move || {
            let _thread = crate::zone_alloc::compiler_thread();
            let u = me.0;
            let mut memo = crate::fxhash::HashMap::default();
            let (mut stub, mut need, mut finals) = (vec![0u8; part.len()], Vec::new(), 0u64);
            for (j, s) in part.iter().enumerate() {
                if !s.counted() { continue; }
                match arm_one_prelinked(u, s.id, s.at, s.len, s.verdict, s.base, s.o3, threshold, now, wall, &mut memo) {
                    PrelinkArm::NeedStub => { need.push((s.id, s.at)); stub[j] = 1; }
                    PrelinkArm::Final => finals += 1,
                    PrelinkArm::Skip | PrelinkArm::Armed(_) => {}
                }
            }
            (stub, need, finals)
        })).collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    let parts: Vec<(Vec<(u32, u64)>, u64, u64, u64)> = std::thread::scope(|scope| {
        let me = &me;
        let handles: Vec<_> = batch.slots.chunks_mut(per).zip(armed).map(|(part, (stub, need, finals))| scope.spawn(move || {
            let _thread = crate::zone_alloc::compiler_thread();
            let _slots = crate::zone_alloc::slots();
            let u = me.0;
            let (mut bytes, mut borrows) = (0u64, 0u64);
            for (j, s) in part.iter_mut().enumerate() {
                let id = s.id;
                {
                    let f = &mut *u.fns.element_ptr(id as usize);
                    f.code = s.at;
                    f.code_len = s.len;
                    f.meta_mut().pc_map = std::mem::take(&mut s.pc).into_slots();
                    f.set_compiled(true);
                    f.version += 1;
                    if f.take_borrowed() { borrows += 1; }
                }
                u.note_first_code_prelink(id, now_unix_ns);
                bytes += u64::from(s.len);
                if stub[j] == 0 {
                    SlotWord::of(&u.slots, id).store(s.at, Ordering::Release);
                }
            }
            (need, finals, bytes, borrows)
        })).collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    let t_publish = wall_ns();
    let u = &mut *up;
    if crate::inspect::patches::has_watchers() {
        for s in &batch.slots { crate::inspect::patches::code_installed(u, s.id); }
    }
    let mut need_stub = Vec::with_capacity(counted.len());
    let mut finals = 0;
    for (need, f, bytes, borrows) in parts {
        need_stub.extend(need);
        finals += f;
        u.stats.code_bytes += bytes;
        if borrows != 0 { SPECV_BORROWS_OWN.fetch_add(borrows, Ordering::Relaxed); }
    }
    for &id in &plain_ids { u.follow_twin(id); }
    let twins_n = hot_twins.len();
    for t in hot_twins { twin_stored_at_startup(up, t); }
    let t_twins = wall_ns();
    let u = &mut *up;
    let armed = counted.len();
    crate::zone_alloc::kept_with(|| PRELINKED_AHEAD.lock().unwrap_or_else(|e| e.into_inner()).extend(counted));
    if !need_stub.is_empty() || finals > 0 {
        FINAL_SLOTS.fetch_add(finals, Ordering::Relaxed);
        u.prelink_tier_init();
    }
    // (fences after the stubs' words, or alone: every word above was stored with Release)
    u.emit_count_stubs_par(&need_stub);
    let end = wall_ns();
    FusedTimes { serial: t_serial - t0, serial_parts: [t_loop - t0, t_finish - t_loop, t_serial - t_finish], publish: t_publish - t_serial, twins: t_twins - t_publish, stubs: end - t_twins,
        o2: o2_ids.len(), provisional: provisional_ids.len(), twins_n, armed }
}

/// The times (wall ns) and counts of `publish_prelinked_serial`, for the boot trace.
struct SerialTimes {
    publish: u64, copies: u64, o2: u64, provisional: u64, twins: u64, arm: u64,
    o2_n: usize, provisional_n: usize, twins_n: usize, armed: usize,
}

/// A prelinked batch's install on the owner, in batch order, where `publish_prelinked_fused`
/// does not take it (`fused_publish_ok`): publish_prelinked_slot per slot, the copies' finish,
/// the O2 and provisional batches, the hot twins, then arm_prelinked_words.
unsafe fn publish_prelinked_serial(up: *mut Unit, batch: crate::cache::PrelinkBatch, mut copy_batch: PrelinkCopyBatch,
    notes: &mut Vec<u32>, gandalf: bool, now_unix_ns: u64, order_open: bool, perf: bool, trace: bool, flags: crate::jit::PublishFlags) -> SerialTimes {
    let u = &mut *up;
    let t0 = wall_ns();
    let mut arm_verdicts = Vec::with_capacity(batch.slots.len());
    let mut hot_twins = Vec::new();
    let mut pending_order = 0;
    let mut o2_ids = Vec::new();
    let mut provisional_ids = Vec::new();
    let _slots = crate::zone_alloc::slots();
    for s in batch.slots {
        if s.o2 { o2_ids.push(s.id); }
        if let Some(level) = s.provisional { provisional_ids.push((s.id, level)); }
        if s.o3 && matches!(*u.fns[s.id as usize].key(), FnKey::Plain(_)) { hot_twins.push(s.id); }
        if gandalf && s.kind == Some(crate::cache::KeyKind::Inst) { notes.push(s.id); }
        if s.counted() {
            arm_verdicts.push((s.id, s.at, s.verdict, s.base, s.o3));
        } else if !u.frequency_profiles.is_empty() {
            u.frequency_profiles.remove(&s.id);
        }
        let inlined = &batch.inlined_pool[s.inlined.0 as usize..s.inlined.1 as usize];
        let kept = &batch.kept_pool[s.kept.0 as usize..s.kept.1 as usize];
        publish_prelinked_slot(u, s, inlined, kept, &mut copy_batch, now_unix_ns, &mut pending_order, order_open, perf, trace, flags);
    }
    let t_publish = wall_ns();
    copy_batch.finish(u);
    drop(_slots);
    let t_copies = wall_ns();
    o2_cached_batch(u, &o2_ids);
    let t_o2 = wall_ns();
    note_linked_provisional_batch(u, &provisional_ids);
    let t_prov = wall_ns();
    if pending_order != 0 { ORDER_PRESENT_LEN.store(pending_order, Ordering::Relaxed); }
    // A twin's base may come later in the same image.
    let twins = hot_twins.len();
    for t in hot_twins { twin_stored_at_startup(u, t); }
    let t_notes = wall_ns();
    arm_prelinked_words(u, &arm_verdicts, true);
    SerialTimes { publish: t_publish - t0, copies: t_copies - t_publish, o2: t_o2 - t_copies, provisional: t_prov - t_o2,
        twins: t_notes - t_prov, arm: wall_ns() - t_notes, o2_n: o2_ids.len(), provisional_n: provisional_ids.len(), twins_n: twins, armed: arm_verdicts.len() }
}

/// `twin_stored(up, t, true)` for a hot twin the startup image installed. Until the startup
/// releases the bases, twin_stored only queues the twin for `release_base`, which calls it again;
/// its stored-entry check (the base's slot key, which can digest a whole file: 12 ms on the
/// startup path for one twin) is left to that call. The checks before it are the same.
pub(crate) unsafe fn twin_stored_at_startup(up: *mut Unit, t: u32) {
    {
        let mut g = BASE.lock().unwrap_or_else(|e| e.into_inner());
        if !g.released {
            let u = &*up;
            if let FnKey::Plain(b) = *u.fns[t as usize].key() {
                if (b as usize) < u.fns.len() && !u.fns[b as usize].is_compiled() {
                    crate::zone_alloc::kept_with(|| g.twins.push((up as usize, t, true)));
                }
            }
            return;
        }
    }
    twin_stored(up, t, true);
}

#[cfg(test)]
pub(super) fn arm_prelinked(u: &mut Unit, verdicts: &[(u32, u64, crate::cache::TierVerdict, bool, bool)]) {
    arm_prelinked_words(u, verdicts, false);
}

/// `words_pending`: publish_prelinked_at_fast left the counted slots' words for this to write.
pub(crate) fn arm_prelinked_words(u: &mut Unit, verdicts: &[(u32, u64, crate::cache::TierVerdict, bool, bool)], words_pending: bool) {
    u.arm_counters_inner(verdicts, words_pending);
    crate::zone_alloc::kept_with(|| PRELINKED_AHEAD.lock().unwrap_or_else(|e| e.into_inner())
        .extend(verdicts.iter().map(|a| a.0)));
}

/// The disk cache's startup image (cache.rs prelink): the code of the slots an earlier run of
/// the program installed before its first present, placed and linked as one block before main
/// and installed here -- instead of a key, a lookup, a link and an install per slot on its first
/// call. Slots whose crates changed, whose identities do not resolve or that have code already
/// stay lazy. RELAX_PRELINK=0 turns it off. Returns the slots installed.
pub unsafe fn prelink_startup(up: *mut Unit) -> usize {
    prelink_startup_report(up).prelinked
}

/// Startup cache statistics captured by the owner before it posts borrow-check notes.
#[derive(Default, Clone, Debug)]
pub struct PrelinkReport {
    pub prelinked: usize,
    pub has_startup_image: bool,
    pub image_rewrite: bool,
    pub stats: Option<crate::cache::CacheStats>,
}

/// What `prelink_startup_unit` installed from the startup image.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PrelinkStats {
    /// Slots the startup image installed.
    pub prelinked_slots: usize,
    /// Slots the startup manifest names whose cache entries are gone (a source edit made them
    /// stale): compiled again, by a lazy call or ahead.
    pub missed_slots: usize,
    /// The cache had a startup image and it installed slots.
    pub image_hit: bool,
}

/// The startup prelink of a unit an embedder built (`prelink_startup_report`): with a disk cache
/// attached whose startup manifest still holds, its image's code is installed in one block
/// before any call.
///
/// # Safety
/// `up` is a live unit; called off the owner thread.
pub unsafe fn prelink_startup_unit(up: *mut Unit) -> PrelinkStats {
    let report = prelink_startup_report(up);
    let missed = owner::load(|| (&*up).cache.as_ref().map_or(0, |c| c.manifest_missing));
    PrelinkStats { prelinked_slots: report.prelinked, missed_slots: missed, image_hit: report.has_startup_image && report.prelinked > 0 }
}

/// What `attach_disk_cache` opened.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CacheAttachStats {
    /// Code stores opened, and the entries in their indexes.
    pub code_stores: u64,
    pub index_entries: u64,
    /// The startup manifest of crate `root` is there and names entries of this cache.
    pub manifest_valid: bool,
}

/// Opens the disk cache in folder `root` (`<root>/cache/<crate>-<hex>.rcs`) for unit `up`, as
/// a run's start does, loads the startup manifest recorded for crate `manifest_root`, and
/// attaches it: from here on every install is recorded in it and every first call looks in it.
///
/// # Safety
/// `up` is a live unit; called off the owner thread, before its code runs.
pub unsafe fn attach_disk_cache(up: *mut Unit, root: std::path::PathBuf, manifest_root: u32) -> Result<CacheAttachStats, String> {
    owner::call(owner::Class::Program, || {
        let u = &mut *up;
        let mut c = crate::cache::Cache::open_in_collected_with_manifest(u, crate::cache::Mode::On, root, None, manifest_root)?;
        c.load_manifest(manifest_root);
        Ok(u.attach_startup_cache(c))
    })
}

/// What `record_startup_and_flush` wrote.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CacheFlushStats {
    /// Slots in the startup manifest recorded for the next start.
    pub manifest_slots: usize,
    /// Entries the flush wrote to the stores.
    pub flushed: usize,
}

// The embedded writers take records on the owner and finish I/O on their caller. A writer
// holds EMBEDDED_WRITES from its records to the end of its I/O: a later manifest never
// observes a drained batch before its stores reopen. MANIFEST_STATE covers the cache's
// manifest state: each record step of a writer, and the whole temporary manifest of a
// secondary prelink. A domain's start takes only MANIFEST_STATE, so it never waits for a
// writer's I/O, and a writer's record step gives way while it waits (writer_gives_way).
// Only workers take these locks, EMBEDDED_WRITES first.
static EMBEDDED_WRITES: relax_session::sync::Mutex<()> = relax_session::sync::Mutex::new(());
static MANIFEST_STATE: relax_session::sync::Mutex<()> = relax_session::sync::Mutex::new(());
static STATE_WANTED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

pub(super) fn embedded_writer() -> relax_session::sync::MutexGuard<'static, ()> {
    let _idle = JobIdle::enter();
    EMBEDDED_WRITES.lock().unwrap_or_else(|e| e.into_inner())
}

/// The cache's manifest state for a domain's start (its prelink, its crates' registration).
pub(crate) fn manifest_state() -> relax_session::sync::MutexGuard<'static, ()> {
    let _idle = JobIdle::enter();
    STATE_WANTED.fetch_add(1, Ordering::AcqRel);
    let state = MANIFEST_STATE.lock().unwrap_or_else(|e| e.into_inner());
    STATE_WANTED.fetch_sub(1, Ordering::AcqRel);
    state
}

/// A writer's record step stops for a domain's start that waits for the manifest state, and
/// after the first present for any waiting owner request; it goes on in its next step.
fn writer_gives_way() -> bool {
    STATE_WANTED.load(Ordering::Acquire) != 0 || FIRST_PRESENT.load(Ordering::Acquire) && owner::request_waiting()
}

/// How long a record step of an embedded writer runs at least before it gives way. A step that
/// gave way starts again with what it could not keep, so the next one runs twice as long: the
/// record ends however often the owner is asked for something else.
const RECORD_STEP: std::time::Duration = std::time::Duration::from_millis(2);

/// Runs an embedded writer's `record` in steps on the owner. A step returns None when it gave way,
/// which it does once the check it is handed holds.
unsafe fn record_in_steps<R>(up: *mut Unit, mut record: impl FnMut(&mut Unit, &dyn Fn() -> bool) -> Result<Option<R>, String>) -> Result<R, String> {
    let begun = std::time::Instant::now();
    let (mut least, mut steps, mut longest) = (RECORD_STEP, 0, std::time::Duration::ZERO);
    loop {
        let done = with_manifest_records(up, |u| {
            let since = std::time::Instant::now();
            let done = record(u, &|| since.elapsed() >= least && writer_gives_way());
            longest = longest.max(since.elapsed());
            done
        })?;
        steps += 1;
        if let Some(done) = done {
            if begun.elapsed().as_secs() != 0 {
                eprintln!("relax: recorded the startup in {steps} steps, {} ms, the longest step {} ms", begun.elapsed().as_millis(), longest.as_millis());
            }
            return Ok(done);
        }
        least *= 2;
        resume_manifest(up);
    }
}

/// A writer's step on the cache's manifest state: the record backlog drains first, without
/// the state, so a waiting domain start waits for one step at most.
unsafe fn with_manifest_records<R>(up: *mut Unit, finish: impl FnOnce(&mut Unit) -> R) -> R {
    with_cache_records(up, |_| ());
    let _state = {
        let _idle = JobIdle::enter();
        MANIFEST_STATE.lock().unwrap_or_else(|e| e.into_inner())
    };
    with_cache_records(up, finish)
}

pub(crate) struct BootSlots<T = u32> {
    pub main: T,
    pub lang: Option<T>,
    pub ctors: Vec<T>,
}

impl BootSlots {
    pub(crate) fn entries(&self) -> impl Iterator<Item = u32> + '_ {
        self.ctors.iter().copied().chain(self.lang).chain([self.main])
    }

    pub(crate) fn resolve(u: &mut Unit, root: u32) -> Result<Self, String> {
        let def = crate::run::find_main(&u.prog, root).ok_or("root has no main function")?;
        let main = u.fn_id(FnKey::Inst(def, vec![]));
        let lang = crate::run::lang_start_slot(u, def).map_err(|e| format!("unresolved lang start: {e}"))?;
        if u.cache_target_only && u.session.options.check_target != crate::options::CheckTarget::Host {
            return Ok(Self { main, lang, ctors: Self::linux_ctors(u, root)? });
        }
        let tables = crate::sections::constructors(u, root).map_err(|e| format!("unresolved constructors: {e}"))?;
        let ctors = tables.into_iter().map(|(def, a)| u.thunk_slot(a).ok_or_else(|| format!("constructor {def:?} is not a slot")))
            .collect::<Result<_, _>>()?;
        Ok(Self { main, lang, ctors })
    }

    // The host's constructor walker selects Mach-O, COFF or ELF at build
    // time. A target session always reads ELF initializer relocations. Any
    // sections from the provided libraries already belong to the resident.
    fn linux_ctors(u: &mut Unit, root: u32) -> Result<Vec<u32>, String> {
        use crate::syms::SymKind;
        let mut linked = vec![false; u.prog.crates.len()];
        let mut todo = vec![root];
        while let Some(k) = todo.pop() {
            let c = &u.prog.crates[k as usize];
            if c.proc_macro || std::mem::replace(&mut linked[k as usize], true) { continue; }
            todo.extend(c.deps.iter().map(|d| d.1));
        }
        for &(k, _) in &u.provided { linked[k as usize] = false; }
        let mut tables = Vec::new();
        for &d in &crate::sections::section_statics(&u.prog).1 {
            if !linked[u.prog.def(d).krate as usize] { continue; }
            let Some((name, None)) = u.section_place(d) else { continue };
            let order = match name.as_str() {
                ".preinit_array" => (0, 0),
                ".init_array" => (2, 0),
                _ if name.starts_with(".fini_array") || name.starts_with(".ctors") || name.starts_with(".dtors") =>
                    return Err(format!("unsupported target startup section {name}")),
                _ => match name.strip_prefix(".init_array.").and_then(|n| n.parse::<u32>().ok()) {
                    Some(n) => (1, n),
                    None => continue,
                },
            };
            tables.push((order, d));
        }
        tables.sort_unstable();
        let mut slots = Vec::new();
        for (_, d) in tables {
            let invalid = || format!("invalid target constructor table {d:?}");
            let ty = u.tcx.const_ty(&u.prog, d).ok_or_else(invalid)?;
            let element = match u.tcx.tys.kind(ty) { TyKind::Array(t, _) => *t, _ => ty };
            if !matches!(u.tcx.tys.kind(element), TyKind::FnPtr(ps, ..) if u.tcx.tys.list(*ps).is_empty()) {
                return Err(invalid());
            }
            if u.static_addr(d) == 0 {
                return Err(format!("could not evaluate {}: {:?}", u.prog.def_path(d), u.errors.last()));
            }
            let initial = u.snapshot_static_initial(d).and_then(|a| u.syms.data_at(a)).ok_or_else(invalid)?;
            let Some(SymKind::Data(i)) = u.syms.kind(initial.id) else { return Err(invalid()) };
            let words = crate::syms::obj_pointer_words(u, i).ok_or_else(invalid)?;
            if words.len() * 8 != u.layout_of(ty).size as usize { return Err(invalid()); }
            for (_, sym) in words {
                let Some(SymKind::Thunk(id)) = u.syms.kind(sym.id) else { return Err(invalid()) };
                slots.push(id);
            }
        }
        Ok(slots)
    }

    fn include_in_startup(&self, order: &mut Vec<u32>, present: &mut usize) -> bool {
        let mut missing: crate::fxhash::HashSet<_> = self.ctors.iter().copied().chain([self.main]).chain(self.lang).collect();
        for id in &order[..*present] {
            if missing.remove(id) && missing.is_empty() { return false; }
        }
        // Move late installs into the startup prefix. A slot absent from the install
        // trace (e.g. precompiled code) also belongs there when boot calls it directly.
        order.retain(|id| !missing.contains(id));
        let at = *present;
        *present += missing.len();
        let extra = self.ctors.iter().copied().chain([self.main]).chain(self.lang).filter(|id| missing.remove(id));
        order.splice(at..at, extra);
        true
    }
}

impl Unit {
    /// Previously observed calls, before any unobserved reachable bodies.
    pub fn observed_startup(&self) -> &[u32] {
        &self.start_order[..self.observed_startup_len.min(self.start_order.len())]
    }

    pub(crate) fn attach_startup_cache(&mut self, c: crate::cache::Cache) -> CacheAttachStats {
        let stats = CacheAttachStats { code_stores: c.stats.code_stores, index_entries: c.stats.index_entries, manifest_valid: c.startup_manifest_valid() };
        CODE_CACHE_EMPTY.store(c.stats.code_stores == 0, Ordering::Relaxed);
        self.set_cache(c);
        stats
    }

    /// An embedded app can have callbacks reached through host code alone. Preserve
    /// their observed order, then add the primary walk without absorbing child apps.
    pub(crate) fn primary_image_order(&self, present: usize) -> (Vec<u32>, usize) {
        let present = present.min(self.start_order.len());
        // A base borrowing a twin's body has no separate install event. Keep
        // its identity for verified callers and host callbacks using its thunk.
        let roots = self.start_order[..present].iter().chain(&self.primary_reached).copied();
        let mut borrowed = roots.clone().filter_map(|id| match *self.fns[id as usize].key() {
            FnKey::Plain(b) if self.fns[b as usize].is_borrowed() => Some(b),
            _ => None,
        }).peekable();
        if self.primary_reached.is_empty() && borrowed.peek().is_none() {
            return (self.start_order.clone(), present);
        }
        let mut order = Vec::with_capacity(self.start_order.len().max(self.primary_reached.len()));
        let mut seen = vec![false; self.fns.len()];
        let mut first = |&id: &u32| !std::mem::replace(&mut seen[id as usize], true);
        order.extend(roots.chain(borrowed).filter(&mut first));
        let count = order.len();
        order.extend(self.start_order[present..].iter().copied().filter(first));
        (order, count)
    }

    fn materialize_startup(&mut self, order: &[u32], cursor: &mut usize, primary: bool) -> Result<bool, String> {
        while *cursor < order.len() {
            let id = order[*cursor];
            let f = &self.fns[id as usize];
            let recover = f.is_borrowed() || f.alias_of().is_some() && matches!(*f.key(), FnKey::Glue(GLUE_DROP, _));
            if recover {
                crate::cache::Cache::materialize_startup_slot(self, id, primary)?;
            }
            *cursor += 1;
            if (recover || *cursor % 256 == 0) && writer_gives_way() {
                return Ok(false);
            }
        }
        Ok(true)
    }

    // The cache opener identifies the selected binary even when a host only
    // knows its package directory, which can contain several binary targets.
    pub(crate) fn primary_startup_root(&self, fallback: u32) -> Result<u32, String> {
        let c = self.cache.as_ref().ok_or("no disk cache attached")?;
        if fallback as usize >= self.prog.crates.len() { return Err(format!("invalid root crate {fallback}")); }
        let root = c.boot_root.unwrap_or(fallback);
        if root as usize >= self.prog.crates.len() { return Err(format!("invalid root crate {root}")); }
        Ok(root)
    }
}

/// Whether the code window has room to build apps nobody has opened: what is left is half as much
/// again as `Unit::code_lean` keeps. Their code is never freed, and the apps that are opened, the
/// rebuilds of hot code and live edits take theirs from the same window.
///
/// # Safety
/// `up` is a live unit.
pub unsafe fn prewarm_code_room(up: *mut Unit) -> bool {
    let u = &*up;
    let first = u.first_room();
    !u.lean_now() && u.code_end.saturating_sub(u.code_next.load(Ordering::Relaxed)) >= first + first / 2
}

/// Include the native startup calls and observed callbacks as roots of the
/// primary reachability walk. Resolving their identities requires the front
/// only while preparing the cache.
///
/// # Safety
/// The embedded unit must be live and hydrated. Call off the owner.
pub unsafe fn primary_prewarm_roots(up: *mut Unit, main: u32) -> Result<Vec<u32>, String> {
    owner::call(owner::Class::Program, || {
        let u = &mut *up;
        if main as usize >= u.fns.len() { return Err("unknown primary entry".into()); }
        let FnKey::Inst(def, _) = *u.fns[main as usize].key() else { return Err("invalid primary entry".into()) };
        let root = u.primary_startup_root(u.prog.def(def).krate)?;
        let boot = BootSlots::resolve(u, root)?;
        let mut roots = vec![main];
        if main != boot.main { roots.push(boot.main); }
        roots.extend(boot.lang);
        roots.extend(boot.ctors);
        roots.extend_from_slice(u.observed_startup());
        Ok(roots)
    })
}

/// Keep the completed graph for the first seal and subsequent tier refreshes.
/// A stopped or failed walk must never replace it. Returns the graph it
/// replaces, which the caller restores when the walk's seal is refused.
///
/// # Safety
/// The unit must be live and the slots from a successful walk of this unit.
pub unsafe fn retain_primary_prewarm(up: *mut Unit, reached: Vec<u32>) -> Vec<u32> {
    owner::call(owner::Class::Program, || std::mem::replace(&mut (*up).primary_reached, reached))
}

/// Embedded hosts don't have the command-line run monitor. Drain their backlog in
/// bounded owner turns, taking the write plan in the last turn so an install can't
/// slip between the drain and the manifest. The caller keeps the unit alive.
pub(crate) unsafe fn with_cache_records<R>(up: *mut Unit, finish: impl FnOnce(&mut Unit) -> R) -> R {
    cache_record_batches(up, CacheDrain::Load, finish)
}

/// Drain a resident's deferred builds in background turns. The final turn
/// takes the snapshot before another caller can install a new body.
///
/// # Safety
/// Call off the owner with a live, pinned unit until the last turn returns.
pub(crate) unsafe fn with_background_cache_records<R>(up: *mut Unit, finish: impl FnOnce(&mut Unit) -> R) -> R {
    debug_assert!(!owner::is_owner());
    cache_record_batches(up, CacheDrain::Background, finish)
}

/// Drain the records already queued for a delta. Concurrent tier and
/// speculative installs belong to a future burst.
///
/// # Safety
/// Keep the unit pinned and call off-owner until the last turn returns.
pub(crate) unsafe fn drain_pool_records(up: *mut Unit) {
    debug_assert!(!owner::is_owner());
    cache_record_batches(up, CacheDrain::Queued(None), |_| ())
}

enum CacheDrain { Load, Background, Queued(Option<u64>) }

unsafe fn cache_record_batches<R>(up: *mut Unit, mut drain: CacheDrain, finish: impl FnOnce(&mut Unit) -> R) -> R {
    let background = !matches!(drain, CacheDrain::Load);
    let mut finish = Some(finish);
    // A background caller can run the encoders itself even with just
    // one core. The owner must never wait for the encoding workers.
    let width = (!owner::is_owner()).then(crate::unit_cache::worker_cores).filter(|&n| background || n > 1);
    loop {
        let _job = width.map(|_| compile_job());
        let mut batch = width.map(crate::cache::pool_record::Batch::new);
        let step = || {
            // SAFETY: the caller pins this unit across all owner turns.
            let u = &mut *up;
            let end = match &mut drain {
                CacheDrain::Queued(tail) => u.queued_record_end(tail),
                _ => usize::MAX,
            };
            // Only a complete drain may finish the deferred constants.
            let more = if end < u.pending_cache_records.len() {
                u.record_cache_through(end, RECORD_BATCH_NS, true, batch.as_mut())
            } else {
                u.flush_cache_batch(RECORD_BATCH_NS, batch.as_mut())
            };
            if more { return None; }
            Some(finish.take().unwrap()(u))
        };
        let done = if background { owner::call(owner::Class::Background, step) } else { owner::load(step) };
        if let Some(result) = done { return result; }
        if let Some(batch) = batch { batch.run(); }
    }
}

/// Embedded hosts have no run monitor to reclaim the walk's scratch state. Hand
/// each batch back off the owner so a UI request waits for at most one step.
///
/// # Safety
/// `up` is the live, hydrated runtime unit. Call off the owner thread.
pub unsafe fn reclaim_for_prewarm(up: *mut Unit) {
    reclaim_compiler(up, false);
}

/// Only an offline producer with every worker joined can keep the
/// collection pinned and reuse its generic checks across waves.
pub(super) unsafe fn reclaim_compiler(up: *mut Unit, keep_front: bool) {
    debug_assert!(!owner::is_owner());
    // Leave room for the immutable image. Keep the inputs of real jobs
    // and of live counters, without retaining speculative inline trees.
    let parked = if TIER_UNIT.load(Ordering::Acquire) == up {
        COUNTING.lock().unwrap_or_else(|e| e.into_inner()).iter()
            .filter_map(|e| (e.parked && !e.credited).then_some(e.id)).collect()
    } else { Default::default() };
    let Some(mut sweep) = owner::call(owner::Class::Background, || {
        let u = &*up;
        // The tier queue and in-flight pins belong to the primary unit.
        if u.aux || u.keep_compile_state || !u.prog.session.runtime.settle_drop { return None; }
        if u.cache_target_only {
            // The unlinked backends own their RIR and have joined. Visit the
            // checked bodies from this wave without rescanning every prior
            // slot for installed code and active tier queues.
            return Some(SettleSweep { drops: take_completed_drops(), bodies: u.bodies.keys().copied().collect(),
                phase: SWEEP_BODIES, ..Default::default() });
        }
        Some(SettleSweep { parked, counting_rir_cap: Some(0), ..Default::default() })
    }) else { return };
    let _active = SettleSweepGuard::enter();
    loop {
        let done = owner::call(owner::Class::Background, || sweep.step(up, SETTLE_STEP));
        sweep.drops.release();
        if done { break; }
    }
    // Drain only the initial backlog. New installs need the type side until
    // encoding, so defer memo retirement if they or foreground callers arrived.
    let mut retired = Vec::new();
    cache_record_batches(up, CacheDrain::Queued(None), |u| {
        if u.cache_target_only {
            if let Some(cache) = &mut u.cache { cache.retire_target_keys(); }
        }
        if u.pending_cache_records.is_empty() && !owner::main_waiting() && !owner::program_waiting()
            && !crate::run::capture_running() && !QUIT_SEEN.load(Ordering::Relaxed) {
            let Some(_front) = front_try_write() else { return };
            // An unlinked walk joins every worker before retiring a wave.
            // Release speculative checks so their query values are unpinned.
            if u.cache_target_only {
                u.front.retire_memos();
                u.lay.retire_precompile_closure_history(&u.prog);
            }
            if keep_front {
                debug_assert!(u.cache_target_only);
                u.tcx.precompile_wave_checkpoint(crate::check::check_solver_cap_bytes());
                // Keep checked generic bodies across waves. The next
                // frontier starts with an empty goal cache.
                retired.push(u.tcx.retire_solver_cache());
            }
            // SAFETY: on the owner under an exclusive front. Free the
            // detached name-resolution tables back on the writer thread.
            unsafe { u.prog.detach_caches(&mut retired); }
            if !keep_front {
                u.tcx.retire_settled();
                u.tcx.retire_extra_memos();
            }
        }
    });
    drop(retired);
    if !keep_front { crate::memstat::release_unused_heap_pages(); }
}

// A manifest can yield to a foreground request or to an unindexed spill.
// The embedded writer has no run monitor to reopen the latter for its retry.
unsafe fn resume_manifest(up: *mut Unit) {
    let dir = owner::call(owner::Class::Program, || {
        (&*up).cache.as_ref().map(|cache| cache.dir().to_owned())
    });
    if let Some(dir) = dir { crate::cache::open_written(&dir); }
    std::thread::sleep(std::time::Duration::from_millis(2));
}

/// Writes a flush off the owner, which then reads what was written in place of what it held.
unsafe fn write_flush(up: *mut Unit, write: impl FnOnce() -> Result<usize, String>) -> Result<usize, String> {
    let written = write();
    owner::call(owner::Class::Program, || {
        if let Some(cache) = (*up).cache.as_mut() { cache.adopt_flush(); }
    });
    written
}

/// Records unit `up`'s primary startup manifest (`root` if no boot root was specified) in install
/// order and writes every pending cache entry to the stores.
///
/// # Safety
/// `up` is a live unit with a disk cache attached; called off the owner thread.
pub unsafe fn record_startup_and_flush(up: *mut Unit, root: u32) -> Result<CacheFlushStats, String> {
    record_startup_and_flush_forced(up, root, false)
}

/// Refresh the image even when tier replacements are below the ordinary rewrite threshold.
/// Safety requirements are the same as for `record_startup_and_flush`.
pub unsafe fn record_startup_and_flush_forced(up: *mut Unit, root: u32, force_image: bool) -> Result<CacheFlushStats, String> {
    record_startup_and_flush_with_mode(up, root, force_image, force_image)
}

/// Flushes the startup manifest, optionally forcing an image rewrite even below the small
/// pre-present rewrite threshold while keeping the observed `present` window.
/// Safety requirements are the same as for `record_startup_and_flush`.
pub unsafe fn record_startup_and_flush_with_mode(up: *mut Unit, root: u32, force_image: bool, force_rewrite: bool) -> Result<CacheFlushStats, String> {
    let _writer = embedded_writer();
    let mut startup = None;
    let mut cursor = 0;
    let (manifest_slots, plan) = record_in_steps(up, |u, gives_way| {
        u.fold_linked_copies();
        let root = u.primary_startup_root(root)?;
        let (order, present) = startup.get_or_insert_with(|| {
            // Keep the observed window even after a late upgrade. Only a
            // completed primary walk extends it beyond that window.
            let observed = if force_image {
                ORDER_AT_PRESENT.load(Ordering::Relaxed).max(u.observed_startup_len)
            } else { u.start_order.len() };
            u.observed_startup_len = observed.min(u.start_order.len());
            let (mut order, mut present) = u.primary_image_order(u.observed_startup_len);
            // A library or an unsupported entry can still persist its ordinary
            // code cache. The snapshot writer reports why it cannot seal one.
            let added = BootSlots::resolve(u, root).is_ok_and(|slots| slots.include_in_startup(&mut order, &mut present));
            if added || force_image || force_rewrite {
                if let Some(c) = u.cache.as_mut() { c.force_image_rebuild(); }
            }
            (order, present)
        });
        if !u.materialize_startup(&order[..*present], &mut cursor, true)? { return Ok(None); }
        let Some(mut c) = u.cache.take() else { return Err("no disk cache is attached".to_string()) };
        let recorded = c.record_manifest(u, root, order, *present, gives_way);
        if !recorded {
            u.cache = Some(c);
            return Ok(None);
        }
        let plan = c.take_manifest_flush();
        u.cache = Some(c);
        Ok(Some((order.len(), plan)))
    })?;
    Ok(CacheFlushStats { manifest_slots, flushed: write_flush(up, plan)? })
}

/// Records a startup manifest for crate `root` covering the explicit slot list `slots` (for
/// example, a pre-warmed app's reached O3 slots) and flushes every pending cache entry to the
/// stores without disturbing the primary booted app's startup manifest state when `root` differs.
///
/// # Safety
/// `up` is a live unit with a disk cache attached; called off the owner thread.
pub unsafe fn record_slots_manifest_and_flush(up: *mut Unit, root: u32, slots: &[u32]) -> Result<CacheFlushStats, String> {
    let _writer = embedded_writer();
    let mut order: Vec<u32> = Vec::with_capacity(slots.len());
    let mut seen = crate::fxhash::HashSet::default();
    seen.reserve(slots.len());
    for &id in slots {
        if seen.insert(id) {
            order.push(id);
        }
    }
    let mut cursor = 0;
    let (manifest_slots, plan) = record_in_steps(up, |u, gives_way| {
        u.fold_linked_copies();
        if !u.materialize_startup(&order, &mut cursor, false)? { return Ok(None); }
        let Some(mut c) = u.cache.take() else { return Err("no disk cache is attached".to_string()) };
        if !c.covers_crate(root) {
            u.cache = Some(c);
            return Err(format!("crate {root} is not registered in the disk cache"));
        }
        let secondary = c.manifest_root().is_some_and(|r| r != root);
        let saved = secondary.then(|| c.take_manifest_state());
        c.force_image_rebuild();
        let recorded = c.record_manifest(u, root, &order, order.len(), gives_way);
        if let Some(saved) = saved {
            c.restore_manifest_state(saved);
        }
        if !recorded {
            u.cache = Some(c);
            return Ok(None);
        }
        let plan = c.take_manifest_flush();
        u.cache = Some(c);
        Ok(Some((order.len(), plan)))
    })?;
    Ok(CacheFlushStats { manifest_slots, flushed: write_flush(up, plan)? })
}

/// Loads crate `root`'s recorded startup manifest (if present in the attached disk cache) and
/// prelinks any uncompiled slots into unit `up` without disturbing already-compiled slots or
/// the primary booted app's manifest state.
///
/// # Safety
/// `up` is a live unit; called off the owner thread.
pub unsafe fn prelink_crate_startup(up: *mut Unit, root: u32) -> PrelinkStats {
    if up.is_null() {
        return PrelinkStats::default();
    }
    let _state = manifest_state();
    let snapshot = owner::load(|| {
        let c = (*up).cache.as_mut()?;
        if !c.covers_crate(root) { return None; }
        Some((c.get(), front_epoch(), patch_epoch(), c.manifest_read(root)?))
    });
    let Some((cache, front, patch, read)) = snapshot else { return PrelinkStats::default() };
    let Some(install) = read.load() else { return PrelinkStats::default() };
    let prepared = owner::load(|| {
        let c = (*up).cache.as_mut()?;
        if c.get() != cache || front_epoch() != front || patch_epoch() != patch { return None; }
        let secondary = c.manifest_root().is_some_and(|r| r != root);
        let saved = secondary.then(|| c.take_manifest_state());
        install(c);
        if !c.startup_manifest_valid() {
            if let Some(saved) = saved { c.restore_manifest_state(saved); }
            return None;
        }
        Some(saved)
    });
    let Some(saved) = prepared else { return PrelinkStats::default() };
    let stats = prelink_startup_unit(up);
    if let Some(saved) = saved {
        owner::load(|| {
            if let Some(c) = (&mut *up).cache.as_mut() {
                c.restore_manifest_state(saved);
            }
        });
    }
    stats
}

pub(crate) fn snapshot_foreign_addr(name: &str) -> Option<u64> {
    if name.as_bytes().contains(&0) { return None; }
    lookup_interposer(name).or_else(|| loader_symbol(name.as_bytes()).map(|p| p as u64))
        .or_else(|| crate::run::native_definition(name)).or_else(|| process_symbol(name))
}

/// Number of pre-present image slots with a tier replacement, including records
/// already queued by the tier workers when the owner handles this call. The unit must be live.
pub unsafe fn startup_tier_upgrades(up: *mut Unit) -> usize {
    with_cache_records(up, |u| {
        u.cache.as_ref().map_or(0, |c| c.startup_tier_upgrades())
    })
}

pub fn tier_queue_busy() -> bool {
    let s = crate::postframe::live_snapshot();
    s.o2_queued != 0 || s.o2_active != 0 || s.o3_queued != 0 || s.o3_active != 0
}

/// What unit `up`'s next flush writes of its app's store in the code pool. None: its flushes write
/// only the cache's own stores.
///
/// # Safety
/// `up` is a live unit; called off the owner thread.
pub unsafe fn pool_write(up: *mut Unit) -> Option<crate::cache::pool_live::StoreWrite> {
    owner::call(owner::Class::Program, || (&*up).cache.as_ref()?.store_write())
}

/// Writes every pending cache entry of unit `up` to the stores (no manifest).
///
/// # Safety
/// `up` is a live unit; called off the owner thread.
pub unsafe fn flush_disk_cache(up: *mut Unit) -> Result<usize, String> {
    let _writer = embedded_writer();
    let flush = with_manifest_records(up, |u| u.cache.as_mut().map(|c| c.take_live_flush()));
    flush.map_or(Ok(0), |write| write_flush(up, write))
}

pub unsafe fn prelink_startup_report(up: *mut Unit) -> PrelinkReport {
    // (--check-first: every slot passes the borrow checker before its first code, cached or not)
    let enabled = !CHECK_FIRST.load(Ordering::Relaxed)
        && !std::env::var_os("RELAX_PRELINK").is_some_and(|v| v == "0");
    let source = if enabled {
        owner::load(|| {
            let c = (&*up).cache.as_ref()?;
            if c.mode == crate::cache::Mode::Verify || !c.startup_manifest_valid() { return None; }
            c.prelink_source()
        })
    } else { None };
    let mut boot = Vec::new();
    let prelink = source.map(|source| source.decode(&mut boot));
    let (report, notes) = owner::load(|| {
        let mut n = 0;
        let mut notes = Vec::new();
        let valid = enabled && (&*up).cache.as_ref().is_some_and(|c| c.mode != crate::cache::Mode::Verify && c.startup_manifest_valid());
        if valid { PRELINKED_ORDER[0].store((&*up).start_order.len(), Ordering::Relaxed); }
        if let Some(prelink) = prelink.filter(|_| valid) {
            let options = (&*up).prog.session.clone().options.clone();
            let gandalf = crate::borrowck::lazy::gandalf_enabled(&options);
            let guard_live = options.live && !relax_backend::stats::opt_off(&options, "-guard");
            // the program's own files, scanned once for every block (a static's initializer
            // between the blocks may open more: their flags are added before the next block)
            let mut own_files = PrelinkCopyBatch::compute_own_files(&*up, guard_live);
            n = prelink(&mut *up, &mut |u, mut batch| {
                let orig_len = batch.slots.len();
                batch.slots.retain(|s| !u.fns[s.id as usize].is_compiled());
                if batch.slots.is_empty() { return; }
                let t_start = wall_ns();
                // Reachability may read the tables. Finish it before taking the write lock.
                if RT_ANY.load(Ordering::Acquire) {
                    for s in &batch.slots {
                        let _as = code_as(image_code_kind(s));
                        realtime_installed(u, s.id, batch.refs_of(s), std::panic::Location::caller());
                    }
                }
                let t_rt = wall_ns();
                u.code.write().unwrap_or_else(|e| e.into_inner())
                    .install_prelinked_batch(&batch, orig_len == batch.slots.len(), &u.fns);
                let t_index = wall_ns();
                let count = batch.slots.len();
                // The entire block is indexed before any table word can point into it.
                crate::zone_alloc::kept_with(|| u.start_order.reserve(batch.slots.len()));
                if guard_live && u.prog.file_paths.len() > own_files.len() {
                    let from = own_files.len();
                    own_files.resize(u.prog.file_paths.len(), false);
                    PrelinkCopyBatch::extend_own_files(u, &mut own_files, from);
                }
                let now_unix_ns = Unit::first_code_timestamp();
                let order_open = !FIRST_PRESENT.load(Ordering::Acquire) || wall_ns() < ORDER_UNTIL_NS.load(Ordering::Relaxed);
                let perf = perf_map_on();
                let trace = crate::cache::trace_on();
                let copy_batch = PrelinkCopyBatch::new_with_files(u, guard_live, &own_files);
                let flags = crate::jit::PublishFlags::of(u);
                if fused_publish_ok(u, &batch.slots, perf, trace, flags) {
                    let up = u as *mut Unit;
                    let ft = publish_prelinked_fused(up, &mut batch, copy_batch, &mut notes, gandalf, now_unix_ns, order_open);
                    if crate::run::VERBOSE.load(Ordering::Relaxed) && std::env::var_os("RELAX_BOOT_TRACE").is_some() {
                        let ms = |a: u64, b: u64| b.saturating_sub(a) as f64 / 1e6;
                        eprintln!("relax cache: prelink install of {} slots (fused): real-time {:.1} ms, code index {:.1} ms, serial notes {:.1} ms (slots {:.1}, copies {:.1}, batches {:.1}; O2 {}, provisional {}), publish+arm {:.1} ms, hot twins {} {:.1} ms, stubs {} armed {:.1} ms",
                            count, ms(t_start, t_rt), ms(t_rt, t_index), ft.serial as f64 / 1e6, ft.serial_parts[0] as f64 / 1e6, ft.serial_parts[1] as f64 / 1e6, ft.serial_parts[2] as f64 / 1e6, ft.o2, ft.provisional, ft.publish as f64 / 1e6,
                            ft.twins_n, ft.twins as f64 / 1e6, ft.armed, ft.stubs as f64 / 1e6);
                    }
                    return;
                }
                let st = publish_prelinked_serial(u, batch, copy_batch, &mut notes, gandalf, now_unix_ns, order_open, perf, trace, flags);
                if crate::run::VERBOSE.load(Ordering::Relaxed) && std::env::var_os("RELAX_BOOT_TRACE").is_some() {
                    let ms = |a: u64, b: u64| b.saturating_sub(a) as f64 / 1e6;
                    let ns = |d: u64| d as f64 / 1e6;
                    eprintln!("relax cache: prelink install of {} slots: real-time {:.1} ms, code index {:.1} ms, publish {:.1} ms, copies {:.1} ms, O2 {} {:.1} ms, provisional {} {:.1} ms, hot twins {} {:.1} ms, arm {} {:.1} ms",
                        count, ms(t_start, t_rt), ms(t_rt, t_index), ns(st.publish), ns(st.copies), st.o2_n, ns(st.o2),
                        st.provisional_n, ns(st.provisional), st.twins_n, ns(st.twins), st.armed, ns(st.arm));
                }
            });
        }
        if valid { PRELINKED_ORDER[1].store((&*up).start_order.len(), Ordering::Relaxed); }
        let (has_startup_image, image_rewrite, stats) = (&*up).cache.as_ref()
            .map_or((false, false, None), |c| (c.has_startup_image(), c.image_rewrite(), Some(c.stats.clone())));
        (PrelinkReport { prelinked: n, has_startup_image, image_rewrite, stats }, notes)
    });
    // the background borrow checker learns of them after the start (each note computes a
    // verdict key: per slot work the start does not wait for)
    if !notes.is_empty() {
        struct P(*mut Unit);
        unsafe impl Send for P {}
        let p = P(up);
        { let _k = crate::zone_alloc::kept();
        let _ = crate::run_threads::spawn("run-prelink-notes", move || { let _z = crate::zone_alloc::compiler_thread();
            let p = p;
            let up = p.0;
            set_worker(true);
            while startup_phase() || !FIRST_PRESENT.load(Ordering::Acquire) && wall_ns() < ORDER_UNTIL_NS.load(Ordering::Relaxed) {
                if SPEC_STOP.load(Ordering::SeqCst) {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            for chunk in notes.chunks(256) {
                if SPEC_STOP.load(Ordering::SeqCst) {
                    return;
                }
                owner::publish(|| {
                    for &id in chunk {
                        (&mut *up).note_first_borrowck(id, None);
                    }
                });
            }
        });
        }
    }
    report
}

// ------------------------------------------------------------ pipelined lazy compile
//
// A slot's compile has a front end (type check, lower, the inline candidates' RIR) that needs
// the unit lock, and a back end (inlining, optimisation, code generation) that works on a
// snapshot (`Prep`) and needs no lock. compile_split runs the back end unlocked, so other
// threads' front ends overlap it.
//
// Speculation: when a slot gets code, its direct callees that remain calls are queued
// (depth 1; their callees depth 2, up to RELAX_SPEC_DEPTH). Worker threads build them with
// compile_split, taking the lock only while nobody waits for it (lock_bg), and keep the
// code in `FnEntry::spec`. The first call installs it (compile_slot_locked). A call that
// meets a build still in flight waits for it instead of building twice. Code built ahead
// and never called is the waste (RELAX_COMPILE_REPORT column `spec`: 1 unused, 2 used).

pub enum Split {
    Installed(u64),
    Spec,
    Failed(String),
    /// a live patch landed while the back end ran: build again
    Restart,
}

/// The program presented a frame (`relax_first_present`): it is an app, never a batch program.
pub(crate) fn presented() -> bool {
    FIRST_PRESENT.load(Ordering::Acquire)
}

/// Whether the program was taken for a batch program (`batch_program`), or never presents a frame
/// (startup_main of a test harness or a program without the platform): no first present will come.
pub(crate) fn past_startup_headless() -> bool {
    HEADLESS.load(Ordering::Acquire)
}

/// Past startup: the first present, or the main of a headless program. Tier-up (O3 burst workers, O2
/// full builds, prebuilt callees) and the cheapest-code rule for lazy compiles follow it.
pub(crate) fn past_startup() -> bool {
    FIRST_PRESENT.load(Ordering::Acquire) || HEADLESS.load(Ordering::Acquire)
}

pub(crate) fn live_needs_present(needs_present: bool) {
    LIVE_NEEDS_PRESENT.store(needs_present, Ordering::Release);
}

/// A program that links makepad_platform takes live edits only after its first present, or once it
/// is a batch program; the quiet release of a headless start (startup_main) admits them only for
/// other programs.
pub(crate) fn live_startup_done() -> bool {
    FIRST_PRESENT.load(Ordering::Acquire)
        || LIVE_STARTUP_DONE.load(Ordering::Acquire) && !LIVE_NEEDS_PRESENT.load(Ordering::Acquire)
}

pub fn prelinked_start() {
    PRELINKED_START.store(true, Ordering::Release);
}

/// The watcher takes edits (reload.rs). Its gate holds them for the startup's speed only, not
/// for correctness: a patch is correct beside the program's compiles (a build whose snapshot
/// predates a patch is dropped, PATCH_EPOCH; installs hold the unit lock), as a live test
/// session's edits from its first moment show. Past the startup (live_startup_done: the first
/// present, or a cold start's 2 s of quiet) it is open; a program that takes edits without a
/// present opens it at once on a warm start, whose startup image is installed, while no demand
/// compile is in flight or queued for the owner (a cold start has no such event: it keeps the
/// quiet).
pub(crate) fn live_edits_open() -> bool {
    live_startup_done()
        || PRELINKED_START.load(Ordering::Acquire)
            && HEADLESS.load(Ordering::Acquire)
            && !LIVE_NEEDS_PRESENT.load(Ordering::Acquire)
            && DEMAND_COMPILES.load(Ordering::SeqCst) == 0
}

/// A program that never presents (no makepad_platform, or a batch program) reached the point a
/// present marks for an app: its startup went quiet (live_startup_done). Its warm record (crate
/// records and front graph, then the collected program: run.rs's mid-run writer) is written from
/// here, on the writers' threads, as an app's is after its first present, not only at its exit.
pub(super) fn headless_started() {
    if !FIRST_PRESENT.load(Ordering::Acquire) && live_startup_done() {
        let _ = QUIET_START_NS.compare_exchange(0, wall_ns().max(1), Ordering::AcqRel, Ordering::Relaxed);
        crate::store::note_checks("by the start's end");
        // A live test session's start ends at its first pass, whose first_test_pass_done wakes the
        // startup thread here while it starts the same write: one cause, one name, whichever of
        // the two writes them.
        crate::cache::start_deferred_front(if FIRST_TEST_PASS.load(Ordering::Acquire) { "the first test pass" } else { "a quiet start" });
    }
}

/// The program's start ended: its first present, or a program that never presents went quiet.
pub(crate) fn started() -> bool {
    FIRST_PRESENT.load(Ordering::Acquire) || QUIET_START_NS.load(Ordering::Acquire) != 0
}

/// The startup manifest's window has closed (run.rs's mid-run writer records it from here): the
/// start ended and the installs of its first seconds are in (ORDER_UNTIL_NS). A live test session's
/// window closes at its first pass (first_test_pass_done), as an app's at its first present: its
/// quiet start can come in a quiet stretch of its tests, and a manifest recorded there missed what
/// the rest of the pass ran (40503 slots of a cold pass's 69285, 11-19).
pub(crate) fn manifest_window_closed() -> bool {
    started()
        && wall_ns() >= ORDER_UNTIL_NS.load(Ordering::Relaxed)
        && (!LIVE_TESTS.load(Ordering::Acquire) || FIRST_TEST_PASS.load(Ordering::Acquire))
}

pub(crate) fn open_manifest_window() {
    // A one-shot harness records through the last test. quit_mark closes the window.
    let until = if test_harness_mode() { u64::MAX } else { wall_ns() + 5_000_000_000 };
    ORDER_UNTIL_NS.store(until, Ordering::Relaxed);
}

pub(crate) fn close_manifest_window() {
    ORDER_UNTIL_NS.fetch_min(wall_ns(), Ordering::Relaxed);
}

pub(crate) fn live_tests_session(on: bool) {
    LIVE_TESTS.store(on, Ordering::Release);
}

/// When the program's start ended (wall_ns): its first present, or a program that never presents
/// went quiet (QUIET_START_NS); 0 before.
pub(crate) fn started_ns() -> u64 {
    match FIRST_PRESENT_NS.load(Ordering::Acquire) {
        0 => QUIET_START_NS.load(Ordering::Acquire),
        p => p,
    }
}

/// A program that has not presented and made no demand compile for this long is headless:
/// its startup phase ends (startup_main).
pub(super) const STARTUP_QUIET_NS: u64 = 2_000_000_000;

/// The demand (foreground) compiles' last sign of progress: whether one runs now, and the ns since
/// the last one finished or the open stretch of them began, whichever is later (first_frame: a
/// start that is still compiling is not hung).
pub(crate) fn demand_compile_age() -> (bool, u64) {
    let running = DEMAND_COMPILES.load(Ordering::SeqCst) != 0;
    let last = DEMAND_LAST.load(Ordering::SeqCst).max(if running { DEMAND_SINCE.load(Ordering::SeqCst) } else { 0 });
    (running, wall_ns().saturating_sub(last))
}

/// What is left (ns) of the quiet that counts from `from` (a `wall_ns`): 0 once no demand compile
/// has run for STARTUP_QUIET_NS, nor main waited for the JIT's own work before its program (MainHeld).
pub(crate) fn quiet_left(from: u64) -> u64 {
    let held = MAIN_HELD.load(Ordering::SeqCst);
    if DEMAND_COMPILES.load(Ordering::SeqCst) != 0 || held == u64::MAX {
        return STARTUP_QUIET_NS;
    }
    STARTUP_QUIET_NS.saturating_sub(wall_ns().saturating_sub(DEMAND_LAST.load(Ordering::SeqCst).max(from).max(held)))
}

/// Main waits for the JIT's own work before its program runs: no quiet start counts meanwhile,
/// and the quiet counts from the wait's end. A live test session went quiet 2 s into its cold
/// 20 s dependency check, before its test ran: its startup manifest was recorded empty, and the
/// session, ended by a signal as sessions are, never wrote another, so the next session started
/// with no manifest to prelink (11-19).
pub(crate) struct MainHeld;

impl MainHeld {
    pub(crate) fn new() -> Self {
        MAIN_HELD.store(u64::MAX, Ordering::SeqCst);
        MainHeld
    }
}

impl Drop for MainHeld {
    fn drop(&mut self) {
        MAIN_HELD.store(wall_ns(), Ordering::SeqCst);
    }
}

/// A live test session's first pass is done (harness_live::complete), its present: the boot's
/// deferred records are written from here when no demand compile is in flight, as an app's are
/// after its first present. A session ends by a signal, which no exit writer survives, and its
/// quiet start (headless_started) came only once it had sat idle long enough. With a compile
/// still in flight the start's end (headless_started, which this wakes at once) writes them. Its
/// start ends here too (startup_main), and its startup manifest's window closes
/// (manifest_window_closed): the manifest is recorded now, as an
/// app's is after its first frame, not 2 s of idle later (a session stopped in between left the
/// next one no warm start). A large app's cold session's is on disk 2.1-2.7 s after its verdict (the mid
/// writer's next pass, its record and the spill after it).
pub(crate) fn first_test_pass_done() {
    if DEMAND_COMPILES.load(Ordering::SeqCst) == 0 {
        crate::cache::start_deferred_front("the first test pass");
    }
    close_manifest_window();
    FIRST_TEST_PASS.store(true, Ordering::Release);
    startup_wake();
}

/// The program links the platform and its main went quiet without starting an app
/// (first_frame::watch_app): a batch program. No present will come: it tiers as a program without
/// the platform does, and takes live edits as one.
pub(crate) fn batch_program() {
    HEADLESS.store(true, Ordering::Release);
    live_needs_present(false);
    realtime_resume_urgent();
    tier_wake_all();
    headless_started();
}

pub fn begin_startup_phase() {
    if std::env::var("RELAX_STARTUP_PHASE").map_or(true, |v| v != "0") {
        STARTUP_PHASE.store(1, Ordering::Release);
    }
}

pub(super) fn startup_phase() -> bool {
    STARTUP_PHASE.load(Ordering::Acquire) == 1
}

/// Only the live primary front shares the program's empty store and owner const drain.
pub(super) fn cold_start_front(f: &FrontShared) -> bool {
    if !startup_phase() || past_startup() || !CODE_CACHE_EMPTY.load(Ordering::Relaxed)
        || !pipelined() || f.linked_start.load(Ordering::Relaxed) { return false; }
    let up = f.unit.load(Ordering::Acquire);
    !up.is_null() && up == SPEC_UNIT.load(Ordering::Acquire)
}

/// One hop on the ordinary return path. Take the normal edge of an invoke, never
/// its cleanup. A loop and repeated calls each queue a given slot at most once.
pub(super) fn startup_calls(u: &mut Unit, id: u32, func: &relax_backend::rir::Func, skip: &[u32]) {
    use relax_backend::rir::{Callee, Inst, Term};
    if !cold_start_front(&u.front) || CHECK_FIRST.load(Ordering::Relaxed)
        || !u.front.ahead_enabled || !ahead_policy().spec_calls
        || spec_depth_max(&u.session.options) == 0 || !queue::takes_jobs() || manifest_install_stopped()
        || u.aux || u.staging || u.web_target || u.aot_target || u.session.options.no_codegen
        || matches!(u.fns[id as usize].key(), FnKey::Ctfe(_)) { return; }
    let mut cold = cold_blocks(u, func);
    let mut alternates = Vec::new();
    let mut block = 0usize;
    let mut jobs = Vec::new();
    while block < cold.len() {
        if cold[block] {
            let Some(other) = alternates.pop() else { break };
            block = other;
            continue;
        }
        cold[block] = true;
        let b = &func.blocks[block];
        for inst in &b.insts {
            let Inst::Call(Callee::Fn(c), _, _) = inst else { continue };
            if *c == id || skip.contains(c) { continue; }
            let f = &u.fns[*c as usize];
            if f.is_compiled() || f.is_inflight(Ordering::Acquire) || f.is_building()
                || f.meta().spec_depth <= 1 || f.meta().spec.is_some() || f.meta().build_err.is_some() { continue; }
            match f.key() {
                FnKey::Inst(d, _) if matches!(u.prog.def(*d).kind, DefKind::Fn | DefKind::AssocFn) => {}
                FnKey::Closure(file, ce, parent) if u.has_body(*parent, *file) && !u.tcx.coroutines.contains(&(*file, *ce)) => {}
                _ => continue,
            }
            if reserve_startup_spec(*c) { jobs.push(AheadWork::StartupSpec(*c)); }
        }
        block = match b.term {
            Term::Jump(t) | Term::Invoke(t, _) => t as usize,
            Term::Branch(_, t, f) | Term::BranchCmp(_, t, f) => {
                if cold[t as usize] { f as usize } else {
                    if !cold[f as usize] { alternates.push(f as usize); }
                    t as usize
                }
            }
            _ => if let Some(other) = alternates.pop() { other } else { break },
        };
    }
    if !jobs.is_empty() {
        STARTUP_SPEC_QUEUED.fetch_add(jobs.len() as u64, Ordering::Relaxed);
        queue::ahead_found(&u.front, jobs);
    }
}

/// A staged caller becomes a root only once demand installed it.
pub(super) fn startup_taken(u: &mut Unit, id: u32) {
    let f = &u.fns[id as usize];
    if cold_start_front(&u.front) && f.meta().spec_state == 2 && f.is_compiled()
        && f.meta().build_err.is_none() && startup_spec_used(id) {
        if let Some(rir) = f.meta().rir.clone() {
            startup_calls(u, id, &rir, &[]);
        }
    }
}

/// A build for a program thread (not a speculative or tier-up worker's) past startup (the first
/// present, or a headless program's main).
/// Its lazy compiles are built as the startup's are (baseline code, no inline candidates but Relax
/// core's tiniest; hot code tiers up as startup code does): the cheapest code that runs, so a
/// first call -- a cold load's burst, or code a warm launch never ran before -- costs the least
/// wait (JITLOOP-B: the warm start hides such compiles, it does not chase them to zero).
pub(super) fn ahead_foreground() -> bool {
    let class = if owner::is_owner() { owner::serving().0 } else { owner::Class::Program };
    past_startup() && class == owner::Class::Program && !IS_WORKER.try_with(|w| w.get()).unwrap_or(false)
}

/// O3 waits for the startup's release: a headless program's never does (startup_main).
pub(super) fn startup_holds_tier1() -> bool {
    matches!(STARTUP_PHASE.load(Ordering::Acquire), 1 | 2) && !HEADLESS.load(Ordering::Acquire)
}

pub(super) fn defer_startup_root(up: *mut Unit, id: u32, depth: u8) -> bool {
    if !startup_phase() {
        return false;
    }
    let mut q = STARTUP_ROOTS.lock().unwrap();
    if !startup_phase() {
        return false;
    }
    crate::zone_alloc::kept_with(|| q.push((up as usize, id, depth)));
    true
}

/// Whether the program has presented its first frame (the boot screen goes away then).
pub fn first_present_seen() -> bool { FIRST_PRESENT.load(Ordering::Acquire) }

/// A GUI embedder that guarantees a present can hold startup past the normal quiet period.
pub fn set_startup_awaits_present(wait: bool) {
    STARTUP_AWAITS_PRESENT.store(wait, Ordering::Release);
}

/// RELAX_SOLVER_WORK_TRACE in a run that never presents a frame: the counts at its end.
pub(crate) fn solver_work_report_at_exit() {
    if !FIRST_PRESENT.load(Ordering::Acquire) {
        crate::solver_work::report();
        relax_types::next_solver::search_graph::goal_hist_report();
    }
}

/// The program enters `app_main!`'s entry (platform): it is an app, whose first frame has a
/// deadline from here.
pub extern "C" fn relax_app_main() {
    crate::jit::host_boundary("relax_app_main", crate::first_frame::app_started)
}

/// The platform's first-present report to a launcher (`--report-to`), written by the loader: 1
/// when it wrote the lines (the platform then skips its own write), 0 when the platform is to
/// report as it always did (`run::report_present`). Called before `relax_first_present`, on the
/// presenting thread; it compiles nothing and asks the owner for nothing.
pub extern "C" fn relax_report_present() -> u32 {
    crate::jit::host_boundary("relax_report_present", || crate::run::report_present() as u32)
}

/// Notify the loader that the application or its embedder presented a frame.
pub extern "C" fn relax_first_present() {
    crate::jit::host_boundary("relax_first_present", move || {
        crate::domain::first_present();
        if !FIRST_PRESENT.swap(true, Ordering::AcqRel) {
            FIRST_PRESENT_NS.store(wall_ns(), Ordering::Release);
            queue::mark_present();
            crate::first_frame::presented();
            if EXEC_CHECK.load(Ordering::Relaxed) {
                exec_check_now("first frame");
            }
            crate::store::note_checks("by the start's end");
            crate::postframe::wake_image_window();
            // the queue holds O3 until the present
            tier_wake_all();
            for i in 0..8 { AHEAD_AT_PRESENT[i].store(AHEAD_STATS[i].load(Ordering::Relaxed), Ordering::Relaxed); }
            owner::pure_mark_present();
            if crate::run::VERBOSE.load(Ordering::Relaxed) {
                eprintln!("{}", crate::postframe::before_present_line(wall_ns().saturating_sub(crate::run::main_start_wall())));
            }
            startup_spec_report();
            crate::solver_work::report();
            relax_types::next_solver::search_graph::goal_hist_report();
            relax_codegen::exec_census::first_present();
            crate::tcx::Tcx::report_declaration_counters();
            if profile_path().is_some() { crate::exec_profile::first_present(); }
            // the startup manifest's window ends 1 s after the first present at the latest, so the
            // run's warm record is written soon after it (run.rs), not 5 s after main
            if !test_harness_mode() {
                ORDER_UNTIL_NS.fetch_min(wall_ns() + 1_000_000_000, Ordering::Relaxed);
            }
            crate::tui::finish(true);
            crate::tui::print_slowest();
            relax_codegen::fncost::mark("first present");
            // Paired with the fence after mark_ready: if present and attach race,
            // at least one of them must see the other's publication and drain O2_LATER.
            std::sync::atomic::fence(Ordering::SeqCst);
            let up = cur_unit();
            if up.is_null() || unsafe { (*up).hydrate.is_ready() } {
                o2_release_later();
            }
            realtime_resume_urgent();
            if o2_trace() {
                let n = |k: usize| O2_STATS[k].load(Ordering::Relaxed);
                let hit = BASE.lock().map_or(0, |g| g.hit.len());
                eprintln!("relax O2 at first present: {} installed ({:.1} ms worker cpu), {} dropped; main thread waited {:.2} ms in {} unit-lock waits on the O2 worker; {} baseline slots sampled (queued)", n(0), n(1) as f64 / 1e6, n(2), n(3) as f64 / 1e6, n(4), hit);
            }
            relax_codegen::warm::first_present();
            // the boot's crate records and front graph (cold front end: queued, not written, at load)
            crate::cache::start_deferred_front("the first present");
            if let Some(t) = STARTUP_THREAD.get() {
                t.unpark();
            }
            if let Some(t) = crate::first_frame::THREAD.get() { t.unpark(); }
            relax_codegen::exec_census::report();
            if profile_path().is_some() { crate::exec_profile::report(true); }
        }
    })
}

/// Deferred cache records that make a drain due (records_due).
pub(super) const RECORD_DUE: usize = 8;

/// A record batch's publish ends after this long, or as soon as a program thread asks the owner,
/// always after one record. A publish is not interrupted, so a program thread's next request waits
/// for the record that is encoding; the owner serves it between two batches. (A count of 8 records
/// assumed ~10 us each: a cold launch's records average ~25 us and one body's took 59-100 ms,
/// 11-19.)
pub(crate) const RECORD_BATCH_NS: u64 = 500_000;

/// Releases speculation, O1 inline candidates and O3 at the first present, never on wall
/// time (a large app needs 40-58 s from main to present; a clock released speculation in the middle
/// of startup, and main then waited seconds on the unit lock behind speculative builds). A
/// program that never presents (`presents` false: a test harness, a program without
/// makepad-platform) tiers up from its main on as an app past its first present (past_startup,
/// startup_holds_tier1): a busy cold test, bench or CLI tool held O3 for as long as it kept compiling.
/// Speculation stays lean: it is released, for any program that does not present, once its demand
/// compiles have been quiet for STARTUP_QUIET_NS. No unit pointer is retained: an exiting program
/// can retire its unit while this thread sleeps.
pub fn startup_main(presents: bool) {
    let main_at = wall_ns();
    if !presents {
        HEADLESS.store(true, Ordering::Release);
    }
    let release = move || {
        makepad_cpu_budget::set_thread_class(makepad_cpu_budget::BACKGROUND);
        let _ = STARTUP_THREAD.set(std::thread::current());
        crate::run_threads::on_end(startup_wake);
        while !FIRST_PRESENT.load(Ordering::Acquire) && !FIRST_TEST_PASS.load(Ordering::Acquire) {
            if crate::run_threads::ending() {
                STARTUP_PHASE.store(0, Ordering::Release);
                return;
            }
            if presents && STARTUP_AWAITS_PRESENT.load(Ordering::Acquire) {
                std::thread::park_timeout(std::time::Duration::from_millis(100));
                continue;
            }
            let left = quiet_left(main_at);
            // the live-edit gate (live_startup_done) waits for a present on its own: a
            // platform program that never presents (a headless bench, a hidden tool) still
            // releases speculation and O3 on quiet
            if left == 0 {
                break;
            }
            std::thread::park_timeout(std::time::Duration::from_nanos(left.max(50_000_000)));
        }
        // Clone the gate while the owner guards the runtime unit's lifetime.
        // Waiting on the release thread must leave the owner free to attach.
        if crate::run_threads::ending() {
            STARTUP_PHASE.store(0, Ordering::Release);
            return;
        }
        let gate = owner::publish(|| unsafe {
            startup_unit().as_ref().filter(|u| !u.hydrate.is_ready()).map(|u| u.hydrate.clone())
        });
        // The start settled whether or not a deferred front ever attaches: the run's monitor
        // arms its restored bodies now. Only the release below needs the front.
        LIVE_STARTUP_DONE.store(true, Ordering::Release);
        if gate.is_some_and(|gate| gate.wait(crate::run_threads::ending).is_err()) || crate::run_threads::ending() {
            STARTUP_PHASE.store(0, Ordering::Release);
            return;
        }
        headless_started();
        if !startup_phase() { return; }
        relax_codegen::fncost::mark(if FIRST_PRESENT.load(Ordering::Acquire) {
            "startup released: present"
        } else {
            "startup released: quiet"
        });
        relax_codegen::exec_census::startup_release(FIRST_PRESENT.load(Ordering::Acquire));
        STARTUP_PHASE.store(2, Ordering::Release);
        queue::wake();
        set_worker(true);
        // the cache entries of the installs made before the present; nothing of the unit is kept
        // in between
        drain_records_bounded();
        let roots = std::mem::take(&mut *STARTUP_ROOTS.lock().unwrap());
        let cached = std::mem::take(&mut *STARTUP_CACHED.lock().unwrap());
        for (unit, id, depth) in roots {
            let _job = compile_job();
            owner::publish(|| {
                let up = SPEC_UNIT.load(Ordering::Acquire);
                if !SPEC_STOP.load(Ordering::SeqCst) && !up.is_null() && up as usize == unit && unsafe { (*up).hydrate.is_ready() } {
                    unsafe {
                        spec_enqueue(up, id, depth);
                    }
                }
            });
        }
        for (unit, ids, depth) in cached {
            let _job = compile_job();
            owner::publish(|| {
                let up = SPEC_UNIT.load(Ordering::Acquire);
                if !SPEC_STOP.load(Ordering::SeqCst) && !up.is_null() && up as usize == unit && unsafe { (*up).hydrate.is_ready() } {
                    unsafe {
                        spec_enqueue_cached(up, &ids, depth);
                    }
                }
            });
        }
        {
            let _job = compile_job();
            owner::publish(|| {
                let up = SPEC_UNIT.load(Ordering::Acquire);
                if !SPEC_STOP.load(Ordering::SeqCst) && !up.is_null() {
                    unsafe {
                        release_base(up);
                    }
                }
            });
        }
        STARTUP_PHASE.store(3, Ordering::Release);
        tier_wake_all();
        STARTUP_PHASE.store(0, Ordering::Release);
    };
    let _k = crate::zone_alloc::kept();
    if crate::run_threads::spawn("run-startup", release).is_err() {
        // Resource exhaustion must not leave a headless process gated forever.
        STARTUP_PHASE.store(0, Ordering::Release);
    }
}

fn startup_unit() -> *mut Unit {
    let up = SPEC_UNIT.load(Ordering::Acquire);
    if up.is_null() { cur_unit() } else { up }
}

/// A run's end: the startup thread stops waiting for a present.
pub(super) fn startup_wake() {
    if let Some(t) = STARTUP_THREAD.get() { t.unpark(); }
}

/// How many slots of the start order the startup image prelinked (prelink_startup_report).
pub(crate) fn prelinked_order_len() -> usize {
    let lo = PRELINKED_ORDER[0].load(Ordering::Relaxed);
    let hi = PRELINKED_ORDER[1].load(Ordering::Relaxed);
    hi.saturating_sub(lo)
}

pub(crate) fn test_harness_mode() -> bool {
    crate::run::TEST_HARNESS_MODE.load(Ordering::Relaxed)
}

/// A one-shot suite tiers up from main while its cold demand compiles still run ahead.
pub fn startup_test() {
    crate::run::TEST_HARNESS_MODE.store(true, Ordering::Relaxed);
    startup_main(false);
}

pub fn enable_pipelining(options: &crate::options::Options) {
    PIPELINE.store(options.spec, Ordering::SeqCst);
}

pub(super) fn pipelined() -> bool {
    PIPELINE.load(Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_spec_stages_until_the_first_call() {
        isolated_test!(startup_spec_stages_until_the_first_call);
        crate::borrowck::lazy::disable_gandalf();
        let (mut u, ids) = crate::jit::tests::unit_of("startup_stage", r#"#![no_std]
            pub fn parent(x: u32) -> u32 { child(x) }
            #[inline(never)] pub fn child(x: u32) -> u32 { x ^ 3 }
        "#, &["parent", "child"], false);
        let (parent, child) = (ids[0], ids[1]);
        let up = &mut *u as *mut Unit;
        // SAFETY: this isolated test owns the only unit and all queued work.
        unsafe { UNIT = up; }
        queue::stop_workers(std::time::Duration::from_secs(1));
        STARTUP_PHASE.store(1, Ordering::Release);
        CODE_CACHE_EMPTY.store(true, Ordering::Release);
        PIPELINE.store(true, Ordering::Release);
        SPEC_UNIT.store(up, Ordering::Release);
        set_ahead_level(crate::options::AheadLevel::Balanced);
        assert!(reserve_startup_spec(parent));
        run_ahead(u.front.clone(), AheadWork::StartupSpec(parent));
        set_worker(false);
        assert!(startup_demand(parent));
        owner::call(owner::Class::Program, || {
            let f = &u.fns[parent as usize];
            assert!(!f.is_compiled() && !f.is_inflight(Ordering::Acquire));
            assert!(f.meta().spec.is_some());
            assert_eq!(f.meta().spec_state, 1);
            assert_eq!(u.fns[child as usize].meta().spec_depth, u8::MAX, "no speculative grandchildren");
            assert!(!STARTUP_ROOTS.lock().unwrap().iter().any(|&(_, slot, _)| slot == parent),
                "unused speculative code must not seed post-present builds");
            // SAFETY: the owner performs the ordinary first-use install on the live unit.
            let code = unsafe { ready_code_locked(up, parent) }.unwrap();
            assert_ne!(code, 0);
            assert!(u.fns[parent as usize].is_compiled());
            assert!(u.fns[parent as usize].meta().spec.is_none());
            assert_eq!(u.fns[parent as usize].meta().spec_state, 2);
            startup_taken(&mut u, parent);
            assert_eq!(STARTUP_SLOTS.lock().unwrap()[child as usize], StartupSlot::Queued, "demand makes the parent a root");
            assert_eq!(u.fns[child as usize].meta().spec_depth, u8::MAX);
        });
        queue::retain(|_| false);
        SPEC_UNIT.store(std::ptr::null_mut(), Ordering::Release);
        // SAFETY: the isolated test has released its queue and completed the install.
        unsafe { UNIT = std::ptr::null_mut(); }
    }

    #[test]
    fn startup_spec_follows_one_warm_direct_edge_per_slot() {
        isolated_test!(startup_spec_follows_one_warm_direct_edge_per_slot);
        use relax_backend::rir::{Callee, Func, Inst, Term};
        crate::borrowck::lazy::disable_gandalf();
        let (mut u, ids) = crate::jit::tests::unit_of("startup_calls", r#"#![no_std]
            pub fn root() {} pub fn first() {} pub fn normal() {} pub fn cleanup() {}
            #[cold] pub fn rare() {} pub fn inline() {} pub fn indirect() {}
        "#, &["root", "first", "normal", "cleanup", "rare", "inline", "indirect"], false);
        queue::stop_workers(std::time::Duration::from_secs(1));
        STARTUP_PHASE.store(1, Ordering::Release);
        CODE_CACHE_EMPTY.store(true, Ordering::Release);
        PIPELINE.store(true, Ordering::Release);
        SPEC_UNIT.store(&mut *u, Ordering::Release);
        set_ahead_level(crate::options::AheadLevel::Balanced);
        let mut func = Func::new("root".into(), 0);
        let entry = func.block();
        let normal = func.block();
        let cleanup = func.block();
        let rare = func.block();
        let call = |id| Inst::Call(Callee::Fn(id), Vec::new(), Vec::new());
        let addr = func.vreg(relax_backend::rir::Cls::I);
        func.blocks[entry as usize].insts = vec![call(ids[1]), call(ids[1]), call(ids[5]), Inst::FnAddr(addr, ids[6])];
        func.blocks[entry as usize].term = Term::Invoke(normal, cleanup);
        func.blocks[normal as usize].insts = vec![call(ids[2])];
        func.blocks[normal as usize].term = Term::Branch(addr, rare, entry);
        func.blocks[cleanup as usize].insts = vec![call(ids[3])];
        func.blocks[cleanup as usize].term = Term::Jump(entry);
        func.blocks[rare as usize].insts = vec![call(ids[4])];
        func.blocks[rare as usize].term = Term::Jump(entry);
        owner::call(owner::Class::Program, || {
            u.front.linked_start.store(true, Ordering::Release);
            startup_calls(&mut u, ids[0], &func, &[]);
            assert_eq!(STARTUP_SPEC_QUEUED.load(Ordering::Relaxed), 0);
            u.front.linked_start.store(false, Ordering::Release);
            CHECK_FIRST.store(true, Ordering::Relaxed);
            startup_calls(&mut u, ids[0], &func, &[]);
            assert_eq!(STARTUP_SPEC_QUEUED.load(Ordering::Relaxed), 0);
            CHECK_FIRST.store(false, Ordering::Relaxed);
            for _ in 0..2 { startup_calls(&mut u, ids[0], &func, &[ids[5]]); }
            assert_eq!(STARTUP_SPEC_QUEUED.load(Ordering::Relaxed), 2);
            let slots = STARTUP_SLOTS.lock().unwrap();
            for (i, &id) in ids.iter().enumerate() {
                assert_eq!(slots.get(id as usize) == Some(&StartupSlot::Queued), i == 1 || i == 2);
                assert_eq!(u.fns[id as usize].meta().spec_depth, u8::MAX, "normal speculation stays eligible");
            }
        });
        queue::retain(|_| false);
        SPEC_UNIT.store(std::ptr::null_mut(), Ordering::Release);
    }

    #[test]
    fn boot_slots_move_into_the_present_prefix_once() {
        let slots = BootSlots { main: 400, lang: Some(901), ctors: vec![30, 30, 60] };
        let mut order = vec![2, 30, 4, 9, 901, 7];
        let mut present = 3;
        assert!(slots.include_in_startup(&mut order, &mut present));
        assert_eq!(&order[..present], &[2, 30, 4, 60, 400, 901]);
        assert_eq!(&order[present..], &[9, 7]);
        assert!(!slots.include_in_startup(&mut order, &mut present));
    }

    #[test]
    fn startup_awaits_present_suppresses_quiet_o2_release_until_first_present() {
        isolated_test!(startup_awaits_present_suppresses_quiet_o2_release_until_first_present);
        use std::time::{Duration, Instant};
        owner::start();
        begin_startup_phase();
        set_startup_awaits_present(true);
        startup_main(true);
        std::thread::sleep(Duration::from_millis(2550));
        assert!(STARTUP_THREAD.get().is_some(), "startup worker did not start");
        assert_eq!(DEMAND_COMPILES.load(Ordering::Acquire), 0);
        assert_eq!(STARTUP_PHASE.load(Ordering::Acquire), 1, "quiet released GUI startup");
        relax_first_present();
        let deadline = Instant::now() + Duration::from_secs(1);
        while STARTUP_PHASE.load(Ordering::Acquire) != 0 {
            assert!(Instant::now() < deadline, "present did not release startup");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(LIVE_STARTUP_DONE.load(Ordering::Acquire));
    }

    /// The two-phase fused publish (workers arm reading entries only, then write their own
    /// shares) installs a batch as the owner's serial path does: 1,100 closures first, then
    /// their 1,100 parents (a third marked `#[relax(O2)]`), so each closure's arming reads a
    /// parent's entry from another worker's share. Entries, slot words, tier records, the
    /// slots armed ahead (PRELINKED_AHEAD), the finals, the start order, the borrow-check notes
    /// and the copy hosts (`inlined_into`) agree, position by position. (Addresses are compared
    /// from each slot's own stub: the two units' slot tables differ.)
    #[test]
    fn publish_prelinked_fused_two_phase_matches_serial_with_closure_parents() {
        isolated_test!(publish_prelinked_fused_two_phase_matches_serial_with_closure_parents);
        use crate::cache::{KeyKind, PrelinkBatch, PrelinkedSlot, TierVerdict};
        crate::borrowck::lazy::disable_gandalf();
        const N: usize = 1100;
        let mut src = String::from("#![no_std]\n");
        for i in 0..N {
            if i % 3 == 0 { src.push_str("#[relax(O2)] "); }
            src.push_str(&format!("pub fn p{i}() -> u32 {{ let c = || {i}u32; c() }}\n"));
        }
        let names: Vec<String> = (0..N).map(|i| format!("p{i}")).collect();
        let names: Vec<&str> = names.iter().map(|s| s.as_str()).collect();
        #[derive(Debug, PartialEq)]
        struct Seen {
            // per position: code - stub, code_len, compiled, version, borrowed, copy hosts (positions)
            entries: Vec<(u64, u32, bool, u32, bool, Vec<usize>)>,
            copy_hosts: Vec<Vec<usize>>,
            kept_users: Vec<Vec<usize>>,
            copy_versions: Vec<u64>,
            // per position: the word (0 its code, 1 its count stub), record code - stub, a stub, state, bytes|marks|confirm
            tiers: Vec<(u8, u64, bool, u64, u64)>,
            ahead: Vec<usize>,
            finals: u64,
            code_bytes: u64,
            order: Vec<usize>,
            notes: Vec<usize>,
        }
        let run = |tag: &str, fused: bool| -> Seen {
            let (mut u, parents) = crate::jit::tests::unit_of(tag, &src, &names, true);
            queue::stop_workers(std::time::Duration::from_secs(1));
            owner::call(owner::Class::Program, || unsafe {
                let closures: Vec<u32> = parents.iter().map(|&p| {
                    let FnKey::Inst(d, _) = u.fns[p as usize].key().clone() else { unreachable!("p{p} is an Inst") };
                    let e = crate::program::closure_exprs(&u.prog, d)[0];
                    u.fn_id(FnKey::Closure(u.prog.def(d).file, e, p))
                }).collect();
                let mut batch = PrelinkBatch::default();
                let twin = u.plain_twin(parents[0]);
                let mut order: Vec<(u32, bool, usize)> = closures.iter().enumerate().map(|(i, &c)| (c, true, i))
                    .chain(parents.iter().enumerate().map(|(i, &p)| (p, false, i))).collect();
                order.push((twin, false, 0));
                (*tier_rec(&u.slots, twin).add((TIER_PATCH / 8) as usize)).store(1, Ordering::Release);
                for &(id, closure, i) in &order {
                    // a parent took its closure in; every fifth closure a parent 500 further on
                    let from = batch.inlined_pool.len() as u32;
                    if !closure { batch.inlined_pool.push(closures[i]); } else if i % 5 == 0 { batch.inlined_pool.push(parents[(i + 500) % N]); }
                    batch.inlined_pool.extend([parents[(i + 701) % N], closures[(i + 401) % N]]);
                    if !closure && i % 5 == 0 { batch.inlined_pool.push(twin); }
                    let o3 = !closure && id != twin && i % 16 == 0;
                    let kept = batch.kept_pool.len() as u32;
                    if o3 { batch.kept_pool.push(closures[(i + 1) % N]); }
                    let mut guards = Vec::new();
                    if i % 13 == 0 {
                        let flag = loop_counter_sym(&u, twin);
                        let version = loop_counter_sym(&u, closures[(i + 23) % N]);
                        guards.push(relax_backend::rir::Sym { id: flag.id, off: PATCH_FLAG_OFF });
                        guards.push(relax_backend::rir::Sym { id: version.id, off: COPY_VER_OFF });
                    }
                    batch.slots.push(PrelinkedSlot {
                        id, at: u.slots.stub(id) + 4, len: 16 + (i % 7) as u32, trailer: &[], part_trailer: None, trailer_crc32: None, part_trailer_crc32: None, pc: PcMap::default(),
                        refs_meta: crate::jit::RefsMeta::EMPTY, inlined: (from, batch.inlined_pool.len() as u32), kept: (kept, batch.kept_pool.len() as u32),
                        guards, o3, o2: !o3 && i % 5 == 1, base: i % 4 == 2, provisional: (!o3 && i % 7 == 3).then_some(1),
                        kind: Some(if closure { KeyKind::Closure } else if id == twin { KeyKind::Twin } else { KeyKind::Inst }),
                        verdict: if i % 6 == 0 { TierVerdict::Parked } else { TierVerdict::None }, digest: None,
                    });
                }
                let pos: crate::fxhash::HashMap<u32, usize> = order.iter().enumerate().map(|(k, o)| (o.0, k)).collect();
                let up: *mut Unit = &mut *u;
                let flags = crate::jit::PublishFlags::of(&u);
                assert!(u.tier1.is_some(), "tier-up on: the fused path arms counters");
                assert_eq!(fused_publish_ok(&u, &batch.slots, false, false, flags), true, "a batch of {} distinct slots takes the fused path", 2 * N);
                let own = PrelinkCopyBatch::compute_own_files(&u, true);
                assert!(u.patchable_with_files(twin, &own), "the copied twin is patchable through its parent's file");
                let copies = PrelinkCopyBatch::new_with_files(&u, true, &own);
                let ahead0 = std::mem::take(&mut *PRELINKED_AHEAD.lock().unwrap_or_else(|e| e.into_inner()));
                let (finals0, bytes0, order0) = (FINAL_SLOTS.load(Ordering::Relaxed), u.stats.code_bytes, u.start_order.len());
                let mut notes = Vec::new();
                let now = Unit::first_code_timestamp();
                if fused {
                    publish_prelinked_fused(up, &mut batch, copies, &mut notes, true, now, true);
                } else {
                    publish_prelinked_serial(up, batch, copies, &mut notes, true, now, true, false, false, flags);
                }
                let ahead = std::mem::replace(&mut *PRELINKED_AHEAD.lock().unwrap_or_else(|e| e.into_inner()), ahead0);
                let u = &*up;
                let mut seen = Seen {
                    entries: Vec::new(), tiers: Vec::new(), copy_hosts: Vec::new(), kept_users: Vec::new(), copy_versions: Vec::new(),
                    ahead: ahead.iter().map(|id| pos[id]).collect(),
                    finals: FINAL_SLOTS.load(Ordering::Relaxed) - finals0,
                    code_bytes: u.stats.code_bytes - bytes0,
                    order: u.start_order[order0..].iter().map(|id| pos[id]).collect(),
                    notes: notes.iter().map(|id| pos[id]).collect(),
                };
                seen.ahead.sort_unstable();
                for &(id, ..) in &order {
                    let (f, stub0) = (&u.fns[id as usize], u.slots.stub(id));
                    let hosts = u.copies_of(id).iter().map(|h| pos[h]).collect();
                    seen.copy_hosts.push(u.copy_hosts_of(id).iter().map(|h| pos[h]).collect());
                    seen.kept_users.push(u.kept_users.get(&id).into_iter().flatten().map(|h| pos[h]).collect());
                    seen.entries.push((f.code.wrapping_sub(stub0), f.code_len, f.is_compiled(), f.version, f.is_borrowed(), hosts));
                    let rec = tier_rec(&u.slots, id);
                    seen.copy_versions.push((*rec.add((TIER_COPY / 8) as usize)).load(Ordering::Acquire));
                    let (code, stub, state, bits) = ((*rec.add(1)).load(Ordering::Acquire), (*rec.add(2)).load(Ordering::Acquire),
                        (*rec.add(3)).load(Ordering::Acquire), (*rec.add(5)).load(Ordering::Acquire));
                    let word = slot_word(u, id);
                    let kind = if word == f.code { 0 } else if stub != 0 && word == stub { 1 } else { panic!("slot {id}: word {word:#x} is neither its code nor its stub") };
                    seen.tiers.push((kind, if code == 0 { 0 } else { code.wrapping_sub(stub0) }, stub != 0, state, bits));
                }
                seen
            })
        };
        let serial = run("fused_vs_serial_a", false);
        let fused = run("fused_vs_serial_b", true);
        assert_eq!(serial.entries.len(), 2 * N + 1, "every parent, closure, and the twin was inspected");
        assert!(serial.tiers.iter().any(|t| t.0 == 1) && serial.tiers.iter().any(|t| t.0 == 0 && t.3 != 0),
            "the batch has both count stubs and finals");
        assert!(serial.entries.iter().any(|e| !e.5.is_empty()), "the batch records copy hosts");
        assert!(serial.copy_hosts[2 * N].contains(&23) && serial.copy_versions[23] > 0, "a guard-only edge moves the host version for a patched twin");
        assert!(!serial.kept_users[1].is_empty(), "the first O3 parent registers its kept closure");
        for k in 0..serial.entries.len() {
            assert_eq!(serial.entries[k], fused.entries[k], "entry at position {k}");
            assert_eq!(serial.tiers[k], fused.tiers[k], "slot word and tier record at position {k}");
            assert_eq!(serial.copy_hosts[k], fused.copy_hosts[k], "ordered copy hosts at position {k}");
            assert_eq!(serial.kept_users[k], fused.kept_users[k], "ordered O3 kept users at position {k}");
            assert_eq!(serial.copy_versions[k], fused.copy_versions[k], "copy version at position {k}");
        }
        assert_eq!((serial.ahead.len(), serial.finals, serial.code_bytes), (fused.ahead.len(), fused.finals, fused.code_bytes), "counts");
        assert_eq!(serial.ahead, fused.ahead, "PRELINKED_AHEAD");
        assert_eq!(serial.order, fused.order, "the start order");
        assert_eq!(serial.notes, fused.notes, "the borrow-check notes");
    }

    #[test]
    fn manifest_list_roundtrip_and_off_owner_seed_skips_prelinked() {
        isolated_test!(manifest_list_roundtrip_and_off_owner_seed_skips_prelinked);
        use crate::cache::{tests::open_test_cache, CacheCell, ManifestList};
        let long = vec![7; 4096];
        let mut flat = ManifestList::default();
        for b in [&[][..], &long, &[]] { flat.push(b); }
        assert_eq!(flat.iter().collect::<Vec<_>>(), [&[][..], &long, &[]]);
        assert_eq!(flat.iter_range(1..2).next(), Some(long.as_slice()));
        assert!(flat.get(3).is_none());
        crate::borrowck::lazy::disable_gandalf();
        let (mut u, ids) = crate::jit::tests::unit_of("seed_image", "#![no_std] pub fn a() {} pub fn b() {}", &["a", "b"], false);
        let root = std::env::temp_dir().join(format!("relax-seed-image-{}", std::process::id()));
        let up = &mut *u as *mut Unit;
        set_ahead_level(crate::options::AheadLevel::AotMax);
        let (manifest, image_ids) = owner::call(owner::Class::Program, || unsafe {
            let mut c = open_test_cache(&u, &root);
            for &id in &ids {
                let (code, pc, relocs, used_features) = compile_fn_with_features(up, id).unwrap();
                c.record(&u, id, &code, &relocs, &pc, used_features);
            }
            assert!(c.record_manifest(&u, 0, &ids, ids.len(), &|| false));
            c.flush().unwrap();
            let mut c = open_test_cache(&u, &root);
            c.load_manifest(0);
            u.cache = Some(Box::new(CacheCell::new(c)));
            // Leave b lazy, just as a stale prelink slot would be.
            crate::cache::prelink_unit(up, &mut |u, batch| {
                for s in batch.slots {
                    if s.id == ids[0] {
                        u.fns[s.id as usize].set_compiled(true);
                        SlotWord::of(&u.slots, s.id).store(s.at, Ordering::Release);
                    }
                }
            });
            let c = u.cache.as_ref().unwrap();
            (c.manifest.clone(), c.image_ids_arc().unwrap())
        });
        let (mut at, skipped, batches) = (0, INSTALL_AHEAD_SKIPPED.load(Ordering::Relaxed), INSTALL_AHEAD_BATCHES.load(Ordering::Relaxed));
        unsafe { seed_walk(up, &manifest, Some(&image_ids), &mut at, 1, true); }
        assert_eq!((at, INSTALL_AHEAD_SKIPPED.load(Ordering::Relaxed), INSTALL_AHEAD_BATCHES.load(Ordering::Relaxed)), (1, skipped + 1, batches));
        unsafe { seed_walk(up, &manifest, Some(&image_ids), &mut at, 2, true); }
        assert!(u.fns[ids[1] as usize].is_compiled(), "the lazy slot was installed");
        drop(u);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn seed_walk_skips_dead_twin_when_clean_base_compiled() {
        isolated_test!(seed_walk_skips_dead_twin_when_clean_base_compiled);
        use crate::cache::{tests::open_test_cache, CacheCell};
        crate::borrowck::lazy::disable_gandalf();
        let (mut u, ids) = crate::jit::tests::unit_of("seed_dead_twin", "#![no_std] pub fn body() {}", &["body"], false);
        let root = std::env::temp_dir().join(format!("relax-seed-dead-twin-{}", std::process::id()));
        let up: *mut Unit = &mut *u;
        let base = ids[0];
        set_ahead_level(crate::options::AheadLevel::AotMax);
        let (twin, list) = owner::call(owner::Class::Program, || unsafe {
            let twin = u.plain_twin(base);
            let mut c = open_test_cache(&u, &root);
            let (code, pc, relocs, used_features) = compile_fn_with_features(up, twin).unwrap();
            c.record(&u, twin, &code, &relocs, &pc, used_features);
            assert!(c.record_manifest(&u, 0, &[twin], 1, &|| false));
            c.flush().unwrap();
            let mut c = open_test_cache(&u, &root);
            c.load_manifest(0);
            let list = c.manifest.clone();
            assert_eq!(list.len(), 1);
            u.cache = Some(Box::new(CacheCell::new(c)));
            assert!(u.has_stored_entry(twin));
            let (code, pc, relocs) = compile_fn(up, base).unwrap();
            u.install(base, &code, &relocs, pc, 0).unwrap();
            assert!(u.fns[base as usize].is_compiled() && !u.fns[base as usize].is_borrowed());
            assert!(manifest_install_allowed(up));
            (twin, list)
        });
        let skipped = INSTALL_AHEAD_SKIPPED.load(Ordering::Relaxed);
        let mut at = 0;
        unsafe { seed_walk(up, &list, None, &mut at, list.len(), false); }
        assert_eq!(at, 1);
        assert_eq!(INSTALL_AHEAD_SKIPPED.load(Ordering::Relaxed), skipped + 1);
        assert!(!u.fns[twin as usize].is_compiled());
        drop(u);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn startup_test_preserves_startup_phase_and_headless_without_disabling_ahead() {
        isolated_test!(startup_test_preserves_startup_phase_and_headless_without_disabling_ahead);
        let (u, _) = crate::jit::tests::unit_of("test_startup", "#![no_std] pub fn body() {}", &["body"], false);
        let fingerprint = u.prog.session.options.fingerprint();
        let _held = MainHeld::new();
        STARTUP_PHASE.store(1, Ordering::Release);
        startup_test();
        open_manifest_window();
        enable_pipelining(&u.prog.session.options);
        assert!(test_harness_mode() && past_startup() && past_startup_headless());
        assert!(!startup_holds_tier1() && startup_phase() && ahead_phase() && pipelined());
        assert_eq!(ORDER_UNTIL_NS.load(Ordering::Relaxed), u64::MAX);
        assert_eq!(u.prog.session.options.fingerprint(), fingerprint);
        let stayed = crate::run_threads::end_all(std::time::Duration::from_secs(5));
        assert!(stayed.is_empty(), "run-startup stayed alive: {stayed:?}");
        drop(_held);
    }

    #[test]
    fn test_harness_mode_skips_manifest_tail_seed_and_teardown_only() {
        use crate::cache::TierVerdict;
        isolated_test!(test_harness_mode_skips_manifest_tail_seed_and_teardown_only);
        crate::borrowck::lazy::disable_gandalf();
        queue::stop_workers(std::time::Duration::from_secs(1));
        let (mut u, ids) = crate::jit::tests::unit_of("suite_prelink",
            "#![no_std] pub fn caller(x: u32) -> u32 { callee(x) } #[inline(never)] pub fn callee(x: u32) -> u32 { x + 1 }
             pub fn harness() {} pub fn control() {} pub fn parked() {}",
            &["caller", "callee", "harness", "control", "parked"], false);
        let (caller, callee, parked) = (ids[0], ids[1], ids[4]);
        let up: *mut Unit = &mut *u;
        let root = std::env::temp_dir().join(format!("relax-suite-prelink-{}", std::process::id()));
        let _held = MainHeld::new();
        startup_test();
        set_ahead_level(crate::options::AheadLevel::AotMax);
        enable_pipelining(&u.prog.session.options);
        owner::call(owner::Class::Program, || unsafe {
            let mut cache = crate::cache::Cache::open_in(&u, crate::cache::Mode::On, root.clone()).unwrap();
            // The one-entry tail must be skipped before any slot identity is decoded.
            std::sync::Arc::make_mut(&mut cache.manifest).push(&[]);
            u.cache = Some(Box::new(crate::cache::CacheCell::new(cache)));
            assert!(manifest_install_allowed(up) && pipelined() && ahead_policy().teardown);
            spec_seed_manifest(up);
            assert!(!INSTALL_AHEAD_ENABLED.load(Ordering::Acquire), "the manifest tail started a seed walk");
            prepare_teardown(up);
            assert!(!TEARDOWN_RUNNING.load(Ordering::Acquire), "the teardown worker started");

            build_rir_mode(up, caller, RirMode::Normal).unwrap();
            spec_enqueue(up, caller, 0);
            assert_eq!(u.fns[callee as usize].meta().spec_depth, 1, "the caller's callee must be queued for speculation");
            assert!(queue::counts()[3] > 0);

            for (harness, id) in [(true, ids[2]), (false, ids[3])] {
                crate::run::TEST_HARNESS_MODE.store(harness, Ordering::Relaxed);
                let code = u.slots.stub(id);
                u.publish_prelinked_at(id, code, 16, PcMap::default(), 0);
                arm_prelinked(&mut u, &[(id, code, TierVerdict::None, true, false)]);
                let rec = tier_rec(&u.slots, id);
                let stub = (*rec.add(2)).load(Ordering::Acquire);
                assert_ne!(stub, 0, "missing prelink heat stub, harness={harness}");
                assert_eq!(slot_word(&u, id), stub);
                assert!(not_called_since_armed(&u, id));
                STARTUP_PHASE.store(1, Ordering::Release);
                spec_enqueue(up, caller, 0);
                assert_eq!(STARTUP_ROOTS.lock().unwrap().pop(), Some((up as usize, caller, 0)));
                STARTUP_PHASE.store(0, Ordering::Release);
                assert!(o2_base(up, id), "baseline failed O2 admission, harness={harness}");
                assert!(queue::cancel_o2(up as usize, id));
            }
            crate::run::TEST_HARNESS_MODE.store(true, Ordering::Relaxed);
            let code = u.slots.stub(parked);
            u.publish_prelinked_at(parked, code, 16, PcMap::default(), 0);
            arm_prelinked(&mut u, &[(parked, code, TierVerdict::Parked, true, false)]);
            assert_eq!((*tier_rec(&u.slots, parked).add(3)).load(Ordering::Acquire), T_FINAL);
            assert_eq!(slot_word(&u, parked), code);
        });
        let stayed = crate::run_threads::end_all(std::time::Duration::from_secs(5));
        assert!(stayed.is_empty(), "run threads stayed alive: {stayed:?}");
        drop(_held);
        drop(u);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn oneshot_test_keeps_manifest_window_open_until_exit() {
        isolated_test!(oneshot_test_keeps_manifest_window_open_until_exit);
        let (mut u, ids) = crate::jit::tests::unit_of("suite_order", "#![no_std] pub fn early() {} pub fn late() {}", &["early", "late"], false);
        let _held = MainHeld::new();
        open_manifest_window();
        assert_ne!(ORDER_UNTIL_NS.load(Ordering::Relaxed), u64::MAX);
        startup_test();
        open_manifest_window();
        order_install(&mut u, ids[0]);
        relax_first_present();
        order_install(&mut u, ids[1]);
        assert_eq!(ORDER_UNTIL_NS.load(Ordering::Relaxed), u64::MAX);
        assert!(!manifest_window_closed());
        assert_eq!(ORDER_PRESENT_LEN.load(Ordering::Relaxed), 2, "the image includes tests after a present");
        close_manifest_window();
        assert!(manifest_window_closed(), "the exit writer must be able to record the suite");
        let stayed = crate::run_threads::end_all(std::time::Duration::from_secs(5));
        assert!(stayed.is_empty(), "run-startup stayed alive: {stayed:?}");
        drop(_held);
    }
}

/// Opens a reload transaction (unit lock held): builds whose snapshots predate it are stale.
pub fn open_patch() {
    PATCH_OPEN.store(true, Ordering::SeqCst);
    bump_patch_epoch();
}

/// Closes the reload transaction (unit lock held), installed or refused: every O3 build that
/// overlapped any part of it is dropped at its install.
pub fn close_patch() {
    if PATCH_OPEN.swap(false, Ordering::SeqCst) {
        bump_patch_epoch();
    }
}

/// The patch epoch: moves on every live edit, rollback and reload (a source text changed).
pub(crate) fn patch_epoch() -> u64 {
    PATCH_EPOCH.load(Ordering::SeqCst)
}

pub fn bump_patch_epoch() {
    PATCH_EPOCH.fetch_add(1, Ordering::SeqCst);
}
