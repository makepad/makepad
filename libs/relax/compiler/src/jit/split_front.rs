//! Split front/back builds, front ends taken ahead and build trees.

use super::*;

fn pool_roots(bridge: &crate::cache::pool_bind::Bridge, slot: Option<u32>, reader: &crate::codedb::CodeDbReader)
    -> Result<crate::codedb::PoolRoots, String> {
    let Some(slot) = slot else { return Ok(Default::default()); };
    let arena = bridge.arena()?;
    let symbol = bridge.symbol(slot).ok_or("unknown pool slot")?;
    let key = arena.lookup(&symbol).ok_or("missing pool identity")?;
    let Some((def, paths, shim)) = crate::cache::pool_bind::owner_paths(arena, key)? else { return Ok(Default::default()); };
    let owner = DefId(reader.resolve(def).map_err(|e| format!("CodeDB pool owner: {e:?}"))?);
    let mut files = Vec::new();
    for path in paths {
        let row = reader.resolve(&path).and_then(|id| reader.definition(id))
            .map_err(|e| format!("CodeDB pool argument: {e:?}"))?.ok_or("missing CodeDB pool argument")?;
        files.push(row.file);
    }
    files.sort_unstable();
    files.dedup();
    Ok(crate::codedb::PoolRoots { owner: Some(owner), argument_files: files, shim })
}

fn sparse_ids(gate: &std::sync::Arc<HydrateGate>, prog: &Program, runtime: &crate::codedb::DemandRuntime)
    -> Result<crate::cache::pool_bind::FrontIds, String> {
    let mut ids = crate::cache::pool_runtime::front_ids_for_program(gate, prog, crate::dirs::Anchors::current(&crate::std_dir()))?;
    for (i, k) in ids.crates.iter_mut().enumerate() {
        *k = runtime.logical(i as u32).ok_or("missing projected crate")?;
    }
    Ok(ids)
}

/// Local file and definition numbers depend on projection order. Retain the
/// requests that actually grew it, never their parsed files or selection tables.
#[derive(Default)]
pub(super) struct ProjectionReplay {
    first: Option<(Option<u32>, Vec<String>)>,
    appended: Vec<(usize, Option<String>, Vec<crate::codedb::PoolRoots>)>,
    saved: Option<PoolIdentities>,
}

struct PoolIdentities {
    symbols: crate::program::Interner,
    types: crate::types::Types,
    coroutines: crate::conc::MemoMap<(u32, u32), ()>,
    defs: usize,
    paths: Vec<String>,
    crates: Vec<u32>,
    epoch: u64,
}

impl PoolIdentities {
    // A name miss can load skipped modules between sparse CodeDB appends.
    // Restore those files in their original order before numbering the next
    // batch. A changed or ambiguous module cannot reuse installed identities.
    fn restore_modules(&self, prog: &mut Program, types: &mut Tcx, runtime: &crate::codedb::DemandRuntime, end: usize) -> Result<(), String> {
        let start = prog.files.len();
        let first = prog.defs.len();
        while prog.files.len() < end {
            let at = prog.files.len();
            let path = &self.paths[at];
            let mut matching = prog.skipped_files.iter().filter(|(m, (p, ..))| {
                p == path && prog.mods[**m as usize].krate == self.crates[at]
            });
            let (&module, _) = matching.next().ok_or_else(|| format!("missing deferred module {path}"))?;
            if matching.next().is_some() { return Err(format!("ambiguous deferred module {path}")); }
            prog.load_deferred_module(module)?;
            if prog.files.len() == at { return Err(format!("empty deferred load {path}")); }
        }
        if prog.files.len() != end || prog.file_paths[start..] != self.paths[start..end]
            || prog.file_crate[start..] != self.crates[start..end] {
            return Err("deferred module order changed".into());
        }
        if start != end {
            prog.link_deferred_modules(start as u32, first);
            let visible = prog.crates_seeing_files(start as u32..end as u32);
            let defs: Vec<_> = (first as u32..prog.defs.len() as u32).map(DefId).collect();
            let errors = types.collect_loaded(prog, &defs, &visible);
            if let Some(error) = errors.into_iter().next() { return Err(error); }
            runtime.refresh(prog, types);
            types.forget_error_signatures();
        }
        Ok(())
    }
}

