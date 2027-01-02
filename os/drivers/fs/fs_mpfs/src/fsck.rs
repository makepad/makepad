//! Recovery shares the on-disk decoders with the mount, but derives
//! ownership from forward edges independently of both allocation indexes.
use crate::{btree::{compare, Node, Rec, Row, MAX_LEVEL}, format::*, fs::*, space::Space,
    Error, Mpfs, MpfsBlockDevice, Result};
use alloc::{boxed::Box, collections::{BTreeMap, BTreeSet}, format, string::String, vec, vec::Vec};

#[derive(Debug, Default)]
pub struct CheckReport {
    pub txg: u64,
    /// Bit mask of slots with valid headers and CRCs. Unused and torn
    /// slots do not constitute an error in the selected transaction.
    pub valid_slots: u8,
    pub errors: u64,
    pub double_allocations: u64,
    pub leaked_blocks: u64,
    pub corrupt_paths: Vec<String>,
}

impl CheckReport {
    pub fn clean(&self) -> bool {
        self.errors == 0 && self.double_allocations == 0 && self.leaked_blocks == 0
    }
}

#[derive(Debug, Default)]
pub struct RepairReport {
    pub txg: u64,
    pub dry_run: bool,
    pub recovered: Vec<u64>,
    pub corrupt_paths: Vec<String>,
}

#[derive(Debug)]
pub struct RollbackReport {
    pub from_txg: u64,
    pub source_txg: u64,
    pub snapshot: Option<u64>,
    pub txg: u64,
}

#[derive(Debug, Default)]
pub struct SalvageReport {
    pub files: u64,
    pub skipped: u64,
    pub damaged_nodes: u64,
}

fn ring(dev: &mut impl MpfsBlockDevice) -> Vec<Superblock> {
    let mut valid = Vec::new();
    for slot in 0..SLOTS {
        if let Ok(sb) = Superblock::slot(dev, slot) { valid.push(sb) }
    }
    valid.sort_by_key(|s| core::cmp::Reverse(s.txg));
    valid
}

#[derive(Default)]
struct Inventory {
    // Includes metadata and data, one entry per distinct physical block.
    counts: BTreeMap<u64, u32>,
    nodes: BTreeMap<u64, u8>,
    data: BTreeMap<u64, (u64, u64, u32)>,
    index: BTreeSet<u64>,
    duplicates: u64,
}

impl Inventory {
    fn link(&mut self, b: u64) -> Result<()> {
        let n = self.counts.entry(b).or_default();
        *n = n.checked_add(1).ok_or(Error::Corrupt)?;
        Ok(())
    }

    fn unique(&mut self, ok: bool) -> Result<()> {
        if !ok { self.duplicates += 1 }
        ensure(ok)
    }

    fn tree<D: MpfsBlockDevice>(&mut self, fs: &mut Mpfs<D>, id: u8, root: u64) -> Result<Vec<Row>> {
        let mut seen = BTreeSet::new();
        let mut work = vec![(root, None, None::<Row>)];
        let mut rows: Vec<Row> = Vec::new();
        while let Some((b, level, first)) = work.pop() {
            self.unique(seen.insert(b) && !self.data.contains_key(&b))?;
            if id == FREE || id == REFS {
                let fresh = self.index.insert(b);
                self.unique(fresh && !self.counts.contains_key(&b))?;
            }
            let node = fs.node(id, b)?;
            if let Some(expected) = level { ensure(node.level() == expected)? }
            if let Some(link) = first {
                ensure(node.recs().next().is_some_and(|r| r.key == link.rec().key))?;
            }
            if let Some(prev) = self.nodes.insert(b, id) {
                self.unique(prev == id && id == FS)?;
            } else if id == FS || id == SNAPS {
                let mut edges = Vec::new();
                node.edges(&mut edges)?;
                for (p, _) in edges {
                    ensure((SLOTS..fs.sb.total_blocks).contains(&p))?;
                    self.link(p)?;
                }
            }
            if node.level() == 0 {
                if let (Some(a), Some(z)) = (rows.last(), node.recs().next()) {
                    ensure(compare(a.rec().key, z.key).is_lt())?;
                }
                rows.extend(node.rows());
            } else {
                for row in node.rows().rev() {
                    work.push((row.rec().ptr()?, Some(node.level() - 1), Some(row)));
                }
            }
        }
        Ok(rows)
    }

