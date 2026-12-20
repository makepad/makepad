//! Internal entries are (minimum key in child, child block). Immutable
//! paths let an operation publish both sides of a rename in one step.
use crate::{format::*, fs::{EXTENT, ORPHAN}, Error, Mpfs, MpfsBlockDevice, Result};
use alloc::{collections::BTreeMap, sync::Arc, vec, vec::Vec};
use core::cmp::Ordering;

const HEADER: usize = 32;
const SLOT: usize = 6; // payload offset, key length, value length
const BODY: usize = BLOCK_SIZE - HEADER;
pub(crate) const MAX_LEVEL: u8 = 5;

#[derive(Clone, Debug)]
pub(crate) struct Row {
    pub key: Vec<u8>,
    pub value: Vec<u8>,
}

impl Row {
    pub fn new(key: Vec<u8>, value: Vec<u8>) -> Self { Self { key, value } }

    pub fn link(key: Vec<u8>, block: u64) -> Self {
        Self::new(key, block.to_le_bytes().to_vec())
    }

    pub fn ptr(&self) -> Result<u64> {
        ensure(self.value.len() == 8)?;
        int(&self.value, 0)
    }

    fn len(&self) -> usize { SLOT + self.key.len() + self.value.len() }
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

#[derive(Clone, Debug)]
pub(crate) struct Node {
    pub id: u8,
    pub level: u8,
    pub rows: Vec<Row>,
}

impl Node {
    pub fn empty(id: u8) -> Self { Self { id, level: 0, rows: Vec::new() } }

    fn bytes(&self) -> usize { self.rows.iter().map(Row::len).sum() }

    pub fn encode(&self, block: u64, txg: u64) -> Result<Block> {
        if self.bytes() > BODY { return Err(Error::TooLarge) }
        let mut b = [0; BLOCK_SIZE];
        b[..4].copy_from_slice(b"MPBT");
        b[4] = self.level;
        b[5] = self.id;
        b[6..8].copy_from_slice(&(self.rows.len() as u16).to_le_bytes());
        b[8..16].copy_from_slice(&txg.to_le_bytes());
        b[16..24].copy_from_slice(&block.to_le_bytes());
        let mut pos = BLOCK_SIZE;
        for (i, row) in self.rows.iter().enumerate() {
            pos -= row.value.len();
            b[pos..pos + row.value.len()].copy_from_slice(&row.value);
            pos -= row.key.len();
            b[pos..pos + row.key.len()].copy_from_slice(&row.key);
            let slot = HEADER + i * SLOT;
            for (dst, n) in b[slot..slot + SLOT].chunks_exact_mut(2)
                .zip([pos, row.key.len(), row.value.len()]) {
                dst.copy_from_slice(&(n as u16).to_le_bytes());
            }
        }
        seal(&mut b, 24);
        Ok(b)
    }

    pub fn read(dev: &mut impl MpfsBlockDevice, sb: &Superblock, id: u8, block: u64) -> Result<Self> {
        ensure((SLOTS..sb.total_blocks).contains(&block))?;
        let mut b = [0; BLOCK_SIZE];
        dev.read_block(block, &mut b)?;
        verify(&mut b, 24)?;
        Self::decode(&b, sb, id, block)
    }

    // Recovery may follow child addresses from a damaged internal page.
    // Every child is still independently CRC checked before accepting data.
    pub fn children(dev: &mut impl MpfsBlockDevice, sb: &Superblock, id: u8, block: u64) -> Result<Vec<u64>> {
        ensure((SLOTS..sb.total_blocks).contains(&block))?;
        let mut b = [0; BLOCK_SIZE];
        dev.read_block(block, &mut b)?;
        let n = Self::decode(&b, sb, id, block)?;
        ensure(n.level > 0)?;
        n.rows.iter().map(Row::ptr).collect()
    }

