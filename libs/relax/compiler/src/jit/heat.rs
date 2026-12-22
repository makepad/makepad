//! Loop and call counters, execution heat and tier thresholds.

use super::*;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_inline_guards_require_both_a_live_session_and_opt_in() {
        let mut options = relax_session::Options::default();
        options.live = true;
        let plain = options.fingerprint();
        assert!(!live_inline_guards(&options));
        options.opt.push("+guard".into());
        assert!(live_inline_guards(&options));
        assert_ne!(options.fingerprint(), plain);
        options.live = false;
        assert!(!live_inline_guards(&options));
    }

    #[test]
    fn auxiliary_loop_refills_only_its_own_word_and_leaves_the_resident_trampoline_unset() {
        isolated_test!(auxiliary_loop_refills_only_its_own_word_and_leaves_the_resident_trampoline_unset);
        let src = "#![no_std] pub fn body() {}";
        let (mut resident, slots) = crate::jit::tests::unit_of("loop_resident", src, &["body"], false);
        let (prog, tcx, defs) = crate::jit::tests::program_of("loop_aux", src, &["body"], crate::Session::default());
        let mut child = Unit::new_aux(prog, tcx, 0);
        let id = owner::call(owner::Class::Program, || child.fn_id(FnKey::Inst(defs[0], Vec::new())));
        assert_eq!(id, slots[0]);
        let up = &mut *child as *mut Unit;
        TIER_UNIT.store(&mut *resident, Ordering::Release);
        let sym = loop_hot_sym(&child);
        assert_eq!(child.syms.value(sym), rt_aux_loop as *const () as usize as u64);
        assert!(TRAMP.get().is_none());
        // SAFETY: this test owns both allocated slot tables through retirement.
        unsafe {
            let own = &*tier_rec(&child.slots, id).add(8);
            let other = &*tier_rec(&resident.slots, id).add(8);
            own.store(0, Ordering::Relaxed);
            other.store(37, Ordering::Relaxed);
            let previous = CUR_UNIT.replace(up);
            rt_aux_loop(resident.slots.tier(id) + TIER_LOOP);
            assert_eq!(own.load(Ordering::Relaxed), 0);
            rt_aux_loop(child.slots.tier(id) + TIER_LOOP);
            CUR_UNIT.set(previous);
            assert!(own.load(Ordering::Relaxed) > 0);
            assert_eq!(other.load(Ordering::Relaxed), 37);
            retire_unit(up);
        }
        drop(child);
        let resident_sym = loop_hot_sym(&resident);
        assert_eq!(TRAMP.get().copied(), Some(resident.syms.value(resident_sym)));
        TIER_UNIT.store(std::ptr::null_mut(), Ordering::Release);
    }

    #[test]
    fn prelink_copy_batch_matches_sequential_sorted_dedup_invariant() {
        isolated_test!(prelink_copy_batch_matches_sequential_sorted_dedup_invariant);
        let dir = std::env::temp_dir().join(format!("relax-copy-batch-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("app.rs"), "#![no_std] fn copied() {} fn guarded() {} fn host<T>(x: T) -> T { x }").unwrap();
        let (mut u, krates) = crate::cache::tests::unit_over(&dir, &[("app", &[])]);
        let id = |name| crate::cache::tests::slot(&u, krates["app"], name);
        let (copied, guarded) = (id("copied"), id("guarded"));
        let host = (0..u.prog.defs.len() as u32).map(DefId).find(|&d| u.prog.name(d) == "host").unwrap();
        let hosts: Vec<_> = (1..=500).map(|len| {
            let tys = &u.tcx.tys;
            u.fn_id(FnKey::Inst(host, vec![tys.mk_array(tys.u8_, tys.const_usize(len))]))
        }).collect();
        assert!(hosts.windows(2).all(|w| w[0] < w[1]));
        assert!(u.patchable(copied));
        set_patched(&mut u, guarded);
        let sym = |id, off| {
            let s = loop_counter_sym(&u, id);
            relax_backend::rir::Sym { id: s.id, off: s.off + off }
        };
        let guards = [sym(guarded, PATCH_FLAG_OFF), sym(copied, PATCH_FLAG_OFF), sym(guarded, PATCH_FLAG_OFF),
            sym(hosts[1], COPY_VER_OFF), sym(hosts[0], COPY_VER_OFF), sym(hosts[1], COPY_VER_OFF)];
        let pairs = hosts.iter().rev().chain(hosts.iter()).map(|&h| (copied, h))
            .chain([(guarded, hosts[3]), (guarded, hosts[0]), (copied, copied)]);
        let snapshot = |u: &Unit| (0..u.fns.len()).map(|i| {
            let version = unsafe { (*tier_rec(&u.slots, i as u32).add((TIER_COPY / 8) as usize)).load(Ordering::Acquire) };
            (u.copies_of(i as u32).into_owned(), u.copy_hosts_of(i as u32).into_owned(), version)
        }).collect::<Vec<_>>();
        let _slots = crate::zone_alloc::slots();
        for (c, h) in pairs.clone() { note_inlined_copy_fast(&mut u, c, h, true); }
        note_guard_reads(&mut u, guards.iter().copied());
        let expected = snapshot(&u);
        let mut turn = PrelinkCopyBatch::for_turn(&u);
        turn.guard_live = true;
        for mut batch in [PrelinkCopyBatch::new(&u, true), turn] {
            for i in 0..u.fns.len() {
                u.fns[i].meta_mut().history = None;
                if let Some(bit) = u.has_copies.get(i) { bit.store(false, Ordering::Relaxed); }
                unsafe { (*tier_rec(&u.slots, i as u32).add((TIER_COPY / 8) as usize)).store(0, Ordering::Release); }
            }
            for (c, h) in pairs.clone() { batch.note_inlined_copy(&mut u, c, h); }
            batch.note_guard_reads(&mut u, &guards);
            if matches!(batch.inlined, HostBatch::Turn(_)) {
                // A nested install sees sorted lists and can insert an edge
                // the outer turn still has pending.
                for (inlined, copies, _) in snapshot(&u) {
                    assert!(inlined.windows(2).chain(copies.windows(2)).all(|w| w[0] < w[1]));
                }
                note_inlined_copy_fast(&mut u, copied, hosts[250], true);
            }
            batch.finish(&mut u);
            let actual = snapshot(&u);
            for (inlined, copies, _) in &actual {
                assert!(inlined.windows(2).chain(copies.windows(2)).all(|w| w[0] < w[1]));
            }
            assert_eq!(actual, expected);
        }
        drop(_slots);
        std::fs::remove_dir_all(dir).unwrap();
    }
}

pub(super) fn trace_build(u: &Unit, id: u32, what: &str, build_ns: u64) {
    let (why, at) = TRACE_WHY.lock().unwrap().remove(&id).unwrap_or((255, 0));
    let n = {
        let _k = crate::zone_alloc::kept();
        let mut b = TRACE_BUILDS.lock().unwrap();
        let n = b.entry(id).or_insert(0);
        *n += 1;
        *n
    };
    let now = wall_ns();
    eprintln!(
        "O3b @{:.3} #{} {} {} build#{} why={} waited={:.0}ms build={:.1}ms q={}",
        now as f64 / 1e9,
        id,
        u.fns[id as usize].name(),
        what,
        n,
        Q_WHY.get(why as usize).copied().unwrap_or("?"),
        now.saturating_sub(at) as f64 / 1e6,
        build_ns as f64 / 1e6,
        queue::tiers().len()
    );
}

/// Explicit O3 promotion supersedes a counting or final verdict. Only the winner queues a build.
/// Owner thread (unit lock held).
pub(super) unsafe fn queue_now(u: &Unit, id: u32, why: u8, rate: u64) -> bool {
    if matches!(*u.fns[id as usize].key(), FnKey::Ctfe(_)) { return false; }
    // A structural promotion cannot improve a baseline. Leave its count stub
    // armed so an actual hot call can still start a profiling window.
    if why == Q_MARKED && u.fns[id as usize].is_o3_baseline(Ordering::Acquire) { return false; }
    if u.immutable_dispatch() && u.pool_incumbent(id).is_some_and(|v|
        v.capped || v.rank == relax_pool_wire::TierRank::O3Baseline && why != Q_PROFILED)
    {
        return false;
    }
    let rec = tier_rec(&u.slots, id);
    let state = &*rec.add(3);
    let from = loop {
        let from = state.load(Ordering::Acquire);
        if !matches!(from, T_COUNTING | T_FINAL) { return false; }
        if state.compare_exchange(from, T_REARMING, Ordering::SeqCst, Ordering::SeqCst).is_ok() { break from; }
    };
    if from == T_FINAL {
        (*rec.add(5)).fetch_and(!(STORED_PARKED | STORED_FINAL | STORED_RECOUNT), Ordering::Relaxed);
        FINAL_SLOTS.fetch_sub(1, Ordering::Relaxed);
    } else {
        let code = (*rec.add(1)).load(Ordering::Acquire);
        let stub = (*rec.add(2)).load(Ordering::Acquire);
        let _ = SlotWord::of(&u.slots, id).compare_exchange(stub, code, Ordering::SeqCst, Ordering::SeqCst);
    }
    state.store(T_QUEUED, Ordering::SeqCst);
    TIER_QUEUED.fetch_add(1, Ordering::Relaxed);
    tier_push(id, why, rate);
    queue::start();
    true
}

/// The loop counter of slot `id` (its tier record's back-edge word), as the symbol its code names it by.
pub(crate) fn loop_counter_sym(u: &Unit, id: u32) -> relax_backend::rir::Sym {
    let addr = if u.cache_target_only { 0 } else { u.slots.tier(id) + TIER_LOOP };
    u.syms.intern(crate::syms::SymKind::TierRec(id), addr)
}

/// Reload always rebuilds inlining hosts for their next entry. Only +guard also
/// redirects a copy in a frame that was already running when the edit landed.
pub(crate) fn live_inline_guards(options: &relax_session::Options) -> bool {
    options.live && relax_backend::stats::opt_off(options, "+guard")
}

/// A live session's patchable slot (`Unit::patchable`): its patch flag, the tier record word the
/// guards of its inlined copies read (`Func::patch_flag`). None: its copies are not guarded.
pub(crate) fn patch_flag(u: &Unit, id: u32) -> Option<relax_backend::rir::Sym> {
    let options = &u.prog.session.options;
    if !live_inline_guards(options) || !u.patchable(id) {
        return None;
    }
    let s = loop_counter_sym(u, id);
    Some(relax_backend::rir::Sym { id: s.id, off: s.off + PATCH_FLAG_OFF })
}

/// Superseded closures also stop being inlining candidates, without
/// redirecting the guards of their old code.
pub(crate) fn mark_patched(u: &mut Unit, id: u32) {
    u.finish_link_walk();
    if !u.fns[id as usize].swap_patched(true, Ordering::Relaxed) { u.patched_slots += 1; }
}

/// Retire the old body as an inline candidate. In +guard mode, tell active
/// copies to call the slot by moving their versions after setting the flag.
pub(crate) fn set_patched(u: &mut Unit, id: u32) {
    mark_patched(u, id);
    unsafe { (*tier_rec(&u.slots, id).add((TIER_PATCH / 8) as usize)).store(1, Ordering::Release) };
    for &h in u.copy_hosts_of(id).iter() {
        move_copy_ver(u, h);
    }
}

/// Keep the reverse lists sorted for lookup by host.
fn insert_host(hosts: &mut Vec<u32>, host: u32) {
    if hosts.last().is_none_or(|&last| last < host) {
        hosts.push(host);
    } else if let Err(k) = hosts.binary_search(&host) {
        hosts.insert(k, host);
    }
}

pub(crate) fn insert_inlined_into(u: &mut Unit, id: u32, host: u32) {
    u.fold_linked_copies();
    let _slots = crate::zone_alloc::slots();
    u.mark_copy(id);
    insert_host(u.promote_copies(id).inlined_mut(), host);
}

/// Code of slot `host` holds a copy of slot `c`'s body (its build inlined it): a live patch of `c`
/// builds `host` again (reload: `inlined_into`). With +guard, a patchable `c` also notes `host`
/// among its copy hosts, whose copy versions move when it is patched (set_patched), and one patched
/// already moves it now: a split build's fast half holds its copies unguarded
/// (relax_codegen::patched), reading no flag of `c` (note_guard_reads), only its exits' copy
/// version. (Unit lock held, before the code can run.)
pub(crate) fn note_inlined_copy(u: &mut Unit, c: u32, host: u32) {
    let options = &u.prog.session.options;
    let guard_live = live_inline_guards(options);
    let _slots = crate::zone_alloc::slots();
    note_inlined_copy_fast(u, c, host, guard_live);
}

/// The caller holds the slot allocation guard and has read the live guard option.
pub(super) fn note_inlined_copy_fast(u: &mut Unit, c: u32, host: u32, guard_live: bool) {
    u.fold_linked_copies();
    u.mark_copy(c);
    insert_host(u.promote_copies(c).inlined_mut(), host);
    if c == host || !guard_live || !u.patchable(c) { return; }
    insert_host(u.promote_copies(c).guards_mut(), host);
    if unsafe { (*tier_rec(&u.slots, c).add((TIER_PATCH / 8) as usize)).load(Ordering::Acquire) } != 0 {
        move_copy_ver(u, host);
    }
}

/// Image placement has exclusive access to all histories. A warm link can re-enter
/// the owner (a static initializer), so keep out-of-order edges private until finish.
enum HostBatch {
    Image { dirty: Vec<u32>, bits: Vec<u64> },
    Turn(Vec<(u32, u32)>),
}

impl HostBatch {
    fn push(&mut self, hosts: &mut Vec<u32>, slot: u32, host: u32) {
        if let Some(&last) = hosts.last() {
            if last == host { return; }
            if last > host {
                match self {
                    Self::Turn(pending) => {
                        pending.push((slot, host));
                        return;
                    }
                    Self::Image { dirty, bits } => {
                        let word = &mut bits[slot as usize / 64];
                        let bit = 1u64 << (slot % 64);
                        if *word & bit == 0 {
                            *word |= bit;
                            dirty.push(slot);
                        }
                    }
                }
            }
        }
        hosts.push(host);
    }

    fn finish(&mut self, u: &mut Unit, list: fn(&mut CopyLists) -> &mut Vec<u32>) {
        match self {
            Self::Image { dirty, .. } => for &c in dirty.iter() {
                let v = list(u.promote_copies(c));
                v.sort_unstable();
                v.dedup();
            },
            Self::Turn(pending) => {
                pending.sort_unstable();
                pending.dedup();
                pending.retain(|&(c, h)| list(u.promote_copies(c)).binary_search(&h).is_err());
                for edges in pending.chunk_by(|a, b| a.0 == b.0) {
                    let v = list(u.promote_copies(edges[0].0));
                    // Merge backwards. Each old host moves at most once.
                    let mut end = v.len();
                    v.resize(end + edges.len(), 0);
                    for (i, &(_, h)) in edges.iter().enumerate().rev() {
                        let at = v[..end].partition_point(|&x| x < h);
                        v.copy_within(at..end, at + i + 1);
                        v[at + i] = h;
                        end = at;
                    }
                }
            }
        }
    }
}

pub(super) struct PrelinkCopyBatch<'a> {
    guard_live: bool,
    own_files: std::borrow::Cow<'a, [bool]>,
    inlined: HostBatch,
    copies: HostBatch,
    flags_scratch: Vec<u32>,
    vers_scratch: Vec<u32>,
}

