//! The unit's construction, layouts, coroutines, vtables and function slots.

use super::*;
use crate::cache::pool_bind::{Bridge, FrontIds, Resolved, Storage};
use std::sync::Arc;

// ------------------------------------------------------------ the unit

/// Under fn_create, slots from fns.len() up to end have their code but no table words yet.
#[derive(Default)]
pub(super) struct LazySlotCode {
    pub(super) end: usize,
    // x64 has a shorter encoding for id zero.
    stub_len: [u32; 2],
}

#[derive(Default)]
pub(super) struct PoolPlan {
    rebound: crate::fxhash::HashMap<u32, u32>,
    sites: crate::fxhash::HashMap<String, crate::fxhash::HashMap<(u32, u32), u64>>,
    site_moves: Option<Vec<(usize, u32)>>,
}

pub(crate) struct PredecodedSlot {
    id: u32,
    slot_key: FnKey,
    map_key: FnKey,
    pub(crate) front_key: FnKey,
    pub(crate) name: Arc<str>,
    pub(crate) file: u32,
    hash: u64,
}

impl PredecodedSlot {
    /// (slot, map hash, the key its commit puts in the map)
    pub(crate) fn map_entry(&self) -> (u32, u64, &FnKey) { (self.id, self.hash, &self.map_key) }
}

/// How many layouts so far this thread was served: a change across a query says its answer may
/// be partial.
pub(crate) fn partial_layout_reads() -> u64 { partial_layouts() }

pub(super) fn unnamed_key() -> FnKey { FnKey::Glue(GLUE_UNNAMED, TyId(0)) }

// Off-owner snapshots have the immutable keys and a pinned front.
impl FnKey {
    fn source_file(&self, prog: &Program, fns: &crate::conc::AppendVec<FnEntry>) -> u32 {
        match self {
            // A body-local definition's file is its owner's.
            FnKey::Inst(d, _) => prog.def(d.skeleton()).file,
            FnKey::Closure(f, _, _) => *f,
            FnKey::Shim(_) | FnKey::Glue(..) => 0,
            FnKey::Sandbox(b) if *b == u32::MAX => 0,
            FnKey::Sandbox(b) | FnKey::Plain(b) | FnKey::Ctfe(b) => fns[*b as usize].file,
        }
    }

    fn patch_file(&self, prog: &Program, tcx: &Tcx, fns: &crate::conc::AppendVec<FnEntry>) -> Option<u32> {
        match self {
            FnKey::Glue(_, t) => match tcx.tys.kind(*t) {
                TyKind::Adt(d, _, _) => Some(prog.def(*d).file),
                _ => None,
            },
            FnKey::Shim(_) => None,
            _ => Some(self.source_file(prog, fns)),
        }
    }

    pub(super) fn patchable(&self, prog: &Program, tcx: &Tcx, fns: &crate::conc::AppendVec<FnEntry>) -> bool {
        self.patch_file(prog, tcx, fns).is_some_and(|file| crate::reload::own_source_file(prog, file))
    }

    /// Whether a live edit can replace the slot's body `f`: its own source changes, or that of a
    /// body it holds a copy of. A frame keeps no fact read from such a body across a call it
    /// kept: the call reaches the replacement while the frame runs.
    pub(super) fn replaceable(&self, f: &relax_backend::rir::Func, prog: &Program, tcx: &Tcx, fns: &crate::conc::AppendVec<FnEntry>) -> bool {
        self.patchable(prog, tcx, fns) || f.aux().inl_slots.iter().any(|&c| fns[c as usize].key().patchable(prog, tcx, fns))
    }
}

fn disjoint_named_slots(slots: &[PredecodedSlot], max_id: u32) -> bool {
    let mut seen = vec![0u64; max_id as usize / 64 + 1];
    slots.iter().all(|s| {
        let word = &mut seen[s.id as usize / 64];
        let bit = 1u64 << (s.id % 64);
        let fresh = *word & bit == 0;
        *word |= bit;
        fresh && !matches!(s.front_key, FnKey::Glue(GLUE_UNNAMED, _))
    })
}

impl FnEntry {
    fn new_unnamed(stub_addr: u64, stub_len: u32) -> Self {
        Self::new_slot(unnamed_key(), None, 0, stub_addr, stub_len, false)
    }

    /// An unnamed slot (`unnamed_key`) gets no compiler state until the compiler writes some.
    pub(super) fn new_slot(key: FnKey, name: Option<Arc<str>>, file: u32, stub_addr: u64, stub_len: u32, entry_ref: bool) -> Self {
        let mut f = FnEntry { code: stub_addr, first_code_ns: AtomicU64::new(0), name, meta: None, code_len: stub_len, file,
            refs: u32::from(entry_ref), version: 0, atomic_flags: AtomicU32::new(0), flags: 0 };
        f.set_entry_ref(entry_ref, Ordering::Relaxed);
        f.set_entry_ref_counted(entry_ref);
        if key != unnamed_key() { f.meta_mut().key = key; }
        f
    }
}

/// Query-local SCCs: rustc_data_structures/src/graph/scc/mod.rs,
/// SccsConstruction::walk_unvisited_node. Keep returned provisional members on the stack
/// until their root completes; every member then has the root's answer. These queries
/// combine with OR (drop, cycle = false) or AND (Unpin, cycle = true).
#[derive(Default)]
pub(super) struct TypeCycle {
    pub(super) at: crate::fxhash::HashMap<TyId, usize>,
    pub(super) stack: Vec<(TyId, usize)>, // type, lowlink
    pub(super) current: Option<usize>,
}

impl TypeCycle {
    pub(super) fn query(&mut self, t: TyId, cache: &crate::conc::MemoMap<TyId, bool>, seed: bool, f: impl FnOnce(&mut Self) -> bool) -> bool {
        if let Some(r) = cache.get(&t) { return r; }
        if let Some(&at) = self.at.get(&t) {
            let current = self.current.unwrap();
            self.stack[current].1 = self.stack[current].1.min(at);
            return seed;
        }
        let depth = self.stack.len();
        self.at.insert(t, depth);
        self.stack.push((t, depth));
        let parent = self.current.replace(depth);
        let r = f(self);
        self.current = parent;
        let low = self.stack[depth].1;
        if low == depth {
            for (t, _) in self.stack.drain(depth..) {
                self.at.remove(&t);
                cache.insert(t, r);
            }
        } else if let Some(parent) = parent {
            self.stack[parent].1 = self.stack[parent].1.min(low);
        }
        r
    }
}

/// A unit's data and statics parts of its reservation.
pub(super) const UNIT_DATA_SIZE: u64 = 768 << 20;

pub(crate) const UNIT_RW_SIZE: u64 = 256 << 20;

/// A unit's code window: all of code's pc-relative reach (x64 rel32: +-2 GB; arm64 adrp: +-4 GB)
/// that the data, statics and symbol values after it leave, so its first byte still reaches the
/// last symbol value. Code is never freed: this is what a session can ever install. Address space
/// only: pages are committed as code lands.
pub(super) const UNIT_CODE_SIZE: u64 = (if cfg!(target_arch = "aarch64") { 4 << 30 } else { 2 << 30 }) - UNIT_DATA_SIZE - UNIT_RW_SIZE - (crate::syms::SYM_CAP * 8) as u64;

// queries.rs:58-108: evaluate the resolved instance through the registered
// compiler provider; the final result is independent of its executable storage.
pub(super) fn const_eval_to_valtree(context: usize, _env: crate::tcx::TypingEnv, def: DefId,
    args: &[relax_types::consts::GenericArg],
) -> relax_types::const_eval::EvalToValTreeResult {
    use relax_types::consts::GenericArg;
    use relax_types::const_eval::{ErrorHandled, evaluation_error};
    let u = unsafe { &*(context as *const Unit) };
    let mut compact = Vec::new();
    for arg in args {
        let ty = match *arg {
            GenericArg::Lifetime(_) => continue,
            GenericArg::Type(t) => t,
            GenericArg::Const(c) => u.tcx.tys.intern(TyKind::Const(c)),
        };
        if u.tcx.tys.flags(ty).contains(crate::types::TypeFlags::HAS_TY_PARAM) { return Err(ErrorHandled::TooGeneric); }
        compact.push(ty);
    }
    let ty = u.tcx.type_of(&u.prog, def).map_err(|_| evaluation_error())?;
    let ty = u.tcx.instantiate_ty(&u.prog, def, args, ty);
    let ty = if u.tcx.tys.flags(ty).intersects(crate::types::TypeFlags::HAS_ALIAS) {
        u.tcx.try_normalize_erasing_regions(&u.prog, crate::tcx::TypingEnv::fully_monomorphized(&u.prog), ty)
            .map_err(|_| ErrorHandled::Reported(relax_types::const_eval::ValTreeCreationError::NonSupportedType(ty)))?
    } else {
        ty
    };
    // lowering ahead (off the owner): a constant the owner evaluated, from the shared table (the
    // take checks it as const_addr_shared's); one nobody evaluated is noted for the owner's
    // const_drain, and the request below ends the lowering (NeedsUnit) until the next round. A
    // warm run evaluates none of them on its own (its code comes from the disk cache): every
    // background build whose body names `[T; N]` with N a constant item bailed for the run (warm
    // race: 200 O2 builds per session dropped on their own front at this request)
    if LOWERING_AHEAD.try_with(|a| a.get()).unwrap_or(false) {
        if let Some(addr) = u.front.consts.get(&(def, compact.clone())) {
            LOWER_AHEAD_IDS.with(|x| x.borrow_mut().consts.push((def, compact.clone(), addr, false)));
            return crate::valtrees::const_to_valtree(u, addr, ty);
        }
        if WANT_CONSTS.try_with(|w| w.get()).unwrap_or(false) {
            want(u, Wanted::Const(def, compact.clone()), u.tcx.collect_epoch.load(Ordering::SeqCst));
        }
    }
    // a unit call: the value, and whether this evaluation (not an earlier one of the same
    // build) deferred -- the flag belongs to the evaluation's own frame
    let (value, deferred, refused) = owner::call(owner::Class::Job, || {
        let prev = DEFERRED_ABORT.with(|a| a.replace(false));
        let refusal = RefusalFrame::enter();
        let stand_ins = relax_types::cycle::stand_ins();
        let value = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            // (the answer is kept for every later asker: a type's reads belong to no build)
            let _unread = Unread::enter();
            let _certs = CertsAside::enter();
            let addr = match unsafe { (&mut *u.self_ptr.0).const_addr(def, compact) } {
                Some(addr) => addr,
                // evaluated across a cycle: its E0391 is the report (no E0080 beside it)
                None if relax_types::cycle::stand_ins() != stand_ins => {
                    return Err(ErrorHandled::Reported(relax_types::const_eval::ValTreeCreationError::CyclicConst));
                }
                None => return Err(evaluation_error()),
            };
            crate::valtrees::const_to_valtree(u, addr, ty)
        }));
        let refused = refusal.refused();
        drop(refusal);
        // served nested and blocked by an earlier request: the request is posted again
        let value = match value {
            Err(p) if p.is::<crate::preempt::OwnerBusy>() || p.is::<crate::preempt::PublishBail>() => std::panic::resume_unwind(p),
            v => v,
        };
        let deferred = DEFERRED_ABORT.with(|a| a.get());
        DEFERRED_ABORT.with(|a| a.set(prev || deferred));
        (value, deferred, refused)
    });
    match value {
        // The initializer needs a module the post-boot loader has not loaded yet: that is no
        // value and no evaluation error of the program. Nothing may cache or report it, so it
        // leaves this query (and every query above it) as a cancellation, and the build that
        // asked fails with DEFERRED_RETRY (build_rir); its outer compile loads and rebuilds.
        Ok(Err(_)) if deferred && BUILD_DEPTH.with(|d| d.get()) > 0 => std::panic::resume_unwind(Box::new(crate::preempt::NeedsLoad)),
        // it read a constant whose body has type errors: those are the report (refuses_tainted)
        Ok(Err(_)) if refused => Err(ErrorHandled::Reported(relax_types::const_eval::ValTreeCreationError::Tainted)),
        Ok(value) => value,
        Err(payload) => {
            if crate::preempt::is_cancelled(&*payload) { std::panic::resume_unwind(payload); }
            Err(evaluation_error())
        }
    }
}

/// A unit's reservation and tables, made from its program before the unit is (Unit::alloc_tables).
pub(crate) struct UnitTables {
    pub(crate) cache_target_only: bool,
    staging_gate: Option<std::sync::Arc<HydrateGate>>,
    no_codegen: bool,
    w32: bool,
    exec_base: u64,
    exec_size: u64,
    data_base: u64,
    data_size: u64,
    rw_base: u64,
    rw_size: u64,
    provided_types: HashMap<DefId, u64>,
    provided_offsets: HashMap<DefId, &'static [u64]>,
    provided_layout_reasons: HashMap<DefId, String>,
    opaque_layouts: HashMap<DefId, (u32, u32)>,
    check_layouts: Vec<(DefId, u32, u32, String, &'static [u64], &'static [u64])>,
    handles: HandleLayouts,
    slots: Box<relax_backend::rir::SlotTable>,
    fns: crate::conc::AppendVec<FnEntry>,
    fn_map: crate::conc::MemoMap<FnKey, u32>,
    syms: crate::syms::Syms,
}

/// Whether the program of core crate `core_crate` is a web build (a unit without a core crate,
/// unit tests' programs, is not).
fn web_target_of(prog: &Program, core_crate: u32) -> bool {
    prog.crates.get(core_crate as usize).is_some_and(|c| c.cfg.set.iter().any(|s| s == "relax_web"))
}

impl Unit {
    pub(crate) fn flush_query_errors(&mut self, finished: bool) {
        if !self.errors.is_empty() { self.query_errors.note_reported_error(); }
        if finished { self.query_errors.flush_delayed(); }
        let (errors, warnings) = self.query_errors.drain_reported();
        for error in errors {
            let message = if error.cause.body_id == crate::program::NO_DEF { error.message }
                else { self.prog.record_error(self.prog.def(error.cause.body_id).file, error.cause.span, "typeck", error.message) };
            self.note_error(message);
        }
        for warning in warnings { eprintln!("warning: {}", warning.message); }
    }

    /// Records a build error (identity state: the message is the program's).
    pub(crate) fn note_error(&mut self, m: String) {
        // (a compile job running the program's initializer lost its code: no error of the program)
        if self.code_ended.load(Ordering::Acquire) {
            return;
        }
        let _k = crate::zone_alloc::kept();
        let m = m.clone();
        self.errors.push(m);
    }

    pub(super) fn new_with(mut prog: Program, tcx: Tcx, core_crate: u32, _once: &'static std::sync::Once) -> Box<Unit> {
        let provided = Unit::prepare_provided(&mut prog, core_crate);
        let tables = Unit::alloc_tables(&prog, core_crate, &provided);
        Unit::assemble(prog, tcx, core_crate, provided, tables, false)
    }

    /// An auxiliary unit of program `prog` (a recorded child, a build's private walk): `new`'s
    /// unit, never the process's program unit. The process-wide front and tier state (LAST_FRONT,
    /// TIER1_ENABLED) stays the program unit's, it captures nothing for a Wasm export, and it does
    /// not tier.
    pub fn new_aux(mut prog: Program, tcx: Tcx, core_crate: u32) -> Box<Unit> {
        let provided = Unit::prepare_provided(&mut prog, core_crate);
        let tables = Unit::alloc_tables(&prog, core_crate, &provided);
        Unit::assemble(prog, tcx, core_crate, provided, tables, true)
    }

    pub fn new_code_only(session: &std::sync::Arc<crate::Session>, routes_allocator: bool) -> Box<Unit> {
        assert!(!session.options.no_codegen, "Unit::new_code_only does not support no_codegen");
        owner::start();
        let prog = Program::new(session);
        let tables = Unit::alloc_tables(&prog, 0, &[]);
        let mut u = Unit::assemble(prog, Tcx::new(), 0, Vec::new(), tables, false);
        u.routes_allocator = routes_allocator;
        u.front.linked_start.store(true, Ordering::Relaxed);
        u.front.alive.store(false, Ordering::Release);
        u.hydrate = crate::zone_alloc::kept_with(|| std::sync::Arc::new(HydrateGate::deferred()));
        u
    }

    fn new_staging(
        prog: Program, tcx: Tcx, core_crate: u32, provided: Vec<(u32, crate::provided::ProvidedCrate)>,
        provided_types: HashMap<DefId, u64>, provided_offsets: HashMap<DefId, &'static [u64]>,
        provided_layout_reasons: HashMap<DefId, String>, opaque_layouts: HashMap<DefId, (u32, u32)>,
        check_layouts: Vec<(DefId, u32, u32, String, &'static [u64], &'static [u64])>, handles: HandleLayouts,
        gate: std::sync::Arc<HydrateGate>, total_slots: usize,
    ) -> Box<Unit> {
        let tables = UnitTables {
            cache_target_only: false, staging_gate: Some(gate), no_codegen: false, w32: prog.ptr_bytes == 4,
            exec_base: 0, exec_size: 0, data_base: 0, data_size: 0, rw_base: 0, rw_size: 0,
            provided_types, provided_offsets, provided_layout_reasons, opaque_layouts, check_layouts, handles,
            // Sparse and full staging both describe the live pool's dispatch ABI.
            slots: Box::new(relax_backend::rir::SlotTable::new(8, 8, POOL_STRIDE, 8)),
            fns: crate::conc::AppendVec::with_capacity(u32::MAX as usize + 1),
            fn_map: crate::conc::MemoMap::new_kept(17), syms: crate::syms::Syms::empty_staging(),
        };
        let u = Self::assemble(prog, tcx, core_crate, provided, tables, false);
        u.fns.extend_par(total_slots, 1, |_| FnEntry::new_unnamed(0, 0));
        u
    }

    fn stage_front(mut prog: Program, tcx: Tcx, core_crate: u32,
        provided: Vec<(u32, crate::provided::ProvidedCrate)>, gate: Arc<HydrateGate>, total_slots: usize,
    ) -> Result<Box<Unit>, String> {
        for &(id, _) in &provided {
            prog.crates.get_mut(id as usize).ok_or("invalid provided crate in hydrated program")?.rustc_laid = true;
        }
        let (types, opaque, checks, handles, reasons) = provided_type_tables(&prog, &provided);
        let types = crate::zone_alloc::kept_clone(&types);
        let reasons = crate::zone_alloc::kept_clone(&reasons);
        let offsets = crate::zone_alloc::kept_with(|| handles.iter()
            .filter(|(d, ..)| prog.def(*d).kind == DefKind::Struct)
            .map(|(d, _, _, offs, _)| (*d, *offs)).collect());
        gate.set_named_slots(total_slots);
        Ok(Self::new_staging(prog, tcx, core_crate, provided, types, offsets, reasons,
            opaque, checks, handles, gate, total_slots))
    }

    pub(crate) fn reserve_pool_parents(&self, count: usize) {
        assert!(self.staging);
        self.fns.extend_par(count, 1, |_| FnEntry::new_unnamed(0, 0));
    }

    // A quit request stops background preparation, but program destructors
    // still need synchronous calls until their Unit actually ends.
    pub(crate) fn pool_turn_stopped(ended: &AtomicBool, class: owner::Class) -> bool {
        ended.load(Ordering::Acquire) || owner::exit_active() || crate::run_threads::ending()
            || class == owner::Class::Background && (QUIT_SEEN.load(Ordering::Acquire) || crate::preempt::is_stopped())
    }

    pub(crate) fn pool_call_stopped(&self) -> bool {
        Self::pool_turn_stopped(&self.code_ended, owner::Class::Program)
    }

    /// Called after releasing a demand flight or joining a binding worker.
    /// A worker's TLS destructor has no recovery point. Park it behind the
    /// exit summary, as for a lazy compile. A surviving process retires this
    /// Unit before reopening the program queue.
    pub(super) fn failed_hydration_target(&self) -> u64 {
        if owner::exit_active() && in_thread_exit() && !owner::is_owner() {
            owner::call(owner::Class::Program, || ());
        }
        if self.code_ended.load(Ordering::Acquire) { return self.glue_end; }
        if self.hydrate_fail_stub == 0 { std::process::abort(); }
        self.hydrate_fail_stub
    }

    pub(crate) fn pool_stopped(&self) -> bool {
        self.pool_call_stopped() || QUIT_SEEN.load(Ordering::Acquire)
    }

    /// A child domain linked from the pool (`domain::start_pooled_in_run`): an auxiliary unit
    /// whose every body comes from its image. It has no front, never compiles, and its slots,
    /// order and tiers are its own, never the program unit's.
    pub(crate) fn pooled_child(&self) -> bool {
        self.aux && self.hydrate.pool_bridge().is_some()
    }

    /// The worker needs only the gate and the restored compiler objects, never a live Unit borrow.
    pub fn stage_pool_front(gate: &Arc<HydrateGate>, prog: Program, tcx: Tcx, core_crate: u32,
        provided: Vec<(u32, crate::provided::ProvidedCrate)>, ids: FrontIds,
    ) -> Result<PoolStage, String> {
        Self::stage_pool(gate, prog, tcx, core_crate, provided, ids, None)
    }

    pub(crate) fn stage_pool_front_sparse(gate: &Arc<HydrateGate>, prog: Program, tcx: Tcx, core_crate: u32,
        provided: Vec<(u32, crate::provided::ProvidedCrate)>, ids: FrontIds, roots: &[u32],
    ) -> Result<PoolStage, String> {
        Self::stage_pool(gate, prog, tcx, core_crate, provided, ids, Some(roots))
    }

    fn stage_pool(gate: &Arc<HydrateGate>, prog: Program, tcx: Tcx, core_crate: u32,
        provided: Vec<(u32, crate::provided::ProvidedCrate)>, ids: FrontIds, roots: Option<&[u32]>,
    ) -> Result<PoolStage, String> {
        let bridge = gate.pool_bridge().ok_or("pool namespace not frozen")?;
        let total = bridge.begin()?;
        let stage = || -> Result<PoolStage, String> {
            bridge.check_front(&ids, &prog.session)?;
            if let Some(error) = gate.failure_message() { return Err(error); }
            gate.set_progress(500, "Restoring pool identities");
            if core_crate as usize >= prog.crates.len() || (roots.is_none() || !ids.launch.routes_allocator)
                && ids.launch.routes_allocator != provided.iter().any(|(_, p)| p.runs_in_program()) {
                return Err("invalid restored core or allocator route".into());
            }
            // The sparse stage holds only the decoded rows, never a second
            // copy of the running slot array.
            let prefix = if roots.is_some() { 0 } else { total };
            let mut unit = Self::stage_front(prog, tcx, core_crate, provided, gate.clone(), prefix)?;
            let resolved = match roots {
                Some(roots) => {
                    let mut index = crate::cache::pool_bind::SparseBindings::new(ids, bridge.boot.launch.source);
                    let resolved = crate::zone_alloc::with_transient_job("CodeDB sparse bind", unit.session.runtime.burst_arena, || {
                        bridge.decode_sparse(&mut unit, &mut index, roots)
                    })?;
                    unit.sparse_bindings = Some(index);
                    resolved
                }
                None => bridge.decode(&mut unit, &ids)?,
            };
            if let Some(error) = gate.failure_message() { return Err(error); }
            Ok(PoolStage { unit, resolved, total: prefix, runtime: None })
        };
        stage().inspect_err(|e| gate.mark_failed(e.clone()))
    }

    /// Commit on the program owner. The host supplies only the infallible publication
    /// of an already prepared registry. It must not wait or re-enter the gate.
    ///
    /// # Safety
    /// The host pins the running unit through this call and serializes source mutations
    /// with the launch fence. No unguarded compiler references may span this operation.
    pub unsafe fn attach_pool_front(up: *mut Unit, stage: PoolStage,
        publish_registry: impl FnOnce(&Unit),
    ) -> Result<(), String> {
        Self::attach_pool_front_with_cache(up, stage, None, publish_registry)
    }

    /// Like [`attach_pool_front`], also installing `cache` inside `gate.finish`
    /// before woken compilers or `publish_registry` observe the bound unit.
    ///
    /// # Safety
    /// Same invariants as [`attach_pool_front`].
    pub unsafe fn attach_pool_front_with_cache(up: *mut Unit, mut stage: PoolStage,
        mut cache: Option<crate::cache::Cache>,
        publish_registry: impl FnOnce(&Unit),
    ) -> Result<(), String> {
        let gate = stage.unit.hydrate.clone();
        let bridge = gate.pool_bridge().ok_or("missing pool bridge")?;
        pool_demand::end_restore_link(bridge);
        // SAFETY: the host pins the unit. A launch without slabs has nothing to adopt.
        unsafe { slab_load::adopt(up) }.inspect_err(|e| gate.mark_failed(e.clone()))?;
        owner::call(owner::Class::Program, || {
            let _front = front_write();
            // SAFETY: the owner holds exclusive front access and the host pins the unit.
            let u = unsafe { &mut *up };
            if !Arc::ptr_eq(&gate, &u.hydrate) || u.front.alive.load(Ordering::Acquire)
                || !u.front.ptrs.points_to(&u.prog, &u.tcx) || u.prog.ptr_bytes != stage.unit.prog.ptr_bytes
                || u.cache.is_some() || !u.fn_map.snapshot().is_empty()
            { return Err("pool attach to wrong or already bound unit".to_string()); }
            let storage = &bridge.boot.storage;
            let plan = u.preflight_pool(storage, &stage.resolved)?;
            if u.session.options.live {
                pool_demand::restore_image_vtables(u, bridge).map_err(|e| format!("pool vtable bindings: {e:?}"))?;
            }
            let current = bridge.boot.current.try_read().map_err(|_| "source edit during pool attach")?;
            gate.finish(|| {
                if *current != bridge.boot.launch.source || u.pool_stopped() {
                    return Err("pool source changed or app exited, restart required".into());
                }
                bridge.close(u)?;
                u.install_staging(&mut stage.unit, stage.total)?;
                if let Some(runtime) = stage.runtime.take() {
                    gate.runtime.set(runtime).unwrap_or_else(|_| unreachable!());
                }
                u.bind_pool(bridge, &mut stage.resolved, plan);
                u.restore_pool_bodies(bridge, bridge.bodies());
                if let Some(cache) = cache.take() { u.set_cache(cache); }
                publish_registry(u);
                set_shared_front(u);
                Ok(())
            })?;
            drop(current);
            std::sync::atomic::fence(Ordering::SeqCst);
            if first_present_seen() { queue::wake(); }
            startup_wake();
            Ok(())
        }).inspect_err(|e| gate.mark_failed(e.clone()))
    }

