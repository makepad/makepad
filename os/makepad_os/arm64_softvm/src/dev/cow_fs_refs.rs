//! FUSE references on `CowOverlayFs` inodes, and the end of a session.
//!
//! A slot's lookup and open counts belong to the session they were taken in:
//! each slot records that session (`ref_gen`), and counts from any other
//! session read as zero. Ending a session (`STATUS = 0`, `DESTROY`, a new
//! `INIT`) is therefore O(1): `drop_all_refs` starts a new session and
//! arms a sweep. The sweep then visits the arena in inode order, a bounded
//! number of slots per call ([`CowOverlayFs::sweep_refs`]), and settles each:
//! an unlinked inode nobody references any more is reclaimed (its bytes,
//! its inode quota and its base entry for good), a clean base inode is
//! evicted. The `virtio-fs` device runs the sweep before it serves another
//! request, charging each slot visited; the host's whole-workspace reads
//! (`diff`, the digests) and its mutations finish it first.
use super::cow_fs::{CowOverlayFs, FileData, FsAttr, InodeData, InodeSlot, ROOT_INO};
use core::ops::Bound;

impl InodeSlot {
    /// The lookup and open references in session `gen` (none from an ended session).
    pub(super) fn refs(&self, gen: u64) -> (u64, u32) {
        if self.ref_gen == gen {
            (self.lookups, self.opens)
        } else {
            (0, 0)
        }
    }

    /// The references to change in session `gen`, dropping any left from an ended one.
    pub(super) fn refs_mut(&mut self, gen: u64) -> (&mut u64, &mut u32) {
        if self.ref_gen != gen {
            (self.lookups, self.opens, self.ref_gen) = (0, 0, gen);
        }
        (&mut self.lookups, &mut self.opens)
    }
}

impl CowOverlayFs {
    /// Open references over the whole arena (handles the server holds).
    pub fn total_open_count(&self) -> u64 {
        let gen = self.session_gen;
        self.inodes.iter().flatten().map(|s| u64::from(s.refs(gen).1)).sum()
    }
    pub fn lookup_count(&self, ino: u64) -> u64 {
        self.slot_of(ino).map_or(0, |s| s.refs(self.session_gen).0)
    }
    pub fn open_count(&self, ino: u64) -> u32 {
        self.slot_of(ino).map_or(0, |s| s.refs(self.session_gen).1)
    }

    /// Drops a slot nobody references: an unlinked inode is reclaimed (its
    /// charged bytes, its inode quota, and its base entry for good); a clean
    /// base inode is evicted (it can be rebuilt from the base). A clean
    /// directory goes even while children it lists stay resident: a child
    /// names its parent by inode number, and the rebuilt parent has the same
    /// number and the same base children, so a dirty child is found again.
    pub(super) fn settle(&mut self, ino: u64) {
        let Some(&i) = self.ino_to_slot.get(&ino) else { return };
        let Some(s) = self.inodes.get(i).and_then(Option::as_ref) else { return };
        if s.refs(self.session_gen) != (0, 0) || ino == ROOT_INO {
            return;
        }
        let clean = !s.overlay_owned && !s.meta_dirty && !s.moved && s.base_idx.is_some();
        let evictable = clean
            && match &s.data {
                InodeData::Dir(d) => d.overlay.is_empty(),
                InodeData::File(FileData::Base { .. }) | InodeData::Symlink(_) => true,
                InodeData::File(FileData::Owned(_)) => false,
            };
        if !s.unlinked && !evictable {
            return;
        }
        let Some(s) = self.inodes.get_mut(i).and_then(Option::take) else { return };
        self.ino_to_slot.remove(&ino);
        if self.free_slots.try_reserve(1).is_ok() {
            self.free_slots.push(i);
        }
        if s.unlinked {
            self.used_overlay_bytes = self.used_overlay_bytes.saturating_sub(s.charged_bytes);
            if s.overlay_owned {
                self.overlay_inode_count = self.overlay_inode_count.saturating_sub(1);
            }
            if let Some(flag) = s.base_idx.and_then(|bi| self.base_deleted.get_mut(bi)) {
                *flag = true;
            }
        }
    }

    /// FUSE `LOOKUP`: the child's attributes with one more lookup reference,
    /// `None` when the name does not exist (a negative entry).
    pub fn lookup_ref(&mut self, parent: u64, name: &str) -> Result<Option<FsAttr>, i32> {
        match self.child_of(parent, name)? {
            Some(ino) => self.add_lookup(ino).map(Some),
            None => Ok(None),
        }
    }

    /// One more FUSE lookup reference on `ino` (`LOOKUP`, `READDIRPLUS`, `CREATE`).
    pub fn add_lookup(&mut self, ino: u64) -> Result<FsAttr, i32> {
        let i = self.ensure_slot(ino)?;
        let gen = self.session_gen;
        let (lookups, _) = self.slot_at(i)?.refs_mut(gen);
        *lookups = lookups.saturating_add(1);
        self.attr(ino)
    }

    /// One more open reference on slot `i`.
    pub(super) fn add_open(&mut self, i: usize) -> Result<(), i32> {
        let gen = self.session_gen;
        let (_, opens) = self.slot_at(i)?.refs_mut(gen);
        *opens = opens.saturating_add(1);
        Ok(())
    }

    /// FUSE `FORGET`: drops `nlookup` references; reclaims or evicts at zero.
    pub fn forget(&mut self, ino: u64, nlookup: u64) {
        let gen = self.session_gen;
        if let Some(&i) = self.ino_to_slot.get(&ino) {
            if let Some(Some(s)) = self.inodes.get_mut(i) {
                let (lookups, _) = s.refs_mut(gen);
                *lookups = lookups.saturating_sub(nlookup);
            }
            self.settle(ino);
        }
    }

    /// `RELEASE`/`RELEASEDIR`: an unlinked inode with no references left goes now.
    pub fn release(&mut self, ino: u64) {
        let gen = self.session_gen;
        if let Some(&i) = self.ino_to_slot.get(&ino) {
            if let Some(Some(s)) = self.inodes.get_mut(i) {
                let (_, opens) = s.refs_mut(gen);
                *opens = opens.saturating_sub(1);
            }
            self.settle(ino);
        }
    }

    /// Ends the FUSE session: every lookup and open reference is gone. O(1);
    /// the slots it leaves unreferenced are settled by the sweep.
    pub fn drop_all_refs(&mut self) {
        self.session_gen = self.session_gen.wrapping_add(1);
        self.sweep = Some(0);
    }

    /// A sweep after an ended session still has slots to visit.
    pub fn refs_sweep_pending(&self) -> bool {
        self.sweep.is_some()
    }

    /// Settles at most `max` slots of the sweep (none for `max == 0`), in
    /// inode order; the slots visited. O(log N) each, allocating nothing.
    pub fn sweep_refs(&mut self, max: usize) -> usize {
        let mut visited = 0;
        while let Some(from) = self.sweep {
            if visited >= max {
                break;
            }
            let next = self.ino_to_slot.range_from(Bound::Included(&from)).next().map(|(&ino, _)| ino);
            let Some(ino) = next else {
                self.sweep = None;
                break;
            };
            self.settle(ino);
            visited += 1;
            self.sweep = ino.checked_add(1);
        }
        visited
    }

    /// Runs the sweep to its end (host work, not charged to the guest).
    pub fn finish_sweep(&mut self) {
        while self.sweep.is_some() {
            self.sweep_refs(usize::MAX);
        }
    }
}
