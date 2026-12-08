//! `NtfsFs<B>`: the read-only NTFS `ReadOnlyFs` implementation.
#![forbid(unsafe_code)]

use crate::attr::{
    build_stream, AttrValue, Stream, ATTR_COMPRESSED, ATTR_ENCRYPTED, AT_DATA, AT_VOLUME_NAME,
    FILE_ATTR_DUP_DIRECTORY, FILE_ATTR_ENCRYPTED, NS_DOS,
};
use crate::index::{lookup as index_lookup, DirIndex, DirIter, IdxEntry};
use crate::mft::{Inode, Volume, FIRST_USER_RECORD, MFT_REF_MASK, REC_BITMAP, REC_ROOT, REC_UPCASE, REC_VOLUME};
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use fs_common::binary::{decode_utf16_units, is_valid_entry_name, ntfs_filetime_to_unix};
use fs_common::cache::BlockCache;
use fs_common::{
    BlockReader, FileKind, FsDirEntry, FsError, FsKind, FsStat, FsStatVfs, ReadOnlyFs, MAX_NAME_BYTES,
    MAX_OPEN_HANDLES,
};

/// `$UpCase` is 64 Ki UTF-16 units.
const UPCASE_UNITS: usize = 65_536;
const MAX_NAME_UNITS: usize = 255;
const BITMAP_CHUNK: usize = 64 * 1024;

const S_IFDIR: u32 = 0o040_000;
const S_IFREG: u32 = 0o100_000;

/// A table that upcases ASCII and Latin-1, used when `$UpCase` cannot be read.
pub fn default_upcase() -> Vec<u16> {
    let mut t: Vec<u16> = (0..UPCASE_UNITS).map(|u| u as u16).collect();
    for u in (u16::from(b'a'))..=(u16::from(b'z')) {
        t[usize::from(u)] = u - 0x20;
    }
    for u in 0xE0u16..=0xFE {
        if u != 0xF7 {
            t[usize::from(u)] = u - 0x20;
        }
    }
    t[0xFF] = 0x178;
    t
}

struct OpenFile {
    stream: Stream,
    hint: usize,
}

/// A mounted read-only NTFS volume.
pub struct NtfsFs<B: BlockReader> {
    vol: Volume<B>,
    upcase: Vec<u16>,
    label: String,
    handles: Vec<Option<OpenFile>>,
    dir_iter: Option<DirIter>,
    free_clusters: Option<u64>,
}

impl<B: BlockReader> NtfsFs<B> {
    pub fn cluster_size(&self) -> u32 {
        self.vol.cluster_size()
    }

    pub fn label(&self) -> &str {
        &self.label
    }

    fn load_upcase(vol: &mut Volume<B>) -> Result<Vec<u16>, FsError> {
        let inode = vol.load_inode(REC_UPCASE)?;
        let s = build_stream(&inode.parts(AT_DATA, &[]), vol.boot.total_clusters)?;
        if s.len() < (UPCASE_UNITS * 2) as u64 {
            return Err(FsError::Corrupt);
        }
        let mut buf = vec![0u8; UPCASE_UNITS * 2];
        let mut hint = 0usize;
        if vol.read_stream(&s, 0, &mut buf, &mut hint)? != buf.len() {
            return Err(FsError::Corrupt);
        }
        Ok(buf.chunks_exact(2).map(|p| u16::from_le_bytes([p[0], p[1]])).collect())
    }

    fn load_label(vol: &mut Volume<B>) -> Result<String, FsError> {
        let inode = vol.load_inode(REC_VOLUME)?;
        match inode.find(AT_VOLUME_NAME, &[]).map(|a| &a.value) {
            Some(AttrValue::Resident(v)) => {
                let units: Vec<u16> = v.chunks_exact(2).map(|p| u16::from_le_bytes([p[0], p[1]])).collect();
                Ok(decode_utf16_units(&units))
            }
            _ => Ok(String::new()),
        }
    }