impl<'a> PrelinkCopyBatch<'a> {
    #[cfg(test)]
    pub(super) fn new(u: &Unit, guard_live: bool) -> Self {
        let own_files = Self::compute_own_files(u, guard_live);
        Self::with_files(u, guard_live, std::borrow::Cow::Owned(own_files))
    }

    /// `new` with the program's own-file flags `compute_own_files` gave (one scan for every block
    /// of a prelink, not one per block).
    pub(super) fn new_with_files(u: &Unit, guard_live: bool, own_files: &'a [bool]) -> Self {
        Self::with_files(u, guard_live, std::borrow::Cow::Borrowed(own_files))
    }

    fn with_files(u: &Unit, guard_live: bool, own_files: std::borrow::Cow<'a, [bool]>) -> Self {
        let words = u.fns.len().div_ceil(64);
        let batch = || HostBatch::Image { dirty: Vec::new(), bits: vec![0; words] };
        Self { guard_live, own_files, inlined: batch(), copies: batch(), flags_scratch: Vec::new(), vers_scratch: Vec::new() }
    }

    /// The slot table can grow during lookup. Touch only this turn's callees.
    pub(super) fn for_turn(u: &Unit) -> Self {
        let options = &u.prog.session.options;
        let guard_live = live_inline_guards(options);
        Self { guard_live, own_files: std::borrow::Cow::Borrowed(&[]), inlined: HostBatch::Turn(Vec::new()),
            copies: HostBatch::Turn(Vec::new()), flags_scratch: Vec::new(), vers_scratch: Vec::new() }
    }

    /// Whether each of the program's files is its own source (`reload::own_source_file`), on the
    /// image workers for a large program; empty when the copies are not guarded.
    pub(super) fn compute_own_files(u: &Unit, guard_live: bool) -> Vec<bool> {
        if !guard_live { return Vec::new(); }
        let mut own = vec![false; u.prog.file_paths.len()];
        Self::extend_own_files(u, &mut own, 0);
        own
    }