    fn indexes<D: MpfsBlockDevice>(&mut self, fs: &mut Mpfs<D>, report: &mut CheckReport) -> Result<()> {
        let sb = fs.sb.clone();
        let refs = self.tree(fs, REFS, sb.refcount_tree_root)?;
        let mut expected = self.counts.iter().filter(|(_, n)| **n > 1);
        for row in &refs {
            let row = row.rec();
            let start = int(row.key, 0)?;
            let len = int32(row.value, 0)? as u64;
            let count = int32(row.value, 4)?;
            ensure(len > 0 && row.value.len() == 8 && count > 1 && len <= sb.total_blocks.saturating_sub(start))?;
            for b in start..start + len {
                ensure(expected.next() == Some((&b, &count)))?;
            }
        }
        ensure(expected.next().is_none())?;
        let rows = self.tree(fs, FREE, sb.alloc_tree_root)?;
        let used = SLOTS + self.counts.len() as u64 + self.index.len() as u64;
        let mut free = 0;
        let mut end = SLOTS - 1;
        for row in &rows {
            let row = row.rec();
            let start = int(row.key, 0)?;
            let n = row.ptr()?;
            self.unique(start >= end)?;
            ensure(start > end && n != 0 && n <= sb.total_blocks.saturating_sub(start))?;
            end = start + n;
            self.unique(self.counts.range(start..end).next().is_none()
                && self.index.range(start..end).next().is_none())?;
            free += n;
        }
        report.leaked_blocks = sb.total_blocks.saturating_sub(free + used);
        ensure(used == sb.used_blocks && free + used == sb.total_blocks)
    }

    fn rebuild(&self, total: u64) -> Result<Space> {
        let mut space = Space::default();
        let mut owned: BTreeSet<_> = self.counts.keys().copied().collect();
        for (&b, &n) in &self.counts {
            if n > 1 { space.refs.insert(b, n); }
        }
        for &b in &self.index {
            if owned.insert(b) { space.index.push(b) }
        }
        let mut start = SLOTS;
        for b in owned {
            ensure((start..total).contains(&b))?;
            if start != b { space.free.insert(start, b - start)? }
            start = b + 1;
        }
        if start != total { space.free.insert(start, total - start)? }
        Ok(space)
    }
}

#[derive(Default)]
struct Namespace {
    inodes: BTreeMap<u64, Inode>,
    dirs: BTreeMap<u64, Vec<DirEntry>>,
    orphans: BTreeSet<u64>,
    attrs: BTreeSet<u64>,
}

impl Namespace {
    fn record(&mut self, row: Rec<'_>) -> Result<()> {
        let ino = int(row.key, 0)?;
        match row.key[8] {
            INODE => {
                ensure(ino != 0 && row.key.len() == 9)?;
                self.inodes.insert(ino, Inode::decode(ino, row.value)?);
            }
            DIRENT => self.dirs.entry(ino).or_default().push(DirEntry::decode(row)?),
            ORPHAN => {
                ensure(ino == 0 && row.key.len() == 17 && row.value.is_empty())?;
                self.orphans.insert(int(row.key, 9)?);
            }
            XATTR => {
                ensure(valid(&string(&row.key[9..])?))?;
                self.attrs.insert(ino);
            }
            _ => return Err(Error::Corrupt),
        }
        Ok(())
    }

    fn paths(&self) -> BTreeMap<u64, Vec<String>> {
        let mut paths: BTreeMap<u64, Vec<String>> = BTreeMap::new();
        let mut work = vec![(ROOT, String::new())];
        let mut seen = BTreeSet::new();
        while let Some((dir, path)) = work.pop() {
            if !seen.insert(dir) { continue }
            if let Some(entries) = self.dirs.get(&dir) {
                for ent in entries {
                    let child = format!("{}/{}", path, ent.name);
                    paths.entry(ent.ino).or_default().push(child.clone());
                    if ent.kind == FileType::Directory { work.push((ent.ino, child)) }
                }
            }
        }
        paths
    }