    fn install_staging(&mut self, staged: &mut Unit, total_slots: usize) -> Result<(), String> {
        use std::mem::swap;
        if let Some(id) = (0..total_slots).find(|&i| !matches!(*self.fns[i].key(), FnKey::Glue(GLUE_UNNAMED, _))) {
            return Err(format!("snapshot slot {id} already has an identity"));
        }
        if self.front.slot_keys.0.get().is_some() { return Err("code-only front already has slot keys".into()); }
        let keys = Arc::get_mut(&mut staged.front).ok_or("shared staging front")?.slot_keys.0.take();
        // The owner holds front_write. No fallible operation may follow publication of
        // the first extra slot. Its thunk must exist before either directory exposes it.
        let bound = staged.fns.iter().filter(|f| !matches!(*f.key(), FnKey::Glue(GLUE_UNNAMED, _))).count();
        self.push_staging_extra_slots(staged, total_slots);
        if let Some(keys) = keys { self.front.slot_keys.0.set(keys).unwrap_or_else(|_| unreachable!()); }
        swap(&mut self.prog, &mut staged.prog);
        swap(&mut self.sparse_bindings, &mut staged.sparse_bindings);
        swap(&mut self.tcx, &mut staged.tcx);
        swap(&mut self.query_errors, &mut staged.query_errors);
        self.bind_const_eval_provider();
        self.core_crate = staged.core_crate;
        self.web_target = staged.web_target;
        swap(&mut self.provided, &mut staged.provided);
        swap(&mut self.provided_types, &mut staged.provided_types);
        swap(&mut self.provided_offsets, &mut staged.provided_offsets);
        swap(&mut self.provided_layout_reasons, &mut staged.provided_layout_reasons);
        self.provided_shared.take();
        self.provided_static_index.take();
        self.provided_drops.take();
        staged.provided_drops.take();
        self.provided_std_same.take();
        swap(&mut self.lay, &mut staged.lay);
        swap(&mut self.fn_map, &mut staged.fn_map);
        swap(&mut self.drop_plans, &mut staged.drop_plans);
        swap(&mut self.unwind_drop_cache, &mut staged.unwind_drop_cache);
        swap(&mut self.closure_owners, &mut staged.closure_owners);
        swap(&mut self.core_path_cache, &mut staged.core_path_cache);
        swap(&mut self.reload_slots, &mut staged.reload_slots);
        for (i, src) in staged.fns.iter_mut().take(total_slots).enumerate() {
            // Fault reporting reads the published name lock-free, even while hydration runs.
            // Borrow only the identity fields. Code, counters and the name stay in place.
            let dst = self.fns.element_ptr(i);
            unsafe {
                // (two unnamed slots swap nothing: neither gets compiler state)
                if (*dst).meta.is_some() || src.meta.is_some() {
                    swap(&mut (*dst).meta_mut().key, &mut src.meta_mut().key);
                }
                (*dst).file = src.file;
            }
        }
        if relax_codegen::exec_census::active() || crate::why::enabled() {
            for (i, f) in self.fns.iter().enumerate() { self.note_slot_identity(i as u32, f.key()); }
        }
        jit_obs().inc_slots_bound(bound as u64);
        Ok(())
    }

    fn push_staging_extra_slots(&self, staged: &mut Unit, total_slots: usize) {
        let mut create = self.fn_create.lock().unwrap_or_else(|e| e.into_inner());
        if staged.fns.len() > total_slots {
            self.fns.reserve(staged.fns.len(), |_, _| {});
            self.ensure_slots(total_slots as u32, staged.fns.len() - total_slots);
        }
        for i in total_slots..staged.fns.len() {
            let mut entry = std::mem::replace(&mut staged.fns[i], FnEntry::new_unnamed(0, 0));
            (entry.code, entry.code_len) = self.make_lazy_slot(i as u32, &mut create);
            // (a wrapper's name holds that of the slot it wraps, which only this unit may have)
            if matches!(*entry.key(), FnKey::Sandbox(_) | FnKey::Plain(_) | FnKey::Ctfe(_)) { entry.name = Some(self.slot_name(entry.key())); }
            self.fns.push(entry);
        }
    }

    #[cfg(test)]
    pub(crate) fn demand_test_preflight_files(&mut self, files: &[(u32, u32)]) -> Result<(), String> {
        let gate = self.hydrate.clone();
        let mut ids = Resolved::default();
        ids.files.extend(files.iter().copied());
        self.preflight_pool(&gate.pool_bridge().unwrap().boot.storage, &ids).map(|_| ())
    }

    pub(super) fn preflight_pool(&mut self, storage: &Storage, ids: &Resolved) -> Result<PoolPlan, String> {
        use crate::syms::SymKind;
        use relax_backend::rir::Sym;
        let _keep = crate::zone_alloc::kept();
        let count = ids.statics.len() + ids.tls.len();
        if self.syms.len() + count > crate::syms::SYM_CAP || !self.hydrate.is_ready() && (!self.statics.is_empty() || !self.tls_places.is_empty()
            || self.syms.kinds_from(0).any(|(_, k)| matches!(k, SymKind::Static(_)) || matches!(k, SymKind::ThreadLocal(d) if *d != crate::program::NO_DEF)))
        { return Err("pool storage already bound or symbol table full".into()); }
        let mut plan = PoolPlan::default();
        plan.rebound.try_reserve(count).map_err(|e| e.to_string())?;
        let mut spans = Vec::with_capacity(ids.statics.len());
        let blocks = self.syms.rw_blocks.lock().unwrap_or_else(|e| e.into_inner());
        for &(i, d) in &ids.statics {
            let s = &storage.statics[i];
            let Some(SymKind::Rw(block)) = self.syms.kind_ref(s.unbound) else { return Err("invalid pool static symbol".into()) };
            let end = s.address.checked_add(s.size).ok_or("pool static extent overflow")?;
            if !blocks.get(*block as usize).is_some_and(|b| b.0 == s.size)
                || !self.in_rw(s.address, s.size) || s.address <= self.syms.dom0() || self.syms.addr(Sym::new(s.unbound)) != s.address
                || self.front.consts.get(&(d, vec![])).is_some() || self.syms.static_span_at(s.address).is_some()
                || plan.rebound.insert(s.unbound, 0).is_some()
            { return Err("conflicting pool static".into()); }
            if s.size != 0 { spans.push((s.address, end)); }
        }
        drop(blocks);
        spans.sort_unstable();
        if spans.windows(2).any(|p| p[0].1 > p[1].0) { return Err("overlapping pool statics".into()); }
        for &(key, d) in &ids.tls {
            let t = &storage.tls[&key];
            if !matches!(self.syms.kind_ref(t.unbound), Some(SymKind::ThreadLocal(crate::program::NO_DEF)))
                || self.syms.value(Sym::new(t.unbound)) != t.value || self.front.tls.get(&d).is_some()
                || plan.rebound.insert(t.unbound, 0).is_some()
            { return Err("conflicting pool TLS place".into()); }
        }
        let mut foreign = self.syms.foreign_defs.lock().unwrap_or_else(|e| e.into_inner());
        for &(sym, d) in &ids.foreign {
            if foreign.by_symbol.get(&sym).is_some_and(|&old| old != d)
                || foreign.by_declaration.get(&d).is_some_and(|&old| old != sym)
            { return Err("conflicting pool foreign symbol".into()); }
        }
        foreign.by_symbol.try_reserve(ids.foreign.len()).map_err(|e| e.to_string())?;
        foreign.by_declaration.try_reserve(ids.foreign.len()).map_err(|e| e.to_string())?;
        drop(foreign);
        if !ids.files.is_empty() {
            let ix = self.site_ix.lock().unwrap_or_else(|e| e.into_inner());
            let sites = self.sites.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(index) = self.hydrate.pool_bridge().and_then(|b| b.sparse_storage.get()) {
                // Pending file tokens lie above every Program file. A move
                // can collide with an unchanged site or another move, but
                // never needs to take a destination another move vacates.
                let mut destinations = crate::fxhash::HashSet::default();
                let mut moves = Vec::new();
                for (&token, &file) in &ids.files {
                    let Some(rows) = index.sites.get(&token) else { continue };
                    #[cfg(test)]
                    index.visited_sites.fetch_add(rows.len(), Ordering::Relaxed);
                    for &i in rows {
                        let s = &sites[i];
                        // A rebuilt source directory can include files this
                        // Unit already resolved under an earlier revision.
                        if s.file != token { continue; }
                        let Some(locations) = ix.get(&s.msg) else { return Err("missing pool site".into()) };
                        if locations.get(&(token, s.pos)).copied() != Some(i as u64)
                            || locations.contains_key(&(file, s.pos)) || !destinations.insert((&s.msg, file, s.pos))
                        { return Err("conflicting pool site".into()); }
                        moves.push((i, file));
                    }
                }
                plan.site_moves = Some(moves);
            } else {
                for (i, s) in sites.iter().enumerate() {
                    let file = ids.files.get(&s.file).copied().unwrap_or(s.file);
                    if ix.get(&s.msg).and_then(|m| m.get(&(s.file, s.pos))).copied() != Some(i as u64)
                        || plan.sites.entry(s.msg.clone()).or_default().insert((file, s.pos), i as u64).is_some()
                    { return Err("conflicting pool site".into()); }
                }
            }
        }
        self.statics.try_reserve(ids.statics.len()).map_err(|e| e.to_string())?;
        self.rt_static_initials.try_reserve(ids.statics.len()).map_err(|e| e.to_string())?;
        self.tls_places.try_reserve(ids.tls.len()).map_err(|e| e.to_string())?;
        Ok(plan)
    }

    pub(super) fn bind_pool(&mut self, bridge: &Bridge, ids: &mut Resolved, mut plan: PoolPlan) {
        use crate::syms::SymKind;
        let _keep = crate::zone_alloc::kept();
        let storage = &bridge.boot.storage;
        if self.sparse_bindings.is_some() && !self.hydrate.is_ready() {
            bridge.index_sparse_storage(self, &ids.files);
        }
        for &(i, d) in &ids.statics {
            let s = &storage.statics[i];
            let sym = self.syms.intern(SymKind::Static(d), s.address);
            self.syms.bind_snapshot_static(s.unbound, sym.id);
            plan.rebound.insert(s.unbound, sym.id);
            self.statics.insert(d, s.address);
            self.front.consts.insert((d, Vec::new()), s.address);
            self.syms.insert_static_span(s.address, d, s.size);
            if let Some(initial) = s.initial { self.rt_static_initials.insert(d, initial); }
        }
        for &(key, d) in &ids.tls {
            let t = &storage.tls[&key];
            let sym = self.syms.intern(SymKind::ThreadLocal(d), t.value);
            plan.rebound.insert(t.unbound, sym.id);
            let place = TlsPlace { sym, fixed: t.fixed, init: t.init };
            self.tls_places.insert(d, place);
            self.front.tls.insert(d, place);
        }
        if !ids.foreign.is_empty() {
            let mut imports = self.syms.foreign_defs.lock().unwrap_or_else(|e| e.into_inner());
            for &(sym, d) in &ids.foreign { imports.bind(sym, d); }
        }
        if !plan.rebound.is_empty() {
            self.syms.bind_snapshot_data_refs(&storage.ro_addrs, &plan.rebound, bridge.sparse_storage.get().map(|index| &index.data));
            bridge.set_rebound(plan.rebound);
        }
        self.shape_pool.alias_deps.extend(ids.alias_deps.drain());
        self.pool_frames.extend(ids.frames.drain());
        self.bind_pool_rows(&mut ids.rows);
        if !ids.files.is_empty() {
            let mut ix = self.site_ix.lock().unwrap_or_else(|e| e.into_inner());
            let mut sites = self.sites.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(moves) = plan.site_moves {
                for (i, file) in moves {
                    let s = &mut sites[i];
                    let locations = ix.get_mut(&s.msg).unwrap();
                    locations.remove(&(s.file, s.pos));
                    locations.insert((file, s.pos), i as u64);
                    s.file = file;
                }
            } else {
                for s in sites.iter_mut() {
                    if let Some(&file) = ids.files.get(&s.file) { s.file = file; }
                }
                *ix = plan.sites;
            }
        }
    }

    /// Arm restored bodies once the start settled (first present, or a quiet
    /// start without one), with or without the front. Only a body below its
    /// last tier gets a stub. Later links arm themselves. Recheck each address
    /// on the owner because a tier install may have raced this walk.
    ///
    /// # Safety
    /// The caller pins the running Unit throughout this off-owner pass.
    pub unsafe fn arm_restored_pool_counters(up: *mut Unit) {
        debug_assert!(!owner::is_owner());
        let Some(bridge) = owner::call(owner::Class::Background, || {
            // SAFETY: the owner reads the pinned Unit only for this turn.
            let u = unsafe { &*up };
            if u.tier1.is_none() { return None; }
            u.hydrate.count_restored();
            u.hydrate.pool_bridge().cloned()
        }) else { return };
        // SAFETY: the pinned Unit's session is immutable. Final bodies take no owner turn.
        let mut bodies = bridge.bodies().filter(|(_, hit)| unsafe { &*up }.pool_counts(hit.object.verdict()))
            .map(|(id, hit)| (id, hit.code));
        let mut batch = Vec::with_capacity(32);
        loop {
            batch.clear();
            batch.extend(bodies.by_ref().take(32));
            if batch.is_empty() { break; }
            let stopped = owner::call(owner::Class::Background, || {
                // SAFETY: only the owner mutates the pinned Unit and tier records.
                let u = unsafe { &mut *up };
                if u.pool_stopped() { return true; }
                u.arm_pool_counters(batch.iter().copied());
                false
            });
            if stopped { break; }
        }
    }

    pub(super) fn restore_pool_bodies<'a>(&mut self, bridge: &Bridge,
        bodies: impl Iterator<Item = (u32, &'a crate::cache::pool_bind::Installed)> + Clone) {
        use relax_pool_wire::TierRank;
        for (id, hit) in bodies.clone() {
            let f = &self.fns[id as usize];
            let verdict = hit.object.verdict();
            match verdict.rank {
                TierRank::InternalBase => f.set_base_code(true, Ordering::Relaxed),
                TierRank::O1 | TierRank::O2 => {}
                TierRank::O3Baseline | TierRank::O3Full => note_linked(f),
                TierRank::O3Pgo => f.set_o3(true, Ordering::Relaxed),
            }
        }
        for (id, hit) in bodies {
            let obj = &hit.object;
            let links = &obj.links;
            let refs = (!obj.slab_only).then(|| self.pool_refs(bridge, obj));
            {
                let mut code = self.code.write().unwrap_or_else(|e| e.into_inner());
                // (without what its code names, a slab's body has no reference record: real-time code
                // takes one as whole)
                match refs {
                    Some(refs) => code.attach_snapshot_deps(hit.code, refs, Some(&links.inlined)),
                    None => code.note_inlined(hit.code, &links.inlined),
                }
                // (an alias in a slab runs a copy of its own)
                for &alias in self.aliased_by.get(&id).into_iter().flatten() {
                    let at = self.fns[alias as usize].code;
                    if at != self.slots.stub(alias) && at != hit.code { code.note_inlined(at, &links.inlined); }
                }
            }
            self.attach_snapshot_inlines(id, &links.inlined, &links.kept);
            if !self.aux && !links.body_calls.is_empty() { crate::harness::reach::note(id, links.body_calls.iter().copied()); }
            self.restore_linked_summary_deps(id, &links.nounwind, &links.nocapture, &links.summary_files);
            self.note_vtable_makers(&links.makes, id);
        }
    }

    /// What the code of `object` names, by the Unit's symbols.
    pub(super) fn pool_refs(&self, bridge: &Bridge, object: &crate::cache::pool_bind::Object) -> RefList {
        let mut refs = RefList::default();
        refs.slots.extend_from_slice(&object.references);
        for &slot in &object.links.taken { refs.slot(slot, true); }
        for &old in &object.links.symbols { refs.sym_ref(bridge.bound_symbol(old).unwrap_or(old), &self.syms); }
        refs
    }

    fn bind_pool_rows(&self, rows: &mut Vec<(u32, FnKey)>) {
        // Detached parents come after the prepared namespace. Twins inherit
        // their base's file even if the base follows them in runtime order.
        let first = self.fns.len();
        for (id, key) in rows.iter().filter(|(id, _)| *id as usize >= first) {
            let name = self.slot_name(key);
            let mut create = self.fn_create.lock().unwrap_or_else(|e| e.into_inner());
            assert_eq!(self.fn_create_locked(key.clone(), name, &mut create), *id);
            jit_obs().inc_slots_bound(1);
        }
        rows.sort_by_key(|(_, key)| matches!(key, FnKey::Plain(_) | FnKey::Sandbox(_) | FnKey::Ctfe(_)));
        for (id, key) in rows.drain(..) {
            if (id as usize) < first { self.bind_pool_key(id, key); }
        }
    }

