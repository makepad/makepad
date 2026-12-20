//! Compact slotted pages. Separators are opaque fences and have their own
//! overflow storage. Child pointers and complete cells move together.
use crate::{
    format::{
        check, get16, get32, get64, put16, put64, valid, MAX_INLINE_KEY, MAX_INLINE_VALUE,
        overflow_fits, MIN_PAGE_BYTES, OVERFLOW_CAP, OVERFLOW_HEADER, OVERFLOW_KEY_PREFIX, PAGE_SIZE,
    },
    blob_store, BlobId, BlobInfo, BlobPin, Page, PageId, ReadSnapshot, Result, StoreError, WriteTx,
};
use std::{
    cmp::Ordering,
    collections::BTreeSet,
    ops::{Bound, Range},
    sync::Arc,
};

const LEAF: u8 = 1;
const INTERNAL: u8 = 2;
const OVERFLOW: u8 = 3;
const OVERFLOW_DESCRIPTOR: usize = 12;
const LEAF_CELL_HEADER: usize = 5;
const INTERNAL_CELL_HEADER: usize = 11;
const PRIVATE: &[u8] = &[0xfe];

pub(crate) trait Pages {
    fn ensure_readable(&self) -> Result<()> { Ok(()) }
    /// Returns an immutable, checksum- and layout-checked page.
    fn page(&self, id: PageId) -> Result<Arc<Page>>;
    fn root(&self) -> PageId;
    fn hwm(&self) -> PageId;
}

pub type Row = (Vec<u8>, Vec<u8>);

fn valid_id(id: PageId, hwm: u64) -> Result<()> {
    check(valid(id, hwm), "page reference")
}

pub(crate) fn write_overflow(tx: &mut WriteTx<'_>, data: &[u8]) -> Result<PageId> {
    let mut next = 0;
    for chunk in data.chunks(OVERFLOW_CAP).rev() {
        let mut page = [0; PAGE_SIZE];
        page[0] = OVERFLOW;
        put16(&mut page, 2, chunk.len() as u16);
        put64(&mut page, 16, next);
        page[OVERFLOW_HEADER..OVERFLOW_HEADER + chunk.len()].copy_from_slice(chunk);
        next = tx.store_page(page)?;
    }
    Ok(next)
}

fn walk_overflow(
    p: &impl Pages, mut id: PageId, mut bytes: usize,
    mut visit: impl FnMut(PageId, &[u8]) -> Result<()>,
) -> Result<()> {
    check(overflow_fits(bytes, p.hwm()), "impossible overflow length")?;
    let mut visited = BTreeSet::new();
    while bytes > 0 {
        valid_id(id, p.hwm())?;
        check(visited.insert(id), "overflow cycle")?;
        let page = p.page(id)?;
        let len = bytes.min(OVERFLOW_CAP);
        check(page[0] == OVERFLOW && usize::from(get16(&*page, 2)) == len, "overflow chunk size")?;
        visit(id, &page[OVERFLOW_HEADER..OVERFLOW_HEADER + len])?;
        bytes -= len;
        id = get64(&*page, 16);
    }
    check(id == 0, "trailing overflow pages")
}

pub(crate) fn read_overflow(p: &impl Pages, id: PageId, len: usize) -> Result<Vec<u8>> {
    Field { head: id, len, ..Field::default() }.read(p)
}

pub(crate) fn retire_overflow(tx: &mut WriteTx<'_>, id: PageId, len: usize) -> Result<()> {
    let mut pages = Vec::new();
    walk_overflow(tx, id, len, |id, _| {
        pages.push(id);
        Ok(())
    })?;
    for id in pages {
        tx.retire(id)?;
    }
    Ok(())
}

#[derive(Clone, Copy, Default)]
struct Field<'a> {
    inline: &'a [u8],
    head: PageId,
    len: usize,
}

impl Field<'_> {
    fn remaining(&self) -> usize {
        self.len - self.inline.len()
    }

    fn read(&self, p: &impl Pages) -> Result<Vec<u8>> {
        self.read_checked(p, true, |_| Ok(()))
    }

    // Verification visits every page, but only keys need to be materialized for comparison.
    fn read_checked(
        &self, p: &impl Pages, materialize: bool, mut visit: impl FnMut(PageId) -> Result<()>,
    ) -> Result<Vec<u8>> {
        let mut out = if materialize { self.inline.to_vec() } else { Vec::new() };
        if self.head != 0 || self.remaining() != 0 {
            walk_overflow(p, self.head, self.remaining(), |id, data| {
                visit(id)?;
                if materialize { out.extend_from_slice(data); }
                Ok(())
            })?;
        }
        Ok(out)
    }

    fn retire(&self, tx: &mut WriteTx<'_>) -> Result<()> {
        if self.head != 0 {
            retire_overflow(tx, self.head, self.remaining())?;
        }
        Ok(())
    }

    fn compare(&self, p: &impl Pages, key: &[u8]) -> Result<Ordering> {
        if self.head == 0 {
            return Ok(self.inline.cmp(key));
        }
        let Some(mut tail) = key.strip_prefix(self.inline) else {
            return Ok(self.inline.cmp(key));
        };
        // A probe never assembles a second copy of a potentially huge key.
        let mut order = Ordering::Equal;
        walk_overflow(p, self.head, self.remaining(), |_, chunk| {
            if order.is_eq() {
                let n = chunk.len().min(tail.len());
                order = chunk.cmp(&tail[..n]);
                tail = &tail[n..];
            }
            Ok(())
        })?;
        Ok(order.then(self.len.cmp(&key.len())))
    }
}

