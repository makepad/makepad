//! Split front/back builds, front ends taken ahead and build trees.

use super::*;

/// The front end of a split compile (lock held): the slot's RIR exists already (an inline
/// candidate) -> code generation only; else a preparation for optimize_rir.
pub(super) enum Front {
    Codegen(std::sync::Arc<relax_backend::rir::Func>),
    Opt(Prep, u64),
}

/// Hot reload: builds a set of slots with the unit lock held only for their front ends (type
/// check + lowering); optimisation and code generation run with the lock released, on up to
/// `threads` threads, so program threads keep compiling and running meanwhile. Nothing is
/// installed. The caller holds the unit lock (as it does on return). Slots in flight are marked
/// (a program thread needing one waits for its build, as for pipelined compiles).
pub(crate) unsafe fn compile_batch_off_lock(up: *mut Unit, ids: &[u32], threads: usize) -> Vec<(u32, Result<(Vec<u8>, Vec<(u32, u64)>, Vec<relax_backend::rir::RelocAt>), String>)> {
    let census_unit = (&*up).front.census_id;
    let export_unit = (&*up).wasm_export_id;
    let session = unsafe { crate::jit::unit_session(up) };
    let options = &session.options;
    let mut out: Vec<(u32, Result<(Vec<u8>, Vec<(u32, u64)>, Vec<relax_backend::rir::RelocAt>), String>)> = Vec::new();
    // fronts, under the lock; each front's slots go in flight at once (no other thread starts
    // them meanwhile). A later front of this batch that inlines one of them does not wait for it
    // (wait_inflight skips BATCH_FLIGHT): its back end starts only after the last front.
    type Lc = Option<(relax_backend::rir::Sym, relax_backend::rir::Sym)>;
    let mut work: Vec<(u32, Front, String, Lc)> = Vec::new();
    let mut flight: Vec<u32> = Vec::new();
    struct ClearBatch;
    impl Drop for ClearBatch { fn drop(&mut self) { let _ = BATCH_FLIGHT.try_with(|b| b.borrow_mut().clear()); } }
    let clear_batch = ClearBatch;
    for &id in ids {
        match split_front(up, id) {
            Ok(f) => {
                let mut slots = vec![id];
                if let Front::Opt(p, _) = &f {
                    deferred_slots(p, &mut slots);
                }
                let u = &mut *up;
                for &x in &slots {
                    if !u.fns[x as usize].inflight.load(Ordering::Acquire) {
                        begin_flight(up, id, owner::owner_tid(), &[x]);
                        flight.push(x);
                        BATCH_FLIGHT.with(|b| b.borrow_mut().push(x));
                    }
                }
                work.push((id, f, u.fns[id as usize].name.to_string(), loop_syms(u, id)));
            }
            Err(e) => out.push((id, Err(e))),
        }
    }
    drop(clear_batch);
    let (env, fold, rotate) = {
        let u = &*up;
        let e = &u.env;
        (x64::Env { slots: e.slots, tls_key: e.tls_key, tls_slow: e.tls_slow, resume: e.resume, opt_regs: !TIER1_ENABLED.load(Ordering::Relaxed), syms: e.syms, sym_class: e.sym_class, near: e.near }, u.opt.fold, u.opt.layout)
    };
    // back ends, off the unit (on helper threads; the owner serves requests meanwhile)
    type Digest = Option<std::sync::Arc<crate::gate::CodeDigest>>;
    type Built = (u32, Result<(Option<(std::sync::Arc<relax_backend::rir::Func>, Vec<(u32, usize)>, u64)>, Vec<u8>, Vec<(u32, u64)>, Vec<relax_backend::rir::RelocAt>, Digest), String>, Vec<Deferred>);
    let next = std::sync::atomic::AtomicUsize::new(0);
    let results: relax_session::sync::Mutex<Vec<Built>> = relax_session::sync::Mutex::new(Vec::new());
    let work_cells: Vec<relax_session::sync::Mutex<Option<(u32, Front, String, Lc)>>> = work.into_iter().map(|w| relax_session::sync::Mutex::new(Some(w))).collect();
    let finished = std::sync::atomic::AtomicUsize::new(0);
    let helpers = threads.max(1).min(work_cells.len().max(1));
    crate::pool::scope(|sc| {
        for _ in 0..helpers {
            sc.spawn(|| {
                // counted when this helper is done, also if it panics (the owner waits for all)
                struct Done<'a>(&'a std::sync::atomic::AtomicUsize);
                impl Drop for Done<'_> {
                    fn drop(&mut self) {
                        self.0.fetch_add(1, Ordering::Release);
                        owner::wake();
                    }
                }
                let _done = Done(&finished);
                loop {
                    let k = next.fetch_add(1, Ordering::Relaxed);
                    if k >= work_cells.len() {
                        break;
                    }
                    let Some((id, front, name, lc)) = work_cells[k].lock().unwrap().take() else { continue };
                    let _census_context = relax_codegen::exec_census::Context::new(census_unit, false);
                    let _cost = relax_codegen::fncost::Record::new(id, 0, "ahead");
                    relax_codegen::fncost::name(id, &name);
                    let mut done: Vec<Deferred> = Vec::new();
                    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<_, String> {
                        let t0 = cpu_ns();
                        let (rir, opt) = match front {
                            Front::Codegen(r) => (r, None),
                            Front::Opt(p, prep_ns) => {
                                let (f, inl) = optimize_tree(options, id, p, &mut done)?;
                                let f = std::sync::Arc::new(f);
                                let ns = cpu_ns() - t0 + prep_ns;
                                (f.clone(), Some((f, inl, ns)))
                            }
                        };
                        let cg = tier0_codegen_rir(options, &rir, fold, rotate);
                        crate::wasm_export::capture(export_unit, id, &cg);
                        let cg = with_loop_counters(cg, lc);
                        let e = &env;
                        let env = x64::Env { slots: e.slots, tls_key: e.tls_key, tls_slow: e.tls_slow, resume: e.resume, opt_regs: e.opt_regs && !rir.baseline, syms: e.syms, sym_class: e.sym_class, near: e.near };
                        let c = {
                            let _arena = crate::zone_alloc::job("ahead back end", session.runtime.burst_arena);
                            copied_out(relax_codegen::native::compile(options, &cg, &env)?)
                        };
                        note_frame(id, c.frame_size, slot_bytes(&cg), false);
                        dump_o1(&cg, &c);
                        // (live sessions: the digest of what this code was built from goes with it)
                        let digest = crate::gate::keeping().then(|| crate::gate::of_func(&rir));
                        Ok((opt, c.code, c.pc_map, c.relocs, digest))
                    }));
                    let r = match r {
                        Ok(r) => r,
                        Err(p) => {
                            let msg = p.downcast_ref::<&str>().map(|s| s.to_string()).or_else(|| p.downcast_ref::<String>().cloned()).unwrap_or_else(|| "panic".to_string());
                            Err(if let Some(fatal) = p.downcast_ref::<crate::infer::diagnostics::FatalError>() { fatal.0.clone() } else { format!("internal compiler error in {}: {} -- Relax bug, report it", name, msg) })
                        }
                    };
                    results.lock().unwrap().push((id, r, done));
                }
            });
        }
        // the helpers are pure: the owner keeps serving (constants for type checks, back ends'
        // finishes) until all are done, then the scope's join does not wait
        owner::pump_wait(&|| finished.load(Ordering::Acquire) == helpers);
    });
    // results (unit)
    for (id, r, done) in results.into_inner().unwrap() {
        for (c, rr) in done {
            match rr {
                Ok((f, inl)) => {
                    let x = &(&*up).fns[c as usize];
                    if x.rir.as_ref().map_or(true, |r| upgrade_replaces(r, &f) && !x.building) {
                        store_rir(up, c, f, inl, 0, RIR_BESIDE);
                    }
                }
                Err(e) => {
                    (&mut *up).reload_errors.insert(c);
                    (&mut *up).fns[c as usize].build_err = Some(crate::zone_alloc::slots_with(|| Box::from(e.as_str())));
                },
            }
        }
        match r {
            Ok((opt, code, map, relocs, digest)) => {
                if let Some((f, inl, ns)) = opt {
                    if (&*up).fns[id as usize].rir.is_none() {
                        let f = std::sync::Arc::try_unwrap(f).unwrap_or_else(|a| (*a).clone());
                        store_rir(up, id, f, inl, ns, RIR_OWN);
                    }
                }
                if let Some(d) = digest {
                    let u = &mut *up;
                    crate::zone_alloc::kept_with(|| u.built_digests.insert(id, d));
                }
                out.push((id, Ok((code, map, relocs))));
            }
            Err(e) => out.push((id, Err(e))),
        }
    }
    end_flight(up, &flight);
    out
}

/// A deferred inline candidate's upgrade of baseline (or SPEC-V unverified) RIR to normal RIR
/// (split compiles: build_rir_unguarded's Normal step without the optimisation, which runs with the
/// caller's back end): its preparation, or None when no upgrade applies now. A lowering the upgrade
/// would make again (calls to twins, missing disjoint-index checks) and sandbox twins are upgraded
/// here as before.
pub(super) unsafe fn split_upgrade(up: *mut Unit, id: u32) -> Option<Prep> {
    if matches!((&*up).fns[id as usize].key, FnKey::Ctfe(_)) { return None; }
    (&mut *up).check_before_lowering(id);
    if !(&*up).refresh_verified(id) {
        return None;
    }
    let u = &*up;
    let f = &u.fns[id as usize];
    let r = f.rir.as_ref()?;
    if !upgradable(r) || f.building || f.inflight.load(Ordering::Acquire) || f.build_err.is_some() {
        return None;
    }
    if r.plain_calls || !f.d3_lowered.load(Ordering::Relaxed) && u.disjoint_checks(id).is_some() || matches!(f.key, FnKey::Sandbox(_)) {
        let _ = build_rir_mode(up, id, RirMode::Normal);
        return None;
    }
    // from the lowering the baseline RIR kept (none kept: lowered again)
    let lowered = f.lowering.as_deref().cloned();
    begin_build(up, id).ok()?;
    let depth0 = BUILD_STACK.try_with(|s| s.borrow().len()).unwrap_or(0);
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| prepare_rir_from(up, id, true, lowered, RirMode::Normal)));
    if r.is_err() {
        let open: Vec<u32> = BUILD_STACK.try_with(|s| s.borrow()[depth0.min(s.borrow().len())..].to_vec()).unwrap_or_default();
        for x in open.into_iter().rev() {
            end_build(up, x);
        }
    }
    end_build(up, id);
    match r {
        Ok(Ok((p, _))) => Some(p),
        Ok(Err(_)) => None,
        Err(p) => std::panic::resume_unwind(p),
    }
}

