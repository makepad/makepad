//! Internal entries are (minimum key in child, child block). Immutable
//! paths let an operation publish both sides of a rename in one step.
use crate::{format::*, fs::{EXTENT, ORPHAN}, Error, Mpfs, MpfsBlockDevice, Result};
use alloc::{collections::BTreeMap, sync::Arc, vec::Vec};
use core::{cmp::Ordering, ops::Range};

const HEADER: usize = 32;
const SLOT: usize = 6; // payload offset, key length, value length
const BODY: usize = BLOCK_SIZE - HEADER;
pub(crate) const MAX_LEVEL: u8 = 5;

/// A record, borrowed from the page that holds it or from what an edit puts in.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Rec<'a> {
    pub key: &'a [u8],
    pub value: &'a [u8],
}

impl Rec<'_> {
    pub fn ptr(&self) -> Result<u64> {
        ensure(self.value.len() == 8)?;
        int(self.value, 0)
    }

    fn len(&self) -> usize { SLOT + self.key.len() + self.value.len() }
}

/// A record that keeps its node in memory.
#[derive(Clone)]
pub(crate) struct Row {
    node: Arc<Node>,
    at: usize,
}

impl Row {
    pub fn rec(&self) -> Rec<'_> { self.node.rec(self.at) }
}

pub(crate) fn compare(a: &[u8], b: &[u8]) -> Ordering {
    if a.len() < 8 || b.len() < 8 { return a.cmp(b) }
    int(a, 0).ok().cmp(&int(b, 0).ok()).then_with(|| {
        if a.len() == 17 && b.len() == 17 && a[8] == b[8] && matches!(a[8], EXTENT | ORPHAN) {
            int(a, 9).ok().cmp(&int(b, 9).ok())
        } else {
            a[8..].cmp(&b[8..])
        }
    })
}

/// A tree block as the disk has it. Its records are read where they lie, so neither loading nor
/// searching one makes anything per record. Only `sealed` sets its address, transaction and
/// checksum.
#[derive(Clone)]
pub(crate) struct Node(pub Block);