    /// Fills `own[from..]` (files the program opened since `own` was computed).
    pub(super) fn extend_own_files(u: &Unit, own: &mut [bool], from: usize) {
        struct P<'p>(&'p crate::program::Program);
        unsafe impl Sync for P<'_> {}
        let prog = P(&u.prog);
        let part = &mut own[from..];
        let workers = if part.len() >= 1024 { crate::cache::image_workers() } else { 1 };
        let per = part.len().div_ceil(workers.max(1)).max(1);
        let prog = &prog;
        std::thread::scope(|scope| {
            for (c, flags) in part.chunks_mut(per).enumerate() {
                let mut fill = move || {
                    let prog = prog;
                    let at = from + c * per;
                    for (j, f) in flags.iter_mut().enumerate() {
                        *f = crate::reload::own_source_file(prog.0, (at + j) as u32);
                    }
                };
                if workers <= 1 { fill() } else { scope.spawn(fill); }
            }
        });
    }

    pub(super) fn note_inlined_copy(&mut self, u: &mut Unit, c: u32, host: u32) {
        u.fold_linked_copies();
        u.mark_copy(c);
        self.inlined.push(u.promote_copies(c).inlined_mut(), c, host);
        if c == host || !self.guard_live { return; }
        let patchable = if self.own_files.is_empty() { u.patchable(c) } else { u.patchable_with_files(c, &self.own_files) };
        if !patchable { return; }
        let hosts = u.promote_copies(c).guards_mut();
        self.copies.push(hosts, c, host);
        if unsafe { (*tier_rec(&u.slots, c).add((TIER_PATCH / 8) as usize)).load(Ordering::Acquire) } != 0 {
            move_copy_ver(u, host);
        }
    }

    pub(super) fn note_guard_reads(&mut self, u: &mut Unit, syms: &[relax_backend::rir::Sym]) {
        if !syms.is_empty() { self.guard_reads(u, syms.iter().copied()); }
    }

    pub(super) fn guard_reads(&mut self, u: &mut Unit, syms: impl Iterator<Item = relax_backend::rir::Sym>) {
        self.flags_scratch.clear();
        self.vers_scratch.clear();
        collect_guard_reads(u, syms, &mut self.flags_scratch, &mut self.vers_scratch);
        if self.vers_scratch.is_empty() { return; }
        let defer = u.defer_link_edges && matches!(self.copies, HostBatch::Turn(_));
        if !defer { u.fold_linked_copies(); }
        for &flag in &self.flags_scratch {
            if defer {
                u.linked_guards.extend(self.vers_scratch.iter().map(|&v| (flag, v)));
                continue;
            }
            let patched = unsafe { (*tier_rec(&u.slots, flag).add((TIER_PATCH / 8) as usize)).load(Ordering::Acquire) } != 0;
            let hosts = u.promote_copies(flag).guards_mut();
            for &v in &self.vers_scratch {
                self.copies.push(hosts, flag, v);
            }
            if patched {
                for &v in &self.vers_scratch { move_copy_ver(u, v); }
            }
        }
    }

    /// Whether patchable callees also track their guard readers.
    pub(super) fn guard_live(&self) -> bool { self.guard_live }

    /// The program's own-file flags the batch reads (`compute_own_files`).
    pub(super) fn own_files(&self) -> &[bool] { &self.own_files }

    /// What `note_inlined_copy` and `note_guard_reads` followed by `finish` do for a whole batch,
    /// on `shards` workers: `inlined[chunk][shard]` holds the batch's (callee, host, the host is a
    /// copy host too: a patchable callee's, `patchable_with_files`) edges and `guards[chunk][shard]`
    /// its (flag, version) edges, each of chunk `chunk` of the batch, in batch order, scattered by
    /// `callee % shards` (the flag's). Worker `shard` takes its callees' edges, chunk after chunk,
    /// and sorts and dedups the host lists it pushed out of order. The lists end as `finish` leaves
    /// them: sorted, without duplicates, the same set.
    ///
    /// SAFETY: the owner holds the unit exclusively (before the program starts) and waits; every
    /// edge of shard `s` names a slot `id` below `u.fns.len()` with `id % shards == s`, so no two
    /// workers write one entry, and a worker reads no other entry (the copy-host flag was worked
    /// out before, read-only). `move_copy_ver` is an atomic of the host's tier record.
    pub(super) unsafe fn apply_sharded(mut self, u: &mut Unit, inlined: &[Vec<Vec<(u32, u32, bool)>>], guards: &[Vec<Vec<(u32, u32)>>], shards: usize) {
        fn push(hosts: &mut Vec<u32>, host: u32) -> bool {
            let mut dirty = false;
            if let Some(&last) = hosts.last() {
                if last == host { return false; }
                dirty = last > host;
            }
            hosts.push(host);
            dirty
        }
        fn settle(hosts: &mut Vec<u32>) {
            hosts.sort_unstable();
            hosts.dedup();
        }
        u.fold_linked_copies();
        let _slots = crate::zone_alloc::slots();
        u.has_copies.resize_with(u.fns.len(), AtomicBool::default);
        struct Shared(*mut Unit);
        unsafe impl Sync for Shared {}
        let shared = Shared(u as *mut Unit);
        std::thread::scope(|scope| {
            for shard in 0..shards {
                let shared = &shared;
                scope.spawn(move || {
                    let _thread = crate::zone_alloc::compiler_thread();
                    let _slots = crate::zone_alloc::slots();
                    let u: &Unit = &*shared.0;
                    let (mut dirty_inlined, mut dirty_copy) = (Vec::new(), Vec::new());
                    let patched = |c: u32| (*tier_rec(&u.slots, c).add((TIER_PATCH / 8) as usize)).load(Ordering::Acquire) != 0;
                    for chunk in 0..inlined.len() {
                        for &(c, host, copy) in &inlined[chunk][shard] {
                            u.has_copies[c as usize].store(true, Ordering::Relaxed);
                            let lists = (*u.fns.element_ptr(c as usize)).meta_mut().history.get_or_insert_with(Default::default).promote(&u.copy_index, c);
                            if push(lists.inlined_mut(), host) { dirty_inlined.push(c); }
                            if !copy { continue; }
                            if push(lists.guards_mut(), host) { dirty_copy.push(c); }
                            if patched(c) { move_copy_ver(u, host); }
                        }
                        for &(flag, v) in &guards[chunk][shard] {
                            debug_assert!((flag as usize) < u.fns.len(), "a guard edge names a slot of this unit (scatter_prelinked filters)");
                            let lists = (*u.fns.element_ptr(flag as usize)).meta_mut().history.get_or_insert_with(Default::default).promote(&u.copy_index, flag);
                            if push(lists.guards_mut(), v) { dirty_copy.push(flag); }
                            if patched(flag) { move_copy_ver(u, v); }
                        }
                    }
                    for dirty in [&mut dirty_inlined, &mut dirty_copy] {
                        dirty.sort_unstable();
                        dirty.dedup();
                    }
                    for c in dirty_inlined {
                        settle((*u.fns.element_ptr(c as usize)).meta_mut().history.as_mut().unwrap().promote(&u.copy_index, c).inlined_mut());
                    }
                    for c in dirty_copy {
                        settle((*u.fns.element_ptr(c as usize)).meta_mut().history.as_mut().unwrap().promote(&u.copy_index, c).guards_mut());
                    }
                });
            }
        });
        // (anything noted through the batch before: as finish)
        self.finish(u);
    }

    pub(super) fn finish(&mut self, u: &mut Unit) {
        self.inlined.finish(u, CopyLists::inlined_mut);
        self.copies.finish(u, CopyLists::guards_mut);
    }
}

/// The version checked by guards in this host (`Func::copy_ver`). Cache targets
/// have no tier records and use the fresh session's initial version (0).
pub(crate) fn copy_ver(u: &Unit, id: u32) -> Option<(relax_backend::rir::Sym, u64)> {
    let options = &u.prog.session.options;
    if !live_inline_guards(options) {
        return None;
    }
    let word = loop_counter_sym(u, id).plus(COPY_VER_OFF);
    if u.cache_target_only {
        return Some((word, 0));
    }
    let v = unsafe { (*tier_rec(&u.slots, id).add((TIER_COPY / 8) as usize)).load(Ordering::Acquire) };
    Some((word, v))
}

/// Slot `id`'s copy version moves on: code built before holds the old value, so its guards read
/// their flags. It only grows.
pub(super) fn move_copy_ver(u: &Unit, id: u32) {
    unsafe { (*tier_rec(&u.slots, id).add((TIER_COPY / 8) as usize)).fetch_add(1, Ordering::Release) };
}

/// The patch flags (their slots) and copy versions (theirs) code names among `syms`.
pub(super) fn guard_reads(u: &Unit, syms: impl Iterator<Item = relax_backend::rir::Sym>) -> (Vec<u32>, Vec<u32>) {
    let (mut flags, mut vers) = (Vec::new(), Vec::new());
    collect_guard_reads(u, syms, &mut flags, &mut vers);
    (flags, vers)
}

/// `collect_guard_reads` into cleared `flags` and `vers` (read-only: a prelink's scatter, on workers).
pub(super) fn collect_guard_reads_into(u: &Unit, syms: &[relax_backend::rir::Sym], flags: &mut Vec<u32>, vers: &mut Vec<u32>) {
    flags.clear();
    vers.clear();
    collect_guard_reads(u, syms.iter().copied(), flags, vers);
}

fn collect_guard_reads(u: &Unit, syms: impl Iterator<Item = relax_backend::rir::Sym>, flags: &mut Vec<u32>, vers: &mut Vec<u32>) {
    for s in syms {
        if s.off != PATCH_FLAG_OFF && s.off != COPY_VER_OFF {
            continue;
        }
        if let Some(x) = u.syms.tier_slot(s.id) {
            if s.off == PATCH_FLAG_OFF { flags.push(x) } else { vers.push(x) }
        }
    }
    for v in [flags, vers] {
        v.sort_unstable();
        v.dedup();
    }
}

// Append P's missing dependencies for the install's verdict, group and cache checks.
pub(super) fn append_part_flags(u: &Unit, code: &[u8], relocs: &[relax_backend::rir::RelocAt], inlined: &mut Vec<u32>) -> usize {
    use relax_backend::rir::{Reloc, RelocKind};
    let trailer = relax_backend::rir::split_unwind_info(code);
    let Some((off, _)) = trailer.part else { return 0 };
    let (flags, _) = guard_reads(u, relocs.iter().filter_map(|r| match r.target {
        Reloc::Sym(s) if r.at >= off && (r.at as usize) < trailer.code_len && r.kind != RelocKind::Note => Some(s),
        _ => None,
    }));
    let listed = inlined.len();
    for c in flags {
        if inlined[..listed].binary_search(&c).is_err() { inlined.push(c); }
    }
    inlined.len() - listed
}