enum PoolInput<'a> { File(&'a str), Slots(&'a [u32]) }

impl HydrateGate {
    pub(crate) fn resuming(&self) -> bool {
        self.projection.lock().unwrap_or_else(|e| e.into_inner()).saved.is_some()
    }

    /// Resolve the actual launch symbol. Runtime slots, dictionary ordinals
    /// and generation DefIds are three different number spaces.
    pub fn stage_codedb_demand(self: &std::sync::Arc<Self>, front: &crate::codedb::DemandFront,
        cancel: &AtomicBool) -> Result<PoolStage, String> {
        let requested = match self.first_demand() { Some(HydrateDemand::Slot(id)) => Some(id), _ => None };
        owner::forbid_in_publish("front", requested.unwrap_or(u32::MAX));
        if owner::is_owner() { return Err("stage CodeDB demand on a worker".into()); }
        let bridge = self.pool_bridge().ok_or("missing pool bridge")?;
        let boot = &bridge.boot;
        let root = front.reader().root();
        let current = || -> Result<(), String> {
            if cancel.load(Ordering::Acquire) { return Err("CodeDB demand cancelled".into()); }
            if let Some(error) = self.failure_message() { return Err(error); }
            let fence = boot.current.try_read().map_err(|_| "source edit in progress")?;
            if root.seal != boot.launch.seal || root.source_sequence != boot.launch.source.sequence
                || *fence != boot.launch.source || root.recipe.crates[root.recipe.root as usize].id.logical != boot.launch.root.0 {
                return Err("CodeDB and running pool generations differ, restart required".into());
            }
            Ok(())
        };
        current()?;
        let mut replay = self.projection.lock().unwrap_or_else(|e| e.into_inner());
        let resuming = replay.saved.is_some();
        let slot = replay.first.as_ref().map_or(requested, |(slot, _)| *slot);
        let roots = pool_roots(bridge, slot, front.reader())?;
        // A save can include watched files no crate compiles: nothing selects them.
        let mut recorded = Vec::new();
        let pending = self.edits();
        for (path, _) in &pending {
            if front.records(path)? { recorded.push(path.as_str()); }
        }
        if !resuming && self.resume.get().is_some() {
            replay.first = Some((slot, recorded.iter().map(|s| s.to_string()).collect()));
        }
        let mut edits = replay.first.as_ref().map_or(recorded, |(_, paths)| paths.iter().map(String::as_str).collect()).into_iter();
        let path = if slot.is_none() { edits.next() } else { None };
        // Selection shares parsed inputs with the reader. Its scoped workers
        // must inherit compiler storage, including during projection replay.
        let _inputs = crate::zone_alloc::job("CodeDB projection", false);
        // A resumed launch must repeat the numbers of its first projection: ReplayScope keeps
        // whatever hands them out on this thread.
        // The dictionary of the running image needs nothing of the front: staging meets it, or its
        // error, decoded (Bridge::check_front).
        let (mut prog, mut types, runtime) = crate::pool::scope(|scope| {
            scope.spawn(|| { let _ = bridge.arena(); });
            front.prepare_pool(path, roots, cancel)
        })?;
        for path in edits {
            let selection = runtime.selection(Some(path), Default::default(), cancel)?;
            runtime.extend(&mut prog, &mut types, selection, cancel)?;
        }
        if let Some(saved) = replay.saved.take() {
            if prog.session.options.verbose {
                eprintln!("relax pool: replay {} extensions for {:?}, types {} of {}, symbols {}+{} of {}+{}",
                    replay.appended.len(), requested, types.tys.len(), saved.types.len(), prog.syms.len(), prog.syms.late_len(),
                    saved.symbols.len(), saved.symbols.late_len());
            }
            if !types.tys.is_prefix_of(&saved.types)
                || prog.syms.len() != saved.symbols.len() || prog.syms.late_len() > saved.symbols.late_len()
                || prog.syms.names().zip(saved.symbols.names()).any(|(a, b)| a != b)
                || prog.syms.late_names().zip(saved.symbols.late_names()).any(|(a, b)| a != b) {
                return Err("CodeDB projection changed an installed identity".into());
            }
            // The new projection shares this interner. Complete its late
            // namespace in place so lazy lookups use the same symbol IDs.
            for name in saved.symbols.late_names().skip(prog.syms.late_len()) {
                prog.syms.intern_late(name);
            }
            let mut saved = saved;
            std::mem::swap(&mut types.tys, &mut saved.types);
            std::mem::swap(&mut types.coroutines, &mut saved.coroutines);
            for (before, file, roots) in &replay.appended {
                saved.restore_modules(&mut prog, &mut types, &runtime, *before)?;
                let selection = runtime.select_batch(file.as_deref(), roots.iter().cloned(), cancel, &|| Ok::<_, String>(()))?;
                runtime.extend(&mut prog, &mut types, selection, cancel)?;
                if prog.session.options.verbose { eprintln!("relax pool: replay step {} defs {} files", prog.defs.len(), prog.files.len()); }
            }
            saved.restore_modules(&mut prog, &mut types, &runtime, saved.paths.len())?;
            if prog.defs.len() != saved.defs || prog.file_paths != saved.paths || prog.file_crate != saved.crates {
                return Err(format!("CodeDB replay changed the running projection ({} of {} defs, {} of {} files)",
                    prog.defs.len(), saved.defs, prog.files.len(), saved.paths.len()));
            }
            types.collect_epoch.fetch_max(saved.epoch, Ordering::SeqCst);
            if prog.session.options.verbose { eprintln!("relax pool: replayed {} files", prog.files.len()); }
        }
        drop(replay);
        let core = prog.crates.iter().position(|c| prog.syms.str(c.name) == "core").unwrap_or(0) as u32;
        let ids = sparse_ids(self, &prog, &runtime)?;
        let provided = Unit::prepare_provided(&mut prog, core);
        current()?;
        // A resumed unit already owns the original keys. The new demand
        // extends this projection through the normal sparse binding path.
        let roots = if resuming { &[][..] } else { slot.as_slice() };
        let mut stage = Unit::stage_pool_front_sparse(self, prog, types, core, provided, ids, roots)?;
        if let Some((_, FnKey::Inst(d, args))) = stage.resolved.rows.iter().find(|(id, _)| Some(*id) == slot) {
            crate::lower::demand_instance(&stage.unit.prog, &stage.unit.tcx, *d, args)?;
        }
        stage.runtime = Some(runtime);
        current()?;
        Ok(stage)
    }
}

impl Unit {
    /// The caller pins the running unit. Its existing dispatch, symbol bindings,
    /// slot keys and static storage are already published and must stay in place.
    pub(crate) unsafe fn resume_pool_front(up: *mut Unit, mut stage: PoolStage, cache: crate::cache::Cache) -> Result<(), String> {
        let gate = stage.unit.hydrate.clone();
        let bridge = gate.pool_bridge().ok_or("missing pool namespace")?;
        let runtime = stage.runtime.take().ok_or("missing resumed CodeDB projection")?;
        owner::call(owner::Class::Program, || {
            let _front = front_write();
            // SAFETY: this is the pinned program owner with exclusive front access.
            let u = unsafe { &mut *up };
            let current = bridge.boot.current.try_read().map_err(|_| "source edit during pool resume")?;
            if !std::sync::Arc::ptr_eq(&u.hydrate, &gate) || u.front.alive.load(Ordering::Acquire)
                || u.cache.is_some() || !gate.runtime_missing() || u.pool_stopped()
                || *current != bridge.boot.launch.source || u.prog.ptr_bytes != stage.unit.prog.ptr_bytes {
                return Err("pool changed during resume".into());
            }
            gate.finish(|| {
                bridge.resume()?;
                let src = &mut stage.unit;
                std::mem::swap(&mut u.prog, &mut src.prog);
                std::mem::swap(&mut u.tcx, &mut src.tcx);
                std::mem::swap(&mut u.query_errors, &mut src.query_errors);
                std::mem::swap(&mut u.sparse_bindings, &mut src.sparse_bindings);
                u.tcx.const_eval_provider = src.tcx.const_eval_provider.take();
                gate.runtime.set(runtime).unwrap_or_else(|_| unreachable!());
                u.set_cache(cache);
                crate::run::set_diagnostics(u.tcx.dcx.clone());
                set_shared_front(u);
                Ok(())
            })?;
            if first_present_seen() { queue::wake(); }
            startup_wake();
            Ok(())
        })
    }

    pub(crate) fn pool_reader(&self) -> Option<impl std::ops::Deref<Target = crate::codedb::CodeDbReader>> {
        struct Reader(std::sync::Arc<hydrate::HydrateGate>);
        impl std::ops::Deref for Reader {
            type Target = crate::codedb::CodeDbReader;
            fn deref(&self) -> &Self::Target { self.0.runtime.get().unwrap().reader() }
        }
        let cycle = self.hydrate.cycle();
        cycle.runtime.get()?;
        Some(Reader(cycle))
    }

    pub(crate) fn pool_logical(&self, krate: u32) -> Option<crate::cache::pool_identity::CrateLogicalId> {
        self.hydrate.cycle().runtime.get()?.logical(krate)
    }

    pub(crate) fn pool_path(&self, d: DefId) -> Option<crate::cache::pool_identity::DefPathId> {
        let logical = self.pool_logical(self.prog.def(d).krate)?;
        crate::cache::pool_identity::DefPathId::of(&self.prog, logical, d, &crate::dirs::Anchors::current(&crate::std_dir())).ok()
    }

    pub(crate) fn advance_pool_types(&self) {
        if let Some(runtime) = self.hydrate.cycle().runtime.get() { runtime.refresh(&self.prog, &self.tcx); }
    }

    /// Return the running source revision, appending its selected file
    /// only when it is still missing. None: no crate compiles the file (its
    /// cfg excludes it), so no running code reads it. The watcher pins the live Unit.
    pub(crate) unsafe fn materialize_pool_file(up: *mut Unit, path: &str) -> Result<Option<u32>, String> {
        let find = || {
            let _read = front_read("CodeDB live source");
            // SAFETY: the front read pins the current Program across the lookup.
            let prog = unsafe { &*std::ptr::addr_of!((*up).prog) };
            prog.current_source_files(|p| p == path).get(path).copied()
        };
        if let Some(id) = find() { return Ok(Some(id)); }
        let gate = (*std::ptr::addr_of!((*up).hydrate)).clone();
        if !gate.cycle().runtime.get().ok_or("pool has no demand runtime")?.records(path)? { return Ok(None); }
        Self::materialize_pool(up, owner::Class::Program, PoolInput::File(path), &|| Ok::<_, String>(()))?;
        find().map(Some).ok_or_else(|| format!("no running source for {path}"))
    }

    /// Only sparse launch slots can require CodeDB work at a compiler handoff.
    pub(super) fn needs_pool_binding(&self, id: u32) -> bool {
        self.hydrate.pool_bridge().is_some_and(|b| (id as usize) < b.slot_count())
            && self.hydrate.is_ready() && !self.fns[id as usize].is_compiled()
            && self.front.slot_keys.get(&id).is_none()
    }

    pub(super) unsafe fn demand_pool_slot(up: *mut Unit, slot: u32) -> Result<(), String> {
        Self::materialize_pool_slots(up, owner::Class::Program, &[slot], &|| Ok(()))
    }

    /// Gives pool slot `id` the identity that a sparse front has not read yet. CodeDB selection
    /// never runs on the owner: an unnamed slot is an error there.
    pub(crate) unsafe fn name_bound_slot(up: *mut Unit, id: u32) -> Result<(), String> {
        let u = &*up;
        if u.published_slot_key(id).is_some()
            || !u.hydrate.pool_bridge().is_some_and(|b| (id as usize) < b.slot_count()) { return Ok(()); }
        if owner::is_owner() { return Err("cannot name pool slot on owner".into()); }
        if !u.hydrate.is_ready() { return Ok(()); }
        Self::demand_pool_slot(up, id)
    }

    pub(crate) const POOL_BIND_BATCH: usize = 16;

    /// The caller pins the running Unit. Select the roots from the pinned
    /// generation before requesting the owner, and retain the selection
    /// across yields while waiting for the front's readers.
    pub(crate) unsafe fn materialize_pool_slots<E: From<String>>(up: *mut Unit, class: owner::Class, slots: &[u32],
        ready: &dyn Fn() -> Result<(), E>) -> Result<(), E> {
        Self::materialize_pool(up, class, PoolInput::Slots(slots), ready)
    }

    unsafe fn materialize_pool<E: From<String>>(up: *mut Unit, class: owner::Class, input: PoolInput<'_>,
        ready: &dyn Fn() -> Result<(), E>) -> Result<(), E> {
        let (path, slots) = match input {
            PoolInput::File(path) => (Some(path), &[][..]),
            PoolInput::Slots(ids) => (None, ids),
        };
        owner::forbid_in_publish("front", slots.first().copied().unwrap_or(u32::MAX));
        let gate = (*std::ptr::addr_of!((*up).hydrate)).clone();
        let cycle = gate.cycle();
        let runtime = cycle.runtime.get().ok_or_else(|| "pool has no demand runtime".to_owned())?;
        let bridge = gate.pool_bridge().ok_or_else(|| "missing pool bridge".to_owned())?;
        let current = *bridge.boot.current.try_read().map_err(|_| "source edit in progress".to_owned())?;
        let cancel = pool_demand::cancellation(&gate).unwrap_or_default();
        let ended = (*std::ptr::addr_of!((*up).code_ended)).clone();
        let background = class == owner::Class::Background;
        let stopped = || Self::pool_turn_stopped(&ended, class);
        let check = || -> Result<(), String> {
            if stopped() { return Err("CodeDB demand stopped during shutdown".into()); }
            if cancel.load(Ordering::Acquire) { return Err("CodeDB demand cancelled".into()); }
            Ok(())
        };
        let ready = || { ready()?; check().map_err(E::from) };
        ready()?;
        let mut roots = Vec::with_capacity(slots.len().max(1));
        if path.is_some() { roots.push(Default::default()); }
        for &slot in slots {
            ready()?;
            roots.push(pool_roots(bridge, Some(slot), runtime.reader())?);
        }
        let select = || {
            let _inputs = crate::zone_alloc::job("CodeDB projection", false);
            runtime.select_batch(path, roots.iter().cloned(), &cancel, &ready)
        };
        let mut selection = Some(select()?);
        while selection.is_some() {
            ready()?;
            if !runtime.selection_current(selection.as_ref().unwrap()) { selection = Some(select()?); }
            let commit = || -> Result<(), String> {
                check()?;
                let yield_now = || owner::main_waiting() || owner::program_waiting() || stopped() || cancel.load(Ordering::Acquire);
                if background && yield_now() { return Ok(()); }
                let needed: Vec<_> = slots.iter().copied().filter(|id| (&*up).front.slot_keys.get(id).is_none()).collect();
                if path.is_none() && needed.is_empty() {
                    selection.take();
                    return Ok(());
                }
                let _front = if background {
                    let Some(write) = front_write_unless(2, &yield_now) else { return Ok(()) };
                    if yield_now() { return Ok(()); }
                    write
                } else {
                    let Some(write) = front_try_write() else { return Ok(()) };
                    write
                };
                check()?;
                // A racing append may have exposed more impls. Reselect off-owner.
                if !runtime.selection_current(selection.as_ref().unwrap()) { return Ok(()); }
                let u = &mut *up;
                let before = u.prog.files.len();
                let result = u.extend_pool(&needed, selection.take().unwrap(), current);
                if gate.resume.get().is_some() && u.prog.files.len() != before {
                    if u.session.options.verbose { eprintln!("relax pool: append from {before} to {} defs {} files", u.prog.defs.len(), u.prog.files.len()); }
                    let mut replay = gate.projection.lock().unwrap_or_else(|e| e.into_inner());
                    crate::zone_alloc::kept_with(|| replay.appended.push((before, path.map(str::to_owned), roots.clone())));
                }
                result
            };
            // Exit can start after enqueue. Only unstarted turns can be
            // withdrawn, and the selection stays pinned across retries.
            if let Some(result) = owner::call_within(class, 10, commit) {
                result?;
                if !background && selection.is_some() {
                    // Give readers a chance to release the front off-owner.
                    let _waiting = crate::preempt::WriterWaiting::new();
                    job_sleep(std::time::Duration::from_micros(200));
                }
            }
        }
        Ok(())
    }

    /// The owner holds front_write. Only advance the reverse directory
    /// after preflight and the source fence have both succeeded.
    fn extend_pool(&mut self, slots: &[u32], selection: crate::codedb::Selection,
        current: relax_pool_wire::SourceFence) -> Result<(), String> {
        let gate = self.hydrate.clone();
        let cycle = gate.cycle();
        let runtime = cycle.runtime.get().ok_or("pool has no demand runtime")?;
        let bridge = gate.pool_bridge().ok_or("missing pool bridge")?;
        let cancel = pool_demand::cancellation(&gate).unwrap_or_default();
        if *bridge.boot.current.try_read().map_err(|_| "source edit in progress")? != current {
            return Err("stale CodeDB selection".into());
        }
        // A refused edit can change the collection without publishing a
        // source revision. Check the prefix before this append advances it.
        let previous = self.sparse_bindings.take().filter(|index| index.current(current, self));
        let first = self.prog.crates.len();
        {
            let _inputs = crate::zone_alloc::job("CodeDB projection", false);
            runtime.extend(&mut self.prog, &mut self.tcx, selection, &cancel)?;
        }
        if first < self.prog.crates.len() {
            let added: Vec<_> = (first as u32..self.prog.crates.len() as u32).collect();
            // SAFETY: the Program owner holds front_write, and these crates were just collected.
            unsafe { self.bind_added_provided(&added); }
            if let Some(cache) = self.cache.as_mut() {
                let bound = self.provided.iter().map(|(k, p)| (*k, p.binding)).collect();
                cache.extend_pool_tables(&self.prog, bound);
            }
        }
        let mut index = match previous {
            Some(mut index) => {
                index.extend(&self.prog, runtime)?;
                index
            }
            None => crate::cache::pool_bind::SparseBindings::new(sparse_ids(&gate, &self.prog, runtime)?, current),
        };
        let mut resolved = crate::zone_alloc::with_transient_job("CodeDB bind", self.session.runtime.burst_arena, || {
            bridge.decode_sparse(self, &mut index, slots)
        })?;
        let plan = self.preflight_pool(&bridge.boot.storage, &resolved)?;
        let fence = bridge.boot.current.try_read().map_err(|_| "source edit in progress")?;
        if *fence != current || cancel.load(Ordering::Acquire) { return Err("stale CodeDB extension".into()); }
        self.bind_pool(bridge, &mut resolved, plan);
        self.sparse_bindings = Some(index);
        Ok(())
    }
}

pub(crate) fn pool_front_idle() -> bool {
    pool_front_unused() && queue::counts().iter().all(|&n| n == 0)
}

/// Nothing works on the front; builds may be queued.
fn pool_front_unused() -> bool {
    !QUIT_SEEN.load(Ordering::Acquire) && !crate::run_threads::ending() && !crate::preempt::is_stopped()
        && !PATCH_OPEN.load(Ordering::SeqCst) && RELOADING.load(Ordering::Acquire) == 0
        && !crate::typeck_bg::running() && !crate::run::capture_running() && crate::pmhost::calls_in_flight() == 0
        && queue::running().iter().all(|&n| n == 0)
        && TIER_ACTIVE.try_lock().is_ok_and(|a| a.is_empty())
        && crate::borrowck::lazy::queued() == 0 && crate::borrowck::lazy::running().is_none()
}

/// Whether no build of `u` is under way or waits to be stored.
/// The program's owner asks, holding `front_write`.
fn builds_settled(u: &Unit) -> bool {
    u.flights.is_empty() && u.pending_cache_records.is_empty()
        && !u.fns.iter().any(|f| f.is_building() || f.is_inflight(Ordering::Acquire))
}

/// An empty front to put in the place of a unit's own, made off the owner.
struct EmptyFront { shared: FrontShared, prog: Program, tcx: Tcx, diagnostics: relax_types::infer::diagnostics::DiagCtxt }

impl EmptyFront {
    fn new(session: &std::sync::Arc<crate::Session>) -> Self {
        let tcx = Tcx::new();
        Self { shared: FrontShared::new(session), prog: Program::new(session), diagnostics: tcx.dcx.clone(), tcx }
    }

    /// Takes the front out of `u`, whose installed code goes on. The unit keeps the names that
    /// code and its thread-local places have. On the owner, under `front_write`; the caller drops
    /// what comes back off the owner.
    fn swap(mut self, u: &mut Unit) -> (Program, Tcx, std::sync::Arc<FrontShared>, impl Sized) {
        use std::mem::{replace, take};
        let shell = &mut self.shared;
        shell.census_id = u.front.census_id;
        shell.checker_id = u.front.checker_id;
        shell.consts = u.front.consts.clone();
        shell.tls = u.front.tls.clone();
        shell.body_consts = u.front.body_consts.clone();
        shell.linked_start.store(true, Ordering::Relaxed);
        if let Some(keys) = u.front.slot_keys.0.get() { shell.slot_keys.0.set(keys.clone()).unwrap_or_else(|_| unreachable!()); }
        queue::retire_front(&u.front);
        let mut tcx = replace(&mut u.tcx, self.tcx);
        u.tcx.const_eval_provider = tcx.const_eval_provider.take();
        let prog = replace(&mut u.prog, self.prog);
        let front = replace(&mut u.front, std::sync::Arc::new(self.shared));
        let rest = (u.cache.take(), u.sparse_bindings.take(), replace(&mut u.query_errors, self.diagnostics),
            take(&mut u.bodies), take(&mut u.old_bodies), take(&mut u.coro_rir), take(&mut u.ctfe_fn_bodies));
        crate::run::set_diagnostics(u.tcx.dcx.clone());
        relax_session::memo_local::retire_all();
        (prog, tcx, front, rest)
    }
}

/// Frees what a front that left its unit still held outside it.
pub(crate) fn release_front_memory() {
    drop_compile_memos();
    relax_types::tcx::drop_process_memos();
    crate::program::drop_shared_std();
    crate::pool::retire_idle();
    crate::pack::release_resident();
    crate::memstat::release_unused_heap_pages();
}

/// Why no front leaves the unit of an app that has ended: it goes with the unit.
pub const APP_ENDED: &str = "the app has ended";

/// Takes the compiler front from an app that a newly linked one replaces, for hosts whose memory
/// does not hold two. The app runs on from the code it has and links more of its stored code; its
/// queued builds go. Whoever asks for its compiler from now on hears `why`. An error says why the front stays.
///
/// # Safety
/// The caller pins the unit and is not its owner.
pub unsafe fn release_pool_front(up: *mut Unit, why: &str) -> Result<(), &'static str> {
    // SAFETY: the pin; a unit's session and gate are set before anyone shares it.
    let (session, gate) = unsafe { (unit_session(up), (*std::ptr::addr_of!((*up).hydrate)).clone()) };
    let bridge = gate.pool_bridge().ok_or("the app has no stored code")?;
    let empty = EmptyFront::new(&session);
    // A build that runs may take long: the caller asks again.
    if BG_ACTIVE.load(Ordering::SeqCst) != 0 { return Err("compiles are running"); }
    // No worker takes a job of this unit between the look at the queue and the swap.
    pause_compile_jobs("release of a replaced app's front", false);
    let old = owner::call(owner::Class::Program, || {
        let write = front_try_write().ok_or("the front is being read")?;
        // SAFETY: only the program owner swaps the pinned unit, under the front write.
        let u = unsafe { &mut *up };
        if u.pool_stopped() { return Err(APP_ENDED); }
        if !gate.is_ready() { return Err("no front is attached"); }
        u.flush_cache_records();
        let own = |job: &queue::Job| match job {
            queue::Job::Spec(unit, _) | queue::Job::Reach(unit, ..) => *unit == up as usize,
            queue::Job::O3(_) => TIER_UNIT.load(Ordering::Acquire) == up,
            queue::Job::Promote(ask) => ask.unit == up as usize,
            queue::Job::Tick | queue::Job::Check(_) => false,
        };
        if !pool_front_unused() { return Err("a patch, a check or a build is at work"); }
        if queue::any(|job| !own(job) && !matches!(job, queue::Job::Tick)) { return Err("another program's builds are queued"); }
        if !builds_settled(u) || owner::program_waiting() { return Err("compiled code waits to be installed or stored"); }
        let mut cycle = gate.runtime.0.try_write().map_err(|_| "the front is being asked for")?;
        // The last Arc must be ours: nobody selects from this front or waits for it.
        if std::sync::Arc::strong_count(&cycle) != 1 { return Err("the front is being waited for"); }
        if !bridge.suspend() { return Err("stored code is being published"); }
        queue::retain(|job| !own(job));
        let mut next = hydrate::HydrateGate::deferred();
        next.pool.set(bridge.clone()).unwrap_or_else(|_| unreachable!());
        next.state = gate.state.clone();
        gate.state.store(HydrateState::Deferred as u8, Ordering::Release);
        next.mark_failed(why.to_string());
        let old = (empty.swap(u), std::mem::replace(&mut *cycle, std::sync::Arc::new(next)));
        drop(write);
        Ok(old)
    });
    resume_compile_jobs(false);
    let old = old?;
    old.0.2.retire_memos();
    drop(old);
    release_front_memory();
    Ok(())
}