/// split_upgrade's counterpart for a slot whose RIR is an O2 build's full body: the preparation of its
/// normal body from a fresh lowering (needs_normal), kept beside the full body at the finish.
pub(super) unsafe fn split_normal(up: *mut Unit, id: u32) -> Option<Prep> {
    (&mut *up).check_before_lowering(id);
    if !(&*up).refresh_verified(id) {
        return None;
    }
    let f = &(&*up).fns[id as usize];
    if !needs_normal(f) || f.building || f.inflight.load(Ordering::Acquire) || f.build_err.is_some() || matches!(f.key, FnKey::Sandbox(_) | FnKey::Ctfe(_)) {
        return None;
    }
    begin_build(up, id).ok()?;
    let depth0 = BUILD_STACK.try_with(|s| s.borrow().len()).unwrap_or(0);
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| prepare_rir_from(up, id, true, None, RirMode::Normal)));
    if r.is_err() {
        let open: Vec<u32> = BUILD_STACK.try_with(|s| s.borrow()[depth0.min(s.borrow().len())..].to_vec()).unwrap_or_default();
        for x in open.into_iter().rev() {
            end_build(up, x);
        }
    }
    end_build(up, id);
    match r {
        Ok(Ok((p, _))) => Some(p),
        Ok(Err(_)) => None,
        Err(p) => std::panic::resume_unwind(p),
    }
}

/// A deferred build's RIR `f` for a slot that has RIR `cur` already: stored only as the upgrade
/// of baseline / unverified RIR to normal RIR (split_upgrade).
pub(super) fn upgrade_replaces(cur: &relax_backend::rir::Func, f: &relax_backend::rir::Func) -> bool {
    upgradable(cur) && !upgradable(f) || beside_full(Some(cur), f)
}

pub(super) unsafe fn split_front(up: *mut Unit, id: u32) -> Result<Front, String> {
    split_front_as(up, id, RirMode::Tier0)
}

pub(super) unsafe fn split_front_as(up: *mut Unit, id: u32, mode: RirMode) -> Result<Front, String> {
    if matches!((&*up).fns[id as usize].key, FnKey::Ctfe(_)) {
        return Err("constant-evaluation twins must be built on the owner thread".into());
    }
    {
        let u = &mut *up;
        if let Some(r) = &u.fns[id as usize].rir {
            return Ok(Front::Codegen(r.clone()));
        }
        if let Some(e) = &u.fns[id as usize].build_err {
            return Err(e.to_string());
        }
    }
    if let Some(r) = &(&*up).fns[id as usize].rir {
        return Ok(Front::Codegen(r.clone()));
    }
    if let Some(e) = &(&*up).fns[id as usize].build_err {
        return Err(e.to_string());
    }
    begin_build(up, id)?;
    let depth0 = BUILD_STACK.try_with(|s| s.borrow().len()).unwrap_or(0);
    let child0 = BUILD_CHILD.try_with(|c| c.borrow().len()).unwrap_or(0);
    child_push();
    let t0 = cpu_ns();
    install_ice_hook();
    crate::lifeline::clear_panic_at();
    let scope = IceScope::enter();
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| prepare_rir_from(up, id, true, None, mode)));
    drop(scope);
    if r.is_err() {
        let open: Vec<u32> = BUILD_STACK.try_with(|s| s.borrow()[depth0.min(s.borrow().len())..].to_vec()).unwrap_or_default();
        for x in open.into_iter().rev() {
            end_build(up, x);
        }
        let _ = BUILD_CHILD.try_with(|c| c.borrow_mut().truncate(child0 + 1));
    }
    let dt = cpu_ns() - t0;
    let nested = child_pop(dt);
    let u = &mut *up;
    u.fns[id as usize].build_ns = dt.saturating_sub(nested);
    end_build(up, id);
    let u = &mut *up;
    match r {
        Ok(Ok((p, ns))) => Ok(Front::Opt(p, ns)),
        Ok(Err(e)) => Err(e),
        Err(p) if p.is::<crate::preempt::OwnerBusy>() || p.is::<crate::preempt::PublishBail>() => std::panic::resume_unwind(p),
        Err(p) => {
            let msg = p.downcast_ref::<&str>().map(|s| s.to_string()).or_else(|| p.downcast_ref::<String>().cloned()).unwrap_or_else(|| "panic".to_string());
            Err(if let Some(fatal) = p.downcast_ref::<crate::infer::diagnostics::FatalError>() {
                positioned_fatal(u, id, &fatal.0)
            } else {
                build_failure(up, id, format!("internal compiler error in {}: {}{}", u.fns[id as usize].name, msg, ice_location()))
            })
        }
    }
}

/// A split compile's back end: inlining, optimisation and code generation of a front's result.
/// It reads only what the front handed it (no unit state), so it runs on any thread: the
/// requesting program thread, a speculative worker.
pub(crate) struct BackWork {
    pub(super) id: u32,
    pub(super) capture_unit: usize,
    pub(super) spec: bool,
    pub(super) front: Front,
    /// the slot and its deferred inline candidates, in flight until the finish
    pub(super) slots: Vec<u32>,
    pub(super) epoch: u64,
    pub(super) env: x64::Env,
    pub(super) fold: bool,
    pub(super) rotate: bool,
    /// the code counts its loops (loop_syms)
    pub(super) lc: Option<(relax_backend::rir::Sym, relax_backend::rir::Sym)>,
    pub(super) session: std::sync::Arc<crate::Session>,
    pub(super) name: String,
    /// wall ns when the front ended (SPLIT_NS)
    pub(super) w1: u64,
    /// the back-end memo may answer it (bmemo::worthy)
    pub(super) memo: bool,
}

/// What a back end made, for its finish (a unit call).
pub(crate) struct BackDone {
    pub(super) id: u32,
    pub(super) spec: bool,
    pub(super) slots: Vec<u32>,
    pub(super) epoch: u64,
    /// (its record's pc map section is made here too: crate::cache::pc_section)
    pub(super) built: Result<(Option<(std::sync::Arc<relax_backend::rir::Func>, Vec<(u32, usize)>, u64)>, Vec<u8>, Vec<(u32, u64)>, Vec<relax_backend::rir::RelocAt>, u64, crate::cache::PcSection), String>,
    pub(super) done: Vec<Deferred>,
}

/// The front of a split compile (a unit call): Done when there is nothing to run off the unit.
pub(crate) enum Begin {
    Done(Split),
    Back(BackWork),
}

/// What `link_cached_ahead_on_owner` did with a slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LinkCached {
    /// its stored code waits for its first call
    Linked,
    /// it has code, or code that waits, already
    AlreadyDone,
    /// the cache verifies its entries: the slot is built (spec_build)
    Verify,
    /// the cache has no entry that still links
    Missed,
}

/// (owner) The code a disk-cache lookup of slot `id` just returned, left for the slot's first call
/// as run-ahead O3 leaves it (LinkedAhead: what a link does to the tiering waits for that call),
/// and counted (AO_CACHED). `split_begin`'s and `link_cached_ahead_on_owner`'s.
pub(super) unsafe fn store_linked_ahead_spec(up: *mut Unit, id: u32, code: Vec<u8>, map: Vec<(u32, u64)>, crelocs: Vec<relax_backend::rir::RelocAt>) {
    let u = &mut *up;
    let Some(c) = u.cache.as_mut() else { return };
    let (digest, o2, provisional) = (c.last_digest.take(), std::mem::take(&mut c.last_o2), c.last_provisional.take());
    let callees = std::mem::take(&mut c.last_callees);
    let kept = std::mem::take(&mut c.last_kept);
    let tier1 = c.last_tier1.take().map(|inlined| (inlined, kept));
    if u.fns[id as usize].spec.is_none() {
        u.reload_specs.insert(id);
        let mut sc = SpecCode::new(&code, &map, &crelocs, false);
        sc.digest = digest;
        sc.deferred = Some(crate::zone_alloc::slots_with(|| Box::new(LinkedAhead { callees, tier1, o2, provisional })));
        u.fns[id as usize].spec = Some(sc);
        u.fns[id as usize].spec_state = 1;
        u.exec_note(id, crate::exec_profile::SPEC);
        let session = crate::jit::unit_session(up);
        note_spec_built(&session.options, &*up, id);
        AHEAD_O3_STATS[AO_CACHED].fetch_add(1, Ordering::Relaxed);
    }
}

/// A speculative lookup either returns code to stage or installs a stored alias on the
/// owner. Both callers check the slot after lookup since a relocation may also install it.
unsafe fn spec_cache_lookup(up: *mut Unit, id: u32) -> Option<crate::cache::LinkedCode> {
    let t0 = wall_ns();
    let code = cache_lookup(up, id);
    let installed = (&*up).fns[id as usize].compiled;
    let hit = if code.is_some() {
        !installed
    } else {
        let alias = (&mut *up).cache.as_mut().and_then(|c| c.last_alias.take()).filter(|a| a.0 == id);
        alias.is_some_and(|(_, p, deps)| !installed && cached_alias(up, id, p, deps).is_some())
    };
    if hit {
        if let Some(c) = (&mut *up).cache.as_mut() {
            c.stats.spec_hits += 1;
            c.stats.spec_link_ns += wall_ns() - t0;
        }
    }
    code
}

/// (owner, inside `publish_or_bail`) Links slot `id` from the disk cache and leaves the code for
/// its first call, without a build of its own (run-ahead O3's batch: ahead_o3_step_and_link_batch).
/// A link may reach what a publish may not run (a static's initializer the cache has no value
/// for): that bails, and the caller's `catch_unwind` sees the `PublishBail`.
pub(crate) unsafe fn link_cached_ahead_on_owner(up: *mut Unit, id: u32) -> LinkCached {
    owner::forbid_in_strict_publish("a warm-cache link", id);
    {
        let u = &*up;
        let f = &u.fns[id as usize];
        if f.compiled || f.spec.is_some() {
            return LinkCached::AlreadyDone;
        }
        let Some(c) = u.cache.as_ref() else { return LinkCached::Missed };
        if matches!(c.mode, crate::cache::Mode::Verify) {
            return LinkCached::Verify;
        }
    }
    let r = spec_cache_lookup(up, id);
    if (&*up).fns[id as usize].compiled {
        return LinkCached::AlreadyDone;
    }
    let Some((code, map, crelocs)) = r else { return LinkCached::Missed };
    store_linked_ahead_spec(up, id, code, map, crelocs);
    LinkCached::Linked
}