    fn bind_pool_key(&self, id: u32, key: FnKey) -> u32 {
        let _slots = crate::zone_alloc::slots();
        let file = self.key_file(&key);
        let _create = self.fn_create.lock().unwrap_or_else(|e| e.into_inner());
        let _leaf = crate::owner::Leaf::enter();
        if self.front.slot_keys.get(&id).is_some() { return id; }
        let map_key = crate::zone_alloc::kept_clone(&key);
        let f = self.fns.element_ptr(id as usize);
        // SAFETY: fn_create serializes first naming. Publish the directory
        // and reverse index only after the two identity fields are in place.
        // The name, dispatch word, and installed body remain live.
        unsafe {
            (*f).meta_mut().key = key.clone();
            (*f).file = file;
        }
        self.note_slot_identity(id, &key);
        self.front.slot_keys.insert(id, key);
        if let Some(index) = self.reload_slots.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            index.insert(&map_key, id);
        }
        let hash = crate::conc::MemoMap::<FnKey, u32>::hash_key(&map_key);
        self.fn_map.insert_if_absent_hashed(hash, map_key, id);
        jit_obs().inc_slots_bound(1);
        id
    }

    /// Static and TLS records may name the same definition. Claim the two
    /// together before computing an initializer or reserving any new place.
    fn bind_pool_static_if_known(&mut self, d: DefId) -> Result<Option<u64>, String> {
        let gate = self.hydrate.clone();
        let Some(bridge) = gate.pool_bridge() else { return Ok(None) };
        let Some(path) = self.pool_path(d) else { return Ok(None) };
        let mut ids = Resolved::default();
        bridge.storage_for(self, d, path.bytes(), &mut ids)?;
        if !ids.statics.is_empty() || !ids.tls.is_empty() {
            let plan = self.preflight_pool(&bridge.boot.storage, &ids)?;
            self.bind_pool(bridge, &mut ids, plan);
        }
        Ok(self.statics.get(&d).copied())
    }

    fn bind_pool_tls_if_known(&mut self, d: DefId) -> Result<Option<TlsPlace>, String> {
        self.bind_pool_static_if_known(d)?;
        Ok(self.tls_places.get(&d).copied())
    }

    pub(crate) fn bind_pool_foreign_if_known(&self, d: DefId) -> Option<relax_backend::rir::Sym> {
        let bridge = self.hydrate.pool_bridge()?;
        // A full front has already resolved all declarations and does not
        // keep the sparse path resolver. Preserve each alias on later calls.
        if let Some(&sym) = self.syms.foreign_defs.lock().unwrap_or_else(|e| e.into_inner()).by_declaration.get(&d) {
            return Some(relax_backend::rir::Sym::new(sym));
        }
        let path = self.pool_path(d)?;
        let sym = bridge.foreign_symbol(path.bytes())?;
        let _keep = crate::zone_alloc::kept();
        self.syms.foreign_defs.lock().unwrap_or_else(|e| e.into_inner()).bind(sym, d);
        Some(relax_backend::rir::Sym::new(sym))
    }

    /// `new`'s first step, the one that writes the program: binds the provided crates (their
    /// types keep rustc's layout in a live session too: `rustc_laid`, before anything is laid
    /// out). What follows (`alloc_tables`, and a boot's cache open beside it: run.rs) only reads it.
    pub fn prepare_provided(prog: &mut Program, _core_crate: u32) -> Vec<(u32, crate::provided::ProvidedCrate)> {
        crate::borrowck::lazy::set_panic_sink(crate::hot_failure::checker_panic);
        owner::start();
        let sess = prog.session.clone();
        // Restored files bypass load_file; seed their diagnostic identities too.
        if sess.runtime.profile {
            for file in 0..prog.file_paths.len() { prog.exec_profile_file(file as u32); }
        }
        // identity state below (the provided crates' shims, the slot table, the unit itself) is
        // built in the kept heap; the compile state (prog, tcx, layouts, front) stays as built
        let provided = crate::zone_alloc::kept_with(|| crate::provided::take_for(prog));
        // before anything is laid out: their types keep rustc's layout in a live session too
        for (k, _) in &provided {
            prog.crates[*k as usize].rustc_laid = true;
        }
        provided
    }

    /// `new`'s second step, read-only on the program: the unit's reservation and its tables (the
    /// provided crates' type tables, the slot table, the fn table and map, the symbols). A boot
    /// runs it beside its cache open (run.rs), which reads the same program.
    pub(crate) fn alloc_tables(prog: &Program, core_crate: u32, provided: &[(u32, crate::provided::ProvidedCrate)]) -> UnitTables {
        let sess = prog.session.clone();
        let options = &sess.options;
        // a unit without a core crate (unit tests' programs) is not a web build
        if web_target_of(prog, core_crate) {
            crate::web::activate().expect("reserve web linear memory");
        }
        let _mem = crate::memstat::tag(crate::memstat::Tag::Unit);
        // One reservation, so code reaches everything of the unit pc-relatively (x64 rel32:
        // +-2 GB; arm64 adrp: +-4 GB): [code (glue, fns)][data][statics][symbol values]. Only
        // host / C symbols are outside it. The function slots (thunks, stubs, table words,
        // tier records) are in segments of their own, reserved as ids reach them: code calls
        // through full 64-bit addresses.
        // no-codegen mode: nothing below maps executable memory or writes code (os::mem refuses)
        let no_codegen = options.no_codegen;
        if no_codegen {
            if !cfg!(all(target_arch = "aarch64", target_vendor = "apple")) {
                panic!("relax run: RELAX_NO_CODEGEN is supported on arm64 Apple targets only");
            }
            os::mem::set_no_codegen();
        }
        // at exit: no executable memory that no image backs (anything that generated code);
        // RELAX_EXEC_CHECK=1 runs the same check in JIT mode (where it must find the JIT)
        // (the first unit to set it registers the exit check: once per process)
        if no_codegen || std::env::var_os("RELAX_EXEC_CHECK").is_some() {
            let first = !EXEC_CHECK.swap(true, Ordering::AcqRel);
            #[cfg(target_vendor = "apple")]
            {
                extern "C" fn at_exit_check() {
                    exec_check();
                }
                if first { makepad_core_util::process_end::at_exit(at_exit_check); }
            }
            #[cfg(not(target_vendor = "apple"))]
            let _ = first;
        }
        // the wasm32 web target's program: the unit lives in the linear memory's window (web32.rs)
        let w32 = prog.ptr_bytes == 4;
        let exec_size: u64 = if w32 { crate::web32::UNIT_CODE } else { UNIT_CODE_SIZE };
        let data_size: u64 = if w32 { crate::web32::UNIT_DATA } else { UNIT_DATA_SIZE };
        let rw_size: u64 = UNIT_RW_SIZE;
        let syms_size = (crate::syms::SYM_CAP * 8) as u64;
        let exec_base = if w32 {
            crate::web32::reserve_unit(exec_size as usize, (data_size + rw_size + syms_size) as usize)
        } else {
            os::mem::reserve(exec_size as usize, (data_size + rw_size + syms_size) as usize)
        };
        let data_base = exec_base + exec_size;
        let rw_base = data_base + data_size;
        let syms_base = rw_base + rw_size;
        // the symbol values are written outside the bump allocators (no-op where the OS overcommits)
        os::mem::commit(syms_base, syms_size as usize);
        let (provided_types, opaque_layouts, check_layouts, handles, layout_reasons) = provided_type_tables(prog, provided);
        let provided_types = crate::zone_alloc::kept_clone(&provided_types);
        let provided_layout_reasons = crate::zone_alloc::kept_clone(&layout_reasons);
        let provided_offsets = crate::zone_alloc::kept_with(|| handles.iter().filter(|(d, ..)| prog.def(*d).kind == DefKind::Struct).map(|(d, _, _, offs, _)| (*d, *offs)).collect::<HashMap<DefId, &'static [u64]>>());
        let slots = crate::zone_alloc::kept_with(|| {
            if no_codegen {
                Box::new(relax_backend::rir::SlotTable::new(NC_STRIDE as u64, NC_STRIDE as u64, 8, TIER_REC as u64))
            } else {
                Box::new(relax_backend::rir::SlotTable::new(THUNK_SIZE as u64, STUB_SIZE as u64, if crate::harness::live::enabled() { 16 } else { 8 }, TIER_REC as u64))
            }
        });
        // no-codegen: segment 0 is a window of the precompiled thunk and stub pools and the
        // static table (no further segments), taken at the unit's first slot (ensure_slots)
        #[cfg(all(target_arch = "aarch64", target_vendor = "apple"))]
        if no_codegen {
            let g = static_glue::glue();
            relax_codegen::interp::set_static_thunks(g.thunks, NC_STRIDE as u64, static_glue::SLOTS as u64, g.table);
            relax_codegen::interp::set_tls_fn(static_glue::tls_block_c);
        }
        let fns = crate::conc::AppendVec::new_slots(u32::MAX as usize + 1);
        let fn_map = crate::conc::MemoMap::new_kept(17);
        // the made cells, which the program's code sets (lower.rs note_made): a wasm32 program
        // addresses them through 32-bit offsets, so they are in its window (as its domain static
        // blocks and block counters are); a host page above 4 GB read as its low 32 bits was
        // another place of the window, unmapped (a segfault at the first trait object made) or
        // the program's own memory
        let syms = crate::syms::Syms::new(syms_base, rw_base, if w32 { crate::web32::alloc(crate::syms::SYM_CAP) } else { alloc_rw(crate::syms::SYM_CAP) });
        UnitTables {
            cache_target_only: false, staging_gate: None, no_codegen, w32, exec_base, exec_size, data_base, data_size, rw_base, rw_size,
            provided_types, provided_offsets, provided_layout_reasons, opaque_layouts, check_layouts, handles,
            slots, fns, fn_map, syms,
        }
    }

    /// `new`'s last step: the unit of program `prog` (bound by `prepare_provided`) and the tables
    /// `alloc_tables` made of it. `aux`: an auxiliary unit (new_aux).
    pub(crate) fn assemble(prog: Program, tcx: Tcx, core_crate: u32, provided: Vec<(u32, crate::provided::ProvidedCrate)>, tables: UnitTables, aux: bool) -> Box<Unit> {
        #[cfg(all(test, feature = "verify"))]
        relax_backend::verify_sem::strict();
        let query_errors = tcx.dcx.clone();
        let sess = prog.session.clone();
        let options = &sess.options;
        // (activated by alloc_tables)
        let web_target = web_target_of(&prog, core_crate);
        let _mem = crate::memstat::tag(crate::memstat::Tag::Unit);
        let UnitTables {
            cache_target_only, staging_gate, no_codegen, w32, exec_base, exec_size, data_base, data_size, rw_base, rw_size,
            provided_types, provided_offsets, provided_layout_reasons, opaque_layouts, check_layouts, handles,
            slots, fns, fn_map, syms,
        } = tables;
        let misc = exec_base;
        let slots_ptr = relax_backend::rir::SlotsPtr(&*slots);
        let staging = staging_gate.is_some();
        let unit = Unit {
            staging,
            domain_load: crate::zone_alloc::kept_with(Default::default),
            instruments: Default::default(),
            hydrate: staging_gate.unwrap_or_else(|| crate::zone_alloc::kept_with(|| std::sync::Arc::new(HydrateGate::ready()))),
            thunk_receivers: Default::default(),
            sparse_bindings: None,
            hydrate_fail_stub: 0,
            session: crate::zone_alloc::kept_with(|| prog.session.clone()),
            prog,
            tcx,
            provided_shared: std::sync::OnceLock::new(),
            routes_allocator: provided.iter().any(|(_, p)| p.runs_in_program()),
            provided,
            provided_static_index: std::sync::OnceLock::new(),
            provided_drops: std::sync::OnceLock::new(),
            provided_types,
            provided_offsets,
            provided_layout_reasons,
            provided_std_same: std::sync::OnceLock::new(),
            lay: { let mut l = crate::layout::Layouts::new(); l.opaque = opaque_layouts; l },
            fns,
            reload_slots: Default::default(),
            reload_rir: None,
            built_digests: Default::default(),
            reload_errors: Default::default(),
            reload_specs: Default::default(),
            flights: Default::default(),
            flight_names: Default::default(),
            fn_map,
            drop_plans: Default::default(),
            aliased_by: Default::default(),
            param_summaries: crate::conc::MemoMap::with_bits(10),
            shape_pool: Default::default(),
            fn_create: Default::default(),
            consts: Default::default(),
            const_readers: Default::default(),
            body_deps: Default::default(),
            fact_deps: Default::default(),
            ip_summaries: IpSummaryTable::new(),
            statics: Default::default(),
            rt_static_initials: Default::default(),
            const_certs: Default::default(),
            const_cert_keys: Default::default(),
            tls_places: Default::default(),
            static_tls_layout: Default::default(),
            sections: Default::default(),
            defer_section_inits: false,
            pending_section_inits: Vec::new(),
            pending_preplaced_statics: Vec::new(),
            sites: crate::zone_alloc::kept_with(Default::default),
            site_ix: Default::default(),
            panic_hook: std::sync::atomic::AtomicUsize::new(0),
            unwind_seen: std::sync::atomic::AtomicBool::new(false),
            payload_end: std::sync::atomic::AtomicUsize::new(0),
            std_default_hook: std::sync::atomic::AtomicUsize::new(0),
            rs: RtSyms { tls_base: relax_backend::rir::Sym::new(0), coverage_disabled: relax_backend::rir::Sym::new(0), fmt_str: relax_backend::rir::Sym::new(0), fmt_int: relax_backend::rir::Sym::new(0), fmt_float: relax_backend::rir::Sym::new(0), fmt_print: relax_backend::rir::Sym::new(0), panic_site: relax_backend::rir::Sym::new(0), panic_bounds: relax_backend::rir::Sym::new(0), str_eq: relax_backend::rir::Sym::new(0), fmod: relax_backend::rir::Sym::new(0), fmodf: relax_backend::rir::Sym::new(0), panic_impl: relax_backend::rir::Sym::new(0), thread_run: relax_backend::rir::Sym::new(0), catch_panic: relax_backend::rir::Sym::new(0), args: relax_backend::rir::Sym::new(0), memcpy: relax_backend::rir::Sym::new(0), memmove: relax_backend::rir::Sym::new(0), memset: relax_backend::rir::Sym::new(0), fmt_push: relax_backend::rir::Sym::new(0), fmt_pop: relax_backend::rir::Sym::new(0), resume: relax_backend::rir::Sym::new(0), land: relax_backend::rir::Sym::new(0), panicking: relax_backend::rir::Sym::new(0), rethrow: relax_backend::rir::Sym::new(0), ic_record: relax_backend::rir::Sym::new(0) },
            syms,
            cache: None,
            pending_cache_records: Default::default(),
            pending_cache_base: 0,
            pool_calls: AtomicU64::new(0),
            pool_writer: Default::default(),
            start_order: Vec::new(),
            observed_startup_len: 0,
            pool_order_len: 0,
            primary_reached: Vec::new(),
            rt: Rt { fmt_str: 0, fmt_int: 0, fmt_float: 0, fmt_print: 0, panic_site: 0, panic_bounds: 0, str_eq: 0, fmod: 0, fmodf: 0, panic_impl: 0, thread_run: 0, catch_panic: 0, args: 0, memcpy: 0, memmove: 0, memset: 0, fmt_push: 0, fmt_pop: 0, resume: 0, land: 0, panicking: 0, rethrow: 0 },
            bodies: Default::default(),
            old_bodies: Default::default(),
            preserve_log: Default::default(),
            coro_rir: Default::default(),
            coro_busy: Default::default(),
            coro_waiting: Default::default(),
            pool_frames: Default::default(),
            spec_cached: Default::default(),
            unwind_drop_cache: Default::default(),
            rt_note_names: crate::conc::MemoMap::new_kept(16),
            rt_unnoted: Default::default(),
            vtables: crate::conc::MemoMap::new_kept(16),
            vtable_makers: Default::default(),
            locations: Default::default(),
            const_failed: std::collections::HashSet::new(),
            interp_ahead: std::collections::HashMap::new(),
            core_path_cache: crate::conc::MemoMap::with_bits(8),
            unpin_cache: Default::default(),
            query_errors,
            errors: Vec::new(),
            core_crate,
            web_target,
            aot_target: false,
            cache_target_only,
            aot_root_crate: None,
            aot_builtins_crate: None,
            aot_panic_handler: None,
            aot_alloc_error_handler: None,
            aot_foreign_addrs: Default::default(),
            exec_base,
            exec_size,
            slots,
            lazy_entry: 0,
            enter: 0,
            leave: 0,
            glue_end: 0,
            code_ended: crate::zone_alloc::kept_with(|| std::sync::Arc::new(AtomicBool::new(false))),
            #[cfg(windows)]
            end_event: if staging { 0 } else { unsafe { os::win32::CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) } },
            code_next: AtomicU64::new(misc),
            code_end: if staging { 0 } else { exec_base + exec_size - os::mem::CODE_TAIL },
            sealed_next: AtomicU64::new(0),
            sealed_end: 0,
            sealed_upper: Default::default(),
            window_use: [const { AtomicU64::new(0) }; WIN_KINDS],
            first_code: AtomicU64::new(0),
            lean: AtomicBool::new(false),
            lean_refused: AtomicU64::new(0),
            lean_report: std::sync::OnceLock::new(),
            veneers: Default::default(),
            entry_thunks: Default::default(),
            code_groups: Default::default(),
            hot_code: Default::default(),
            data_next: AtomicU64::new(data_base),
            lit_data: Default::default(),
            data_end: data_base + data_size,
            ro_base: data_base,
            // the first bytes stay unused: no domain symbol has the offset 0 (0 marks a static that failed)
            rw_next: AtomicU64::new(rw_base + 64),
            rw_end: rw_base + rw_size,
            opt: relax_codegen::opt::OptCfg::from_options(options),
            env: x64::Env { slots: slots_ptr, tls_key: 0, tls_slow: 0, resume: 0, opt_regs: false, syms: 0, sym_class: 0, near: true },
            stats: Stats::default(),
            patch_log: Vec::new(),
            patch_gen: 0,
            file_gen: Default::default(),
            forwards: Default::default(),
            kept_old: Default::default(),
            kept_at: Default::default(),
            layout_groups: Vec::new(),
            closure_owners: Default::default(),
            // slot 0 of the block: the thread's domain static block (domain.rs)
            tls_next: TLS_FIRST_FREE,
            tls_layout: None,
            sandbox: Default::default(),
            missing_stubs: Default::default(),
            global_asm: std::sync::OnceLock::new(),
            tier1: if staging || aux { None } else {
                let t = Tier1Cfg::from_options(options);
                TIER1_ENABLED.store(t.is_some(), Ordering::Relaxed);
                t
            },
            retired: false,
            keep_compile_state: false,
            aux,
            unentered: false,
            global_allocator_cache: std::sync::Mutex::new(None),
            nc_window: std::sync::OnceLock::new(),
            code: crate::zone_alloc::kept_with(Default::default),
            linked_copies: Vec::new(),
            ident_lineages: Default::default(),
            ident_def_index: None,
            linked_kept: Vec::new(),
            has_copies: Vec::new(),
            copy_index: CopyIndex::default(),
            defer_link_edges: false,
            patched_slots: 0,
            kept_users: HashMap::new(),
            retiers: HashMap::new(),
            devirt_unverified: HashMap::new(),
            front: std::sync::Arc::new(FrontShared::new(&sess)),
            wasm_export_id: if staging || aux { 0 } else { crate::wasm_export::new_unit() },
            ctfe_fn_bodies: Default::default(),
            self_ptr: UnitPtr(std::ptr::null_mut()),
        };
        let mut u = crate::zone_alloc::kept_with(|| Box::new(unit));
        if u.staging {
            // A supplied Tcx can come from another unit. No executable provider or runtime
            // pointers are available until the front is installed at the live address.
            u.tcx.const_eval_provider = None;
            u.check_provided_layouts(check_layouts, &handles);
            u.initialize_type_context();
            return u;
        }
        #[cfg(unix)]
        crate::zone_alloc::kept_with(|| fork_locks::register(&u));
        if no_codegen {
            #[cfg(all(target_arch = "aarch64", target_vendor = "apple"))]
            {
                let g = static_glue::glue();
                u.lazy_entry = g.lazy_entry;
                u.enter = g.enter;
                u.leave = g.leave;
                ENDED_LEAVE.store(g.leave, Ordering::Release);
            }
        } else {
            // the unit's stubs name it: a slot compiles or links in this unit, whichever unit
            // the calling thread entered (a host callback or a thread-local destructor of a
            // child domain runs on a thread no call_jit_in of the child marked)
            let this = &*u as *const Unit as u64;
            let lazy = x64::lazy_entry(rt_compile as *const () as usize as u64, Some(this));
            u.lazy_entry = u.emit_glue(&lazy, "relax::lazy_entry", x64::LAZY_ENTRY_FRAME);
            let (el, leave_off) = x64::enter_leave();
            u.enter = u.emit_glue(&el, "relax::enter_leave", x64::ENTER_FRAME);
            u.leave = u.enter + leave_off as u64;
            keep_leave(&el, leave_off);
            // the entry glue has its pages to itself: they outlive the run's code (`end_code`)
            let page = os::mem::page_size();
            u.glue_end = (u.code_next.load(Ordering::Relaxed) + page - 1) & !(page - 1);
            u.code_next.store(u.glue_end, Ordering::Relaxed);
            u.reserve_sealed_band();
        }
        let ps = panic_tramp(rt_panic_site as *const () as usize as u64);
        let pb = panic_tramp(rt_panic_bounds as *const () as usize as u64);
        let pi = panic_tramp(rt_panic_impl as *const () as usize as u64);
        u.rt = Rt {
            fmt_str: rt_fmt_str as *const () as usize as u64,
            fmt_int: rt_fmt_int as *const () as usize as u64,
            fmt_float: rt_fmt_float as *const () as usize as u64,
            fmt_print: rt_fmt_print as *const () as usize as u64,
            panic_site: 0,
            panic_bounds: 0,
            str_eq: rt_str_eq as *const () as usize as u64,
            fmod: rt_fmod as *const () as usize as u64,
            fmodf: rt_fmodf as *const () as usize as u64,
            panic_impl: 0,
            thread_run: rt_thread_run as *const () as usize as u64,
            catch_panic: rt_catch_panic as *const () as usize as u64,
            args: rt_args as *const () as usize as u64,
            memcpy: os::mem::mem_fns().0,
            memmove: os::mem::mem_fns().1,
            memset: os::mem::mem_fns().2,
            fmt_push: rt_fmt_push as *const () as usize as u64,
            fmt_pop: rt_fmt_pop as *const () as usize as u64,
            resume: 0,
            land: 0,
            panicking: rt_panicking as *const () as usize as u64,
            rethrow: rt_rethrow as *const () as usize as u64,
        };
        if no_codegen {
            #[cfg(all(target_arch = "aarch64", target_vendor = "apple"))]
            {
                let g = static_glue::glue();
                u.rt.panic_site = g.panic_site;
                u.rt.panic_bounds = g.panic_bounds;
                u.rt.panic_impl = g.panic_impl;
                u.rt.resume = g.resume;
                u.rt.land = g.land;
            }
            let _ = (ps, pb, pi);
        } else {
            u.rt.panic_site = u.emit_code(&ps, "relax::panic_site");
            let failure = panic_tramp(rt_hydrate_failed as *const () as usize as u64);
            u.hydrate_fail_stub = u.emit_code(&failure, "relax::hydrate_failed");
            u.rt.panic_bounds = u.emit_code(&pb, "relax::panic_bounds");
            u.rt.panic_impl = u.emit_code(&pi, "relax::panic_impl");
            let rs = panic_tramp(rt_resume_unwind as *const () as usize as u64);
            u.rt.resume = u.emit_code(&rs, "relax::resume");
            let ld = x64::land();
            u.rt.land = u.emit_code(&ld, "relax::land");
        }
        if w32 {
            // the wasm32 program's runtime entries take and return offsets (web32.rs)
            u.rt.fmt_str = crate::web32::w32_fmt_str as *const () as usize as u64;
            u.rt.str_eq = crate::web32::w32_str_eq as *const () as usize as u64;
            u.rt.thread_run = crate::web32::w32_thread_run as *const () as usize as u64;
            u.rt.catch_panic = crate::web32::w32_catch_panic as *const () as usize as u64;
            u.rt.args = crate::web32::w32_args as *const () as usize as u64;
            u.rt.memcpy = crate::web32::w32_memcpy as *const () as usize as u64;
            u.rt.memmove = crate::web32::w32_memmove as *const () as usize as u64;
            u.rt.memset = crate::web32::w32_memset as *const () as usize as u64;
            u.rt.fmt_pop = crate::web32::w32_fmt_pop as *const () as usize as u64;
            u.rt.panic_impl = u.emit_code(&panic_tramp(crate::web32::w32_panic_impl as *const () as usize as u64), "relax::panic_impl");
        }
        u.env.resume = u.rt.resume;
        #[cfg(not(target_arch = "aarch64"))]
        if os::fault::NEEDS_HANG_TRAMP {
            HANG_TRAMP.store(u.emit_code(&x64::hang_tramp(rt_hang as *const () as usize as u64), "relax::hang_tramp"), Ordering::Relaxed);
        }
        u.env.syms = u.syms.vals;
        u.env.sym_class = u.syms.classes;
        u.rs = RtSyms {
            fmt_str: u.syms.intern(crate::syms::SymKind::Rt("fmt_str"), u.rt.fmt_str),
            fmt_int: u.syms.intern(crate::syms::SymKind::Rt("fmt_int"), u.rt.fmt_int),
            fmt_float: u.syms.intern(crate::syms::SymKind::Rt("fmt_float"), u.rt.fmt_float),
            fmt_print: u.syms.intern(crate::syms::SymKind::Rt("fmt_print"), u.rt.fmt_print),
            panic_site: u.syms.intern(crate::syms::SymKind::Rt("panic_site"), u.rt.panic_site),
            panic_bounds: u.syms.intern(crate::syms::SymKind::Rt("panic_bounds"), u.rt.panic_bounds),
            str_eq: u.syms.intern(crate::syms::SymKind::Rt("str_eq"), u.rt.str_eq),
            fmod: u.syms.intern(crate::syms::SymKind::Rt("fmod"), u.rt.fmod),
            fmodf: u.syms.intern(crate::syms::SymKind::Rt("fmodf"), u.rt.fmodf),
            panic_impl: u.syms.intern(crate::syms::SymKind::Rt("panic_impl"), u.rt.panic_impl),
            tls_base: u.syms.intern(crate::syms::SymKind::Rt("tls_base"), 0),
            coverage_disabled: u.syms.intern(crate::syms::SymKind::Rt("coverage_disabled"), TLS_COVERAGE_DISABLED as u64),
            thread_run: u.syms.intern(crate::syms::SymKind::Rt("thread_run"), u.rt.thread_run),
            catch_panic: u.syms.intern(crate::syms::SymKind::Rt("catch_panic"), u.rt.catch_panic),
            args: u.syms.intern(crate::syms::SymKind::Rt("args"), u.rt.args),
            memcpy: u.syms.intern(crate::syms::SymKind::Rt("memcpy"), u.rt.memcpy),
            memmove: u.syms.intern(crate::syms::SymKind::Rt("memmove"), u.rt.memmove),
            memset: u.syms.intern(crate::syms::SymKind::Rt("memset"), u.rt.memset),
            fmt_push: u.syms.intern(crate::syms::SymKind::Rt("fmt_push"), u.rt.fmt_push),
            fmt_pop: u.syms.intern(crate::syms::SymKind::Rt("fmt_pop"), u.rt.fmt_pop),
            resume: u.syms.intern(crate::syms::SymKind::Rt("resume"), u.rt.resume),
            land: u.syms.intern(crate::syms::SymKind::Rt("land"), u.rt.land),
            panicking: u.syms.intern(crate::syms::SymKind::Rt("panicking"), u.rt.panicking),
            rethrow: u.syms.intern(crate::syms::SymKind::Rt("rethrow"), u.rt.rethrow),
            ic_record: u.syms.intern(crate::syms::SymKind::Rt("ic_record"), relax_ic_record as *const () as usize as u64),
        };
        relax_codegen::opt::set_mem_fns(u.rs.memcpy, u.rs.memmove);
        relax_codegen::loops::set_memset(u.rs.memset);
        if w32 {
            // the shadow stacks' thread-local words, one place for every unit of the run (the
            // runtime reads them there: web32.rs), and the code transform (relax_codegen::web32)
            let off = crate::web32::ss_off_or(|| u.tls_alloc(16, 8));
            let ss = u.syms.intern(crate::syms::SymKind::Rt("w32_ss"), off as u64);
            let grow = u.syms.intern(crate::syms::SymKind::Rt("w32_stack"), crate::web32::rt_w32_stack as *const () as usize as u64);
            relax_codegen::web32::configure(relax_codegen::web32::Cfg { syms: u.syms.vals, base: crate::web32::BASE, ss, grow });
        }
        // runtime symbols lowering interns on first use: a cached entry may name them before any
        // function of this run was lowered (the cache links them by name)
        let _ = u.syms.intern(crate::syms::SymKind::Rt("divrem128"), crate::lower::divrem128_addr());
        let _ = u.syms.intern(crate::syms::SymKind::Rt("cannot_unwind"), crate::lower::cannot_unwind_addr());
        let _ = u.syms.intern(crate::syms::SymKind::Rt("made_late"), crate::lower::made_late_addr());
        for (name, addr) in ["wide_f32", "wide_f64"].into_iter().zip(crate::lower::wide_float_addrs()) {
            let _ = u.syms.intern(crate::syms::SymKind::Rt(name), addr);
        }
        let _ = u.syms.intern(crate::syms::SymKind::Rt("null"), 0);
        u.init_tls();
        // RELAX_PERTURB: shift what code must not depend on (syms.rs reloc_sig)
        let n = crate::syms::perturb(options);
        if n > 0 {
            let _ = u.data(&vec![0x5a; (n * 72) as usize], 8, crate::syms::DataKind::Bytes);
            let _ = u.rw_data(n * 40, 8);
            for i in 0..n {
                let _ = u.site(0, i as u32, "perturb");
                let _ = u.syms.intern(crate::syms::SymKind::Foreign(format!("perturb{}", i)), 0);
                let _ = u.fn_id(FnKey::Closure(u32::MAX, i as u32, u32::MAX));
            }
        }
        // a call of a panic entry inlined into an invoked call's body unwinds into its pad
        relax_codegen::opt::set_unwind_hosts(vec![u.rs.panic_site, u.rs.panic_bounds, u.rs.panic_impl]);
        u.check_provided_layouts(check_layouts, &handles);
        u.self_ptr = UnitPtr(&mut *u as *mut Unit);
        #[cfg(target_os = "android")]
        u.slots.set_callable_hook(c_callable_hook, u.self_ptr.0 as usize);
        u.initialize_type_context();
        set_shared_front(&mut u);
        install_ice_hook();
        ensure_altstack();
        os::fault::install();
        u
    }

    fn check_provided_layouts(
        &mut self, check_layouts: Vec<(DefId, u32, u32, String, &'static [u64], &'static [u64])>,
        handles: &HandleLayouts,
    ) {
        // layouts normalize projections in field types (`struct P(<P as Flags>::Internal)`)
        // provided crates' trusted types: Relax's layout must be rustc's, else the type is used
        // through the crate's fns only (opaque) and the mismatch is reported
        if !check_layouts.is_empty() {
            let probe = crate::layout::Layouts::new();
            let mut demoted = Vec::new();
            for (d, size, align, path, offs, enum_layout) in check_layouts {
                let t = self.tcx.tys.intern(TyKind::Adt(d, crate::types::List::EMPTY, crate::types::RegionArgsId::EMPTY));
                let l = probe.of(&crate::layout::LayoutCx::new(&self.prog), &self.tcx, t);
                if let Some(reason) = crate::provided::layout_mismatch(&self.prog, &self.tcx, d, l, size, align, offs, enum_layout) {
                    eprintln!("relax: provided type {}: rustc lays it out in {} bytes (align {}, field offsets {:?}), Relax in {} (align {}, {:?}): opaque, used through the crate's fns only", path, size, align, offs, l.size, l.align, l.fields);
                    demoted.push((d, size, align));
                    crate::zone_alloc::kept_with(|| self.provided_layout_reasons.insert(d, crate::zone_alloc::kept_clone(&reason)));
                }
            }
            for (d, size, align) in demoted {
                self.lay.opaque.insert(d, (size, align));
                self.provided_drops.take();
                crate::zone_alloc::kept_with(|| self.provided_types.insert(d, 0));
            }
        }
        self.rustc_laid_handles(handles);
    }

    fn initialize_type_context(&mut self) {
        if !self.staging { self.bind_const_eval_provider(); }
        self.prog.body_memos.store(true, Ordering::Relaxed);
        self.tcx.publish_collected();
    }

    fn bind_const_eval_provider(&mut self) {
        self.tcx.const_eval_provider = Some(relax_types::const_eval::ConstEvalProvider {
            context: self.self_ptr.0 as usize, evaluate: const_eval_to_valtree,
        });
    }

    /// The types of the provided crates `ks` whose values cross the boundary (provided::crossing_types).
    pub(super) fn crossing_of(&self, ks: &[u32]) -> std::collections::HashSet<TyId> {
        let pt = &self.provided_types;
        let provided = &self.provided;
        let opaque = &self.lay.opaque;
        // A bound fn has a shim under its key, and a key ends in the fn's own name. Only the
        // fns of those names are keyed, and only the ones a shim names get their signature
        // worked out (it drags in lifetime resolution): the provided crates have thousands of
        // fns the shims do not name, and this ran on the first lowering of a provided type.
        let names: std::collections::HashSet<&str> = provided.iter().filter(|(pk, _)| ks.contains(pk)).flat_map(|(_, pc)| pc.shims.keys()).filter_map(|k| k.rsplit("::").next()).collect();
        crate::provided::crossing_types(&self.prog, &self.tcx, ks, &|d| {
            let def = self.prog.def(d);
            if !names.contains(self.prog.syms.str(def.name)) {
                return false;
            }
            let key = crate::provided::key(&self.prog, &self.tcx, d);
            provided.iter().any(|(pk, pc)| *pk == def.krate && pc.shims.contains_key(key.as_str()))
                && crate::provided::unbound_reason(&self.prog, &self.tcx, def.krate, d, &|a| pt.contains_key(&a)).is_none()
        }, &|d| opaque.contains_key(&d))
    }

    /// The handle structs and primitive-repr enums among `handles` whose rustc layout is Relax's own
    /// (provided::same_layout_handles) get it: no longer opaque, JIT-compiled code builds them and
    /// reads their fields (`provided_rustc_layout`); rustc's drop and trait ops stay theirs.
    pub(super) fn rustc_laid_handles(&mut self, handles: &HandleLayouts) {
        let (same, rejected) = {
            let (opaque, types) = (&self.lay.opaque, &self.provided_types);
            crate::provided::same_layout_handles_with_reasons(&self.prog, &self.tcx, handles, &|d| opaque.contains_key(&d), &|d| types.contains_key(&d) && !opaque.contains_key(&d))
        };
        crate::zone_alloc::kept_with(|| self.provided_layout_reasons.extend(crate::zone_alloc::kept_clone(&rejected)));
        for d in same {
            self.lay.opaque.remove(&d);
        }
    }

    /// A provided crate's handle laid out as rustc lays it out (rustc_laid_handles): its values
    /// are the same bytes on both sides.
    pub(crate) fn provided_rustc_layout(&self, d: DefId) -> bool {
        self.provided_types.contains_key(&d) && !self.lay.opaque.contains_key(&d)
    }

    /// Field `fi` (of type `ft`) of a provided crate's opaque handle struct `d`, as JIT-compiled
    /// code may reach it (lower.rs project): rustc's offset of the field (the handle's entry),
    /// when the field is the same bytes on both sides (provided::handle_field_same: plain data,
    /// pointers to the crate's values, a String or Vec of such data when the two stds lay them
    /// out alike) or is itself a provided handle (a place: what JIT code does with it goes
    /// through the crate's fns, or through this rule again). None: the field's bytes are rustc's
    /// alone (its std's HashMap, ..): only the crate's fns read it. (A handle is opaque as a
    /// whole when any field differs; compute_program's driver sets two bool fields of
    /// ScriptVmBase, whose HashMap fields keep it opaque; makepad-script-test reads
    /// ScriptTokenizer's `tokens`.)
    pub(crate) fn provided_handle_field(&self, d: DefId, fi: u32, ft: TyId) -> Option<u32> {
        let off = *self.provided_offsets.get(&d)?.get(fi as usize)?;
        let krate = self.prog.def(d).krate;
        let handle = matches!(self.tcx.tys.kind(ft), TyKind::Adt(fd, a, _) if a.is_empty() && self.provided_types.contains_key(fd));
        if handle || crate::provided::trusted(&self.prog, &self.tcx, krate, ft, 0) {
            return Some(off as u32);
        }
        let std_same = *self.provided_std_same.get_or_init(|| crate::provided::std_same(&self.prog, &self.tcx));
        crate::provided::handle_field_same(&self.prog, &self.tcx, krate, ft, std_same, &|x| self.provided_rustc_layout(x), &|x| self.lay.opaque.contains_key(&x)).then_some(off as u32)
    }

    /// Does a value of type `t` cross the provided-crate boundary? Worked out for every provided
    /// crate on the first call: boot needs it for nothing (a misuse of a provided type asks).
    pub(crate) fn provided_shared_contains(&self, t: TyId) -> bool {
        self.provided_shared.get_or_init(|| {
            let ks: Vec<u32> = self.provided.iter().map(|(k, _)| *k).collect();
            if ks.is_empty() { return Default::default(); }
            let shared = self.crossing_of(&ks);
            crate::zone_alloc::kept_clone(&shared)
        }).contains(&t)
    }
}