/// The monitor owns the retired values after the single owner turn. Keep
/// their destructors, pool worker joins and page release off the owner.
pub(crate) unsafe fn retire_pool_front(up: *mut Unit, gate: &HydrateGate, generation: u64,
    take_session: impl FnOnce() -> Option<std::sync::Arc<crate::cache::pool_runtime::LivePoolSession>>) -> bool {
    use std::mem::{replace, take};
    use std::sync::Arc;
    let Some(bridge) = gate.pool_bridge() else { return false };
    let Some(hook) = gate.resume.get().cloned() else { return false };
    // SAFETY: the run pins this unit and its immutable session through monitor shutdown.
    let session = unsafe { unit_session(up) };
    let empty = EmptyFront::new(&session);
    let empty_types = crate::types::Types::new();
    let retired = owner::call(owner::Class::Program, || {
        let write = front_try_write()?;
        // SAFETY: only the program owner swaps the pinned unit, under the front write.
        let u = unsafe { &mut *up };
        if !std::ptr::eq(&*u.hydrate, gate) || !gate.is_ready() || u.pool_stopped()
            || generation != reclaim_generation() || u.patch_gen != 0
            || u.prog.has_edit_versions() || !pool_front_idle()
            || u.sparse_bindings.is_none() || u.cache.is_none() || !builds_settled(u) {
            return None;
        }
        let source = bridge.boot.current.try_read().ok()?;
        if *source != bridge.boot.launch.source { return None; }
        let mut replay = gate.projection.try_lock().ok()?;
        if replay.first.is_none() || replay.saved.is_some() { return None; }
        let mut cycle = gate.runtime.0.try_write().ok()?;
        // The last Arc must be ours. No CV waiter, compiler handoff or
        // off-owner selection can span the transition to the next cycle.
        if Arc::strong_count(&cycle) != 1 || cycle.runtime_missing()
            || !cycle.pool_bridge().is_some_and(|b| Arc::ptr_eq(b, bridge))
            || !cycle.edits().is_empty() && (!gate.watch_parked.load(Ordering::Acquire) || crate::reload::restart_pending_since().is_none())
            || !pool_front_idle() || owner::program_waiting() { return None; }
        let live = take_session()?;
        assert!(bridge.suspend());
        let mut next = hydrate::HydrateGate::deferred();
        next.pool.set(bridge.clone()).unwrap_or_else(|_| unreachable!());
        next.set_on_urgent(Box::new(move || hook()));
        if cycle.counts_restored() { next.count_restored(); }
        next.state = gate.state.clone();
        let (mut old_prog, mut old_tcx, old_front, rest) = empty.swap(u);
        replay.saved = Some(PoolIdentities {
            symbols: old_prog.syms.clone(), types: replace(&mut old_tcx.tys, empty_types),
            coroutines: take(&mut old_tcx.coroutines), defs: old_prog.defs.len(),
            paths: take(&mut old_prog.file_paths), crates: take(&mut old_prog.file_crate),
            epoch: old_tcx.collect_epoch.load(Ordering::SeqCst),
        });
        let old = (old_prog, old_tcx, old_front, rest, live, replace(&mut *cycle, Arc::new(next)));
        gate.state.store(HydrateState::Deferred as u8, Ordering::Release);
        drop(write);
        Some(old)
    });
    let Some(old) = retired else { return false };
    old.2.retire_memos();
    drop(old);
    release_front_memory();
    true
}

/// The front end of a split compile (lock held): the slot's RIR exists already (an inline
/// candidate) -> code generation only; else a preparation for optimize_rir.
pub(super) enum Front {
    Codegen(std::sync::Arc<relax_backend::rir::Func>),
    Opt(Prep, u64),
}

/// A staged build keeps the emitter's mask. The cache supplies no new mask
/// when it resolves a reachable slot from an existing record.
pub(crate) type StagedCode = (Vec<u8>, Vec<(u32, u64)>, Vec<relax_backend::rir::RelocAt>, Option<u64>);

/// Runs `job(0..jobs)` on up to `threads` pool threads. The owner keeps serving (constants for type
/// checks, back ends' finishes) until all are done.
fn off_owner(jobs: usize, threads: usize, job: impl Fn(usize) + Sync) {
    let next = std::sync::atomic::AtomicUsize::new(0);
    let finished = std::sync::atomic::AtomicUsize::new(0);
    let helpers = threads.max(1).min(jobs);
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
                    if k >= jobs { break; }
                    job(k);
                }
            });
        }
        // the scope's join does not wait
        owner::pump_wait(&|| finished.load(Ordering::Acquire) == helpers);
    });
}

/// A panicked back end's build error.
fn back_end_panic(p: &(dyn std::any::Any + Send), name: impl FnOnce() -> String) -> String {
    if let Some(fatal) = p.downcast_ref::<crate::infer::diagnostics::FatalError>() { return fatal.0.clone(); }
    let msg = p.downcast_ref::<&str>().map(|s| s.to_string()).or_else(|| p.downcast_ref::<String>().cloned()).unwrap_or_else(|| "panic".to_string());
    format!("internal compiler error in {}: {} -- Relax bug, report it", name(), msg)
}

/// Hot reload: builds a set of slots with the unit lock held only for their front ends (type
/// check + lowering); optimisation and code generation run with the lock released, on up to
/// `threads` threads, so program threads keep compiling and running meanwhile. Nothing is
/// installed. The caller holds the unit lock (as it does on return). Slots in flight are marked
/// (a program thread needing one waits for its build, as for pipelined compiles).
pub(crate) unsafe fn compile_batch_off_lock(up: *mut Unit, ids: &[u32], threads: usize) -> Vec<(u32, Result<StagedCode, String>)> {
    let census_unit = (&*up).front.census_id;
    let export_unit = (&*up).wasm_export_id;
    let session = unsafe { crate::jit::unit_session(up) };
    let options = &session.options;
    let mut out: Vec<(u32, Result<StagedCode, String>)> = Vec::new();
    // fronts, under the lock; each front's slots go in flight at once (no other thread starts
    // them meanwhile). A later front of this batch that inlines one of them does not wait for it
    // (wait_inflight skips BATCH_FLIGHT): its back end starts only after the last front.
    let mut work: Vec<(u32, Front, String)> = Vec::new();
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
                    if !u.fns[x as usize].is_inflight(Ordering::Acquire) {
                        begin_flight(up, id, owner::owner_tid(), &[x]);
                        flight.push(x);
                        BATCH_FLIGHT.with(|b| b.borrow_mut().push(x));
                    }
                }
                work.push((id, f, u.fns[id as usize].name().to_string()));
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
    type Built = (u32, Result<(Option<(std::sync::Arc<relax_backend::rir::Func>, Vec<(u32, usize)>, u64)>, Vec<u8>, Vec<(u32, u64)>, Vec<relax_backend::rir::RelocAt>, u64, Digest), String>, Vec<Deferred>);
    let results: relax_session::sync::Mutex<Vec<Built>> = relax_session::sync::Mutex::new(Vec::new());
    let work_cells: Vec<relax_session::sync::Mutex<Option<(u32, Front, String)>>> = work.into_iter().map(|w| relax_session::sync::Mutex::new(Some(w))).collect();
    off_owner(work_cells.len(), threads, |k| {
        let Some((id, front, name)) = work_cells[k].lock().unwrap().take() else { return };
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
            let e = &env;
            let env = x64::Env { slots: e.slots, tls_key: e.tls_key, tls_slow: e.tls_slow, resume: e.resume, opt_regs: e.opt_regs && !rir.baseline(), syms: e.syms, sym_class: e.sym_class, near: e.near };
            let c = {
                let _arena = crate::zone_alloc::job("ahead back end", session.runtime.burst_arena);
                copied_out(compile_for_slots(options, &cg, &env, None)?)
            };
            note_frame(id, c.frame_size, slot_bytes(&cg), false);
            dump_o1(&cg, &c);
            // (live sessions: the digest of what this code was built from goes with it)
            let digest = crate::gate::keeping().then(|| crate::gate::of_func(&rir));
            Ok((opt, c.code, c.pc_map, c.relocs, c.used_features, digest))
        }));
        let r = r.unwrap_or_else(|p| Err(back_end_panic(&*p, || name.clone())));
        results.lock().unwrap().push((id, r, done));
    });
    // results (unit)
    for (id, r, done) in results.into_inner().unwrap() {
        for (c, rr) in done {
            match rr {
                Ok((f, inl)) => {
                    let x = &(&*up).fns[c as usize];
                    if x.meta().rir.as_ref().map_or(true, |r| upgrade_replaces(r, &f) && !x.is_building()) {
                        store_rir(up, c, f, inl, 0, RIR_BESIDE);
                    }
                }
                Err(e) => {
                    (&mut *up).reload_errors.insert(c);
                    (&mut *up).fns[c as usize].meta_mut().build_err = Some(crate::zone_alloc::slots_with(|| Box::from(e.as_str())));
                },
            }
        }
        match r {
            Ok((opt, code, map, relocs, used_features, digest)) => {
                if let Some((f, inl, ns)) = opt {
                    if (&*up).fns[id as usize].meta().rir.is_none() {
                        let f = std::sync::Arc::try_unwrap(f).unwrap_or_else(|a| (*a).clone());
                        store_rir(up, id, f, inl, ns, RIR_OWN);
                    }
                }
                let u = &mut *up;
                crate::zone_alloc::kept_with(|| match digest {
                    Some(digest) => { u.built_digests.insert(id, PatchBuild { digest, direct: None }); }
                    // (an earlier direct build of this patch is not this code)
                    None => { u.built_digests.remove(&id); }
                });
                out.push((id, Ok((code, map, relocs, Some(used_features)))));
            }
            Err(e) => out.push((id, Err(e))),
        }
    }
    end_flight(up, &flight);
    out
}

