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
        if origin == origin::INSPECT || origin == origin::O3_BASELINE && v.rank != TierRank::O3Baseline
            || v.counting_eligible && (v.capped || v.profile_present || v.mode == LoweringMode::Ctfe) { return None; }
        let tier = match v.rank {
            TierRank::InternalBase => tier::BASELINE,
            TierRank::O1 => tier::O1,
            TierRank::O2 => tier::O2,
            TierRank::O3Baseline | TierRank::O3Pgo => tier::O3,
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
    pub(crate) fn pool_candidate(&self, id: u32, kind: CodeKind, provisional: bool, capped: bool,
        profile_gen: u64) -> Option<PoolVerdict> {
        self.pool_candidate_with_unverified(id, kind, self.fns[id as usize].is_unverified(Ordering::Acquire),
            provisional || self.fns[id as usize].meta().rir.as_ref().is_some_and(|r| !r.pending.is_empty()), capped, profile_gen)
    }

    /// The certificate a build of slot `id` has earned: `built_unverified` is whether that build
    /// was lowered before its owner's verdict, which the slot's flag no longer tells once the
    /// verdict is in.
    pub(crate) fn pool_candidate_with_unverified(&self, id: u32, kind: CodeKind, built_unverified: bool,
        provisional: bool, capped: bool, profile_gen: u64) -> Option<PoolVerdict> {
        let f = &self.fns[id as usize];
        let (mode, owner) = match *f.key() {
            FnKey::Plain(b) => (LoweringMode::Plain, b),
            FnKey::Ctfe(_) => (LoweringMode::Ctfe, id),
            FnKey::Sandbox(_) => (LoweringMode::Sandbox, id),
            _ => (LoweringMode::Normal, id),
        };
        kind.pool_tier(mode, self.verdict_clean(owner) && !built_unverified, provisional,
            counted_key(self, f.key()), capped, profile_gen)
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
        #[cfg(target_arch = "aarch64")]
        self.sync_head(target);
        seq.store(expected.sequence + 2, Ordering::Release);
        Ok(())
    }

    /// A receiver thunk's head for the target just stored, while the claim is held: a direct `b`
    /// to sealed code (`os::mem::sealed_code`: published where no core could have fetched it
    /// before), in reach; else the table-word path (a lazy or count stub, a single install, code
    /// out of reach). A core may run either head while it changes (both are `b`), and either
    /// reaches a live target. A thunk without a head (an entry wrapper, `immutable_thunk`) stays
    /// as it is.
    #[cfg(target_arch = "aarch64")]
    fn sync_head(&self, target: u64) {
        if os::mem::no_codegen() {
            return;
        }
        let at = self.slots.thunk(self.id);
        // SAFETY: a published thunk is readable code for the Unit's lifetime.
        let head = unsafe { std::ptr::read_volatile(at as *const u32) };
        if !x64::is_thunk_head(head) {
            return;
        }
        let want = if os::mem::sealed_code(target) { x64::thunk_head(at, target) } else { x64::THUNK_HEAD_TABLE };
        if head != want {
            // SAFETY: one aligned word of a thunk in the Unit's code memory.
            unsafe { os::mem::patch_code_u32(at, want) };
        }
    }

    /// Owner-only redirect. An off-owner counter can win between sampling
    /// and committing. The owner still owns the slot's semantic version.
    pub(crate) fn store(&self, v: u64, o: Ordering) {
        if self.slots.table_stride() == POOL_STRIDE {
            loop {
                let current = self.version();
                assert!(current.sequence != 0 && current.sequence < u64::MAX - 1 && v != 0, "invalid pool redirect");
                // SAFETY: owner redirects reuse resident targets, including the
                // lazy stub, a synced count stub or another slot's entry.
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
    pub(crate) fn compare_exchange(&self, cur: u64, new: u64, ok: Ordering, err: Ordering) -> Result<u64, u64> {
        if self.slots.table_stride() == POOL_STRIDE {
            let expected = DispatchVersion { sequence: self.sequence().load(Ordering::Acquire), target: cur };
            // SAFETY: counter transitions only exchange the already published
            // stub and the body that was synchronized before arming it.
            if expected.sequence != 0 && unsafe { self.commit_install(expected, new, &[], &relax_pool_wire::NeverCancel, || {}) }.is_ok() {
                return Ok(cur);
            }
            return Err(self.load(err));
        }
        let r = self.word().compare_exchange(cur, new, ok, err);
        if r.is_ok() {
            sync_thunk(self.slots, self.id);
        }
        r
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

impl Drop for TierActive {
    fn drop(&mut self) {
        let mut active = TIER_ACTIVE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(i) = active.iter().position(|id| *id == self.0) { active.swap_remove(i); }
        drop(active);
        TIER1_FINISHED.fetch_add(1, Ordering::Relaxed);
    }
}

/// A slot's TIER_INBOX link word: the low half of its tier record's word 6 (both targets are
/// little-endian; the record is 8-byte aligned).
pub(super) unsafe fn tier_link<'a>(rec: *const AtomicU64) -> &'a std::sync::atomic::AtomicU32 {
    &*(rec.add(6) as *const std::sync::atomic::AtomicU32)
}

/// A slot's queue reason (Q_*) while it is on TIER_INBOX: the high half of word 6.
pub(super) unsafe fn tier_why<'a>(rec: *const AtomicU64) -> &'a std::sync::atomic::AtomicU32 {
    &*((rec.add(6) as *const std::sync::atomic::AtomicU32).add(1))
}

/// Bit 31 of `tier_why(rec)` (`rec[6]` high 32 bits): `1` while slot `id` owns its intrusive
/// `TIER_INBOX` link (`tier_link(rec)`, `rec[6]` low 32 bits) until `drain_tier_inbox` has read
/// `tier_link(rec)` in `IdStack::walk` and released bit 31. Prevents duplicate `IdStack::push`
/// cycles even if a live patch or recount resets `T_QUEUED` before a drain runs.
pub(super) const INBOX_QUEUED: u32 = 1 << 31;
pub(super) const INBOX_WHY_MASK: u32 = 0xff;

pub(super) unsafe fn tier_inbox_push(rec: *const AtomicU64, id: u32, why: u8, rate: u64) {
    (*rec.add(7)).store(rate, Ordering::Relaxed);
    let why_word = tier_why(rec);
    let mut cur = why_word.load(Ordering::Acquire);
    let claimed = loop {
        let next = INBOX_QUEUED | (why as u32);
        match why_word.compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => break (cur & INBOX_QUEUED) == 0,
            Err(actual) => cur = actual,
        }
    };
    if claimed {
        TIER_INBOX.push(id, tier_link(rec));
    }
    tier_wake();
}

pub(super) fn drain_tier_inbox() {
    if TIER_INBOX.is_empty() {
        return;
    }
    let token = TIER_INBOX.take_all();
    let up = TIER_UNIT.load(Ordering::Acquire);
    if up.is_null() {
        return;
    }
    let slots = unsafe { &(&*up).slots };
    let mut items = Vec::new();
    crate::lockfree::IdStack::walk(
        token,
        |id| unsafe { tier_link(tier_rec(slots, id)).load(Ordering::Relaxed) },
        |id| unsafe {
            let rec = tier_rec(slots, id);
            // `IdStack::walk` already loaded `tier_link(rec)` before invoking this callback.
            // Releasing `INBOX_QUEUED` via `swap(0, AcqRel)` guarantees any later producer's
            // `0 -> 1` CAS happens-after our load of `tier_link(rec)`.
            let rate = (*rec.add(7)).load(Ordering::Relaxed);
            let why = (tier_why(rec).swap(0, Ordering::AcqRel) & INBOX_WHY_MASK) as u8;
            items.push((id, why, rate));
        },
    );
    let now = wall_ns();
    let fns = unsafe { &(&*up).fns };
    let mut verdicts = Vec::new();
    for &(id, why, rate) in items.iter().rev() {
        churn_queued(id);
        tier_push_locked(id, why, rate, now);
        // (a slot's key never changes, its flag is an atomic: read off the owner)
        if (id as usize) < fns.len() && (fns[id as usize].is_unverified(Ordering::Relaxed) || matches!(*fns[id as usize].key(), FnKey::Plain(_))) {
            verdicts.push(id);
        }
    }
    if !verdicts.is_empty() {
        let mut h = HOT_VERDICTS.lock().unwrap_or_else(|e| e.into_inner());
        crate::zone_alloc::kept_with(|| h.extend(verdicts));
    }
}

/// SPEC-V: the slots queued hot since the last pick whose code is unverified, and twins (for their
/// base's verdict), get their checks first in the background checker's queue as they turn hot, not
/// when their O3 builds start. A large app, cold, queued 13.6k jobs after its first present:
/// WidgetRef::handle_event's twin waited 23 s for its build, nothing asked for its base's verdict
/// (a twin has no owner of its own), and the first verdict request came 10 s after the first
/// frame; the hot UI fns ran twin code for the whole run. A pool worker after its inbox drain: one
/// owner publish per batch, nothing on the program's threads.
pub(crate) fn prioritize_hot_verdicts() {
    let ids = std::mem::take(&mut *HOT_VERDICTS.lock().unwrap_or_else(|e| e.into_inner()));
    if ids.is_empty() {
        return;
    }
    let up = TIER_UNIT.load(Ordering::Acquire);
    if up.is_null() || TIER_STOP.load(Ordering::SeqCst) {
        return;
    }
    let _job = compile_job();
    owner::publish(|| unsafe { prioritize_verdicts(up, &ids) });
}

/// Slot `id`, queued for O3 by its calls or loops at cost rate `rate`, stays queued: a worker took
/// it for its build, or the run ends with it queued and not gone cold (record_queued_at_exit). Its
/// queued verdict goes into the cache: a later launch that links its code counts it rather than
/// making it final (stored_tier_verdict), unless a verdict after this one parked it or its O3 code
/// was stored.
/// Unit lock held.
pub(super) unsafe fn record_queued(up: *mut Unit, id: u32, rate: u64) {
    let u = &mut *up;
    if u.immutable_dispatch() { return; }
    if let Some(mut c) = u.cache.take() {
        c.record_tier_queued(u, id, rate);
        u.cache = Some(c);
    }
}

/// The run ends (owner, unit lock): the entries still queued for their calls or loops store their
/// queued verdicts, but not those whose code went cold waiting (o3_pick_cold's rule: their record
/// under the threshold): a backlog the workers never reached is mostly startup bursts, which the
/// next launch's counted builds parked.
pub(crate) fn record_queued_at_exit(u: &mut Unit) {
    if u.immutable_dispatch() { return; }
    let Some(threshold) = u.tier1.as_ref().map(|t| t.threshold) else { return };
    if u.cache.is_none() {
        return;
    }
    let cold_leaves = ahead_policy().o3_cold_leaves;
    let now = tier_clock();
    let keep: Vec<(u32, u64)> = queue::tiers().iter()
        .filter(|e| matches!(e.1, Q_CALLS | Q_LOOP) && (e.0 as usize) < u.fns.len()
            && !(cold_leaves && unsafe { tier_cost_now(tier_rec(&u.slots, e.0), threshold, now).0 < threshold }))
        .map(|e| (e.0, e.3)).collect();
    let up: *mut Unit = u;
    for (id, rate) in keep {
        unsafe { record_queued(up, id, rate) };
    }
}

/// A tier push happened: one parked pool worker looks.
#[inline]
pub(super) fn tier_wake() {
    TIER_GEN.fetch_add(1, Ordering::SeqCst);
    queue::wake();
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
    crate::postframe::wake_image_window();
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

pub(super) const Q_CALLS: u8 = 0;

pub(super) const Q_LOOP: u8 = 1;

pub(super) const Q_RETIER: u8 = 2;

pub(super) const Q_MARKED: u8 = 3;

/// PGO: a counted build's window is over (pgo_poll)
pub(super) const Q_PROFILED: u8 = 4;

pub(super) const Q_WHY: [&str; 5] = ["calls", "loop", "retier", "marked", "profiled"];

/// Queued by how the slot runs (rt_hot: its calls, its loops): its O2 build (o2_hot), then its
/// counted build
pub(super) fn queued_hot(why: u8) -> bool {
    matches!(why, Q_CALLS | Q_LOOP)
}

/// SPEC-V: a promotion that waits for a body's clean verdict.
#[derive(Clone, Copy)]
pub(super) enum Await {
    /// an O3 build, queued for `why` at `rate`
    Tier(u8, u64),
    /// an O2 build of baseline code
    O2,
}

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
    // (a verdict is wanted from now on: an idle worker looks again)
    w0_wake();
    let mut st = SWEEP_STATE.lock().unwrap_or_else(|e| e.into_inner());
    crate::zone_alloc::kept_with(|| st.flagged.push((u as *const Unit as usize, id)));
}

pub(super) fn await_verdict(id: u32, w: Await) {
    SWEPT.store(u64::MAX, Ordering::Relaxed);
    w0_wake();
    let mut a = AWAIT_VERDICT.lock().unwrap_or_else(|e| e.into_inner());
    if !a.iter().any(|x| x.0 == id && matches!((x.1, w), (Await::Tier(..), Await::Tier(..)) | (Await::O2, Await::O2))) {
        crate::zone_alloc::kept_with(|| a.push((id, w)));
    }
}

/// SPEC-V repro hook (SPECV_HOLD): whether verdicts are held now.
pub(crate) fn specv_held() -> bool {
    let mut s = SPECV_HOLD.load(Ordering::Relaxed);
    if s == u8::MAX {
        s = if specv_hold_ms().is_some() { 2 } else { 0 };
        let _ = SPECV_HOLD.compare_exchange(u8::MAX, s, Ordering::Relaxed, Ordering::Relaxed);
        s = SPECV_HOLD.load(Ordering::Relaxed);
    }
    match s {
        0 => false,
        1 => true,
        _ => {
            let at = FIRST_PRESENT_NS.load(Ordering::Acquire);
            if at == 0 || wall_ns() < at + specv_hold_ms().unwrap_or(0) * 1_000_000 {
                return true;
            }
            specv_release();
            false
        }
    }
}

pub(super) const PEND_WHY_NAMES: [&str; 6] = ["verdict pending", "no RIR", "baseline body", "provisional body", "complete body", "building"];

/// The state of slot `m`, a pending slot of a completion build that came out provisional again
/// (an index into PEND_WHY).
pub(super) fn pend_why(u: &Unit, m: u32) -> usize {
    let f = &u.fns[m as usize];
    if f.is_unverified(Ordering::Relaxed) && verdict_awaited(u, m) {
        return 0;
    }
    if f.is_building() {
        return 5;
    }
    match inline_body(f) {
        None => 1,
        Some(r) if r.baseline => 2,
        Some(r) if !r.pending.is_empty() => 3,
        Some(_) => 4,
    }
}

pub(crate) fn provisional_summary() -> String {
    let n = |i: usize| PROVISIONAL_COUNT[i].load(Ordering::Relaxed);
    let why = PEND_WHY_NAMES.iter().enumerate().map(|(i, w)| format!("{w} {}", PEND_WHY[i].load(Ordering::Relaxed))).collect::<Vec<_>>().join(", ");
    let linked = LINKED_PROVISIONAL.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map_or(0, |m| m.len());
    let b = |i: usize| LINKED_PROVISIONAL_BUILDS[i].load(Ordering::Relaxed);
    format!("{} stored, {} completions queued, {} replaced by complete bodies, {} completions discarded as provisional again (their pending slots: {why}), {} waiting at exit; {} preparations left out fronts a take could not make, {} had fact answers from a body not complete; {} linked from provisional entries, builds started for them: verified O1 {} over baseline code and {} over O1 or O2 code, {} O2 over O2 code, {} O2 tier-ups", n(0), n(1), n(2), n(5), PROVISIONAL.lock().unwrap_or_else(|e| e.into_inner()).len(), n(3), n(4), linked, b(0), b(1), b(2), b(3))
}

/// Slot `m`, a pending slot of a provisional body, is final now: its verdict is in and the body
/// callers take in (if it has one yet) is complete. A baseline body counts as final: the
/// completion build builds the normal one. A verdict that is in and not clean is final too: the
/// slot is never inlined into verified code.
pub(super) fn pending_final(u: &Unit, m: u32) -> bool {
    let f = &u.fns[m as usize];
    if f.is_unverified(Ordering::Relaxed) {
        return !verdict_awaited(u, m);
    }
    inline_body(f).is_none_or(|r| r.baseline || r.pending.is_empty())
}

/// Slot `s`'s provisional body (pending slots `pending`) can be completed now: the slot is
/// verified (an unverified one is rebuilt at its verdict: the specv sweep) and its pending slots
/// are all final.
pub(super) fn completion_ready(u: &Unit, s: u32, pending: &[u32]) -> bool {
    !u.fns[s as usize].is_unverified(Ordering::Relaxed) && pending.iter().all(|&m| pending_final(u, m))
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
    if !(&*up).fns[root as usize].meta().rir.as_ref()?.pending.is_empty() {
        let mut stack = vec![(root, false)];
        let mut expanded = crate::fxhash::HashSet::default();
        while let Some((id, rebuild)) = stack.pop() {
            if !ready(&*up, id) || !(&*up).refresh_verified(id) { return None; }
            let f = &(&*up).fns[id as usize];
            let Some(r) = inline_body(f).filter(|r| !r.pending.is_empty()) else { continue };
            if !rebuild {
                // A shared dependency is complete by its next visit. An
                // unfinished second visit closes a cycle, so fail closed.
                if !expanded.insert(id) { return None; }
                stack.push((id, true));
                stack.extend(r.pending.iter().rev().map(|&c| (c, false)));
                continue;
            }
            if id != root && !export_full() && f.meta().rir.as_ref().is_some_and(|r| r.full) {
                // Keep the full O2 input alongside its new normal body.
                (&mut *up).fns[id as usize].meta_mut().normal_rir = None;
                build_rir_mode(up, id, RirMode::Normal).ok()?;
            } else {
                rebuild_rir_for_inspect(up, id).ok()?;
            }
            let fresh = inline_body(&(&*up).fns[id as usize])?;
            if upgradable(fresh) || !fresh.pending.is_empty() { return None; }
        }
    }
    let input = (&*up).fns[root as usize].meta().rir.clone()?;
    if !ready(&*up, root) || upgradable(&input) || !input.pending.is_empty() { return None; }
    let code = compile_fn_with_features(up, root).ok()?;
    let f = &(&*up).fns[root as usize];
    (ready(&*up, root) && !f.is_unverified(Ordering::Acquire)
        && std::sync::Arc::ptr_eq(&input, f.meta().rir.as_ref()?)).then_some(code)
}

/// Slot `id`'s completion build: a verified O1 rebuild (o1v_enqueue: once per slot), noted in
/// COMPLETING.
pub(super) unsafe fn completion_enqueue(up: *mut Unit, id: u32) {
    crate::zone_alloc::kept_with(|| COMPLETING.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(Default::default).insert((up as usize, id)));
    if o1v_enqueue(up, id, false) {
        PROVISIONAL_COUNT[1].fetch_add(1, Ordering::Relaxed);
    } else if let Some(s) = COMPLETING.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        s.remove(&(up as usize, id));
    }
}

/// The completion of provisional bodies (PROVISIONAL) whose pending slots are all final now:
/// each gets one verified O1 rebuild in the background (completion_enqueue: once per slot, after
/// the first present), whose body and cache entry replace the provisional ones; bottom-up, as a
/// completion makes its callers' pending slot final. A completion that comes out provisional
/// again is discarded (o2_finish): the body and its entry stay provisional, and a later session
/// completes them only if it builds the slot again for another reason. Under the unit lock.
pub(super) unsafe fn complete_provisional(up: *mut Unit) {
    let u = &*up;
    let mut ready = Vec::new();
    {
        let mut g = PROVISIONAL.lock().unwrap_or_else(|e| e.into_inner());
        g.retain(|(k, s, pending)| {
            if *k != up as usize {
                return true;
            }
            // completed meanwhile (a complete body replaced it)
            if inline_body(&u.fns[*s as usize]).is_some_and(|r| r.pending.is_empty()) {
                return false;
            }
            if completion_ready(u, *s, pending) {
                ready.push(*s);
                return false;
            }
            true
        });
    }
    for s in ready {
        completion_enqueue(up, s);
    }
}

/// Slot `id` just linked an entry (cache.rs link_entry): provisional code is noted
/// (LINKED_PROVISIONAL), nothing more. Owner thread.
pub(super) unsafe fn linked_provisional(up: *mut Unit, id: u32) {
    if let Some(level) = (&mut *up).cache.as_mut().and_then(|c| c.last_provisional.take()) {
        note_linked_provisional(up, id, level);
    }
}

/// Provisional code of level `level` (baseline 0, O1 1, O2 2) installed from the cache or the
/// startup image.
pub(super) fn note_linked_provisional(up: *mut Unit, id: u32, level: u8) {
    crate::zone_alloc::kept_with(|| LINKED_PROVISIONAL.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(Default::default).insert((up as usize, id), level));
}

pub(super) fn note_linked_provisional_batch(up: *mut Unit, items: &[(u32, u8)]) {
    if items.is_empty() { return; }
    crate::zone_alloc::kept_with(|| {
        let mut linked = LINKED_PROVISIONAL.lock().unwrap_or_else(|e| e.into_inner());
        let linked = linked.get_or_insert_with(Default::default);
        linked.reserve(items.len());
        linked.extend(items.iter().map(|&(id, level)| ((up as usize, id), level)));
    });
}

/// o2_build_install: a build starting for slot `id` (`o1`: a verified O1 rebuild), counted when
/// the slot's code was linked from a provisional entry (LINKED_PROVISIONAL_BUILDS).
pub(super) fn count_linked_provisional_build(up: *mut Unit, id: u32, o1: bool) {
    let Some(level) = LINKED_PROVISIONAL.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|m| m.get(&(up as usize, id)).copied()) else { return };
    let i = if o1 {
        if COMPLETING.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|s| s.contains(&(up as usize, id))) {
            return;
        }
        usize::from(level >= 1)
    } else if level >= 2 {
        2
    } else {
        3
    };
    LINKED_PROVISIONAL_BUILDS[i].fetch_add(1, Ordering::Relaxed);
}

/// After store_rir's own work, on each of its paths: a provisional body stored (`.2`) whose
/// pending slots are all final already gets its completion build (a verdict that came in while
/// it was built); a provisional body replaced by a complete one (`.3`) may complete those that
/// took it in (complete_provisional).
pub(super) struct CompleteAfter(pub(super) *mut Unit, pub(super) u32, pub(super) bool, pub(super) bool);

impl Drop for CompleteAfter {
    fn drop(&mut self) {
        let (up, id, provisional, completed) = (self.0, self.1, self.2, self.3);
        unsafe {
            if completed {
                complete_provisional(up);
            } else if provisional && inline_body(&(&*up).fns[id as usize]).is_some_and(|r| !r.pending.is_empty() && completion_ready(&*up, id, &r.pending)) {
                completion_enqueue(up, id);
            }
        }
    }
}

/// SPEC-V repro hook: the held verdicts are released (once per hold).
pub(crate) fn specv_release() {
    let s = SPECV_HOLD.load(Ordering::Relaxed);
    if (s == 1 || s == 2) && SPECV_HOLD.compare_exchange(s, 0, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
        let held = std::mem::take(&mut *O1V_HELD.lock().unwrap_or_else(|e| e.into_inner()));
        if !held.is_empty() {
            for (unit, id) in held { queue::o2(unit, id, queue::O2Kind::Verified, wall_ns()); }
        }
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
                        eprintln!("specv @{:.3} verified #{} {} (o3={} plain_calls={})", wall_ns() as f64 / 1e9, id, short_name(&f.name()), f.is_o3(Ordering::Relaxed), f.meta().rir.as_ref().map_or(false, |r| r.plain_calls));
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
        // the rest of the compiled slots verified after their build: a verified O1 rebuild becomes
        // their entry (their code and entry were the unverified lowering; the twin callers among
        // them get their O2 build above)
        for &c in &verified {
            if u.fns[c as usize].is_compiled() && !tc.below.contains(&c) {
                o1v_enqueue(up, c, false);
            }
        }
        // provisional bodies whose pending slots were these
        if !verified.is_empty() {
            complete_provisional(up);
        }
        for &id in &relower { tier_push(id, Q_RETIER, 0); }
        // D3: built for its run-time checks at its pick, hot or not (o3_pick_cold never leaves
        // it), without spending the slot's retiers
        for &id in &relower_fix {
            (*tier_rec(&u.slots, id).add(5)).fetch_or(RETIER_FIX, Ordering::Relaxed);
            tier_push(id, Q_RETIER, 0);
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
            crate::inspect::flightrec::event("specv.sweep", &format!("{} verified late, {} O3 rebuilt, {} twin callers to O2, {} rejected; {} bases run twin code so far: {}", verified.len(), relower.len() + relower_fix.len(), tc.below.len(), failed.len(), SPECV_BORROWS.load(Ordering::Relaxed), first), verified.len() as u64, (relower.len() + relower_fix.len()) as u64);
        }
        let released: Vec<(u32, Await)> = {
            let mut a = AWAIT_VERDICT.lock().unwrap_or_else(|e| e.into_inner());
            // the list outlives the compiler zone (a swap destroys it): the kept part is allocated
            // in the kept heap (assigning a Vec made outside kept_with kept its zone buffer, and
            // the next await_verdict after a swap faulted reading it)
            // an O3 build of unverified code waits only for a live patch's verdict (Unit::o3_allowed)
            let all = std::mem::take(&mut *a);
            let (go, keep): (Vec<_>, Vec<_>) = crate::zone_alloc::kept_with(|| all.into_iter().partition(|(id, w)| match w {
                Await::Tier(..) => u.o3_allowed(*id),
                Await::O2 => !u.fns[*id as usize].is_unverified(Ordering::Relaxed),
            }));
            *a = keep;
            go
        };
        for (id, w) in released {
            match w {
                Await::Tier(why, rate) => tier_push(id, why, rate),
                Await::O2 => {
                    O2_SEEN.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(Default::default).remove(&(up as usize, id));
                    o2_base(up, id);
                }
            }
        }
    });
}