    fn links(&self, audit: &mut Audit) -> Result<()> {
        let mut links = BTreeMap::<u64, u32>::new();
        let mut parents = BTreeMap::new();
        ensure(self.inodes.get(&ROOT).is_some_and(|i| i.kind == FileType::Directory))?;
        for ino in self.attrs.iter().chain(&self.orphans) { ensure(self.inodes.contains_key(ino))? }
        for (&dir, entries) in &self.dirs {
            ensure(self.inodes.get(&dir).is_some_and(|i| i.kind == FileType::Directory))?;
            for entry in entries {
                ensure(entry.ino != ROOT && self.inodes.get(&entry.ino).is_some_and(|i| i.kind == entry.kind))?;
                let target = if entry.kind == FileType::Directory {
                    ensure(parents.insert(entry.ino, dir).is_none())?;
                    dir
                } else { entry.ino };
                let n = links.entry(target).or_default();
                *n = n.checked_add(1).ok_or(Error::Corrupt)?;
            }
        }
        let mut connected = BTreeSet::new();
        for (&ino, inode) in &self.inodes {
            let mut n = links.get(&ino).copied().unwrap_or(0);
            let dir = inode.kind == FileType::Directory;
            let parent = if dir {
                let mut p = ino;
                let mut chain = BTreeSet::new();
                while let Some(&next) = parents.get(&p) {
                    if connected.contains(&p) { break }
                    ensure(chain.insert(p))?;
                    p = next;
                }
                connected.extend(chain);
                n = n.checked_add(2).ok_or(Error::Corrupt)?;
                parents.get(&ino).copied().unwrap_or(ROOT)
            } else { 0 };
            let missing = if dir { ino != ROOT && !parents.contains_key(&ino) } else { n == 0 };
            if self.orphans.contains(&ino) {
                ensure(!dir && missing && inode.nlink == 0)?;
            } else if missing {
                audit.lost.push(ino);
                if !dir { n = 1 }
            }
            if n != inode.nlink || parent != inode.parent_ino {
                audit.links.push((ino, n, parent));
            }
        }
        Ok(())
    }
}

#[derive(Default)]
struct Audit {
    snapshot: Option<Snapshot>,
    lost: Vec<u64>,
    links: Vec<(u64, u32, u64)>,
    bad: BTreeMap<u64, Vec<u64>>,
    paths: Vec<String>,
}

impl Audit {
    fn errors(&self) -> u64 { (self.lost.len() + self.links.len() + self.bad.len()) as u64 }
}

fn audit_root<D: MpfsBlockDevice>(fs: &mut Mpfs<D>, inv: &mut Inventory, root: u64,
    snapshot: Option<Snapshot>, scrub: bool) -> Result<Audit> {
    let mut ns = Namespace::default();
    let mut audit = Audit { snapshot, ..Audit::default() };
    for row in inv.tree(fs, FS, root)? { ns.record(row.rec())? }
    ns.links(&mut audit)?;
    for (&ino, inode) in &ns.inodes {
        ensure(ino < fs.sb.next_ino && inode.owner != 0 && inode.owner < fs.sb.next_ino)?;
        if inode.kind == FileType::Directory { ensure(inode.size == 0)? }
        if inode.size <= INLINE_LIMIT as u64 {
            ensure(inode.size == inode.inline.len() as u64 && inode.blocks == 0 && inode.extent_root == 0)?;
            continue
        }
        ensure(inode.inline.is_empty() && (inode.extent_root == 0) == (inode.blocks == 0))?;
        if inode.extent_root == 0 { continue }
        let mut end = 0;
        let mut blocks = 0;
        for row in inv.tree(fs, FS, inode.extent_root)? {
            ensure(row.rec().key.starts_with(&key(inode.owner, EXTENT, &[])))?;
            let e = Extent::decode(row.rec())?;
            ensure(e.page >= end && e.end() <= inode.size.div_ceil(BS))?;
            end = e.end();
            blocks += e.crc.len() as u64;
            for (i, &crc) in e.crc.iter().enumerate() {
                let b = e.phys + i as u64;
                let logical = e.page + i as u64;
                let tag = (inode.owner, logical, crc);
                let old = inv.data.insert(b, tag);
                inv.unique(!inv.nodes.contains_key(&b) && old.is_none_or(|t| t == tag))?;
                if scrub && fs.data_page(&e, logical, &mut [0; BLOCK_SIZE]).is_err() {
                    audit.bad.entry(ino).or_default().push(logical);
                }
            }
        }
        ensure(blocks == inode.blocks)?;
    }
    if !audit.bad.is_empty() {
        let paths = ns.paths();
        for &ino in audit.bad.keys() {
            let lost = vec![format!("/lost+found/{ino}")];
            for path in paths.get(&ino).unwrap_or(&lost) {
                audit.paths.push(match &audit.snapshot {
                    Some(s) => format!("@{}{path}", s.id),
                    None => path.clone(),
                });
            }
        }
    }
    Ok(audit)
}