/// The front of a split compile of slot `id` (unit call, outermost): the disk cache first for a
/// speculative build, then type check + lower (+ inline candidates' fronts); the slot and its
/// deferred candidates are in flight until `split_finish`.
pub(crate) unsafe fn split_begin(up: *mut Unit, id: u32, spec: bool) -> Begin {
    let _why = why_compile(&*up, id);
    cost_name(up, id);
    let session = unsafe { crate::jit::unit_session(up) };
    let options = &session.options;
    // the disk cache first (unit lock held): a speculative build of a cached fn only links it
    if spec {
        let r = spec_cache_lookup(up, id);
        if (&*up).fns[id as usize].compiled { return Begin::Done(Split::Spec); }
        let ahead = r.is_some() && ahead_o3_builds_first_code(up, id) && !(&*up).cache.as_ref().is_some_and(|c| matches!(c.mode, crate::cache::Mode::Verify));
        if ahead {
            if let Some((code, map, crelocs)) = r {
                store_linked_ahead_spec(up, id, code, map, crelocs);
            }
            return Begin::Done(Split::Spec);
        }
        if let Some((code, map, crelocs)) = r {
            let u = &mut *up;
            let callees = u.cache.as_mut().map(|c| std::mem::take(&mut c.last_callees)).unwrap_or_default();
            let t1 = u.cache.as_mut().and_then(|c| c.last_tier1.take());
            let kept = u.cache.as_mut().map(|c| std::mem::take(&mut c.last_kept)).unwrap_or_default();
            let digest = u.cache.as_mut().and_then(|c| c.last_digest.take());
            if u.cache.as_mut().is_some_and(|c| std::mem::take(&mut c.last_o2)) {
                o2_cached(up, id);
            }
            linked_provisional(up, id);
            let u = &mut *up;
            if !u.fns[id as usize].compiled && u.fns[id as usize].spec.is_none() {
                // cached O3 code: no call counter once installed, inlined slots know it
                if let Some(inl) = &t1 {
                    cached_tier1(up, id, inl, &kept);
                }
                twin_stored(up, id, t1.is_some());
                let u = &mut *up;
                // a seeded slot (spec_seed: the previous run's manifest -- code that ran there)
                // is installed now, as its first call would: that call then finds it ready instead
                // of installing it on the UI thread (JITLOOP-B: an app's warm Play installed
                // ~24k staged links there, 1.2 s of UI blocks)
                if u.fns[id as usize].baseline_hint.load(Ordering::Relaxed) {
                    u.exec_note(id, crate::exec_profile::SPEC);
                    install_compiled(up, id, &code, map, &crelocs, false, None);
                    note_linked_digest(up, id, digest);
                    let u = &mut *up;
                    let d = u.fns[id as usize].spec_depth;
                    spec_enqueue_cached(up, &callees, d);
                    return Begin::Done(Split::Spec);
                }
                u.reload_specs.insert(id);
                let mut sc = SpecCode::new(&code, &map, &crelocs, false);
                sc.digest = digest;
                u.fns[id as usize].spec = Some(sc);
                u.fns[id as usize].spec_state = 1;
                u.exec_note(id, crate::exec_profile::SPEC);
                note_spec_built(options, &*up, id);
            }
            let u = &mut *up;
            let d = u.fns[id as usize].spec_depth;
            spec_enqueue_cached(up, &callees, d);
            return Begin::Done(Split::Spec);
        }
    }
    let epoch = PATCH_EPOCH.load(Ordering::SeqCst);
    let w0 = wall_ns();
    let c0 = if spec { 0 } else { cpu_ns() };
    let k = if spec { 4 } else { 0 };
    let front = {
        let _ph = rt_ph(0);
        split_front(up, id)
    };
    let front = match front {
        Ok(f) => f,
        Err(e) => return Begin::Done(Split::Failed(e)),
    };
    let mut slots = vec![id];
    if let Front::Opt(p, _) = &front {
        deferred_slots(p, &mut slots);
        // the callees go to the speculative workers now, not after this back end: the ones
        // O1 will inline (ready or deferred candidates) are left out
        let mut skip: Vec<u32> = p.callees.iter().map(|x| x.0).collect();
        skip.extend(p.deferred.iter().map(|x| x.0));
        let depth = if spec { (&*up).fns[id as usize].spec_depth } else { 0 };
        if !pipelined() || !defer_startup_root(up, id, depth) {
            let _ph = rt_ph(1);
            if !(spec && ahead_o3_builds_first_code(up, id)) {
                spec_enqueue_calls(up, id, &p.func, &skip, depth);
            }
        }
    }
    let _ph = rt_ph(2);
    // (its back end runs on the thread the front is served for)
    let holder = match owner::serving().1 {
        0 => owner::owner_tid(),
        requester => requester,
    };
    begin_flight(up, id, holder, &slots);
    let u = &mut *up;
    let e = &u.env;
    let env = x64::Env { slots: e.slots, tls_key: e.tls_key, tls_slow: e.tls_slow, resume: e.resume, opt_regs: !TIER1_ENABLED.load(Ordering::Relaxed), syms: e.syms, sym_class: e.sym_class, near: e.near };
    let (fold, rotate) = (u.opt.fold, u.opt.layout);
    let name = u.fns[id as usize].name.to_string();
    let w1 = wall_ns();
    SPLIT_NS[k].fetch_add(w1 - w0, Ordering::Relaxed);
    if !spec {
        let c1 = cpu_ns();
        main_rec(|r| {
            r.ns[2] += w1 - w0;
            r.cpu[0] += c1 - c0;
        });
    }
    let lc = loop_syms(u, id);
    let memo = bmemo::worthy(&*up, id);
    Begin::Back(BackWork { id, capture_unit: u.wasm_export_id, spec, front, slots, epoch, env, fold, rotate, lc, session, name, w1, memo })
}

impl BackWork {
    /// Optimises and generates the code (any thread, no unit state).
    pub(crate) fn run(self) -> BackDone {
        #[cfg(test)]
        if BACK_END_GATE.load(Ordering::SeqCst) == 1 {
            {
                let _seen = BACK_END_STOPPED.0.lock().unwrap_or_else(|e| e.into_inner());
                BACK_END_GATE.store(2, Ordering::SeqCst);
            }
            BACK_END_STOPPED.1.notify_all();
            while BACK_END_GATE.load(Ordering::SeqCst) == 2 {
                std::thread::yield_now();
            }
            if BACK_END_GATE.compare_exchange(4, 0, Ordering::SeqCst, Ordering::SeqCst).is_ok() {
                panic!("test panic in the held back end");
            }
        }
        #[cfg(test)]
        if BACK_END_GATE.load(Ordering::SeqCst) == 3 {
            {
                let _seen = BACK_END_STOPPED.0.lock().unwrap_or_else(|e| e.into_inner());
                BACK_ENDS_HELD.fetch_add(1, Ordering::SeqCst);
            }
            BACK_END_STOPPED.1.notify_all();
            while BACK_END_GATE.load(Ordering::SeqCst) == 3 {
                std::thread::yield_now();
            }
            BACK_ENDS_HELD.fetch_sub(1, Ordering::SeqCst);
        }
        let BackWork { id, capture_unit, spec, front, slots, epoch, env, fold, rotate, lc, session, name, w1, memo: worthy } = self;
        let options = &session.options;
        let runtime = &session.runtime;
        let done_out: relax_session::sync::Mutex<Vec<Deferred>> = relax_session::sync::Mutex::new(Vec::new());
        let tm = !spec && main_compile_log();
        let built = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<_, String> {
            let t0 = cpu_ns();
            let now = || if tm { wall_ns() } else { 0 };
            let mut bt = [0u64; 7];
            // the back-end memo (bmemo.rs): an earlier back end over the same preparation up to
            // slot names made this code; a miss keeps what the back end got for its entry
            let mut memo = None;
            if let Front::Opt(p, _) = &front {
                if worthy && bmemo::on(options) {
                    let a = now();
                    let k = bmemo::key(id, p, (fold, rotate, env.opt_regs, lc.is_some(), epoch));
                    let b = now();
                    let hit = bmemo::lookup(&k, p, lc.map(|x| x.0));
                    let c = now();
                    bt[0] += b - a;
                    bt[1] += c - b;
                    if let Some((opt, code, map, relocs, cg_ns, mut done, frame)) = hit {
                        // (the memo's copies carry no lowering: a baseline body gets this
                        // preparation's own, the input of its upgrade)
                        let opt = opt.map(|(f, inl, ns)| (std::sync::Arc::new(relax_backend::rir::Func { lowering: p.func.lowering.clone(), ..std::sync::Arc::unwrap_or_clone(f) }), inl, ns));
                        for (c, r) in &mut done {
                            if let (Ok((f, _)), Some(q)) = (r, p.deferred.iter().find(|d| d.0 == *c)) {
                                f.lowering = q.2.func.lowering.clone();
                            }
                        }
                        *done_out.lock().unwrap() = done;
                        note_frame(id, frame.0, frame.1, false);
                        if !spec {
                            main_rec(|r| if r.how == 4 { r.how = 6 });
                        }
                        let b2 = now();
                        let pc = crate::cache::pc_section(&map);
                        if tm {
                            bt[2] += b2 - c;
                            bt[6] += now() - b2;
                            main_rec(|r| for i in 0..7 { r.back[i] += bt[i] });
                        }
                        return Ok((opt, code, map, relocs, cg_ns, pc));
                    }
                    let a = now();
                    memo = Some((k, bmemo::SPrep::of(p)));
                    bt[3] += now() - a;
                }
            } else {
                bmemo::STATS[5].fetch_add(1, Ordering::Relaxed);
            }
            let (rir, opt) = match front {
                Front::Codegen(r) => (r, None),
                Front::Opt(p, prep_ns) => {
                    let mut done: Vec<Deferred> = Vec::new();
                    if !spec {
                        let n = relax_codegen::opt::inst_count(&p.func) as u32;
                        main_rec(|r| r.insts[0] += n);
                    }
                    let r = optimize_tree(options, id, p, &mut done);
                    *done_out.lock().unwrap() = done;
                    let (f, inl) = r?;
                    let f = std::sync::Arc::new(f);
                    let ns = cpu_ns() - t0 + prep_ns;
                    (f.clone(), Some((f, inl, ns)))
                }
            };
            let t1 = cpu_ns();
            let cg = tier0_codegen_rir(options, &rir, fold, rotate);
            crate::wasm_export::capture(capture_unit, id, &cg);
            let cg = with_loop_counters(cg, lc);
            let mut env = env;
            env.opt_regs &= !rir.baseline;
            compile_watch(Some((&format!("codegen {}", cg.name), relax_codegen::opt::inst_count(&cg))));
            let mps = crate::memstat::peak_start();
            let c = crate::memstat::tagged(crate::memstat::Tag::Codegen, || {
                let _arena = crate::zone_alloc::job("back-end job", runtime.burst_arena);
                relax_codegen::native::compile(options, &cg, &env).map(copied_out)
            });
            crate::memstat::note_big("codegen", &cg.name, mps, || cg_shape(&cg));
            compile_watch(None);
            let c = c?;
            let a = now();
            let frame = (c.frame_size, slot_bytes(&cg));
            note_frame(id, frame.0, frame.1, false);
            dump_o1(&cg, &c);
            code_sig(id, &cg, &c.code, c.alloc_sig, false);
            if let Some(u) = crate::syms::unit() {
                crate::syms::reloc_sig(u, || crate::syms::stable_fn_name(u, id), &c.code, &c.relocs, &c.pc_map);
            }
            let t2 = cpu_ns();
            bt[4] += now() - a;
            if !spec {
                let n = relax_codegen::opt::inst_count(&cg) as u32;
                main_rec(|r| {
                    r.cpu[1] += t1 - t0;
                    r.cpu[2] += t2 - t1;
                    r.insts[1] += n;
                });
            }
            let a = now();
            if let Some((k, prep)) = memo {
                bmemo::store(k, prep, &opt, &c.code, &c.pc_map, &c.relocs, t2 - t1, &done_out.lock().unwrap(), frame, t2 - t0, lc.map(|x| x.0));
            }
            let b = now();
            let pc = crate::cache::pc_section(&c.pc_map);
            if tm {
                bt[5] += b - a;
                bt[6] += now() - b;
                main_rec(|r| for i in 0..7 { r.back[i] += bt[i] });
            }
            Ok((opt, c.code, c.pc_map, c.relocs, t2 - t1, pc))
        }));
        let w2 = wall_ns();
        SPLIT_NS[if spec { 5 } else { 1 }].fetch_add(w2 - w1, Ordering::Relaxed);
        if !spec {
            main_rec(|r| r.ns[3] += w2 - w1);
        }
        let built = match built {
            Ok(r) => r,
            Err(p) => {
                let msg = p.downcast_ref::<&str>().map(|s| s.to_string()).or_else(|| p.downcast_ref::<String>().cloned()).unwrap_or_else(|| "panic".to_string());
                Err(if let Some(fatal) = p.downcast_ref::<crate::infer::diagnostics::FatalError>() { fatal.0.clone() } else { format!("internal compiler error in {}: {}", name, msg) })
            }
        };
        BackDone { id, spec, slots, epoch, built, done: done_out.into_inner().unwrap_or_default() }
    }
}

