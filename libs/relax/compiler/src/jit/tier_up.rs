//! Tier-up: counted (PGO) builds, the O3 takes and `compile_tier1`.

use super::*;

/// Transient owner-only state while an `&mut Unit` path publishes `(rec[1], rec[2], rec[5], SlotWord)`.
pub(super) const T_REARMING: u64 = 3;

/// Base for globally unique off-owner transient tokens in `rec[3]` (never collides with 0..=4).
/// Even (`tok & 1 == 0`): `queue_counting` / `count_again_now` / `o3_pick_cold` (non-final).
/// Odd  (`tok & 1 == 1`): `settle_unfinal` (exiting `T_FINAL`; owns the `FINAL_SLOTS` decrement).
pub(super) const T_TRANSIENT_MIN: u64 = 8;

#[inline]
pub(super) fn is_queueing_tok(st: u64) -> bool {
    st >= T_TRANSIENT_MIN && (st & 1) == 0
}

#[inline]
pub(super) fn is_unfinal_tok(st: u64) -> bool {
    st >= T_TRANSIENT_MIN && (st & 1) == 1
}

#[inline]
pub(super) fn next_queue_tok() -> u64 {
    TIER_TOK.fetch_add(2, Ordering::Relaxed)
}

#[inline]
pub(super) fn next_unfinal_tok() -> u64 {
    TIER_TOK.fetch_add(2, Ordering::Relaxed) | 1
}

/// Legacy code writes include the sync. Pool batches sync after filling the block.
fn record_stubs(count: usize, elapsed_ns: u64) {
    let obs = jit_obs();
    obs.inc_tier_stubs_emitted(count as u64);
    obs.inc_tier_stub_bytes((count * x64::COUNT_STUB_SIZE) as u64);
    obs.inc_tier_icache_sync_us(elapsed_ns.div_ceil(1000));
}

impl Unit {
    /// Eligibility is portable. The loading session decides whether the body
    /// has another tier to count towards, even before its key is decoded.
    pub(super) fn pool_counts(&self, v: relax_pool_wire::TierVerdict) -> bool {
        use relax_pool_wire::TierRank;
        v.counting_eligible && !v.capped && (v.rank < TierRank::O3Baseline
            || v.rank == TierRank::O3Baseline && pgo_on(&self.session.options))
    }

    /// A complete precompile is the run's selection: its linked bodies below O3
    /// are the walk's cold decisions and count only towards a measured profile.
    /// Code built during the run (a demand miss, a live edit) counts as usual.
    pub(super) fn linked_counts(&self, v: relax_pool_wire::TierVerdict) -> bool {
        self.pool_counts(v) && (pgo_on(&self.session.options) || !self.hydrate.pool_bridge().is_some_and(|b| b.complete_o3))
    }

    /// The same baseline serves PGO and ordinary runs. A precompiled one
    /// counts no loops; a captured live one decrements a signed word on its
    /// back edges even when the dispatch has no count stub.
    pub(crate) fn pool_loop_idle(&self, v: relax_pool_wire::TierVerdict) -> bool {
        use relax_pool_wire::TierRank;
        v.rank == TierRank::O3Pgo || v.rank == TierRank::O3Baseline && !pgo_on(&self.session.options)
    }

    pub(crate) fn reset_pool_loop(&self, id: u32, idle: bool) {
        // Generated loops use load/sub/store. A frame running across a patch
        // can write its previous value after the new body starts sampling.
        // Bound that delay to one threshold, even for an idle baseline.
        let budget = if idle { tier_threshold(self.session.options.tier1_calls).min(i64::MAX as u64) } else { 0 };
        // SAFETY: the installed body and its callers pin this tier record.
        let word = unsafe { &*tier_rec(&self.slots, id).add(8) };
        word.store(budget, Ordering::Relaxed);
    }

    fn can_count_body(&self, id: u32, code: u64) -> bool {
        !self.immutable_dispatch()
            || self.fns[id as usize].code == code && self.pool_verdict(id).is_some_and(|v| self.pool_counts(v))
    }

    /// Installed objects carry the counting decision even before their key is decoded.
    /// The owner passes each distinct physical slot once, after attaching its links.
    pub(crate) fn arm_pool_counters(&mut self, slots: impl IntoIterator<Item = (u32, u64)>) {
        let Some((threshold, now, wall)) = self.prelink_arm_clock() else { return };
        if !self.immutable_dispatch() || self.prog.session.options.no_codegen { return; }
        let mut batch = Vec::new();
        {
            let groups = self.code_groups.lock().unwrap_or_else(|e| e.into_inner());
            for (id, code) in slots {
                let f = &self.fns[id as usize];
                if f.code != code || !f.is_compiled() || f.is_borrowed() || f.alias_of().is_some() || self.forward_of(id).is_some()
                    || !groups.pool_tiers.get(&code).copied().is_some_and(|v| self.linked_counts(v))
                    || SlotWord::of(&self.slots, id).load(Ordering::Acquire) != code { continue; }
                // SAFETY: only the owner can arm an idle record.
                if unsafe { (*tier_rec(&self.slots, id).add(3)).load(Ordering::Acquire) } == 0 {
                    batch.push((id, code));
                }
            }
        }
        if batch.is_empty() { return; }
        self.prelink_tier_init();
        self.emit_count_stubs(&batch, |u, id, code, stub| {
            let rec = tier_rec(&u.slots, id);
            // SAFETY: each idle record is exclusively owned until T_COUNTING is visible.
            unsafe {
                tier_count_fresh(rec, threshold, now, wall);
                (*rec.add(1)).store(code, Ordering::Release);
                (*rec.add(2)).store(stub, Ordering::Release);
                (*rec.add(5)).store(u64::from(u.fns[id as usize].code_len) | WARM_CONFIRM_INIT, Ordering::Release);
                SlotWord::of(&u.slots, id).store(stub, Ordering::Release);
                (*rec.add(3)).store(T_COUNTING, Ordering::Release);
            }
            if !u.aliased_by.is_empty() { u.propagate_aliases(id, SlotWord::of(&u.slots, id).load(Ordering::Acquire)); }
            crate::inspect::tierlog::note_arm(id, crate::inspect::tierlog::ARM_IMAGE, code);
        });
    }

    /// A patch/recycle replaced a twin's code: count against its new address, even
    /// if the old version was already queued or optimised (unit lock held).
    pub(crate) fn rearm_sandbox_counter(&mut self, id: u32, code: u64) {
        debug_assert!(matches!(*self.fns[id as usize].key(), FnKey::Sandbox(_)));
        if !self.immutable_dispatch() { self.fns[id as usize].set_o3_baseline(false, Ordering::Relaxed); }
        if self.tier1.is_some() {
            let rec = tier_rec(&self.slots, id);
            let prev = unsafe { (*rec.add(3)).swap(0, Ordering::SeqCst) };
            if prev == T_FINAL || is_unfinal_tok(prev) {
                FINAL_SLOTS.fetch_sub(1, Ordering::Relaxed);
            }
            self.arm_counter(id, code);
        }
    }

    /// A live patch installed `code` in slot `id`, which took the count stub out of the slot: its
    /// calls count again, whatever the code before it was (install_patched's fresh counter). A slot
    /// still counting keeps its count, in front of the new code. One marked queued counts from
    /// nothing: its O3 code, counted window, parked or queued take were of the body the patch
    /// replaced. arm_counter left both as they were (it arms a slot never armed), so a hot fn edited
    /// once ran its patch's O1 code for the rest of the run, its calls not counted (a traced pane's
    /// draw, 11-17). A take of the old body still waiting builds the new one; one running is dropped
    /// at its install (patch changed meanwhile). A final slot is the settle sweep's
    /// (settle_rearm_all). Unit lock held.
    pub(super) fn arm_after_patch(&mut self, id: u32, code: u64) {
        if !self.can_count_body(id, code) { return; }
        if !self.immutable_dispatch() { self.fns[id as usize].set_o3_baseline(false, Ordering::Relaxed); }
        if self.tier1.is_some() {
            let rec = tier_rec(&self.slots, id);
            loop {
                match unsafe { (*rec.add(3)).load(Ordering::SeqCst) } {
                    0 => break,
                    T_FINAL if self.immutable_dispatch() => {
                        if unsafe { (*rec.add(3)).compare_exchange(T_FINAL, 0, Ordering::SeqCst, Ordering::SeqCst).is_ok() } {
                            FINAL_SLOTS.fetch_sub(1, Ordering::Relaxed);
                            break;
                        }
                    }
                    T_FINAL => {
                        // Stay T_FINAL for `settle_rearm_all` (or `materialize_unfinal_stubs` on a
                        // hot loop). Clear stale `rec[2]` pointing at the pre-patch body, leaving
                        // `rec[1]` untouched so periodic recounts still observe `rec[1] != code`.
                        unsafe { (*rec.add(2)).store(0, Ordering::SeqCst) };
                        if unsafe { (*rec.add(3)).load(Ordering::SeqCst) } == T_FINAL {
                            break;
                        }
                    }
                    T_COUNTING => {
                        if self.rearm_counter(id, code) {
                            return;
                        }
                        // Non-race refusal (Ctfe, forwarder, no_codegen err) leaves T_COUNTING;
                        // otherwise a concurrent `queue_counting` moved T_COUNTING -> tok/T_QUEUED:
                        // retry once to reset it cleanly for the patched body.
                        if unsafe { (*rec.add(3)).load(Ordering::SeqCst) } == T_COUNTING {
                            return;
                        }
                    }
                    st if st == T_QUEUED || is_queueing_tok(st) => {
                        COUNTING.lock().unwrap_or_else(|e| e.into_inner()).retain(|e| e.id != id);
                        self.fns[id as usize].set_o3(false, Ordering::Relaxed);
                        bail_done(self as *mut Unit, id);
                        if unsafe { (*rec.add(3)).compare_exchange(st, 0, Ordering::SeqCst, Ordering::SeqCst).is_ok() } {
                            break;
                        }
                    }
                    st if is_unfinal_tok(st) => {
                        if unsafe { (*rec.add(3)).compare_exchange(st, 0, Ordering::SeqCst, Ordering::SeqCst).is_ok() } {
                            FINAL_SLOTS.fetch_sub(1, Ordering::Relaxed);
                            break;
                        }
                    }
                    _ => break,
                }
            }
        }
        self.arm_counter(id, code);
    }

    /// An O3 take of slot `id` was dropped because a patch landed while it ran: the slot counts again
    /// from the cost it has, in front of the code it runs, and the next call that finds it hot
    /// queues a take of the sources as they are now. The drop left it marked queued in no queue,
    /// so an edit left every take in flight below O3 for the rest of the run. A slot the patch
    /// changed counts already (arm_after_patch). Unit lock held.
    pub(super) fn count_again_after_patch(&mut self, id: u32) {
        let Some(threshold) = self.tier1.as_ref().map(|t| t.threshold) else { return };
        if self.immutable_dispatch() && !self.pool_incumbent(id).is_some_and(|v| self.pool_counts(v)) { return; }
        let f = &self.fns[id as usize];
        let rec = tier_rec(&self.slots, id);
        if !f.is_compiled() || f.alias_of().is_some() || f.is_o3(Ordering::Relaxed)
            || matches!(*f.key(), FnKey::Ctfe(_)) || self.forward_of(id).is_some()
            || unsafe { (*rec.add(3)).load(Ordering::Acquire) } != T_QUEUED
        {
            return;
        }
        let code = f.code;
        let bytes = f.code_len as u64;
        unsafe {
            let Some(at) = self.emit_single_count_stub(id, rec, code, bytes) else { return };
            if (*rec.add(3)).compare_exchange(T_QUEUED, T_REARMING, Ordering::SeqCst, Ordering::SeqCst).is_err() {
                return;
            }
            let (now, wall) = tier_clocks();
            let (cost, _) = tier_cost_now(rec, threshold, now);
            count_again_fields(rec, threshold, cost, now, wall, true);
            self.record_rearm(id, code, at);
            SlotWord::of(&self.slots, id).store(at, Ordering::SeqCst);
            (*rec.add(3)).store(T_COUNTING, Ordering::SeqCst);
            self.propagate_aliases(id, SlotWord::of(&self.slots, id).load(Ordering::SeqCst));
        }
        crate::inspect::tierlog::note_arm(id, crate::inspect::tierlog::ARM_REARM, code);
        if tier1_trace() {
            eprintln!("O3q @{:.3} #{} counts again: a patch landed while its take ran", wall_ns() as f64 / 1e9, id);
        }
    }

    /// After a O1 compile: count calls through the slot (unit lock held).
    pub(super) fn arm_counter(&mut self, id: u32, code: u64) {
        let counted = counted_key(self, self.fns[id as usize].key());
        self.arm_counter_as(id, code, counted);
    }

    /// After a lazy cache link, count calls with image confirmation flags (unit lock held).
    pub(super) fn arm_counter_linked(&mut self, id: u32, code: u64) {
        let counted = counted_key(self, self.fns[id as usize].key());
        self.arm_counter_with_flags(id, code, counted, self.image_confirm(id));
    }

    fn image_confirm(&self, id: u32) -> u64 {
        let f = &self.fns[id as usize];
        if f.meta().rir.is_none() && !f.is_hot_hint(Ordering::Relaxed) && !marked_hot(self, id) { WARM_CONFIRM_INIT } else { 0 }
    }

    /// Startup verdicts can put final slots directly on their installed code. Only slots
    /// that will actually count need machine code or an update to their slot word.
    #[cfg(test)]
    pub(super) fn arm_counters_with_verdicts(&mut self, slots: &[(u32, u64, crate::cache::TierVerdict, bool, bool)]) {
        self.arm_counters_inner(slots, false);
    }

    /// The stored-verdict marks a prelinked slot's tier record starts with (0: it counts).
    #[inline]
    pub(super) fn stored_marks(verdict: crate::cache::TierVerdict, o3: bool, base: bool, is_twin: bool) -> u64 {
        use crate::cache::TierVerdict;
        match verdict {
            TierVerdict::Parked if !o3 => STORED_FINAL | STORED_PARKED,
            TierVerdict::None if !o3 && (!base || is_twin) => STORED_FINAL,
            _ => 0,
        }
    }

    /// Whether arm_counters gives prelinked slot `s` a count stub: then its slot word is
    /// written once, with the stub, and publish_prelinked_at leaves it alone.
    pub(super) fn prelinked_needs_stub(&self, s: &crate::cache::PrelinkedSlot) -> bool {
        if self.tier1.is_none() || self.prog.session.options.no_codegen || !s.counted() {
            return false;
        }
        let key = self.fns[s.id as usize].key();
        !matches!(key, FnKey::Ctfe(_)) && Self::stored_marks(s.verdict, s.o3, s.base, matches!(key, FnKey::Plain(_))) == 0
    }

    /// `words_pending`: the prelink published these slots without writing the slot words of
    /// those `prelinked_needs_stub` picked; a slot that turns out not to be armed here gets
    /// its code's address in its word instead of the stub.
    pub(super) fn arm_counters_inner(&mut self, slots: &[(u32, u64, crate::cache::TierVerdict, bool, bool)], words_pending: bool) {
        if self.immutable_dispatch() {
            // The v1 ledger cannot describe a pool baseline, cap or measured profile.
            self.arm_pool_counters(slots.iter().map(|&(id, code, ..)| (id, code)));
            return;
        }
        if !self.frequency_profiles.is_empty() {
            for &(id, ..) in slots { self.frequency_profiles.remove(&id); }
        }
        let Some(threshold) = self.tier1.as_ref().map(|t| t.threshold) else { return };
        if slots.is_empty() { return; }
        let (now, wall) = tier_clocks();
        if self.prog.session.options.no_codegen {
            let mut mark_memo = crate::fxhash::HashMap::default();
            for &(id, code, verdict, base, o3) in slots {
                let f = &self.fns[id as usize];
                let confirm = if f.meta().rir.is_none() && !f.is_hot_hint(Ordering::Relaxed) && relax_level_memo(self, id, &mut mark_memo) < 2 { WARM_CONFIRM_INIT } else { 0 };
                self.arm_counter_with_flags(id, code, true, confirm);
                if !o3 { unsafe { stored_tier_verdict(self, id, verdict, base) }; }
            }
            return;
        }
        // Phase 1 (each slot's own tier record) on workers for a large batch of distinct slots.
        let workers = if slots.len() >= 4096 { crate::cache::image_workers() } else { 1 };
        let distinct = workers > 1 && {
            let max = slots.iter().map(|s| s.0).max().unwrap_or(0) as usize;
            let mut seen = vec![0u64; max / 64 + 1];
            slots.iter().all(|&(id, ..)| {
                let (w, b) = (&mut seen[id as usize / 64], 1u64 << (id % 64));
                let fresh = *w & b == 0;
                *w |= b;
                fresh
            })
        };
        let (need_stub, finals, rewrite) = if distinct {
            struct ArmUnit<'a>(&'a Unit);
            // Workers read the unit (program, slot entries) and write only the tier records of
            // their own slots, which are distinct; the owner waits for them.
            unsafe impl Sync for ArmUnit<'_> {}
            let me = ArmUnit(self);
            let per = slots.len().div_ceil(workers);
            std::thread::scope(|scope| {
                let me = &me;
                let handles: Vec<_> = slots.chunks(per).map(|part| scope.spawn(move || unsafe {
                    arm_chunk(me.0, part, threshold, now, wall, words_pending)
                })).collect();
                let mut all = (Vec::with_capacity(slots.len()), 0u64, Vec::new());
                for h in handles {
                    let (n, f, r) = h.join().unwrap();
                    all.0.extend(n);
                    all.1 += f;
                    all.2.extend(r);
                }
                all
            })
        } else {
            unsafe { arm_chunk(self, slots, threshold, now, wall, words_pending) }
        };
        for (id, code) in rewrite {
            SlotWord::of(&self.slots, id).store(code, Ordering::SeqCst);
        }
        if need_stub.is_empty() && finals == 0 {
            return;
        }
        FINAL_SLOTS.fetch_add(finals, Ordering::Relaxed);
        crate::inspect::tierlog::init();
        self.register_tier_unit();
        self.emit_count_stubs(&need_stub, |u, id, code, stub| unsafe {
            let rec = tier_rec(&u.slots, id);
            (*rec.add(2)).store(stub, Ordering::Release);
            SlotWord::of(&u.slots, id).store(stub, Ordering::Release);
            (*rec.add(3)).store(T_COUNTING, Ordering::Release);
            if !u.aliased_by.is_empty() { u.propagate_aliases(id, SlotWord::of(&u.slots, id).load(Ordering::SeqCst)); }
            crate::inspect::tierlog::note_arm(id, crate::inspect::tierlog::ARM_IMAGE, code);
        });
        // (the stubs' words were stored with Release each: one full fence orders them all)
        std::sync::atomic::fence(Ordering::SeqCst);
    }

    /// The O3 threshold and the tier clocks a prelink arms its counters with (None: no tier-up).
    pub(super) fn prelink_arm_clock(&self) -> Option<(u64, u64, u64)> {
        let threshold = self.tier1.as_ref().map(|t| t.threshold)?;
        let (now, wall) = tier_clocks();
        Some((threshold, now, wall))
    }

    /// The tier-up registration arm_counters makes before its first stub or final mark.
    pub(super) fn prelink_tier_init(&mut self) {
        crate::inspect::tierlog::init();
        self.register_tier_unit();
    }

    /// `emit_count_stubs` with arm_counters' publication, for a large prelinked batch of distinct
    /// slots with no aliases and no perf map: each worker builds and flushes its span of stubs,
    /// then stores its slots' records (stub, T_COUNTING) and words (Release); one full fence
    /// after them all, as arm_counters_inner has. The arm notes (tierlog::note_arm) follow on
    /// this thread, in slot order.
    pub(super) fn emit_count_stubs_par(&mut self, slots: &[(u32, u64)]) {
        if slots.is_empty() {
            std::sync::atomic::fence(Ordering::SeqCst);
            return;
        }
        if self.immutable_dispatch() {
            self.arm_pool_counters(slots.iter().copied());
            return;
        }
        let cs = x64::COUNT_STUB_SIZE;
        let size = slots.len() * cs;
        let at = self.code_bump(WIN_COUNTERS, size as u64, 16);
        let hot = self.hot_entry;
        struct StubUnit<'a>(&'a Unit);
        // Workers read the unit (slot entries) and write only their own slots' records and
        // words, which are distinct; the owner waits for them.
        unsafe impl Sync for StubUnit<'_> {}
        let me = StubUnit(self);
        let workers = if slots.len() >= 1024 { crate::cache::image_workers() } else { 1 };
        let width = slots.len().div_ceil(workers).max(1);
        std::thread::scope(|scope| {
            for first in (0..slots.len()).step_by(width) {
                let me = &me;
                let part = &slots[first..(first + width).min(slots.len())];
                let publish = move || unsafe {
                    let u = me.0;
                    let span = at + (first * cs) as u64;
                    let start = wall_ns();
                    os::mem::fill_code(span, part.len() * cs, |buf| {
                        for (j, out) in buf.chunks_exact_mut(cs).enumerate() {
                            let (id, code) = part[j];
                            let record = tier_rec(&u.slots, id) as u64;
                            let weight = call_weight(u64::from(u.fns[id as usize].code_len));
                            let stub = x64::count_stub(span + (j * cs) as u64, record, id, code, hot, weight);
                            out[..stub.len()].copy_from_slice(&stub);
                            out[stub.len()..].fill(0xcc);
                        }
                    });
                    record_stubs(part.len(), wall_ns().saturating_sub(start));
                    for (j, &(id, _)) in part.iter().enumerate() {
                        let stub = span + (j * cs) as u64;
                        let rec = tier_rec(&u.slots, id);
                        (*rec.add(2)).store(stub, Ordering::Release);
                        SlotWord::of(&u.slots, id).store(stub, Ordering::Release);
                        (*rec.add(3)).store(T_COUNTING, Ordering::Release);
                    }
                };
                if workers <= 1 { publish() } else { scope.spawn(publish); }
            }
        });
        // (the stubs' words were stored with Release each: one full fence orders them all)
        std::sync::atomic::fence(Ordering::SeqCst);
        for &(id, code) in slots {
            crate::inspect::tierlog::note_arm(id, crate::inspect::tierlog::ARM_IMAGE, code);
        }
    }

    /// Build and flush a single contiguous block before handing any address to the publisher.
    fn emit_count_stubs(&mut self, slots: &[(u32, u64)], mut publish: impl FnMut(&Unit, u32, u64, u64)) {
        if slots.is_empty() { return; }
        let cs = x64::COUNT_STUB_SIZE;
        let size = slots.len() * cs;
        let at = self.code_bump(WIN_COUNTERS, size as u64, 16);
        let hot = self.hot_entry;
        let records: Vec<_> = slots.iter().map(|&(id, _)| {
            (tier_rec(&self.slots, id) as u64, call_weight(u64::from(self.fns[id as usize].code_len)))
        }).collect();
        let fill = |first: usize, buf: &mut [u8]| {
            for (j, out) in buf.chunks_exact_mut(cs).enumerate() {
                let i = first + j;
                let (id, code) = slots[i];
                let (record, weight) = records[i];
                let stub = x64::count_stub(at + (i * cs) as u64, record, id, code, hot, weight);
                out[..stub.len()].copy_from_slice(&stub);
                out[stub.len()..].fill(0xcc);
            }
        };
        let workers = if slots.len() >= 1024 { crate::cache::image_workers() } else { 1 };
        let mut start = wall_ns();
        if self.immutable_dispatch() {
            // SAFETY: this is a fresh block, still unreachable from every slot.
            if let Err(e) = check_pool_caps(os::mem::code_mem_caps()).and_then(|_| unsafe {
                os::mem::try_fill_code(at, size, |buf| fill(0, buf))?;
                start = wall_ns();
                os::mem::try_sync_icache_all(&[(at, size)], &relax_pool_wire::NeverCancel)
            }) {
                eprintln!("relax: pool counters unavailable ({e})");
                return;
            }
        } else if workers == 1 {
            unsafe { os::mem::fill_code(at, size, |buf| fill(0, buf)) };
        } else {
            // each worker writes and flushes its own span: the instruction cache flush (and the
            // pages' first touch) of a large block parallelises with the writes
            let width = slots.len().div_ceil(workers);
            std::thread::scope(|scope| {
                for first in (0..slots.len()).step_by(width) {
                    let fill = &fill;
                    let n = width.min(slots.len() - first);
                    scope.spawn(move || unsafe { os::mem::fill_code(at + (first * cs) as u64, n * cs, |buf| fill(first, buf)) });
                }
            });
        }
        record_stubs(slots.len(), wall_ns().saturating_sub(start));
        let perf = perf_map_on();
        for (i, &(id, code)) in slots.iter().enumerate() {
            let stub = at + (i * cs) as u64;
            if perf { perf_map(stub, cs, &format!("count {}", perf_name(self, id))); }
            publish(self, id, code, stub);
        }
    }

    /// Materialize only a final slot whose current, non-forwarded body still owns its word.
    fn final_stub_target(&self, id: u32, require_rec1_match: bool) -> Option<(u64, bool)> {
        if id as usize >= self.fns.len() { return None; }
        let f = &self.fns[id as usize];
        if !self.can_count_body(id, f.code) { return None; }
        if self.tier1.is_none() || !f.is_compiled() || f.alias_of().is_some() || matches!(*f.key(), FnKey::Ctfe(_)) || self.forward_of(id).is_some() {
            return None;
        }
        let code = f.code;
        let rec = tier_rec(&self.slots, id);
        unsafe {
            // SeqCst orders against `settle_unfinal`'s `CAS(T_FINAL -> tok, SeqCst)`.
            if (*rec.add(3)).load(Ordering::SeqCst) != T_FINAL || code == 0
                || SlotWord::of(&self.slots, id).load(Ordering::SeqCst) != code {
                return None;
            }
            let rec1 = (*rec.add(1)).load(Ordering::Acquire);
            if require_rec1_match && rec1 != code {
                return None;
            }
            let stub = (*rec.add(2)).load(Ordering::Acquire);
            Some((code, stub == 0 || rec1 != code))
        }
    }

    pub(super) fn materialize_final_stubs_batch(&mut self, ids: &[u32], require_rec1_match: bool) {
        let mut missing = Vec::new();
        for &id in ids {
            if let Some((code, true)) = self.final_stub_target(id, require_rec1_match) {
                missing.push((id, code));
            }
        }
        // Deduplicate so `publish` never runs twice on the same slot (second call would see a valid stub).
        if missing.len() > 1 {
            missing.sort_unstable_by_key(|&(id, _)| id);
            missing.dedup_by_key(|x| x.0);
        }
        if missing.is_empty() {
            return;
        }
        let publish = |u: &Unit, id, code, stub| unsafe {
            let rec = tier_rec(&u.slots, id);
            // Stop new `settle_unfinal` entrants from claiming `T_FINAL -> unfinal_tok` with a stale stub.
            (*rec.add(2)).store(0, Ordering::SeqCst);
            // Rule I-PUB (zero spin): directly preempt a descheduled app thread's `unfinal_tok -> T_REARMING`.
            // Safe because `final_stub_target` proved `rec[2] == 0 || rec[1] != code` under `&mut Unit`.
            let mut claimed = false;
            let mut st = (*rec.add(3)).load(Ordering::SeqCst);
            for _ in 0..8 {
                if st != T_FINAL && !is_unfinal_tok(st) {
                    break;
                }
                match (*rec.add(3)).compare_exchange(st, T_REARMING, Ordering::SeqCst, Ordering::SeqCst) {
                    Ok(_) => {
                        claimed = true;
                        break;
                    }
                    Err(actual) => st = actual,
                }
            }
            if !claimed {
                return;
            }
            (*rec.add(1)).store(code, Ordering::Release);
            let bytes = u64::from(u.fns[id as usize].code_len);
            let clear = CODE_BYTES | if u.fns[id as usize].patch_gen() != 0 { WARM_CONFIRM_MASK } else { 0 };
            (*rec.add(5)).update(Ordering::AcqRel, Ordering::Acquire, |flags| (flags & !clear) | bytes);
            (*rec.add(2)).store(stub, Ordering::Release);
            (*rec.add(3)).store(T_FINAL, Ordering::SeqCst);
        };
        if self.prog.session.options.no_codegen {
            for (id, code) in missing {
                let rec = tier_rec(&self.slots, id);
                let weight = call_weight(u64::from(self.fns[id as usize].code_len));
                match relax_codegen::interp::count_entry(rec as u64, id, code, weight) {
                    Ok(stub) => publish(self, id, code, stub),
                    Err(e) => eprintln!("{e}"),
                }
            }
        } else {
            self.emit_count_stubs(&missing, publish);
        }
    }

    pub(super) fn ensure_count_stub_for_final(&mut self, id: u32, require_rec1_match: bool) -> bool {
        let Some((code, needs_stub)) = self.final_stub_target(id, require_rec1_match) else { return false };
        if !needs_stub { return true; }
        self.materialize_final_stubs_batch(&[id], require_rec1_match);
        let rec = tier_rec(&self.slots, id);
        unsafe { (*rec.add(2)).load(Ordering::Acquire) != 0 && (*rec.add(1)).load(Ordering::Acquire) == code }
    }

    pub(super) unsafe fn emit_single_count_stub(&mut self, id: u32, rec: *const AtomicU64, code: u64, bytes: u64) -> Option<u64> {
        if self.prog.session.options.no_codegen {
            match relax_codegen::interp::count_entry(rec as u64, id, code, call_weight(bytes)) {
                Ok(at) => Some(at),
                Err(e) => {
                    eprintln!("{e}");
                    None
                }
            }
        } else {
            let at = self.code_bump(WIN_COUNTERS, x64::COUNT_STUB_SIZE as u64, 16);
            let stub = x64::count_stub(at, rec as u64, id, code, self.hot_entry, call_weight(bytes));
            let start = wall_ns();
            if self.immutable_dispatch() {
                // SAFETY: this bump range never held a reachable stub. Old
                // stubs may still be executing when the new one is armed.
                check_pool_caps(os::mem::code_mem_caps()).ok()?;
                os::mem::try_write_code(at, &stub).ok()?;
                os::mem::try_sync_icache_all(&[(at, stub.len())], &relax_pool_wire::NeverCancel).ok()?;
            } else {
                os::mem::write_code(at, &stub);
            }
            record_stubs(1, wall_ns().saturating_sub(start));
            Some(at)
        }
    }

    /// Keep the accumulated cost. The owner publishes the stub before restoring T_COUNTING.
    pub(super) fn record_rearm(&self, id: u32, code: u64, stub: u64) {
        self.record_rearm_bytes(id, code, stub, u64::from(self.fns[id as usize].code_len));
    }

    pub(super) fn record_rearm_bytes(&self, id: u32, code: u64, stub: u64, bytes: u64) {
        let rec = tier_rec(&self.slots, id);
        let keep = LOOP_CHARGED | UI_PATH | LOOP_HOT_AT | PICK_RECOUNTED | RETIER_WAIT | RETIER_FIX
            | if self.fns[id as usize].patch_gen() == 0 { WARM_CONFIRM_MASK } else { 0 };
        // SAFETY: the owner holds T_REARMING on this slot's resident tier record.
        unsafe {
            debug_assert_eq!((*rec.add(3)).load(Ordering::Acquire), T_REARMING);
            (*rec.add(1)).store(code, Ordering::Release);
            (*rec.add(5)).update(Ordering::AcqRel, Ordering::Acquire, |flags| (flags & keep) | bytes);
            (*rec.add(2)).store(stub, Ordering::Release);
        }
    }

    /// A counting slot whose code `code` replaced the code its count stub jumps to: a new count
    /// stub to `code` (weighed by its size) goes into the slot, its cost so far as it is.
    pub(super) fn rearm_counter(&mut self, id: u32, code: u64) -> bool {
        if matches!(*self.fns[id as usize].key(), FnKey::Ctfe(_)) { return false; }
        if !self.can_count_body(id, code) { return false; }
        let rec = tier_rec(&self.slots, id);
        unsafe {
            if (*rec.add(3)).load(Ordering::Acquire) != T_COUNTING || self.forward_of(id).is_some() {
                return false;
            }
            let bytes = self.fns[id as usize].code_len as u64;
            let Some(at) = self.emit_single_count_stub(id, rec, code, bytes) else { return false };
            if (*rec.add(3)).compare_exchange(T_COUNTING, T_REARMING, Ordering::SeqCst, Ordering::SeqCst).is_err() {
                return false;
            }
            self.record_rearm(id, code, at);
            SlotWord::of(&self.slots, id).store(at, Ordering::SeqCst);
            (*rec.add(3)).store(T_COUNTING, Ordering::SeqCst);
            self.propagate_aliases(id, SlotWord::of(&self.slots, id).load(Ordering::SeqCst));
        }
        crate::inspect::tierlog::note_arm(id, crate::inspect::tierlog::ARM_REARM, code);
        true
    }

    /// arm_counter for a slot whose kind the caller knows (`counted`: an instance that is not
    /// a foreign fn, a closure or a sandbox twin).
    pub(super) fn arm_counter_as(&mut self, id: u32, code: u64, counted: bool) {
        self.arm_counter_with_flags(id, code, counted, 0);
    }

    fn arm_counter_with_flags(&mut self, id: u32, code: u64, counted: bool, flags: u64) {
        if matches!(*self.fns[id as usize].key(), FnKey::Ctfe(_)) { return; }
        if !self.can_count_body(id, code) { return; }
        self.frequency_profiles.remove(&id);
        let threshold = match &self.tier1 {
            Some(t) => t.threshold,
            None => return,
        };
        // (a forwarder's calls are not counted: it takes no code of its own; nor an SPCS alias's:
        // its calls are its exemplar's, counted by the exemplar's stub its word follows)
        if !counted || self.forward_of(id).is_some() || self.fns[id as usize].alias_of().is_some() {
            return;
        }
        let rec = tier_rec(&self.slots, id);
        unsafe {
            if (*rec.add(3)).load(Ordering::Relaxed) != 0 {
                return;
            }
            flush_link_code();
            let (now, wall) = tier_clocks();
            tier_count_fresh(rec, threshold, now, wall);
            let bytes = self.fns[id as usize].code_len as u64;
            (*rec.add(1)).store(code, Ordering::Release);
            (*rec.add(5)).update(Ordering::AcqRel, Ordering::Acquire, |old| bytes | flags | (old & RETIER_FIX));
            let Some(at) = self.emit_single_count_stub(id, rec, code, bytes) else {
                (*rec.add(3)).store(0, Ordering::SeqCst);
                return;
            };
            if perf_map_on() {
                perf_map(at, x64::COUNT_STUB_SIZE, &format!("count {}", perf_name(self, id)));
            }
            (*rec.add(2)).store(at, Ordering::Release);
            let slot = SlotWord::of(&self.slots, id);
            slot.store(at, Ordering::SeqCst);
            // Publish T_COUNTING strictly AFTER rec[1], rec[2], rec[5], and SlotWord are visible.
            (*rec.add(3)).store(T_COUNTING, Ordering::SeqCst);
            self.propagate_aliases(id, slot.load(Ordering::SeqCst));
        }
        crate::inspect::tierlog::init();
        crate::inspect::tierlog::note_arm(id, crate::inspect::tierlog::ARM_NEW, code);
        self.register_tier_unit();
    }

    fn register_tier_unit(&mut self) {
        // tier-up state is process-wide (TIER_UNIT, the hot queue, rt_loop_hot: slot ids with
        // no unit attached): a second tiering unit would get its hot slots built against the
        // first one's table (code installed into the wrong slots). One per process, loudly.
        let me = self as *mut Unit;
        if let Err(other) = TIER_UNIT.compare_exchange(std::ptr::null_mut(), me, Ordering::AcqRel, Ordering::Acquire) {
            if other != me {
                panic!("relax: a second unit with O3 in this process (tier-up state is per process): give every other unit `tier1 = None`");
            }
        }
        PGO_DECIDES.store(pgo_on(&unsafe { unit_session(me) }.options), Ordering::Relaxed);
    }
}

impl Unit {
    /// Whether slot `id` has run: compiled in this process, or (before its first install here) in
    /// an earlier session -- a startup-image slot, or a slot with a stored code entry that
    /// actually ran (excludes provisional `--ahead` stand-in O3 entries). Such a slot is not
    /// never-run code for the O3 walk.
    pub(crate) fn ran_before(&mut self, id: u32) -> bool {
        let f = &self.fns[id as usize];
        if f.is_compiled() || f.is_ran_before(Ordering::Relaxed) {
            return true;
        }
        let r = self.has_run_entry(id);
        if r {
            self.fns[id as usize].set_ran_before(true, Ordering::Relaxed);
        }
        r
    }

    /// Whether slot `id` has a stored code entry (any tier, including provisional stand-in O3).
    pub(crate) fn has_stored_entry(&mut self, id: u32) -> bool {
        let Some(mut c) = self.cache.take() else { return false };
        let r = c.has_stored_entry(self, id);
        self.cache = Some(c);
        r
    }

    /// Whether slot `id` has a stored code entry from an earlier session that actually executed.
    pub(crate) fn has_run_entry(&mut self, id: u32) -> bool {
        let Some(mut c) = self.cache.take() else { return false };
        let r = c.has_run_entry(self, id);
        self.cache = Some(c);
        r
    }

    /// Queues O3 slot `id` to be built again (a callee it kept as a call turned hot, a verdict
    /// or a twin changed what it may inline); at most RETIERS times per slot. Its pick builds it
    /// only while its code runs (retier_decision). RELAX_O3_TRACE names the line that asked.
    #[track_caller]
    pub(super) fn retier(&mut self, id: u32) {
        self.retier_as(id, false)
    }

    /// retier for correctness (its code inlined a callee the borrow checker rejected): built at
    /// its pick, hot or not (RETIER_FIX).
    #[track_caller]
    pub(super) fn retier_fix(&mut self, id: u32) {
        self.retier_as(id, true)
    }

    /// A rebuild that left at its pick (o3_pick_cold): a count stub goes back in front of the code
    /// the slot runs now (its O3 code, or what replaced a dropped build), and the record counts
    /// again from `cost`. Code that runs on queues itself again as this rebuild (RETIER_WAIT) and
    /// is built at that pick (PICK_RECOUNTED). False: the slot takes no count stub (a forwarder,
    /// its record not tiered) or other code went in meanwhile: it is built now.
    pub(super) unsafe fn retier_recount(&mut self, id: u32, threshold: u64, cost: u64, now: u64, wall: u64) -> bool {
        if matches!(*self.fns[id as usize].key(), FnKey::Ctfe(_)) || self.forward_of(id).is_some() {
            return false;
        }
        let rec = tier_rec(&self.slots, id);
        if (*rec.add(3)).load(Ordering::Acquire) != T_QUEUED {
            return false;
        }
        let code = SlotWord::of(&self.slots, id).load(Ordering::SeqCst);
        if !self.can_count_body(id, code) { return false; }
        let bytes = self.fns[id as usize].code_len as u64;
        let Some(at) = self.emit_single_count_stub(id, rec, code, bytes) else {
            return false;
        };
        let s = SlotWord::of(&self.slots, id);
        if (*rec.add(3)).compare_exchange(T_QUEUED, T_REARMING, Ordering::SeqCst, Ordering::SeqCst).is_err() {
            return false;
        }
        if s.load(Ordering::SeqCst) != code {
            (*rec.add(3)).store(T_QUEUED, Ordering::SeqCst);
            return false;
        }
        (*rec.add(1)).store(code, Ordering::Release);
        (*rec.add(5)).store(((*rec.add(5)).load(Ordering::Relaxed) & (UI_PATH | STORED_PARKED)) | RETIER_WAIT | bytes, Ordering::Release);
        (*rec.add(2)).store(at, Ordering::Release);
        count_again_fields(rec, threshold, cost, now, wall, true);
        if s.compare_exchange(code, at, Ordering::SeqCst, Ordering::SeqCst).is_err() {
            (*rec.add(5)).fetch_and(!(RETIER_WAIT | PICK_RECOUNTED), Ordering::Relaxed);
            (*rec.add(3)).store(T_QUEUED, Ordering::SeqCst);
            return false;
        }
        (*rec.add(3)).store(T_COUNTING, Ordering::SeqCst);
        self.propagate_aliases(id, s.load(Ordering::SeqCst));
        crate::inspect::tierlog::note_arm(id, crate::inspect::tierlog::ARM_LEFT, code);
        true
    }

    #[track_caller]
    pub(super) fn retier_as(&mut self, id: u32, fix: bool) {
        // The global queue carries bare slot numbers. A linked callee can
        // request a retier even in an auxiliary unit with no count stubs.
        if self.aux || matches!(*self.fns[id as usize].key(), FnKey::Ctfe(_)) { return; }
        if !fix && self.fns[id as usize].is_o3_baseline(Ordering::Acquire) { return; }
        if tier1_trace() { eprintln!("O3 retier #{} from line {} (n={}{})", id, std::panic::Location::caller().line(), self.retiers.get(&id).copied().unwrap_or(0), if fix { ", for correctness" } else { "" }); }
        if !fix && self.tier1.is_some() && unsafe { retier_waiting(tier_rec(&self.slots, id)) } {
            if tier1_trace() { eprintln!("O3 retier #{}: waits in its count stub", id); }
            return;
        }
        // one already waiting in the queue to be coalesced: this ask joins it, and spends none
        // of the slot's retiers
        if !fix && TIER_UNIT.load(Ordering::Acquire) == self as *mut Unit && queue::retier_merge(id) {
            RETIERS_MERGED.fetch_add(1, Ordering::Relaxed);
            return;
        }
        const RETIERS: u8 = 4;
        let _k = crate::zone_alloc::kept();
        let n = self.retiers.entry(id).or_insert(0);
        if *n >= RETIERS {
            crate::inspect::tierlog::note(id, crate::inspect::tierlog::ev::RETIER_SPENT, 0, *n as u64, 0);
            return;
        }
        *n += 1;
        crate::inspect::tierlog::note(id, crate::inspect::tierlog::ev::RETIER, 0, *n as u64, 0);
        self.stats.tier1_retier += 1;
        if fix {
            unsafe { (*tier_rec(&self.slots, id).add(5)).fetch_or(RETIER_FIX, Ordering::Relaxed) };
        }
        churn_queued(id);
        tier_push(id, Q_RETIER, 0);
    }
}

// ---- counted tier (PGO; modelled on the CLR's tiered PGO, TieredPGO_InstrumentOnlyHotCode)
//
// Opt-in (RELAX_PGO=1). Baseline and O1 code count only calls (count stubs) and loop iterations
// (loop counters). A slot that turns hot (its count stub's call rate or the loop counter) gets ONE
// counted build first: its O1 code from the O3 input RIR plus a counter per block
// (profile::instrument), built and installed by the O3 worker. A slot whose code is O3 already
// (O3 baseline: precompiled, or stored by an earlier session) never goes back to O1: only a
// much hotter one (PGO_O3_RISE) is counted, its counters compiled through the O3 pipeline, at
// most PGO_O3_SLOTS at a time. Once that code has run long enough (pgo_poll) the slot is queued
// for O3, whose input blocks take the counts 1:1; the passes carry them (Block::count) to the
// profile-driven block layout and the register allocator's block weights. Counts live in this
// process only (no profile files).

/// The counted tier runs when PGO is opted into (RELAX_PGO=1) and block frequencies are on, and
/// in a wasm export's trace run: a W32 web program (codegen web32.rs) addresses only its window,
/// its block counters live there (web32::alloc_counters), and the export's O3 bodies are built
/// from the trace's counts.
pub(super) fn pgo_on(options: &crate::options::Options) -> bool {
    !options.no_block_freq && (options.pgo || crate::wasm_export::enabled())
}

/// An O3-origin slot (is_o3_baseline) is counted only when its queued rate holds this many times
/// the O3 threshold's cost (rate_cost): its code is optimised already, so only a genuinely hot
/// one pays for a counted window and a second O3 build. Under it the slot keeps its O3 code.
pub(super) const PGO_O3_RISE: u64 = 64;

/// O3-origin slots in PGO at once (counting, or queued and building their profiled O3): the rest
/// keep their O3 code and are asked again when they next turn hot. Their builds take at most
/// this many of the background O3 workers.
pub(super) const PGO_O3_SLOTS: usize = 2;

/// Whether a hot O3-origin slot queued at `rate` (why: its queue reason) is over PGO_O3_RISE.
pub(super) fn o3_pgo_hot(why: u8, rate: u64, threshold: u64) -> bool {
    rate_cost(why, rate) >= threshold.saturating_mul(PGO_O3_RISE)
}

/// O3-origin slots in PGO now: an open counting window (not parked) or a profiled O3 build queued
/// or running (unit read; the profiled O3 install clears is_o3_baseline).
pub(super) fn o3_pgo_slots(u: &Unit) -> usize {
    let o3 = |id: u32| (id as usize) < u.fns.len() && u.fns[id as usize].is_o3_baseline(Ordering::Acquire);
    let counting = COUNTING.lock().unwrap_or_else(|e| e.into_inner()).iter().filter(|e| !e.parked && o3(e.id)).count();
    counting + PROFILED_HEAT.lock().unwrap_or_else(|e| e.into_inner()).iter().filter(|e| o3(e.id)).count()
}

/// O3 code of a counted body: blocks in profile order, then the counts' frequencies.
pub(super) fn counted_freqs(func: &mut relax_backend::rir::Func) -> Option<Vec<f32>> {
    if tier1_trace() {
        let kept = func.blocks.iter().filter(|b| b.count >= 0.0).count();
        eprintln!("O3-counts {}: {} of {} blocks counted after O3", func.name, kept, func.blocks.len());
    }
    let moved = relax_backend::profile::layout(func);
    if tier1_trace() {
        eprintln!("O3-layout {}: {}", func.name, if moved { "reordered" } else { "unchanged" });
    }
    relax_backend::profile::freqs(func).or_else(|| Some(inline_structural_freqs(func)))
}

/// A counted build's window ends after PGO_ENTRIES entries, or PGO_BLOCKS block executions in all
/// (a loop), or PGO_MS once it ran at all, or PGO_IDLE_MS without running; its O3 build is queued
/// when the window shows PGO_MIN_WORK of work per second, else the slot is parked (pgo_poll).
pub(super) const PGO_ENTRIES: u64 = 30;

pub(super) const PGO_BLOCKS: u64 = 100_000;

pub(super) const PGO_MS: u64 = 250;

pub(super) const PGO_IDLE_MS: u64 = 1000;

/// how often the first O3 worker looks at the counting slots while there are any
pub(super) const PGO_POLL: std::time::Duration = std::time::Duration::from_millis(5);

/// A slot running counted code.
pub(super) struct Counting {
    pub(super) id: u32,
    pub(super) counters: &'static [AtomicU64],
    /// instructions per block (the work a block's count stands for)
    pub(super) weights: &'static [u32],
    /// installed at wall_ns
    pub(super) at: u64,
    /// its calls came at a rate that says nothing about its CPU (rt_hot: not within CALL_FAST_NS,
    /// bigger than SMALL_CODE): O3 only once the counts show it working (PGO_MIN_WORK)
    pub(super) lukewarm: bool,
    /// (work, wall_ns) at the start of the current work window (work: effective_work, the bar's)
    pub(super) mark: (u64, u64),
    /// body_work at the same start: the window's own rate in the O3 queue's units (set with `mark`)
    pub(super) mark_body: u64,
    /// a lukewarm slot whose last window showed too little work: it stays in its counted code
    /// (not pending for O3_PROGRESS, looked at on the usual poll)
    pub(super) parked: bool,
    /// a hot loop ran under one of its frames (rt_loop_hot): its window is looked at on the next
    /// poll, parked or not (its own work still decides)
    pub(super) credited: bool,
    /// its own work per second over the window of its last look (0: not looked at yet), what
    /// `why-tier parked` ranks the parked slots by
    pub(super) last: u64,
}

/// A lukewarm slot's counted code goes to O3 once a window of at least PGO_MS shows this many
/// RIR instructions per second of its own code (~0.05% of a core; its callees are not in its counts); a window of PGO_WORK_NS with less parks it.
/// The counted tier's measurement replaces the sampler's CPU samples, which made the same call
/// ("many calls, little CPU: a O3 build would cost more than it saves").
pub(crate) const PGO_MIN_WORK: u64 = 1_000_000;

/// RIR instructions each entry of a counted body stands for besides its blocks' own: the call, the
/// frame and the return a small fn's block counts leave out. Only the park / promote bar
/// (PGO_MIN_WORK) reads it (`effective_work`): the O3 queue's order and the heat charged to the
/// record stay in its blocks' own work (`body_work`), so a small fn called often does not rank
/// above a loop kernel doing more work of its own.
pub(super) const PGO_ENTRY_OVERHEAD: u64 = 24;

/// The work a counted body's counts show: each block's count times its instructions.
#[inline]
pub(super) fn body_work(counters: &[AtomicU64], weights: &[u32]) -> u64 {
    counters.iter().zip(weights).map(|(c, w)| c.load(Ordering::Relaxed).saturating_mul(*w as u64)).fold(0, u64::saturating_add)
}

/// `body_work` plus PGO_ENTRY_OVERHEAD per entry (the entry block's count): what every
/// PGO_MIN_WORK test and its window marks read.
#[inline]
pub(super) fn effective_work(counters: &[AtomicU64], weights: &[u32]) -> u64 {
    work_pair(counters, weights).1
}

/// (body_work, effective_work) from one load of each counter: a window's two marks agree on the
/// entries they count.
#[inline]
pub(super) fn work_pair(counters: &[AtomicU64], weights: &[u32]) -> (u64, u64) {
    let mut body = 0u64;
    let mut entries = 0u64;
    for (i, (c, w)) in counters.iter().zip(weights).enumerate() {
        let n = c.load(Ordering::Relaxed);
        if i == 0 {
            entries = n;
        }
        body = body.saturating_add(n.saturating_mul(*w as u64));
    }
    (body, body.saturating_add(entries.saturating_mul(PGO_ENTRY_OVERHEAD)))
}

/// A final slot's loop chunk at `now` after one at `last`, its run of close chunks (each within
/// final_chunk_gap_of the one before) begun at `start`: (it counts again, the run's start now).
/// Without PGO two close chunks are enough. Under PGO the run must last PGO_WORK_NS, the window a
/// parked slot's work is measured over: a shorter burst is over before its counted build installs,
/// and the window then parks it again. (A large app's warm launches after the bar fix: 133 of 208 counted
/// builds were final slots counted again, most parked again.)
pub(super) fn final_loop_chunk(last: u64, start: u64, now: u64, chunk: u64, pgo: bool) -> (bool, u64) {
    if now.saturating_sub(last) >= final_chunk_gap_of(chunk, pgo) {
        return (false, now);
    }
    (!pgo || now.saturating_sub(start) >= PGO_WORK_NS, start)
}

/// The longest gap between two loop chunks (`chunk` back edges each) of a final slot that makes it
/// count again (rt_loop_hot): the time a chunk takes at the rate its O3 decision needs. That is the
/// O3 threshold's rate, and under PGO the counted window's bar as well (PGO_MIN_WORK insts/s of its
/// own work, WORK_PER_UNIT per back edge, as profiled_heat charges it): a loop under it would only be
/// parked again in its counted code, after a counted build. With the threshold's rate alone (~3x
/// under the PGO bar) a large app's warm launch counted again ~170 slots an earlier run had parked (their
/// verdicts stored and linked final), 2-4 CPU-s of counted builds, each one parked again.
pub(super) fn final_chunk_gap_of(chunk: u64, pgo: bool) -> u64 {
    let at_threshold = (COST_HALF_LIFE_NS / std::f64::consts::LN_2 / LOOP_CHUNK_DIV as f64) as u64;
    if !pgo {
        return at_threshold;
    }
    let at_pgo_bar = (chunk as u128 * WORK_PER_UNIT as u128 * 1_000_000_000 / PGO_MIN_WORK as u128).min(u64::MAX as u128) as u64;
    at_threshold.min(at_pgo_bar)
}

pub(super) const PGO_WORK_NS: u64 = 1_000_000_000;

/// A lukewarm slot's first counted window parks it once it has run this long under PGO_MIN_WORK
/// (a parked slot's later looks come every PGO_WORK_NS).
pub(super) const PGO_FIRST_PARK_NS: u64 = 500_000_000;

/// A lukewarm window that shows this much of its own work (effective_work) and a closed count
/// (PGO_ENTRIES entries or PGO_BLOCKS block runs) goes to O3 before its PGO_MS are over
/// (BURST-EARLY, pgo_poll_at): PGO_MIN_WORK x PGO_MS, so a window shorter than PGO_MS that shows
/// it is over the bar (PGO_MIN_WORK a second) whatever the rest of PGO_MS would bring.
pub(super) const PGO_BURST_WORK: u64 = PGO_MIN_WORK * PGO_MS / 1000;

/// The block runs a counted body's counters show, up to PGO_BLOCKS (the window's end).
#[inline]
pub(super) fn block_sum(counters: &[AtomicU64]) -> u64 {
    let mut sum = 0u64;
    for c in counters {
        sum = sum.saturating_add(c.load(Ordering::Relaxed));
        if sum >= PGO_BLOCKS { break; }
    }
    sum
}

/// The slots parked in their counted code (`why-tier parked`): (slot, its work per second at its
/// last look, over its window so far, ns since that window began).
pub(crate) fn tier_parked(now: u64) -> Vec<(u32, u64, u64, u64)> {
    let g = COUNTING.lock().unwrap_or_else(|e| e.into_inner());
    g.iter()
        .filter(|e| e.parked)
        .map(|e| {
            let work = effective_work(e.counters, e.weights);
            let win = now.saturating_sub(e.mark.1);
            let so_far = ((work - e.mark.0.min(work)) as u128 * 1_000_000_000 / win.max(1) as u128).min(u64::MAX as u128) as u64;
            (e.id, e.last, so_far, win)
        })
        .collect()
}

/// A counting window ended (its slot queued for O3, or parked): the counts snapshot callees take
/// from now on (`Unit::pgo_callee_counts`).
pub(super) fn settle_counts(counters: &'static [AtomicU64]) {
    crate::zone_alloc::kept_with(|| {
        let v: std::sync::Arc<[u64]> = counters.iter().map(|c| c.load(Ordering::Relaxed)).collect();
        SETTLED_COUNTS.lock().unwrap_or_else(|e| e.into_inner()).insert(counters.as_ptr() as usize, v);
    });
}

/// Queues O3 for the counting slots whose window is over (first O3 worker, no lock held).
pub(super) fn pgo_poll() {
    pgo_poll_at(wall_ns());
}

pub(super) fn pgo_poll_at(now: u64) {
    profiled_heat();
    let mut ready: Vec<(u32, u64, &'static [AtomicU64], &'static [u32])> = Vec::new();
    let mut parked_now: Vec<u32> = Vec::new();
    {
        let mut g = COUNTING.lock().unwrap_or_else(|e| e.into_inner());
        if g.is_empty() {
            return;
        }
        g.retain_mut(|e| {
            let ctr = e.counters;
            let entries = ctr.first().map_or(0, |c| c.load(Ordering::Relaxed));
            let el = now.saturating_sub(e.at);
            let rate = (entries as u128 * 1_000_000_000 / el.max(1) as u128).min(u64::MAX as u128) as u64;
            // the O3 queue's order for the slot: the work its counted code did per second of the
            // window, not its entries (a layer kernel entered 50 times a second whose loops run
            // millions of instructions waited behind thousands of small fns: an app's slicer ran
            // counted code for 3-5 s of a cold slice)
            // (in its blocks' own work, body_work: the entries' overhead only moves the bar)
            let body_rate = || (body_work(ctr, e.weights) as u128 * 1_000_000_000 / el.max(1) as u128).min(u64::MAX as u128) as u64;
            let effective_rate = || (effective_work(ctr, e.weights) as u128 * 1_000_000_000 / el.max(1) as u128).min(u64::MAX as u128) as u64;
            if e.lukewarm {
                // (a parked slot is looked at once per PGO_WORK_NS window, one a hot loop ran under
                // at once: its own work decides, not the loop's)
                let win = now.saturating_sub(e.mark.1);
                if win < if e.parked && !e.credited { PGO_WORK_NS } else { PGO_MS * 1_000_000 } {
                    // BURST-EARLY: a window (not parked, or credited) that already shows
                    // PGO_BURST_WORK of its own work and a closed count (PGO_ENTRIES or PGO_BLOCKS)
                    // is over the bar whatever the rest of PGO_MS brings: it goes now
                    let burst = (!e.parked || e.credited)
                        && work_pair(ctr, e.weights).1.saturating_sub(e.mark.0) >= PGO_BURST_WORK
                        && (entries >= PGO_ENTRIES || block_sum(ctr) >= PGO_BLOCKS);
                    if !burst {
                        return true;
                    }
                }
                e.credited = false;
                let (body, eff) = work_pair(ctr, e.weights);
                let per_s = (eff.saturating_sub(e.mark.0) as u128 * 1_000_000_000 / win.max(1) as u128).min(u64::MAX as u128) as u64;
                e.last = per_s;
                if per_s >= PGO_MIN_WORK {
                    // (its queue rate: its blocks' own work over this window, not since its install
                    // or its park, whose counts the window does not cover)
                    let body_per_s = (body.saturating_sub(e.mark_body) as u128 * 1_000_000_000 / win.max(1) as u128).min(u64::MAX as u128) as u64;
                    crate::inspect::tierlog::note(e.id, crate::inspect::tierlog::ev::WINDOW_END, crate::inspect::tierlog::WIN_WORK, rate, 0);
                    settle_counts(e.counters);
                    ready.push((e.id, body_per_s, e.counters, e.weights));
                    return false;
                }
                if win >= if e.parked { PGO_WORK_NS } else { PGO_FIRST_PARK_NS } {
                    e.mark = (eff, now);
                    e.mark_body = body;
                    if !e.parked {
                        e.parked = true;
                        settle_counts(e.counters);
                        parked_now.push(e.id);
                        crate::inspect::tierlog::note(e.id, crate::inspect::tierlog::ev::PARKED, 0, per_s, 0);
                    }
                }
                return true;
            }
            let sum = block_sum(ctr);
            let done = !pgo_hold() && (entries >= PGO_ENTRIES || sum >= PGO_BLOCKS || (sum > 0 && el >= PGO_MS * 1_000_000) || el >= PGO_IDLE_MS * 1_000_000);
            // the window's counts are the evidence: code that did less than PGO_MIN_WORK of its
            // own work per second over it (a startup burst that is over, a slot that went idle)
            // is not built at O3; it stays in its counted code, parked as a lukewarm slot (looked
            // at again every PGO_WORK_NS: real work later still gets its O3 build)
            let per_s = if done { effective_rate() } else { u64::MAX };
            if per_s < PGO_MIN_WORK {
                let (body, eff) = work_pair(ctr, e.weights);
                e.lukewarm = true;
                e.mark = (eff, now);
                e.mark_body = body;
                e.parked = true;
                e.last = per_s;
                settle_counts(e.counters);
                parked_now.push(e.id);
                PGO_PARKED.fetch_add(1, Ordering::Relaxed);
                crate::inspect::tierlog::note(e.id, crate::inspect::tierlog::ev::PARKED, 0, per_s, 0);
                return true;
            }
            if done {
                crate::inspect::tierlog::note(e.id, crate::inspect::tierlog::ev::WINDOW_END, if entries >= PGO_ENTRIES || sum >= PGO_BLOCKS || sum > 0 { crate::inspect::tierlog::WIN_DONE } else { crate::inspect::tierlog::WIN_IDLE }, rate, 0);
                settle_counts(e.counters);
                ready.push((e.id, body_rate(), e.counters, e.weights));
            }
            !done
        });
    }
    if tier1_trace() {
        for id in &parked_now {
            eprintln!("O3c @{:.3} #{} parked in counted code (under {} insts/s)", now as f64 / 1e9, id, PGO_MIN_WORK);
        }
    }
    // the verdict goes into the cache: the next launch installs these slots with their tier final
    let up = TIER_UNIT.load(Ordering::Acquire);
    if !parked_now.is_empty() && !up.is_null() {
        owner::publish(|| unsafe {
            let u = &mut *up;
            if let Some(mut c) = u.cache.take() {
                for &id in &parked_now {
                    if (id as usize) < u.fns.len() {
                        c.record_tier_parked(u, id);
                    }
                }
                u.cache = Some(c);
            }
            // parked in counted code: no O3 entry will be stored, an O2 build is the slot's
            for &id in &parked_now {
                o2_for_cache(up, id);
            }
        });
    }
    for (id, rate, counters, weights) in ready {
        // its counted code runs on until the O3 build: the work its counts show goes into the
        // record, the queue's heat (its order among the builds), a window's worth at the window's
        // rate now and the rest as it comes (profiled_heat). Its pick reads its counts, not the
        // record (profiled_pick_cold)
        let total = body_work(counters, weights);
        let window = rate.saturating_mul(PGO_MS) / 1000;
        let mut work = total.saturating_sub(window);
        if let Some((u, _)) = heat_unit() {
            if (id as usize) < u.fns.len() {
                unsafe {
                    let rec = tier_rec(&u.slots, id);
                    // (as profiled_heat: only a queued slot's record is the queue's heat)
                    if (*rec.add(3)).load(Ordering::Acquire) == T_QUEUED {
                        tier_charge(rec, (total - work) / WORK_PER_UNIT);
                        work = total;
                    }
                }
            }
        }
        crate::zone_alloc::kept_with(|| PROFILED_HEAT.lock().unwrap_or_else(|e| e.into_inner()).push(ProfiledHeat { id, counters, weights, work, queued: (effective_work(counters, weights), now) }));
        tier_push(id, Q_PROFILED, rate);
    }
}

/// A slot queued for its O3 build from its counted code (Q_PROFILED), which runs until that build
/// is installed: its counts so far (work: instructions, as Counting's)
pub(super) struct ProfiledHeat {
    pub(super) id: u32,
    pub(super) counters: &'static [AtomicU64],
    pub(super) weights: &'static [u32],
    pub(super) work: u64,
    /// its counts' effective_work and wall_ns when its window queued it: its pick reads what it
    /// did since against PGO_MIN_WORK (profiled_pick_cold)
    pub(super) queued: (u64, u64),
}

/// RIR instructions of counted work per cost unit (a back edge's; a loop iteration is ~8 instructions)
pub(super) const WORK_PER_UNIT: u64 = 8;

/// how often the counted slots' work is charged to their records
pub(super) const PROFILED_HEAT_NS: u64 = 50_000_000;

/// A profiled entry's pick (o3_pick_cold), in its window's units. pgo_poll_at queued it on a window
/// of at least PGO_MIN_WORK of its own work a second, so it is built unless its counted code went
/// cold while it waited: PGO_WORK_NS or more in the queue with less than PGO_MIN_WORK a second
/// since. Some(work a second since it was queued): cold. (The pick read the record against the O3
/// threshold: a window at the bar charges about a quarter of it, so such a slot left at its pick,
/// parked, and its next window queued it again, for good -- a CAD session's slot went round 106
/// times in 200 s and never reached O3.)
pub(super) fn profiled_pick_cold(id: u32, now: u64) -> Option<u64> {
    let g = PROFILED_HEAT.lock().unwrap_or_else(|e| e.into_inner());
    let e = g.iter().find(|e| e.id == id)?;
    let waited = now.saturating_sub(e.queued.1);
    if waited < PGO_WORK_NS {
        return None;
    }
    let work = effective_work(e.counters, e.weights);
    let per_s = (work.saturating_sub(e.queued.0) as u128 * 1_000_000_000 / waited as u128).min(u64::MAX as u128) as u64;
    (per_s < PGO_MIN_WORK).then_some(per_s)
}

pub(super) fn profiled_left(id: u32) {
    crate::zone_alloc::kept_with(|| {
        let mut g = PROFILED_LEFT.lock().unwrap_or_else(|e| e.into_inner());
        g.0 += 1;
        *g.1.get_or_insert_with(HashMap::new).entry(id).or_default() += 1;
    });
}

/// (profiled entries that left at their pick, slots that left once, slots that left more often)
pub(crate) fn profiled_left_counts() -> (u64, usize, usize) {
    let g = PROFILED_LEFT.lock().unwrap_or_else(|e| e.into_inner());
    let once = g.1.iter().flatten().filter(|e| *e.1 == 1).count();
    (g.0, once, g.1.as_ref().map_or(0, |m| m.len()) - once)
}

/// A profiled slot whose code went cold before its O3 build (o3_pick_cold): its counted code stays,
/// and its window is parked as a lukewarm one's, looked at every PGO_WORK_NS (pgo_poll), which
/// queues it again once its counts show the work. False: its counters are no longer listed.
pub(super) fn pgo_park_profiled(id: u32) -> bool {
    let e = {
        let mut g = PROFILED_HEAT.lock().unwrap_or_else(|e| e.into_inner());
        let Some(i) = g.iter().position(|e| e.id == id) else { return false };
        g.swap_remove(i)
    };
    let (body, eff) = work_pair(e.counters, e.weights);
    let now = wall_ns();
    crate::zone_alloc::kept_with(|| {
        COUNTING.lock().unwrap_or_else(|e| e.into_inner()).push(Counting { id, counters: e.counters, weights: e.weights, at: now, lukewarm: true, mark: (eff, now), mark_body: body, parked: true, credited: false, last: 0 });
    });
    true
}

/// A hot loop ran under a frame of slot `id` (rt_loop_hot, no unit lock): true if `id` is a
/// lukewarm counting slot, whose window, with `credit`, is looked at on the next poll. A program
/// thread never waits on the lock (rule I-CALL): busy, no credit (the walk stops there; the next
/// run-out looks again).
pub(super) fn pgo_credit(id: u32, credit: bool) -> bool {
    let Ok(mut g) = COUNTING.try_lock() else { return false };
    match g.iter_mut().find(|e| e.id == id && e.lukewarm) {
        Some(e) => {
            e.credited |= credit;
            true
        }
        None => false,
    }
}

/// `makepad live`'s settle (RELAX_LIVE_SETTLE): the O3 work for the code that ran so far
/// is done. No O3 build is queued, running or held for the startup, no counting window is open
/// (RELAX_O3_PROGRESS's pending count is 0), and no O3 build waits for a verdict, its own or
/// that of a callee it left out unverified (UNVERIFIED_LEFT: built again once that is verified).
pub(crate) fn o3_settled(u: &Unit) -> bool {
    let key = u as *const Unit as usize;
    queue::counts()[2] + TIER_ACTIVE.lock().map_or(0, |a| a.len()) + usize::from(startup_holds_tier1()) == 0
        && !pgo_counting()
        && AWAIT_VERDICT.lock().map_or(true, |a| a.is_empty())
        && !UNVERIFIED_LEFT.lock().map_or(false, |l| l.iter().any(|x| x.0 == key))
}

/// Some slot's counting window is open (parked slots are not waited for).
pub(super) fn pgo_counting() -> bool {
    COUNTING.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|e| !e.parked)
}

/// The counting entries of slots whose counted code is gone (patched, rebuilt): dropped (unit read).
pub(super) fn pgo_forget(u: &Unit) {
    COUNTING.lock().unwrap_or_else(|e| e.into_inner()).retain(|e| !e.parked || u.frequency_profiles.contains_key(&e.id));
}

/// The owner class of tier-up's own requests: background work, served behind the program's
/// requests (a UI thread never waits behind it); a foreground thread's own O3 build keeps the
/// program class (it would otherwise wait behind speculative work).
pub(super) fn tier_root_class() -> owner::Class {
    if owner::foreground_thread() { owner::Class::Program } else { owner::Class::Background }
}

/// A prelinked counter can turn hot while its function still has no frontend identity.
/// Materialize before acquiring a front read or starting any snapshot publish.
pub(super) unsafe fn materialize_tier_root(up: *mut Unit, id: u32) -> bool {
    let gate = &(*up).hydrate;
    if gate.pool_bridge().is_none() { return true; }
    if !gate.is_ready() || id as usize >= (&*up).fns.len() { return false; }
    // The front publishes each identity once. A named tier root needs no owner round trip.
    let named = || (&*up).published_slot_key(id).is_some();
    if named() { return true; }
    // CodeDB selection runs only off the owner, before the commit turn.
    if owner::is_owner() { return false; }
    if let Err(e) = Unit::materialize_pool_slots(up, tier_root_class(), &[id], &|| Ok::<_, String>(())) {
        if tier1_trace() { eprintln!("O3 #{id} unavailable: {e}"); }
        return false;
    }
    named()
}

/// Slot `id` turned hot: builds and installs its counted code (O3 worker). False: no counted build
/// for it (not a plain instance, closure or SPEC-V twin, no RIR, already counted, PGO off, an
/// O3-origin slot past PGO_O3_SLOTS, or it failed) -- its O3 build goes ahead now (an O3-origin
/// slot keeps its O3 code, run_o3).
pub(crate) unsafe fn counted_build(up: *mut Unit, id: u32, lukewarm: bool) -> bool {
    let _site = FrontSite::enter(5);
    let session = crate::jit::unit_session(up);
    let options = &session.options;
    if !pgo_on(options) || !materialize_tier_root(up, id) {
        return false;
    }
    let t0 = cpu_ns();
    // a SPEC-V twin too: it runs in its base's place, whose O3 build takes its counts. Its code is
    // unverified for good: baseline RIR calling other twins, which no verified rebuild replaces
    // (its O3 build starts from it too). RELAX_OPT=-twinpgo: not
    let (ctfe, twin, full) = owner::publish(|| {
        let u = &*up;
        let f = &u.fns[id as usize];
        let key = f.key();
        let full = f.is_o3_baseline(Ordering::Acquire) && o3_pgo_slots(u) >= PGO_O3_SLOTS;
        (matches!(key, FnKey::Ctfe(_)), !twin_pgo_off(options) && matches!(key, FnKey::Plain(_)), full)
    });
    if ctfe { return false; }
    if full {
        if tier1_trace() { eprintln!("O3c-refused #{id}: {PGO_O3_SLOTS} O3-origin slots in PGO already"); }
        return false;
    }
    let fresh_mode = if twin { RirMode::Tier0 } else { RirMode::Normal };
    let to_upgrade = |r: &relax_backend::rir::Func| !twin && upgradable(r);
    // code linked from the disk cache has no RIR: its front end runs here first, off the unit,
    // as compile_tier1 does it (so warm launches count too)
    let needs_rir = |up: *mut Unit| {
        let f = &(&*up).fns[id as usize];
        f.is_compiled() && f.meta().rir.is_none() && f.meta().build_err.is_none() && !f.is_building()
    };
    let (needs, front) = owner::publish(|| refront_settled(up, id, needs_rir(up)));
    if needs && !owner::is_owner() {
        while !tier1_workers_ready() {
            job_sleep(TIER1_POLL);
        }
        prefront_slot(&front, id);
    }
    // its O1 build (or the upgrade of baseline RIR it starts from) here, not in the take
    if !owner::is_owner() {
        let mode = owner::publish(|| if needs_rir(up) { Some(fresh_mode) } else { (&*up).fns[id as usize].meta().rir.as_ref().is_some_and(|r| to_upgrade(r)).then_some(RirMode::Normal) });
        if let Some(m) = mode {
            build_off_owner(up, &[(id, m)]);
        }
        // (GAPX6) a warm-image slot whose RIR the off-owner build gave up on (each round needed
        // new fronts): built on the owner as the O3 snapshot's fallback builds its root (ensure_rir),
        // its fronts made here between rounds. Without it the race's hottest slots (reconcile,
        // View::handle_event, set_uniform, ...) went to O3 with static frequencies every warm
        // launch: no PGO layout, inlining or register weights for the code that runs the most.
        // The O3 build that follows finds the RIR built (no second build).
        let missing = |up: *mut Unit| needs_rir(up) || (&*up).fns[id as usize].meta().rir.as_ref().is_some_and(|r| to_upgrade(r));
        if owner::publish(|| missing(up)) {
            // (a build tree's takes: its inline candidates are built first, off the owner,
            // build_children; the slot's own build is all that is left on the owner)
            let mut tree = Tree::default();
            let epoch = PATCH_EPOCH.load(Ordering::SeqCst);
            for _ in 0..PREFRONT_ROUNDS {
                let tree_ref = &tree;
                let (left, needs) = match owner::publish_or_bail(|| {
                    let _ = owner::take_needs();
                    let _t = TreeTake::enter(tree_ref, &[]);
                    if needs_rir(up) {
                        let _ = build_rir_or_skip(up, id, fresh_mode);
                    } else if (&*up).fns[id as usize].meta().rir.as_ref().is_some_and(|r| to_upgrade(r)) {
                        let _ = build_rir_or_skip(up, id, RirMode::Normal);
                    }
                    (missing(up), owner::take_needs())
                }) {
                    Ok(r) => r,
                    Err(b) if b.what == "build" => {
                        if !build_children(up, &front, epoch, &[], id, &b.builds, &mut tree) {
                            break;
                        }
                        continue;
                    }
                    Err(_) => break,
                };
                if !left || needs.is_empty() {
                    break;
                }
                for s in needs {
                    prefront_slot(&front, s);
                }
            }
        }
    }
    let begin = take_prefronted(&front, None, || {
        let u = &mut *up;
        if !u.o3_allowed(id) {
            return None;
        }
        let f = &u.fns[id as usize];
        if !(twin || matches!(*f.key(), FnKey::Inst(..) | FnKey::Closure(..))) || !f.is_compiled() || f.alias_of().is_some() || f.is_o3(Ordering::Relaxed) || f.meta().build_err.is_some()
            || f.is_building() || f.is_inflight(Ordering::Acquire) || !twin && f.is_unverified(Ordering::Relaxed) || u.profile_of(id).is_some() || u.fns[id as usize].is_instrumented(Ordering::Acquire) {
            if tier1_trace() {
                eprintln!("O3c-refused #{} {}: key {} compiled {} o3 {} err {} building {} inflight {} unverified {} profiled {}", id, f.name(), matches!(*f.key(), FnKey::Inst(..) | FnKey::Closure(..)), f.is_compiled(), f.is_o3(Ordering::Relaxed), f.meta().build_err.is_some(), f.is_building(), f.is_inflight(Ordering::Acquire), f.is_unverified(Ordering::Relaxed), u.profile_of(id).is_some());
            }
            return None;
        }
        // the RIR O3 will start from (normal RIR, as compile_tier1's snapshot upgrades baseline RIR)
        // was built above, off the owner; where that could not be done (a front only the owner
        // could run) the slot is not counted (rule I-PURE: no background O1 build on the owner)
        // and its O3 build goes ahead
        if needs_rir(up) || f.meta().rir.as_ref().is_some_and(|r| to_upgrade(r)) {
            PGO_STATS[3].fetch_add(1, Ordering::Relaxed);
            if tier1_trace() {
                eprintln!("O3c-refused #{} {}: no normal RIR (needs front {}, upgradable {})", id, f.name(), needs_rir(up), f.meta().rir.as_ref().is_some_and(|r| to_upgrade(r)));
            }
            return None;
        }
        let u = &*up;
        let f = &u.fns[id as usize];
        // (a naked fn is its assembly alone: a counter would clobber its argument registers)
        if tier1_trace() && f.meta().rir.as_ref().filter(|r| (twin || !r.plain_calls) && !r.naked && !r.blocks.is_empty()).is_none() {
            eprintln!("O3c-refused #{} {}: rir {} plain_calls {}", id, f.name(), f.meta().rir.is_some(), f.meta().rir.as_ref().is_some_and(|r| r.plain_calls));
        }
        let rir = f.meta().rir.as_ref().filter(|r| (twin || !r.plain_calls) && !r.naked && !r.blocks.is_empty())?.clone();
        let e = &u.env;
        let env = x64::Env { slots: e.slots, tls_key: e.tls_key, tls_slow: e.tls_slow, resume: e.resume, opt_regs: true, syms: e.syms, sym_class: e.sym_class, near: e.near };
        Some((rir, env, u.opt.fold, u.opt.layout, f.is_o3_baseline(Ordering::Acquire), TierTake::capture(u, id)?))
    }).flatten();
    drop(front);
    let Some((rir, env, fold, layout, o3, ticket)) = begin else {
        return false;
    };
    // (an O3-origin slot passed PGO_O3_RISE: its window is never parked as a lukewarm one's)
    let lukewarm = lukewarm && !o3;
    let n = rir.blocks.len();
    // (a W32 program's code reaches only its window: its counters are window words)
    let counters: &'static [AtomicU64] = if relax_codegen::web32::cfg().is_some() {
        unsafe { std::slice::from_raw_parts(crate::web32::alloc_counters(n) as *const AtomicU64, n) }
    } else {
        crate::zone_alloc::kept_with(|| Box::leak((0..n).map(|_| AtomicU64::new(0)).collect::<Vec<_>>().into_boxed_slice()))
    };
    // a record per indirect call (not in unverified code, whose calls go through relax_alias_entry;
    // not where code reaches only a window of memory)
    let ic_keys: Vec<IcKey> = if relax_backend::stats::opt_off(options, "-o3devirt") || twin || rir.plain_calls || relax_codegen::web32::cfg().is_some()
        || owner::publish(|| matches!(*(&*up).fns[id as usize].key(), FnKey::Sandbox(_))) {
        Vec::new()
    } else {
        indirect_sites(&rir).into_iter().map(|x| x.2).collect()
    };
    let ics: &'static [IndirectSiteIc] = if ic_keys.is_empty() {
        &[]
    } else {
        crate::zone_alloc::kept_with(|| Box::leak((0..ic_keys.len()).map(|_| IndirectSiteIc::new()).collect::<Vec<_>>().into_boxed_slice()))
    };
    let ic_helper = (!ics.is_empty()).then(|| owner::publish(|| (&*up).rs.ic_record));
    let built = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _arena = crate::zone_alloc::job("counted codegen", session.runtime.burst_arena);
        let mut func = (*rir).clone();
        let counted = relax_backend::profile::instrument(&mut func, counters.as_ptr() as u64);
        func.verify_after("profile::instrument")?;
        if let Some(helper) = ic_helper {
            ic_instrument(&mut func, &ic_keys, ics, helper);
            func.verify_after("ic_instrument")?;
        }
        if o3 {
            // O3 code counts at O3: the counters go through the O3 pipeline with the body (its
            // callees stay calls to their own O3 code), never back to O1 code. Its RIR's own
            // inline contexts are the front's, as in an O1 counted build; a body the pipeline
            // took in would tie this code to that callee's
            let name = func.name.clone();
            let (func, took) = super::o3_baseline::optimize_alone(options, id, &name, func)?;
            if !took.is_empty() { return Err(format!("the O3 pipeline took in {} other bodies", took.len())); }
            let freq = (!options.no_block_freq).then(|| inline_structural_freqs(&func));
            return compile_for_slots(options, &func, &env, freq.as_deref())
                .map(|c| (copied_out(c), crate::zone_alloc::copy_out(|| counted.clone())));
        }
        let cg = tier0_codegen_rir(options, &func, fold, layout);
        compile_for_slots(options, &cg, &env, None).map(|c| {
            dump_o1(&cg, &c);
            (copied_out(c), crate::zone_alloc::copy_out(|| counted.clone()))
        })
    }));
    let Ok(Ok((c, counted))) = built else {
        PGO_STATS[2].fetch_add(1, Ordering::Relaxed);
        if tier1_trace() {
            eprintln!("O3c-refused #{}: counted codegen failed ({})", id, match &built { Ok(Err(e)) => e.as_str(), _ => "panic" });
        }
        return false;
    };
    let rt = realtime_before_install(up, id, &c.relocs);
    let installed = owner::publish(|| {
        let rt = rt;
        let u = &mut *up;
        let f = &u.fns[id as usize];
        let gate = u.hydrate.clone();
        let Ok(_source) = ticket.pin(u, id, &gate) else { return false };
        if rt.cut || f.is_o3(Ordering::Relaxed)
            || !f.meta().rir.as_ref().is_some_and(|r| std::sync::Arc::ptr_eq(r, &rir)) || u.fns[id as usize].is_instrumented(Ordering::Acquire) {
            return false;
        }
        let nb = if relax_codegen::interp::blob::is_blob(&c.code) { c.code.len() } else { relax_backend::rir::split_unwind_info(&c.code).code_len };
        if !u.link_check(&c.code[..nb], &c.relocs) {
            return false;
        }
        let len = c.code.len();
        match u.install_counted(id, ticket, &c) {
            Ok(a) => {
                if perf_map_on() {
                    perf_map(a, len, &format!("{} [counted]", u.fns[id as usize].name()));
                }
                let profile = crate::zone_alloc::kept_with(|| {
                    let mut pos_blocks: Vec<(u64, u32)> = Vec::new();
                    for (b, blk) in rir.blocks.iter().enumerate().filter(|(b, _)| counted[*b]) {
                        for p in blk.pos.iter().chain(std::iter::once(&blk.term_pos)) {
                            if *p != 0 {
                                pos_blocks.push((*p, b as u32));
                            }
                        }
                    }
                    pos_blocks.sort_unstable();
                    pos_blocks.dedup();
                    FrequencyProfile { rir: std::sync::Arc::as_ptr(&rir) as usize, blocks: n, pos_blocks, counted: counted.clone(), counters, ic_keys: ic_keys.clone(), ics }
                });
                // (callee-first: its O3 entry's rank among equally hot ones)
                if callee_leaf(u, id, &rir) {
                    (*tier_rec(&u.slots, id).add(5)).fetch_or(CALLEE_LEAF, Ordering::Relaxed);
                } else {
                    (*tier_rec(&u.slots, id).add(5)).fetch_and(!CALLEE_LEAF, Ordering::Relaxed);
                }
                crate::zone_alloc::kept_with(|| {
                    u.frequency_profiles.insert(id, profile);
                    let weights: &'static [u32] = Box::leak(rir.blocks.iter().map(|b| b.insts.len() as u32 + 1).collect::<Vec<_>>().into_boxed_slice());
                    let at = wall_ns();
                    COUNTING.lock().unwrap_or_else(|e| e.into_inner()).push(Counting { id, counters, weights, at, lukewarm, mark: (0, at), mark_body: 0, parked: false, credited: false, last: 0 });
                });
                // the counted window starts: an idle first worker goes back to its PGO polls
                w0_wake();
                true
            }
            Err(e) => {
                if tier1_trace() { eprintln!("O3c-refused #{id} install: {e}"); }
                false
            }
        }
    });
    if !installed {
        PGO_STATS[2].fetch_add(1, Ordering::Relaxed);
        return false;
    }
    PGO_STATS[0].fetch_add(1, Ordering::Relaxed);
    PGO_STATS[1].fetch_add(cpu_ns() - t0, Ordering::Relaxed);
    if o3 {
        PGO_O3_COUNTED.fetch_add(1, Ordering::Relaxed);
    }
    // `jit spent` keeps the job that made it apart from the O3 builds
    queue::job_counted();
    if tier1_trace() {
        eprintln!("O3c @{:.3} #{} counted build installed ({} blocks, {}, {:.2} ms cpu)", wall_ns() as f64 / 1e9, id, n, if o3 { "O3" } else { "O1" }, (cpu_ns() - t0) as f64 / 1e6);
    }
    true
}

rt_fn! {
/// The count stub's hot path (no unit lock): queue a slot over the threshold (its stub leaves the
/// slot until its O3 pick), fold a queued one's record; continue in the code it counts.
pub(super) fn rt_hot(slot: u64) -> u64 {
    #[cfg(test)]
    pool_tests::HOT_CALLS.fetch_add(1, Ordering::Relaxed);
    let up = TIER_UNIT.load(Ordering::Acquire);
    // SAFETY: the stub holds the tier unit alive through this call.
    let target = hot_target(unsafe { &*up }, slot);
    #[cfg(target_arch = "aarch64")]
    {
        // This continuation can return a newer body than the one the stub
        // counted. Pair its acquire with a receiver ISB, as in the thunk.
        // SAFETY: the stub holds the tier unit alive through this call.
        unsafe {
            if (*up).immutable_dispatch() {
                std::arch::asm!("cbz {target}, 2f", "isb", "2:", target = in(reg) target, options(nostack, preserves_flags));
            }
        }
    }
    target
}
}

fn hot_target(u: &Unit, slot: u64) -> u64 {
    let _z = crate::zone_alloc::compiler();
    let _keep = os::proc::KeepLastError::new();
    unsafe {
        // a forked child on its way to exec queues no tier-up (forkexec.rs): its code runs on
        #[cfg(unix)]
        if crate::forkexec::exec_child() {
            return (*tier_rec(&u.slots, slot as u32).add(1)).load(if u.immutable_dispatch() { Ordering::Acquire } else { Ordering::Relaxed });
        }
        let rec = tier_rec(&u.slots, slot as u32);
        let code = (*rec.add(1)).load(Ordering::Acquire);
        let ready = u.hydrate.is_ready();
        if ready { u.exec_event(slot as u32, "call"); }
        let stub0 = (*rec.add(2)).load(Ordering::Acquire);
        let s = SlotWord::of(&u.slots, slot as u32);
        // from here on atomics only (rule I-CALL)
        let _no_wait = owner::NoWait::enter();
        let (now, wall) = tier_clocks();
        let Some(threshold) = u.tier1.as_ref().map(|t| t.threshold) else { return code };
        let rate = match (*rec.add(3)).load(Ordering::Acquire) {
            T_COUNTING => {
                if (*rec.add(5)).load(Ordering::Relaxed) & LOOP_HOT_AT != 0 {
                    (*rec.add(5)).fetch_and(!LOOP_HOT_AT, Ordering::Relaxed);
                }
                match tier_check(rec, threshold, now, wall) {
                    // A restored body runs on without the front: its record is folded as a
                    // queued one's, and the monitor requests the front its O3 build needs.
                    Some(_) if !ready => {
                        queued_check(rec, threshold, now, wall);
                        u.hydrate.note_hot();
                        return code;
                    }
                    Some(r) => r,
                    None => {
                        let cost = (*rec.add(9)).load(Ordering::Relaxed);
                        if ready && cost >= threshold / BASE_O2_DIV && (*rec.add(5)).load(Ordering::Relaxed) & WARM_CONFIRM_MASK == 0 {
                            note_slow_base(u, slot as u32);
                        }
                        crate::inspect::tierlog::note(slot as u32, crate::inspect::tierlog::ev::CHECK, 0, cost, code);
                        return code;
                    }
                }
            }
            T_QUEUED => {
                queued_check(rec, threshold, now, wall);
                note_ui_path(rec);
                return code;
            }
            _ => {
                // 0, T_REARMING, T_FINAL, or a transient token: never fall through to
                // queue_counting without tier_check and never return a count stub.
                return (*rec.add(1)).load(Ordering::Acquire);
            }
        };
        let why = if (*rec.add(5)).load(Ordering::Relaxed) & LOOP_CHARGED != 0 { Q_LOOP } else { Q_CALLS };
        if !queue_counting(u, slot as u32, rec, why, rate) {
            return (*rec.add(1)).load(Ordering::Acquire);
        }
        // Return newer installed code from `SlotWord` (e.g. O3) only if confirmed non-stub.
        let w = s.load(Ordering::SeqCst);
        let st = (*rec.add(3)).load(Ordering::SeqCst);
        let w2 = s.load(Ordering::SeqCst);
        if st == T_QUEUED && w == w2 && w != stub0 && w != (*rec.add(2)).load(Ordering::Acquire) {
            w
        } else {
            (*rec.add(1)).load(Ordering::Acquire)
        }
    }
}

/// A queued slot's cost check (rt_hot: a call that ran in its count stub as the slot was
/// queued): the record is folded and its budget refilled, as a counting slot's under the
/// threshold. A newer check that raced it stands (tier_check's rule).
pub(super) unsafe fn queued_check(rec: *const AtomicU64, threshold: u64, now: u64, wall: u64) {
    if (*rec.add(12)).load(Ordering::Acquire) >= wall {
        return;
    }
    let (cost, _) = tier_cost_now(rec, threshold, now);
    tier_record_check(rec, threshold, cost, now, wall);
}

/// The reason a counting slot is queued for: a rebuild that left at its pick to count again
/// (RETIER_WAIT) is queued as that rebuild, and built at its pick (PICK_RECOUNTED).
pub(super) unsafe fn queued_as(rec: *const AtomicU64, why: u8) -> u8 {
    if (*rec.add(5)).fetch_and(!RETIER_WAIT, Ordering::Relaxed) & RETIER_WAIT != 0 {
        Q_RETIER
    } else {
        why
    }
}

/// Slot `id`'s queued rebuild is for correctness (RETIER_FIX): the queue holds it back for no
/// other ask. Atomics (called under the queue's lock).
pub(super) fn retier_for_correctness(id: u32) -> bool {
    let up = TIER_UNIT.load(Ordering::Acquire);
    if up.is_null() {
        return false;
    }
    unsafe {
        let u = &*up;
        (id as usize) < u.fns.len() && (*tier_rec(&u.slots, id).add(5)).load(Ordering::Relaxed) & RETIER_FIX != 0
    }
}

/// A rebuild left at its pick counts again as that rebuild (RETIER_WAIT, its count stub in the
/// slot): another ask for it (Unit::retier, not for correctness) is the same rebuild, queued by
/// its count stub once its code runs. Not pushed, and an entry already queued for it leaves at its
/// pick (o3_pick_cold): its pick found the slot counting, not queued, and built it cold (a warm
/// launch: a 300 KB draw build, 7 s CPU, on code that had stopped, from a second ask queued
/// before the first left).
pub(super) unsafe fn retier_waiting(rec: *const AtomicU64) -> bool {
    (*rec.add(5)).load(Ordering::Relaxed) & RETIER_WAIT != 0 && (*rec.add(3)).load(Ordering::Acquire) == T_COUNTING
}

/// Records the cost slot record `rec` is queued with: from here it only decays (and takes what
/// its loops still charge), so its pick reads the wait against it (calls_wait_forgiven). Left as
/// the check found it, the cost spent before the queueing read as spread over the whole wait.
pub(super) unsafe fn record_queued_cost(rec: *const AtomicU64, threshold: u64, now: u64, wall: u64) {
    let (cost, _) = tier_cost_now(rec, threshold, now);
    tier_record_check(rec, threshold, cost, now, wall);
}

/// Counting slot `id` (record `rec`) is queued for its O3 build, `why` at cost rate `rate`: by a
/// call (rt_hot) or from inside its loop (rt_loop_hot). Its count stub leaves the slot: its calls
/// go straight to its code while it waits, and its O3 pick decides from what still charges the
/// record (o3_pick_cold). It goes T_COUNTING -> T_QUEUED onto TIER_INBOX without a lock (rule
/// I-CALL: the rate in the record, published by the push's release); the workers move it into the
/// common queue. False: it was no longer counting (another thread queued it).
pub(super) unsafe fn queue_counting(u: &Unit, id: u32, rec: *const AtomicU64, why: u8, rate: u64) -> bool {
    let tok = next_queue_tok();
    debug_assert!(is_queueing_tok(tok));
    // 1. Claim exclusive transition rights `T_COUNTING -> tok` (synchronizes-with the
    //    `rec[3].store(T_COUNTING, SeqCst)` that published `(rec[1], rec[2], SlotWord)`).
    if (*rec.add(3)).compare_exchange(T_COUNTING, tok, Ordering::SeqCst, Ordering::SeqCst).is_err() {
        return false;
    }
    // 2. Load `(code, stub)` and verify our unique `tok` is still intact (zero ABA across patches).
    let code = (*rec.add(1)).load(Ordering::Acquire);
    let stub = (*rec.add(2)).load(Ordering::Acquire);
    if (*rec.add(3)).load(Ordering::SeqCst) != tok {
        return false;
    }
    // 3. Strip OUR stub BEFORE committing `T_QUEUED`. Every arm/rearm allocates a unique stub
    //    address (`code_bump` / `interp::count_entry`), so a racing live patch leaves `SlotWord`
    //    at `new_code` or `new_stub` (!= `stub`) and this CAS fails harmlessly.
    let _ = SlotWord::of(&u.slots, id).compare_exchange(stub, code, Ordering::SeqCst, Ordering::SeqCst);
    // 4. Snapshot queued metadata while `rec[3] == tok` (mutually exclusive with `o3_pick_cold`),
    //    then commit `tok -> T_QUEUED`. If a live patch invalidated `tok`, bail without touching
    //    `TIER_QUEUED` or `TIER_INBOX`.
    if (*rec.add(3)).load(Ordering::SeqCst) != tok {
        return false;
    }
    let why = queued_as(rec, why);
    if let Some(t) = &u.tier1 {
        let (now, wall) = tier_clocks();
        record_queued_cost(rec, t.threshold, now, wall);
    }
    note_ui_path(rec);
    if (*rec.add(3)).compare_exchange(tok, T_QUEUED, Ordering::SeqCst, Ordering::SeqCst).is_err() {
        return false;
    }
    TIER_QUEUED.fetch_add(1, Ordering::Relaxed);
    crate::inspect::tierlog::note(id, crate::inspect::tierlog::ev::QUEUE, why, rate, code);
    // Skip stale push if a patch already reset `T_QUEUED`; even if another caller re-entered
    // `T_QUEUED`, `INBOX_QUEUED` in `tier_inbox_push` strictly deduplicates `TIER_INBOX`.
    if (*rec.add(3)).load(Ordering::Acquire) == T_QUEUED {
        tier_inbox_push(rec, id, why, rate);
        queue::start();
    }
    true
}

#[derive(Clone, Copy)]
struct LazyO3 {
    start: u64,
    foreground: bool,
}

#[derive(Clone, Copy)]
struct FirstInputs {
    workers: usize,
    demand: Option<LazyO3>,
    // A guarded publish cannot evaluate an initializer. A retry can
    // take the snapshot in a regular owner call, then return to the worker.
    take: Option<owner::Class>,
}

impl FirstInputs {
    const fn new(workers: usize) -> Self {
        Self { workers, demand: None, take: None }
    }
}

thread_local! {
    static O3_INPUT_WORKERS: std::cell::Cell<FirstInputs> = const { std::cell::Cell::new(FirstInputs::new(0)) };

    /// DIRECT-O3 for the O3 build this thread runs (run_o3 around compile_tier1, DirectO3In):
    /// with no counted build's counts, it takes static_heat_counts. Read on the building thread
    /// before its publishes (they may run on the owner).
    /// None outside the worker (explicit O3, inspect and export).
    static DIRECT_O3: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

pub(super) fn o3_input_workers() -> usize {
    O3_INPUT_WORKERS.get().workers
}

pub(super) struct O3Inputs(FirstInputs);

impl O3Inputs {
    pub(super) fn enter(workers: usize) -> Self {
        Self(O3_INPUT_WORKERS.replace(FirstInputs::new(workers)))
    }

    pub(super) fn owner_take(class: owner::Class) -> Self {
        Self(O3_INPUT_WORKERS.replace(FirstInputs { take: Some(class), ..FirstInputs::new(1) }))
    }

    pub(super) fn demand(session: &crate::Session, start: u64, foreground: bool, retry: bool) -> Self {
        // A prewarm worker has its own share of the pool already.
        let workers = if retry { 0 } else if foreground {
            let budget = session.runtime.parse_jobs.min(makepad_cpu_budget::cores() as usize);
            let requests = DEMAND_COMPILES.load(Ordering::Relaxed) as usize;
            (budget / requests.max(1)).max(1)
        } else { 1 };
        Self(O3_INPUT_WORKERS.replace(FirstInputs {
            workers,
            demand: Some(LazyO3 { start, foreground }),
            take: retry.then_some(owner::Class::Program),
        }))
    }
}

impl Drop for O3Inputs {
    fn drop(&mut self) {
        O3_INPUT_WORKERS.set(self.0);
    }
}

#[cfg(test)]
pub(super) static O3_INPUT_JOBS: AtomicU64 = AtomicU64::new(0);

/// A narrow frontier can use the rest of the compiler pool for independent
/// fronts and optimizations. Publish in walk order and return each worker's
/// constant dependencies to the requesting build. The caller holds the job pin.
fn o3_batches<T: Send, R: Send>(items: Vec<T>, width: usize, run: impl Fn(Vec<T>) -> Vec<R> + Sync) -> Vec<R> {
    if width <= 1 || items.len() < 8 {
        return run(items);
    }
    let size = items.len().div_ceil(width);
    let mut items = items.into_iter();
    crate::pool::scope(|scope| {
        let mut jobs = Vec::new();
        let run = &run;
        while items.len() > size {
            let batch = items.by_ref().take(size).collect();
            jobs.push(scope.spawn(move || {
                #[cfg(test)]
                O3_INPUT_JOBS.fetch_add(1, Ordering::Relaxed);
                let _zone = crate::zone_alloc::compiler();
                let _site = FrontSite::enter(7);
                let _inputs = O3Inputs::enter(1);
                let _wants = BuildWants::on();
                let result = run(batch);
                (result, BuildWants::noted())
            }));
        }
        let last = run(items.collect());
        let mut all = Vec::new();
        for job in jobs {
            let (result, wants) = job.join().unwrap_or_else(|p| std::panic::resume_unwind(p));
            all.extend(result);
            if !wants.is_empty() {
                BUILD_WANTS.with(|b| if let Some(v) = b.borrow_mut().as_mut() { v.extend(wants); });
            }
        }
        all.extend(last);
        all
    })
}

/// DIRECT_O3 set for one build, restored after.
pub(super) struct DirectO3In(Option<bool>);

impl DirectO3In {
    pub(super) fn set(on: bool) -> DirectO3In {
        DirectO3In(DIRECT_O3.with(|c| c.replace(Some(on))))
    }
}

impl Drop for DirectO3In {
    fn drop(&mut self) {
        let _ = DIRECT_O3.try_with(|c| c.set(self.0));
    }
}

/// Slot `id` may skip its counted build (DIRECT-O3): PGO on, an instance or closure (not a SPEC-V
/// twin) whose RIR is at hand (normal, not naked, not calling twins) and whose StaticHeat is
/// direct_o3. Its RIR is read in a publish and classified outside it.
pub(super) unsafe fn direct_o3_shape(up: *mut Unit, id: u32) -> bool {
    let session = crate::jit::unit_session(up);
    if !pgo_on(&session.options) || session.options.no_block_freq {
        return false;
    }
    let rir = owner::publish(|| {
        let u = &*up;
        if id as usize >= u.fns.len() {
            return None;
        }
        let f = &u.fns[id as usize];
        if !matches!(*f.key(), FnKey::Inst(..) | FnKey::Closure(..)) || f.is_o3(Ordering::Relaxed) {
            return None;
        }
        f.meta().rir.as_ref().filter(|r| !r.naked && !r.plain_calls && !r.blocks.is_empty() && !upgradable(r)).cloned()
    });
    rir.is_some_and(|r| classify_static_heat(&r).direct_o3())
}

/// A call-hot core leaf whose installed body already fits in 32 bytes and uses no frame.
/// The queue normally took the count stub out before this pick. Check both the record and
/// the current dispatch word under the owner so a replacement keeps its own target.
unsafe fn finalize_queued_leaf(u: &Unit, id: u32) -> bool {
    use relax_backend::rir::{Inst, Term};
    let f = &u.fns[id as usize];
    // (an interpreter blob is no native leaf: FRAMES records only native installs)
    if u.immutable_dispatch() && f.is_o3_baseline(Ordering::Acquire) { return false; }
    if u.prog.session.options.no_codegen || !(1..=32).contains(&f.code_len) || !f.is_compiled() || f.is_o3(Ordering::Relaxed)
        || f.is_unverified(Ordering::Relaxed) || f.alias_of().is_some() || u.forward_of(id).is_some()
        || !matches!(f.key(), FnKey::Inst(d, _) if u.prog.def(*d).krate == u.core_crate) {
        return false;
    }
    let Some(r) = &f.meta().rir else { return false };
    let [block] = r.blocks.as_slice() else { return false };
    if r.plain_calls || r.naked || !r.slots.is_empty() || !matches!(block.term, Term::Ret(_))
        || block.insts.iter().any(|i| matches!(i, Inst::Call(..)))
        || !FRAMES.lock().unwrap_or_else(|e| e.into_inner()).get(id as usize).is_some_and(|frame| frame.0 == 0) {
        return false;
    }
    let rec = tier_rec(&u.slots, id);
    let code = (*rec.add(1)).load(Ordering::Acquire);
    let stub = (*rec.add(2)).load(Ordering::Acquire);
    let slot = SlotWord::of(&u.slots, id);
    let word = slot.load(Ordering::SeqCst);
    if code == 0 || code != f.code || (word != code && word != stub)
        || (*rec.add(3)).compare_exchange(T_QUEUED, T_REARMING, Ordering::SeqCst, Ordering::SeqCst).is_err() {
        return false;
    }
    let _ = slot.compare_exchange(stub, code, Ordering::SeqCst, Ordering::SeqCst);
    FINAL_SLOTS.fetch_add(1, Ordering::Relaxed);
    (*rec.add(3)).store(T_FINAL, Ordering::SeqCst);
    u.propagate_aliases(id, slot.load(Ordering::SeqCst));
    true
}

pub(super) fn run_o3(entry: (u32, u8, u64, u64)) {
        let (id, why, queued_at, rate) = entry;
        let up = TIER_UNIT.load(Ordering::Acquire);
        if up.is_null() || TIER_STOP.load(Ordering::SeqCst) { return; }
        let baseline = unsafe { (&*up).fns[id as usize].is_o3_baseline(Ordering::Acquire) };
        // A marked build or an inlining opportunity cannot improve an existing baseline
        // without a profile. Check before the pick consumes a correctness repair flag.
        if baseline && (why == Q_MARKED || why == Q_RETIER && unsafe {
            (*tier_rec(&(&*up).slots, id).add(5)).load(Ordering::Relaxed) & RETIER_FIX == 0
        }) {
            return;
        }
        // Nor can its calls or loops: only its profile. Without PGO (RELAX_PGO=1), or under
        // PGO_O3_RISE, a hot baseline keeps its O3 code (no build, no counted window, no owner work)
        if baseline && queued_hot(why) && unsafe {
            let threshold = (&*up).tier1.as_ref().map_or(0, |t| t.threshold);
            !pgo_on(&crate::jit::unit_session(up).options) || !o3_pgo_hot(why, rate, threshold)
        } {
            crate::inspect::tierlog::note(id, crate::inspect::tierlog::ev::O3_REFUSED, crate::inspect::tierlog::REFUSE_O3_KEPT, rate, 0);
            return;
        }
        // code that no longer runs at the threshold's rate leaves here, unbuilt
        if o3_pick_cold(entry) { return; }
        crate::inspect::tierlog::note(id, crate::inspect::tierlog::ev::POP, why, wall_ns().saturating_sub(queued_at), 0);
        crate::inspect::tierlog::drain();
        if tier1_trace() {
            crate::zone_alloc::kept_with(|| TRACE_WHY.lock().unwrap().insert(id, (why, queued_at)));
            eprintln!("O3p @{:.6} #{} worker={} phase=popped ready={} startup={} last_compile={:.6} demand={} last_demand={:.6}", wall_ns() as f64 / 1e9, id, 0, tier1_workers_ready(), STARTUP_COMPILES.load(Ordering::SeqCst), COMPILE_LAST.load(Ordering::SeqCst) as f64 / 1e9, DEMAND_COMPILES.load(Ordering::SeqCst), DEMAND_LAST.load(Ordering::SeqCst) as f64 / 1e9);
        }
        // (a lean code window takes no O3 code: Unit::code_lean)
        if unsafe { (*up).lean_now() } {
            return;
        }
        let _job = compile_job();
        // DIRECT-O3: its counted build skipped, its O3 build takes block counts from its structure
        let mut direct = false;
        if queued_hot(why) {
            let finalized = owner::publish(|| unsafe {
                if why == Q_CALLS && finalize_queued_leaf(&*up, id) {
                    let u = &mut *up;
                    if let Some(mut c) = (!u.immutable_dispatch()).then(|| u.cache.take()).flatten() {
                        if (id as usize) < u.fns.len() {
                            c.record_tier_parked(u, id);
                        }
                        u.cache = Some(c);
                    }
                    // final: an O2 build queued for it before (note_slow_base) would be wasted
                    o2_cancel(up, id);
                    return true;
                }
                mark_hot(up, id);
                // taken for its build: its queued verdict
                record_queued(up, id, rate);
                false
            });
            if finalized { return; }
            // a threshold's cost that came slower than CALL_FAST_NS into code bigger than SMALL_CODE:
            // lukewarm until its counts show the work (a hot loop under it queues it as Q_LOOP instead)
            let lukewarm = why != Q_LOOP && unsafe {
                let u = &*up;
                let threshold = u.tier1.as_ref().map_or(0, |t| t.threshold);
                (rate as u128) * (CALL_FAST_NS as u128) < (threshold as u128) * 1_000_000_000
                    && (*tier_rec(&u.slots, id).add(5)).load(Ordering::Relaxed) & CODE_BYTES > SMALL_CODE
            };
            // queued from inside its running loop (LOOP_HOT_AT kept, rt_loop_hot): no counted build.
            // Only its next call would run that code, and the window would park a slot whose work
            // stays in the frame it entered with; its O3 build goes ahead now, stored for the next
            // launch to link
            let in_loop = !baseline && why == Q_LOOP && unsafe { (*tier_rec(&(&*up).slots, id).add(5)).load(Ordering::Acquire) & LOOP_HOT_AT != 0 };
            if in_loop && tier1_trace() {
                eprintln!("O3c #{} queued from inside its loop: no counted build", id);
            }
            // DIRECT-O3: a straight-line body or one small loop kernel with no indirect call
            // (StaticHeat::direct_o3), hot by its calls or queued by its loop: a counted build
            // would show nothing its structure does not, so its O3 build goes ahead now, with
            // block counts from that structure (static_heat_counts). A lukewarm slot's counted
            // build still proves its work first.
            direct = !baseline && !in_loop && (!lukewarm || why == Q_LOOP) && unsafe { direct_o3_shape(up, id) };
            if direct && tier1_trace() {
                eprintln!("O3c #{} direct to O3: no counted build (static heat)", id);
            }
            // PGO: its counted build first; the O3 build follows once that code has run
            if !in_loop && !direct && unsafe { counted_build(up, id, lukewarm) } {
                o2_cancel(up, id);
                // (a baseline's counted code is O3: counted_build)
                crate::inspect::tierlog::note(id, crate::inspect::tierlog::ev::COUNTED, if baseline { 2 } else { lukewarm as u8 }, 0, 0);
                return;
            }
        }
        // A baseline already has the static optimisations. Neither a refused counted
        // build nor an empty counting window warrants another static O3 build.
        if baseline && queued_hot(why) && !owner::publish(|| unsafe {
            let u = &*up;
            if let Some(p) = u.profile_of(id) {
                return p.counters.iter().any(|c| c.load(Ordering::Relaxed) != 0);
            }
            if pgo_on(&u.prog.session.options) { count_again_now(up, id); }
            false
        }) {
            return;
        }
        // a counted slot patched (or rebuilt) since: its profile is gone, so is this build
        if why == Q_PROFILED && !owner::publish(|| unsafe {
            (&*up).frequency_profiles.get(&id).is_some_and(|p| !baseline || p.counters.iter().any(|c| c.load(Ordering::Relaxed) != 0))
        }) {
            crate::inspect::tierlog::note(id, crate::inspect::tierlog::ev::O3_REFUSED, crate::inspect::tierlog::REFUSE_PROFILE_GONE, 0, 0);
            return;
        }
        o2_cancel(up, id);
        let _active = tier1_stats_on().then(|| Tier1Active::new(queued_at));
        // a panic escaping the build (snapshot, install: outside its own catch_unwind) ended
        // this thread holding the unit lock: every lazy compile then waited for a thread that
        // was gone (`makepad check makepad-example-uizoo` hung ~1 run in 20-50; the panic was
        // silent: build_rir's hook)
        let r = {
            let _direct = DirectO3In::set(direct);
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe { compile_tier1(up, id) }))
        };
        if tier1_trace() {
            let name = owner::publish(|| unsafe { (&*up).fns[id as usize].name().to_string() });
            eprintln!("O3 done #{} ({}) {}: {}", id, Q_WHY.get(why as usize).copied().unwrap_or("?"), name, match &r { Ok(true) => "installed", Ok(false) => "dropped", Err(_) => "panicked" });
        }
        if let Err(p) = r {
            // a build that gave way (preempted, the owner busy) is control flow, not a panic
            let (msg, bail) = panic_payload(&*p);
            if !bail {
                crate::inspect::tierlog::note(id, crate::inspect::tierlog::ev::O3_PANIC, 0, 0, 0);
                let n = TIER1_PANICS.fetch_add(1, Ordering::Relaxed);
                if n < 3 {
                    eprintln!("relax: O3 build of slot {} panicked: {} -- O3 dropped for it", id, msg);
                }
            }
        }
}

/// Hash of a RIR dump without fn slot numbers, symbol ids and host addresses, its virtual
/// registers numbered by first appearance (two lowerings of one body can number them differently,
/// e.g. core::heap::from_size_align: an O1 build's and an O2 front's). RELAX_PREP_VERIFY
/// compares two preparations of one body with it.
pub(super) fn rir_norm_hash(rir: &relax_backend::rir::Func) -> u64 {
    let d = rir.dump();
    // Closure display names include the parent's process-local slot ("{closure#n}@slot"),
    // which is not a code input.
    let d = d.find(" params ").map_or(d.as_str(), |i| &d[i..]);
    let b = d.as_bytes();
    let mut norm: Vec<u8> = Vec::with_capacity(b.len());
    let mut vregs: HashMap<u64, u64> = HashMap::new();
    let mut fn_addr = false;
    let mut i = 0;
    while i < b.len() {
        // VReg(n): numbered by first appearance
        if b[i..].starts_with(b"VReg(") {
            norm.extend_from_slice(b"VReg(");
            i += 5;
            let mut n = 0u64;
            while i < b.len() && b[i].is_ascii_digit() {
                n = n * 10 + (b[i] - b'0') as u64;
                i += 1;
            }
            let k = vregs.len() as u64;
            let k = *vregs.entry(n).or_insert(k);
            norm.extend_from_slice(k.to_string().as_bytes());
            continue;
        }
        // FnAddr(VReg(v), slot): the slot (v as every register)
        if b[i..].starts_with(b"FnAddr(VReg(") {
            norm.extend_from_slice(b"FnAddr(");
            i += 7;
            fn_addr = true;
            continue;
        }
        if fn_addr && b[i..].starts_with(b"), ") {
            fn_addr = false;
            norm.extend_from_slice(b"), ");
            i += 3;
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
            }
            continue;
        }
        let skip_after = [&b"Fn("[..], &b"id: "[..], &b"CHost("[..], &b"Addr(VReg("[..]];
        let mut hit = false;
        for t in skip_after {
            if b[i..].starts_with(t) {
                norm.extend_from_slice(t);
                i += t.len();
                while i < b.len() && b[i].is_ascii_digit() {
                    i += 1;
                }
                hit = true;
                break;
            }
        }
        if !hit {
            norm.push(b[i]);
            i += 1;
        }
    }
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    norm.hash(&mut h);
    h.finish()
}

pub(super) struct Churn {
    /// slot -> (builds, cpu ns, installed)
    pub(super) per: std::collections::HashMap<u32, (u32, u64, u32)>,
    pub(super) period_builds: u32,
    pub(super) period_ns: u64,
    pub(super) period_installed: u32,
    pub(super) period_dropped: u32,
    pub(super) last: Option<std::time::Instant>,
    pub(super) start: Option<std::time::Instant>,
}

pub(super) fn churn_queued(id: u32) {
    if churn_on() {
        let _k = crate::zone_alloc::kept();
        let mut g = CHURN_QUEUED_AT.lock().unwrap();
        g.get_or_insert_with(std::collections::HashMap::new).entry(id).or_insert_with(std::time::Instant::now);
    }
}

pub(super) unsafe fn churn_note(up: *mut Unit, id: u32, ns: u64, installed: bool) {
    if let Some(m) = CHURN_QUEUED_AT.lock().unwrap().as_mut() {
        m.remove(&id);
    }
    let mut c = CHURN.lock().unwrap();
    let now = std::time::Instant::now();
    let start = *c.start.get_or_insert(now);
    let e = crate::zone_alloc::kept_with(|| c.per.entry(id).or_insert((0, 0, 0)));
    e.0 += 1;
    e.1 += ns;
    if installed {
        e.2 += 1;
    }
    c.period_builds += 1;
    c.period_ns += ns;
    if installed {
        c.period_installed += 1;
    } else {
        c.period_dropped += 1;
    }
    let last = *c.last.get_or_insert(now);
    if now.duration_since(last).as_secs_f64() < 5.0 {
        return;
    }
    c.last = Some(now);
    let u = &*up;
    let qlen = queue::counts()[2];
    let oldest = CHURN_QUEUED_AT.lock().unwrap().as_ref().and_then(|m| m.iter().min_by_key(|x| *x.1).map(|(i, t)| (*i, now.duration_since(*t).as_secs_f64())));
    let mut top: Vec<(&u32, &(u32, u64, u32))> = c.per.iter().collect();
    top.sort_unstable_by(|a, b| b.1 .1.cmp(&a.1 .1).then_with(|| a.0.cmp(b.0)));
    let total_builds: u32 = c.per.values().map(|x| x.0).sum();
    eprintln!(
        "O3-churn t={:.0}s: period {} builds ({} installed, {} dropped) {:.0} ms cpu; total {} builds of {} fns, {} retier requests; queue {} (oldest {})",
        now.duration_since(start).as_secs_f64(),
        c.period_builds,
        c.period_installed,
        c.period_dropped,
        c.period_ns as f64 / 1e6,
        total_builds,
        c.per.len(),
        u.stats.tier1_retier,
        qlen,
        oldest.map_or("-".to_string(), |(i, a)| format!("{} queued {:.1}s ago", u.fns[i as usize].name(), a))
    );
    for (i, (b, ns, inst)) in top.iter().take(8) {
        eprintln!("  {:>4} builds {:>4} installed {:>7.1} ms  retiers {}  {}", b, inst, *ns as f64 / 1e6, u.retiers.get(*i).copied().unwrap_or(0), u.fns[**i as usize].name());
    }
    c.period_builds = 0;
    c.period_ns = 0;
    c.period_installed = 0;
    c.period_dropped = 0;
}

pub(super) fn trace_tier1_phase(id: u32, phase: &str) {
    compile_checkpoint();
    if tier1_trace() {
        eprintln!("O3p @{:.6} #{} phase={}", wall_ns() as f64 / 1e9, id, phase);
    }
}

/// The body of `compile_tier1` (jit.rs).
pub(super) unsafe fn compile_tier1_body(up: *mut Unit, id: u32, loop_trace: &'static std::sync::OnceLock<bool>, each: &'static std::sync::OnceLock<bool>) -> bool {
    if !materialize_tier_root(up, id) { return false; }
    let _site = FrontSite::enter(7);
    // (an O3-always first build: its take and its install see it through `first`; the real-time
    // reach's walks its install in the same publish, `walked`)
    let first = o3_first();
    let FirstInputs { workers: inputs, demand, take: owner_take } = O3_INPUT_WORKERS.get();
    // (DIRECT-O3: read here, on the building thread; the snapshot's publish may run on the owner)
    let worker = DIRECT_O3.try_with(|c| c.get()).unwrap_or(None);
    let direct = worker == Some(true);
    // (a stand-in of a slot without code: kept for its first call, nothing else changes)
    let standin = STANDIN_BUILD.get();
    if standin && (&*up).immutable_dispatch() { return false; }
    let _label = (!standin).then(|| crate::postframe::ActiveLabelGuard::enter(2, &(&*up).fns[id as usize].name()));
    let reach = first && O3_REACH.with(|c| c.get()).is_some();
    let first_at = std::cell::Cell::new(0u64);
    let walked = std::cell::Cell::new(None::<bool>);
    let _census_context = (&*up).exec_context(relax_codegen::exec_census::active() && crate::exec_profile::is_call(up as usize, id));

    let _cost = relax_codegen::fncost::Record::new(id, 1, "O3");
    let session = unsafe { crate::jit::unit_session(up) };
    // makepad inspect `ab`: an experiment's extra RELAX_OPT tokens for this slot's inspect
    // O3 build (never cached: inspect builds are not)
    let exp_options;
    let options = match crate::inspect::experiments::opts_for(id).filter(|_| inspect_o3_on()) {
        Some(extra) => {
            let mut o = session.options.clone();
            o.opt.extend(extra);
            exp_options = o;
            &exp_options
        }
        None => &session.options,
    };
    let runtime = &session.runtime;
    // Collapse the entry gate checks (Ctfe/forwarder, o3_allowed, verdict prioritization) into a
    // single owner publish to cut owner-thread contention under parallel `--ahead` workers.
    enum Gate {
        Skip,
        Refused,
        Proceed(Option<(TierActive, (bool, std::sync::Arc<FrontShared>))>),
    }
    // code installed from the disk cache has no RIR: build it here (the front end and lowering
    // run on this thread), else a cached function would stay at O1 for good. Not while a
    // program thread has a lazy compile in flight (or had one in the last TIER1_POLL): the UI
    // goes first. Speculative and other background compiles do not hold it back: they refreshed
    // an all-compiler quiet window for seconds after an app's present, every O3 worker slept here
    // with ~1.5k hot builds queued (lane SETTLE trace), hot code waiting behind guesses.
    let needs_rir = |up: *mut Unit| {
        let f = &(&*up).fns[id as usize];
        (f.is_compiled() || standin || first) && f.meta().rir.is_none() && f.meta().build_err.is_none() && !f.is_building()
    };
    // Run-ahead O3 gives way to a regular build while it waits for the gate, too.
    let _regular = (!standin).then(|| Counted::on(&(&*up).tier_regular_active));
    let (pinned, settled) = match owner::publish(|| {
        let u = &*up;
        let f = &u.fns[id as usize];
        if (first && f.is_compiled()) || matches!(*f.key(), FnKey::Ctfe(_)) || u.forward_of(id).is_some() {
            return Gate::Skip;
        }
        if !u.o3_allowed(id) {
            return Gate::Refused;
        }
        if f.is_unverified(Ordering::Relaxed) || matches!(*f.key(), FnKey::Plain(_)) {
            prioritize_verdicts(up, &[id]);
        }
        if !standin && demand.is_none() {
            return Gate::Proceed(None);
        }
        // Pin the slot and get its front in the same publish for both
        // stand-ins and first calls. The RIR sweep is a publish too.
        let settled = refront_settled(up, id, needs_rir(up));
        TIER_ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).push(id);
        Gate::Proceed(Some((TierActive(id), settled)))
    }) {
        Gate::Skip => return false,
        Gate::Refused => {
            crate::inspect::tierlog::note(id, crate::inspect::tierlog::ev::O3_REFUSED, crate::inspect::tierlog::REFUSE_VERDICT, 0, 0);
            await_verdict(id, Await::Tier(Q_LOOP, 0));
            return false;
        }
        Gate::Proceed(entry) => entry.unzip(),
    };
    trace_tier1_phase(id, "start");
    // Also pin direct callers (cache verification / embedders), not only queue workers.
    let _active = pinned.unwrap_or_else(|| {
        TIER_ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).push(id);
        TierActive(id)
    });
    let t0 = cpu_ns();
    let mut measure = tier1_stats_on().then(|| Tier1Measure::new(t0));
    let (needs, front) = match settled {
        Some(s) => s,
        None => owner::publish(|| refront_settled(up, id, needs_rir(up))),
    };
    if needs && owner_take.is_none() && !owner::is_owner() {
        // A foreground request holds its own DEMAND_COMPILES count until
        // its install. Only background builds wait for demand to go quiet.
        while demand.is_none() && !tier1_workers_ready() {
            job_sleep(TIER1_POLL);
        }
        // its type check and lowering run first, off the owner (the snapshot only takes the
        // RIR): one solver search there took seconds, and every thread needing a lazy compile --
        // the UI thread handling a close (Files closed while indexing: 13-14 s) -- waited for it.
        // A front-end writer (live patch) preempts it.
        prefront_slot(&front, id);
    }
    // The inline candidates' front ends (type check, lowering) run on this thread, not on the
    // owner: a snapshot that meets a candidate without RIR whose front this build has not run
    // yet hands it back (`fronts`) instead of building it; this thread checks and lowers those
    // off the unit (typeck_ahead, lower_ahead) and asks again, one traversal level per round.
    // The owner's build then only takes the lowered RIR (O1 optimisation and the candidate's own
    // small inline candidates stay there). A large app's warm start: single snapshots of 100-680 ms
    // on the owner.
    let width = if relax_backend::stats::opt_off(options, "-o3fanout") { 1 } else { inputs };
    let prefront = owner_take.is_none() && !owner::is_owner() && (pipelined() || inputs > 0);
    let snap_gate = first && !relax_backend::stats::opt_off(options, "-o3snapgate");
    let mut fronted: std::collections::HashSet<u32> = Default::default();
    // (slot, def, args, the base of an unverified-mode twin: its body is the base's, lowered as unverified code)
    let fronts: std::cell::RefCell<Vec<(u32, DefId, Vec<TyId>, Option<u32>)>> = Default::default();
    // O1 builds a round's walk met that this thread prepares through a take and optimises itself
    // (o3_candidates_begin / o3_candidates_finish), not on the owner: upgrades of baseline RIR to
    // normal RIR (the root's and the candidates'), and the root's own RIR. Each slot once per
    // snapshot; one tried already is built by the snapshot as before.
    let splits: std::cell::RefCell<Vec<(u32, RirMode)>> = Default::default();
    // A candidate or its closure parent needs a front after this walk, including its resumed publishes.
    let retry_needs = std::cell::Cell::new(false);
    // (slot, upgrade): a slot's fresh O1 build and its upgrade are each tried once
    let split_tried: std::cell::RefCell<std::collections::HashSet<(u32, bool)>> = Default::default();
    let splittable = |up: *mut Unit, c: u32, upgrade: bool| prefront && splits_off_owner(&*up, c, upgrade);
    // candidates a round left out (their build needed fronts): tried once more after those fronts,
    // then left out of this snapshot (every round walks the whole frontier again)
    let left_out: std::cell::RefCell<HashMap<u32, u8>> = Default::default();
    // the fronts a round could not make off the owner (prefront_slot), by why (AF_*): what a
    // candidate left out for good still needed (o3_left_out)
    let mut unmade: HashMap<u32, u8> = HashMap::new();
    // the times each slot a candidate needed was fronted for it (up to FRONT_TRIES)
    let mut refronted: HashMap<u32, u8> = HashMap::new();
    // a candidate's front could not be made off the owner: the take's later rounds leave the
    // candidates that need fronts out of the snapshot instead of bailing (FRONTS_DONE)
    let fronts_done = std::cell::Cell::new(false);
    // (instrument) what the last take of a split did with it: 1 gave back, 2 prepared, 3 skipped
    let split_out: std::cell::RefCell<HashMap<u32, u8>> = Default::default();
    let owner_fallback = |c: u32, upgrade: bool, split: bool| {
        let o = if split { split_out.borrow().get(&c).copied().unwrap_or(3) as usize } else { 0 };
        cand_skip(19 + if upgrade { 0 } else { 4 } + o);
    };
    // owner cpu of the snapshot requests (cpu_ns is per thread: read on the owner)
    let owner_ns = std::cell::Cell::new(0u64);
    // candidate RIR built off the owner is stored only if no patch landed meanwhile
    let epoch0 = PATCH_EPOCH.load(Ordering::SeqCst);
    // what this build's fronts ask the owner's drain for: a candidate it leaves out waits on those
    // (o3_left_out), and the build is stored as incomplete
    let _wants = BuildWants::on();
    let mut waiting: std::collections::HashSet<u32> = Default::default();
    let mut rounds = 0u32;
    // the take gave way (a front it needs not made in its rounds): the slot counts again
    let mut bailed = false;
    // what it gave way on (count_again_after_bail): the bail, the slot whose front it needed, AF_*
    let mut bail_why: (&'static str, Option<u32>, u8) = ("", None, AF_OK);
    let mut needs: Vec<u32> = Vec::new();
    // a round's walk state between its publishes, and "the last publish stopped mid-walk"
    let walk = std::cell::RefCell::new(None);
    let resume = std::cell::Cell::new(false);
    // what the walk's publishes copied of each visited slot (o3_view): the level scans and the
    // assembly read these, off the owner when prefronted; and "the publish stopped at a level end"
    let views: std::cell::RefCell<HashMap<u32, O3View>> = Default::default();
    let scan = std::cell::Cell::new(false);
    // the candidates' takes are a build tree's: a candidate's own inline candidates are built first,
    // each in its own takes (build_children), and the candidate goes again
    let mut tree = Tree::default();
    // the root's indirect calls this build may guard, as the walk's first take read their records
    let devirt: std::cell::RefCell<Vec<DevirtSite>> = Default::default();
    let snapped = loop {
    if !resume.replace(false) {
    retry_needs.set(false);
    fronts.borrow_mut().clear();
    splits.borrow_mut().clear();
    views.borrow_mut().clear();
    rounds += 1;
    // the fronts the last round's left-out candidates needed, made here: each slot up to
    // FRONT_TRIES times. A lowering made for this build is not its own: another thread's build
    // of the same callee takes it (a warm sort: sort_by_key, create_run, drift::sort and
    // quicksort turn hot together and share their callees), another snapshot's end drops the
    // ones it fronted, a front fails for a moment (a helper checking the body). Fronted once,
    // the candidate needed it again every round and was left out for good. Once a round each: a
    // slot several candidates asked for (each instance of a generic fn inlining one closure) was
    // fronted once per ask, its tries spent in one round, and a front a later round needed (its
    // parent's body replaced by the parent's own take) never came: an O3 build of a large app's mesher left
    // three closures out, asked 5 times in a round (11-20).
    let mut this_round = std::collections::HashSet::new();
    for s in std::mem::take(&mut needs) {
        if !this_round.insert(s) {
            continue;
        }
        let n = refronted.entry(s).or_insert(0);
        if tier1_trace() {
            eprintln!("O3 #{} round {} fronts #{}: try {} of {}", id, rounds, s, *n + 1, FRONT_TRIES);
        }
        if *n >= FRONT_TRIES {
            continue;
        }
        *n += 1;
        fronted.insert(s);
        let _ = PREFRONT_WHY.try_with(|w| w.set(AF_OK));
        if prefront_slot(&front, s) {
            unmade.remove(&s);
        } else {
            unmade.insert(s, PREFRONT_WHY.try_with(|w| w.get()).unwrap_or(AF_OK));
        }
    }
    }
    // a take (rule I-PUB): what needs a front the snapshot cannot hand back as `fronts` bails it
    // (the root's own front: fronted here once more; else the build is dropped)
    let take = || {
    let _first = O3FirstIn::set(first);
    let _inputs = O3Inputs::enter(inputs);
    // (the take runs on the owner: FRONTS_DONE is set there for this take only)
    struct FrontsDone;
    impl Drop for FrontsDone {
        fn drop(&mut self) {
            let _ = FRONTS_DONE.try_with(|f| f.set(false));
        }
    }
    FRONTS_DONE.with(|f| f.set(fronts_done.get()));
    let _fronts_done = FrontsDone;
    let r = (|| {
    let s0 = cpu_ns();
        trace_tier1_phase(id, "snapshot");
        // (a test's slot whose takes give way for a cause that lasts: TAKE_GIVES_WAY)
        #[cfg(test)]
        if TAKE_GIVES_WAY.load(Ordering::Relaxed) == id {
            owner::forbid_in_publish("a wait", u32::MAX);
        }
        // (a test's slot whose take meets a slot in flight, as a candidate's preparation does)
        #[cfg(test)]
        {
            // (copied out: the wait bails, and an unwind through the guard would poison the lock)
            let meets = *TAKE_MEETS_FLIGHT.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((t, s)) = meets {
                if t == id {
                    wait_inflight(up, s);
                }
            }
        }
        cost_name(up, id);
        // the owner's item while this take runs, and only then: every exit (a give-back, a walk's
        // WALK_ITEMS stop, a bail's unwind, the snapshot) ends it -- the boot bar showed the last
        // take's name as the longest item for the rest of the run (T1STUCK: "tier1 locked:
        // ...ScaledFont::descent" over an idle compiler, read as compiling forever)
        struct TakeWatch;
        impl Drop for TakeWatch {
            fn drop(&mut self) { compile_watch(None); }
        }
        compile_watch(Some((&format!("tier1 locked: {}", (&*up).fns[id as usize].name()), 0)));
        let _take_watch = TakeWatch;
        // a round's walk resumed where the last publish of the round stopped (WALK_ITEMS)
        let resumed = walk.borrow_mut().take();
        let (ticket, rir, host_ver, sandboxed, mut callees, mut seen, src_toks, inline_all, mut frontier, mut level, mut idx) = if let Some(w) = resumed { w } else {
        if needs_rir(up) {
            let mode = if matches!(*(&*up).fns[id as usize].key(), FnKey::Plain(_)) { RirMode::Tier0 } else { RirMode::Normal };
            if splittable(up, id, false) && split_tried.borrow_mut().insert((id, false)) {
                splits.borrow_mut().push((id, mode));
                owner_ns.set(owner_ns.get() + cpu_ns() - s0);
                return None;
            }
            let t = wall_ns();
            let tc = cpu_ns();
            let _ = build_rir_mode(up, id, mode);
            o3_owner(if splittable(up, id, false) { 13 } else { 12 }, tc);
            TIER1_RIR_REBUILT[0].fetch_add(1, Ordering::Relaxed);
            TIER1_RIR_REBUILT[1].fetch_add(wall_ns() - t, Ordering::Relaxed);
        }
        if (&*up).fns[id as usize].meta().rir.as_ref().is_some_and(|r| upgradable(r)) {
            if splittable(up, id, true) && split_tried.borrow_mut().insert((id, true)) {
                splits.borrow_mut().push((id, RirMode::Normal));
                owner_ns.set(owner_ns.get() + cpu_ns() - s0);
                return None;
            }
            let tc = cpu_ns();
            let _ = build_rir_mode(up, id, RirMode::Normal);
            o3_owner(if splittable(up, id, true) { 15 } else { 14 }, tc);
        }
        // A caller's version alone cannot protect an in-flight build: a patch may change
        // a callee before this build has registered its inlined_into edge. Capture the
        // epoch before any snapshot yields, and reject the entire old snapshot on install. (With
        // it the root's copy version, which the guards of the copies it inlines compare: copy_ver.)
        let ticket = TierTake::capture(&*up, id)?;
        let host_ver = copy_ver(&*up, id);
        let rir = {
            let u = &*up;
            let f = &u.fns[id as usize];
            match (&f.meta().rir, f.is_compiled()) {
                (Some(r), c) if c || standin || o3_first() => r.clone(),
                _ => {
                    let why = if !f.is_compiled() {
                        "not compiled"
                    } else if f.meta().build_err.is_some() {
                        "no RIR: build failed"
                    } else {
                        "no RIR"
                    };
                    drop_why(up, why);
                    (&mut *up).stats.tier1_dropped += 1;
                    if tier1_trace() {
                        trace_build(&*up, id, if f.meta().rir.is_none() { "dropped(no rir)" } else { "dropped(not compiled)" }, 0);
                    }
                    return None;
                }
            }
        };
        let sandboxed = matches!(*(&*up).fns[id as usize].key(), FnKey::Sandbox(_));
        // RELAX_NOINL on the root as this tier takes it (Tier1Cfg::noinl): no user code inlined,
        // `all:` no callee at all
        let (src_toks, inline_all, noinl_all) = {
            let t = (&*up).tier1.as_ref().unwrap();
            let noinl = noinl_caller(t.noinl.as_deref(), &(&*up).fns[id as usize].name());
            (t.src_toks, t.opt.inline_all && noinl.is_none(), noinl == Some(true))
        };
        let mut callees: Vec<u32> = Vec::new();
        let mut seen: std::collections::HashSet<u32> = std::collections::HashSet::new();
        for b in &rir.blocks {
            for i in &b.insts {
                if let relax_backend::rir::Inst::Call(relax_backend::rir::Callee::Fn(c), _, _) | relax_backend::rir::Inst::FnAddr(_, c) = i {
                    // The transform already confined this body. Inlining a host API here
                    // would introduce unconfined memory operations after that boundary.
                    if !sandboxed && !noinl_all && *c != id && seen.insert(*c) && !o3_noinl_callee(up, id, *c) {
                        callees.push(*c);
                    }
                }
            }
        }
        // the frequent targets of the root's indirect calls are candidates too (devirt_rewrite)
        *devirt.borrow_mut() = if sandboxed || noinl_all || relax_backend::stats::opt_off(options, "-o3devirt") || export_o3_mode() {
            Vec::new()
        } else {
            (&*up).devirt_plan(id, &rir)
        };
        for &(c, _) in devirt.borrow().iter().flat_map(|s| &s.arms) {
            if c != id && seen.insert(c) && !o3_noinl_callee(up, id, c) {
                callees.push(c);
            }
        }
        // callees the O3 policy wants inlinable get their RIR built, one per lock hold;
        // then their callees (outside cold blocks), 16 levels (a binary search closure sits ~10 deep), built the same way: an inlined
        // body still calls what O1 did not inline into it (quicksort -> stable_partition ->
        // partition_one; HashMap::get -> probe_find -> Group::next)
        let frontier = callees.clone();
        TIER1_TAKE_PARTS[0].fetch_add(cpu_ns() - s0, Ordering::Relaxed);
        (ticket, rir, host_ver, sandboxed, callees, seen, src_toks, inline_all, frontier, 0usize, 0usize)
        };
    // (no TIER_ACTIVE pins for the callees: the walk and the snapshot's Arc clones are one publish,
    // and what reads TIER_ACTIVE to keep RIR (settle_drop, the O2 install) are publishes too)
    let loop_calls = std::cell::OnceCell::new();
    let ensure_rir = |c: u32, immediate: bool| {
        let u = &mut *up;
        u.sync_entry_ref(c);
        if u.fns[c as usize].meta().rir.as_ref().is_some_and(|r| upgradable(r)) {
            if splittable(up, c, true) && split_tried.borrow_mut().insert((c, true)) {
                splits.borrow_mut().push((c, RirMode::Normal));
            } else {
                owner_fallback(c, true, splittable(up, c, true));
                let _ = build_rir_or_skip(up, c, RirMode::Normal);
            }
        }
        let u = &mut *up;
        let f = &u.fns[c as usize];
        if f.meta().rir.is_some() || f.is_building() || f.meta().build_err.is_some() || left_out.borrow().get(&c).is_some_and(|n| *n >= SPLIT_TRIES) {
            return;
        }
        // a closure whose enclosing fn came from the disk cache: its body is checked here (a
        // cold run had it from the parent's own compile)
        if let FnKey::Closure(cfile, _, parent) = *f.key() {
            if !u.has_body(parent, cfile) {
                if let Err(p) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| ensure_parent_body(up, parent, cfile, 0))) {
                    let b = p.downcast::<crate::preempt::PublishBail>().unwrap_or_else(|p| std::panic::resume_unwind(p));
                    if prefront && !b.slots.is_empty() && b.slots.iter().any(|s| refronted.get(s).is_none_or(|n| *n < FRONT_TRIES)) {
                        owner::note_needs(b.slots);
                        retry_needs.set(true);
                    } else {
                        *left_out.borrow_mut().entry(c).or_insert(0) += 1;
                    }
                    return;
                }
            }
        }
        let u = &mut *up;
        let f = &u.fns[c as usize];
        // (an unverified-mode twin: its base's body, lowered as unverified code)
        let base_key = match f.key() { FnKey::Plain(b) => u.fns[*b as usize].key(), k => k };
        let attr = match base_key {
            FnKey::Inst(d, _) if u.prog.def(*d).kind != DefKind::ForeignFn => inline_attrs(&u.prog, *d),
            FnKey::Shim(_) | FnKey::Glue(..) if !matches!(*f.key(), FnKey::Plain(_)) => 0,
            FnKey::Closure(cf, _, parent) if u.has_body(*parent, *cf) => 0,
            _ => return,
        };
        // a callee that ran with code from the disk cache has no RIR: in a cold run its own
        // compile left one (inlinable whatever its size), so build it here as well (a lazy
        // startup-image slot not installed yet, or one with a stored entry, too: it ran before)
        let cached_code = (&mut *up).ran_before(c);
        let u = &mut *up;
        let source_size = src_size(u, c);
        // Keep oversized local peers out of a wrapper's first snapshot. A
        // direct call in a loop can repay pricing a larger local helper.
        let direct_peer = first && immediate && source_size > src_toks && source_size <= src_toks.saturating_mul(2)
            && o3_local_peer(u, id, c) && (!snap_gate || loop_calls.get_or_init(|| {
                let reach = relax_backend::regalloc::reachable(&rir);
                let depth = relax_backend::regalloc::loop_depths(&rir, &reach);
                let mut calls = crate::fxhash::HashSet::default();
                for (b, d) in rir.blocks.iter().zip(depth) {
                    if d == 0 { continue; }
                    for i in &b.insts {
                        if let relax_backend::rir::Inst::Call(relax_backend::rir::Callee::Fn(x), ..) = i {
                            calls.insert(*x);
                        }
                    }
                }
                calls
            }).contains(&c));
        // A cold helper can still fold at its call site. The level scan stops
        // there. An inline-never helper need not be built even for pricing.
        if snap_gate && matches!(*u.fns[c as usize].key(), FnKey::Inst(d, _) if inline_never(&u.prog, d)) {
            return;
        }
        if cached_code || direct_peer || is_synthetic_inline_key(u.fns[c as usize].key()) || source_size <= src_toks || attr & relax_codegen::opt::ATTR_ALWAYS != 0 {
            if prefront && !fronted.contains(&c) {
                let twin_of = match *u.fns[c as usize].key() { FnKey::Plain(b) => Some(b), _ => None };
                if let FnKey::Inst(d, args) = u.fns[twin_of.unwrap_or(c) as usize].key() {
                    if matches!(u.prog.def(*d).kind, DefKind::Fn | DefKind::AssocFn) {
                        fronts.borrow_mut().push((c, *d, args.clone(), twin_of));
                        return;
                    }
                }
            }
            let mode = if matches!(*u.fns[c as usize].key(), FnKey::Plain(_)) { RirMode::Tier0 } else { RirMode::Normal };
            // fronted already (a take's needs) but not built: its O1 build on this thread too
            if splittable(up, c, false) && split_tried.borrow_mut().insert((c, false)) {
                splits.borrow_mut().push((c, mode));
                return;
            }
            owner_fallback(c, false, splittable(up, c, false));
            let t = wall_ns();
            compile_watch(Some((&format!("O3 snapshot: build_rir {}", u.fns[c as usize].name()), 0)));
            let _renote = Renote(owner::take_needs());
            if build_rir_or_skip(up, c, mode).is_none() {
                let c_needs = owner::take_needs();
                let can_front = c_needs.iter().any(|s| refronted.get(s).is_none_or(|n| *n < FRONT_TRIES));
                owner::note_needs(c_needs);
                if can_front {
                    retry_needs.set(true);
                } else {
                    if tier1_trace() { eprintln!("O3 cand #{} {} left out: its build on the owner was skipped", c, short_name(&(&*up).fns[c as usize].name())); }
                    *left_out.borrow_mut().entry(c).or_insert(0) += 1;
                }
            }
            compile_watch(None);
            TIER1_SNAP_BUILT[0].fetch_add(1, Ordering::Relaxed);
            TIER1_SNAP_BUILT[1].fetch_add(wall_ns() - t, Ordering::Relaxed);
        }
    };
    const LEVELS: usize = 16;
    // a publish visits at most WALK_ITEMS callees (rule I-PUB: bounded by its item count); the
    // round's next publish goes on from there
    let mut budget = if prefront { WALK_ITEMS } else { usize::MAX };
    while level < LEVELS && !frontier.is_empty() {
        while idx < frontier.len() {
            if budget == 0 {
                *walk.borrow_mut() = Some((ticket, rir, host_ver, sandboxed, callees, seen, src_toks, inline_all, frontier, level, idx));
                resume.set(true);
                owner_ns.set(owner_ns.get() + cpu_ns() - s0);
                return None;
            }
            budget -= 1;
            let c = frontier[idx];
            let te = cpu_ns();
            ensure_rir(c, level == 0);
            views.borrow_mut().insert(c, o3_view(&*up, c, first.then_some(id)));
            TIER1_TAKE_PARTS[1].fetch_add(cpu_ns() - te, Ordering::Relaxed);
            idx += 1;
        }
        if level == LEVELS - 1 || !frontier.iter().any(|c| views.borrow().get(c).is_some_and(|v| v.rir.is_some())) {
            break;
        }
        // the level's scan (o3_next_level): off the owner when prefronted, then the walk resumes
        if prefront {
            *walk.borrow_mut() = Some((ticket, rir, host_ver, sandboxed, callees, seen, src_toks, inline_all, frontier, level, idx));
            resume.set(true);
            scan.set(true);
            owner_ns.set(owner_ns.get() + cpu_ns() - s0);
            return None;
        }
        frontier = o3_next_level(up, owner_front(up), options, id, inline_all, &frontier, &views.borrow(), &mut callees, &mut seen);
        level += 1;
        idx = 0;
    }
    // candidates whose fronts (or O1 builds) this thread runs first: asked again after them
    if !fronts.borrow().is_empty() || !splits.borrow().is_empty() || retry_needs.get() {
        owner_ns.set(owner_ns.get() + cpu_ns() - s0);
        return None;
    }
    let ta = cpu_ns();
    for &c in &callees { (&mut *up).sync_entry_ref(c); }
    let u = &*up;
    if tier1_trace() {
        eprintln!("O3 snapshot of {}: {} callees", u.fns[id as usize].name(), callees.len());
    }
    // the assembly and its owner part: here when the walk ran on the owner, else the assembly off
    // it after this publish and the owner part in one more
    let assembled = (!prefront).then(|| {
        let mut a = o3_assemble(up, owner_front(up), id, &rir, &callees, &views.borrow(), inline_all);
        o3_assemble_owner(up, options, &mut a);
        a
    });
    let ro = u.ro_reader();
    let env = x64::Env { slots: u.env.slots, tls_key: u.env.tls_key, tls_slow: u.env.tls_slow, resume: u.env.resume, opt_regs: true, syms: u.env.syms, sym_class: u.env.sym_class, near: u.env.near };
    let cfg = u.tier1.as_ref().unwrap().opt;
    let name = u.fns[id as usize].name().to_string();
    // PGO: the counted build's block counts for the O3 input (they go onto its blocks; the
    // passes carry them to layout and register allocation)
    // (DIRECT-O3: no counted build ran; its structure's counts make it a counted root as well)
    let counts = if options.no_block_freq { None } else { u.pgo_counts_for(id, &rir) };
    let profiled = counts.is_some();
    // A replacement of the profile while optimizing invalidates this take.
    // The address is only an in-process identity, never wire evidence.
    let profile_source = if profiled && u.immutable_dispatch() {
        u.profile_of(id).map(|p| p.counters.as_ptr() as usize)
    } else { None };
    let counts = counts.or_else(|| (direct && !options.no_block_freq).then(|| static_heat_counts(&rir)));
    if tier1_trace() {
        eprintln!("O3-frequency input @{:.3} ms {} {}", crate::clock::ms_since_start(),
            match &counts { Some(c) => format!("counted entries={} blocks={}", c.first().copied().unwrap_or(0.0), c.iter().filter(|x| **x > 0.0).count()), None => "structural".to_string() }, name);
    }
    TIER1_TAKE_PARTS[3].fetch_add(cpu_ns() - ta, Ordering::Relaxed);
    owner_ns.set(owner_ns.get() + cpu_ns() - s0);
    Some((rir, host_ver, ticket, sandboxed, assembled, callees, inline_all, ro, env, cfg, name, counts, profiled, profile_source))
    })();
    (r, owner::take_needs())
    };
    let taken = if let Some(class) = owner_take {
        Ok(owner::call(class, || if demand.is_some() { park_slot(id, take) } else { take() }))
    } else {
        owner::publish_or_bail(take)
    };
    // (a bound for the rounds besides their fronts: a snapshot has at most a few dozen levels)
    const O3_TAKE_ROUNDS: u32 = 16;
    let snapped = match taken {
        Ok((s, n)) => {
            needs.extend(n);
            s
        }
        // the root's own front (its RIR was dropped since) or its O1 inline candidates': fronted
        // here, all of them, and taken again. A candidate whose front cannot be made here (or that
        // is needed again after it: lowering ahead refused it) is left out of the snapshot; only
        // the root's own front failing drops the build. (Dropping the root for a candidate kept
        // warm-image code -- every body without its checked body -- at baseline: MICKEYGAP.)
        // a candidate's preparation met a slot in flight (its back end runs off the unit: a patch's
        // batch, another thread's build): its end, waited for here off the owner, and taken again.
        // Given way instead, the slot's next take could come while the flight still ran: with
        // nothing changed since, it waited for an unrelated edit or build (count_again_after_bail:
        // "gave way on a wait again", a live session's nav test)
        Err(b) if rounds < O3_TAKE_ROUNDS && b.flight.is_some() => {
            let s = b.flight.unwrap_or(u32::MAX);
            if tier1_trace() {
                eprintln!("O3 take of #{} waits for #{} in flight, off the owner", id, s);
            }
            if let Some(w) = owner::publish(|| ((s as usize) < (&*up).fns.len() && (&*up).fns[s as usize].is_inflight(Ordering::Acquire)).then(|| yielded(up, s))) {
                // (out of the job count meanwhile, as a requester waiting for a build is)
                let _idle = JobIdle::enter();
                w.wait();
            }
            continue;
        }
        Err(b) if rounds < O3_TAKE_ROUNDS && !b.slots.is_empty() && b.slots.iter().fold(true, |ok, &s| {
            let made = fronted.insert(s) && prefront_slot(&front, s);
            if !made && s != id {
                // from the next round on, a candidate needing a front is left out (bail_for_fronts)
                fronts_done.set(true);
            }
            ok && (made || s != id)
        }) => {
            continue;
        }
        Err(b) => {
            owner::BAILS[owner::BAIL_DROPPED].fetch_add(1, Ordering::Relaxed);
            let front_why = PREFRONT_WHY.try_with(|w| w.get()).unwrap_or(AF_OK);
            crate::inspect::tierlog::note_take_bail(id, b.what, b.slots.first().copied(), rounds, front_why);
            if tier1_trace() {
                eprintln!("O3 take of #{} bailed: {} (slots {:?})", id, b.what, b.slots);
            }
            bailed = true;
            bail_why = (b.what, b.slots.first().copied(), front_why);
            break None;
        }
    };
    if resume.get() {
        if scan.replace(false) {
            let ts = cpu_ns();
            let front = front_read("O3 snapshot walk");
            let mut w = walk.borrow_mut();
            let w = w.as_mut().unwrap();
            let frontier = std::mem::take(&mut w.8);
            w.8 = o3_next_level(up, front.unit(up), options, id, w.7, &frontier, &views.borrow(), &mut w.4, &mut w.5);
            w.9 += 1;
            w.10 = 0;
            TIER1_TAKE_PARTS[2].fetch_add(cpu_ns() - ts, Ordering::Relaxed);
        }
        continue;
    }
    let more = std::mem::take(&mut *fronts.borrow_mut());
    let ups = std::mem::take(&mut *splits.borrow_mut());
    if snapped.is_some() || (more.is_empty() && ups.is_empty() && !retry_needs.replace(false)) {
        break snapped;
    }
    if more.is_empty() && ups.is_empty() {
        continue;
    }
    // this round's candidates: their type checks and lowering here, off the unit
    let tf = cpu_ns();
    TIER1_SNAP_FRONTS[0].fetch_add(more.len() as u64, Ordering::Relaxed);
    let mut ids = Vec::with_capacity(more.len() + ups.len());
    for &(c, _, _, twin_of) in &more {
        fronted.insert(c);
        split_tried.borrow_mut().insert((c, false));
        ids.push((c, if twin_of.is_some() { RirMode::Tier0 } else { RirMode::Normal }));
    }
    TIER1_SNAP_FRONTS[1].fetch_add(cpu_ns() - tf, Ordering::Relaxed);
    let outcomes = o3_batches(more, width, |batch| {
        let t = cpu_ns();
        let mut outcomes = Vec::with_capacity(batch.len());
        for (c, d, args, twin_of) in batch {
            if let Some(base) = twin_of {
                prefront_twin(&front, c, base);
                continue;
            }
            let _preemptible = crate::preempt::Preemptible::on();
            typeck_ahead(&front, d, args, 0, false, true);
            let _want = WantConsts::on();
            outcomes.push((c, lower_ahead(&front, c, true)));
        }
        TIER1_SNAP_FRONTS[1].fetch_add(cpu_ns() - t, Ordering::Relaxed);
        outcomes
    });
    for (c, why) in outcomes {
        if why == AF_OK { unmade.remove(&c); } else { unmade.insert(c, why); }
    }
    ids.extend(ups);
    // and their O1 builds as an O2 build makes its own (o2_begin / o2_finish): the take of the RIR
    // lowered above on the owner (a publish: a candidate that needs more is left out); the
    // optimisation here; the RIR stored by a finish. What was left out or failed is built by the
    // snapshot as before, or left out of it.
    // (a take: a candidate needing a front bails alone, inside, and is left to the snapshot)
    // (CAND_TAKE candidates per take: a publish is bounded by its item count)
    let (mut preps, mut gave, mut asked): (Vec<(u32, Prep)>, Vec<(u32, Vec<u32>)>, Vec<(u32, Vec<(u32, u8)>)>) = (Vec::new(), Vec::new(), Vec::new());
    for chunk in ids.chunks(CAND_TAKE) {
        // (a take that stopped for a program request: the rest in the next)
        let mut rest = chunk;
        while !rest.is_empty() {
            let tree_ref = &tree;
            match owner::publish_or_bail(|| {
                let _t = TreeTake::enter(tree_ref, &[]);
                let (p, g, a, looked) = o3_candidates_begin(up, rest);
                (p, g, a, looked, owner::take_needs())
            }) {
                Ok((p, g, a, looked, n)) => {
                    preps.extend(p);
                    gave.extend(g);
                    asked.extend(a);
                    needs.extend(n);
                    rest = &rest[looked..];
                }
                Err(_) => {
                    gave.extend(rest.iter().map(|x| (x.0, Vec::new())));
                    rest = &[];
                }
            }
        }
    }
    let prepped: Vec<u32> = preps.iter().map(|p| p.0).collect();
    if !preps.is_empty() {
        let unit = up as usize;
        let done = o3_batches(preps, width, |batch| {
            let to = cpu_ns();
            let mut done = Vec::with_capacity(batch.len());
            for (c, prep) in batch {
                let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| optimize_tree(options, c, prep, &mut done)));
                // The panic reporter reads slot names only through an owner request.
                done.push(match r { Ok(r) => (c, r), Err(p) => optimize_tree_panicked(unit as *mut Unit, c, p) });
            }
            TIER1_SNAP_OFF[0].fetch_add(done.iter().filter(|d| d.1.is_ok()).count() as u64, Ordering::Relaxed);
            TIER1_SNAP_OFF[1].fetch_add(cpu_ns() - to, Ordering::Relaxed);
            done
        });
        owner::publish(|| o3_candidates_finish(up, epoch0, done));
    }
    // the candidates that asked for their own inline candidates: those built first (after this
    // round's finish stored what it prepared), each in its own takes; the candidate goes again in
    // the next round, as one that gave back, and a round that built some made progress
    // (a tree that ended -- a patch landed, the process ends -- builds no more this round)
    let drove = !asked.is_empty() && build_children_batch(up, &front, epoch0, &[], &asked, &mut tree);
    gave.extend(asked.into_iter().map(|(c, _)| (c, Vec::new())));
    {
        let mut so = split_out.borrow_mut();
        for x in &ids { so.insert(x.0, 3); }
        for &c in &prepped { so.insert(c, 2); }
        for c in &gave { so.insert(c.0, 1); }
    }
    // the fronts this round's builds asked for: the next round makes them (each slot up to
    // FRONT_TRIES times), so a candidate that gave back is tried again after them. One level of its
    // inline candidates per round, as deep as they go: a bound on the tries left the deeper ones
    // out, the build installed incomplete and was built again when their bodies came (an app's
    // warm run: 277 incomplete O3 builds, the big ones built 3-5 times)
    let progress = drove || needs.iter().any(|s| refronted.get(s).is_none_or(|n| *n < FRONT_TRIES));
    for (c, wanted) in gave {
        let mut l = left_out.borrow_mut();
        let n = l.entry(c).or_insert(0);
        // (a try that made way for new fronts is not counted: SPLIT_TRIES bounds the tries that did not)
        if !progress {
            *n += 1;
            // (the root's own O1 build is no inline candidate: its own front failing drops the build
            // at the next take, counted in the own-slot fronts)
            if *n == SPLIT_TRIES && !wanted.is_empty() && c != id {
                if !standin && demand.is_none() && o3_left_out(up, id, c, &wanted, &unmade, &BuildWants::noted()) {
                    waiting.insert(c);
                }
            }
        }
        // tried again after the fronts it needed, off the owner again: not built by the snapshot on
        // the owner because its split was tried
        if *n < SPLIT_TRIES {
            fronted.remove(&c);
            split_tried.borrow_mut().remove(&(c, false));
            split_tried.borrow_mut().remove(&(c, true));
        }
    }
    };
    #[cfg(test)]
    synthetic_inline_tests::check_closure_front(&refronted, fronts_done.get(), &left_out.borrow());
    // lowerings ahead that no snapshot build took (a candidate built meanwhile, or given way):
    // not kept for the rest of the run
    if !fronted.is_empty() {
        let mut lowered = front.lowered.lock().unwrap_or_else(|e| e.into_inner());
        for c in &fronted { lowered.remove(c); }
        drop(lowered);
        lowered_end();
    }
    drop(front);
    let t1 = cpu_ns();
    let Some((rir, host_ver, ticket, sandboxed, assembled, callees, inline_all, ro, env, cfg, name, counts, profiled, profile_source)) = snapped else {
        if bailed && !standin && demand.is_none() {
            count_again_after_bail(up, id, bail_why);
        }
        return false;
    };
    // A first call can get the missing inputs now. Do not trade away a
    // hot inline candidate and wait for a later tier-up to put it back.
    if demand.is_some() && prefront && left_out.borrow().iter().any(|(c, n)| {
        *n != 0 && views.borrow().get(c).is_some_and(|v| v.rir.is_none())
    }) {
        return false;
    }
    let (version, epoch) = (ticket.version, ticket.epoch);
    // Static heat grants the same inlining budget without finalising the tier.
    let hot_root = counts.is_some();
    let assembled = assembled.unwrap_or_else(|| {
        let mut a = {
            let front = front_read("O3 snapshot assembly");
            o3_assemble(up, front.unit(up), id, &rir, &callees, &views.borrow(), inline_all)
        };
        // All the owner reads here belong to candidates or to a pending
        // verdict. A leaf has neither.
        if !a.snap.is_empty() || !a.unverified_left.is_empty() {
            owner::publish(|| o3_assemble_owner(up, options, &mut a));
        }
        a
    });
    let O3Assembled { has_contracts, mut snap, singles, snap_counts, unverified_left, root_unverified, unverified_in, .. } = assembled;
    // A first call takes the facts already available, even off the owner.
    // Lowering more bodies for summaries after freezing its inline snapshot
    // can invalidate that same snapshot and force a second full O3 build.
    let build_missing = demand.is_none() && !owner::is_owner();
    // nocapture facts for the calls the build keeps (coalesce_slot_copies); the callees the answers
    // need RIR of are built off the owner first (a foreground build takes what exists)
    let nocapture = if relax_backend::stats::opt_off(options, "-o3nocap") { Vec::new() } else {
        let asks = o3_nocapture_asks(&rir, &snap);
        let mut round = 0;
        loop {
            if asks.is_empty() { break Vec::new(); }
            let (facts, missing) = owner::publish(|| o3_nocapture_facts(up, id, &asks));
            round += 1;
            if missing.is_empty() || round == 3 || !build_missing {
                let mut facts = facts;
                // RELAX_OPT=-o3flatnocap: the answers from lowered bodies alone (bisection)
                if !relax_backend::stats::opt_off(options, "-o3flatnocap") {
                    let more = o3_flat_nocapture(up, id, options, &asks, &facts, build_missing);
                    facts.extend(more);
                }
                break facts;
            }
            build_off_owner(up, &missing.iter().map(|&c| (c, RirMode::Tier0)).collect::<Vec<_>>());
        }
    };
    // what is known of the callees the build may keep calls to (`Func::call_summaries`), and the
    // bodies those summaries stand on (the build's dependencies once its code is kept). A callee
    // that ran but has no RIR (linked from the disk cache) is built off the owner first, as for
    // the nocapture facts, so the summaries do not depend on what happened to be built: two
    // rounds, `IP_SUMMARY_MAX_BUILD` slots each (a foreground build takes what exists).
    // RELAX_OPT=-ipsummary: none (A/B, bisection).
    let (ip_summaries, mut ip_summary_deps) = if relax_backend::stats::opt_off(options, "-ipsummary") || sandboxed { (Vec::new(), Vec::new()) } else {
        let asks = ip_summary_asks(&rir, &snap);
        let mut round = 0;
        loop {
            let (sums, deps, missing) = collect_ip_summaries(up, &asks);
            round += 1;
            if missing.is_empty() || round == 3 || !build_missing {
                break (sums, deps);
            }
            build_off_owner(up, &missing.iter().take(IP_SUMMARY_MAX_BUILD).map(|&c| (c, RirMode::Tier0)).collect::<Vec<_>>());
        }
    };
    if let Some(m) = measure.as_mut() { m.phase(1, t1); }
    trace_tier1_phase(id, "backend");
    let devirt = devirt.into_inner();
    let contract_root = if has_contracts && cfg.inline && cfg.fold && !root_unverified && !sandboxed
        && !standin && devirt.is_empty() && !inspect_o3_on() {
        contracts::specialize(up, options, id, &rir, &snap, &mut ip_summary_deps, epoch)
    } else { None };
    // under `#[relax_api::devirt]` the guarded targets are inlined as `#[inline]` fns are
    if rir.hints.contains(relax_base::hints::RelaxHints::DEVIRT) {
        for x in snap.iter_mut().filter(|x| devirt.iter().any(|s| s.arms.iter().any(|a| a.0 == x.0))) {
            x.2 |= relax_codegen::opt::ATTR_HINT;
        }
    }
    // PGO: counted inline candidates carry their counts into the inliner (it scales them to the
    // call site's count)
    // Counting changes the bodies, never their slots or order. Both outline attempts
    // use this same first-occurrence index.
    let snap_ix = snap_index(&snap);
    for (c, cc) in &snap_counts {
        if let Some(&i) = snap_ix.get(c) {
            let x = &mut snap[i];
            x.1 = counted_body(*c, &x.1, cc);
        }
    }
    // an unverified build records what its indirect calls reach, for its verified rebuild
    let record = (root_unverified && devirt.is_empty()).then(|| owner::publish(|| unsafe { (*up).devirt_record_unverified(id, &rir) })).flatten();
    // optimise and generate code without the lock
    let mut try_outline = outline_requested(options);
    let mut cap_frame = false;
    let built = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| loop {
        let outline = try_outline.then(|| {
            if sandboxed { OutlineBody::SandboxTwin }
            else if export_o3_mode() || relax_codegen::web32::applies(env.syms).is_some() { OutlineBody::Web }
            else if relax_codegen::native::outline_whole(&name) { OutlineBody::WholeBody }
            else if relax_codegen::interp::selected(&name) { OutlineBody::Interpreter }
            else { OutlineBody::Native }
        });
        let _arena = crate::zone_alloc::job("O3", runtime.burst_arena);
        let mut func = contract_root.as_ref().filter(|_| !cap_frame).unwrap_or(&rir).clone();
        func.copy_ver = host_ver;
        for x in &nocapture {
            if !func.nocapture.contains(x) {
                func.nocapture.push(x.clone());
            }
        }
        if !ip_summaries.is_empty() {
            func.call_summaries = ip_summaries.clone();
        }
        if let Some(c) = &counts {
            for (b, n) in func.blocks.iter_mut().zip(c) {
                b.count = *n;
            }
        }
        // makepad inspect's O3 build of an instrumented slot: its probes go in before the pipeline
        inspect_o3_edit(&mut func, &*up);
        if !devirt.is_empty() {
            let guarded = devirt_rewrite(&mut func, &devirt, &|c| snap_ix.get(&c).map(|&i| &*snap[i].1));
            if tier1_trace() {
                eprintln!("O3 devirt #{} {}: {} sites recorded, guarded targets {:?}", id, name, devirt.len(), guarded);
            }
            func.verify_after("devirt_rewrite")?;
        }
        let get = |c: u32| snap_ix.get(&c).map(|&i| (std::sync::Arc::as_ptr(&snap[i].1), snap[i].2));
        let single = |owner: u32, c: u32| singles.get(&c) == Some(&owner);
        let trace = tier1_trace();
        if trace {
            relax_backend::stats::pass_timing_on();
        }
        let (p0, n0) = if trace { (relax_backend::stats::pass_local(), relax_codegen::opt::inst_count(&func)) } else { ([0; 16], 0) };
        let mut frequencies = |_round: usize, f: &relax_backend::rir::Func| {
            if options.no_block_freq {
                None
            } else if relax_backend::profile::has_counts(f) {
                relax_backend::profile::inline_freqs(f).or_else(|| Some(inline_structural_freqs(f)))
            } else {
                Some(inline_structural_freqs(f))
            }
        };
        let queries = crate::nounwind::QueryCx::new(&snap);
        let mut part = None;
        let mut rule_tally = [0u32; relax_codegen::opt::RULE_NAMES.len()];
        let opt_cfg = if cap_frame {
            relax_codegen::opt::OptCfg { inline: false, inline_all: false, ..cfg }
        } else {
            cfg
        };
        let optimize = || queries.optimize(id, func, &mut |func, nounwind| {
            Ok(tier1_optimize(options, func, id, &name, &snap, &get, &single, ro, &opt_cfg, nounwind, &mut frequencies, hot_root, outline.map(|kind| (kind, &mut part)), &mut rule_tally))
        });
        // makepad inspect remarks of this build: LICM's loads, the bounds checks, the vectorisers'
        // loops, then the allocator's spills
        let remarks = relax_backend::remark::begin();
        let (optimized, inline_deps) = optimize()?;
        func = optimized;
        // the digest gate: what this O3 body was built from (its root's lowering, its contexts)
        let o3_digest = crate::gate::of_func(&func);
        let mut inlined: Vec<_> = inline_deps.into_iter().map(|(c, _)| c).collect();
        inlined.extend_from_slice(&func.inl_slots);
        inlined.sort_unstable();
        inlined.dedup();
        let nounwind_used = func.nounwind_inputs.clone();
        if let Some(w) = debug_env().0.as_deref() {
            if dump_rir_match(&name, w) {
                eprintln!("O3 RIR:\n{}", func.dump());
            }
        }
        // (after the optimiser: a record changes none of its decisions)
        // (a build split into parts records nothing: the split was made from the body as it is)
        if let Some((keys, ics, helper)) = record.as_ref().filter(|_| part.is_none()) {
            ic_instrument(&mut func, keys, ics, *helper);
        }
        let tv = relax_backend::stats::pass_clock();
        let verified = if let Some(p) = &part {
            if let Err(why) = relax_codegen::patched::verify_outline(&func, p) {
                outline_stat("late failure", why, 0);
                try_outline = false;
                continue;
            }
            Ok(())
        } else { func.verify() };
        relax_backend::stats::pass_time(13, tv);
        verified.map_err(|e| format!("RIR verify after O3: {}", e))?;
        // a wasm export's O3 body (export_o3_rir): the optimised RIR is the result, no native code
        if export_o3_mode() {
            // its remarks are the optimiser's (no code generation: no spills)
            let rk = relax_backend::remark::take(remarks);
            crate::inspect::remarks::record_spills(id, Vec::new());
            crate::inspect::remarks::record_loops(id, rk.loops);
            crate::inspect::remarks::record_licm(id, rk.licm);
            crate::inspect::remarks::record_bce(id, rk.bce);
            let f = crate::zone_alloc::kept_with(|| func.clone());
            EXPORT_O3.with(|c| *c.borrow_mut() = Some(Some(f)));
            return Err(EXPORT_O3_TAKEN.to_string());
        }
        // counted: profile-driven block order, then the counts' frequencies
        let freq = if counts.is_some() {
            counted_freqs(&mut func)
        } else {
            (!options.no_block_freq).then(|| inline_structural_freqs(&func))
        };
        // makepad inspect `asm`: the PGO block counts this O3 code was built from, by position
        if func.blocks.iter().any(|b| b.count >= 0.0) {
            crate::inspect::remarks::record_counts(id, &func);
        }
        let mps = crate::memstat::peak_start();
        if dump_base(&name).is_some() {
            // tools/run/tools/asmcmp: code offset -> RIR block/instruction of the dumped fn
            x64::set_rir_map(true);
        }
        let c = crate::memstat::tagged(crate::memstat::Tag::Codegen, || compile_for_slots(options, &func, &env, freq.as_deref()));
        let rk = relax_backend::remark::take(remarks);
        crate::inspect::remarks::record_spills(id, rk.spills);
        if *loop_trace.get_or_init(|| std::env::var_os("RELAX_LOOP_TRACE").is_some()) {
            // This build runs off the owner without its source files: keep the raw RIR
            // position rather than reaching into the live Unit to render file:line.
            for l in &rk.loops {
                let verdict = if l.done { "vectorised" } else if l.reason.is_empty() { "-" } else { l.reason };
                eprintln!("loop-remark {} {} {} stage {} {}", name, l.pos, l.pass, l.stage, verdict);
            }
        }
        crate::inspect::remarks::record_loops(id, rk.loops);
        crate::inspect::remarks::record_licm(id, rk.licm);
        crate::inspect::remarks::record_bce(id, rk.bce);
        crate::memstat::note_big("codegen O3", &func.name, mps, || cg_shape(&func));
        if trace {
            if let Err(e) = &c {
                eprintln!("O3 compile_freq failed for {}: {}", name, e);
            }
        }
        let c = match c {
            Err(_) if part.is_some() => {
                outline_stat("late failure", "host code generation", 0);
                try_outline = false;
                continue;
            }
            c => c?,
        };
        if c.part_calls.is_empty() { part = None; }
        let self_call = std::iter::once(&func)
            .chain(part.as_ref().map(|p| &p.part))
            .flat_map(|f| &f.blocks)
            .any(|b| b.insts.iter().any(|i| matches!(i, relax_backend::rir::Inst::Call(relax_backend::rir::Callee::Fn(c), _, _) if *c == id)));
        let frame_max = if self_call || inlined.contains(&id) { TIER1_CACHE_FRAME_MAX } else { TIER1_CACHE_FRAME_MAX_FLAT };
        if !cap_frame && c.frame_size > frame_max && !inlined.is_empty() && !inspect_o3_on() {
            if trace {
                eprintln!("O3 retry {} with capped frame: {} bytes exceeds {}", name, c.frame_size, frame_max);
            }
            cap_frame = true;
            try_outline = false;
            continue;
        }
        code_sig(id, &func, &c.code, c.alloc_sig, true);
        note_frame(id, c.frame_size, slot_bytes(&func), true);
        if func.patched_path && relax_codegen::opt::inline_trace(&name) {
            // a split build's code: the fast half's bytes and the patched path's (the pc map's runs)
            let runs: Vec<(u32, u64)> = c.pc_map.iter().copied().filter(|e| e.0 != u32::MAX).collect();
            let ends = runs.iter().skip(1).map(|e| e.0).chain([c.text_len]);
            let pat: u32 = runs.iter().zip(ends).filter(|(e, _)| relax_backend::rir::pos_patched(e.1)).map(|(e, end)| end.saturating_sub(e.0)).sum();
            eprintln!("inline-trace {}: code {} bytes: fast half {}, patched path {}", name, c.text_len, c.text_len - pat, pat);
        }
        if trace && cpu_ns() - t1 > 1_000_000_000 {
            // a slow build: where its time went (passes, sizes)
            let p1 = relax_backend::stats::pass_local();
            let mut v: Vec<(u64, &str)> = (0..16).map(|i| (p1[i] - p0[i], relax_backend::stats::PASS_NAMES[i])).collect();
            v.sort_by(|a, b| b.0.cmp(&a.0));
            let split: Vec<String> = v.iter().take(6).map(|(ns, n)| format!("{} {:.0}ms", n, *ns as f64 / 1e6)).collect();
            eprintln!(
                "O3 slow build {}: {:.0} ms, {} insts / {} blocks in, {} insts / {} blocks out, {} inlined, {} snapshot callees, code {} bytes; passes: {}",
                name,
                (cpu_ns() - t1) as f64 / 1e6,
                n0,
                rir.blocks.len(),
                relax_codegen::opt::inst_count(&func),
                func.blocks.len(),
                inlined.len(),
                snap.len(),
                c.code.len(),
                split.join(", ")
            );
            let r = relax_backend::regalloc::ra_stats();
            eprintln!(
                "  regalloc: first {:.0} ms, cold-call split {:.0} ms, loop split {:.0} ms; vregs {} blocks {} -> vregs {} blocks {}; {} spilled; frame {} bytes",
                r[0] as f64 / 1e6, r[1] as f64 / 1e6, r[2] as f64 / 1e6, r[3], r[4], r[5], r[6], r[7], c.frame_size
            );
        }
        if let Some(base) = dump_base(&name) {
            // RELAX_DUMP_EACH=1: one set of files per O3 build, named by its code size too
            // (the instances of a generic fn share a name; the perf map's sizes tell them apart)
            let base = if *each.get_or_init(|| std::env::var("RELAX_DUMP_EACH").is_ok()) { format!("{}_{}", base, c.text_len) } else { base };
            // (a debug dump: the program's files, read off the unit)
            o3_baseline::dump_o3(&base, "t1", &func, &c, &|pos| unsafe { (&*up).pos_str(relax_backend::rir::pos_file(pos), pos as u32) });
        }
        // calls left to callees that had never run
        let mut cold_left: Vec<u32> = Vec::new();
        // calls left to callees the snapshot had no body of (the install sorts out why)
        let mut absent: Vec<u32> = Vec::new();
        let bodies = || std::iter::once(&func).chain(part.as_ref().map(|p| &p.part));
        for b in bodies().flat_map(|f| &f.blocks) {
            if matches!(b.term, relax_backend::rir::Term::Unreachable | relax_backend::rir::Term::Resume) {
                continue;
            }
            for i in &b.insts {
                if let relax_backend::rir::Inst::Call(relax_backend::rir::Callee::Fn(c), _, _) = i {
                    match get(*c) {
                        Some(x) => if x.1 & relax_codegen::opt::ATTR_COLD != 0 && !cold_left.contains(c) {
                            cold_left.push(*c);
                        },
                        None => if *c != id && !absent.contains(c) {
                            absent.push(*c);
                        },
                    }
                }
            }
        }
        // the calls O3 left (RELAX_O3_TRACE): (callee slot, in a cold block). A guarded inline
        // copy's slow call is not one of them: the callee was inlined, and that call runs only once
        // a live patch replaced it.
        let mut left: Vec<(u32, bool, u8)> = Vec::new();
        if tier1_trace() {
            for func in bodies() {
                for (bi, b) in func.blocks.iter().enumerate() {
                    let cold = matches!(b.term, relax_backend::rir::Term::Unreachable | relax_backend::rir::Term::Resume);
                    for (ii, i) in b.insts.iter().enumerate() {
                        if let relax_backend::rir::Inst::Call(relax_backend::rir::Callee::Fn(c), _, _) = i {
                            if !func.guard_call(bi, ii) {
                                left.push((*c, cold, get(*c).map_or(255, |x| x.1)));
                            }
                        }
                    }
                }
            }
        }
        let outlined = part.is_some();
        let c = if let Some(mut p) = part {
            let start = tier1_stats_on().then(cpu_ns);
            baseline_rir(options, &mut p.part, ro);
            let cg = tier0_codegen_rir(options, &p.part, cfg.fold, cfg.layout);
            let base = x64::Env { opt_regs: false, ..env };
            let compiled = compile_for_slots(options, &cg, &base, None);
            let cpu = start.map_or(0, |t| cpu_ns() - t);
            let joined = compiled.map_err(|_| "part code generation").and_then(|p| x64::join_part(c, p).map_err(|_| "join"));
            match joined {
                Ok(c) => { outline_stat("built", "joined", cpu); c }
                Err(why) => {
                    outline_stat("late failure", why, cpu);
                    try_outline = false;
                    continue;
                }
            }
        } else { c };
        // the result leaves the job arena; the job's own copies die with it
        let c = copied_out(c);
        let (left, cold_left, absent, inlined, nounwind_used) = crate::zone_alloc::copy_out(|| (left.clone(), cold_left.clone(), absent.clone(), inlined.clone(), nounwind_used.clone()));
        break Ok((c.code, c.pc_map, c.relocs, c.used_features, (inlined, left, cold_left, absent, c.frame_size, self_call, nounwind_used, o3_digest, outlined, rule_tally)));
    }));
    if export_o3_mode() {
        return false;
    }
    let t2 = cpu_ns();
    if let Some(m) = measure.as_mut() { m.phase(2, t2); }
    trace_tier1_phase(id, "built");
    // (a test's slot whose take a patch lands under: TAKE_MEETS_PATCH)
    #[cfg(test)]
    if TAKE_MEETS_PATCH.load(Ordering::Relaxed) == id {
        PATCH_EPOCH.fetch_add(1, Ordering::SeqCst);
    }
    // SPEC-V: callees this replacement calls that have no code yet but ran inside twin code get
    // theirs before the swap (prebuild_callees)
    // (not for an O3-always first build: that is a program thread's lazy compile)
    // (a real-time slot's new callees too: realtime_before_install)
    let mut rt = RtBuild::NONE;
    if let (Ok(Ok((_, _, relocs, _, extra))), false) = (&built, standin || o3_first()) {
        prebuild_callees(up, relocs, &extra.3);
        rt = realtime_before_install(up, id, relocs);
    }
    // A stand-in: verified code, whole, of a build that inlined nothing unverified. It is kept
    // with others' in one publish (ahead_o3_keep_batch: checked there against the slot as it is
    // then, and recorded as a provisional stand-in O3 entry, `TIER_O3 | TIER_PROVISIONAL`, so warm
    // launches link it without building it again while its call counter stays armed for the
    // profiled O3 build). Anything else ends here, without a publish.
    if standin {
        let queued = match built {
            Ok(Ok((code, map, relocs, used_features, (inlined, _, _, _, frame_size, self_call, nounwind_used, digest, false, _))))
                if !root_unverified && !unverified_in.iter().any(|c| inlined.contains(c)) =>
            {
                let item = PendingStandin {
                    id, version, epoch, code, map, relocs, used_features, inlined, nounwind_used, frame_size, self_call, digest,
                    ip_summary_deps: ip_summary_deps.clone(),
                    owner_ns: owner_ns.get(), free_ns: t2 - t1, enqueued_ns: wall_ns(),
                };
                ahead_o3_enqueue_standin(up, item, false);
                true
            }
            _ => false,
        };
        if let Some(m) = measure.as_mut() { m.installed = queued; }
        return queued;
    }
    // Keep the demand receipt and the version-checked install in one publish.
    let installed_first = |u: &mut Unit, at| {
        O3_FIRST_AT.with(|c| c.set(at));
        first_at.set(at);
        if reach { walked.set(Some(realtime_walk_out(u, id))); }
        if let Some(LazyO3 { start, foreground }) = demand {
            if foreground { startup_taken(u, id); }
            compile_note(u, id, start);
        }
    };
    let ok = owner::publish(|| {
        let _first = O3FirstIn::set(first);
        // (the reach's build: its install is the walk's, which reads the new code below)
        let _keep = reach.then(RtKeepOn::on);
        let rt = rt;
        let ti0 = cpu_ns();
        struct InstallTotal(u64);
        impl Drop for InstallTotal {
            fn drop(&mut self) { o3_owner(0, self.0); }
        }
        let _total = InstallTotal(ti0);
        trace_tier1_phase(id, "install");
        let _cost_install = relax_codegen::fncost::phase(6);
        let u = &mut *up;
        u.stats.tier1_locked_ns += owner_ns.get();
        u.stats.tier1_free_ns += t2 - t1;
        if u.immutable_dispatch() && ticket.pin(u, id, &u.hydrate).is_err() {
            u.stats.tier1_dropped += 1;
            u.count_again_after_patch(id);
            return false;
        }
        let mut built = built;
        let misses = match &mut built {
            Ok(Ok((code, _, relocs, _, (inlined, _, _, _, _, _, _, _, true, _)))) => append_part_flags(u, code, relocs, inlined),
            _ => 0,
        };
        let ok = match built {
            Ok(Ok((code, map, relocs, used_features, (inlined, left_calls, cold_left, absent, frame_size, self_call, nounwind_used, o3_digest, _, rule_tally)))) if !rt.cut && PATCH_EPOCH.load(Ordering::SeqCst) == epoch && !PATCH_OPEN.load(Ordering::SeqCst) && u.fns[id as usize].version == version && (!u.fns[id as usize].is_instrumented(Ordering::Acquire) || inspect_o3_on()) && !inlined_rejected(u, &unverified_in, &inlined)
                // (a lean code window keeps a slot's code: an O3-always build is a slot's first)
                && (o3_first() || !u.code_lean())
                && (!matches!(*u.fns[id as usize].key(), FnKey::Plain(_)) || u.o3_allowed(id))
                // (the reach's or parallel O3-first prewarm: none came meanwhile -- another thread built it)
                && !((reach || first) && u.fns[id as usize].is_compiled())
                // (code of an invalidated group -- an unloaded module's -- is never built again)
                && crate::invalid::group_of(u, id, 0, &inlined).map_or(true, |g| !crate::invalid::is_dead(u, g)) && {
                let n = if relax_codegen::interp::blob::is_blob(&code) { code.len() } else { relax_backend::rir::split_unwind_info(&code).code_len };
                let tl = cpu_ns();
                let ok = u.link_check(&code[..n], &relocs);
                o3_owner(1, tl);
                ok
            } => {
                u.finish_link_walk();
                let (listed, missing) = inlined.split_at(inlined.len() - misses);
                register_part_flags(u, id, missing);
                // Sign O3 machine bytes and symbolic relocations while the unit is locked.
                // The ordinary signature path only covers foreground/O1 compilation.
                if reloc_sig_on() {
                    crate::syms::reloc_sig(u, || format!("O3:{}", sig_name(u, id)), &code, &relocs, &map);
                }
                // Installed O3 code (marked or hot, including retier) is kept as the slot's ordinary
                // entry: the next run starts with it -- not a huge frame (inlining into a recursive
                // fn: makepad_script_compute::lower::expr reached 68 KB per level and overflowed a
                // kernel worker's stack when installed at start). Recursive: it calls itself,
                // directly or through code it inlined. The entry is the code WITH its unwind
                // trailer, as O1's are: a cached install splits it off in Unit::install; without
                // it a panic through the frame skipped its cleanups.
                let recursive = self_call || inlined.contains(&id);
                // calls kept for lack of a body, by why (the inliner never saw these callees):
                // never run, its RIR being built on another thread at the walk or set meanwhile ->
                // built again once that callee turns hot itself (kept_users: its own O3 build),
                // not when its body comes; unverified -> UNVERIFIED_LEFT. Those make the build
                // incomplete, yet its code is valid as built: it is stored like
                // any other build. A stored O3 entry is valid iff its inputs are unchanged -- the
                // key (its own body, the codegen identity) and the certificate of the slots it
                // inlined (record_deps) -- so a warm launch installs it as it is, whatever that
                // launch has loaded or run yet. The callees that made it incomplete (`kept_calls`)
                // are stored with it: the launch that links it registers them as this build does
                // (cached_tier1), so it is built again once they come.
                let mut incomplete = !unverified_left.is_empty();
                let mut kept_calls: Vec<u32> = unverified_left.clone();
                let keep_user = |u: &mut Unit, c: u32| crate::zone_alloc::kept_with(|| {
                    let v = u.kept_users.entry(c).or_default();
                    if !v.contains(&id) { v.push(id); }
                });
                // (inspect why-tier: per kept callee its state and what builds this slot again)
                let mut notes: Vec<(u32, &'static str)> = Vec::new();
                {
                    let core = u.core_crate;
                    // (only callees the walk visited: one it did not reach -- its level or
                    // callee bound, a never-run body's calls, cold blocks -- is the policy's
                    // choice, not the compile order's)
                    for &c in absent.iter().filter(|c| callees.contains(c)) {
                        let f = &u.fns[c as usize];
                        if f.is_unverified(Ordering::Relaxed) {
                            incomplete = true;
                            if !kept_calls.contains(&c) { kept_calls.push(c); }
                            notes.push((c, if matches!(*f.key(), FnKey::Plain(_)) { "twin: a call (a body lowered before its verdict names it)" }
                                else if unverified_left.contains(&c) { "unverified: again at its verdict" } else { "unverified: again only with the root's verdict" }));
                            continue;
                        }
                        if f.meta().build_err.is_some() {
                            notes.push((c, "not inlinable: build error"));
                            continue;
                        }
                        if let Err(why) = callee_attrs(&u.sandbox, &u.prog, &u.tcx, &u.fns, core, c, inline_all, true, root_unverified) {
                            notes.push((c, why));
                            continue;
                        }
                        if !f.is_compiled() && !f.is_ran_before(Ordering::Relaxed) && f.meta().rir.is_none() {
                            keep_user(u, c);
                            notes.push((c, "never ran: again once it is hot"));
                            continue;
                        }
                        if f.meta().rir.is_some() || f.is_building() {
                            let came = f.meta().rir.is_some();
                            incomplete = true;
                            kept_calls.push(c);
                            keep_user(u, c);
                            notes.push((c, if came { "RIR came meanwhile: again once it is hot" } else { "RIR building: again once it is hot" }));
                        } else if waiting.contains(&c) {
                            // (o3_left_out: queued again once what it waits for comes; stored as
                            // incomplete, so a launch that links it builds it again too)
                            incomplete = true;
                            kept_calls.push(c);
                            keep_user(u, c);
                            notes.push((c, "left out: again once what it waits for comes"));
                        } else {
                            notes.push((c, "compiled, no RIR, not building: NOT built again"));
                        }
                        // (else its front could not be made off the owner: rule I-PURE leaves a
                        // bailed O3 candidate out of this build; o3_left_out queues it again)
                    }
                }
                if !notes.is_empty() || incomplete {
                    let mut agg: Vec<(&'static str, u32, String)> = Vec::new();
                    for &(c, w) in &notes {
                        match agg.iter_mut().find(|a| a.0 == w) {
                            Some(a) => a.1 += 1,
                            None => agg.push((w, 1, short_name(&u.fns[c as usize].name()).to_string())),
                        }
                    }
                    let txt = format!("at {:.2} s: {}; root {}; {}", wall_ns() as f64 / 1e9, if incomplete { "incomplete (built again once a kept callee turns hot)" } else { "complete" },
                        if root_unverified { "unverified" } else { "verified" },
                        if agg.is_empty() { "no kept callee notes".to_string() } else { agg.iter().map(|(w, n, e)| format!("{} x{} (e.g. {})", w, n, e)).collect::<Vec<_>>().join("; ") });
                    let mut m = O3_BUILD_NOTES.lock().unwrap_or_else(|e| e.into_inner());
                    crate::zone_alloc::kept_with(|| { m.insert((up as usize, id), txt); });
                }
                if tier1_trace() && incomplete {
                    // per callee: rir now / building / left out (n rounds) / fronted / build error / unverified / never ran
                    let lo = left_out.borrow();
                    let st = |c: u32| {
                        let f = &u.fns[c as usize];
                        let mut s = String::new();
                        if f.meta().rir.is_some() { s.push('R'); }
                        if f.is_building() { s.push('B'); }
                        if let Some(n) = lo.get(&c) { s.push_str(&format!("L{}", n)); }
                        if fronted.contains(&c) { s.push('F'); }
                        if f.meta().build_err.is_some() { s.push('E'); }
                        if f.is_unverified(Ordering::Relaxed) { s.push('U'); }
                        if !f.is_compiled() { s.push('N'); }
                        if !callees.contains(&c) { s.push('-'); }
                        s
                    };
                    eprintln!("O3 #{} {}: incomplete build; calls kept without a body: {}", id, short_name(&u.fns[id as usize].name()),
                        absent.iter().map(|&c| format!("#{} {}[{}]", c, short_name(&u.fns[c as usize].name()), st(c))).collect::<Vec<_>>().join(", "));
                }
                let frame_fits = o3_baseline::frame_fits(frame_size, recursive, !inlined.is_empty());
                // SPEC-V: unverified O3 code is never the slot's entry (it is built again once verified)
                // (an unverified root's build, or one that took in unverified callees, is unverified
                // code even when the root's verdict came while it was built: built again then)
                // (a SPEC-V twin's O3 code is kept as its entry: the twin is unverified-mode code by
                // kind, as its cached baseline is; warm runs whose callers call the twin built its O3
                // again every launch)
                let twin = matches!(*u.fns[id as usize].key(), FnKey::Plain(_));
                let unverified_now = u.fns[id as usize].is_unverified(Ordering::Relaxed) && !twin;
                let unverified_inl: Vec<u32> = unverified_in.iter().copied().filter(|c| inlined.contains(c)).collect();
                // (a twin is unverified-mode code by kind, the unverified callees it took in too:
                // its O3 code is kept as its entry as well; a warm link registers those callees
                // again (cached_tier1), so a failed verdict of one builds it again as here.
                // Uncached, every warm launch built ~150 twins' O3 again.)
                let built_unverified = !twin && (root_unverified || !unverified_inl.is_empty());
                let unverified = unverified_now || built_unverified;
                let pool = u.immutable_dispatch();
                if pool && (unverified || incomplete || inspect_o3_on()
                    || profiled && (profile_source.is_none() || profile_source != u.profile_of(id).map(|p| p.counters.as_ptr() as usize)))
                {
                    return false;
                }
                // OS prewarm and static worker builds keep counting until a profile
                // informs the root. Real-time reach and explicit desktop O3 stay direct.
                let baseline = if pool { !profiled } else { (first || worker.is_some()) && !reach && !profiled && !unverified
                    && o3_baseline::enabled() && !inspect_o3_on() && !u.fns[id as usize].is_o3(Ordering::Relaxed)
                    && (matches!(*u.fns[id as usize].key(), FnKey::Inst(..) | FnKey::Closure(..))
                        || twin && pgo_on(options) && !twin_pgo_off(options)) };
                // (inspect's builds are this session's: never cached)
                {
                    use crate::cache::warm_count as wc;
                    wc::add(if unverified { wc::O3_UNVERIFIED } else if inspect_o3_on() { wc::O3_SPEC } else if !frame_fits { wc::O3_FRAME } else { wc::O3_QUEUED }, 1);
                }
                if tier1_trace() {
                    eprintln!("O3 keep #{} {}: {}", id, short_name(&u.fns[id as usize].name()),
                        if unverified { "no (unverified)" } else if inspect_o3_on() { "no (inspect)" } else if !frame_fits { "no (frame)" } else if incomplete { "entry (incomplete)" } else { "entry" });
                }
                // what this code took, cached or not: its copies and the nounwind answers it
                // stood on (a first O3 build and a tier-up alike)
                u.fact_deps.record_inlined(id, inlined.iter().copied());
                u.fact_deps.record_nounwind(id, nounwind_used.iter().filter(|x| x.1).map(|x| x.0));
                // ... and the bodies behind the callee summaries it read: on record before the
                // cache record below is made (its certificate reads `body_deps`), and for a live
                // edit of one of them (reload::fact_readers builds this slot again)
                u.fact_deps.record_ip_summary(id, ip_summary_deps.iter().copied());
                note_body_deps(u, id, ip_summary_deps.iter().copied());
                if !pool && frame_fits && !unverified && !inspect_o3_on() && used_features & relax_backend::rir::IrFeature::ContractBounds.bit() == 0 {
                    // its key and certificate encoding in the bounded record batches (records_due),
                    // not in this publish
                    if let Some(mut c) = u.cache.take() {
                        c.note_retier_over(u, id, crate::cache::warm_count::RETIER_O3_OVER);
                        let tr = cpu_ns();
                        let p = if baseline {
                            c.defer_record_o3_baseline(u, id, &code, &relocs, &map, used_features, &inlined, &nounwind_used, o3_digest.clone())
                        } else {
                            c.defer_record_o3(u, id, &code, &relocs, &map, used_features, &inlined, &nounwind_used, o3_digest.clone()).map(|p| p.with_kept(kept_calls))
                        };
                        u.cache = Some(c);
                        if let Some(p) = p {
                            u.defer_cache_record(p);
                            // Seed standalone entries for cold-launch O3 inlinees whose SPEC-V twin ran
                            // (so the next launch's callers can retarget from the twin to the base).
                            // Ordinary inlinees stay inside this O3 code and need no standalone build
                            // unless a replacement drops the inline and emits a direct call below.
                            let warm_image = u.cache.as_ref().is_some_and(|c| c.has_startup_image());
                            if !warm_image {
                                for &c in &inlined {
                                    if c != id && (c as usize) < u.fns.len() && !u.fns[c as usize].is_compiled()
                                        && u.plain_twin_of(c).is_some_and(|t| {
                                            (t as usize) < u.fns.len()
                                                && (u.fns[t as usize].is_compiled() || u.fns[t as usize].meta().rir.is_some())
                                        })
                                    {
                                        o1v_enqueue(up, c, true);
                                    }
                                }
                            }
                            // The same applies to the standalone bodies called by its new code.
                            let reached = collect_uncompiled_replacement_callees(u, id, inlined.iter().copied(), &relocs);
                            for callee in reached {
                                o1v_enqueue(up, callee, true);
                            }
                        }
                        O3_INSTALL_REC[0].fetch_add(1, Ordering::Relaxed);
                        O3_INSTALL_REC[1].fetch_add(cpu_ns() - tr, Ordering::Relaxed);
                    }
                } else if !pool && !frame_fits && !unverified && !inspect_o3_on() {
                    if let Some(mut c) = u.cache.take() {
                        c.record_tier_parked(u, id);
                        u.cache = Some(c);
                    }
                }
                // SPEC-V: the unverified callees this code holds: a failed verdict of one makes it
                // built again (sweep_verdicts); the root's earlier builds' entries go
                u.record_unverified_inlines(id, &unverified_inl);
                // the slots its hot sites call through their body words (Reloc::Body, past their
                // entry marks) are reached with it, as its inlined ones are
                if !u.aux { crate::harness::reach::note(id, inlined.iter().copied().chain(body_calls(&relocs))); }
                if pool {
                    note_body_deps(u, id, inlined.iter().copied());
                    for &c in listed {
                        if c != id { note_inlined_copy(u, c, id); }
                    }
                    // Allocate profile order on the owner, after checking the
                    // version captured with the actual measured inputs.
                    let profile_gen = if profiled {
                        let previous = u.pool_incumbent(id).map_or(0, |v| v.profile_gen);
                        let Some(next) = previous.checked_add(1) else { return false };
                        next
                    } else { 0 };
                    let Ok(at) = u.promote_pool_o3(id, ticket, &code, &relocs, &map, used_features,
                        &inlined, &nounwind_used, &o3_digest, profile_gen, false)
                        else { return false };
                    if o3_first() { installed_first(u, at); }
                    u.stats.tier1_installed += 1;
                    u.stats.tier1_code_bytes += code.len() as u64;
                    for (n, t) in u.stats.inline_rules.iter_mut().zip(rule_tally) { *n += t; }
                    TIER1_INSTALLS.fetch_add(1, Ordering::Relaxed);
                    busy::note(busy::O3);
                    crate::boot_stats::o3_installed(id, u.aux, code.len());
                    crate::inspect::tierlog::note(id, crate::inspect::tierlog::ev::O3_INSTALLED, 0, t2 - t1, at);
                    bail_done(up, id);
                    return true;
                }
                let promoted = u.fns[id as usize].is_compiled() && !u.fns[id as usize].is_o3(Ordering::Acquire)
                    && (!baseline || !u.fns[id as usize].is_o3_baseline(Ordering::Acquire));
                if !baseline {
                    u.fns[id as usize].set_o3(true, Ordering::Relaxed);
                    u.fns[id as usize].set_o3_baseline(false, Ordering::Release);
                }
                if o3_first() {
                    // Only final O3 suppresses the call counter in install_compiled.
                    let rec = tier_rec(&u.slots, id);
                    if !baseline && u.tier1.is_some() {
                        (*rec.add(3)).store(T_QUEUED, Ordering::Release);
                    }
                    for &c in listed {
                        u.exec_event(c, "inline");
                        if c != id {
                            note_inlined_copy(u, c, id);
                        }
                    }
                    u.stats.tier1_installed += 1;
                    for (n, t) in u.stats.inline_rules.iter_mut().zip(rule_tally) { *n += t; }
                    TIER1_INSTALLS.fetch_add(1, Ordering::Relaxed);
                    busy::note(busy::O3);
                    crate::boot_stats::o3_installed(id, u.aux, code.len());
                    // (what it inlined is what its code took in: its group follows their
                    // generation, invalid::group_of)
                    note_body_deps(u, id, inlined.iter().copied());
                    let a = {
                        let _as = code_as(CodeKind::new(tier::O3, if baseline { origin::O3_BASELINE } else { origin::FRESH }));
                        let install = || install_compiled(up, id, &code, map, &relocs, None, None);
                        if demand.is_some() { park_slot(id, install) } else { install() }
                    };
                    {
                        let u = &mut *up;
                        if baseline && u.fns[id as usize].is_compiled() {
                            let f = &mut u.fns[id as usize];
                            if f.meta_mut().spec.take().is_some() {
                                f.meta_mut().spec_state = 2;
                                u.reload_specs.remove(&id);
                            }
                            o3_baseline::note_linked(f);
                        }
                        let at = u.fns[id as usize].code;
                        let mut c = u.code.write().unwrap_or_else(|e| e.into_inner());
                        c.note_inlined(at, &inlined);
                        c.note_digest(at, Some(o3_digest.clone()), crate::gate::DigestOrigin::O3First);
                    }
                    installed_first(&mut *up, a);
                    // Tier 4: verified superoptimised code for this fn replaces its O3 code
                    if !baseline { crate::superopt::jit_link::on_o3_installed(up, id); }
                    true
                } else {
                // an interpreted function's O3 build is its relocatable form (interp/blob.rs)
                let blob = relax_codegen::interp::blob::is_blob(&code);
                let unwind = if blob { SplitUnwindInfo::no_trailer(code.len()) } else { relax_backend::rir::split_unwind_info(&code) };
                let code = code[..unwind.code_len].to_vec();
                let u = &mut *up;
                let te = cpu_ns();
                let o3_group = if blob { None } else { crate::invalid::group_of(u, id, 0, &inlined) };
                // (placed here, not by install_code: what its guards read is noted as there)
                note_code_guard_reads(u, &relocs);
                let at = if blob {
                    u.emit_or_redirect(&code, &relocs, "O3").expect("O3 interpreted code installs")
                } else {
                    match o3_group {
                        Some(_) => u.emit_grouped(o3_group, &code, &relocs),
                        None => u.emit_hot(&code, &relocs),
                    }.expect("O3 code links (checked)")
                };
                u.mark_interpreted(id, at);
                // what its code references (CodeTables::refs: the real-time walk reads it); real-time
                // code: its new references were walked before this install (realtime_before_install)
                let refs = CodeRefs::of_relocs(u, &relocs);
                realtime_installed(up, id, refs.as_ref(), std::panic::Location::caller());
                if !blob {
                    code_growth(if sandboxed { GROW_MODULE } else if u.retiers.contains_key(&id) { GROW_REOPT } else { GROW_TIERUP }, code.len());
                }
                o3_owner(2, te);
                let tx = cpu_ns();
                // Twin spaces can precede the last host code in the address index.
                if !blob {
                    let kind = inspect_o3_kind().unwrap_or(CodeKind::new(tier::O3, if baseline { origin::O3_BASELINE } else { origin::FRESH }));
                    let _as = code_as(kind);
                    let twin = matches!(*u.fns[id as usize].key(), FnKey::Sandbox(_));
                    u.code.write().unwrap_or_else(|e| e.into_inner()).install_body(at, code.len() as u32,
                        id, unwind.host, unwind.part, kind, twin, Some(&inlined),
                        Some((Some(o3_digest.clone()), crate::gate::DigestOrigin::O3)), Some(refs), crate::clock::ms_since_start() as u32);
                    u.notify_code_indexed(id, code.len() as u32, kind);
                } else {
                    u.code.write().unwrap_or_else(|e| e.into_inner()).note_refs(at, refs);
                }
                if perf_map_on() {
                    perf_map(at, code.len(), &format!("{} [O3]", u.fns[id as usize].name()));
                }
                // (SPCS: an alias whose O3 take ran stops running its exemplar's code)
                if u.fns[id as usize].alias_of().is_some() {
                    u.detach_alias(id);
                    u.fns[id as usize].set_compiled(true);
                }
                let f = &mut u.fns[id as usize];
                let old_map = std::mem::take(&mut f.meta_mut().pc_map);
                let row = (f.code, f.code_len, old_map, f.patch_gen());
                crate::zone_alloc::slots_with(|| f.meta_mut().history.get_or_insert_with(Default::default).retired.push(row));
                f.code = at;
                f.code_len = code.len() as u32;
                f.meta_mut().pc_map = PcMap::new(&map);
                f.version += 1;
                if let Some(g) = o3_group {
                    crate::invalid::note_install(u, g, id, at, code.len() as u32, u.fns[id as usize].version);
                }
                u.note_first_code(id);
                crate::inspect::patches::code_installed(u, id);
                let slot = SlotWord::of(&u.slots, id);
                slot.store(at, Ordering::SeqCst);
                u.propagate_aliases(id, at);
                if baseline {
                    // The worker consumed the old tier's stub. Count from the new body.
                    u.arm_after_patch(id, at);
                    u.fns[id as usize].set_base_code(false, Ordering::Relaxed);
                    o3_baseline::note_linked(&u.fns[id as usize]);
                }
                // SPEC-V: a base borrowing this twin runs its O3 code; this code's uncompiled callees
                // whose twins ran borrow their code (as Unit::install_unchecked does)
                if matches!(*u.fns[id as usize].key(), FnKey::Plain(_)) {
                    u.follow_twin(id);
                }
                if TWINS_RAN.load(Ordering::Relaxed) > 0 {
                    u.borrow_callees(relocs.iter().filter_map(|r| match r.target { relax_backend::rir::Reloc::Call(c) | relax_backend::rir::Reloc::Body(c) => Some(c), _ => None }));
                }
                o3_owner(3, tx);
                let tn = cpu_ns();
                // a patch of an inlined callee recompiles this slot (live.rs)
                let n_inl = inlined.len();
                for &c in listed {
                    u.exec_event(c, "inline");
                    note_inlined_copy(u, c, id);
                }
                o3_owner(4, tn);
                let tr = cpu_ns();
                // never-run callees kept as calls (cold at the walk): rebuilt once one turns hot
                let mut again = false;
                for c in cold_left {
                    crate::zone_alloc::kept_with(|| {
                        let v = u.kept_users.entry(c).or_default();
                        if !v.contains(&id) {
                            v.push(id);
                        }
                    });
                }
                // this build is the proof that `id` is hot: the O3 code that kept calls to it is
                // built again, now with it to inline
                if let Some(users) = u.kept_users.remove(&id) {
                    for t in users {
                        if t != id {
                            u.retier(t);
                        }
                    }
                }
                // callees its snapshot left out as unverified that are verified by now (the rest:
                // sweep_verdicts queues this build again when their verdicts come)
                {
                    let mut a = UNVERIFIED_LEFT.lock().unwrap_or_else(|e| e.into_inner());
                    a.retain(|&(k, c, r)| {
                        if k != up as usize || r != id || u.fns[c as usize].is_unverified(Ordering::Relaxed) {
                            return true;
                        }
                        again = true;
                        false
                    });
                }
                // unverified code whose root was verified while it was built: built again as
                // verified code (the verdict sweep saw no O3 code to relower yet)
                if built_unverified && !unverified_now && !matches!(*u.fns[id as usize].key(), FnKey::Plain(_)) && u.verdict_clean(id) {
                    again = true;
                }
                if again {
                    u.retier(id);
                }
                o3_owner(6, tr);
                let tt = cpu_ns();
                // SPEC-V: a twin tiered up: its warm callers that are verified by now are lowered
                // again, so they call the base slot (which the twin's samples heat as well)
                if !baseline && matches!(*u.fns[id as usize].key(), FnKey::Plain(_)) {
                    let tc = twin_callers(u, &[], Some(id));
                    if specv_trace() {
                        let l = |v: &Vec<u32>| format!("{} [{}]", v.len(), v.iter().take(4).map(|&c| format!("#{} {}", c, short_name(&u.fns[c as usize].name()))).collect::<Vec<_>>().join(", "));
                        eprintln!("specv @{:.3} twin O3 #{} {}: callers unverified {} / verified-O3 {} / verified-below-O3 {}", wall_ns() as f64 / 1e9, id, short_name(&u.fns[id as usize].name()), l(&tc.unverified), l(&tc.o3), l(&tc.below));
                    }
                    for &c in &tc.o3 {
                        u.retier(c);
                    }
                    relower_twin_callers(up, &tc);
                    twin_base_build(up, id, true);
                }
                o3_owner(5, tt);
                bail_done(up, id);
                u.stats.code_bytes += code.len() as u64;
                u.stats.tier1_code_bytes += code.len() as u64;
                u.stats.tier1_installed += 1;
                for (n, t) in u.stats.inline_rules.iter_mut().zip(rule_tally) { *n += t; }
                TIER1_INSTALLS.fetch_add(1, Ordering::Relaxed);
                if promoted { jit_obs().inc_tier_promotions(1); }
                busy::note(busy::O3);
                crate::boot_stats::o3_installed(id, u.aux, code.len());
                crate::inspect::tierlog::note(id, crate::inspect::tierlog::ev::O3_INSTALLED, 0, t2 - t1, at);
                if tier1_trace() {
                    trace_build(u, id, "installed", t2 - t1);
                }
                if tier1_install_trace() {
                    eprintln!("tier1: {} installed ({} bytes, {} callees inlined, {:.1} ms build, {:.1} ms snapshot)", u.fns[id as usize].name(), code.len(), n_inl, (t2 - t1) as f64 / 1e6, owner_ns.get() as f64 / 1e6);
                    let mut left = Vec::new();
                    for (c, cold, snap) in &left_calls {
                        let n = u.fns[*c as usize].meta().rir.as_ref().map(|r| relax_codegen::opt::inst_count(r)).unwrap_or(0);
                        let s = if *snap == 255 { format!(" nosnap{}", if u.fns[*c as usize].meta().rir.is_none() { "(norir)" } else { "" }) } else { format!(" a{}", snap) };
                        left.push(format!("{}[{}]{}{}", u.fns[*c as usize].name(), n, s, if *cold { " (cold)" } else { "" }));
                    }
                    eprintln!("  calls left: {}", left.join(", "));
                }
                // Tier 4: verified superoptimised code for this fn replaces its O3 code
                if !baseline { crate::superopt::jit_link::on_o3_installed(up, id); }
                true
                }
            }
            _ => {
                let why = match &built {
                    Err(_) => "build panicked",
                    Ok(Err(_)) => "codegen error",
                    Ok(Ok(_)) if PATCH_EPOCH.load(Ordering::SeqCst) != epoch || PATCH_OPEN.load(Ordering::SeqCst) => "patch changed meanwhile",
                    Ok(Ok(_)) if u.fns[id as usize].version != version => "slot changed meanwhile",
                    Ok(Ok((_, _, _, _, (inlined, ..)))) if inlined_rejected(u, &unverified_in, inlined) => "inlined a rejected callee",
                    Ok(Ok(_)) if !o3_first() && u.lean_now() => "the code window is lean",
                    Ok(Ok(_)) if reach && u.fns[id as usize].is_compiled() => "compiled meanwhile",
                    Ok(Ok(_)) => "link check failed",
                };
                if why == "the code window is lean" {
                    u.lean_refused.fetch_add(1, Ordering::Relaxed);
                }
                drop_why(up, why);
                // (the slot changed: which code went in, kind + 1, for the tier log)
                let now_kind = if why == "slot changed meanwhile" {
                    let u = &*up;
                    u.code.try_read().ok().map_or(0, |t| t.kind_of(u.fns[id as usize].code).pack() as u64 + 1)
                } else {
                    0
                };
                crate::inspect::tierlog::note(id, crate::inspect::tierlog::ev::O3_DROPPED, match why {
                    "build panicked" => crate::inspect::tierlog::DROP_PANIC,
                    "codegen error" => crate::inspect::tierlog::DROP_CODEGEN,
                    "patch changed meanwhile" => crate::inspect::tierlog::DROP_PATCH,
                    "slot changed meanwhile" => crate::inspect::tierlog::DROP_SLOT_CHANGED,
                    "the code window is lean" => crate::inspect::tierlog::DROP_LEAN,
                    _ => crate::inspect::tierlog::DROP_LINK,
                }, now_kind, 0);
                let u = &mut *up;
                u.stats.tier1_dropped += 1;
                // The slot got other code while this build ran -- nearly always its O2 build from
                // the relax-O2 worker, queued together with this one (tier1_thread: o2_hot) and
                // finished first. The slot is T_QUEUED (it no longer counts calls), so a dropped
                // build left hot code at O2 for the rest of the run (a game: 917 of 3,388 O3
                // builds dropped this way, 17% of the main thread's JIT samples in O2 code at
                // steady state). Build it again from the new version (retier: RETIERS times at most
                // per slot, so a slot a patch keeps changing is not chased).
                if why == "slot changed meanwhile" && !u.fns[id as usize].is_o3(Ordering::Relaxed) {
                    u.retier(id);
                }
                if why == "patch changed meanwhile" {
                    u.count_again_after_patch(id);
                }
                // SPEC-V: a callee it took in unverified was rejected meanwhile: built again
                // without it (the snapshot leaves a rejected callee out)
                if why == "inlined a rejected callee" {
                    u.retier_fix(id);
                }
                if tier1_trace() {
                    let what = match &built {
                        Ok(Ok(_)) if PATCH_EPOCH.load(Ordering::SeqCst) != epoch || PATCH_OPEN.load(Ordering::SeqCst) => "dropped(patch)".to_string(),
                        Ok(Ok(_)) if u.fns[id as usize].version != version => "dropped(version)".to_string(),
                        Ok(Ok(_)) => "dropped(link)".to_string(),
                        Ok(Err(e)) => format!("dropped(err: {})", e.chars().take(120).collect::<String>()),
                        Err(_) => "dropped(panic)".to_string(),
                    };
                    trace_build(u, id, &what, t2 - t1);
                }
                false
            }
        };
        if churn_on() {
            churn_note(up, id, cpu_ns().saturating_sub(t0), ok);
        }
        ok
    });
    if first {
        O3_FIRST_AT.with(|c| c.set(first_at.get()));
    }
    if reach {
        O3_REACH.with(|c| c.set(Some(walked.get())));
    }
    if let Some(m) = measure.as_mut() { m.installed = ok; }
    drop(measure);
    ok
}

/// Set aside earlier candidates' fronts while preparing one candidate. A bail drains the
/// noted fronts, so it must see only this candidate's requests. Restore the rest on every exit.
struct Renote(Vec<u32>);
impl Drop for Renote {
    fn drop(&mut self) { owner::note_needs(std::mem::take(&mut self.0)); }
}

/// An O3 build's inline candidates (`ids`, their bodies checked and lowered ahead): the fronts of
/// their O1 builds, deferring the optimisation (a publish; o2_begin's pattern). Returns the
/// preparations, the slots left out with the fronts they bailed on (they needed a front the take
/// may not run, rule I-PURE, or the process ends on another thread), the slots that asked for their
/// own inline candidates first (inside a build tree's take: build_children, then they go again),
/// and how many of `ids` it looked at: a background take stops between candidates once a program request waits (the
/// main thread's frame among them: a take of many candidates held the owner 13.4 ms while the UI
/// waited, 11-22), and the caller takes the rest in its next publish, after the owner served it.
pub(super) unsafe fn o3_candidates_begin(up: *mut Unit, ids: &[(u32, RirMode)]) -> (Vec<(u32, Prep)>, Vec<(u32, Vec<u32>)>, Vec<(u32, Vec<(u32, u8)>)>, usize) {
    let mut preps = Vec::new();
    let mut gave = Vec::new();
    let mut asked = Vec::new();
    let _kept = KeptCopies;
    // (instrument) owner cpu per candidate by outcome: prepared, gave back (bailed), skipped
    struct Outcome(u64, std::cell::Cell<usize>);
    impl Drop for Outcome {
        fn drop(&mut self) { o3_owner(self.1.get(), self.0); }
    }
    let mut looked = ids.len();
    for (i, &(c, mode)) in ids.iter().enumerate() {
        if i > 0 && owner::bailing() && owner::program_waiting() {
            looked = i;
            break;
        }
        let _renote = Renote(owner::take_needs());
        let outcome = Outcome(cpu_ns(), std::cell::Cell::new(10));
        let preps0 = O3_OWNER[20].load(Ordering::Relaxed);
        let count_preps = |i: usize| { O3_OWNER[i].fetch_add(O3_OWNER[20].load(Ordering::Relaxed) - preps0, Ordering::Relaxed); };
        let u = &*up;
        let f = &u.fns[c as usize];
        if f.is_building() || f.is_inflight(Ordering::Acquire) || f.meta().build_err.is_some() {
            cand_skip(if f.is_building() { 0 } else if f.is_inflight(Ordering::Acquire) { 1 } else { 2 });
            continue;
        }
        let is_upgrade = mode == RirMode::Normal && f.meta().rir.is_some();
        if !splits_off_owner(u, c, is_upgrade) {
            cand_skip(3);
            continue;
        }
        // an upgrade of baseline (or SPEC-V unverified) RIR to normal RIR, as build_rir_unguarded
        // makes it: from the lowering the baseline RIR kept (none kept: lowered again); one it would
        // lower again (calls to twins, missing disjoint-index checks) or a slot without a clean
        // verdict is left to the snapshot's own build
        let lowered = if is_upgrade {
            if !u.refresh_verified(c) {
                cand_skip(4);
                continue;
            }
            let Some(r) = &f.meta().rir else { cand_skip(5); continue };
            if !upgradable(r) {
                cand_skip(6);
                continue;
            }
            if r.plain_calls || !f.is_d3_lowered(Ordering::Relaxed) && u.disjoint_checks(c).is_some() {
                if tier1_trace() { eprintln!("O3 cand #{} {} gave back: relower (plain calls {})", c, short_name(&f.name()), r.plain_calls); }
                cand_skip(7);
                gave.push((c, Vec::new()));
                continue;
            }
            f.meta().lowering.as_deref().cloned()
        } else {
            if f.meta().rir.is_some() {
                cand_skip(8);
                continue;
            }
            if mode == RirMode::Normal {
                let _ = u.refresh_verified(c);
            }
            None
        };
        (&mut *up).check_before_lowering(c);
        if begin_build(up, c).is_err() {
            cand_skip(9);
            continue;
        }
        let depth0 = BUILD_STACK.try_with(|s| s.borrow().len()).unwrap_or(0);
        // the lowerings ahead its preparation takes for its own inline candidates (the fronts of
        // earlier rounds): given back when it gives back, so its next try -- or the next candidate
        // of this take that inlines them too -- takes them again (their RIR is stored only by a
        // finish). Lost, each was needed again and never fronted again: a warm launch's O3 builds
        // left their deeper candidates out for good, the hot fn's code stayed calls
        let back = TakenBack::start();
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| prepare_rir_from(up, c, true, lowered, mode)));
        if r.is_err() {
            let open: Vec<(usize, u32)> = BUILD_STACK.try_with(|s| s.borrow()[depth0.min(s.borrow().len())..].to_vec()).unwrap_or_default();
            for (unit, x) in open.into_iter().rev() {
                end_build(unit as *mut Unit, x);
            }
        }
        end_build(up, c);
        if matches!(r, Ok(Ok(_))) {
            TakenBack::keep_for_copies();
        }
        drop(back);
        match r {
            Ok(Ok((p, _))) => { cand_skip(13); outcome.1.set(8); count_preps(18); preps.push((c, p)) }
            Ok(Err(e)) if e == YIELDED || e == NEEDS_FRONT => {
                if tier1_trace() { eprintln!("O3 cand #{} {} gave back: {}", c, short_name(&(&*up).fns[c as usize].name()), if e == YIELDED { "yielded" } else { "needs a front" }); }
                cand_skip(10); outcome.1.set(9); count_preps(17); gave.push((c, Vec::new()))
            }
            // the fronts it needs go to the snapshot's next round (owner::take_needs); the inline
            // candidates it asked for are built first (build_children)
            Err(p) if p.is::<crate::preempt::PublishBail>() => {
                let mut slots = Vec::new();
                let mut builds = None;
                if let Ok(b) = p.downcast::<crate::preempt::PublishBail>() {
                    if tier1_trace() { eprintln!("O3 cand #{} {} gave back: bail {} (slots {:?}, builds {})", c, short_name(&(&*up).fns[c as usize].name()), b.what, b.slots, b.builds.len()); }
                    if b.what == "build" {
                        builds = Some(b.builds);
                    } else {
                        slots = b.slots.clone();
                        owner::note_needs(b.slots);
                    }
                }
                cand_skip(11);
                outcome.1.set(9);
                count_preps(17);
                match builds {
                    Some(b) => asked.push((c, b)),
                    None => gave.push((c, slots)),
                }
            }
            Err(p) if p.is::<crate::preempt::OwnerBusy>() => std::panic::resume_unwind(p),
            _ => cand_skip(12),
        }
    }
    (preps, gave, asked, looked)
}

pub(super) fn cand_skip(i: usize) {
    CAND_SKIP[i].fetch_add(1, Ordering::Relaxed);
}

pub(super) const O3_OWNER_NAMES: [&str; 24] = ["install", "link-check", "emit", "index", "inlined", "twin-callers", "retier", "refused",
    "cand-take prepped", "cand-take bailed", "cand-take skipped", "cand-finish", "root-t0 not-split", "root-t0 split-tried", "root-up not-split", "root-up split-tried",
    "", "preps in bailed cand-takes#", "preps in prepped cand-takes#", "lowering taken in takes", "preps in takes#", "", "", ""];

/// O3_OWNER[i] += this thread's cpu since `t`
#[inline]
pub(super) fn o3_owner(i: usize, t: u64) {
    O3_OWNER[i].fetch_add(cpu_ns().saturating_sub(t), Ordering::Relaxed);
}

pub(crate) fn o3_owner_summary() -> String {
    O3_OWNER_NAMES.iter().enumerate().filter(|(i, n)| !n.is_empty() && O3_OWNER[*i].load(Ordering::Relaxed) > 0)
        .map(|(i, n)| match n.strip_suffix('#') {
            Some(n) => format!("{} {}", n, O3_OWNER[i].load(Ordering::Relaxed)),
            None => format!("{} {:.0} ms", n, O3_OWNER[i].load(Ordering::Relaxed) as f64 / 1e6),
        }).collect::<Vec<_>>().join(", ")
}

pub(crate) fn cand_skip_summary() -> String {
    const N: [&str; 27] = ["building", "inflight", "build-err", "key", "unverified", "no-rir", "not-upgradable", "relower", "has-rir", "begin-err", "needs-front", "bail", "other", "PREPPED", "fin-epoch", "fin-building", "fin-not-replacing", "FIN-STORED", "fin-opt-err",
        "owner-up:no-split", "owner-up:gave", "owner-up:prepped", "owner-up:skipped", "owner-t0:no-split", "owner-t0:gave", "owner-t0:prepped", "owner-t0:skipped"];
    N.iter().enumerate().filter_map(|(i, n)| { let v = CAND_SKIP[i].load(Ordering::Relaxed); (v > 0).then(|| format!("{} {}", n, v)) }).collect::<Vec<_>>().join(", ")
}

/// Slots whose O1 build (`upgrade`: of their baseline RIR to normal RIR) o3_candidates_begin
/// prepares in a take and the caller optimises off the owner: fn instances, closures and
/// unverified-mode twins (their fronts are made ahead: prefront_slot), and generated bodies
/// with retained RIR or installed code in the resident baseline sweep. A warm link has
/// no RIR, but a named shim or glue body can be regenerated without a source front.
pub(super) fn splits_off_owner(u: &Unit, c: u32, upgrade: bool) -> bool {
    match u.fns[c as usize].key() {
        FnKey::Inst(d, args) => matches!(u.prog.def(*d).kind, DefKind::Fn | DefKind::AssocFn)
            && !args.iter().any(|t| u.tcx.tys.depth(*t) > INSTANCE_DEPTH_LIMIT),
        FnKey::Closure(..) | FnKey::Plain(_) => true,
        FnKey::Glue(..) | FnKey::Shim(_) => upgrade || o3_baseline::enabled()
            && u.fns[c as usize].is_compiled() && is_synthetic_inline_key(u.fns[c as usize].key()),
        FnKey::Sandbox(_) | FnKey::Ctfe(_) => false,
    }
}

/// Callees one publish of an O3 snapshot's walk visits (the round goes on in the next publish)
pub(super) const WALK_ITEMS: usize = 128;

/// What an O3 snapshot's walk copies of a slot it visited, in its publish (after ensure_rir): the
/// level scans and the assembly read only these, the RIR (immutable) and prog/tcx, so they run off
/// the owner when the build is prefronted (o3_next_level, o3_assemble).
pub(super) struct O3View {
    pub(super) rir: Option<std::sync::Arc<relax_backend::rir::Func>>,
    /// Treat as cold for the inline budget and the walk of its callees.
    pub(super) cold: bool,
    expand: bool,
}

fn o3_local_peer(u: &Unit, id: u32, c: u32) -> bool {
    matches!(*u.fns[c as usize].key(), FnKey::Inst(d, _) if u.prog.def(d).krate != u.core_crate
        && slot_crate(&u.prog, &u.fns, id) == Some(u.prog.def(d).krate))
}

/// The owner's copy of slot `c` in the walk's publish. Before the first execution,
/// lack of history is weak evidence of a cold call. Let the usual inliner score
/// local helpers and explicit hints. Preserve cold, diverging and panic paths.
pub(super) fn o3_view(u: &Unit, c: u32, first_root: Option<u32>) -> O3View {
    let f = &u.fns[c as usize];
    let mut cold = !f.is_compiled() && !f.is_ran_before(Ordering::Relaxed) && !u.has_copies(c);
    if let Some(id) = first_root.filter(|_| cold && f.meta().rir.is_some()) {
        let hinted = matches!(*f.key(), FnKey::Inst(d, _) if inline_attrs(&u.prog, d) & relax_codegen::opt::ATTR_HINT != 0);
        if hinted || o3_local_peer(u, id, c) { cold = is_cold_fn(u, c); }
    }
    // Only the owner may inspect the single-reference state. The level scan
    // can then use this decision without reading live reference counts.
    let expand = f.meta().rir.as_ref().is_some_and(|r| {
        let Some(id) = first_root else { return true };
        if relax_backend::stats::opt_off(&u.prog.session.options, "-o3snapgate") { return true; }
        if is_cold_fn(u, c) { return false; }
        let limits = relax_codegen::opt::InlineLimits::tier1();
        let n = relax_codegen::opt::inst_count(r);
        if n <= limits.chain_insts { return true; }
        callee_attrs(&u.sandbox, &u.prog, &u.tcx, &u.fns, u.core_crate, c, true, true, unverified_root(&u.fns, id))
            .is_ok_and(|attrs| attrs & relax_codegen::opt::ATTR_ALWAYS != 0
                || (attrs & relax_codegen::opt::ATTR_CHAIN != 0 && n <= limits.chain_single_insts && u.single_ref(c)))
    });
    O3View { rir: f.meta().rir.clone(), cold, expand }
}

/// RELAX_NOINL_CALLEE in the O3 walk of root `id` (Tier1Cfg::noinl_callee): callee `c` stays a call.
/// Left out of the walk, not only the snapshot: an install waits for no body of a callee the walk
/// never visited. (Also off the owner: a unit's tier config is set before its O3 builds.)
pub(super) unsafe fn o3_noinl_callee(up: *const Unit, id: u32, c: u32) -> bool {
    let (tier1, fns) = (&*std::ptr::addr_of!((*up).tier1), &*std::ptr::addr_of!((*up).fns));
    let out = tier1.as_ref().and_then(|t| t.noinl_callee.as_deref()).is_some_and(|p| name_matches(&fns[c as usize].name(), p));
    if out && relax_codegen::opt::inline_trace(&fns[id as usize].name()) {
        eprintln!("inline-trace-snap {}: out fn#{} {} (RELAX_NOINL_CALLEE)", fns[id as usize].name(), c, fns[c as usize].name());
    }
    out
}

/// The next level of an O3 snapshot's walk: the calls (and taken addresses) in the frontier's RIR
/// outside cold blocks, skipping never-run bodies the cost model does not admit. Reads only the
/// views, immutable slot keys and prog/tcx (off the owner: under a front read).
pub(super) unsafe fn o3_next_level(up: *mut Unit, (prog, tcx): (&Program, &Tcx), options: &crate::options::Options, id: u32, inline_all: bool, frontier: &[u32], views: &HashMap<u32, O3View>,
    callees: &mut Vec<u32>, seen: &mut std::collections::HashSet<u32>) -> Vec<u32> {
    let (fns, core) = (&*std::ptr::addr_of!((*up).fns), *std::ptr::addr_of!((*up).core_crate));
    let mut next = Vec::new();
    for &c in frontier {
        let Some(v) = views.get(&c) else { continue };
        if !v.expand { continue; }
        if let Some(r) = &v.rir {
            // Only cold, nontrivial bodies need the cost model to expose their calls.
            if v.cold && relax_codegen::opt::inst_count(r) > relax_codegen::opt::INLINE_FREE_INSTS {
                let admits = !relax_backend::stats::opt_off(options, "-costmodel")
                    && callee_attrs(&*std::ptr::addr_of!((*up).sandbox), prog, tcx, fns, core, c, inline_all, true, unverified_root(fns, id))
                        .is_ok_and(|attrs| relax_codegen::opt::rustc_inline_cost(r, c) <= relax_codegen::opt::rustc_inline_threshold(r, attrs));
                if !admits { continue; }
            }
            for b in &r.blocks {
                if matches!(b.term, relax_backend::rir::Term::Unreachable | relax_backend::rir::Term::Resume) {
                    continue;
                }
                for i in &b.insts {
                    // calls, and functions whose address is taken (a call through it becomes
                    // a direct call in O3: `.map(GlyphId)`)
                    let x = match i {
                        relax_backend::rir::Inst::Call(relax_backend::rir::Callee::Fn(x), _, _) | relax_backend::rir::Inst::FnAddr(_, x) => x,
                        _ => continue,
                    };
                    if *x != id && callees.len() >= 1024 && !seen.contains(x) && relax_codegen::opt::inline_trace(&fns[id as usize].name()) {
                        eprintln!("inline-trace-snap {}: out fn#{} {} (1024 candidates)", fns[id as usize].name(), x, fns[*x as usize].name());
                    }
                    if *x != id && callees.len() < 1024 && seen.insert(*x) && !o3_noinl_callee(up, id, *x) {
                        callees.push(*x);
                        next.push(*x);
                    }
                }
            }
        }
    }
    next
}

/// An O3 snapshot: the inline candidates (slot, RIR, attrs), the single-reference ones with
/// their one owner, the candidates' PGO counts.
pub(super) struct O3Assembled {
    pub(super) snap: Vec<(u32, std::sync::Arc<relax_backend::rir::Func>, u8)>,
    /// called once in the snapshot, by (candidate, its owner): singles if referenced once and not
    /// recursive (owner state: o3_assemble_owner)
    pub(super) single_cands: Vec<(u32, u32)>,
    pub(super) singles: HashMap<u32, u32>,
    pub(super) snap_counts: Vec<(u32, Vec<f32>)>,
    /// SPEC-V: callees left out as unverified (never inlined before their verdict): the build is
    /// queued again once they are verified (UNVERIFIED_LEFT, owner part), their verdicts first
    pub(super) unverified_left: Vec<u32>,
    /// SPEC-V: the build is unverified code (`unverified_root` at the snapshot): it may inline
    /// unverified callees (`unverified_in`), never cached, rebuilt once its root is verified
    pub(super) root_unverified: bool,
    has_contracts: bool,
    /// SPEC-V: unverified callees in the snapshot (only into an unverified root; one whose verdict
    /// failed is taken out by the owner part): a failed verdict of one invalidates the build's code
    /// (UNVERIFIED_IN)
    pub(super) unverified_in: Vec<u32>,
    /// the build's root slot
    pub(super) root: u32,
}

/// SPEC-V: whether slot `id`'s builds are unverified code: a body without a clean verdict yet
/// (flagged) or an unverified-mode twin.
pub(super) fn unverified_root(fns: &crate::conc::AppendVec<FnEntry>, id: u32) -> bool {
    let f = &fns[id as usize];
    f.is_unverified(Ordering::Relaxed) || matches!(*f.key(), FnKey::Plain(_))
}

/// The snapshot from the walk's views (the views, immutable slot keys and prog/tcx; off the
/// owner: under a front read).
pub(super) unsafe fn o3_assemble(up: *mut Unit, (prog, tcx): (&Program, &Tcx), id: u32, rir: &relax_backend::rir::Func,
    callees: &[u32], views: &HashMap<u32, O3View>, inline_all: bool) -> O3Assembled {
    let ta = cpu_ns();
    let (fns, core) = (&*std::ptr::addr_of!((*up).fns), *std::ptr::addr_of!((*up).core_crate));
    let mut snap: Vec<(u32, std::sync::Arc<relax_backend::rir::Func>, u8)> = Vec::new();
    let mut unverified_left: Vec<u32> = Vec::new();
    let mut unverified_in: Vec<u32> = Vec::new();
    let root_unverified = unverified_root(fns, id);
    // RELAX_INLINE_TRACE: the candidates this snapshot leaves out, and why (the inliner's
    // trace names them only as fn#<slot>)
    let trace = relax_codegen::opt::inline_trace(&fns[id as usize].name());
    if trace {
        eprintln!("inline-trace-snap {}: {} candidates", fns[id as usize].name(), callees.len());
    }
    for &c in callees {
        let Some(v) = views.get(&c) else {
            if trace { eprintln!("inline-trace-snap {}: out fn#{} {} (no view)", fns[id as usize].name(), c, fns[c as usize].name()); }
            continue;
        };
        let attrs = match callee_attrs(&*std::ptr::addr_of!((*up).sandbox), prog, tcx, fns, core, c, inline_all, true, root_unverified) {
            Ok(a) if xcrate_unavailable(prog, fns, core, id, c) => (a & !relax_codegen::opt::ATTR_HINT) | relax_codegen::opt::ATTR_XCRATE,
            Ok(a) => a,
            Err(why) => {
                if trace { eprintln!("inline-trace-snap {}: out fn#{} {} ({})", fns[id as usize].name(), c, fns[c as usize].name(), why); }
                // (a twin is unverified code for good: its flag never clears, so a wait for it would
                // never end, and o3_settled with it)
                if fns[c as usize].is_unverified(Ordering::Relaxed) && !matches!(*fns[c as usize].key(), FnKey::Plain(_)) { unverified_left.push(c); }
                continue;
            }
        };
        if trace && v.rir.is_none() {
            eprintln!("inline-trace-snap {}: out fn#{} {} (no RIR)", fns[id as usize].name(), c, fns[c as usize].name());
        }
        if let Some(r) = &v.rir {
            let attrs = if v.cold { attrs | relax_codegen::opt::ATTR_COLD } else { attrs };
            if root_unverified && (fns[c as usize].is_unverified(Ordering::Relaxed) || matches!(*fns[c as usize].key(), FnKey::Plain(_))) {
                unverified_in.push(c);
            }
            snap.push((c, r.clone(), body_attrs(prog, tcx, fns, c, r, attrs)));
        }
    }
    // Freeze both the single-reference fact and its O1 owner before unlocking.
    // An exposed call is eligible only while inlining that owner's body, never just
    // because an unrelated snapshot body happened to reference the same slot.
    let mut owners = HashMap::new();
    for (owner, body) in std::iter::once((id, rir)).chain(snap.iter().map(|x| (x.0, &*x.1))) {
        for i in body.blocks.iter().flat_map(|b| &b.insts) {
            if let relax_backend::rir::Inst::Call(relax_backend::rir::Callee::Fn(c), _, _) | relax_backend::rir::Inst::FnAddr(_, c) = i {
                let entry = owners.entry(*c).or_insert((owner, 0usize));
                entry.1 += 1;
            }
        }
    }
    let single_cands = snap.iter().filter_map(|&(c, _, _)| match owners.get(&c) {
        Some(&(owner, 1)) if owner != c => Some((c, owner)),
        _ => None,
    }).collect();
    TIER1_TAKE_PARTS[5].fetch_add(cpu_ns() - ta, Ordering::Relaxed);
    O3Assembled { has_contracts: relax_front::item_hints::has_contracts(prog), snap, single_cands, singles: HashMap::new(), snap_counts: Vec::new(), unverified_left, root_unverified, unverified_in, root: id }
}

/// The owner part of a snapshot (a publish: O(candidates), recursive_fn walks a candidate's calls):
/// which single-call candidates are referenced once and not recursive, and the candidates' live
/// PGO block counts.
pub(super) unsafe fn o3_assemble_owner(up: *mut Unit, options: &crate::options::Options, a: &mut O3Assembled) {
    let t = cpu_ns();
    // SPEC-V: an unverified callee the borrow checker rejected is never optimised into other code
    // (o3_allowed's rule for its own code)
    if !a.unverified_in.is_empty() {
        let u = &*up;
        let failed: Vec<u32> = a.unverified_in.iter().copied().filter(|&c| matches!(u.verdict_state(c), Verdict::Failed(_))).collect();
        if !failed.is_empty() {
            a.snap.retain(|x| !failed.contains(&x.0));
            a.single_cands.retain(|x| !failed.contains(&x.0));
            a.snap_counts.retain(|x| !failed.contains(&x.0));
            a.unverified_in.retain(|c| !failed.contains(c));
        }
    }
    if !a.unverified_left.is_empty() {
        {
            let mut l = UNVERIFIED_LEFT.lock().unwrap_or_else(|e| e.into_inner());
            crate::zone_alloc::kept_with(|| for &c in &a.unverified_left { if !l.contains(&(up as usize, c, a.root)) { l.push((up as usize, c, a.root)); } });
        }
        prioritize_verdicts(up, &a.unverified_left);
    }
    let u = &*up;
    for &(c, owner) in &a.single_cands {
        if u.single_ref(c) && !u.recursive_fn(c) {
            a.singles.insert(c, owner);
        }
    }
    if !options.no_block_freq {
        for (c, r, _) in &a.snap {
            if let Some(cc) = u.pgo_callee_counts(*c, r).filter(|v| v.len() == r.blocks.len()) {
                a.snap_counts.push((*c, cc));
            }
        }
    }
    TIER1_TAKE_PARTS[4].fetch_add(cpu_ns() - t, Ordering::Relaxed);
}

/// O1 builds one take of an O3 snapshot prepares (o3_candidates_begin): a publish's item bound
pub(super) const CAND_TAKE: usize = 16;

/// Takes of an O3 snapshot that give a candidate back without asking for a front no round made yet
/// (each round fronts the level of inline candidates the last one revealed; one that asked for new
/// fronts is tried again however deep its candidates go): then it is left out of the snapshot
pub(super) const SPLIT_TRIES: u8 = 2;

#[cfg(test)]
pub(super) mod synthetic_inline_tests {
    use super::*;
    use relax_backend::rir::{Callee, Func, Inst};

    fn unit<const N: usize>(source: &str, names: [&str; N]) -> (Box<Unit>, [u32; N]) {
        unit_with_ahead(source, names, false)
    }

    fn unit_with_ahead<const N: usize>(source: &str, names: [&str; N], ahead: bool) -> (Box<Unit>, [u32; N]) {
        crate::borrowck::lazy::disable_gandalf();
        test_unit(source, names, ahead, &[])
    }

    pub(in crate::jit) fn test_unit<const N: usize>(source: &str, names: [&str; N], ahead: bool, opt: &[&str]) -> (Box<Unit>, [u32; N]) {
        if std::env::var_os("RELAX_STD").is_none() {
            std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
        }
        let path = std::env::temp_dir().join(format!("relax-synthetic-inline-{}.rs", std::process::id()));
        std::fs::write(&path, source).unwrap();
        let mut session = crate::Session::default();
        session.runtime.settle_drop = true;
        session.options.tyck_ahead = ahead;
        session.options.opt.extend(opt.iter().map(|o| o.to_string()));
        // (the counted tier is opt-in: RELAX_PGO=1)
        session.options.pgo = true;
        let (prog, core, krate) = crate::load_with_std(&std::sync::Arc::new(session), path.to_str().unwrap(), "inline_test", false).unwrap();
        std::fs::remove_file(path).unwrap();
        let defs = names.map(|name| (0..prog.defs.len() as u32).map(DefId)
            .find(|&d| prog.def(d).krate == krate && prog.name(d) == name).unwrap());
        let mut tcx = Tcx::new();
        tcx.collect(&prog);
        assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
        let mut u = Unit::new(prog, tcx, core);
        unsafe { UNIT = &mut *u; }
        let ids = owner::call(owner::Class::Program, || defs.map(|d| u.fn_id(FnKey::Inst(d, Vec::new()))));
        (u, ids)
    }

    pub(in crate::jit) fn run_into(u: &mut Unit, entry: u32) -> u64 {
        let mut out = 0u64;
        let at = owner::call(owner::Class::Program, || u.entry(entry));
        unsafe { call_jit(u, at, &mut out as *mut u64 as u64) }.unwrap_or_else(|p| panic!("{}", p.message));
        out
    }

    fn calls(f: &Func) -> impl Iterator<Item = u32> + '_ {
        f.blocks.iter().flat_map(|b| &b.insts).filter_map(|i| match i {
            Inst::Call(Callee::Fn(c), ..) => Some(*c),
            _ => None,
        })
    }

    // The same function runs in the host test binary and under Relax.
    macro_rules! compare_with_host {
        ($entry:item) => {{
            $entry
            let mut expected = 0;
            run_into_result(&mut expected);
            let (mut u, [entry]) = unit(stringify!($entry), ["run_into_result"]);
            assert_eq!(run_into(&mut u, entry), expected);
        }};
    }

    #[test]
    fn weak_observes_zero_strong_during_rc_drop() {
        isolated_test!(weak_observes_zero_strong_during_rc_drop);
        compare_with_host! {
            pub fn run_into_result(out: &mut u64) {
                use std::cell::{Cell, RefCell};
                use std::rc::{Rc, Weak};

                struct Node<'a> {
                    me: RefCell<Weak<Self>>,
                    drops: &'a Cell<u64>,
                }
                impl Drop for Node<'_> {
                    fn drop(&mut self) {
                        let weak = self.me.borrow();
                        assert_eq!(weak.strong_count(), 0);
                        assert!(weak.upgrade().is_none());
                        self.drops.set(self.drops.get() + 1);
                    }
                }

                let drops = Cell::new(0);
                let node = Rc::new(Node { me: RefCell::new(Weak::new()), drops: &drops });
                *node.me.borrow_mut() = Rc::downgrade(&node);
                drop(node);
                assert_eq!(drops.get(), 1);
                *out = drops.get();
            }
        }
    }

    #[test]
    fn rc_drop_order_matches_rustc() {
        isolated_test!(rc_drop_order_matches_rustc);
        compare_with_host! {
            pub fn run_into_result(out: &mut u64) {
                use std::cell::{Cell, RefCell};
                use std::rc::{Rc, Weak};
                struct Node<'a> { me: Weak<Node<'a>>, drops: &'a Cell<u64> }
                impl Drop for Node<'_> {
                    fn drop(&mut self) {
                        assert!(self.me.upgrade().is_none());
                        self.drops.set(self.drops.get() + 1);
                    }
                }
                let drops = Cell::new(0);
                let node = Rc::new_cyclic(|w| Node { me: w.clone(), drops: &drops });
                let weak = Rc::downgrade(&node);
                drop(node.clone());
                assert_eq!(drops.get(), 0);
                drop(node);
                assert!(weak.upgrade().is_none());
                drop(weak);

                struct WriteOnDrop<'a>(&'a RefCell<u64>);
                impl Drop for WriteOnDrop<'_> {
                    fn drop(&mut self) { *self.0.borrow_mut() += 1; }
                }
                let value = RefCell::new(0);
                drop(Rc::new(WriteOnDrop(&value)));
                let last = Rc::new(WriteOnDrop(&value));
                let weak = Rc::downgrade(&last);
                let held = value.borrow();
                let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(last)));
                assert!(panic.is_err() && weak.upgrade().is_none());
                drop(held);
                let mut a = Rc::new(3u64);
                let b = Rc::try_unwrap(a.clone()).unwrap_err();
                *Rc::make_mut(&mut a) += 4;
                *out = 1000 * drops.get() + 100 * *value.borrow() + 10 * Rc::try_unwrap(a).unwrap() + *b;
            }
        }
    }

    #[test]
    fn ranges_o3_stereo_for_loop() {
        isolated_test!(ranges_o3_stereo_for_loop);
        let source = r#"
            #[inline(never)]
            pub fn stereo(samples: &[u8]) -> u64 {
                let mut sum = 0u64;
                for i in 0..samples.len() / 2 {
                    sum += samples[i * 2] as u64 + samples[i * 2 + 1] as u64;
                }
                sum
            }
            #[inline(never)]
            pub fn planar(samples: &[u8], a: usize, b: usize, m: usize, n: usize) -> u64 {
                if m <= 65535 && n <= 65535 && a < m && b < n && m * n <= samples.len() {
                    samples[a * n + b] as u64
                } else { 0 }
            }
            #[inline(never)]
            pub fn chunks(samples: &[u8]) -> u64 {
                let mut sum = 0u64;
                for pair in samples.chunks_exact(2) {
                    sum += pair[0] as u64 + pair[1] as u64;
                }
                sum
            }
            pub fn run(out: &mut u64) {
                let s = &[1, 2, 3, 4, 99];
                *out = stereo(s) + planar(s, 1, 1, 2, 2) + chunks(s);
            }
        "#;
        let (mut u, [stereo, planar, chunks, run]) = unit(source, ["stereo", "planar", "chunks", "run"]);
        assert_eq!(run_into(&mut u, run), 24);
        for id in [stereo, planar, chunks] {
            // SAFETY: this test owns the slots in the idle Unit.
            let mut rir = unsafe { export_o3_rir(&mut *u, id) }.expect("indexing O3");
            // RIR preserves block IDs through the passes. Drop dead panic islands
            // before checking that no channel has an edge to a panic.
            relax_backend::passes::relayout(&mut rir);
            assert!(!rir.blocks.iter().any(|b| matches!(b.term, relax_backend::rir::Term::Unreachable)),
                "bounds panic remains\n{}", rir.dump());
        }
    }

    #[test]
    fn glue_drop_rc_inlines_into_o3_caller() {
        isolated_test!(glue_drop_rc_inlines_into_o3_caller);
        let (mut u, [hot, entry]) = unit(r#"
            use std::{cell::RefCell, rc::Rc};
            #[inline(never)]
            pub fn rc_refcell(r: &Rc<RefCell<Vec<u32>>>) -> u64 {
                let mut sum = 0;
                for i in 0..8 {
                    let c = std::hint::black_box(r.clone());
                    let mut v = c.borrow_mut();
                    v.push(i);
                    sum += v.pop().unwrap() as u64;
                    drop(v);
                    drop(c);
                }
                sum
            }
            pub fn run_into(out: &mut u64) { *out = rc_refcell(&Rc::new(RefCell::new(Vec::new()))); }
        "#, ["rc_refcell", "run_into"]);
        assert_eq!(run_into(&mut u, entry), 28);
        let rir = unsafe { export_o3_rir(&mut *u, hot) }.expect("rc_refcell O3 RIR");
        let glue = rir.inl_slots.iter().copied().find(|&c| {
            let f = &u.fns[c as usize];
            matches!(*f.key(), FnKey::Glue(GLUE_DROP, _)) && f.name().contains("Rc<") && f.name().contains("RefCell<")
        }).expect("Rc<RefCell<Vec<u32>>> drop glue in the O3 caller");
        let destructor = u.fns[glue as usize].meta().calls.iter().copied().find(|&c|
            matches!(*u.fns[c as usize].key(), FnKey::Inst(d, _) if u.prog.name(d) == "drop")).unwrap();
        assert!(rir.inl_slots.contains(&destructor), "Rc::drop in the O3 caller");
        // Slice 1 intentionally keeps out-of-line drop calls in cold/unwind pads; assert all
        // normal (non-cold, non-unwind-only) blocks inline Rc drop glue and its destructor.
        let cold = relax_backend::dom::cold_blocks(&rir, &relax_backend::regalloc::reachable(&rir));
        let mut normal_calls = rir.blocks.iter().enumerate()
            .filter(|&(bi, _)| !cold[bi])
            .flat_map(|(_, b)| &b.insts)
            .filter_map(|i| match i { Inst::Call(Callee::Fn(c), ..) => Some(*c), _ => None });
        assert!(!normal_calls.any(|c| c == glue || c == destructor), "a normal-path block still calls Rc drop glue or its destructor");
        assert!(calls(&rir).any(|c| matches!(*u.fns[c as usize].key(), FnKey::Inst(d, _) if u.prog.name(d) == "drop_slow")),
            "the last strong reference calls the cold helper");
    }

    #[test]
    fn first_o3_scores_unseen_local_helpers_and_respects_cold() {
        isolated_test!(first_o3_scores_unseen_local_helpers_and_respects_cold);
        let (mut u, [root, helper, rare]) = unit(r#"
            fn helper(x: u32) -> u32 { x ^ 42 }
            #[cold] fn rare(x: u32) -> u32 { x ^ 43 }
            pub fn root(x: u32) -> u32 { if x == 0 { rare(x) } else { helper(x) } }
        "#, ["root", "helper", "rare"]);
        let up = &mut *u as *mut Unit;
        owner::call(owner::Class::Program, || {
            for c in [helper, rare] {
                // SAFETY: the owner has exclusive access to this test unit.
                let raw = unsafe { build_rir_lowered(up, c) }.unwrap();
                u.fns[c as usize].meta_mut().rir = Some(std::sync::Arc::new(raw));
                assert!(o3_view(&u, c, None).cold);
                let view = o3_view(&u, c, Some(root));
                assert_eq!(view.cold, c == rare);
                assert_eq!(view.expand, c != rare);
            }
        });
    }

    #[test]
    fn ensure_rir_retries_bailed_glue_after_fronting_needs() {
        isolated_test!(ensure_rir_retries_bailed_glue_after_fronting_needs);
        let (mut u, [root]) = unit(r#"
            pub struct Value<'a>(&'a mut u64);
            impl Drop for Value<'_> {
                #[inline(always)] fn drop(&mut self) { *self.0 = 7; }
            }
            pub fn consume(_v: Value<'_>) {}
        "#, ["consume"]);
        enable_pipelining(&u.prog.session.options);
        let up = &mut *u as *mut Unit;
        let glue = owner::call(owner::Class::Program, || unsafe {
            // Start the walk with just the caller's lowering, as if none of its callees ran.
            u.opt.inline_all = true;
            let raw = build_rir_lowered(up, root).unwrap();
            let glue = calls(&raw).find(|&c| matches!(*u.fns[c as usize].key(), FnKey::Glue(GLUE_DROP, _))).unwrap();
            u.fns[root as usize].meta_mut().rir = Some(std::sync::Arc::new(raw));
            u.fns[root as usize].set_compiled(true);
            glue
        });
        let (bailed, needs) = owner::publish_or_bail(|| unsafe {
            (build_rir_or_skip(up, glue, RirMode::Tier0).is_none(), owner::take_needs())
        }).unwrap_or_else(|b| panic!("the publish itself bailed on {} for {:?}", b.what, b.slots));
        assert!(bailed && needs.len() == 1, "the fresh glue must give back for its destructor: {needs:?}");
        let drop = needs[0];
        assert!(u.fns[drop as usize].meta().rir.is_none() && u.fns[glue as usize].meta().rir.is_none());
        let rir = unsafe { export_o3_rir(up, root) }.expect("the O3 walk resumes after the front");
        assert!(u.fns[glue as usize].meta().rir.is_some() && u.fns[drop as usize].meta().rir.is_some(), "the retry rebuilt both inputs");
        assert!(rir.inl_slots.contains(&glue) && rir.inl_slots.contains(&drop), "the completed snapshot includes the rebuilt glue");
    }

    // Observe the completed walk before subsequent O3 analyses can build more RIR.
    thread_local! {
        static CHECK_CLOSURE_FRONT: std::cell::Cell<Option<(u32, u32, bool)>> = const { std::cell::Cell::new(None) };
    }

    pub(super) fn check_closure_front(tries: &HashMap<u32, u8>, fronts_done: bool, left_out: &HashMap<u32, u8>) {
        if let Some((parent, closure, made)) = CHECK_CLOSURE_FRONT.with(|watch| watch.take()) {
            assert_eq!(tries.get(&parent), Some(if made { &1 } else { &FRONT_TRIES }), "front attempts for the enclosing instance");
            assert!(!fronts_done, "a closure parent must not disable other candidates' fronts");
            let omitted: Vec<_> = left_out.iter().filter(|(_, tries)| **tries > 0).map(|(&slot, _)| slot).collect();
            assert_eq!(omitted, if made { vec![] } else { vec![closure] });
        }
    }

    fn snapshot_with_dropped_closure_parent(ahead: bool) {
        let (mut u, [parent, sibling]) = unit_with_ahead(r#"
            #[inline(always)] fn sibling(x: u64) -> u64 { x ^ 3 }
            pub fn parent(x: u64) -> u64 {
                let key = |n: u64| n ^ 1;
                sibling(key(x))
            }
        "#, ["parent", "sibling"], ahead);
        enable_pipelining(&u.prog.session.options);
        let up = &mut *u as *mut Unit;
        let closure = owner::call(owner::Class::Program, || unsafe {
            u.opt.inline_all = true;
            let root = build_rir_lowered(up, parent).unwrap();
            let closure = calls(&root).find(|&c| matches!(*u.fns[c as usize].key(), FnKey::Closure(_, _, p) if p == parent))
                .expect("direct call to the child closure");
            assert!(calls(&root).any(|c| c == sibling));
            let file = u.bodies[&parent].file;
            // A cached child has code but no RIR. Completing the parent releases its checked body.
            u.fns[closure as usize].set_compiled(true);
            u.fns[parent as usize].set_compiled(true);
            drop_completed_body(&mut u, parent);
            assert!(!u.has_body(parent, file));
            u.fns[parent as usize].meta_mut().rir = Some(std::sync::Arc::new(root));
            let peer = build_rir_lowered(up, sibling).unwrap();
            u.fns[sibling as usize].meta_mut().rir = Some(std::sync::Arc::new(peer));
            closure
        });
        CHECK_CLOSURE_FRONT.with(|watch| watch.set(Some((parent, closure, ahead))));
        let rir = unsafe { export_o3_rir(up, parent) }.expect("the root O3 build finishes");
        assert!(CHECK_CLOSURE_FRONT.with(|watch| watch.get().is_none()), "observed the completed walk");
        assert!(rir.inl_slots.contains(&sibling), "the other candidate survives the bail");
        assert_eq!(rir.inl_slots.contains(&closure), ahead, "the closure was included after its parent was fronted");
        assert_eq!(calls(&rir).any(|c| c == closure), !ahead);
    }

    #[test]
    fn closure_parent_publish_bail_fronts_and_retries() {
        isolated_test!(closure_parent_publish_bail_fronts_and_retries);
        snapshot_with_dropped_closure_parent(true);
    }

    #[test]
    fn unfrontable_closure_parent_exhausts_only_its_own_retries() {
        isolated_test!(unfrontable_closure_parent_exhausts_only_its_own_retries);
        // With checked-ahead bodies disabled, ensure_parent_body gives the parent back on every take.
        snapshot_with_dropped_closure_parent(false);
    }

    #[test]
    fn vtable_shim_available_to_devirt_rewrite() {
        isolated_test!(vtable_shim_available_to_devirt_rewrite);
        let (mut u, [hot, entry]) = unit(r#"
            fn plus_one(i: u64) -> u64 { i + 1 }
            #[inline(never)]
            pub fn invoke(fs: &Vec<Box<dyn Fn(u64) -> u64>>) -> u64 {
                let f = &*fs[0];
                let mut sum = 0;
                for i in 0..64 { sum += f(i); }
                sum
            }
            pub fn run_into(out: &mut u64) {
                let mut fs: Vec<Box<dyn Fn(u64) -> u64>> = Vec::new();
                fs.push(Box::new(plus_one as fn(u64) -> u64));
                *out = invoke(&fs);
            }
        "#, ["invoke", "run_into"]);
        assert_eq!(run_into(&mut u, entry), 2080);
        let up = &mut *u as *mut Unit;
        assert!(unsafe { counted_build(up, hot, false) }, "install the indirect call counters");
        assert_eq!(run_into(&mut u, entry), 2080);
        let shim = owner::call(owner::Class::Program, || {
            let plan = u.devirt_plan(hot, u.fns[hot as usize].meta().rir.as_ref().unwrap());
            plan.iter().flat_map(|s| &s.arms).map(|&(c, _)| c)
                .find(|&c| matches!(*u.fns[c as usize].key(), FnKey::Shim(_))).expect("a profiled vtable shim")
        });
        assert!(u.fns[shim as usize].meta().rir.is_some(), "installation retained the vtable shim");
        assert!(unsafe { compile_tier1(up, hot) }, "build the guarded caller");
        assert!(u.copies_of(shim).contains(&hot), "the guarded target was inlined");
        assert_eq!(run_into(&mut u, entry), 2080);
    }

    #[test]
    fn global_allocator_rg_shims_never_inlined_at_o3() {
        isolated_test!(global_allocator_rg_shims_never_inlined_at_o3);
        let source = r#"
            use std::alloc::{GlobalAlloc, Layout, System};
            use std::sync::atomic::{AtomicUsize, Ordering};

            struct CountingAlloc;
            static ALLOCS: AtomicUsize = AtomicUsize::new(0);
            static DEALLOCS: AtomicUsize = AtomicUsize::new(0);

            unsafe impl GlobalAlloc for CountingAlloc {
                unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
                    ALLOCS.fetch_add(1, Ordering::Relaxed);
                    System.alloc(layout)
                }
                unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
                    DEALLOCS.fetch_add(1, Ordering::Relaxed);
                    System.dealloc(ptr, layout)
                }
            }

            #[global_allocator]
            static A: CountingAlloc = CountingAlloc;

            #[inline(never)]
            pub fn vec_churn(n: usize) -> u64 {
                let mut v = Vec::new();
                for i in 0..n {
                    v.push(i as u64 * 3 + 1);
                }
                let mut s = 0u64;
                for &x in &v {
                    s = s.wrapping_add(x);
                }
                drop(v);
                s
            }

            pub fn run_into(out: &mut u64) {
                let s = vec_churn(16);
                let a = ALLOCS.load(Ordering::Relaxed) as u64;
                let d = DEALLOCS.load(Ordering::Relaxed) as u64;
                assert!(a > 0 && d > 0);
                *out = s;
            }
        "#;
        crate::borrowck::lazy::disable_gandalf();
        if std::env::var_os("RELAX_STD").is_none() {
            std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
        }
        let path = std::env::temp_dir().join(format!("relax-synthetic-alloc-{}.rs", std::process::id()));
        std::fs::write(&path, source).unwrap();
        let mut session = crate::Session::default();
        session.runtime.settle_drop = true;
        let (prog, core, krate) = crate::load_with_std(&std::sync::Arc::new(session), path.to_str().unwrap(), "inline_test", false).unwrap();
        std::fs::remove_file(path).unwrap();
        crate::layout::set_root_crate(krate);
        let defs = ["vec_churn", "run_into"].map(|name| (0..prog.defs.len() as u32).map(DefId)
            .find(|&d| prog.def(d).krate == krate && prog.name(d) == name).unwrap());
        let mut tcx = Tcx::new();
        tcx.collect(&prog);
        assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
        let mut u = Unit::new(prog, tcx, core);
        unsafe { UNIT = &mut *u; }
        let [hot, entry] = owner::call(owner::Class::Program, || defs.map(|d| u.fn_id(FnKey::Inst(d, Vec::new()))));
        assert_eq!(run_into(&mut u, entry), 376);
        let rir = unsafe { export_o3_rir(&mut *u, hot) }.expect("vec_churn O3 RIR");
        // The buffer is freed by the shared out-of-line core::vec::raw_dealloc. Its O3 RIR
        // obeys the same rules as vec_churn's.
        let helper = calls(&rir).find(|&c| u.fns[c as usize].name() == "core::vec::raw_dealloc");
        let helper = helper.map(|h| unsafe { export_o3_rir(&mut *u, h) }.expect("raw_dealloc O3 RIR"));
        let mut callees = Vec::new();
        for f in std::iter::once(&rir).chain(&helper) {
            // Neither __rg_* shims nor CountingAlloc::dealloc/alloc may be inlined.
            for &c in &f.inl_slots {
                let name = u.fns[c as usize].name();
                assert!(!name.contains("__rg_"), "allocator shim `{name}` must not inline at O3");
                assert!(!name.contains("CountingAlloc"), "custom GlobalAlloc `{name}` must not inline at O3");
            }
            callees.extend(calls(f).map(|c| u.fns[c as usize].name().to_string()));
        }
        // The O3 RIR retains direct call(s) to __rg_dealloc / __rg_alloc (or __rg_checked_*).
        assert!(callees.iter().any(|n| n.contains("__rg_")), "expected direct Call to __rg_* shim in O3 RIR; callees: {callees:?}");
    }

    #[test]
    fn slice_eq_wide_matches_rustc_all_lengths() {
        isolated_test!(slice_eq_wide_matches_rustc_all_lengths);
        let mut expected = 0u64;
        for n in 0..=33usize {
            expected = expected.wrapping_mul(31).wrapping_add(1);
            expected = expected.wrapping_add((n * 2) as u64);
        }
        expected = expected.wrapping_add(100);
        let (mut u, [check_elf, entry]) = unit_with_ahead(r#"
            #[inline(never)]
            pub fn check_elf(bytes: &[u8]) -> bool {
                bytes.len() >= 4 && &bytes[0..4] == b"\x7fELF"
            }
            pub fn run_into(out: &mut u64) {
                let mut acc = 0u64;
                for n in 0..=33usize {
                    let mut a = [0u8; 34];
                    let mut b = [0u8; 34];
                    for i in 0..n {
                        let v = (i as u8).wrapping_mul(37) ^ 0x5a;
                        a[i] = v;
                        b[i] = v;
                    }
                    assert!(&a[..n] == &b[..n]);
                    acc = acc.wrapping_mul(31).wrapping_add(1);
                    if n < 33 {
                        assert!(&a[..n] != &b[..n + 1]);
                    }
                    for pos in 0..n {
                        for bit in [1u8, 0x80u8] {
                            b[pos] ^= bit;
                            assert!(&a[..n] != &b[..n]);
                            b[pos] ^= bit;
                            assert!(&a[..n] == &b[..n]);
                            acc = acc.wrapping_add(1);
                        }
                    }
                }
                let ia = [-1i8, 0, 127, -128, 42];
                let mut ib = ia;
                assert!(&ia[..] == &ib[..]);
                ib[3] = 0;
                assert!(&ia[..] != &ib[..]);
                let ba = [true, false, true, true, false, false, true, false, true];
                let mut bb = ba;
                assert!(&ba[..] == &bb[..]);
                bb[8] = false;
                assert!(&ba[..] != &bb[..]);
                let a = check_elf(b"\x7fELF\x02\x01");
                let b = check_elf(b"\x7fELX\x02\x01");
                let c = check_elf(b"\x7fE");
                acc = acc.wrapping_add((a as u64) * 100 + (b as u64) * 10 + (c as u64));
                *out = acc;
            }
        "#, ["check_elf", "run_into"], true);
        assert_eq!(run_into(&mut u, entry), expected);
        // Ensure core::slice::slice_eq / byte_slice_eq O1 RIR is materialized before O3 export.
        let up = &mut *u as *mut Unit;
        let ids: Vec<u32> = (0..u.fns.len() as u32)
            .filter(|&id| u.fns[id as usize].name().contains("slice_eq"))
            .collect();
        for id in ids {
            if u.fns[id as usize].meta().rir.is_none() {
                let _ = owner::call(owner::Class::Program, || unsafe { build_rir_mode(up, id, RirMode::Normal) });
            }
        }
        let rir = unsafe { export_o3_rir(up, check_elf) }.expect("check_elf O3 RIR");
        let reach = relax_backend::regalloc::reachable(&rir);
        let depths = relax_backend::regalloc::loop_depths(&rir, &reach);
        assert!(depths.iter().all(|&d| d == 0), "check_elf O3 RIR should have 0 loops:\n{}", rir.dump());
        let loads4 = rir.blocks.iter().flat_map(|b| &b.insts).filter(|i| matches!(i, Inst::Load(relax_backend::rir::Mem::Int(4, false), ..) | Inst::LoadX(relax_backend::rir::Mem::Int(4, false), ..))).count();
        let loads1 = rir.blocks.iter().flat_map(|b| &b.insts).filter(|i| matches!(i, Inst::Load(relax_backend::rir::Mem::Int(1, false), ..) | Inst::LoadX(relax_backend::rir::Mem::Int(1, false), ..))).count();
        assert!(loads4 >= 1 && loads4 <= 2 && loads1 == 0, "expected wide 4-byte load (loads4={loads4}, loads1={loads1}):\n{}", rir.dump());
    }

    #[test]
    fn from_le_be_bytes_loop_matches_rustc() {
        isolated_test!(from_le_be_bytes_loop_matches_rustc);
        let expected = {
            let mut data = [0u8; 256];
            for i in 0..256 {
                data[i] = (i as u8).wrapping_mul(73).wrapping_add(19);
            }
            let mut h = 0u64;
            for ch in data.chunks_exact(4) {
                let le = u32::from_le_bytes([ch[0], ch[1], ch[2], ch[3]]);
                let be = u32::from_be_bytes([ch[0], ch[1], ch[2], ch[3]]);
                let lo = u16::from_le_bytes([ch[0], ch[1]]);
                h = h.wrapping_mul(31).wrapping_add(le as u64 ^ (be as u64).rotate_left(7) ^ lo as u64);
            }
            for ch in data.chunks_exact(8) {
                let q = u64::from_le_bytes([ch[0], ch[1], ch[2], ch[3], ch[4], ch[5], ch[6], ch[7]]);
                h ^= q.rotate_left(13);
            }
            let mut acc = 0xFFFF_FFFFu32;
            for ch in data.chunks_exact(4) {
                let w = u32::from_le_bytes([ch[0], ch[1], ch[2], ch[3]]);
                acc = acc.wrapping_mul(16777619) ^ w;
            }
            h ^ acc as u64
        };
        let (mut u, [hot, entry]) = unit(r#"
            #[inline(never)]
            pub fn sum_le32_chunks(data: &[u8]) -> u32 {
                let mut acc = 0xFFFF_FFFFu32;
                let mut chunks = data.chunks_exact(4);
                for ch in &mut chunks {
                    let w = u32::from_le_bytes([ch[0], ch[1], ch[2], ch[3]]);
                    acc = acc.wrapping_mul(16777619) ^ w;
                }
                acc
            }
            pub fn run_into(out: &mut u64) {
                let mut data = [0u8; 256];
                for i in 0..256 {
                    data[i] = (i as u8).wrapping_mul(73).wrapping_add(19);
                }
                let mut h = 0u64;
                for ch in data.chunks_exact(4) {
                    let le = u32::from_le_bytes([ch[0], ch[1], ch[2], ch[3]]);
                    let be = u32::from_be_bytes([ch[0], ch[1], ch[2], ch[3]]);
                    let lo = u16::from_le_bytes([ch[0], ch[1]]);
                    h = h.wrapping_mul(31).wrapping_add(le as u64 ^ (be as u64).rotate_left(7) ^ lo as u64);
                }
                for ch in data.chunks_exact(8) {
                    let q = u64::from_le_bytes([ch[0], ch[1], ch[2], ch[3], ch[4], ch[5], ch[6], ch[7]]);
                    h ^= q.rotate_left(13);
                }
                *out = h ^ sum_le32_chunks(&data) as u64;
            }
        "#, ["sum_le32_chunks", "run_into"]);
        assert_eq!(run_into(&mut u, entry), expected);
        let rir = unsafe { export_o3_rir(&mut *u, hot) }.expect("sum_le32_chunks O3 RIR");
        let reach = relax_backend::regalloc::reachable(&rir);
        let depths = relax_backend::regalloc::loop_depths(&rir, &reach);
        let loop_loads4: usize = rir.blocks.iter().enumerate()
            .filter(|&(bi, _)| depths[bi] > 0)
            .flat_map(|(_, b)| &b.insts)
            .filter(|i| matches!(i, Inst::Load(relax_backend::rir::Mem::Int(4, false), ..) | Inst::LoadX(relax_backend::rir::Mem::Int(4, false), ..)))
            .count();
        let loop_loads1: usize = rir.blocks.iter().enumerate()
            .filter(|&(bi, _)| depths[bi] > 0)
            .flat_map(|(_, b)| &b.insts)
            .filter(|i| matches!(i, Inst::Load(relax_backend::rir::Mem::Int(1, false), ..) | Inst::LoadX(relax_backend::rir::Mem::Int(1, false), ..)))
            .count();
        assert!(loop_loads4 >= 1 && loop_loads1 == 0,
            "expected wide 4B load(s) and 0 1B loads in chunks_exact(4) loop (loads4={loop_loads4}, loads1={loop_loads1}):\n{}",
            rir.dump());
    }

    #[test]
    fn sha256_compress_o3_bit_exact_and_compact() {
        isolated_test!(sha256_compress_o3_bit_exact_and_compact);
        let src = r#"
            const K: [u32; 64] = [
                0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
                0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
                0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
                0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
                0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
                0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
                0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
                0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
            ];

            #[inline(never)]
            pub fn sha256_compress(state: &mut [u32; 8], block: &[u8; 64]) {
                let mut w = [0u32; 64];
                for (i, chunk) in block.chunks_exact(4).enumerate() {
                    w[i] = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                }
                for i in 16..64 {
                    let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
                    let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
                    w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
                }
                let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
                for i in 0..64 {
                    let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
                    let ch = (e & f) ^ (!e & g);
                    let t1 = h.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
                    let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
                    let maj = (a & b) ^ (a & c) ^ (b & c);
                    let t2 = s0.wrapping_add(maj);
                    h = g;
                    g = f;
                    f = e;
                    e = d.wrapping_add(t1);
                    d = c;
                    c = b;
                    b = a;
                    a = t1.wrapping_add(t2);
                }
                for (s, v) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
                    *s = s.wrapping_add(v);
                }
            }

            pub fn sha256_digest(data: &[u8]) -> [u8; 32] {
                let mut state = [
                    0x6a09e667u32, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
                    0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
                ];
                let mut chunks = data.chunks_exact(64);
                for ch in &mut chunks {
                    let mut blk = [0u8; 64];
                    blk.copy_from_slice(ch);
                    sha256_compress(&mut state, &blk);
                }
                let rem = chunks.remainder();
                let mut tail = [0u8; 128];
                tail[..rem.len()].copy_from_slice(rem);
                tail[rem.len()] = 0x80;
                let total_len = if rem.len() < 56 { 64 } else { 128 };
                let bit_len = (data.len() as u64) * 8;
                tail[total_len - 8..total_len].copy_from_slice(&bit_len.to_be_bytes());
                let mut b0 = [0u8; 64];
                b0.copy_from_slice(&tail[..64]);
                sha256_compress(&mut state, &b0);
                if total_len == 128 {
                    let mut b1 = [0u8; 64];
                    b1.copy_from_slice(&tail[64..128]);
                    sha256_compress(&mut state, &b1);
                }
                let mut out = [0u8; 32];
                for (i, s) in state.iter().enumerate() {
                    out[i * 4..i * 4 + 4].copy_from_slice(&s.to_be_bytes());
                }
                out
            }

            pub fn run_into(out: &mut u64) {
                // FIPS 180-4 test vector for "abc":
                // ba7816bf 8f01cfea 414140de 5dae2223 b00361a3 96177a9c b410ff61 f20015ad
                let d_abc = sha256_digest(b"abc");
                assert_eq!(u32::from_be_bytes([d_abc[0], d_abc[1], d_abc[2], d_abc[3]]), 0xba7816bf);
                assert_eq!(u32::from_be_bytes([d_abc[28], d_abc[29], d_abc[30], d_abc[31]]), 0xf20015ad);
                // FIPS 180-4 test vector for "":
                // e3b0c442 98fc1c14 9afbf4c8 996fb924 27ae41e4 649b934c a495991b 7852b855
                let d_empty = sha256_digest(b"");
                assert_eq!(u32::from_be_bytes([d_empty[0], d_empty[1], d_empty[2], d_empty[3]]), 0xe3b0c442);
                // Multi-block input
                let mut big = [0u8; 200];
                for i in 0..200 { big[i] = (i as u8).wrapping_mul(29).wrapping_add(7); }
                let d_big = sha256_digest(&big);
                *out = u64::from_be_bytes([d_big[0], d_big[1], d_big[2], d_big[3], d_big[4], d_big[5], d_big[6], d_big[7]]);
            }
        "#;
        let (mut u, [compress, entry]) = unit(src, ["sha256_compress", "run_into"]);
        let digest_hi = run_into(&mut u, entry);
        assert_ne!(digest_hi, 0);
        let rir = unsafe { export_o3_rir(&mut *u, compress) }.expect("sha256_compress O3 RIR");
        let rotls = rir.blocks.iter().flat_map(|b| &b.insts)
            .filter(|i| matches!(i, Inst::IBinI(relax_backend::rir::IOp::Rotl, ..)))
            .count();
        assert!(rotls >= 6, "expected >= 6 Rotl instructions in sha256_compress (got {rotls}):\n{}", rir.dump());
        #[cfg(target_arch = "aarch64")]
        {
            let env = relax_backend::arm64::Env::standalone(true);
            let c = relax_backend::arm64::compile_freq(&relax_session::Options::default(), &rir, &env, None).unwrap();
            let words: Vec<u32> = c.code[..c.text_len as usize]
                .chunks_exact(4)
                .map(|ch| u32::from_le_bytes(ch.try_into().unwrap()))
                .collect();
            let has_eor_ror = words.iter().any(|&w| (w & 0x7FE0_0000) == 0x4AC0_0000);
            let has_bic_w = words.iter().any(|&w| (w & 0xFFE0_FC00) == 0x0A20_0000);
            assert!(has_eor_ror, "expected ARM64 `eor .., ror #k` in sha256_compress");
            assert!(has_bic_w, "expected ARM64 `bic w` for `!e & g` in sha256_compress:\n{}", rir.dump());
        }
    }

    #[test]
    fn lz4_decompress_block_zero_err_const_reloads() {
        isolated_test!(lz4_decompress_block_zero_err_const_reloads);
        let src = r#"
            #[inline(always)]
            fn read_extra_len(src: &[u8], in_pos: &mut usize, initial: usize, max_len: usize) -> Result<usize, ()> {
                let mut len = initial;
                loop {
                    let b = *src.get(*in_pos).ok_or(())? as usize;
                    *in_pos += 1;
                    len = len.checked_add(b).ok_or(())?;
                    if len > max_len {
                        return Err(());
                    }
                    if b != 255 {
                        return Ok(len);
                    }
                }
            }

            #[inline(never)]
            pub fn decompress_lz4_block(src: &[u8], dst: &mut [u8]) -> Result<usize, ()> {
                let src_len = src.len();
                let dst_len = dst.len();
                if src_len == 0 {
                    return Ok(0);
                }
                let mut in_pos = 0usize;
                let mut out_pos = 0usize;
                loop {
                    if in_pos >= src_len {
                        return Err(());
                    }
                    let token = src[in_pos];
                    in_pos += 1;
                    let lit_token = (token >> 4) as usize;
                    let match_token = (token & 0x0F) as usize;
                    if lit_token < 15 && in_pos + 16 <= src_len && out_pos + 16 <= dst_len {
                        let chunk: [u8; 16] = src[in_pos..in_pos + 16].try_into().map_err(|_| ())?;
                        dst[out_pos..out_pos + 16].copy_from_slice(&chunk);
                        in_pos += lit_token;
                        out_pos += lit_token;
                    } else {
                        let lit_len = if lit_token == 15 {
                            read_extra_len(src, &mut in_pos, 15, dst_len - out_pos)?
                        } else {
                            lit_token
                        };
                        let next_in = in_pos.checked_add(lit_len).ok_or(())?;
                        let next_out = out_pos.checked_add(lit_len).ok_or(())?;
                        if next_in > src_len || next_out > dst_len {
                            return Err(());
                        }
                        if lit_len != 0 {
                            dst[out_pos..next_out].copy_from_slice(&src[in_pos..next_in]);
                        }
                        in_pos = next_in;
                        out_pos = next_out;
                        if in_pos == src_len {
                            return if match_token == 0 { Ok(out_pos) } else { Err(()) };
                        }
                    }
                    if in_pos + 2 > src_len {
                        return Err(());
                    }
                    let offset = u16::from_le_bytes([src[in_pos], src[in_pos + 1]]) as usize;
                    in_pos += 2;
                    if offset == 0 || offset > out_pos {
                        return Err(());
                    }
                    let match_start = out_pos - offset;
                    if match_token < 15 && offset >= 8 && out_pos + 18 <= dst_len {
                        let match_len = match_token + 4;
                        if offset >= 16 {
                            let m: [u8; 16] = dst[match_start..match_start + 16].try_into().map_err(|_| ())?;
                            dst[out_pos..out_pos + 16].copy_from_slice(&m);
                        } else {
                            let a: [u8; 8] = dst[match_start..match_start + 8].try_into().map_err(|_| ())?;
                            dst[out_pos..out_pos + 8].copy_from_slice(&a);
                            let b: [u8; 8] = dst[match_start + 8..match_start + 16].try_into().map_err(|_| ())?;
                            dst[out_pos + 8..out_pos + 16].copy_from_slice(&b);
                        }
                        if match_len > 16 {
                            dst[out_pos + 16] = dst[match_start + 16];
                            dst[out_pos + 17] = dst[match_start + 17];
                        }
                        out_pos += match_len;
                        continue;
                    }
                    let match_len = if match_token == 15 {
                        read_extra_len(src, &mut in_pos, 19, dst_len - out_pos)?
                    } else {
                        match_token + 4
                    };
                    let next_out = out_pos.checked_add(match_len).ok_or(())?;
                    if next_out > dst_len {
                        return Err(());
                    }
                    if offset >= match_len {
                        dst.copy_within(match_start..match_start + match_len, out_pos);
                    } else if offset == 1 {
                        let byte = dst[match_start];
                        dst[out_pos..next_out].fill(byte);
                    } else {
                        dst.copy_within(match_start..match_start + offset, out_pos);
                        let mut copied = offset;
                        while copied < match_len {
                            let step = copied.min(match_len - copied);
                            dst.copy_within(out_pos..out_pos + step, out_pos + copied);
                            copied += step;
                        }
                    }
                    out_pos = next_out;
                }
            }

            pub fn run_into(out: &mut u64) {
                // Seq 1: 4 literals "ABCD", match offset 4, match_len 8 -> "ABCDABCDABCD" (12B)
                // Seq 2: 1 literal "Z", match offset 1, match_len 5 -> "ZZZZZZ" (6B)
                // Seq 3 (final): 3 literals "end", match_token 0 -> "end" (3B)
                let comp: &[u8] = &[
                    0x44, b'A', b'B', b'C', b'D', 0x04, 0x00,
                    0x11, b'Z', 0x01, 0x00,
                    0x30, b'e', b'n', b'd',
                ];
                let mut dst = [0u8; 64];
                let n = decompress_lz4_block(comp, &mut dst).unwrap();
                assert_eq!(&dst[..n], b"ABCDABCDABCDZZZZZZend");
                let mut h = 0u64;
                for &b in &dst[..n] { h = h.wrapping_mul(31).wrapping_add(b as u64); }
                let mut err_dst = [0u8; 64];
                assert!(decompress_lz4_block(&[0x10, b'a', 0x00, 0x00], &mut err_dst).is_err());
                *out = h;
            }
        "#;
        let (mut u, [dec, entry]) = unit(src, ["decompress_lz4_block", "run_into"]);
        let got = run_into(&mut u, entry);
        let want: u64 = b"ABCDABCDABCDZZZZZZend".iter().fold(0u64, |h, &b| h.wrapping_mul(31).wrapping_add(b as u64));
        assert_eq!(got, want);
        let _rir = unsafe { export_o3_rir(&mut *u, dec) }.expect("decompress_lz4_block O3 RIR");
        #[cfg(target_arch = "aarch64")]
        {
            let env = relax_backend::arm64::Env::standalone(true);
            let c = relax_backend::arm64::compile_freq(&relax_session::Options::default(), &_rir, &env, None).unwrap();
            let words: Vec<u32> = c.code[..c.text_len as usize]
                .chunks_exact(4)
                .map(|ch| u32::from_le_bytes(ch.try_into().unwrap()))
                .collect();
            // Count unsigned-offset `ldr x/w, [sp, #imm]` stack reloads across the whole function.
            let sp_loads = words.iter().filter(|&&w| (w & 0xBFC0_03E0) == 0xB940_03E0).count();
            assert!(sp_loads <= 24, "expected <= 24 stack reloads in decompress_lz4_block (got {sp_loads})");
        }
    }
}

/// An O3 snapshot leaves inline candidate `c` of root `id` out of this build (SPLIT_TRIES tries that
/// made no new front; `wanted`: the fronts its last try bailed on): said on every run, not only
/// under a trace, unless it has RIR by now. Those fronts were made and it still needs them, or
/// they cannot be made off the owner (`unmade`, by why). Left out for the run, the build keeps a
/// call there, which is a bug, not a policy (a warm launch kept quicksort's stable_partition a call
/// this way: sort_by_key 2.8x slower than with the disk cache off): only that line asks for a
/// report. One that waits is a note: its build is queued again once what it waits for is made,
/// and inlines the candidate then. The waits had said "Relax bug" too, and were nearly always
/// wrong: the test runs kept 11-13..11-26 said 977 owner waits on a front that needs the unit, and
/// 1 of their roots left that candidate out for the run after. The build waits for what it is
/// missing (left_out_wait): the items its fronts asked the owner's drain for that the drain has
/// not made yet (`noted`, wanted_key), and is queued again once, when the drain makes the first of
/// them. A build that waits on no such item (its fronts need the owner itself, or what they asked
/// for is made and they still failed) has the slots it needed built on the owner, each slot once
/// in the run, and is queued again once after that. Neither repeats for the same item or slot: a
/// build queued again after every drain that made anything was built hundreds of times in a run,
/// leaving the same candidate out each time (a large app: one decoder's O3 build 480 times, while
/// its allocator calls' fronts needed a static the drain was never asked for).
/// False: `c` has RIR by now (the build's install keeps it for a rebuild once it turns hot), or
/// nothing is left to wait for (it stays a call for this run).
pub(super) fn o3_left_out(up: *mut Unit, id: u32, c: u32, wanted: &[u32], unmade: &HashMap<u32, u8>, noted: &[u64]) -> bool {
    owner::publish(|| {
        let u = unsafe { &*up };
        if u.fns[c as usize].meta().rir.is_some() {
            return false;
        }
        let wait = left_out_wait(id, wanted, noted);
        let name = |s: u32| format!("#{} {}", s, short_name(&u.fns[s as usize].name()));
        let why = wanted.iter().map(|&s| match unmade.get(&s) {
            Some(&af) => format!("{} (its front is not made off the owner: {})", name(s), PREFRONT_FAIL_NAMES[af as usize]),
            None => format!("{} (made, and needed again)", name(s)),
        }).collect::<Vec<_>>().join(", ");
        let until = match wait {
            LeftOutWait::Item => "until the owner's drain makes what its fronts asked for",
            LeftOutWait::Owner => "until the owner builds what it needs",
            LeftOutWait::Never => "for this run (the owner built what it needs already)",
        };
        let report = if wait == LeftOutWait::Never { " -- Relax bug, report it" } else { "" };
        eprintln!("relax: the O3 build of {} leaves inline candidate {} out {}: it needs {}{}", name(id), name(c), until, why, report);
        wait != LeftOutWait::Never
    })
}

/// What a left-out O3 build waits for (left_out_wait)
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum LeftOutWait {
    /// an item its fronts asked the owner's drain for
    Item,
    /// the slots it needed, built on the owner (left_out_drain)
    Owner,
    /// nothing: the owner built those slots for an earlier left-out already
    Never,
}

/// An O3 build that left a candidate out, waiting (LeftOuts::waits)
pub(super) struct LeftOut {
    pub(super) root: u32,
    /// the drain items it waits on (wanted_key): the first one made queues it again
    pub(super) items: Vec<u64>,
    /// slots to build on the owner first (no item to wait on)
    pub(super) owner: Vec<u32>,
}

/// The left-out O3 builds and what the owner's drain made (LEFT_OUTS)
pub(super) struct LeftOuts {
    pub(super) waits: Vec<LeftOut>,
    /// builds an item they waited on came for (root, its owner slots): queued by left_out_drain
    pub(super) due: Vec<(u32, Vec<u32>)>,
    /// items the drain made, and those it could not make (wanted_key)
    pub(super) made: Option<crate::fxhash::HashSet<u64>>,
    pub(super) failed: Option<crate::fxhash::HashSet<u64>>,
    /// slots a left-out build had built on the owner: never asked for again
    pub(super) owner_built: Option<crate::fxhash::HashSet<u32>>,
}

/// Root `root`'s build left a candidate out needing the fronts of `wanted`, its fronts having asked
/// the drain for `noted`: it waits on those of them the drain has not made (or failed), else on
/// the slots of `wanted` no left-out had built on the owner yet.
pub(super) fn left_out_wait(root: u32, wanted: &[u32], noted: &[u64]) -> LeftOutWait {
    crate::zone_alloc::kept_with(|| {
        let mut st = LEFT_OUTS.lock().unwrap_or_else(|e| e.into_inner());
        let st = &mut *st;
        let made = st.made.get_or_insert_with(Default::default);
        let failed = st.failed.get_or_insert_with(Default::default);
        let mut items: Vec<u64> = noted.iter().copied().filter(|k| !made.contains(k) && !failed.contains(k)).collect();
        items.sort_unstable();
        items.dedup();
        let (items, owner, wait) = if !items.is_empty() {
            (items, Vec::new(), LeftOutWait::Item)
        } else {
            let built = st.owner_built.get_or_insert_with(Default::default);
            let slots: Vec<u32> = wanted.iter().copied().filter(|s| built.insert(*s)).collect();
            if slots.is_empty() {
                return LeftOutWait::Never;
            }
            (Vec::new(), slots, LeftOutWait::Owner)
        };
        match st.waits.iter_mut().find(|w| w.root == root) {
            Some(w) => {
                w.items.extend(items);
                w.items.sort_unstable();
                w.items.dedup();
                w.owner.extend(owner);
            }
            None => st.waits.push(LeftOut { root, items, owner }),
        }
        wait
    })
}

/// Item `key` (wanted_key) of the owner's drain is made (`ok`) or cannot be: the left-out builds
/// that wait on a made one are due (one queue each, left_out_drain); a failed one is waited on no
/// more (a build that waited on nothing else stays as built: the owner's lowering reports it).
pub(super) fn left_out_drained(key: u64, ok: bool) {
    crate::zone_alloc::kept_with(|| {
        let mut st = LEFT_OUTS.lock().unwrap_or_else(|e| e.into_inner());
        let st = &mut *st;
        if ok {
            st.made.get_or_insert_with(Default::default).insert(key);
        } else {
            st.failed.get_or_insert_with(Default::default).insert(key);
        }
        let mut i = 0;
        while i < st.waits.len() {
            let w = &mut st.waits[i];
            if w.items.contains(&key) {
                if ok {
                    let w = st.waits.swap_remove(i);
                    st.due.push((w.root, w.owner));
                    continue;
                }
                w.items.retain(|k| *k != key);
                if w.items.is_empty() && w.owner.is_empty() {
                    st.waits.swap_remove(i);
                    continue;
                }
            }
            i += 1;
        }
    })
}

/// Owner, between requests (after const_drain): the left-out O3 builds that are due (an item they
/// waited on was made) or wait on the owner alone (no item): the slots they needed are built here,
/// on the owner, each once in the run, and each build is queued again (a retier: the build
/// replaces the code that calls the candidate). Returns the slots queued.
pub(crate) fn left_out_drain() -> Vec<u32> {
    // (O3 stopped, the run ending: no O3 build is made again, and the owner builds nothing for one)
    if TIER_STOP.load(Ordering::SeqCst) {
        return Vec::new();
    }
    let due: Vec<(u32, Vec<u32>)> = {
        let mut st = LEFT_OUTS.lock().unwrap_or_else(|e| e.into_inner());
        if st.due.is_empty() && !st.waits.iter().any(|w| w.items.is_empty()) {
            return Vec::new();
        }
        let st = &mut *st;
        crate::zone_alloc::kept_with(|| {
            let mut due = std::mem::take(&mut st.due);
            st.waits.retain_mut(|w| {
                if !w.items.is_empty() {
                    return true;
                }
                due.push((w.root, std::mem::take(&mut w.owner)));
                false
            });
            due
        })
    };
    // (the unit const_drain made the items in: the one the left-out builds' fronts read)
    let up = cur_unit();
    let mut queued: Vec<u32> = Vec::with_capacity(due.len());
    for (root, slots) in due {
        if up.is_null() {
            break;
        }
        for s in slots {
            let f = unsafe { &(&*up).fns[s as usize] };
            if !f.is_building() && f.meta().build_err.is_none() && lowering_wanted(f) {
                let _ = unsafe { build_rir_mode(up, s, RirMode::Normal) };
            }
        }
        if !queued.contains(&root) {
            queued.push(root);
        }
    }
    for &id in &queued {
        crate::inspect::tierlog::note(id, crate::inspect::tierlog::ev::RETIER, 0, 0, 0);
        tier_push(id, Q_RETIER, 0);
    }
    queued
}

/// run_o3's scope of BUILD_WANTS (the scope it replaced comes back after it)
pub(super) struct BuildWants(pub(super) Option<Vec<u64>>);

impl BuildWants {
    pub(super) fn on() -> BuildWants {
        BuildWants(BUILD_WANTS.with(|b| b.replace(Some(Vec::new()))))
    }
    /// what this build's fronts asked for so far
    pub(super) fn noted() -> Vec<u64> {
        BUILD_WANTS.try_with(|b| b.borrow().clone().unwrap_or_default()).unwrap_or_default()
    }
}

impl Drop for BuildWants {
    fn drop(&mut self) {
        let prev = self.0.take();
        let _ = BUILD_WANTS.try_with(|b| b.replace(prev));
    }
}

/// O1 builds of `ids` off the owner (their fronts made ahead): prepared in a take (a publish), optimised on
/// this thread, stored by a finish (a publish). Rule I-PUB: a background build's O1 optimisation never
/// runs on the owner. What the take left out is left to the caller's own take.
pub(super) unsafe fn build_off_owner(up: *mut Unit, ids: &[(u32, RirMode)]) {
    if owner::is_owner() || ids.is_empty() {
        return;
    }
    let session = unsafe { crate::jit::unit_session(up) };
    let options = &session.options;
    let epoch0 = PATCH_EPOCH.load(Ordering::SeqCst);
    let front = owner::publish(|| (&*up).front.clone());
    let mut todo = ids.to_vec();
    let mut fronted: Vec<u32> = Vec::new();
    // (its takes are a build tree's: a build's inline candidates are built first, each in its own
    // takes, build_children)
    let mut tree = Tree::default();
    // a build whose preparation needed fronts (its own) is tried again after this thread made
    // them (take_prefronted's rounds), not left to the caller's take on the owner; one that asked
    // for its inline candidates is tried again once they are built
    for _ in 0..PREFRONT_ROUNDS {
        // the take, CAND_TAKE candidates a publish as the snapshot's (a publish is bounded by its
        // item count), and each stops for a program request (o3_candidates_begin): what it
        // prepared before a bail is still built
        let (mut preps, mut gave, mut asked, mut needs) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        let mut rest = &todo[..];
        let mut bailed = false;
        while !rest.is_empty() {
            let piece = &rest[..rest.len().min(CAND_TAKE)];
            let tree_ref = &tree;
            match owner::publish_or_bail(|| {
                let _t = TreeTake::enter(tree_ref, &[]);
                let (p, g, a, looked) = o3_candidates_begin(up, piece);
                (p, g, a, looked, owner::take_needs())
            }) {
                Ok((p, g, a, looked, n)) => {
                    preps.extend(p);
                    gave.extend(g);
                    asked.extend(a);
                    needs.extend(n);
                    rest = &rest[looked..];
                }
                Err(_) => {
                    bailed = true;
                    break;
                }
            }
        }
        if !preps.is_empty() {
            let mut done: Vec<Deferred> = Vec::new();
            for (c, prep) in preps {
                let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| optimize_tree(options, c, prep, &mut done)));
                done.push(match r { Ok(r) => (c, r), Err(p) => optimize_tree_panicked(up, c, p) });
            }
            owner::publish(|| o3_candidates_finish(up, epoch0, done));
        }
        if bailed {
            return;
        }
        if !asked.is_empty() && !build_children_batch(up, &front, epoch0, &[], &asked, &mut tree) {
            return;
        }
        todo.retain(|x| gave.iter().any(|g| g.0 == x.0) || asked.iter().any(|a| a.0 == x.0));
        // the builds that gave back on fronts go again only after new fronts
        let mut fronts_made = !needs.is_empty() && !needs.iter().any(|s: &u32| fronted.contains(s));
        if fronts_made {
            for s in needs {
                fronted.push(s);
                if !prefront_slot(&front, s) {
                    fronts_made = false;
                    break;
                }
            }
        }
        if !fronts_made {
            todo.retain(|x| asked.iter().any(|a| a.0 == x.0));
        }
        if todo.is_empty() {
            return;
        }
    }
}

/// Stores the RIR o3_candidates_begin's builds made off the owner (a publish), where nobody built
/// it meanwhile and no patch landed since `epoch`: a fresh build where the slot still has no RIR,
/// an upgrade where the slot's RIR is still upgradable (upgrade_replaces).
pub(super) unsafe fn o3_candidates_finish(up: *mut Unit, epoch: u64, done: Vec<Deferred>) {
    let t = cpu_ns();
    struct Fin(u64);
    impl Drop for Fin {
        fn drop(&mut self) { o3_owner(11, self.0); }
    }
    let _fin = Fin(t);
    if PATCH_EPOCH.load(Ordering::SeqCst) != epoch {
        CAND_SKIP[14].fetch_add(done.len() as u64, Ordering::Relaxed);
        return;
    }
    for (c, r) in done {
        let Ok((f, inl)) = r else { cand_skip(18); continue };
        let x = &(&*up).fns[c as usize];
        if x.is_building() || x.meta().build_err.is_some() {
            cand_skip(15);
            continue;
        }
        let store = match &x.meta().rir {
            None => true,
            Some(r) => upgrade_replaces(r, &f),
        };
        if store {
            cand_skip(17);
            store_rir(up, c, f, inl, 0, RIR_TIER_UP);
        } else {
            cand_skip(16);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::snap_index;
    use relax_backend::rir::Func;
    use std::sync::Arc;

    #[test]
    fn prelink_single_slot_word_publish_and_parallel_arm_counters() {
        use super::*;
        use crate::cache::TierVerdict;
        isolated_test!(prelink_single_slot_word_publish_and_parallel_arm_counters);
        crate::borrowck::lazy::disable_gandalf();
        let (mut u, _) = crate::jit::tests::unit_of("arm_par", "#![no_std] pub fn a() {}", &["a"], false);
        queue::stop_workers(std::time::Duration::from_secs(1));
        owner::call(owner::Class::Program, || unsafe {
            // 5,000 image slots (over arm's 4,096 parallel threshold): finals (parked, or no
            // verdict and no baseline) and counted (a baseline, or O3 code)
            const N: u32 = 5000;
            let first = u.new_slots(N as usize);
            let kind = |i: u32| match i % 4 { 0 => (TierVerdict::Parked, true, false), 1 => (TierVerdict::None, true, false),
                2 => (TierVerdict::None, false, false), _ => (TierVerdict::None, false, true) };
            let flags = crate::jit::PublishFlags::of(&u);
            let mut batch = Vec::with_capacity(N as usize);
            let mut want_finals = 0u64;
            for i in 0..N {
                let id = first + i;
                let (v, base, o3) = kind(i);
                let lazy = slot_word(&u, id);
                let code = u.slots.stub(id) + 4;
                let counted = Unit::stored_marks(v, o3, base, false) == 0;
                want_finals += u64::from(!counted);
                u.publish_prelinked_at_fast(id, code, 8, PcMap::default(), 0, !counted, flags);
                assert_eq!(slot_word(&u, id), if counted { lazy } else { code },
                    "publish writes a final slot's word once and leaves a counted slot's to arm (slot {i})");
                batch.push((id, code, v, base, o3));
            }
            // a slot already queued keeps no stub: its pending word gets its code
            let queued = first + 1;
            (*tier_rec(&u.slots, queued).add(3)).store(T_QUEUED, Ordering::Release);
            let finals0 = FINAL_SLOTS.load(Ordering::Relaxed);
            u.arm_counters_inner(&batch, true);
            assert_eq!(FINAL_SLOTS.load(Ordering::Relaxed) - finals0, want_finals, "FINAL_SLOTS counts exactly the finals");
            for &(id, code, v, base, o3) in &batch {
                let rec = tier_rec(&u.slots, id);
                let (stub, state) = ((*rec.add(2)).load(Ordering::Acquire), (*rec.add(3)).load(Ordering::Acquire));
                if id == queued {
                    assert_eq!((state, slot_word(&u, id)), (T_QUEUED, code), "a queued slot's pending word is its code");
                } else if Unit::stored_marks(v, o3, base, false) == 0 {
                    assert_ne!(stub, 0, "counted slot {id} has a count stub");
                    assert_eq!((state, slot_word(&u, id)), (T_COUNTING, stub), "counted slot {id}: word == its stub");
                    assert_eq!((*rec.add(1)).load(Ordering::Relaxed), code);
                } else {
                    assert_eq!((state, stub, slot_word(&u, id)), (T_FINAL, 0, code), "final slot {id}: word == its code");
                }
            }
        });
    }

    #[test]
    fn prelinked_cold_twin_and_borrowed_base_inherit_stored_final_verdict() {
        use super::*;
        use crate::cache::{tests::open_test_cache, CacheCell, TierVerdict};
        isolated_test!(prelinked_cold_twin_and_borrowed_base_inherit_stored_final_verdict);
        crate::borrowck::lazy::disable_gandalf();
        let (mut u, ids) = crate::jit::tests::unit_of("twin_final", "#![no_std]
            pub fn cold() {} pub fn base(x: u32) -> u32 { x ^ 9 }", &["cold", "base"], false);
        let base = ids[1];
        let up: *mut Unit = &mut *u;
        queue::stop_workers(std::time::Duration::from_secs(1));
        HEADLESS.store(true, Ordering::Release);
        let root = std::env::temp_dir().join(format!("relax-twin-final-{}", std::process::id()));
        let work = owner::call(owner::Class::Program, || unsafe {
            let cold = u.plain_twin(ids[0]);
            let code = u.slots.stub(cold);
            u.arm_counters_with_verdicts(&[(cold, code, TierVerdict::None, true, false)]);
            let rec = tier_rec(&u.slots, cold);
            assert_eq!((*rec.add(3)).load(Ordering::Acquire), T_FINAL);
            assert_eq!((*rec.add(5)).load(Ordering::Relaxed) & (STORED_FINAL | STORED_PARKED), STORED_FINAL);
            assert_eq!((*rec.add(2)).load(Ordering::Acquire), 0, "the image needed no count stub");

            let twin = u.plain_twin(base);
            let (code, pc, relocs, used_features) = compile_fn_with_features(up, twin).unwrap();
            let mut c = open_test_cache(&u, &root);
            c.record(&u, twin, &code, &relocs, &pc, used_features);
            c.record_tier_parked(&u, twin);
            c.flush().unwrap();
            u.cache = Some(Box::new(CacheCell::new(open_test_cache(&u, &root))));
            assert!(ready_code_locked(up, twin).is_some());
            assert_eq!(u.cache.as_ref().unwrap().tier_verdict(twin), Some(TierVerdict::Parked));
            assert!(u.borrow_twin(base).is_some());
            let mut work = borrow_begin(up, base).expect("first O2 for the borrowed base");
            work.kind = queue::O2Kind::Borrow;
            (work, twin, FINAL_SLOTS.load(Ordering::Relaxed))
        });
        let (work, twin, finals) = work;
        unsafe { o2_build_install(up, work) };
        owner::call(owner::Class::Program, || unsafe {
            assert!(u.fns[base as usize].is_compiled() && !u.fns[base as usize].is_borrowed());
            let rec = tier_rec(&u.slots, base);
            assert_eq!((*rec.add(3)).load(Ordering::Acquire), T_FINAL);
            assert_eq!((*rec.add(5)).load(Ordering::Relaxed) & (STORED_FINAL | STORED_PARKED), STORED_FINAL | STORED_PARKED);
            assert_eq!(u.fns[base as usize].meta().rir_from, RIR_TIER_UP);
            assert_eq!(FINAL_SLOTS.load(Ordering::Relaxed), finals + 1);
            let queued = queue::counts()[2];
            assert!(twin_base_build(up, twin, true), "the hot twin supersedes the parked decision");
            assert_eq!((*rec.add(3)).load(Ordering::Acquire), T_QUEUED);
            assert_eq!((*rec.add(5)).load(Ordering::Relaxed) & (STORED_FINAL | STORED_PARKED | STORED_RECOUNT), 0);
            assert_eq!(FINAL_SLOTS.load(Ordering::Relaxed), finals);
            assert!(!twin_base_build(up, twin, true), "the base already has its O3 job");
            assert_eq!(queue::counts()[2], queued + 1);
        });
        drop(u);
        std::fs::remove_dir_all(root).unwrap();
    }

    unsafe fn arm_core_leaf(u: &mut super::Unit, id: u32, plain_calls: bool) -> u64 {
        use super::*;
        let code = u.slots.stub(id);
        let mut r = Func::new("leaf".into(), 0);
        r.block();
        r.blocks[0].term = relax_backend::rir::Term::Ret(Vec::new());
        r.plain_calls = plain_calls;
        let f = &mut u.fns[id as usize];
        f.meta_mut().rir = Some(Arc::new(r));
        f.set_compiled(true);
        f.code = code;
        f.code_len = 32;
        note_frame(id, 0, 0, false);
        u.arm_counter(id, code);
        code
    }

    #[test]
    fn finalize_queued_leaf_keeps_aliases_on_its_body_and_counts_once() {
        use super::*;
        isolated_test!(finalize_queued_leaf_keeps_aliases_on_its_body_and_counts_once);
        let (mut u, ids) = crate::jit::tests::unit_of("queued_leaf", "#![no_std] pub fn leaf() {} pub fn alias() {}", &["leaf", "alias"], false);
        let (id, alias) = (ids[0], ids[1]);
        owner::call(owner::Class::Program, || unsafe {
            let code = arm_core_leaf(&mut u, id, true);
            u.attach_alias(alias, id);
            let rec = tier_rec(&u.slots, id);
            assert!(!finalize_queued_leaf(&u, id), "a counting slot belongs to its counter");
            (*rec.add(3)).store(T_QUEUED, Ordering::Release);
            assert!(!finalize_queued_leaf(&u, id), "unverified-mode RIR still needs its build");
            Arc::make_mut(u.fns[id as usize].meta_mut().rir.as_mut().unwrap()).plain_calls = false;
            let count = FINAL_SLOTS.load(Ordering::Relaxed);
            assert!(finalize_queued_leaf(&u, id));
            assert_eq!((*rec.add(3)).load(Ordering::Acquire), T_FINAL);
            assert_eq!(SlotWord::of(&u.slots, id).load(Ordering::Acquire), code);
            assert_eq!(SlotWord::of(&u.slots, alias).load(Ordering::Acquire), code);
            assert!(!finalize_queued_leaf(&u, id), "a duplicate pick cannot finalize twice");
            assert_eq!(FINAL_SLOTS.load(Ordering::Relaxed), count + 1);
        });
    }

    #[test]
    fn test_harness_mode_uses_full_pgo_and_o2_pipeline() {
        use super::*;
        isolated_test!(test_harness_mode_uses_full_pgo_and_o2_pipeline);
        crate::borrowck::lazy::disable_gandalf();
        queue::stop_workers(std::time::Duration::from_secs(1));
        let (mut u, ids) = crate::jit::tests::unit_of("suite_tiers",
            "#![no_std] pub fn apply(f: fn(u32) -> u32, x: u32) -> u32 { f(x) } pub fn leaf() {}",
            &["apply", "leaf"], false);
        let (apply, leaf) = (ids[0], ids[1]);
        let up: *mut Unit = &mut *u;
        let _held = MainHeld::new();
        startup_test();
        set_ahead_level(crate::options::AheadLevel::AotMax);
        owner::call(owner::Class::Program, || unsafe {
            let (bytes, map, relocs) = compile_fn(up, apply).unwrap();
            let code = u.install(apply, &bytes, &relocs, map, 0).unwrap();
            u.arm_counter(apply, code);
            o2_enqueue_front(up, apply);
            assert!(queue::cancel_o2(up as usize, apply), "the hot function gets an O2 offer");

            arm_core_leaf(&mut u, leaf, false);
            let threshold = u.tier1.as_ref().unwrap().threshold;
            for id in [apply, leaf] {
                let rec = tier_rec(&u.slots, id);
                // Charge one burst at a single tier-clock instant so it cannot decay below the bar.
                let (now, wall) = tier_clocks();
                tier_count_fresh(rec, threshold, now, wall);
                tier_charge(rec, threshold);
                let rate = tier_check(rec, threshold, now, wall + 1).expect("one threshold of calls admits a build");
                assert!(queue_counting(&u, id, rec, Q_CALLS, rate));
            }
        });
        drain_tier_inbox();
        let entries = queue::tiers();
        for id in [apply, leaf] {
            run_o3(*entries.iter().find(|e| e.0 == id).expect("a queued call-hot slot"));
        }
        assert!(u.frequency_profiles.contains_key(&apply), "the indirect call gets a counted PGO build");
        assert!(COUNTING.lock().unwrap().iter().any(|entry| entry.id == apply && !entry.parked));
        assert!(!u.fns[apply as usize].is_o3(Ordering::Acquire), "O3 must wait for the counts");
        unsafe {
            assert_eq!((*tier_rec(&u.slots, leaf).add(3)).load(Ordering::Acquire), T_FINAL);
            assert_eq!(slot_word(&u, leaf), u.fns[leaf as usize].code);
        }
        assert!(!u.fns[leaf as usize].is_o3(Ordering::Acquire), "the small core leaf skips the O3 build");
        let stayed = crate::run_threads::end_all(std::time::Duration::from_secs(5));
        assert!(stayed.is_empty(), "run threads stayed alive: {stayed:?}");
        drop(_held);
    }

    const O3_ORIGIN_SRC: &str = "#![no_std]
#[inline(never)] pub fn a(n: u64) -> u64 { let mut x = 3u64; let mut i = 0u64; while i < n { x = ((x & 0x0fff_ffff) * 31) + (i ^ 0x9e37); i += 1; } x }
#[inline(never)] pub fn b(n: u64) -> u64 { let mut x = 5u64; let mut i = 0u64; while i < n { x = ((x & 0x0fff_ffff) * 37) + (i ^ 0x9e37); i += 1; } x }
#[inline(never)] pub fn c(n: u64) -> u64 { let mut x = 7u64; let mut i = 0u64; while i < n { x = ((x & 0x0fff_ffff) * 41) + (i ^ 0x9e37); i += 1; } x }
pub fn go(io: *mut [u64; 3]) { unsafe { (*io)[1] = a((*io)[0]) ^ b((*io)[0]) ^ c((*io)[0]); } }";

    fn o3_origin_want(n: u64) -> u64 {
        let f = |mut x: u64, m: u64| { for i in 0..n { x = ((x & 0x0fff_ffff) * m) + (i ^ 0x9e37); } x };
        f(3, 31) ^ f(5, 37) ^ f(7, 41)
    }

    /// O3_ORIGIN_SRC's `a`, `b`, `c` as warm O3 code (O3Baseline: no profile) behind their count
    /// stubs, and its `go`.
    fn o3_origin_unit(tag: &str, session: crate::Session) -> (Box<super::Unit>, [u32; 3], u64) {
        use super::*;
        crate::borrowck::lazy::disable_gandalf();
        queue::stop_workers(std::time::Duration::from_secs(1));
        let (mut u, ids) = crate::jit::tests::unit_of_session(tag, O3_ORIGIN_SRC, &["a", "b", "c", "go"], session);
        let up: *mut Unit = &mut *u;
        unsafe { UNIT = up };
        let entry = owner::call(owner::Class::Program, || u.entry(ids[3]));
        // (their first calls build and install them behind count stubs)
        assert_eq!(o3_origin_go(&mut u, entry, 40), o3_origin_want(40));
        let counting = owner::call(owner::Class::Program, || ids[..3].iter().map(|&id| {
            u.fns[id as usize].set_o3_baseline(true, Ordering::Release);
            u.fns[id as usize].is_compiled() && unsafe { (*tier_rec(&u.slots, id).add(3)).load(Ordering::Acquire) } == T_COUNTING
        }).collect::<Vec<_>>());
        assert_eq!(counting, [true; 3], "built and counting");
        assert_eq!(TIER_UNIT.load(Ordering::Acquire), up, "run_o3 serves this unit");
        (u, [ids[0], ids[1], ids[2]], entry)
    }

    fn o3_origin_go(u: &mut super::Unit, entry: u64, n: u64) -> u64 {
        let mut io = [n, 0, 0];
        unsafe { super::call_jit(u, entry, &mut io as *mut [u64; 3] as u64) }.unwrap_or_else(|p| panic!("{}", p.message));
        io[1]
    }

    #[test]
    fn a_hot_o3_slot_keeps_its_code_without_pgo() {
        use super::*;
        isolated_test!(a_hot_o3_slot_keeps_its_code_without_pgo);
        let mut session = crate::Session::default();
        session.options.ctfe = crate::options::Ctfe::Off;
        assert!(!pgo_on(&session.options), "PGO is opt-in (RELAX_PGO=1)");
        let (mut u, [a, ..], entry) = o3_origin_unit("o3_no_pgo", session);
        let up: *mut Unit = &mut *u;
        let code = u.fns[a as usize].code;
        // the hottest calls there are: no counted build, no O3 rebuild, no owner work
        let queued = owner::call(owner::Class::Program, || unsafe { queue_counting(&*up, a, tier_rec(&(*up).slots, a), Q_CALLS, u64::MAX) });
        assert!(queued);
        run_o3((a, Q_CALLS, wall_ns(), u64::MAX));
        run_o3((a, Q_LOOP, wall_ns(), u64::MAX));
        assert!(!unsafe { counted_build(up, a, false) });
        assert_eq!(u.fns[a as usize].code, code, "the O3 code stays");
        assert!(u.fns[a as usize].is_o3_baseline(Ordering::Acquire));
        assert!(!u.frequency_profiles.contains_key(&a) && COUNTING.lock().unwrap().is_empty());
        assert_eq!(PGO_STATS[0].load(Ordering::Relaxed), 0);
        assert_eq!(o3_origin_go(&mut u, entry, 40), o3_origin_want(40));
    }

    #[test]
    fn an_o3_slot_is_counted_at_o3_past_its_bar_and_cap() {
        use super::*;
        isolated_test!(an_o3_slot_is_counted_at_o3_past_its_bar_and_cap);
        let mut session = crate::Session::default();
        session.options.ctfe = crate::options::Ctfe::Off;
        session.options.pgo = true;
        let (mut u, [a, b, c], entry) = o3_origin_unit("o3_pgo", session);
        let up: *mut Unit = &mut *u;
        let threshold = u.tier1.as_ref().unwrap().threshold;
        assert!(!o3_pgo_hot(Q_CALLS, threshold, threshold) && o3_pgo_hot(Q_CALLS, u64::MAX, threshold), "PGO_O3_RISE");
        // hot at the plain bar, under the O3 one: it keeps its code
        let code = u.fns[a as usize].code;
        run_o3((a, Q_CALLS, wall_ns(), 1));
        assert_eq!(u.fns[a as usize].code, code);
        assert!(!u.frequency_profiles.contains_key(&a));
        // past it: its counting code is O3 code, never O1 (tier0_codegen_rir)
        assert!(unsafe { counted_build(up, a, false) });
        assert!(unsafe { counted_build(up, b, false) });
        assert_eq!(PGO_O3_COUNTED.load(Ordering::Relaxed), 2, "both counted at O3");
        assert!(!unsafe { counted_build(up, c, false) }, "PGO_O3_SLOTS");
        assert_eq!(PGO_O3_COUNTED.load(Ordering::Relaxed), 2);
        assert!(!u.frequency_profiles.contains_key(&c));
        assert_eq!(o3_origin_go(&mut u, entry, 40), o3_origin_want(40));
        assert!(u.frequency_profiles[&a].counters.iter().any(|n| n.load(Ordering::Relaxed) > 0), "the O3 probe counts");
        assert!(unsafe { compile_tier1(up, a) }, "its profiled O3 build");
        assert!(u.fns[a as usize].is_o3(Ordering::Acquire));
        assert_eq!(o3_origin_go(&mut u, entry, 40), o3_origin_want(40));
    }

    #[test]
    fn tier_roots_are_background_work_off_the_ui_thread() {
        use super::*;
        isolated_test!(tier_roots_are_background_work_off_the_ui_thread);
        crate::jit::MAIN_TID.store(crate::os::thread::current(), Ordering::Relaxed);
        assert_eq!(tier_root_class(), owner::Class::Program, "the UI thread's own wait keeps its rank");
        let served = std::thread::spawn(|| owner::call(tier_root_class(), || owner::serving().0)).join().unwrap();
        assert_eq!(served, owner::Class::Background, "an O3 worker's tier root is speculative");
    }

    #[test]
    fn o3_candidates_fresh_normal_skips_baseline_during_startup() {
        use super::*;
        isolated_test!(o3_candidates_fresh_normal_skips_baseline_during_startup);
        crate::borrowck::lazy::disable_gandalf();
        let (mut u, ids) = crate::jit::tests::unit_of("fresh_normal", "#![no_std] pub fn work(x: u32) -> u32 { x + 1 }", &["work"], false);
        let id = ids[0];
        STARTUP_PHASE.store(1, Ordering::Release);
        assert!(prefront_slot(&u.front, id));
        owner::call(owner::Class::Program, || unsafe {
            assert!(startup_phase() && u.verdict_clean(id) && u.fns[id as usize].meta().rir.is_none());
            let (preps, gave, asked, looked) = o3_candidates_begin(&mut *u, &[(id, RirMode::Normal)]);
            assert_eq!(looked, 1);
            assert!(gave.is_empty() && asked.is_empty());
            assert_eq!(preps.len(), 1, "the fresh normal candidate was prepared in one take");
            assert_eq!(preps[0].0, id);
            assert!(!preps[0].1.func.baseline, "startup produced throwaway baseline RIR");
        });
    }

    #[test]
    fn normal_build_creates_and_preserves_unverified_baseline() {
        use super::*;
        isolated_test!(normal_build_creates_and_preserves_unverified_baseline);
        let (mut u, ids) = crate::jit::tests::unit_of("unverified_normal", "#![no_std] pub fn work(x: u32) -> u32 { x + 1 }", &["work"], false);
        let id = ids[0];
        crate::borrowck::event::set_app_scope(vec![u.prog.crates[0].root_path().to_owned()]);
        SPECV_HOLD.store(1, Ordering::Relaxed);
        owner::call(owner::Class::Program, || unsafe {
            let f = &u.fns[id as usize];
            f.set_unverified(true, Ordering::Relaxed);
            assert!(!u.verdict_clean(id) && f.meta().rir.is_none());
            build_rir_mode(&mut *u, id, RirMode::Normal).unwrap();
            let first = u.fns[id as usize].meta().rir.clone().expect("a fresh unverified slot needs RIR");
            assert!(first.baseline, "a pending verdict requires baseline RIR");
            build_rir_mode(&mut *u, id, RirMode::Normal).unwrap();
            assert!(u.fns[id as usize].meta().rir.as_ref().is_some_and(|r| Arc::ptr_eq(r, &first)), "an unverified upgrade must keep the original RIR");
        });
    }

    #[test]
    fn snap_index_matches_linear_lookup() {
        let body = || Arc::new(Func::new("callee".into(), 0));
        let entries = [(7, body(), 2), (3, body(), 4), (7, body(), 8)];
        for snap in [&entries[..0], &entries[..]] {
            let index = snap_index(snap);
            for id in [3, 7, 9] {
                let linear = snap.iter().find(|x| x.0 == id).map(|x| (Arc::as_ptr(&x.1), x.2));
                assert_eq!(index.get(&id).map(|&i| (Arc::as_ptr(&snap[i].1), snap[i].2)), linear);
            }
        }
    }
}

#[cfg(test)]
mod image_stub_tests {
    use super::*;

    #[test]
    fn emit_count_stubs_direct_fill_and_empty_alias_guard() {
        isolated_test!(emit_count_stubs_direct_fill_and_empty_alias_guard);
        crate::borrowck::lazy::disable_gandalf();
        let (mut u, ids) = crate::jit::tests::unit_of("image_counter",
            "#![no_std] pub fn value(out: *mut u64) { unsafe { *out = 37; } }", &["value"], false);
        let id = ids[0];
        let up = &mut *u as *mut Unit;
        let stub = owner::call(owner::Class::Program, || unsafe {
            let (bytes, pc, relocs) = compile_fn(up, id).unwrap();
            let at = u.install(id, &bytes, &relocs, pc, 0).unwrap();
            let rec = tier_rec(&u.slots, id);
            (*rec.add(3)).store(0, Ordering::Release);
            assert!(u.aliased_by.is_empty());
            u.arm_counters_with_verdicts(&[(id, at, crate::cache::TierVerdict::None, true, false)]);
            let stub = slot_ready_fast(&u, id).unwrap();
            assert_ne!(stub, at);
            assert_eq!(stub, (*rec.add(2)).load(Ordering::Acquire));
            let machine = x64::count_stub(stub, rec as u64, id, at, u.hot_entry, call_weight(u64::from(u.fns[id as usize].code_len)));
            let actual = std::slice::from_raw_parts(stub as *const u8, x64::COUNT_STUB_SIZE);
            assert_eq!(&actual[..machine.len()], machine.as_slice());
            assert!(actual[machine.len()..].iter().all(|&b| b == 0xcc));
            (*rec).store(1, Ordering::Release);
            stub
        });
        let mut out = 0u64;
        unsafe { call_jit(up, stub, &mut out as *mut u64 as u64) }.unwrap_or_else(|p| panic!("{}", p.message));
        assert_eq!(out, 37, "count stub continued into the compiled body");
        assert_ne!(unsafe { (*tier_rec(&u.slots, id)).load(Ordering::Acquire) }, 1, "hot call did not update its budget");
    }
}

/// arm_counters' first phase for `slots` (distinct ids when on a worker): each slot's tier
/// record starts counting or final. Returns the slots that need count stubs (in order), how
/// many went final, and (`words_pending`) the slots left unarmed whose word still waits for
/// their code.
unsafe fn arm_chunk(u: &Unit, slots: &[(u32, u64, crate::cache::TierVerdict, bool, bool)], threshold: u64, now: u64, wall: u64, words_pending: bool) -> (Vec<(u32, u64)>, u64, Vec<(u32, u64)>) {
    let mut need_stub = Vec::with_capacity(slots.len());
    let mut finals = 0u64;
    let mut rewrite = Vec::new();
    let mut mark_memo = crate::fxhash::HashMap::default();
    for &(id, code, verdict, base, o3) in slots {
        match arm_one_prelinked(u, id, code, u.fns[id as usize].code_len, verdict, base, o3, threshold, now, wall, &mut mark_memo) {
            PrelinkArm::Skip | PrelinkArm::Armed(false) => {}
            PrelinkArm::Armed(true) => if words_pending { rewrite.push((id, code)) },
            PrelinkArm::NeedStub => need_stub.push((id, code)),
            PrelinkArm::Final => finals += 1,
        }
    }
    (need_stub, finals, rewrite)
}

/// What arming one prelinked slot's counter did (`arm_one_prelinked`).
pub(super) enum PrelinkArm {
    /// a constant-evaluation twin: no counter
    Skip,
    /// armed already (true: with no stored mark, so the word a prelink left for its stub takes
    /// its code instead)
    Armed(bool),
    /// counting: its word takes a count stub
    NeedStub,
    /// final by its stored marks: its word is its code
    Final,
}

/// Arms the tier record of prelinked slot `id` (code `code`, `code_len` bytes), writing only that
/// record (workers may arm distinct slots at once). `marks`, the confirmation and the record words
/// as arm_counters gives them. Reads only the entries' keys, `rir` and hot hints (its own and its
/// closure parents'), never their code fields: the fused publish arms its slots before it writes
/// their entries (`code_len` is the length it will write).
pub(super) unsafe fn arm_one_prelinked(u: &Unit, id: u32, code: u64, code_len: u32, verdict: crate::cache::TierVerdict, base: bool, o3: bool,
    threshold: u64, now: u64, wall: u64, mark_memo: &mut crate::fxhash::HashMap<DefId, u8>) -> PrelinkArm {
    let f = &u.fns[id as usize];
    if matches!(*f.key(), FnKey::Ctfe(_)) { return PrelinkArm::Skip; }
    let is_twin = matches!(*f.key(), FnKey::Plain(_));
    let marks = Unit::stored_marks(verdict, o3, base, is_twin);
    let rec = tier_rec(&u.slots, id);
    if (*rec.add(3)).load(Ordering::Acquire) != 0 {
        return PrelinkArm::Armed(marks == 0);
    }
    tier_count_fresh(rec, threshold, now, wall);
    (*rec.add(1)).store(code, Ordering::Relaxed);
    let bytes = u64::from(code_len);
    let confirm = if f.meta().rir.is_none() && !f.is_hot_hint(Ordering::Relaxed) && relax_level_memo(u, id, mark_memo) < 2 { WARM_CONFIRM_INIT } else { 0 };
    (*rec.add(5)).update(Ordering::Relaxed, Ordering::Relaxed, |old| bytes | marks | confirm | (old & RETIER_FIX));
    if marks == 0 {
        PrelinkArm::NeedStub
    } else {
        (*rec.add(2)).store(0, Ordering::Relaxed);
        (*rec.add(7)).store(now, Ordering::Relaxed);
        (*rec.add(3)).store(T_FINAL, Ordering::Release);
        PrelinkArm::Final
    }
}

#[cfg(test)]
mod pool_tests {
    use super::*;
    use relax_pool_wire::{NeverCancel, TierRank};

    pub(super) static HOT_CALLS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    rt_fn! { leaf fn seven() -> u64 { 7 } }
    rt_fn! { leaf fn nine() -> u64 { 9 } }

    #[test]
    fn pool_o3_dispatch_without_pgo() {
        isolated_test!(pool_o3_dispatch_without_pgo);
        crate::borrowck::lazy::disable_gandalf();
        let mut session = crate::Session::default();
        session.options.ctfe = crate::options::Ctfe::Off;
        session.options.tier1_calls = 64;
        assert!(!pgo_on(&session.options));
        let src = "#![no_std] pub fn body() -> u64 { 7 } pub fn lower() -> u64 { 9 }";
        let (mut u, _) = crate::jit::tests::unit_of_session("pool_direct_o3", src, &[], session);
        queue::stop_workers(std::time::Duration::from_secs(1));
        let obs = jit_obs();
        obs.reset();
        owner::call(owner::Class::Program, || {
            let names = ["body", "lower"];
            assert_eq!(u.new_pool_slots(&names, &NeverCancel).unwrap(), 0);
            for (id, name) in names.into_iter().enumerate() {
                let d = (0..u.prog.defs.len() as u32).map(DefId).find(|&d| u.prog.name(d) == name).unwrap();
                assert!(u.name_slot_as(id as u32, FnKey::Inst(d, vec![]), Some(name)));
            }
            let code = x64::jump_to(seven as *const () as u64);
            let digest = std::sync::Arc::new(crate::gate::CodeDigest { own: crate::gate::Dg::Unknown, ctx: Box::default() });
            let at = u.install_pool_o3(0, &code, &[], &[], &[], &digest, 0, false).unwrap();
            let v = u.pool_verdict(0).unwrap();
            assert_eq!(v.rank, TierRank::O3Baseline);
            assert!(v.counting_eligible, "the same object remains usable with PGO enabled");
            u.arm_pool_counters([(0, at)]);
            assert_eq!(slot_word(&u, 0), at);
            assert_eq!(obs.snapshot().counters.tier_stubs_emitted, 0);
            assert!(TIER_UNIT.load(Ordering::Acquire).is_null());
            let idle = u.tier1.as_ref().unwrap().threshold;
            // SAFETY: this isolated process keeps u and both records live.
            unsafe {
                adopt_runtime_unit(&mut *u);
                let counter = &*tier_rec(&u.slots, 0).add(8);
                assert_eq!(counter.load(Ordering::Relaxed), idle);
                counter.store(u64::MAX, Ordering::Relaxed);
                rt_loop_hot(u.slots.tier(0) + TIER_LOOP, 0);
                assert_eq!(counter.load(Ordering::Relaxed), idle);
                clear_runtime_unit_for_test(&mut *u);
            }
            // SAFETY: this test body and its permanent entry both return u64.
            let call: rt_fn_ty!(fn() -> u64) = unsafe { std::mem::transmute(u.slots.thunk(0) as usize) };
            for _ in 0..=idle { assert_eq!(call(), 7); }
            assert_eq!(HOT_CALLS.load(Ordering::Relaxed), 0);
            assert_eq!(TIER_QUEUED.load(Ordering::Relaxed), 0);
            assert_eq!(TIER1_INSTALLS.load(Ordering::Relaxed), 0);

            let lower = u.install(1, &x64::jump_to(nine as *const () as u64), &[], vec![], 0).unwrap();
            u.arm_pool_counters([(1, lower)]);
            assert_ne!(slot_word(&u, 1), lower, "O1 still counts towards O3");
            rt_loop_hot(u.slots.tier(1) + TIER_LOOP, 0);
            // SAFETY: this installed slot's tier record is pinned by u.
            let budget = unsafe { (*tier_rec(&u.slots, 1).add(8)).load(Ordering::Relaxed) };
            assert_eq!(budget, (u.tier1.as_ref().unwrap().threshold / LOOP_CHUNK_DIV).max(1));
            let promoted = u.install_pool_o3(1, &code, &[], &[], &[], &digest, 0, false).unwrap();
            assert_eq!(slot_word(&u, 1), promoted);
            assert_eq!(obs.snapshot().counters.tier_stubs_emitted, 1);
            for id in [0, 1] {
                let rec = tier_rec(&u.slots, id);
                // SAFETY: owner holds both installed slots and their records.
                unsafe {
                    assert_eq!((*rec.add(2)).load(Ordering::Acquire), 0);
                    assert_eq!((*rec.add(3)).load(Ordering::Acquire), 0);
                    assert_eq!((*rec.add(8)).load(Ordering::Relaxed), idle);
                }
            }

            let final_body = u.install_pool_o3(1, &code, &[], &[], &[], &digest, 1, false).unwrap();
            assert_eq!(u.pool_verdict(1).unwrap().rank, TierRank::O3Pgo);
            u.arm_pool_counters([(1, final_body)]);
            assert_eq!(slot_word(&u, 1), final_body);
            assert_eq!(obs.snapshot().counters.tier_stubs_emitted, 1);
            // SAFETY: the owner holds slot 1. Its final state prevents
            // rearming without putting any work on the hot queue.
            unsafe {
                let rec = tier_rec(&u.slots, 1);
                assert_eq!((*rec.add(2)).load(Ordering::Acquire), 0);
                assert_eq!((*rec.add(3)).load(Ordering::Acquire), T_QUEUED);
                assert_eq!((*rec.add(8)).load(Ordering::Relaxed), idle);
            }
            assert_eq!(TIER_QUEUED.load(Ordering::Relaxed), 0);

            u.patch_gen = 1;
            // SAFETY: this test is the sole owner through the patch and rollback.
            unsafe {
                let patched = install_patched(&mut *u, 0, &x64::jump_to(nine as *const () as u64), vec![], &[], 1).unwrap();
                let word = &*tier_rec(&u.slots, 0).add(8);
                assert_ne!(slot_word(&u, 0), patched, "the new O1 body must count");
                assert_eq!(word.load(Ordering::Relaxed), 0);
                rt_loop_hot(u.slots.tier(0) + TIER_LOOP, 0);
                assert_eq!(word.load(Ordering::Relaxed), budget);
                u.restore_before(0, 1);
                assert_eq!(slot_word(&u, 0), at);
                assert_eq!(word.load(Ordering::Relaxed), idle);
            }
        });
        TIER_UNIT.store(std::ptr::null_mut(), Ordering::Release);
    }

    #[test]
    #[cfg(unix)]
    fn complete_precompile_arms_no_counters_without_pgo() {
        isolated_test!(complete_precompile_arms_no_counters_without_pgo);
        let src = r#"#![no_std]
            #[cold] #[inline(never)] pub fn slow() -> u64 { 20 }
            pub extern "C" fn main() -> u64 { slow() + 22 }
        "#;
        crate::cache::pool_runtime::with_precompiled_desktop(src, |mut out, _| {
            queue::stop_workers(std::time::Duration::from_secs(1));
            let gate = out.unit.hydrate.clone();
            let bridge = gate.pool_bridge().unwrap();
            assert!(bridge.complete_o3 && !pgo_on(&out.unit.session.options));
            let slow = (0..bridge.slot_count() as u32).find(|&s| bridge.slot_binding(s).unwrap().name.contains("slow")).unwrap();
            let up = &mut *out.unit as *mut Unit;
            let entry = out.unit.entry(out.main);
            // SAFETY: the unit stays pinned through the call, and main's entry returns u64.
            let value = unsafe {
                set_runtime_unit(up);
                crate::domain::enter((&*up).syms.dom0());
                let value = std::mem::transmute::<usize, unsafe extern "C" fn() -> u64>(entry as usize)();
                clear_runtime_unit_for_test(up);
                value
            };
            assert_eq!(value, 42);
            let code = bridge.installed(slow).expect("main's call linked the cold body").code;
            let v = out.unit.pool_verdict(slow).unwrap();
            assert_eq!(v.rank, TierRank::O1);
            assert!(out.unit.pool_counts(v) && !out.unit.linked_counts(v), "a body built in the run would still count");
            owner::call(owner::Class::Program, || out.unit.arm_pool_counters([(out.main, bridge.installed(out.main).unwrap().code), (slow, code)]));
            assert_eq!(slot_word(&out.unit, slow), code);
            // SAFETY: the linked body's tier record is pinned by the unit.
            assert_eq!(unsafe { (*tier_rec(&out.unit.slots, slow).add(3)).load(Ordering::Acquire) }, 0);
            assert_eq!(jit_obs().snapshot().counters.tier_stubs_emitted, 0);
            assert!(queue::counts().iter().all(|&n| n == 0), "no O2 or O3 queue: {:?}", queue::counts());
            assert_eq!(TIER_QUEUED.load(Ordering::Relaxed), 0);
        });
    }

    #[test]
    fn pool_counter_batch_promotes_and_rejects_stale_takes() {
        isolated_test!(pool_counter_batch_promotes_and_rejects_stale_takes);
        crate::borrowck::lazy::disable_gandalf();
        let names: Vec<_> = (0..128).map(|i| format!("body{i}")).collect();
        let mut src = String::from("#![no_std]\n");
        for name in &names { src.push_str(&format!("pub fn {name}() -> u64 {{ 7 }}\n")); }
        let (mut u, _) = crate::jit::tests::unit_of("pool_counters", &src, &[], false);
        queue::stop_workers(std::time::Duration::from_secs(1));
        let obs = jit_obs();
        obs.reset();
        owner::call(owner::Class::Program, || {
            u.watch_code_window();
            let names: Vec<_> = names.iter().map(String::as_str).collect();
            assert_eq!(u.new_pool_slots(&names, &NeverCancel).unwrap(), 0);
            let code = x64::jump_to(seven as *const () as u64);
            let better = x64::jump_to(nine as *const () as u64);
            let digest = std::sync::Arc::new(crate::gate::CodeDigest { own: crate::gate::Dg::Unknown, ctx: Box::default() });
            let mut rows = Vec::new();
            for (i, name) in names.into_iter().enumerate() {
                let id = i as u32;
                if id != 2 {
                    let d = (0..u.prog.defs.len() as u32).map(DefId).find(|&d| u.prog.name(d) == name).unwrap();
                    assert!(u.name_slot_as(id, FnKey::Inst(d, vec![]), Some(name)));
                }
                let at = match id {
                    0 => {
                        let capped = u.pool_candidate(id, CodeKind::new(tier::O1, origin::FRESH), false, true, 0).unwrap();
                        u.install_pool_body(id, u.fns[i].version, &code, &[], &[], &[], &digest, capped, false, &NeverCancel).unwrap()
                    }
                    1 => u.install_pool_o3(id, &code, &[], &[], &[], &digest, 1, false).unwrap(),
                    3 => {
                        let _kind = code_as(CodeKind::new(tier::O3, origin::O3_BASELINE));
                        u.install(id, &code, &[], vec![], 0).unwrap()
                    }
                    _ => u.install(id, &code, &[], vec![], 0).unwrap(),
                };
                assert!(u.owns_code(at));
                rows.push((id, at));
            }
            assert!(u.pool_verdict(0).unwrap().capped);
            assert_eq!(u.pool_verdict(1).unwrap().rank, TierRank::O3Pgo);
            assert!(!u.pool_verdict(2).unwrap().counting_eligible);
            assert_eq!(u.pool_verdict(3).unwrap().rank, TierRank::O3Baseline);
            u.arm_pool_counters(rows[..3].iter().copied());
            let c = obs.snapshot().counters;
            assert_eq!((c.tier_stubs_emitted, c.tier_stub_bytes), (0, 0));
            let stale = TierTake::capture(&u, 6).unwrap();
            u.arm_pool_counters(rows.iter().copied());
            u.arm_pool_counters(rows.iter().copied());
            let c = obs.snapshot().counters;
            let n = rows.len() as u64 - 3;
            assert_eq!(c.tier_stubs_emitted, n);
            assert_eq!(c.tier_stub_bytes, n * x64::COUNT_STUB_SIZE as u64);
            assert_eq!(u.window_use[WIN_COUNTERS].load(Ordering::Relaxed), c.tier_stub_bytes);
            assert!(c.tier_icache_sync_us > 0);
            eprint!("{}", obs.snapshot().format("pool-armed"));
            let run = |u: &Unit, id| {
                // SAFETY: all test bodies and their permanent entries have this ABI.
                let call: rt_fn_ty!(fn() -> u64) = unsafe { std::mem::transmute(u.slots.thunk(id) as usize) };
                call()
            };
            for &(id, at) in &rows {
                assert_eq!(slot_word(&u, id) == at, id < 3);
                assert!(u.owns_code(slot_word(&u, id)));
                assert_eq!(run(&u, id), 7);
            }
            // Same target and semantic version, but the dispatch sequence changed twice.
            // SAFETY: the owner holds the live Unit and the slots' counting records.
            unsafe {
                // An old baseline frame can reach the helper after PGO took its slot.
                let retired = &*tier_rec(&u.slots, 1).add(8);
                retired.store(u64::MAX, Ordering::Relaxed);
                rt_loop_hot(u.slots.tier(1) + TIER_LOOP, 0);
                assert_eq!(retired.load(Ordering::Relaxed), u.tier1.as_ref().unwrap().threshold);
                rt_loop_hot(u.slots.tier(3) + TIER_LOOP, 0);
                assert_eq!((*tier_rec(&u.slots, 3).add(8)).load(Ordering::Relaxed),
                    (u.tier1.as_ref().unwrap().threshold / LOOP_CHUNK_DIV).max(1));
                assert!(!settle_final(&u, 3), "an O3 baseline must continue to count");
                assert!(settle_final(&u, 6));
            }
            assert_eq!(slot_word(&u, 6), rows[6].1);
            assert!(u.promote_pool_o3(6, stale, &better, &[], &[], 0, &[], &[], &digest, 1, false).is_err());
            u.install_pool_o3(3, &better, &[], &[], &[], &digest, 1, false).unwrap();
            assert_eq!(run(&u, 3), 9);
            assert_eq!(obs.snapshot().counters.tier_promotions, 1);
            {
                let _kind = code_as(CodeKind::new(tier::O2, origin::FRESH));
                let at = u.install(5, &better, &[], vec![], 0).unwrap();
                assert!(u.rearm_counter(5, at));
                assert_eq!(run(&u, 5), 9);
                assert_eq!(u.pool_verdict(5).unwrap().rank, TierRank::O2);
            }
            assert_eq!(obs.snapshot().counters.tier_promotions, 2);
            {
                let _kind = code_as(CodeKind::new(tier::COUNTED, origin::FRESH));
                u.install(4, &code, &[], vec![], 0).unwrap();
                assert!(u.pool_verdict(4).is_none());
                assert_eq!(u.pool_incumbent(4).unwrap().rank, TierRank::O1);
            }
            for _ in 0..3 {
                let stale = TierTake::capture(&u, 4).unwrap();
                let gen = u.begin_patch();
                let at = u.install(4, &better, &[], vec![], gen).unwrap();
                u.arm_after_patch(4, at);
                assert!(u.promote_pool_o3(4, stale, &code, &[], &[], 0, &[], &[], &digest, 1, false).is_err());
                assert_eq!(run(&u, 4), 9);
                assert_eq!(u.rollback_gen(gen), vec![4]);
                assert!(crate::stale::lookup(at).is_some());
                assert_eq!(u.fns[4].code, rows[4].1);
                assert_eq!(u.pool_verdict(4).unwrap().rank, TierRank::O1);
                assert_ne!(slot_word(&u, 4), rows[4].1);
                assert_eq!(run(&u, 4), 7);
            }
        });
        crate::zone_alloc::compiler_hand_back_idle();
        crate::memstat::trim();
        let memory = MemoryObs::sample();
        obs.record_memory(memory);
        let snapshot = obs.snapshot();
        eprint!("{}", snapshot.format("pool-after-rollback"));
        assert!(memory.mem_valid && memory.exec_rss.is_some_and(|n| n > 0));
        assert!(memory.compiler_arena_rss.is_some_and(|n| n < 200 << 20));
        assert_eq!((snapshot.counters.legacy_mappings, snapshot.counters.legacy_writes), (0, 0));
        assert_eq!(snapshot.counters.tier_promotions, 2);
        TIER_UNIT.store(std::ptr::null_mut(), Ordering::Release);
    }
}