    pub(crate) fn decode(b: &[u8], sb: &Superblock, id: u8, block: u64) -> Result<Self> {
        let level = b[4];
        let count = int16(b, 6)?;
        ensure(&b[..4] == b"MPBT" && b[5] == id && level <= MAX_LEVEL && int(b, 16)? == block
            && (1..=sb.txg).contains(&int(b, 8)?) && int32(b, 28)? == 0
            && count <= BODY / SLOT && (level == 0 || count > 0))?;
        let mut rows = Vec::with_capacity(count);
        let mut end = BLOCK_SIZE;
        for i in 0..count {
            let at = HEADER + i * SLOT;
            let pos = int16(b, at)?;
            let mid = pos + int16(b, at + 2)?;
            ensure(pos >= HEADER + count * SLOT && mid + int16(b, at + 4)? == end)?;
            let key = &b[pos..mid];
            ensure(if id == FS { key.len() >= 9 } else { key.len() == 8 })?;
            if let Some(prev) = rows.last() {
                let prev: &Row = prev;
                ensure(compare(&prev.key, key).is_lt())?;
            }
            ensure(level == 0 || end - mid == 8)?;
            rows.push(Row::new(key.to_vec(), b[mid..end].to_vec()));
            end = pos;
        }
        Ok(Self { id, level, rows })
    }

    fn upper(&self, key: &[u8]) -> usize {
        self.rows.partition_point(|r| !compare(&r.key, key).is_gt())
    }

    fn child(&self, key: &[u8]) -> usize { self.upper(key).saturating_sub(1) }

    // One insertion can require three pages if a large value lands in
    // the middle of two half-page values.
    fn split(mut self) -> Result<Vec<Self>> {
        let mut result = Vec::new();
        let mut bytes = self.bytes();
        while bytes > BODY {
            let mut used = 0;
            let mut cut = 0;
            for row in &self.rows {
                if row.len() > BODY { return Err(Error::TooLarge) }
                if used + row.len() > BODY { break }
                used += row.len();
                cut += 1;
                if used >= bytes / 2 && bytes - used <= BODY { break }
            }
            let rest = self.rows.split_off(cut);
            result.push(Self { id: self.id, level: self.level, rows: self.rows });
            self.rows = rest;
            bytes -= used;
        }
        result.push(self);
        Ok(result)
    }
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

    pub fn remove(&mut self, block: u64) {
        self.young.remove(&block);
        self.old.remove(&block);
    }

    #[cfg(test)]
    pub fn iter(&self) -> impl Iterator<Item = (u64, &Arc<Node>)> {
        self.young.iter().chain(&self.old).map(|(&b, node)| (b, node))
    }
}

impl<D: MpfsBlockDevice> Mpfs<D> {
    pub(crate) fn node(&mut self, id: u8, block: u64) -> Result<Arc<Node>> {
        if let Some(node) = self.dirty.get(&block) {
            ensure(node.id == id)?;
            return Ok(node.clone())
        }
        // The space indexes are read once and replaced by every commit.
        if id != FS && id != SNAPS { return Node::read(&mut self.dev, &self.sb, id, block).map(Arc::new) }
        if let Some(node) = self.clean.get(block) {
            ensure(node.id == id)?;
            return Ok(node)
        }
        let node = Arc::new(Node::read(&mut self.dev, &self.sb, id, block)?);
        self.clean.insert(block, node.clone());
        Ok(node)
    }

    fn leaf(&mut self, id: u8, mut block: u64, key: &[u8]) -> Result<Arc<Node>> {
        let mut parent = MAX_LEVEL + 1;
        loop {
            let node = self.node(id, block)?;
            ensure(node.level < parent)?;
            if node.level == 0 { return Ok(node) }
            parent = node.level;
            block = node.rows[node.child(key)].ptr()?;
        }
    }

    pub(crate) fn get(&mut self, id: u8, root: u64, key: &[u8]) -> Result<Vec<u8>> {
        let node = self.leaf(id, root, key)?;
        let i = node.rows.binary_search_by(|row| compare(&row.key, key)).map_err(|_| Error::NotFound)?;
        Ok(node.rows[i].value.clone())
    }

    pub(crate) fn floor(&mut self, root: u64, key: &[u8]) -> Result<Option<Row>> {
        let leaf = self.leaf(FS, root, key)?;
        Ok(leaf.upper(key).checked_sub(1).map(|i| leaf.rows[i].clone()))
    }

