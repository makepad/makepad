//! Which slots' code holds an inlined copy of a slot's body: a live patch of it rebuilds them.

use super::*;

/// Retire a replaced body as an inline candidate. Reload rebuilds the hosts that hold a copy of
/// it for their next entry; a frame already running in one finishes on the old code.
pub(crate) fn mark_patched(u: &mut Unit, id: u32) {
    u.finish_link_walk();
    if !u.fns[id as usize].swap_patched(true, Ordering::Relaxed) { u.patched_slots += 1; }
}

/// Keep the reverse lists sorted for lookup by host.
fn insert_host(hosts: &mut Vec<u32>, host: u32) {
    if hosts.last().is_none_or(|&last| last < host) {
        hosts.push(host);
    } else if let Err(k) = hosts.binary_search(&host) {
        hosts.insert(k, host);
    }
}

/// Code of slot `host` holds a copy of slot `c`'s body (its build inlined it): a live patch of `c`
/// builds `host` again (reload: `inlined_into`). (Unit lock held, before the code can run.)
pub(crate) fn note_inlined_copy(u: &mut Unit, c: u32, host: u32) {
    let _slots = crate::zone_alloc::slots();
    note_inlined_copy_fast(u, c, host);
}

/// The caller holds the slot allocation guard.
pub(super) fn note_inlined_copy_fast(u: &mut Unit, c: u32, host: u32) {
    u.fold_linked_copies();
    u.mark_copy(c);
    insert_host(u.promote_copies(c), host);
}

/// Image placement has exclusive access to all histories. A warm link can re-enter
/// the owner (a static initializer), so keep out-of-order edges private until finish.
pub(super) enum PrelinkCopyBatch {
    Image { dirty: Vec<u32>, bits: Vec<u64> },
    Turn(Vec<(u32, u32)>),
}

impl PrelinkCopyBatch {
    pub(super) fn new(u: &Unit) -> Self {
        Self::Image { dirty: Vec::new(), bits: vec![0; u.fns.len().div_ceil(64)] }
    }

    /// The slot table can grow during lookup. Touch only this turn's callees.
    pub(super) fn for_turn() -> Self { Self::Turn(Vec::new()) }

    pub(super) fn note_inlined_copy(&mut self, u: &mut Unit, c: u32, host: u32) {
        u.fold_linked_copies();
        u.mark_copy(c);
        self.push(u.promote_copies(c), c, host);
    }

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

    pub(super) fn finish(&mut self, u: &mut Unit) {
        match self {
            Self::Image { dirty, .. } => for &c in dirty.iter() {
                let v = u.promote_copies(c);
                v.sort_unstable();
                v.dedup();
            },
            Self::Turn(pending) => {
                pending.sort_unstable();
                pending.dedup();
                pending.retain(|&(c, h)| u.promote_copies(c).binary_search(&h).is_err());
                for edges in pending.chunk_by(|a, b| a.0 == b.0) {
                    let v = u.promote_copies(edges[0].0);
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

    /// What `note_inlined_copy` followed by `finish` do for a whole batch, on `shards` workers:
    /// `inlined[chunk][shard]` holds the (callee, host) edges of chunk `chunk` of the batch, in
    /// batch order, scattered by `callee % shards`. Worker `shard` takes its callees' edges, chunk
    /// after chunk, and sorts and dedups the host lists it pushed out of order. The lists end as
    /// `finish` leaves them: sorted, without duplicates, the same set.
    ///
    /// SAFETY: the owner holds the unit exclusively (before the program starts) and waits; every
    /// edge of shard `s` names a slot `id` below `u.fns.len()` with `id % shards == s`, so no two
    /// workers write one entry, and a worker reads no other entry.
    pub(super) unsafe fn apply_sharded(mut self, u: &mut Unit, inlined: &[Vec<Vec<(u32, u32)>>], shards: usize) {
        fn push(hosts: &mut Vec<u32>, host: u32) -> bool {
            let mut dirty = false;
            if let Some(&last) = hosts.last() {
                if last == host { return false; }
                dirty = last > host;
            }
            hosts.push(host);
            dirty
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
                    let mut dirty = Vec::new();
                    for chunk in inlined {
                        for &(c, host) in &chunk[shard] {
                            debug_assert!((c as usize) < u.fns.len(), "an edge names a slot of this unit");
                            u.has_copies[c as usize].store(true, Ordering::Relaxed);
                            let hosts = (*u.fns.element_ptr(c as usize)).meta_mut().history.get_or_insert_with(Default::default).promote(&u.copy_index, c);
                            if push(hosts, host) { dirty.push(c); }
                        }
                    }
                    dirty.sort_unstable();
                    dirty.dedup();
                    for c in dirty {
                        let hosts = (*u.fns.element_ptr(c as usize)).meta_mut().history.as_mut().unwrap().promote(&u.copy_index, c);
                        hosts.sort_unstable();
                        hosts.dedup();
                    }
                });
            }
        });
        // (anything noted through the batch before: as finish)
        self.finish(u);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prelink_copy_batch_matches_sequential_sorted_dedup_invariant() {
        isolated_test!(prelink_copy_batch_matches_sequential_sorted_dedup_invariant);
        let dir = std::env::temp_dir().join(format!("relax-copy-batch-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("app.rs"), "#![no_std] fn copied() {} fn other() {} fn host<T>(x: T) -> T { x }").unwrap();
        let (mut u, krates) = crate::cache::tests::unit_over(&dir, &[("app", &[])]);
        let id = |name| crate::cache::tests::slot(&u, krates["app"], name);
        let (copied, other) = (id("copied"), id("other"));
        let host = (0..u.prog.defs.len() as u32).map(DefId).find(|&d| u.prog.name(d) == "host").unwrap();
        let hosts: Vec<_> = (1..=500).map(|len| {
            let tys = &u.tcx.tys;
            u.fn_id(FnKey::Inst(host, vec![tys.mk_array(tys.u8_, tys.const_usize(len))]))
        }).collect();
        assert!(hosts.windows(2).all(|w| w[0] < w[1]));
        let pairs = hosts.iter().rev().chain(hosts.iter()).map(|&h| (copied, h))
            .chain([(other, hosts[3]), (other, hosts[0]), (copied, copied)]);
        let snapshot = |u: &Unit| (0..u.fns.len()).map(|i| u.copies_of(i as u32).into_owned()).collect::<Vec<_>>();
        let _slots = crate::zone_alloc::slots();
        for (c, h) in pairs.clone() { note_inlined_copy_fast(&mut u, c, h); }
        let expected = snapshot(&u);
        for mut batch in [PrelinkCopyBatch::new(&u), PrelinkCopyBatch::for_turn()] {
            for i in 0..u.fns.len() {
                u.fns[i].meta_mut().history = None;
                if let Some(bit) = u.has_copies.get(i) { bit.store(false, Ordering::Relaxed); }
            }
            for (c, h) in pairs.clone() { batch.note_inlined_copy(&mut u, c, h); }
            if matches!(batch, PrelinkCopyBatch::Turn(_)) {
                // A nested install sees sorted lists and can insert an edge
                // the outer turn still has pending.
                for hosts in snapshot(&u) { assert!(hosts.windows(2).all(|w| w[0] < w[1])); }
                note_inlined_copy_fast(&mut u, copied, hosts[250]);
            }
            batch.finish(&mut u);
            let actual = snapshot(&u);
            for hosts in &actual { assert!(hosts.windows(2).all(|w| w[0] < w[1])); }
            assert_eq!(actual, expected);
        }
        drop(_slots);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