/// slots one publish of sweep_verdicts looks at
pub(super) const SWEEP_CHUNK: usize = 4096;

/// Queue the borrowed base for its own O2 build.
pub(super) unsafe fn borrow_build_enqueue(up: *mut Unit, id: u32) {
    if !queue::takes_jobs() { return; }
    // (an O2 build: marked hot, as o2_base marks the slots it queues)
    (&*up).fns[id as usize].set_hot_hint(true, Ordering::Relaxed);
    O2_SEEN.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(Default::default).insert((up as usize, id));
    crate::zone_alloc::kept_with(|| queue::o2(up as usize, id, queue::O2Kind::Borrow, wall_ns()));
}

/// SPEC-V: at most this many callees are built ahead of one replacement's install (prebuild_callees)
pub(super) const PREBUILD_MAX: usize = 256;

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

/// SPEC-V: twin `t` got code and its base has none: the base gets its own (verified) build in the
/// background, so it has a code entry. A twin whose base never ran is called by linked code
/// (startup image, cache entries lowered before the caller's verdict) that no relowering here
/// reaches; with the base's entry the next launch's image and links send those calls to the base
/// (build_image, twin_link_target) instead of running the twin. `hot`: the twin proved the body
/// hot (its O3 build, or stored O3 code): the base is built at O3 too, after its O2 build gives it
/// code, so the next launch links O3 code for it instead of building it. True: asked for now.
/// Owner thread.
pub(super) unsafe fn twin_base_build(up: *mut Unit, t: u32, hot: bool) -> bool {
    let u = &*up;
    if !queue::takes_jobs() || u.cache.is_none() { return false; }
    let FnKey::Plain(b) = *u.fns[t as usize].key() else { return false };
    if (b as usize) >= u.fns.len() || relax_backend::stats::opt_off(&u.prog.session.options, "-twinlink") {
        return false;
    }
    let f = &u.fns[b as usize];
    let already_fast = f.is_compiled() && (!hot || f.is_o3(Ordering::Relaxed) || f.is_o3_baseline(Ordering::Acquire) || f.is_cached_o2(Ordering::Relaxed));
    if already_fast || f.meta().build_err.is_some() || !matches!(*f.key(), FnKey::Inst(..) | FnKey::Closure(..)) || matches!(u.verdict_state(b), Verdict::Failed(_)) {
        return false;
    }
    let queued = o2_twin_base(up, b);
    if hot && !f.is_o3(Ordering::Relaxed) {
        if !queued && f.is_compiled() && f.meta().rir_from == RIR_TIER_UP {
            take_twin_o3_base(up, b);
            take_twin_heat(u, b, t);
            return queue_now(u, b, Q_MARKED, 0);
        }
        let key = (up as usize, b);
        crate::zone_alloc::kept_with(|| {
            let mut bases = TWIN_O3_BASES.lock().unwrap_or_else(|e| e.into_inner());
            if !bases.contains(&key) { bases.push(key); }
        });
    }
    if !queued { return false; }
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
        for (i, (tier, gen)) in [(tier::BASELINE, 0), (tier::O1, 0), (tier::O2, 0), (tier::O3, 0), (tier::O3, 7)].into_iter().enumerate() {
            let next = v(tier, gen).unwrap();
            assert_eq!(next.rank as usize, i);
            assert_eq!(next.counting_eligible, i < 4);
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
    fn immutable_thunk_tiers_rearm_alias_and_rollback() {
        isolated_test!(immutable_thunk_tiers_rearm_alias_and_rollback);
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
            let stub = slot_word(&u, 0);
            let bytes = image(stub, x64::COUNT_STUB_SIZE);
            check(&u, 3, 7);
            let rec = tier_rec(&u.slots, 0);
            assert!(settle_final(&u, 0));
            check(&u, 4, 7);
            {
                let _kind = code_as(CodeKind::new(tier::COUNTED, origin::FRESH));
                u.install(0, &body, &[], vec![], 0).unwrap();
                assert_eq!(u.pool_verdict(0), None);
                assert_eq!(u.pool_incumbent(0).unwrap().rank, TierRank::O1);
            }
            check(&u, 5, 7);
            {
                let _kind = code_as(CodeKind::new(tier::O2, origin::FRESH));
                u.install(0, &better, &[], vec![], 0).unwrap();
            }
            check(&u, 6, 9);
            assert_eq!((*rec.add(3)).swap(T_REARMING, Ordering::SeqCst), T_FINAL);
            FINAL_SLOTS.fetch_sub(1, Ordering::Relaxed);
            let base = u.install_pool_o3(0, &body, &[], &[], &[], &digest, 0, true).unwrap();
            (*rec.add(3)).store(T_COUNTING, Ordering::SeqCst);
            assert!(!settle_final(&u, 0));
            assert_ne!(stub, slot_word(&u, 0));
            assert_eq!((*rec.add(1)).load(Ordering::Acquire), base);
            assert_eq!(image(stub, x64::COUNT_STUB_SIZE), bytes);
            check(&u, 7, 7);
            {
                let _kind = code_as(CodeKind::new(tier::O2, origin::FRESH));
                assert!(u.install(0, &better, &[], vec![], 0).is_err());
            }
            check(&u, 7, 7);
            let pgo = u.install_pool_o3(0, &better, &[], &[], &[], &digest, 1, false).unwrap();
            check(&u, 8, 9);
            assert_eq!(u.pool_verdict(0).unwrap().rank, TierRank::O3Pgo);
            assert_eq!((*rec.add(2)).load(Ordering::Acquire), 0);
            assert_eq!((*rec.add(1)).load(Ordering::Acquire), pgo);
            assert!(u.install_pool_o3(0, &body, &[], &[], &[], &digest, 1, false).is_err());
            let gen = u.begin_patch();
            let patched = u.install(0, &body, &[], vec![], gen).unwrap();
            check(&u, 9, 7);
            assert!(u.install(0, &body, &[], vec![], gen).is_err());
            let promoted = {
                let _kind = code_as(CodeKind::new(tier::O2, origin::FRESH));
                u.install(0, &body, &[], vec![], 0).unwrap()
            };
            check(&u, 10, 7);
            assert_eq!(u.rollback_gen(gen), vec![0]);
            assert!(crate::stale::lookup(patched).is_some());
            assert!(crate::stale::lookup(promoted).is_some());
            assert_eq!(slot_word(&u, 0), pgo);
            assert!(u.fns[0].is_o3(Ordering::Acquire));
            check(&u, 11, 9);
            u.attach_alias(1, 0);
            assert_eq!(run(u.slots.thunk(1)), 9);
            assert_eq!(u.pool_verdict(1), None);
            u.detach_alias(1);
            assert_eq!(SlotWord::of(&u.slots, 1).version().sequence, 6);
            check(&u, 11, 9);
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
            let cap = u.pool_candidate(0, CodeKind::new(tier::O1, origin::FRESH), false, true, 0).unwrap();
            let version = u.fns[0].version;
            let at = u.install_pool_body(0, version, &code, &[], &[], &[], &digest, cap, false, &NeverCancel).unwrap();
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

    /// A receiver thunk's head follows its slot's target under the claim (`SlotWord::sync_head`):
    /// a direct `b` to sealed code, the table-word path to anything else. Eight threads call
    /// through the thunk all the while, four with a JIT thread block and four without one (a
    /// native audio thread before its first entry), and every call reaches a live target, also
    /// after a sealed target they ran is retired by a trap fill.
    #[cfg(target_arch = "aarch64")]
    #[test]
    fn receiver_thunk_heads_follow_their_target_under_eight_callers() {
        isolated_test!(receiver_thunk_heads_follow_their_target_under_eight_callers);
        use std::sync::atomic::AtomicBool;
        rt_fn! { leaf fn eleven() -> u64 { 11 } }
        rt_fn! { leaf fn thirteen() -> u64 { 13 } }
        const ROUNDS: usize = 300;
        let u = pool_unit("pool_heads");
        let page = os::mem::page_size();
        // Each target on a page of its own (a trap fill takes whole pages): sealed in the band
        // where there is one, or a single install.
        let place = |f: u64, sealed: bool| owner::call(owner::Class::Program, || {
            let code = x64::jump_to(f);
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
            let piece = [PoolCode { kind: PoolCodeKind::Jump, code: &code, relocs: &[], binds: &[], align: 16, group: None }];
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
        let head = || unsafe { std::ptr::read_volatile(thunk as *const u32) };
        assert!(x64::is_thunk_head(head()), "a pool slot's thunk has a head: {:#x}", head());
        let commit = |to: (u64, usize)| {
            // SAFETY: every target is published, resident code for the test's lifetime.
            unsafe { slot.commit_install(slot.version(), to.0, &[], &NeverCancel, || {}) }.unwrap();
            let want = if sealed && to != c { x64::thunk_head(thunk, to.0) } else { x64::THUNK_HEAD_TABLE };
            assert_eq!(head(), want, "the head for {:#x}", to.0);
        };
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
                    while !stop.load(Ordering::Relaxed) {
                        let now = generation.load(Ordering::Acquire);
                        if now != synced {
                            // SAFETY: an isb: what this thread fetches next was written before `now`.
                            unsafe { core::arch::asm!("isb", options(nostack, preserves_flags)) };
                            synced = now;
                        }
                        if !matches!(run(thunk), 7 | 9 | 11 | 13) {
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
        assert!(image(d.0, d.1).chunks_exact(4).all(|w| w == crate::invalid::TRAP));
        assert_eq!(run(thunk), 7);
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
            assert_ne!(slot_word(&u, 0), dead);
            assert_eq!(run(u.slots.thunk(0)), 7);
            let g = Group::Patch { slot: 0, gen };
            assert_eq!(invalid::invalidate(&mut u, |x| x == g, gen, "invalidated code", None, "layout change").0, 1);
            assert_eq!(slot_word(&u, 0), u.slots.stub(0));
            assert!(invalid::is_dead(&u, g));
            let rec = tier_rec(&u.slots, 0);
            // SAFETY: terminal invalidation retains the tier record.
            unsafe {
                assert_eq!((*rec.add(3)).load(Ordering::Acquire), 0);
                assert_eq!((*rec.add(2)).load(Ordering::Acquire), 0);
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
            assert_eq!(installed_o2(&u, base), o3, "O2 admission for the base");
            assert_eq!(take_twin_o3_base(&mut *u, base), o3, "O3 follow-up for the hot base");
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
            assert!(!installed_o2(&u, base));
        }
        drop(u);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn prelink_cold_twin_does_not_queue_o2_twin_base() {
        isolated_test!(prelink_cold_twin_does_not_queue_o2_twin_base);
        check_prelinked_twin(false);
    }

    #[test]
    fn prelink_o3_twin_still_queues_hot_twin_base() {
        isolated_test!(prelink_o3_twin_still_queues_hot_twin_base);
        check_prelinked_twin(true);
    }

    #[test]
    fn borrow_build_skips_twin_fallback_and_builds_o2_with_callees() {
        isolated_test!(borrow_build_skips_twin_fallback_and_builds_o2_with_callees);
        use crate::cache::{Cache, CacheCell, Mode, tests::{slot, unit_over}};
        crate::borrowck::lazy::disable_gandalf();
        let root = std::env::temp_dir().join(format!("relax-borrowed-base-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let dep = root.join("dep.rs");
        std::fs::write(&dep, "#![no_std] pub fn input() -> u32 { 1 }").unwrap();
        std::fs::write(root.join("app.rs"), "#![no_std]
            #[inline(never)] pub fn callee(x: u32) -> u32 { x + 1 }
            #[inline(never)] pub fn other(x: u32) -> u32 { x ^ 3 }
            pub fn fresh(x: u32) -> u32 { callee(x) ^ other(x) }
            pub fn stale() {}").unwrap();
        let crates: &[(&str, &[&str])] = &[("dep", &[]), ("app", &["dep"])];
        let (mut writer, index) = unit_over(&root, crates);
        queue::stop_workers(std::time::Duration::from_secs(1));
        HEADLESS.store(true, Ordering::Release);
        let cache_dir = root.join("cache");
        owner::call(owner::Class::Program, || unsafe {
            let mut c = Cache::open_in(&writer, Mode::ReadOnly, cache_dir.clone()).unwrap();
            c.mode = Mode::On;
            for name in ["fresh", "stale"] {
                let b = slot(&writer, index["app"], name);
                let t = writer.plain_twin(b);
                let (code, pc, relocs, used_features) = compile_fn_with_features(&mut *writer, t).unwrap();
                c.record(&writer, t, &code, &relocs, &pc, used_features);
                if name == "stale" {
                    let dep = slot(&writer, index["dep"], "input");
                    writer.body_deps.insert(b, vec![dep]);
                    c.record(&writer, b, &code, &relocs, &pc, used_features);
                }
            }
            c.flush().unwrap();
        });
        std::fs::write(dep, "#![no_std] pub fn input() -> u32 { 2 }").unwrap();
        let (mut u, index) = unit_over(&root, crates);
        let up: *mut Unit = &mut *u;
        let mut c = Cache::open_in(&u, Mode::ReadOnly, cache_dir).unwrap();
        c.mode = Mode::On;
        u.cache = Some(Box::new(CacheCell::new(c)));
        let callee = slot(&u, index["app"], "callee");
        let other = slot(&u, index["app"], "other");
        owner::call(owner::Class::Program, || unsafe {
            let t = u.plain_twin(other);
            let (code, pc, relocs) = compile_fn(up, t).unwrap();
            u.install(t, &code, &relocs, pc, 0).unwrap();
        });
        for (name, stale) in [("fresh", false), ("stale", true)] {
            let b = slot(&u, index["app"], name);
            let mut work = owner::call(owner::Class::Program, || unsafe {
                let t = u.plain_twin(b);
                assert!(u.has_stored_entry(t));
                assert_eq!(u.has_stored_entry(b), stale);
                let (code, pc, relocs) = compile_fn(up, t).unwrap();
                u.install(t, &code, &relocs, pc, 0).unwrap();
                let queued = queue::o2_non_verified_pending();
                assert!(u.borrow_twin(b).is_some());
                assert!(installed_o2(&u, b));
                assert_eq!(queue::o2_non_verified_pending(), queued + 1);
                assert!(!queue::cancel_o2(up as usize, b), "a borrow stays queued for its own entry");
                let rejected = u.cache.as_ref().unwrap().stats.cert_rejects;
                let w = borrow_begin(up, b).expect("only the base's own valid code can satisfy its borrow");
                assert!(!w.o1 && !w.prep.func.baseline);
                assert!(u.fns[b as usize].is_borrowed() && !u.fns[b as usize].is_compiled());
                assert_eq!(u.cache.as_ref().unwrap().stats.cert_rejects - rejected, u64::from(stale));
                u.fns[callee as usize].set_ran_before(true, Ordering::Relaxed);
                w
            });
            work.kind = queue::O2Kind::Borrow; // run_o2 stamps the dequeued kind
            unsafe { o2_build_install(up, work); }
            owner::call(owner::Class::Program, || unsafe {
                assert!(u.fns[b as usize].is_compiled() && !u.fns[b as usize].is_borrowed());
                assert!(u.fns[callee as usize].is_compiled(), "callee built ahead of the borrow install");
                assert!(u.fns[other as usize].is_borrowed() && installed_o2(&u, other),
                    "callee running its twin borrowed and queued for O2");
                assert!(!O1V_SEEN.lock().unwrap().as_ref().is_some_and(|s| s.contains(&(up as usize, other))),
                    "borrowed callee already queued for O2 is not duplicated as O1v");
                u.flush_cache_records();
                assert_eq!(u.cache.as_mut().unwrap().slot_entry_rank(&*up, b), Some(Some(crate::cache::RANK_O1 + 2)));
            });
        }
        std::fs::remove_dir_all(root).unwrap();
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
            u.fns[base as usize].set_compiled(true);
            let up: *mut Unit = &mut *u;
            assert!(!twin_base_build(up, t, false));
            assert!(twin_base_build(up, t, true));
            assert!(!twin_base_build(up, t, true), "unique O2 job");
            assert!(installed_o2(&u, base) && take_twin_o3_base(up, base));
            assert!(!take_twin_o3_base(up, base), "unique O3 follow-up");
            o2_forget(up, base);
            u.fns[base as usize].set_cached_o2(true, Ordering::Relaxed);
            assert!(!twin_base_build(up, t, true));
            u.fns[base as usize].set_cached_o2(false, Ordering::Relaxed);
            u.fns[base as usize].set_o3(true, Ordering::Relaxed);
            assert!(!twin_base_build(up, t, true));
        });
        std::fs::remove_dir_all(root).unwrap();
    }
}

/// SPEC-V: base `b` takes its twin `t`'s heat: the twin ran in its place (the same body), so the
/// base's own record saw none of it, and its O3 build (from the twin's counts: Unit::profile_of)
/// would wait behind every slot that ran -- past the end of a short run, whose next launch then
/// built it. Read with the slot records' races (an estimate either way: slot_heat).
pub(super) unsafe fn take_twin_heat(u: &Unit, b: u32, t: u32) {
    let Some(threshold) = u.tier1.as_ref().map(|x| x.threshold).filter(|_| !twin_pgo_off(&u.prog.session.options)) else { return };
    let (now, wall) = tier_clocks();
    let (rb, rt) = (tier_rec(&u.slots, b), tier_rec(&u.slots, t));
    let cost = tier_cost_now(rt, threshold, now).0.max(tier_cost_now(rb, threshold, now).0);
    tier_record_check(rb, threshold, cost, now, wall);
}

/// Whether slot `id` of `up` waited for its O2 install to go on to O3 (taken off the list).
pub(super) fn take_twin_o3_base(up: *mut Unit, id: u32) -> bool {
    let mut g = TWIN_O3_BASES.lock().unwrap_or_else(|e| e.into_inner());
    match g.iter().position(|&x| x == (up as usize, id)) {
        Some(i) => { g.swap_remove(i); true }
        None => false,
    }
}

/// SPEC-V: whether uncompiled slot `c` ran inside twin code without code of its own: its twin was
/// lowered (an O3 inline candidate of twin code) but has no standalone code to lend (borrow_twin).
pub(super) fn ran_in_twin_code(u: &Unit, c: u32) -> bool {
    u.plain_twin_of(c).is_some_and(|t| u.fns[t as usize].meta().rir.is_some() && !u.fns[t as usize].is_compiled())
}

/// A background replacement (O3 build, O2 worker build) about to be installed calls, through
/// `relocs`, slots that have no code yet but ran inside the code it replaces (inlined there, or in
/// twin code), or in the session that made the startup image (`ran_before`: the image's baseline
/// code inlined tiny drop glue and core fns, and its installs link no inlining records below O3 --
/// the SETTLE-TIER sweep's ~1300 O2 builds over running baseline slots of a large app's warm plate made
/// ~200 lazy compiles of them on the program's threads, each restarting the JIT's quiet), or that
/// an O3 build kept as calls because their bodies were not there yet (`absent`: inline candidates
/// of a warm session, whose code came from the disk cache). SPEC-V
/// bases whose twins have code borrow it (borrow_twin); the others link their stored entry, or get
/// an O2 build here, on this worker, before the swap -- and so do theirs, up to PREBUILD_MAX -- so
/// the program's first calls into the new code never compile on its threads (a warm session's
/// first O3 tier-ups compiled ~100 such helpers on the UI thread). After the first present only
/// (startup stays lazy). Called off the owner, between a build and its install.
pub(super) unsafe fn prebuild_callees(up: *mut Unit, relocs: &[relax_backend::rir::RelocAt], absent: &[u32]) {
    if !past_startup() {
        return;
    }
    // builds ahead of the install: nothing calls them before it, so they run behind (on Apple
    // silicon off the performance cores while the person's work runs), and the O3 job's own kind
    // comes back for its install
    let _behind = WorkBehind::on();
    let calls = |relocs: &[relax_backend::rir::RelocAt]| -> Vec<u32> {
        let mut v: Vec<u32> = relocs.iter().filter_map(|r| match r.target { relax_backend::rir::Reloc::Call(c) | relax_backend::rir::Reloc::Body(c) => Some(c), _ => None }).collect();
        v.sort_unstable();
        v.dedup();
        v
    };
    let mut todo = calls(relocs);
    let mut seen: Vec<u32> = Vec::new();
    let mut built = 0usize;
    while !todo.is_empty() && built < PREBUILD_MAX {
        let cands = std::mem::take(&mut todo);
        let reached: Vec<u32> = owner::publish(|| {
            let u = &mut *up;
            cands.into_iter().filter(|&c| {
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
        // the stored entry's link, one take per slot (rule I-PUB): a link may need what a publish
        // never runs -- a static's initializer, its own front under RELAX_CACHE=verify -- and
        // then bails; the slot then gets the O2 build below, whose take bails or leaves it to the
        // program's own lazy compile in the same way (I-PURE)
        let need: Vec<u32> = reached.into_iter().filter(|&c| !matches!(owner::publish_or_bail(|| ready_code_locked(up, c).is_some()), Ok(true))).collect();
        for c in need {
            if seen.contains(&c) || built >= PREBUILD_MAX {
                continue;
            }
            seen.push(c);
            built += 1;
            // (an O2 build: marked hot, as o2_base marks the slots it queues)
            let front = owner::publish(|| {
                (&*up).fns[c as usize].set_hot_hint(true, Ordering::Relaxed);
                (&*up).front.clone()
            });
            O2_TAKEN.fetch_add(1, Ordering::Relaxed);
            let _site = FrontSite::enter(4);
            let Some(w) = take_prefronted(&front, Some(c), || o2_begin(up, c)).unwrap_or_else(|| { o2_take_dropped(up, c); None }) else { continue };
            let done = w.run();
            if let Ok(Ok((_, _, cc))) = &done.built {
                todo.extend(calls(&cc.relocs));
            }
            owner::publish(|| o2_finish(up, done, false));
            if owner::publish(|| (&*up).fns[c as usize].is_compiled()) {
                SPECV_PREBUILT.fetch_add(1, Ordering::Relaxed);
            }
            if specv_trace() {
                let n = owner::publish(|| short_name(&(&*up).fns[c as usize].name()).to_string());
                eprintln!("specv @{:.3} #{} {} built ahead of a replacement that calls it (it ran inside twin code)", wall_ns() as f64 / 1e9, c, n);
            }
        }
        todo.retain(|c| !seen.contains(c));
    }
}

pub(super) fn short_name(n: &str) -> &str {
    let n = n.split('<').next().unwrap_or(n);
    match n.rmatch_indices("::").nth(1) { Some((i, _)) => &n[i + 2..], None => n }
}

/// SPEC-V: the slots among `cands` (None: every slot) whose current lowering calls `twin` (None:
/// any twin built at O3), by what brings them to the base slots: `o3` verified and built at O3
/// (retier: lowered again as verified code, so the hot chain under them reaches the slots
/// themselves: noalias, inlining, cache entries, PGO counts); `below` verified, below O3 (an O2
/// build lowers them again: a per-frame caller that never reaches O3 otherwise called the twin for
/// the whole session, and twins get no counted build); `unverified` (their verdicts go first in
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
    let rir_calls = |c: u32| u.fns[c as usize].meta().rir.as_ref().is_some_and(|r| r.plain_calls && r.blocks.iter().any(|b| b.insts.iter().any(|i| matches!(i, relax_backend::rir::Inst::Call(relax_backend::rir::Callee::Fn(t), _, _) if hot(*t)))));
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

/// SPEC-V: `caller`'s frame called twin `twin` (a program thread: never waits on a lock)
pub(super) fn twin_seen(u: &Unit, caller: u32, twin: u32) {
    let key = (u as *const Unit as usize, twin);
    let Ok(mut m) = TWIN_USERS.try_lock() else { return };
    let new = crate::zone_alloc::kept_with(|| {
        let v = m.entry(key).or_default();
        let new = !v.contains(&caller);
        if new {
            v.push(caller);
        }
        new
    });
    drop(m);
    if new && u.fns[twin as usize].is_o3(Ordering::Relaxed) {
        if let Ok(mut p) = TWIN_PENDING.try_lock() {
            crate::zone_alloc::kept_with(|| p.push((key.0, caller)));
        }
    }
}

/// SPEC-V: the run-time-seen callers of hot twins (TWIN_PENDING): classified and brought to the base
/// slots as at a twin's O3 install (unit read on the owner)
pub(super) unsafe fn drain_twin_pending(up: *mut Unit) {
    let ids: Vec<u32> = std::mem::take(&mut *TWIN_PENDING.lock().unwrap_or_else(|e| e.into_inner())).into_iter().filter(|e| e.0 == up as usize).map(|e| e.1).collect();
    if ids.is_empty() {
        return;
    }
    let u = &*up;
    let mut tc = TwinCallers::default();
    for c in ids {
        let f = &u.fns[c as usize];
        if !f.is_compiled() || matches!(*f.key(), FnKey::Plain(_) | FnKey::Sandbox(_) | FnKey::Ctfe(_) | FnKey::Glue(..) | FnKey::Shim(_)) {
            continue;
        }
        if f.is_unverified(Ordering::Relaxed) { tc.unverified.push(c) } else if f.is_o3(Ordering::Relaxed) { tc.o3.push(c) } else { tc.below.push(c) }
    }
    if specv_trace() {
        let l = |v: &Vec<u32>| format!("{} [{}]", v.len(), v.iter().take(4).map(|&c| format!("#{} {}", c, short_name(&u.fns[c as usize].name()))).collect::<Vec<_>>().join(", "));
        eprintln!("specv @{:.3} twin callers seen: unverified {} / verified-O3 {} / verified-below-O3 {}", wall_ns() as f64 / 1e9, l(&tc.unverified), l(&tc.o3), l(&tc.below));
    }
    for &c in &tc.o3 {
        tier_push(c, Q_RETIER, 0);
    }
    relower_twin_callers(up, &tc);
}

/// SPEC-V: brings twin callers below O3 to the base slots (twin_callers; the O3 ones are the
/// caller's to retier): an O2 build lowers them again; unverified ones have their owners' verdicts
/// checked first (Gandalf RANK_HOT: it runs them even while compiles go on) and wait for them.
pub(super) unsafe fn relower_twin_callers(up: *mut Unit, tc: &TwinCallers) {
    let key = up as usize;
    if !tc.o3.is_empty() || !tc.below.is_empty() {
        let mut m = TWIN_USERS.lock().unwrap_or_else(|e| e.into_inner());
        for v in m.iter_mut().filter(|(k, _)| k.0 == key).map(|(_, v)| v) {
            v.retain(|c| !tc.o3.contains(c) && !tc.below.contains(c));
        }
    }
    for &c in &tc.below {
        O2_SEEN.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(Default::default).remove(&(key, c));
        o2_twin_base(up, c);
    }
    let u = &*up;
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

/// Tier record word 5: final by a parked verdict an earlier run stored for the slot's code
/// (stored_tier_verdict): its loops do not count it again (rt_loop_hot), the settled state's
/// re-arm for a patch does (settle_rearm_all)
pub(super) const STORED_PARKED: u64 = 1 << 60;

/// Tier record word 5: final by the verdict an earlier run stored for the slot's code, parked or
/// never hot (stored_tier_verdict): the settled state's periodic look recounts it at a raised bar
/// (STORED_RECOUNT), or leaves it final when parked (settle_rearm_all); a patch or, unless
/// parked, its own loop turning hot counts it again
pub(super) const STORED_FINAL: u64 = 1 << 56;

/// Tier record word 5: a slot final by a stored verdict counts again for the settled state's
/// periodic look (settle_recount): it is queued at STORED_RISE x the threshold (tier_bar), and the
/// look's sweep makes it final again, its marks kept (settle_recount_end)
pub(super) const STORED_RECOUNT: u64 = 1 << 55;

/// Tier record word 5 bits 53..54: remaining call-heat windows for unhinted image code.
pub(super) const WARM_CONFIRM_SHIFT: u32 = 53;
pub(super) const WARM_CONFIRM_MASK: u64 = 0b11 << WARM_CONFIRM_SHIFT;
pub(super) const WARM_CONFIRM_INIT: u64 = 1 << WARM_CONFIRM_SHIFT;

/// How far over the threshold a stored decision's recount must come to reopen it: the run that
/// stored it counted other code (baseline or O1, whose size weighs its calls) at other rates, and
/// slots near the bar crossed it on a warm launch's faster code. Its sweep comes at least a window
/// (SETTLE_WINDOW_NS, two half-lives) after the count starts, where a steady rate shows three
/// quarters of its cost: a recount reopens a slot running at 2 to 2.7 x the threshold's rate.
pub(super) const STORED_RISE: u64 = 2;

/// Tier record word 5: the counted code bytes (below the flag bits)
pub(super) const CODE_BYTES: u64 = (1 << 48) - 1;

/// Tier record word 5: the slot's O3 entry, queued by its calls, left at its pick to count again
/// (o3_pick_cold): queued again since, it is built at its next pick, its recount the evidence.
pub(super) const PICK_RECOUNTED: u64 = 1 << 63;

/// Tier record word 5: the slot's rebuild (a retier) left at its pick to count again (o3_pick_cold):
/// queued again by its count stub, it is queued as that rebuild (queue_counting).
pub(super) const RETIER_WAIT: u64 = 1 << 57;

/// Tier record word 5: the slot's queued rebuild is asked for correctness (its code inlined a callee
/// the borrow checker rejected, or lacks its run-time checks): built at its pick, hot or not.
pub(super) const RETIER_FIX: u64 = 1 << 58;

/// A queued slot's record at its O3 pick: its cost under the threshold (its code went cold while
/// it waited), or None at or over it.
pub(super) unsafe fn queued_cold(rec: *const AtomicU64, threshold: u64, now: u64) -> Option<u64> {
    let (cost, _) = tier_cost_now(rec, threshold, now);
    (cost < threshold).then_some(cost)
}

/// A slot whose O3 build gave way at its take (compile_tier1: a front it needs was not made in the
/// take's rounds, e.g. right after a patch) counts again in its count stub, from the cost it has:
/// it was picked on evidence, so queued again it is built at its next pick (PICK_RECOUNTED). Left
/// queued without its stub, nothing queued it again: hot code stayed below O3 for the rest of the
/// run. Once per change (bail_stamp): a take that gives way again with nothing changed since the
/// last one leaves the slot queued without its stub, and the next change counts it again
/// (rearm_bailed). Counted again after every take, a cause that lasts made a loop at the rate of
/// the slot's calls: each next call queued it for the same take (a live session's O3 workers, ~68
/// takes a second for minutes with nothing edited, 11-17). `why`: what the take gave way on (the
/// bail, the slot whose front it needed, why that front was not made: AF_*). Atomics and a short
/// lock, as o3_pick_cold (the take's thread holds no unit lock here).
pub(super) unsafe fn count_again_after_bail(up: *mut Unit, id: u32, why: (&'static str, Option<u32>, u8)) {
    let u = &*up;
    if u.tier1.is_none() || id as usize >= u.fns.len() || (*tier_rec(&u.slots, id).add(3)).load(Ordering::Acquire) != T_QUEUED {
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
        count_again_now(up, id);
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
/// count again once something changed since: one more take each per change. The tick (run_tick).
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
        unsafe { count_again_now(up, id) };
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

/// count_again_after_bail's count: queued slot `id`'s count stub goes back in front of its code,
/// from the cost it has.
pub(super) unsafe fn count_again_now(up: *mut Unit, id: u32) {
    let u = &*up;
    let Some(threshold) = u.tier1.as_ref().map(|t| t.threshold) else { return };
    if id as usize >= u.fns.len() {
        return;
    }
    let rec = tier_rec(&u.slots, id);
    let tok = next_queue_tok();
    if (*rec.add(3)).compare_exchange(T_QUEUED, tok, Ordering::SeqCst, Ordering::SeqCst).is_err() {
        return;
    }
    let (code, stub) = ((*rec.add(1)).load(Ordering::Acquire), (*rec.add(2)).load(Ordering::Acquire));
    if (*rec.add(3)).load(Ordering::SeqCst) != tok {
        return;
    }
    let (now, wall) = tier_clocks();
    let (cost, _) = tier_cost_now(rec, threshold, now);
    // (other code in the slot -- its O3 code, a patch's -- fails the exchange: it stays)
    let s = SlotWord::of(&u.slots, id);
    let installed_stub = if code == 0 || stub == 0 {
        let _ = (*rec.add(3)).compare_exchange(tok, T_QUEUED, Ordering::SeqCst, Ordering::SeqCst);
        return;
    } else if s.load(Ordering::SeqCst) == stub {
        false
    } else if s.compare_exchange(code, stub, Ordering::SeqCst, Ordering::SeqCst).is_ok() {
        true
    } else {
        let _ = (*rec.add(3)).compare_exchange(tok, T_QUEUED, Ordering::SeqCst, Ordering::SeqCst);
        return;
    };
    if (*rec.add(3)).load(Ordering::SeqCst) != tok {
        if installed_stub {
            let _ = s.compare_exchange(stub, code, Ordering::SeqCst, Ordering::SeqCst);
        }
        return;
    }
    count_again_fields(rec, threshold, cost, now, wall, true);
    if (*rec.add(3)).compare_exchange(tok, T_COUNTING, Ordering::SeqCst, Ordering::SeqCst).is_err() {
        if installed_stub {
            let _ = s.compare_exchange(stub, code, Ordering::SeqCst, Ordering::SeqCst);
        }
        return;
    }
    crate::inspect::tierlog::note_arm(id, crate::inspect::tierlog::ARM_LEFT, code);
    if tier1_trace() {
        eprintln!("O3q @{:.3} #{} counts again after its take gave way: cost {} of {}", wall_ns() as f64 / 1e9, id, cost, threshold);
    }
}

pub(super) unsafe fn count_again_fields(rec: *const AtomicU64, threshold: u64, cost: u64, now: u64, wall: u64, recount: bool) {
    tier_record_check(rec, threshold, cost, now, wall);
    (*rec.add(5)).fetch_and(!(LOOP_CHARGED | LOOP_HOT_AT | PICK_RECOUNTED), Ordering::Relaxed);
    if recount {
        (*rec.add(5)).fetch_or(PICK_RECOUNTED, Ordering::Relaxed);
    }
}

/// A queued slot whose entry left at its pick counts again in its count stub, from the cost it has
/// now: code that still runs queues itself again soon. `recount`: it left to be counted again (a
/// calls entry), and its next pick builds it (PICK_RECOUNTED).
#[cfg(test)]
pub(super) unsafe fn count_again(rec: *const AtomicU64, threshold: u64, cost: u64, now: u64, wall: u64, recount: bool) {
    count_again_fields(rec, threshold, cost, now, wall, recount);
    (*rec.add(3)).store(T_COUNTING, Ordering::SeqCst);
}

/// What an O3 pick does with a queued slot's entry (o3_pick_cold).
#[derive(Debug, PartialEq)]
pub(super) enum Pick {
    Build,
    /// a calls entry under the threshold: its count stub goes back and it counts again, cost so far
    Recount(u64),
    /// a loop entry under the threshold: its code went cold while it waited
    Cold(u64),
}

/// The part of a calls entry's wait its cost does not decay for: its count stub is out of the
/// slot, so nothing charges its record, and a cost that decayed in a wait this long says nothing
/// about its code.
pub(super) const CALLS_WAIT_GRACE_NS: u64 = 2_000_000_000;

/// Whether a calls entry that waited `waited` ns and has `cost` now was still at the threshold
/// but for the decay of its wait (up to CALLS_WAIT_GRACE_NS of it). A longer wait decays it: a
/// slot queued barely over the threshold counts again, one far over it (code a startup burst
/// left hot) is still built.
pub(super) fn calls_wait_forgiven(cost: u64, waited: u64, threshold: u64) -> bool {
    if waited == 0 {
        return false;
    }
    let back = (waited.min(CALLS_WAIT_GRACE_NS) as f64 / COST_HALF_LIFE_NS).exp2();
    // (the record's whole-unit rounding)
    cost as f64 * back >= (threshold - threshold / 256) as f64
}

/// The pick's decision for a queued slot's record `rec` queued for `why`, `waited` ns after it
/// was queued. A calls entry's stub is out of the slot while it waits (queue_counting): its calls
/// do not charge the record, so the decay of a short wait is not held against it
/// (calls_wait_forgiven), and after a long one a cost under the threshold says nothing: it is
/// counted again (its loops still charge it: at or over, it is built). Loop counters charge the record while it waits, so a loop entry under the
/// threshold went cold (a profiled entry's pick reads its counts: profiled_pick_cold). One that
/// left to be counted again and queued itself again is built: its recount is the evidence.
pub(super) unsafe fn pick_decision(rec: *const AtomicU64, why: u8, threshold: u64, now: u64, waited: u64) -> Pick {
    if (*rec.add(5)).fetch_and(!PICK_RECOUNTED, Ordering::Relaxed) & PICK_RECOUNTED != 0 {
        return Pick::Build;
    }
    match queued_cold(rec, threshold, now) {
        None => Pick::Build,
        Some(cost) if why == Q_CALLS && calls_wait_forgiven(cost, waited, threshold) => Pick::Build,
        Some(cost) if why == Q_CALLS => Pick::Recount(cost),
        Some(cost) => Pick::Cold(cost),
    }
}

/// A rebuild's pick (o3_pick_cold). One asked for correctness (RETIER_FIX) is built. One asked
/// because the code could be better now (a callee it kept as a call turned hot, a verdict came, a
/// twin tiered up, its build was dropped for other code) is built on the record's evidence as a
/// calls entry is: no count stub charges the record while the slot waits, so under the threshold it
/// counts again, and it is built once it queues itself again.
pub(super) unsafe fn retier_decision(rec: *const AtomicU64, threshold: u64, now: u64) -> Pick {
    if (*rec.add(5)).fetch_and(!RETIER_FIX, Ordering::Relaxed) & RETIER_FIX != 0 {
        return Pick::Build;
    }
    // Forgive decay up to CALLS_WAIT_GRACE_NS since the record's last check (matching Q_CALLS):
    // a verdict-driven retier shortly after O3 installed builds without a spurious recount
    // (which loop-hot low-call-rate O3 slots cannot pass without loop counters), while cold
    // startup code retiered many seconds later still recounts before rebuilding.
    let since_check = now.saturating_sub((*rec.add(4)).load(Ordering::Relaxed));
    pick_decision(rec, Q_CALLS, threshold, now, since_check)
}

/// The O3 entry a worker picked (run_o3): an entry queued by its calls, its loops or its counted
/// window is built only on evidence at the pick, not at the queueing seconds before (a large app's
/// cold start: 3k entries, most of them load code that had stopped running when a worker reached
/// it 25 s later). Loop counters (rt_loop_hot) charge the record while it waits: under the
/// threshold, the entry leaves. A profiled entry is judged by its counts, in its window's units
/// (profiled_pick_cold): it leaves only when its code went cold. A calls entry's count stub is out of the
/// slot while it waits: under the threshold, its stub goes back and it counts again, and queued
/// again it is built at its next pick (pick_decision). A slot queued by its calls or loops counts
/// again in its count stub and queues itself again once it is hot; a profiled one stays in its
/// counted code as a parked lukewarm window, which pgo_poll queues again once its counts show the
/// work. A rebuild (retier) is decided by retier_decision; one that leaves gets a count stub in
/// front of the code the slot runs now (Unit::retier_recount). True: it left. The AOT levels build
/// every entry (o3_cold_leaves).
pub(super) fn o3_pick_cold(entry: (u32, u8, u64, u64)) -> bool {
    let (id, why, at, _) = entry;
    if !matches!(why, Q_CALLS | Q_LOOP | Q_PROFILED | Q_RETIER) {
        return false;
    }
    let up = TIER_UNIT.load(Ordering::Acquire);
    if up.is_null() {
        return false;
    }
    let u = unsafe { &*up };
    let Some(threshold) = u.tier1.as_ref().map(|t| t.threshold) else { return false };
    if id as usize >= u.fns.len() {
        return false;
    }
    unsafe {
        let rec = tier_rec(&u.slots, id);
        // a rebuild waiting in its count stub (it left at an earlier pick): this entry asks for that
        // same rebuild (queued before the leave, or after it), and leaves as well. Built here, it
        // was built cold: the slot counts, it is not queued (one asked for correctness is built)
        if why == Q_RETIER && ahead_policy().o3_cold_leaves && retier_waiting(rec) && (*rec.add(5)).load(Ordering::Relaxed) & RETIER_FIX == 0 {
            crate::inspect::tierlog::note(id, crate::inspect::tierlog::ev::LEFT, why, wall_ns().saturating_sub(at), 0);
            return true;
        }
        if (*rec.add(3)).load(Ordering::Acquire) != T_QUEUED || !ahead_policy().o3_cold_leaves {
            if why == Q_RETIER {
                (*rec.add(5)).fetch_and(!RETIER_FIX, Ordering::Relaxed);
            }
            return false;
        }
        // a profiled entry: its window's evidence, in the window's units
        if why == Q_PROFILED {
            let Some(per_s) = profiled_pick_cold(id, wall_ns()) else { return false };
            // its counted code stays, its window parked (its counters, as profiled_heat keeps
            // them while the build runs; gone: built)
            if !pgo_park_profiled(id) {
                return false;
            }
            let waited = wall_ns().saturating_sub(at);
            crate::inspect::tierlog::note(id, crate::inspect::tierlog::ev::LEFT, why, waited, per_s);
            TIER_LEFT.fetch_add(1, Ordering::Relaxed);
            TIER_LEFT_BY[2].fetch_add(1, Ordering::Relaxed);
            profiled_left(id);
            owner::publish(|| {
                let u = &mut *up;
                if let Some(mut c) = u.cache.take() {
                    if (id as usize) < u.fns.len() {
                        c.record_tier_parked(u, id);
                    }
                    u.cache = Some(c);
                }
                o2_for_cache(up, id);
            });
            if tier1_trace() {
                eprintln!("O3q @{:.3} #{} left at its pick after {:.1} s: {} insts/s since it was queued, under {}", wall_ns() as f64 / 1e9, id, waited as f64 / 1e9, per_s, PGO_MIN_WORK);
            }
            return true;
        }
        let (now, wall) = tier_clocks();
        let decision = if why == Q_RETIER { retier_decision(rec, threshold, now) } else { pick_decision(rec, why, threshold, now, wall.saturating_sub(at)) };
        let (cost, recount) = match decision {
            Pick::Build => return false,
            Pick::Recount(cost) => (cost, true),
            Pick::Cold(cost) => (cost, false),
        };
        let waited = wall_ns().saturating_sub(at);
        if why == Q_RETIER {
            if !owner::publish(|| (&mut *up).retier_recount(id, threshold, cost, now, wall)) {
                crate::inspect::tierlog::note(id, crate::inspect::tierlog::ev::KEPT, 0, waited, 0);
                return false;
            }
        } else {
            let tok = next_queue_tok();
            if (*rec.add(3)).compare_exchange(T_QUEUED, tok, Ordering::SeqCst, Ordering::SeqCst).is_err() {
                crate::inspect::tierlog::note(id, crate::inspect::tierlog::ev::KEPT, 0, waited, 0);
                return false;
            }
            let code = (*rec.add(1)).load(Ordering::Acquire);
            let stub = (*rec.add(2)).load(Ordering::Acquire);
            if (*rec.add(3)).load(Ordering::SeqCst) != tok {
                return true;
            }
            let s = SlotWord::of(&u.slots, id);
            // other code went into the slot (a patch): its record says nothing about it, and it
            // is built
            let installed_stub = if code == 0 || stub == 0 {
                if (*rec.add(3)).compare_exchange(tok, T_QUEUED, Ordering::SeqCst, Ordering::SeqCst).is_err() {
                    return true;
                }
                crate::inspect::tierlog::note(id, crate::inspect::tierlog::ev::KEPT, 0, waited, 0);
                return false;
            } else if s.load(Ordering::SeqCst) == stub {
                false
            } else if s.compare_exchange(code, stub, Ordering::SeqCst, Ordering::SeqCst).is_ok() {
                true
            } else {
                if (*rec.add(3)).compare_exchange(tok, T_QUEUED, Ordering::SeqCst, Ordering::SeqCst).is_err() {
                    return true;
                }
                crate::inspect::tierlog::note(id, crate::inspect::tierlog::ev::KEPT, 0, waited, 0);
                return false;
            };
            if (*rec.add(3)).load(Ordering::SeqCst) != tok {
                if installed_stub {
                    let _ = s.compare_exchange(stub, code, Ordering::SeqCst, Ordering::SeqCst);
                }
                return true;
            }
            count_again_fields(rec, threshold, cost, now, wall, recount);
            if (*rec.add(3)).compare_exchange(tok, T_COUNTING, Ordering::SeqCst, Ordering::SeqCst).is_err() {
                if installed_stub {
                    let _ = s.compare_exchange(stub, code, Ordering::SeqCst, Ordering::SeqCst);
                }
                return true;
            }
            crate::inspect::tierlog::note_arm(id, crate::inspect::tierlog::ARM_LEFT, code);
        }
        crate::inspect::tierlog::note(id, crate::inspect::tierlog::ev::LEFT, why, waited, cost);
        TIER_LEFT.fetch_add(1, Ordering::Relaxed);
        TIER_LEFT_BY[usize::from(!recount)].fetch_add(1, Ordering::Relaxed);
        if tier1_trace() {
            eprintln!("O3q @{:.3} #{} left at its pick after {:.1} s: cost {} of {}", wall_ns() as f64 / 1e9, id, waited as f64 / 1e9, cost, threshold);
        }
        true
    }
}