/// Hot reload: builds a set of slots for their install as one patch group, each once, at the tier
/// it stays at: O3, or baseline code for a cold one. The owner lowers them and the callees they may
/// copy (`fronts`: the edit's, for all its batches); the rest runs off it on up to `threads` threads, as in `compile_batch_off_lock`, which
/// takes the slots no static O3 build is for: a body the borrow checker did not pass (baseline
/// code until its verdict), a twin and a probed fn.
pub(crate) unsafe fn compile_batch_direct_o3(up: *mut Unit, ids: &[u32], threads: usize, fronts: &mut PatchFronts) -> Vec<(u32, Result<StagedCode, String>)> {
    let u = &*up;
    if u.tier1.is_none() || crate::coverage::on() || crate::wasm_export::enabled() {
        return compile_batch_off_lock(up, ids, threads);
    }
    let (mut direct, mut tiered): (Vec<u32>, Vec<u32>) = ids.iter().partition(|&&id| {
        let f = &u.fns[id as usize];
        !matches!(f.key(), FnKey::Plain(_) | FnKey::Ctfe(_) | FnKey::Sandbox(_)) && !f.is_instrumented(Ordering::Acquire) && u.certified(id)
    });
    // The callees the last builds of these slots called or copied are likely to be wanted again: they
    // are fronted beside the slots, whose own fronts can take as long as all of theirs.
    let mut ahead = direct.clone();
    if threads > 1 {
        let known = |id: u32| u.fact_deps.inlined_of(id).iter().chain(u.fns[id as usize].meta().calls.iter()).copied();
        let mut seen: crate::fxhash::HashSet<u32> = direct.iter().copied().collect();
        let callees: Vec<u32> = direct.iter().flat_map(|&id| known(id).chain(u.fact_deps.inlined_of(id).iter().flat_map(|&c| known(c))))
            .filter(|&c| seen.insert(c)).collect();
        ahead.extend(callees.into_iter().filter(|&c| PatchFronts::wanted(&mut *up, c)));
    }
    front_off_owner(up, &ahead, &|turn| turn(), &|n, job| off_owner(n, threads, job));
    let mut out = Vec::new();
    direct.retain(|&id| {
        let t0 = cpu_ns();
        let r = front_guarded(up, id, || fronts.lower(up, id));
        crate::gate::note_lowering(cpu_ns().saturating_sub(t0));
        match r {
            Ok(true) => return true,
            Ok(false) => tiered.push(id),
            Err(e) => {
                let u = &mut *up;
                u.reload_errors.insert(id);
                u.fns[id as usize].meta_mut().build_err = Some(crate::zone_alloc::slots_with(|| Box::from(e.as_str())));
                out.push((id, Err(e)));
            }
        }
        false
    });
    crate::reload::trace_sub("direct_lower");
    let work: Vec<_> = fronts.targets(up, &direct, &|n, job| off_owner(n, threads, job)).into_iter()
        .map(|(id, target)| relax_session::sync::Mutex::new(Some((id, target, (&*up).fns[id as usize].name().to_string())))).collect();
    // (one nothing took: a later edit's build would find it out of date)
    let unused = {
        let mut lowered = (&*up).front.lowered.lock().unwrap_or_else(|e| e.into_inner());
        ahead.iter().filter_map(|id| if matches!(lowered.get(id), Some(LoweredState::Ready(_))) { lowered.remove(id) } else { None }).collect::<Vec<_>>()
    };
    drop(unused);
    crate::reload::trace_sub("direct_candidates");
    let flight: Vec<u32> = work.iter().filter_map(|w| w.lock().unwrap().as_ref().map(|w| w.0))
        .filter(|&id| !(&*up).fns[id as usize].is_inflight(Ordering::Acquire)).collect();
    for &id in &flight { begin_flight(up, id, owner::owner_tid(), &[id]); }
    let session = unit_session(up);
    let unit = up as usize;
    let census_unit = (&*up).front.census_id;
    let results = relax_session::sync::Mutex::new(Vec::new());
    off_owner(work.len(), threads, |k| {
        let Some((id, target, name)) = work[k].lock().unwrap().take() else { return };
        let _census_context = relax_codegen::exec_census::Context::new(census_unit, false);
        let _cost = relax_codegen::fncost::Record::new(id, 1, "O3");
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _arena = crate::zone_alloc::job("live edit O3", session.runtime.burst_arena);
            // (RELAX_DUMP only. The owner may serve a load or a commit while this builds)
            let pos_str = |pos| {
                let _front = front_read("live edit dump");
                // SAFETY: the owner waits for this build, so the unit outlives it; the read lock
                // keeps the program's files as they are.
                unsafe { (&*(unit as *mut Unit)).pos_str(relax_backend::rir::pos_file(pos), pos as u32) }
            };
            target.build(&session.options, id, &pos_str)
                .map_err(|e| crate::zone_alloc::copy_out(|| e.clone()))
        }));
        let r = r.unwrap_or_else(|p| Err(back_end_panic(&*p, || name)));
        results.lock().unwrap().push((id, r));
    });
    for (id, r) in results.into_inner().unwrap() {
        out.push((id, r.map(|body| note_direct_build(&mut *up, body))));
    }
    end_flight(up, &flight);
    crate::reload::trace_sub("direct_o3");
    if !tiered.is_empty() { out.extend(compile_batch_off_lock(up, &tiered, threads)); }
    out
}

/// What a direct build stands on goes on record (a later edit of a body it copied, or asked
/// whether it unwinds, builds it again), and its tier with it to its install.
fn note_direct_build(u: &mut Unit, body: cache_target::TargetBaseline) -> StagedCode {
    let id = body.slot;
    note_frame(id, body.compiled.frame_size, 0, true);
    note_body_deps(u, id, body.inlined.iter().copied().chain(body.nounwind.iter().filter(|x| x.1).map(|x| x.0)));
    u.fact_deps.record_inlined(id, body.inlined.iter().copied());
    u.fact_deps.record_nounwind(id, body.nounwind.iter().filter(|x| x.1).map(|x| x.0));
    u.record_unverified_inlines(id, &[]);
    for &c in &body.inlined {
        u.exec_event(c, "inline");
        if c != id { note_inlined_copy(u, c, id); }
    }
    let tier = if body.cold { tier::BASELINE } else { tier::O3 };
    crate::zone_alloc::kept_with(|| u.built_digests.insert(id, PatchBuild { digest: body.digest, direct: Some((tier, body.inlined.as_slice().into(), body.nounwind.as_slice().into())) }));
    let c = body.compiled;
    (c.code, c.pc_map, c.relocs, Some(c.used_features))
}

/// A deferred inline candidate's upgrade of baseline (or SPEC-V unverified) RIR to normal RIR
/// (split compiles: build_rir_unguarded's Normal step without the optimisation, which runs with the
/// caller's back end): its preparation, or None when no upgrade applies now. A lowering the upgrade
/// would make again (calls to twins, missing disjoint-index checks) and sandbox twins are upgraded
/// here as before.
pub(super) unsafe fn split_upgrade(up: *mut Unit, id: u32) -> Option<Prep> {
    if matches!(*(&*up).fns[id as usize].key(), FnKey::Ctfe(_)) { return None; }
    (&mut *up).check_before_lowering(id);
    if !(&*up).refresh_verified(id) {
        return None;
    }
    let u = &*up;
    let f = &u.fns[id as usize];
    let r = f.meta().rir.as_ref()?;
    if !upgradable(r) || f.is_building() || f.is_inflight(Ordering::Acquire) || f.meta().build_err.is_some() {
        return None;
    }
    if r.plain_calls() || !f.is_d3_lowered(Ordering::Relaxed) && u.disjoint_checks(id).is_some() || matches!(*f.key(), FnKey::Sandbox(_)) {
        let _ = build_rir_mode(up, id, RirMode::Normal);
        return None;
    }
    // from the lowering the baseline RIR kept (none kept: lowered again)
    let lowered = f.meta().lowering.as_deref().cloned();
    begin_build(up, id).ok()?;
    let depth0 = BUILD_STACK.try_with(|s| s.borrow().len()).unwrap_or(0);
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| prepare_rir_from(up, id, true, lowered, RirMode::Normal)));
    if r.is_err() {
        let open: Vec<(usize, u32)> = BUILD_STACK.try_with(|s| s.borrow()[depth0.min(s.borrow().len())..].to_vec()).unwrap_or_default();
        for (unit, x) in open.into_iter().rev() {
            end_build(unit as *mut Unit, x);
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
    if !needs_normal(f) || f.is_building() || f.is_inflight(Ordering::Acquire) || f.meta().build_err.is_some() || matches!(*f.key(), FnKey::Sandbox(_) | FnKey::Ctfe(_)) {
        return None;
    }
    begin_build(up, id).ok()?;
    let depth0 = BUILD_STACK.try_with(|s| s.borrow().len()).unwrap_or(0);
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| prepare_rir_from(up, id, true, None, RirMode::Normal)));
    if r.is_err() {
        let open: Vec<(usize, u32)> = BUILD_STACK.try_with(|s| s.borrow()[depth0.min(s.borrow().len())..].to_vec()).unwrap_or_default();
        for (unit, x) in open.into_iter().rev() {
            end_build(unit as *mut Unit, x);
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
    if matches!(*(&*up).fns[id as usize].key(), FnKey::Ctfe(_)) {
        return Err("constant-evaluation twins must be built on the owner thread".into());
    }
    (&mut *up).check_before_lowering(id);
    {
        let u = &mut *up;
        if let Some(r) = &u.fns[id as usize].meta().rir {
            return Ok(Front::Codegen(r.clone()));
        }
        if let Some(e) = &u.fns[id as usize].meta().build_err {
            return Err(e.to_string());
        }
    }
    if let Some(r) = &(&*up).fns[id as usize].meta().rir {
        return Ok(Front::Codegen(r.clone()));
    }
    if let Some(e) = &(&*up).fns[id as usize].meta().build_err {
        return Err(e.to_string());
    }
    front_guarded(up, id, || prepare_rir_from(up, id, true, None, mode)).map(|(p, ns)| Front::Opt(p, ns))
}

/// Runs slot `id`'s front as its open build: the builds an unwind leaves open are closed, and an
/// internal error is the slot's build error.
pub(super) unsafe fn front_guarded<T>(up: *mut Unit, id: u32, front: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    begin_build(up, id)?;
    let depth0 = BUILD_STACK.try_with(|s| s.borrow().len()).unwrap_or(0);
    let child0 = BUILD_CHILD.try_with(|c| c.borrow().len()).unwrap_or(0);
    child_push();
    let t0 = cpu_ns();
    install_ice_hook();
    crate::lifeline::clear_panic_at();
    let scope = IceScope::enter();
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(front));
    drop(scope);
    if r.is_err() {
        let open: Vec<(usize, u32)> = BUILD_STACK.try_with(|s| s.borrow()[depth0.min(s.borrow().len())..].to_vec()).unwrap_or_default();
        for (unit, x) in open.into_iter().rev() {
            end_build(unit as *mut Unit, x);
        }
        let _ = BUILD_CHILD.try_with(|c| c.borrow_mut().truncate(child0 + 1));
    }
    let dt = cpu_ns() - t0;
    let nested = child_pop(dt);
    let u = &mut *up;
    u.fns[id as usize].meta_mut().build_ns = dt.saturating_sub(nested);
    end_build(up, id);
    let u = &mut *up;
    match r {
        Ok(r) => r,
        Err(p) if p.is::<crate::preempt::OwnerBusy>() || p.is::<crate::preempt::PublishBail>() => std::panic::resume_unwind(p),
        Err(p) => {
            let msg = p.downcast_ref::<&str>().map(|s| s.to_string()).or_else(|| p.downcast_ref::<String>().cloned()).unwrap_or_else(|| "panic".to_string());
            Err(if let Some(fatal) = p.downcast_ref::<crate::infer::diagnostics::FatalError>() {
                positioned_fatal(u, id, &fatal.0)
            } else {
                build_failure(up, id, format!("internal compiler error in {}: {}{}", u.fns[id as usize].name(), msg, ice_location()))
            })
        }
    }
}

