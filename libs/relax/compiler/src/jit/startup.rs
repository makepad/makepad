//! Startup: the manifest install and prelinking, startup phases, the first present.

use super::*;

/// Non-recursive O3 code is recorded up to this frame (one frame per call on any stack).
pub(super) const TIER1_CACHE_FRAME_MAX_FLAT: u32 = 256 * 1024;

/// Slot `id` joins the session's install order (Unit::start_order); while the startup image's
/// window is open, the order's startup part ends with it (ORDER_PRESENT_LEN). Nothing joins it
/// once the run is quitting (QUIT_SEEN): the app's shutdown code (a large app's 2,000-2,900 slots
/// of drop glue and teardown) is cached code that the next quit links from the cache. It went
/// into the session's tail only when the quit write's pass came after it (4 of 20 cold runs of
/// a large app, 11-26), and every later start of that cache linked ~2,300 more slots ahead.
pub(super) fn order_install(u: &mut Unit, id: u32) {
    if QUIT_SEEN.load(Ordering::Relaxed) {
        return;
    }
    crate::zone_alloc::kept_with(|| u.start_order.push(id));
    let len = u.start_order.len();
    if FIRST_PRESENT.load(Ordering::Acquire) {
        ORDER_AT_PRESENT.fetch_min(len - 1, Ordering::Relaxed);
    }
    if crate::postframe::image_window_open() {
        ORDER_PRESENT_LEN.store(len, Ordering::Relaxed);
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

/// The slots the startup image or the seed walk installed ahead that no call has reached (yet):
/// add_called follows call edges to called slots only.
pub(crate) fn prelinked_not_called(u: &Unit) -> crate::fxhash::HashSet<u32> {
    let ids = PRELINKED_AHEAD.lock().unwrap_or_else(|e| e.into_inner());
    let seeded = SEEDED.lock().unwrap_or_else(|e| e.into_inner());
    ids.iter().chain(seeded.iter()).copied().filter(|&id| unsafe { not_called_since_armed(u, id) }).collect()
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
        } else if unseen(i, id) || i >= at_present && !seeded.contains(&id) && !u.fns[id as usize].first_by_call.load(Ordering::Acquire) {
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
    let (list, from, startup) = owner::call(owner::Class::Program, || {
        if !manifest_install_allowed(up) { return (Vec::new(), 0, 0); }
        // (no image prelinked: its startup part stays with the calls, as before the image)
        let imaged = PRELINKED_ORDER[1].load(Ordering::Relaxed) > PRELINKED_ORDER[0].load(Ordering::Relaxed);
        // (a test binary: a libtest harness never presents; its root crate holds cfg(test), the
        // mark preload::crate_key tells a test crate by)
        let test_binary = (&*up).prog.crates.get(crate::layout::root_crate() as usize).is_some_and(|c| c.cfg.holds("test"));
        (&*up).cache.as_ref().map(|c| {
            let present = c.manifest_present.min(c.manifest.len());
            let from = if imaged && !test_binary { 0 } else { present };
            (c.manifest[from..].to_vec(), from, present - from)
        }).unwrap_or_default()
    });
    if list.is_empty() || !pipelined() {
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
        let mut at = 0;
        seed_walk(up, &list, &mut at, startup, from, true);
        if !crate::postframe::wait_image_window_closed(&manifest_install_stopped) { return; }
        seed_walk(up, &list, &mut at, list.len(), from, false);
    });
    }
}