    fn make_stat(&self, inode: &Inode) -> FsStat {
        let si = inode.std_info().unwrap_or_default();
        let is_dir = inode.is_dir();
        let (size, alloc) = if is_dir {
            (0, 0)
        } else {
            match inode.find(AT_DATA, &[]).map(|a| &a.value) {
                Some(AttrValue::Resident(v)) => (v.len() as u64, 0),
                Some(AttrValue::NonResident(nr)) => (nr.data_size, nr.allocated_size),
                None => (0, 0),
            }
        };
        FsStat {
            ino: inode.rec_no,
            kind: if is_dir { FileKind::Dir } else { FileKind::Regular },
            mode: if is_dir { S_IFDIR | 0o555 } else { S_IFREG | 0o444 },
            nlink: u32::from(inode.hdr.link_count.max(1)),
            uid: 0,
            gid: 0,
            size,
            blocks_512: alloc.div_ceil(512),
            atime_sec: ntfs_filetime_to_unix(si.atime),
            mtime_sec: ntfs_filetime_to_unix(si.mtime),
            ctime_sec: ntfs_filetime_to_unix(si.mft_time),
        }
    }

    fn load_dir(&mut self, dir_ino: u64) -> Result<DirIndex, FsError> {
        let inode = self.vol.load_inode(dir_ino)?;
        if !inode.is_dir() {
            return Err(FsError::NotADir);
        }
        DirIndex::load(&mut self.vol, &inode)
    }

    /// Turns an index entry into a directory entry, or `None` for DOS 8.3 aliases, reserved
    /// metadata records, `$`-names in the root and names outside the shared name contract.
    fn to_dir_entry(dir_ino: u64, e: &IdxEntry) -> Option<FsDirEntry> {
        let rec = e.mft_ref & MFT_REF_MASK;
        if e.namespace == NS_DOS || rec < FIRST_USER_RECORD {
            return None;
        }
        if dir_ino == REC_ROOT && e.name.first() == Some(&u16::from(b'$')) {
            return None;
        }
        let name = decode_utf16_units(&e.name);
        if !is_valid_entry_name(&name) {
            return None;
        }
        let kind = if e.file_attrs & FILE_ATTR_DUP_DIRECTORY != 0 { FileKind::Dir } else { FileKind::Regular };
        Some(FsDirEntry { ino: rec, kind, name })
    }

    fn count_free_clusters(&mut self) -> Result<u64, FsError> {
        let inode = self.vol.load_inode(REC_BITMAP)?;
        let s = build_stream(&inode.parts(AT_DATA, &[]), self.vol.boot.total_clusters)?;
        let total = self.vol.boot.total_clusters;
        let need = total.div_ceil(8);
        if s.len() < need {
            return Err(FsError::Corrupt);
        }
        let mut buf = vec![0u8; BITMAP_CHUNK];
        let (mut off, mut used, mut hint) = (0u64, 0u64, 0usize);
        while off < need {
            let want = (need - off).min(BITMAP_CHUNK as u64) as usize;
            let n = self.vol.read_stream(&s, off, &mut buf[..want], &mut hint)?;
            if n != want {
                return Err(FsError::Corrupt);
            }
            for (i, &b) in buf[..want].iter().enumerate() {
                let first_bit = (off + i as u64) * 8;
                let valid = (total - first_bit).min(8) as u32;
                let mask = if valid >= 8 { 0xFF } else { (1u8 << valid) - 1 };
                used += u64::from((b & mask).count_ones());
            }
            off += want as u64;
        }
        Ok(total - used.min(total))
    }
}

impl<B: BlockReader> ReadOnlyFs<B> for NtfsFs<B> {
    fn mount(dev: BlockCache<B>) -> Result<Self, FsError> {
        let mut vol = Volume::open(dev)?;
        let root = vol.load_inode(REC_ROOT).map_err(|_| FsError::Corrupt)?;
        if !root.is_dir() {
            return Err(FsError::Corrupt);
        }
        DirIndex::load(&mut vol, &root)?;
        let upcase = Self::load_upcase(&mut vol).unwrap_or_else(|_| default_upcase());
        let label = Self::load_label(&mut vol).unwrap_or_default();
        Ok(NtfsFs { vol, upcase, label, handles: Vec::new(), dir_iter: None, free_clusters: None })
    }

    fn kind(&self) -> FsKind {
        FsKind::Ntfs
    }

    fn root_ino(&self) -> u64 {
        REC_ROOT
    }

    fn lookup(&mut self, dir_ino: u64, name: &str) -> Result<FsStat, FsError> {
        if name.is_empty() || name == "." || name == ".." || name.contains('/') {
            return Err(FsError::InvalidArg);
        }
        if name.len() > MAX_NAME_BYTES * 4 {
            return Err(FsError::NameTooLong);
        }
        let units: Vec<u16> = name.encode_utf16().collect();
        if units.len() > MAX_NAME_UNITS {
            return Err(FsError::NameTooLong);
        }
        let dir = self.load_dir(dir_ino)?;
        let entry = index_lookup(&mut self.vol, &dir, &self.upcase, &units)?.ok_or(FsError::NotFound)?;
        self.stat(entry.mft_ref & MFT_REF_MASK)
    }