/// The finish of a split compile (unit call): the deferred candidates' RIR is stored, the slots
/// are no longer in flight, and the code is installed (or kept for the first call when
/// speculative). Restart: a live patch landed while the back end ran (build again from the new
/// source). Never runs a front.
pub(super) unsafe fn split_finish(up: *mut Unit, d: BackDone, guard: &mut FlightGuard) -> Split {
    let BackDone { id, spec, slots, epoch, built, done } = d;
    let session = unsafe { crate::jit::unit_session(up) };
    let options = &session.options;
    let _cost_install = relax_codegen::fncost::phase(6);
    let stale = PATCH_EPOCH.load(Ordering::SeqCst) != epoch;
    // (RELAX_MAIN_COMPILE_LOG: the finish's own work, by part)
    let tm = !spec && main_compile_log();
    let mut ft = if tm { wall_ns() } else { 0 };
    let mut lap = |i: usize| if tm {
        let e = wall_ns();
        main_rec(|r| r.fin[i] += e - ft);
        ft = e;
    };
    {
        let _ph = rt_ph(3);
        // the deferred inline candidates' RIR; then the slots are no longer in flight
        let done = if stale { Vec::new() } else { done };
        for (c, r) in done {
            match r {
                Ok((f, inl)) => {
                    let x = &(&*up).fns[c as usize];
                    if x.rir.as_ref().map_or(true, |r| upgrade_replaces(r, &f) && !x.building) {
                        store_rir(up, c, f, inl, 0, RIR_BESIDE);
                    }
                }
                Err(e) => {
                    (&mut *up).reload_errors.insert(c);
                    (&mut *up).fns[c as usize].build_err = Some(crate::zone_alloc::slots_with(|| Box::from(e.as_str())));
                },
            }
        }
        end_flight(up, &slots);
        guard.disarm();
    }
    lap(0);
    if stale {
        // a live patch landed while this back end ran: start over from the new source
        return if spec { Split::Spec } else { Split::Restart };
    }
    match built {
        Ok((opt, code, map, relocs, cg_ns, pc)) => {
            let u = &mut *up;
            if let Some((f, inl, ns)) = opt {
                if u.fns[id as usize].rir.is_none() {
                    let _ph = rt_ph(3);
                    let f = std::sync::Arc::try_unwrap(f).unwrap_or_else(|a| (*a).clone());
                    store_rir(up, id, f, inl, ns, RIR_OWN);
                }
            }
            lap(1);
            let u = &mut *up;
            u.stats.codegen_ns += cg_ns;
            u.fns[id as usize].cg_ns = cg_ns;
            if u.fns[id as usize].compiled {
                // built meanwhile by a nested compile: that code stays
                return if spec { Split::Spec } else { Split::Installed(u.fns[id as usize].code) };
            }
            u.stats.compiled += 1;
            if spec {
                SPEC_FNS.fetch_add(1, Ordering::Relaxed);
            }
            COMPILED_FNS.fetch_add(1, Ordering::Relaxed);
            crate::boot_stats::fn_installed(id, u.aux, code.len());
            if spec {
                // a speculative build is valid code whether or not it gets called: its record now,
                // encoded in the record batches as every install's is (a marked slot's too: its
                // O2 build replaces the entry, install_compiled)
                let ahead = ahead_o3_builds_first_code(up, id);
                let mut held = None;
                if let Some(c) = u.cache.take() {
                    let p = c.defer_record(u, id, &code, &relocs, &map, Some(pc));
                    u.cache = Some(c);
                    if let Some(p) = p {
                        if ahead {
                            held = Some(crate::zone_alloc::slots_with(|| std::sync::Arc::new(p)));
                        } else {
                            u.defer_cache_record(p);
                        }
                    }
                }
                let u = &mut *up;
                if u.fns[id as usize].spec.is_none() {
                    u.reload_specs.insert(id);
                    let baseline = u.fns[id as usize].rir.as_ref().is_some_and(|r| r.baseline);
                    let mut sc = SpecCode::new(&code, &map, &relocs, true);
                    sc.baseline = baseline;
                    sc.held = held;
                    u.fns[id as usize].spec = Some(sc);
                    u.fns[id as usize].spec_state = 1;
                    u.exec_note(id, crate::exec_profile::SPEC);
                    note_spec_built(options, &*up, id);
                    let d = u.fns[id as usize].spec_depth;
                    if !ahead {
                        spec_enqueue(up, id, d);
                    }
                }
                Split::Spec
            } else {
                let a = install_compiled_owned(up, id, code.into(), map, relocs.into(), true, Some(pc));
                lap(2);
                Split::Installed(a)
            }
        }
        // a speculative build's error is reported when (if) the program calls it; a lazy
        // compile's is installed as the slot's error stub
        Err(_) if spec => Split::Spec,
        Err(e) => Split::Installed(install_error(up, id, &e)),
    }
}

/// A speculative build of slot `id` driven from a background thread (rules I-PUB, I-PURE): its
/// type checks and lowering run here, off the owner (`take_prefronted`), the owner's part is the
/// take of that RIR (a publish), the back end runs here, the finish is a publish. A build that
/// needs a front only the owner could run is dropped whole: the slot stays for the program's own
/// lazy compile (O1 code stays deterministic for the cache). Nothing when the slot needs no build
/// any more. False: the process is ending on another thread (the caller queues it again).
pub(super) unsafe fn spec_build(up: *mut Unit, id: u32) -> bool {
    let _site = FrontSite::enter(6);
    SPEC_BACK_RAN.with(|b| b.set(false));
    let fresh = |up: *mut Unit| {
        let f = &(&*up).fns[id as usize];
        if f.building { SEED_RECURSIVE_SKIPPED.fetch_add(1, Ordering::Relaxed); }
        !SPEC_STOP.load(Ordering::SeqCst) && !(f.compiled || f.spec.is_some() || f.inflight.load(Ordering::Acquire) || f.building || f.build_err.is_some())
    };
    // a slot with a stored code entry links it (split_begin looks the disk cache up first): its
    // type check and lowering are not made ahead. One whose entry no longer links (a dependency
    // was edited) needs its front in the take, which bails for it (take_prefronted).
    let Some((front, stored)) = owner::publish(|| fresh(up).then(|| {
        let u = &mut *up;
        let stored = u.has_stored_entry(id) || u.cache.as_ref().is_some_and(|c| c.has_stored_alias(u, id));
        (u.front.clone(), stored)
    })) else { return true };
    if !stored {
        prefront_slot(&front, id);
    }
    let b = take_prefronted(&front, None, || {
        if !fresh(up) {
            return Begin::Done(Split::Spec);
        }
        COMPILE_LAST.store(wall_ns(), Ordering::Relaxed);
        split_begin(up, id, true)
    });
    drop(front);
    match b {
        Some(Begin::Back(w)) => {
            busy::note(busy::SPEC);
            let mut guard = FlightGuard::new(up, w.slots.clone());
            let d = w.run();
            owner::publish(|| split_finish(up, d, &mut guard));
            COMPILE_LAST.store(wall_ns(), Ordering::Relaxed);
            busy::touch();
            SPEC_BACK_RAN.with(|b| b.set(true));
            true
        }
        Some(Begin::Done(Split::Failed(e))) if e == YIELDED => false,
        Some(Begin::Done(Split::Failed(e))) => {
            spec_dropped(up as usize, id, || format!("its build failed: {e}"));
            true
        }
        Some(Begin::Done(_)) => true,
        None => {
            spec_take_dropped(up as usize, id);
            true
        }
    }
}

/// (publish) A tier build of slot `id`, whose RIR the settle released (`needs`): its instance may be
/// checked and lowered ahead again (FrontShared::unbuild). Returns `needs` and the shared front.
pub(super) unsafe fn refront_settled(up: *mut Unit, id: u32, needs: bool) -> (bool, std::sync::Arc<FrontShared>) {
    let u = &*up;
    if needs {
        if let FnKey::Inst(d, args) = &u.fns[id as usize].key {
            u.front.unbuild(&(*d, args.clone()));
        }
    }
    (needs, u.front.clone())
}

/// Rounds of fronts a background build's take may ask for (`take_prefronted`): each round fronts
/// every slot the take needed (the slot's own, its inline candidates'), so rounds follow the
/// inline depth
pub(super) const PREFRONT_ROUNDS: usize = 24;

pub const PREFRONT_SITE_NAMES: [&str; 9] = ["other", "O2", "O1v", "borrow", "O2 base", "counted", "spec", "O3", "reach"];

/// A background job's fronts (the checks and lowerings ahead its build makes off the owner for its
/// own takes), from before the first to the job's end: the job they count under (instrument,
/// PREFRONT_SITE_NAMES), and held (FRONTS_HELD): queue::cleanup_ahead sweeps none while one is.
/// A sweep between a build's front and its take took the lowering just made for it: the take
/// fronted again, or the build gave up ("front failed other") and left its slot to a lazy compile.
pub(super) struct FrontSite(pub(super) u8);

impl FrontSite {
    pub(super) fn enter(k: u8) -> Self {
        FRONTS_HELD.fetch_add(1, Ordering::SeqCst);
        FrontSite(FRONT_SITE.with(|s| s.replace(k)))
    }
}

impl Drop for FrontSite {
    fn drop(&mut self) {
        let _ = FRONT_SITE.try_with(|s| s.set(self.0));
        FRONTS_HELD.fetch_sub(1, Ordering::SeqCst);
    }
}

/// A background job holds its fronts (FrontSite). Asked under the lock a front is put under: a
/// job holds them from before it puts the first.
pub(super) fn fronts_held() -> bool {
    FRONTS_HELD.load(Ordering::SeqCst) != 0
}

pub(super) fn prefront_count(t0: u64) {
    let ns = cpu_ns() - t0;
    PREFRONTS[0].fetch_add(1, Ordering::Relaxed);
    PREFRONTS[1].fetch_add(ns, Ordering::Relaxed);
    let k = FRONT_SITE.try_with(|s| s.get()).unwrap_or(0) as usize;
    PREFRONT_SITE[k][0].fetch_add(1, Ordering::Relaxed);
    PREFRONT_SITE[k][1].fetch_add(ns, Ordering::Relaxed);
}

pub(crate) fn prefront_site_summary() -> String {
    PREFRONT_SITE_NAMES.iter().enumerate().filter(|(k, _)| PREFRONT_SITE[*k][0].load(Ordering::Relaxed) > 0)
        .map(|(k, n)| format!("{} {} ({:.0} ms)", n, PREFRONT_SITE[k][0].load(Ordering::Relaxed), PREFRONT_SITE[k][1].load(Ordering::Relaxed) as f64 / 1e6)).collect::<Vec<_>>().join(", ")
}