impl Unit {
    /// Reserves `size` bytes of every thread's thread-local block (zeroed per thread on
    /// first use), bytes no other unit's variable has (TLS_NEXT); returns the offset for
    /// `Inst::TlsAddr`.
    pub fn tls_alloc(&mut self, size: u32, align: u32) -> u32 {
        let at = self.tls_layout.as_ref().map_or_else(|| tls_block_alloc(size, align), |l| l.alloc(size, align));
        self.tls_next = self.tls_next.max(at + size);
        at
    }

    /// A `#[thread_local]` static's per-thread storage (Reference items/static-items: each thread
    /// has its own copy, initialised to the static's value, never dropped). Its initializer runs
    /// as any static's does: the result is the image every thread starts from. It goes in the
    /// executable's static TLS (os::tls::static_tls: a fixed offset from the thread pointer,
    /// `Inst::TlsStatic`, as rustc's local-exec model) where the platform has one and it fits,
    /// otherwise in the thread-local block (`Inst::TlsAddr`); both start as zeros on every
    /// thread, so a non-zero image is copied in on the thread's first access behind a flag
    /// byte. None: the initializer failed (reported as its own error).
    pub fn thread_local_place(&mut self, d: DefId) -> Option<TlsPlace> {
        if let Some(p) = self.tls_places.get(&d).copied() {
            // (a front state the settle rebuild made new has none of the places made before it:
            // published here, as const_addr and static_addr publish theirs again, or a lowering
            // ahead that reads this static needed the unit for the rest of the run)
            if self.front.tls.get(&d) != Some(p) {
                crate::zone_alloc::kept_with(|| self.front.tls.insert(d, p));
            }
            if let Some(r) = building_slot(self) { note_static_value(self, d, r); }
            return Some(p);
        }
        if self.hydrate.pool_bridge().is_some() {
            match self.bind_pool_tls_if_known(d) {
                Ok(Some(p)) => return Some(p),
                Ok(None) => {}
                Err(e) => { self.static_error(d, e); return None; }
            }
        }
        let image = self.static_addr(d);
        if image == 0 {
            return None;
        }
        let t = self.tcx.const_ty(&self.prog, d)?;
        let l = self.layout_of(t);
        let (size, align) = (l.size.max(1) as u32, l.align.max(1) as u32);
        #[cfg(feature = "cross-backends")]
        let zero = if self.web_target && self.aot_root_crate.is_some() {
            let sym = self.syms.intern(crate::syms::SymKind::Static(d), image);
            crate::wasm_export::static_aot::canonicalize_static(self, sym.id, t)?
        } else {
            unsafe { std::slice::from_raw_parts(image as *const u8, size as usize) }.iter().all(|b| *b == 0)
        };
        #[cfg(not(feature = "cross-backends"))]
        let zero = unsafe { std::slice::from_raw_parts(image as *const u8, size as usize) }.iter().all(|b| *b == 0);
        // a non-zero image: the flag byte right after the value
        let bytes = if zero { size } else { size + 1 };
        let init = (!zero).then_some(size);
        let options = &self.prog.session.options;
        use relax_session::options::CheckTarget;
        let (value, fixed) = if self.cache_target_only && options.check_target == CheckTarget::Host {
            // Independently compiled crates can together exceed a process's
            // fixed TLS reserve. Use symbolic block offsets for desktop images
            // so their storage can be combined in any order at launch.
            (0, false)
        } else if self.cache_target_only && matches!(options.check_target, CheckTarget::LinuxArm64 | CheckTarget::LinuxX64) {
            let fixed = !relax_backend::stats::opt_off(options, "-statictls")
                && self.static_tls_layout.reserve(bytes, align);
            (0, fixed)
        } else {
            // A live recording is also replayed in definition order. A
            // linked image already owns its places, so put any additions
            // in the block without competing with its fixed reservation.
            let mut layout = self.static_tls_layout;
            let fixed = self.static_tls_ok() && self.hydrate.pool_bridge().is_none_or(|b| b.boot.storage.tls.is_empty())
                && layout.reserve(bytes, align);
            match fixed.then(|| os::tls::static_tls_alloc(bytes, align)).flatten() {
                Some(off) => {
                    self.static_tls_layout = layout;
                    (off as u32 as u64, true)
                }
                None => (self.tls_alloc(bytes, align) as u64, false),
            }
        };
        let place = TlsPlace { sym: self.syms.intern(crate::syms::SymKind::ThreadLocal(d), value), fixed, init };
        // RELAX_TLS_TRACE=1: where each `#[thread_local]` static went
        if tls_trace() {
            eprintln!("thread_local {}: {} bytes align {}, {} at {:#x}{}", self.prog.def_path(d), size, align, if place.fixed { "static TLS" } else { "block" }, value, if zero { "" } else { ", copied on first access" });
        }
        crate::zone_alloc::kept_with(|| {
            self.tls_places.insert(d, place);
            // (FrontShared::tls: lowering ahead reads the place there)
            self.front.tls.insert(d, place);
        });
        Some(place)
    }

    /// thread_local_place from shared lowering (a unit call: placing allocates TLS). Lowering
    /// ahead reads a placed static from FrontShared::tls (checked at the take, as a constant);
    /// one nobody placed yet in this run ends the lowering, and a background build's own front
    /// notes it for the owner (const_drain), as an unevaluated constant.
    pub fn thread_local_place_shared(&self, d: DefId) -> Option<TlsPlace> {
        if LOWERING_AHEAD.try_with(|a| a.get()).unwrap_or(false) {
            if let Some(p) = self.front.tls.get(&d) {
                LOWER_AHEAD_IDS.with(|x| x.borrow_mut().tls.push((d, p)));
                return Some(p);
            }
            if ahead_trace() {
                eprintln!("ahead-lower: thread_local {} not placed yet", self.prog.def_path(d));
            }
            if WANT_CONSTS.try_with(|w| w.get()).unwrap_or(false) {
                let epoch = self.tcx.collect_epoch.load(Ordering::SeqCst);
                want(self, Wanted::Tls(d), epoch);
            }
        }
        owner::call(owner::Class::Job, || unsafe { (&mut *self.self_ptr.0).thread_local_place(d) })
    }

    /// Code of this unit may address the executable's static TLS (`Inst::TlsStatic`): native
    /// code generation on a host that has it (RELAX_OPT=-statictls: never).
    pub(super) fn static_tls_ok(&self) -> bool {
        !self.prog.session.options.no_codegen && !crate::web32::on() && os::tls::static_tls_base().is_some() && !relax_backend::stats::opt_off(&self.prog.session.options, "-statictls")
    }

    /// Thread-local blocks: one OS key per process holds each thread's block; compiled code
    /// reads it through the OS's fast path (os::tls::jit_offset), else calls tls_slow.
    pub(super) fn init_tls(&mut self) {
        // no-codegen: no inline TLS fast path and no tls_slow glue; the interpreter asks
        // tls_block (static_glue::tls_block_c)
        if self.prog.session.options.no_codegen {
            self.env.tls_key = 0;
            self.env.tls_slow = 0;
            return;
        }
        let key = tls_key();
        os::tls::static_tls_init(&|b| self.emit_code(b, "relax::static_tls"));
        // A native callback's thunk receiver reads its block even during TSD
        // validation. Exercise the real key, runtime copy and block lifecycle.
        #[cfg(target_vendor = "apple")]
        let probe = (tls_block_if_any() == 0).then(tls_block);
        let off = os::tls::jit_offset(key, &|b| self.emit_code(b, "relax::tls_offset"));
        #[cfg(target_vendor = "apple")]
        if let Some(b) = probe.filter(|&b| tls_block_if_any() == b) { tls_dtor(b as *mut u8); }
        self.env.tls_key = off;
        self.env.tls_slow = self.emit_glue(&x64::tls_slow(rt_tls_block as *const () as usize as u64, off), "relax::tls_slow", x64::TLS_SLOW_FRAME);
    }

    pub(crate) fn attach_snapshot_inlines(&mut self, id:u32, inlined:&[u32], kept:&[u32]) {
        let _slots = crate::zone_alloc::slots();
        if self.fns[id as usize].is_o3(Ordering::Relaxed) {
            unsafe { cached_tier1_with_copy(self,id,inlined,kept,true,note_inlined_copy_fast); }
        } else {
            if matches!(*self.fns[id as usize].key(), FnKey::Plain(_))
                && self.cache.as_ref().is_some_and(|c| c.is_standin_o3(id))
            {
                self.restore_twin_inputs(id, inlined);
            }
            for &c in inlined { if c!=id { note_inlined_copy_fast(self,c,id); } }
        }
    }

    pub(crate) fn snapshot_static_initial(&self, def: DefId) -> Option<u64> {
        self.rt_static_initials.get(&def).copied()
    }

    pub(crate) fn site_syms_raw(&self, file: u32, path: &str, pos: u32, line: u32, col: u32, msg: &str) -> relax_backend::rir::Sym {
        let id = self.site_index_raw(file, path, pos, line, col, msg);
        self.syms.intern(crate::syms::SymKind::Site(id as u32),id)
    }

    fn site_index_raw(&self, file: u32, path: &str, pos: u32, line: u32, col: u32, msg: &str) -> u64 {
        let _keep = crate::zone_alloc::kept();
        let mut ix = self.site_ix.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(&id) = ix.get(msg).and_then(|sites| sites.get(&(file, pos))) { return id; }
        *ix.entry(msg.into()).or_default().entry((file,pos)).or_insert_with(|| {
            let mut sites = self.sites.lock().unwrap_or_else(|e| e.into_inner());
            let id = sites.len() as u64;
            sites.push(Site { file, pos, msg:msg.into(), static_msg:Default::default(), file_bytes_with_nul:site_file(path), line, col });
            id
        })
    }

    pub(crate) fn snapshot_missing_foreign(&self, name: &str) -> relax_backend::rir::Sym {
        let msg = format!("foreign function `{name}` is not available on this host");
        // The stub embeds the site number, so it needs no separate site symbol.
        let site = self.site_index_raw(u32::MAX, "<foreign>", 0, 0, 0, &msg);
        let addr = self.emit_code(&x64::jump_with_arg0(site, self.rt.panic_site), "relax::missing_foreign_fn");
        self.missing_stubs.lock().unwrap_or_else(|e| e.into_inner()).insert(name.to_string(),addr);
        self.syms.intern(crate::syms::SymKind::Missing(name.into()),addr)
    }

    pub fn site(&self, file: u32, pos: u32, msg: &str) -> u64 {
        let mut ix = self.site_ix.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(&i) = ix.get(msg).and_then(|sites| sites.get(&(file, pos))) {
            return i;
        }
        // identity state (panic sites are read by the program): the strings are the program's
        let _k = crate::zone_alloc::kept();
        let (path, line, col) = match (self.prog.file_paths.get(file as usize), self.prog.files.get(file as usize)) {
            (Some(path), Some(src)) => {
                #[cfg(test)]
                crate::cache::front_read(crate::cache::FrontRead::Location);
                let (line, col) = src.location(pos);
                (path.as_str(), line as u32, col as u32)
            }
            _ => ("<unknown>", 0, 0),
        };
        let file_bytes_with_nul = site_file(path);
        let mut s = self.sites.lock().unwrap_or_else(|e| e.into_inner());
        s.push(Site { file, pos, msg: msg.to_string(), static_msg: std::sync::OnceLock::new(), file_bytes_with_nul, line, col });
        let i = s.len() as u64 - 1;
        ix.entry(msg.to_owned()).or_default().insert((file, pos), i);
        i
    }