/// The build keeps its origin across the owner round trips and first present.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SplitKind {
    Demand,
    Spec,
    /// (tests) A speculative build whose staged code holds its cache record for the first call.
    #[cfg(all(test, unix))]
    Held,
}

/// A split compile's back end: inlining, optimisation and code generation of a front's result.
/// It reads only what the front handed it (no unit state), so it runs on any thread: the
/// requesting program thread, a speculative worker.
pub(crate) struct BackWork {
    pub(super) id: u32,
    pub(super) capture_unit: usize,
    kind: SplitKind,
    pub(super) front: Front,
    /// the slot and its deferred inline candidates, in flight until the finish
    pub(super) slots: Vec<u32>,
    pub(super) epoch: u64,
    pub(super) env: x64::Env,
    pub(super) fold: bool,
    pub(super) rotate: bool,
    pub(super) session: std::sync::Arc<crate::Session>,
    pub(super) name: String,
    /// wall ns when the front ended (SPLIT_NS)
    pub(super) w1: u64,
    /// the back-end memo may answer it (bmemo::worthy)
    pub(super) memo: bool,
    /// Only key-based records consume a file-local PC section. Pool capture takes the rows.
    record_pc: bool,
}

/// What a back end made, for its finish (a unit call).
pub(crate) struct BackDone {
    pub(super) id: u32,
    kind: SplitKind,
    pub(super) slots: Vec<u32>,
    pub(super) epoch: u64,
    /// (its record's pc map section is made here too: crate::cache::pc_section)
    pub(super) built: Result<(Option<(std::sync::Arc<relax_backend::rir::Func>, Vec<(u32, usize)>, u64)>, Vec<u8>, Vec<(u32, u64)>, Vec<relax_backend::rir::RelocAt>, u64, u64, Option<crate::cache::PcSection>), String>,
    pub(super) done: Vec<Deferred>,
}

/// The front of a split compile (a unit call): Done when there is nothing to run off the unit.
pub(crate) enum Begin {
    Done(Split),
    Back(BackWork),
}

/// A speculative lookup either returns code to stage or installs a stored alias on the
/// owner. Both callers check the slot after lookup since a relocation may also install it.
unsafe fn spec_cache_lookup(up: *mut Unit, id: u32) -> Option<crate::cache::LinkedCode<PcMap>> {
    let t0 = wall_ns();
    let code = cache_lookup_checked(up, id, None).map(|(text, pc, relocs)| (text.bytes.into_owned(), pc, relocs));
    let installed = (&*up).fns[id as usize].is_compiled();
    let hit = if code.is_some() {
        !installed
    } else {
        let alias = (&mut *up).cache.as_mut().and_then(|c| c.last_alias.take()).filter(|a| a.0 == id);
        alias.is_some_and(|(_, p, deps)| !installed && cached_alias(up, id, p, deps, None).is_some())
    };
    if hit {
        if let Some(c) = (&mut *up).cache.as_mut() {
            c.stats.spec_hits += 1;
            c.stats.spec_link_ns += wall_ns() - t0;
        }
    }
    code
}

/// The front of a split compile of slot `id` (unit call, outermost): the disk cache first for a
/// speculative build, then type check + lower (+ inline candidates' fronts); the slot and its
/// deferred candidates are in flight until `split_finish`.
pub(crate) unsafe fn split_begin(up: *mut Unit, id: u32, spec: bool) -> Begin {
    split_begin_as(up, id, if spec { SplitKind::Spec } else { SplitKind::Demand })
}