// Only an accepted build registers the repairs. Its ordinary registration visits the prefix.
pub(super) fn register_part_flags(u: &mut Unit, host: u32, missing: &[u32]) {
    for &c in missing {
        outline_stat("flag miss", "absent from inlined", 0);
        u.exec_event(c, "inline");
        note_inlined_copy(u, c, host);
    }
}

/// Code being installed (any tier, a disk-cache link or the startup image's) reads the patch
/// flags and copy versions among `syms` (the guards of its inlined copies): each flag notes the
/// versions, which move when a patch sets it (set_patched), and a flag set already moves them
/// now. So a copy version holds the value a build read only while no flag that code of its slot
/// reads was set after the read: a callee patched before the install is caught at it, one patched
/// after at the patch. (Unit lock held, as for set_patched; before the code can run.)
pub(crate) fn note_guard_reads(u: &mut Unit, syms: impl Iterator<Item = relax_backend::rir::Sym>) {
    let (flags, vers) = guard_reads(u, syms);
    if flags.is_empty() || vers.is_empty() {
        return;
    }
    u.fold_linked_copies();
    let _slots = crate::zone_alloc::slots();
    for &y in &flags {
        let h = u.promote_copies(y).guards_mut();
        for &v in &vers { insert_host(h, v); }
        if unsafe { (*tier_rec(&u.slots, y).add((TIER_PATCH / 8) as usize)).load(Ordering::Acquire) } != 0 {
            for &v in &vers {
                move_copy_ver(u, v);
            }
        }
    }
}

pub(super) fn guard_symbols(relocs: &[relax_backend::rir::RelocAt]) -> impl Iterator<Item = relax_backend::rir::Sym> + '_ {
    relocs.iter().filter_map(|r| match r.target { relax_backend::rir::Reloc::Sym(s) => Some(s), _ => None })
}

/// note_guard_reads for code about to be placed (a live session): the symbols its relocations name.
pub(super) fn note_code_guard_reads(u: &mut Unit, relocs: &[relax_backend::rir::RelocAt]) {
    if live_inline_guards(&u.prog.session.options) {
        note_guard_reads(u, guard_symbols(relocs));
    }
}

/// Code whose guards compare a copy version that moved this session (`syms`): it is never stored
/// on disk. A later session's version starts at 0 and reaches the value again while the code's
/// copies may be stale; code stored with every version at 0 reads the flags at the first move.
pub(crate) fn names_moved_copy_ver(u: &Unit, syms: impl Iterator<Item = relax_backend::rir::Sym>) -> bool {
    guard_reads(u, syms).1.iter().any(|&x| unsafe { (*tier_rec(&u.slots, x).add((TIER_COPY / 8) as usize)).load(Ordering::Acquire) } != 0)
}

/// Slots of key `key` count their calls (a count stub) and loops for O3: an instance that is not
/// a foreign fn, a closure, a sandbox twin of a base, an unverified-mode twin (SPEC-V: twins tier
/// up too, Unit::o3_allowed). Not shims and glue. (The startup image decides by the key's first
/// byte before it decodes: cache::KeyKind::counted.)
pub(crate) fn counted_key(u: &Unit, key: &FnKey) -> bool {
    match key {
        FnKey::Inst(d, _) => u.prog.def(*d).kind != DefKind::ForeignFn,
        FnKey::Closure(..) | FnKey::Plain(_) => true,
        FnKey::Sandbox(base) => *base != u32::MAX,
        FnKey::Ctfe(_) => false,
        FnKey::Shim(_) | FnKey::Glue(..) => false,
    }
}

/// The loop counter and rt_loop_hot symbols for the baseline / O1 / O2 code of slot `id` (unit
/// lock held): every slot whose calls the count stub counts, when O3 is on. None: its code counts
/// no loops (O3 off, a shim / glue / foreign fn, a naked fn).
pub(super) unsafe fn loop_syms(u: &Unit, id: u32) -> Option<(relax_backend::rir::Sym, relax_backend::rir::Sym)> {
    if u.tier1.is_none() || !counted_key(u, u.fns[id as usize].key()) || !loops_on() {
        return None;
    }
    Some((loop_counter_sym(u, id), loop_hot_sym(u)))
}

/// The symbol JIT code calls when a loop counter runs out: a trampoline that passes the calling
/// JIT frame's frame pointer as the second argument and jumps to rt_loop_hot (interned on first
/// use, also by a warm start's link: lower::intern_lazy_rt).
pub(crate) fn loop_hot_sym(u: &Unit) -> relax_backend::rir::Sym {
    // A cached body can carry loop counters into an auxiliary unit. Never
    // initialize the process trampoline with code that retires with it.
    if u.aux {
        return u.syms.intern(crate::syms::SymKind::Rt("loop_hot"), rt_aux_loop as *const () as usize as u64);
    }
    // no-codegen: rt_loop_hot itself with no frame pointer (an interpreted frame has no frame
    // record: its JIT callers are not charged)
    let at = *TRAMP.get_or_init(|| if u.prog.session.options.no_codegen { rt_loop_hot_no_fp as *const () as usize as u64 } else { u.emit_code(&loop_tramp(rt_loop_hot as *const () as usize as u64), "relax::loop_hot") });
    u.syms.intern(crate::syms::SymKind::Rt("loop_hot"), at)
}

rt_fn! {
/// Auxiliary loops have no PGO window. Refill the owning slot without
/// consulting the resident unit or enqueuing a bare slot number.
fn rt_aux_loop(counter: u64) {
    let _keep = os::proc::KeepLastError::new();
    // SAFETY: the JIT call pins the current unit and its slot records.
    unsafe {
        let Some(u) = cur_unit().as_ref().filter(|u| u.aux) else { return };
        let Some((id, TIER_LOOP)) = u.slots.find(3, counter) else { return };
        if (id as usize) < u.fns.len() { u.reset_pool_loop(id, true); }
    }
}
}

rt_fn! {
/// No-codegen mode's loop counter call (loop_hot_sym): rt_loop_hot with no frame to walk.
pub(super) fn rt_loop_hot_no_fp(counter: u64) {
    rt_loop_hot(counter, 0)
}
}

/// `mov x1, x29; ldr x16, 8; br x16; .quad target` (the literal at pc + 8 from the ldr)
#[cfg(target_arch = "aarch64")]
pub(super) fn loop_tramp(target: u64) -> Vec<u8> {
    let mut b = Vec::new();
    for w in [0xaa1d03e1u32, 0x58000050, 0xd61f0200] {
        b.extend_from_slice(&w.to_le_bytes());
    }
    b.extend_from_slice(&target.to_le_bytes());
    b
}

/// `mov rsi, rbp; movabs rax, target; jmp rax`
#[cfg(not(target_arch = "aarch64"))]
pub(super) fn loop_tramp(target: u64) -> Vec<u8> {
    let mut b = vec![0x48, 0x89, 0xee, 0x48, 0xb8];
    b.extend_from_slice(&target.to_le_bytes());
    b.extend_from_slice(&[0xff, 0xe0]);
    b
}

/// The code made from `cg` counts its loops (`lc`: loop_syms); `cg` is copied only if it has one.
pub(super) fn with_loop_counters<'a>(cg: std::borrow::Cow<'a, relax_backend::rir::Func>, lc: Option<(relax_backend::rir::Sym, relax_backend::rir::Sym)>) -> std::borrow::Cow<'a, relax_backend::rir::Func> {
    let Some((counter, helper)) = lc else { return cg };
    if cg.naked {
        return cg;
    }
    let header = relax_backend::profile::back_edge_targets(&cg);
    if !header.iter().any(|h| *h) {
        return cg;
    }
    let mut cg = cg;
    relax_backend::profile::loop_counters(cg.to_mut(), &header, counter, helper);
    cg
}