/// Fronts of one slot prefront_slot makes around the owner's evaluations: what one lowering could
/// not note until an earlier value was there (a static a promoted's lowering names), and a value
/// that does not evaluate, which leaves the front failed (a build's own lowering reports it)
pub(super) const WANT_ROUNDS: usize = 4;

/// Type-checks and lowers slot `id` on this thread, off the owner (its build takes the RIR,
/// take_lowered_ahead). False: nothing to take (not a plain instance, or lowering ahead refused
/// it: a trait shim, a provided crate's function). What its lowering finds unevaluated (constants,
/// statics, a body's promoted constants) goes to the owner, which evaluates it (rule I-PURE:
/// const_drain, this thread holding nothing while it waits), and the front is made again. Every
/// path to a build's front comes here: no build gives up on a value only the owner can make.
pub(super) fn prefront_slot(front: &FrontShared, id: u32) -> bool {
    if owner::is_owner() {
        return prefront_fail(AF_OTHER);
    }
    let _want = WantConsts::on();
    for _ in 0..WANT_ROUNDS {
        let noted = want_notes();
        if prefront_slot_once(front, id) {
            return true;
        }
        if want_notes() == noted {
            return false;
        }
        owner::call(owner::Class::Job, const_drain);
    }
    false
}

pub(super) fn prefront_slot_once(front: &FrontShared, id: u32) -> bool {
    match front.slot_keys.get(&id) {
        Some(FnKey::Closure(..)) => return prefront_closure(front, id),
        Some(FnKey::Plain(base)) => return prefront_twin(front, id, base),
        Some(FnKey::Ctfe(_)) => return prefront_fail(AF_NOT_BODY),
        _ => {}
    }
    let Some(FnKey::Inst(d, args)) = front.slot_keys.get(&id) else {
        prefront_fail(AF_NOT_BODY);
        return false;
    };
    let t0 = cpu_ns();
    let key = (d, args);
    if front.ahead.contains_key(&key) { PREFRONTS[4].fetch_add(1, Ordering::Relaxed); }
    let why = {
        let _preemptible = crate::preempt::Preemptible::on();
        let mut why = AF_OK;
        // twice at most: a body checked before the declarations were collected again leaves the
        // map in lower_ahead (stale), and is checked again under the current collection
        for _ in 0..2 {
            typeck_ahead(front, key.0, key.1.clone(), 0, false, false);
            PREFRONTS[2].fetch_add(cpu_ns() - t0, Ordering::Relaxed);
            why = lower_ahead(front, id, true);
            if why != AF_STALE || front.ahead.contains_key(&key) { break; }
        }
        why
    };
    let d = key.0;
    prefront_count(t0);
    prefronted(id);
    let ok = matches!(front.lowered.lock().unwrap_or_else(|e| e.into_inner()).get(&id), Some(LoweredState::Ready(_)));
    if !ok {
        let why = if why == AF_OK { AF_OTHER } else { why };
        prefront_fail(why);
        if tier1_trace() {
            let r = front_read("O3 front trace");
            eprintln!("O3 front of #{} not made off the owner: {} ({}) at {:?}", id, PREFRONT_FAIL_NAMES[why as usize], r.unit_of(front).prog.def_path(d), NEEDS_UNIT_AT.try_with(|a| a.get()).ok().flatten().map(|l| (l.file(), l.line())));
        }
    }
    ok
}

/// `prefront_slot` of a closure: lowered here from its parent's checked body, which the owner hands
/// over in a publish (an Arc; the parent's own build or the disk cache's check put it there). The
/// take checks the parent still has that body (take_lowered_ahead). False: the parent has no
/// checked body (its code came from the disk cache), or the lowering needs the unit.
pub(super) fn prefront_closure(front: &FrontShared, id: u32) -> bool {
    prefront_closure_as(front, id, id, None)
}

/// `prefront_closure` of closure `id`, its lowering kept for slot `into`: the closure, or (`plain`)
/// its unverified-mode twin (SPEC-V), lowered as the twin's locked build lowers it
/// (build_rir_lowered: the closure's body again under PLAIN_LOWER). Before, a closure's twin had
/// no front off the owner ("no body": prefront_twin takes an instance's body only), and the O3
/// build of a hot caller that inlines it left it out (a large app: a view's draw closures, a text
/// layout's closure, all unverified).
pub(super) fn prefront_closure_as(front: &FrontShared, into: u32, id: u32, plain: Option<u32>) -> bool {
    let Some(key @ FnKey::Closure(cfile, _, parent)) = front.slot_keys.get(&id) else { return prefront_fail(AF_NOT_BODY) };
    let up = front.unit.load(Ordering::Relaxed);
    let kept = owner::publish(|| unsafe { (&*up).body_of(parent, cfile).cloned() });
    if LOWERING_AHEAD.try_with(|a| a.get()).unwrap_or(true) {
        return prefront_fail(AF_NESTED);
    }
    let r = front_read("lower_ahead");
    let u = r.unit_of(front);
    // the parent's checked body is gone (dropped once its own code was complete, or its code came
    // from the disk cache): made again here, as lower_ahead_as makes an instance's. The closures of
    // a parent built long ago are what turns hot later (a benchmark's or a frame's callback): their
    // O3 builds bailed on this for the whole run and the closure ran baseline code
    let from_parent = kept.is_some();
    let body = match kept {
        Some(b) => b,
        None => {
            let Some(FnKey::Inst(d, args)) = front.slot_keys.get(&parent) else {
                prefront_fail(AF_NO_PARENT);
                return false;
            };
            let _preemptible = crate::preempt::Preemptible::on();
            let _ = crate::program::take_missing();
            let made = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| crate::typeck::try_codegen_body(&u.prog, &u.tcx, d, &args)));
            let missing = !crate::program::take_missing().is_empty();
            match made {
                Ok(Some(b)) if !missing && b.file == cfile => b,
                Err(p) if !p.is::<crate::preempt::NeedsUnit>() && !crate::preempt::is_cancelled(&*p) => std::panic::resume_unwind(p),
                _ => {
                    prefront_fail(AF_NO_PARENT);
                    return false;
                }
            }
        }
    };
    let epoch = u.tcx.collect_epoch.load(Ordering::SeqCst);
    if !front.alive.load(Ordering::SeqCst) || !body.errors.is_empty() || !statics_ready(u, &body) {
        if ahead_trace() {
            eprintln!("ahead-lower of closure #{} not tried: alive {} body errors {} statics ready {}", id, front.alive.load(Ordering::SeqCst), body.errors.len(), statics_ready(u, &body));
        }
        return prefront_fail(if front.alive.load(Ordering::SeqCst) { AF_NOT_READY } else { AF_OTHER });
    }
    {
        let mut pending = front.lowered.lock().unwrap_or_else(|e| e.into_inner());
        // a lowering from a body its parent no longer has (the take of the parent's own lowering
        // made ahead put the body that came from) is no front: its take refuses it (take_lowered_ahead: "closure parent body
        // differs"). Counted as made, it spent the slot's FRONT_TRIES, and the O3 build left the
        // closure out ("made, and needed again", with a front a round asked for more than once:
        // 109 of the 114 left-out lines of the runs of a scenario test of a large app, 11-20). Lowered again from
        // the body the parent has now.
        if from_parent && matches!(pending.get(&into), Some(LoweredState::Ready(l)) if l.body.as_ref().is_some_and(|b| !std::sync::Arc::ptr_eq(b, &body))) {
            if ahead_trace() {
                eprintln!("ahead-lower of closure #{}: lowered from a body its parent no longer has, lowered again", id);
            }
            pending.remove(&into);
        }
        if pending.contains_key(&into) {
            let ready = matches!(pending.get(&into), Some(LoweredState::Ready(_)));
            if ahead_trace() {
                eprintln!("ahead-lower of closure #{}: already {}", id, if ready { "lowered" } else { "pending/failed" });
            }
            return ready || prefront_fail(AF_PENDING);
        }
        pending.insert(into, LoweredState::Running);
    }
    let t0 = cpu_ns();
    let _preemptible = crate::preempt::Preemptible::on();
    let _ = crate::program::take_missing();
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        LOWERING_AHEAD.with(|a| a.set(true));
        let _guard = LowerAheadGuard;
        let _plain = PlainLower::enter(plain.map(|t| (id, t)));
        LOWER_AHEAD_IDS.with(|a| a.borrow_mut().body = Some(body.clone()));
        let (mut func, _) = lower_checked_body(u, id, &key, &body)?;
        if !crate::coverage::on() { func.digest = Some(crate::gate::take(&func)); }
        crate::lower::rt_check_notes(u, into, &func);
        let (callees, consts, tls) = LOWER_AHEAD_IDS.with(|a| { let mut a = a.borrow_mut(); (std::mem::take(&mut a.keys), std::mem::take(&mut a.consts), std::mem::take(&mut a.tls)) });
        Ok::<_, String>(LoweredAhead { epoch, file: u.fns[into as usize].file, func, body: plain.is_none().then(|| body.clone()), callees, consts, tls })
    }));
    let missing = !crate::program::take_missing().is_empty();
    let mut why = AF_OK;
    let ready = match r {
        Ok(Ok(r)) if !missing => Some(r),
        Err(p) if !p.is::<crate::preempt::NeedsUnit>() && !crate::preempt::is_cancelled(&*p) => std::panic::resume_unwind(p),
        Err(_) => {
            owner::pure_note(owner::PURE_AHEAD_BAIL);
            why = AF_NEEDS_UNIT;
            None
        }
        Ok(Ok(_)) => {
            why = AF_MISSING;
            None
        }
        Ok(Err(e)) => {
            if ahead_trace() {
                eprintln!("ahead-lower of closure #{} made nothing: {}", id, e);
            }
            why = AF_OTHER;
            None
        }
    };
    prefront_count(t0);
    let ok = ready.is_some();
    {
        let mut pending = front.lowered.lock().unwrap_or_else(|e| e.into_inner());
        if transient_ahead_fail(why) {
            pending.remove(&into);
        } else if let Some(slot) = pending.get_mut(&into) {
            *slot = ready.map_or(LoweredState::Failed, LoweredState::Ready);
        }
    }
    lowered_end();
    if !ok {
        prefront_fail(why);
    }
    ok
}

pub(super) fn prefronted(id: u32) {
    let mut s = PREFRONTED.lock().unwrap_or_else(|e| e.into_inner());
    if crate::zone_alloc::kept_with(|| s.get_or_insert_with(Default::default).insert(id)) { PREFRONTS[3].fetch_add(1, Ordering::Relaxed); }
}

