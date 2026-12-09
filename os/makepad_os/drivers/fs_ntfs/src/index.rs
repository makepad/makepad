//! `$I30` directory index: `$INDEX_ROOT` + `$INDEX_ALLOCATION` B-tree search and
//! non-recursive explicit-stack in-order traversal with `$UpCase` collation.
#![forbid(unsafe_code)]

use crate::attr::{
    build_stream, parse_file_name, AttrValue, Stream, AT_FILE_NAME, AT_INDEX_ALLOCATION, AT_INDEX_ROOT,
};
use crate::boot::{MAX_RECORD_SIZE, USA_STRIDE};
use crate::mft::{apply_fixups, Inode, Volume, INDX_MAGIC, MIN_INDX_USA_OFFSET};
use alloc::vec;
use alloc::vec::Vec;
use core::cmp::Ordering;
use fs_common::binary::{read_u16_le, read_u32_le, read_u64_le};
use fs_common::{BlockReader, FsError};

pub const MAX_BTREE_DEPTH: usize = 32;
/// The directory index name, `$I30`, in UTF-16.
pub const I30: [u16; 4] = [0x24, 0x49, 0x33, 0x30];

const ENTRY_HAS_SUBNODE: u16 = 0x0001;
const ENTRY_LAST: u16 = 0x0002;
const COLLATION_FILE_NAME: u32 = 0x0001;

/// One decoded `$I30` index entry (its key is a `$FILE_NAME`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IdxEntry {
    pub mft_ref: u64,
    pub child: Option<u64>,
    pub is_last: bool,
    pub name: Vec<u16>,
    pub namespace: u8,
    pub file_attrs: u32,
}

/// Decodes the entries of one node from the index header at `hdr_off` (entries may not pass
/// `limit`). Every entry is bounds-checked; decoding stops at the `LAST` entry.
pub fn decode_node(buf: &[u8], hdr_off: usize, limit: usize) -> Result<Vec<IdxEntry>, FsError> {
    let entries_off = read_u32_le(buf, hdr_off)? as usize;
    let index_len = read_u32_le(buf, hdr_off + 4)? as usize;
    let start = hdr_off.checked_add(entries_off).ok_or(FsError::Corrupt)?;
    let end = hdr_off.checked_add(index_len).ok_or(FsError::Corrupt)?;
    if entries_off < 16 || start > end || end > limit || end > buf.len() {
        return Err(FsError::Corrupt);
    }
    let mut out = Vec::new();
    let mut pos = start;
    while pos + 16 <= end {
        let len = usize::from(read_u16_le(buf, pos + 8)?);
        let key_len = usize::from(read_u16_le(buf, pos + 10)?);
        let flags = read_u16_le(buf, pos + 12)?;
        if len < 16 || len % 8 != 0 || pos + len > end {
            return Err(FsError::Corrupt);
        }
        let has_child = flags & ENTRY_HAS_SUBNODE != 0;
        if has_child && len < 24 {
            return Err(FsError::Corrupt);
        }
        let key_room = len - 16 - if has_child { 8 } else { 0 };
        let child = if has_child { Some(read_u64_le(buf, pos + len - 8)?) } else { None };
        let is_last = flags & ENTRY_LAST != 0;
        let mut e = IdxEntry { mft_ref: 0, child, is_last, name: Vec::new(), namespace: 0, file_attrs: 0 };
        if !is_last {
            if key_len > key_room {
                return Err(FsError::Corrupt);
            }
            let fname = parse_file_name(&buf[pos + 16..pos + 16 + key_len])?;
            e.mft_ref = read_u64_le(buf, pos)?;
            e.name = fname.name;
            e.namespace = fname.namespace;
            e.file_attrs = fname.file_attrs;
        }
        out.push(e);
        if is_last {
            break;
        }
        pos += len;
    }
    Ok(out)
}

/// Compares UTF-16 names through the volume's `$UpCase` table (NTFS file-name collation).
pub fn upcase_cmp(upcase: &[u16], a: &[u16], b: &[u16]) -> Ordering {
    for (&x, &y) in a.iter().zip(b) {
        let ux = upcase.get(usize::from(x)).copied().unwrap_or(x);
        let uy = upcase.get(usize::from(y)).copied().unwrap_or(y);
        if ux != uy {
            return ux.cmp(&uy);
        }
    }
    a.len().cmp(&b.len())
}

/// A directory's `$I30` index: the decoded root node and the `$INDEX_ALLOCATION` stream.
#[derive(Clone, Debug)]
pub struct DirIndex {
    pub root: Vec<IdxEntry>,
    pub block_size: u32,
    pub vcn_unit: u32,
    pub alloc: Option<Stream>,
}

impl DirIndex {
    pub fn load<B: BlockReader>(vol: &mut Volume<B>, inode: &Inode) -> Result<Self, FsError> {
        let root_attr = inode.find(AT_INDEX_ROOT, &I30).ok_or(FsError::Corrupt)?;
        let v = match &root_attr.value {
            AttrValue::Resident(v) => v,
            AttrValue::NonResident(_) => return Err(FsError::Corrupt),
        };
        if read_u32_le(v, 0)? != AT_FILE_NAME || read_u32_le(v, 4)? != COLLATION_FILE_NAME {
            return Err(FsError::Corrupt);
        }
        let block_size = read_u32_le(v, 8)?;
        if !block_size.is_power_of_two() || (block_size as usize) < USA_STRIDE || block_size > MAX_RECORD_SIZE {
            return Err(FsError::Corrupt);
        }
        let root = decode_node(v, 0x10, v.len())?;
        let parts = inode.parts(AT_INDEX_ALLOCATION, &I30);
        let alloc = if parts.is_empty() { None } else { Some(build_stream(&parts, vol.boot.total_clusters)?) };
        let cs = vol.cluster_size();
        let vcn_unit = if block_size >= cs { cs } else { USA_STRIDE as u32 };
        Ok(DirIndex { root, block_size, vcn_unit, alloc })
    }