rt_fn! {
/// A slot's loop counter ran out (its baseline / O1 / O2 code, profile::loop_counters; no unit
/// lock): the count starts again, and the LOOP_CHUNK back edges' cost is taken from the slot's
/// budget, the counter the count stub takes its calls' cost from. The slot is queued at its next
/// call if the decayed cost is over the threshold then (rt_hot): without OSR the frame running the
/// loop finishes in the code it is in, so a function entered once (a loader's parse loop, an
/// event loop) is never built for its loops. The first time the loop makes its slot hot, the JIT
/// callers right under it are charged a threshold's cost each (loop_walk): a loop in a callee is
/// their loop too, and they queue at their next call.
pub(super) fn rt_loop_hot(counter: u64, fp: u64) {
    let _z = crate::zone_alloc::compiler();
    let _keep = os::proc::KeepLastError::new();
    let active = TIER_UNIT.load(Ordering::Acquire);
    // A deferred pool can execute before any slot starts tiering. Refill
    // its signed loop word even then, or every back edge reenters the host.
    let up = if active.is_null() { cur_unit() } else { active };
    // SAFETY: the JIT call keeps its unit and resident slot records alive.
    unsafe {
        let Some(u) = up.as_ref() else { return };
        if active.is_null() && !u.immutable_dispatch() { return; }
        let Some((id, TIER_LOOP)) = u.slots.find(3, counter) else { return };
        // A back edge in an older frame can overwrite the new body's first
        // budget during a promotion. Restore its idle state if that happens.
        if u.immutable_dispatch() && (id as usize) < u.fns.len() {
            let f = &u.fns[id as usize];
            if f.is_o3(Ordering::Acquire) || f.is_o3_baseline(Ordering::Acquire) && !pgo_on(&u.session.options) {
                u.reset_pool_loop(id, true);
                return;
            }
        }
        let Some(threshold) = u.tier1.as_ref().map(|t| t.threshold) else { return };
        let rec = tier_rec(&u.slots, id);
        let chunk = (threshold / LOOP_CHUNK_DIV).max(1);
        (*rec.add(8)).store(chunk, Ordering::Relaxed);
        if active.is_null() { return; }
        // a forked child on its way to exec decides no tier (forkexec.rs): its loop runs on
        #[cfg(unix)]
        if crate::forkexec::exec_child() {
            return;
        }
        let st = (*rec.add(3)).load(Ordering::Relaxed);
        if st == T_FINAL {
            // an earlier run parked the slot's code: its loops do not decide again. (Its O2 code
            // inlined callees, their loops counted as its own; its counted code, built without
            // inlining, measured only its own work: two toolpath stages fns were counted again and
            // parked again on each warm launch of a large app, holding the first warm one ~3 s from settling)
            if (*rec.add(5)).load(Ordering::Relaxed) & STORED_PARKED != 0 {
                return;
            }
            // a final slot's loop (SETTLE-TIER): word 4 is its last chunk's time, word 7 (the queue
            // rate, unused while final) the start of its run of chunks at the rate its O3 decision
            // needs (final_loop_chunk). A run that lasts: the loop turned hot, the slot counts again
            // (this chunk charged below); slower, or a burst, it stays final
            let now = tier_clock();
            let last = (*rec.add(4)).swap(now, Ordering::Relaxed);
            let start = (*rec.add(7)).load(Ordering::Relaxed);
            let (hot, run) = final_loop_chunk(last, start, now, chunk, PGO_DECIDES.load(Ordering::Relaxed));
            if run != start {
                (*rec.add(7)).store(run, Ordering::Relaxed);
            }
            if !hot { return; }
            if (*rec.add(2)).load(Ordering::Acquire) == 0 {
                note_pending_stub_unfinal(u, id);
                return;
            }
            if !settle_unfinal(u, id, threshold) {
                if (*rec.add(3)).load(Ordering::Acquire) == T_FINAL
                    && ((*rec.add(2)).load(Ordering::Acquire) == 0
                        || SlotWord::of(&u.slots, id).load(Ordering::Acquire) != (*rec.add(1)).load(Ordering::Acquire))
                {
                    note_pending_stub_unfinal(u, id);
                }
                return;
            }
            PGO_LOOP_UNFINALS.fetch_add(1, Ordering::Relaxed);
        } else if st == T_QUEUED {
            // queued and still looping in its baseline / O1 / O2 code: the cost goes on into the
            // record, so its heat (slot_heat) stays live while it waits and its O3 pick builds it
            tier_charge(rec, chunk);
            note_ui_path(rec);
            return;
        } else if st != T_COUNTING {
            return;
        }
        tier_charge(rec, chunk);
        note_ui_path(rec);
        let (now, wall) = tier_clocks();
        if (*rec.add(5)).load(Ordering::Acquire) & LOOP_HOT_AT != 0 {
            // its loop made it hot (word 7: when) and no call came since, which would have queued
            // it (rt_hot): one invocation runs the loop on. Past IN_LOOP_NS it is queued from in
            // here, its O3 build without a counted window (run_o3). (Only its next call would run
            // counted code, and a process that calls it once -- a frame's script VM run -- never
            // made that call: no build, nothing stored, and every warm launch ran it as the last.)
            // Cooled meanwhile (a slow loop): the check is recorded, and it counts on.
            if now.saturating_sub((*rec.add(7)).load(Ordering::Relaxed)) < IN_LOOP_NS {
                return;
            }
            match tier_check_from(rec, threshold, now, wall, true) {
                Some(rate) if u.hydrate.is_ready() => {
                    queue_counting(u, id, rec, Q_LOOP, rate);
                }
                // its O3 build needs the front: the monitor requests it, and the loop's next chunk
                // past it queues the slot
                Some(_) => u.hydrate.note_hot(),
                None => {
                    (*rec.add(5)).fetch_and(!LOOP_HOT_AT, Ordering::Relaxed);
                }
            }
            return;
        } else {
            if tier_cost_now(rec, threshold, now).0 < tier_bar(rec, threshold) {
                return;
            }
            (*rec.add(7)).store(now, Ordering::Relaxed);
            if (*rec.add(5)).fetch_or(LOOP_HOT_AT, Ordering::Release) & LOOP_CHARGED != 0 {
                return;
            }
        }
        // the code tables busy (an install): the callers go uncharged, and the slot's next hot loop
        // walks them
        let mut found = [0u32; LOOP_FRAMES];
        let Some(n) = loop_callers(u, fp, &mut found) else { return };
        if (*rec.add(5)).fetch_or(LOOP_CHARGED, Ordering::Relaxed) & LOOP_CHARGED != 0 {
            return;
        }
        if tier1_trace() {
            let mut at = id;
            for &c in &found[..n] {
                eprintln!("O3q loop #{}: caller {} (state {})", at, c, (*tier_rec(&u.slots, c).add(3)).load(Ordering::Relaxed));
                at = c;
            }
        }
        // SPEC-V: a frame calling a twin is that twin's caller (indirect and helper-lowered calls
        // leave no record at lowering): recorded, and if the twin is hot its caller is brought to
        // the base slot (twin_seen)
        let twin = |c: u32, callee: u32| {
            if matches!(*u.fns[callee as usize].key(), FnKey::Plain(_)) {
                twin_seen(u, c, callee);
            }
        };
        loop_walk(id, threshold, found[..n].iter().copied(), |c| tier_rec(&u.slots, c), twin);
    }
}
}

/// rt_loop_hot's JIT callers under the frame at `fp`, innermost first, into `out`: how many, None
/// when the code tables are busy. Frame records: [fp] = the caller's fp, [fp + 8] = the return
/// address into it; a frame that is not JIT code ends the walk before its fp is read. One try of
/// the tables' lock, let go before anything else runs: an app thread never waits here on an install
/// (`index_code` holding the lock, or waiting for it, which makes a read wait too), and asks for
/// nothing under it (a read held while another read waits behind a queued writer never ends: a
/// live session's app thread and its owner, 11-17).
pub(super) unsafe fn loop_callers(u: &Unit, mut fp: u64, out: &mut [u32; LOOP_FRAMES]) -> Option<usize> {
    let table = match u.code.try_read() {
        Ok(t) => t,
        Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => return None,
    };
    let mut n = 0;
    while n < LOOP_FRAMES && fp != 0 && fp % 8 == 0 {
        let Some(c) = table.slot_at(*((fp + 8) as *const u64)) else { break };
        out[n] = c;
        n += 1;
        let next = *(fp as *const u64);
        fp = if next <= fp { 0 } else { next };
    }
    Some(n)
}

/// rt_loop_hot's walk over the JIT callers under the loop that turned hot in slot `at`, innermost
/// first (a frame of the same slot, a recursion, is skipped). Each is shown to `twin` with the
/// slot it called. The first LOOP_CALLERS are charged a threshold's cost if they are counting, and
/// a lukewarm one in its counted window is credited (pgo_poll looks at its own work now); further
/// down neither, the walk goes on past them for `twin` alone. A slot that turned hot otherwise
/// ends the walk.
pub(super) unsafe fn loop_walk(mut at: u32, threshold: u64, callers: impl Iterator<Item = u32>, rec: impl Fn(u32) -> *const AtomicU64, mut twin: impl FnMut(u32, u32)) {
    let mut near = LOOP_CALLERS;
    for c in callers {
        if c == at {
            continue;
        }
        twin(c, at);
        let crec = rec(c);
        let st = (*crec.add(3)).load(Ordering::Relaxed);
        if st == T_QUEUED && !pgo_credit(c, near > 0) {
            break;
        }
        if st == T_COUNTING && near > 0 {
            tier_charge(crec, threshold);
            (*crec.add(5)).fetch_or(LOOP_CHARGED, Ordering::Relaxed);
        }
        near = near.saturating_sub(1);
        at = c;
    }
}

/// Per-slot record at `SlotTable::tier(slot)`: [cost budget, counted code, count stub, state,
/// last cost check (tier_clock), counted code bytes | flags, TIER_INBOX link (low 32 bits) | queue
/// reason Q_* (high 32 bits), cost rate at queueing (counting with LOOP_HOT_AT: when its own loop
/// made it hot), loop counter, decayed cost at the last check]
/// (read by JIT code, rt_hot and rt_loop_hot without the lock), patch flag (a live session: 1 once a
/// patch replaced the slot's body; the guards of its inlined copies read it), copy version (a live
/// session: moves each time a patch sets a flag the slot's code reads; the guards in its code
/// read it before their flags, copy_ver), the last cost check's wall time (wall_ns: tier_check's
/// rate is the cost spent over the wall time it took), and the warm confirmation window's
/// wall_ns anchor (word 13). The budget (signed) is what the
/// count stub takes each call's weight from (call_weight) and rt_loop_hot each LOOP_CHUNK back
/// edges' cost from; at or below 0 the next call goes to rt_hot, which decays the cost seen so far,
/// adds what was spent since and either queues the slot (tier_check) or refills the budget. The
/// loop counter is the word the slot's own baseline / O1 / O2 code decrements per loop iteration
/// (profile::loop_counters).
pub(super) const TIER_REC: usize = 112;