impl Node {
    /// A node of `rows`, which are in order and fit in a block.
    pub fn new<'a>(id: u8, level: u8, rows: impl IntoIterator<Item = Rec<'a>>) -> Result<Arc<Self>> {
        let mut node = Arc::new(Self([0; BLOCK_SIZE]));
        let b = &mut Arc::make_mut(&mut node).0;
        b[..4].copy_from_slice(b"MPBT");
        b[4] = level;
        b[5] = id;
        let mut count = 0u16;
        let mut slot = HEADER;
        let mut pos = BLOCK_SIZE;
        for row in rows {
            if slot + row.len() > pos { return Err(Error::TooLarge) }
            pos -= row.value.len();
            b[pos..pos + row.value.len()].copy_from_slice(row.value);
            pos -= row.key.len();
            b[pos..pos + row.key.len()].copy_from_slice(row.key);
            for (dst, n) in b[slot..slot + SLOT].chunks_exact_mut(2)
                .zip([pos, row.key.len(), row.value.len()]) {
                dst.copy_from_slice(&(n as u16).to_le_bytes());
            }
            slot += SLOT;
            count += 1;
        }
        b[6..8].copy_from_slice(&count.to_le_bytes());
        Ok(node)
    }

    pub fn id(&self) -> u8 { self.0[5] }

    pub fn level(&self) -> u8 { self.0[4] }

    fn half(&self, at: usize) -> usize { u16::from_le_bytes([self.0[at], self.0[at + 1]]).into() }

    pub fn len(&self) -> usize { self.half(6) }

    pub fn rec(&self, i: usize) -> Rec<'_> {
        debug_assert!(i < self.len());
        let slot = HEADER + i * SLOT;
        let (key, value) = self.0[self.half(slot)..].split_at(self.half(slot + 2));
        Rec { key, value: &value[..self.half(slot + 4)] }
    }

    fn span(&self, range: Range<usize>) -> impl DoubleEndedIterator<Item = Rec<'_>> + '_ {
        range.map(|i| self.rec(i))
    }

    pub fn recs(&self) -> impl DoubleEndedIterator<Item = Rec<'_>> + '_ { self.span(0..self.len()) }

    pub fn rows(self: &Arc<Self>) -> impl DoubleEndedIterator<Item = Row> + '_ {
        (0..self.len()).map(|at| Row { node: self.clone(), at })
    }

    /// What the slots and records take of `BODY`.
    fn bytes(&self) -> usize {
        let Some(last) = self.len().checked_sub(1) else { return 0 };
        self.len() * SLOT + BLOCK_SIZE - self.half(HEADER + last * SLOT)
    }

    pub fn sealed(&self, block: u64, txg: u64) -> Block {
        let mut b = self.0;
        b[8..16].copy_from_slice(&txg.to_le_bytes());
        b[16..24].copy_from_slice(&block.to_le_bytes());
        seal(&mut b, 24);
        b
    }

    pub fn read(dev: &mut impl MpfsBlockDevice, sb: &Superblock, id: u8, block: u64) -> Result<Arc<Self>> {
        let mut node = Self::load(dev, sb, block)?;
        verify(&mut Arc::make_mut(&mut node).0, 24)?;
        node.check(sb, id, block)?;
        Ok(node)
    }

    fn load(dev: &mut impl MpfsBlockDevice, sb: &Superblock, block: u64) -> Result<Arc<Self>> {
        ensure((SLOTS..sb.total_blocks).contains(&block))?;
        let mut node = Arc::new(Self([0; BLOCK_SIZE]));
        dev.read_block(block, &mut Arc::make_mut(&mut node).0)?;
        Ok(node)
    }

    // Recovery may follow child addresses from a damaged internal page.
    // Every child is still independently CRC checked before accepting data.
    pub fn children(dev: &mut impl MpfsBlockDevice, sb: &Superblock, id: u8, block: u64) -> Result<Vec<u64>> {
        let n = Self::load(dev, sb, block)?;
        n.check(sb, id, block)?;
        ensure(n.level() > 0)?;
        n.recs().map(|r| r.ptr()).collect()
    }

    /// Whether this is block `block` of tree `id`, its records in order and inside the page:
    /// what every reader of its slots relies on.
    pub(crate) fn check(&self, sb: &Superblock, id: u8, block: u64) -> Result<()> {
        let b = &self.0;
        let (level, count) = (self.level(), self.len());
        ensure(&b[..4] == b"MPBT" && self.id() == id && level <= MAX_LEVEL && int(b, 16)? == block
            && (1..=sb.txg).contains(&int(b, 8)?) && int32(b, 28)? == 0
            && count <= BODY / SLOT && (level == 0 || count > 0))?;
        let mut end = BLOCK_SIZE;
        let mut prev = None;
        for i in 0..count {
            let at = HEADER + i * SLOT;
            let pos = self.half(at);
            let mid = pos + self.half(at + 2);
            ensure(pos >= HEADER + count * SLOT && mid + self.half(at + 4) == end)?;
            let key = &b[pos..mid];
            ensure(if id == FS { key.len() >= 9 } else { key.len() == 8 })?;
            ensure(prev.is_none_or(|prev| compare(prev, key).is_lt()))?;
            ensure(level == 0 || end - mid == 8)?;
            prev = Some(key);
            end = pos;
        }
        Ok(())
    }

    /// How many records come first that `before` holds for.
    fn partition(&self, before: impl Fn(&[u8]) -> bool) -> usize {
        let (mut from, mut to) = (0, self.len());
        while from < to {
            let mid = (from + to) / 2;
            if before(self.rec(mid).key) { from = mid + 1 } else { to = mid }
        }
        from
    }

    fn upper(&self, key: &[u8]) -> usize { self.partition(|k| !compare(k, key).is_gt()) }

    fn lower(&self, key: &[u8]) -> usize { self.partition(|k| compare(k, key).is_lt()) }

    /// Where `key` is, or else where it would go.
    fn find(&self, key: &[u8]) -> core::result::Result<usize, usize> {
        let i = self.lower(key);
        if i < self.len() && compare(self.rec(i).key, key).is_eq() { Ok(i) } else { Err(i) }
    }

    fn child(&self, key: &[u8]) -> usize { self.upper(key).saturating_sub(1) }
}

