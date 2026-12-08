//! Bounded NTFS attribute scanner, `$ATTRIBUTE_LIST` / `$FILE_NAME` / `$STANDARD_INFORMATION`
//! decoders, the mapping-pairs (data run) decoder and the resident / non-resident stream reader.
#![forbid(unsafe_code)]

use alloc::vec::Vec;
use fs_common::binary::{read_slice, read_u16_le, read_u32_le, read_u64_le, read_u8};
use fs_common::cache::BlockCache;
use fs_common::{BlockReader, FsError};

pub const AT_STANDARD_INFORMATION: u32 = 0x10;
pub const AT_ATTRIBUTE_LIST: u32 = 0x20;
pub const AT_FILE_NAME: u32 = 0x30;
pub const AT_VOLUME_NAME: u32 = 0x60;
pub const AT_DATA: u32 = 0x80;
pub const AT_INDEX_ROOT: u32 = 0x90;
pub const AT_INDEX_ALLOCATION: u32 = 0xA0;
pub const AT_END: u32 = 0xFFFF_FFFF;

/// Attribute header flags.
pub const ATTR_COMPRESSED: u16 = 0x0001;
pub const ATTR_ENCRYPTED: u16 = 0x4000;
pub const ATTR_SPARSE: u16 = 0x8000;

/// `FILE_ATTRIBUTE_*` bits found in `$STANDARD_INFORMATION` and `$FILE_NAME`.
pub const FILE_ATTR_COMPRESSED: u32 = 0x0800;
pub const FILE_ATTR_ENCRYPTED: u32 = 0x4000;
pub const FILE_ATTR_DUP_DIRECTORY: u32 = 0x1000_0000;

pub const MAX_ATTRS_PER_RECORD: usize = 256;
pub const MAX_DATA_RUNS: usize = 65_536;

/// One extent of a non-resident stream. `lcn == None` is a sparse hole (reads as zeros).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DataRun {
    pub vcn: u64,
    pub len: u64,
    pub lcn: Option<u64>,
}

fn le_unsigned(b: &[u8]) -> u64 {
    b.iter().rev().fold(0u64, |acc, &x| (acc << 8) | u64::from(x))
}

fn le_signed(b: &[u8]) -> i64 {
    let raw = le_unsigned(b);
    let bits = b.len() * 8;
    if bits == 0 || bits >= 64 {
        return raw as i64;
    }
    if raw & (1u64 << (bits - 1)) != 0 {
        (raw | (u64::MAX << bits)) as i64
    } else {
        raw as i64
    }
}