/// the loop counter's offset in the tier record (word 8)
pub(super) const TIER_LOOP: u64 = 64;

/// the patch flag's offset in the tier record (word 10)
pub(super) const TIER_PATCH: u64 = 80;

/// a patch flag symbol's offset from its slot's loop counter symbol (both `SymKind::TierRec`)
pub(crate) const PATCH_FLAG_OFF: i64 = (TIER_PATCH - TIER_LOOP) as i64;

/// the copy version's offset in the tier record (word 11)
pub(super) const TIER_COPY: u64 = 88;

/// a copy version symbol's offset from its slot's loop counter symbol
pub(crate) const COPY_VER_OFF: i64 = (TIER_COPY - TIER_LOOP) as i64;

/// Cost units: a back edge is 1, a call CALL_COST plus its code's size (call_weight). The O3
/// threshold is RELAX_O3_CALLS (default 2000) x O3_CALL_UNITS = 40000 units, which a loop
/// reaches in 40000 back edges (HotSpot's C2 Tier4BackEdgeThreshold, as before) and a tiny fn in
/// 4000 calls: at 20 per call (the old windows' 2000 calls) a cold Calculator built 2x the O3 code
/// after its first present, mostly core generics (RefCell::borrow, Vec::new, slice::end_of) that
/// their O3 callers inline anyway.
pub(super) const O3_CALL_UNITS: u64 = 20;

pub(super) const CALL_COST: u64 = 10;

/// a call's weight grows by one unit per this many bytes of the counted code beyond CALL_COST's
/// (an estimate of its straight-line work: bigger bodies cost more per call). Race A/B (a Linux node, warm,
/// 1 s half-life, tier-up installs vs 1404 at the old call windows): 8 -> 2153, 32 -> 1986
/// (Hud::draw_walk, 14 KB at 60 calls/s, right at the threshold), 128 -> 1530 (it stays below O3).
/// At 16 and the ln 2 s half-life Hud::draw_walk clears the threshold by 1.36x.
pub(super) const WEIGHT_BYTES: u64 = 16;

/// ... up to this (16 KB of code): at the default threshold a fn needs at least ~40 calls/s to tier
/// up by its calls, a 60 Hz one ~10 KB of baseline code (the race's Hud::draw_walk: 14 KB), and one
/// call of a huge startup fn is never enough
pub(super) const MAX_WEIGHT: u64 = 1024;

/// The cost seen decays exponentially with this half-life: code tiers up when its cost rate keeps
/// the decayed sum over the threshold. The threshold is the rate (RELAX_O3_CALLS x
/// O3_CALL_UNITS per second: 4000 tiny calls/s, 2000 of a ~160-byte fn, or 40000 back edges/s, the
/// old windows' rates) times half-life / ln 2, the sum a steady rate converges on: a fn must keep
/// its rate for about a half-life or two. A 60 Hz fn of weight 667 or more (~10 KB) gets there (the
/// race's Hud::draw_walk, 894, in ~4 s); a startup burst of a few seconds of frames does not (a
/// cold Calculator built hal_intake, fb_draw, fb_vec_texture -- 20-50 KB, 0.1-0.3 s builds each --
/// from its first frames at a 0.7 s half-life). Idle code decays to nothing. Decay is applied
/// lazily at each check: no timer, no thread, no work while the program does not call the slot.
pub(super) const COST_HALF_LIFE_NS: f64 = 2e9;

/// rt_loop_hot takes the cost of this many back edges (threshold / LOOP_CHUNK_DIV) at once: fine
/// enough that a loop under the threshold rate never adds up to it in one chunk
pub(super) const LOOP_CHUNK_DIV: u64 = 4;

/// A check that stays under the threshold refills the budget with what is left to it, at least
/// threshold / REFILL_DIV: lukewarm code checks a few times per threshold's worth of cost
pub(super) const REFILL_DIV: u64 = 8;

/// A hot loop queues the JIT callers right under it with it (rt_loop_hot), this many: a loop in a
/// callee is its callers' loop too, and their O3 builds inline it (llm_host: a generic collect's
/// loop under f32_bytes_to_vec under the decode step, all entered rarely). Each is charged a
/// threshold's cost: its next call queues it. Further down the counted builds were waste: in a
/// cold plate run the callers three and more frames down took ~200 counted builds (2.9 s of CPU),
/// one in twelve showing work of its own, nearly all of those with a hot loop of their own; the
/// second caller down still one in four (the first: one in three)
pub(super) const LOOP_CALLERS: usize = 2;

/// ... and the walk goes on past them up to the first one queued already and at most this many
/// frames, for SPEC-V's twin callers (twin_seen)
pub(super) const LOOP_FRAMES: usize = 64;

/// The threshold's cost reached within this: hot without the counted window's evidence of work
/// (rt_hot's rate is the cost spent since the last check per second)
pub(super) const CALL_FAST_NS: u64 = 10_000_000;

/// Counted code at most this big tiers up on its cost rate alone, with no counted evidence of work
/// (a 12-byte `as_ptr` shows little, and a O1 kernel calling it then stayed 6x rustc --
/// bench_rt rc_refcell); its build is cheap either way
pub(super) const SMALL_CODE: u64 = 256;

/// Tier record word 5: a hot loop under the slot already charged its callers (rt_loop_hot)
pub(super) const LOOP_CHARGED: u64 = 1 << 62;

/// Tier record word 5 of a counting slot: its own loop found its cost at the threshold (word 7:
/// when; rt_loop_hot) and no call came since. Cleared by its next call (rt_hot) and when it counts
/// from nothing (tier_count_fresh); kept when the loop queues it, which tells run_o3 so.
pub(super) const LOOP_HOT_AT: u64 = 1 << 59;

/// A counting slot whose own loop has kept it hot this long with no call (LOOP_HOT_AT) is queued
/// from inside that loop (rt_loop_hot). A slot called again within it is queued by that call, and
/// its counted window shows its calls; one whose single invocation loops longer than a counted
/// window (PGO_MS) would show at best a slice of one invocation, from its next call. (30 ms: a
/// startup loop -- a mesh, a font, a script VM run -- entered once gets its O3 build while it
/// still runs, not a quarter second on.)
pub(super) const IN_LOOP_NS: u64 = 30_000_000;

/// The JIT's compile jobs running now on its pool workers (ahead, O2, O3, spec / reach, check; not
/// the tick) and its demand compiles: atomics only, read by the background type check's spare-core
/// admission (typeck_bg::admit_with).
pub(crate) fn active_compile_jobs_approx() -> usize {
    let r = queue::running();
    r[0] + r[1] + r[2] + r[3] + r[5] + DEMAND_COMPILES.load(Ordering::Relaxed) as usize
}

/// A body's shape, read off its RIR before its O3 build (classify_static_heat): what decides
/// whether its O3 build may go ahead without a counted build (DIRECT-O3, run_o3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct StaticHeat {
    /// the deepest loop nest of its reachable, non-cold blocks (0..=3)
    pub max_loop_depth: u8,
    /// the extra ways its conditional branches and switches go: each with at least two non-cold
    /// targets adds its non-cold targets less one (a branch 1, a four-arm switch 3); loop latches
    /// (an edge back to the header of a loop holding the block) aside
    pub branch_entropy: u8,
    /// its calls through a pointer (Callee::Indirect, CIndirect): their targets want the counted
    /// build's inline caches
    pub indirect_calls: u8,
    /// its reachable blocks off the panic and unwind paths (at most 255)
    pub non_cold_blocks: u8,
}

impl StaticHeat {
    /// A straight-line body or one small loop kernel, no indirect call: its counted build would
    /// show nothing its structure does not (DIRECT-O3).
    pub(super) fn direct_o3(&self) -> bool {
        self.indirect_calls == 0 && self.branch_entropy <= 1 && self.non_cold_blocks <= 16
    }
}

/// (reachable, cold: a panic / unwind path, loop depth) per block of `f`.
fn block_shape(f: &relax_backend::rir::Func) -> (Vec<bool>, Vec<bool>, Vec<u32>) {
    let reach = relax_backend::regalloc::reachable(f);
    let cold = relax_backend::dom::cold_blocks(f, &reach);
    let depth = relax_backend::regalloc::loop_depths(f, &reach);
    (reach, cold, depth)
}

/// `f`'s StaticHeat: one walk of its blocks and instructions (and the loop and cold-path walks
/// those take, linear too).
pub(super) fn classify_static_heat(f: &relax_backend::rir::Func) -> StaticHeat {
    use relax_backend::rir::{Callee, Inst, Term};
    let mut h = StaticHeat { max_loop_depth: 0, branch_entropy: 0, indirect_calls: 0, non_cold_blocks: 0 };
    if f.blocks.is_empty() {
        return h;
    }
    let (reach, cold, depth) = block_shape(f);
    let header = relax_backend::profile::back_edge_targets(f);
    let sat = |x: &mut u8| *x = x.saturating_add(1);
    for (b, blk) in f.blocks.iter().enumerate() {
        if !reach[b] {
            continue;
        }
        for inst in &blk.insts {
            if matches!(inst, Inst::Call(Callee::Indirect(_) | Callee::CIndirect(..), _, _)) {
                sat(&mut h.indirect_calls);
            }
        }
        if cold[b] {
            continue;
        }
        sat(&mut h.non_cold_blocks);
        h.max_loop_depth = h.max_loop_depth.max(depth[b].min(3) as u8);
        if !matches!(blk.term, Term::Branch(..) | Term::BranchCmp(..) | Term::Switch(..)) {
            continue;
        }
        let mut warm = 0;
        let mut latch = false;
        for t in blk.term.succs() {
            let t = t as usize;
            if cold[t] {
                continue;
            }
            warm += 1;
            latch |= header[t] && depth[t] > 0 && depth[b] >= depth[t];
        }
        if warm >= 2 && !latch {
            h.branch_entropy = h.branch_entropy.saturating_add((warm - 1).min(255) as u8);
        }
    }
    h
}