fn audit_all<D: MpfsBlockDevice>(fs: &mut Mpfs<D>, inv: &mut Inventory, scrub: bool) -> Result<Vec<Audit>> {
    let sb = fs.sb.clone();
    inv.link(sb.snap_tree_root)?;
    inv.link(sb.fs_tree_root)?;
    let table = inv.tree(fs, SNAPS, sb.snap_tree_root)?;
    let mut audits = vec![audit_root(fs, inv, sb.fs_tree_root, None, scrub)?];
    for row in table {
        let snap = Snapshot::decode(row.rec())?;
        ensure(snap.id != 0 && snap.id < sb.next_snap && snap.txg > 0 && snap.txg <= sb.txg)?;
        audits.push(audit_root(fs, inv, snap.fs_tree_root, Some(snap), scrub)?);
    }
    Ok(audits)
}

fn check_slot(dev: &mut impl MpfsBlockDevice, sb: Superblock, scrub: bool) -> CheckReport {
    let mut report = CheckReport { txg: sb.txg, ..CheckReport::default() };
    let mut fs = Mpfs::from_superblock(dev, sb);
    let mut inv = Inventory::default();
    let result = audit_all(&mut fs, &mut inv, scrub).and_then(|audits| {
        for audit in audits {
            report.errors += audit.errors();
            report.corrupt_paths.extend(audit.paths);
        }
        inv.indexes(&mut fs, &mut report)
    });
    if result.is_err() { report.errors += 1 }
    report.double_allocations = inv.duplicates;
    report
}

pub fn check(dev: &mut impl MpfsBlockDevice, scrub_data: bool) -> CheckReport {
    let slots = ring(dev);
    let Some(sb) = slots.first() else { return CheckReport { errors: 1, ..CheckReport::default() } };
    let mut report = check_slot(dev, sb.clone(), scrub_data);
    for s in slots { report.valid_slots |= 1 << (s.txg & 3) }
    report
}

// Repair is first run to completion on an overlay. A dry run performs
// the same allocations, edits and scrub, with no writes to the device.
struct Overlay<'a, D> {
    base: &'a mut D,
    pages: BTreeMap<u64, Box<Block>>,
}

impl<D: MpfsBlockDevice> MpfsBlockDevice for Overlay<'_, D> {
    fn block_count(&self) -> u64 { self.base.block_count() }
    fn read_block(&mut self, b: u64, out: &mut Block) -> Result<()> {
        if let Some(page) = self.pages.get(&b) { *out = **page; Ok(()) }
        else { self.base.read_block(b, out) }
    }
    fn write_block(&mut self, b: u64, data: &Block) -> Result<()> {
        self.pages.insert(b, Box::new(*data));
        Ok(())
    }
    fn flush(&mut self) -> Result<()> { Ok(()) }
}