    /// `site_sym` of many panic sites (file, pos, msg) at once (a startup image's): their lines
    /// and columns on the image workers, the new sites added under one hold of the site locks,
    /// then their symbols. The same sites, in the same order, as `site_sym` of each in turn.
    pub(crate) fn site_syms_batch(&self, items: &[(u32, u32, &str)]) -> Vec<relax_backend::rir::Sym> {
        let n = items.len();
        let mut lines = vec![(0u32, 0u32); n];
        {
            struct Files<'f>(&'f crate::program::Program);
            unsafe impl Sync for Files<'_> {}
            let files = Files(&self.prog);
            let files = &files;
            let locate = move |from: usize, out: &mut [(u32, u32)]| {
                let files = files;
                for (j, o) in out.iter_mut().enumerate() {
                    let (file, pos, _) = items[from + j];
                    if let Some(src) = files.0.files.get(file as usize) {
                        #[cfg(test)]
                        crate::cache::front_read(crate::cache::FrontRead::Location);
                        let (line, col) = src.location(pos);
                        *o = (line as u32, col as u32);
                    }
                }
            };
            let workers = if n >= 256 { crate::cache::image_workers() } else { 1 };
            if workers <= 1 {
                locate(0, &mut lines);
            } else {
                let per = n.div_ceil(workers);
                std::thread::scope(|scope| {
                    for (c, part) in lines.chunks_mut(per).enumerate() {
                        let locate = &locate;
                        scope.spawn(move || locate(c * per, part));
                    }
                });
            }
        }
        self.intern_site_syms(items.iter().zip(lines).map(|(&(f, pos, msg), (line, col))| (f, pos, msg, line, col)))
    }

    pub(crate) fn site_syms_known(&mut self, known: &[(u32, u32, &str, u32, u32)]) -> Vec<relax_backend::rir::Sym> {
        self.intern_site_syms(known.iter().copied())
    }

    fn intern_site_syms<'a>(&self, sites: impl ExactSizeIterator<Item = (u32, u32, &'a str, u32, u32)>) -> Vec<relax_backend::rir::Sym> {
        let mut ids = Vec::with_capacity(sites.len());
        {
            let mut ix = self.site_ix.lock().unwrap_or_else(|e| e.into_inner());
            // identity state (panic sites are read by the program): the strings are the program's
            let _k = crate::zone_alloc::kept();
            let mut s = self.sites.lock().unwrap_or_else(|e| e.into_inner());
            let mut paths: crate::fxhash::HashMap<u32, &'static [u8]> = Default::default();
            for (file, pos, msg, line, col) in sites {
                if let Some(&i) = ix.get(msg).and_then(|sites| sites.get(&(file, pos))) {
                    ids.push(i);
                    continue;
                }
                let (path, (line, col)) = match (self.prog.file_paths.get(file as usize), self.prog.files.get(file as usize)) {
                    (Some(path), Some(_)) => (path.as_str(), (line, col)),
                    _ => ("<unknown>", (0, 0)),
                };
                let file_bytes_with_nul = *paths.entry(file).or_insert_with(|| site_file(path));
                s.push(Site { file, pos, msg: msg.to_string(), static_msg: std::sync::OnceLock::new(), file_bytes_with_nul, line, col });
                let i = s.len() as u64 - 1;
                ix.entry(msg.to_owned()).or_default().insert((file, pos), i);
                ids.push(i);
            }
        }
        ids.into_iter().map(|i| self.syms.intern(crate::syms::SymKind::Site(i as u32), i)).collect()
    }

    /// Whether the monomorphic type `t` is Copy (rustc's Copy rules: primitives, shared
    /// references, raw and fn pointers, tuples / arrays of Copy, ADTs with a Copy impl; a
    /// closure only without captures here -- false is the safe answer for `is_copy` users).
    pub fn is_copy(&self, t: TyId) -> bool {
        if let TyKind::Shape(id) = self.tcx.tys.kind(t) {
            return self.tcx.tys.shape_flags(*id) & crate::types::shape::SHAPE_IS_COPY != 0;
        }
        let Some(td) = self.tcx.lang_items.get(LangItem::Copy) else { return false; };
        self.tcx.type_implements_trait(&self.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.prog), TraitRef::new(&self.tcx.tys, td, &[GenericArg::Type(t)])).must_apply_modulo_regions()
    }

    /// Whether the monomorphic type `t` is Unpin and UnsafeUnpin, as rustc asks for a `&mut T` or
    /// `Box<T>` argument's `noalias` (rustc_middle ty/layout.rs pointee_info_at: `is_unpin &&
    /// is_unsafe_unpin`): auto traits, every component is, `PhantomPinned` and `UnsafePinned` are
    /// not. The walk sees no explicit impls: a field-less `PhantomData<T>` counts as Unpin, which
    /// keeps `Box<T>` and `Pin<Box<T>>` Unpin (rustc's `impl Unpin for Box`) through Unique's
    /// marker. Uncertain cases (trait objects without `+ Unpin`, opaque types, closures over them)
    /// answer false: the safe side for noalias.
    pub fn is_unpin(&self, t: TyId) -> bool {
        self.is_unpin_inner(t, &mut TypeCycle::default())
    }

    pub(super) fn is_unpin_inner(&self, t: TyId, cycle: &mut TypeCycle) -> bool {
        let t = self.tcx.tys.erase_regions(t);
        // a field's associated-type projection (`<A as Allocator<u8>>::AllocatedMemory`) names
        // the type it normalises to, as rustc's auto-trait selection sees it
        let t = self.tcx.try_normalize_erasing_regions(&self.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.prog), t).unwrap_or(t);
        cycle.query(t, &self.unpin_cache, true, |cycle| {
            match self.tcx.tys.kind(t).clone() {
                TyKind::Shape(id) => self.tcx.tys.shape_flags(id) & crate::types::shape::SHAPE_IS_UNPIN != 0,
                TyKind::Int(_) | TyKind::Float(_) | TyKind::Bool | TyKind::Char | TyKind::Never | TyKind::Str => true,
                TyKind::Ref(..) | TyKind::Ptr(..) | TyKind::FnPtr(..) | TyKind::FnDef(..) => true,
                TyKind::Tuple(v) => self.tcx.tys.list(v).iter().all(|x| self.is_unpin_inner(*x, cycle)),
                TyKind::Array(e, _) | TyKind::Slice(e) => self.is_unpin_inner(e, cycle),
                // an async block / fn body is !Unpin (rustc: it may hold references into itself)
                TyKind::Closure(file, ce, crate::types::ClosureArgs { tupled_upvars_ty: up, .. }) => !self.tcx.coroutines.contains(&(file, ce)) && self.is_unpin_inner(up, cycle),
                TyKind::Adt(d, args, _) => {
                    let a = self.tcx.adts.get(&d);
                    if self.prog.name(d) == "PhantomPinned" || a.is_some_and(|a| a.is_unsafe_pinned()) {
                        false
                    } else {
                        let fields: Vec<TyId> = match self.tcx.adts.get(&d) {
                            Some(a) => a.variants.iter().flat_map(|v| v.fields.iter().map(|f| f.ty)).collect(),
                            None => Vec::new(),
                        };
                        let mut ok = true;
                        for f in fields {
                            let ft = self.tcx.tys.subst_erasing_regions(f, self.tcx.tys.list(args));
                            if !self.is_unpin_inner(ft, cycle) {
                                ok = false;
                                break;
                            }
                        }
                        ok
                    }
                }
                _ => false,
            }
        })
    }

    /// The program's `#[global_allocator]` static and its type (rustc_metadata creader
    /// inject_allocator_crate: at most one per program, item_checks reports a second), which the
    /// allocator shim (intrinsics_rt::rust_alloc & co) calls; None: the default allocator. Files
    /// with the attribute are global roots of the demand plan (front lazy.rs), so the static is
    /// loaded before any code allocates.
    pub fn global_allocator(&self) -> Option<(DefId, TyId)> {
        let prog = &self.prog;
        let d = self.global_allocator_static()?;
        let t = self.tcx.const_ty(prog, d)?;
        Some((d, self.tcx.normalize_erasing_regions(prog, crate::tcx::TypingEnv::fully_monomorphized(prog), t)))
    }

    /// Seeds `global_allocator_static`'s cache with `alloc`, the allocator static the root crate
    /// `root_crate` links as the cache's open resolved it (cache.rs cached_global_allocator) for
    /// this very program. Not in an auxiliary unit or once the program was edited.
    pub(crate) fn seed_global_allocator(&self, root_crate: u32, alloc: Option<DefId>) {
        if self.aux || crate::reload::program_edits() != 0 { return; }
        *self.global_allocator_cache.lock().unwrap_or_else(|e| e.into_inner()) =
            Some((root_crate, self.prog.defs.len(), alloc));
    }

    /// (a settle rebuild's program keeps the boot's definitions, so no caller in the run needs it)
    #[cfg(test)]
    pub(crate) fn clear_global_allocator_cache(&self) {
        *self.global_allocator_cache.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// The `#[global_allocator]` static (global_allocator without its type). Memoised by the
    /// root crate and the program's definition count (a crate or file loaded later adds
    /// definitions); an edited program (reload PROGRAM_EDITS) always scans again.
    pub fn global_allocator_static(&self) -> Option<DefId> {
        if let Some(root) = self.aot_root_crate {
            return global_allocator_linked_by(&self.prog, root);
        }
        if self.aux { return None; }
        if crate::reload::program_edits() != 0 {
            return global_allocator_static_of(&self.prog, self.aux);
        }
        let key = (crate::layout::root_crate(), self.prog.defs.len());
        if let Some((rc, defs, cached)) = *self.global_allocator_cache.lock().unwrap_or_else(|e| e.into_inner()) {
            if (rc, defs) == key {
                return cached;
            }
        }
        let computed = global_allocator_static_of(&self.prog, self.aux);
        *self.global_allocator_cache.lock().unwrap_or_else(|e| e.into_inner()) = Some((key.0, key.1, computed));
        computed
    }

    /// Whether `d` is one of the fns whose bodies call the allocator shim (core::heap's alloc,
    /// alloc_zeroed, dealloc, realloc, and the loader's entries `__relax_program_alloc` and
    /// `__relax_program_dealloc`): their code depends on the program's global allocator.
    pub fn calls_allocator_shim(&self, d: DefId) -> bool {
        let def = self.prog.def(d);
        def.krate == self.core_crate && def.kind == DefKind::Fn && matches!(self.prog.name(d), "alloc" | "alloc_zeroed" | "dealloc" | "realloc" | "__relax_program_alloc" | "__relax_program_dealloc")
            && ["alloc", "alloc_zeroed", "dealloc", "realloc", "__relax_program_alloc", "__relax_program_dealloc"].iter().any(|n| self.core_path(&["heap", n]) == Some(d))
    }

    /// Deferred diagnostic items and Relax runtime helpers, not language-item identities.
    /// Look up a top-level function in the AOT target `compiler_builtins` crate.
    pub fn aot_builtins_fn(&self, name: &str) -> Option<DefId> {
        let krate = self.aot_builtins_crate?;
        let sym = self.prog.syms.get(name)?;
        let root_def = self.prog.mods[self.prog.crates[krate as usize].root_mod as usize].def;
        self.prog.lookup_in_container(root_def, sym, false)
    }

    pub fn core_path(&self, path: &[&str]) -> Option<DefId> {
        let key = path.join("::");
        if let Some(x) = self.core_path_cache.get(&key) {
            return x;
        }
        let prog = &self.prog;
        let mut cur = Some(prog.mods[prog.crates[self.core_crate as usize].root_mod as usize].def);
        for p in path {
            cur = match (cur, prog.syms.get(p)) {
                (Some(c), Some(s)) => match prog.lookup_in_container(c, s, true) {
                    Some(d) => Some(d),
                    None => prog.lookup_in_container(c, s, false),
                },
                _ => None,
            };
        }
        self.core_path_cache.insert(key, cur);
        cur
    }

    pub fn closure_storage_layout(&self, ty: TyId) -> crate::layout::Layout {
        self.closure_storage_layout_served(ty).0
    }

    /// closure_storage_layout, with the coroutines whose layout so far it holds (frame_missing;
    /// empty: a complete layout). A lowering's frame provenance (lower.rs) reads them here.
    pub fn closure_storage_layout_served(&self, ty: TyId) -> (crate::layout::Layout, Vec<TyId>) {
        loop {
            let lcx = crate::layout::LayoutCx::new(&self.prog);
            let layout = self.lay.closure_storage_layout(&lcx, &self.tcx, ty);
            if lcx.missing.borrow().is_empty() {
                return (layout, Vec::new());
            }
            if let Some(served) = self.frame_missing(lcx.missing.into_inner()) {
                return (layout, served);
            }
        }
    }

    pub fn closure_storage(&self, ty: TyId) -> crate::layout::ClosureStorage {
        self.lay.closure_storage(&self.prog, &self.tcx, ty)
    }

    /// `size_of::<t>()` of a type of 4 GiB or more (layout::Layouts::saturated_size); None for any
    /// other type (its layout holds the size) and for a SizeOverflow.
    pub fn saturated_size(&self, t: TyId) -> Option<u64> {
        let t = self.tcx.normalize_erasing_regions(&self.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.prog), t);
        let lcx = crate::layout::LayoutCx::new(&self.prog);
        self.lay.saturated_size(&lcx, &self.tcx, t)
    }

    /// Is `t` 4 GiB or larger (its u32 layout saturated)? Cheap: the layout table.
    pub fn is_too_big(&self, t: TyId) -> bool {
        let t = self.tcx.normalize_erasing_regions(&self.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.prog), t);
        let _ = self.layout_of(t);
        self.lay.is_too_big(t)
    }

    /// rustc's `LayoutError::SizeOverflow` for `t` (layout::Layouts::size_overflows).
    pub fn size_overflows(&self, t: TyId) -> bool {
        let t = self.tcx.normalize_erasing_regions(&self.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.prog), t);
        let lcx = crate::layout::LayoutCx::new(&self.prog);
        self.lay.size_overflows(&lcx, &self.tcx, t)
    }

    /// The layout of `t`. A coroutine's state area comes from its lowered poll function: the
    /// coroutines `t` contains whose body was not lowered yet are lowered first (rustc computes
    /// a coroutine's layout from its optimized MIR the same way, on demand).
    pub fn layout_of(&self, t: TyId) -> &'static crate::layout::Layout {
        self.layout_of_served(t).0
    }

    /// layout_of, with the coroutines whose layout so far it holds (frame_missing; empty: a
    /// complete layout). A lowering's frame provenance (lower.rs) reads them here.
    pub fn layout_of_served(&self, t: TyId) -> (&'static crate::layout::Layout, Vec<TyId>) {
        // rustc_ty_utils/src/layout.rs:63-75 @8d1a764: codegen layouts use
        // normalized types, including const aliases in static array lengths.
        let t = self.tcx.normalize_erasing_regions(&self.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.prog), t);
        loop {
            let lcx = crate::layout::LayoutCx::new(&self.prog);
            let l = self.lay.of(&lcx, &self.tcx, t);
            if lcx.missing.borrow().is_empty() {
                return (l, Vec::new());
            }
            if let Some(served) = self.frame_missing(lcx.missing.into_inner()) {
                return (l, served);
            }
        }
    }

    /// Finds the frames of the coroutines a layout was missing (coro_frame). Some: only coroutines
    /// whose poll function is being lowered right now (coro_busy) or whose frame waits for one
    /// (coro_waiting) are left, and the layout so far answers: their state without the saved
    /// locals, held in memory (layout.rs). What is built from it is built from an incomplete layout
    /// (PARTIAL_LAYOUTS counts it; the list names those coroutines), and coro_frame lowers that
    /// again once every frame is known. None: the layout is to be asked again, the frames found
    /// are in it now.
    pub(super) fn frame_missing(&self, missing: Vec<TyId>) -> Option<Vec<TyId>> {
        let (mut served, mut framed) = (Vec::new(), false);
        for ct in missing {
            if self.tcx.coro_frames.get(&ct).is_some() {
                continue;
            }
            let ct = self.tcx.tys.erase_regions(ct);
            if self.coro_busy.lock().unwrap_or_else(|e| e.into_inner()).contains(&ct) || coro_deferred(self, ct).is_some() {
                // a lowering ahead on a helper thread meanwhile: the layout so far is the
                // owner's poll lowering's alone; code made from it (an `async fn` returning
                // only its state byte, its callers passing 16 bytes) breaks the ABI. The
                // build is redone on the owner once the frame is known (r_spawn_e: tokio's
                // yield_now resumed after completion).
                lower_ahead_needs_unit();
                if !served.contains(&ct) { served.push(ct); }
                continue;
            }
            // lowering a body changes the unit: a unit call
            owner::call(owner::Class::Job, || unsafe { (&mut *self.self_ptr.0).coro_frame(ct) });
            framed = true;
        }
        if served.is_empty() || framed {
            return None;
        }
        partial_layout_served(self);
        Some(served)
    }

    /// Lowers coroutine `ct`'s poll function (once) and records its saved locals. Always
    /// records an answer: a body that does not lower gets none (its poll function's build error
    /// is what runs), a coroutine containing itself is E0733 (lower.rs finish, on the deferral
    /// graph). A lowering that met a layout so far (a coroutine of the cycle still being lowered:
    /// frame_missing) gives the frame only when nothing it saves got its storage from one, and
    /// never the code: the outermost call lowers it again once every frame is known
    /// (coro_relower). One whose saved storage did waits for those coroutines' frames
    /// (coro_waiting) and is lowered again as soon as they are known.
    pub(super) fn coro_frame(&mut self, ct: TyId) {
        let ct = self.tcx.tys.erase_regions(ct);
        if self.tcx.coro_frames.get(&ct).is_some() {
            return;
        }
        if self.coro_busy.lock().unwrap_or_else(|e| e.into_inner()).contains(&ct) {
            return;
        }
        let id = match self.closure_fn_id(ct) {
            Some(id) => id,
            None => {
                self.tcx.coro_frames.insert(ct, (0, 1));
                return;
            }
        };
        // the code the pool holds for it runs: its frame is that code's
        if let Some(f) = self.pool_frames.get(&id) {
            self.tcx.coro_frames.insert(ct, (f.size, f.align));
            self.coro_wake();
            return;
        }
        // the owner's checked body (the poll function is lowered from it)
        if let FnKey::Closure(cfile, _, parent) = self.fns[id as usize].key().clone() {
            if !self.has_body(parent, cfile) {
                if let FnKey::Inst(d, args) = self.fns[parent as usize].key().clone() {
                    let _o = crate::clock::origin("coro-owner");
                    let body = crate::typeck::codegen_body(&self.prog, &self.tcx, d, &args);
                    if body.errors.is_empty() {
                        self.put_body(parent, body);
                    }
                }
            }
        }
        // the lowering that finds the frame is kept as the poll function's code (coro_result), and a
        // precompile has no later promotion to replace one made before the verdict
        if self.cache_target_only { self.certify_owner(id); }
        self.coro_busy.lock().unwrap_or_else(|e| e.into_inner()).push(ct);
        let up = self as *mut Unit;
        let scope = CoroScope::enter(up, ct);
        let partial0 = partial_layouts();
        let r = {
            let _ct = CoroTrace::enter(self, id);
            // (its code whoever asked for the frame: the poll function reads the consts)
            let _reads = SourceReads::enter(up, id);
            unsafe { build_rir_lowered(up, id) }
        };
        let partial = partial_layouts() != partial0;
        let u = unsafe { &mut *up };
        // a cycle that holds itself (lower.rs finish reported E0733 on this lowering): every other
        // member stops waiting, with no frame and the same error
        let cycle = CORO_CYCLE.with(|c| {
            let mut c = c.borrow_mut();
            if c.first() == Some(&ct) { std::mem::take(&mut *c) } else { Vec::new() }
        });
        let e0733 = r.is_err() && !cycle.is_empty();
        let mut cycle_members = Vec::new();
        if let (Err(e), true) = (&r, e0733) {
            for m in cycle.into_iter().filter(|m| *m != ct) {
                cycle_members.push(m);
                coro_undefer(u, m);
                if u.tcx.coro_frames.get(&m).is_none() {
                    u.tcx.coro_frames.insert(m, (0, 1));
                }
                if let Some(mid) = u.closure_fn_id(m) {
                    u.coro_result(mid, Err(e.clone()));
                }
            }
        }
        if coro_deferred(u, ct).is_some() {
            // its frame waits for the frames its saved storage came from: nothing is published
        } else {
            // a body that did not lower (E0733 included) has no frame, only the stand-in below
            let failed = match &r {
                Err(e) if u.tcx.coro_frames.get(&ct).is_none() => Some(e.clone()),
                _ => None,
            };
            match r {
                // built from a layout so far: its frame stands (lower.rs finish recorded it), its
                // code (or its error) is the next lowering's
                _ if partial && !e0733 => CORO_RELOWER.with(|l| l.borrow_mut().push(id)),
                r => u.coro_result(id, r),
            }
            if u.tcx.coro_frames.get(&ct).is_none() {
                u.tcx.coro_frames.insert(ct, (0, 1));
            }
            match failed {
                // the coroutines waiting for it (or for the other members of its E0733 cycle)
                // get its error, not a frame built from the stand-in
                Some(e) => {
                    let mut down = vec![ct];
                    down.extend(cycle_members);
                    u.coro_fail_waiters(down, &e);
                }
                // the coroutines whose frames waited for this one and now have every frame they need
                None => u.coro_wake(),
            }
        }
        let outermost = scope.outermost;
        drop(scope);
        if let Some(start) = outermost {
            u.coro_relower(start);
        }
    }

    /// Every later lowering of poll function `id` has to give the frame and the state it has now. (One
    /// whose state has no name could never give it: unnamed_state_in_use says what its caller does.)
    pub(crate) fn keep_coro_frame(&mut self, id: u32) {
        let Some(ty) = self.tcx.coro_slot_ty.get(&id) else { return };
        let (Some((size, align)), Some(shape)) = (self.tcx.coro_frames.get(&ty), self.tcx.coro_shapes.get(&ty).filter(|s| *s != crate::lower::UNNAMED_STATE)) else { return };
        self.pool_frames.entry(id).or_insert(crate::cache::pool_symbols::CoroFrame { size, align, shape: relax_pool_wire::Digest32(shape), ty: Default::default() });
    }

    /// Whether poll function `id` has code, itself or its unverified twin, and saves a state without a
    /// name: what it suspended can go on in no lowering but the one that code is from.
    pub(crate) fn unnamed_state_in_use(&self, id: u32) -> bool {
        self.tcx.coro_slot_ty.get(&id).and_then(|t| self.tcx.coro_shapes.get(&t)) == Some(crate::lower::UNNAMED_STATE)
            && std::iter::once(id).chain(self.plain_twin_of(id)).any(|s| self.fns[s as usize].is_compiled())
    }

    /// The frame the pool recorded for coroutine `ct`'s poll function.
    pub(crate) fn pool_frame(&self, ct: TyId) -> Option<&crate::cache::pool_symbols::CoroFrame> {
        if self.pool_frames.is_empty() { return None; }
        self.pool_frames.get(&self.closure_fn_id(ct)?)
    }

    /// The coroutines whose frames waited (coro_waiting) for one of `failed` (bodies that did not
    /// lower: a stand-in frame), and those that waited for them: each gets `e` and the stand-in, as
    /// its build error, not a frame.
    pub(super) fn coro_fail_waiters(&mut self, mut failed: Vec<TyId>, e: &str) {
        loop {
            let next = {
                let w = self.coro_waiting.lock().unwrap_or_else(|e| e.into_inner());
                w.iter().find(|(_, blockers)| blockers.iter().any(|b| failed.contains(b))).map(|(t, _)| *t)
            };
            let Some(t) = next else { break };
            coro_undefer(self, t);
            if self.tcx.coro_frames.get(&t).is_none() {
                self.tcx.coro_frames.insert(t, (0, 1));
            }
            if let Some(id) = self.closure_fn_id(t) {
                self.coro_result(id, Err(e.to_string()));
            }
            failed.push(t);
        }
    }

    /// Lowers again each coroutine whose frame waited (coro_waiting) and whose blockers are all
    /// framed now; each that gets its frame may free others.
    pub(super) fn coro_wake(&mut self) {
        loop {
            let ready = {
                let w = self.coro_waiting.lock().unwrap_or_else(|e| e.into_inner());
                w.iter().find(|(_, blockers)| blockers.iter().all(|b| self.tcx.coro_frames.get(b).is_some())).map(|(t, _)| *t)
            };
            let Some(t) = ready else { break };
            coro_undefer(self, t);
            self.coro_frame(t);
        }
    }

    /// The outermost coro_frame's end: every frame of its cycle is known and nothing is busy. The
    /// poll functions lowered from a layout so far are lowered again, and that lowering's RIR is
    /// their code; one that still meets a layout so far is an internal error. Slots whose build met
    /// one (a constant's initializer run meanwhile) lose its RIR: their next use builds them again.
    /// The layouts-so-far count is back where it was at the outermost entry: a caller outside the
    /// cycle only ever saw complete layouts.
    pub(super) fn coro_relower(&mut self, start: u64) {
        let up = self as *mut Unit;
        // nothing waits once the outermost lowering is done: each wait ends at a frame found
        // (coro_wake), at the cycle's E0733 or at a blocker's error (coro_fail_waiters)
        self.coro_waits_left("its cycle was done");
        while let Some(id) = CORO_RELOWER.with(|l| l.borrow_mut().pop()) {
            let partial0 = partial_layouts();
            let r = {
                let _ct = CoroTrace::enter(self, id);
                let _reads = SourceReads::enter(up, id);
                unsafe { build_rir_lowered(up, id) }
            };
            let u = unsafe { &mut *up };
            let r = match r {
                Ok(_) if partial_layouts() != partial0 => Err(format!("internal: the poll function {} met a layout so far after its coroutine's cycle was framed", u.fns[id as usize].name())),
                r => r,
            };
            u.coro_result(id, r);
        }
        let u = unsafe { &mut *up };
        // nor does a lowering again, whose frames are all known
        u.coro_waits_left("its cycle's code was lowered again");
        u.coro_drop_partial();
        PARTIAL_LAYOUTS.with(|c| c.set(start));
    }

    /// coro_relower: coroutines still waiting for a frame (none should) get the stand-in and an
    /// internal error, so no layout so far is served for them outside coro_frame.
    pub(super) fn coro_waits_left(&mut self, when: &str) {
        let left = std::mem::take(&mut *self.coro_waiting.lock().unwrap_or_else(|e| e.into_inner()));
        for (t, _) in left {
            if self.tcx.coro_frames.get(&t).is_none() {
                self.tcx.coro_frames.insert(t, (0, 1));
            }
            if let Some(id) = self.closure_fn_id(t) {
                self.coro_result(id, Err(format!("internal: the frame of {} still waited for another coroutine's when {}", self.fns[id as usize].name(), when)));
            }
        }
    }

    /// What a layout so far built is dropped (coro_relower, or an outermost coro_frame unwinding):
    /// the RIR of the slots built from one, the queue of poll functions to lower again (they have
    /// no `coro_rir` and are lowered at their build), the waits (an unwinding lowering leaves them:
    /// those coroutines are framed at their next use).
    pub(super) fn coro_drop_partial(&mut self) {
        for id in CORO_STALE.with(|l| std::mem::take(&mut *l.borrow_mut())) {
            let f = &mut self.fns[id as usize];
            f.meta_mut().rir = None;
            f.meta_mut().lowering = None;
        }
        CORO_RELOWER.with(|l| l.borrow_mut().clear());
        self.coro_waiting.lock().unwrap_or_else(|e| e.into_inner()).clear();
        CORO_CYCLE.with(|c| c.borrow_mut().clear());
    }

    /// A coroutine poll function's lowering for its frame (coro_frame): its RIR is the slot's code,
    /// or its error the slot's build error.
    pub(super) fn coro_result(&mut self, id: u32, r: Result<relax_backend::rir::Func, String>) {
        match r {
            Ok(f) => self.coro_rir.insert(id, f),
            Err(e) => {
                if self.fns[id as usize].meta().build_err.is_none() {
                    // its compile error surfaces when the body is first polled; say it now
                    // (verbose): a frame without a layout is where a body's error is first met
                    if crate::run::VERBOSE.load(Ordering::Relaxed) {
                        eprintln!("relax: coroutine frame of {} not built: {}", self.fns[id as usize].name(), e.lines().next().unwrap_or(""));
                    }
                    self.reload_errors.insert(id);
                    self.fns[id as usize].meta_mut().build_err = Some(crate::zone_alloc::slots_with(|| Box::from(e.as_str())));
                }
            }
        }
    }

    /// Whether a `t` needs drop glue (the language's needs_drop query).
    pub fn needs_drop_glue(&self, t: TyId) -> bool {
        self.tcx.needs_drop(&self.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.prog), t)
    }

    /// Whether dropping a `t` can unwind: some Drop impl in it outside Relax's std (core /
    /// alloc / std), or a trait object (its vtable's drop is unknown). std's Drop impls that call
    /// no code of their user's (std_drop_calls_out) are approximated as freeing memory and
    /// dropping their type arguments: a Vec<String> drop
    /// cannot unwind, a Vec<UserType> drop can if UserType's Drop is user code. A drop that
    /// cannot unwind is a plain call (no cleanup pad behind it).
    pub fn drop_may_unwind(&self, t: TyId) -> bool {
        self.drop_may_unwind_inner(t, &mut TypeCycle::default())
    }

    pub(crate) fn owns_code(&self, pc: u64) -> bool {
        (pc >= self.exec_base && pc - self.exec_base < self.exec_size)
            || self.slots.find(0, pc).is_some()
    }

    /// Whether a thread of the domain at `domain` that starts at `entry` runs in this unit. Code that
    /// units share (slab_load.rs) tells nothing of whose thread it is: its domain does, which is this
    /// unit's own or one that `owner` (`domain::unit_of`) says runs in it.
    pub(super) fn runs_entry(&self, entry: u64, domain: u64, owner: Option<*const Unit>) -> bool {
        self.owns_code(entry) || slab_load::in_resident_code(entry) && (self.syms.dom0() == domain || owner.is_some_and(|u| std::ptr::eq(u, self)))
    }

    pub(super) fn drop_may_unwind_inner(&self, t: TyId, cycle: &mut TypeCycle) -> bool {
        let t = self.tcx.tys.erase_regions(t);
        cycle.query(t, &self.unwind_drop_cache, false, |cycle| {
            // rustc_middle/src/ty/util.rs: Ty::needs_drop / needs_drop_components;
            // rustc_mir_transform/src/shim.rs: build_drop_shim keeps unwind edges for
            // destructor calls and field drops. Std destructor bodies are approximated below.
            if !self.tcx.needs_drop(&self.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.prog), t) {
                return false;
            }
            let k = self.tcx.tys.kind(t).clone();
            match k {
                TyKind::Shape(id) => self.tcx.tys.shape_flags(id) & crate::types::shape::SHAPE_DROP_MAY_UNWIND != 0,
                TyKind::Adt(d, args, _) => {
                    let imp = self.tcx.adt_destructor(d).map(|dtor| self.prog.def(dtor.did).parent);
                    let user_impl = match imp {
                        Some(i) if i != crate::program::NO_DEF => {
                            let kr = self.prog.def(i).krate as usize;
                            let name = self.prog.syms.str(self.prog.crates[kr].name);
                            !matches!(name, "core" | "alloc" | "std")
                        }
                        Some(_) => true,
                        None => false,
                    };
                    if user_impl {
                        true
                    } else {
                        let mut any = false;
                        if let Some(imp) = imp {
                            if self.std_drop_calls_out(imp, d, self.tcx.tys.list(args)) {
                                return true;
                            }
                            for a in self.tcx.tys.list(args.clone()).iter().copied() {
                                if self.drop_may_unwind_inner(a, cycle) {
                                    any = true;
                                }
                            }
                        }
                        if let Some(adt) = self.tcx.adts.get(&d) {
                            if !adt.is_union {
                                for (vi, v) in adt.variants.iter().enumerate() {
                                    for fi in 0..v.fields.len() {
                                        let ft = self.tcx.field_ty(&self.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.prog), d, vi as u32, fi as u32, self.tcx.tys.list(args));
                                        if self.drop_may_unwind_inner(ft, cycle) {
                                            any = true;
                                        }
                                    }
                                }
                            }
                        }
                        any
                    }
                }
                TyKind::Tuple(v) => {
                    let mut any = false;
                    for x in self.tcx.tys.list(v).iter().copied() {
                        if self.drop_may_unwind_inner(x, cycle) {
                            any = true;
                        }
                    }
                    any
                }
                TyKind::Array(e, n) => n.try_to_target_usize(&self.tcx.tys) != Some(0) && self.drop_may_unwind_inner(e, cycle),
                TyKind::Closure(_, _, crate::types::ClosureArgs { tupled_upvars_ty: up, .. }) => self.drop_may_unwind_inner(up, cycle),
                _ => true,
            }
        })
    }

    /// Whether the `core`/`alloc`/`std` destructor `imp` of `adt` can run code its caller chose,
    /// other than the drops of its type arguments and fields: a trait it is bounded by
    /// (`BufWriter<W: Write>` flushes, `Splice<I: Iterator>` pulls, `PeekMut<T: Ord>` compares),
    /// or what `Waker` (its vtable) and `io::Error`'s `Repr` (a tagged `Box<dyn Error>`) hide.
    /// A bound that `args` fill with `Global` is std's own code; any other allocator is not.
    fn std_drop_calls_out(&self, imp: crate::program::DefId, adt: crate::program::DefId, args: &[TyId]) -> bool {
        use crate::next_solver::{ClauseKind, PredicateKind};
        if matches!(self.prog.name(adt), "Waker" | "Repr") { return true; }
        let tys = &self.tcx.tys;
        // the impl's own parameters, in the order of `args`
        let params = match self.tcx.impl_self(&self.prog, imp).map(|t| tys.kind(t)) {
            Some(TyKind::Adt(_, params, _)) => tys.list(*params),
            _ => &[],
        };
        self.tcx.param_env(&self.prog, imp).clauses.iter().any(|p| match &p.kind {
            PredicateKind::Clause(ClauseKind::Trait(t)) => {
                let of = t.trait_ref.self_ty(tys);
                !matches!(self.prog.name(t.trait_ref.def_id), "Sized" | "MetaSized" | "PointeeSized")
                    && !params.iter().zip(args).any(|(&p, &a)| p == of && crate::provided::is_global_alloc(&self.tcx, a))
            }
            _ => false,
        })
    }

    /// The slot `instance` resolves to for a value of type `t` (the closure itself, a reference
    /// or pointer to it, or a `Pin` of one: a call's receiver, a vtable's or a fn pointer's
    /// source): a closure's is the one its type names (closure_fn_id), as the code that made the
    /// value names it. A live edit retargets the closure's def to the new text (commit_version),
    /// so the def (instance_fn_id) names the closure as written now; code built from an earlier
    /// version after the patch (a kept closure that never ran, a generic instance over an old
    /// closure type) holds values of that version's closures, whose captures and body are the
    /// old ones. An `async fn`'s body stays with the def: the fn's own slot makes it, which
    /// follows the def to the current text (and a caller's view of its type may name an older
    /// version, Instance::resolve_closure).
    pub fn instance_fn_id_for(&self, instance: Instance, t: TyId) -> u32 {
        if let InstanceKind::Item(d) = instance.def {
            if self.prog.def(d).kind == DefKind::Closure {
                let c = self.closure_in(t).filter(|&c| matches!(self.tcx.tys.kind(c), TyKind::Closure(_, ce, _) if ce & crate::tcx::ASYNC_FN_BODY == 0));
                if let Some(id) = c.and_then(|c| self.closure_fn_id(c)) {
                    return id;
                }
            }
        }
        self.instance_fn_id(instance)
    }

    /// The closure type `t` is, or refers to (through references, pointers and a `Pin`).
    pub(crate) fn closure_in(&self, mut t: TyId) -> Option<TyId> {
        let pin = self.tcx.lang_items.get(LangItem::Pin);
        loop {
            match self.tcx.tys.kind(t) {
                TyKind::Closure(..) => return Some(t),
                TyKind::Ref(_, inner, _) | TyKind::Ptr(_, inner) => t = *inner,
                TyKind::Adt(d, args, _) if Some(*d) == pin => t = *self.tcx.tys.list(*args).first()?,
                _ => return None,
            }
        }
    }

    /// The function of a closure type (its body is lowered from the owner instance's).
    pub fn closure_fn_id(&self, t: TyId) -> Option<u32> {
        if let TyKind::Closure(file, ce, crate::types::ClosureArgs { parent_args: owner, .. }) = self.tcx.tys.kind(t).clone() {
            if let TyKind::FnDef(d, args, _) = self.tcx.tys.kind(owner).clone() {
                let parent = self.fn_id(FnKey::Inst(d, self.tcx.tys.list(args).to_vec()));
                return Some(self.fn_id(FnKey::Closure(file, ce, parent)));
            }
        }
        None
    }

    /// size_of::<usize>() of the program's target (4 on wasm32).
    pub fn ptr_bytes(&self) -> u32 {
        self.tcx.tys.ptr_bytes
    }

    /// A pointer or usize word as the program stores it: `ptr_bytes` little-endian bytes (an
    /// address in the wasm32 window as its offset, its low 32 bits).
    pub fn ptr_word(&self, v: u64) -> Vec<u8> {
        if self.ptr_bytes() == 4 { (v as u32).to_le_bytes().to_vec() } else { v.to_le_bytes().to_vec() }
    }

    /// Slot `slot`'s code makes trait objects with the vtable at `addr` (Unit::vtable_makers).
    pub(crate) fn note_vtable_maker(&self, addr: u64, slot: u32) {
        self.note_vtable_makers(&[addr], slot);
    }

    pub(crate) fn note_vtable_makers(&self, addrs: &[u64], slot: u32) {
        if addrs.is_empty() { return; }
        let mut g = self.vtable_makers.lock().unwrap_or_else(|e| e.into_inner());
        let _k = crate::zone_alloc::kept();
        for &addr in addrs {
            let v = g.entry(addr).or_default();
            if !v.contains(&slot) { v.push(slot); }
        }
    }

    pub(super) fn concrete_instance(&self, key: &FnKey) -> bool {
        match key {
            FnKey::Inst(_, args) => args.iter().all(|t| self.tcx.tys.is_concrete(*t)),
            FnKey::Glue(_, t) => self.tcx.tys.is_concrete(*t),
            _ => false,
        }
    }

    /// A callable address can escape into shared data immediately. Both the
    /// word and its relocation must name the same permanent slot.
    pub(super) fn addressable_slot(&self, id: u32) -> u32 {
        if (id as usize) < self.fns.len() { return id; }
        if self.can_name_ahead_slots() {
            if let Some(mut key) = lower_ahead_fn_key(id) {
                // fn_id_with already canonicalized these keys. A closure's parent
                // precedes it in the temporary key list and must be permanent too.
                let closed = match &mut key {
                    FnKey::Closure(_, _, parent) => {
                        if *parent as usize >= self.fns.len() {
                            if let Some(k) = lower_ahead_fn_key(*parent).filter(|k| self.concrete_instance(k)) {
                                *parent = self.create_named_slot(k, SlotSource::Demand);
                            }
                        }
                        (*parent as usize) < self.fns.len()
                    }
                    FnKey::Shim(shim) => {
                        let closed = |t: &TyId| self.tcx.tys.is_concrete(*t);
                        shim.args.iter().all(closed) && match shim.kind {
                            ShimKind::FnPtr(_, t) | ShimKind::FnPtrAsPtr(_, t) | ShimKind::FnPtrFromPtr(_, t)
                            | ShimKind::Clone(_, t) | ShimKind::DropGlue(_, Some(t)) => closed(&t),
                            _ => true,
                        }
                    }
                    _ => self.concrete_instance(&key),
                };
                if closed { return self.create_named_slot(key, SlotSource::Demand); }
            }
        }
        lower_ahead_needs_unit();
        id
    }

    pub(super) fn can_name_ahead_slots(&self) -> bool {
        lowering_ahead_active() && self.cold_slot_front()
    }

    pub(super) fn cold_slot_front(&self) -> bool {
        cold_start_front(&self.front) && !self.aux && !self.staging
            && !self.interpreted_initializers_only() && !self.web_target && !self.aot_target
            && !self.session.options.no_codegen && !CHECK_FIRST.load(Ordering::Relaxed) && !self.slots.has_callable_hook()
            && self.hydrate.pool_bridge().is_none()
    }

    /// A vtable of `src` as `dy` is [drop, size, align, methods...]. For images and
    /// embedders whose addresses depend on the owner, defer the whole table to it.
    pub fn vtable_shared(&self, src: TyId, dy: TyId) -> Result<Option<u64>, String> {
        let (src, dy) = (self.tcx.tys.erase_regions(src), self.tcx.tys.erase_regions(dy));
        if let Some(a) = self.vtables.get(&(src, dy)) {
            return Ok(Some(a));
        }
        if !self.can_name_ahead_slots() && want_in_front(self, None, |_| Wanted::Vtable(src, dy)) {
            return Ok(None);
        }
        self.vtable(src, dy).map(Some)
    }

    pub fn vtable(&self, src: TyId, dy: TyId) -> Result<u64, String> {
        let src = self.tcx.tys.erase_regions(src);
        let dy = self.tcx.tys.erase_regions(dy);
        if let Some(a) = self.vtables.get(&(src, dy)) {
            return Ok(a);
        }
        let (td, targs) = match self.tcx.tys.kind(dy).clone() {
            TyKind::Dyn(td, targs, _, _, _, _, _) => (td, targs),
            _ => return Err("vtable for a non-dyn type".to_string()),
        };
        let partial0 = partial_layouts();
        let l = self.layout_of(src);
        let mut words: Vec<u64> = Vec::new();
        // per word: the symbol of a pointer (thunks, supertrait vtables), None for integers
        let mut wsyms: Vec<Option<relax_backend::rir::Sym>> = Vec::new();
        let drop = if self.needs_drop_glue(src) {
            let id = self.addressable_slot(self.fn_id(FnKey::Glue(GLUE_DROP, src)));
            self.entry(id)
        } else {
            0
        };
        words.push(drop);
        wsyms.push(self.thunk_slot(drop).map(|id| self.syms.intern(crate::syms::SymKind::Thunk(id), drop)));
        words.push(crate::layout::round_up(l.size, l.align) as u64);
        words.push(l.align as u64);
        wsyms.push(None);
        wsyms.push(None);
        // rustc_trait_selection/src/traits/vtable.rs:199-298.
        use relax_types::next_solver::vtable::VtblSegment;
        let mut keys = Vec::new();
        let segments = if rt_has_principal(self, td) {
            let mut compact = vec![src];
            compact.extend_from_slice(self.tcx.tys.list(targs));
            let regions = self.tcx.tys.intern_region_args(&vec![crate::types::RegionId::ERASED; self.tcx.generic_indices_of(&self.prog, td).lifetimes.len()]);
            // rustc_middle/src/ty/fold.rs:321-326 @8d1a764: the object's
            // principal binder is instantiated before requesting vtable entries.
            let tr = self.tcx.instantiate_bound_regions_with_erased(TraitRef::new(&self.tcx.tys, td, &self.tcx.complete_args(&self.prog, td, &compact, regions)));
            self.tcx.prepare_vtable_segments(&self.prog, tr)
        } else {
            keys.push("-".to_string());
            Vec::new()
        };
        for segment in segments {
            let VtblSegment::TraitOwnEntries { trait_ref, emit_vptr } = segment else { continue };
            for method in self.tcx.own_existential_vtable_entries(&self.prog, trait_ref.def_id) {
                let indices = self.tcx.generic_indices_of(&self.prog, method);
                let mut args = self.tcx.tys.list(trait_ref.args).to_vec();
                for arg in &indices.identity_args(&self.tcx.tys)[args.len()..] {
                    match arg {
                        relax_types::consts::GenericArg::Lifetime(_) => args.push(relax_types::consts::GenericArg::Lifetime(crate::types::RegionId::ERASED)),
                        _ => panic!("generic vtable method"),
                    }
                }
                if self.tcx.instantiate_and_check_impossible_clauses(&self.prog, method, &args) {
                    words.push(0); wsyms.push(None); continue;
                }
                let args = Instance::new_raw(method, self.tcx.tys.mk_list(&args)).compact_args(&self.tcx);
                let instance = Instance::expect_resolve_for_vtable(&self.tcx, &self.prog, method, &args);
                let id = self.addressable_slot(self.instance_fn_id_for(instance, src));
                let address = self.entry(id);
                words.push(address);
                wsyms.push(Some(self.syms.intern(crate::syms::SymKind::Thunk(id), address)));
            }
            let args = Instance::new_raw(trait_ref.def_id, trait_ref.args).compact_args(&self.tcx);
            if emit_vptr {
                let super_dyn = self.tcx.tys.intern(TyKind::Dyn(trait_ref.def_id, self.tcx.tys.mk_list(&args[1..]), crate::types::List::EMPTY, crate::types::RegionArgsId::EMPTY, crate::types::RegionId::ERASED, 0, crate::types::List::EMPTY));
                let address = self.vtable(src, super_dyn)?;
                words.push(address); wsyms.push(Some(self.data_sym(address)));
            } else {
                // An upcast to this segment keeps the vtable pointer.
                let key = rt_trait_ref_key(self, trait_ref.def_id, &args[1..]);
                if !keys.contains(&key) {
                    keys.push(key);
                }
            }
        }
        let pb = self.ptr_bytes();
        let mut bytes = Vec::with_capacity(words.len() * pb as usize);
        for w in &words {
            bytes.extend_from_slice(&self.ptr_word(*w));
        }
        let a = self.data(&bytes, pb as u64, crate::syms::DataKind::Words(wsyms));
        // made from a layout so far: for the lowering that asked alone (it is lowered again, and
        // that lowering's vtable is the one kept)
        if partial_layouts() != partial0 {
            return Ok(a);
        }
        // (named: one of a trait-object type real-time code calls through is compiled after the
        // current request, realtime_vtable)
        let mut name = format!("{}{}:{}", crate::syms::VTABLE_NAME, crate::syms::stable_ty(self, src), crate::syms::stable_ty(self, dy));
        for key in keys {
            name.push(crate::syms::VTABLE_KEY_SEP);
            name.push_str(&key);
        }
        self.syms.set_data_name(a, name);
        // a racing builder of the same vtable: everyone uses the first (one symbol per vtable)
        Ok(self.vtables.insert_first((src, dy), a))
    }

    /// The reload index, built from the slots made so far on first use.
    pub(super) fn reload_index(&self) -> relax_session::sync::MutexGuard<'_, Option<ReloadSlots>> {
        // fn_create first (fn_id's order): no slot is made while the index is built, and fn_id
        // indexes the slots it makes once the index exists
        let _create = self.fn_create.lock().unwrap_or_else(|e| e.into_inner());
        let mut g = self.reload_slots.lock().unwrap_or_else(|e| e.into_inner());
        if g.is_none() {
            let mut index = ReloadSlots::default();
            for id in 0..self.fns.len() {
                index.insert(self.fns[id].key(), id as u32);
            }
            *g = Some(index);
        }
        g
    }

    /// Round 23: the instance kind determines the permanent slot identity.
    pub fn instance_fn_id(&self, instance: Instance) -> u32 {
        let args = instance.compact_args(&self.tcx);
        match instance.def {
            InstanceKind::Item(d) if self.prog.def(d).kind == DefKind::Closure => {
                let (file, node) = self.prog.def_node(d).expect("closure definition node");
                let expr = match node {
                    crate::def_collector::NodeId::Closure(e) => e.0,
                    crate::def_collector::NodeId::AsyncBody(item) => {
                        let block = self.prog.fn_body(file, item).expect("coroutine body").expect("coroutine block");
                        crate::tcx::ASYNC_FN_BODY | block.0
                    }
                    _ => panic!("closure definition node"),
                };
                let mut owner = self.prog.def(d).parent;
                while self.prog.def(owner).kind == DefKind::Closure { owner = self.prog.def(owner).parent; }
                let parent_count = self.tcx.generic_indices_of(&self.prog, owner).types_consts.len();
                let parent = self.fn_id(FnKey::Inst(owner, args[..parent_count].to_vec()));
                self.fn_id(FnKey::Closure(file, expr, parent))
            }
            // Direct Rust calls use Lcx::direct_fn_id. FnAddr, asm symbols
            // and vtables name an address, even for a pointer-only core item.
            InstanceKind::Item(d) => self.fn_id_with(FnKey::Inst(d, args), SlotSource::Demand, &|_| None),
            InstanceKind::Intrinsic(_) | InstanceKind::Virtual(..) => panic!("instance is lowered at its call site"),
            InstanceKind::Shim(ShimKind::DropGlue(_, _)) => self.fn_id(FnKey::Glue(GLUE_DROP, args[0])),
            InstanceKind::Shim(ShimKind::Clone(_, ty)) => self.fn_id(FnKey::Glue(GLUE_CLONE, ty)),
            InstanceKind::Shim(kind) => self.fn_id(FnKey::Shim(ShimInstance { kind, args })),
        }
    }

    /// Slot of a function instance (created with a lazy stub on first use).
    pub(crate) fn slots_of_defs(&self, defs: impl IntoIterator<Item = DefId>) -> Vec<u32> {
        let g = self.reload_index();
        let Some(index) = g.as_ref() else { return Vec::new() };
        let mut slots: Vec<_> = defs.into_iter().flat_map(|d| index.defs.get(&d).into_iter().flatten().copied()).collect();
        slots.sort_unstable();
        slots.dedup();
        slots
    }

    pub(crate) fn closures_of_slots(&self, parents: impl IntoIterator<Item = u32>) -> Vec<u32> {
        let g = self.reload_index();
        let Some(index) = g.as_ref() else { return Vec::new() };
        let mut slots: Vec<_> = parents.into_iter().flat_map(|p| index.parents.get(&p).into_iter().flatten().copied()).collect();
        slots.sort_unstable();
        slots.dedup();
        slots
    }

    pub(crate) fn closures_of_files(&self, files: &[u32]) -> Vec<u32> {
        let g = self.reload_index();
        let Some(index) = g.as_ref() else { return Vec::new() };
        files.iter().flat_map(|f| index.files.get(f).into_iter().flatten().copied()).collect()
    }

    /// A key as slots are keyed: all instance/glue identities (including O3 keys) use codegen types.
    pub(crate) fn slot_key_form(&self, mut key: FnKey) -> FnKey {
        match &mut key {
            FnKey::Shim(shim) => {
                for ty in &mut shim.args { *ty = self.tcx.tys.erase_regions(*ty); }
                match &mut shim.kind {
                    ShimKind::FnPtr(_, ty) | ShimKind::FnPtrAsPtr(_, ty) | ShimKind::FnPtrFromPtr(_, ty) => *ty = self.tcx.tys.erase_regions(*ty),
                    _ => {}
                }
            }
            FnKey::Inst(_, args) => args.iter_mut().for_each(|t| *t = self.tcx.tys.erase_regions(*t)),
            FnKey::Glue(_, t) => *t = self.tcx.tys.erase_regions(*t),
            FnKey::Closure(..) | FnKey::Sandbox(_) | FnKey::Plain(_) | FnKey::Ctfe(_) => {}
        }
        key
    }

    /// Persisted instances are already canonical or deliberately nominal
    /// (address-taken). Restoring them must preserve that distinction.
    pub(crate) fn fn_lookup_key(&self, key: FnKey) -> FnKey {
        if matches!(key, FnKey::Inst(..)) { return self.slot_key_form(key); }
        self.direct_lookup_key(key)
    }

    pub(crate) fn direct_lookup_key(&self, key: FnKey) -> FnKey {
        let key = self.slot_key_form(key);
        // A staged snapshot restores its exact recorded identity. Folding
        // again could request an executable const or a missing coroutine.
        if !self.staging && crate::lower::mono_fold::enabled() {
            crate::lower::mono_fold::canonicalize_fn_key(self, key)
        } else { key }
    }

    pub fn fn_id(&self, key: FnKey) -> u32 {
        self.direct_slot(self.direct_lookup_key(key))
    }

    pub(crate) fn direct_slot(&self, key: FnKey) -> u32 {
        self.normalized_id(key, SlotSource::Demand, &|_| None)
    }

    /// The store supplies the body. A later cache miss still builds it on demand.
    pub(crate) fn fn_id_for_stored_link(&self, key: FnKey) -> u32 {
        self.fn_id_with(key, SlotSource::Stored(None), &|_| None)
    }

    /// fn_id, where `staged` also finds keys named but not in the map yet (the startup image's
    /// staged identities): the slot a lookup after their commit would find, without committing.
    pub(crate) fn fn_id_with<S: Fn(&FnKey) -> Option<u32>>(&self, key: FnKey, source: SlotSource<'_>, staged: &S) -> u32 {
        self.normalized_id(self.fn_lookup_key(key), source, staged)
    }

    fn normalized_id<S: Fn(&FnKey) -> Option<u32>>(&self, key: FnKey, source: SlotSource<'_>, staged: &S) -> u32 {
        if self.staging {
            return self.fn_map.get(&key).or_else(|| staged(&key)).unwrap_or_else(|| self.create_named_slot(key, source));
        }
        if let Some(id) = lower_ahead_fn_id(self, &key) {
            return id;
        }
        self.canonical_slot(key, source, staged)
    }

    /// The slot of a key already normalized by fn_id_with. A helper's
    /// provisional keys have gone through the same normalization.
    pub(super) fn canonical_slot<S: Fn(&FnKey) -> Option<u32>>(&self, key: FnKey, source: SlotSource<'_>, staged: &S) -> u32 {
        if let Some(id) = self.fn_map.get(&key).or_else(|| staged(&key)) {
            return id;
        }
        if let Some(bridge) = self.hydrate.pool_bridge() {
            if !self.hydrate.runtime_missing() {
                if let Some(id) = bridge.prepared_key(self, &key) {
                    jit_obs().inc_keys_decoded(1);
                    return self.bind_pool_key(id, key);
                }
            }
        }
        // a tuple constructor as a fn item (`let f = Some; f(1)`, reified ctors): the
        // constructor shim, keyed by its fn pointer type
        if let FnKey::Inst(d, args) = &key {
            let k = self.prog.def(*d).kind;
            if matches!(k, crate::program::DefKind::Struct | crate::program::DefKind::Variant) {
                if let Some(sig) = self.tcx.ctor_sigs.get(d) {
                    // (instantiated and normalized like any fn signature: field types declared
                    // through projections are their concrete types)
                    let ps: Vec<TyId> = sig.params(&self.tcx.tys).iter().map(|p| self.tcx.normalize_erasing_late_bound_regions(&self.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.prog), self.tcx.tys.subst(*p, args))).collect();
                    let r = self.tcx.normalize_erasing_late_bound_regions(&self.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.prog), self.tcx.tys.subst(sig.ret, args));
                    let fp = self.tcx.tys.intern(TyKind::FnPtr(self.tcx.tys.mk_list(&ps), r, sig.header, 0));
                    let vi = if k == crate::program::DefKind::Variant { self.prog.def(*d).sub } else { 0 };
                    let id = self.fn_id_with(FnKey::Glue(GLUE_CTOR + vi, fp), source, staged);
                    self.fn_map.insert(crate::zone_alloc::kept_clone(&key), id);
                    return id;
                }
            }
        }
        self.create_named_slot(key, source)
    }

    /// Slot `id` runs under the name published before the frontend came (install_staging, stage_predecoded_hydrate): none is made here.
    pub(crate) fn keeps_live_name(&self, id: u32) -> bool {
        !self.hydrate.is_ready() && (!self.staging || id < self.hydrate.named_slots())
    }

    fn slot_name(&self, key: &FnKey) -> Arc<str> {
        let _keep = crate::zone_alloc::kept();
        if let FnKey::Inst(def, args) = key {
            // Only generic definitions can have more than one canonical instance.
            if !args.is_empty() && !self.staging && !self.prog.has_edit_versions() {
                let names = self.front.instance_names.get_or_init(|| crate::conc::MemoMap::with_bits(14));
                if let Some(name) = names.get(def) { return name; }
                let path = crate::lower::display_path(&self.prog, *def);
                return names.insert_first(*def, crate::zone_alloc::slots_with(|| Arc::from(path.as_str())));
            }
        }
        let name = fn_name(self, key);
        crate::zone_alloc::slots_with(|| Arc::from(name.as_str()))
    }

    pub(super) fn create_named_slot(&self, key: FnKey, source: SlotSource<'_>) -> u32 {
        // fn_create is a leaf lock: nothing under it waits for a query, the owner or a pump
        // (owner::Leaf). The slot's name is made before it, not under it.
        let name = match (source, &key) {
            (SlotSource::Stored(Some(name)), FnKey::Glue(g, _)) if is_drop_plan_glue(*g)
                && !self.staging && !self.prog.has_edit_versions() => {
                #[cfg(any(test, debug_assertions))]
                assert_eq!(name.as_ref(), crate::lower::drop_plan::plan_name(self, drop_plan_id(*g)));
                name.clone()
            }
            _ => self.slot_name(&key),
        };
        let mut create = self.fn_create.lock().unwrap_or_else(|e| e.into_inner());
        let _leaf = crate::owner::Leaf::enter();
        if let Some(id) = self.fn_map.get(&key) {
            return id;
        }
        self.fn_create_locked(key, name, &mut create)
    }

    /// The call table names a loader entry in a live session; replacements update its body
    /// word. Both cached Reloc::Slot calls and the permanent thunk take this same path.
    pub(super) unsafe fn init_slot_target(&self, id: u32, target: u64) {
        let table = self.slots.table(id);
        let body = self.slots.body(id);
        *(body as *mut u64) = target;
        if table != body {
            *(table as *mut u64) = if !self.aux {
                self.marked_thunk(id, body)
            } else {
                self.entry_thunk(id, &x64::thunk(body), false)
            };
        }
    }

    pub(super) fn marked_thunk(&self, id: u32, body: u64) -> u64 {
        crate::harness::reach::slot(id);
        let code = x64::entry_thunk(id, crate::harness::reach::TLS_ENTERED, self.env.tls_key, self.env.tls_slow, body);
        self.entry_thunk(id, &code, true)
    }

    /// Emits slot `id`'s entry thunk `code` and keeps where it lies (`entry_thunk_at`).
    pub(super) fn entry_thunk(&self, id: u32, code: &[u8], marked: bool) -> u64 {
        let at = self.emit_code(code, if marked { "relax::entry_mark" } else { "relax::entry" });
        let _k = crate::zone_alloc::kept();
        let mut v = self.entry_thunks.lock().unwrap_or_else(|e| e.into_inner());
        let k = v.partition_point(|e| e.0 < at);
        v.insert(k, (at, code.len() as u32, id, marked));
        at
    }

    /// The entry thunk holding `pc`: (slot, thunk start, marked: the live harness's entry mark).
    /// None while a slot's thunk is being recorded (a fault report does not wait).
    pub(crate) fn entry_thunk_at(&self, pc: u64) -> Option<(u32, u64, bool)> {
        let v = self.entry_thunks.try_lock().ok()?;
        let k = v.partition_point(|e| e.0 <= pc);
        v.get(k.wrapping_sub(1)).filter(|e| pc < e.0 + e.1 as u64).map(|e| (e.2, e.0, e.3))
    }

    /// Interpreted calls can stay on the interpreter stack, bypassing native entry thunks.
    pub(super) fn mark_interpreted(&self, id: u32, at: u64) {
        if crate::harness::live::enabled() && !self.aux && relax_codegen::interp::is_entry(at) {
            crate::harness::reach::slot(id);
            relax_codegen::interp::set_entry_mark(at, crate::harness::reach::TLS_ENTERED, id);
        }
    }

    /// fn_id's new slot `id` for `key` (the caller holds fn_create).
    fn fn_create_locked(&self, key: FnKey, name: Arc<str>, create: &mut LazySlotCode) -> u32 {
        let id = self.fns.len() as u32;
        let map_key = crate::zone_alloc::kept_clone(&key);
        let file = self.key_file(&key);
        let (stub_addr, stub_len) = if self.staging { (0, 0) } else { self.make_lazy_slot(id, create) };
        self.note_slot_identity(id, &key);
        self.front.slot_keys.insert(id, key);
        self.fns.push(Self::new_entry(&map_key, name, file, stub_addr, stub_len));
        if !self.staging && main_compile_log() { slot_note(&SLOT_BORN, id, |t| *t = wall_ns()); }
        if let Some(index) = self.reload_slots.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            index.insert(&map_key, id);
        }
        self.fn_map.insert(map_key, id);
        id
    }

    fn make_lazy_slot(&self, id: u32, create: &mut LazySlotCode) -> (u64, u32) {
        debug_assert_eq!(id as usize, self.fns.len());
        self.ensure_slots(id, 1);
        // A target walk needs distinct function addresses for static
        // relocations. Only the receiver emits callable thunks and stubs.
        if self.cache_target_only { return (0, 0); }
        let stub_addr = self.slots.stub(id);
        let len = if self.prog.session.options.no_codegen {
            // The precompiled pools already hold this slot's thunk and stub.
            x64::stub(id, self.lazy_entry).len() as u32
        } else {
            if id as usize >= create.end {
                // Amortize the two instruction-cache syncs without touching any more pages
                // than this slot alone needs. The two arrays can have different offsets.
                let page = os::mem::page_size() as usize;
                let fit = |addr: u64, size| (page - addr as usize % page) / size;
                let (seg, ix) = relax_backend::rir::SlotTable::locate(id);
                let run = (relax_backend::rir::SlotTable::seg_slots(seg) - ix)
                    .min(fit(stub_addr, STUB_SIZE)).min(fit(self.slots.thunk(id), THUNK_SIZE)).max(1);
                let templates = x64::SlotTemplates::new(self.lazy_entry);
                if self.immutable_dispatch() {
                    self.fill_pool_slots(id, run, &relax_pool_wire::NeverCancel).unwrap_or_else(|e| panic!("slot {id}'s code: {e}"));
                } else {
                    // SAFETY: fn_create owns the unpublished suffix. Both ranges stay within
                    // the segment and the pages committed by ensure_slots for this id.
                    unsafe { Self::fill_slot_code(&self.slots, &templates, id, run) };
                }
                create.stub_len = [templates.stub_len(0) as u32, templates.stub_len(1) as u32];
                create.end = id as usize + run;
            }
            create.stub_len[usize::from(id != 0)]
        };
        if self.immutable_dispatch() {
            self.publish_pool_slots(id, 1, &relax_pool_wire::NeverCancel).unwrap_or_else(|e| panic!("slot {id}'s entry: {e}"));
        } else {
            // SAFETY: only id's table words are committed and about to be published.
            unsafe { self.init_slot_target(id, stub_addr) };
        }
        (stub_addr, len)
    }

    /// The caller owns a committed, unpublished run in one slot segment.
    unsafe fn fill_slot_code(slots: &relax_backend::rir::SlotTable, templates: &x64::SlotTemplates, lo: u32, n: usize) {
        os::mem::fill_code(slots.stub(lo), n * STUB_SIZE, |buf| {
            for (i, dest) in buf.chunks_exact_mut(STUB_SIZE).enumerate() {
                templates.write_stub(lo + i as u32, dest);
            }
        });
        let table = slots.table(lo);
        let stride = slots.table_stride();
        os::mem::fill_code(slots.thunk(lo), n * THUNK_SIZE, |buf| {
            for (i, dest) in buf.chunks_exact_mut(THUNK_SIZE).enumerate() {
                templates.write_thunk(table + i as u64 * stride, dest);
            }
        });
    }

    pub(super) fn exec_context(&self, demand: bool) -> relax_codegen::exec_census::Context {
        relax_codegen::exec_census::Context::new(self.front.census_id, demand)
    }

    pub(super) fn exec_event(&self, id: u32, event: &str) {
        relax_codegen::exec_census::note(self.front.census_id, id, event);
    }

    /// Body ownership follows FnEntry::file (including closures), never the
    /// call site's file. Synthesized glue has no authored body.
    pub(super) fn exec_note(&self, id: u32, bit: u32) {
        if !self.prog.session.runtime.profile { return; }
        let f = &self.fns[id as usize];
        match f.key() {
            FnKey::Inst(d, _) if matches!(self.prog.def(*d).kind,
                DefKind::Fn | DefKind::AssocFn | DefKind::Const | DefKind::AssocConst | DefKind::Static) => {}
            FnKey::Closure(..) => {}
            // Foreign declarations and synthesized constructors/glue have no
            // authored executable body in this file.
            _ => return,
        }
        if let Some(file) = self.prog.exec_profile_file(f.file) { file.note(bit); }
    }

    /// The source file of a slot keyed `key` (0: none).
    pub(crate) fn key_file(&self, key: &FnKey) -> u32 {
        key.source_file(&self.prog, &self.fns)
    }

    /// A live session can patch slot `id`'s body: its source is a file the session watches (an
    /// own type's drop glue: the type's file).
    pub(super) fn patchable(&self, id: u32) -> bool {
        self.fns[id as usize].key().patchable(&self.prog, &self.tcx, &self.fns)
    }

    /// Whether a caller may keep a fact read from slot `id`'s body `f` (`FnKey::replaceable`).
    pub(super) fn stable_body(&self, id: u32, f: &relax_backend::rir::Func) -> bool {
        !self.session.options.live || !self.fns[id as usize].key().replaceable(f, &self.prog, &self.tcx, &self.fns)
    }

    /// A diagnostic can borrow a checked name directly from the pinned page.
    /// Fault writers use only the resident name through `FnEntry::name`.
    pub fn display_name(&self, id: u32) -> std::borrow::Cow<'_, str> {
        use std::borrow::Cow;
        if (id as usize) < self.fns.len() {
            let f = &self.fns[id as usize];
            if f.is_name_pending(Ordering::Acquire) {
                return self.hydrate.pool_bridge().and_then(|b| b.slot_name(id))
                    .filter(|n| !n.is_empty()).unwrap_or(Cow::Borrowed("<unnamed>"));
            }
            if let Some(name) = &f.name { return Cow::Borrowed(name); }
        }
        match pool_demand::slot_diag_name(&self.hydrate, id) {
            Some(name) => Cow::Owned(name.to_string()),
            None => Cow::Borrowed("<unnamed>"),
        }
    }

    /// Before a mapped pool slot first gets code, copy its name out of the frozen page, so the
    /// fault handler names every slot that can run. Only the owner writes a slot's name, once.
    pub(crate) fn name_pool_slots(&mut self, ids: impl IntoIterator<Item = u32>) -> Result<(), &'static str> {
        for id in ids {
            let f = &mut self.fns[id as usize];
            if !f.is_name_pending(Ordering::Acquire) { continue; }
            let bridge = self.hydrate.pool_bridge().ok_or("missing pool namespace")?;
            let name = bridge.slot_name(id).ok_or("invalid pool slot name")?;
            f.name = (!name.is_empty()).then(|| crate::zone_alloc::slots_with(|| Arc::from(name)));
            f.set_name_pending(false, Ordering::Release);
        }
        Ok(())
    }

    /// The desktop image window may extend beyond the first frame.
    pub(crate) fn startup_installs(&self) -> &[u32] {
        let end = ORDER_PRESENT_LEN.load(Ordering::Acquire).min(ORDER_AT_PRESENT.load(Ordering::Acquire))
            .min(self.start_order.len());
        self.start_order.get(self.pool_order_len..end).unwrap_or_default()
    }

    /// A new slot's entry: no code yet (its table word points at its lazy stub `stub_addr`).
    pub(super) fn new_entry(key: &FnKey, name: impl Into<Arc<str>>, file: u32, stub_addr: u64, stub_len: u32) -> FnEntry {
        // Generated glue and sandbox entries are conservatively not local-linkage. A
        // definition's own entry/export markers are read only by single_ref (declared_entry):
        // most slots (the startup image's thousands) are never asked.
        let entry_ref = matches!(key, FnKey::Shim(_) | FnKey::Glue(..) | FnKey::Sandbox(_) | FnKey::Plain(_) | FnKey::Ctfe(_)) && !matches!(key, FnKey::Glue(GLUE_UNNAMED, _));
        // The entry's type arguments must survive a front rebuild.
        let (key, name) = crate::zone_alloc::slots_with(|| (key.clone(), name.into()));
        FnEntry::new_slot(key, (!name.is_empty()).then_some(name), file, stub_addr, stub_len, entry_ref)
    }

    fn note_slot_identity(&self, id: u32, key: &FnKey) {
        if self.staging { return; }
        if relax_codegen::exec_census::active() {
            let mut owner = key;
            while let FnKey::Closure(_, _, parent) | FnKey::Sandbox(parent) | FnKey::Plain(parent) | FnKey::Ctfe(parent) = owner {
                if *parent as usize >= self.fns.len() { break; }
                owner = self.fns[*parent as usize].key();
            }
            let mut meta = if let FnKey::Inst(d, _) = owner {
                exec_metadata(&self.prog, *d, format!("{} [slot={id}]", fn_name(self, key)))
            } else {
                relax_codegen::exec_census::Metadata { name: fn_name(self, key), krate: "<generated>".into(), module: "<generated>".into(), initializer: "" }
            };
            if !matches!(key, FnKey::Inst(..)) { meta.initializer = ""; }
            let instance = match key { FnKey::Inst(d, a) => Some((d.0, a.iter().map(|t| t.0).collect())), _ => None };
            relax_codegen::exec_census::register(self.front.census_id, Some(id), instance, meta);
        }
        if crate::why::enabled() {
            if let FnKey::Inst(d, _) = key {
                let cause = self.prog.why_def(*d, "fn-demand");
                crate::why::event("fn-demand", &cause.file, cause.line, &cause.symbol, None);
            }
        }
    }

    /// No-codegen mode: the unit's window of the precompiled slot pools, (first global slot,
    /// slots), installed as its segment 0 at the first call (an auxiliary unit -- the proc-macro
    /// world -- takes NC_AUX_SLOTS, a program's unit the largest free range less that), so units live at the
    /// same time (a macro world rebuilt under a running program) never share a slot's word.
    pub(super) fn nc_window(&self) -> (u32, u32) {
        *self.nc_window.get_or_init(|| {
            #[cfg(all(target_arch = "aarch64", target_vendor = "apple"))]
            {
                let (off, len) = nc_window_take(self.aux).unwrap_or_else(|| panic!("relax run: no-codegen mode: no free window of the precompiled thunk pool for a {} unit", if self.aux { "macro world" } else { "program" }));
                let g = static_glue::glue();
                let tier = os::mem::alloc_rw(len as usize * TIER_REC);
                let at = |base: u64| base + off as u64 * NC_STRIDE as u64;
                self.slots.install(0, at(g.thunks), at(g.stubs), g.table + off as u64 * 8, tier);
                nc_window_owner(off, self as *const Unit as usize);
                if crate::run::VERBOSE.load(Ordering::Relaxed) {
                    eprintln!("relax no-codegen: {} unit takes slots {}..{} of the precompiled pool", if self.aux { "macro world" } else { "program" }, off, off + len);
                }
                (off, len)
            }
            #[cfg(not(all(target_arch = "aarch64", target_vendor = "apple")))]
            unreachable!("no-codegen mode is arm64 Apple only")
        })
    }

    /// Makes slots `first..first + n` usable (the caller holds `fn_create`): reserves the
    /// segments that do not exist yet, and commits their entries' memory where the OS commits on
    /// demand (Windows). The ids are u32; the only limit below that is address space.
    pub(super) fn ensure_slots(&self, first: u32, n: usize) {
        let last = first as u64 + n as u64 - 1;
        if last > u32::MAX as u64 {
            panic!("more than 4 billion function instances");
        }
        let (last_seg, _) = relax_backend::rir::SlotTable::locate(last as u32);
        // no-codegen: segment 0 is the unit's window of the precompiled pools
        if self.prog.session.options.no_codegen {
            let (_, len) = self.nc_window();
            if last_seg > 0 || last >= len as u64 {
                panic!("relax run: no-codegen mode: more than {} function slots (this unit's window of the precompiled thunk pool)", len);
            }
            return;
        }
        for seg in 0..=last_seg {
            if self.slots.has_seg(seg) {
                continue;
            }
            let count = relax_backend::rir::SlotTable::seg_slots(seg);
            let (thunk, stub, table) = if self.prog.ptr_bytes == 4 {
                // the 32-bit web target: thunks are what function pointers name, so thunks, stubs,
                // table words and tier records all live in the program's 4 GB window
                let code = count * (THUNK_SIZE + STUB_SIZE);
                let base = crate::web32::reserve_slots(code, count * (self.slots.table_stride() as usize + TIER_REC));
                (base, base + (count * THUNK_SIZE) as u64, base + code as u64)
            } else {
                // the thunks are in the unit's code area, so calls reach them with a direct branch
                // and their heads reach the code (calls.DESIGN.md); the lazy stubs, table words and
                // tier records are a reservation of their own
                let thunk = self.code_bump(WIN_THUNKS, (count * THUNK_SIZE) as u64, 1 << 16);
                if perf_map_on() {
                    perf_map(thunk, count * THUNK_SIZE, &format!("relax::thunks (segment {})", seg));
                }
                let code = count * STUB_SIZE;
                let stub = os::mem::reserve(code, count * (self.slots.table_stride() as usize + TIER_REC));
                (thunk, stub, stub + code as u64)
            };
            let tier = table + count as u64 * self.slots.table_stride();
            self.slots.install(seg, thunk, stub, table, tier);
        }
        let mut id = first as u64;
        while id <= last {
            let (seg, ix) = relax_backend::rir::SlotTable::locate(id as u32);
            let run = (relax_backend::rir::SlotTable::seg_slots(seg) - ix).min((last - id + 1) as usize) as u64;
            let id32 = id as u32;
            os::mem::commit(self.slots.thunk(id32), (run * THUNK_SIZE as u64) as usize);
            os::mem::commit(self.slots.stub(id32), (run * STUB_SIZE as u64) as usize);
            os::mem::commit(self.slots.table(id32), (run * self.slots.table_stride()) as usize);
            os::mem::commit(self.slots.tier(id32), (run * TIER_REC as u64) as usize);
            id += run;
        }
    }

    /// Fill a fresh image's unpublished slot code. Only after every worker
    /// joins and the complete regions are synced can new_pool_slots_with
    /// consume the ready prefix and publish its table and body words.
    pub(crate) fn prepare_pool_slot_code(&mut self, n: usize, cancel: &dyn relax_pool_wire::Cancel) -> Result<(), String> {
        use relax_backend::rir::{self, SlotTable};
        if n < 1024 || self.cache_target_only || crate::harness::live::enabled() { return Ok(()); }
        if self.staging || !self.immutable_dispatch() || self.prog.ptr_bytes != 8 || self.prog.session.options.no_codegen
            || self.slots.has_callable_hook() || self.fns.len() != 0 || u32::try_from(n).is_err()
        { return Err("unsupported image slot configuration".into()); }
        check_pool_caps(os::mem::code_mem_caps()).map_err(|e| e.to_string())?;
        let mut create = self.fn_create.lock().unwrap_or_else(|e| e.into_inner());
        if create.end != 0 { return Err("image needs a fresh slot table".into()); }
        if cancel.cancelled() { return Err(os::mem::CodeMemError::Cancelled.to_string()); }
        self.ensure_slots(0, n);
        let slots = &*self.slots;
        let templates = x64::SlotTemplates::new(self.lazy_entry);
        #[cfg(not(target_arch = "aarch64"))]
        let (thunk, fields) = {
            let (bytes, field) = x64::immutable_thunk(rir::Reloc::Body(0), x64::DispatchForm::Pool);
            (bytes, [field])
        };
        #[cfg(target_arch = "aarch64")]
        let (thunk, fields) = x64::immutable_thunk(rir::Reloc::Body(0), x64::DispatchForm::Pool, x64::ReceiverSync::Isb);
        if fields.is_empty() || fields.iter().any(|r| r.target != rir::Reloc::Body(0)) {
            return Err("invalid image thunk relocation".into());
        }
        let mut spans = Vec::new();
        // The receiver and all its callers belong to this same publication.
        #[cfg(target_arch = "aarch64")]
        let receiver = {
            #[cfg(all(target_os = "macos", not(relax), not(feature = "makepados")))]
            let epoch = if !crate::web32::on() && self.env.tls_slow != 0 {
                x64::AppleEpochReceiver::new(self.env.tls_key, TLS_SYNC_EPOCH, os::mem::code_sync_epoch_addr())
                    .map(|r| r.code().to_vec())
            } else { None };
            #[cfg(not(all(target_os = "macos", not(relax), not(feature = "makepados"))))]
            let epoch: Option<Vec<u8>> = None;
            let code = epoch.unwrap_or_else(x64::isb_receiver);
            if let Some(at) = self.try_code_bump(WIN_GLUE, code.len() as u64, 16) {
                // SAFETY: this fresh glue range is private until the sync below.
                unsafe { os::mem::try_write_code(at, &code) }.map_err(|e| e.to_string())?;
                spans.push((at, code.len()));
                Some(at..at + code.len() as u64)
            } else { None }
        };
        let workers = crate::cache::image_workers().clamp(1, 6);
        let mut done = 0;
        while done < n {
            if cancel.cancelled() { return Err(os::mem::CodeMemError::Cancelled.to_string()); }
            let first = done as u32;
            let (seg, ix) = SlotTable::locate(first);
            let run = (SlotTable::seg_slots(seg) - ix).min(n - done);
            let stubs = (slots.stub(first), run * STUB_SIZE);
            let thunks = (slots.thunk(first), run * THUNK_SIZE);
            // Instantiate the backend template once per segment. The +12
            // `b` and +24 literal are write_receiver_thunk's two fields.
            // Checking both ends proves reach for every aligned thunk.
            #[cfg(target_arch = "aarch64")]
            let shared = receiver.as_ref().and_then(|r| {
                let mut bytes = [0; THUNK_SIZE];
                let last = thunks.0 + (thunks.1 - THUNK_SIZE) as u64;
                (rir::branch_reaches(rir::RelocKind::A64Branch26, last + 12, r.start)
                    && x64::write_receiver_thunk(thunks.0, slots.body(first), r.start, &mut bytes))
                    .then_some((bytes, r.start))
            });
            let fill = |offset: usize, count: usize| -> Result<(), String> {
                let lo = first + offset as u32;
                let (base, word) = (slots.thunk(lo), slots.body(lo));
                let mut linked = Ok(());
                // SAFETY: each job owns disjoint subranges of both committed
                // arrays in one segment. No code in either is callable yet.
                unsafe {
                    os::mem::try_fill_code(slots.stub(lo), count * STUB_SIZE, |buf| {
                        for (i, dst) in buf.chunks_exact_mut(STUB_SIZE).enumerate() {
                            templates.write_stub(lo + i as u32, dst);
                        }
                    }).map_err(|e| e.to_string())?;
                    os::mem::try_fill_code(base, count * THUNK_SIZE, |buf| {
                        for (i, dst) in buf.chunks_exact_mut(THUNK_SIZE).enumerate() {
                            let at = base + (i * THUNK_SIZE) as u64;
                            let body = word + i as u64 * slots.table_stride();
                            #[cfg(target_arch = "aarch64")]
                            if let Some((bytes, target)) = &shared {
                                dst.copy_from_slice(bytes);
                                let branch = 0x1400_0000 | (target.wrapping_sub(at + 12) >> 2) as u32 & 0x03FF_FFFF;
                                dst[12..16].copy_from_slice(&branch.to_le_bytes());
                                dst[24..32].copy_from_slice(&body.to_le_bytes());
                                continue;
                            }
                            dst.copy_from_slice(&thunk);
                            linked = rir::link(dst, at, &fields, &|_| body);
                            if linked.is_err() { return; }
                        }
                    }).map_err(|e| e.to_string())?;
                }
                linked
            };
            let per = run.div_ceil(workers);
            crate::pool::scope(|scope| {
                let fill = &fill;
                let jobs: Vec<_> = (per..run).step_by(per).map(|i| {
                    scope.spawn(move || fill(i, per.min(run - i)))
                }).collect();
                let mut result = fill(0, per);
                for job in jobs {
                    result = result.and(job.join().map_err(|_| "image slot worker panicked")?);
                }
                result
            })?;
            spans.extend([thunks, stubs]);
            done += run;
        }
        // SAFETY: all writers have joined. Each complete committed code
        // region is readable and still private to this unit.
        unsafe { os::mem::try_sync_icache_all(&code_mem::joined_spans(&spans), cancel) }.map_err(|e| e.to_string())?;
        if cancel.cancelled() { return Err(os::mem::CodeMemError::Cancelled.to_string()); }
        #[cfg(target_arch = "aarch64")]
        if let Some(r) = receiver {
            let _kept = crate::zone_alloc::kept();
            self.thunk_receivers.lock().unwrap_or_else(|e| e.into_inner()).push(r);
        }
        create.stub_len = [templates.stub_len(0) as u32, templates.stub_len(1) as u32];
        create.end = n;
        Ok(())
    }

    /// `n` new slots in one go, ids `first..first + n` (the startup image's, cache/image.rs):
    /// lazy stubs, no identity yet (GLUE_UNNAMED until `name_slot`, for good when the key does not decode). Returns `first`.
    #[cfg(test)]
    pub(crate) fn new_slots(&self, n: usize) -> u32 {
        self.new_slots_timed(n).0
    }

    /// new_slots, with where its wall time went (RELAX_BOOT_TRACE): the slot memory, the stubs
    /// and thunks, the entries (ns), and whether the entries were written in parallel.
    pub(crate) fn new_slots_timed(&self, n: usize) -> (u32, [u64; 3], bool) {
        self.new_slots_with_names(n, |_| "")
    }

    /// Fault reporting reads names even before hydration. Initialize them
    /// alongside the entries, before the table becomes visible to readers.
    pub(crate) fn new_slots_with_names<'a>(&self, n: usize, name: impl Fn(usize) -> &'a str + Sync) -> (u32, [u64; 3], bool) {
        if self.immutable_dispatch() {
            return self.new_pool_slots_with(n, |i| Some(name(i)).filter(|s| !s.is_empty()).map(Arc::from), false, &relax_pool_wire::NeverCancel)
                .unwrap_or_else(|e| panic!("{n} pool slots: {e}"));
        }
        let create = self.fn_create.lock().unwrap_or_else(|e| e.into_inner());
        let first = self.fns.len() as u32;
        if n == 0 {
            return (first, [0; 3], false);
        }
        let t0 = crate::jit::wall_ns();
        self.ensure_slots(first, n);
        let t1 = crate::jit::wall_ns();
        let templates = x64::SlotTemplates::new(self.lazy_entry);
        if !self.prog.session.options.no_codegen { unsafe {
            // SAFETY: each span is wholly within one committed segment.
            // Workers own disjoint stubs and thunks until the scope joins.
            let mut id = (first as usize).max(create.end);
            while id < first as usize + n {
                let (seg, ix) = relax_backend::rir::SlotTable::locate(id as u32);
                let run = (relax_backend::rir::SlotTable::seg_slots(seg) - ix).min(first as usize + n - id);
                let id0 = id as u32;
                let slots = &self.slots;
                let workers = if run >= 1024 { crate::cache::image_workers() } else { 1 };
                // each worker writes and flushes its own span of the stubs and thunks: the
                // instruction cache flush (and the code pages' first touch) of a large run is
                // most of the time, and it parallelises with the writes
                let span = |lo, n| Self::fill_slot_code(slots, &templates, lo, n);
                if workers == 1 {
                    span(id0, run);
                } else {
                    let per = run.div_ceil(workers);
                    crate::pool::scope(|scope| {
                        for lo in (0..run).step_by(per) {
                            let span = &span;
                            scope.spawn(move || span(id0 + lo as u32, per.min(run - lo)));
                        }
                    });
                }
                id += run;
            }
        } }
        let t2 = crate::jit::wall_ns();
        let _slots = crate::zone_alloc::slots();
        let entry = |id: u32, target| {
            let s = name((id - first) as usize);
            FnEntry::new_slot(unnamed_key(), (!s.is_empty()).then(|| s.into()), 0, target, templates.stub_len(id) as u32, false)
        };
        // Contiguous runs of slots: (first id, end id, table, stub). When every run's table is
        // its body (no loader thunks), workers write the table words and entries of whole
        // spans in parallel, each faulting in its own pages.
        let mut segs: Vec<(u32, u32, u64, u64)> = Vec::new();
        let mut direct = true;
        let (mut id, mut remaining) = (first, n);
        while remaining != 0 {
            let (seg, ix) = relax_backend::rir::SlotTable::locate(id);
            let run = remaining.min(relax_backend::rir::SlotTable::seg_slots(seg) - ix);
            let table = self.slots.table(id);
            direct &= table == self.slots.body(id);
            segs.push((id, id + run as u32, table, self.slots.stub(id)));
            id += run as u32;
            remaining -= run;
        }
        let workers = if n >= 4096 { crate::cache::image_workers() } else { 1 };
        if direct && workers > 1 {
            let segs = &segs[..];
            let at = self.fns.extend_par(n, workers, |i| {
                let id = i as u32;
                let &(start, _, table, stub) = segs.iter().find(|s| id < s.1).unwrap();
                let k = (id - start) as u64;
                let target = stub + k * STUB_SIZE as u64;
                unsafe { (table as *mut u64).add(k as usize).write(target) };
                entry(id, target)
            });
            debug_assert_eq!(at, first as usize);
            return (first, [t1 - t0, t2 - t1, crate::jit::wall_ns() - t2], true);
        }
        // (the entries' memory mapped in one go: thousands of them)
        self.fns.reserve(first as usize + n, |p, len| os::mem::prefault(p as u64, len));
        let mut id = first;
        let mut remaining = n;
        while remaining != 0 {
            let (seg, ix) = relax_backend::rir::SlotTable::locate(id);
            let run = remaining.min(relax_backend::rir::SlotTable::seg_slots(seg) - ix);
            let table = self.slots.table(id);
            let stub = self.slots.stub(id);
            if table == self.slots.body(id) {
                for i in 0..run {
                    let target = stub + (i * STUB_SIZE) as u64;
                    unsafe { (table as *mut u64).add(i).write(target) };
                    self.fns.push(entry(id + i as u32, target));
                }
            } else {
                for i in 0..run {
                    let target = stub + (i * STUB_SIZE) as u64;
                    unsafe { self.init_slot_target(id + i as u32, target) };
                    self.fns.push(entry(id + i as u32, target));
                }
            }
            id += run as u32;
            remaining -= run;
        }
        (first, [t1 - t0, t2 - t1, crate::jit::wall_ns() - t2], false)
    }

    pub(crate) fn published_slot_key(&self, id: u32) -> Option<FnKey> {
        self.front.slot_keys.get(&id)
    }

    /// Names slot `id` (made by `new_slots`) `key` (on the owner thread): its name, file, the map.
    /// False when another slot has that key already: this one keeps it as a second slot of the
    /// function (its code and callers stay; the reload index finds both), the map the first.
    /// Names slot `id` by `key`, its name given (None: fn_name's).
    pub(crate) fn name_slot_as(&mut self, id: u32, key: FnKey, name: Option<&str>) -> bool {
        let mut slot = self.predecode_slot(id, key, name);
        if !self.staging && !self.hydrate.is_ready() {
            return self.commit_predecoded_hydrate(&mut slot);
        }
        self.commit_predecoded(std::slice::from_mut(&mut slot)) == 0
    }

    pub(crate) fn predecode_slot(&self, id: u32, key: FnKey, cached_name: Option<&str>) -> PredecodedSlot {
        let _slots = crate::zone_alloc::slots();
        self.predecode_in_slots(id, key, cached_name)
    }

    /// The caller holds the unit-lifetime slot allocation phase.
    pub(crate) fn predecode_in_slots(&self, id: u32, key: FnKey, cached_name: Option<&str>) -> PredecodedSlot {
        self.predecode_in_slots_with(id, key, cached_name, &mut String::new())
    }

    /// `predecode_in_slots` naming the slot in `name_buf`, a scratch buffer its caller keeps
    /// (crate::lower::fn_name_into): one allocation per slot for its name.
    pub(crate) fn predecode_in_slots_with(&self, id: u32, key: FnKey, cached_name: Option<&str>, name_buf: &mut String) -> PredecodedSlot {
        let front_key = self.slot_key_form(key);
        let name = match cached_name {
            _ if self.keeps_live_name(id) => "",
            Some(name) => name,
            None => { crate::lower::fn_name_into(self, &front_key, name_buf); name_buf.as_str() }
        };
        let (slot_key, name) = (front_key.clone(), if name.is_empty() { Arc::default() } else { Arc::from(name) });
        let map_key = crate::zone_alloc::kept_clone(&front_key);
        let file = self.key_file(&front_key);
        let hash = crate::conc::MemoMap::<FnKey, u32>::hash_key(&slot_key);
        PredecodedSlot { id, slot_key, map_key, front_key, name, file, hash }
    }

    /// Name the slot when visited, including during recursive image decode. The maps
    /// are published later, in this same visit order.
    pub(crate) fn stage_predecoded(&mut self, slot: &mut PredecodedSlot) {
        // The owner is the sole writer to this slot's identity.
        unsafe { self.stage_predecoded_shared(slot); }
    }

    /// The fault handler may be reading the snapshot's name. Borrow only the two
    /// fields being installed, even when the owner stages this slot serially.
    unsafe fn stage_predecoded_hydrate(&self, slot: &mut PredecodedSlot) {
        let f = self.fns.element_ptr(slot.id as usize);
        (*f).meta_mut().key = std::mem::replace(&mut slot.slot_key, unnamed_key());
        (*f).file = slot.file;
    }

    fn commit_predecoded_hydrate(&mut self, slot: &mut PredecodedSlot) -> bool {
        unsafe { self.stage_predecoded_hydrate(slot); }
        self.commit_staged(std::slice::from_mut(slot)).0 == 0
    }

    /// `stage_predecoded` through a shared reference, for the startup image's helper threads.
    /// SAFETY: the caller holds the unit exclusively for the call's duration (the owner waits
    /// for its helpers) and no two calls name one slot.
    pub(crate) unsafe fn stage_predecoded_shared(&self, slot: &mut PredecodedSlot) {
        if !self.staging && !self.hydrate.is_ready() {
            return self.stage_predecoded_hydrate(slot);
        }
        let f = &mut *self.fns.element_ptr(slot.id as usize);
        f.meta_mut().key = std::mem::replace(&mut slot.slot_key, unnamed_key());
        f.name = Some(std::mem::take(&mut slot.name)).filter(|n| !n.is_empty());
        f.file = slot.file;
    }

    /// Commits a run of worker-decoded keys in image order. Equal keys share a stripe,
    /// so their first slot wins even when different stripes are published in parallel.
    pub(crate) fn commit_predecoded(&mut self, slots: &mut [PredecodedSlot]) -> usize {
        self.commit_predecoded_inner(slots, false).0
    }

    pub(crate) fn commit_staged(&mut self, slots: &mut [PredecodedSlot]) -> (usize, bool) {
        self.commit_predecoded_inner(slots, true)
    }

    fn commit_predecoded_inner(&mut self, slots: &mut [PredecodedSlot], staged: bool) -> (usize, bool) {
        let Some(max_id) = slots.iter().map(|s| s.id).max() else { return (0, false) };
        let tracing = !self.staging && (relax_codegen::exec_census::active() || crate::why::enabled());
        if tracing {
            for s in slots.iter() {
                self.note_slot_identity(s.id, if staged { self.fns[s.id as usize].key() } else { &s.slot_key });
            }
        }
        let worker_hook = self.hydrate.worker_hook();
        let hook = worker_hook.as_deref();
        // reserve_for_par's allocation threads have no schedule hook. During hydration
        // allocate the directory on the hydrator, before the two scheduled commit waves.
        let reserve_workers = if slots.len() >= 1024 && hook.is_none() { crate::cache::image_workers() } else { 1 };
        let keys = self.front.slot_keys.for_write();
        keys.reserve_for_par((max_id as usize).saturating_add(1), reserve_workers);
        let parallel;
        let duplicates = {
            let _create = self.fn_create.lock().unwrap_or_else(|e| e.into_inner());
            let _leaf = crate::owner::Leaf::enter();
            let mut index = self.reload_slots.lock().unwrap_or_else(|e| e.into_inner());
            if !staged {
                for s in slots.iter_mut() {
                    let f = &mut self.fns[s.id as usize];
                    f.meta_mut().key = std::mem::replace(&mut s.slot_key, unnamed_key());
                    f.name = Some(std::mem::take(&mut s.name)).filter(|n| !n.is_empty());
                    f.file = s.file;
                }
            }
            let map = &self.fn_map;
            parallel = slots.len() >= 1024 && index.is_none() && !tracing && disjoint_named_slots(slots, max_id);
            if parallel {
                let workers = crate::cache::image_workers();
                let width = slots.len().div_ceil(workers);
                let stripes = map.stripe_count();
                // Phase 1: each worker names its part's slots and sorts their map entries by
                // stripe, keeping image order within a stripe.
                let chunks = std::thread::scope(|scope| {
                    let handles: Vec<_> = slots.chunks_mut(width).map(|part| scope.spawn(move || {
                        if let Some(start) = hook { start(); }
                        let cap = (part.len() / stripes).saturating_add(32);
                        let mut by_stripe: Vec<Vec<_>> = (0..stripes).map(|_| Vec::with_capacity(cap)).collect();
                        for s in part {
                            let key = std::mem::replace(&mut s.front_key, unnamed_key());
                            // The cells are reserved, the owner holds fn_create, and IDs are disjoint.
                            unsafe { keys.insert_disjoint(s.id, key); }
                            by_stripe[map.stripe_of(s.hash)].push((s.hash, std::mem::replace(&mut s.map_key, unnamed_key()), s.id));
                        }
                        by_stripe
                    })).collect();
                    handles.into_iter().map(|h| h.join().unwrap()).collect::<Vec<_>>()
                });
                // Phase 2: stripe s gathers its parts in chunk (image) order, so equal keys
                // (one stripe) keep their first slot. Each worker takes a contiguous range of
                // stripes, which are contiguous ranges of buckets: no two workers write one
                // cache line or page of the bucket array.
                let mut groups: Vec<Vec<Vec<_>>> = (0..stripes).map(|_| Vec::with_capacity(chunks.len())).collect();
                for chunk in chunks {
                    for (dst, part) in groups.iter_mut().zip(chunk) { dst.push(part); }
                }
                let per = stripes.div_ceil(workers.min(stripes).max(1));
                let mut ranges = Vec::new();
                let mut rest = groups.into_iter().enumerate();
                loop {
                    let range: Vec<_> = rest.by_ref().take(per).collect();
                    if range.is_empty() { break; }
                    ranges.push(range);
                }
                std::thread::scope(|scope| {
                    let handles: Vec<_> = ranges.into_iter().map(|range| scope.spawn(move || {
                        if let Some(start) = hook { start(); }
                        range.into_iter().map(|(stripe, parts)| map.insert_batch_stripe_hashed(stripe, parts.into_iter().flatten())).sum::<usize>()
                    })).collect();
                    handles.into_iter().map(|h| h.join().unwrap()).sum()
                })
            } else {
                let mut dup = 0;
                for s in slots.iter_mut() {
                    if let Some(index) = index.as_mut() { index.insert(self.fns[s.id as usize].key(), s.id); }
                    keys.insert(s.id, std::mem::replace(&mut s.front_key, unnamed_key()));
                    dup += usize::from(!map.insert_if_absent_hashed(s.hash, std::mem::replace(&mut s.map_key, unnamed_key()), s.id));
                }
                dup
            }
        };
        (duplicates, parallel)
    }

    /// SPCS (lower/shape.rs): the slot whose code slot `id` runs: its exemplar while it is an
    /// alias, else itself.
    pub fn resolve_alias(&self, id: u32) -> u32 {
        if (id as usize) < self.fns.len() { self.fns[id as usize].alias_of().unwrap_or(id) } else { id }
    }

    /// Only reload-immutable exemplars can lend their thunk. A caller may already have
    /// loaded that address when a patch changes what the thunk dispatches to.
    pub(crate) fn alias_may_use_thunk(&self, phys: u32) -> bool {
        let live = self.prog.session.options.live || crate::layout::LIVE_SESSION.load(Ordering::Relaxed);
        if !live { return true; }
        match self.fns[phys as usize].key() {
            FnKey::Inst(d, args) => self.prog.def(*d).krate == self.core_crate
                && args.iter().all(|&t| crate::lower::mono_fold::is_fold_safe_ty(self, t)),
            _ => false,
        }
    }

    fn alias_word(&self, phys: u32, target: u64) -> u64 {
        let code = self.fns[phys as usize].code;
        if target != code && self.alias_may_use_thunk(phys) { self.slots.thunk(phys) } else { code }
    }

    /// SPCS: slot `logical` runs exemplar `phys`'s code from now on, through its own slot word
    /// (its thunk and entry stay its own). It owns no code: `code_len` 0, no pc map, no code
    /// tables entry, and its `code` is its own lazy stub (never the exemplar's address, which goes
    /// stale as the exemplar tiers up or retires code), or the copy a slab has for it
    /// (`adopt_slab_alias`). Owner thread.
    pub(crate) fn attach_alias(&mut self, logical: u32, phys: u32) {
        flush_link_code();
        self.name_pool_slots([logical]).expect("validated pool alias name");
        let word = self.alias_word(phys, SlotWord::of(&self.slots, phys).load(Ordering::SeqCst));
        self.note_alias(logical, phys, self.slots.stub(logical));
        // the session's install order (the manifest and its startup image), as a first install
        // of code is: a warm launch prelinks the alias with its exemplar (cache/image.rs)
        if !self.aux && self.fns[logical as usize].patch_gen() == 0 && !matches!(*self.fns[logical as usize].key(), FnKey::Ctfe(_)) {
            order_install(self, logical);
        }
        SlotWord::of(&self.slots, logical).store(word, Ordering::SeqCst);
    }

    fn note_alias(&mut self, logical: u32, phys: u32, code: u64) {
        debug_assert!(logical != phys && self.fns[phys as usize].alias_of().is_none() && self.fns[phys as usize].is_compiled());
        debug_assert!(!self.fns[logical as usize].is_compiled());
        let f = &mut self.fns[logical as usize];
        f.set_alias_of(Some(phys));
        f.code = code;
        f.code_len = 0;
        f.set_compiled(true);
        f.version += 1;
        crate::zone_alloc::slots_with(|| self.aliased_by.entry(phys).or_default().push(logical));
        self.note_first_code(logical);
        if !self.aux { crate::harness::reach::note(logical, std::iter::once(phys)); }
        crate::lower::shape::note_aliased();
    }

    /// Whether lazy slot `id` runs the code at `at`, of which no table has a record.
    pub(crate) fn runs_unlogged(&self, id: u32, at: u64) -> bool {
        let f = &self.fns[id as usize];
        !f.is_compiled() && f.version == 0 && f.alias_of().is_none() && SlotWord::of(&self.slots, id).load(Ordering::Acquire) == at
    }

    /// Slot `id` goes on running its slab body, which is its first code from now on. Owner thread.
    pub(crate) fn adopt_slab_body(&mut self, id: u32, code: u64, len: u32, verdict: relax_pool_wire::TierVerdict, stamp: u64) {
        crate::zone_alloc::kept_with(|| self.code_groups.lock().unwrap_or_else(|e| e.into_inner()).pool_tiers.insert(code, verdict));
        let f = &mut self.fns[id as usize];
        f.code = code;
        f.code_len = len;
        f.version = 1;
        f.set_compiled(true);
        pool_link::linked_tier(f, verdict.rank, self.aux);
        self.note_first_code_at(id, stamp);
        if self.pool_loop_idle(verdict) { self.reset_pool_loop(id, true); }
    }

    /// `attach_alias` for a slot that runs the copy a slab has for it, at `code`: its word stays, and
    /// follows the exemplar's from here on. Owner thread.
    pub(crate) fn adopt_slab_alias(&mut self, logical: u32, phys: u32, code: u64) { self.note_alias(logical, phys, code); }

    /// SPCS: slot `logical`, which an edit took from `phys`, is its alias again, by the copy a slab has
    /// for it where `phys` is back in its slab body too. Owner thread.
    pub(crate) fn restore_alias(&mut self, logical: u32, phys: u32) {
        let Some(at) = slab_load::alias_body(self, logical, phys) else { return self.attach_alias(logical, phys) };
        self.adopt_slab_alias(logical, phys, at);
        SlotWord::of(&self.slots, logical).store(at, Ordering::SeqCst);
    }

    /// SPCS: whether `logical` was an alias of `phys` as the program started, by the pool's record or
    /// by a slab's copy.
    pub(crate) fn is_boot_alias(&self, logical: u32, phys: u32) -> bool {
        let f = &self.fns[logical as usize];
        f.alias_of() == Some(phys) && f.patch_gen() == 0
            && (f.code != self.slots.stub(logical) || self.hydrate.pool_bridge().is_some_and(|b| (logical as usize) < b.slot_count() && b.physical(logical) == phys))
    }

    /// SPCS: alias `logical` goes back to its lazy stub (its next call builds its own code, or
    /// aliases again). Returns the exemplar it ran. Owner thread.
    pub(crate) fn detach_alias(&mut self, logical: u32) -> Option<u32> {
        let phys = self.detach_alias_keep_word(logical)?;
        SlotWord::of(&self.slots, logical).store(self.slots.stub(logical), Ordering::SeqCst);
        Some(phys)
    }

    /// SPCS: `detach_alias` that leaves the slot word as it is: calls go on running the
    /// exemplar's code until the caller stores the slot's own (a live patch detaches the aliases
    /// it rebuilds this way right before it installs their new code, so no call meets the lazy
    /// stub in between). Owner thread.
    pub(crate) fn detach_alias_keep_word(&mut self, logical: u32) -> Option<u32> {
        if logical as usize >= self.fns.len() {
            return None;
        }
        let phys = self.fns[logical as usize].alias_of()?;
        self.shape_pool.watched_plans.remove(&logical);
        self.shape_pool.alias_deps.remove(&logical);
        let word = SlotWord::of(&self.slots, logical);
        if self.fns[phys as usize].is_compiled() && word.load(Ordering::SeqCst) == self.slots.thunk(phys) {
            word.store(self.fns[phys as usize].code, Ordering::SeqCst);
        }
        if let Some(v) = self.aliased_by.get_mut(&phys) {
            v.retain(|&x| x != logical);
            if v.is_empty() {
                self.aliased_by.remove(&phys);
            }
        }
        let stub = self.slots.stub(logical);
        let f = &mut self.fns[logical as usize];
        f.set_alias_of(None);
        f.code = stub;
        f.code_len = 0;
        f.set_compiled(false);
        f.version += 1;
        Some(phys)
    }

    /// SPCS: slot `id`, detached with its word kept (`detach_alias_keep_word`), goes to its lazy
    /// stub when no code of its own was installed meanwhile. Owner thread.
    pub(crate) fn stub_if_unbuilt(&self, id: u32) {
        let f = &self.fns[id as usize];
        if !f.is_compiled() && f.alias_of().is_none() {
            SlotWord::of(&self.slots, id).store(self.slots.stub(id), Ordering::SeqCst);
        }
    }

    /// SPCS: every alias of exemplar `phys` goes back to its lazy stub (detach_alias). Owner thread.
    pub(crate) fn detach_all_aliases_of(&mut self, phys: u32) -> Vec<u32> {
        let v = self.aliased_by.remove(&phys).unwrap_or_default();
        for &l in &v {
            self.detach_alias(l);
        }
        v
    }

    /// Publish a compiled exemplar's current target to its aliases. Uncompiling an
    /// exemplar detaches its aliases. Owner thread.
    pub(crate) fn propagate_aliases(&self, phys: u32, target: u64) {
        let Some(v) = self.aliased_by.get(&phys) else { return };
        if !self.fns[phys as usize].is_compiled() {
            debug_assert!(false, "uncompiled exemplar #{phys} still has aliases");
            return;
        }
        let word = self.alias_word(phys, target);
        for &l in v {
            SlotWord::of(&self.slots, l).store(word, Ordering::SeqCst);
        }
    }

    /// Key `k` names a closed instance (no type parameter in its types): one a lowering of
    /// monomorphic code names (Wanted::Entry).
    pub(super) fn closed_key(&self, k: &FnKey) -> bool {
        let open = |t: &TyId| self.tcx.tys.flags(*t).contains(crate::types::TypeFlags::HAS_TY_PARAM);
        match k {
            FnKey::Inst(_, args) => !args.iter().any(open),
            FnKey::Glue(_, t) => !open(t),
            _ => false,
        }
    }

    /// Permanent callable address of a slot (survives patching).
    #[track_caller]
    pub fn entry(&self, id: u32) -> u64 {
        // Includes vtables, runtime callbacks, exports, main/tests and cached thunk
        // symbols. Conservatively count even an address requested only for inspection.
        // lowering ahead (off the owner): a temporary callee identity has no address yet, and an
        // embedder's callable hook may make one (unit state). A real slot's first escape is the
        // atomic flag alone: single_ref reads it, and the owner counts it into `refs`
        // (sync_entry_ref) when the lowering's RIR is set. (Every vtable naming a method no one
        // had taken the address of -- Result::unwrap's `&dyn Debug`, the hash map's -- bailed the
        // lowering, and its O3 candidates were left out.)
        if id as usize >= self.fns.len() || !self.fns[id as usize].is_entry_ref(Ordering::Relaxed) && self.slots.has_callable_hook() {
            // a background build's front: the owner makes the slot and takes its address between
            // two requests (const_drain), and the take's next round finds it (a warm run's code comes
            // from the disk cache, so no lowering of this run named it: vtables of `dyn` methods
            // dropped ~90 warm O2 builds of Code per session). Only a closed key: a lowering ahead
            // that names an open generic instance (a type parameter left in it) is not one the
            // owner's lowering makes, and stays a bail
            if LOWERING_AHEAD.try_with(|a| a.get()).unwrap_or(false) && WANT_CONSTS.try_with(|w| w.get()).unwrap_or(false) {
                let key = if (id as usize) < self.fns.len() { Some(self.fns[id as usize].key().clone()) } else { lower_ahead_fn_key(id) };
                if let Some(key) = key.filter(|k| self.closed_key(k)) {
                    want(self, Wanted::Entry(key), self.tcx.collect_epoch.load(Ordering::SeqCst));
                }
            }
            lower_ahead_needs_unit();
        }
        self.fns[id as usize].set_entry_ref(true, Ordering::Relaxed);
        self.slots.callable(id)
    }

    /// The slot's own thunk, never a stub: what a host that calls a function itself (not through
    /// a C library) is given, e.g. the JNI natives (run --exports).
    pub fn entry_direct(&self, id: u32) -> u64 {
        self.entry(id);
        self.slots.thunk(id)
    }

    pub(super) fn sync_entry_ref(&mut self, id: u32) {
        let f = &mut self.fns[id as usize];
        if !f.is_entry_ref_counted() && f.is_entry_ref(Ordering::Relaxed) {
            f.refs = f.refs.saturating_add(1);
            f.set_entry_ref_counted(true);
        }
    }

    /// All O1 RIR installations, including sandbox twins, pass through here.
    pub(super) fn set_rir(&mut self, id: u32, mut func: relax_backend::rir::Func) {
        // (the summary made from the body this one replaces)
        self.ip_summaries.invalidate(id);
        // These twins install their transformed source lowering directly under the twin's slot.
        if matches!(*self.fns[id as usize].key(), FnKey::Sandbox(_) | FnKey::Ctfe(_)) {
            crate::lower::rt_check_notes(self, id, &func);
        }
        let lowering = func.aux_if().and_then(|a| a.lowering.take());
        shrink_rir(&mut func);
        // a normal body built while the RIR is an O2 build's full body (for callers below O2): kept
        // beside it, once; the full body stays the RIR
        if beside_full(self.fns[id as usize].meta().rir.as_deref(), &func) {
            let f = &mut self.fns[id as usize];
            if f.meta().normal_rir.is_none() {
                f.meta_mut().normal_rir = Some(std::sync::Arc::new(func));
            }
            return;
        }
        // the normal RIR a full body replaces is kept beside it; any other RIR drops what was kept
        let keep = match self.fns[id as usize].meta().rir.as_ref() {
            Some(r) if func.full() && r.full() => self.fns[id as usize].meta_mut().normal_rir.take(),
            Some(r) if func.full() && !upgradable(r) => Some(r.clone()),
            _ => None,
        };
        if !self.aux { crate::harness::reach::note(id, func.aux().inl_slots.iter().copied()); }
        if func.aux().cabi.is_some() {
            self.fns[id as usize].set_entry_ref(true, Ordering::Relaxed);
        }
        let mut fn_addrs: HashMap<relax_backend::rir::VReg, Vec<u32>> = HashMap::new();
        for i in func.blocks.iter().flat_map(|b| b.insts) {
            if let relax_backend::rir::Inst::FnAddr(v, c) = i { fn_addrs.entry(*v).or_default().push(*c); }
        }
        if !fn_addrs.is_empty() {
            let escape = |v| {
                if let Some(cs) = fn_addrs.get(&v) {
                    for c in cs { self.fns[*c as usize].set_entry_ref(true, Ordering::Relaxed); }
                }
            };
            let mut term_uses = Vec::new();
            for b in &func.blocks {
                for i in b.insts {
                    // A local indirect call only uses the existing FnAddr site.
                    // Passing/storing/returning its value escapes; untracked aliases
                    // (including moves) conservatively escape too.
                    let local_call = match i {
                        _ if let Some(relax_backend::rir::CallRef { callee: relax_backend::rir::Callee::Indirect(v), args, .. }) = func.ops.as_call(i) && !args.contains(&v) => Some(v),
                        _ => None,
                    };
                    relax_backend::regalloc::for_uses(&func.ops, i, |v| {
                        if Some(v) != local_call { escape(v); }
                    });
                }
                term_uses.clear();
                relax_backend::regalloc::term_uses(&func.ops, &b.term, &mut term_uses);
                for v in &term_uses { escape(*v); }
            }
        }
        for i in func.blocks.iter().flat_map(|b| b.insts) {
            let escaped = match i {
                relax_backend::rir::Inst::Addr(_, s) => match self.syms.kind(s.id) {
                    Some(crate::syms::SymKind::Thunk(c)) => Some(c),
                    _ => None,
                },
                // C ABI references cannot be represented by the direct-Rust-call
                // oracle; conservatively give their slots an extra reference.
                _ if let Some(relax_backend::rir::CallRef { callee: relax_backend::rir::Callee::CFn(c, _), .. }) = func.ops.as_call(i) => Some(c),
                _ => None,
            };
            if let Some(c) = escaped {
                self.fns[c as usize].set_entry_ref(true, Ordering::Relaxed);
                self.sync_entry_ref(c);
            }
        }
        let refs = crate::zone_alloc::slots_with(|| func.blocks.iter().flat_map(|b| b.insts).filter_map(|i| func.ops.relax_slot(i)).collect::<Vec<_>>().into_boxed_slice());
        // SPEC-V: calls to twins its lowering did not make (in bodies it inlined) are recorded as
        // the lowering's are, so a twin's install finds every caller in TWIN_USERS (twin_callers)
        if func.plain_calls() {
            for &c in refs.iter() {
                if c != id && matches!(*self.fns[c as usize].key(), FnKey::Plain(_)) {
                    note_twin_user(self, id, c);
                }
            }
        }
        let old = std::mem::replace(&mut self.fns[id as usize].meta_mut().rir_refs, refs);
        for c in old {
            let n = &mut self.fns[c as usize].refs;
            // Once saturated, stay conservative even after a rebuild.
            if *n != u32::MAX { *n -= 1; }
        }
        for i in 0..self.fns[id as usize].meta().rir_refs.len() {
            let c = self.fns[id as usize].meta().rir_refs[i];
            self.sync_entry_ref(c);
            self.fns[c as usize].refs = self.fns[c as usize].refs.saturating_add(1);
        }
        self.sync_entry_ref(id);
        if self.fns[id as usize].meta().rir.is_none() {
            if let Some(changed) = &mut self.reload_rir { changed.insert(id); }
        }
        self.fns[id as usize].meta_mut().rir = Some(std::sync::Arc::new(func));
        self.fns[id as usize].meta_mut().normal_rir = keep;
        self.fns[id as usize].meta_mut().lowering = lowering;
        if let FnKey::Closure(_, _, parent) = *self.fns[id as usize].key() {
            drop_completed_body(self, parent);
        }
    }

    pub(super) fn single_ref(&self, id: u32) -> bool {
        let f = &self.fns[id as usize];
        // Check the atomic too: a lowering thread may have just published an escape.
        f.refs == 1 && !f.is_entry_ref(Ordering::Relaxed) && !self.declared_entry(id)
    }

    /// Whether slot `id`'s definition is an entry by declaration (main, a foreign fn, a non-Rust
    /// ABI, an entry/export attribute): its address can be taken before any reference to it.
    pub(super) fn declared_entry(&self, id: u32) -> bool {
        let FnKey::Inst(d, _) = self.fns[id as usize].key() else { return false };
        let def = self.prog.def(*d);
        let f = &self.prog.files[def.file as usize];
        self.prog.name(*d) == "main" || def.kind == DefKind::ForeignFn
            || self.tcx.fn_abi(&self.prog, *d).map_or(false, |abi| abi != crate::types::Abi::Rust)
            || f.ast.list(f.ast.item(def.item).attrs).iter().any(|a| {
                (a.toks.lo..a.toks.hi).any(|t| matches!(f.tok_text(t), "no_mangle" | "export_name" | "test" | "bench" | "start"))
            })
    }

    pub(super) fn recursive_fn(&self, id: u32) -> bool {
        let mut seen = std::collections::HashSet::new();
        let mut work = self.fns[id as usize].meta().calls.to_vec();
        while let Some(c) = work.pop() {
            if c == id { return true; }
            if seen.insert(c) { work.extend_from_slice(&self.fns[c as usize].meta().calls); }
        }
        false
    }

    /// The slot whose code (current, earlier or retired) holds `pc` (no unit call needed).
    pub fn find_fn(&self, pc: u64) -> Option<u32> {
        self.code.read().unwrap_or_else(|e| e.into_inner()).slot_at(pc)
    }
}