struct Cell<'a> {
    key: Field<'a>,
    value: Field<'a>,
    size: usize,
}

// A leaf cell and an internal separator have the same key encoding after the child id.
struct FieldLayout {
    flag: u8,
    length_offset: usize,
    max_inline: usize,
    overflow_prefix: usize,
}

const KEY: FieldLayout = FieldLayout {
    flag: 1, length_offset: 1, max_inline: MAX_INLINE_KEY, overflow_prefix: OVERFLOW_KEY_PREFIX,
};
const VALUE: FieldLayout = FieldLayout {
    flag: 2, length_offset: 3, max_inline: MAX_INLINE_VALUE, overflow_prefix: 0,
};

impl FieldLayout {
    fn decode<'a>(&self, header: &[u8], src: &mut &'a [u8], hwm: u64) -> Result<Field<'a>> {
        let inline = get16(header, self.length_offset) as usize;
        let mut head = 0;
        let mut len = inline;
        if header[0] & self.flag != 0 {
            check(src.len() >= OVERFLOW_DESCRIPTOR && inline == self.overflow_prefix, "invalid overflow descriptor")?;
            len = get32(src, 0) as usize;
            head = get64(src, 4);
            valid_id(head, hwm)?;
            check(len > self.max_inline && overflow_fits(len - inline, hwm), "invalid overflow size")?;
            *src = &src[OVERFLOW_DESCRIPTOR..];
        }
        check(inline <= self.max_inline && inline <= src.len(), "invalid inline size")?;
        let (data, rest) = src.split_at(inline);
        *src = rest;
        Ok(Field { inline: data, head, len })
    }

    fn append(&self, tx: &mut WriteTx<'_>, out: &mut Vec<u8>, header: usize, bytes: &[u8]) -> Result<()> {
        let mut inline = bytes.len();
        if inline > self.max_inline {
            let total = u32::try_from(bytes.len()).map_err(|_| StoreError::Overflow)?;
            inline = self.overflow_prefix;
            out[header] |= self.flag;
            out.extend_from_slice(&total.to_le_bytes());
            out.extend_from_slice(&write_overflow(tx, &bytes[inline..])?.to_le_bytes());
        }
        put16(out, header + self.length_offset, inline as u16);
        out.extend_from_slice(&bytes[..inline]);
        Ok(())
    }
}

fn decode(data: &[u8], leaf: bool, hwm: u64) -> Result<Cell<'_>> {
    let (header, mut rest) = data.split_at_checked(if leaf { LEAF_CELL_HEADER } else { INTERNAL_CELL_HEADER })
        .ok_or(StoreError::Corrupt("cell outside page"))?;
    let fields = if leaf { header } else { &header[8..] };
    let allowed = if leaf { KEY.flag | VALUE.flag } else { KEY.flag };
    check(fields[0] & !allowed == 0, "invalid cell flags")?;
    if !leaf {
        valid_id(get64(header, 0), hwm)?;
    }
    let key = KEY.decode(fields, &mut rest, hwm)?;
    let value = if leaf { VALUE.decode(fields, &mut rest, hwm)? } else { Field::default() };
    Ok(Cell { key, value, size: data.len() - rest.len() })
}

fn header(leaf: bool) -> usize {
    if leaf { 24 } else { 32 }
}

fn slots(page: &Page) -> usize {
    get16(page, 2) as usize
}

fn offset(page: &Page, i: usize) -> usize {
    get16(page, header(page[0] == LEAF) + 2 * i) as usize
}

fn at(page: &Page, i: usize, hwm: u64) -> Result<Cell<'_>> {
    decode(&page[offset(page, i)..], page[0] == LEAF, hwm)
}

pub(crate) fn validate_page(page: &Page, hwm: u64) -> Result<()> {
    let leaf = page[0] == LEAF;
    let n = slots(page);
    let start = get16(page, 16) as usize;
    let end = get16(page, 18) as usize;
    let gaps = get16(page, 20) as usize;
    if (!leaf && page[0] != INTERNAL) || page[1] != 0 || n == 0
        || start != header(leaf) + 2 * n || start > end || end + gaps > page.len()
        || get16(page, 22) != 0
    {
        return Err(StoreError::Corrupt("invalid slot directory"));
    }
    if !leaf {
        valid_id(get64(page, 24), hwm)?;
    }
    // Packed pages have descending contiguous offsets. Only a fragmented
    // or physically reordered page needs an interval sort.
    let mut tail = page.len();
    let mut used = 0;
    let mut compact = true;
    for i in 0..n {
        let pos = offset(page, i);
        check((end..page.len()).contains(&pos), "slot outside payload")?;
        let cell = decode(&page[pos..], leaf, hwm)?;
        compact &= pos + cell.size == tail;
        used += cell.size;
        tail = pos;
    }
    check(end + gaps + used == page.len(), "inconsistent free space")?;
    if !compact {
        let mut positions = (0..n).map(|i| offset(page, i)).collect::<Vec<_>>();
        positions.sort_unstable();
        for pair in positions.windows(2) {
            let size = decode(&page[pair[0]..], leaf, hwm)?.size;
            check(pair[0] + size <= pair[1], "overlapping cells")?;
        }
    }
    Ok(())
}