/// The take of a background build (rules I-PUB, I-PURE): `take` runs as a publish that may run no
/// front; a slot it needed a front for is fronted here (`prefront_slot`) and `take` runs again.
/// A slot is fronted again when its lowering was taken and is needed again (each slot at most
/// FRONT_TRIES times). `leave_out` (O2 builds): once an inline candidate's front cannot be
/// made, a last round builds without the candidates that still need fronts (they stay calls,
/// FRONTS_DONE, as O3's snapshot leaves them out). None: the build bails (a front lowering ahead
/// cannot make, an initializer, JIT code, a wait; counted in owner::BAILS and, with its cause, in
/// TAKE_DROP), and is dropped whole. `leave_out`: the O2 build's slot.
/// Its takes are a build tree's: the build's inline candidates (and the callees its facts read)
/// are built first, bottom-up, each in its own takes (build_children), and the build is taken
/// again; such a round is no front round (its depth no longer spends PREFRONT_ROUNDS).
#[track_caller]
pub(super) fn take_prefronted<R>(front: &FrontShared, leave_out: Option<u32>, mut take: impl FnMut() -> R) -> Option<R> {
    let mut fronted: Vec<(u32, u8)> = Vec::new();
    let mut why = (TD_ROUNDS, AF_OK, u32::MAX);
    let mut last = false;
    let mut tree = Tree::default();
    let mut rounds = 0;
    while rounds < PREFRONT_ROUNDS {
        let tree_ref = &tree;
        let r = owner::publish_or_bail(|| {
            // (on the owner, for this take only) lowerings this round takes go back if it bails
            let _back = TakenBack::start();
            let _done = FrontsDone::set(last);
            let _tree = TreeTake::enter(tree_ref, &[]);
            let r = take();
            TakenBack::keep();
            r
        });
        match r {
            Ok(r) => return Some(r),
            Err(b) if b.what == "build" => {
                let up = front.unit.load(Ordering::Acquire);
                let asker = b.slots.first().copied().unwrap_or(u32::MAX);
                if !unsafe { build_children(up, front, PATCH_EPOCH.load(Ordering::SeqCst), &[], asker, &b.builds, &mut tree) } {
                    why = (TD_TREE, AF_OK, asker);
                    break;
                }
            }
            Err(b) => {
                rounds += 1;
                if b.slots.is_empty() {
                    why = (match b.what { "front" => TD_NO_SLOT, "initializer" => TD_INITIALIZER, "jit" => TD_JIT, _ => TD_WAIT }, AF_OK, u32::MAX);
                    break;
                }
                // (the last round left out the candidates: what still bails is the root's own)
                if last {
                    break;
                }
                let mut failed = None;
                for s in b.slots {
                    let tries = match fronted.iter_mut().find(|x| x.0 == s) {
                        Some(x) => { x.1 += 1; x.1 }
                        None => { fronted.push((s, 1)); 1 }
                    };
                    if tries > FRONT_TRIES {
                        failed.get_or_insert((s, AF_OK, false));
                        why = (TD_REFRONT, AF_OK, s);
                        continue;
                    }
                    let _ = PREFRONT_WHY.try_with(|w| w.set(AF_OK));
                    if !prefront_slot(front, s) {
                        let af = PREFRONT_WHY.try_with(|w| w.get()).unwrap_or(AF_OK);
                        if failed.is_none() {
                            failed = Some((s, af, true));
                        }
                    }
                }
                if let Some((s, af, front_failed)) = failed {
                    if front_failed {
                        why = (TD_FRONT, af, s);
                    }
                    let Some(root) = leave_out else { break };
                    // (O2 census: the front that sent the build to its last round)
                    O2_FRONT_FAILS[(s != root) as usize][if front_failed { af } else { AF_OK } as usize].fetch_add(1, Ordering::Relaxed);
                    if o2_trace() {
                        let at = if af == AF_NEEDS_UNIT { NEEDS_UNIT_AT.try_with(|a| a.get()).ok().flatten().map(|l| format!(" at {}:{}", l.file(), l.line())).unwrap_or_default() } else { String::new() };
                        let whose = if s == root { "own front".to_string() } else {
                            let kind = match front.slot_keys.get(&s) { Some(FnKey::Inst(..)) => "inst", Some(FnKey::Closure(..)) => "closure", Some(FnKey::Plain(_)) => "twin", Some(FnKey::Ctfe(_)) => "ctfe", Some(FnKey::Glue(..)) => "glue", _ => "other" };
                            format!("candidate #{} ({}) front", s, kind)
                        };
                        eprintln!("relax O2: #{} {} not made off the owner: {}{}", root, whose, if front_failed { PREFRONT_FAIL_NAMES[af as usize] } else { "fronted 3 times" }, at);
                    }
                    last = true;
                }
            }
        }
    }
    owner::BAILS[owner::BAIL_DROPPED].fetch_add(1, Ordering::Relaxed);
    let _ = TAKE_DROP.try_with(|d| d.set(why));
    None
}

/// Fronts of one slot a take may ask for (take_prefronted)
pub(super) const FRONT_TRIES: u8 = 3;

// ------------------------------------------------------------ build trees (one body per take)
//
// A background build's take prepares one body (rule I-PUB: a take is bounded). Inside a build
// tree's take (TreeTake) a preparation builds none of its inline candidates or fact callees
// itself: one without the body it would inline is asked for (tree_ask), the preparation reports
// all of them and bails ("build"), and its thread builds them first, bottom-up, each in its own
// takes (build_children), as the preparation would have built them; then it takes the body again,
// which now snapshots their stored RIR. Before, every candidate was built inside the take, and a
// candidate that needed a front bailed the whole tree: rounds of the inline depth, each preparing
// every level again (an O2 build of a deep tree held the owner 20 ms a round, 11-22).

/// How a build tree's child is built (its take, tree_child): the call the preparation that asked
/// for it would have made inside its own take. Low bits: split_front_as Tier0 (a locked build's
/// `build_rir`), split_front_as Normal, split_upgrade, split_normal; flags: the O2 flag of the asking
/// preparation (its `full`: O2Scope), RT_KEEP
pub(super) const HOW_T0: u8 = 0;

pub(super) const HOW_NEW: u8 = 1;

pub(super) const HOW_UP: u8 = 2;

pub(super) const HOW_BESIDE: u8 = 3;

pub(super) const HOW_O2: u8 = 4;

pub(super) const HOW_RT: u8 = 8;

/// One root build's tree (take_prefronted, build_off_owner, compile_tier1, counted_build): the
/// children its thread ran (built, or nothing to build), by slot and whether it was the slot's
/// upgrade (HOW_UP, HOW_BESIDE: a locked build's candidate is built, then upgraded, in one
/// preparation; tree_class), and those it could not build now (`left`: left out of their callers,
/// whose bodies are provisional, as FRONTS_DONE leaves a candidate out)
#[derive(Default)]
pub(super) struct Tree {
    pub(super) done: std::collections::HashSet<(u32, bool)>,
    pub(super) left: std::collections::HashSet<u32>,
}

/// A child's `done` key: its slot, and whether `how` upgrades it
pub(super) fn tree_class(c: u32, how: u8) -> (u32, bool) {
    (c, how & 3 >= HOW_UP)
}

/// (owner) the build tree a take belongs to: its requester's Tree (the requester waits for the
/// take), the ancestors open in it, what its preparations asked for
pub(super) struct TreeScope {
    pub(super) tree: *const Tree,
    pub(super) open: *const [u32],
    pub(super) asks: Vec<(u32, u8)>,
}

/// (owner) TREE for one take; the scope it replaced comes back after it
pub(super) struct TreeTake(pub(super) Option<TreeScope>);

impl TreeTake {
    pub(super) fn enter(tree: &Tree, open: &[u32]) -> TreeTake {
        TreeTake(TREE.with(|t| t.borrow_mut().replace(TreeScope { tree, open, asks: Vec::new() })))
    }
}

impl Drop for TreeTake {
    fn drop(&mut self) {
        let prev = self.0.take();
        let _ = TREE.try_with(|t| *t.borrow_mut() = prev);
    }
}

/// tree_ask: not inside a build tree's take (build it as before); open; run already; left out; asked
pub(super) const TREE_OUT: u8 = 0;

pub(super) const TREE_OPEN: u8 = 1;

pub(super) const TREE_DONE: u8 = 2;

pub(super) const TREE_LEFT: u8 = 3;

pub(super) const TREE_ASKED: u8 = 4;

/// Slot `c` is an ancestor in this build tree's take: open, as a slot this request builds is
/// (open_here), so a child never asks for the body that asked for it (cycles resolve as they do
/// in the recursion, inline_cycle).
pub(super) fn tree_open(c: u32) -> bool {
    owner::bailing() && TREE.try_with(|t| t.borrow().as_ref().is_some_and(|s| unsafe { (*s.open).contains(&c) })).unwrap_or(false)
}

/// (a preparation) inline candidate or fact callee `c` would be built now (`how`): inside a build
/// tree's take it is not. Run already (TREE_DONE): as a build that made nothing, what it has now
/// is what the preparation reads. Left out (TREE_LEFT): the caller's body is pending on it.
/// Asked (TREE_ASKED): its thread builds it first (with the O2 and real-time flags of this
/// preparation), and the preparation bails at its end (tree_bail).
pub(super) fn tree_ask(c: u32, how: u8) -> u8 {
    if !owner::bailing() {
        return TREE_OUT;
    }
    TREE.try_with(|t| {
        let mut t = t.borrow_mut();
        let Some(s) = t.as_mut() else { return TREE_OUT };
        let tree = unsafe { &*s.tree };
        if unsafe { (*s.open).contains(&c) } {
            TREE_OPEN
        } else if tree.left.contains(&c) {
            TREE_LEFT
        } else if tree.done.contains(&tree_class(c, how)) {
            TREE_DONE
        } else {
            let how = how | if o2_build() { HOW_O2 } else { 0 } | if RT_KEEP.with(|k| k.get()) { HOW_RT } else { 0 };
            if !s.asks.iter().any(|x| x.0 == c) {
                s.asks.push((c, how));
            }
            TREE_ASKED
        }
    }).unwrap_or(TREE_OUT)
}

/// Whether a preparation inside a build tree's take may ask for `c` (tree_ask) in place of the
/// build the recursion runs: a child's take makes the split calls (tree_child), which refuse a
/// constant-evaluation twin (split_normal a sandbox body too); a build that is not deferred, and a
/// fact's build, make those on the owner in place, as before
pub(super) fn tree_askable(u: &Unit, c: u32, defer: bool) -> bool {
    defer || !matches!(u.fns[c as usize].key, FnKey::Ctfe(_) | FnKey::Sandbox(_))
}

/// The asks of this build tree's take so far (a preparation's own start after them)
pub(super) fn tree_asks_len() -> usize {
    TREE.try_with(|t| t.borrow().as_ref().map_or(0, |s| s.asks.len())).unwrap_or(0)
}

/// The end of slot `id`'s preparation inside a build tree's take: what it asked for since `n0`
/// bails the take ("build"), every child at once.
pub(super) fn tree_bail(id: u32, n0: usize) {
    let asks = TREE.try_with(|t| t.borrow_mut().as_mut().map(|s| s.asks.split_off(n0.min(s.asks.len())))).ok().flatten().unwrap_or_default();
    if !asks.is_empty() {
        TREE_STATS[TS_ASKED].fetch_add(1, Ordering::Relaxed);
        std::panic::resume_unwind(Box::new(crate::preempt::PublishBail { what: "build", slots: vec![id], builds: asks, flight: None }));
    }
}

pub(super) const TS_TREES: usize = 0;

pub(super) const TS_TAKES: usize = 1;