#[test]
fn pool_image_slot_code_waits_for_sync_and_reuses_ready_prefix() {
    isolated_test!(pool_image_slot_code_waits_for_sync_and_reuses_ready_prefix);
    use os::mem::{inject::{self, Op}, CodeMemError};
    use relax_pool_wire::NeverCancel;
    const N: usize = 4097;
    let mut u = Unit::new_code_only(&Arc::new(crate::Session::default()), false);
    u.retired = true;
    *u.slots = relax_backend::rir::SlotTable::new(THUNK_SIZE as u64, STUB_SIZE as u64, POOL_STRIDE, TIER_REC as u64);
    u.ensure_slots(0, N);
    let stubs = u.slots.stub(0)..u.slots.stub(N as u32);
    let failed = inject::fail(Op::Sync, Some(stubs.clone()), CodeMemError::SyncFailed);
    assert!(u.prepare_pool_slot_code(N, &NeverCancel).is_err());
    assert_eq!(failed.hits(), 1);
    assert_eq!(u.fn_create.lock().unwrap().end, 0);
    assert!(!SlotWord::of(&u.slots, 0).initialized());
    drop(failed);

    u.prepare_pool_slot_code(N, &NeverCancel).unwrap();
    assert_eq!(u.fn_create.lock().unwrap().end, N);
    assert_eq!(u.fns.len(), 0);
    assert!(!SlotWord::of(&u.slots, (N - 1) as u32).initialized());
    let stopped = std::sync::atomic::AtomicBool::new(true);
    assert!(u.publish_pool_slots(0, N, &stopped).is_err(), "a cancelled launch publishes no further");
    let repeated = inject::fail(Op::Sync, Some(stubs), CodeMemError::SyncFailed);
    assert_eq!(u.new_pool_slots_with(N, |_| None, true, &NeverCancel).unwrap().0, 0);
    assert_eq!(repeated.hits(), 0);
    // Every slot, whichever worker's range it was in.
    for id in 0..N as u32 {
        assert!(SlotWord::of(&u.slots, id).initialized(), "slot {id}");
        assert_eq!(slot_word(&u, id), u.slots.stub(id));
        // SAFETY: the published table word is readable for the unit's lifetime.
        assert_eq!(unsafe { (u.slots.table(id) as *const u64).read() }, u.slots.thunk(id), "slot {id}'s entry");
    }
    for id in [0, 1, (N / 2) as u32, (N - 1) as u32] {
        assert!(SlotWord::of(&u.slots, id).initialized());
        assert_eq!(slot_word(&u, id), u.slots.stub(id));
        let expected = x64::stub(id, u.lazy_entry);
        // SAFETY: the published stub is readable for the unit's lifetime.
        let actual = unsafe { std::slice::from_raw_parts(u.slots.stub(id) as *const u8, expected.len()) };
        assert_eq!(actual, expected.as_slice());
        #[cfg(target_arch = "aarch64")]
        if let Some(r) = u.thunk_receivers.lock().unwrap().first() {
            let at = u.slots.thunk(id);
            let mut thunk = [0; THUNK_SIZE];
            if x64::write_receiver_thunk(at, u.slots.body(id), r.start, &mut thunk) {
                // SAFETY: this test is the sole owner of the published thunk.
                assert_eq!(unsafe { std::slice::from_raw_parts(at as *const u8, THUNK_SIZE) }, &thunk);
            }
        }
    }
}