/// Decodes NTFS mapping pairs starting at `lowest_vcn`, appending to `out` (shared
/// `MAX_DATA_RUNS` budget across extents). Returns the VCN just past the last run.
pub fn decode_runs(
    bytes: &[u8],
    lowest_vcn: u64,
    total_clusters: u64,
    out: &mut Vec<DataRun>,
) -> Result<u64, FsError> {
    let mut pos = 0usize;
    let mut vcn = lowest_vcn;
    let mut lcn: i64 = 0;
    while pos < bytes.len() {
        let header = bytes[pos];
        if header == 0 {
            break;
        }
        if out.len() >= MAX_DATA_RUNS {
            return Err(FsError::Corrupt);
        }
        let len_sz = usize::from(header & 0x0F);
        let off_sz = usize::from(header >> 4);
        if !(1..=8).contains(&len_sz) || off_sz > 8 {
            return Err(FsError::Corrupt);
        }
        let body = read_slice(bytes, pos + 1, len_sz + off_sz)?;
        let len = le_unsigned(&body[..len_sz]);
        if len == 0 {
            return Err(FsError::Corrupt);
        }
        let run_lcn = if off_sz == 0 {
            None
        } else {
            lcn = lcn.checked_add(le_signed(&body[len_sz..])).ok_or(FsError::Corrupt)?;
            if lcn < 0 {
                return Err(FsError::Corrupt);
            }
            let end = (lcn as u64).checked_add(len).ok_or(FsError::Corrupt)?;
            if end > total_clusters {
                return Err(FsError::Corrupt);
            }
            Some(lcn as u64)
        };
        out.push(DataRun { vcn, len, lcn: run_lcn });
        vcn = vcn.checked_add(len).ok_or(FsError::Corrupt)?;
        pos += 1 + len_sz + off_sz;
    }
    Ok(vcn)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NonResident {
    pub lowest_vcn: u64,
    pub highest_vcn: u64,
    pub allocated_size: u64,
    pub data_size: u64,
    pub initialized_size: u64,
    pub mapping_pairs: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AttrValue {
    Resident(Vec<u8>),
    NonResident(NonResident),
}

/// One decoded attribute record (owned, so attributes from extension records can be merged).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Attr {
    pub ty: u32,
    pub flags: u16,
    pub name: Vec<u16>,
    pub value: AttrValue,
}

impl Attr {
    pub fn lowest_vcn(&self) -> u64 {
        match &self.value {
            AttrValue::Resident(_) => 0,
            AttrValue::NonResident(nr) => nr.lowest_vcn,
        }
    }
}

fn utf16_units(bytes: &[u8]) -> Vec<u16> {
    bytes.chunks_exact(2).map(|p| u16::from_le_bytes([p[0], p[1]])).collect()
}

/// Scans the attribute records in `rec[first..end]`, appending to `out`.
/// Every header is bounds-checked; more than `MAX_ATTRS_PER_RECORD` returns `Corrupt`.
pub fn scan_attrs(rec: &[u8], first: usize, end: usize, out: &mut Vec<Attr>) -> Result<(), FsError> {
    if end > rec.len() || first > end {
        return Err(FsError::Corrupt);
    }
    let mut pos = first;
    let mut count = 0usize;
    loop {
        if pos.checked_add(4).map_or(true, |e| e > end) {
            return Err(FsError::Corrupt);
        }
        let ty = read_u32_le(rec, pos)?;
        if ty == AT_END {
            return Ok(());
        }
        count += 1;
        if count > MAX_ATTRS_PER_RECORD {
            return Err(FsError::Corrupt);
        }
        let length = read_u32_le(rec, pos + 4)? as usize;
        if length < 0x18 || length % 8 != 0 || pos.checked_add(length).map_or(true, |e| e > end) {
            return Err(FsError::Corrupt);
        }
        let a = &rec[pos..pos + length];
        let non_resident = read_u8(a, 8)?;
        let name_len = usize::from(read_u8(a, 9)?);
        let name_off = usize::from(read_u16_le(a, 0x0A)?);
        let flags = read_u16_le(a, 0x0C)?;
        let name = utf16_units(read_slice(a, name_off, name_len * 2)?);
        let value = match non_resident {
            0 => {
                let vlen = read_u32_le(a, 0x10)? as usize;
                let voff = usize::from(read_u16_le(a, 0x14)?);
                AttrValue::Resident(read_slice(a, voff, vlen)?.to_vec())
            }
            1 => {
                if length < 0x40 {
                    return Err(FsError::Corrupt);
                }
                let mp_off = usize::from(read_u16_le(a, 0x20)?);
                if mp_off < 0x40 || mp_off > length {
                    return Err(FsError::Corrupt);
                }
                AttrValue::NonResident(NonResident {
                    lowest_vcn: read_u64_le(a, 0x10)?,
                    highest_vcn: read_u64_le(a, 0x18)?,
                    allocated_size: read_u64_le(a, 0x28)?,
                    data_size: read_u64_le(a, 0x30)?,
                    initialized_size: read_u64_le(a, 0x38)?,
                    mapping_pairs: a[mp_off..].to_vec(),
                })
            }
            _ => return Err(FsError::Corrupt),
        };
        out.push(Attr { ty, flags, name, value });
        pos += length;
    }
}

/// One `$ATTRIBUTE_LIST` entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttrListEntry {
    pub ty: u32,
    pub lowest_vcn: u64,
    pub mft_ref: u64,
    pub name: Vec<u16>,
}