pub(super) unsafe fn split_begin_as(up: *mut Unit, id: u32, kind: SplitKind) -> Begin {
    let spec = kind != SplitKind::Demand;
    let _why = why_compile(&*up, id);
    cost_name(up, id);
    let session = unsafe { crate::jit::unit_session(up) };
    let options = &session.options;
    // the disk cache first (unit lock held): a speculative build of a cached fn only links it
    if kind == SplitKind::Spec {
        let r = spec_cache_lookup(up, id);
        if (&*up).fns[id as usize].is_compiled() { return Begin::Done(Split::Spec); }
        if let Some((code, map, crelocs)) = r {
            let u = &mut *up;
            let t1 = u.cache.as_mut().and_then(|c| c.last_tier1.take());
            let kept = u.cache.as_mut().map(|c| std::mem::take(&mut c.last_kept)).unwrap_or_default();
            let digest = u.cache.as_mut().and_then(|c| c.last_digest.take());
            if !u.fns[id as usize].is_compiled() && u.fns[id as usize].meta().spec.is_none() {
                // cached O3 code: no call counter once installed, inlined slots know it
                if let Some(inl) = &t1 {
                    cached_tier1(up, id, inl, &kept);
                }
                twin_stored(up, id, t1.is_some());
                let u = &mut *up;
                // a seeded slot (PoolSeed::reserve: code that ran there)
                // is installed now, as its first call would: that call then finds it ready instead
                // of installing it on the UI thread (JITLOOP-B: an app's warm Play installed
                // ~24k staged links there, 1.2 s of UI blocks)
                // (as is a base that runs its twin's code: it has no first call to install it at)
                if u.fns[id as usize].is_baseline_hint(Ordering::Relaxed) || u.fns[id as usize].is_borrowed() {
                    u.exec_note(id, crate::exec_profile::SPEC);
                    install_spec(up, id, code, SpecMap::Linked(map), crelocs, digest, None);
                    return Begin::Done(Split::Spec);
                }
                u.reload_specs.insert(id);
                let mut sc = SpecCode::linked(&code, map, &crelocs);
                sc.digest = digest;
                u.fns[id as usize].meta_mut().spec = Some(sc);
                u.fns[id as usize].meta_mut().spec_state = 1;
                u.exec_note(id, crate::exec_profile::SPEC);
                note_spec_built(options, &*up, id);
            }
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
    }
    let _ph = rt_ph(2);
    // (its back end runs on the thread the front is served for)
    let holder = match owner::serving().1 {
        0 => owner::owner_tid(),
        requester => requester,
    };
    let u = &mut *up;
    let e = &u.env;
    let env = x64::Env { slots: e.slots, tls_key: e.tls_key, tls_slow: e.tls_slow, resume: e.resume, opt_regs: !TIER1_ENABLED.load(Ordering::Relaxed), syms: e.syms, sym_class: e.sym_class, near: e.near };
    let (fold, rotate) = (u.opt.fold, u.opt.layout);
    let name = u.fns[id as usize].name().to_string();
    let w1 = wall_ns();
    SPLIT_NS[k].fetch_add(w1 - w0, Ordering::Relaxed);
    if !spec {
        let c1 = cpu_ns();
        main_rec(|r| {
            r.ns[2] += w1 - w0;
            r.cpu[0] += c1 - c0;
        });
    }
    let memo = bmemo::worthy(u, id);
    let record_pc = u.cache.as_ref().is_some_and(|c| c.mode != crate::cache::Mode::ReadOnly
        && (c.pool_backend() == crate::cache::PoolBackendMode::LegacyV1 || !u.immutable_dispatch())
        && u.fns[id as usize].patch_gen() == 0 && !c.is_linked(id));
    let capture_unit = u.wasm_export_id;
    // Finish any queries and allocations before marking the slots in flight.
    if !reserve_flight(up, id, holder, &slots, kind) {
        std::panic::resume_unwind(Box::new(crate::preempt::PublishBail { what: "demand", slots: Vec::new(), builds: Vec::new(), flight: None }));
    }
    Begin::Back(BackWork { id, capture_unit, kind, front, slots, epoch, env, fold, rotate, session, name, w1, memo, record_pc })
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
        let BackWork { id, capture_unit, kind, mut front, slots, epoch, env, fold, rotate, session, name, w1, memo: worthy, record_pc } = self;
        let spec = kind != SplitKind::Demand;
        let options = &session.options;
        let runtime = &session.runtime;
        let mut done_out = Vec::new();
        let tm = !spec && main_compile_log();
        let built = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<_, String> {
            let t0 = cpu_ns();
            let now = || if tm { wall_ns() } else { 0 };
            let mut bt = [0u64; 7];
            // the back-end memo (bmemo.rs): an earlier back end over the same preparation up to
            // slot names made this code; a miss keeps what the back end got for its entry
            let mut memo = None;
            if let Front::Opt(p, _) = &mut front {
                if worthy && bmemo::on(options) {
                    let a = now();
                    let k = bmemo::key(id, p, (fold, rotate, env.opt_regs, epoch));
                    let b = now();
                    let hit = bmemo::lookup(&k, p);
                    let c = now();
                    bmemo::STATS[4].fetch_add(cpu_ns() - t0, Ordering::Relaxed);
                    bt[0] += b - a;
                    bt[1] += c - b;
                    if let Some((opt, code, map, relocs, used_features, cg_ns, done, frame)) = hit {
                        let Front::Opt(p, _) = front else { unreachable!() };
                        let opt = opt.map(|o| o.resolve(p.func));
                        if relax_backend::rir::verify_passes_on() {
                            if let Some((f, ..)) = &opt { verify_pass(f, "backend memo"); }
                            for (_, result) in &done {
                                if let Ok((f, _)) = result { verify_pass(f, "deferred memo"); }
                            }
                        }
                        done_out = done;
                        note_frame(id, frame.0, frame.1, false);
                        if !spec {
                            main_rec(|r| if r.how == 4 { r.how = 6 });
                        }
                        let b2 = now();
                        bmemo::STATS[7 + usize::from(record_pc)].fetch_add(1, Ordering::Relaxed);
                        let pc = record_pc.then(|| crate::cache::pc_section(&map));
                        if tm {
                            bt[2] += b2 - c;
                            bt[6] += now() - b2;
                            main_rec(|r| for i in 0..7 { r.back[i] += bt[i] });
                        }
                        return Ok((opt, code, map, relocs, used_features, cg_ns, pc));
                    }
                    let a = now();
                    memo = Some((k, bmemo::SPrep::of(p)));
                    bt[3] += now() - a;
                }
            } else {
                bmemo::STATS[5].fetch_add(1, Ordering::Relaxed);
            }
            let (rir, optimized) = match front {
                Front::Codegen(r) => (r, None),
                Front::Opt(p, prep_ns) => {
                    let mut done: Vec<Deferred> = Vec::new();
                    if !spec {
                        let n = relax_codegen::opt::inst_count(&p.func) as u32;
                        main_rec(|r| r.insts[0] += n);
                    }
                    let r = optimize_tree(options, id, p, &mut done);
                    done_out = done;
                    let (f, inl) = r?;
                    let f = std::sync::Arc::new(f);
                    let ns = cpu_ns() - t0 + prep_ns;
                    (f, Some((inl, ns)))
                }
            };
            let t1 = cpu_ns();
            let cg = tier0_codegen_rir(options, &rir, fold, rotate);
            crate::wasm_export::capture(capture_unit, id, &cg);
            let mut env = env;
            env.opt_regs &= !rir.baseline();
            compile_watch(Some((&format!("codegen {}", cg.name()), relax_codegen::opt::inst_count(&cg))));
            let mps = crate::memstat::peak_start();
            let c = crate::memstat::tagged(crate::memstat::Tag::Codegen, || {
                let _arena = crate::zone_alloc::job("back-end job", runtime.burst_arena);
                compile_for_slots(options, &cg, &env, None).map(copied_out)
            });
            crate::memstat::note_big("codegen", cg.name(), mps, || cg_shape(&cg));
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
            drop(cg);
            let mut opt = optimized.map(|(inl, ns)| (rir, inl, ns));
            let a = now();
            if let Some((k, prep)) = memo {
                let done = std::mem::take(&mut done_out);
                bmemo::store(k, prep, &mut opt, &c.code, &c.pc_map, &c.relocs, c.used_features, t2 - t1, &done, frame, t2 - t0);
                done_out = done;
            }
            let b = now();
            let pc = record_pc.then(|| crate::cache::pc_section(&c.pc_map));
            if tm {
                bt[5] += b - a;
                bt[6] += now() - b;
                main_rec(|r| for i in 0..7 { r.back[i] += bt[i] });
            }
            Ok((opt, c.code, c.pc_map, c.relocs, c.used_features, t2 - t1, pc))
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
        BackDone { id, kind, slots, epoch, built, done: done_out }
    }
}

/// The finish of a split compile (unit call): the deferred candidates' RIR is stored, the slots
/// are no longer in flight, and the code is installed (or kept for the first call when
/// speculative). Restart: a live patch landed while the back end ran (build again from the new
/// source). Never runs a front.
pub(super) unsafe fn split_finish(up: *mut Unit, d: BackDone, guard: &mut FlightGuard) -> Split {
    let BackDone { id, kind, slots, epoch, built, done } = d;
    let spec = kind != SplitKind::Demand;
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
                    if x.meta().rir.as_ref().map_or(true, |r| upgrade_replaces(r, &f) && !x.is_building()) {
                        store_rir(up, c, f, inl, 0, RIR_BESIDE);
                    }
                }
                Err(e) => {
                    (&mut *up).reload_errors.insert(c);
                    (&mut *up).fns[c as usize].meta_mut().build_err = Some(crate::zone_alloc::slots_with(|| Box::from(e.as_str())));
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
        Ok((opt, code, map, relocs, used_features, cg_ns, pc)) => {
            let u = &mut *up;
            if let Some((f, inl, ns)) = opt {
                if u.fns[id as usize].meta().rir.is_none() {
                    let _ph = rt_ph(3);
                    let f = std::sync::Arc::try_unwrap(f).unwrap_or_else(|a| (*a).clone());
                    store_rir(up, id, f, inl, ns, RIR_OWN);
                }
            }
            lap(1);
            let u = &mut *up;
            u.stats.codegen_ns += cg_ns;
            u.fns[id as usize].meta_mut().cg_ns = cg_ns;
            if u.fns[id as usize].is_compiled() {
                // built meanwhile by a nested compile: that code stays
                return if spec { Split::Spec } else { Split::Installed(u.fns[id as usize].code) };
            }
            u.stats.compiled += 1;
            if spec {
                SPEC_FNS.fetch_add(1, Ordering::Relaxed);
            }
            COMPILED_FNS.fetch_add(1, Ordering::Relaxed);
            if !u.aux { jit_obs().inc_fns_compiled(1); }
            crate::boot_stats::fn_installed(id, u.aux, code.len());
            if spec && u.fns[id as usize].is_borrowed() && !CHECK_FIRST.load(Ordering::Relaxed) {
                // It runs its twin's code: no first call reaches its stub to install a staged copy.
                u.exec_note(id, crate::exec_profile::SPEC);
                install_compiled_owned(up, id, code.into(), map, relocs.into(), Some(used_features), pc);
                Split::Spec
            } else if spec {
                // The slot owns the staged copy. Move the original buffers into
                // the pending cache record, which may outlive that slot's code.
                let f = &u.fns[id as usize];
                let staged = f.meta().spec.is_none().then(|| SpecCode::fresh(&code, &map, &relocs, used_features, f));
                let record = u.cache.take().and_then(|c| {
                    let p = c.defer_record(u, id, code, relocs, map, used_features, pc);
                    u.cache = Some(c);
                    p
                });
                let held = record.and_then(|p| match kind {
                    #[cfg(all(test, unix))]
                    SplitKind::Held => Some(crate::zone_alloc::slots_with(|| std::sync::Arc::new(p))),
                    _ => { u.defer_cache_record(p); None }
                });
                let u = &mut *up;
                if let Some(mut sc) = staged {
                    u.reload_specs.insert(id);
                    sc.held = held;
                    u.fns[id as usize].meta_mut().spec = Some(sc);
                    u.fns[id as usize].meta_mut().spec_state = 1;
                    u.exec_note(id, crate::exec_profile::SPEC);
                    note_spec_built(options, &*up, id);
                }
                Split::Spec
            } else {
                let a = install_compiled_owned(up, id, code.into(), map, relocs.into(), Some(used_features), pc);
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
        if f.is_building() { SEED_RECURSIVE_SKIPPED.fetch_add(1, Ordering::Relaxed); }
        !SPEC_STOP.load(Ordering::SeqCst) && !(f.is_compiled() || f.meta().spec.is_some() || f.is_inflight(Ordering::Acquire) || f.is_building() || f.meta().build_err.is_some())
    };
    // a slot with a stored code entry links it (split_begin looks the disk cache up first): its
    // type check and lowering are not made ahead. One whose entry no longer links (a dependency
    // was edited) needs its front in the take, which bails for it (take_prefronted).
    let Some((front, stored)) = owner::publish(|| fresh(up).then(|| {
        let u = &mut *up;
        let stored = u.has_stored_entry(id) || u.cache.as_ref().is_some_and(|c| c.has_stored_alias(u, id));
        (u.front.clone(), stored)
    })) else { return true };
    if !stored { prefront_slot(&front, id); }
    let begin = || {
        if !fresh(up) || demand_claimed(up as usize, id) { return Begin::Done(Split::Spec); }
        COMPILE_LAST.store(wall_ns(), Ordering::Relaxed);
        split_begin(up, id, true)
    };
    let b = take_prefronted(&front, begin);
    drop(front);
    match b {
        Some(Begin::Back(w)) => {
            let mut guard = FlightGuard::new(up, w.slots.clone());
            busy::note(busy::SPEC);
            let d = w.run();
            owner::publish(|| {
                test_compile_panic(up, id);
                split_finish(up, d, &mut guard)
            });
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
        if let FnKey::Inst(d, args) = u.fns[id as usize].key() {
            u.front.unbuild(&(*d, args.clone()));
        }
    }
    (needs, u.front.clone())
}

/// Checks and lowers the instances among `slots` on other threads, for the owner's builds of them to
/// take: most of the work of a front. None of them has a build open. What needs the owner runs in a
/// turn `on_owner` takes there.
pub(super) unsafe fn front_off_owner(up: *mut Unit, slots: &[u32], on_owner: &dyn Fn(&mut dyn FnMut()), off_owner: &dyn Fn(usize, &(dyn Fn(usize) + Sync))) {
    if slots.len() < 2 { return; }
    let (mut instances, mut front) = (Vec::new(), None);
    on_owner(&mut || for &id in slots {
        if !matches!((&*up).fns[id as usize].key(), FnKey::Inst(..)) { continue; }
        // (an earlier edit's build may have used its front up)
        front = Some(refront_settled(up, id, true).1);
        instances.push(id);
    });
    if let Some(front) = front.filter(|_| instances.len() > 1) {
        off_owner(instances.len(), &|k| { prefront_slot_once(&front, instances[k]); });
    }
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

/// Counts a front made off the owner; `t0`: `diag_cpu_ns` as it began.
pub(super) fn prefront_count(t0: u64) {
    let ns = diag_cpu_since(t0);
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
/// const_drain_front, this thread holding nothing while it waits), and the front is made again. Every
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
        owner::call(owner::Class::Job, || const_drain_front(front));
    }
    false
}

pub(super) fn prefront_slot_once(front: &FrontShared, id: u32) -> bool {
    // The desktop directory is append-only. Borrow its key under the read
    // lowering needs anyway, without copying the instance's arguments.
    let mut read = front.desktop_parents.get().map(|_| front_read("lower_ahead"));
    let owned;
    let key = if let Some(r) = &read {
        if !front.alive.load(Ordering::Acquire) { return prefront_fail(AF_OTHER); }
        let u = r.unit_of(front);
        if id as usize >= u.fns.len() { return prefront_fail(AF_STALE); }
        u.fns[id as usize].key()
    } else {
        let Some(k) = front.slot_keys.get(&id) else { return prefront_fail(AF_NOT_BODY) };
        owned = k;
        &owned
    };
    let d = match *key {
        FnKey::Inst(d, _) => d,
        FnKey::Closure(..) => { drop(read); return prefront_closure(front, id); }
        FnKey::Plain(base) => { drop(read); return prefront_twin(front, id, base); }
        // (only a desktop walk takes one: take_desktop_lowered; drop plans and clone/unnamed glue stay on the owner)
        FnKey::Shim(_) => return match read {
            Some(read) => prefront_made(front, id, read),
            None => prefront_fail(AF_NOT_BODY),
        },
        FnKey::Glue(kind, _) if !matches!(kind, GLUE_CLONE | GLUE_UNNAMED) && !is_drop_plan_glue(kind) => return match read {
            Some(read) => prefront_made(front, id, read),
            None => prefront_fail(AF_NOT_BODY),
        },
        _ => return prefront_fail(AF_NOT_BODY),
    };
    let t0 = diag_cpu_ns();
    let why = {
        let _preemptible = crate::preempt::Preemptible::on();
        let check = || {
            let start = diag_cpu_ns();
            check_definition(front, d);
            if start != 0 { PREFRONTS[2].fetch_add(diag_cpu_since(start), Ordering::Relaxed); }
        };
        let ready = ahead_ready(d);
        if !ready {
            // A preempted check must be able to give up its last front read.
            drop(read.take());
            check();
        }
        let mut why = lower_under_read(front, id, true, read);
        // A hint can outlive a take, a wave or another front. A stale
        // collection is removed under the claim lock by lower_under_read.
        if (why == AF_UNCHECKED && ready) || why == AF_STALE {
            check();
            why = lower_ahead(front, id, true);
        } else if ready && t0 != 0 {
            PREFRONTS[4].fetch_add(1, Ordering::Relaxed);
        }
        why
    };
    prefront_count(t0);
    if t0 != 0 { prefronted(id); }
    // The claim published this slot. A concurrent desktop take can
    // consume it at any time and the caller already handles a lost take.
    if why == AF_OK && front.desktop_parents.get().is_some() { return true; }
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
    let Some(key @ FnKey::Closure(cfile, ce, parent)) = front.slot_keys.get(&id) else { return prefront_fail(AF_NOT_BODY) };
    if LOWERING_AHEAD.try_with(|a| a.get()).unwrap_or(true) {
        return prefront_fail(AF_NESTED);
    }
    let patch = patch_epoch();
    let (generation, kept) = if let Some(parents) = front.desktop_parents.get() {
        // Even a miss needs no owner round trip. A newly made body is
        // checked against the parent's actual file and version at the take.
        match parents.get(&parent) {
            Some((epoch, body)) if body.file == cfile => (Some(epoch), Some(body)),
            _ => (None, None),
        }
    } else {
        let Some((epoch, kept)) = owner::publish(|| {
            if !front.alive.load(Ordering::Acquire) { return None; }
            let up = front.unit.load(Ordering::Acquire);
            // SAFETY: the owner holds the live front's unit throughout this publish.
            let u = unsafe { &*up };
            Some((u.tcx.collect_epoch.load(Ordering::SeqCst), u.body_of(parent, cfile).cloned()))
        }) else { return prefront_fail(AF_OTHER) };
        (Some(epoch), kept)
    };
    let r = front_read("lower_ahead");
    if !front.alive.load(Ordering::Acquire) { return prefront_fail(AF_OTHER); }
    let u = r.unit_of(front);
    let epoch = u.tcx.collect_epoch.load(Ordering::SeqCst);
    let kept = if generation.is_some_and(|e| e != epoch) {
        if front.desktop_parents.get().is_none() { return prefront_fail(AF_STALE); }
        None
    } else { kept };
    // Recording a coroutine's frame layout belongs to build_rir_lowered on the owner.
    if !closure_in_parse(u, cfile, ce) || u.tcx.coroutines.contains(&(cfile, ce)) {
        return prefront_fail(AF_REFUSED);
    }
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
                Ok(Some(b)) if !missing && b.file == cfile => {
                    if front.desktop_parents.get().is_some() && b.errors.is_empty() && b.deferred_misses.is_empty() {
                        let Some(shared) = front.share_parent(parent, epoch, b) else { return prefront_fail(AF_STALE) };
                        shared
                    } else { b }
                }
                Err(p) if !p.is::<crate::preempt::NeedsUnit>() && !crate::preempt::is_cancelled(&*p) => std::panic::resume_unwind(p),
                _ => {
                    prefront_fail(AF_NO_PARENT);
                    return false;
                }
            }
        }
    };
    if !front.alive.load(Ordering::SeqCst) || !body.errors.is_empty() || !statics_ready(u, &body) {
        if ahead_trace() {
            eprintln!("ahead-lower of closure #{} not tried: alive {} body errors {} statics ready {}", id, front.alive.load(Ordering::SeqCst), body.errors.len(), statics_ready(u, &body));
        }
        return prefront_fail(if front.alive.load(Ordering::SeqCst) { AF_NOT_READY } else { AF_OTHER });
    }
    let claim = {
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
        LowerClaim::start(front, into, &mut pending)
    };
    lower_claimed(claim, u, into, patch, epoch, body.file, Some(body.clone()), || {
        let _plain = PlainLower::enter(plain.map(|t| (id, t)));
        if !ahead_values_ready(u, id, &body) { return Ok(None); }
        LOWER_AHEAD_IDS.with(|a| a.borrow_mut().body = Some(body.clone()));
        lower_checked_body(u, id, &key, &body).map(|(func, _, d3)| Some((func, d3)))
    })
}

/// `prefront_slot_once` of a shim or type glue: made from its key alone, with no body to check
/// and no constant to wait for.
fn prefront_made(front: &FrontShared, id: u32, read: FrontRead) -> bool {
    if LOWERING_AHEAD.try_with(|a| a.get()).unwrap_or(true) { return prefront_fail(AF_NESTED); }
    let u = read.unit_of(front);
    let key = u.fns[id as usize].key();
    let claim = {
        let mut pending = front.lowered.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(state) = pending.get(&id) {
            return matches!(state, LoweredState::Ready(_)) || prefront_fail(AF_PENDING);
        }
        LowerClaim::start(front, id, &mut pending)
    };
    let epoch = u.tcx.collect_epoch.load(Ordering::SeqCst);
    lower_claimed(claim, u, id, patch_epoch(), epoch, u.key_file(key), None, || {
        let Some(func) = u.made_body(id).transpose()? else { return Ok(None) };
        // Its placeholder for a value the owner has to make is never published.
        if LOWER_AHEAD_IDS.with(|a| a.borrow().wanted) { lower_ahead_needs_unit(); }
        Ok(Some((func, false)))
    })
}