#[test]
fn target_slots_have_distinct_addresses_without_a_dispatch_entry() {
    isolated_test!(target_slots_have_distinct_addresses_without_a_dispatch_entry);
    use crate::cache::tests::slot;
    let (mut u, _) = super::tests::unit_of("target_slots", "#![no_std] pub fn a() {} pub fn b() {}", &[], false);
    u.cache_target_only = true;
    owner::call(owner::Class::Program, || {
        let main = u.new_pool_slots(&["main"], &relax_pool_wire::NeverCancel).unwrap();
        let ids = ["a", "b"].map(|s| slot(&u, 0, s));
        assert_ne!(u.entry(main), u.entry(ids[0]));
        assert_ne!(u.entry(ids[0]), u.entry(ids[1]));
        for id in [main, ids[0], ids[1]] {
            let f = &u.fns[id as usize];
            assert_eq!((f.code, f.code_len, slot_word(&u, id)), (0, 0, 0));
        }
        assert_eq!(u.fn_create.lock().unwrap().end, 0);
    });
    let front = std::sync::Arc::downgrade(&u.front);
    drop(u);
    assert!(front.upgrade().is_none(), "slot keys outlived their unit");
}

#[test]
fn lazy_slot_code_fills_only_current_pages_and_preserves_published_thunks() {
    isolated_test!(lazy_slot_code_fills_only_current_pages_and_preserves_published_thunks);
    use crate::cache::tests::slot;
    let (u, ids) = super::tests::unit_of("lazy_slots", "#![no_std]\npub fn a() {} pub fn b() {} pub fn c() {} pub fn d() {} pub fn e() {}", &["a"], false);
    owner::call(owner::Class::Program, || {
        let prepared = || u.fn_create.lock().unwrap().end;
        // SAFETY: this test is the only writer and reads only initialized code of live slots.
        let bytes = |at: u64, n| unsafe { std::slice::from_raw_parts(at as *const u8, n).to_vec() };
        let check = |id| {
            let stub = x64::stub(id, u.lazy_entry);
            assert_eq!(u.fns[id as usize].code_len as usize, stub.len());
            assert_eq!(slot_word(&u, id), u.slots.stub(id));
            assert_eq!(bytes(u.slots.stub(id), stub.len()), stub);
            assert_eq!(bytes(u.slots.thunk(id), THUNK_SIZE), x64::thunk(u.slots.table(id)));
        };
        let first = ids[0];
        check(first);
        assert_eq!(u.fns.len(), first as usize + 1);
        let end = prepared();
        let page = os::mem::page_size();
        assert!(end > u.fns.len() + 2);
        let last = (end - 1) as u32;
        assert_eq!(u.slots.stub(first) / page, (u.slots.stub(last) + STUB_SIZE as u64 - 1) / page);
        assert_eq!(u.slots.thunk(first) / page, (u.slots.thunk(last) + THUNK_SIZE as u64 - 1) / page);

        let b = slot(&u, 0, "b");
        check(b);
        let target = u.slots.thunk(b);
        SlotWord::of(&u.slots, first).store(target, Ordering::SeqCst);
        let patched = bytes(u.slots.thunk(first), THUNK_SIZE);
        assert_ne!(patched, x64::thunk(u.slots.table(first)));
        // A bulk allocation ends inside the prepared run. The next one crosses its end.
        check(u.new_slots(last as usize - u.fns.len()));
        assert_eq!(slot(&u, 0, "c"), last);
        check(last);
        assert_eq!(prepared(), end);
        assert_eq!(slot(&u, 0, "d") as usize, end);
        check(end as u32);
        let next = prepared();
        assert!(next > end);
        u.new_slots(next + 1 - u.fns.len());
        check(next as u32);
        let e = slot(&u, 0, "e");
        assert_eq!(e as usize, next + 1);
        check(e);
        assert_eq!(slot_word(&u, first), target);
        assert_eq!(bytes(u.slots.thunk(first), THUNK_SIZE), patched);
    });
}