/// spec_seed_manifest's walk of `list[*at..end]` (`from`: the manifest index of `list[0]`);
/// `startup`: slots of the manifest's startup part (note_seeded).
pub(super) unsafe fn seed_walk(up: *mut Unit, list: &[Vec<u8>], at: &mut usize, end: usize, from: usize, startup: bool) {
    while *at < end && !manifest_install_stopped() {
        let _job = compile_job();
        let result = owner::publish_or_bail(|| {
            let _install = InstallingManifest::enter();
            if !manifest_install_allowed(up) { return false; }
            INSTALL_AHEAD_BATCHES.fetch_add(1, Ordering::Relaxed);
            let (t0, first) = (wall_ns(), *at);
            while *at < end {
                if manifest_install_stopped() { return false; }
                if owner::main_waiting() {
                    INSTALL_AHEAD_MAIN_YIELDS.fetch_add(1, Ordering::Relaxed);
                    return true;
                }
                // (always after one link: a stream of requests does not stop the walk)
                if *at > first && (owner::request_waiting() || wall_ns() - t0 >= SEED_BATCH_NS) {
                    return true;
                }
                // Advance before the guarded link: a bail leaves this slot lazy and the
                // next publish continues with its successor, never retries a front here.
                let bytes = &list[*at];
                *at += 1;
                INSTALL_AHEAD_INDEX.store((from + *at) as u64, Ordering::Relaxed);
                let Some(id) = crate::cache::slot_for_bytes_unit(up, bytes) else {
                    INSTALL_AHEAD_LAZY.fetch_add(1, Ordering::Relaxed);
                    continue;
                };
                let f = &(&*up).fns[id as usize];
                if f.compiled {
                    INSTALL_AHEAD_SKIPPED.fetch_add(1, Ordering::Relaxed);
                } else if f.building || f.inflight || skip_initializer_seed(&*up, id) {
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

/// Installs one slot of the startup image (on the owner thread): as install_compiled does for code
/// from the disk cache, with the borrowck note collected in `notes` (sent after the start).
pub(super) unsafe fn install_prelinked_slot(up: *mut Unit, s: crate::cache::PrelinkedSlot, gandalf: bool, notes: &mut Vec<u32>, arm: &mut Vec<(u32, u64)>, verdicts: &mut Vec<(u32, crate::cache::TierVerdict, bool)>) {
    let u = &mut *up;
    if u.fns[s.id as usize].compiled {
        return;
    }
    let tier1 = s.o3;
    let counted = s.counted();
    if tier1 {
        cached_tier1(up, s.id, &s.inlined, &s.kept);
    } else {
        // below O3 too (as a disk-cache link registers them): a live patch of a slot this code
        // took in builds it again (reload), which the copies it inlined unguarded rely on
        let u = &mut *up;
        for &c in &s.inlined {
            if c != s.id && (c as usize) < u.fns.len() {
                note_inlined_copy(u, c, s.id);
            }
        }
    }
    if s.o2 {
        o2_cached(up, s.id);
    }
    if s.base {
        note_base(up, s.id);
    }
    if let Some(level) = s.provisional {
        note_linked_provisional(up, s.id, level);
    }
    let u = &mut *up;
    // the startup set of the next manifest (install_compiled's rule: before the first present;
    // startup_set_called keeps it there only if a call reaches it while the image's window is open)
    if u.fns[s.id as usize].patch_gen == 0 && (!FIRST_PRESENT.load(Ordering::Acquire) || wall_ns() < ORDER_UNTIL_NS.load(Ordering::Relaxed)) {
        order_install(u, s.id);
    }
    {
        let t = if tier1 { tier::O3 } else if s.base { tier::BASELINE } else if s.o2 { tier::O2 } else { tier::O1 };
        let _as = code_as(CodeKind::new(t, origin::IMAGE));
        note_guard_reads(u, s.guards.iter().copied());
        u.install_prelinked(s.id, s.at, s.len, s.trailer, s.pc, s.refs);
    }
    {
        let mut code = u.code.write().unwrap_or_else(|e| e.into_inner());
        if tier1 {
            code.note_inlined(s.at, &s.inlined);
        }
        code.note_digest(s.at, s.digest.clone(), crate::gate::DigestOrigin::StartupImage);
    }
    // (perf maps and the cache trace name the slot: prelink_startup decoded the identities first)
    if perf_map_on() {
        let tier = if tier1 { " [O3]" } else if s.base { " [B]" } else if s.o2 { " [O2]" } else { " [O1]" };
        perf_map(s.at, s.len as usize, &format!("{}{}", perf_name(u, s.id), tier));
    }
    // an instance, a closure or an unverified-mode twin (image slots are never foreign fns: their
    // code is not stored): its call counter, armed with the others of the block (arm_counters), as
    // arm_counter arms them. (A kind left out has no count stub and tier state 0, so neither its
    // calls nor its loop counters can tier it up: a warm launch whose image held the previous
    // run's unverified callers ran their twins' baseline code for the whole session, MICKEYGAP;
    // closures keyed by their ordinal ran their image code so, their loops uncounted)
    if counted {
        arm.push((s.id, s.at));
        // (its tier starts from its stored verdict once armed: stored_tier_verdict)
        if !tier1 {
            verdicts.push((s.id, s.verdict, s.base));
        }
    } else {
        u.frequency_profiles.remove(&s.id);
    }
    crate::cache::trace_lookup(u, s.id, "prelink");
    crate::cache::trace_lookup(u, s.id, if tier1 { "hit1" } else { "hit" });
    if gandalf && s.kind == Some(crate::cache::KeyKind::Inst) {
        notes.push(s.id);
    }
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
    pub stats: Option<crate::cache::CacheStats>,
}

pub unsafe fn prelink_startup_report(up: *mut Unit) -> PrelinkReport {
    // (--check-first: every slot passes the borrow checker before its first code, cached or not)
    let enabled = !CHECK_FIRST.load(Ordering::Relaxed)
        && !std::env::var_os("RELAX_PRELINK").is_some_and(|v| v == "0");
    let (report, notes) = owner::call(owner::Class::Program, || {
        let mut n = 0;
        let mut notes = Vec::new();
        if enabled && (&*up).cache.as_ref().is_some_and(|c| c.mode != crate::cache::Mode::Verify && c.startup_manifest_valid()) {
            let options = (&*up).prog.session.clone().options.clone();
            let gandalf = crate::borrowck::lazy::gandalf_enabled(&options);
            PRELINKED_ORDER[0].store((&*up).start_order.len(), Ordering::Relaxed);
            n = crate::cache::prelink_unit(up, &mut |u: &mut Unit, slots: Vec<crate::cache::PrelinkedSlot>| {
                u.code.write().unwrap_or_else(|e| e.into_inner()).reserve(slots.len());
                crate::zone_alloc::kept_with(|| u.start_order.reserve(slots.len()));
                let mut arm = Vec::with_capacity(slots.len());
                let up: *mut Unit = u;
                let mut verdicts = Vec::new();
                let mut twins = Vec::new();
                for s in slots {
                    if matches!((&*up).fns[s.id as usize].key, FnKey::Plain(_)) {
                        twins.push((s.id, s.o3));
                    }
                    install_prelinked_slot(up, s, gandalf, &mut notes, &mut arm, &mut verdicts);
                }
                // (after the whole image: a twin's base may be in it, later than the twin)
                for (t, o3) in twins {
                    twin_stored(up, t, o3);
                }
                (&mut *up).arm_counters(&arm);
                // (a call reaches each through its count stub: startup_set_called reads which were called)
                crate::zone_alloc::kept_with(|| PRELINKED_AHEAD.lock().unwrap_or_else(|e| e.into_inner()).extend(arm.iter().map(|a| a.0)));
                for (id, v, base) in verdicts {
                    stored_tier_verdict(&*up, id, v, base);
                }
            });
            PRELINKED_ORDER[1].store((&*up).start_order.len(), Ordering::Relaxed);
        }
        let (has_startup_image, stats) = (&*up).cache.as_ref()
            .map_or((false, None), |c| (c.has_startup_image(), Some(c.stats.clone())));
        (PrelinkReport { prelinked: n, has_startup_image, stats }, notes)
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

pub(crate) fn prelinked_start() {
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
    ORDER_UNTIL_NS.fetch_min(wall_ns(), Ordering::Relaxed);
    FIRST_TEST_PASS.store(true, Ordering::Release);
    startup_wake();
}

/// The program links the platform and its main went quiet without starting an app
/// (first_frame::watch_app): a batch program. No present will come: it tiers as a program without
/// the platform does, and takes live edits as one.
pub(crate) fn batch_program() {
    HEADLESS.store(true, Ordering::Release);
    live_needs_present(false);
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
            crate::solver_work::report();
            relax_types::next_solver::search_graph::goal_hist_report();
            relax_codegen::exec_census::first_present();
            crate::tcx::Tcx::report_declaration_counters();
            if profile_path().is_some() { crate::exec_profile::first_present(); }
            // the startup manifest's window ends 1 s after the first present at the latest, so the
            // run's warm record is written soon after it (run.rs), not 5 s after main
            ORDER_UNTIL_NS.fetch_min(wall_ns() + 1_000_000_000, Ordering::Relaxed);
            crate::tui::finish(true);
            crate::tui::print_slowest();
            relax_codegen::fncost::mark("first present");
            o2_release_later();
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
pub(super) const RECORD_BATCH_NS: u64 = 2_000_000;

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
            if crate::run_threads::ending() { return; }
            let left = quiet_left(main_at);
            // the live-edit gate (live_startup_done) waits for a present on its own: a
            // platform program that never presents (a headless bench, a hidden tool) still
            // releases speculation and O3 on quiet
            if left == 0 {
                break;
            }
            std::thread::park_timeout(std::time::Duration::from_nanos(left.max(50_000_000)));
        }
        LIVE_STARTUP_DONE.store(true, Ordering::Release);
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
                if !SPEC_STOP.load(Ordering::SeqCst) && !up.is_null() && up as usize == unit {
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
                if !SPEC_STOP.load(Ordering::SeqCst) && !up.is_null() && up as usize == unit {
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

/// A run's end: the startup thread stops waiting for a present.
pub(super) fn startup_wake() {
    if let Some(t) = STARTUP_THREAD.get() { t.unpark(); }
}

pub fn enable_pipelining(options: &crate::options::Options) {
    PIPELINE.store(options.spec, Ordering::SeqCst);
}

pub(super) fn pipelined() -> bool {
    PIPELINE.load(Ordering::Relaxed)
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