/// Block counts from `f`'s structure for a DIRECT-O3 build (no counted build ran): its entry 1, its
/// loops' blocks 100, its panic and unwind paths (and unreachable blocks) 0, the rest 1. They make
/// the build a counted root as a PGO build is (profile::has_counts, hot_root's inlining room), with
/// its loops a hundred times its straight-line code.
pub(super) fn static_heat_counts(f: &relax_backend::rir::Func) -> Vec<f32> {
    let (reach, cold, depth) = block_shape(f);
    (0..f.blocks.len())
        .map(|b| if b == 0 { 1.0 } else if !reach[b] || cold[b] { 0.0 } else if depth[b] > 0 { 100.0 } else { 1.0 })
        .collect()
}

/// Tier record word 5: when its counted code was installed the slot called no other slot whose
/// O3 build was still to come (queued or counting, not O3: counted_build) and no slot through a
/// pointer. Its O3 entry ranks one heat doubling up (callee-first, jit_queue `key`): among entries
/// within 2x of each other's heat the callees are built before their callers, whose builds then
/// inline their O3 bodies instead of being rebuilt for them.
pub(super) const CALLEE_LEAF: u64 = 1 << 52;

/// Whether `rir` (slot `id`'s body) waits on no callee's O3 build now (CALLEE_LEAF): no indirect
/// call, and each other slot it calls directly is at O3 or not queued for it. (Owner, unit lock.)
pub(super) unsafe fn callee_leaf(u: &Unit, id: u32, rir: &relax_backend::rir::Func) -> bool {
    use relax_backend::rir::{Callee, Inst};
    for blk in &rir.blocks {
        for inst in &blk.insts {
            let c = match inst {
                Inst::Call(Callee::Fn(c) | Callee::CFn(c, _), _, _) => *c,
                Inst::Call(Callee::Indirect(_) | Callee::CIndirect(..), _, _) => return false,
                _ => continue,
            };
            if c == id || c as usize >= u.fns.len() || u.fns[c as usize].is_o3(Ordering::Relaxed) {
                continue;
            }
            if (*tier_rec(&u.slots, c).add(3)).load(Ordering::Relaxed) == T_QUEUED {
                return false;
            }
        }
    }
    true
}

/// Tier record word 5: the program's main (UI) thread ran the slot's counted calls or loops
/// (rt_hot, rt_loop_hot): read with its heat (HeatNow)
pub(super) const UI_PATH: u64 = 1 << 61;

/// Marks the slot of record `rec` as on the UI thread's path when the calling thread is the
/// program's main thread (atomics only; one load once marked).
#[inline]
pub(super) unsafe fn note_ui_path(rec: *const AtomicU64) {
    let main = MAIN_TID.load(Ordering::Relaxed);
    if main != 0 && (*rec.add(5)).load(Ordering::Relaxed) & UI_PATH == 0 && os::thread::current() == main {
        (*rec.add(5)).fetch_or(UI_PATH, Ordering::Relaxed);
    }
}

// ---- execution heat now
//
// A slot's heat is the decayed cost of its counted calls and loops (tier_cost_now, the O3
// threshold's units): live while its count stub counts, and, once queued, from that stub (it
// stays until the build), its loop counters (rt_loop_hot) and its counted code's block counts
// (profiled_heat), which keep charging the record until O3 code without counters replaces it. So a
// loop that 15 threads run now reads hotter than startup code that was hot once. Read by makepad
// inspect `jit queue` and the O3 pick (o3_pick_cold); the
// compile queues' hot-first order (HotSpot's CompileBroker picks by event rate the same way) keys
// on it.

/// a queued slot's record is folded (decayed cost stored, budget refilled) at most this often:
/// the cost it charges since is then spread over a short span (tier_cost_now)
pub(super) const HEAT_FOLD_NS: u64 = 250_000_000;

/// Slot `id`'s execution heat now (cost units, the O3 threshold's scale): its record's decayed cost
/// while it is counted or queued, 0 otherwise (final, not armed). A queued slot's record is folded
/// here (its cost check, as rt_hot's under the threshold): its stub, loop counters and counted code
/// charge it then, so the fold races their budget decrements (an estimate either way).
pub(super) unsafe fn slot_heat(u: &Unit, id: u32, threshold: u64, now: u64, wall: u64) -> (u64, bool) {
    // (`now`: tier_clock, the records' clock; `wall`: wall_ns, word 12)
    if id as usize >= u.fns.len() {
        return (0, false);
    }
    let rec = tier_rec(&u.slots, id);
    let ui = (*rec.add(5)).load(Ordering::Relaxed) & UI_PATH != 0;
    match (*rec.add(3)).load(Ordering::Acquire) {
        T_COUNTING | T_REARMING => (tier_cost_now(rec, threshold, now).0, ui),
        T_QUEUED => {
            let (cost, _) = tier_cost_now(rec, threshold, now);
            if now.saturating_sub((*rec.add(4)).load(Ordering::Relaxed)) >= HEAT_FOLD_NS {
                tier_record_check(rec, threshold, cost, now, wall);
            }
            (cost, ui)
        }
        st if st >= T_TRANSIENT_MIN => (tier_cost_now(rec, threshold, now).0, ui),
        _ => (0, ui),
    }
}

/// The live unit and its O3 threshold, for heat reads (None: no tiering unit).
pub(super) fn heat_unit() -> Option<(&'static Unit, u64)> {
    let up = TIER_UNIT.load(Ordering::Acquire);
    if up.is_null() {
        return None;
    }
    let u = unsafe { &*up };
    u.tier1.as_ref().map(|t| (u, t.threshold))
}

/// One scan's clocks: wall_ns (queue ages) and tier_clock (the records' heat).
#[derive(Clone, Copy)]
pub(super) struct HeatNow {
    pub(super) hu: Option<(&'static Unit, u64)>,
    pub(super) wall: u64,
    pub(super) tier: u64,
}

impl HeatNow {
    pub(super) fn take() -> Self {
        let (tier, wall) = tier_clocks();
        HeatNow { hu: heat_unit(), wall, tier }
    }

    /// An O3 queue entry's place among the others: its heat, and the time it waited.
    pub(super) fn tier_key(&self, e: &queue::TierEntry) -> u64 {
        let (heat, ui) = self.tier_heat(e);
        queue::heat_key(heat, ui, self.wall.saturating_sub(e.2), self.insts(0, e.0))
    }

    /// An O3 queue entry's heat and UI mark. A slot queued by its loops or its counted window
    /// charges its record until the build (its loop counters, its counted code: profiled_heat), so
    /// that heat is live: code that stopped running sinks. One queued by its calls (its count stub
    /// out of the slot while it waits), a retier or a marked slot has the rate it was queued at
    /// too, as the cost it is worth (rate_cost).
    pub(super) fn tier_heat(&self, e: &queue::TierEntry) -> (u64, bool) {
        let (heat, ui) = self.heat(0, e.0);
        if matches!(e.1, Q_LOOP | Q_PROFILED) { (heat, ui) } else { (heat.max(rate_cost(e.1, e.3)), ui) }
    }

    /// Roughly how many instructions a build of slot `id` compiles (its counting code's bytes / 4;
    /// 0 unknown), `unit` as in `heat`.
    pub(super) fn insts(&self, unit: usize, id: u32) -> u64 {
        match self.hu {
            Some((u, _)) if (unit == 0 || unit == u as *const Unit as usize) && (id as usize) < u.fns.len() => unsafe { ((*tier_rec(&u.slots, id).add(5)).load(Ordering::Relaxed) & CODE_BYTES) / 4 },
            _ => 0,
        }
    }

    /// Slot `id` of the tiering unit waits on no hot callee's O3 build (CALLEE_LEAF).
    pub(super) fn leaf(&self, id: u32) -> bool {
        match self.hu {
            Some((u, _)) if (id as usize) < u.fns.len() => unsafe { (*tier_rec(&u.slots, id).add(5)).load(Ordering::Relaxed) & CALLEE_LEAF != 0 },
            _ => false,
        }
    }