// One insertion can require three pages if a large value lands in
// the middle of two half-page values.
fn split(id: u8, level: u8, mut rows: &[Rec<'_>]) -> Result<Vec<Arc<Node>>> {
    let mut result = Vec::new();
    let mut bytes: usize = rows.iter().map(Rec::len).sum();
    while bytes > BODY {
        let mut used = 0;
        let mut cut = 0;
        for row in rows {
            if row.len() > BODY { return Err(Error::TooLarge) }
            if used + row.len() > BODY { break }
            used += row.len();
            cut += 1;
            if used >= bytes / 2 && bytes - used <= BODY { break }
        }
        let (page, rest) = rows.split_at(cut);
        result.push(Node::new(id, level, page.iter().copied())?);
        rows = rest;
        bytes -= used;
    }
    result.push(Node::new(id, level, rows.iter().copied())?);
    Ok(result)
}

/// The records of a parent that lead to `nodes`, stored in `blocks`.
fn links<'a>(nodes: &'a [Arc<Node>], blocks: &'a [[u8; 8]]) -> impl Iterator<Item = Rec<'a>> {
    nodes.iter().zip(blocks).map(|(n, block)| Rec { key: n.rec(0).key, value: block })
}

const GENERATION: usize = 1024;

/// Checked and decoded blocks of the committed trees, at most two generations of them.
/// A full young generation becomes the old one, whose unused nodes are then dropped.
#[derive(Default)]
pub(crate) struct Clean {
    young: BTreeMap<u64, Arc<Node>>,
    old: BTreeMap<u64, Arc<Node>>,
}

impl Clean {
    pub fn get(&mut self, block: u64) -> Option<Arc<Node>> {
        if let Some(node) = self.young.get(&block) { return Some(node.clone()) }
        let node = self.old.get(&block)?.clone();
        self.insert(block, node.clone());
        Some(node)
    }

    pub fn insert(&mut self, block: u64, node: Arc<Node>) {
        self.old.remove(&block);
        if self.young.len() >= GENERATION { self.old = core::mem::take(&mut self.young) }
        self.young.insert(block, node);
    }

    #[cfg(test)]
    pub fn remove(&mut self, block: u64) {
        self.young.remove(&block);
        self.old.remove(&block);
    }

    pub fn retain(&mut self, keep: impl Fn(u64) -> bool) {
        self.young.retain(|&b, _| keep(b));
        self.old.retain(|&b, _| keep(b));
    }

    #[cfg(test)]
    pub fn iter(&self) -> impl Iterator<Item = (u64, &Arc<Node>)> {
        self.young.iter().chain(&self.old).map(|(&b, node)| (b, node))
    }
}

impl<D: MpfsBlockDevice> Mpfs<D> {
    pub(crate) fn node(&mut self, id: u8, block: u64) -> Result<Arc<Node>> {
        if let Some(node) = self.dirty.get(&block) {
            ensure(node.id() == id)?;
            return Ok(node.clone())
        }
        // The space indexes are read once and replaced by every commit.
        if id != FS && id != SNAPS { return Node::read(&mut self.dev, &self.sb, id, block) }
        if let Some(node) = self.clean.get(block) {
            ensure(node.id() == id)?;
            return Ok(node)
        }
        let node = Node::read(&mut self.dev, &self.sb, id, block)?;
        self.clean.insert(block, node.clone());
        Ok(node)
    }

    fn leaf(&mut self, id: u8, mut block: u64, key: &[u8]) -> Result<Arc<Node>> {
        let mut parent = MAX_LEVEL + 1;
        loop {
            let node = self.node(id, block)?;
            ensure(node.level() < parent)?;
            if node.level() == 0 { return Ok(node) }
            parent = node.level();
            block = node.rec(node.child(key)).ptr()?;
        }
    }

    pub(crate) fn get(&mut self, id: u8, root: u64, key: &[u8]) -> Result<Row> {
        let node = self.leaf(id, root, key)?;
        let at = node.find(key).map_err(|_| Error::NotFound)?;
        Ok(Row { node, at })
    }

    pub(crate) fn floor(&mut self, root: u64, key: &[u8]) -> Result<Option<Row>> {
        let node = self.leaf(FS, root, key)?;
        Ok(node.upper(key).checked_sub(1).map(|at| Row { node, at }))
    }

    /// Gives `visit` the records from `start` on (after it, if `exclusive`) that begin with
    /// `prefix` and come before `end`, until it returns false. Descends once to the lower bound.
    /// Successive leaves come from the ancestors, so pagination needs no mutable sibling links.
    pub(crate) fn range(&mut self, id: u8, root: u64, start: &[u8], exclusive: bool,
        prefix: &[u8], end: Option<&[u8]>, mut visit: impl FnMut(&Row) -> Result<bool>) -> Result<()> {
        // By level: the ancestor there, and its next child.
        let mut path: [Option<Row>; MAX_LEVEL as usize + 1] = Default::default();
        let mut block = root;
        let mut parent = MAX_LEVEL + 1;
        loop {
            let node = self.node(id, block)?;
            ensure(node.level() < parent)?;
            if node.level() > 0 {
                parent = node.level();
                let at = node.child(start);
                block = node.rec(at).ptr()?;
                path[parent as usize] = Some(Row { node, at: at + 1 });
                continue
            }
            let at = if exclusive { node.upper(start) } else { node.lower(start) };
            let mut row = Row { node, at };
            while row.at < row.node.len() {
                let key = row.rec().key;
                if !key.starts_with(prefix) || end.is_some_and(|k| !compare(key, k).is_lt()) { return Ok(()) }
                if !visit(&row)? { return Ok(()) }
                row.at += 1;
            }
            let Some(up) = path.iter_mut().flatten().find(|up| up.at < up.node.len()) else { return Ok(()) };
            parent = up.node.level();
            block = up.rec().ptr()?;
            up.at += 1;
        }
    }

    fn stage_all(&mut self, nodes: &[Arc<Node>]) -> Result<Vec<[u8; 8]>> {
        nodes.iter().map(|n| Ok(self.stage(n.clone())?.to_le_bytes())).collect()
    }

    /// The nodes that replace `root`: none if nothing is left in it.
    fn edit(&mut self, id: u8, root: u64, key: &[u8], value: Option<&[u8]>,
        parent: u8) -> Result<Vec<Arc<Node>>> {
        let node = self.node(id, root)?;
        let level = node.level();
        ensure(level < parent)?;
        let mut rows = Vec::with_capacity(node.len() + 3);
        if level == 0 {
            let (at, rest) = match node.find(key) {
                Ok(i) => (i, i + 1),
                Err(_) if value.is_none() => return Err(Error::NotFound),
                Err(i) => (i, i),
            };
            rows.extend(node.span(0..at));
            rows.extend(value.map(|value| Rec { key, value }));
            rows.extend(node.span(rest..node.len()));
            return if rows.is_empty() { Ok(Vec::new()) } else { split(id, 0, &rows) }
        }
        let mut at = node.child(key);
        let mut rest = at + 1;
        let mut children = self.edit(id, node.rec(at).ptr()?, key, value, level)?;
        if children.len() == 1 && children[0].bytes() < BODY / 3 && node.len() > 1 {
            // Merge with the left sibling, the first child with its right one.
            let left = at != 0;
            if left { at -= 1 } else { rest += 1 }
            let sibling = self.node(id, node.rec(if left { at } else { rest - 1 }).ptr()?)?;
            let child = &children[0];
            ensure(child.level() == sibling.level())?;
            let (a, b) = if left { (&sibling, child) } else { (child, &sibling) };
            let merged: Vec<_> = a.recs().chain(b.recs()).collect();
            children = split(id, child.level(), &merged)?;
        }
        let blocks = self.stage_all(&children)?;
        rows.extend(node.span(0..at));
        rows.extend(links(&children, &blocks));
        rows.extend(node.span(rest..node.len()));
        if rows.is_empty() { Ok(Vec::new()) } else { split(id, level, &rows) }
    }

    /// `update` for a tree nothing else in this operation refers to. What the operation itself
    /// wrote of the old path is free again at once: any number of these edits in a row takes
    /// the space of about two paths.
    pub(crate) fn replace(&mut self, id: u8, root: u64, key: &[u8], value: Option<&[u8]>) -> Result<u64> {
        let mut path = [0; MAX_LEVEL as usize + 1];
        let mut depth = 0;
        let mut block = root;
        loop {
            *path.get_mut(depth).ok_or(Error::Corrupt)? = block;
            depth += 1;
            let node = self.node(id, block)?;
            if node.level() == 0 { break }
            block = node.rec(node.child(key)).ptr()?;
        }
        let root = self.update(id, root, key, value)?;
        for &b in &path[..depth] {
            if self.space.as_mut().unwrap().unstage(b)? { self.dirty.remove(&b); }
        }
        Ok(root)
    }

    pub(crate) fn update(&mut self, id: u8, root: u64, key: &[u8], value: Option<&[u8]>) -> Result<u64> {
        let nodes = self.edit(id, root, key, value, MAX_LEVEL + 1)?;
        match &nodes[..] {
            [] => self.stage(Node::new(id, 0, [])?),
            [node] if node.level() != 0 && node.len() == 1 => node.rec(0).ptr(),
            [node] => self.stage(node.clone()),
            [first, ..] => {
                let level = first.level() + 1;
                if level > MAX_LEVEL { return Err(Error::TooLarge) }
                let blocks = self.stage_all(&nodes)?;
                self.stage(Node::new(id, level, links(&nodes, &blocks))?)
            }
        }
    }
}

// Free and refcount records and their separators are two u64s.
pub(crate) const FANOUT: usize = BODY / (SLOT + 16);