    /// Descend once to the lower bound. Successive leaves come from
    /// the ancestor stack, so pagination needs no mutable sibling links.
    pub(crate) fn range(&mut self, id: u8, root: u64, start: &[u8], exclusive: bool,
        prefix: &[u8], limit: usize, end: Option<&[u8]>) -> Result<Vec<Row>> {
        let mut out = Vec::new();
        let mut stack = vec![(root, MAX_LEVEL + 1)];
        while let Some((block, parent)) = stack.pop() {
            if out.len() == limit { break }
            let node = self.node(id, block)?;
            ensure(node.level < parent)?;
            if node.level > 0 {
                for row in node.rows[node.child(start)..].iter().rev() {
                    stack.push((row.ptr()?, node.level));
                }
            } else {
                let i = node.rows.partition_point(|r| {
                    let order = compare(&r.key, start);
                    order.is_lt() || (exclusive && order.is_eq())
                });
                for row in &node.rows[i..] {
                    if !row.key.starts_with(prefix) || end.is_some_and(|k| !compare(&row.key, k).is_lt()) { return Ok(out) }
                    out.push(row.clone());
                    if out.len() == limit { return Ok(out) }
                }
            }
        }
        Ok(out)
    }

    fn links(&mut self, nodes: Vec<Node>) -> Result<Vec<Row>> {
        let mut links = Vec::new();
        for n in nodes {
            let key = n.rows.first().ok_or(Error::Corrupt)?.key.clone();
            links.push(Row::link(key, self.stage(n)?));
        }
        Ok(links)
    }

    fn edit(&mut self, id: u8, root: u64, key: Vec<u8>, value: Option<Vec<u8>>,
        parent: u8) -> Result<Vec<Node>> {
        let mut node = (*self.node(id, root)?).clone();
        ensure(node.level < parent)?;
        if node.level == 0 {
            match (node.rows.binary_search_by(|r| compare(&r.key, &key)), value) {
                (Ok(i), Some(v)) => node.rows[i].value = v,
                (Ok(i), None) => { node.rows.remove(i); }
                (Err(i), Some(v)) => node.rows.insert(i, Row::new(key, v)),
                (Err(_), None) => return Err(Error::NotFound),
            }
        } else {
            let mut i = node.child(&key);
            let child = node.rows.remove(i).ptr()?;
            let mut children = self.edit(id, child, key, value, node.level)?;
            if children.len() == 1 && children[0].bytes() < BODY / 3 && !node.rows.is_empty() {
                let left = i != 0;
                if left { i -= 1 }
                let sibling = self.node(id, node.rows.remove(i).ptr()?)?;
                let mut merged = children.remove(0);
                ensure(merged.level == sibling.level)?;
                if left {
                    merged.rows.splice(..0, sibling.rows.iter().cloned());
                } else {
                    merged.rows.extend(sibling.rows.iter().cloned());
                }
                children = merged.split()?;
            }
            node.rows.splice(i..i, self.links(children)?);
        }
        if node.rows.is_empty() { Ok(Vec::new()) } else { node.split() }
    }

    pub(crate) fn update(&mut self, id: u8, root: u64, key: Vec<u8>,
        value: Option<Vec<u8>>) -> Result<u64> {
        let mut nodes = self.edit(id, root, key, value, MAX_LEVEL + 1)?;
        match nodes.len() {
            0 => self.stage(Node::empty(id)),
            1 => {
                let node = nodes.remove(0);
                if node.level != 0 && node.rows.len() == 1 { node.rows[0].ptr() }
                else { self.stage(node) }
            }
            _ => {
                let level = nodes[0].level + 1;
                if level > MAX_LEVEL { return Err(Error::TooLarge) }
                let rows = self.links(nodes)?;
                self.stage(Node { id, level, rows })
            }
        }
    }
}

// Free and refcount records and their separators are two u64s.
pub(crate) const FANOUT: usize = BODY / (SLOT + 16);
