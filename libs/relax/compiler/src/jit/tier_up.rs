//! Tier-up: counted (PGO) builds, the O3 takes and `compile_tier1`.

use super::*;

impl Unit {
    /// A patch/recycle replaced a twin's code: count against its new address, even
    /// if the old version was already queued or optimised (unit lock held).
    pub(crate) fn rearm_sandbox_counter(&mut self, id: u32, code: u64) {
        debug_assert!(matches!(self.fns[id as usize].key, FnKey::Sandbox(_)));
        if self.tier1.is_some() {
            unsafe { (*tier_rec(&self.slots, id).add(3)).store(0, Ordering::Release); }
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
        if self.tier1.is_some() {
            let rec = tier_rec(&self.slots, id);
            match unsafe { (*rec.add(3)).load(Ordering::Acquire) } {
                T_COUNTING => {
                    self.rearm_counter(id, code);
                    return;
                }
                T_QUEUED => {
                    COUNTING.lock().unwrap_or_else(|e| e.into_inner()).retain(|e| e.id != id);
                    self.fns[id as usize].o3.store(false, Ordering::Relaxed);
                    bail_done(self as *mut Unit, id);
                    unsafe { (*rec.add(3)).store(0, Ordering::Release) };
                }
                _ => {}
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
        let f = &self.fns[id as usize];
        let rec = tier_rec(&self.slots, id);
        if !f.compiled || f.o3.load(Ordering::Relaxed) || unsafe { (*rec.add(3)).load(Ordering::Acquire) } != T_QUEUED {
            return;
        }
        let code = f.code;
        unsafe {
            let (now, wall) = tier_clocks();
            let (cost, _) = tier_cost_now(rec, threshold, now);
            count_again(rec, threshold, cost, now, wall, true);
        }
        self.rearm_counter(id, code);
        if tier1_trace() {
            eprintln!("O3q @{:.3} #{} counts again: a patch landed while its take ran", wall_ns() as f64 / 1e9, id);
        }
    }

    /// After a O1 compile: count calls through the slot (unit lock held).
    pub(super) fn arm_counter(&mut self, id: u32, code: u64) {
        let counted = counted_key(self, &self.fns[id as usize].key);
        self.arm_counter_as(id, code, counted);
    }

    /// arm_counter for slots `ids` (id, code) installed together (the startup image's): their
    /// count stubs made as one block of code.
    pub(super) fn arm_counters(&mut self, ids: &[(u32, u64)]) {
        if !self.frequency_profiles.is_empty() {
            for &(id, _) in ids {
                self.frequency_profiles.remove(&id);
            }
        }
        let Some(threshold) = self.tier1.as_ref().map(|t| t.threshold) else { return };
        if ids.is_empty() {
            return;
        }
        crate::inspect::tierlog::init();
        let (now, wall) = tier_clocks();
        // no-codegen: each count stub is an interpreter entry of its own (interp::count_entry)
        if self.prog.session.options.no_codegen {
            for &(id, code) in ids {
                self.arm_counter_as(id, code, true);
            }
            return;
        }
        // the block's place first: each stub jumps to its O1 code pc-relatively
        let cs = x64::COUNT_STUB_SIZE;
        let at = self.code_bump(WIN_COUNTERS, (ids.len() * cs) as u64, 16);
        let mut buf = Vec::with_capacity(ids.len() * cs);
        let mut stubs = Vec::with_capacity(ids.len());
        unsafe {
            for &(id, code) in ids {
                if matches!(self.fns[id as usize].key, FnKey::Ctfe(_)) { continue; }
                let rec = tier_rec(&self.slots, id);
                if (*rec.add(3)).load(Ordering::Relaxed) != 0 {
                    continue;
                }
                tier_count_fresh(rec, threshold, now, wall);
                let bytes = self.fns[id as usize].code_len as u64;
                (*rec.add(5)).store(bytes, Ordering::Relaxed);
                (*rec.add(1)).store(code, Ordering::Relaxed);
                let off = buf.len() as u64;
                stubs.push((id, off));
                buf.extend_from_slice(&x64::count_stub(at + off, rec as u64, id, code, self.hot_entry, call_weight(bytes)));
                buf.resize(off as usize + cs, 0xcc);
            }
            if stubs.is_empty() {
                return;
            }
            os::mem::write_code(at, &buf);
            if perf_map_on() {
                for &(id, off) in &stubs {
                    perf_map(at + off, cs, &format!("count {}", perf_name(self, id)));
                }
            }
            for (id, off) in stubs {
                let rec = tier_rec(&self.slots, id);
                (*rec.add(2)).store(at + off, Ordering::Relaxed);
                (*rec.add(3)).store(T_COUNTING, Ordering::Release);
                let slot = SlotWord::of(&self.slots, id);
                slot.store(at + off, Ordering::SeqCst);
                crate::inspect::tierlog::note_arm(id, crate::inspect::tierlog::ARM_IMAGE, (*rec.add(1)).load(Ordering::Relaxed));
            }
        }
        let me = self as *mut Unit;
        if let Err(other) = TIER_UNIT.compare_exchange(std::ptr::null_mut(), me, Ordering::AcqRel, Ordering::Acquire) {
            if other != me {
                panic!("relax: a second unit with O3 in this process (tier-up state is per process): give every other unit `tier1 = None`");
            }
        }
        PGO_DECIDES.store(pgo_on(&unsafe { unit_session(me) }.options), Ordering::Relaxed);
    }

    /// A counting slot whose code `code` replaced the code its count stub jumps to: a new count
    /// stub to `code` (weighed by its size) goes into the slot, its cost so far as it is.
    pub(super) fn rearm_counter(&mut self, id: u32, code: u64) {
        if matches!(self.fns[id as usize].key, FnKey::Ctfe(_)) { return; }
        let rec = tier_rec(&self.slots, id);
        unsafe {
            // (a forwarder's calls are not counted: it takes no code of its own)
            if (*rec.add(3)).load(Ordering::Acquire) != T_COUNTING || self.forward_of(id).is_some() {
                return;
            }
            let bytes = self.fns[id as usize].code_len as u64;
            let at = if self.prog.session.options.no_codegen {
                match relax_codegen::interp::count_entry(rec as u64, id, code, call_weight(bytes)) {
                    Ok(at) => at,
                    Err(e) => {
                        eprintln!("{e}");
                        return;
                    }
                }
            } else {
                let at = self.code_bump(WIN_COUNTERS, x64::COUNT_STUB_SIZE as u64, 16);
                os::mem::write_code(at, &x64::count_stub(at, rec as u64, id, code, self.hot_entry, call_weight(bytes)));
                at
            };
            (*rec.add(1)).store(code, Ordering::Relaxed);
            (*rec.add(5)).store(((*rec.add(5)).load(Ordering::Relaxed) & (LOOP_CHARGED | UI_PATH | LOOP_HOT_AT | PICK_RECOUNTED | RETIER_WAIT)) | bytes, Ordering::Relaxed);
            (*rec.add(2)).store(at, Ordering::Release);
            SlotWord::of(&self.slots, id).store(at, Ordering::SeqCst);
        }
        crate::inspect::tierlog::note_arm(id, crate::inspect::tierlog::ARM_REARM, code);
    }

    /// arm_counter for a slot whose kind the caller knows (`counted`: an instance that is not
    /// a foreign fn, a closure or a sandbox twin).
    pub(super) fn arm_counter_as(&mut self, id: u32, code: u64, counted: bool) {
        if matches!(self.fns[id as usize].key, FnKey::Ctfe(_)) { return; }
        self.frequency_profiles.remove(&id);
        let threshold = match &self.tier1 {
            Some(t) => t.threshold,
            None => return,
        };
        // (a forwarder's calls are not counted: it takes no code of its own)
        if !counted || self.forward_of(id).is_some() {
            return;
        }
        let rec = tier_rec(&self.slots, id);
        unsafe {
            if (*rec.add(3)).load(Ordering::Relaxed) != 0 {
                return;
            }
            let (now, wall) = tier_clocks();
            tier_count_fresh(rec, threshold, now, wall);
            let bytes = self.fns[id as usize].code_len as u64;
            (*rec.add(5)).store(bytes, Ordering::Relaxed);
            (*rec.add(1)).store(code, Ordering::Relaxed);
            // Once the threshold-one stub has fired, another caller must also enter
            // rt_hot and wait for the build, rather than underflowing into O1.
            let at = if self.prog.session.options.no_codegen {
                // no-codegen: an interpreter entry of its own counts (interp::count_entry)
                match relax_codegen::interp::count_entry(rec as u64, id, code, call_weight(bytes)) {
                    Ok(at) => at,
                    Err(e) => {
                        eprintln!("{e}");
                        (*rec.add(3)).store(0, Ordering::Relaxed);
                        return;
                    }
                }
            } else {
                let at = self.code_bump(WIN_COUNTERS, x64::COUNT_STUB_SIZE as u64, 16);
                os::mem::write_code(at, &x64::count_stub(at, rec as u64, id, code, self.hot_entry, call_weight(bytes)));
                at
            };
            if perf_map_on() {
                perf_map(at, x64::COUNT_STUB_SIZE, &format!("count {}", perf_name(self, id)));
            }
            (*rec.add(2)).store(at, Ordering::Relaxed);
            (*rec.add(3)).store(T_COUNTING, Ordering::Release);
            let slot = SlotWord::of(&self.slots, id);
            slot.store(at, Ordering::SeqCst);
        }
        crate::inspect::tierlog::init();
        crate::inspect::tierlog::note_arm(id, crate::inspect::tierlog::ARM_NEW, code);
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
        if f.compiled || f.ran_before.load(Ordering::Relaxed) {
            return true;
        }
        let r = self.has_run_entry(id);
        if r {
            self.fns[id as usize].ran_before.store(true, Ordering::Relaxed);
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
        if matches!(self.fns[id as usize].key, FnKey::Ctfe(_)) { return false; }
        if self.forward_of(id).is_some() {
            return false;
        }
        let rec = tier_rec(&self.slots, id);
        if (*rec.add(3)).load(Ordering::Acquire) != T_QUEUED {
            return false;
        }
        let s = SlotWord::of(&self.slots, id);
        let code = s.load(Ordering::SeqCst);
        let bytes = self.fns[id as usize].code_len as u64;
        let at = if self.prog.session.options.no_codegen {
            match relax_codegen::interp::count_entry(rec as u64, id, code, call_weight(bytes)) {
                Ok(at) => at,
                Err(_) => return false,
            }
        } else {
            let at = self.code_bump(WIN_COUNTERS, x64::COUNT_STUB_SIZE as u64, 16);
            os::mem::write_code(at, &x64::count_stub(at, rec as u64, id, code, self.hot_entry, call_weight(bytes)));
            at
        };
        (*rec.add(1)).store(code, Ordering::Relaxed);
        (*rec.add(5)).store(((*rec.add(5)).load(Ordering::Relaxed) & (UI_PATH | STORED_PARKED)) | RETIER_WAIT | bytes, Ordering::Relaxed);
        (*rec.add(2)).store(at, Ordering::Release);
        count_again(rec, threshold, cost, now, wall, true);
        if s.compare_exchange(code, at, Ordering::SeqCst, Ordering::SeqCst).is_err() {
            (*rec.add(5)).fetch_and(!(RETIER_WAIT | PICK_RECOUNTED), Ordering::Relaxed);
            (*rec.add(3)).store(T_QUEUED, Ordering::Release);
            return false;
        }
        crate::inspect::tierlog::note_arm(id, crate::inspect::tierlog::ARM_LEFT, code);
        true
    }

    #[track_caller]
    pub(super) fn retier_as(&mut self, id: u32, fix: bool) {
        if matches!(self.fns[id as usize].key, FnKey::Ctfe(_)) { return; }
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
// Baseline and O1 code count only calls (count stubs) and loop iterations (loop counters). A slot that turns hot (its count stub's call rate or the
// loop counter) gets ONE counted build first: its O1 code from the O3 input RIR plus a counter per
// block (profile::instrument), built and installed by the O3 worker. Once that code has run long
// enough (pgo_poll) the slot is queued for O3, whose input blocks take the counts 1:1; the passes
// carry them (Block::count) to the profile-driven block layout and the register allocator's
// block weights. Counts live in this process only (no profile files).

/// The counted tier runs unless block frequencies are off.
/// A W32 web program (codegen web32.rs) addresses only its window: its block counters live there
/// (web32::alloc_counters), so a wasm export's O3 bodies are built from the trace's counts.
pub(super) fn pgo_on(options: &crate::options::Options) -> bool {
    !options.no_block_freq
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

pub(super) const PGO_IDLE_MS: u64 = 2000;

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
    /// (work, wall_ns) at the start of the current work window
    pub(super) mark: (u64, u64),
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

/// The slots parked in their counted code (`why-tier parked`): (slot, its work per second at its
/// last look, over its window so far, ns since that window began).
pub(crate) fn tier_parked(now: u64) -> Vec<(u32, u64, u64, u64)> {
    let g = COUNTING.lock().unwrap_or_else(|e| e.into_inner());
    g.iter()
        .filter(|e| e.parked)
        .map(|e| {
            let work: u64 = e.counters.iter().zip(e.weights).map(|(c, w)| c.load(Ordering::Relaxed).saturating_mul(*w as u64)).fold(0, u64::saturating_add);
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
            let work_rate = || {
                let work: u64 = ctr.iter().zip(e.weights).map(|(c, w)| c.load(Ordering::Relaxed).saturating_mul(*w as u64)).fold(0, u64::saturating_add);
                (work as u128 * 1_000_000_000 / el.max(1) as u128).min(u64::MAX as u128) as u64
            };
            if e.lukewarm {
                // (a parked slot is looked at once per PGO_WORK_NS window, one a hot loop ran under
                // at once: its own work decides, not the loop's)
                let win = now.saturating_sub(e.mark.1);
                if win < if e.parked && !e.credited { PGO_WORK_NS } else { PGO_MS * 1_000_000 } {
                    return true;
                }
                e.credited = false;
                let work: u64 = ctr.iter().zip(e.weights).map(|(c, w)| c.load(Ordering::Relaxed).saturating_mul(*w as u64)).fold(0, u64::saturating_add);
                let per_s = ((work - e.mark.0.min(work)) as u128 * 1_000_000_000 / win as u128) as u64;
                e.last = per_s;
                if per_s >= PGO_MIN_WORK {
                    crate::inspect::tierlog::note(e.id, crate::inspect::tierlog::ev::WINDOW_END, crate::inspect::tierlog::WIN_WORK, rate, 0);
                    settle_counts(e.counters);
                    ready.push((e.id, per_s, e.counters, e.weights));
                    return false;
                }
                if win >= PGO_WORK_NS {
                    e.mark = (work, now);
                    if !e.parked {
                        e.parked = true;
                        settle_counts(e.counters);
                        parked_now.push(e.id);
                        crate::inspect::tierlog::note(e.id, crate::inspect::tierlog::ev::PARKED, 0, per_s, 0);
                    }
                }
                return true;
            }
            let mut sum = 0u64;
            for c in ctr {
                sum = sum.saturating_add(c.load(Ordering::Relaxed));
                if sum >= PGO_BLOCKS { break; }
            }
            let done = !pgo_hold() && (entries >= PGO_ENTRIES || sum >= PGO_BLOCKS || (sum > 0 && el >= PGO_MS * 1_000_000) || el >= PGO_IDLE_MS * 1_000_000);
            // the window's counts are the evidence: code that did less than PGO_MIN_WORK of its
            // own work per second over it (a startup burst that is over, a slot that went idle)
            // is not built at O3; it stays in its counted code, parked as a lukewarm slot (looked
            // at again every PGO_WORK_NS: real work later still gets its O3 build)
            let per_s = if done { work_rate() } else { u64::MAX };
            if per_s < PGO_MIN_WORK {
                let work: u64 = ctr.iter().zip(e.weights).map(|(c, w)| c.load(Ordering::Relaxed).saturating_mul(*w as u64)).fold(0, u64::saturating_add);
                e.lukewarm = true;
                e.mark = (work, now);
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
                ready.push((e.id, work_rate(), e.counters, e.weights));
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
        let total = counters.iter().zip(weights).map(|(c, w)| c.load(Ordering::Relaxed).saturating_mul(*w as u64)).fold(0, u64::saturating_add);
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
        crate::zone_alloc::kept_with(|| PROFILED_HEAT.lock().unwrap_or_else(|e| e.into_inner()).push(ProfiledHeat { id, counters, weights, work, queued: (total, now) }));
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
    /// its counts' work and wall_ns when its window queued it: its pick reads what it did since
    /// (profiled_pick_cold)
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
    let work = e.counters.iter().zip(e.weights).map(|(c, w)| c.load(Ordering::Relaxed).saturating_mul(*w as u64)).fold(0, u64::saturating_add);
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
    let work = e.counters.iter().zip(e.weights).map(|(c, w)| c.load(Ordering::Relaxed).saturating_mul(*w as u64)).fold(0, u64::saturating_add);
    let now = wall_ns();
    crate::zone_alloc::kept_with(|| {
        COUNTING.lock().unwrap_or_else(|e| e.into_inner()).push(Counting { id, counters: e.counters, weights: e.weights, at: now, lukewarm: true, mark: (work, now), parked: true, credited: false, last: 0 });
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

/// Slot `id` turned hot: builds and installs its counted code (O3 worker). False: no counted build
/// for it (not a plain instance, closure or SPEC-V twin, no RIR, already counted, PGO off, or it failed) -- its
/// O3 build goes ahead now.
pub(crate) unsafe fn counted_build(up: *mut Unit, id: u32, lukewarm: bool) -> bool {
    let _site = FrontSite::enter(5);
    let session = crate::jit::unit_session(up);
    let options = &session.options;
    if !pgo_on(options) {
        return false;
    }
    let t0 = cpu_ns();
    // a SPEC-V twin too: it runs in its base's place, whose O3 build takes its counts. Its code is
    // unverified for good: baseline RIR calling other twins, which no verified rebuild replaces
    // (its O3 build starts from it too). RELAX_OPT=-twinpgo: not
    let (ctfe, twin) = owner::publish(|| {
        let key = &(&*up).fns[id as usize].key;
        (matches!(key, FnKey::Ctfe(_)), !twin_pgo_off(options) && matches!(key, FnKey::Plain(_)))
    });
    if ctfe { return false; }
    let to_upgrade = |r: &relax_backend::rir::Func| !twin && upgradable(r);
    // code linked from the disk cache has no RIR: its front end runs here first, off the unit,
    // as compile_tier1 does it (so warm launches count too)
    let needs_rir = |up: *mut Unit| {
        let f = &(&*up).fns[id as usize];
        f.compiled && f.rir.is_none() && f.build_err.is_none() && !f.building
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
        let mode = owner::publish(|| if needs_rir(up) { Some(RirMode::Tier0) } else { (&*up).fns[id as usize].rir.as_ref().is_some_and(|r| to_upgrade(r)).then_some(RirMode::Normal) });
        if let Some(m) = mode {
            build_off_owner(up, &[(id, m)]);
            if m == RirMode::Tier0 && owner::publish(|| (&*up).fns[id as usize].rir.as_ref().is_some_and(|r| to_upgrade(r))) {
                build_off_owner(up, &[(id, RirMode::Normal)]);
            }
        }
        // (GAPX6) a warm-image slot whose RIR the off-owner build gave up on (each round needed
        // new fronts): built on the owner as the O3 snapshot's fallback builds its root (ensure_rir),
        // its fronts made here between rounds. Without it the race's hottest slots (reconcile,
        // View::handle_event, set_uniform, ...) went to O3 with static frequencies every warm
        // launch: no PGO layout, inlining or register weights for the code that runs the most.
        // The O3 build that follows finds the RIR built (no second build).
        let missing = |up: *mut Unit| needs_rir(up) || (&*up).fns[id as usize].rir.as_ref().is_some_and(|r| to_upgrade(r));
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
                        let _ = build_rir_or_skip(up, id, RirMode::Tier0);
                    }
                    if !needs_rir(up) && (&*up).fns[id as usize].rir.as_ref().is_some_and(|r| to_upgrade(r)) {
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
        if !(twin || matches!(f.key, FnKey::Inst(..) | FnKey::Closure(..))) || !f.compiled || f.o3.load(Ordering::Relaxed) || f.build_err.is_some()
            || f.building || f.inflight || !twin && f.unverified.load(Ordering::Relaxed) || u.profile_of(id).is_some() || crate::inspect::instrument::active(id) {
            if tier1_trace() {
                eprintln!("O3c-refused #{} {}: key {} compiled {} o3 {} err {} building {} inflight {} unverified {} profiled {}", id, f.name, matches!(f.key, FnKey::Inst(..) | FnKey::Closure(..)), f.compiled, f.o3.load(Ordering::Relaxed), f.build_err.is_some(), f.building, f.inflight, f.unverified.load(Ordering::Relaxed), u.profile_of(id).is_some());
            }
            return None;
        }
        // the RIR O3 will start from (normal RIR, as compile_tier1's snapshot upgrades baseline RIR)
        // was built above, off the owner; where that could not be done (a front only the owner
        // could run) the slot is not counted (rule I-PURE: no background O1 build on the owner)
        // and its O3 build goes ahead
        if needs_rir(up) || f.rir.as_ref().is_some_and(|r| to_upgrade(r)) {
            PGO_STATS[3].fetch_add(1, Ordering::Relaxed);
            if tier1_trace() {
                eprintln!("O3c-refused #{} {}: no normal RIR (needs front {}, upgradable {})", id, f.name, needs_rir(up), f.rir.as_ref().is_some_and(|r| to_upgrade(r)));
            }
            return None;
        }
        let u = &*up;
        let f = &u.fns[id as usize];
        // (a naked fn is its assembly alone: a counter would clobber its argument registers)
        if tier1_trace() && f.rir.as_ref().filter(|r| (twin || !r.plain_calls) && !r.naked && !r.blocks.is_empty()).is_none() {
            eprintln!("O3c-refused #{} {}: rir {} plain_calls {}", id, f.name, f.rir.is_some(), f.rir.as_ref().is_some_and(|r| r.plain_calls));
        }
        let rir = f.rir.as_ref().filter(|r| (twin || !r.plain_calls) && !r.naked && !r.blocks.is_empty())?.clone();
        let e = &u.env;
        let env = x64::Env { slots: e.slots, tls_key: e.tls_key, tls_slow: e.tls_slow, resume: e.resume, opt_regs: true, syms: e.syms, sym_class: e.sym_class, near: e.near };
        Some((rir, env, u.opt.fold, u.opt.layout, PATCH_EPOCH.load(Ordering::SeqCst), f.version))
    }).flatten();
    drop(front);
    let Some((rir, env, fold, layout, epoch, version)) = begin else {
        return false;
    };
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
        || owner::publish(|| matches!((&*up).fns[id as usize].key, FnKey::Sandbox(_))) {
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
        let cg = tier0_codegen_rir(options, &func, fold, layout);
        relax_codegen::native::compile(options, &cg, &env).map(|c| {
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
        if rt.cut || PATCH_EPOCH.load(Ordering::SeqCst) != epoch || f.version != version || f.o3.load(Ordering::Relaxed)
            || !f.rir.as_ref().is_some_and(|r| std::sync::Arc::ptr_eq(r, &rir)) || crate::inspect::instrument::active(id) {
            return false;
        }
        let nb = if relax_codegen::interp::blob::is_blob(&c.code) { c.code.len() } else { relax_backend::rir::split_unwind_info(&c.code).code_len };
        if !u.link_check(&c.code[..nb], &c.relocs) {
            return false;
        }
        let len = c.code.len();
        let _as = code_as(CodeKind::new(tier::COUNTED, origin::FRESH));
        match u.install(id, &c.code, &c.relocs, c.pc_map, 0) {
            Ok(a) => {
                if perf_map_on() {
                    perf_map(a, len, &format!("{} [counted]", u.fns[id as usize].name));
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
                crate::zone_alloc::kept_with(|| {
                    u.frequency_profiles.insert(id, profile);
                    let weights: &'static [u32] = Box::leak(rir.blocks.iter().map(|b| b.insts.len() as u32 + 1).collect::<Vec<_>>().into_boxed_slice());
                    let at = wall_ns();
                    COUNTING.lock().unwrap_or_else(|e| e.into_inner()).push(Counting { id, counters, weights, at, lukewarm, mark: (0, at), parked: false, credited: false, last: 0 });
                });
                // the counted window starts: an idle first worker goes back to its PGO polls
                w0_wake();
                true
            }
            Err(_) => false,
        }
    });
    if !installed {
        PGO_STATS[2].fetch_add(1, Ordering::Relaxed);
        return false;
    }
    PGO_STATS[0].fetch_add(1, Ordering::Relaxed);
    PGO_STATS[1].fetch_add(cpu_ns() - t0, Ordering::Relaxed);
    // `jit spent` keeps the job that made it apart from the O3 builds
    queue::job_counted();
    if tier1_trace() {
        eprintln!("O3c @{:.3} #{} counted build installed ({} blocks, {:.2} ms cpu)", wall_ns() as f64 / 1e9, id, n, (cpu_ns() - t0) as f64 / 1e6);
    }
    true
}

rt_fn! {
/// The count stub's hot path (no unit lock): queue a slot over the threshold (its stub leaves the
/// slot until its O3 pick), fold a queued one's record; continue in the code it counts.
pub(super) fn rt_hot(slot: u64) -> u64 {
    let _z = crate::zone_alloc::compiler();
    let _keep = os::proc::KeepLastError::new();
    let up = TIER_UNIT.load(Ordering::Acquire);
    unsafe {
        let u = &*up;
        // a forked child on its way to exec queues no tier-up (forkexec.rs): its code runs on
        #[cfg(unix)]
        if crate::forkexec::exec_child() {
            return (*tier_rec(&u.slots, slot as u32).add(1)).load(Ordering::Relaxed);
        }
        u.exec_event(slot as u32, "call");
        let rec = tier_rec(&u.slots, slot as u32);
        let code = (*rec.add(1)).load(Ordering::Relaxed);
        let s = SlotWord::of(&u.slots, slot as u32);
        // from here on atomics only (rule I-CALL)
        let _no_wait = owner::NoWait::enter();
        let (now, wall) = tier_clocks();
        let Some(threshold) = u.tier1.as_ref().map(|t| t.threshold) else { return code };
        let mut rate = 0;
        if (*rec.add(3)).load(Ordering::Relaxed) == T_COUNTING {
            // a call came: its loop no longer runs in one invocation alone (rt_loop_hot)
            if (*rec.add(5)).load(Ordering::Relaxed) & LOOP_HOT_AT != 0 {
                (*rec.add(5)).fetch_and(!LOOP_HOT_AT, Ordering::Relaxed);
            }
            match tier_check(rec, threshold, now, wall) {
                Some(r) => rate = r,
                None => {
                    // under the threshold: the stub stays, counting on. Baseline code that keeps
                    // running (base_o2_div: a 64th of the threshold's cost, decayed) gets its O2
                    // build: the cache's entry then links optimised code for it. (GAPX6: at a
                    // quarter, the settled race ran 8% of its UI cycles in baseline code -- per-frame
                    // UI fns each under the bar -- and 5% more in the count stubs of the tiny
                    // callees baseline code calls without inlining; both front-end heavy.)
                    let cost = (*rec.add(9)).load(Ordering::Relaxed);
                    if cost >= threshold / BASE_O2_DIV {
                        note_slow_base(u, slot as u32);
                    }
                    crate::inspect::tierlog::note(slot as u32, crate::inspect::tierlog::ev::CHECK, 0, cost, code);
                    return code;
                }
            }
        } else if (*rec.add(3)).load(Ordering::Relaxed) == T_QUEUED {
            // queued as this call ran in its count stub (the stub leaves the slot at the
            // queueing): the check folds the record and refills the budget; nothing is queued
            queued_check(rec, threshold, now, wall);
            note_ui_path(rec);
            return code;
        }
        // a hot loop's cost made it hot: queued for its loops (never lukewarm)
        let why = if (*rec.add(5)).load(Ordering::Relaxed) & LOOP_CHARGED != 0 { Q_LOOP } else { Q_CALLS };
        queue_counting(u, slot as u32, rec, why, rate);
        let w = s.load(Ordering::SeqCst);
        if w == (*rec.add(2)).load(Ordering::Relaxed) { (*rec.add(1)).load(Ordering::Relaxed) } else { w }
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
    let code = (*rec.add(1)).load(Ordering::Relaxed);
    let stub = (*rec.add(2)).load(Ordering::Relaxed);
    let _ = SlotWord::of(&u.slots, id).compare_exchange(stub, code, Ordering::SeqCst, Ordering::SeqCst);
    if (*rec.add(3)).compare_exchange(T_COUNTING, T_QUEUED, Ordering::SeqCst, Ordering::SeqCst).is_err() {
        return false;
    }
    let why = queued_as(rec, why);
    if let Some(t) = &u.tier1 {
        let (now, wall) = tier_clocks();
        record_queued_cost(rec, t.threshold, now, wall);
    }
    TIER_QUEUED.fetch_add(1, Ordering::Relaxed);
    note_ui_path(rec);
    crate::inspect::tierlog::note(id, crate::inspect::tierlog::ev::QUEUE, why, rate, code);
    tier_inbox_push(rec, id, why, rate);
    queue::start();
    true
}

pub(super) fn run_o3(entry: (u32, u8, u64, u64)) {
        // code that no longer runs at the threshold's rate leaves here, unbuilt
        if o3_pick_cold(entry) { return; }
        let (id, why, queued_at, rate) = entry;
        crate::inspect::tierlog::note(id, crate::inspect::tierlog::ev::POP, why, wall_ns().saturating_sub(queued_at), 0);
        crate::inspect::tierlog::drain();
        if tier1_trace() {
            crate::zone_alloc::kept_with(|| TRACE_WHY.lock().unwrap().insert(id, (why, queued_at)));
            eprintln!("O3p @{:.6} #{} worker={} phase=popped ready={} startup={} last_compile={:.6} demand={} last_demand={:.6}", wall_ns() as f64 / 1e9, id, 0, tier1_workers_ready(), STARTUP_COMPILES.load(Ordering::SeqCst), COMPILE_LAST.load(Ordering::SeqCst) as f64 / 1e9, DEMAND_COMPILES.load(Ordering::SeqCst), DEMAND_LAST.load(Ordering::SeqCst) as f64 / 1e9);
        }
        let up = TIER_UNIT.load(Ordering::Acquire);
        // (a lean code window takes no O3 code: Unit::code_lean)
        if up.is_null() || TIER_STOP.load(Ordering::SeqCst) || unsafe { (*up).lean_now() } {
            return;
        }
        let _job = compile_job();
        if queued_hot(why) {
            owner::publish(|| unsafe {
                mark_hot(up, id);
                // taken for its build: its queued verdict
                record_queued(up, id, rate);
            });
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
            let in_loop = why == Q_LOOP && unsafe { (*tier_rec(&(&*up).slots, id).add(5)).load(Ordering::Acquire) & LOOP_HOT_AT != 0 };
            if in_loop && tier1_trace() {
                eprintln!("O3c #{} queued from inside its loop: no counted build", id);
            }
            // PGO: its counted build first; the O3 build follows once that code has run
            if !in_loop && unsafe { counted_build(up, id, lukewarm) } {
                o2_cancel(up, id);
                crate::inspect::tierlog::note(id, crate::inspect::tierlog::ev::COUNTED, lukewarm as u8, 0, 0);
                return;
            }
        }
        // a counted slot patched (or rebuilt) since: its profile is gone, so is this build
        if why == Q_PROFILED && !owner::publish(|| unsafe { (&*up).frequency_profiles.contains_key(&id) }) {
            crate::inspect::tierlog::note(id, crate::inspect::tierlog::ev::O3_REFUSED, crate::inspect::tierlog::REFUSE_PROFILE_GONE, 0, 0);
            return;
        }
        o2_cancel(up, id);
        let _active = tier1_stats_on().then(|| Tier1Active::new(queued_at));
        // a panic escaping the build (snapshot, install: outside its own catch_unwind) ended
        // this thread holding the unit lock: every lazy compile then waited for a thread that
        // was gone (`makepad check makepad-example-uizoo` hung ~1 run in 20-50; the panic was
        // silent: build_rir's hook)
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe { compile_tier1(up, id) }));
        if tier1_trace() {
            let name = owner::publish(|| unsafe { (&*up).fns[id as usize].name.to_string() });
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
        oldest.map_or("-".to_string(), |(i, a)| format!("{} queued {:.1}s ago", u.fns[i as usize].name, a))
    );
    for (i, (b, ns, inst)) in top.iter().take(8) {
        eprintln!("  {:>4} builds {:>4} installed {:>7.1} ms  retiers {}  {}", b, inst, *ns as f64 / 1e6, u.retiers.get(*i).copied().unwrap_or(0), u.fns[**i as usize].name);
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
    let _site = FrontSite::enter(7);
    // (an O3-always first build: its take and its install see it through `first`; the real-time
    // reach's walks its install in the same publish, `walked`)
    let first = o3_first();
    // (a stand-in of a slot without code: kept for its first call, nothing else changes)
    let standin = STANDIN_BUILD.get();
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
        Proceed,
    }
    match owner::publish(|| {
        let u = &*up;
        let f = &u.fns[id as usize];
        if matches!(f.key, FnKey::Ctfe(_)) || u.forward_of(id).is_some() {
            return Gate::Skip;
        }
        if !u.o3_allowed(id) {
            return Gate::Refused;
        }
        if f.unverified.load(Ordering::Relaxed) || matches!(f.key, FnKey::Plain(_)) {
            prioritize_verdicts(up, &[id]);
        }
        Gate::Proceed
    }) {
        Gate::Skip => return false,
        Gate::Refused => {
            crate::inspect::tierlog::note(id, crate::inspect::tierlog::ev::O3_REFUSED, crate::inspect::tierlog::REFUSE_VERDICT, 0, 0);
            await_verdict(id, Await::Tier(Q_LOOP, 0));
            return false;
        }
        Gate::Proceed => {}
    }
    trace_tier1_phase(id, "start");
    // Also pin direct callers (cache verification / embedders), not only queue workers.
    TIER_ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).push(id);
    let _active = TierActive(id);
    let t0 = cpu_ns();
    let mut measure = tier1_stats_on().then(|| Tier1Measure::new(t0));
    // code installed from the disk cache has no RIR: build it here (the front end and lowering
    // run on this thread), else a cached function would stay at O1 for good. Not while a
    // program thread has a lazy compile in flight (or had one in the last TIER1_POLL): the UI
    // goes first. Speculative and other background compiles do not hold it back: they refreshed
    // an all-compiler quiet window for seconds after an app's present, every O3 worker slept here
    // with ~1.5k hot builds queued (lane SETTLE trace), hot code waiting behind guesses.
    let needs_rir = |up: *mut Unit| {
        let f = &(&*up).fns[id as usize];
        (f.compiled || standin) && f.rir.is_none() && f.build_err.is_none() && !f.building
    };
    let (needs, front) = owner::publish(|| refront_settled(up, id, needs_rir(up)));
    if needs && !owner::is_owner() {
        while !tier1_workers_ready() {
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
    let prefront = !owner::is_owner() && pipelined();
    let mut fronted: std::collections::HashSet<u32> = Default::default();
    // (slot, def, args, the base of an unverified-mode twin: its body is the base's, lowered as unverified code)
    let fronts: std::cell::RefCell<Vec<(u32, DefId, Vec<TyId>, Option<u32>)>> = Default::default();
    // O1 builds a round's walk met that this thread prepares through a take and optimises itself
    // (o3_candidates_begin / o3_candidates_finish), not on the owner: upgrades of baseline RIR to
    // normal RIR (the root's and the candidates'), and the root's own RIR. Each slot once per
    // snapshot; one tried already is built by the snapshot as before.
    let splits: std::cell::RefCell<Vec<(u32, RirMode)>> = Default::default();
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
    let taken = owner::publish_or_bail(|| {
    let _first = O3FirstIn::set(first);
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
        compile_watch(Some((&format!("tier1 locked: {}", (&*up).fns[id as usize].name), 0)));
        let _take_watch = TakeWatch;
        // a round's walk resumed where the last publish of the round stopped (WALK_ITEMS)
        let resumed = walk.borrow_mut().take();
        let (epoch, rir, version, sandboxed, mut callees, mut seen, src_toks, inline_all, mut frontier, mut level, mut idx) = if let Some(w) = resumed { w } else {
        if needs_rir(up) {
            if splittable(up, id, false) && split_tried.borrow_mut().insert((id, false)) {
                splits.borrow_mut().push((id, RirMode::Tier0));
                owner_ns.set(owner_ns.get() + cpu_ns() - s0);
                return None;
            }
            let t = wall_ns();
            let tc = cpu_ns();
            let _ = build_rir(up, id);
            o3_owner(if splittable(up, id, false) { 13 } else { 12 }, tc);
            TIER1_RIR_REBUILT[0].fetch_add(1, Ordering::Relaxed);
            TIER1_RIR_REBUILT[1].fetch_add(wall_ns() - t, Ordering::Relaxed);
        }
        if (&*up).fns[id as usize].rir.as_ref().is_some_and(|r| upgradable(r)) {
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
        let epoch = (PATCH_EPOCH.load(Ordering::SeqCst), copy_ver(&*up, id));
        let (rir, version) = {
            let u = &*up;
            let f = &u.fns[id as usize];
            match (&f.rir, f.compiled) {
                (Some(r), c) if c || standin || o3_first() => (r.clone(), f.version),
                _ => {
                    let why = if !f.compiled {
                        "not compiled"
                    } else if f.build_err.is_some() {
                        "no RIR: build failed"
                    } else {
                        "no RIR"
                    };
                    drop_why(up, why);
                    (&mut *up).stats.tier1_dropped += 1;
                    if tier1_trace() {
                        trace_build(&*up, id, if f.rir.is_none() { "dropped(no rir)" } else { "dropped(not compiled)" }, 0);
                    }
                    return None;
                }
            }
        };
        let sandboxed = matches!((&*up).fns[id as usize].key, FnKey::Sandbox(_));
        // RELAX_NOINL on the root as this tier takes it (Tier1Cfg::noinl): no user code inlined,
        // `all:` no callee at all
        let (src_toks, inline_all, noinl_all) = {
            let t = (&*up).tier1.as_ref().unwrap();
            let noinl = noinl_caller(t.noinl.as_deref(), &(&*up).fns[id as usize].name);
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
        (epoch, rir, version, sandboxed, callees, seen, src_toks, inline_all, frontier, 0usize, 0usize)
        };
    // (no TIER_ACTIVE pins for the callees: the walk and the snapshot's Arc clones are one publish,
    // and what reads TIER_ACTIVE to keep RIR (settle_drop, the O2 install) are publishes too)
    let ensure_rir = |c: u32| {
        let u = &mut *up;
        u.sync_entry_ref(c);
        if u.fns[c as usize].rir.as_ref().is_some_and(|r| upgradable(r)) {
            if splittable(up, c, true) && split_tried.borrow_mut().insert((c, true)) {
                splits.borrow_mut().push((c, RirMode::Normal));
            } else {
                owner_fallback(c, true, splittable(up, c, true));
                let _ = build_rir_or_skip(up, c, RirMode::Normal);
            }
        }
        let u = &mut *up;
        let f = &u.fns[c as usize];
        if f.rir.is_some() || f.building || f.build_err.is_some() || left_out.borrow().get(&c).is_some_and(|n| *n >= SPLIT_TRIES) {
            return;
        }
        // a closure whose enclosing fn came from the disk cache: its body is checked here (a
        // cold run had it from the parent's own compile)
        if let FnKey::Closure(cfile, _, parent) = f.key {
            if !u.has_body(parent, cfile) {
                // a front: left out of this snapshot inside a take (rule I-PURE)
                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| ensure_parent_body(up, parent, cfile, 0))) {
                    Ok(_) => {}
                    Err(p) if p.is::<crate::preempt::PublishBail>() => return,
                    Err(p) => std::panic::resume_unwind(p),
                }
            }
        }
        let u = &mut *up;
        let f = &u.fns[c as usize];
        // (an unverified-mode twin: its base's body, lowered as unverified code)
        let base_key = match &f.key { FnKey::Plain(b) => &u.fns[*b as usize].key, k => k };
        let attr = match base_key {
            FnKey::Inst(d, _) if u.prog.def(*d).kind != DefKind::ForeignFn => inline_attrs(&u.prog, *d),
            FnKey::Shim(_) | FnKey::Glue(..) if !matches!(f.key, FnKey::Plain(_)) => 0,
            FnKey::Closure(cf, _, parent) if u.has_body(*parent, *cf) => 0,
            _ => return,
        };
        // a callee that ran with code from the disk cache has no RIR: in a cold run its own
        // compile left one (inlinable whatever its size), so build it here as well (a lazy
        // startup-image slot not installed yet, or one with a stored entry, too: it ran before)
        let cached_code = (&mut *up).ran_before(c);
        let u = &mut *up;
        let source_size = src_size(u, c);
        if cached_code || source_size <= src_toks || attr & relax_codegen::opt::ATTR_ALWAYS != 0 {
            if prefront && !fronted.contains(&c) {
                let twin_of = match u.fns[c as usize].key { FnKey::Plain(b) => Some(b), _ => None };
                if let FnKey::Inst(d, args) = &u.fns[twin_of.unwrap_or(c) as usize].key {
                    if matches!(u.prog.def(*d).kind, DefKind::Fn | DefKind::AssocFn) {
                        fronts.borrow_mut().push((c, *d, args.clone(), twin_of));
                        return;
                    }
                }
            }
            // fronted already (a take's needs) but not built: its O1 build on this thread too
            if splittable(up, c, false) && split_tried.borrow_mut().insert((c, false)) {
                splits.borrow_mut().push((c, RirMode::Tier0));
                return;
            }
            owner_fallback(c, false, splittable(up, c, false));
            let t = wall_ns();
            compile_watch(Some((&format!("O3 snapshot: build_rir {}", u.fns[c as usize].name), 0)));
            if build_rir_or_skip(up, c, RirMode::Tier0).is_none() {
                if tier1_trace() { eprintln!("O3 cand #{} {} left out: its build on the owner was skipped", c, short_name(&(&*up).fns[c as usize].name)); }
                *left_out.borrow_mut().entry(c).or_insert(0) += 1;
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
                *walk.borrow_mut() = Some((epoch, rir, version, sandboxed, callees, seen, src_toks, inline_all, frontier, level, idx));
                resume.set(true);
                owner_ns.set(owner_ns.get() + cpu_ns() - s0);
                return None;
            }
            budget -= 1;
            let c = frontier[idx];
            let te = cpu_ns();
            ensure_rir(c);
            views.borrow_mut().insert(c, o3_view(&*up, c));
            TIER1_TAKE_PARTS[1].fetch_add(cpu_ns() - te, Ordering::Relaxed);
            idx += 1;
        }
        if level == LEVELS - 1 {
            break;
        }
        // the level's scan (o3_next_level): off the owner when prefronted, then the walk resumes
        if prefront {
            *walk.borrow_mut() = Some((epoch, rir, version, sandboxed, callees, seen, src_toks, inline_all, frontier, level, idx));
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
    if !fronts.borrow().is_empty() || !splits.borrow().is_empty() {
        owner_ns.set(owner_ns.get() + cpu_ns() - s0);
        return None;
    }
    let ta = cpu_ns();
    for &c in &callees { (&mut *up).sync_entry_ref(c); }
    let u = &*up;
    if tier1_trace() {
        eprintln!("O3 snapshot of {}: {} callees", u.fns[id as usize].name, callees.len());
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
    let name = u.fns[id as usize].name.to_string();
    // PGO: the counted build's block counts for the O3 input (they go onto its blocks; the
    // passes carry them to layout and register allocation)
    let counts = if options.no_block_freq { None } else { u.pgo_counts_for(id, &rir) };
    // hot (INL5's large growth room): a counted root turned hot
    let hot_root = counts.is_some();
    if tier1_trace() {
        eprintln!("O3-frequency input @{:.3} ms {} {}", crate::clock::ms_since_start(),
            match &counts { Some(c) => format!("counted entries={} blocks={}", c.first().copied().unwrap_or(0.0), c.iter().filter(|x| **x > 0.0).count()), None => "structural".to_string() }, name);
    }
    TIER1_TAKE_PARTS[3].fetch_add(cpu_ns() - ta, Ordering::Relaxed);
    owner_ns.set(owner_ns.get() + cpu_ns() - s0);
    Some((rir, version, epoch, sandboxed, assembled, callees, inline_all, ro, env, cfg, name, counts, hot_root))
    })();
    (r, owner::take_needs())
    });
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
            if let Some(w) = owner::publish(|| ((s as usize) < (&*up).fns.len() && (&*up).fns[s as usize].inflight).then(|| yielded(up, s))) {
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
    if snapped.is_some() || more.is_empty() && ups.is_empty() {
        break snapped;
    }
    // this round's candidates: their type checks and lowering here, off the unit
    let tf = cpu_ns();
    TIER1_SNAP_FRONTS[0].fetch_add(more.len() as u64, Ordering::Relaxed);
    let mut ids = Vec::with_capacity(more.len() + ups.len());
    for (c, d, args, twin_of) in more {
        fronted.insert(c);
        split_tried.borrow_mut().insert((c, false));
        ids.push((c, RirMode::Tier0));
        if let Some(base) = twin_of {
            prefront_twin(&front, c, base);
            continue;
        }
        let _preemptible = crate::preempt::Preemptible::on();
        typeck_ahead(&front, d, args, 1, false, true);
        let _want = WantConsts::on();
        match lower_ahead(&front, c, true) {
            AF_OK => unmade.remove(&c),
            why => unmade.insert(c, why),
        };
    }
    TIER1_SNAP_FRONTS[1].fetch_add(cpu_ns() - tf, Ordering::Relaxed);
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
        let to = cpu_ns();
        let mut done: Vec<Deferred> = Vec::new();
        for (c, prep) in std::mem::take(&mut preps) {
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| optimize_tree(options, c, prep, &mut done)));
            done.push(match r { Ok(r) => (c, r), Err(p) => optimize_tree_panicked(up, c, p) });
        }
        TIER1_SNAP_OFF[0].fetch_add(done.iter().filter(|d| d.1.is_ok()).count() as u64, Ordering::Relaxed);
        TIER1_SNAP_OFF[1].fetch_add(cpu_ns() - to, Ordering::Relaxed);
        owner::publish(|| o3_candidates_finish(up, epoch0, done));
    }
    // the candidates that asked for their own inline candidates: those built first (after this
    // round's finish stored what it prepared), each in its own takes; the candidate goes again in
    // the next round, as one that gave back, and a round that built some made progress
    // (a tree that ended -- a patch landed, the process ends -- builds no more this round)
    let (mut drove, mut ended) = (false, false);
    for (c, asks) in asked {
        if !ended {
            match build_children(up, &front, epoch0, &[], c, &asks, &mut tree) {
                true => drove = true,
                false => ended = true,
            }
        }
        gave.push((c, Vec::new()));
    }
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
                if !standin && o3_left_out(up, id, c, &wanted, &unmade, &BuildWants::noted()) {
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
    let Some((rir, version, (epoch, host_ver), sandboxed, assembled, callees, inline_all, ro, env, cfg, name, counts, hot_root)) = snapped else {
        if bailed && !standin {
            count_again_after_bail(up, id, bail_why);
        }
        return false;
    };
    let assembled = assembled.unwrap_or_else(|| {
        let mut a = {
            let front = front_read("O3 snapshot assembly");
            o3_assemble(up, front.unit(up), id, &rir, &callees, &views.borrow(), inline_all)
        };
        owner::publish(|| o3_assemble_owner(up, options, &mut a));
        a
    });
    let O3Assembled { mut snap, singles, snap_counts, unverified_left, root_unverified, unverified_in, .. } = assembled;
    // nocapture facts for the calls the build keeps (coalesce_slot_copies); the callees the answers
    // need RIR of are built off the owner first (a foreground build takes what exists)
    let nocapture = if relax_backend::stats::opt_off(options, "-o3nocap") { Vec::new() } else {
        let asks = o3_nocapture_asks(&rir, &snap);
        let mut round = 0;
        loop {
            let (facts, missing) = owner::publish(|| o3_nocapture_facts(up, id, &asks));
            round += 1;
            if missing.is_empty() || round == 3 || owner::is_owner() {
                let mut facts = facts;
                // RELAX_OPT=-o3flatnocap: the answers from lowered bodies alone (bisection)
                if !relax_backend::stats::opt_off(options, "-o3flatnocap") {
                    let more = o3_flat_nocapture(up, id, options, &asks, &facts);
                    facts.extend(more);
                }
                break facts;
            }
            build_off_owner(up, &missing.iter().map(|&c| (c, RirMode::Tier0)).collect::<Vec<_>>());
        }
    };
    if let Some(m) = measure.as_mut() { m.phase(1, t1); }
    trace_tier1_phase(id, "backend");
    let devirt = devirt.into_inner();
    // under `#[relax_api::devirt]` the guarded targets are inlined as `#[inline]` fns are
    if rir.hints.contains(relax_base::hints::RelaxHints::DEVIRT) {
        for x in snap.iter_mut().filter(|x| devirt.iter().any(|s| s.arms.iter().any(|a| a.0 == x.0))) {
            x.2 |= relax_codegen::opt::ATTR_HINT;
        }
    }
    // PGO: counted inline candidates carry their counts into the inliner (it scales them to the
    // call site's count)
    for (c, cc) in &snap_counts {
        if let Some(x) = snap.iter_mut().find(|x| x.0 == *c) {
            x.1 = counted_body(*c, &x.1, cc);
        }
    }
    // an unverified build records what its indirect calls reach, for its verified rebuild
    let record = (root_unverified && devirt.is_empty()).then(|| owner::publish(|| unsafe { (*up).devirt_record_unverified(id, &rir) })).flatten();
    // optimise and generate code without the lock
    let mut try_outline = outline_requested(options);
    // The snapshot stays owned by this job. Only a failed outlined attempt rebuilds it.
    let built = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| loop {
        let outline = try_outline.then(|| {
            if sandboxed { OutlineBody::SandboxTwin }
            else if export_o3_mode() || relax_codegen::web32::applies(env.syms).is_some() { OutlineBody::Web }
            else if relax_codegen::native::outline_whole(&name) { OutlineBody::WholeBody }
            else if relax_codegen::interp::selected(&name) { OutlineBody::Interpreter }
            else { OutlineBody::Native }
        });
        let _arena = crate::zone_alloc::job("O3", runtime.burst_arena);
        let mut func = (*rir).clone();
        func.copy_ver = host_ver;
        for x in &nocapture {
            if !func.nocapture.contains(x) {
                func.nocapture.push(x.clone());
            }
        }
        if let Some(c) = &counts {
            for (b, n) in func.blocks.iter_mut().zip(c) {
                b.count = *n;
            }
        }
        // makepad inspect's O3 build of an instrumented slot: its probes go in before the pipeline
        inspect_o3_edit(&mut func, &*up);
        if !devirt.is_empty() {
            let guarded = devirt_rewrite(&mut func, &devirt, &|c| snap.iter().find(|x| x.0 == c).map(|x| &*x.1));
            if tier1_trace() {
                eprintln!("O3 devirt #{} {}: {} sites recorded, guarded targets {:?}", id, name, devirt.len(), guarded);
            }
            func.verify_after("devirt_rewrite")?;
        }
        let get = |c: u32| snap.iter().find(|x| x.0 == c).map(|x| (&*x.1 as *const relax_backend::rir::Func, x.2));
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
        let optimize = || queries.optimize(id, func, &mut |func, nounwind| {
            Ok(tier1_optimize(options, func, id, &name, &snap, &get, &single, ro, &cfg, nounwind, &mut frequencies, hot_root, outline.map(|kind| (kind, &mut part))))
        });
        // makepad inspect remarks of this build: the vectorisers' loops, then the allocator's spills
        let remarks = relax_backend::remark::begin();
        let (optimized, inline_rules) = optimize()?;
        func = optimized;
        // the digest gate: what this O3 body was built from (its root's lowering, its contexts)
        let o3_digest = crate::gate::of_func(&func);
        let mut inlined = Vec::with_capacity(inline_rules.len());
        for (c, _) in inline_rules { inlined.push(c); }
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
        let c = crate::memstat::tagged(crate::memstat::Tag::Codegen, || relax_codegen::native::compile_freq(options, &func, &env, freq.as_deref()));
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
        crate::memstat::note_big("codegen O3", &func.name, mps, || cg_shape(&func));
        let c = match c {
            Err(_) if part.is_some() => {
                outline_stat("late failure", "host code generation", 0);
                try_outline = false;
                continue;
            }
            c => c?,
        };
        if c.part_calls.is_empty() { part = None; }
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
            let _ = std::fs::write(format!("{}.t1.bin", base), &c.code[..c.text_len as usize]);
            let _ = std::fs::write(format!("{}.t1.frame", base), format!("frame {} slot-area {} of {}\nslots (size/align): {}\n", c.frame_size, relax_backend::frame::slot_layout(&func, 0, true, true).1, slot_bytes(&func),
                func.slots.iter().enumerate().map(|(i, x)| format!("{}:{}/{}", i, x.size, x.align)).collect::<Vec<_>>().join(" ")));
            let _ = std::fs::write(format!("{}.t1.rir", base), func.dump());
            // offset<TAB>block<TAB>instruction (- = terminator)<TAB>source position, per emitted RIR
            // instruction (tools/run/tools/asmcmp); the RIR is the emitted function (after back-end splits)
            let mut m = String::new();
            let mut pi = 0usize;
            for &(off, b, i) in &c.rir_map {
                while pi + 1 < c.pc_map.len() && c.pc_map[pi + 1].0 <= off {
                    pi += 1;
                }
                let pos = c.pc_map.get(pi).map_or(0, |x| x.1);
                // (a debug dump: the program's files, read off the unit)
                let src = unsafe { (&*up).pos_str(relax_backend::rir::pos_file(pos), pos as u32) };
                let ins = if i == u32::MAX { "-".to_string() } else { i.to_string() };
                m.push_str(&format!("{:x}\t{}\t{}\t{}\n", off, b, ins, src));
            }
            let _ = std::fs::write(format!("{}.t1.map", base), m);
            let _ = std::fs::write(format!("{}.t1.emit.rir", base), &c.rir_emitted);
        }
        // calls left to callees that had never run; whether the code calls itself (the disk
        // cache's frame limit for recursive code)
        let mut cold_left: Vec<u32> = Vec::new();
        // calls left to callees the snapshot had no body of (the install sorts out why)
        let mut absent: Vec<u32> = Vec::new();
        let bodies = || std::iter::once(&func).chain(part.as_ref().map(|p| &p.part));
        let self_call = bodies().flat_map(|f| &f.blocks).any(|b| b.insts.iter().any(|i| matches!(i, relax_backend::rir::Inst::Call(relax_backend::rir::Callee::Fn(c), _, _) if *c == id)));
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
            let compiled = relax_codegen::native::compile(options, &cg, &base);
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
        break Ok((c.code, c.pc_map, c.relocs, (inlined, left, cold_left, absent, c.frame_size, self_call, nounwind_used, o3_digest, outlined)));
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
    if let (Ok(Ok((_, _, relocs, extra))), false) = (&built, standin || o3_first()) {
        prebuild_callees(up, relocs, &extra.3);
        rt = realtime_before_install(up, id, relocs);
    }
    // (an O3-always first build is a program thread's lazy compile: its finish is foreground)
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
        let mut built = built;
        // a stand-in: kept if verified code of a slot still without code, nothing patched since,
        // and recorded as a provisional stand-in O3 entry (`TIER_O3 | TIER_PROVISIONAL`) so warm
        // launches link it directly without recompiling while still keeping call counters armed
        // for full PGO O3 promotion on hot calls
        if standin {
            let current = {
                let u = &*up;
                let f = &u.fns[id as usize];
                !f.compiled && f.version == version && !f.unverified.load(Ordering::Relaxed)
                    && PATCH_EPOCH.load(Ordering::SeqCst) == epoch && !PATCH_OPEN.load(Ordering::SeqCst) && !u.code_lean()
            };
            return match built {
                Ok(Ok((code, map, relocs, (inlined, _, _, _, frame_size, self_call, nounwind_used, o3_digest, false))))
                    if current && !root_unverified && !unverified_in.iter().any(|c| inlined.contains(c)) =>
                {
                    let kept = ahead_o3_keep(up, id, &code, &map, &relocs, &inlined, o3_digest.clone());
                    if kept {
                        let recursive = self_call || inlined.contains(&id);
                        let frame_max = if recursive { TIER1_CACHE_FRAME_MAX } else { TIER1_CACHE_FRAME_MAX_FLAT };
                        if frame_size <= frame_max && !inspect_o3_on() {
                            let u = &mut *up;
                            if let Some(c) = u.cache.take() {
                                let p = c.defer_record_o3_standin(u, id, &code, &relocs, &map, &inlined, &nounwind_used, o3_digest);
                                u.cache = Some(c);
                                if let Some(p) = p {
                                    u.defer_cache_record(p);
                                }
                            }
                        }
                    }
                    kept
                }
                _ => false,
            };
        }
        let misses = match &mut built {
            Ok(Ok((code, _, relocs, (inlined, _, _, _, _, _, _, _, true)))) => append_part_flags(u, code, relocs, inlined),
            _ => 0,
        };
        let ok = match built {
            Ok(Ok((code, map, relocs, (inlined, left_calls, cold_left, absent, frame_size, self_call, nounwind_used, o3_digest, _)))) if !rt.cut && PATCH_EPOCH.load(Ordering::SeqCst) == epoch && !PATCH_OPEN.load(Ordering::SeqCst) && u.fns[id as usize].version == version && (!crate::inspect::instrument::active(id) || inspect_o3_on()) && !inlined_rejected(u, &unverified_in, &inlined)
                // (a lean code window keeps a slot's code: an O3-always build is a slot's first)
                && (o3_first() || !u.code_lean())
                // (the reach's: none came meanwhile -- a program thread's call built it)
                && !(reach && u.fns[id as usize].compiled)
                // (code of an invalidated group -- an unloaded module's -- is never built again)
                && crate::invalid::group_of(u, id, 0, &inlined).map_or(true, |g| !crate::invalid::is_dead(u, g)) && {
                let n = if relax_codegen::interp::blob::is_blob(&code) { code.len() } else { relax_backend::rir::split_unwind_info(&code).code_len };
                let tl = cpu_ns();
                let ok = u.link_check(&code[..n], &relocs);
                o3_owner(1, tl);
                ok
            } => {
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
                        if f.unverified.load(Ordering::Relaxed) {
                            incomplete = true;
                            if !kept_calls.contains(&c) { kept_calls.push(c); }
                            notes.push((c, if matches!(f.key, FnKey::Plain(_)) { "twin: a call (a body lowered before its verdict names it)" }
                                else if unverified_left.contains(&c) { "unverified: again at its verdict" } else { "unverified: again only with the root's verdict" }));
                            continue;
                        }
                        if f.build_err.is_some() {
                            notes.push((c, "not inlinable: build error"));
                            continue;
                        }
                        if let Err(why) = callee_attrs(&u.sandbox, &u.prog, &u.tcx, &u.fns, core, c, inline_all, true, root_unverified) {
                            notes.push((c, why));
                            continue;
                        }
                        if !f.compiled && !f.ran_before.load(Ordering::Relaxed) && f.rir.is_none() {
                            keep_user(u, c);
                            notes.push((c, "never ran: again once it is hot"));
                            continue;
                        }
                        if f.rir.is_some() || f.building {
                            let came = f.rir.is_some();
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
                            None => agg.push((w, 1, short_name(&u.fns[c as usize].name).to_string())),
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
                        if f.rir.is_some() { s.push('R'); }
                        if f.building { s.push('B'); }
                        if let Some(n) = lo.get(&c) { s.push_str(&format!("L{}", n)); }
                        if fronted.contains(&c) { s.push('F'); }
                        if f.build_err.is_some() { s.push('E'); }
                        if f.unverified.load(Ordering::Relaxed) { s.push('U'); }
                        if !f.compiled { s.push('N'); }
                        if !callees.contains(&c) { s.push('-'); }
                        s
                    };
                    eprintln!("O3 #{} {}: incomplete build; calls kept without a body: {}", id, short_name(&u.fns[id as usize].name),
                        absent.iter().map(|&c| format!("#{} {}[{}]", c, short_name(&u.fns[c as usize].name), st(c))).collect::<Vec<_>>().join(", "));
                }
                let frame_max = if recursive { TIER1_CACHE_FRAME_MAX } else { TIER1_CACHE_FRAME_MAX_FLAT };
                // SPEC-V: unverified O3 code is never the slot's entry (it is built again once verified)
                // (an unverified root's build, or one that took in unverified callees, is unverified
                // code even when the root's verdict came while it was built: built again then)
                // (a SPEC-V twin's O3 code is kept as its entry: the twin is unverified-mode code by
                // kind, as its cached baseline is; warm runs whose callers call the twin built its O3
                // again every launch)
                let twin = matches!(u.fns[id as usize].key, FnKey::Plain(_));
                let unverified_now = u.fns[id as usize].unverified.load(Ordering::Relaxed) && !twin;
                let unverified_inl: Vec<u32> = unverified_in.iter().copied().filter(|c| inlined.contains(c)).collect();
                // (a twin is unverified-mode code by kind, the unverified callees it took in too:
                // its O3 code is kept as its entry as well; a warm link registers those callees
                // again (cached_tier1), so a failed verdict of one builds it again as here.
                // Uncached, every warm launch built ~150 twins' O3 again.)
                let built_unverified = !twin && (root_unverified || !unverified_inl.is_empty());
                let unverified = unverified_now || built_unverified;
                // (inspect's builds are this session's: never cached)
                {
                    use crate::cache::warm_count as wc;
                    wc::add(if unverified { wc::O3_UNVERIFIED } else if inspect_o3_on() { wc::O3_SPEC } else if frame_size > frame_max { wc::O3_FRAME } else { wc::O3_QUEUED }, 1);
                }
                if tier1_trace() {
                    eprintln!("O3 keep #{} {}: {}", id, short_name(&u.fns[id as usize].name),
                        if unverified { "no (unverified)" } else if inspect_o3_on() { "no (inspect)" } else if frame_size > frame_max { "no (frame)" } else if incomplete { "entry (incomplete)" } else { "entry" });
                }
                if frame_size <= frame_max && !unverified && !inspect_o3_on() {
                    // its key and certificate encoding in the bounded record batches (records_due),
                    // not in this publish
                    if let Some(mut c) = u.cache.take() {
                        c.note_retier_over(u, id, crate::cache::warm_count::RETIER_O3_OVER);
                        let tr = cpu_ns();
                        let p = c.defer_record_o3(u, id, &code, &relocs, &map, &inlined, &nounwind_used, o3_digest.clone()).map(|p| p.with_kept(kept_calls));
                        u.cache = Some(c);
                        if let Some(p) = p {
                            u.defer_cache_record(p);
                            // the slots this code inlined that have no standalone code: each gets a
                            // standalone O1 entry the first time (a warm launch's lower-tier callers
                            // call them before this O3 code is installed)
                            for &c in &inlined {
                                if c != id && (c as usize) < u.fns.len() && !u.fns[c as usize].compiled {
                                    o1v_enqueue(up, c, true);
                                }
                            }
                            // ... and the slots it calls that have no standalone code: the code that
                            // ran before this one inlined them, so this session never called them,
                            // and a warm launch running this code from its first frame compiled
                            // each on the program's thread (glue and small helpers, a new set every
                            // session as more O3 code was stored)
                            enqueue_uncompiled_callees(up, id, &relocs, false);
                        }
                        O3_INSTALL_REC[0].fetch_add(1, Ordering::Relaxed);
                        O3_INSTALL_REC[1].fetch_add(cpu_ns() - tr, Ordering::Relaxed);
                    }
                }
                // SPEC-V: the unverified callees this code holds: a failed verdict of one makes it
                // built again (sweep_verdicts); the root's earlier builds' entries go
                {
                    let mut a = UNVERIFIED_IN.lock().unwrap_or_else(|e| e.into_inner());
                    a.retain(|&(k, _, r)| k != up as usize || r != id);
                    // (a twin by its base: the base's verdict decides)
                    crate::zone_alloc::kept_with(|| for &c in &unverified_inl { a.push((up as usize, match u.fns[c as usize].key { FnKey::Plain(b) => b, _ => c }, id)); });
                }
                // the slots its hot sites call through their body words (Reloc::Body, past their
                // entry marks) are reached with it, as its inlined ones are
                if !u.aux { crate::harness::reach::note(id, inlined.iter().copied().chain(body_calls(&relocs))); }
                u.fns[id as usize].o3.store(true, Ordering::Relaxed);
                if o3_first() {
                    // #[relax(O3, always)]: its first code (no O1/O2 ever), installed as a lazy
                    // compile's is, its O3 state already final (no call counter)
                    let rec = tier_rec(&u.slots, id);
                    if u.tier1.is_some() {
                        (*rec.add(3)).store(T_QUEUED, Ordering::Release);
                    }
                    for &c in listed {
                        u.exec_event(c, "inline");
                        if c != id {
                            note_inlined_copy(u, c, id);
                        }
                    }
                    u.stats.tier1_installed += 1;
                    TIER1_INSTALLS.fetch_add(1, Ordering::Relaxed);
                    busy::note(busy::O3);
                    crate::boot_stats::o3_installed(id, u.aux, code.len());
                    // (what it inlined is what its code took in: its group follows their
                    // generation, invalid::group_of)
                    note_body_deps(u, id, inlined.iter().copied());
                    let a = {
                        let _as = code_as(CodeKind::new(tier::O3, origin::FRESH));
                        install_compiled(up, id, &code, map, &relocs, false, None)
                    };
                    {
                        let u = &*up;
                        let at = u.fns[id as usize].code;
                        let mut c = u.code.write().unwrap_or_else(|e| e.into_inner());
                        c.note_inlined(at, &inlined);
                        c.note_digest(at, Some(o3_digest.clone()), crate::gate::DigestOrigin::O3First);
                    }
                    O3_FIRST_AT.with(|c| c.set(a));
                    first_at.set(a);
                    if reach {
                        walked.set(Some(realtime_walk_out(up, id)));
                    }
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
                realtime_installed(up, id, &refs, std::panic::Location::caller());
                u.code.write().unwrap_or_else(|e| e.into_inner()).note_refs(at, refs);
                if !blob {
                    code_growth(if sandboxed { GROW_MODULE } else if u.retiers.contains_key(&id) { GROW_REOPT } else { GROW_TIERUP }, code.len());
                }
                o3_owner(2, te);
                let tx = cpu_ns();
                // Twin spaces can precede the last host code in the address index.
                if !blob {
                    let _as = code_as(inspect_o3_kind().unwrap_or(CodeKind::new(tier::O3, origin::FRESH)));
                    u.index_code(at, code.len() as u32, id, unwind.host, unwind.part);
                    let mut c = u.code.write().unwrap_or_else(|e| e.into_inner());
                    c.note_inlined(at, &inlined);
                    c.note_digest(at, Some(o3_digest.clone()), crate::gate::DigestOrigin::O3);
                }
                if perf_map_on() {
                    perf_map(at, code.len(), &format!("{} [O3]", u.fns[id as usize].name));
                }
                let f = &mut u.fns[id as usize];
                let old_map = std::mem::take(&mut f.pc_map);
                crate::zone_alloc::slots_with(|| f.history.get_or_insert_with(Default::default).retired.push((f.code, f.code_len, old_map, f.patch_gen)));
                f.code = at;
                f.code_len = code.len() as u32;
                f.pc_map = PcMap::new(&map);
                f.version += 1;
                if let Some(g) = o3_group {
                    crate::invalid::note_install(u, g, id, at, code.len() as u32, u.fns[id as usize].version);
                }
                u.note_first_code(id);
                crate::inspect::patches::code_installed(u, id);
                let slot = SlotWord::of(&u.slots, id);
                slot.store(at, Ordering::SeqCst);
                // SPEC-V: a base borrowing this twin runs its O3 code; this code's uncompiled callees
                // whose twins ran borrow their code (as Unit::install_unchecked does)
                if matches!(u.fns[id as usize].key, FnKey::Plain(_)) {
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
                        if k != up as usize || r != id || u.fns[c as usize].unverified.load(Ordering::Relaxed) {
                            return true;
                        }
                        again = true;
                        false
                    });
                }
                // unverified code whose root was verified while it was built: built again as
                // verified code (the verdict sweep saw no O3 code to relower yet)
                if built_unverified && !unverified_now && !matches!(u.fns[id as usize].key, FnKey::Plain(_)) && u.verdict_clean(id) {
                    again = true;
                }
                if again {
                    u.retier(id);
                }
                o3_owner(6, tr);
                let tt = cpu_ns();
                // SPEC-V: a twin tiered up: its warm callers that are verified by now are lowered
                // again, so they call the base slot (which the twin's samples heat as well)
                if matches!(u.fns[id as usize].key, FnKey::Plain(_)) {
                    let tc = twin_callers(u, &[], Some(id));
                    if specv_trace() {
                        let l = |v: &Vec<u32>| format!("{} [{}]", v.len(), v.iter().take(4).map(|&c| format!("#{} {}", c, short_name(&u.fns[c as usize].name))).collect::<Vec<_>>().join(", "));
                        eprintln!("specv @{:.3} twin O3 #{} {}: callers unverified {} / verified-O3 {} / verified-below-O3 {}", wall_ns() as f64 / 1e9, id, short_name(&u.fns[id as usize].name), l(&tc.unverified), l(&tc.o3), l(&tc.below));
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
                TIER1_INSTALLS.fetch_add(1, Ordering::Relaxed);
                busy::note(busy::O3);
                crate::boot_stats::o3_installed(id, u.aux, code.len());
                crate::inspect::tierlog::note(id, crate::inspect::tierlog::ev::O3_INSTALLED, 0, t2 - t1, at);
                if tier1_trace() {
                    trace_build(u, id, "installed", t2 - t1);
                }
                if tier1_install_trace() {
                    eprintln!("tier1: {} installed ({} bytes, {} callees inlined, {:.1} ms build, {:.1} ms snapshot)", u.fns[id as usize].name, code.len(), n_inl, (t2 - t1) as f64 / 1e6, owner_ns.get() as f64 / 1e6);
                    let mut left = Vec::new();
                    for (c, cold, snap) in &left_calls {
                        let n = u.fns[*c as usize].rir.as_ref().map(|r| relax_codegen::opt::inst_count(r)).unwrap_or(0);
                        let s = if *snap == 255 { format!(" nosnap{}", if u.fns[*c as usize].rir.is_none() { "(norir)" } else { "" }) } else { format!(" a{}", snap) };
                        left.push(format!("{}[{}]{}{}", u.fns[*c as usize].name, n, s, if *cold { " (cold)" } else { "" }));
                    }
                    eprintln!("  calls left: {}", left.join(", "));
                }
                true
                }
            }
            _ => {
                let why = match &built {
                    Err(_) => "build panicked",
                    Ok(Err(_)) => "codegen error",
                    Ok(Ok(_)) if PATCH_EPOCH.load(Ordering::SeqCst) != epoch || PATCH_OPEN.load(Ordering::SeqCst) => "patch changed meanwhile",
                    Ok(Ok(_)) if u.fns[id as usize].version != version => "slot changed meanwhile",
                    Ok(Ok((_, _, _, (inlined, ..)))) if inlined_rejected(u, &unverified_in, inlined) => "inlined a rejected callee",
                    Ok(Ok(_)) if !o3_first() && u.lean_now() => "the code window is lean",
                    Ok(Ok(_)) if reach && u.fns[id as usize].compiled => "compiled meanwhile",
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
                if why == "slot changed meanwhile" && !u.fns[id as usize].o3.load(Ordering::Relaxed) {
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
    // the fronts earlier candidates of this take noted are set aside while one candidate is
    // prepared, and noted again after it: its preparation's bail (bail_for_fronts takes every
    // noted front) must name only its own. Without that, the first candidate that needed a front
    // made every later one in the take bail with it, and a front that could not be made off the
    // owner left them all out of the snapshot (Vec::push, MirrorEntry::clone in reconcile's
    // snapshot bailed on body_set_transform's front)
    struct Renote(Vec<u32>);
    impl Drop for Renote {
        fn drop(&mut self) { owner::note_needs(std::mem::take(&mut self.0)); }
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
        if f.building || f.inflight || f.build_err.is_some() {
            cand_skip(if f.building { 0 } else if f.inflight { 1 } else { 2 });
            continue;
        }
        if !splits_off_owner(u, c, mode == RirMode::Normal) {
            cand_skip(3);
            continue;
        }
        // an upgrade of baseline (or SPEC-V unverified) RIR to normal RIR, as build_rir_unguarded
        // makes it: from the lowering the baseline RIR kept (none kept: lowered again); one it would
        // lower again (calls to twins, missing disjoint-index checks) or a slot without a clean
        // verdict is left to the snapshot's own build
        let lowered = if mode == RirMode::Normal {
            if !u.refresh_verified(c) {
                cand_skip(4);
                continue;
            }
            let Some(r) = &f.rir else { cand_skip(5); continue };
            if !upgradable(r) {
                cand_skip(6);
                continue;
            }
            if r.plain_calls || !f.d3_lowered.load(Ordering::Relaxed) && u.disjoint_checks(c).is_some() {
                if tier1_trace() { eprintln!("O3 cand #{} {} gave back: relower (plain calls {})", c, short_name(&f.name), r.plain_calls); }
                cand_skip(7);
                gave.push((c, Vec::new()));
                continue;
            }
            f.lowering.as_deref().cloned()
        } else {
            if f.rir.is_some() {
                cand_skip(8);
                continue;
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
            let open: Vec<u32> = BUILD_STACK.try_with(|s| s.borrow()[depth0.min(s.borrow().len())..].to_vec()).unwrap_or_default();
            for x in open.into_iter().rev() {
                end_build(up, x);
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
                if tier1_trace() { eprintln!("O3 cand #{} {} gave back: {}", c, short_name(&(&*up).fns[c as usize].name), if e == YIELDED { "yielded" } else { "needs a front" }); }
                cand_skip(10); outcome.1.set(9); count_preps(17); gave.push((c, Vec::new()))
            }
            // the fronts it needs go to the snapshot's next round (owner::take_needs); the inline
            // candidates it asked for are built first (build_children)
            Err(p) if p.is::<crate::preempt::PublishBail>() => {
                let mut slots = Vec::new();
                let mut builds = None;
                if let Ok(b) = p.downcast::<crate::preempt::PublishBail>() {
                    if tier1_trace() { eprintln!("O3 cand #{} {} gave back: bail {} (slots {:?}, builds {})", c, short_name(&(&*up).fns[c as usize].name), b.what, b.slots, b.builds.len()); }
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
/// unverified-mode twins (their fronts are made ahead: prefront_slot); an upgrade also of glue
/// and shims (it reuses their RIR). Not sandbox/CTFE twins, not instances past the depth limit.
pub(super) fn splits_off_owner(u: &Unit, c: u32, upgrade: bool) -> bool {
    match &u.fns[c as usize].key {
        FnKey::Inst(d, args) => matches!(u.prog.def(*d).kind, DefKind::Fn | DefKind::AssocFn)
            && !args.iter().any(|t| u.tcx.tys.depth(*t) > INSTANCE_DEPTH_LIMIT),
        FnKey::Closure(..) | FnKey::Plain(_) => true,
        FnKey::Glue(..) | FnKey::Shim(_) => upgrade,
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
    /// it has run: compiled in this process, or a startup-image slot of an earlier session's
    pub(super) ran: bool,
    /// no O3 build inlined it yet (with !ran: never ran)
    pub(super) uninlined: bool,
}

/// The owner's copy of slot `c` for the walk (O(1), in the walk's publish).
pub(super) fn o3_view(u: &Unit, c: u32) -> O3View {
    let f = &u.fns[c as usize];
    O3View { rir: f.rir.clone(), ran: f.compiled || f.ran_before.load(Ordering::Relaxed), uninlined: f.history().inlined_into.is_empty() }
}

/// RELAX_NOINL_CALLEE in the O3 walk of root `id` (Tier1Cfg::noinl_callee): callee `c` stays a call.
/// Left out of the walk, not only the snapshot: an install waits for no body of a callee the walk
/// never visited. (Also off the owner: a unit's tier config is set before its O3 builds.)
pub(super) unsafe fn o3_noinl_callee(up: *const Unit, id: u32, c: u32) -> bool {
    let (tier1, fns) = (&*std::ptr::addr_of!((*up).tier1), &*std::ptr::addr_of!((*up).fns));
    let out = tier1.as_ref().and_then(|t| t.noinl_callee.as_deref()).is_some_and(|p| name_matches(&fns[c as usize].name, p));
    if out && relax_codegen::opt::inline_trace(&fns[id as usize].name) {
        eprintln!("inline-trace-snap {}: out fn#{} {} (RELAX_NOINL_CALLEE)", fns[id as usize].name, c, fns[c as usize].name);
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
        if let Some(r) = &v.rir {
            // Cost-model admissions also expose calls in never-run bodies.
            let never_run = !v.ran && v.uninlined;
            let cost_admits = !relax_backend::stats::opt_off(options, "-costmodel")
                && callee_attrs(&*std::ptr::addr_of!((*up).sandbox), prog, tcx, fns, core, c, inline_all, true, unverified_root(fns, id))
                    .map_or(false, |attrs| relax_codegen::opt::rustc_inline_cost(r, c) <= relax_codegen::opt::rustc_inline_threshold(r, attrs));
            if never_run && relax_codegen::opt::inst_count(r) > relax_codegen::opt::INLINE_FREE_INSTS && !cost_admits {
                continue;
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
                    if *x != id && callees.len() >= 1024 && !seen.contains(x) && relax_codegen::opt::inline_trace(&fns[id as usize].name) {
                        eprintln!("inline-trace-snap {}: out fn#{} {} (1024 candidates)", fns[id as usize].name, x, fns[*x as usize].name);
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
    f.unverified.load(Ordering::Relaxed) || matches!(f.key, FnKey::Plain(_))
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
    let trace = relax_codegen::opt::inline_trace(&fns[id as usize].name);
    if trace {
        eprintln!("inline-trace-snap {}: {} candidates", fns[id as usize].name, callees.len());
    }
    for &c in callees {
        let Some(v) = views.get(&c) else {
            if trace { eprintln!("inline-trace-snap {}: out fn#{} {} (no view)", fns[id as usize].name, c, fns[c as usize].name); }
            continue;
        };
        let attrs = match callee_attrs(&*std::ptr::addr_of!((*up).sandbox), prog, tcx, fns, core, c, inline_all, true, root_unverified) {
            Ok(a) if xcrate_unavailable(prog, fns, core, id, c) => (a & !relax_codegen::opt::ATTR_HINT) | relax_codegen::opt::ATTR_XCRATE,
            Ok(a) => a,
            Err(why) => {
                if trace { eprintln!("inline-trace-snap {}: out fn#{} {} ({})", fns[id as usize].name, c, fns[c as usize].name, why); }
                // (a twin is unverified code for good: its flag never clears, so a wait for it would
                // never end, and o3_settled with it)
                if fns[c as usize].unverified.load(Ordering::Relaxed) && !matches!(fns[c as usize].key, FnKey::Plain(_)) { unverified_left.push(c); }
                continue;
            }
        };
        let live_cold = !v.ran && v.uninlined;
        if trace && v.rir.is_none() {
            eprintln!("inline-trace-snap {}: out fn#{} {} (no RIR)", fns[id as usize].name, c, fns[c as usize].name);
        }
        if let Some(r) = &v.rir {
            let attrs = if live_cold { attrs | relax_codegen::opt::ATTR_COLD } else { attrs };
            if root_unverified && (fns[c as usize].unverified.load(Ordering::Relaxed) || matches!(fns[c as usize].key, FnKey::Plain(_))) {
                unverified_in.push(c);
            }
            snap.push((c, r.clone(), attrs));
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
    O3Assembled { snap, single_cands, singles: HashMap::new(), snap_counts: Vec::new(), unverified_left, root_unverified, unverified_in, root: id }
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
pub(super) const CAND_TAKE: usize = 8;

/// Takes of an O3 snapshot that give a candidate back without asking for a front no round made yet
/// (each round fronts the level of inline candidates the last one revealed; one that asked for new
/// fronts is tried again however deep its candidates go): then it is left out of the snapshot
pub(super) const SPLIT_TRIES: u8 = 2;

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
        if u.fns[c as usize].rir.is_some() {
            return false;
        }
        let wait = left_out_wait(id, wanted, noted);
        let name = |s: u32| format!("#{} {}", s, short_name(&u.fns[s as usize].name));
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
            if !f.building && f.build_err.is_none() && lowering_wanted(f) {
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
        for (c, asks) in &asked {
            if !build_children(up, &front, epoch0, &[], *c, asks, &mut tree) {
                return;
            }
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
        if x.building || x.build_err.is_some() {
            cand_skip(15);
            continue;
        }
        let store = match &x.rir {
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