/// Outgoing references in a validated, newly written tree page. Zero
/// remaining bytes denotes a subtree, otherwise a dedicated overflow chain.
pub(crate) fn references(page: &Page, hwm: u64) -> Result<Vec<(u64, usize)>> {
    let mut links = Vec::new();
    if page[0] == INTERNAL {
        for i in 0..=slots(page) { links.push((child(page, i), 0)); }
    }
    for i in 0..slots(page) {
        let c = at(page, i, hwm)?;
        for field in [c.key, c.value] {
            if field.head != 0 { links.push((field.head, field.remaining())); }
        }
    }
    Ok(links)
}

fn tree_page(p: &impl Pages, id: PageId, depth: usize) -> Result<Arc<Page>> {
    // At least two children per internal page, so more than 64 levels
    // would require more leaves than the entire PageId address space.
    check(depth < PageId::BITS as usize, "tree cycle or impossible depth")?;
    valid_id(id, p.hwm())?;
    let page = p.page(id)?;
    check(matches!(page[0], LEAF | INTERNAL) && slots(&page) != 0, "expected nonempty tree page")?;
    Ok(page)
}

fn child(page: &Page, i: usize) -> PageId {
    get64(page, if i == 0 { 24 } else { offset(page, i - 1) })
}

/// Find the first key greater than (or greater than or equal to) the probe.
fn partition(p: &impl Pages, page: &Page, key: &[u8], after_equal: bool) -> Result<usize> {
    let (mut lo, mut hi) = (0, slots(page));
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let cmp = at(page, mid, p.hwm())?.key.compare(p, key)?;
        if cmp.is_lt() || (after_equal && cmp.is_eq()) {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    Ok(lo)
}

struct Hit {
    page: Arc<Page>,
    index: usize,
}

impl Hit {
    fn cell(&self, p: &impl Pages) -> Result<Cell<'_>> {
        at(&self.page, self.index, p.hwm())
    }

    fn row(&self, p: &impl Pages) -> Result<Row> {
        let cell = self.cell(p)?;
        Ok((cell.key.read(p)?, cell.value.read(p)?))
    }
}

// A seek retains just the closest neighbouring subtree. If the leaf misses
// at its boundary, descend that subtree once to its opposite extreme.
fn locate(p: &impl Pages, key: &[u8], forward: bool, inclusive: bool) -> Result<Option<Hit>> {
    p.ensure_readable()?;
    let mut id = p.root();
    let mut next = 0;
    let mut depth = 0;
    let mut edge = false;
    while id != 0 {
        let page = tree_page(p, id, depth)?;
        let n = slots(&page);
        let i = if edge {
            if forward { 0 } else { n }
        } else {
            partition(p, &page, key, page[0] == INTERNAL || forward != inclusive)?
        };
        if page[0] == INTERNAL {
            if forward && i < n {
                next = child(&page, i + 1);
            } else if !forward && i > 0 {
                next = child(&page, i - 1);
            }
            id = child(&page, i);
            depth += 1;
        } else if (forward && i < n) || (!forward && i > 0) {
            return Ok(Some(Hit { page, index: if forward { i } else { i - 1 } }));
        } else {
            id = next;
            depth = 0;
            edge = true;
        }
    }
    Ok(None)
}

pub(crate) fn seek(
    p: &impl Pages, key: &[u8], forward: bool, inclusive: bool,
) -> Result<Option<Row>> {
    locate(p, key, forward, inclusive)?.map(|hit| hit.row(p)).transpose()
}

fn exact(p: &impl Pages, key: &[u8]) -> Result<Option<Hit>> {
    let Some(hit) = locate(p, key, true, true)? else { return Ok(None) };
    Ok(hit.cell(p)?.key.compare(p, key)?.is_eq().then_some(hit))
}

pub(crate) fn get(p: &impl Pages, key: &[u8]) -> Result<Option<Vec<u8>>> {
    exact(p, key)?.map(|hit| hit.cell(p)?.value.read(p)).transpose()
}

fn separator(tx: &mut WriteTx<'_>, right: PageId, left_max: &[u8], right_min: &[u8]) -> Result<Vec<u8>> {
    check(left_max < right_min, "unordered leaves")?;
    let same = left_max.iter().zip(right_min).take_while(|(a, b)| a == b).count();
    let key = &right_min[..=same];
    let mut out = vec![0; INTERNAL_CELL_HEADER];
    put64(&mut out, 0, right);
    KEY.append(tx, &mut out, 8, key)?;
    Ok(out)
}

// The arena holds encoded cells, including overflow descriptors. Compaction
// on every CoW write makes split decisions independent of fragmentation.
#[derive(Clone, Default)]
struct Node {
    left: PageId,
    arena: Vec<u8>,
    cells: Vec<Range<usize>>,
}

