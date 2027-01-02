//! The tier inbox, borrow-check verdicts and unverified-mode twins (SPEC-V).

use super::*;

pub(super) const T_COUNTING: u64 = 1;

pub(super) const T_QUEUED: u64 = 2;

pub(super) fn inspect_o3_on() -> bool {
    INSPECT_O3.try_with(|c| c.get().0).unwrap_or(false)
}

pub(super) fn inspect_o3_kind() -> Option<CodeKind> {
    let (on, e) = INSPECT_O3.try_with(|c| c.get()).ok()?;
    on.then(|| CodeKind::new(if e.is_some() { tier::INSTRUMENTED_O3 } else { tier::O3 }, origin::INSPECT))
}

pub(super) fn inspect_o3_edit(f: &mut relax_backend::rir::Func, u: &Unit) {
    if let Ok((true, Some(e))) = INSPECT_O3.try_with(|c| c.get()) {
        unsafe { (*e)(f, u) };
    }
}

/// makepad inspect: an O3 build of slot `id` now (on this thread), with `edit` applied to its RIR
/// before the O3 pipeline; installed although the slot is instrumented, never cached. True: installed.
pub(crate) unsafe fn compile_tier1_inspect(up: *mut Unit, id: u32, edit: Option<&mut dyn FnMut(&mut relax_backend::rir::Func, &Unit)>) -> bool {
    if (&*up).tier1.is_none() {
        return false;
    }
    let e: Option<*mut (dyn FnMut(&mut relax_backend::rir::Func, &Unit) + 'static)> = edit.map(|e| std::mem::transmute::<*mut dyn FnMut(&mut relax_backend::rir::Func, &Unit), *mut (dyn FnMut(&mut relax_backend::rir::Func, &Unit) + 'static)>(e as *mut _));
    let prev = INSPECT_O3.try_with(|c| c.replace((true, e))).unwrap_or((false, None));
    struct Back((bool, Option<*mut (dyn FnMut(&mut relax_backend::rir::Func, &Unit) + 'static)>));
    impl Drop for Back {
        fn drop(&mut self) {
            let p = self.0;
            let _ = INSPECT_O3.try_with(|c| c.set(p));
        }
    }
    let _back = Back(prev);
    compile_tier1(up, id)
}

/// makepad inspect: slot `id`'s RIR built again at O1 (an inliner of an instrumented fn: the
/// fn is not inlined this time, callee_attrs refuses it).
pub(crate) unsafe fn rebuild_rir_for_inspect(up: *mut Unit, id: u32) -> Result<(), String> {
    (&mut *up).fns[id as usize].meta_mut().rir = None;
    build_rir_mode(up, id, RirMode::Normal)?;
    if (&*up).fns[id as usize].meta().rir.is_none() {
        return Err("no RIR".into());
    }
    Ok(())
}

/// makepad inspect: slot `id`'s table word (where its calls go now).
pub(crate) fn slot_word(u: &Unit, id: u32) -> u64 {
    SlotWord::of(&u.slots, id).load(Ordering::SeqCst)
}

#[cfg(test)]
thread_local! {
    pub(super) static WATCH_SLOT_STORES: std::cell::Cell<Option<(u32, u32)>> = const { std::cell::Cell::new(None) };
}

use relax_pool_wire::{LoweringMode, TierRank, TierVerdict as PoolVerdict};

/// A profile generation is evidence supplied by the measured build or by a
/// validated object. Neither the old final bit nor a hot slot supplies one.
impl CodeKind {
    pub fn pool_tier(self, mode: LoweringMode, verified: bool, provisional: bool,
        countable: bool, capped: bool, profile_gen: u64) -> Option<PoolVerdict> {
        if self.origin == origin::INSPECT { return None; }
        let rank = match self.tier {
            tier::BASELINE => TierRank::InternalBase,
            tier::O1 => TierRank::O1,
            tier::O2 => TierRank::O2,
            tier::O3 if profile_gen == 0 => TierRank::O3Baseline,
            tier::O3 if self.origin != origin::O3_BASELINE => TierRank::O3Pgo,
            // Counted bodies, probes, stubs and forwarders have no object.
            _ => return None,
        };
        let v = PoolVerdict { rank, mode, verified, provisional, capped,
            counting_eligible: countable && !capped && mode != LoweringMode::Ctfe && rank != TierRank::O3Pgo,
            profile_present: profile_gen != 0, profile_gen };
        v.validate().ok().map(|_| v)
    }

    pub fn from_pool_tier(v: PoolVerdict, origin: u8) -> Option<Self> {
        v.validate().ok()?;
        if origin == origin::INSPECT || origin == origin::O3_BASELINE && !v.rank.is_baseline_o3()
            || v.counting_eligible && (v.capped || v.profile_present || v.mode == LoweringMode::Ctfe) { return None; }
        let tier = match v.rank {
            TierRank::InternalBase => tier::BASELINE,
            TierRank::O1 => tier::O1,
            TierRank::O2 => tier::O2,
            TierRank::O3Baseline | TierRank::O3Full | TierRank::O3Pgo => tier::O3,
        };
        Some(Self::new(tier, origin))
    }
}

pub(super) fn pool_promotes(candidate: PoolVerdict, current: Option<PoolVerdict>) -> bool {
    candidate.eligible() && !candidate.provisional
        && current.is_none_or(|v| !v.capped && candidate.better_than(&v))
}

/// Whether a body may take its slot in this process. A certified one only where it beats the body
/// there. One without a certificate (its borrow check is pending, it answered from an unfinished
/// body, or it has no object form: an error stub, a forwarder, probes) runs here and is never
/// published; it takes over no certified body, except for the user's probes.
pub(super) fn pool_installs(candidate: Option<PoolVerdict>, current: Option<PoolVerdict>, kind: CodeKind) -> bool {
    let certified = |v: &PoolVerdict| v.eligible() && !v.provisional;
    match (candidate, current) {
        (Some(v), _) if certified(&v) => pool_promotes(v, current),
        (_, None) => true,
        (_, Some(old)) if certified(&old) => kind.origin == origin::INSPECT,
        (Some(v), Some(old)) => v.mode == old.mode && !old.capped && !old.better_than(&v),
        (None, Some(_)) => true,
    }
}

impl Unit {
    pub(crate) fn pool_candidate(&self, id: u32, kind: CodeKind, full: bool, provisional: bool, capped: bool,
        profile_gen: u64) -> Option<PoolVerdict> {
        self.pool_candidate_with_unverified(id, kind, full, self.fns[id as usize].is_unverified(Ordering::Acquire),
            provisional || self.fns[id as usize].meta().rir.as_ref().is_some_and(|r| !r.aux().pending.is_empty()), capped, profile_gen)
    }

    /// The certificate a build of slot `id` has earned: `built_unverified` is whether that build
    /// was lowered before its owner's verdict, which the slot's flag no longer tells once the
    /// verdict is in. `full`: the build was one in full, which the slot's class of now does not tell
    /// either (a promotion may have come since).
    pub(crate) fn pool_candidate_with_unverified(&self, id: u32, kind: CodeKind, full: bool, built_unverified: bool,
        provisional: bool, capped: bool, profile_gen: u64) -> Option<PoolVerdict> {
        let f = &self.fns[id as usize];
        let (mode, owner) = match *f.key() {
            FnKey::Plain(b) => (LoweringMode::Plain, b),
            FnKey::Ctfe(_) => (LoweringMode::Ctfe, id),
            FnKey::Sandbox(_) => (LoweringMode::Sandbox, id),
            _ => (LoweringMode::Normal, id),
        };
        let mut v = kind.pool_tier(mode, self.verdict_clean(owner) && !built_unverified, provisional,
            counted_key(self, f.key()), capped, profile_gen)?;
        if v.rank == TierRank::O3Baseline && mode == LoweringMode::Normal && full { v.rank = TierRank::O3Full; }
        Some(v)
    }

    /// The installed body's certificate, never that of a borrowed twin or
    /// exemplar. A temporary PGO build has no certificate of its own.
    pub fn pool_verdict(&self, id: u32) -> Option<PoolVerdict> {
        if id as usize >= self.fns.len() { return None; }
        let f = &self.fns[id as usize];
        if !f.is_compiled() || f.is_borrowed() || f.alias_of().is_some() { return None; }
        self.code_groups.lock().unwrap_or_else(|e| e.into_inner()).pool_tiers.get(&f.code).copied()
    }

    pub(super) fn pool_incumbent(&self, id: u32) -> Option<PoolVerdict> {
        let f = &self.fns[id as usize];
        if !f.is_compiled() || f.is_borrowed() || f.alias_of().is_some() { return None; }
        let groups = self.code_groups.lock().unwrap_or_else(|e| e.into_inner());
        groups.pool_tiers.get(&f.code).or_else(|| {
            // A counted body runs only during sampling. Compare the next
            // candidate with the durable body displaced for that window.
            let prev = f.meta().history.as_ref()?.prev.last()?;
            groups.pool_tiers.get(&prev.0)
        }).copied()
    }
}

/// Pool slots have three naturally aligned words: permanent entry, publication
/// sequence, replaceable body. The layout belongs to the table for its lifetime.
/// In particular taking the cache out of a Unit cannot switch the dispatch ABI.
pub(super) const POOL_STRIDE: u64 = 24;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct DispatchVersion {
    sequence: u64,
    target: u64,
}

impl DispatchVersion {
    /// Stub addresses are permanent. Preserve the captured publication
    /// sequence even if this slot has since been redirected back to its stub.
    pub(super) fn for_stub(self, slots: &relax_backend::rir::SlotTable, id: u32) -> Self {
        Self { target: slots.stub(id), ..self }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum InstallError {
    Stale,
    Memory(os::mem::CodeMemError),
}

impl From<os::mem::CodeMemError> for InstallError {
    fn from(e: os::mem::CodeMemError) -> Self { Self::Memory(e) }
}

pub(super) fn check_pool_caps(caps: os::mem::CodeMemCaps) -> Result<(), os::mem::CodeMemError> {
    if !caps.strict_wx || !caps.checked_sync {
        return Err(os::mem::CodeMemError::Unsupported);
    }
    Ok(())
}

impl Unit {
    pub(crate) fn immutable_dispatch(&self) -> bool {
        self.slots.table_stride() == POOL_STRIDE
    }
}

/// Legacy writes keep a direct branch in step with the word. Pool thunks and
/// their entry wrappers are immutable, including on rollback and alias changes,
/// but for the head of a receiver thunk (arm64 `x64::write_receiver_thunk`),
/// which every commit keeps in step under its claim.
pub(crate) struct SlotWord<'a> {
    pub(super) slots: &'a relax_backend::rir::SlotTable,
    pub(super) id: u32,
}

impl<'a> SlotWord<'a> {
    pub(crate) fn of(slots: &'a relax_backend::rir::SlotTable, id: u32) -> Self {
        SlotWord { slots, id }
    }
    fn word(&self) -> &AtomicU64 {
        unsafe { &*(self.slots.body(self.id) as *const AtomicU64) }
    }
    pub(crate) fn load(&self, o: Ordering) -> u64 {
        self.word().load(o)
    }
    fn sequence(&self) -> &AtomicU64 {
        debug_assert_eq!(self.slots.table_stride(), POOL_STRIDE);
        // SAFETY: word one of the pool slot is reserved for this atomic.
        unsafe { &*((self.slots.table(self.id) + 8) as *const AtomicU64) }
    }

    pub(super) fn initialized(&self) -> bool { self.sequence().load(Ordering::Acquire) != 0 }

    pub(super) fn version(&self) -> DispatchVersion {
        DispatchVersion { sequence: self.sequence().load(Ordering::Acquire), target: self.load(Ordering::Acquire) }
    }

    /// The caller has registered the code, dependencies and unwind information.
    /// Empty spans are for redirects to already published targets only. Synchronize
    /// outside the claim: a counter never waits for a publisher or for the OS.
    /// Even sequences are stable. Claiming the sequence also rejects A -> B -> A.
    ///
    /// # Safety
    /// The caller owns all new, readable RX ranges until publication. The target
    /// and all its dependencies stay resident through the Unit's lifetime.
    pub(super) unsafe fn commit_install(&self, expected: DispatchVersion, target: u64,
        spans: &[(u64, usize)], cancel: &dyn relax_pool_wire::Cancel, before_release: impl FnOnce(),
    ) -> Result<(), InstallError> {
        // SAFETY: the caller's contract, and the head of a thunk in the Unit's code memory.
        self.commit_with(expected, target, spans, cancel, before_release, |at, head| unsafe { code_mem::heads::patch(at, head) }).map(drop)
    }

    /// [`SlotWord::commit_install`] of resident code, for one slot of many: the instruction cache is
    /// not told of a head this turns. True: the caller owes the slot a [`SlotWord::flush_heads`].
    /// Until then a core may run the old head, whose table-word path reads the word stored first.
    ///
    /// # Safety
    /// As for `commit_install` with no spans.
    pub(super) unsafe fn commit_install_deferred_head(&self, expected: DispatchVersion, target: u64) -> Result<bool, InstallError> {
        self.commit_with(expected, target, &[], &relax_pool_wire::NeverCancel, || {}, |at, head| {
            // SAFETY: the write view of the head of a thunk in the Unit's code memory.
            unsafe { code_mem::heads::store(at, head) }
        })
    }

    /// Tells the instruction cache of the heads that `ids` turned, near ones together.
    pub(super) fn flush_heads(slots: &relax_backend::rir::SlotTable, ids: &mut [u32]) {
        /// Syncing the thunks between two heads this near costs less than another call.
        const GAP: u32 = 128;
        ids.sort_unstable();
        let segment = |id| relax_backend::rir::SlotTable::locate(id).0;
        for run in ids.chunk_by(|&a, &b| b - a <= GAP && segment(a) == segment(b)) {
            let (first, last) = (slots.thunk(run[0]), slots.thunk(run[run.len() - 1]));
            // SAFETY: thunks of one segment of the committed slot code, readable for the Unit's life.
            unsafe { os::mem::flush_code(first, (last - first) as usize + THUNK_SIZE); }
        }
    }

    /// The first words of a slot nothing has published, whose stub and thunk are synced: `entry`
    /// in the table and the lazy stub as the target. The thunk's head keeps the table-word path it
    /// was written with.
    ///
    /// # Safety
    /// The caller alone names this slot, and `initialized` says it has no words yet.
    pub(super) unsafe fn init_private_slot(&self, entry: u64) {
        debug_assert!(!self.initialized());
        (self.slots.table(self.id) as *mut u64).write(entry);
        self.word().store(self.slots.stub(self.id), Ordering::Relaxed);
        self.sequence().store(2, Ordering::Release);
    }

    /// Commits `target`, and turns the thunk's head with `patch(thunk, head)` if it changes: whether
    /// it did.
    unsafe fn commit_with(&self, expected: DispatchVersion, target: u64, spans: &[(u64, usize)], cancel: &dyn relax_pool_wire::Cancel,
        before_release: impl FnOnce(), patch: impl FnOnce(u64, code_mem::heads::Word)) -> Result<bool, InstallError> {
        use os::mem::CodeMemError;
        if expected.sequence & 1 != 0 || expected.sequence.checked_add(2).is_none() || target == 0 {
            return Err(InstallError::Stale);
        }
        let seq = self.sequence();
        if seq.load(Ordering::Acquire) != expected.sequence { return Err(InstallError::Stale); }
        if !spans.is_empty() {
            if !spans.iter().any(|&(at, len)| at == target && len != 0) { return Err(CodeMemError::InvalidRange.into()); }
            check_pool_caps(os::mem::code_mem_caps())?;
            os::mem::try_sync_icache_all(spans, cancel)?;
        }
        if cancel.cancelled() { return Err(CodeMemError::Cancelled.into()); }
        seq.compare_exchange(expected.sequence, expected.sequence + 1, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| InstallError::Stale)?;
        // Only atomic operations while claimed. Readers always see a whole target.
        if self.load(Ordering::Acquire) != expected.target {
            seq.store(expected.sequence, Ordering::Release);
            return Err(InstallError::Stale);
        }
        before_release();
        self.word().store(target, Ordering::SeqCst);
        let turned = !os::mem::no_codegen() && {
            let turned = self.sync_head(target, patch);
            code_mem::EntryPad::follow(self.id, self.slots.thunk(self.id), expected.target, target);
            turned
        };
        seq.store(expected.sequence + 2, Ordering::Release);
        Ok(turned)
    }

    /// The thunk's head for the target just stored, while the claim is held: a direct branch to
    /// sealed code (`os::mem::sealed_code`: published where no core could have fetched it before,
    /// or before every core synchronised), in reach; else the table-word path (a lazy or count
    /// stub, a single install, code out of reach). A core may run either head while it changes,
    /// and either reaches a live target. A thunk that marks its slot's entries has no head and
    /// stays as it is. Whether `patch` wrote one.
    fn sync_head(&self, target: u64, patch: impl FnOnce(u64, code_mem::heads::Word)) -> bool {
        let at = self.slots.thunk(self.id);
        let sealed = os::mem::sealed_code(target);
        // SAFETY: a published thunk is readable code for the Unit's lifetime.
        let head = unsafe { code_mem::heads::read(at) };
        // Most x86-64 targets where nothing seals: the thunk is as it was built.
        if !sealed && !code_mem::heads::may_be_direct(head) { return false; }
        let Some(table) = code_mem::heads::table(self.slots, self.id) else { return false };
        let want = if sealed { code_mem::heads::direct(at, target, table).unwrap_or(table) } else { table };
        if head != want { patch(at, want); }
        head != want
    }

    /// Owner-only redirect. An off-owner counter can win between sampling
    /// and committing. The owner still owns the slot's semantic version.
    pub(crate) fn store(&self, v: u64, o: Ordering) {
        if self.slots.table_stride() == POOL_STRIDE {
            loop {
                let current = self.version();
                assert!(current.sequence != 0 && current.sequence < u64::MAX - 1 && v != 0, "invalid pool redirect");
                // SAFETY: owner redirects reuse resident targets, including the
                // lazy stub or another slot's entry.
                if unsafe { self.commit_install(current, v, &[], &relax_pool_wire::NeverCancel, || {}) }.is_ok() { return; }
                std::hint::spin_loop();
            }
        }
        #[cfg(test)]
        if let Some((id, n)) = WATCH_SLOT_STORES.get() {
            if id == self.id { WATCH_SLOT_STORES.set(Some((id, n + 1))); }
        }
        self.word().store(v, o);
        sync_thunk(self.slots, self.id);
    }
}

/// Slot `id`'s thunk head for its table word's value: a direct jump when in reach, else the
/// thunk's table-word path. Racing writers converge: each writes the head for the value it read
/// and reads the word again until the two agree, so the last head written is for the last value.
/// A thread still running the old head reaches the old target, which stays valid code.
fn sync_thunk(slots: &relax_backend::rir::SlotTable, id: u32) {
    debug_assert_ne!(slots.table_stride(), POOL_STRIDE);
    if os::mem::no_codegen() {
        return;
    }
    let word = unsafe { &*(slots.table(id) as *const AtomicU64) };
    let at = slots.thunk(id);
    let mut v = word.load(Ordering::SeqCst);
    loop {
        // (the head as it is, read through the executable view: no write when it already fits)
        unsafe {
            #[cfg(target_arch = "aarch64")]
            {
                let h = x64::thunk_head(at, v);
                if std::ptr::read_volatile(at as *const u32) != h {
                    os::mem::patch_code_u32(at, h);
                }
            }
            #[cfg(not(target_arch = "aarch64"))]
            {
                let h = x64::thunk_head(at, v);
                if std::ptr::read_volatile(at as *const u64) != h {
                    os::mem::patch_code_u64(at, h);
                }
            }
        }
        let now = word.load(Ordering::SeqCst);
        if now == v {
            return;
        }
        v = now;
    }
}

pub(super) fn tier_rec(slots: &relax_backend::rir::SlotTable, id: u32) -> *const AtomicU64 {
    slots.tier(id) as *const AtomicU64
}

pub(super) struct TierActive(pub(super) u32);

impl TierActive {
    /// Registers a build of slot `id`: until the guard drops, `Unit::drop` waits on another thread.
    pub(super) fn enter(id: u32) -> Self {
        TIER_ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).push(id);
        Self(id)
    }
}

impl Drop for TierActive {
    fn drop(&mut self) {
        let mut active = TIER_ACTIVE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(i) = active.iter().position(|id| *id == self.0) { active.swap_remove(i); }
        drop(active);
        TIER1_FINISHED.fetch_add(1, Ordering::Relaxed);
    }
}

/// Every parked worker looks (stop, admission changes).
pub(super) fn tier_wake_all() {
    TIER_GEN.fetch_add(1, Ordering::SeqCst);
    queue::wake_all();
}

/// Everything that compiles for the run stops at its next point (`run_end`).
pub(crate) fn stop_compiling() {
    TIER_STOP.store(true, Ordering::SeqCst);
    SPEC_STOP.store(true, Ordering::SeqCst);
    crate::borrowck::lazy::stop();
    crate::preempt::stop_all();
    tier_wake_all();
}

/// The run quits (run.rs quit_mark): no O3 build starts, and the compiles queued and not started
/// are dropped (queue::quit); the builds running finish, their code stored by the exit's write.
/// Returns how many queued compiles were dropped.
pub(crate) fn quit_compiles() -> usize {
    TIER_STOP.store(true, Ordering::SeqCst);
    queue::quit()
}

/// The compile queue's workers leave (`run_end`): returns once none is in a job, saying every
/// `report` which jobs it waits for.
pub(crate) fn stop_queue_workers(report: std::time::Duration) {
    queue::stop_workers(report)
}

/// The run's unit goes: nothing of the run calls it any more (`run_end`), the owner thread still serves.
/// `no_thread_in_it` false: a thread that did not end may still read it, so its memory stays.
///
/// # Safety
/// `up` came from `Unit::new`, and with `no_thread_in_it` no thread uses it.
pub(crate) unsafe fn end_unit(up: *mut Unit, no_thread_in_it: bool) {
    retire_unit(up);
    if no_thread_in_it {
        drop(Box::from_raw(up));
    }
}

/// Why a slot's O3 build is queued: built again (a patch, a verdict, a front that is ready now)
pub(super) const Q_RETIER: u8 = 0;

/// Its `#[relax::optimize]` mark asks for O3
pub(super) const Q_MARKED: u8 = 1;

pub(super) use crate::inspect::tierlog::Q_WHY;

/// SPEC-V: what the last sweep looked at (its unit, patch state and collect epoch: any change makes the
/// next sweep look at every flagged slot) and the slots flagged since (unit, slot).
pub(super) struct SweepState {
    pub(super) unit: usize,
    pub(super) patches: u64,
    pub(super) epoch: u64,
    pub(super) flagged: Vec<(usize, u32)>,
    /// slots whose flag Unit::refresh_verified cleared outside a sweep (unit, slot): the next sweep
    /// treats them as verified by it
    pub(super) cleared: Vec<(usize, u32)>,
}

/// SPEC-V: slot `id` of `u` turned verified outside sweep_verdicts: its next sweep runs what waited
/// for that verdict.
pub(super) fn note_verified(u: &Unit, id: u32) {
    {
        let mut st = SWEEP_STATE.lock().unwrap_or_else(|e| e.into_inner());
        crate::zone_alloc::kept_with(|| st.cleared.push((u as *const Unit as usize, id)));
    }
    SWEPT.store(u64::MAX, Ordering::Relaxed);
}

/// SPEC-V: slot `id` of `u` was flagged unverified (its next sweep looks at it).
pub(crate) fn note_unverified(u: &Unit, id: u32) {
    {
        let mut st = SWEEP_STATE.lock().unwrap_or_else(|e| e.into_inner());
        crate::zone_alloc::kept_with(|| st.flagged.push((u as *const Unit as usize, id)));
    }
    // Ensure housekeeping workers exist and wake one so late borrow-check verdicts
    // (including required runtime checks) are applied even without prior queue jobs.
    if !u.aux { super::queue::start(); }
    w0_wake();
}

/// The startup's release: until it (`released`) the links of twins' stored code (twin_stored) wait
/// here for their bases: (unit, twin, stored O3 code).
pub(super) struct BaseSlots {
    pub(super) released: bool,
    pub(super) twins: Vec<(usize, u32, bool)>,
}

/// The startup released its workers (after the first present): the twins linked so far ask for
/// their bases. Unit lock held.
pub(super) unsafe fn release_base(up: *mut Unit) {
    if !(*up).hydrate.is_ready() { return; }
    let twins = {
        let mut g = BASE.lock().unwrap_or_else(|e| e.into_inner());
        g.released = true;
        std::mem::take(&mut g.twins)
    };
    for (unit, t, o3) in twins {
        if unit == up as usize { twin_stored(up, t, o3); }
    }
}

/// SPEC-V: slot `id`'s O3 build, asked for `why`, waits for a clean verdict.
pub(super) fn await_verdict(id: u32, why: u8) {
    SWEPT.store(u64::MAX, Ordering::Relaxed);
    w0_wake();
    let mut a = AWAIT_VERDICT.lock().unwrap_or_else(|e| e.into_inner());
    if !a.iter().any(|x| x.0 == id) {
        crate::zone_alloc::kept_with(|| a.push((id, why)));
    }
}

/// SPEC-V repro hook (SPECV_HOLD): whether verdicts are held now.
pub(crate) fn specv_held() -> bool {
    let mut s = SPECV_HOLD.load(Ordering::Relaxed);
    if s == u8::MAX {
        s = if specv_hold().is_some() { 2 } else { 0 };
        let _ = SPECV_HOLD.compare_exchange(u8::MAX, s, Ordering::Relaxed, Ordering::Relaxed);
        s = SPECV_HOLD.load(Ordering::Relaxed);
    }
    match s {
        0 => false,
        1 => true,
        _ => {
            let held = match specv_hold() {
                Some(SpecvHold::Ms(ms)) => {
                    let at = FIRST_PRESENT_NS.load(Ordering::Acquire);
                    at == 0 || wall_ns() < at + ms * 1_000_000
                }
                Some(SpecvHold::File(path)) => std::path::Path::new(path).exists(),
                None => false,
            };
            if held { return true; }
            specv_release();
            false
        }
    }
}

/// Recover a missing record from source without installing any code. A fresh
/// caller can still inherit provisional inputs from inline costs or tail facts.
/// Repair only those normal bodies, leaves first, then rebuild the caller.
///
/// SAFETY: the owner pins the cold unit for this entire build.
pub(crate) unsafe fn compile_pool_recovery(up: *mut Unit, root: u32)
    -> Option<(Vec<u8>, Vec<(u32, u64)>, Vec<relax_backend::rir::RelocAt>, u64)> {
    if !owner::is_owner() { return None; }
    let take = TierTake::capture(&*up, root)?;
    let epoch = (&*up).tcx.collect_epoch.load(Ordering::SeqCst);
    let ready = |u: &Unit, id: u32| {
        if id as usize >= u.fns.len() || build_request_tainted() || crate::preempt::is_stopped()
            || u.tcx.collect_epoch.load(Ordering::SeqCst) != epoch || u.prog.has_edit_versions()
            || take.pin(u, root, &u.hydrate).is_err() { return false; }
        let f = &u.fns[id as usize];
        f.patch_gen() == 0 && !f.is_patched(Ordering::Acquire) && f.meta().build_err.is_none()
            && !f.is_building() && !f.is_borrowed() && !f.is_inflight(Ordering::Acquire) && f.alias_of().is_none()
            && !matches!(f.key(), FnKey::Plain(_) | FnKey::Sandbox(_) | FnKey::Ctfe(_))
            && u.verdict_clean(id)
    };
    if !ready(&*up, root) || !(&*up).refresh_verified(root) { return None; }
    rebuild_rir_for_inspect(up, root).ok()?;
    if !(&*up).fns[root as usize].meta().rir.as_ref()?.aux().pending.is_empty() {
        let mut stack = vec![(root, false)];
        let mut expanded = crate::fxhash::HashSet::default();
        while let Some((id, rebuild)) = stack.pop() {
            if !ready(&*up, id) || !(&*up).refresh_verified(id) { return None; }
            let f = &(&*up).fns[id as usize];
            let Some(r) = inline_body(f).filter(|r| !r.aux().pending.is_empty()) else { continue };
            if !rebuild {
                // A shared dependency is complete by its next visit. An
                // unfinished second visit closes a cycle, so fail closed.
                if !expanded.insert(id) { return None; }
                stack.push((id, true));
                stack.extend(r.aux().pending.iter().rev().map(|&c| (c, false)));
                continue;
            }
            if id != root && !export_full() && f.meta().rir.as_ref().is_some_and(|r| r.full()) {
                // Keep the full O2 input alongside its new normal body.
                (&mut *up).fns[id as usize].meta_mut().normal_rir = None;
                build_rir_mode(up, id, RirMode::Normal).ok()?;
            } else {
                rebuild_rir_for_inspect(up, id).ok()?;
            }
            let fresh = inline_body(&(&*up).fns[id as usize])?;
            if upgradable(fresh) || !fresh.aux().pending.is_empty() { return None; }
        }
    }
    let input = (&*up).fns[root as usize].meta().rir.clone()?;
    if !ready(&*up, root) || upgradable(&input) || !input.aux().pending.is_empty() { return None; }
    let code = compile_fn_with_features(up, root).ok()?;
    let f = &(&*up).fns[root as usize];
    (ready(&*up, root) && !f.is_unverified(Ordering::Acquire)
        && std::sync::Arc::ptr_eq(&input, f.meta().rir.as_ref()?)).then_some(code)
}

/// SPEC-V repro hook: the held verdicts are released (once per hold).
pub(crate) fn specv_release() {
    let s = SPECV_HOLD.load(Ordering::Relaxed);
    if (s == 1 || s == 2) && SPECV_HOLD.compare_exchange(s, 0, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
        SPECV_RELEASES.fetch_add(1, Ordering::Relaxed);
        SWEPT.store(u64::MAX, Ordering::Relaxed);
        crate::inspect::flightrec::event("specv.release", "SPEC-V repro hook: the held verdicts are released", 0, 0);
        if specv_trace() {
            eprintln!("specv @{:.3} held verdicts released", wall_ns() as f64 / 1e9);
        }
    }
}

/// The body of `sweep_verdicts` (jit.rs).
pub(super) fn sweep_verdicts_body(sweep_at: &'static AtomicU64) {
    // at most once per TIER1_POLL: the first O3 worker calls it on every wake, and an idle worker
    // wakes on every push (step 5 screen: 189 sweeps in front of the UI, 208 ms)
    let t = wall_ns();
    if t.saturating_sub(sweep_at.load(Ordering::Relaxed)) < TIER1_POLL.as_nanos() as u64 {
        return;
    }
    // (the pending patches too: unverified O3 builds wait for none to be pending)
    // (a held repro verdict set is released by this check: specv_held)
    let _ = specv_held();
    let now = crate::borrowck::lazy::RECORDED.load(Ordering::Acquire).wrapping_mul(1 << 20).wrapping_add(PATCH_EPOCH.load(Ordering::SeqCst))
        .wrapping_add((crate::reload::UNVERIFIED_PATCHES.load(Ordering::Acquire) as u64) << 48)
        .wrapping_add(SPECV_RELEASES.load(Ordering::Relaxed) << 40);
    if SWEPT.swap(now, Ordering::Relaxed) == now {
        return;
    }
    sweep_at.store(t, Ordering::Relaxed);
    // one job across the chunks: what they collect lives in the compiler zone, which a swap
    // replaces only between jobs
    let _job = compile_job();
    let up = TIER_UNIT.load(Ordering::Acquire);
    if up.is_null() {
        return;
    }
    let patches = PATCH_EPOCH.load(Ordering::SeqCst).wrapping_add((crate::reload::UNVERIFIED_PATCHES.load(Ordering::Acquire) as u64) << 48)
        .wrapping_add(SPECV_RELEASES.load(Ordering::Relaxed) << 40);
    let live = || (TIER_UNIT.load(Ordering::Acquire) == up).then_some(up);
    // what to look at: every slot (None) or the slots flagged since the last sweep plus the
    // flagged slots whose verdict owner recorded (rule I-PUB: the scans are chunked publishes)
    let Some((look, owners, cleared, n)) = owner::publish(|| unsafe {
        let up = live()?;
        let u = &*up;
        let owners = crate::borrowck::lazy::take_recorded_owners();
        let epoch = u.tcx.collect_epoch.load(Ordering::SeqCst);
        let mut st = SWEEP_STATE.lock().unwrap_or_else(|e| e.into_inner());
        let full = owners.is_none() || st.unit != up as usize || st.patches != patches || st.epoch != epoch;
        st.unit = up as usize;
        st.patches = patches;
        st.epoch = epoch;
        let fresh = std::mem::take(&mut st.flagged);
        let look: Option<crate::fxhash::HashSet<u32>> = (!full).then(|| fresh.into_iter().filter(|&(unit, _)| unit == up as usize).map(|(_, id)| id).collect());
        let owners: crate::fxhash::HashSet<DefId> = owners.unwrap_or_default().into_iter().collect();
        let cleared: crate::fxhash::HashSet<u32> = std::mem::take(&mut st.cleared).into_iter().filter(|&(unit, _)| unit == up as usize).map(|(_, id)| id).collect();
        Some((look, owners, cleared, u.fns.len()))
    }) else { return };
    struct InSweep;
    impl Drop for InSweep {
        fn drop(&mut self) { IN_SWEEP.with(|c| c.set(false)); }
    }
    IN_SWEEP.with(|c| c.set(true));
    let _in_sweep = InSweep;
    let mut relower = Vec::new();
    let mut relower_fix: Vec<u32> = Vec::new();
    let mut verified = Vec::new();
    let mut failed = Vec::new();
    let mut at = 0;
    while at < n {
        let end = (at + SWEEP_CHUNK).min(n);
        let alive = owner::publish(|| unsafe {
            let Some(up) = live() else { return false };
            let u = &*up;
            for id in at..end {
                let f = &u.fns[id];
                let was_cleared = cleared.contains(&(id as u32));
                if !was_cleared && !f.is_unverified(Ordering::Relaxed) { continue; }
                // A flagged slot's verdict turns clean only when its owner's verdict is recorded, or with
                // a patch / a new collect epoch (then every flagged slot is looked at again). Its flag may
                // be raised after its owner's record was taken: a slot flagged since the last sweep is
                // looked at.
                let looked = look.as_ref().is_none_or(|l| l.contains(&(id as u32)))
                    || !owners.is_empty() && u.verdict_owner(id as u32).is_some_and(|d| owners.contains(&d));
                if was_cleared || looked && u.refresh_verified(id as u32) {
                    if specv_trace() {
                        eprintln!("specv @{:.3} verified #{} {} (o3={} plain_calls={})", wall_ns() as f64 / 1e9, id, short_name(&f.name()), f.is_o3(Ordering::Relaxed), f.meta().rir.as_ref().map_or(false, |r| r.plain_calls()));
                    }
                    // D3: the installed code lacks the verdict's disjoint-index checks; O3 code built
                    // while unverified lacks its noalias facts: built again
                    if f.is_compiled() && !f.is_d3_lowered(Ordering::Relaxed) && u.disjoint_checks(id as u32).is_some() {
                        // (its run-time checks are correctness: built at its pick, hot or not)
                        relower_fix.push(id as u32);
                    } else if f.is_compiled() && f.is_o3(Ordering::Relaxed) {
                        relower.push(id as u32);
                    } else {
                        if f.is_compiled() { crate::cache::warm_count::add(crate::cache::warm_count::SPECV_LATE, 1); }
                        verified.push(id as u32);
                    }
                } else if looked && matches!(u.verdict_state(id as u32), Verdict::Failed(_)) {
                    failed.push(id as u32);
                }
            }
            true
        });
        if !alive { return; }
        at = end;
    }
    owner::publish(|| unsafe {
        let Some(up) = live() else { return };
        let u = &*up;
        // a rejected body's code stays out of the code cache (pending records dropped, a stored
        // entry replaced by a miss): a later run never links code the checker refused
        if !failed.is_empty() {
            if let Some(c) = u.cache.as_ref() {
                let c = &mut *c.get();
                for &id in &failed {
                    c.reject_verdict(u, id);
                    if let Some(t) = u.plain_twin_of(id) {
                        c.reject_verdict(u, t);
                    }
                    if let Some(t) = crate::ctfe_twin::twin_of(u, id) {
                        c.reject_verdict(u, t);
                    }
                }
            }
        }
        // unverified O3 code that inlined a rejected callee: built again without it
        let mut rejected_in = Vec::new();
        if !failed.is_empty() {
            let mut a = UNVERIFIED_IN.lock().unwrap_or_else(|e| e.into_inner());
            a.retain(|&(k, c, r)| {
                if k != up as usize { return false; }
                if !failed.contains(&c) { return true; }
                if !rejected_in.contains(&r) { rejected_in.push(r); }
                false
            });
        }
        // ... and the ones whose unverified lowering calls hot twins
        let mut tc = twin_callers(u, &verified, None);
        {
            // (unverified callers of hot twins that were waiting for this)
            let mut a = TWIN_AWAIT.lock().unwrap_or_else(|e| e.into_inner());
            a.retain(|&(k, c)| {
                if k != up as usize || !verified.contains(&c) && !relower.contains(&c) && !relower_fix.contains(&c) {
                    return k == up as usize;
                }
                if specv_trace() {
                    eprintln!("specv @{:.3} awaited twin caller verified #{} {}", wall_ns() as f64 / 1e9, c, short_name(&u.fns[c as usize].name()));
                }
                if !relower.contains(&c) && !relower_fix.contains(&c) && !tc.below.contains(&c) && !tc.o3.contains(&c) {
                    if u.fns[c as usize].is_o3(Ordering::Relaxed) { tc.o3.push(c) } else { tc.below.push(c) }
                }
                false
            });
        }
        relower.extend(tc.o3.iter().copied().filter(|c| !relower_fix.contains(c)));
        // O3 builds whose snapshot left out a callee as unverified: built again now that it is
        // verified (it inlines); a root not at O3 yet checks at its install
        let mut again = Vec::new();
        {
            let mut a = UNVERIFIED_LEFT.lock().unwrap_or_else(|e| e.into_inner());
            a.retain(|&(k, c, r)| {
                if k != up as usize {
                    return false;
                }
                if !verified.contains(&c) && !relower.contains(&c) && !relower_fix.contains(&c) || !u.fns[r as usize].is_o3(Ordering::Relaxed) {
                    return true;
                }
                if !again.contains(&r) && !relower.contains(&r) && !relower_fix.contains(&r) {
                    again.push(r);
                }
                false
            });
        }
        relower_twin_callers(up, &tc);
        for &id in &relower { tier_push(id, Q_RETIER); }
        // D3: built for its run-time checks, without spending the slot's retiers
        for &id in &relower_fix {
            (*tier_rec(&u.slots, id).add(5)).fetch_or(RETIER_FIX, Ordering::Relaxed);
            tier_push(id, Q_RETIER);
        }
        for &r in &rejected_in {
            if specv_trace() {
                eprintln!("specv @{:.3} O3 #{} {} built again: it inlined a callee the borrow checker rejected", wall_ns() as f64 / 1e9, r, short_name(&u.fns[r as usize].name()));
            }
            (&mut *up).retier_fix(r);
        }
        for &r in &again {
            if specv_trace() {
                eprintln!("specv @{:.3} O3 #{} {} built again: a callee it left out unverified is verified", wall_ns() as f64 / 1e9, r, short_name(&u.fns[r as usize].name()));
            }
            (&mut *up).retier(r);
        }
        if (!verified.is_empty() || !relower.is_empty() || !relower_fix.is_empty() || !failed.is_empty()) && crate::inspect::flightrec::on() {
            // (why code is rebuilt right after: the recorder's answer to a verdict-driven change)
            let first = relower.iter().chain(relower_fix.iter()).chain(tc.below.iter()).take(4).map(|&c| short_name(&u.fns[c as usize].name()).to_string()).collect::<Vec<_>>().join(", ");
            crate::inspect::flightrec::event("specv.sweep", &format!("{} verified late, {} O3 rebuilt, {} twin callers queued, {} rejected; {} bases run twin code so far: {}", verified.len(), relower.len() + relower_fix.len(), tc.below.len(), failed.len(), SPECV_BORROWS.load(Ordering::Relaxed), first), verified.len() as u64, (relower.len() + relower_fix.len()) as u64);
        }
        let released: Vec<(u32, u8)> = {
            let mut a = AWAIT_VERDICT.lock().unwrap_or_else(|e| e.into_inner());
            // the list outlives the compiler zone (a swap destroys it): the kept part is allocated
            // in the kept heap (assigning a Vec made outside kept_with kept its zone buffer, and
            // the next await_verdict after a swap faulted reading it)
            // an O3 build of unverified code waits only for a live patch's verdict (Unit::o3_allowed)
            let all = std::mem::take(&mut *a);
            let (go, keep): (Vec<_>, Vec<_>) = crate::zone_alloc::kept_with(|| all.into_iter().partition(|(id, ..)| u.o3_allowed(*id)));
            *a = keep;
            go
        };
        for (id, why) in released { tier_push(id, why); }
    });
}

/// slots one publish of sweep_verdicts looks at
pub(super) const SWEEP_CHUNK: usize = 4096;

/// SPEC-V (inspect): why linked code's call to a twin stays a twin call, the first clause of the
/// retarget rule that fails (Unit::twin_kept), in its order
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum TwinKept { CallerTwin, CallerPending, CallerUnverifiable, CallerFailed, CallerChecks, BaseFailed, BaseNoCode, Off }

pub(crate) const TWIN_KEPT_NAMES: [&str; 8] = ["caller is a twin", "caller pending", "caller unverifiable", "caller failed", "caller needs disjoint-index checks", "base failed", "base has no code and no entry", "-twinlink"];

pub(super) fn note_twin_kept(u: &Unit, caller: u32, twin: u32, why: TwinKept) {
    TWIN_KEPT[0][why as usize].fetch_add(1, Ordering::Relaxed);
    let new = crate::zone_alloc::kept_with(|| TWIN_KEPT_AT.lock().unwrap_or_else(|e| e.into_inner()).insert((u as *const Unit as usize, caller, twin), why).is_none());
    if new && specv_trace() {
        eprintln!("specv @{:.3} linked #{} {} keeps its call to twin #{} {}: {}", wall_ns() as f64 / 1e9, caller, short_name(&u.fns[caller as usize].name()), twin, short_name(&u.fns[twin as usize].name()), TWIN_KEPT_NAMES[why as usize]);
    }
}

/// The exit line's part: twin calls kept, by clause (`TWIN_KEPT`), at the link and in the image.
pub(crate) fn twin_kept_summary() -> Option<String> {
    let part = |i: usize| {
        let n: Vec<u64> = TWIN_KEPT[i].iter().map(|c| c.load(Ordering::Relaxed)).collect();
        let total: u64 = n.iter().sum();
        (total, n.iter().zip(TWIN_KEPT_NAMES).filter(|x| *x.0 > 0).map(|(c, w)| format!("{w} {c}")).collect::<Vec<_>>().join(", "))
    };
    let ((l, ls), (i, is)) = (part(0), part(1));
    (l + i > 0).then(|| format!("twin calls kept as twin calls: {l} at links ({ls}), {i} in the image written ({is})"))
}

/// SPEC-V: twin `t` got code and its base has none: the base gets its own build in the
/// background, so it has a code entry. A twin whose base never ran is called by linked code
/// (startup image, cache entries lowered before the caller's verdict) that no relowering here
/// reaches; with the base's entry the next launch's image and links send those calls to the base
/// (build_image, twin_link_target) instead of running the twin. `hot`: the twin proved the body
/// hot (its O3 build, or stored O3 code): a compiled base goes on to its own O3 build. True:
/// asked for now. Owner thread.
pub(super) unsafe fn twin_base_build(up: *mut Unit, t: u32, hot: bool) -> bool {
    let u = &*up;
    if !queue::takes_jobs() || u.cache.is_none() { return false; }
    let FnKey::Plain(b) = *u.fns[t as usize].key() else { return false };
    if (b as usize) >= u.fns.len() || relax_backend::stats::opt_off(&u.prog.session.options, "-twinlink") {
        return false;
    }
    let f = &u.fns[b as usize];
    let already_fast = f.is_compiled() && (!hot || f.is_o3(Ordering::Relaxed) || f.is_o3_baseline(Ordering::Acquire));
    if already_fast || f.meta().build_err.is_some() || !matches!(*f.key(), FnKey::Inst(..) | FnKey::Closure(..)) || matches!(u.verdict_state(b), Verdict::Failed(_)) {
        return false;
    }
    if f.is_compiled() {
        if !queue_now(u, b, Q_MARKED) { return false; }
    } else {
        SPEC_UNIT.store(up, Ordering::Release);
        queue::spec(up as usize, b);
    }
    TWIN_BASE_BUILDS.fetch_add(1, Ordering::Relaxed);
    if specv_trace() {
        eprintln!("specv @{:.3} #{} {}: base of {}twin #{} built in the background", wall_ns() as f64 / 1e9, b, short_name(&u.fns[b as usize].name()), if hot { "hot " } else { "" }, t);
    }
    true
}

/// Stored O3 code proves the twin ran hot in an earlier session. Give its base its own build
/// after startup so a later image can retarget clean callers. Other links may be speculative
/// and leave the base to borrow_twin or a subsequent tier-up. Owner thread.
pub(super) unsafe fn twin_stored(up: *mut Unit, t: u32, o3: bool) {
    if !o3 { return; }
    let u = &mut *up;
    let FnKey::Plain(b) = *u.fns[t as usize].key() else { return };
    if (b as usize) >= u.fns.len() || u.fns[b as usize].is_compiled() {
        return;
    }
    let mut c = u.cache.take();
    let stored = c.as_mut().is_some_and(|c| c.has_stored_entry(u, b));
    u.cache = c;
    if stored {
        return;
    }
    {
        let mut g = BASE.lock().unwrap_or_else(|e| e.into_inner());
        if !g.released {
            crate::zone_alloc::kept_with(|| g.twins.push((up as usize, t, o3)));
            return;
        }
    }
    if twin_base_build(up, t, o3) {
        TWIN_BASE_STORED.fetch_add(1, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use relax_pool_wire::NeverCancel;

    fn pool_unit(tag: &str) -> Box<Unit> {
        crate::borrowck::lazy::disable_gandalf();
        let (mut u, _) = crate::jit::tests::unit_of(tag, r#"#![no_std]
            pub fn first(wait: extern "C" fn(usize) -> u64, ctx: usize) -> u64 { wait(ctx) ^ 1 }
            pub fn other() -> u64 { 7 }
        "#, &[], false);
        queue::stop_workers(std::time::Duration::from_secs(1));
        owner::call(owner::Class::Program, || {
            let names = ["first", "other"];
            assert_eq!(u.new_pool_slots(&names, &NeverCancel).unwrap(), 0);
            for (i, name) in names.into_iter().enumerate() {
                let d = (0..u.prog.defs.len() as u32).map(DefId).find(|&d| u.prog.name(d) == name).unwrap();
                assert!(u.name_slot_as(i as u32, FnKey::Inst(d, vec![]), Some(name)));
            }
        });
        u
    }

    fn image(at: u64, len: usize) -> Vec<u8> {
        // SAFETY: tests keep their Unit and these complete RX spans alive.
        unsafe { std::slice::from_raw_parts(at as *const u8, len).to_vec() }
    }

    rt_fn! { leaf fn seven() -> u64 { 7 } }
    rt_fn! { leaf fn nine() -> u64 { 9 } }

    fn run(at: u64) -> u64 {
        // SAFETY: only called on a retargeted thunk or a test stub with this ABI.
        let call: rt_fn_ty!(fn() -> u64) = unsafe { std::mem::transmute(at as usize) };
        call()
    }

    #[test]
    fn immutable_tier_eligibility_and_profile_order() {
        let v = |tier, gen| CodeKind::new(tier, origin::FRESH).pool_tier(LoweringMode::Normal, true, false, true, false, gen);
        let mut current = None;
        let full = PoolVerdict { rank: TierRank::O3Full, ..v(tier::O3, 0).unwrap() };
        for (i, (tier, next)) in [(tier::BASELINE, v(tier::BASELINE, 0)), (tier::O1, v(tier::O1, 0)), (tier::O2, v(tier::O2, 0)),
            (tier::O3, v(tier::O3, 0)), (tier::O3, Some(full)), (tier::O3, v(tier::O3, 7))].into_iter().enumerate() {
            let next = next.unwrap();
            assert_eq!(next.rank as usize, i);
            assert_eq!(next.counting_eligible, i < 5);
            assert_eq!(CodeKind::from_pool_tier(next, origin::IMAGE).unwrap().tier, tier);
            assert!(pool_promotes(next, current));
            current = Some(next);
        }
        let o1 = v(tier::O1, 0).unwrap();
        let o2 = v(tier::O2, 0).unwrap();
        let pgo = current.unwrap();
        assert!(!pool_promotes(o2, current));
        assert!(!pool_promotes(pgo, current));
        assert!(!pool_promotes(v(tier::O3, 6).unwrap(), current));
        assert!(pool_promotes(v(tier::O3, 8).unwrap(), current));
        assert!(!pool_promotes(PoolVerdict { verified: false, ..pgo }, Some(o1)));
        assert!(!pool_promotes(PoolVerdict { provisional: true, ..pgo }, Some(o1)));
        assert!(!pool_promotes(PoolVerdict { mode: LoweringMode::Plain, ..pgo }, Some(o1)));
        let cap = CodeKind::new(tier::O1, origin::FRESH).pool_tier(LoweringMode::Normal, true, false, true, true, 0).unwrap();
        assert!(pool_promotes(cap, None) && !cap.counting_eligible);
        assert!(!pool_promotes(o2, Some(cap)));
        assert!(pool_promotes(o2, Some(o1)));
        assert_eq!(v(tier::COUNTED, 0), None);
        assert_eq!(v(tier::O1, 1), None);
        let old = CodeKind::new(tier::O3, origin::CACHE).pool_tier(LoweringMode::Plain, true, false, true, false, 0).unwrap();
        assert_eq!((old.rank, old.profile_present), (TierRank::O3Baseline, false));
        for (strict_wx, checked_sync) in [(false, true), (true, false)] {
            assert_eq!(check_pool_caps(os::mem::CodeMemCaps { strict_wx, checked_sync }), Err(os::mem::CodeMemError::Unsupported));
        }
    }

    #[test]
    fn immutable_thunk_tiers_alias_and_rollback() {
        isolated_test!(immutable_thunk_tiers_alias_and_rollback);
        let mut u = pool_unit("pool_ladder");
        owner::call(owner::Class::Program, || unsafe {
            let body = x64::jump_to(seven as *const () as u64);
            let better = x64::jump_to(nine as *const () as u64);
            let digest = std::sync::Arc::new(crate::gate::CodeDigest { own: crate::gate::Dg::Unknown, ctx: Box::default() });
            let thunk = u.slots.thunk(0);
            let snapshot = image(thunk, 2 * THUNK_SIZE);
            let check = |u: &Unit, n: u64, value| {
                assert_eq!(image(thunk, 2 * THUNK_SIZE), snapshot);
                assert_eq!(SlotWord::of(&u.slots, 0).version().sequence, 2 * n);
                assert_eq!(run(thunk), value);
            };
            let first = u.install(0, &body, &[], vec![], 0).unwrap();
            check(&u, 2, 7);
            u.arm_counter(0, first);
            assert_eq!(slot_word(&u, 0), first);
            check(&u, 2, 7);
            let rec = tier_rec(&u.slots, 0);
            assert_eq!((*rec.add(3)).load(Ordering::Acquire), T_COUNTING);
            {
                let _kind = code_as(CodeKind::new(tier::O2, origin::FRESH));
                u.install(0, &better, &[], vec![], 0).unwrap();
            }
            check(&u, 3, 9);
            let base = u.install_pool_o3(0, &body, &[], &[], &[], &digest, 0).unwrap();
            assert_eq!(slot_word(&u, 0), base);
            assert_eq!((*rec.add(1)).load(Ordering::Acquire), base);
            check(&u, 4, 7);
            {
                let _kind = code_as(CodeKind::new(tier::O2, origin::FRESH));
                assert!(u.install(0, &better, &[], vec![], 0).is_err());
            }
            check(&u, 4, 7);
            let pgo = u.install_pool_o3(0, &better, &[], &[], &[], &digest, 1).unwrap();
            check(&u, 5, 9);
            assert_eq!(u.pool_verdict(0).unwrap().rank, TierRank::O3Pgo);
            assert_eq!((*rec.add(1)).load(Ordering::Acquire), pgo);
            assert!(u.install_pool_o3(0, &body, &[], &[], &[], &digest, 1).is_err());
            let gen = u.begin_patch();
            let patched = u.install(0, &body, &[], vec![], gen).unwrap();
            check(&u, 6, 7);
            assert!(u.install(0, &body, &[], vec![], gen).is_err());
            let promoted = {
                let _kind = code_as(CodeKind::new(tier::O2, origin::FRESH));
                u.install(0, &body, &[], vec![], 0).unwrap()
            };
            check(&u, 7, 7);
            assert_eq!(u.rollback_gen(gen), vec![0]);
            assert!(crate::stale::lookup(patched).is_some());
            assert!(crate::stale::lookup(promoted).is_some());
            assert_eq!(slot_word(&u, 0), pgo);
            assert!(u.fns[0].is_o3(Ordering::Acquire));
            check(&u, 8, 9);
            u.attach_alias(1, 0);
            assert_eq!(run(u.slots.thunk(1)), 9);
            assert_eq!(u.pool_verdict(1), None);
            u.detach_alias(1);
            assert_eq!(SlotWord::of(&u.slots, 1).version().sequence, 6);
            check(&u, 8, 9);
            assert_eq!(run(first), 7);
            assert_eq!(u.code.read().unwrap().slot_at(first), Some(0));
            TIER_UNIT.store(std::ptr::null_mut(), Ordering::Release);
        });
    }

    #[test]
    fn immutable_cap_and_plain_borrow_are_slot_local() {
        isolated_test!(immutable_cap_and_plain_borrow_are_slot_local);
        let mut u = pool_unit("pool_cap");
        owner::call(owner::Class::Program, || {
            let code = x64::jump_to(seven as *const () as u64);
            let digest = std::sync::Arc::new(crate::gate::CodeDigest { own: crate::gate::Dg::Unknown, ctx: Box::default() });
            let cap = u.pool_candidate(0, CodeKind::new(tier::O1, origin::FRESH), false, false, true, 0).unwrap();
            let version = u.fns[0].version;
            let at = u.install_pool_body(0, version, &code, &[], &[], &[], &digest, cap, &NeverCancel).unwrap();
            assert_eq!(u.pool_verdict(0), Some(cap));
            u.arm_counter(0, at);
            assert_eq!(slot_word(&u, 0), at);
            let twin = u.new_pool_slots(&["plain"], &NeverCancel).unwrap();
            assert!(u.name_slot_as(twin, FnKey::Plain(1), Some("plain")));
            u.install(twin, &code, &[], vec![], 0).unwrap();
            assert_eq!(u.pool_verdict(twin).unwrap().mode, LoweringMode::Plain);
            u.fns[1].set_borrowed(true);
            u.follow_twin(twin);
            assert_eq!(run(u.slots.thunk(1)), 7);
            assert_eq!(u.pool_verdict(1), None);
            let _kind = code_as(CodeKind::new(tier::O2, origin::FRESH));
            assert!(u.install(0, &code, &[], vec![], 0).is_err());
            u.install(1, &x64::jump_to(nine as *const () as u64), &[], vec![], 0).unwrap();
            assert_eq!(run(u.slots.thunk(1)), 9);
            assert_eq!(u.pool_verdict(1).unwrap().mode, LoweringMode::Normal);
            assert_eq!(u.pool_verdict(0), Some(cap));
        });
    }

    /// Code a hot site calls out of through its callee's body word runs the callee's newest code,
    /// whichever path installed the caller.
    #[test]
    fn immutable_body_calls_follow_their_callee() {
        isolated_test!(immutable_body_calls_follow_their_callee);
        use relax_backend::rir::Reloc;
        let mut u = pool_unit("pool_body_call");
        owner::call(owner::Class::Program, || {
            let caller = |callee| {
                #[cfg(target_arch = "aarch64")]
                return x64::immutable_thunk(Reloc::Body(callee), x64::DispatchForm::Pool, x64::ReceiverSync::Isb);
                #[cfg(not(target_arch = "aarch64"))]
                {
                    let (code, reloc) = x64::immutable_thunk(Reloc::Body(callee), x64::DispatchForm::Pool);
                    (code, [reloc])
                }
            };
            let unknown = u.fns.len() as u32;
            let (code, relocs) = caller(unknown);
            let e = u.install(0, &code, &relocs, vec![], 0).unwrap_err();
            assert!(e.contains(&format!("slot {unknown}")), "{e}");
            let (code, relocs) = caller(1);
            u.install(0, &code, &relocs, vec![], 0).unwrap();
            u.install(1, &x64::jump_to(seven as *const () as u64), &[], vec![], 0).unwrap();
            assert_eq!(run(u.slots.thunk(0)), 7);
            let _kind = code_as(CodeKind::new(tier::O2, origin::FRESH));
            u.install(1, &x64::jump_to(nine as *const () as u64), &[], vec![], 0).unwrap();
            assert_eq!(run(u.slots.thunk(0)), 9);
        });
    }

    #[test]
    fn immutable_sync_failure_and_cancellation_preserve_target() {
        isolated_test!(immutable_sync_failure_and_cancellation_preserve_target);
        use os::mem::{inject::{self, Op}, CodeMemError};
        let mut u = pool_unit("pool_sync");
        owner::call(owner::Class::Program, || unsafe {
            let body = x64::jump_to(seven as *const () as u64);
            let at = u.emit_linked(&body, &[]).unwrap();
            let slot = SlotWord::of(&u.slots, 0);
            let expected = slot.version();
            let spans = [(at, body.len())];
            let failed = inject::fail(Op::Sync, None, CodeMemError::SyncFailed);
            assert_eq!(slot.commit_install(expected, at, &spans, &NeverCancel, || {}),
                Err(InstallError::Memory(CodeMemError::SyncFailed)));
            assert_eq!(failed.hits(), 1);
            assert_eq!(slot.version(), expected);
            drop(failed);
            assert_eq!(slot.commit_install(expected, at, &spans, &AtomicBool::new(true), || {}),
                Err(InstallError::Memory(CodeMemError::Cancelled)));
            assert_eq!(slot.version(), expected);
            let failed = inject::fail(Op::Sync, None, CodeMemError::SyncFailed);
            assert!(u.install(0, &body, &[], vec![], 0).is_err());
            assert_eq!(failed.hits(), 1);
            assert!(!u.fns[0].is_compiled());
            assert_eq!(SlotWord::of(&u.slots, 0).version(), expected);
        });
    }

    #[test]
    fn immutable_publishers_reject_aba_and_return_through_old_frame() {
        isolated_test!(immutable_publishers_reject_aba_and_return_through_old_frame);
        use std::sync::Barrier;
        extern "C" fn wait(ctx: usize) -> u64 {
            // SAFETY: the scoped worker joins before its caller drops the barrier.
            let gate = unsafe { &*(ctx as *const Barrier) };
            gate.wait();
            gate.wait();
            42
        }
        let mut u = pool_unit("pool_publish");
        let (old, a, b) = owner::call(owner::Class::Program, || unsafe {
            let (code, pc, relocs) = compile_fn(&mut *u, 0).unwrap();
            let old = u.install(0, &code, &relocs, pc, 0).unwrap();
            let mut fresh = |target| {
                let bytes = x64::jump_to(target);
                let at = u.emit_linked(&bytes, &[]).unwrap();
                u.index_code(at, bytes.len() as u32, 0, None, None);
                (at, bytes.len())
            };
            (old, fresh(seven as *const () as u64), fresh(nine as *const () as u64))
        });
        let slot = SlotWord::of(&u.slots, 0);
        let expected = slot.version();
        let thunk = u.slots.thunk(0);
        let gate = Barrier::new(2);
        let start = Barrier::new(2);
        std::thread::scope(|scope| {
            let old_call = scope.spawn(|| {
                // SAFETY: the installed function has this signature until it enters wait.
                let f: rt_fn_ty!(fn(extern "C" fn(usize) -> u64, usize) -> u64) = unsafe { std::mem::transmute(thunk as usize) };
                f(wait, &gate as *const Barrier as usize)
            });
            gate.wait();
            let publish = |span: (u64, usize)| {
                start.wait();
                // SAFETY: indexed and fully written before spawning, retained until join.
                unsafe { slot.commit_install(expected, span.0, &[span], &NeverCancel, || {}) }
            };
            let one = scope.spawn(move || publish(a));
            let two = publish(b);
            let one = one.join().unwrap();
            gate.wait();
            assert_eq!(old_call.join().unwrap(), 43);
            assert!(matches!((one, two), (Ok(()), Err(InstallError::Stale)) | (Err(InstallError::Stale), Ok(()))));
            assert_eq!(run(thunk), if one.is_ok() { 7 } else { 9 });
        });
        assert_eq!(u.code.read().unwrap().slot_at(old), Some(0));
        slot.store(old, Ordering::Release);
        assert_eq!(unsafe { slot.commit_install(expected, a.0, &[a], &NeverCancel, || {}) }, Err(InstallError::Stale));
        assert_eq!(slot.load(Ordering::Acquire), old);
    }

    /// A thunk's head follows its slot's target under the claim (`SlotWord::sync_head`): a direct
    /// branch to sealed code, the table-word path to anything else. Eight threads call
    /// through the thunk all the while, four with a JIT thread block and four without one (a
    /// native audio thread before its first entry), and every call reaches a live target, also
    /// after a sealed target they ran is retired by a trap fill.
    #[test]
    fn thunk_heads_and_entry_pads_follow_their_slot_under_eight_callers() {
        isolated_test!(thunk_heads_and_entry_pads_follow_their_slot_under_eight_callers);
        use code_mem::heads;
        use std::sync::atomic::AtomicBool;
        rt_fn! { leaf fn eleven() -> u64 { 11 } }
        rt_fn! { leaf fn thirteen() -> u64 { 13 } }
        const ROUNDS: usize = 300;
        let u = pool_unit("pool_heads");
        let page = os::mem::page_size();
        // Each target on a page of its own (a trap fill takes whole pages): sealed in the band
        // where there is one, or a single install.
        let place = |f: u64, sealed: bool| owner::call(owner::Class::Program, || {
            let code = body_code(f);
            if !sealed || u.sealed_end == 0 {
                let at = u.code_bump(WIN_CODE, page, page);
                // SAFETY: a fresh page of the code window, published below before any call.
                unsafe {
                    os::mem::try_write_code(at, &code).unwrap();
                    os::mem::try_sync_icache(at, code.len()).unwrap();
                }
                return (at, code.len());
            }
            let at = try_bump(&u.sealed_next, page, page, u.sealed_end).unwrap();
            let (next, used) = (AtomicU64::new(at), AtomicU64::new(0));
            let kind = PoolCodeKind::Body { id: 1, kind: CodeKind::new(tier::O3, origin::FRESH), twin: false };
            let body: Vec<u8> = code.iter().copied().chain(relax_backend::rir::unwind_info_words(&[], &[], &[], 0).into_iter().flat_map(u32::to_le_bytes)).collect();
            let piece = [PoolCode { kind, code: &body, relocs: &[], binds: &[], align: 16, group: None }];
            let batch = PoolBatch { code: &piece, target: PoolTarget::Window { next: &next, end: at + page, used: &used, seal: true },
                tls_key: None, tls_slow: None, resume: None, separate_groups: None, strict_wx: true, workers: 1 };
            let published = link_pool_batch(None, &batch, &NeverCancel).unwrap();
            assert!(published.sealed && os::mem::sealed_code(published.at[0]));
            (published.at[0], code.len())
        });
        let sealed = u.sealed_window().is_some();
        assert_eq!(sealed, os::mem::seal_kind() != os::mem::Seal::None);
        let (a, b, d) = (place(seven as *const () as u64, true), place(nine as *const () as u64, true), place(thirteen as *const () as u64, true));
        let c = place(eleven as *const () as u64, false);
        assert!(!os::mem::sealed_code(c.0));
        let thunk = u.slots.thunk(1);
        let slot = SlotWord::of(&u.slots, 1);
        // SAFETY: the slot's thunk is published and permanent.
        let head = || unsafe { heads::read(thunk) };
        let table = heads::table(&u.slots, 1).expect("a pool slot's thunk has a head");
        assert_eq!(head(), table);
        // SAFETY: a sealed body has its pad before it.
        let pad_word = |body: (u64, usize)| unsafe { heads::read(body.0 - heads::SIZE) };
        let commit = |to: (u64, usize)| {
            // SAFETY: every target is published, resident code for the test's lifetime.
            unsafe { slot.commit_install(slot.version(), to.0, &[], &NeverCancel, || {}) }.unwrap();
            let want = if sealed && to != c { heads::direct(thunk, to.0, table).unwrap() } else { table };
            assert_eq!(head(), want, "the head for {:#x}", to.0);
            assert_eq!(heads::table(&u.slots, 1), Some(table), "either head is known as one");
            if !sealed { return; }
            // Every pad this slot ever turned leads to its target: into the body, or to the thunk.
            for body in [a, b, d] {
                let pad = body.0 - heads::SIZE;
                let want = if body == to { heads::OPEN } else { heads::jump(pad, thunk).unwrap() };
                assert_eq!(pad_word(body), want, "the pad of {:#x} for {:#x}", body.0, to.0);
            }
        };
        if sealed {
            // Another slot of the same body neither turns its pad nor opens it.
            let alias = SlotWord::of(&u.slots, 0);
            for to in [a.0, c.0, a.0, u.slots.stub(0)] {
                // SAFETY: as in `commit`.
                unsafe { alias.commit_install(alias.version(), to, &[], &NeverCancel, || {}) }.unwrap();
                assert_eq!(pad_word(a), heads::OPEN);
            }
            // With its thunk out of a branch's reach a pad stays open: no call was linked to it.
            code_mem::EntryPad::follow(1, thunk + (1 << 32), a.0, c.0);
            assert_eq!(pad_word(a), heads::OPEN);
            // A pad never linked may be open while its slot is elsewhere; one pass over the
            // versions turns each.
            for to in [a, b, d] {
                // SAFETY: as in `commit`.
                unsafe { slot.commit_install(slot.version(), to.0, &[], &NeverCancel, || {}) }.unwrap();
            }
        }
        commit(a);
        let (stop, wrong, calls) = (AtomicBool::new(false), AtomicU64::new(0), AtomicU64::new(0));
        let generation = AtomicU64::new(0);
        let seen: [AtomicU64; 8] = Default::default();
        // The callers stop however the writer leaves, a failed check too: the scope joins them.
        struct Stop<'a>(&'a AtomicBool);
        impl Drop for Stop<'_> {
            fn drop(&mut self) { self.0.store(true, Ordering::Relaxed); }
        }
        std::thread::scope(|scope| {
            let _stop = Stop(&stop);
            for (r, seen) in seen.iter().enumerate() {
                let (stop, wrong, calls, generation) = (&stop, &wrong, &calls, &generation);
                scope.spawn(move || {
                    if r % 2 == 0 {
                        // a JIT thread block, as a thread that entered the program has
                        let _ = crate::jit::tls_block();
                    }
                    let mut synced = u64::MAX;
                    // As callers linked to the thunk, and to the pad of each version.
                    let entries = if sealed { vec![thunk, a.0 - heads::SIZE, b.0 - heads::SIZE, d.0 - heads::SIZE] } else { vec![thunk] };
                    for &entry in entries.iter().cycle() {
                        if stop.load(Ordering::Relaxed) { break; }
                        let now = generation.load(Ordering::Acquire);
                        if now != synced {
                            // What this thread fetches next was written before `now`.
                            context_sync();
                            synced = now;
                        }
                        if !matches!(run(entry), 7 | 9 | 11 | 13) {
                            wrong.fetch_add(1, Ordering::Relaxed);
                        }
                        calls.fetch_add(1, Ordering::Relaxed);
                        seen.store(now, Ordering::Release);
                    }
                });
            }
            let wait = |what: &str, done: &dyn Fn() -> bool| {
                let t0 = std::time::Instant::now();
                while !done() {
                    assert!(t0.elapsed().as_secs() < 30, "{what}");
                    std::thread::yield_now();
                }
            };
            wait("the callers never ran", &|| calls.load(Ordering::Relaxed) >= 8);
            for _ in 0..ROUNDS {
                for to in [b, c, d, a, d, b, a] { commit(to); }
            }
            // Retire d: no head names it, every caller has synchronised since, then its page
            // holds the trap. A call that still reached it would trap.
            commit(a);
            let retired = generation.fetch_add(1, Ordering::AcqRel) + 1;
            wait("a caller never synchronised", &|| seen.iter().all(|s| s.load(Ordering::Acquire) >= retired));
            crate::invalid::trap_fill(&mut [(0, d.0, d.0 + d.1 as u64)]);
            let before = calls.load(Ordering::Relaxed);
            for _ in 0..ROUNDS {
                for to in [b, c, a, c, b, a] { commit(to); }
            }
            wait("the callers stopped after the fill", &|| calls.load(Ordering::Relaxed) >= before + 8);
        });
        assert_eq!(wrong.load(Ordering::Relaxed), 0, "every call reached a live target ({} calls)", calls.load(Ordering::Relaxed));
        assert!(image(d.0, d.1).chunks(4).all(|w| w == &crate::invalid::TRAP[..w.len()]));
        assert_eq!(run(thunk), 7);
        if sealed {
            // A caller suspended since before the fill returns through the retired body's pad.
            assert_eq!([a, b, d].map(|v| run(v.0 - heads::SIZE)), [7; 3]);
        }
    }

    /// A jump to `f`, as long as a body's unwind record wants the code before it: whole words.
    fn body_code(f: u64) -> Vec<u8> {
        let mut code = x64::jump_to(f);
        code.resize(code.len().next_multiple_of(4), 0xcc);
        code
    }

    fn context_sync() {
        #[cfg(target_arch = "aarch64")]
        // SAFETY: an isb changes no register or memory.
        unsafe { core::arch::asm!("isb", options(nostack, preserves_flags)) };
        #[cfg(not(target_arch = "aarch64"))]
        std::hint::black_box(core::arch::x86_64::__cpuid(0));
    }

    /// Calls turn from their slot's thunk to its body's pad while threads run them, wherever their
    /// field lies (x86-64: at every place in a quadword, so also across two), and then follow the
    /// slot. A call keeps its thunk when its slot's code is not sealed.
    #[test]
    fn direct_calls_link_and_retarget_under_running_callers() {
        isolated_test!(direct_calls_link_and_retarget_under_running_callers);
        use crate::cache::pool_reloc::Local;
        use code_mem::{heads, DirectCalls};
        use relax_pool_wire::{RelocRole, WireReloc};
        use std::sync::atomic::AtomicBool;
        const ROUNDS: usize = 200;
        /// One per place of the field in a quadword.
        const CALLERS: usize = 8;
        let u = pool_unit("pool_direct_calls");
        let sealed = u.sealed_window().is_some();
        let publish = |pieces: &[PoolCode<'_>]| {
            let batch = PoolBatch { code: pieces, target: u.sealed_window().unwrap_or_else(|| u.pool_window()),
                tls_key: None, tls_slow: None, resume: None, separate_groups: None, strict_wx: false, workers: 1 };
            link_pool_batch(None, &batch, &NeverCancel).unwrap()
        };
        let body = |f: u64| {
            let code: Vec<u8> = body_code(f).into_iter()
                .chain(relax_backend::rir::unwind_info_words(&[], &[], &[], 0).into_iter().flat_map(u32::to_le_bytes)).collect();
            let kind = PoolCodeKind::Body { id: 1, kind: CodeKind::new(tier::O3, origin::FRESH), twin: false };
            publish(&[PoolCode { kind, code: &code, relocs: &[], binds: &[], align: 16, group: None }]).at[0]
        };
        let (a, b) = (body(seven as *const () as u64), body(nine as *const () as u64));
        let slot = SlotWord::of(&u.slots, 1);
        // SAFETY: both bodies are published and stay for the test's lifetime.
        let set = |to: u64| unsafe { slot.commit_install(slot.version(), to, &[], &NeverCancel, || {}) }.unwrap();
        // `k` instructions, a frame, the call, and back.
        let caller = |k: usize| -> (Vec<u8>, u32) {
            if cfg!(target_arch = "aarch64") {
                let words = std::iter::repeat_n(0xd503_201f_u32, k).chain([0xa9bf_7bfd, 0x9400_0000, 0xa8c1_7bfd, 0xd65f_03c0]);
                (words.flat_map(u32::to_le_bytes).collect(), k as u32 * 4 + 4)
            } else {
                // push rbp; call rel32; pop rbp; ret
                (std::iter::repeat_n(0x90, k).chain([0x55, 0xe8, 0, 0, 0, 0, 0x5d, 0xc3]).collect(), k as u32 + 2)
            }
        };
        let code: [_; CALLERS] = std::array::from_fn(caller);
        let relocs = code.each_ref().map(|c| [WireReloc { off: c.1, field: heads::CALL, role: RelocRole::Call, local: 0, addend: 0 }]);
        let thunk = u.slots.thunk(1);
        let binds = [pool_layout::Bind::Fixed(Local::Function { table: u.slots.table(1), body: u.slots.body(1), callable: thunk, thunk })];
        let pieces: [_; CALLERS] = std::array::from_fn(|i| PoolCode { kind: PoolCodeKind::Jump, code: &code[i].0, relocs: &relocs[i], binds: &binds, align: 16, group: None });
        // Where the call of caller `i` at `at` goes.
        let dest = |at: u64, i: usize| {
            let at = at + u64::from(code[i].1);
            // SAFETY: a published caller's branch, which no one is changing.
            let w = unsafe { std::ptr::read_unaligned(at as *const u32) };
            if cfg!(target_arch = "aarch64") {
                assert_eq!(w >> 26, 0b100101, "still a bl");
                return at.wrapping_add_signed(((w << 6) as i32 >> 4).into());
            }
            // SAFETY: as above.
            assert_eq!(unsafe { std::ptr::read_volatile((at - 1) as *const u8) }, 0xe8, "still a call");
            (at + 4).wrapping_add_signed((w as i32).into())
        };
        set(a);
        let live: [AtomicU64; CALLERS] = Default::default();
        let (stop, wrong) = (AtomicBool::new(false), AtomicU64::new(0));
        let calls: [AtomicU64; 4] = Default::default();
        struct Stop<'a>(&'a AtomicBool);
        impl Drop for Stop<'_> {
            fn drop(&mut self) { self.0.store(true, Ordering::Relaxed); }
        }
        std::thread::scope(|scope| {
            let _stop = Stop(&stop);
            for n in &calls {
                let (live, stop, wrong) = (&live, &stop, &wrong);
                scope.spawn(move || while !stop.load(Ordering::Relaxed) {
                    for at in live {
                        let at = at.load(Ordering::Acquire);
                        if at != 0 && !matches!(run(at), 7 | 9) { wrong.fetch_add(1, Ordering::Relaxed); }
                    }
                    n.fetch_add(1, Ordering::Release);
                });
            }
            // Every thread has run each live caller since.
            let turn = || for n in &calls {
                let (from, t0) = (n.load(Ordering::Acquire), std::time::Instant::now());
                while n.load(Ordering::Acquire) < from + 2 {
                    assert!(t0.elapsed().as_secs() < 30, "a caller hangs");
                    std::thread::yield_now();
                }
            };
            for round in 0..ROUNDS {
                let batch = publish(&pieces);
                assert_eq!(batch.sealed, sealed);
                for (live, &at) in live.iter().zip(&batch.at) { live.store(at, Ordering::Release); }
                turn();
                let direct = DirectCalls::default();
                direct.note_calls(&pieces, &batch);
                direct.note_body(1, a);
                assert_eq!(direct.link(&u.slots, 1 + round % 3), if sealed { (CALLERS, 0) } else { (0, 0) });
                let to = if sealed { a - heads::SIZE } else { thunk };
                for (i, &at) in batch.at.iter().enumerate() { assert_eq!(dest(at, i), to, "round {round}, caller {i}"); }
                turn();
                // An edit reaches every linked call, and a rollback leads back.
                for (body, value) in [(b, 9), (a, 7)] {
                    set(body);
                    for &at in &batch.at { assert_eq!(run(at), value); }
                }
            }
        });
        assert_eq!(wrong.load(Ordering::Relaxed), 0, "every call reached a live target");
    }

    #[test]
    fn immutable_terminal_invalidation_spares_live_neighbor() {
        isolated_test!(immutable_terminal_invalidation_spares_live_neighbor);
        use crate::invalid::{self, Group};
        let mut u = pool_unit("pool_retire");
        owner::call(owner::Class::Program, || {
            let gen = u.begin_patch();
            let dead = u.install(0, &x64::jump_to(seven as *const () as u64), &[], vec![], gen).unwrap();
            let live = u.install(1, &x64::jump_to(nine as *const () as u64), &[], vec![], gen).unwrap();
            assert_eq!(dead / os::mem::page_size(), live / os::mem::page_size());
            u.arm_counter(0, dead);
            assert_eq!(run(u.slots.thunk(0)), 7);
            let g = Group::Patch { slot: 0, gen };
            assert_eq!(invalid::invalidate(&mut u, |x| x == g, gen, "invalidated code", None, "layout change").0, 1);
            assert_eq!(slot_word(&u, 0), u.slots.stub(0));
            assert!(invalid::is_dead(&u, g));
            let rec = tier_rec(&u.slots, 0);
            // SAFETY: terminal invalidation retains the tier record.
            unsafe {
                assert_eq!((*rec.add(3)).load(Ordering::Acquire), 0);
                assert_eq!((*rec.add(1)).load(Ordering::Acquire), u.slots.stub(0));
            }
            TIER_UNIT.store(std::ptr::null_mut(), Ordering::Release);
            assert!(crate::stale::lookup(dead + 4).is_some());
            assert!(image(dead, 16).chunks_exact(4).all(|word| word == invalid::TRAP));
            assert_eq!(run(u.slots.thunk(1)), 9);
            assert!(crate::stale::lookup(live).is_none());
        });
    }

    #[test]
    fn immutable_module_unload_keeps_its_slots_words() {
        isolated_test!(immutable_module_unload_keeps_its_slots_words);
        use crate::invalid::{self, Group};
        let mut u = pool_unit("pool_unload");
        owner::call(owner::Class::Program, || {
            let FnKey::Inst(d, _) = u.fns[0].key() else { panic!("the first slot is a function's") };
            let krate = u.prog.def(*d).krate;
            crate::modules::note_module_crate(krate);
            let gone = u.install(0, &x64::jump_to(seven as *const () as u64), &[], vec![], 0).unwrap();
            assert_eq!(run(u.slots.thunk(0)), 7);
            let of_module = |g: Group| matches!(g, Group::Module { krate: k, .. } if k == krate);
            assert_eq!(invalid::invalidate(&mut u, of_module, 0, "unloaded module", None, "unload").0, 1);
            // a stale call faults in the module's unreachable chunk, instead of building it again
            assert_eq!(slot_word(&u, 0), gone);
            assert!(crate::stale::lookup(gone).is_some());
        });
    }

    fn check_prelinked_twin(o3: bool) {
        use crate::cache::{Cache, CacheCell, Mode};
        crate::borrowck::lazy::disable_gandalf();
        let (mut u, ids) = crate::jit::tests::unit_of("prelink_twin", "#![no_std] pub fn body() {}", &["body"], false);
        queue::stop_workers(std::time::Duration::from_secs(1));
        let root = std::env::temp_dir().join(format!("relax-prelink-twin-{}", std::process::id()));
        owner::call(owner::Class::Program, || unsafe {
            let base = ids[0];
            let t = u.plain_twin(base);
            let (code, pc, relocs, used_features) = compile_fn_with_features(&mut *u, t).unwrap();
            let mut c = Cache::open_in(&u, Mode::ReadOnly, root.clone()).unwrap();
            c.mode = Mode::On;
            if o3 {
                let digest = crate::gate::CodeDigest { own: crate::gate::Dg::Unknown, ctx: Box::default() };
                let p = c.defer_record_o3(&u, t, &code, &relocs, &pc, used_features, &[], &[], std::sync::Arc::new(digest)).unwrap();
                c.record_pending(&u, &p);
            } else {
                c.record(&u, t, &code, &relocs, &pc, used_features);
            }
            assert!(c.record_manifest(&u, 0, &[t], 1, &|| false));
            c.flush().unwrap();
            drop(c);
            let mut c = Cache::open_in(&u, Mode::ReadOnly, root.clone()).unwrap();
            c.load_manifest(0);
            u.cache = Some(Box::new(CacheCell::new(c)));
            assert_eq!(prelink_startup(&mut *u), 1, "the image installed the twin");
            let t = u.plain_twin_of(base).unwrap();
            assert!(u.fns[t as usize].is_compiled());
            assert_eq!(u.fns[t as usize].is_o3(Ordering::Relaxed), o3);
            assert_eq!(BASE.lock().unwrap().twins.len(), usize::from(o3), "only O3 waits for release");
            release_base(&mut *u);
            // Demand and speculative links also report cold twins directly.
            if !o3 { twin_stored(&mut *u, t, false); }
            assert_eq!(TWIN_BASE_STORED.load(Ordering::Relaxed), u64::from(o3), "a build of the base");
        });
        if !o3 {
            let base = ids[0];
            CODE_CACHE_EMPTY.store(false, Ordering::Relaxed);
            owner::call(owner::Class::Program, || {
                u.borrow_callees(std::iter::once(base));
                assert!(!u.fns[base as usize].is_borrowed(), "a cached twin waits for a cache link");
            });
            let before = LAZY_FRONTS.load(Ordering::Relaxed);
            unsafe { compile_slot(&mut *u, base); }
            assert!(u.cache.as_ref().unwrap().is_linked(base), "demand links the twin entry for the base");
            assert_eq!(SPECV_BORROWS.load(Ordering::Relaxed), 0);
            assert_eq!(LAZY_FRONTS.load(Ordering::Relaxed), before);
        }
        drop(u);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn prelink_cold_twin_does_not_queue_its_base() {
        isolated_test!(prelink_cold_twin_does_not_queue_its_base);
        check_prelinked_twin(false);
    }

    #[test]
    fn prelink_o3_twin_queues_its_base() {
        isolated_test!(prelink_o3_twin_queues_its_base);
        check_prelinked_twin(true);
    }

    #[test]
    fn hot_twin_base_build_promotes_baseline_compiled_base() {
        isolated_test!(hot_twin_base_build_promotes_baseline_compiled_base);
        let (mut u, ids) = crate::jit::tests::unit_of("hot_twin_base", "#![no_std] pub fn body() {}", &["body"], false);
        queue::stop_workers(std::time::Duration::from_secs(1));
        let root = std::env::temp_dir().join(format!("relax-hot-twin-base-{}", std::process::id()));
        owner::call(owner::Class::Program, || unsafe {
            let c = crate::cache::Cache::open_in(&u, crate::cache::Mode::ReadOnly, root.clone()).unwrap();
            u.cache = Some(Box::new(crate::cache::CacheCell::new(c)));
            let base = ids[0];
            let t = u.plain_twin(base);
            let up: *mut Unit = &mut *u;
            let state = &*tier_rec(&(*up).slots, base).add(3);
            u.fns[base as usize].set_compiled(true);
            assert!(!twin_base_build(up, t, false), "compiled code is enough for a cold twin");
            assert!(!twin_base_build(up, t, true), "nothing runs in the base yet");
            state.store(T_COUNTING, Ordering::Release);
            assert!(twin_base_build(up, t, true));
            assert_eq!(state.load(Ordering::Acquire), T_QUEUED);
            assert!(queue::tiers().iter().any(|e| e.0 == base));
            assert!(!twin_base_build(up, t, true), "one O3 build");
            for baseline in [false, true] {
                state.store(T_COUNTING, Ordering::Release);
                u.fns[base as usize].set_o3(!baseline, Ordering::Relaxed);
                u.fns[base as usize].set_o3_baseline(baseline, Ordering::Release);
                assert!(!twin_base_build(up, t, true), "O3 code has nowhere to go");
            }
        });
        std::fs::remove_dir_all(root).unwrap();
    }
}

/// SPEC-V: whether uncompiled slot `c` ran inside twin code without code of its own: its twin was
/// lowered (an O3 inline candidate of twin code) but has no standalone code to lend (borrow_twin).
pub(super) fn ran_in_twin_code(u: &Unit, c: u32) -> bool {
    u.plain_twin_of(c).is_some_and(|t| u.fns[t as usize].meta().rir.is_some() && !u.fns[t as usize].is_compiled())
}

/// SPEC-V: at most this many callees are built ahead of one replacement's install (prebuild_callees)
const PREBUILD_MAX: usize = 256;

/// A background replacement (an O3 build) about to be installed calls, through `relocs`, slots that
/// have no code yet but ran inside the code it replaces (inlined there, or in twin code), or in the
/// session that made the startup image (`ran_before`), or that the build kept as calls because
/// their bodies were not there yet (`absent`: inline candidates of a warm session, whose code came
/// from the disk cache). SPEC-V bases whose twins have code borrow it (borrow_twin); the others
/// link their stored entry, or get their first code built here, on this worker, before the swap
/// -- and so do theirs, up to PREBUILD_MAX -- so the program's first calls into the new code never
/// compile on its threads. After the first present only (startup stays lazy). Called off the owner,
/// between a build and its install.
pub(super) unsafe fn prebuild_callees(up: *mut Unit, relocs: &[relax_backend::rir::RelocAt], absent: &[u32]) {
    if !past_startup() {
        return;
    }
    // nothing calls these before the install, so they run behind (on Apple silicon off the
    // performance cores while the person's work runs), and the O3 job's own kind comes back for it
    let _behind = WorkBehind::on();
    let mut calls: Vec<u32> = relocs.iter().filter_map(|r| match r.target { relax_backend::rir::Reloc::Call(c) | relax_backend::rir::Reloc::Body(c) => Some(c), _ => None }).collect();
    let mut seen: Vec<u32> = Vec::new();
    let mut built = 0usize;
    while !calls.is_empty() && built < PREBUILD_MAX {
        calls.sort_unstable();
        calls.dedup();
        let reached: Vec<u32> = owner::publish(|| {
            let u = &mut *up;
            std::mem::take(&mut calls).into_iter().filter(|&c| {
                if c as usize >= u.fns.len() { return false; }
                let f = &u.fns[c as usize];
                if f.is_compiled() || f.meta().build_err.is_some() || !matches!(*f.key(), FnKey::Inst(..) | FnKey::Closure(..) | FnKey::Glue(..)) {
                    return false;
                }
                if f.is_twin_ran(Ordering::Relaxed) {
                    if u.twin_linked_from_cache(c) { return true; }
                    if u.borrow_twin(c).is_some() { return false; }
                }
                // Ran inside other code, or was left out of the replacement's inline tree.
                let f = &u.fns[c as usize];
                f.is_ran_before(Ordering::Relaxed) || ran_in_twin_code(u, c) || u.has_copies(c) || absent.contains(&c)
            }).collect()
        });
        for c in reached {
            if seen.contains(&c) { continue; }
            seen.push(c);
            // the stored entry's link, one take per slot (rule I-PUB): a link may need what a publish
            // never runs -- a static's initializer, its own front under RELAX_CACHE=verify -- and
            // then bails
            let ready = || matches!(owner::publish_or_bail(|| ready_code_locked(up, c).is_some()), Ok(true));
            if ready() { continue; }
            if built >= PREBUILD_MAX { break; }
            built += 1;
            // (a build whose take bails leaves the slot to the program's own lazy compile: I-PURE)
            if !spec_build(up, c) || !ready() { continue; }
            SPECV_PREBUILT.fetch_add(1, Ordering::Relaxed);
            owner::publish(|| {
                let u = &*up;
                if let Some(refs) = u.code.read().unwrap_or_else(|e| e.into_inner()).refs_at(u.fns[c as usize].code) {
                    calls.extend(refs.slots().iter().copied());
                }
            });
        }
    }
}

pub(super) fn short_name(n: &str) -> &str {
    let n = n.split('<').next().unwrap_or(n);
    match n.rmatch_indices("::").nth(1) { Some((i, _)) => &n[i + 2..], None => n }
}

/// SPEC-V: the slots among `cands` (None: every slot) whose current lowering calls `twin` (None:
/// any twin built at O3), by what brings them to the base slots: `o3` verified and built at O3
/// (retier: lowered again as verified code, so the hot chain under them reaches the slots
/// themselves: noalias, inlining, cache entries, PGO counts); `below` verified, below O3 (an O3
/// build lowers them again); `unverified` (their verdicts go first in
/// the checker's queue). Unit read. (A slot that merely turned hot once -- a loader, a lukewarm UI
/// fn -- is not rebuilt at O3 for its twins.)
#[derive(Default)]
pub(super) struct TwinCallers { pub(super) o3: Vec<u32>, pub(super) below: Vec<u32>, pub(super) unverified: Vec<u32> }

/// SPEC-V: the callers of hot twins to bring to the base slots: those of `cands` whose RIR calls an
/// O3 twin, and (`twin`) the lowerings that called `twin` (TWIN_USERS: every RIR with calls to a
/// twin is recorded there, set_rir: no scan of every slot's RIR at a twin's install).
pub(super) fn twin_callers(u: &Unit, cands: &[u32], twin: Option<u32>) -> TwinCallers {
    let hot = |t: u32| matches!(*u.fns[t as usize].key(), FnKey::Plain(_)) && match twin {
        Some(w) => t == w,
        None => u.fns[t as usize].is_o3(Ordering::Relaxed),
    };
    let mut out = TwinCallers::default();
    let classify = |out: &mut TwinCallers, c: u32| {
        let f = &u.fns[c as usize];
        if !f.is_compiled() || matches!(*f.key(), FnKey::Plain(_) | FnKey::Sandbox(_) | FnKey::Ctfe(_) | FnKey::Glue(..) | FnKey::Shim(_)) || out.o3.contains(&c) || out.below.contains(&c) || out.unverified.contains(&c) {
            return;
        }
        if f.is_unverified(Ordering::Relaxed) {
            out.unverified.push(c);
        } else if f.is_o3(Ordering::Relaxed) {
            out.o3.push(c);
        } else {
            out.below.push(c);
        }
    };
    let rir_calls = |c: u32| u.fns[c as usize].meta().rir.as_ref().is_some_and(|r| r.plain_calls() && r.blocks.iter().any(|b| b.insts.iter().any(|i| matches!(r.ops.as_call(i), Some(relax_backend::rir::CallRef { callee: relax_backend::rir::Callee::Fn(t), .. }) if hot(t)))));
    cands.iter().copied().filter(|&c| rir_calls(c)).for_each(|c| classify(&mut out, c));
    // the lowerings that called `twin` (TWIN_USERS, kept when their RIR is dropped): a twin's
    // callers are mostly twins themselves (a twin calls twins), so the chain is walked up to the
    // bodies that are not twins
    if let Some(t) = twin {
        let users = TWIN_USERS.lock().unwrap_or_else(|e| e.into_inner());
        let mut seen = vec![t];
        let mut todo = vec![t];
        while let Some(t) = todo.pop() {
            for &c in users.get(&(u as *const Unit as usize, t)).map_or(&[][..], |v| &v[..]) {
                if seen.contains(&c) || (c as usize) >= u.fns.len() {
                    continue;
                }
                seen.push(c);
                if matches!(*u.fns[c as usize].key(), FnKey::Plain(_)) {
                    if seen.len() < 256 { todo.push(c); }
                } else {
                    classify(&mut out, c);
                }
            }
        }
    }
    out
}

/// SPEC-V: whether an unverified callee among `inlined` (of the snapshot's `unverified_in`) was
/// rejected by the borrow checker since the snapshot (owner)
pub(super) fn inlined_rejected(u: &Unit, unverified_in: &[u32], inlined: &[u32]) -> bool {
    unverified_in.iter().any(|c| inlined.contains(c) && matches!(u.verdict_state(*c), Verdict::Failed(_)))
}

/// SPEC-V: slot `caller`'s RIR sends a call to `twin`: its lowering (lower.rs; any lowering thread),
/// or a body it inlined (set_rir)
pub(crate) fn note_twin_user(u: &Unit, caller: u32, twin: u32) {
    // (a lowering ahead's temporary reference: its take notes the slot, take_lowered_ahead)
    if caller == twin || (caller as usize) >= u.fns.len() || (twin as usize) >= u.fns.len() {
        return;
    }
    let mut m = TWIN_USERS.lock().unwrap_or_else(|e| e.into_inner());
    crate::zone_alloc::kept_with(|| {
        let v = m.entry((u as *const Unit as usize, twin)).or_default();
        if !v.contains(&caller) {
            v.push(caller);
        }
    });
}

/// SPEC-V: brings twin callers below O3 to the base slots (twin_callers; the O3 ones are the
/// caller's to retier): an O3 build lowers them again; unverified ones have their owners' verdicts
/// checked first (Gandalf RANK_HOT: it runs them even while compiles go on) and wait for them.
pub(super) unsafe fn relower_twin_callers(up: *mut Unit, tc: &TwinCallers) {
    let key = up as usize;
    if !tc.o3.is_empty() || !tc.below.is_empty() {
        let mut m = TWIN_USERS.lock().unwrap_or_else(|e| e.into_inner());
        for v in m.iter_mut().filter(|(k, _)| k.0 == key).map(|(_, v)| v) {
            v.retain(|c| !tc.o3.contains(c) && !tc.below.contains(c));
        }
    }
    let u = &*up;
    for &c in &tc.below { queue_now(u, c, Q_MARKED); }
    if !tc.unverified.is_empty() {
        {
            let mut a = TWIN_AWAIT.lock().unwrap_or_else(|e| e.into_inner());
            crate::zone_alloc::kept_with(|| for &c in &tc.unverified { if !a.contains(&(key, c)) { a.push((key, c)); } });
        }
        prioritize_verdicts(up, &tc.unverified);
        if specv_trace() {
            for &c in &tc.unverified {
                let v = match u.verdict_state(c) { Verdict::Clean => "clean".to_string(), Verdict::Failed(e) => format!("failed ({} events)", e.len()), Verdict::Pending => "pending".to_string(), Verdict::Unverifiable(w) => format!("unverifiable: {}", w) };
                eprintln!("specv twin caller #{} {} verdict {}", c, u.fns[c as usize].name(), v);
            }
        }
    }
}

/// SPEC-V: the owners of `ids` go first in the background checker's queue after live edits
/// (`RANK_HOT` runs without waiting for quiet compiles): hot code waits seconds for its verdict,
/// not the whole backlog. A twin's verdict is its base's (the twin is unverified code by kind); a
/// slot whose verdict is not pending asks for nothing. An
/// owner the checker never got (a closure's parent with no code of its own, a slot whose first code
/// took a path that queues nothing: 39 of the city's rank requests) is queued here (owner thread).
pub(super) unsafe fn prioritize_verdicts(up: *mut Unit, ids: &[u32]) {
    let ids: Vec<u32> = {
        let u = &*up;
        if specv_trace() {
            for &t in ids {
                if let FnKey::Plain(b) = *u.fns[t as usize].key() {
                    if (b as usize) < u.fns.len() && !matches!(u.verdict_state(b), Verdict::Pending) {
                        let v = match u.verdict_state(b) { Verdict::Clean => "clean".to_string(), Verdict::Failed(_) => "rejected".to_string(), Verdict::Pending => "pending".to_string(), Verdict::Unverifiable(w) => format!("unverifiable ({w})") };
                        eprintln!("specv @{:.3} twin #{} hot, its base #{} {}: {}", wall_ns() as f64 / 1e9, t, b, u.fns[b as usize].name(), v);
                    }
                }
            }
        }
        let mut v: Vec<u32> = ids.iter().map(|&c| match *u.fns[c as usize].key() { FnKey::Plain(b) | FnKey::Ctfe(b) if (b as usize) < u.fns.len() => b, _ => c })
            .filter(|&c| matches!(u.verdict_state(c), Verdict::Pending)).collect();
        v.sort_unstable();
        v.dedup();
        v
    };
    if specv_trace() {
        let u = &*up;
        for &c in &ids {
            eprintln!("specv @{:.3} #{} asks for its verdict ({:?}): {}", wall_ns() as f64 / 1e9, c, u.verdict_owner(c), u.fns[c as usize].name());
        }
    }
    for &c in &ids {
        (&mut *up).note_first_borrowck(c, Some(crate::borrowck::lazy::RANK_HOT));
    }
    let u = &*up;
    let epoch = u.tcx.collect_epoch.load(Ordering::SeqCst);
    let ranks: Vec<(DefId, Vec<TyId>, u32)> = ids.iter().filter_map(|&c| Some((u.verdict_owner(c)?, Vec::new(), crate::borrowck::lazy::RANK_HOT))).collect();
    if !ranks.is_empty() {
        crate::borrowck::lazy::set_ranks(u.front.checker_id, epoch, &ranks);
    }
}

/// Tier record word 5: the counted code bytes (below the flag bits)
pub(super) const CODE_BYTES: u64 = (1 << 48) - 1;

/// Tier record word 5: the slot's queued rebuild is asked for correctness (its code inlined a callee
/// the borrow checker rejected, or lacks its run-time checks): built at its pick, hot or not.
pub(super) const RETIER_FIX: u64 = 1 << 58;

/// A slot whose O3 build gave way at its take (compile_tier1: a front it needs was not made in the
/// take's rounds, e.g. right after a patch) is queued again, once per change (bail_stamp): a take
/// that gives way again with nothing changed since the last one waits for the next change
/// (rearm_bailed), or a cause that lasts would make a loop. `why`: what the take gave way on (the
/// bail, the slot whose front it needed, why that front was not made: AF_*). Atomics and a short
/// lock (the take's thread holds no unit lock here).
pub(super) unsafe fn count_again_after_bail(up: *mut Unit, id: u32, why: (&'static str, Option<u32>, u8)) {
    let u = &*up;
    // (a correctness rebuild of code at O3 is queued without a tier state of its own)
    if u.tier1.is_none() || id as usize >= u.fns.len()
        || (*tier_rec(&u.slots, id).add(3)).load(Ordering::Acquire) != T_QUEUED && !u.fix_pending(id) {
        return;
    }
    let stamp = bail_stamp(up);
    let (wait, say) = {
        let mut b = BAILED.lock().unwrap_or_else(|e| e.into_inner());
        crate::zone_alloc::kept_with(|| {
            let e = b.get_or_insert_with(HashMap::new).entry((up as usize, id)).or_insert(([u64::MAX; 3], false, false));
            if e.0 != stamp {
                e.0 = stamp;
                return (false, false);
            }
            if !e.1 {
                e.1 = true;
                BAILED_WAITING.fetch_add(1, Ordering::Relaxed);
            }
            (true, !std::mem::replace(&mut e.2, true))
        })
    };
    if !wait {
        tier_push(id, Q_RETIER);
        return;
    }
    crate::inspect::tierlog::note(id, crate::inspect::tierlog::ev::O3_REFUSED, crate::inspect::tierlog::REFUSE_UNCHANGED, 0, 0);
    if say || tier1_trace() {
        let (what, slot, af) = why;
        let name = owner::publish(|| {
            let u = &*up;
            let name = |s: u32| format!("#{} {}", s, short_name(&u.fns[s as usize].name()));
            (name(id), slot.filter(|&s| (s as usize) < u.fns.len()).map(name))
        });
        let on = match name.1 {
            Some(s) => format!("{what} of {s}{}", if af == AF_OK { String::new() } else { format!(": its front is not made off the owner ({})", PREFRONT_FAIL_NAMES[af as usize]) }),
            None => what.to_string(),
        };
        eprintln!("relax: the O3 take of {} gave way on {} again, with nothing changed since its last one: it waits for a build on the owner or an edit before its next take -- Relax bug, report it", name.0, on);
    }
}

/// What an O3 take that gave way waits for: an edit (a patch, a new collection of the program's
/// declarations) or a build on the owner, which makes the fronts and initializers a take may not
/// and ends the waits it gives way on. Atomics: the tick reads it without the owner. (A verdict
/// is no change here: the checker records them in the background for minutes, and a take that
/// waits for one is not given way but refused, Unit::o3_allowed.)
pub(super) unsafe fn bail_stamp(up: *const Unit) -> [u64; 3] {
    [PATCH_EPOCH.load(Ordering::SeqCst), (*up).tcx.collect_epoch.load(Ordering::SeqCst), COMPILED_FNS.load(Ordering::Relaxed)]
}

/// The slots of unit `up` that wait after their O3 take gave way twice (count_again_after_bail)
/// are queued again once something changed since: one more take each per change. The tick (run_tick).
pub(crate) fn rearm_bailed(up: *mut Unit) {
    if up.is_null() || BAILED_WAITING.load(Ordering::Relaxed) == 0 {
        return;
    }
    let stamp = unsafe { bail_stamp(up) };
    let go: Vec<u32> = {
        let mut b = BAILED.lock().unwrap_or_else(|e| e.into_inner());
        let Some(m) = b.as_mut() else { return };
        let mut go = Vec::new();
        for (&(k, id), e) in m.iter_mut() {
            if k == up as usize && e.1 && e.0 != stamp {
                e.0 = stamp;
                e.1 = false;
                go.push(id);
            }
        }
        BAILED_WAITING.fetch_sub(go.len() as u64, Ordering::Relaxed);
        go
    };
    for id in go {
        tier_push(id, Q_RETIER);
    }
}

/// Slot `id` of `up` got O3 code: its takes that gave way are history.
pub(super) fn bail_done(up: *mut Unit, id: u32) {
    let mut b = BAILED.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, waiting, _)) = b.as_mut().and_then(|m| m.remove(&(up as usize, id))) {
        if waiting {
            BAILED_WAITING.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

