use crate::{btree::{Clean, Node, Rec, Row}, format::*, space::Space, Error, Mpfs, MpfsBlockDevice, Result};
use alloc::{collections::BTreeMap, string::String, vec, vec::Vec};
use core::ops::Deref;

pub const ROOT: u64 = 1;
pub const INLINE_LIMIT: usize = 2048;
pub(crate) const INODE: u8 = 1;
pub(crate) const DIRENT: u8 = 2;
pub(crate) const EXTENT: u8 = 3;
pub(crate) const XATTR: u8 = 4;
pub(crate) const ORPHAN: u8 = 5;

/// The most bytes in the name of a file or attribute.
const NAME: usize = 255;

/// A key of tree 1. The longest end in a name.
pub(crate) struct Key {
    bytes: [u8; 9 + NAME],
    len: usize,
}

impl Deref for Key {
    type Target = [u8];

    fn deref(&self) -> &[u8] { &self.bytes[..self.len] }
}

pub(crate) fn key(ino: u64, kind: u8, suffix: &[u8]) -> Key {
    let mut bytes = [0; 9 + NAME];
    let len = 9 + suffix.len();
    bytes[..8].copy_from_slice(&ino.to_le_bytes());
    bytes[8] = kind;
    bytes[9..len].copy_from_slice(suffix);
    Key { bytes, len }
}

pub(crate) fn valid(name: &str) -> bool {
    (1..=NAME).contains(&name.len()) && !matches!(name, "." | "..")
        && !name.contains(['/', '\0'])
}