pub fn parse_attr_list(buf: &[u8]) -> Result<Vec<AttrListEntry>, FsError> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos + 0x1A <= buf.len() {
        let ty = read_u32_le(buf, pos)?;
        if ty == AT_END || ty == 0 {
            break;
        }
        let len = usize::from(read_u16_le(buf, pos + 4)?);
        if len < 0x1A || pos + len > buf.len() {
            return Err(FsError::Corrupt);
        }
        let e = &buf[pos..pos + len];
        let name_len = usize::from(read_u8(e, 6)?);
        let name_off = usize::from(read_u8(e, 7)?);
        out.push(AttrListEntry {
            ty,
            lowest_vcn: read_u64_le(e, 0x08)?,
            mft_ref: read_u64_le(e, 0x10)?,
            name: utf16_units(read_slice(e, name_off, name_len * 2)?),
        });
        pos += len;
    }
    Ok(out)
}

pub const NS_POSIX: u8 = 0;
pub const NS_WIN32: u8 = 1;
pub const NS_DOS: u8 = 2;
pub const NS_WIN32_DOS: u8 = 3;

/// A decoded `$FILE_NAME` value (also the key of every `$I30` index entry).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileName {
    pub parent_ref: u64,
    pub ctime: u64,
    pub mtime: u64,
    pub mft_time: u64,
    pub atime: u64,
    pub alloc_size: u64,
    pub data_size: u64,
    pub file_attrs: u32,
    pub namespace: u8,
    pub name: Vec<u16>,
}

pub fn parse_file_name(v: &[u8]) -> Result<FileName, FsError> {
    let name_len = usize::from(read_u8(v, 0x40)?);
    if name_len == 0 {
        return Err(FsError::Corrupt);
    }
    Ok(FileName {
        parent_ref: read_u64_le(v, 0x00)?,
        ctime: read_u64_le(v, 0x08)?,
        mtime: read_u64_le(v, 0x10)?,
        mft_time: read_u64_le(v, 0x18)?,
        atime: read_u64_le(v, 0x20)?,
        alloc_size: read_u64_le(v, 0x28)?,
        data_size: read_u64_le(v, 0x30)?,
        file_attrs: read_u32_le(v, 0x38)?,
        namespace: read_u8(v, 0x41)?,
        name: utf16_units(read_slice(v, 0x42, name_len * 2)?),
    })
}

/// The fields of `$STANDARD_INFORMATION` the driver uses.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StdInfo {
    pub ctime: u64,
    pub mtime: u64,
    pub mft_time: u64,
    pub atime: u64,
    pub file_attrs: u32,
}

pub fn parse_std_info(v: &[u8]) -> Result<StdInfo, FsError> {
    Ok(StdInfo {
        ctime: read_u64_le(v, 0x00)?,
        mtime: read_u64_le(v, 0x08)?,
        mft_time: read_u64_le(v, 0x10)?,
        atime: read_u64_le(v, 0x18)?,
        file_attrs: read_u32_le(v, 0x20)?,
    })
}

/// A sorted, contiguous non-resident stream assembled from one or more extents.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NonResStream {
    pub runs: Vec<DataRun>,
    pub data_size: u64,
    pub initialized_size: u64,
    pub allocated_size: u64,
    pub flags: u16,
}

/// A readable attribute stream: resident bytes or decoded data runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Stream {
    Resident(Vec<u8>),
    NonResident(NonResStream),
}

