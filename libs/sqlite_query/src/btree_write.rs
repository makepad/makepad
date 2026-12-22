//! B-tree modification: insert, delete, split, page allocation and the
//! freelist.
//!
//! Pages are always rebuilt whole. A modified page is decoded into its cells,
//! changed, and re-serialized compactly (cell content packed against the end of
//! the page, no free blocks, zero fragmented bytes). That is a legal page by the
//! file format and removes every free-block bookkeeping bug at the cost of one
//! memcpy per modified page — the same trade SQLite makes each time it
//! defragments.
//!
//! A split replaces one child with an ordered run of children. A large
//! insertion between two large rows can require three pages. A root keeps
//! its page number and only the separators, even for the schema on page 1.

use crate::btree::{
    index_cell, local_payload_size, table_interior_cell, table_leaf_cell, BtreePage, PageType,
};
use crate::error::{Error, Result};
use crate::pager::{Pager, HEADER_SIZE};
use crate::value::{
    be_u32, compare_records, parse_record, read_varint, write_varint, Collation, TextMode, Value,
};
use std::cmp::Ordering;
use std::ops::Range;

/// Header byte offsets used by the freelist.
const HDR_FREELIST_TRUNK: usize = 32;
const HDR_FREELIST_COUNT: usize = 36;

pub struct BtreeWriter<'p> {
    pub pager: &'p mut Pager,
    /// The index b-tree currently being modified. Unlinking an emptied index
    /// page drops a cell from its parent, and in an index b-tree that cell is
    /// a real entry, not just a separator: it has to go back into the same
    /// tree, so the unlink needs to know which tree that is.
    index: Option<(u32, Vec<Collation>)>,
}

// ---------------------------------------------------------------------------
// Cells
// ---------------------------------------------------------------------------

/// A cell's raw bytes plus the key needed to order it.
struct Cell {
    bytes: Vec<u8>,
    /// Table b-trees order by rowid.
    rowid: i64,
}

impl Cell {
    // SQLite reserves at least four content bytes, even for a tiny leaf cell.
    fn weight(&self) -> usize {
        self.bytes.len().max(4) + 2
    }

    /// The new separator points at the group just written. Its former
    /// child, if any, becomes that group's rightmost child. Index leaves
    /// and interiors use the same local payload and overflow pointer.
    fn separator(&self, kind: PageType, pgno: u32) -> Result<(Cell, Option<u32>)> {
        let mut bytes = pgno.to_be_bytes().to_vec();
        let right = match kind {
            PageType::TableLeaf => {
                write_varint(&mut bytes, self.rowid as u64);
                None
            }
            PageType::IndexLeaf => {
                bytes.extend_from_slice(&self.bytes);
                None
            }
            PageType::TableInterior | PageType::IndexInterior => {
                let child = be_u32(&self.bytes, 0)?;
                bytes.extend_from_slice(&self.bytes[4..]);
                Some(child)
            }
        };
        Ok((Cell { bytes, rowid: self.rowid }, right))
    }
}

/// Length in bytes of cell `i` on `page`.
fn cell_len(page: &BtreePage, usable: usize, i: usize) -> Result<usize> {
    let off = page.cell_offset(i)?;
    let data = &page.data;
    let rest = data
        .get(off..usable)
        .ok_or_else(|| Error::corrupt("cell starts past the usable area"))?;
    let rest = if page.page_type.is_interior() {
        rest.get(4..).ok_or_else(|| Error::corrupt("short interior cell"))?
    } else {
        rest
    };
    Ok(match page.page_type {
        PageType::TableLeaf => {
            let (size, n1) = read_varint(rest)?;
            let (_, n2) = read_varint(&rest[n1..])?;
            let (_, local) = local_payload_size(size as usize, PageType::TableLeaf, usable);
            n1 + n2 + local
        }
        PageType::TableInterior => {
            let (_, n) = read_varint(rest)?;
            4 + n
        }
        PageType::IndexLeaf | PageType::IndexInterior => {
            let (size, n) = read_varint(rest)?;
            let (_, local) = local_payload_size(size as usize, page.page_type, usable);
            usize::from(page.page_type.is_interior()) * 4 + n + local
        }
    })
}

/// Decode every cell of a page into owned bytes.
fn read_cells(page: &BtreePage, usable: usize) -> Result<Vec<Cell>> {
    let mut out = Vec::with_capacity(page.n_cells);
    for i in 0..page.n_cells {
        let off = page.cell_offset(i)?;
        let len = cell_len(page, usable, i)?;
        let bytes = page
            .data
            .get(off..off + len)
            .ok_or_else(|| Error::corrupt("cell runs past the usable area"))?
            .to_vec();
        let rowid = match page.page_type {
            PageType::TableLeaf => table_leaf_cell(page, i)?.0,
            PageType::TableInterior => table_interior_cell(page, i)?.1,
            _ => 0,
        };
        out.push(Cell { bytes, rowid });
    }
    Ok(out)
}

/// Build a table leaf cell, allocating overflow pages when the payload does not
/// fit on one page.
fn build_table_leaf_cell(
    w: &mut BtreeWriter,
    rowid: i64,
    payload: &[u8],
) -> Result<Vec<u8>> {
    let usable = w.pager.usable_size();
    let mut cell = Vec::with_capacity(payload.len() + 18);
    write_varint(&mut cell, payload.len() as u64);
    write_varint(&mut cell, rowid as u64);
    append_payload(w, &mut cell, payload, PageType::TableLeaf, usable)?;
    Ok(cell)
}

fn build_index_cell(w: &mut BtreeWriter, key: &[u8], interior_child: Option<u32>) -> Result<Vec<u8>> {
    let usable = w.pager.usable_size();
    let page_type = if interior_child.is_some() {
        PageType::IndexInterior
    } else {
        PageType::IndexLeaf
    };
    let mut cell = Vec::with_capacity(key.len() + 8);
    if let Some(child) = interior_child {
        cell.extend_from_slice(&child.to_be_bytes());
    }
    write_varint(&mut cell, key.len() as u64);
    append_payload(w, &mut cell, key, page_type, usable)?;
    Ok(cell)
}