    /// Slot `id`'s heat and UI mark (`unit` 0: the tiering unit; another unit's slot: none).
    pub(super) fn heat(&self, unit: usize, id: u32) -> (u64, bool) {
        match self.hu {
            Some((u, th)) if unit == 0 || unit == u as *const Unit as usize => unsafe { slot_heat(u, id, th, self.tier, self.wall) },
            _ => (0, false),
        }
    }
}

/// A queued rate in cost units per second: a counted window's (Q_PROFILED: RIR instructions per
/// second) at WORK_PER_UNIT, as profiled_heat charges its work.
pub(super) fn rate_units(why: u8, rate: u64) -> u64 {
    if why == Q_PROFILED { rate / WORK_PER_UNIT } else { rate }
}

/// A queued rate as cost units, the heat's scale: a steady rate r converges on r x half-life / ln 2.
pub(super) fn rate_cost(why: u8, rate: u64) -> u64 {
    (rate_units(why, rate) as f64 * COST_HALF_LIFE_NS / 1e9 / std::f64::consts::LN_2) as u64
}

/// An O2 queue entry's time for a hot slot's build (o2_enqueue_front: first among the O2 builds)
pub(super) const O2_FRONT_AT: u64 = 0;

/// The O3 threshold for RELAX_O3_CALLS = `calls`: the cost a steady rate of `calls` x
/// O3_CALL_UNITS per second converges on (COST_HALF_LIFE_NS).
pub(super) fn tier_threshold(calls: u64) -> u64 {
    ((calls.saturating_mul(O3_CALL_UNITS) as f64 * COST_HALF_LIFE_NS / 1e9 / std::f64::consts::LN_2) as u64).max(1)
}

/// The count stub's per-call weight for counted code of `bytes` bytes.
pub(super) fn call_weight(bytes: u64) -> u32 {
    (CALL_COST + bytes / WEIGHT_BYTES).min(MAX_WEIGHT) as u32
}

/// What a check refills the budget with, after a decayed cost of `cost`.
pub(super) fn tier_refill(threshold: u64, cost: u64) -> u64 {
    threshold.saturating_sub(cost).max(threshold / REFILL_DIV).max(1)
}

/// `cost` decayed over `dt` ns.
pub(super) fn cost_decay(cost: u64, dt: u64) -> u64 {
    if cost == 0 || dt == 0 {
        return cost;
    }
    (cost as f64 * (-(dt as f64) / COST_HALF_LIFE_NS).exp2()) as u64
}

/// `spent` cost that came evenly over the last `dt` ns, decayed as it came: spent x (1 - 2^-x) /
/// (x ln 2) with x = dt / half-life. A steady rate r then converges on r x half-life / ln 2, and a
/// burst (dt ~ 0) counts in full.
pub(super) fn cost_spread(spent: u64, dt: u64) -> u64 {
    let x = dt as f64 / COST_HALF_LIFE_NS;
    if x < 1e-6 {
        return spent;
    }
    (spent as f64 * (1.0 - (-x).exp2()) / (x * std::f64::consts::LN_2)) as u64
}

/// Slot record `rec`'s cost now: the decayed cost of its last check plus what was spent since,
/// decayed as it came (unit-lock free; a racing check makes it an estimate, which is all it is).
/// Returns (cost, spent since the last check).
pub(super) unsafe fn tier_cost_now(rec: *const AtomicU64, threshold: u64, now: u64) -> (u64, u64) {
    // (the cost before the budget: tier_record_check stores them the other way round, so a cost
    // read here comes with the budget refilled for it or a later one, never the spent one before)
    let last = (*rec.add(9)).load(Ordering::Acquire);
    let left = (*rec).load(Ordering::Relaxed) as i64;
    let spent = (tier_refill(threshold, last) as i64).saturating_sub(left).max(0) as u64;
    let dt = now.saturating_sub((*rec.add(4)).load(Ordering::Relaxed));
    (cost_decay(last, dt).saturating_add(cost_spread(spent, dt)), spent)
}

/// A check's record, decayed cost `cost` at `now` (tier_clock) and `wall` (wall_ns). No lock (rule
/// I-CALL), so the words go in the order racing readers need: the budget refilled first, then the
/// cost (tier_cost_now reads it first: a new cost never meets the spent budget it replaced, which
/// read as the whole refill spent at once, over the threshold), the tier clock, and the wall time
/// last (tier_check reads it first: a newer one is a racing check's, and its record stands).
pub(super) unsafe fn tier_record_check(rec: *const AtomicU64, threshold: u64, cost: u64, now: u64, wall: u64) {
    (*rec).store(tier_refill(threshold, cost), Ordering::Relaxed);
    (*rec.add(9)).store(cost, Ordering::Release);
    (*rec.add(4)).store(now, Ordering::Relaxed);
    (*rec.add(12)).store(wall, Ordering::Release);
}

/// A slot's counting starts (again) from nothing at `now` (tier_clock; `wall`: wall_ns).
pub(super) unsafe fn tier_count_fresh(rec: *const AtomicU64, threshold: u64, now: u64, wall: u64) {
    (*rec.add(13)).store(wall, Ordering::Release);
    tier_record_check(rec, threshold, 0, now, wall);
    (*rec.add(5)).fetch_and(!LOOP_HOT_AT, Ordering::Relaxed);
}

/// A settle checkpoint checks the same record as the slot's next call.
pub(super) unsafe fn tier_check(rec: *const AtomicU64, threshold: u64, now: u64, wall: u64) -> Option<u64> {
    tier_check_from(rec, threshold, now, wall, false)
}

/// Minimum wall time between accepted call-heat confirmations after startup.
pub(super) const WARM_CONFIRM_WINDOW_NS: u64 = 350_000_000;

/// rt_hot's decision for a counting slot whose budget ran out: its cost now (decayed + spent since
/// the last check, on the tier clock `now`). Over the threshold: Some(rate = the cost spent since
/// the last check per second of wall time, `wall`). Under it: the check is recorded (decayed cost,
/// both times, refilled budget) and None. The rate only orders the queue: on tier_clock, which
/// stands while any thread's demand compile is open, a cold load's checks came microseconds apart
/// and its rates were the cost spent times 1e9 (1e12 and more against a threshold rate of 4e4/s).
/// A check whose wall time is not after the record's last check is a stale one (another thread's
/// check, or a settle checkpoint's, landed after this one read its clocks): skipped, None, the
/// newer record left as it is. Measured against that record, its cost came in no time: with wall
/// time, a cold load still queued a few slots at 7e10 to 4e12 units/s.
pub(super) unsafe fn tier_check_from(rec: *const AtomicU64, threshold: u64, now: u64, wall: u64, from_loop: bool) -> Option<u64> {
    let w5 = &*rec.add(5);
    // A reader that sees the last confirmation consumed must also see its reset cost.
    let flags = w5.load(Ordering::Acquire);
    let last = (*rec.add(12)).load(Ordering::Acquire);
    if last >= wall {
        return None;
    }
    let (cost, spent) = tier_cost_now(rec, threshold, now);
    let bar = tier_bar(rec, threshold);
    if cost >= bar {
        if !from_loop && flags & WARM_CONFIRM_MASK != 0 {
            let confirm = &*rec.add(13);
            if !past_startup() {
                w5.fetch_and(!LOOP_CHARGED, Ordering::Relaxed);
                if confirm.fetch_max(wall, Ordering::AcqRel) < wall {
                    tier_record_check(rec, threshold, 0, now, wall);
                }
                return None;
            }
            let prev = confirm.load(Ordering::Acquire);
            let anchor = prev.max(FIRST_PRESENT_NS.load(Ordering::Acquire));
            if wall.saturating_sub(anchor) < WARM_CONFIRM_WINDOW_NS {
                w5.fetch_and(!LOOP_CHARGED, Ordering::Relaxed);
                if prev < wall {
                    tier_record_check(rec, threshold, bar.saturating_sub(1), now, wall);
                }
                return None;
            }
            // One winner per window. Publish the fresh cost before decrementing the flags.
            if confirm.compare_exchange(prev, wall, Ordering::AcqRel, Ordering::Acquire).is_err() { return None; }
            tier_record_check(rec, threshold, 0, now, wall);
            let mut cur = w5.load(Ordering::Relaxed);
            loop {
                let rem = (cur & WARM_CONFIRM_MASK) >> WARM_CONFIRM_SHIFT;
                if rem == 0 { break; }
                let next = (cur & !(WARM_CONFIRM_MASK | LOOP_CHARGED)) | ((rem - 1) << WARM_CONFIRM_SHIFT);
                match w5.compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire) {
                    Ok(_) => break,
                    Err(actual) => cur = actual,
                }
            }
            return None;
        }
        // a stored decision's recount that rose to its bar: the decision is this run's again
        if w5.load(Ordering::Relaxed) & STORED_RECOUNT != 0
            && w5.fetch_and(!(STORED_RECOUNT | STORED_FINAL), Ordering::Relaxed) & STORED_RECOUNT != 0
        {
            RECOUNTS[1].fetch_add(1, Ordering::Relaxed);
        }
        return Some(((spent as u128 * 1_000_000_000 / (wall - last) as u128).min(u64::MAX as u128)) as u64);
    }
    tier_record_check(rec, threshold, cost, now, wall);
    None
}

/// A stored decision's recount uses STORED_RISE thresholds.
/// Under the bar a check records the cost; over the threshold the budget
/// refills threshold / REFILL_DIV (tier_refill), so such a recount checks often.
pub(super) unsafe fn tier_bar(rec: *const AtomicU64, threshold: u64) -> u64 {
    if (*rec.add(5)).load(Ordering::Relaxed) & STORED_RECOUNT != 0 {
        threshold.saturating_mul(STORED_RISE)
    } else {
        threshold
    }
}

/// Charges `cost` to a counting slot's budget (rt_loop_hot): its next call checks it.
pub(super) unsafe fn tier_charge(rec: *const AtomicU64, cost: u64) {
    (*rec).fetch_sub(cost, Ordering::Relaxed);
}