impl<D: MpfsBlockDevice> Overlay<'_, D> {
    fn publish(&mut self, txg: u64, dry_run: bool) -> Result<()> {
        ensure(check(self, true).clean())?;
        if dry_run { return Ok(()) }
        for (&b, page) in self.pages.range(SLOTS..) { self.base.write_block(b, page)? }
        self.base.flush()?;
        let slot = txg & 3;
        self.base.write_block(slot, self.pages.get(&slot).ok_or(Error::Corrupt)?)?;
        self.base.flush()?;
        let report = check(self.base, true);
        ensure(report.txg == txg && report.clean())
    }
}

fn fix_namespace<D: MpfsBlockDevice>(fs: &mut Mpfs<D>, audit: &Audit) -> Result<()> {
    for &(ino, nlink, parent) in &audit.links {
        let mut inode = fs.stat(ino)?;
        inode.nlink = nlink;
        inode.parent_ino = parent;
        fs.save(&inode)?;
    }
    if !audit.lost.is_empty() {
        let dir = match fs.lookup(ROOT, "lost+found") {
            Ok(d) if d.kind == FileType::Directory => d.ino,
            Ok(_) => return Err(Error::Exists),
            Err(Error::NotFound) => fs.create(ROOT, "lost+found", FileType::Directory, 0o700)?.ino,
            Err(e) => return Err(e),
        };
        for &ino in &audit.lost {
            let mut inode = fs.stat(ino)?;
            let mut name = format!("{ino}");
            let mut suffix = 0u64;
            loop {
                match fs.lookup(dir, &name) {
                    Err(Error::NotFound) => break,
                    Err(e) => return Err(e),
                    Ok(_) => {
                        suffix = suffix.checked_add(1).ok_or(Error::TooLarge)?;
                        name = format!("{ino}.{suffix}");
                    }
                }
            }
            if inode.kind == FileType::Directory {
                inode.parent_ino = dir;
                fs.save(&inode)?;
            }
            fs.attach(dir, &name, &inode)?;
        }
    }
    for (&ino, pages) in &audit.bad {
        let mut inode = fs.stat(ino)?;
        for &page in pages { fs.punch(&mut inode, page, page + 1)? }
        inode.flags |= DATA_LOSS;
        fs.save(&inode)?;
    }
    Ok(())
}

/// Set on a repaired inode where unreadable pages were replaced by holes.
pub const DATA_LOSS: u32 = 1;

pub fn repair(dev: &mut impl MpfsBlockDevice, dry_run: bool) -> Result<RepairReport> {
    let sb = ring(dev).into_iter().next().ok_or(Error::Corrupt)?;
    let mut overlay = Overlay { base: dev, pages: BTreeMap::new() };
    let mut fs = Mpfs::from_superblock(&mut overlay, sb.clone());
    let mut inv = Inventory::default();
    let audits = audit_all(&mut fs, &mut inv, true)?;
    // Reserve even corrupt index pages until publication. Their records
    // are never used as evidence of ownership.
    for (id, root) in [(FREE, sb.alloc_tree_root), (REFS, sb.refcount_tree_root)] {
        let mut stack = vec![root];
        while let Some(b) = stack.pop() {
            if !(SLOTS..sb.total_blocks).contains(&b) || !inv.index.insert(b) { continue }
            if let Ok(children) = Node::children(fs.dev, &sb, id, b) { stack.extend(children) }
        }
    }
    fs.space = Some(inv.rebuild(sb.total_blocks)?);
    fs.reclaim = false;
    let mut report = RepairReport { dry_run, ..RepairReport::default() };
    fs.atomic(|fs| {
        for audit in &audits {
            if audit.errors() == 0 { continue }
            report.recovered.extend_from_slice(&audit.lost);
            report.corrupt_paths.extend(audit.paths.iter().cloned());
            if let Some(mut snap) = audit.snapshot.clone() {
                let current = fs.sb.fs_tree_root;
                fs.sb.fs_tree_root = snap.fs_tree_root;
                fix_namespace(fs, audit)?;
                snap.fs_tree_root = fs.sb.fs_tree_root;
                fs.sb.snap_tree_root = fs.update(SNAPS, fs.sb.snap_tree_root,
                    &snap.id.to_le_bytes(), Some(&snap.encode()))?;
                fs.sb.fs_tree_root = current;
            } else {
                fix_namespace(fs, audit)?;
            }
        }
        Ok(())
    })?;
    report.txg = fs.commit_txg()?;
    overlay.publish(report.txg, dry_run)?;
    Ok(report)
}