impl Node {
    fn load(page: &Page, hwm: u64) -> Result<Self> {
        let mut cells = Vec::with_capacity(slots(page) + 1);
        for i in 0..slots(page) {
            let start = offset(page, i);
            let cell = decode(&page[start..], page[0] == LEAF, hwm)?;
            cells.push(start..start + cell.size);
        }
        let left = if page[0] == INTERNAL { get64(page, 24) } else { 0 };
        Ok(Self { left, arena: page.to_vec(), cells })
    }

    fn leaf(&self) -> bool {
        self.left == 0
    }

    fn cap(&self) -> usize {
        PAGE_SIZE - header(self.leaf())
    }

    fn used(&self) -> usize {
        self.cells.iter().map(|r| r.len() + 2).sum()
    }

    fn cell(&self, i: usize) -> &[u8] {
        &self.arena[self.cells[i].clone()]
    }

    fn insert(&mut self, i: usize, bytes: &[u8]) {
        let start = self.arena.len();
        self.arena.extend_from_slice(bytes);
        self.cells.insert(i, start..self.arena.len());
    }

    fn child(&self, i: usize) -> PageId {
        if i == 0 { self.left } else { get64(self.cell(i - 1), 0) }
    }

    fn set_child(&mut self, i: usize, id: PageId) {
        if i == 0 {
            self.left = id;
        } else {
            put64(&mut self.arena, self.cells[i - 1].start, id);
        }
    }

    fn edit_leaf(
        &mut self, tx: &mut WriteTx<'_>, key: &[u8], value: Option<&[u8]>, i: usize,
    ) -> Result<bool> {
        let mut cell = vec![0; LEAF_CELL_HEADER];
        let mut found = false;
        if i < self.cells.len() {
            let prev = self.cell(i);
            let old = decode(prev, true, tx.hwm())?;
            if old.key.compare(tx, key)?.is_eq() {
                found = true;
                tx.meta.live_kv_bytes = tx.meta.live_kv_bytes
                    .checked_sub(old.key.len as u64 + old.value.len as u64)
                    .ok_or(StoreError::Corrupt("live byte underflow"))?;
                old.value.retire(tx)?;
                if value.is_some() {
                    // Updating a value transfers the original key chain.
                    let descriptor = if old.key.head == 0 { 0 } else { OVERFLOW_DESCRIPTOR };
                    let end = LEAF_CELL_HEADER + old.key.inline.len() + descriptor;
                    cell[0] = prev[0] & KEY.flag;
                    put16(&mut cell, KEY.length_offset, old.key.inline.len() as u16);
                    cell.extend_from_slice(&prev[LEAF_CELL_HEADER..end]);
                } else {
                    old.key.retire(tx)?;
                }
                self.cells.remove(i);
            }
        }
        let Some(value) = value else { return Ok(found) };
        if !found {
            KEY.append(tx, &mut cell, 0, key)?;
        }
        VALUE.append(tx, &mut cell, 0, value)?;
        tx.meta.live_kv_bytes = tx.meta.live_kv_bytes
            .checked_add(key.len() as u64 + value.len() as u64)
            .ok_or(StoreError::Overflow)?;
        self.insert(i, &cell);
        Ok(true)
    }

    /// The promoted internal cell consumes no space on either child.
    fn pivot(&self) -> Option<usize> {
        let used = self.used();
        let mut left = 0;
        let mut best = None;
        let mut diff = usize::MAX;
        for i in 1..self.cells.len() {
            left += self.cells[i - 1].len() + 2;
            let promoted = if self.leaf() { 0 } else { self.cells[i].len() + 2 };
            let right = used - left - promoted;
            let feasible = MIN_PAGE_BYTES..=self.cap();
            if feasible.contains(&left) && feasible.contains(&right) && left.abs_diff(right) < diff {
                best = Some(i);
                diff = left.abs_diff(right);
            }
        }
        best
    }

    fn pack(&self, tx: &mut WriteTx<'_>, left: PageId, range: Range<usize>) -> Result<PageId> {
        let mut page = [0; PAGE_SIZE];
        page[0] = if left == 0 { LEAF } else { INTERNAL };
        put16(&mut page, 2, range.len() as u16);
        let mut slot = header(left == 0);
        if left != 0 {
            put64(&mut page, 24, left);
        }
        let mut end = page.len();
        for i in range {
            let bytes = self.cell(i);
            check(end >= bytes.len() + slot + 2, "page over capacity")?;
            end -= bytes.len();
            page[end..end + bytes.len()].copy_from_slice(bytes);
            put16(&mut page, slot, end as u16);
            slot += 2;
        }
        put16(&mut page, 16, slot as u16);
        put16(&mut page, 18, end as u16);
        tx.store_page(page)
    }

    fn store(&self, tx: &mut WriteTx<'_>, pivot: Option<usize>) -> Result<(PageId, Option<Vec<u8>>)> {
        let Some(i) = pivot else {
            return Ok((self.pack(tx, self.left, 0..self.cells.len())?, None));
        };
        let left = self.pack(tx, self.left, 0..i)?;
        let fence = if self.leaf() {
            let right = self.pack(tx, 0, i..self.cells.len())?;
            let a = decode(self.cell(i - 1), true, tx.hwm())?.key.read(tx)?;
            let b = decode(self.cell(i), true, tx.hwm())?.key.read(tx)?;
            separator(tx, right, &a, &b)?
        } else {
            let right = self.pack(tx, self.child(i + 1), i + 1..self.cells.len())?;
            // Move the pivot and its dedicated overflow chain up one level.
            let mut fence = self.cell(i).to_vec();
            put64(&mut fence, 0, right);
            fence
        };
        Ok((left, Some(fence)))
    }