pub(super) const TS_PREPARED: usize = 2;

pub(super) const TS_NOTHING: usize = 3;

pub(super) const TS_LEFT: usize = 4;

pub(super) const TS_NODES: usize = 5;

pub(super) const TS_ASKED: usize = 6;

pub(super) const TS_DEEPEST: usize = 7;

pub(crate) fn tree_summary() -> String {
    const N: [&str; 8] = ["trees", "takes", "prepared", "nothing to build", "left out", "nodes", "preparations that asked", "deepest"];
    N.iter().enumerate().map(|(i, n)| format!("{} {}", n, TREE_STATS[i].load(Ordering::Relaxed))).collect::<Vec<_>>().join(", ")
}

/// What one node of a build tree's take came to (tree_take)
pub(super) enum TreeOut {
    Prepared(Prep),
    /// it has RIR now, or an error, or no upgrade applies
    Nothing,
    /// its own children first
    Asked(Vec<(u32, u8)>),
    /// fronts only this thread can make (rule I-PURE)
    Fronts(Vec<u32>),
    /// it cannot be built now (an initializer, JIT code, a wait, a panic)
    Failed,
    /// the process ends on another thread
    Yielded,
}

/// (owner, a build tree's take) child `c`'s preparation, the call `how` names (tree_ask), under
/// the asking preparation's O2 and real-time flags. None: nothing to build.
pub(super) unsafe fn tree_child(up: *mut Unit, c: u32, how: u8) -> Result<Option<Prep>, String> {
    let _o2 = O2Scope::set(how & HOW_O2 != 0);
    let _rt = (how & HOW_RT != 0).then(RtKeepOn::on);
    match how & 3 {
        HOW_T0 | HOW_NEW => match split_front_as(up, c, if how & 3 == HOW_T0 { RirMode::Tier0 } else { RirMode::Normal }) {
            Ok(Front::Opt(p, _)) => Ok(Some(p)),
            Ok(Front::Codegen(_)) => Ok(None),
            Err(e) if e == YIELDED => Err(e),
            Err(_) => Ok(None),
        },
        HOW_UP => Ok(split_upgrade(up, c)),
        _ => Ok(split_normal(up, c)),
    }
}

/// (owner) a build tree's take of `nodes`: their preparations one after another, stopping between
/// them once a program request waits (the caller takes the rest in its next take).
pub(super) unsafe fn tree_take(up: *mut Unit, tree_ref: &Tree, nodes: &[(u32, u8, &[u32])]) -> Vec<TreeOut> {
    let _kept = KeptCopies;
    let _done = FrontsDone::set(false);
    let mut out = Vec::with_capacity(nodes.len());
    for (i, &(c, how, open)) in nodes.iter().enumerate() {
        if i > 0 && owner::program_waiting() {
            break;
        }
        let _t = TreeTake::enter(tree_ref, open);
        let _ = owner::take_needs();
        let back = TakenBack::start();
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| tree_child(up, c, how)));
        let o = match r {
            Ok(Ok(Some(p))) => {
                TakenBack::keep_for_copies();
                TreeOut::Prepared(p)
            }
            Ok(Ok(None)) => TreeOut::Nothing,
            Ok(Err(_)) => TreeOut::Yielded,
            Err(p) => match p.downcast::<crate::preempt::PublishBail>() {
                Ok(b) if b.what == "build" => TreeOut::Asked(b.builds),
                Ok(b) if b.what == "front" && !b.slots.is_empty() => TreeOut::Fronts(b.slots),
                Ok(_) => TreeOut::Failed,
                Err(p) if p.is::<crate::preempt::OwnerBusy>() => std::panic::resume_unwind(p),
                Err(_) => TreeOut::Failed,
            },
        };
        drop(back);
        out.push(o);
    }
    let _ = owner::take_needs();
    out
}

/// The fronts of a build tree's new children (`ids`), made before their takes, in one batch: of the
/// bodies their takes lower (an instance's or a closure's, not lowered ahead yet). An accelerator
/// only: a take still asks for any front it needs.
pub(super) fn prefront_kids(front: &FrontShared, ids: &[(u32, u8)]) {
    for &(c, how) in ids {
        if how & 3 == HOW_UP || !matches!(front.slot_keys.get(&c), Some(FnKey::Inst(..) | FnKey::Closure(..))) {
            continue;
        }
        if matches!(front.lowered.lock().unwrap_or_else(|e| e.into_inner()).get(&c), Some(LoweredState::Ready(_) | LoweredState::Running)) {
            continue;
        }
        let _ = prefront_slot(front, c);
    }
}

const TREE_WAVE_CAP: usize = 16;

pub(super) unsafe fn build_children(up: *mut Unit, front: &FrontShared, epoch0: u64, anc: &[u32], asker: u32, asks: &[(u32, u8)], tree: &mut Tree) -> bool {
    build_children_batch(up, front, epoch0, anc, &[(asker, asks.to_vec())], tree)
}