fn restore_snapshot<D: MpfsBlockDevice>(dev: &mut D, sb: &Superblock,
    snap: &Snapshot, latest: u64) -> Result<u64> {
    let mut overlay = Overlay { base: dev, pages: BTreeMap::new() };
    let mut fs = Mpfs::from_superblock(&mut overlay, sb.clone());
    fs.sb.fs_tree_root = snap.fs_tree_root;
    let mut inv = Inventory::default();
    let intact = audit_all(&mut fs, &mut inv, true)
        .is_ok_and(|audits| audits.iter().all(|a| a.errors() == 0));
    if !intact {
        inv = Inventory::default();
        inv.link(snap.fs_tree_root)?;
        let audit = audit_root(&mut fs, &mut inv, snap.fs_tree_root, None, true)?;
        ensure(audit.errors() == 0)?;
    }
    fs.load_space()?;
    let old = fs.space.take().ok_or(Error::Corrupt)?;
    let mut space = inv.rebuild(sb.total_blocks)?;
    // Protect the departing transaction, even if its namespace is unreadable.
    for b in old.free.occupied(sb.total_blocks) {
        if !inv.counts.contains_key(&b) { space.deferred_free.insert(b, 1)? }
    }
    space.free = old.free;
    fs.space = Some(space);
    fs.sb.txg = latest;
    fs.sb.parent_snap = snap.id;
    fs.reclaim = false;
    if !intact {
        fs.sb.snap_tree_root = 0;
        fs.atomic(|fs| {
            let row = Rec { key: &snap.id.to_le_bytes(), value: &snap.encode() };
            fs.sb.snap_tree_root = fs.stage(Node::new(SNAPS, 0, [row])?)?;
            Ok(())
        })?;
    }
    let txg = fs.commit_txg()?;
    overlay.publish(txg, false)?;
    Ok(txg)
}

/// A rollback is itself a new transaction. Never invalidate the other
/// slots in place, even when the most recent root is unreadable.
pub fn rollback_to_last_valid(dev: &mut impl MpfsBlockDevice) -> Result<RollbackReport> {
    let slots = ring(dev);
    let latest = slots.first().ok_or(Error::Corrupt)?;
    let from_txg = latest.txg;
    let good = slots.iter().find(|sb| check_slot(dev, (*sb).clone(), true).clean());
    let min = good.map_or(0, |sb| sb.txg);
    if min == from_txg {
        return Ok(RollbackReport { from_txg, source_txg: min, snapshot: None, txg: min })
    }
    let mut fs = Mpfs::from_superblock(&mut *dev, latest.clone());
    if let Ok(mut snaps) = fs.snapshot_list() {
        snaps.sort_by_key(|s| core::cmp::Reverse((s.txg, s.id)));
        for snap in snaps {
            if snap.txg <= min || snap.txg > from_txg { continue }
            match restore_snapshot(dev, latest, &snap, from_txg) {
                Ok(txg) => return Ok(RollbackReport {
                    from_txg, source_txg: snap.txg, snapshot: Some(snap.id), txg,
                }),
                Err(Error::Corrupt) => continue,
                Err(e) => return Err(e),
            }
        }
    }
    let mut sb = good.ok_or(Error::Corrupt)?.clone();
    // Keep the only verified source intact even if power is lost while
    // rolling back from the opposite end of the ring.
    let advance = if (from_txg - min) % SLOTS == SLOTS - 1 { 2 } else { 1 };
    sb.txg = from_txg.checked_add(advance).ok_or(Error::TooLarge)?;
    dev.flush()?;
    dev.write_block(sb.txg & 3, &sb.encode())?;
    dev.flush()?;
    let report = check(dev, true);
    ensure(report.txg == sb.txg && report.clean())?;
    Ok(RollbackReport { from_txg, source_txg: min, snapshot: None, txg: sb.txg })
}