    fn join(&self, right: &Self, fence: &[u8]) -> Result<Self> {
        check(self.leaf() == right.leaf(), "mixed sibling depths")?;
        let mut merged = self.clone();
        if !self.leaf() {
            let i = merged.cells.len();
            merged.insert(i, fence);
            merged.set_child(i + 1, right.left);
        }
        for i in 0..right.cells.len() {
            merged.insert(merged.cells.len(), right.cell(i));
        }
        Ok(merged)
    }

    fn rebalance(&mut self, tx: &mut WriteTx<'_>, i: usize, node: &Self) -> Result<()> {
        let mut neighbours = Vec::new();
        for j in i.saturating_sub(1)..=(i + 1).min(self.cells.len()) {
            if j != i {
                let page = tree_page(tx, self.child(j), 0)?;
                neighbours.push((j, Node::load(&page, tx.hwm())?));
            }
        }
        neighbours.sort_by_key(|(_, n)| std::cmp::Reverse(n.used()));
        let mut choice = None;
        for (j, sibling) in neighbours {
            let at = i.min(j);
            let fence = self.cell(at);
            let merged = if j < i { sibling.join(node, fence)? } else { node.join(&sibling, fence)? };
            let pivot = merged.pivot();
            if pivot.is_some() {
                choice = Some((j, merged, pivot));
                break;
            }
            if choice.is_none() && merged.used() <= merged.cap() {
                choice = Some((j, merged, None));
            }
        }
        let (j, merged, pivot) = choice.ok_or(StoreError::Corrupt("no feasible sibling balance"))?;
        let at = i.min(j);
        tx.retire(self.child(j))?;
        if node.leaf() {
            decode(self.cell(at), false, tx.hwm())?.key.retire(tx)?;
        }
        self.cells.remove(at);
        let (left, fence) = merged.store(tx, pivot)?;
        self.set_child(at, left);
        if let Some(fence) = fence {
            self.insert(at, &fence);
        }
        Ok(())
    }

    fn split_if_needed(&self) -> Result<Option<usize>> {
        if self.used() <= self.cap() {
            Ok(None)
        } else {
            self.pivot().map(Some).ok_or(StoreError::Corrupt("no feasible split"))
        }
    }
}

fn edit(tx: &mut WriteTx<'_>, key: &[u8], value: Option<&[u8]>) -> Result<bool> {
    tx.ensure_readable()?;
    let mut path = Vec::new();
    let mut id = tx.root();
    let (mut node, pos) = loop {
        if id == 0 {
            break (Node::default(), 0);
        }
        let page = tree_page(tx, id, path.len())?;
        let i = partition(tx, &page, key, page[0] == INTERNAL)?;
        let node = Node::load(&page, tx.hwm())?;
        if node.leaf() {
            break (node, i);
        }
        path.push((id, node, i));
        id = child(&page, i);
    };
    if !node.edit_leaf(tx, key, value, pos)? {
        return Ok(false);
    }
    loop {
        if id != 0 {
            tx.retire(id)?;
        }
        let Some((parent_id, mut parent, i)) = path.pop() else {
            tx.meta.data_root = if node.cells.is_empty() {
                node.left // Collapse a one-child root or empty the tree.
            } else {
                let (left, fence) = node.store(tx, node.split_if_needed()?)?;
                if let Some(fence) = fence {
                    let mut root = Node { left, ..Node::default() };
                    root.insert(0, &fence);
                    root.pack(tx, left, 0..1)?
                } else {
                    left
                }
            };
            return Ok(true);
        };
        if node.used() < MIN_PAGE_BYTES {
            parent.rebalance(tx, i, &node)?;
        } else {
            let (left, fence) = node.store(tx, node.split_if_needed()?)?;
            parent.set_child(i, left);
            if let Some(fence) = fence {
                parent.insert(i, &fence);
            }
        }
        // A longer replacement separator can split a parent even on delete.
        node = parent;
        id = parent_id;
    }
}

pub(crate) fn put(tx: &mut WriteTx<'_>, key: &[u8], value: &[u8]) -> Result<()> {
    edit(tx, key, Some(value)).map(|_| ())
}

pub(crate) fn delete(tx: &mut WriteTx<'_>, key: &[u8]) -> Result<bool> {
    edit(tx, key, None)
}

fn public(key: &[u8]) -> Result<()> {
    if key >= PRIVATE {
        return Err(StoreError::Invalid("reserved key prefix"));
    }
    Ok(())
}

impl WriteTx<'_> {
    pub fn put(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        self.statement(|tx| {
            public(key)?;
            put(tx, key, value)
        })
    }

    pub fn delete(&mut self, key: &[u8]) -> Result<bool> {
        self.statement(|tx| {
            public(key)?;
            delete(tx, key)
        })
    }
}