    /// Reads, fixes up and decodes the `INDX` block at `vcn`.
    pub fn read_block<B: BlockReader>(&self, vol: &mut Volume<B>, vcn: u64) -> Result<Vec<IdxEntry>, FsError> {
        let alloc = self.alloc.as_ref().ok_or(FsError::Corrupt)?;
        let off = vcn.checked_mul(u64::from(self.vcn_unit)).ok_or(FsError::Corrupt)?;
        let bs = self.block_size as usize;
        let mut buf = vec![0u8; bs];
        let mut hint = 0usize;
        if vol.read_stream(alloc, off, &mut buf, &mut hint)? != bs {
            return Err(FsError::Corrupt);
        }
        apply_fixups(&mut buf, INDX_MAGIC, MIN_INDX_USA_OFFSET)?;
        if read_u64_le(&buf, 0x10)? != vcn {
            return Err(FsError::Corrupt);
        }
        decode_node(&buf, 0x18, bs)
    }
}

/// B-tree search for `name`: descends from the root through `INDX` blocks, at most
/// `MAX_BTREE_DEPTH` levels and never revisiting a VCN. Prefers an exact (case-sensitive)
/// match, else returns the first case-insensitive one.
pub fn lookup<B: BlockReader>(
    vol: &mut Volume<B>,
    dir: &DirIndex,
    upcase: &[u16],
    name: &[u16],
) -> Result<Option<IdxEntry>, FsError> {
    let mut node = dir.root.clone();
    let mut visited: Vec<u64> = Vec::new();
    let mut candidate: Option<IdxEntry> = None;
    loop {
        let mut next = None;
        for e in &node {
            if e.is_last {
                next = e.child;
                break;
            }
            match upcase_cmp(upcase, name, &e.name) {
                Ordering::Equal => {
                    if e.name == name {
                        return Ok(Some(e.clone()));
                    }
                    if candidate.is_none() {
                        candidate = Some(e.clone());
                    }
                }
                Ordering::Less => {
                    next = e.child;
                    break;
                }
                Ordering::Greater => {}
            }
        }
        let vcn = match next {
            Some(vcn) => vcn,
            None => return Ok(candidate),
        };
        if visited.len() >= MAX_BTREE_DEPTH || visited.contains(&vcn) {
            return Err(FsError::Corrupt);
        }
        visited.push(vcn);
        node = dir.read_block(vol, vcn)?;
    }
}

struct Frame {
    entries: Vec<IdxEntry>,
    pos: usize,
    descended: bool,
}

/// Resumable in-order traversal of one directory's B-tree with an explicit stack (no
/// recursion): depth is capped at `MAX_BTREE_DEPTH` and each VCN is entered at most once.
pub struct DirIter {
    pub dir_ino: u64,
    /// Count of index entries yielded so far (the `read_dir` cursor).
    pub ordinal: u64,
    dir: DirIndex,
    stack: Vec<Frame>,
    visited: Vec<u64>,
}

enum Step {
    Pop,
    Descend(u64),
    Yield,
}

impl DirIter {
    pub fn new(dir_ino: u64, dir: DirIndex) -> Self {
        let root = Frame { entries: dir.root.clone(), pos: 0, descended: false };
        DirIter { dir_ino, ordinal: 0, dir, stack: vec![root], visited: Vec::new() }
    }

    /// Returns the next entry in collation order, or `None` at the end.
    pub fn next_entry<B: BlockReader>(&mut self, vol: &mut Volume<B>) -> Result<Option<IdxEntry>, FsError> {
        loop {
            let step = match self.stack.last() {
                None => return Ok(None),
                Some(top) if top.pos >= top.entries.len() => Step::Pop,
                Some(top) => match top.entries[top.pos].child {
                    Some(vcn) if !top.descended => Step::Descend(vcn),
                    _ => Step::Yield,
                },
            };
            match step {
                Step::Pop => {
                    self.stack.pop();
                }
                Step::Descend(vcn) => {
                    if let Some(top) = self.stack.last_mut() {
                        top.descended = true;
                    }
                    if self.stack.len() >= MAX_BTREE_DEPTH {
                        return Err(FsError::Corrupt);
                    }
                    match self.visited.binary_search(&vcn) {
                        Ok(_) => return Err(FsError::Corrupt),
                        Err(i) => self.visited.insert(i, vcn),
                    }
                    let entries = self.dir.read_block(vol, vcn)?;
                    self.stack.push(Frame { entries, pos: 0, descended: false });
                }
                Step::Yield => {
                    let top = match self.stack.last_mut() {
                        Some(top) => top,
                        None => return Ok(None),
                    };
                    let e = top.entries[top.pos].clone();
                    top.pos += 1;
                    top.descended = false;
                    if !e.is_last {
                        self.ordinal += 1;
                        return Ok(Some(e));
                    }
                }
            }
        }
    }
}