// Without a usable root there is no authoritative namespace. Retain the
// newest independently checksummed copy of each surviving key. As with
// older ring slots, this emergency pass can include previously deleted files.
fn scan_leaves(dev: &mut impl MpfsBlockDevice, sb: &Superblock) -> Namespace {
    let mut records: BTreeMap<Vec<u8>, (u64, Vec<u8>)> = BTreeMap::new();
    let mut node = Node([0; BLOCK_SIZE]);
    for b in SLOTS..sb.total_blocks {
        if dev.read_block(b, &mut node.0).is_err() || &node.0[..4] != b"MPBT"
            || node.level() != 0 || node.id() != FS || verify(&mut node.0, 24).is_err()
            || node.check(sb, FS, b).is_err() { continue }
        let Ok(txg) = int(&node.0, 8) else { continue };
        for row in node.recs() {
            if matches!(row.key[8], INODE | DIRENT)
                && records.get(row.key).is_none_or(|(t, _)| *t < txg) {
                records.insert(row.key.to_vec(), (txg, row.value.to_vec()));
            }
        }
    }
    let mut ns = Namespace::default();
    for (key, (_, value)) in &records { let _ = ns.record(Rec { key, value }); }
    ns
}

/// Walk branches independently. An unreadable leaf cannot hide files in
/// its siblings. A disconnected file gets a stable inode-derived name.
/// If all ring slots or all root paths are lost, scan the whole volume.
pub fn salvage(dev: &mut impl MpfsBlockDevice, emit: &mut dyn FnMut(&str, &[u8])) -> SalvageReport {
    let mut report = SalvageReport::default();
    let mut emitted = BTreeSet::new();
    let mut slots = ring(dev);
    if slots.is_empty() {
        slots.push(Superblock { total_blocks: dev.block_count(), txg: u64::MAX,
            ..Superblock::default() });
    }
    for sb in slots {
        let mut ns = Namespace::default();
        let mut seen = BTreeSet::new();
        let mut work = vec![(sb.fs_tree_root, MAX_LEVEL + 1)];
        let mut damaged = false;
        while let Some((b, parent)) = work.pop() {
            if !seen.insert(b) { continue }
            match Node::read(dev, &sb, FS, b) {
                Ok(node) if node.level() < parent && node.level() == 0 => {
                    for row in node.recs() {
                        if ns.record(row).is_err() { report.skipped += 1 }
                    }
                }
                Ok(node) if node.level() < parent => {
                    for row in node.recs() {
                        if let Ok(child) = row.ptr() { work.push((child, node.level())) }
                    }
                }
                _ => {
                    damaged = true;
                    report.damaged_nodes += 1;
                    if let Ok(children) = Node::children(dev, &sb, FS, b) {
                        if parent > 0 { work.extend(children.into_iter().map(|p| (p, parent - 1))) }
                    }
                }
            }
        }
        if damaged && ns.inodes.is_empty() && emitted.is_empty() {
            ns = scan_leaves(dev, &sb);
        }
        let paths = ns.paths();
        let mut fs = Mpfs::from_superblock(&mut *dev, sb);
        for (&ino, inode) in &ns.inodes {
            if inode.kind == FileType::Directory { continue }
            let lost = vec![format!("/lost+found/{ino}")];
            let names = paths.get(&ino).unwrap_or(&lost);
            if names.iter().all(|n| emitted.contains(n)) { continue }
            match fs.contents(inode) {
                Ok(bytes) => {
                    for name in names {
                        if emitted.insert(name.clone()) {
                            emit(name, &bytes);
                            report.files += 1;
                        }
                    }
                }
                Err(_) => {
                    report.skipped += 1;
                    damaged = true;
                }
            }
        }
        if !damaged { break }
    }
    report
}