pub fn prefix_successor(prefix: &[u8]) -> Option<Vec<u8>> {
    let last = prefix.iter().rposition(|&b| b != 0xff)?;
    let mut next = prefix[..=last].to_vec();
    next[last] += 1;
    Some(next)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Direction {
    Next,
    Prev,
    NextUnique,
    PrevUnique,
}

#[derive(Clone)]
struct Edge {
    key: Vec<u8>,
    inclusive: bool,
}

impl Edge {
    fn new(bound: Bound<&[u8]>, lower: bool) -> Result<Self> {
        let (key, inclusive) = match bound {
            Bound::Included(key) => (key, true),
            Bound::Excluded(key) => (key, false),
            Bound::Unbounded => return Ok(Self {
                key: if lower { vec![] } else { PRIVATE.to_vec() },
                inclusive: lower,
            }),
        };
        public(key)?;
        Ok(Self { key: key.to_vec(), inclusive })
    }

    fn accepts(&self, key: &[u8], lower: bool) -> bool {
        match key.cmp(&self.key) {
            Ordering::Less => !lower,
            Ordering::Equal => self.inclusive,
            Ordering::Greater => lower,
        }
    }

    fn clamp<'a>(&'a self, probe: &'a [u8], inclusive: bool, lower: bool) -> (&'a [u8], bool) {
        if self.accepts(probe, lower) {
            (probe, inclusive)
        } else {
            (&self.key, self.inclusive)
        }
    }
}

/// A detached cursor retains only the original bounds and the last delivered
/// key. Re-seeking against the transaction sees intervening edits.
#[derive(Clone)]
pub struct Cursor {
    lower: Edge,
    upper: Edge,
    direction: Direction,
    prefix: Option<fn(&[u8]) -> usize>,
    last: Option<Vec<u8>>,
    keys_only: bool,
    exhausted: bool,
}

impl Cursor {
    /// For unique scans return the length of the prefix-free group key in
    /// each physical key. With no extractor every physical key is distinct.
    pub fn with_group_prefix(mut self, prefix: fn(&[u8]) -> usize) -> Self {
        self.prefix = Some(prefix);
        self
    }

    /// Skip value overflow pages when only the ordered keys are needed.
    pub fn keys_only(mut self) -> Self {
        self.keys_only = true;
        self
    }

    pub fn last_key(&self) -> Option<&[u8]> {
        self.last.as_deref()
    }

    pub fn next_row(&mut self, view: &impl PagedBTree) -> Result<Option<Row>> {
        view.read_cursor(self, None)
    }

    /// Continue to a physical key (a group prefix for unique scans).
    pub fn continue_to(&mut self, view: &impl PagedBTree, key: &[u8]) -> Result<Option<Row>> {
        view.read_cursor(self, Some(key))
    }

    fn group<'a>(&self, key: &'a [u8]) -> Result<&'a [u8]> {
        let n = self.prefix.map_or(key.len(), |f| f(key));
        key.get(..n).ok_or(StoreError::Invalid("invalid group prefix"))
    }

    fn read(&mut self, p: &impl Pages, target: Option<&[u8]>) -> Result<Option<Row>> {
        p.ensure_readable()?;
        if self.exhausted {
            return Ok(None);
        }
        let forward = matches!(self.direction, Direction::Next | Direction::NextUnique);
        let grouped = self.prefix.is_some()
            && matches!(self.direction, Direction::NextUnique | Direction::PrevUnique);
        let start = if forward { &self.lower } else { &self.upper };
        let last = match &self.last {
            Some(key) if grouped => Some(self.group(key)?),
            _ => self.last.as_deref(),
        };
        let successor;
        let (probe, inclusive) = if let Some(key) = target {
            public(key)?;
            if last.is_some_and(|prev| if forward { key <= prev } else { key >= prev }) {
                return Err(StoreError::Invalid("cursor must advance"));
            }
            if grouped && !forward {
                successor = prefix_successor(key).unwrap_or_else(|| PRIVATE.to_vec());
                start.clamp(&successor, false, false)
            } else {
                start.clamp(key, true, forward)
            }
        } else if let Some(prev) = last {
            if grouped && forward {
                let Some(next) = prefix_successor(prev) else {
                    self.exhausted = true;
                    return Ok(None);
                };
                successor = next;
                start.clamp(&successor, true, true)
            } else {
                start.clamp(prev, false, forward)
            }
        } else {
            (start.key.as_slice(), start.inclusive)
        };
        let Some(mut hit) = locate(p, probe, forward, inclusive)? else {
            self.exhausted = true;
            return Ok(None);
        };
        let mut key = hit.cell(p)?.key.read(p)?;
        if !self.lower.accepts(&key, true) || !self.upper.accepts(&key, false) {
            self.exhausted = true;
            return Ok(None);
        }
        if grouped && !forward {
            // PrevUnique returns the lowest physical key in the previous group.
            let prefix = self.group(&key)?;
            let (first, inclusive) = self.lower.clamp(prefix, true, true);
            hit = locate(p, first, true, inclusive)?.ok_or(StoreError::Corrupt("missing group"))?;
            let lowest = hit.cell(p)?.key.read(p)?;
            if self.group(&lowest)? != prefix {
                return Err(StoreError::Invalid("group prefixes must be contiguous"));
            }
            key = lowest;
        }
        let value = if self.keys_only { Vec::new() } else { hit.cell(p)?.value.read(p)? };
        self.last = Some(key.clone());
        Ok(Some((key, value)))
    }
}