pub(super) fn is_shape_verify_panic(p: &(dyn std::any::Any + Send)) -> bool {
    p.downcast_ref::<&str>().is_some_and(|s| s.contains("RELAX_SHAPE_VERIFY"))
        || p.downcast_ref::<String>().is_some_and(|s| s.contains("RELAX_SHAPE_VERIFY"))
}

/// Runs `lower` as the lowering ahead of slot `into` that `claim` reserved, and publishes it.
/// None from `lower`: a value only the owner can make is missing.
fn lower_claimed(claim: LowerClaim<'_>, u: &Unit, into: u32, patch: u64, epoch: u64, file: u32, body: Option<std::sync::Arc<Body>>,
    lower: impl FnOnce() -> Result<Option<(relax_backend::rir::Func, bool)>, String>) -> bool {
    let t0 = diag_cpu_ns();
    let _preemptible = crate::preempt::Preemptible::on();
    let _ = crate::program::take_missing();
    install_ice_hook();
    let scope = IceScope::enter();
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        LOWERING_AHEAD.with(|a| a.set(true));
        let _guard = LowerAheadGuard;
        let Some((mut func, d3)) = lower()? else { return Ok(None) };
        if !crate::coverage::on() { func.digest = Some(crate::gate::take(&func)); }
        crate::lower::rt_check_notes(u, into, &func);
        let (callees, consts, reads, tls) = LOWER_AHEAD_IDS.with(|a| { let mut a = a.borrow_mut(); (std::mem::take(&mut a.keys), std::mem::take(&mut a.consts), std::mem::take(&mut a.reads), std::mem::take(&mut a.tls)) });
        Ok::<_, String>(Some(LoweredAhead { patch, epoch, file, func, d3, body, callees, consts, reads, tls }))
    }));
    drop(scope);
    let missing = !crate::program::take_missing().is_empty();
    let mut why = AF_OK;
    let ready = match r {
        Ok(Ok(Some(r))) if !missing => Some(r),
        Ok(Ok(None)) => {
            why = AF_NEEDS_UNIT;
            None
        }
        Err(p) if is_off_owner_statics_panic(&*p) || crate::cache::is_off_owner_cache_panic(&*p) || is_shape_verify_panic(&*p) => {
            std::panic::resume_unwind(p);
        }
        Err(p) if !p.is::<crate::preempt::NeedsUnit>() && !crate::preempt::is_cancelled(&*p) => {
            why = AF_PANIC;
            None
        }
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
                eprintln!("ahead-lower of #{} made nothing: {}", into, e);
            }
            why = AF_OTHER;
            None
        }
    };
    prefront_count(t0);
    let why = claim.finish(ready, why);
    why == AF_OK || prefront_fail(why)
}

pub(super) fn prefronted(id: u32) {
    let mut s = PREFRONTED.lock().unwrap_or_else(|e| e.into_inner());
    if crate::zone_alloc::kept_with(|| s.get_or_insert_with(Default::default).insert(id)) { PREFRONTS[3].fetch_add(1, Ordering::Relaxed); }
}

/// The take of a background build (rules I-PUB, I-PURE): `take` runs as a publish that may run no
/// front; a slot it needed a front for is fronted here (`prefront_slot`) and `take` runs again.
/// A slot is fronted again when its lowering was taken and is needed again (each slot at most
/// FRONT_TRIES times). None: the build bails (a front lowering ahead
/// cannot make, an initializer, JIT code, a wait; counted in owner::BAILS and, with its cause, in
/// TAKE_DROP), and is dropped whole.
/// Its takes are a build tree's: the build's inline candidates (and the callees its facts read)
/// are built first, bottom-up, each in its own takes (build_children), and the build is taken
/// again; such a round is no front round (its depth no longer spends PREFRONT_ROUNDS).
#[track_caller]
pub(super) fn take_prefronted<R>(front: &FrontShared, mut take: impl FnMut() -> R) -> Option<R> {
    let mut fronted: Vec<(u32, u8)> = Vec::new();
    let mut why = (TD_ROUNDS, AF_OK, u32::MAX);
    let mut tree = Tree::default();
    let mut rounds = 0;
    while rounds < PREFRONT_ROUNDS {
        let r = take_fronts_once(&tree, &mut take);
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
                    break;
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
/// `build_rir`), split_front_as Normal, split_upgrade, split_normal; flag: RT_KEEP
pub(super) const HOW_T0: u8 = 0;

pub(super) const HOW_NEW: u8 = 1;

pub(super) const HOW_UP: u8 = 2;

pub(super) const HOW_BESIDE: u8 = 3;

pub(super) const HOW_RT: u8 = 4;

/// One root build's tree (take_prefronted, build_off_owner, compile_tier1): the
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
            let how = how | if RT_KEEP.with(|k| k.get()) { HOW_RT } else { 0 };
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
    defer || !matches!(*u.fns[c as usize].key(), FnKey::Ctfe(_) | FnKey::Sandbox(_))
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
/// the asking preparation's real-time flag. None: nothing to build.
pub(super) unsafe fn tree_child(up: *mut Unit, c: u32, how: u8) -> Result<Option<Prep>, String> {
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
        if matches!(front.lowered.lock().unwrap_or_else(|e| e.into_inner()).get(&c), Some(LoweredState::Ready(_) | LoweredState::Running(_))) {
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

/// Return every completed lowering to the front if this publish needs more work.
#[track_caller]
fn take_fronts_once<R>(tree: &Tree, take: impl FnOnce() -> R) -> Result<R, crate::preempt::PublishBail> {
    owner::publish_or_bail(|| {
        let _back = TakenBack::start();
        let _done = FrontsDone::set(false);
        let _tree = TreeTake::enter(tree, &[]);
        let r = take();
        TakenBack::keep();
        r
    })
}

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

// ------------------------------------------------------------ the launch level and speculative builds

/// The run's level (the driver sets it from `--ahead=` / RELAX_AHEAD before main).
pub fn set_ahead_level(l: crate::options::AheadLevel) {
    AHEAD_LEVEL.store(l as u8, Ordering::Relaxed);
}

pub fn ahead_level() -> crate::options::AheadLevel {
    match AHEAD_LEVEL.load(Ordering::Relaxed) {
        0 => crate::options::AheadLevel::Minimal,
        2 => crate::options::AheadLevel::AotMax,
        3 => crate::options::AheadLevel::AotMin,
        _ => crate::options::AheadLevel::Balanced,
    }
}

/// What a level allows (see the section comment).
pub(crate) struct AheadPolicy {
    /// speculation depth (None: RELAX_SPEC_DEPTH)
    pub(super) spec_depth: Option<u8>,
    /// built-ahead results nobody called expire (RELAX_SPEC_TTL_MS)
    pub(super) spec_expire: bool,
    /// Gandalf checks every body of the app, not only the ones that ran
    pub(super) borrowck_discovery: bool,
    /// an AOT level: it says when its ahead set is built (ahead_complete_tick)
    pub(super) aot: bool,
}

pub(crate) fn ahead_policy() -> &'static AheadPolicy {
    use crate::options::AheadLevel;
    const MINIMAL: AheadPolicy = AheadPolicy { spec_depth: Some(0), spec_expire: true, borrowck_discovery: false, aot: false };
    const BALANCED: AheadPolicy = AheadPolicy { spec_depth: None, spec_expire: true, borrowck_discovery: false, aot: false };
    const AOT: AheadPolicy = AheadPolicy { spec_depth: Some(AOT_DEPTH), spec_expire: false, borrowck_discovery: true, aot: true };
    match ahead_level() {
        AheadLevel::Minimal => &MINIMAL,
        AheadLevel::Balanced => &BALANCED,
        AheadLevel::AotMax | AheadLevel::AotMin => &AOT,
    }
}

/// aot: speculation follows every call of what it built (a depth no call chain reaches)
pub(super) const AOT_DEPTH: u8 = 250;

/// Whether Gandalf's whole-app discovery runs (the level's policy).
pub(crate) fn borrowck_discovery() -> bool {
    ahead_policy().borrowck_discovery
}

/// Is the machine running on battery power (read once, at the first speculation)?
pub fn on_battery() -> bool {
    os::proc::on_battery()
}

pub(super) fn spec_depth_max(options: &crate::options::Options) -> u8 {
    ahead_policy().spec_depth.unwrap_or(options.spec_depth)
}

/// a worker's front whose build another thread took over while it was suspended
/// a background front that gave way to a program thread's request (queued again)
pub(super) const YIELDED: &str = "(background build gave way)";

/// Slots queued to be built ahead (postframe::ahead_progress).
pub(crate) fn ahead_queued() -> u64 {
    queue::counts()[queue::SPEC] as u64
}

pub(crate) fn ahead_running() -> u64 {
    queue::running()[queue::SPEC] as u64
}

pub(super) fn note_entered(_u: &Unit, id: u32) {
    relax_codegen::fncost::event("call", id);
}

pub(super) fn skip_initializer_seed(u: &Unit, id: u32) -> bool {
    // Native anonymous const bodies have the same demand-evaluation boundary.
    if matches!(*u.fns[id as usize].key(), FnKey::Inst(d, _) if matches!(u.prog.def(d).kind, DefKind::Static | DefKind::Const | DefKind::AssocConst | DefKind::AnonConst)) {
        SEED_INITIALIZERS_SKIPPED.fetch_add(1, Ordering::Relaxed);
        true
    } else { false }
}

pub(super) const AHEAD_QUIET_NS: u64 = 2_000_000_000;

/// aot-max / aot-min: once the ahead set is fully built, one line says so ("ahead complete: N
/// fns, T s"); its products are in the warm cache by then (the monitor's mid-run cache writes,
/// spill_cache), so a quit halfway keeps what was built. The monitor's tick calls this.
pub fn ahead_complete_tick() {
    if !ahead_policy().aot || AHEAD_COMPLETE.load(Ordering::Relaxed) || !FIRST_PRESENT.load(Ordering::Acquire) || startup_phase() {
        return;
    }
    let fns = COMPILED_FNS.load(Ordering::Relaxed) + TIER1_INSTALLS.load(Ordering::Relaxed);
    let activity = fns + crate::borrowck::lazy::checked();
    let now = wall_ns();
    let mut seen = AHEAD_SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if seen.0 != activity {
        *seen = (activity, now);
        return;
    }
    drop(seen);
    // one lock at a time (each its own statement: no two held together)
    let spec = queue::counts()[queue::SPEC];
    let tier = queue::tiers().len();
    let tier_active = TIER_ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).len();
    let checks = crate::borrowck::lazy::queued();
    let queued = spec + tier + tier_active + checks > 0
        || BG_ACTIVE.load(Ordering::SeqCst) > JOB_DEPTH.with(|d| (d.get() > 0) as u32);
    let since = AHEAD_SEEN.lock().unwrap_or_else(|e| e.into_inner()).1;
    if queued || now.saturating_sub(since) < AHEAD_QUIET_NS {
        return;
    }
    AHEAD_COMPLETE.store(true, Ordering::Relaxed);
    let t = crate::clock::ms_since_start() as f64 / 1e3 - AHEAD_QUIET_NS as f64 / 1e9;
    eprintln!("relax: ahead complete ({}): {} fns, {:.1} s", ahead_level().name(), fns, t);
}

/// A speculative result of slot `id` is ready: it expires if not called within the TTL -- unless
/// the slot was seeded (`PoolSeed::reserve`): that code ran before and is kept until its call, however late (JITLOOP-B:
/// an app's warm Play 30 s after the launch re-linked ~16k expired manifest slots on the UI
/// thread, 0.5-0.9 s blocks).
pub(super) fn note_spec_built(options: &crate::options::Options, u: &Unit, id: u32) {
    if u.fns[id as usize].is_baseline_hint(Ordering::Relaxed) {
        return;
    }
    if spec_ttl_ns(options) != 0 && ahead_policy().spec_expire {
        SPEC_BUILT.lock().unwrap().push((id, wall_ns()));
    }
}

pub fn spec_ttl_ns(options: &crate::options::Options) -> u64 {
    options.spec_ttl_ms * 1_000_000
}

/// Drops speculative results older than the TTL that were never called (their code, and their
/// RIR when no build inlined it and none is using it now): the slot is back to "not built"
/// and compiles on its first call. Only when the unit lock is free right now (never waits).
pub fn expire_spec(options: &crate::options::Options) {
    if let Some((now, ttl)) = spec_expiry_due(options) {
        // what it took is freed here, off the owner
        drop(owner::publish(|| expire_spec_now(now, ttl)));
    }
}

/// (now, ttl) when the oldest speculative result is past its TTL.
pub(super) fn spec_expiry_due(options: &crate::options::Options) -> Option<(u64, u64)> {
    // The startup manifest's slots are preparation for this frame. Do not discard them before
    // it arrives and make the main thread compile them again. Normal TTL
    // accounting resumes at the first present, including time already spent waiting. A
    // headless program (released on quiet, startup_main) keeps what it built.
    if startup_phase() || !FIRST_PRESENT.load(Ordering::Acquire) { return None; }
    let ttl = spec_ttl_ns(options);
    if ttl == 0 || !ahead_policy().spec_expire {
        return None;
    }
    let now = wall_ns();
    let g = SPEC_BUILT.lock().unwrap();
    if g.first().map_or(true, |x| now.saturating_sub(x.1) < ttl) {
        return None;
    }
    Some((now, ttl))
}

/// The sweep (on the owner): speculative code older than the TTL and never called goes. What it
/// takes from the slots comes back, to be freed off the owner.
pub(super) fn expire_spec_now(now: u64, ttl: u64) -> ExpiredSpec {
    let mut out = ExpiredSpec::default();
    let up = SPEC_UNIT.load(Ordering::Acquire);
    if up.is_null() {
        return out;
    }
    let u = unsafe { &mut *up };
    let mut g = SPEC_BUILT.lock().unwrap();
    let cut = g.partition_point(|x| now.saturating_sub(x.1) >= ttl);
    let (mut n, mut bytes) = (0u64, 0u64);
    for &(id, _) in &g[..cut] {
        if id as usize >= u.fns.len() {
            continue;
        }
        let has_copies = u.has_copies(id);
        let f = &mut u.fns[id as usize];
        if f.is_compiled() || f.meta().spec_state != 1 || f.is_inflight(Ordering::Acquire) || f.is_building() {
            continue;
        }
        if let Some(spec) = f.meta_mut().spec.take() {
            u.reload_specs.remove(&id);
            bytes += (std::mem::size_of::<SpecCode>() + spec.code.capacity() + spec.map.bytes() + spec.relocs.capacity() * std::mem::size_of::<relax_backend::rir::RelocAt>()) as u64;
            out.code.push(spec);
            f.meta_mut().spec_state = 3;
            n += 1;
            if !has_copies {
                f.meta_mut().normal_rir = None;
                f.meta_mut().lowering = None;
                if let Some(r) = f.meta_mut().rir.take() {
                    bytes += relax_codegen::opt::inst_count(&r) as u64 * 80;
                    out.rir.push(r);
                }
            }
        }
    }
    g.drain(..cut);
    SPEC_EXPIRED[0].fetch_add(n, Ordering::Relaxed);
    SPEC_EXPIRED[1].fetch_add(bytes, Ordering::Relaxed);
    out
}

pub(super) fn run_spec(unit: usize, id: u32) {
    set_worker(true);
        let _job = compile_job();
        let up = SPEC_UNIT.load(Ordering::Acquire);
        if up as usize != unit || SPEC_STOP.load(Ordering::Acquire) { return; }
        // the unit the queue was for was retired (retire_unit)
        if up.is_null() {
            return;
        }
        // This also covers a yielded build's second turn, not only explicit hints.
        if unsafe { skip_initializer_seed(&*up, id) } { return; }
        // a panic escaping the build (outside its own catch_unwind) must not leave the unit
        // lock held by a thread that is gone: every lazy compile would wait for it forever
        let _census_context = unsafe { (&*up).exec_context(false) };
        let _cost = relax_codegen::fncost::Record::new(id, 0, relax_codegen::fncost::spec_origin(id));
        let _startup = StartupCompile::new();
        if !unsafe { (&*up).spec_cached.contains(&id) } {
            unsafe { typeck_ahead_slot(up, id) };
        }
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe { spec_build(up, id) }));
        // (compiles only: a warm-cache link ahead is not a function built -- the warm-up hint and
        // the ring said "N functions" for a warm start's manifest links)
        if FIRST_PRESENT.load(Ordering::Relaxed) && matches!(r, Ok(true)) && SPEC_BACK_RAN.with(|b| b.get()) {
            crate::postframe::AHEAD_DONE.fetch_add(1, Ordering::Relaxed);
        }
        match r {
            // gave way to a program thread: first in line again
            Ok(false) => queue::spec(unit, id),
            Ok(true) => {}
            Err(p) => {
                SPEC_PANICS.fetch_add(1, Ordering::Relaxed);
                spec_dropped(unit, id, || format!("a panic escaped its build: {}", payload_text(&*p)));
            }
        }
}