/// Assembles a stream from all extents of one attribute (`parts` may come from several MFT
/// records via `$ATTRIBUTE_LIST`): sorts by `lowest_vcn` and requires contiguous VCN coverage.
pub fn build_stream(parts: &[&Attr], total_clusters: u64) -> Result<Stream, FsError> {
    if parts.is_empty() {
        return Err(FsError::NotFound);
    }
    let mut flags = 0u16;
    let mut ext: Vec<&NonResident> = Vec::with_capacity(parts.len());
    for p in parts {
        flags |= p.flags;
        match &p.value {
            AttrValue::Resident(v) => {
                if parts.len() != 1 {
                    return Err(FsError::Corrupt);
                }
                return Ok(Stream::Resident(v.clone()));
            }
            AttrValue::NonResident(nr) => ext.push(nr),
        }
    }
    ext.sort_by_key(|nr| nr.lowest_vcn);
    let first = ext[0];
    if first.lowest_vcn != 0 {
        return Err(FsError::Corrupt);
    }
    let mut runs = Vec::new();
    let mut next_vcn = 0u64;
    for nr in &ext {
        if nr.lowest_vcn != next_vcn {
            return Err(FsError::Corrupt);
        }
        let end = decode_runs(&nr.mapping_pairs, nr.lowest_vcn, total_clusters, &mut runs)?;
        if end > nr.lowest_vcn && end != nr.highest_vcn.wrapping_add(1) {
            return Err(FsError::Corrupt);
        }
        next_vcn = end;
    }
    if first.data_size > first.allocated_size {
        return Err(FsError::Corrupt);
    }
    Ok(Stream::NonResident(NonResStream {
        runs,
        data_size: first.data_size,
        initialized_size: first.initialized_size.min(first.data_size),
        allocated_size: first.allocated_size,
        flags,
    }))
}

impl Stream {
    pub fn len(&self) -> u64 {
        match self {
            Stream::Resident(v) => v.len() as u64,
            Stream::NonResident(nr) => nr.data_size,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn flags(&self) -> u16 {
        match self {
            Stream::Resident(_) => 0,
            Stream::NonResident(nr) => nr.flags,
        }
    }

    /// Reads up to `dst.len()` bytes at `off`, returning the count (0 at or past the end).
    /// Sparse runs and bytes in `[initialized_size, data_size)` read as zeros; a VCN not
    /// covered by any run returns `Corrupt`. `hint` caches the last run index so sequential
    /// reads are O(1) amortized and random reads O(log R).
    pub fn read_at<B: BlockReader>(
        &self,
        dev: &mut BlockCache<B>,
        cluster_size: u32,
        off: u64,
        dst: &mut [u8],
        hint: &mut usize,
    ) -> Result<usize, FsError> {
        let size = self.len();
        if off >= size || dst.is_empty() {
            return Ok(0);
        }
        let n = (size - off).min(dst.len() as u64) as usize;
        let nr = match self {
            Stream::Resident(v) => {
                let start = off as usize;
                dst[..n].copy_from_slice(&v[start..start + n]);
                return Ok(n);
            }
            Stream::NonResident(nr) => nr,
        };
        let cs = u64::from(cluster_size);
        let mut done = 0usize;
        while done < n {
            let pos = off + done as u64;
            if pos >= nr.initialized_size {
                dst[done..n].fill(0);
                break;
            }
            let vcn = pos / cs;
            let idx = find_run(&nr.runs, vcn, *hint).ok_or(FsError::Corrupt)?;
            *hint = idx;
            let run = nr.runs[idx];
            let run_end = run.vcn.checked_add(run.len).and_then(|v| v.checked_mul(cs)).unwrap_or(u64::MAX);
            let avail = run_end.min(nr.initialized_size) - pos;
            let take = avail.min((n - done) as u64) as usize;
            let chunk = &mut dst[done..done + take];
            match run.lcn {
                None => chunk.fill(0),
                Some(lcn) => {
                    let phys = (lcn + (vcn - run.vcn))
                        .checked_mul(cs)
                        .and_then(|b| b.checked_add(pos % cs))
                        .ok_or(FsError::Corrupt)?;
                    dev.read_data_at(phys, chunk).map_err(|e| if e == FsError::InvalidArg { FsError::Corrupt } else { e })?;
                }
            }
            done += take;
        }
        Ok(n)
    }
}

fn find_run(runs: &[DataRun], vcn: u64, hint: usize) -> Option<usize> {
    let covers = |i: usize| runs.get(i).map_or(false, |r| r.vcn <= vcn && vcn - r.vcn < r.len);
    if covers(hint) {
        return Some(hint);
    }
    if covers(hint + 1) {
        return Some(hint + 1);
    }
    let i = runs.partition_point(|r| r.vcn.saturating_add(r.len) <= vcn);
    if covers(i) {
        Some(i)
    } else {
        None
    }
}