fn count_range(
    p: &impl Pages, id: PageId, depth: usize, lower: Option<&Edge>, upper: Option<&Edge>,
) -> Result<u64> {
    let page = tree_page(p, id, depth)?;
    let leaf = page[0] == LEAF;
    let first = match lower {
        Some(edge) => partition(p, &page, &edge.key, !leaf || !edge.inclusive)?,
        None => 0,
    };
    let end = match upper {
        Some(edge) => partition(p, &page, &edge.key, edge.inclusive)?,
        None => slots(&page),
    };
    if leaf {
        return Ok(end.saturating_sub(first) as u64);
    }
    let mut count = 0u64;
    for i in first..=end {
        let n = count_range(
            p, child(&page, i), depth + 1,
            if i == first { lower } else { None },
            if i == end { upper } else { None },
        )?;
        count = count.checked_add(n).ok_or(StoreError::Overflow)?;
    }
    Ok(count)
}

/// Both immutable snapshots and the writer's private tree support the same
/// cursor. A cursor can be advanced between statements without borrowing a page.
pub trait PagedBTree {
    fn read_cursor(&self, cursor: &mut Cursor, target: Option<&[u8]>) -> Result<Option<Row>>;
}

fn public_seek(p: &impl Pages, key: &[u8], forward: bool, inclusive: bool) -> Result<Option<Row>> {
    public(key)?;
    let Some(hit) = locate(p, key, forward, inclusive)? else { return Ok(None) };
    if hit.cell(p)?.key.inline >= PRIVATE {
        return Ok(None);
    }
    hit.row(p).map(Some)
}

macro_rules! readers {
    ($view:ty) => {
        impl PagedBTree for $view {
            fn read_cursor(&self, cursor: &mut Cursor, target: Option<&[u8]>) -> Result<Option<Row>> {
                cursor.read(self, target)
            }
        }

        impl $view {
            pub fn blob_info(&self, id: BlobId) -> Result<Option<BlobInfo>> {
                blob_store::info(self, id)
            }

            pub fn pin_blob(&self, id: BlobId) -> Result<BlobPin> {
                BlobPin::open(&self.db, id, self.blob_info(id)?)
            }

            pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
                public(key)?;
                get(self, key)
            }

            pub fn contains_key(&self, key: &[u8]) -> Result<bool> {
                public(key)?;
                Ok(exact(self, key)?.is_some())
            }

            pub fn seek_ge(&self, key: &[u8]) -> Result<Option<Row>> {
                public_seek(self, key, true, true)
            }

            pub fn seek_gt(&self, key: &[u8]) -> Result<Option<Row>> {
                public_seek(self, key, true, false)
            }

            pub fn seek_le(&self, key: &[u8]) -> Result<Option<Row>> {
                public_seek(self, key, false, true)
            }

            pub fn seek_lt(&self, key: &[u8]) -> Result<Option<Row>> {
                public_seek(self, key, false, false)
            }

            pub fn scan(
                &self, start: Bound<&[u8]>, end: Bound<&[u8]>, direction: Direction,
            ) -> Result<Cursor> {
                self.ensure_readable()?;
                Ok(Cursor {
                    lower: Edge::new(start, true)?,
                    upper: Edge::new(end, false)?,
                    direction,
                    prefix: None,
                    last: None,
                    keys_only: false,
                    exhausted: false,
                })
            }

            /// Count by leaf slot ranges. Neither values nor overflow value
            /// pages are materialized.
            pub fn count(&self, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<u64> {
                self.ensure_readable()?;
                let lower = Edge::new(start, true)?;
                let upper = Edge::new(end, false)?;
                if self.root() == 0 {
                    return Ok(0);
                }
                count_range(self, self.root(), 0, Some(&lower), Some(&upper))
            }
        }
    };
}

readers!(ReadSnapshot);
readers!(WriteTx<'_>);

struct Verifier<'a, P> {
    pages: &'a P,
    seen: &'a mut BTreeSet<PageId>,
    leaf_depth: Option<usize>,
    bytes: u64,
}