/// Append the local part of a payload, spilling the rest onto overflow pages.
fn append_payload(
    w: &mut BtreeWriter,
    cell: &mut Vec<u8>,
    payload: &[u8],
    page_type: PageType,
    usable: usize,
) -> Result<()> {
    let (overflows, local_size) = local_payload_size(payload.len(), page_type, usable);
    if !overflows {
        cell.extend_from_slice(payload);
        return Ok(());
    }
    let local = local_size - 4;
    cell.extend_from_slice(&payload[..local]);
    // Write the chain back to front so each page knows its successor.
    let content = usable - 4;
    let rest = &payload[local..];
    let chunks: Vec<&[u8]> = rest.chunks(content).collect();
    let mut next: u32 = 0;
    let mut first = 0u32;
    for chunk in chunks.iter().rev() {
        let pgno = w.allocate_page()?;
        let mut page = vec![0u8; w.pager.page_size()];
        page[0..4].copy_from_slice(&next.to_be_bytes());
        page[4..4 + chunk.len()].copy_from_slice(chunk);
        w.pager.write_page(pgno, &page)?;
        next = pgno;
        first = pgno;
    }
    cell.extend_from_slice(&first.to_be_bytes());
    Ok(())
}

/// Free the overflow chain a cell points at, if any.
fn free_cell_overflow(w: &mut BtreeWriter, page_type: PageType, cell: &[u8]) -> Result<()> {
    let usable = w.pager.usable_size();
    let (size, mut at) = match page_type {
        PageType::TableLeaf => {
            let (size, n1) = read_varint(cell)?;
            let (_, n2) = read_varint(&cell[n1..])?;
            (size as usize, n1 + n2)
        }
        PageType::IndexLeaf => {
            let (size, n) = read_varint(cell)?;
            (size as usize, n)
        }
        PageType::IndexInterior => {
            let (size, n) = read_varint(&cell[4..])?;
            (size as usize, 4 + n)
        }
        PageType::TableInterior => return Ok(()),
    };
    let (overflows, local_size) = local_payload_size(size, page_type, usable);
    if !overflows {
        return Ok(());
    }
    at += local_size - 4;
    let mut pgno = be_u32(cell, at)?;
    let mut guard = size / (usable - 4).max(1) + 2;
    while pgno != 0 && guard > 0 {
        guard -= 1;
        let page = w.pager.page(pgno)?;
        let next = be_u32(&page, 0)?;
        w.free_page(pgno)?;
        pgno = next;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Page serialization
// ---------------------------------------------------------------------------

/// Serialize a page from its cells. Returns None when the cells do not fit.
fn serialize_page(
    pgno: u32,
    page_type: PageType,
    cells: &[Cell],
    right_child: Option<u32>,
    page_size: usize,
    usable: usize,
    header_bytes: Option<&[u8]>,
) -> Option<Vec<u8>> {
    let hdr = if pgno == 1 { HEADER_SIZE } else { 0 };
    let header_size = page_type.header_size();
    if hdr + header_size + cells.iter().map(Cell::weight).sum::<usize>() > usable {
        return None;
    }
    let mut page = vec![0u8; page_size];
    if let Some(h) = header_bytes {
        page[..HEADER_SIZE].copy_from_slice(&h[..HEADER_SIZE]);
    }
    let mut content = usable;
    for (i, cell) in cells.iter().enumerate() {
        content -= cell.weight() - 2;
        page[content..content + cell.bytes.len()].copy_from_slice(&cell.bytes);
        let at = hdr + header_size + i * 2;
        page[at..at + 2].copy_from_slice(&(content as u16).to_be_bytes());
    }
    page[hdr] = match page_type {
        PageType::IndexInterior => 2,
        PageType::TableInterior => 5,
        PageType::IndexLeaf => 10,
        PageType::TableLeaf => 13,
    };
    // First freeblock: none.
    page[hdr + 1..hdr + 3].copy_from_slice(&0u16.to_be_bytes());
    page[hdr + 3..hdr + 5].copy_from_slice(&(cells.len() as u16).to_be_bytes());
    let start = if content == 65536 { 0u16 } else { content as u16 };
    page[hdr + 5..hdr + 7].copy_from_slice(&start.to_be_bytes());
    page[hdr + 7] = 0; // fragmented free bytes
    if let Some(child) = right_child {
        page[hdr + 8..hdr + 12].copy_from_slice(&child.to_be_bytes());
    }
    Some(page)
}

/// Output pages never carry the database header. Table leaves copy their
/// maximum key up. On every other page the cell between two ranges moves up.
fn split_groups(
    cells: &[Cell],
    page_type: PageType,
    usable: usize,
    root: bool,
) -> Result<Vec<Range<usize>>> {
    let capacity = usable - page_type.header_size();
    let promote = usize::from(page_type != PageType::TableLeaf);
    let mut groups = Vec::new();
    let mut start = 0;
    while start < cells.len() {
        let mut end = start;
        let mut used = 0;
        while end < cells.len() && used + cells[end].weight() <= capacity {
            used += cells[end].weight();
            end += 1;
        }
        // Reserve a separator and at least one cell for the last page.
        // Page 1 can overflow even when the cells fit on one ordinary page.
        // Only a lone schema row needs a pass-through root in that case.
        if end < cells.len() || (root && start == 0 && cells.len() > 1 + promote) {
            end = end.min(cells.len().saturating_sub(1 + promote));
        }
        if end <= start {
            return Err(Error::corrupt("cells cannot be split into nonempty pages"));
        }
        groups.push(start..end);
        start = end + promote;
    }

    // The packed ranges give the page count. Share spare space from right
    // to left, moving a boundary only while both pages fit and balance improves.
    for i in (1..groups.len()).rev() {
        let (before, after) = groups.split_at_mut(i);
        let left = &mut before[i - 1];
        let right = &mut after[0];
        let mut a: usize = cells[left.clone()].iter().map(Cell::weight).sum();
        let mut b: usize = cells[right.clone()].iter().map(Cell::weight).sum();
        while left.len() > 1 {
            let next_a = a - cells[left.end - 1].weight();
            let next_b = b + cells[right.start - 1].weight();
            if next_b > capacity || next_a.abs_diff(next_b) >= a.abs_diff(b) {
                break;
            }
            left.end -= 1;
            right.start -= 1;
            a = next_a;
            b = next_b;
        }
    }
    Ok(groups)
}

// ---------------------------------------------------------------------------
// Writer
// ---------------------------------------------------------------------------

impl<'p> BtreeWriter<'p> {
    pub fn new(pager: &'p mut Pager) -> BtreeWriter<'p> {
        BtreeWriter { pager, index: None }
    }

    fn edit<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        let outer = self.pager.begin_statement()?;
        let result = f(self);
        if outer {
            self.pager.finish_statement(result.is_ok());
        }
        result
    }

    fn header(&mut self) -> Result<Vec<u8>> {
        Ok(self.pager.page(1)?[..HEADER_SIZE].to_vec())
    }

    fn set_header_field(&mut self, at: usize, value: u32) -> Result<()> {
        let mut page = self.pager.page(1)?.to_vec();
        page[at..at + 4].copy_from_slice(&value.to_be_bytes());
        self.pager.write_page(1, &page)?;
        Ok(())
    }

    fn header_field(&mut self, at: usize) -> Result<u32> {
        let page = self.pager.page(1)?;
        be_u32(&page, at)
    }

    /// Take a page from the freelist, or grow the file.
    pub fn allocate_page(&mut self) -> Result<u32> {
        let trunk = self.header_field(HDR_FREELIST_TRUNK)?;
        if trunk != 0 {
            let page = self.pager.page(trunk)?.to_vec();
            let next = be_u32(&page, 0)?;
            let count = be_u32(&page, 4)?;
            let capacity = (self.pager.usable_size() / 4).saturating_sub(2) as u32;
            if count > capacity {
                return Err(Error::corrupt("freelist trunk claims too many leaves"));
            }
            let free_count = self.header_field(HDR_FREELIST_COUNT)?;
            if count > 0 {
                // Hand out the last leaf.
                let idx = (count - 1) as usize;
                let leaf = be_u32(&page, 8 + idx * 4)?;
                let mut updated = page.clone();
                updated[4..8].copy_from_slice(&(count - 1).to_be_bytes());
                self.pager.write_page(trunk, &updated)?;
                self.set_header_field(HDR_FREELIST_COUNT, free_count.saturating_sub(1))?;
                let empty = vec![0u8; self.pager.page_size()];
                self.pager.write_page(leaf, &empty)?;
                return Ok(leaf);
            }
            // The trunk itself becomes the allocation.
            self.set_header_field(HDR_FREELIST_TRUNK, next)?;
            self.set_header_field(HDR_FREELIST_COUNT, free_count.saturating_sub(1))?;
            let empty = vec![0u8; self.pager.page_size()];
            self.pager.write_page(trunk, &empty)?;
            return Ok(trunk);
        }
        self.pager.append_page()
    }

    /// Put a page on the freelist.
    pub fn free_page(&mut self, pgno: u32) -> Result<()> {
        if pgno <= 1 {
            return Err(Error::corrupt("cannot free page 1"));
        }
        let trunk = self.header_field(HDR_FREELIST_TRUNK)?;
        let free_count = self.header_field(HDR_FREELIST_COUNT)?;
        let capacity = (self.pager.usable_size() / 4).saturating_sub(2) as u32;
        if trunk != 0 {
            let page = self.pager.page(trunk)?.to_vec();
            let count = be_u32(&page, 4)?;
            if count < capacity {
                let mut updated = page.clone();
                let at = 8 + count as usize * 4;
                updated[at..at + 4].copy_from_slice(&pgno.to_be_bytes());
                updated[4..8].copy_from_slice(&(count + 1).to_be_bytes());
                self.pager.write_page(trunk, &updated)?;
                self.set_header_field(HDR_FREELIST_COUNT, free_count + 1)?;
                // Zero the freed page so stale bytes never look like data.
                let empty = vec![0u8; self.pager.page_size()];
                self.pager.write_page(pgno, &empty)?;
                return Ok(());
            }
        }
        // Start a new trunk.
        let mut page = vec![0u8; self.pager.page_size()];
        page[0..4].copy_from_slice(&trunk.to_be_bytes());
        page[4..8].copy_from_slice(&0u32.to_be_bytes());
        self.pager.write_page(pgno, &page)?;
        self.set_header_field(HDR_FREELIST_TRUNK, pgno)?;
        self.set_header_field(HDR_FREELIST_COUNT, free_count + 1)?;
        Ok(())
    }

    /// Create an empty b-tree and return its root page.
    pub fn create_btree(&mut self, index: bool) -> Result<u32> {
        let pgno = self.allocate_page()?;
        let page_type = if index {
            PageType::IndexLeaf
        } else {
            PageType::TableLeaf
        };
        let page = serialize_page(
            pgno,
            page_type,
            &[],
            None,
            self.pager.page_size(),
            self.pager.usable_size(),
            None,
        )
        .ok_or_else(|| Error::corrupt("empty page does not fit"))?;
        self.pager.write_page(pgno, &page)?;
        Ok(pgno)
    }

    /// Free every page of a b-tree, optionally keeping the root as an empty
    /// leaf (`DELETE FROM` keeps it, `DROP TABLE` does not).
    pub fn clear_btree(&mut self, root: u32, keep_root: bool) -> Result<()> {
        let mut stack = vec![root];
        let mut to_free = Vec::new();
        while let Some(pgno) = stack.pop() {
            let page = BtreePage::load(self.pager, pgno)?;
            let usable = self.pager.usable_size();
            let cells = read_cells(&page, usable)?;
            for (i, cell) in cells.iter().enumerate() {
                match page.page_type {
                    PageType::TableLeaf | PageType::IndexLeaf | PageType::IndexInterior => {
                        free_cell_overflow(self, page.page_type, &cell.bytes)?;
                    }
                    PageType::TableInterior => {}
                }
                if page.page_type.is_interior() {
                    let child = match page.page_type {
                        PageType::TableInterior => table_interior_cell(&page, i)?.0,
                        _ => index_cell(&page, i)?
                            .0
                            .ok_or_else(|| Error::corrupt("index interior cell without a child"))?,
                    };
                    stack.push(child);
                }
            }
            if let Some(right) = page.right_child {
                stack.push(right);
            }
            if pgno != root {
                to_free.push(pgno);
            }
        }
        let root_is_index = BtreePage::load(self.pager, root)?.page_type.is_table() == false;
        for pgno in to_free {
            self.free_page(pgno)?;
        }
        if keep_root {
            let header = if root == 1 { Some(self.header()?) } else { None };
            let page = serialize_page(
                root,
                if root_is_index {
                    PageType::IndexLeaf
                } else {
                    PageType::TableLeaf
                },
                &[],
                None,
                self.pager.page_size(),
                self.pager.usable_size(),
                header.as_deref(),
            )
            .ok_or_else(|| Error::corrupt("empty page does not fit"))?;
            self.pager.write_page(root, &page)?;
        } else {
            self.free_page(root)?;
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Table b-tree
    // -----------------------------------------------------------------------

    /// Insert or replace one row.
    pub fn insert_table(&mut self, root: u32, rowid: i64, payload: &[u8]) -> Result<()> {
        self.edit(|w| w.insert_table_inner(root, rowid, payload))
    }

    fn insert_table_inner(&mut self, root: u32, rowid: i64, payload: &[u8]) -> Result<()> {
        let path = self.descend_table(root, rowid)?;
        let (leaf_no, _) = *path.last().expect("a leaf on the path");
        let leaf = BtreePage::load(self.pager, leaf_no)?;
        let usable = self.pager.usable_size();
        let mut cells = read_cells(&leaf, usable)?;
        let pos = cells.partition_point(|c| c.rowid < rowid);
        if pos < cells.len() && cells[pos].rowid == rowid {
            // Replace: the old payload's overflow pages go back on the freelist.
            free_cell_overflow(self, PageType::TableLeaf, &cells.remove(pos).bytes)?;
        }
        let bytes = build_table_leaf_cell(self, rowid, payload)?;
        cells.insert(pos, Cell { bytes, rowid });
        self.store_cells(&path, PageType::TableLeaf, cells, leaf.right_child)
    }

    /// Delete one row; returns whether it existed.
    pub fn delete_table(&mut self, root: u32, rowid: i64) -> Result<bool> {
        self.edit(|w| w.delete_table_inner(root, rowid))
    }

    fn delete_table_inner(&mut self, root: u32, rowid: i64) -> Result<bool> {
        let path = self.descend_table(root, rowid)?;
        let (leaf_no, _) = *path.last().expect("a leaf on the path");
        let leaf = BtreePage::load(self.pager, leaf_no)?;
        let usable = self.pager.usable_size();
        let mut cells = read_cells(&leaf, usable)?;
        let Some(pos) = cells.iter().position(|c| c.rowid == rowid) else {
            return Ok(false);
        };
        free_cell_overflow(self, PageType::TableLeaf, &cells.remove(pos).bytes)?;
        self.store_cells(&path, PageType::TableLeaf, cells, leaf.right_child)?;
        Ok(true)
    }

    /// Path from the root to the leaf that owns `rowid`: (page, index of the
    /// child pointer taken in that page).
    fn descend_table(&mut self, root: u32, rowid: i64) -> Result<Vec<(u32, usize)>> {
        let mut path = Vec::new();
        let mut pgno = root;
        for _ in 0..64 {
            let page = BtreePage::load(self.pager, pgno)?;
            match page.page_type {
                PageType::TableLeaf => {
                    path.push((pgno, usize::MAX));
                    return Ok(path);
                }
                PageType::TableInterior => {
                    let mut child = None;
                    let mut idx = page.n_cells;
                    for i in 0..page.n_cells {
                        let (c, key) = table_interior_cell(&page, i)?;
                        if rowid <= key {
                            child = Some(c);
                            idx = i;
                            break;
                        }
                    }
                    let next = match child {
                        Some(c) => c,
                        None => page
                            .right_child
                            .ok_or_else(|| Error::corrupt("interior page without a right child"))?,
                    };
                    path.push((pgno, idx));
                    pgno = next;
                }
                _ => return Err(Error::corrupt("table write reached an index page")),
            }
        }
        Err(Error::corrupt("b-tree deeper than 64 levels"))
    }

    // -----------------------------------------------------------------------
    // Index b-tree
    // -----------------------------------------------------------------------

    /// Insert one index entry (key record including the trailing rowid).
    pub fn insert_index(&mut self, root: u32, key: &[u8], colls: &[Collation]) -> Result<()> {
        self.edit(|w| w.insert_index_inner(root, key, colls))
    }

    fn insert_index_inner(&mut self, root: u32, key: &[u8], colls: &[Collation]) -> Result<()> {
        self.index = Some((root, colls.to_vec()));
        let target = parse_record(key, self.pager.text_encoding(), TextMode::Strict)?;
        let path = self.descend_index(root, &target, colls)?;
        let (leaf_no, _) = *path.last().expect("a leaf on the path");
        let leaf = BtreePage::load(self.pager, leaf_no)?;
        let usable = self.pager.usable_size();
        let mut cells = read_cells(&leaf, usable)?;
        // Find the insertion point by decoding each key.
        let mut pos = cells.len();
        for i in 0..cells.len() {
            let (_, payload) = index_cell(&leaf, i)?;
            let vals = payload.values(self.pager, TextMode::Strict)?;
            if compare_records(&vals, &target, colls) != Ordering::Less {
                pos = i;
                break;
            }
        }
        let bytes = build_index_cell(self, key, None)?;
        cells.insert(pos, Cell { bytes, rowid: 0 });
        self.store_cells(&path, PageType::IndexLeaf, cells, leaf.right_child)
    }

    /// Delete one index entry; returns whether it existed.
    pub fn delete_index(&mut self, root: u32, key: &[u8], colls: &[Collation]) -> Result<bool> {
        self.edit(|w| w.delete_index_inner(root, key, colls))
    }

    fn delete_index_inner(&mut self, root: u32, key: &[u8], colls: &[Collation]) -> Result<bool> {
        self.index = Some((root, colls.to_vec()));
        let target = parse_record(key, self.pager.text_encoding(), TextMode::Strict)?;
        // The entry may sit on an interior page; walk every page on the path.
        let path = self.descend_index(root, &target, colls)?;
        let Some((depth, i)) = self.find_index_entry(&path, &target, colls)? else {
            return Ok(false);
        };
        let (pgno, _) = path[depth];
        let page = BtreePage::load(self.pager, pgno)?;
        let usable = self.pager.usable_size();
        if page.page_type == PageType::IndexInterior {
            // Removing a separator would orphan a subtree; this engine only
            // deletes from leaves, so pull the successor up first.
            return self.delete_index_interior(root, &path[..=depth], i, colls);
        }
        let mut cells = read_cells(&page, usable)?;
        free_cell_overflow(self, PageType::IndexLeaf, &cells.remove(i).bytes)?;
        self.store_cells(&path[..=depth], PageType::IndexLeaf, cells, page.right_child)?;
        Ok(true)
    }

    /// Where `target` sits on a descent path: the deepest page holding it and
    /// the cell index within that page. An index b-tree stores real entries on
    /// interior pages too, so the search runs from the leaf back up.
    fn find_index_entry(
        &mut self,
        path: &[(u32, usize)],
        target: &[Value],
        colls: &[Collation],
    ) -> Result<Option<(usize, usize)>> {
        for depth in (0..path.len()).rev() {
            let (pgno, _) = path[depth];
            let page = BtreePage::load(self.pager, pgno)?;
            for i in 0..page.n_cells {
                let (_, payload) = index_cell(&page, i)?;
                let vals = payload.values(self.pager, TextMode::Strict)?;
                if compare_records(&vals, target, colls) == Ordering::Equal
                    && vals.len() == target.len()
                {
                    return Ok(Some((depth, i)));
                }
            }
        }
        Ok(None)
    }

    /// Replace an interior separator with the smallest key of its right
    /// subtree, then delete that key from the leaf it came from.
    fn delete_index_interior(
        &mut self,
        root: u32,
        path: &[(u32, usize)],
        cell_index: usize,
        colls: &[Collation],
    ) -> Result<bool> {
        let (pgno, _) = *path.last().expect("a page");
        let page = BtreePage::load(self.pager, pgno)?;
        let target = {
            let (_, payload) = index_cell(&page, cell_index)?;
            payload.values(self.pager, TextMode::Strict)?
        };
        // Walk to the leftmost leaf of the subtree to the right of the cell.
        // That subtree hangs off the *next* slot: the descent recorded the
        // slot of the separator itself, and a path that names the wrong slot
        // makes a later unlink cut the wrong cell out of this page.
        let (right_child, right_slot) = if cell_index + 1 < page.n_cells {
            (
                index_cell(&page, cell_index + 1)?
                    .0
                    .ok_or_else(|| Error::corrupt("interior cell without a child"))?,
                cell_index + 1,
            )
        } else {
            (
                page.right_child
                    .ok_or_else(|| Error::corrupt("interior page without a right child"))?,
                usize::MAX,
            )
        };
        let mut leaf_path: Vec<(u32, usize)> = path.to_vec();
        if let Some(last) = leaf_path.last_mut() {
            last.1 = right_slot;
        }
        let mut pgno_walk = right_child;
        loop {
            let p = BtreePage::load(self.pager, pgno_walk)?;
            if p.page_type == PageType::IndexLeaf {
                leaf_path.push((pgno_walk, usize::MAX));
                break;
            }
            leaf_path.push((pgno_walk, 0));
            pgno_walk = index_cell(&p, 0)?
                .0
                .ok_or_else(|| Error::corrupt("interior cell without a child"))?;
        }
        let (leaf_no, _) = *leaf_path.last().expect("a leaf");
        let leaf = BtreePage::load(self.pager, leaf_no)?;
        if leaf.n_cells == 0 {
            return Err(Error::corrupt("empty leaf under an interior separator"));
        }
        let usable = self.pager.usable_size();
        let mut leaf_cells = read_cells(&leaf, usable)?;
        let successor = leaf_cells.remove(0);
        // The whole record, for the rare case where it has to be re-inserted
        // rather than moved cell-for-cell (which keeps its overflow chain).
        let successor_key = {
            let (_, payload) = index_cell(&leaf, 0)?;
            payload.read(self.pager)?
        };
        // Take the successor out of its leaf first: `leaf_path` is only valid
        // until something restructures the tree, and storing the separator can
        // split this page and move the leaf's parent out from under it.
        self.store_cells(&leaf_path, PageType::IndexLeaf, leaf_cells, leaf.right_child)?;
        // Then put the successor where the deleted key was. The write above
        // may have moved that key to another page, so find it again instead of
        // trusting the path it was found on.
        let path = self.descend_index(root, &target, colls)?;
        let Some((depth, i)) = self.find_index_entry(&path, &target, colls)? else {
            return Err(Error::corrupt(
                "the index entry being deleted vanished from its own tree",
            ));
        };
        let (pgno, _) = path[depth];
        let page = BtreePage::load(self.pager, pgno)?;
        let mut cells = read_cells(&page, usable)?;
        let old = &cells[i].bytes;
        free_cell_overflow(self, page.page_type, old)?;
        if page.page_type == PageType::IndexInterior {
            // The successor came from a leaf: re-encode it with the child
            // pointer the separator it replaces was carrying.
            let child = be_u32(old, 0)?;
            cells[i] = successor.separator(PageType::IndexLeaf, child)?.0;
            self.store_cells(&path[..=depth], PageType::IndexInterior, cells, page.right_child)?;
        } else {
            // The restructuring pushed the key down onto a leaf: delete it
            // there, and the successor simply goes back into the tree.
            cells.remove(i);
            self.store_cells(&path[..=depth], PageType::IndexLeaf, cells, page.right_child)?;
            free_cell_overflow(self, PageType::IndexLeaf, &successor.bytes)?;
            self.insert_index(root, &successor_key, colls)?;
        }
        Ok(true)
    }

    fn descend_index(
        &mut self,
        root: u32,
        target: &[Value],
        colls: &[Collation],
    ) -> Result<Vec<(u32, usize)>> {
        let mut path = Vec::new();
        let mut pgno = root;
        for _ in 0..64 {
            let page = BtreePage::load(self.pager, pgno)?;
            match page.page_type {
                PageType::IndexLeaf => {
                    path.push((pgno, usize::MAX));
                    return Ok(path);
                }
                PageType::IndexInterior => {
                    let mut idx = page.n_cells;
                    let mut child = None;
                    for i in 0..page.n_cells {
                        let (c, payload) = index_cell(&page, i)?;
                        let vals = payload.values(self.pager, TextMode::Strict)?;
                        if compare_records(target, &vals, colls) != Ordering::Greater {
                            child = c;
                            idx = i;
                            break;
                        }
                    }
                    let next = match child {
                        Some(c) => c,
                        None => page
                            .right_child
                            .ok_or_else(|| Error::corrupt("interior page without a right child"))?,
                    };
                    path.push((pgno, idx));
                    pgno = next;
                }
                _ => return Err(Error::corrupt("index write reached a table page")),
            }
        }
        Err(Error::corrupt("b-tree deeper than 64 levels"))
    }

    // -----------------------------------------------------------------------
    // Storing a modified page, with splits propagating upward
    // -----------------------------------------------------------------------

    /// Write `cells` back to the page at the end of `path`, splitting it (and
    /// its ancestors) when they no longer fit, or unlinking it when it empties.
    fn store_cells(
        &mut self,
        path: &[(u32, usize)],
        page_type: PageType,
        cells: Vec<Cell>,
        right_child: Option<u32>,
    ) -> Result<()> {
        let (pgno, _) = *path.last().expect("a page on the path");
        let page_size = self.pager.page_size();
        let usable = self.pager.usable_size();
        if cells.is_empty() {
            // A b-tree page other than the root must hold at least one cell,
            // and an interior page with no cells is just a detour to its right
            // child. Both are cleaned up here rather than left on disk.
            if page_type.is_interior() {
                if let Some(child) = right_child {
                    return self.collapse_into(path, child);
                }
            }
            if path.len() > 1 {
                return self.unlink_from_parent(path);
            }
            // An empty root leaf is a legal empty table.
        }
        let header = if pgno == 1 { Some(self.header()?) } else { None };
        if let Some(page) = serialize_page(
            pgno, page_type, &cells, right_child, page_size, usable, header.as_deref(),
        ) {
            return self.pager.write_page(pgno, &page);
        }
        if path.len() == 1 {
            let (separators, last) = self.write_groups(&[], page_type, &cells, right_child)?;
            let kind = if page_type.is_table() {
                PageType::TableInterior
            } else {
                PageType::IndexInterior
            };
            // Re-read page 1's header after allocations have updated its freelist.
            return self.store_cells(path, kind, separators, Some(last));
        }
        let parent_path = &path[..path.len() - 1];
        let (parent_no, slot) = *parent_path.last().expect("parent");
        let parent = BtreePage::load(self.pager, parent_no)?;
        let mut keys = read_cells(&parent, usable)?;
        let (separators, last) = self.write_groups(&[pgno], page_type, &cells, right_child)?;
        let mut right = parent.right_child;
        let at = slot.min(keys.len());
        if let Some(cell) = keys.get_mut(at) {
            cell.bytes[..4].copy_from_slice(&last.to_be_bytes());
        } else {
            right = Some(last);
        }
        keys.splice(at..at, separators);
        self.store_cells(parent_path, parent.page_type, keys, right)
    }

    /// Only the root can shorten the tree. Elsewhere combine the single
    /// child with a sibling, pulling their parent's separator down between
    /// them, then redistribute if the combined page would overflow.
    fn collapse_into(&mut self, path: &[(u32, usize)], child: u32) -> Result<()> {
        let (pgno, _) = *path.last().expect("a page on the path");
        let usable = self.pager.usable_size();
        if path.len() == 1 {
            let page = BtreePage::load(self.pager, child)?;
            let cells = read_cells(&page, usable)?;
            let header = if pgno == 1 { Some(self.header()?) } else { None };
            let size = self.pager.page_size();
            if let Some(data) = serialize_page(
                pgno, page.page_type, &cells, page.right_child, size, usable, header.as_deref(),
            ) {
                self.pager.write_page(pgno, &data)?;
                return self.free_page(child);
            }
            // Only page 1 can be smaller than its child. SQLite allows
            // this root to contain just a right-child pointer.
            let data = serialize_page(
                pgno, PageType::TableInterior, &[], Some(child), size, usable, header.as_deref(),
            ).ok_or_else(|| Error::corrupt("pass-through root does not fit"))?;
            return self.pager.write_page(pgno, &data);
        }

        let parent_path = &path[..path.len() - 1];
        let (parent_no, slot) = *parent_path.last().expect("parent");
        let parent = BtreePage::load(self.pager, parent_no)?;
        let mut keys = read_cells(&parent, usable)?;
        if keys.is_empty() {
            if parent_no != 1 {
                return Err(Error::corrupt("empty non-root parent"));
            }
            self.free_page(pgno)?;
            return self.collapse_into(parent_path, child);
        }
        let at = slot.min(keys.len()).saturating_sub(1);
        let mut divider = keys.remove(at);
        let left = be_u32(&divider.bytes, 0)?;
        let right = match keys.get(at) {
            Some(next) => be_u32(&next.bytes, 0)?,
            None => parent.right_child.ok_or_else(|| Error::corrupt("missing right child"))?,
        };
        let other = if left == pgno { right } else { left };
        let sibling = BtreePage::load(self.pager, other)?;
        if sibling.page_type != parent.page_type {
            return Err(Error::corrupt("inconsistent sibling type"));
        }
        let mut cells = read_cells(&sibling, usable)?;
        let sibling_right = sibling.right_child.ok_or_else(|| Error::corrupt("missing sibling child"))?;
        let last_child = if left == pgno {
            divider.bytes[..4].copy_from_slice(&child.to_be_bytes());
            cells.insert(0, divider);
            sibling_right
        } else {
            divider.bytes[..4].copy_from_slice(&sibling_right.to_be_bytes());
            cells.push(divider);
            child
        };
        // Reuse the right page last so its existing parent pointer stays valid.
        let (separators, _) = self.write_groups(
            &[left, right], parent.page_type, &cells, Some(last_child),
        )?;
        keys.splice(at..at, separators);
        self.store_cells(parent_path, parent.page_type, keys, parent.right_child)
    }

    /// Remove the pointer to the (now empty) page at the end of `path` from its
    /// parent and free it.
    fn unlink_from_parent(&mut self, path: &[(u32, usize)]) -> Result<()> {
        let (pgno, _) = *path.last().expect("a page on the path");
        let (parent_no, ci) = path[path.len() - 2];
        let parent = BtreePage::load(self.pager, parent_no)?;
        let usable = self.pager.usable_size();
        let mut cells = read_cells(&parent, usable)?;
        let mut right = parent.right_child;
        // On an index b-tree the cell that goes with the child pointer is a
        // real entry of the index, not just a boundary the way a table
        // interior cell's rowid is: dropping it here would silently lose a row
        // from the index, so it is re-homed once the parent is written.
        let is_index = parent.page_type == PageType::IndexInterior;
        let mut dropped: Option<usize> = None;
        if ci == usize::MAX || ci >= cells.len() {
            // The page was the rightmost child: the last separator's child
            // takes its place, and that separator goes with it.
            match cells.len().checked_sub(1) {
                Some(last) => {
                    right = Some(be_u32(&cells[last].bytes, 0)?);
                    dropped = Some(last);
                }
                None => right = None,
            }
        } else {
            dropped = Some(ci);
        }
        let orphan = match (is_index, dropped) {
            (true, Some(at)) => {
                let (_, payload) = index_cell(&parent, at)?;
                let key = payload.read(self.pager)?;
                free_cell_overflow(self, PageType::IndexInterior, &cells[at].bytes)?;
                Some(key)
            }
            _ => None,
        };
        if let Some(at) = dropped {
            cells.remove(at);
        }
        self.free_page(pgno)?;
        // Removing the only child of a pass-through schema root leaves an
        // empty table, with no right-child pointer.
        let kind = if parent_no == 1 && right.is_none() {
            PageType::TableLeaf
        } else {
            parent.page_type
        };
        self.store_cells(&path[..path.len() - 1], kind, cells, right)?;
        if let Some(key) = orphan {
            let Some((root, colls)) = self.index.clone() else {
                return Err(Error::corrupt(
                    "an index page was unlinked outside an index operation",
                ));
            };
            self.insert_index(root, &key, &colls)?;
        }
        Ok(())
    }

    /// Rebuild one run of siblings. Return the new parent keys and the
    /// pointer immediately after them. Reuse existing pages from the right.
    fn write_groups(
        &mut self,
        reuse: &[u32],
        page_type: PageType,
        cells: &[Cell],
        right_child: Option<u32>,
    ) -> Result<(Vec<Cell>, u32)> {
        let page_size = self.pager.page_size();
        let usable = self.pager.usable_size();
        let groups = split_groups(cells, page_type, usable, reuse.is_empty())?;
        let unused = reuse.len().saturating_sub(groups.len());
        for &pgno in &reuse[..unused] {
            self.free_page(pgno)?;
        }
        let mut separators = Vec::with_capacity(groups.len() - 1);
        let mut last = 0;
        for (i, group) in groups.into_iter().enumerate() {
            last = match reuse.get(unused + i) {
                Some(&pgno) => pgno,
                None => self.allocate_page()?,
            };
            let right = if group.end == cells.len() {
                right_child
            } else {
                let at = group.end - usize::from(page_type == PageType::TableLeaf);
                let (separator, child) = cells[at].separator(page_type, last)?;
                separators.push(separator);
                child
            };
            let page = serialize_page(last, page_type, &cells[group], right, page_size, usable, None)
                .ok_or_else(|| Error::corrupt("split group exceeds page capacity"))?;
            self.pager.write_page(last, &page)?;
        }

        Ok((separators, last))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::btree::TableCursor;
    use crate::value::encode_record;
    use crate::Connection;

    #[test]
    fn large_middle_rows_split_only_where_both_sides_fit() -> Result<()> {
        for (sizes, pages) in [
            ([1900, 2200, 50], 2),
            ([50, 2200, 1900], 2),
            ([1900, 2200, 1900], 3),
        ] {
            let mut db = Connection::open_memory()?;
            let pager = db.pager();
            pager.begin_write(true)?;
            let mut writer = BtreeWriter::new(pager);
            let root = writer.create_btree(false)?;
            for i in [0, 2, 1] {
                writer.insert_table(root, i as i64, &vec![i as u8; sizes[i]])?;
            }
            let parent = BtreePage::load(pager, root)?;
            assert_eq!(parent.n_cells, pages - 1);
            let mut cursor = TableCursor::new(root);
            for (i, size) in sizes.into_iter().enumerate() {
                let row = cursor.next(pager)?.unwrap();
                assert_eq!(row.rowid, i as i64);
                assert_eq!(row.payload.read(pager)?, vec![i as u8; size]);
            }
            assert!(cursor.next(pager)?.is_none());
        }
        Ok(())
    }

    #[test]
    fn page_one_header_belongs_only_to_the_root() -> Result<()> {
        let mut db = Connection::open_memory()?;
        let pager = db.pager();
        pager.begin_write(true)?;
        let header = pager.page(1)?;
        // Two varint bytes for size, one for rowid and two for the pointer.
        let limit = pager.usable_size() - HEADER_SIZE - 8 - 5;
        let mut writer = BtreeWriter::new(pager);
        writer.insert_table(1, 1, &vec![1; limit])?;
        assert_eq!(writer.pager.size_pages(), 1);
        writer.insert_table(1, 1, &vec![2; limit + 1])?;
        let root = BtreePage::load(writer.pager, 1)?;
        assert_eq!(root.page_type, PageType::TableInterior);
        assert_eq!(root.n_cells, 0);
        assert!(writer.delete_table(1, 1)?);
        assert_eq!(BtreePage::load(writer.pager, 1)?.page_type, PageType::TableLeaf);
        writer.insert_table(1, 2, &[3; 200])?;
        writer.insert_table(1, 1, &vec![4; limit + 1])?;
        let root = BtreePage::load(pager, 1)?;
        assert_eq!(&root.data[..HEADER_SIZE], &header[..HEADER_SIZE]);
        assert_eq!(table_interior_cell(&root, 0)?.1, 1);
        let mut cursor = TableCursor::new(1);
        assert_eq!(cursor.next(pager)?.unwrap().payload.read(pager)?, vec![4; limit + 1]);
        assert_eq!(cursor.next(pager)?.unwrap().payload.read(pager)?, vec![3; 200]);
        Ok(())
    }

    #[test]
    fn three_way_promotions_preserve_child_order_and_overflow() -> Result<()> {
        // Index keys are at most about a quarter page locally, table interior
        // keys at most 13 bytes. Feed a run of real cells needing three pages.
        for kind in [PageType::IndexLeaf, PageType::IndexInterior, PageType::TableInterior] {
            let mut db = Connection::open_memory()?;
            let pager = db.pager();
            pager.begin_write(true)?;
            let mut w = BtreeWriter::new(pager);
            let root = w.create_btree(!kind.is_table())?;
            let count = if kind.is_table() { 1200 } else { 12 };
            let key = |i| encode_record(&[Value::Integer(i), Value::Blob(vec![1; 4092 + 900])]);
            let mut cells = Vec::new();
            for i in 1..=count {
                let child = kind.is_interior().then_some(i as u32);
                let bytes = if kind.is_table() {
                    let mut bytes = (i as u32).to_be_bytes().to_vec();
                    write_varint(&mut bytes, i as u64);
                    bytes
                } else {
                    build_index_cell(&mut w, &key(i), child)?
                };
                cells.push(Cell { bytes, rowid: i });
            }
            let right = kind.is_interior().then_some(count as u32 + 1);
            w.store_cells(&[(root, 0)], kind, cells, right)?;
            let parent = BtreePage::load(pager, root)?;
            assert_eq!(parent.n_cells, 2, "{kind:?}");
            let mut expected = 1;
            for n in 0..=2 {
                let child = if n == 2 {
                    parent.right_child.unwrap()
                } else {
                    be_u32(&parent.data, parent.cell_offset(n)?)?
                };
                let group = BtreePage::load(pager, child)?;
                assert_eq!(group.page_type, kind);
                assert!(group.n_cells > 0);
                for i in 0..group.n_cells {
                    if kind.is_table() {
                        assert_eq!(table_interior_cell(&group, i)?, (expected as u32, expected));
                    } else {
                        let (ptr, payload) = index_cell(&group, i)?;
                        assert_eq!(ptr, kind.is_interior().then_some(expected as u32));
                        assert_eq!(payload.read(pager)?, key(expected));
                    }
                    expected += 1;
                }
                assert_eq!(group.right_child, kind.is_interior().then_some(expected as u32));
                if n != 2 {
                    if kind.is_table() {
                        assert_eq!(table_interior_cell(&parent, n)?.1, expected);
                    } else {
                        assert_eq!(index_cell(&parent, n)?.1.read(pager)?, key(expected));
                    }
                    expected += 1;
                }
            }
            assert_eq!(expected, count + 1);
        }
        Ok(())
    }

    #[test]
    fn failed_second_allocation_restores_first_child_and_freelist() -> Result<()> {
        let mut db = Connection::open_memory()?;
        let pager = db.pager();
        pager.begin_write(true)?;
        let mut w = BtreeWriter::new(pager);
        let root = w.create_btree(false)?;
        w.insert_table(root, 1, &[1; 1900])?;
        w.insert_table(root, 3, &[3; 1900])?;
        let trunk = w.allocate_page()?;
        w.free_page(trunk)?;
        // The first allocation succeeds but exposes an invalid next trunk.
        let mut page = w.pager.page(trunk)?.to_vec();
        page[..4].copy_from_slice(&(trunk + 1).to_be_bytes());
        w.pager.write_page(trunk, &page)?;
        let before = w.pager.page(1)?;
        let data = w.pager.page(root)?;
        assert!(w.insert_table(root, 2, &[2; 2200]).is_err());
        assert_eq!(pager.size_pages(), trunk);
        assert_eq!(pager.page(1)?, before);
        assert_eq!(pager.header().freelist_trunk_page, trunk);
        assert_eq!(pager.page(root)?, data);
        assert_eq!(pager.page(trunk)?.as_ref(), page.as_slice());
        Ok(())
    }
}