/// Builds the children of all asking preparations, bottom-up in waves. Each child keeps its
/// own ancestor chain for cycle detection. One finish stores the wave before any retry can
/// snapshot it. A patch or an abandoned take ends the whole batch.
pub(super) unsafe fn build_children_batch(up: *mut Unit, front: &FrontShared, epoch0: u64, anc: &[u32], groups: &[(u32, Vec<(u32, u8)>)], tree: &mut Tree) -> bool {
    if owner::is_owner() || up.is_null() {
        return false;
    }
    TREE_STATS[TS_TREES].fetch_add(1, Ordering::Relaxed);
    let session = unit_session(up);
    let options = &session.options;
    struct Node {
        id: u32,
        how: u8,
        /// The original group and the chain of subsequently discovered parents.
        asker: u32,
        parent: Option<usize>,
        depth: u16,
        /// fronts its takes needed, with their tries
        tries: Vec<(u32, u8)>,
    }
    let mut nodes: Vec<Node> = Vec::new();
    let mut kids = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for (asker, asks) in groups {
        for &(id, how) in asks {
            let key = tree_class(id, how);
            if id != *asker && !anc.contains(&id) && !tree.done.contains(&key) && seen.insert(key) {
                nodes.push(Node { id, how, asker: *asker, parent: None, depth: 0, tries: Vec::new() });
                kids.push((id, how));
            }
        }
    }
    prefront_kids(front, &kids);
    TREE_STATS[TS_NODES].fetch_add(nodes.len() as u64, Ordering::Relaxed);
    let mut buckets: Vec<Vec<usize>> = vec![(0..nodes.len()).rev().collect()];
    while let Some(bucket) = buckets.last_mut() {
        if bucket.is_empty() {
            buckets.pop();
            continue;
        }
        let mut piece: Vec<usize> = Vec::new();
        while piece.len() < TREE_WAVE_CAP {
            let Some(i) = bucket.pop() else { break };
            let key = tree_class(nodes[i].id, nodes[i].how);
            if !tree.done.contains(&key) && !piece.iter().any(|&j| tree_class(nodes[j].id, nodes[j].how) == key) {
                piece.push(i);
            }
        }
        if piece.is_empty() { continue; }
        let depth = nodes[piece[0]].depth;
        TREE_STATS[TS_DEEPEST].fetch_max(u64::from(depth) + 1, Ordering::Relaxed);
        let chains: Vec<_> = piece.iter().map(|&i| {
            let mut open = Vec::with_capacity(anc.len() + 1 + depth as usize);
            open.extend_from_slice(anc);
            open.push(nodes[i].asker);
            let start = open.len();
            let mut parent = nodes[i].parent;
            while let Some(p) = parent {
                open.push(nodes[p].id);
                parent = nodes[p].parent;
            }
            open[start..].reverse();
            open
        }).collect();
        let ask: Vec<_> = piece.iter().zip(&chains).map(|(&i, open)| (nodes[i].id, nodes[i].how, open.as_slice())).collect();
        let tree_ref: &Tree = tree;
        let r = owner::publish_or_bail(|| {
            if !front.alive.load(Ordering::SeqCst) || front.unit.load(Ordering::Acquire) != up {
                return None;
            }
            Some(tree_take(up, tree_ref, &ask))
        });
        let Ok(Some(outs)) = r else { return false };
        TREE_STATS[TS_TAKES].fetch_add(1, Ordering::Relaxed);
        // (the nodes it did not reach, a program request waiting: again as they were)
        for &i in piece[outs.len()..].iter().rev() {
            bucket.push(i);
        }
        let mut done: Vec<Deferred> = Vec::new();
        let mut again: Vec<usize> = Vec::new();
        let mut new_kids: Vec<(u32, u8, usize)> = Vec::new();
        for (k, o) in outs.into_iter().enumerate() {
            let i = piece[k];
            let c = nodes[i].id;
            let key = tree_class(c, nodes[i].how);
            match o {
                TreeOut::Prepared(prep) => {
                    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| optimize_tree(options, c, prep, &mut done)));
                    done.push(match r { Ok(r) => (c, r), Err(p) => optimize_tree_panicked(up, c, p) });
                    tree.done.insert(key);
                    TREE_STATS[TS_PREPARED].fetch_add(1, Ordering::Relaxed);
                }
                TreeOut::Nothing => {
                    tree.done.insert(key);
                    TREE_STATS[TS_NOTHING].fetch_add(1, Ordering::Relaxed);
                }
                TreeOut::Yielded => return false,
                TreeOut::Failed => {
                    tree.done.insert(key);
                    tree.left.insert(c);
                    TREE_STATS[TS_LEFT].fetch_add(1, Ordering::Relaxed);
                }
                TreeOut::Asked(asks) => {
                    again.push(i);
                    // (not done, not open in its take: one that another node asked for and is not
                    // built yet gets a node here too; the first of them to run builds it)
                    for (g, how) in asks {
                        if !tree.done.contains(&tree_class(g, how)) && !new_kids.iter().any(|x| tree_class(x.0, x.1) == tree_class(g, how) && x.2 == i) {
                            new_kids.push((g, how, i));
                        }
                    }
                }
                TreeOut::Fronts(slots) => {
                    let mut made = true;
                    for s in slots {
                        let tries = match nodes[i].tries.iter_mut().find(|x| x.0 == s) {
                            Some(x) => { x.1 += 1; x.1 }
                            None => { nodes[i].tries.push((s, 1)); 1 }
                        };
                        if tries > FRONT_TRIES || !prefront_slot(front, s) {
                            made = false;
                            break;
                        }
                    }
                    if made {
                        again.push(i);
                    } else {
                        tree.done.insert(key);
                        tree.left.insert(c);
                        TREE_STATS[TS_LEFT].fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        }
        if !done.is_empty() {
            owner::publish(|| o3_candidates_finish(up, epoch0, done));
        }
        // a patch landed: nothing prepared before it is stored, and the tree ends
        if PATCH_EPOCH.load(Ordering::SeqCst) != epoch0 {
            return false;
        }
        // a node that asked goes back under its new children
        for &i in again.iter().rev() {
            bucket.push(i);
        }
        if new_kids.is_empty() { continue; }
        seen.clear();
        let batch: Vec<_> = new_kids.iter().filter_map(|&(id, how, _)| {
            seen.insert(tree_class(id, how)).then_some((id, how))
        }).collect();
        prefront_kids(front, &batch);
        let mut child_bucket = Vec::with_capacity(new_kids.len());
        for &(g, how, i) in new_kids.iter().rev() {
            nodes.push(Node { id: g, how, asker: nodes[i].asker, parent: Some(i), depth: nodes[i].depth.saturating_add(1), tries: Vec::new() });
            child_bucket.push(nodes.len() - 1);
        }
        buckets.push(child_bucket);
        TREE_STATS[TS_NODES].fetch_add(new_kids.len() as u64, Ordering::Relaxed);
    }
    true
}

/// (owner, inside a take) FRONTS_DONE for this take only
pub(super) struct FrontsDone(pub(super) bool);

impl FrontsDone {
    pub(super) fn set(on: bool) -> FrontsDone {
        FrontsDone(FRONTS_DONE.with(|f| f.replace(on)))
    }
}

impl Drop for FrontsDone {
    fn drop(&mut self) {
        let _ = FRONTS_DONE.try_with(|f| f.set(self.0));
    }
}

/// TAKEN_BACK for one take (or one O3 candidate's preparation in it, o3_candidates_begin): what is
/// left in it when it ends gives back (a bail's unwind). (A scope started inside another one --
/// a request served while a take waits -- has its own list, and the outer one's comes back after it.)
pub(super) struct TakenBack(pub(super) Option<Vec<(*mut Unit, u32, relax_backend::rir::Func)>>);

impl TakenBack {
    pub(super) fn start() -> TakenBack {
        TakenBack(TAKEN_BACK.try_with(|t| t.borrow_mut().replace(Vec::new())).ok().flatten())
    }
    /// the take ends without bailing: its lowerings stay taken
    pub(super) fn keep() {
        let _ = TAKEN_BACK.try_with(|t| *t.borrow_mut() = None);
    }
    /// (o3_candidates_begin) one candidate was prepared: its lowerings stay taken, and the take's
    /// later candidates get copies of them (TAKEN_KEPT, until the take ends: KeptCopies)
    pub(super) fn keep_for_copies() {
        let kept = TAKEN_BACK.try_with(|t| t.borrow_mut().as_mut().map(std::mem::take)).ok().flatten().unwrap_or_default();
        let _ = TAKEN_KEPT.try_with(|k| k.borrow_mut().extend(kept));
    }
    /// a preparation inside a take finished with lowering `func` of slot `id` (taken ahead)
    pub(super) fn note(up: *mut Unit, id: u32, func: relax_backend::rir::Func) {
        let _ = TAKEN_BACK.try_with(|t| if let Some(v) = t.borrow_mut().as_mut() { v.push((up, id, func)) });
    }
    /// slot `id`'s lowering, which a finished preparation of this take took already: a copy for
    /// a second preparation of the slot in the same take (two inline candidates that both inline
    /// it; their RIR is stored only by the finish), as a build outside a take lowers it again.
    /// Without it the second one needed a front that was made already, every round: a warm
    /// launch left sort's stable_partition and small_sort out of quicksort's O3 build for good.
    pub(super) fn copy(up: *const Unit, id: u32) -> Option<relax_backend::rir::Func> {
        let find = |v: &[(*mut Unit, u32, relax_backend::rir::Func)]| v.iter().rev().find(|x| x.0 as *const Unit == up && x.1 == id).map(|x| x.2.clone());
        TAKEN_BACK.try_with(|t| t.borrow().as_deref().and_then(find)).ok().flatten()
            .or_else(|| TAKEN_KEPT.try_with(|k| find(&k.borrow())).ok().flatten())
    }
}

/// (o3_candidates_begin) TAKEN_KEPT for one take of candidates: emptied when it ends
pub(super) struct KeptCopies;

impl Drop for KeptCopies {
    fn drop(&mut self) {
        let kept = TAKEN_KEPT.try_with(|k| std::mem::take(&mut *k.borrow_mut())).unwrap_or_default();
        drop(kept);
    }
}

impl Drop for TakenBack {
    fn drop(&mut self) {
        let outer = self.0.take();
        let back = TAKEN_BACK.try_with(|t| std::mem::replace(&mut *t.borrow_mut(), outer)).ok().flatten().unwrap_or_default();
        for (up, id, func) in back {
            // (a slot whose body the take stored keeps that: nothing to take again. One that still
            // lacks the body this lowering builds takes it again: also a slot whose RIR is an O2
            // build's full body, whose normal body for callers below O2 comes from a fresh lowering.
            // Kept taken there, the next round needed its front made again, and once its tries were
            // spent the O3 build left the candidate out: a large app's draw kept i32::saturating_add and a
            // damage walk's closure calls)
            if lowering_wanted(unsafe { &(&*up).fns[id as usize] }) {
                give_back_lowered(unsafe { &*up }, id, func);
            }
        }
    }
}

/// Why a take_prefronted dropped its build (TAKE_DROP: the cause, the AF_* reason of a failed
/// front, the slot it was for)
pub(super) const TD_ROUNDS: u8 = 0;

pub(super) const TD_NO_SLOT: u8 = 1;

pub(super) const TD_INITIALIZER: u8 = 2;

pub(super) const TD_JIT: u8 = 3;

pub(super) const TD_WAIT: u8 = 4;

pub(super) const TD_REFRONT: u8 = 5;

pub(super) const TD_FRONT: u8 = 6;

/// its build tree ended (build_children: a patch landed, the process ends, the unit is gone)
pub(super) const TD_TREE: u8 = 7;

pub(super) const TD_NAMES: [&str; 8] = ["rounds", "front without slot", "initializer", "jit", "wait", "front again", "front failed", "tree ended"];

/// One inline candidate's build inside a background build's take (rule I-PURE): when it needs fronts
/// only the owner could run (its own, or its candidates'), their slots go to `needs` and it is left
/// out for now (None). Outside a take nothing bails, and `f` runs as it is.
pub(super) fn collect_fronts<R>(needs: &mut Vec<u32>, f: impl FnOnce() -> R) -> Option<R> {
    COLLECTING.with(|c| c.set(c.get() + 1));
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
    COLLECTING.with(|c| c.set(c.get() - 1));
    match r {
        Ok(r) => Some(r),
        Err(p) => match p.downcast::<crate::preempt::PublishBail>() {
            Ok(b) if b.what == "front" && !b.slots.is_empty() => {
                for s in b.slots {
                    if !needs.contains(&s) {
                        needs.push(s);
                    }
                }
                None
            }
            Ok(b) => std::panic::resume_unwind(b),
            Err(p) => std::panic::resume_unwind(p),
        },
    }
}

/// The end of a preparation's candidate builds inside a take: every front they needed (`needs`,
/// and those noted without unwinding: owner::note_needs) bails the take at once (the thread fronts
/// them in one batch, `take_prefronted`, and takes again).
/// Returns the slots left out instead (FRONTS_DONE): the body's pending slots (Func::pending).
#[must_use]
pub(super) fn bail_for_fronts(mut needs: Vec<u32>) -> Vec<u32> {
    if !owner::bailing() {
        return Vec::new();
    }
    for s in owner::take_needs() {
        if !needs.contains(&s) {
            needs.push(s);
        }
    }
    // the take's thread made what it could: candidates that still need a front stay out of the
    // snapshot (not inlined: called), the root's build goes on (rule I-PURE) -- provisional, its
    // completion built once the fronts can be made (complete_provisional)
    if FRONTS_DONE.with(|f| f.get()) {
        return needs;
    }
    if !needs.is_empty() {
        std::panic::resume_unwind(Box::new(crate::preempt::PublishBail { what: "front", slots: needs, builds: Vec::new(), flight: None }));
    }
    Vec::new()
}

/// An inside-a-take build that needs a front (owner::note_needs has its slot): not built, no error
pub(super) const NEEDS_FRONT: &str = "relax: needs a front off the owner";

/// `build_rir_mode` inside a background build's take: a candidate whose front only the owner could
/// run is left out (None; rule I-PURE: an O2/O3/PGO build goes on without it). Inside a build
/// tree's take, one that asked for its inline candidates bails the take (they are built first).
pub(super) unsafe fn build_rir_or_skip(up: *mut Unit, id: u32, mode: RirMode) -> Option<Result<(), String>> {
    let _w = BuildWhy::enter(1);
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| build_rir_mode(up, id, mode))) {
        Ok(r) => Some(r),
        Err(p) => match p.downcast::<crate::preempt::PublishBail>() {
            Ok(b) if b.what == "build" => std::panic::resume_unwind(b),
            // the fronts it needs: the take's thread makes them for its next round (take_needs)
            Ok(b) => {
                owner::note_needs(b.slots);
                None
            }
            Err(p) => std::panic::resume_unwind(p),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_children_batch_preserves_bottom_up_order() {
        isolated_test!(build_children_batch_preserves_bottom_up_order);
        crate::borrowck::lazy::disable_gandalf();
        use std::fmt::Write;
        let count = TREE_WAVE_CAP + 2;
        let mut source = String::from("#![no_std]\n");
        let mut names = Vec::new();
        for i in 0..count {
            writeln!(source, "pub fn parent_{i}(x: u32) -> u32 {{ leaf_{i}(x) }}").unwrap();
            names.push(format!("parent_{i}"));
        }
        for i in 0..count {
            let body = match i {
                0 => "leaf_1(x) ^ 1".to_string(),
                2 => format!("leaf_{}(x) ^ 2", count - 1),
                _ => format!("x ^ {i}"),
            };
            writeln!(source, "#[inline(always)] pub fn leaf_{i}(x: u32) -> u32 {{ {body} }}").unwrap();
            names.push(format!("leaf_{i}"));
        }
        let refs: Vec<_> = names.iter().map(String::as_str).collect();
        let (mut u, ids) = crate::jit::tests::unit_of("tree_batch", &source, &refs, false);
        let (parents, leaves) = ids.split_at(count);
        let groups: Vec<_> = parents.iter().zip(leaves).map(|(&p, &c)| (p, vec![(c, HOW_NEW)])).collect();
        let front = u.front.clone();
        let epoch = PATCH_EPOCH.load(Ordering::SeqCst);
        let takes = TREE_STATS[TS_TAKES].load(Ordering::Relaxed);
        let asked = TREE_STATS[TS_ASKED].load(Ordering::Relaxed);
        let mut tree = Tree::default();
        assert!(unsafe { build_children_batch(&mut *u, &front, epoch, &[], &groups, &mut tree) });
        let takes = TREE_STATS[TS_TAKES].load(Ordering::Relaxed) - takes;
        assert!(TREE_STATS[TS_ASKED].load(Ordering::Relaxed) > asked, "A had to wait for B's RIR");
        assert!(takes > 0 && takes * 3 <= groups.len() as u64, "{takes} takes for {count} distinct parents");
        owner::call(owner::Class::Program, || {
            for &id in leaves { assert!(u.fns[id as usize].rir.is_some(), "missing stored RIR for #{id}"); }
            let a = u.fns[leaves[0] as usize].rir.as_ref().unwrap();
            assert!(a.inl_slots.contains(&leaves[1]), "A inlined the stored B on its retry");
            let c = u.fns[leaves[2] as usize].rir.as_ref().unwrap();
            assert!(c.inl_slots.contains(&leaves[count - 1]), "a child outside the first wave was stored before its parent");
        });
    }
}