impl<P: Pages> Verifier<'_, P> {
    fn check_field(&mut self, data: Field<'_>, is_key: bool) -> Result<Vec<u8>> {
        data.read_checked(self.pages, is_key, |id| check(self.seen.insert(id), "shared overflow chain"))
    }

    fn visit(
        &mut self, id: PageId, depth: usize, lower: Option<&[u8]>, upper: Option<&[u8]>,
    ) -> Result<()> {
        check(self.seen.insert(id), "shared or cyclic subtree")?;
        let page = tree_page(self.pages, id, depth)?;
        let leaf = page[0] == LEAF;
        let payload = page.len() - get16(&*page, 18) as usize - get16(&*page, 20) as usize;
        check(depth == 0 || payload + 2 * slots(&page) >= MIN_PAGE_BYTES, "underfull nonroot page")?;
        if leaf {
            check(*self.leaf_depth.get_or_insert(depth) == depth, "inconsistent leaf depth")?;
        }
        let mut previous: Option<Vec<u8>> = None;
        for i in 0..slots(&page) {
            let cell = at(&page, i, self.pages.hwm())?;
            let key = self.check_field(cell.key, true)?;
            if previous.as_ref().is_some_and(|prev| prev >= &key)
                || lower.is_some_and(|lo| key.as_slice() < lo)
                || upper.is_some_and(|hi| key.as_slice() >= hi)
            {
                return Err(StoreError::Corrupt("out-of-order key or separator"));
            }
            if leaf {
                self.check_field(cell.value, false)?;
                self.bytes = self.bytes
                    .checked_add(cell.key.len as u64 + cell.value.len as u64)
                    .ok_or(StoreError::Overflow)?;
            } else {
                self.visit(child(&page, i), depth + 1, previous.as_deref().or(lower), Some(&key))?;
            }
            previous = Some(key);
        }
        if !leaf {
            self.visit(child(&page, slots(&page)), depth + 1, previous.as_deref(), upper)?;
        }
        Ok(())
    }
}

pub(crate) fn verify_tree(pages: &impl Pages, seen: &mut BTreeSet<PageId>) -> Result<u64> {
    let mut verifier = Verifier { pages, seen, leaf_depth: None, bytes: 0 };
    if pages.root() != 0 {
        verifier.visit(pages.root(), 0, None, None)?;
    }
    Ok(verifier.bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::put32;

    #[test]
    fn rejects_overlapping_slots_and_malformed_overflow_descriptor() {
        let mut page = [0; PAGE_SIZE];
        page[0] = LEAF;
        put16(&mut page, 2, 2);
        put16(&mut page, 16, 28);
        let end = page.len() as u16;
        let first = end - 6;
        let second = first - 6;
        put16(&mut page, 18, second);
        for (slot, pos, byte) in [(24, first, 1), (26, second, 2)] {
            put16(&mut page, slot, pos);
            put16(&mut page, pos as usize + 1, 1);
            page[pos as usize + 5] = byte;
        }
        validate_page(&page, 3).unwrap();
        for pos in [0, second - 1, first, end - 1, end, u16::MAX] {
            put16(&mut page, 26, pos);
            assert!(validate_page(&page, 3).is_err());
        }
        let mut bytes = [0; 17];
        bytes[0] = 2;
        put32(&mut bytes, 5, 481);
        put64(&mut bytes, 9, 2);
        assert!(decode(&bytes, true, 3).is_ok());
        assert!(decode(&bytes[..16], true, 3).is_err());
        put32(&mut bytes, 5, u32::MAX);
        assert!(decode(&bytes, true, 3).is_err());
        put32(&mut bytes, 5, 481);
        put64(&mut bytes, 9, 3);
        assert!(decode(&bytes, true, 3).is_err());
    }

    #[test]
    fn leaf_and_separator_share_the_on_disk_key_descriptor() {
        // Fixed disk bytes for a 481-byte key and a 490-byte value, both overflowing.
        let mut leaf = [0; 497];
        leaf[0] = 3;
        put16(&mut leaf, 1, 468);
        put32(&mut leaf, 5, 481);
        put64(&mut leaf, 9, 2);
        leaf[17..485].fill(42);
        put32(&mut leaf, 485, 490);
        put64(&mut leaf, 489, 3);
        let cell = decode(&leaf, true, 4).unwrap();
        assert_eq!((cell.key.head, cell.key.len, cell.size), (2, 481, leaf.len()));
        assert_eq!(cell.key.inline, &[42; 468]);
        assert_eq!((cell.value.head, cell.value.len), (3, 490));
        assert!(cell.value.inline.is_empty());
        let mut separator = [0; 491];
        put64(&mut separator, 0, 3);
        separator[8] = 1;
        separator[9..11].copy_from_slice(&leaf[1..3]);
        separator[11..].copy_from_slice(&leaf[5..485]);
        let key = decode(&separator, false, 4).unwrap().key;
        assert_eq!((key.head, key.len, key.inline), (2, 481, cell.key.inline));
        separator[8] = 3;
        assert!(matches!(decode(&separator, false, 4), Err(StoreError::Corrupt("invalid cell flags"))));
    }

    #[test]
    fn rejects_overflow_cycles_and_trailing_pages() {
        struct Cycle;
        impl Pages for Cycle {
            fn page(&self, id: u64) -> Result<Arc<Page>> {
                let mut page = [0; PAGE_SIZE];
                page[0] = OVERFLOW;
                put16(&mut page, 2, OVERFLOW_CAP as u16);
                put64(&mut page, 16, if id == 2 { 3 } else { 2 });
                Ok(Arc::new(page))
            }
            fn root(&self) -> u64 { 0 }
            fn hwm(&self) -> u64 { 6 }
        }
        assert!(matches!(read_overflow(&Cycle, 2, OVERFLOW_CAP * 3),
            Err(StoreError::Corrupt("overflow cycle"))));
        assert!(matches!(read_overflow(&Cycle, 2, OVERFLOW_CAP * 2),
            Err(StoreError::Corrupt("trailing overflow pages"))));
    }
}