pub(crate) fn string(bytes: &[u8]) -> Result<String> {
    core::str::from_utf8(bytes).map(String::from).map_err(|_| Error::Corrupt)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Rename { Replace, NoReplace, Exchange }

#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FileType { File = 1, Directory, Symlink }

impl FileType {
    fn decode(b: u8) -> Result<Self> {
        match b {
            1 => Ok(Self::File),
            2 => Ok(Self::Directory),
            3 => Ok(Self::Symlink),
            _ => Err(Error::Corrupt),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatFs {
    pub total_blocks: u64,
    pub free_blocks: u64,
    pub txg: u64,
    pub label: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirEntry {
    pub ino: u64,
    pub kind: FileType,
    pub name: String,
}

impl DirEntry {
    pub(crate) fn decode(row: Rec<'_>) -> Result<Self> {
        ensure(row.value.len() == 9)?;
        let name = string(row.key.get(9..).ok_or(Error::Corrupt)?)?;
        ensure(valid(&name))?;
        Ok(Self { ino: int(row.value, 0)?, kind: FileType::decode(row.value[8])?, name })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Inode {
    pub ino: u64,
    pub kind: FileType,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub nlink: u32,
    pub flags: u32,
    pub size: u64,
    /// Number of 4096-byte data blocks, excluding holes and metadata.
    pub blocks: u64,
    pub btime_ns: i64,
    pub mtime_ns: i64,
    pub ctime_ns: i64,
    pub atime_ns: i64,
    pub parent_ino: u64,
    // EXTENT keys live in an inode-rooted branch of tree 1. Clones
    // retain its key namespace, even after the original inode is gone.
    pub(crate) extent_root: u64,
    pub(crate) owner: u64,
    pub(crate) inline: Vec<u8>,
}

impl Inode {
    fn new(ino: u64, parent: u64, kind: FileType, mode: u32) -> Self {
        let dir = kind == FileType::Directory;
        Self { ino, kind, mode, uid: 0, gid: 0, nlink: if dir { 2 } else { 1 },
            flags: 0, size: 0, blocks: 0, btime_ns: 0, mtime_ns: 0, ctime_ns: 0, atime_ns: 0,
            parent_ino: if dir { parent } else { 0 }, extent_root: 0, owner: ino, inline: Vec::new() }
    }

    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut v = vec![self.kind as u8];
        for n in [self.mode, self.uid, self.gid, self.nlink, self.flags] {
            v.extend_from_slice(&n.to_le_bytes());
        }
        for n in [self.size, self.blocks, self.btime_ns as u64, self.mtime_ns as u64,
            self.ctime_ns as u64, self.atime_ns as u64, self.parent_ino, self.extent_root, self.owner] {
            v.extend_from_slice(&n.to_le_bytes());
        }
        v.extend_from_slice(&(self.inline.len() as u16).to_le_bytes());
        v.extend_from_slice(&self.inline);
        v
    }

    pub(crate) fn decode(ino: u64, v: &[u8]) -> Result<Self> {
        let len = int16(v, 93)?;
        ensure(len <= INLINE_LIMIT && v.len() == 95 + len)?;
        Ok(Self { ino, kind: FileType::decode(v[0])?, mode: int32(v, 1)?, uid: int32(v, 5)?,
            gid: int32(v, 9)?, nlink: int32(v, 13)?, flags: int32(v, 17)?,
            size: int(v, 21)?, blocks: int(v, 29)?, btime_ns: int(v, 37)? as i64,
            mtime_ns: int(v, 45)? as i64, ctime_ns: int(v, 53)? as i64, atime_ns: int(v, 61)? as i64,
            parent_ino: int(v, 69)?, extent_root: int(v, 77)?, owner: int(v, 85)?, inline: v[95..].to_vec() })
    }

    fn extent_key(&self, page: u64) -> Key {
        key(self.owner, EXTENT, &(page * BS).to_le_bytes())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snapshot {
    pub id: u64,
    pub name: String,
    pub created_ns: i64,
    pub fs_tree_root: u64,
    pub parent_snap_id: u64,
    pub txg: u64,
}

impl Snapshot {
    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut v = Vec::new();
        for n in [self.fs_tree_root, self.created_ns as u64, self.parent_snap_id, self.txg] {
            v.extend_from_slice(&n.to_le_bytes());
        }
        v.extend_from_slice(self.name.as_bytes());
        v
    }

    pub(crate) fn decode(row: Rec<'_>) -> Result<Self> {
        let v = row.value;
        let name = string(v.get(32..).ok_or(Error::Corrupt)?)?;
        ensure(valid(&name))?;
        Ok(Self { id: int(row.key, 0)?, fs_tree_root: int(v, 0)?, created_ns: int(v, 8)? as i64,
            parent_snap_id: int(v, 16)?, txg: int(v, 24)?, name })
    }
}

// One checksum per page permits splitting a long run without rereading
// untouched bytes. The entire checksum vector fits in one slotted record.
pub(crate) struct Extent {
    pub page: u64,
    pub phys: u64,
    pub crc: Vec<u32>,
}

impl Extent {
    pub fn end(&self) -> u64 { self.page + self.crc.len() as u64 }

    pub fn decode(row: Rec<'_>) -> Result<Self> {
        let (page, phys, count) = Self::span(row)?;
        let mut crc = Vec::with_capacity(count);
        for i in 0..count { crc.push(int32(row.value, 24 + i * 4)?) }
        Ok(Self { page, phys, crc })
    }

    /// The first page and the first block of a run, and its length.
    fn span(row: Rec<'_>) -> Result<(u64, u64, usize)> {
        let offset = int(row.key, 9)?;
        let phys = int(row.value, 0)?;
        let count = int32(row.value, 16)? as usize;
        ensure(row.key.len() == 17 && offset % BS == 0 && count > 0 && count <= BLOCK_SIZE / 4
            && row.value.len() == 24 + count * 4 && int(row.value, 8)? == count as u64 * BS
            && int32(row.value, 20)? == 0 && phys.checked_add(count as u64).is_some())?;
        Ok((offset / BS, phys, count))
    }

    fn encode(&self, from: u64, to: u64) -> Vec<u8> {
        let first = from - self.page;
        let mut v = (self.phys + first).to_le_bytes().to_vec();
        v.extend_from_slice(&((to - from) * BS).to_le_bytes());
        v.extend_from_slice(&((to - from) as u32).to_le_bytes());
        v.extend_from_slice(&0u32.to_le_bytes());
        for crc in &self.crc[first as usize..(to - self.page) as usize] {
            v.extend_from_slice(&crc.to_le_bytes());
        }
        v
    }
}

impl Node {
    pub(crate) fn edges(&self, out: &mut Vec<(u64, u8)>) -> Result<()> {
        for row in self.recs() {
            if self.level() != 0 {
                out.push((row.ptr()?, self.id()));
            } else if self.id() == SNAPS {
                out.push((Snapshot::decode(row)?.fs_tree_root, FS));
            } else if self.id() == FS {
                match row.key[8] {
                    INODE => {
                        let root = int(row.value, 77)?;
                        if root != 0 { out.push((root, FS)) }
                    }
                    EXTENT => {
                        let (_, phys, count) = Extent::span(row)?;
                        for i in 0..count { out.push((phys + i as u64, 0)) }
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }
}

impl<D: MpfsBlockDevice> Mpfs<D> {
    pub(crate) fn from_superblock(dev: D, sb: Superblock) -> Self {
        Self { dev, sb, space: None, dirty: BTreeMap::new(), clean: Clean::default(), open: BTreeMap::new(),
            dir_cursor: None, reclaim: true, poisoned: false }
    }

    pub fn format(mut dev: D, uuid: [u8; 16], label: &str) -> Result<Self> {
        if label.len() > 64 || label.contains('\0') { return Err(Error::Invalid) }
        let total_blocks = dev.block_count();
        if total_blocks < SLOTS + 4 { return Err(Error::NoSpace) }
        for slot in 0..SLOTS { dev.write_block(slot, &[0; BLOCK_SIZE])? }
        let mut fs = Self::from_superblock(dev, Superblock {
            uuid, label: label.into(), total_blocks, next_ino: ROOT + 1, next_snap: 1,
            ..Superblock::default()
        });
        let mut space = Space::default();
        space.free.insert(SLOTS, total_blocks - SLOTS)?;
        fs.space = Some(space);
        fs.reclaim = false;
        fs.atomic(|fs| {
            let root = Inode::new(ROOT, ROOT, FileType::Directory, 0o755);
            let row = Rec { key: &key(ROOT, INODE, &[]), value: &root.encode() };
            fs.sb.fs_tree_root = fs.stage(Node::new(FS, 0, [row])?)?;
            fs.sb.snap_tree_root = fs.stage(Node::new(SNAPS, 0, [])?)?;
            Ok(())
        })?;
        fs.commit_txg()?;
        Ok(fs)
    }

    /// Only the four ring slots are read. Orphan cleanup and loading
    /// free-space indexes are deferred to the first mutation.
    pub fn mount(mut dev: D) -> Result<Self> {
        let mut newest = None;
        let mut error = Error::Corrupt;
        for slot in 0..SLOTS {
            match Superblock::slot(&mut dev, slot) {
                Ok(sb) if newest.as_ref().is_none_or(|s: &Superblock| s.txg < sb.txg) => newest = Some(sb),
                Err(Error::Io) => error = Error::Io,
                _ => {}
            }
        }
        Ok(Self::from_superblock(dev, newest.ok_or(error)?))
    }

    pub fn into_device(self) -> D { self.dev }

    pub fn superblock(&self) -> &Superblock { &self.sb }

    /// Free blocks are those a write can have: the reserve for deletes and commits is not.
    pub fn statfs(&self) -> StatFs {
        let total = self.sb.total_blocks;
        let free_blocks = match &self.space {
            Some(space) => space.free.count.saturating_sub(space.reserve(total)),
            None => (total - self.sb.used_blocks).saturating_sub(Space::default().reserve(total)),
        };
        StatFs { total_blocks: self.sb.total_blocks, free_blocks, txg: self.sb.txg,
            label: self.sb.label.clone() }
    }

    pub(crate) fn set(&mut self, k: &[u8], v: Option<&[u8]>) -> Result<()> {
        self.sb.fs_tree_root = self.update(FS, self.sb.fs_tree_root, k, v)?;
        Ok(())
    }

    pub(crate) fn save(&mut self, inode: &Inode) -> Result<()> {
        self.set(&key(inode.ino, INODE, &[]), Some(&inode.encode()))
    }

    pub fn stat(&mut self, ino: u64) -> Result<Inode> {
        let v = self.get(FS, self.sb.fs_tree_root, &key(ino, INODE, &[]))?;
        let inode = Inode::decode(ino, v.rec().value)?;
        if self.reclaim && inode.nlink == 0 { return Err(Error::NotFound) }
        Ok(inode)
    }

    fn dir(&mut self, ino: u64) -> Result<Inode> {
        let inode = self.stat(ino)?;
        if inode.kind != FileType::Directory { return Err(Error::NotDirectory) }
        Ok(inode)
    }

    pub fn lookup(&mut self, dir: u64, name: &str) -> Result<Inode> {
        if !valid(name) { return Err(Error::Invalid) }
        self.dir(dir)?;
        let v = self.get(FS, self.sb.fs_tree_root, &key(dir, DIRENT, name.as_bytes()))?;
        let v = v.rec().value;
        let inode = self.stat(int(v, 0)?)?;
        ensure(v.len() == 9 && v[8] == inode.kind as u8)?;
        Ok(inode)
    }

    /// Pass the last returned name as the exclusive cursor for the next page.
    pub fn readdir(&mut self, dir: u64, after: Option<&str>, limit: usize) -> Result<Vec<DirEntry>> {
        self.dir(dir)?;
        let prefix = key(dir, DIRENT, &[]);
        // No name comes between a cursor longer than any name and what a name can hold of it.
        let after = after.unwrap_or("").as_bytes();
        let start = key(dir, DIRENT, &after[..after.len().min(NAME)]);
        let mut entries = Vec::new();
        if limit == 0 { return Ok(entries) }
        self.range(FS, self.sb.fs_tree_root, &start, true, &prefix, None, |row| {
            entries.push(DirEntry::decode(row.rec())?);
            Ok(entries.len() < limit)
        })?;
        Ok(entries)
    }

    /// Numeric cursor for the VFS. Keep the last name for sequential reads.
    /// A seek or an interleaved stream can reconstruct it in bounded batches.
    pub fn readdir_page(&mut self, dir: u64, offset: u64, limit: usize) -> Result<(Vec<DirEntry>, u64)> {
        if offset == u64::MAX || limit == 0 { return Ok((Vec::new(), offset)) }
        let (mut pos, mut after) = match self.dir_cursor.take() {
            Some((d, p, name)) if d == dir && p <= offset => (p, Some(name)),
            _ => (0, None),
        };
        while pos < offset {
            let skip = (offset - pos).min(limit as u64) as usize;
            let mut rows = self.readdir(dir, after.as_deref(), skip)?;
            if rows.len() < skip { return Ok((Vec::new(), u64::MAX)) }
            after = rows.pop().map(|row| row.name);
            pos += skip as u64;
        }
        let mut rows = self.readdir(dir, after.as_deref(), limit.saturating_add(1))?;
        if rows.len() <= limit { return Ok((rows, u64::MAX)) }
        rows.pop();
        let next = pos.checked_add(limit as u64).ok_or(Error::TooLarge)?;
        self.dir_cursor = Some((dir, next, rows[limit - 1].name.clone()));
        Ok((rows, next))
    }

    fn vacant(&mut self, dir: u64, name: &str) -> Result<()> {
        match self.lookup(dir, name) {
            Ok(_) => Err(Error::Exists),
            Err(Error::NotFound) => self.dir(dir).map(|_| ()),
            Err(e) => Err(e),
        }
    }

    pub(crate) fn attach(&mut self, dir: u64, name: &str, inode: &Inode) -> Result<()> {
        let mut v = [inode.kind as u8; 9];
        v[..8].copy_from_slice(&inode.ino.to_le_bytes());
        self.set(&key(dir, DIRENT, name.as_bytes()), Some(&v))?;
        if inode.kind == FileType::Directory {
            let mut parent = self.dir(dir)?;
            parent.nlink = parent.nlink.checked_add(1).ok_or(Error::TooLarge)?;
            self.save(&parent)?;
        }
        Ok(())
    }

    pub(crate) fn create(&mut self, dir: u64, name: &str, kind: FileType, mode: u32) -> Result<Inode> {
        self.vacant(dir, name)?;
        let ino = self.sb.next_ino;
        self.sb.next_ino = ino.checked_add(1).ok_or(Error::TooLarge)?;
        let inode = Inode::new(ino, dir, kind, mode);
        self.attach(dir, name, &inode)?;
        self.save(&inode)?;
        Ok(inode)
    }

    pub fn create_file(&mut self, dir: u64, name: &str, mode: u32) -> Result<u64> {
        self.atomic(|fs| Ok(fs.create(dir, name, FileType::File, mode)?.ino))
    }

    pub fn mkdir(&mut self, dir: u64, name: &str, mode: u32) -> Result<u64> {
        self.atomic(|fs| Ok(fs.create(dir, name, FileType::Directory, mode)?.ino))
    }

    pub fn symlink(&mut self, dir: u64, name: &str, target: &str) -> Result<u64> {
        if target.is_empty() || target.contains('\0') { return Err(Error::Invalid) }
        self.atomic(|fs| {
            let mut inode = fs.create(dir, name, FileType::Symlink, 0o777)?;
            fs.write_inode(&mut inode, 0, target.as_bytes())?;
            Ok(inode.ino)
        })
    }

    pub fn readlink(&mut self, ino: u64) -> Result<String> {
        let inode = self.stat(ino)?;
        if inode.kind != FileType::Symlink { return Err(Error::Invalid) }
        string(&self.contents(&inode)?)
    }

    pub fn hard_link(&mut self, ino: u64, dir: u64, name: &str) -> Result<()> {
        self.atomic(|fs| {
            let mut inode = fs.stat(ino)?;
            if inode.kind == FileType::Directory { return Err(Error::IsDirectory) }
            if inode.nlink == 0 { return Err(Error::NotFound) }
            fs.vacant(dir, name)?;
            inode.nlink = inode.nlink.checked_add(1).ok_or(Error::TooLarge)?;
            fs.attach(dir, name, &inode)?;
            fs.save(&inode)
        })
    }

    pub fn reflink(&mut self, ino: u64, dir: u64, name: &str) -> Result<u64> {
        self.atomic(|fs| {
            let mut clone = fs.stat(ino)?;
            if clone.kind != FileType::File { return Err(Error::Invalid) }
            clone.ino = fs.create(dir, name, clone.kind, clone.mode)?.ino;
            clone.nlink = 1;
            fs.save(&clone)?;
            Ok(clone.ino)
        })
    }

    pub fn open(&mut self, ino: u64) -> Result<()> {
        let inode = self.stat(ino)?;
        if inode.kind == FileType::Directory { return Err(Error::IsDirectory) }
        if inode.nlink == 0 { return Err(Error::NotFound) }
        let count = self.open.entry(ino).or_default();
        *count = count.checked_add(1).ok_or(Error::TooLarge)?;
        Ok(())
    }

    pub fn close(&mut self, ino: u64) -> Result<()> {
        let n = self.open.get_mut(&ino).ok_or(Error::Invalid)?;
        if *n > 1 { *n -= 1; return Ok(()) }
        if self.stat(ino)?.nlink == 0 {
            self.freeing(|fs| {
                fs.purge(ino)?;
                fs.set(&key(0, ORPHAN, &ino.to_le_bytes()), None)
            })?;
        }
        self.open.remove(&ino);
        Ok(())
    }

    /// The records of tree 1 that begin with `prefix`.
    pub(crate) fn rows(&mut self, prefix: &[u8]) -> Result<Vec<Row>> {
        let mut rows = Vec::new();
        self.range(FS, self.sb.fs_tree_root, prefix, false, prefix, None, |row| {
            rows.push(row.clone());
            Ok(true)
        })?;
        Ok(rows)
    }

    fn purge(&mut self, ino: u64) -> Result<()> {
        for row in self.rows(&ino.to_le_bytes())? {
            self.sb.fs_tree_root = self.replace(FS, self.sb.fs_tree_root, row.rec().key, None)?;
        }
        Ok(())
    }

    fn orphans(&mut self) -> Result<Vec<Row>> {
        self.rows(&key(0, ORPHAN, &[]))
    }

    fn reap(&mut self, row: Row) -> Result<()> {
        let ino = int(row.rec().key, 9)?;
        ensure(ino != ROOT && self.stat(ino)?.nlink == 0)?;
        self.purge(ino)?;
        self.set(row.rec().key, None)
    }

    /// Every orphan in an operation of its own, so many of them take no more space than one.
    pub(crate) fn reap_each(&mut self) -> Result<()> {
        for row in self.orphans()? { self.freeing(|fs| fs.reap(row))? }
        Ok(())
    }

    fn detach(&mut self, dir: u64, name: &str, inode: &Inode) -> Result<()> {
        self.set(&key(dir, DIRENT, name.as_bytes()), None)?;
        if inode.kind == FileType::Directory {
            let mut parent = self.dir(dir)?;
            parent.nlink = parent.nlink.checked_sub(1).ok_or(Error::Corrupt)?;
            self.save(&parent)?;
        }
        Ok(())
    }

    fn remove(&mut self, dir: u64, name: &str, mut inode: Inode, directory: bool) -> Result<()> {
        if inode.kind == FileType::Directory {
            if !directory { return Err(Error::IsDirectory) }
            if !self.readdir(inode.ino, None, 1)?.is_empty() { return Err(Error::NotEmpty) }
            inode.nlink = 0;
        } else {
            if directory { return Err(Error::NotDirectory) }
            inode.nlink = inode.nlink.checked_sub(1).ok_or(Error::Corrupt)?;
        }
        self.detach(dir, name, &inode)?;
        if inode.nlink == 0 {
            if !self.open.contains_key(&inode.ino) { return self.purge(inode.ino) }
            self.set(&key(0, ORPHAN, &inode.ino.to_le_bytes()), Some(&[]))?;
        }
        self.save(&inode)
    }

    pub fn unlink(&mut self, dir: u64, name: &str) -> Result<()> {
        self.freeing(|fs| {
            let inode = fs.lookup(dir, name)?;
            fs.remove(dir, name, inode, false)
        })
    }

    pub fn rmdir(&mut self, dir: u64, name: &str) -> Result<()> {
        self.freeing(|fs| {
            let inode = fs.lookup(dir, name)?;
            fs.remove(dir, name, inode, true)
        })
    }

    fn check_move(&mut self, inode: &Inode, mut dest: u64) -> Result<()> {
        if inode.kind != FileType::Directory || inode.parent_ino == dest { return Ok(()) }
        let mut seen = alloc::collections::BTreeSet::new();
        while dest != ROOT {
            if dest == inode.ino { return Err(Error::Invalid) }
            ensure(seen.insert(dest))?;
            dest = self.dir(dest)?.parent_ino;
        }
        Ok(())
    }

    fn moved(&mut self, dir: u64, name: &str, mut inode: Inode) -> Result<()> {
        if inode.kind == FileType::Directory && inode.parent_ino != dir {
            inode.parent_ino = dir;
            self.save(&inode)?;
        }
        self.attach(dir, name, &inode)
    }

    pub fn rename(&mut self, from: u64, name: &str, to: u64, new: &str, mode: Rename) -> Result<()> {
        self.atomic(|fs| {
            let src = fs.lookup(from, name)?;
            fs.dir(to)?;
            let dst = match fs.lookup(to, new) {
                Ok(_) if mode == Rename::NoReplace => return Err(Error::Exists),
                Ok(d) if d.ino == src.ino => return Ok(()),
                Ok(d) => Some(d),
                Err(Error::NotFound) if mode != Rename::Exchange => None,
                Err(e) => return Err(e),
            };
            fs.check_move(&src, to)?;
            fs.detach(from, name, &src)?;
            if let Some(d) = dst {
                if mode == Rename::Exchange {
                    fs.check_move(&d, from)?;
                    fs.detach(to, new, &d)?;
                    fs.moved(from, name, d)?;
                } else {
                    fs.remove(to, new, d, src.kind == FileType::Directory)?;
                }
            }
            fs.moved(to, new, src)
        })
    }

    pub fn chmod(&mut self, ino: u64, mode: u32) -> Result<()> {
        self.atomic(|fs| {
            let mut inode = fs.stat(ino)?;
            inode.mode = mode;
            fs.save(&inode)
        })
    }

    pub fn utimens(&mut self, ino: u64, atime_ns: i64, mtime_ns: i64) -> Result<()> {
        self.atomic(|fs| {
            let mut inode = fs.stat(ino)?;
            inode.atime_ns = atime_ns;
            inode.mtime_ns = mtime_ns;
            fs.save(&inode)
        })
    }

    pub fn getxattr(&mut self, ino: u64, name: &str) -> Result<Vec<u8>> {
        if !valid(name) { return Err(Error::Invalid) }
        self.get(FS, self.sb.fs_tree_root, &key(ino, XATTR, name.as_bytes())).map(|v| v.rec().value.to_vec())
    }

    pub fn setxattr(&mut self, ino: u64, name: &str, data: &[u8]) -> Result<()> {
        if !valid(name) { return Err(Error::Invalid) }
        if data.len() > BLOCK_SIZE { return Err(Error::TooLarge) }
        self.atomic(|fs| {
            fs.stat(ino)?;
            fs.set(&key(ino, XATTR, name.as_bytes()), Some(data))
        })
    }

    pub fn removexattr(&mut self, ino: u64, name: &str) -> Result<()> {
        if !valid(name) { return Err(Error::Invalid) }
        self.freeing(|fs| {
            fs.stat(ino)?;
            fs.set(&key(ino, XATTR, name.as_bytes()), None)
        })
    }

    pub fn listxattr(&mut self, ino: u64) -> Result<Vec<String>> {
        self.stat(ino)?;
        self.rows(&key(ino, XATTR, &[]))?.iter().map(|r| string(&r.rec().key[9..])).collect()
    }

    pub fn snapshot_create(&mut self, name: &str, created_ns: i64) -> Result<u64> {
        if !valid(name) { return Err(Error::Invalid) }
        self.atomic(|fs| {
            let id = fs.sb.next_snap;
            fs.sb.next_snap = id.checked_add(1).ok_or(Error::TooLarge)?;
            let snap = Snapshot { id, name: name.into(), fs_tree_root: fs.sb.fs_tree_root,
                created_ns, parent_snap_id: fs.sb.parent_snap, txg: fs.sb.txg.checked_add(1).ok_or(Error::TooLarge)? };
            fs.sb.snap_tree_root = fs.update(SNAPS, fs.sb.snap_tree_root,
                &id.to_le_bytes(), Some(&snap.encode()))?;
            fs.sb.parent_snap = id;
            Ok(id)
        })
    }

    pub fn snapshot_list(&mut self) -> Result<Vec<Snapshot>> {
        let mut snaps = Vec::new();
        self.range(SNAPS, self.sb.snap_tree_root, &[], false, &[], None, |row| {
            snaps.push(Snapshot::decode(row.rec())?);
            Ok(true)
        })?;
        Ok(snaps)
    }

    pub fn snapshot_restore(&mut self, id: u64) -> Result<()> {
        if !self.open.is_empty() { return Err(Error::Busy) }
        self.freeing(|fs| {
            let v = fs.get(SNAPS, fs.sb.snap_tree_root, &id.to_le_bytes())?;
            fs.sb.fs_tree_root = int(v.rec().value, 0)?;
            fs.sb.parent_snap = id;
            for row in fs.orphans()? { fs.reap(row)? }
            Ok(())
        })
    }

    pub fn snapshot_delete(&mut self, id: u64) -> Result<()> {
        self.freeing(|fs| {
            fs.sb.snap_tree_root = fs.update(SNAPS, fs.sb.snap_tree_root, &id.to_le_bytes(), None)?;
            if fs.sb.parent_snap == id { fs.sb.parent_snap = 0 }
            Ok(())
        })
    }

    fn extents(&mut self, inode: &Inode, first: u64, end: u64) -> Result<Vec<Extent>> {
        if inode.extent_root == 0 || first >= end { return Ok(Vec::new()) }
        let start = inode.extent_key(first);
        let mut runs = Vec::new();
        if let Some(row) = self.floor(inode.extent_root, &start)? {
            ensure(row.rec().key.starts_with(&start[..9]))?;
            let e = Extent::decode(row.rec())?;
            if e.end() > first { runs.push(e) }
        }
        let upper = (end <= u64::MAX / BS).then(|| inode.extent_key(end));
        self.range(FS, inode.extent_root, &start, true, &start[..9], upper.as_deref(), |row| {
            runs.push(Extent::decode(row.rec())?);
            Ok(true)
        })?;
        Ok(runs)
    }

    pub(crate) fn data_page(&mut self, e: &Extent, page: u64, out: &mut Block) -> Result<()> {
        let i = (page - e.page) as usize;
        let b = e.phys + i as u64;
        ensure((SLOTS..self.sb.total_blocks).contains(&b))?;
        self.dev.read_block(b, out)?;
        ensure(crc32c(out) == e.crc[i])
    }

    fn read_inode(&mut self, inode: &Inode, offset: u64, dst: &mut [u8]) -> Result<usize> {
        let n = inode.size.saturating_sub(offset).min(dst.len() as u64) as usize;
        if n == 0 { return Ok(0) }
        let end = offset + n as u64;
        if inode.size <= INLINE_LIMIT as u64 {
            ensure(inode.inline.len() as u64 == inode.size)?;
            dst[..n].copy_from_slice(&inode.inline[offset as usize..end as usize]);
            return Ok(n)
        }
        dst[..n].fill(0);
        let mut buf = [0; BLOCK_SIZE];
        for e in self.extents(inode, offset / BS, end.div_ceil(BS))? {
            for p in e.page.max(offset / BS)..e.end().min(end.div_ceil(BS)) {
                self.data_page(&e, p, &mut buf)?;
                let start = (p * BS).max(offset);
                let from = (start - p * BS) as usize;
                let to = (end - p * BS).min(BS) as usize;
                let pos = (start - offset) as usize;
                dst[pos..pos + to - from].copy_from_slice(&buf[from..to]);
            }
        }
        Ok(n)
    }

    pub(crate) fn contents(&mut self, inode: &Inode) -> Result<Vec<u8>> {
        let len = usize::try_from(inode.size).map_err(|_| Error::TooLarge)?;
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(len).map_err(|_| Error::TooLarge)?;
        bytes.resize(len, 0);
        self.read_inode(inode, 0, &mut bytes)?;
        Ok(bytes)
    }

    pub fn read(&mut self, ino: u64, offset: u64, dst: &mut [u8]) -> Result<usize> {
        let inode = self.stat(ino)?;
        if inode.kind == FileType::Directory { return Err(Error::IsDirectory) }
        self.read_inode(&inode, offset, dst)
    }

    fn put_run(&mut self, inode: &mut Inode, e: &Extent, from: u64, to: u64) -> Result<()> {
        if inode.extent_root == 0 { inode.extent_root = self.stage(Node::new(FS, 0, [])?)? }
        inode.extent_root = self.update(FS, inode.extent_root, &inode.extent_key(from),
            Some(&e.encode(from, to)))?;
        inode.blocks = inode.blocks.checked_add(to - from).ok_or(Error::Corrupt)?;
        Ok(())
    }

    pub(crate) fn punch(&mut self, inode: &mut Inode, first: u64, end: u64) -> Result<()> {
        self.punch_with(inode, first, end, Self::update)
    }

    fn punch_with(&mut self, inode: &mut Inode, first: u64, end: u64,
        edit: fn(&mut Self, u8, u64, &[u8], Option<&[u8]>) -> Result<u64>) -> Result<()> {
        for e in self.extents(inode, first, end)? {
            inode.extent_root = edit(self, FS, inode.extent_root, &inode.extent_key(e.page), None)?;
            inode.blocks = inode.blocks.checked_sub(e.crc.len() as u64).ok_or(Error::Corrupt)?;
            if e.page < first { self.put_run(inode, &e, e.page, first)? }
            if e.end() > end { self.put_run(inode, &e, end, e.end())? }
        }
        if inode.blocks == 0 { inode.extent_root = 0 }
        Ok(())
    }

    fn store(&mut self, inode: &mut Inode, offset: u64, data: &[u8]) -> Result<()> {
        let end = offset.checked_add(data.len() as u64).ok_or(Error::TooLarge)?;
        let first = offset / BS;
        let stop = end.div_ceil(BS);
        let old = inode.clone();
        self.punch(inode, first, stop)?;
        let mut page = first;
        while page < stop {
            // Reserve a contiguous run, then emit as many checksum
            // vectors as needed to describe it in the slotted leaves.
            let (phys, len) = self.space.as_mut().unwrap().allocate((stop - page).min(16 * 1024 * 1024 / BS))?;
            let mut used = 0;
            while used < len {
                let mut run = Extent { page, phys: phys + used, crc: Vec::new() };
                let n = (len - used).min((BS - 32 - 6 - 17 - 24) / 4);
                for i in 0..n {
                    let mut buf = [0; BLOCK_SIZE];
                    let start = (page * BS).max(offset);
                    let from = (start - page * BS) as usize;
                    let to = (end - page * BS).min(BS) as usize;
                    if from != 0 || to != BLOCK_SIZE {
                        self.read_inode(&old, page * BS, &mut buf)?;
                    }
                    let pos = (start - offset) as usize;
                    buf[from..to].copy_from_slice(&data[pos..pos + to - from]);
                    self.dev.write_block(run.phys + i, &buf)?;
                    run.crc.push(crc32c(&buf));
                    page += 1;
                }
                self.put_run(inode, &run, run.page, page)?;
                used += n;
            }
        }
        Ok(())
    }

    fn write_inode(&mut self, inode: &mut Inode, offset: u64, src: &[u8]) -> Result<()> {
        if src.is_empty() { return Ok(()) }
        let end = offset.checked_add(src.len() as u64).ok_or(Error::TooLarge)?;
        let size = inode.size.max(end);
        if size <= INLINE_LIMIT as u64 {
            inode.inline.resize(size as usize, 0);
            inode.inline[offset as usize..end as usize].copy_from_slice(src);
        } else {
            if offset >= BS && !inode.inline.is_empty() {
                self.store(inode, 0, &inode.inline.clone())?;
            }
            self.store(inode, offset, src)?;
            inode.inline.clear();
        }
        inode.size = size;
        self.save(inode)
    }

    pub fn write(&mut self, ino: u64, offset: u64, src: &[u8]) -> Result<usize> {
        self.atomic(|fs| {
            let mut inode = fs.stat(ino)?;
            if inode.kind != FileType::File { return Err(Error::Invalid) }
            fs.write_inode(&mut inode, offset, src)?;
            Ok(src.len())
        })
    }

    pub fn truncate(&mut self, ino: u64, size: u64) -> Result<()> {
        let frees = size < self.stat(ino)?.size;
        self.operation(frees, |fs| {
            let mut inode = fs.stat(ino)?;
            if inode.kind != FileType::File { return Err(Error::Invalid) }
            if size == inode.size { return Ok(()) }
            if size <= INLINE_LIMIT as u64 {
                let mut buf = vec![0; size as usize];
                fs.read_inode(&inode, 0, &mut buf)?;
                inode.inline = buf;
                inode.extent_root = 0;
                inode.blocks = 0;
            } else if size < inode.size {
                let end = inode.size.div_ceil(BS);
                fs.punch_with(&mut inode, size.div_ceil(BS), end, Self::replace)?;
                let page = size / BS;
                if size % BS != 0 && !fs.extents(&inode, page, page + 1)?.is_empty() {
                    let n = (BS - size % BS).min(inode.size - size) as usize;
                    fs.store(&mut inode, size, &[0; BLOCK_SIZE][..n])?;
                }
            } else if !inode.inline.is_empty() {
                let data = inode.inline.clone();
                fs.store(&mut inode, 0, &data)?;
                inode.inline.clear();
            }
            inode.size = size;
            fs.save(&inode)
        })
    }
}