    fn stat(&mut self, ino: u64) -> Result<FsStat, FsError> {
        let inode = self.vol.load_inode(ino)?;
        Ok(self.make_stat(&inode))
    }

    fn read_dir(
        &mut self,
        dir_ino: u64,
        offset: u64,
        max_entries: usize,
        out: &mut Vec<FsDirEntry>,
    ) -> Result<u64, FsError> {
        if offset == u64::MAX {
            return Ok(u64::MAX);
        }
        if max_entries == 0 {
            return Ok(offset);
        }
        // Resume the cached traversal on a sequential read; otherwise restart and skip.
        let mut it = match self.dir_iter.take() {
            Some(it) if it.dir_ino == dir_ino && it.ordinal == offset => it,
            _ => {
                let dir = self.load_dir(dir_ino)?;
                let mut it = DirIter::new(dir_ino, dir);
                while it.ordinal < offset {
                    if it.next_entry(&mut self.vol)?.is_none() {
                        return Ok(u64::MAX);
                    }
                }
                it
            }
        };
        let mut emitted = 0usize;
        while emitted < max_entries {
            match it.next_entry(&mut self.vol)? {
                None => return Ok(u64::MAX),
                Some(e) => {
                    if let Some(d) = Self::to_dir_entry(dir_ino, &e) {
                        out.push(d);
                        emitted += 1;
                    }
                }
            }
        }
        let cursor = it.ordinal;
        self.dir_iter = Some(it);
        Ok(cursor)
    }

    fn open_file(&mut self, ino: u64) -> Result<u64, FsError> {
        let inode = self.vol.load_inode(ino)?;
        if inode.is_dir() {
            return Err(FsError::IsADir);
        }
        if inode.std_info().map_or(false, |si| si.file_attrs & FILE_ATTR_ENCRYPTED != 0) {
            return Err(FsError::Unsupported);
        }
        let parts = inode.parts(AT_DATA, &[]);
        if parts.iter().any(|a| a.flags & (ATTR_COMPRESSED | ATTR_ENCRYPTED) != 0) {
            return Err(FsError::Unsupported);
        }
        let stream = if parts.is_empty() {
            Stream::Resident(Vec::new())
        } else {
            build_stream(&parts, self.vol.boot.total_clusters)?
        };
        let file = OpenFile { stream, hint: 0 };
        let slot = match self.handles.iter().position(|h| h.is_none()) {
            Some(i) => i,
            None if self.handles.len() < MAX_OPEN_HANDLES => {
                self.handles.push(None);
                self.handles.len() - 1
            }
            None => return Err(FsError::TooManyOpen),
        };
        self.handles[slot] = Some(file);
        Ok(slot as u64 + 1)
    }

    fn read_file(&mut self, handle: u64, offset: u64, dst: &mut [u8]) -> Result<usize, FsError> {
        let idx = handle.checked_sub(1).ok_or(FsError::InvalidArg)? as usize;
        let file = self.handles.get_mut(idx).and_then(|h| h.as_mut()).ok_or(FsError::InvalidArg)?;
        self.vol.read_stream(&file.stream, offset, dst, &mut file.hint)
    }

    fn close_file(&mut self, handle: u64) {
        if let Some(slot) = handle.checked_sub(1).and_then(|i| self.handles.get_mut(i as usize)) {
            *slot = None;
        }
    }

    fn read_link(&mut self, ino: u64, _out: &mut Vec<u8>) -> Result<(), FsError> {
        self.vol.load_inode(ino)?;
        Err(FsError::InvalidArg)
    }

    fn statfs(&mut self) -> Result<FsStatVfs, FsError> {
        if self.free_clusters.is_none() {
            self.free_clusters = Some(self.count_free_clusters().unwrap_or(0));
        }
        Ok(FsStatVfs {
            block_size: u64::from(self.vol.cluster_size()),
            total_blocks: self.vol.boot.total_clusters,
            free_blocks: self.free_clusters.unwrap_or(0),
            total_inodes: self.vol.mft_records,
            free_inodes: 0,
            max_name_len: MAX_NAME_BYTES as u32,
            read_only: true,
            kind: FsKind::Ntfs,
            label: self.label.clone(),
        })
    }
}