/// A speculative build of slot `id` ended without its code (`why`, made only when someone looks):
/// nothing builds it again until something calls it. A flight recorder event; and (tests) the
/// answer to a test waiting for that build at BACK_END_GATE that it will not come.
pub(super) fn spec_dropped(unit: usize, id: u32, why: impl FnOnce() -> String) {
    #[cfg(test)]
    if matches!(BACK_END_GATE.load(Ordering::SeqCst), 1 | 3) {
        BACK_END_STOPPED.0.lock().unwrap_or_else(|e| e.into_inner()).push((unit, id, why()));
        BACK_END_STOPPED.1.notify_all();
        return;
    }
    if crate::inspect::flightrec::on() {
        crate::inspect::flightrec::event("compile.spec_dropped", &format!("#{id} {}", why()), id as u64, unit as u64);
    }
}

/// spec_build's take gave up (take_prefronted, its reason in TAKE_DROP): counted by the reason.
pub(super) fn spec_take_dropped(unit: usize, id: u32) {
    let (td, af, slot) = TAKE_DROP.try_with(|d| d.get()).unwrap_or((TD_ROUNDS, AF_OK, u32::MAX));
    SPEC_TAKE_DROPS[td as usize].fetch_add(1, Ordering::Relaxed);
    spec_dropped(unit, id, || format!("its take gave up: {} {} (slot #{})", TD_NAMES[td as usize], if td == TD_FRONT { PREFRONT_FAIL_NAMES[af as usize] } else { "" }, slot));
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
            for &id in leaves { assert!(u.fns[id as usize].meta().rir.is_some(), "missing stored RIR for #{id}"); }
            let a = u.fns[leaves[0] as usize].meta().rir.as_ref().unwrap();
            assert!(a.aux().inl_slots.contains(&leaves[1]), "A inlined the stored B on its retry");
            let c = u.fns[leaves[2] as usize].meta().rir.as_ref().unwrap();
            assert!(c.aux().inl_slots.contains(&leaves[count - 1]), "a child outside the first wave was stored before its parent");
        });
    }
}

#[cfg(test)]
pub(crate) fn demand_test_code(prog: Program, tcx: crate::tcx::Tcx, def: DefId, args: Vec<crate::types::TyId>,
    ahead: bool) -> (Vec<u8>, Box<Unit>) {
    crate::borrowck::lazy::disable_gandalf();
    if ahead { crate::lower::demand_instance(&prog, &tcx, def, &args).unwrap(); }
    let core = prog.crates.iter().position(|c| prog.syms.str(c.name) == "core").map_or(prog.def(def).krate, |k| k as u32);
    let mut unit = Unit::new(prog, tcx, core);
    let id = owner::call(owner::Class::Program, || unit.fn_id(FnKey::Inst(def, args)));
    if ahead { assert!(prefront_slot(&unit.front, id)); }
    // SAFETY: the isolated test owns this unit and only the owner enters codegen.
    let (code, _, _) = owner::call(owner::Class::Program, || unsafe { compile_fn(&mut *unit, id) }).unwrap();
    assert!(!code.is_empty());
    // Drop stops preemptible work process-wide. The fixture keeps each
    // comparison unit alive through the last off-owner compilation.
    (code, unit)
}

#[cfg(test)]
pub(crate) fn demand_test_file(u: &mut Unit, path: &str) -> Option<u32> {
    // SAFETY: the test owns this unit through selection and the owner commit.
    unsafe { Unit::materialize_pool_file(u, path) }.unwrap()
}

#[cfg(test)]
pub(crate) fn demand_test_miss(u: &mut Unit, slot: u32) {
    // SAFETY: this test owns a pinned code-only unit throughout the probe.
    assert!(unsafe { pool_demand::demand(u, slot) }.is_none());
    assert_eq!(u.hydrate.first_demand(), Some(HydrateDemand::Slot(slot)));
}

#[cfg(test)]
pub(crate) fn demand_test_attach(u: &mut Unit, stage: PoolStage, expected_type: u128) -> Result<Vec<u8>, String> {
    let gate = u.hydrate.clone();
    let Some(HydrateDemand::Slot(id)) = gate.first_demand() else { return Err("missing slot".into()); };
    let address = gate.pool_bridge().unwrap().boot.storage.statics[0].address;
    assert!(u.in_rw(address, 8) && address % 8 == 0);
    // SAFETY: the isolated test owns this aligned live static and pins its Unit.
    unsafe {
        (address as *mut u64).write(73);
        Unit::attach_pool_front(u, stage, |_| {})?;
        assert_eq!((address as *const u64).read(), 73);
    }
    assert!(gate.is_ready());
    assert!(prefront_slot(&u.front, id));
    // SAFETY: the unit remains pinned through the synchronous owner call.
    let (code, pc, relocs) = owner::call(owner::Class::Program, || unsafe { compile_fn(u, id) })?;
    let entry = owner::call(owner::Class::Program, || u.install(id, &code, &relocs, pc, 0))?;
    if matches!(*u.fns[id as usize].key(), FnKey::Closure(..)) {
        // SAFETY: the test closure borrows its single captured u32 and takes a u32.
        let f = unsafe { std::mem::transmute::<u64, extern "C" fn(&u32, u32) -> u32>(entry) };
        assert_eq!(f(&82, 37), 82 ^ 37);
    } else {
        let mut cell = [0u64; 2];
        // SAFETY: the leaf takes a u32 and an exclusive pair of repr(C) u64s.
        let f = unsafe { std::mem::transmute::<u64, extern "C" fn(u32, &mut [u64; 2]) -> u32>(entry) };
        assert_eq!(f(82, &mut cell), 82 ^ 37);
        assert_eq!(cell[0] as u128 | (cell[1] as u128) << 64, expected_type);
    }
    Ok(code)
}

#[cfg(test)]
pub(crate) fn demand_test_exit_leaf(u: &mut Unit, slot: u32) -> u32 {
    assert!(u.needs_pool_binding(slot));
    let up = u as *mut Unit;
    let invoke = || {
        THREAD_EXIT.with(|e| e.set(true));
        let entry = rt_compile_in(up as usize, slot as u64);
        THREAD_EXIT.with(|e| e.set(false));
        entry
    };
    owner::begin_exit();
    let rejected = invoke();
    owner::end_exit();
    assert_eq!(rejected, u.hydrate_fail_stub);
    assert!(u.needs_pool_binding(slot));

    // Exit wins after the worker submits a turn, just as the owner picks
    // it up. Both the destructor and the tier worker must leave it lazy.
    let caller = owner::current_thread();
    for class in [owner::Class::Program, owner::Class::Background] {
        *owner::PICKED_TEST.lock().unwrap() = Some((caller, Box::new(move || owner::begin_exit_for(caller))));
        // SAFETY: this isolated test pins its sole Unit until the turn returns.
        let result = unsafe { Unit::materialize_pool_slots(up, class, &[slot], &|| Ok::<_, String>(())) };
        owner::end_exit();
        assert_eq!(result.unwrap_err(), "CodeDB demand stopped during shutdown");
        assert!(u.needs_pool_binding(slot));
    }

    // A quit request alone still permits a synchronous destructor call.
    let quit = QUIT_SEEN.swap(true, Ordering::AcqRel);
    let entry = invoke();
    QUIT_SEEN.store(quit, Ordering::Release);
    assert_ne!(entry, u.hydrate_fail_stub);
    assert!(u.fns[slot as usize].is_compiled());
    // SAFETY: this test owns a pinned Unit and the leaf takes no arguments.
    unsafe { std::mem::transmute::<u64, extern "C" fn() -> u32>(entry)() }
}

#[cfg(test)]
pub(crate) fn demand_test_cold_leaf(u: &mut Box<Unit>, slot: u32) -> u32 {
    // Use the published pointer, as a program thread does. Taking &mut Unit
    // here would exclude a concurrent CodeDB reader of the front.
    let up = u.front.unit.load(Ordering::Acquire);
    assert!(std::ptr::eq(up, &**u));
    // SAFETY: the isolated test pins its sole Unit through compilation
    // and calls its argument-free leaf before releasing it.
    unsafe {
        let entry = compile_slot(up, slot);
        assert_ne!(entry, u.hydrate_fail_stub);
        assert!(u.fns[slot as usize].is_compiled());
        std::mem::transmute::<u64, extern "C" fn() -> u32>(entry)()
    }
}
