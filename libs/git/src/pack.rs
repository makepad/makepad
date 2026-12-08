use std::fs;
use std::path::{Path, PathBuf};

use crate::error::GitError;
use crate::object::{Object, ObjectKind};
use crate::oid::ObjectId;

/// Trait for looking up object offsets in a pack — used for delta resolution.
pub trait PackLookup {
    fn find_offset(&self, oid: &ObjectId) -> Option<u64>;
}

/// The parsed tables of a pack index. Every reader of the same .idx file in
/// the process shares one copy: a large repository's index (the Linux
/// kernel's 14M objects parse to ~500 MB) is not parsed again per reader
/// thread.
struct IdxTables {
    fanout: [u32; 256],
    oids: Vec<ObjectId>,
    offsets: Vec<u64>,
    sorted_offsets: Vec<u64>,
}

/// Parsed indexes survive reader closes, by canonical .idx path, length and
/// mtime. A new index retires entries whose files have been removed by repack.
type SharedTables = std::collections::HashMap<PathBuf, (u64, Option<std::time::SystemTime>, std::sync::Arc<IdxTables>)>;
static SHARED_TABLES: std::sync::Mutex<Option<SharedTables>> = std::sync::Mutex::new(None);

/// In-memory representation of a pack index (.idx v2) with positional object reads.
pub struct PackIndex {
    pub pack_path: PathBuf,
    tables: std::sync::Arc<IdxTables>,
    read_account: crate::memory::MemoryAccount,
    metadata_lease: Option<crate::memory::Reservation>,
    stats: std::cell::Cell<ReadPhases>,
    /// The pack file kept open for bounded reads and `object_size`.
    header_file: std::cell::RefCell<Option<fs::File>>,
    delta_bases: std::cell::RefCell<crate::memory::ReadLru<u64, (ObjectKind, std::sync::Arc<[u8]>)>>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ReadPhases {
    pub pack_load_ms: f64,
    pub inflate_ms: f64,
    pub pack_bytes_read: u64,
    pub objects_inflated: u64,
}

impl PackLookup for PackIndex {
    fn find_offset(&self, oid: &ObjectId) -> Option<u64> {
        let first_byte = oid.as_bytes()[0] as usize;
        let start = if first_byte == 0 {
            0
        } else {
            self.tables.fanout[first_byte - 1] as usize
        };
        let end = self.tables.fanout[first_byte] as usize;
        let slice = &self.tables.oids[start..end];
        match slice.binary_search_by(|probe| probe.as_bytes().cmp(oid.as_bytes())) {
            Ok(idx) => Some(self.tables.offsets[start + idx]),
            Err(_) => None,
        }
    }
}

/// Read and parse a v2 pack index file (or share the tables of a reader
/// that already has).
pub fn read_pack_index(idx_path: &Path) -> Result<PackIndex, GitError> {
    let path = idx_path.canonicalize().map_err(|e| GitError::io_at("resolve pack index", idx_path, e))?;
    let idx_path = path.as_path();
    let meta = fs::metadata(idx_path).map_err(|e| GitError::io_at("stat pack index", idx_path, e))?;
    let key = (meta.len(), meta.modified().ok());
    // Held while parsing, so readers opening together parse once.
    let mut shared = SHARED_TABLES.lock().unwrap_or_else(|e| e.into_inner());
    let shared = shared.get_or_insert_with(Default::default);
    let tables = match shared.get(idx_path).filter(|(len, time, _)| (*len, *time) == key).map(|(_, _, t)| t.clone()) {
        Some(tables) => tables,
        None => {
            let tables = std::sync::Arc::new(parse_pack_index(idx_path)?);
            shared.retain(|path, _| path.exists());
            shared.insert(idx_path.to_path_buf(), (key.0, key.1, tables.clone()));
            tables
        }
    };
    Ok(PackIndex {
        pack_path: idx_path.with_extension("pack"),
        tables,
        read_account: crate::memory::read_account(),
        metadata_lease: None,
        stats: std::cell::Cell::new(ReadPhases::default()),
        header_file: std::cell::RefCell::new(None),
        delta_bases: std::cell::RefCell::new(crate::memory::ReadLru::new(crate::memory::READ_CACHE_BYTES)),
    })
}

fn parse_pack_index(idx_path: &Path) -> Result<IdxTables, GitError> {
    let data = fs::read(idx_path).map_err(|e| GitError::io_at("read pack index", idx_path, e))?;

    // Check v2 magic: ff744f63
    if data.len() < 8 + 1024 + 40 {
        return Err(GitError::CorruptPack("index too small".into()));
    }
    let magic = &data[0..4];
    if magic != [0xff, 0x74, 0x4f, 0x63] {
        return Err(GitError::CorruptPack("not a v2 pack index".into()));
    }
    let version = read_u32(&data, 4);
    if version != 2 {
        return Err(GitError::CorruptPack(format!(
            "unsupported index version: {}",
            version
        )));
    }
    let mut pos = 8;

    // Fanout table: 256 x 4-byte big-endian
    let mut fanout = [0u32; 256];
    for i in 0..256 {
        fanout[i] = read_u32(&data, pos);
        pos += 4;
    }
    let total_objects = fanout[255] as usize;

    // OID table: total_objects x 20 bytes
    let table = data.get(pos..pos + total_objects * 20).ok_or_else(|| GitError::CorruptPack("truncated OID table".into()))?;
    let oids: Vec<ObjectId> = table.chunks_exact(20).map(|c| ObjectId::from_bytes(c.try_into().unwrap())).collect();
    pos += total_objects * 20;

    // CRC32 table: skip (total_objects x 4 bytes)
    pos += total_objects * 4;

    // Offset table: total_objects x 4 bytes
    let mut offsets = Vec::with_capacity(total_objects);
    let large_offset_start = pos + total_objects * 4;
    if large_offset_start + 40 > data.len() { return Err(GitError::CorruptPack("truncated offset table".into())); }
    for _ in 0..total_objects {
        let off = read_u32(&data, pos);
        pos += 4;
        if off & 0x80000000 != 0 {
            // MSB set: index into large offset table
            let large_idx = (off & 0x7FFFFFFF) as usize;
            let large_pos = large_offset_start + large_idx * 8;
            if large_pos + 8 > data.len() {
                return Err(GitError::CorruptPack("truncated large offset table".into()));
            }
            let hi = read_u32(&data, large_pos) as u64;
            let lo = read_u32(&data, large_pos + 4) as u64;
            offsets.push((hi << 32) | lo);
        } else {
            offsets.push(off as u64);
        }
    }

    let sorted_offsets = match reverse_index(idx_path, &data, &offsets) {
        Some(sorted) => sorted,
        None => {
            let mut sorted = offsets.clone();
            sorted.sort_unstable();
            sorted
        }
    };
    Ok(IdxTables { fanout, oids, offsets, sorted_offsets })
}

/// The offsets in pack order from the pack's reverse index (`.rev`, which
/// git writes beside the pack: each object's index position, in pack
/// order), instead of sorting them: a 12M-object pack's sort took half a
/// second of every index parse. `None` without a valid one for this pack.
fn reverse_index(idx_path: &Path, idx: &[u8], offsets: &[u64]) -> Option<Vec<u64>> {
    let data = fs::read(idx_path.with_extension("rev")).ok()?;
    let n = offsets.len();
    // "RIDX", version 1, hash id 1 (SHA-1), n positions, the pack's
    // checksum and the file's own.
    if data.len() != 12 + 4 * n + 40 || data[0..4] != *b"RIDX" || read_u32(&data, 4) != 1 || read_u32(&data, 8) != 1 {
        return None;
    }
    // The pack checksum both files name must agree.
    if idx.len() < 40 || data[12 + 4 * n..12 + 4 * n + 20] != idx[idx.len() - 40..idx.len() - 20] {
        return None;
    }
    let mut sorted = Vec::with_capacity(n);
    for i in 0..n {
        sorted.push(*offsets.get(read_u32(&data, 12 + 4 * i) as usize)?);
    }
    sorted.windows(2).all(|w| w[0] < w[1]).then_some(sorted)
}

impl PackIndex {
    pub fn retained_bytes(&self) -> usize {
        let t = &self.tables;
        t.oids.capacity() * std::mem::size_of::<ObjectId>() + (t.offsets.capacity() + t.sorted_offsets.capacity()) * 8
    }
    pub fn read_phases(&self) -> ReadPhases { self.stats.get() }
    /// Bind optional retention to the caller's existing history account.
    /// Metadata and active objects must remain readable even above its budget;
    /// optional cache entries use `try_reserve` and simply cease being retained.
    pub fn set_read_budget(&mut self, account: crate::memory::MemoryAccount, bytes: usize) -> Result<(), GitError> {
        self.delta_bases.borrow_mut().clear();
        self.delta_bases.borrow_mut().resize(bytes.min(crate::memory::READ_CACHE_BYTES));
        self.metadata_lease = None;
        self.metadata_lease = Some(account.reserve(self.retained_bytes()));
        self.read_account = account;
        Ok(())
    }

    /// Open the pack handle without reading the pack into memory.
    pub fn ensure_loaded(&self) -> Result<(), GitError> {
        let mut slot = self.header_file.borrow_mut();
        if slot.is_none() { *slot = Some(fs::File::open(&self.pack_path).map_err(|e| GitError::io_at("open pack", &self.pack_path, e))?); }
        Ok(())
    }

    /// An independent bounded reader sharing only immutable parsed tables.
    pub(crate) fn reader(&self) -> Self {
        Self {
            pack_path: self.pack_path.clone(), tables: self.tables.clone(),
            read_account: self.read_account.clone(), metadata_lease: None,
            stats: Default::default(), header_file: Default::default(),
            delta_bases: std::cell::RefCell::new(crate::memory::ReadLru::new(crate::memory::READ_CACHE_BYTES)),
        }
    }

    /// Resolve iteratively: long delta chains do not consume the call stack.
    pub fn read_object(&self, offset: u64) -> Result<Object, GitError> {
        let mut at = offset;
        let mut chain = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let (kind, mut data) = loop {
            if !seen.insert(at) { return Err(GitError::CorruptPack("cyclic delta chain".into())); }
            if let Some(hit) = self.delta_bases.borrow_mut().get(&at).cloned() { break hit; }
            if let Some(base) = self.delta_parent(at)? {
                // Keep only offsets while finding the base. Retaining inflated
                // delta programs here makes memory scale with chain depth.
                chain.push(at);
                at = base;
            } else {
                let (kind, bytes, _) = self.read_window(at)?;
                let kind = ObjectKind::from_type_num(kind)?;
                let data: std::sync::Arc<[u8]> = bytes.into();
                self.cache_base(at, kind, &data);
                break (kind, data);
            }
        };
        let mut _base = self.read_account.reserve(data.len());
        while let Some(at) = chain.pop() {
            let (_, delta, _) = self.read_window(at)?;
            let _delta = self.read_account.reserve(delta.len());
            let (_, n) = read_delta_size(&delta, 0)?;
            let (size, _) = read_delta_size(&delta, n)?;
            let result_lease = self.read_account.reserve(usize::try_from(size).map_err(|_| GitError::CorruptPack("delta result too large".into()))?);
            data = apply_delta(&data, &delta)?.into();
            _base = result_lease;
            self.cache_base(at, kind, &data);
        }
        Ok(Object { kind, data: data.to_vec() })
    }

    fn cache_base(&self, at: u64, kind: ObjectKind, data: &std::sync::Arc<[u8]>) {
        self.delta_bases.borrow_mut().insert(at, data.len().saturating_add(128), &self.read_account, || (kind, data.clone()));
    }

    fn range_end(&self, offset: u64, file: &fs::File) -> Result<u64, GitError> {
        if self.tables.sorted_offsets.binary_search(&offset).is_err() {
            return Err(GitError::CorruptPack("offset absent from index".into()));
        }
        let i = self.tables.sorted_offsets.partition_point(|o| *o <= offset);
        Ok(match self.tables.sorted_offsets.get(i) {
            Some(end) => *end,
            None => file.metadata()?.len().saturating_sub(20),
        })
    }

    /// The largest valid size + delta-base header fits in 30 bytes. Reading
    /// this prefix lets us walk arbitrarily long chains without retaining any
    /// compressed or inflated delta programs from the walk.
    fn delta_parent(&self, offset: u64) -> Result<Option<u64>, GitError> {
        let start = crate::clock::Stopwatch::start();
        self.ensure_loaded()?;
        let slot = self.header_file.borrow();
        let file = slot.as_ref().unwrap();
        let end = self.range_end(offset, file)?;
        let len = end.checked_sub(offset).ok_or_else(|| GitError::CorruptPack("invalid object range".into()))?.min(32) as usize;
        let mut prefix = [0; 32];
        read_exact_at(file, &mut prefix[..len], offset)?;
        let mut stats = self.stats.get();
        stats.pack_load_ms += start.elapsed_ms();
        stats.pack_bytes_read += len as u64;
        self.stats.set(stats);
        Ok(entry_header(&prefix[..len], offset, self)?.2)
    }

    fn read_window(&self, offset: u64) -> Result<(u8, Vec<u8>, Option<u64>), GitError> {
        let account = &self.read_account;
        let start = crate::clock::Stopwatch::start();
        self.ensure_loaded()?;
        let slot = self.header_file.borrow();
        let file = slot.as_ref().unwrap();
        let end = self.range_end(offset, file)?;
        let length = usize::try_from(end.checked_sub(offset).ok_or_else(|| GitError::CorruptPack("invalid object range".into()))?).map_err(|_| GitError::CorruptPack("object too large".into()))?;
        let _compressed = account.reserve(length);
        let mut data = vec![0; length];
        read_exact_at(file, &mut data, offset)?;
        drop(slot);
        let mut stats = self.stats.get(); stats.pack_load_ms += start.elapsed_ms(); stats.pack_bytes_read += length as u64; self.stats.set(stats);
        let (kind, size, base_offset, pos) = entry_header(&data, offset, self)?;
        let _inflated = account.reserve(size);
        let start = crate::clock::Stopwatch::start();
        let inflated = zlib_decompress(&data[pos..], size)?;
        let mut stats = self.stats.get(); stats.inflate_ms += start.elapsed_ms(); stats.objects_inflated += 1; self.stats.set(stats);
        Ok((kind, inflated, base_offset))
    }

    /// The inflated size of the object at `offset`, from its pack entry
    /// header, without reading its content or any delta base. A base
    /// object's size is the header varint. A delta's result size is the
    /// second varint of the delta payload, so the (small) delta payload is
    /// inflated; its base chain is never touched. Uses positional reads from
    /// the same kept-open handle as object reads.
    pub fn object_size(&self, offset: u64) -> Result<u64, GitError> {
        self.ensure_loaded()?;
        let slot = self.header_file.borrow();
        let file = slot.as_ref().unwrap();
        let end = self.range_end(offset, file)?;
        let length = end.checked_sub(offset).ok_or_else(|| GitError::CorruptPack("invalid object range".into()))?;
        let mut owned = vec![0; length.min(32) as usize];
        read_exact_at(file, &mut owned, offset)?;
        if (owned.first().copied().unwrap_or(0) >> 4) & 7 >= 6 {
            owned.resize(usize::try_from(length).map_err(|_| GitError::CorruptPack("object too large".into()))?, 0);
            read_exact_at(file, &mut owned, offset)?;
        }
        let entry = owned.as_slice();
        let mut pos = 0;
        let mut next = || -> Result<u8, GitError> { let b = *entry.get(pos).ok_or_else(|| GitError::CorruptPack("truncated object header".into()))?; pos += 1; Ok(b) };
        let first = next()?;
        let kind = (first >> 4) & 7;
        let mut size = (first & 15) as u64;
        let (mut byte, mut shift) = (first, 4);
        while byte & 128 != 0 {
            byte = next()?;
            if shift > 57 { return Err(GitError::CorruptPack("object size overflow".into())); }
            size |= ((byte & 127) as u64) << shift;
            shift += 7;
        }
        match kind {
            1..=4 => Ok(size),
            6 | 7 => {
                if kind == 6 { while next()? & 128 != 0 {} } else { for _ in 0..20 { next()?; } }
                let delta = zlib_decompress(entry.get(pos..).unwrap_or(&[]), size as usize)?;
                let (_, n) = read_delta_size(&delta, 0)?;
                Ok(read_delta_size(&delta, n)?.0)
            }
            _ => Err(GitError::CorruptPack(format!("unknown pack object type: {kind}"))),
        }
    }

}

fn entry_header(data: &[u8], offset: u64, lookup: &dyn PackLookup) -> Result<(u8, usize, Option<u64>, usize), GitError> {
    let mut pos = 0;
    let next = |pos: &mut usize| -> Result<u8, GitError> { let b = data.get(*pos).copied().ok_or_else(|| GitError::CorruptPack("truncated object header".into()))?; *pos += 1; Ok(b) };
    let first = next(&mut pos)?;
    let kind = (first >> 4) & 7;
    let mut size = (first & 15) as usize;
    let mut byte = first; let mut shift = 4;
    while byte & 128 != 0 { byte = next(&mut pos)?; if shift >= usize::BITS { return Err(GitError::CorruptPack("object size overflow".into())); } size |= ((byte & 127) as usize) << shift; shift += 7; }
    let base_offset = match kind {
        6 => { let mut byte = next(&mut pos)?; let mut back = (byte & 127) as u64; while byte & 128 != 0 { byte = next(&mut pos)?; back = back.checked_add(1).and_then(|b| b.checked_mul(128)).and_then(|b| b.checked_add((byte & 127) as u64)).ok_or_else(|| GitError::CorruptPack("delta offset overflow".into()))?; } Some(offset.checked_sub(back).ok_or_else(|| GitError::CorruptPack("delta before pack".into()))?) }
        7 => { let end = pos + 20; let oid = ObjectId::from_slice(data.get(pos..end).ok_or_else(|| GitError::CorruptPack("truncated delta oid".into()))?)?; pos = end; Some(lookup.find_offset(&oid).ok_or_else(|| GitError::CorruptPack("delta base absent".into()))?) }
        _ => None,
    };
    Ok((kind, size, base_offset, pos))
}

/// Positional I/O does not mutate a shared file cursor.
fn read_exact_at(file: &fs::File, mut data: &mut [u8], mut offset: u64) -> std::io::Result<()> {
    while !data.is_empty() {
        #[cfg(unix)]
        let result = { use std::os::unix::fs::FileExt; file.read_at(data, offset) };
        #[cfg(windows)]
        let result = { use std::os::windows::fs::FileExt; file.seek_read(data, offset) };
        #[cfg(not(any(unix, windows)))]
        let result = {
            use std::io::{Read, Seek, SeekFrom};
            let mut file = file.try_clone()?;
            file.seek(SeekFrom::Start(offset))?;
            file.read(data)
        };
        match result {
            Ok(0) => return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof)),
            Ok(n) => { offset += n as u64; data = &mut data[n..]; }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Apply a git delta to a base object.
fn apply_delta(base: &[u8], delta: &[u8]) -> Result<Vec<u8>, GitError> {
    let mut pos = 0;

    let (_base_size, bytes_read) = read_delta_size(delta, pos)?;
    pos += bytes_read;

    let (result_size, bytes_read) = read_delta_size(delta, pos)?;
    pos += bytes_read;

    let mut result = Vec::with_capacity(result_size as usize);

    while pos < delta.len() {
        let cmd = delta[pos];
        pos += 1;

        if cmd & 0x80 != 0 {
            let mut copy_offset: u32 = 0;
            let mut copy_size: u32 = 0;

            if cmd & 0x01 != 0 {
                copy_offset |= delta[pos] as u32;
                pos += 1;
            }
            if cmd & 0x02 != 0 {
                copy_offset |= (delta[pos] as u32) << 8;
                pos += 1;
            }
            if cmd & 0x04 != 0 {
                copy_offset |= (delta[pos] as u32) << 16;
                pos += 1;
            }
            if cmd & 0x08 != 0 {
                copy_offset |= (delta[pos] as u32) << 24;
                pos += 1;
            }
            if cmd & 0x10 != 0 {
                copy_size |= delta[pos] as u32;
                pos += 1;
            }
            if cmd & 0x20 != 0 {
                copy_size |= (delta[pos] as u32) << 8;
                pos += 1;
            }
            if cmd & 0x40 != 0 {
                copy_size |= (delta[pos] as u32) << 16;
                pos += 1;
            }

            if copy_size == 0 {
                copy_size = 0x10000;
            }

            let start = copy_offset as usize;
            let end = start + copy_size as usize;
            if end > base.len() {
                return Err(GitError::CorruptPack(format!(
                    "delta copy out of range: {}..{} but base is {} bytes",
                    start,
                    end,
                    base.len()
                )));
            }
            result.extend_from_slice(&base[start..end]);
        } else if cmd > 0 {
            let n = cmd as usize;
            if pos + n > delta.len() {
                return Err(GitError::CorruptPack("delta insert truncated".into()));
            }
            result.extend_from_slice(&delta[pos..pos + n]);
            pos += n;
        } else {
            return Err(GitError::CorruptPack(
                "delta: reserved instruction 0x00".into(),
            ));
        }
    }

    if result.len() != result_size as usize {
        return Err(GitError::CorruptPack(format!(
            "delta result size mismatch: expected {}, got {}",
            result_size,
            result.len()
        )));
    }

    Ok(result)
}

fn read_delta_size(data: &[u8], start: usize) -> Result<(u64, usize), GitError> {
    let mut pos = start;
    let mut size: u64 = 0;
    let mut shift = 0;
    loop {
        if pos >= data.len() {
            return Err(GitError::CorruptPack("truncated delta size".into()));
        }
        let byte = data[pos];
        pos += 1;
        size |= ((byte & 0x7F) as u64) << shift;
        shift += 7;
        if byte & 0x80 == 0 {
            break;
        }
    }
    Ok((size, pos - start))
}

fn zlib_decompress(data: &[u8], expected_size: usize) -> Result<Vec<u8>, GitError> {
    let mut buf = vec![0u8; expected_size];
    let (_, written) = makepad_fast_inflate::zlib_decompress(data, &mut buf)
        .map_err(|e| GitError::CorruptPack(format!("zlib decompress failed: {}", e)))?;
    buf.truncate(written);
    Ok(buf)
}

fn read_u32(data: &[u8], pos: usize) -> u32 {
    u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]])
}

/// Find all pack files in .git/objects/pack/
pub fn find_packs(git_dir: &Path) -> Result<Vec<PackIndex>, GitError> {
    find_packs_in_objects_dir(&git_dir.join("objects"))
}

/// Find all pack files under an `objects` directory (the repository's own or
/// an alternate's).
pub fn find_packs_in_objects_dir(objects_dir: &Path) -> Result<Vec<PackIndex>, GitError> {
    let pack_dir = objects_dir.join("pack");
    let mut packs = Vec::new();

    let entries = match fs::read_dir(&pack_dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(packs),
        Err(e) => return Err(GitError::io_at("list pack directory", &pack_dir, e)),
    };

    for entry in entries {
        let entry = entry.map_err(|e| GitError::io_at("list pack directory", &pack_dir, e))?;
        let path = entry.path();
        if path.extension().map(|e| e == "idx").unwrap_or(false) {
            // an index a repack removed after the listing: its objects are in the pack that
            // replaced it, as git skips such a pack too. Its error failed every read of a
            // repository listed while another process repacked it (11-13).
            match read_pack_index(&path) {
                Ok(pack) => packs.push(pack),
                Err(GitError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
    }

    Ok(packs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indexes_survive_closed_readers_and_refresh_after_replacement() {
        let dir = crate::test_support::tempdir().unwrap();
        crate::test_support::write_pack(dir.path(), &[(ObjectKind::Blob, b"one".to_vec())]).unwrap();
        let pack = find_packs(dir.path()).unwrap().pop().unwrap();
        let path = pack.pack_path.with_extension("idx");
        let tables = std::sync::Arc::downgrade(&pack.tables);
        drop(pack);
        let reopened = read_pack_index(&path).unwrap();
        assert!(std::sync::Arc::ptr_eq(&tables.upgrade().unwrap(), &reopened.tables), "closing readers must not trigger another parse");
        let other = crate::test_support::tempdir().unwrap();
        crate::test_support::write_pack(other.path(), &[(ObjectKind::Blob, b"two".to_vec()), (ObjectKind::Blob, b"three".to_vec())]).unwrap();
        let replacement = find_packs(other.path()).unwrap().pop().unwrap();
        fs::copy(replacement.pack_path.with_extension("idx"), &path).unwrap();
        let changed = read_pack_index(&path).unwrap();
        assert!(!std::sync::Arc::ptr_eq(&reopened.tables, &changed.tables), "changed size/mtime must invalidate parsed tables");
        assert_eq!(changed.tables.oids.len(), 2);
        // an index a repack removed between the listing and its open (a dangling link stands in
        // for it) is skipped, and the others still read
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(dir.path().join("gone"), path.with_file_name("pack-gone.idx")).unwrap();
            assert_eq!(find_packs(dir.path()).unwrap().len(), 1, "a vanished index is skipped");
        }
    }

    #[test]
    fn an_object_read_that_fails_names_what_it_did_to_which_file() {
        // a pack directory that does not list (a file where it should be): the packs' error names
        // the listing and its path, and the read says the object is no loose one either
        let dir = crate::test_support::tempdir().unwrap();
        let git_dir = dir.path().join(".git");
        fs::create_dir_all(git_dir.join("objects")).unwrap();
        fs::write(git_dir.join("objects").join("pack"), "").unwrap();
        let pack_dir = git_dir.join("objects").join("pack");
        let e = find_packs(&git_dir).err().unwrap().to_string();
        assert!(e.starts_with(&format!("IO error: list pack directory {}: ", pack_dir.display())), "{e}");
        let oid = ObjectId::from_hex("5e4999f3bfe35be914c4bba7b0a362112cd4474c").unwrap();
        let mut repo = crate::Repository::open_git_dir(git_dir.clone(), dir.path().to_path_buf()).unwrap();
        let e = repo.read_commit(&oid).err().unwrap().to_string();
        assert!(e.contains(&format!("list pack directory {}", pack_dir.display())) && e.ends_with(&format!("; and {} is no loose object", oid.to_hex())), "{e}");
    }

    #[test]
    fn test_read_from_pack() {
        let dir = crate::test_support::tempdir().unwrap();
        let git_dir = dir.path().join(".git");
        fs::create_dir_all(git_dir.join("objects")).unwrap();
        let ids = crate::test_support::write_pack(
            &git_dir,
            &[(ObjectKind::Blob, b"packed content\n".to_vec())],
        )
        .unwrap();

        let packs = find_packs(&git_dir).unwrap();
        assert!(!packs.is_empty(), "should have at least one pack");

        // The id git assigns to this content.
        let blob_oid = ObjectId::from_hex("5e4999f3bfe35be914c4bba7b0a362112cd4474c").unwrap();
        assert_eq!(ids[0], blob_oid);

        let pack = &packs[0];
        let offset = pack.find_offset(&blob_oid).expect("blob should be in pack");
        let obj = pack.read_object(offset).unwrap();
        assert_eq!(obj.kind, ObjectKind::Blob);
        assert_eq!(obj.data, b"packed content\n");
    }

    #[test]
    fn build_pack_and_index_ofs_delta_roundtrip_and_git_verify() {
        let base_src: Vec<u8> = (0..120)
            .map(|i| format!("pub fn kernel_helper_{i}(x: u64) -> u64 {{ x.wrapping_add({i}) }}\n"))
            .collect::<String>()
            .into_bytes();
        let mut edited_src = base_src.clone();
        edited_src.extend_from_slice(b"pub fn kernel_helper_extra() -> u64 { 42 }\n");
        let mut edited_src2 = edited_src.clone();
        edited_src2.splice(0..40, b"// patched header comment line 00000001\n".iter().copied());

        let inputs = vec![
            PackInputObject {
                kind: ObjectKind::Blob,
                data: base_src.clone(),
                path_hint: Some("os/makepad_os/kernel/src/main.rs".into()),
            },
            PackInputObject {
                kind: ObjectKind::Blob,
                data: edited_src.clone(),
                path_hint: Some("os/makepad_os/kernel/src/main_v2.rs".into()),
            },
            PackInputObject {
                kind: ObjectKind::Blob,
                data: edited_src2.clone(),
                path_hint: Some("os/makepad_os/kernel/src/main_v3.rs".into()),
            },
        ];

        let built = build_pack_and_index(&inputs, PackBuildOptions::default()).unwrap();
        assert_eq!(built.object_count, 3);
        assert!(built.ofs_delta_count >= 1, "similar files should produce OFS_DELTA entries");

        // Verify via our own verify_and_index_thin_pack and PackIndex reader.
        let verified = verify_and_index_thin_pack(&built.pack, |_| None).unwrap();
        assert!(!verified.is_thin);
        assert_eq!(verified.pack_sha1, built.pack_sha1);
        assert_eq!(verified.idx, built.idx);

        let dir = crate::test_support::tempdir().unwrap();
        let hex = ObjectId::from_bytes(built.pack_sha1).to_hex();
        let pack_path = dir.path().join(format!("pack-{hex}.pack"));
        let idx_path = dir.path().join(format!("pack-{hex}.idx"));
        fs::write(&pack_path, &built.pack).unwrap();
        fs::write(&idx_path, &built.idx).unwrap();

        let idx = read_pack_index(&idx_path).unwrap();
        for inp in &inputs {
            let oid = crate::oid::hash_object(inp.kind.as_str(), &inp.data);
            let off = idx.find_offset(&oid).expect("oid present in idx");
            let obj = idx.read_object(off).unwrap();
            assert_eq!(obj.kind, inp.kind);
            assert_eq!(obj.data, inp.data);
        }

        // Standard git verification if git CLI is installed.
        if let Ok(status) = std::process::Command::new("git")
            .args(["verify-pack", "-v"])
            .arg(&idx_path)
            .status()
        {
            assert!(status.success(), "git verify-pack must accept built PACK+idx");
        }
    }
}

/// Save a verified, self-contained incoming pack and its standard v2 index.
/// Offsets and object identities come from the importer's delta resolution.
pub(crate) fn write_imported_pack(
    git_dir: &Path, data: &[u8], entries: &[(ObjectId, u64, u64)],
) -> Result<(), GitError> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SERIAL: AtomicU64 = AtomicU64::new(0);
    let checksum = &data[data.len() - 20..];
    let name = ObjectId::from_slice(checksum)?.to_hex();
    let index = build_pack_index_v2(data, entries)?;
    let dir = git_dir.join("objects/pack");
    fs::create_dir_all(&dir)?;
    let serial = SERIAL.fetch_add(1, Ordering::Relaxed);
    // Publish the index last; readers discover packs through their index files.
    for (extension, bytes) in [("pack", data), ("idx", index.as_slice())] {
        let destination = dir.join(format!("pack-{name}.{extension}"));
        let temporary = dir.join(format!("tmp-{}-{serial}.{extension}", std::process::id()));
        let result = (|| -> Result<(), GitError> {
            fs::write(&temporary, bytes)?;
            match fs::rename(&temporary, &destination) {
                Ok(()) => Ok(()),
                Err(_) if destination.is_file() => { fs::remove_file(&temporary)?; Ok(()) }
                Err(e) => Err(e.into()),
            }
        })();
        if result.is_err() { let _ = fs::remove_file(&temporary); }
        result?;
    }
    Ok(())
}

/// Apply a standard Git delta stream to `base`, returning the reconstructed object bytes.
pub fn apply_delta_bytes(base: &[u8], delta: &[u8]) -> Result<Vec<u8>, GitError> {
    apply_delta(base, delta)
}

/// Build a standard Git `.idx` v2 table over `pack_data` from `(oid, start_offset, end_offset)`.
pub fn build_pack_index_v2(
    pack_data: &[u8],
    entries: &[(ObjectId, u64, u64)],
) -> Result<Vec<u8>, GitError> {
    if pack_data.len() < 32 {
        return Err(GitError::CorruptPack("pack too small for index".into()));
    }
    let checksum = &pack_data[pack_data.len() - 20..];
    let mut sorted = entries.to_vec();
    sorted.sort_unstable_by_key(|e| *e.0.as_bytes());
    let mut index = Vec::with_capacity(1072 + sorted.len() * 28);
    index.extend_from_slice(&[0xff, 0x74, 0x4f, 0x63]);
    index.extend_from_slice(&2u32.to_be_bytes());
    let mut fanout = [0u32; 256];
    for entry in &sorted {
        fanout[entry.0.as_bytes()[0] as usize] += 1;
    }
    let mut total = 0u32;
    for count in fanout {
        total += count;
        index.extend_from_slice(&total.to_be_bytes());
    }
    for entry in &sorted {
        index.extend_from_slice(entry.0.as_bytes());
    }
    for (_, start, end) in &sorted {
        let packed = pack_data
            .get(*start as usize..*end as usize)
            .ok_or_else(|| GitError::CorruptPack("invalid indexed object range".into()))?;
        index.extend_from_slice(&makepad_fast_inflate::crc32(packed).to_be_bytes());
    }
    let mut large = Vec::new();
    for (_, offset, _) in &sorted {
        let off = if *offset < 0x8000_0000 {
            *offset as u32
        } else {
            let entry = 0x8000_0000 | large.len() as u32;
            large.push(*offset);
            entry
        };
        index.extend_from_slice(&off.to_be_bytes());
    }
    for offset in large {
        index.extend_from_slice(&offset.to_be_bytes());
    }
    index.extend_from_slice(checksum);
    let mut hash = crate::sha1::Sha1::new();
    hash.update(&index);
    index.extend_from_slice(&hash.finalize());
    Ok(index)
}

/// One Git object to pack into a PACK v2 stream.
#[derive(Clone, Debug)]
pub struct PackInputObject {
    pub kind: ObjectKind,
    pub data: Vec<u8>,
    /// Optional repo-relative path hint used only for Git's classic delta-window sort heuristic.
    pub path_hint: Option<String>,
}

/// Parameters controlling in-memory PACK v2 + `.idx` v2 generation.
#[derive(Clone, Copy, Debug)]
pub struct PackBuildOptions {
    pub window: usize,
    pub max_depth: usize,
    pub zlib_level: u32,
    pub use_ofs_delta: bool,
}

impl Default for PackBuildOptions {
    fn default() -> Self {
        Self {
            window: 32,
            max_depth: 50,
            zlib_level: 6,
            use_ofs_delta: true,
        }
    }
}

/// Complete standard Git PACK v2 stream + standard `.idx` v2 built in memory.
#[derive(Clone, Debug)]
pub struct BuiltPack {
    pub pack: Vec<u8>,
    pub idx: Vec<u8>,
    pub pack_sha1: [u8; 20],
    pub object_count: u32,
    pub ofs_delta_count: u32,
}

/// A verified incoming thin or complete packfile together with its `.idx` v2, ready to be
/// persisted as an overlay extent without exploding into loose objects.
#[derive(Clone, Debug)]
pub struct VerifiedOverlayPack {
    pub pack: Vec<u8>,
    pub idx: Vec<u8>,
    pub pack_sha1: [u8; 20],
    pub object_count: u32,
    pub is_thin: bool,
    pub objects: Vec<(ObjectId, ObjectKind)>,
}

fn kind_to_pack_type(kind: ObjectKind) -> u8 {
    match kind {
        ObjectKind::Commit => 1,
        ObjectKind::Tree => 2,
        ObjectKind::Blob => 3,
        ObjectKind::Tag => 4,
    }
}

fn write_pack_obj_header(out: &mut Vec<u8>, type_num: u8, mut size: usize) {
    let mut byte = (type_num << 4) | (size & 0x0f) as u8;
    size >>= 4;
    while size > 0 {
        out.push(byte | 0x80);
        byte = (size & 0x7f) as u8;
        size >>= 7;
    }
    out.push(byte);
}

fn write_ofs_delta_distance(out: &mut Vec<u8>, mut distance: u64) {
    let mut buf = [0u8; 10];
    let mut n = 0;
    buf[n] = (distance & 0x7f) as u8;
    n += 1;
    distance >>= 7;
    while distance > 0 {
        distance -= 1;
        buf[n] = 0x80 | (distance & 0x7f) as u8;
        n += 1;
        distance >>= 7;
    }
    while n > 0 {
        n -= 1;
        out.push(buf[n]);
    }
}

fn write_delta_varint(out: &mut Vec<u8>, mut val: usize) {
    loop {
        let b = (val & 0x7f) as u8;
        val >>= 7;
        if val == 0 {
            out.push(b);
            break;
        }
        out.push(b | 0x80);
    }
}

fn emit_delta_copy(out: &mut Vec<u8>, mut offset: usize, mut size: usize) {
    while size > 0 {
        let chunk = size.min(0x1_0000);
        let enc_size = if chunk == 0x1_0000 { 0u32 } else { chunk as u32 };
        let enc_off = offset as u32;
        let mut cmd = 0x80u8;
        let start_len = out.len();
        out.push(0);
        for (i, b) in enc_off.to_le_bytes().iter().enumerate() {
            if *b != 0 {
                cmd |= 1 << i;
                out.push(*b);
            }
        }
        for (i, b) in enc_size.to_le_bytes().iter().take(3).enumerate() {
            if *b != 0 {
                cmd |= 0x10 << i;
                out.push(*b);
            }
        }
        out[start_len] = cmd;
        offset += chunk;
        size -= chunk;
    }
}

fn emit_delta_insert(out: &mut Vec<u8>, mut bytes: &[u8]) {
    while !bytes.is_empty() {
        let take = bytes.len().min(127);
        out.push(take as u8);
        out.extend_from_slice(&bytes[..take]);
        bytes = &bytes[take..];
    }
}

fn chunk_hash16(b: &[u8]) -> u64 {
    let lo = u64::from_le_bytes(b[0..8].try_into().unwrap());
    let hi = u64::from_le_bytes(b[8..16].try_into().unwrap());
    lo.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ hi.wrapping_mul(0xBF58_476D_1CE4_E5B9)
}

struct DeltaIndex {
    buckets: Vec<u32>,
    next: Vec<u32>,
    mask: usize,
    step: usize,
}

impl DeltaIndex {
    fn build(base: &[u8]) -> Self {
        let step = if base.len() <= 16 * 1024 { 8 } else { 16 };
        let count = base.len().saturating_sub(15) / step;
        let table_size = (count * 2).next_power_of_two().clamp(64, 1 << 16);
        let mask = table_size - 1;
        let mut buckets = vec![u32::MAX; table_size];
        let mut next = vec![u32::MAX; count];
        for i in 0..count {
            let off = i * step;
            let h = chunk_hash16(&base[off..off + 16]);
            let slot = (h as usize) & mask;
            next[i] = buckets[slot];
            buckets[slot] = i as u32;
        }
        Self { buckets, next, mask, step }
    }
}

fn object_bloom(data: &[u8]) -> u64 {
    let step = if data.len() <= 16 * 1024 { 8 } else { 16 };
    let mut bloom = 0u64;
    let mut off = 0;
    while off + 16 <= data.len() {
        let h = chunk_hash16(&data[off..off + 16]);
        bloom |= 1u64 << ((h >> 58) as u32);
        off += step;
    }
    bloom
}

/// Compute a Git binary delta transforming `base` into `target`, or `None` if no compact delta
/// exists (`delta.len() >= max_delta_len`).
pub fn make_delta_bytes(base: &[u8], target: &[u8]) -> Option<Vec<u8>> {
    let idx = DeltaIndex::build(base);
    make_delta_with_index(base, &idx, target, target.len() * 3 / 4)
}

fn make_delta_with_index(
    base: &[u8],
    index: &DeltaIndex,
    target: &[u8],
    max_delta_len: usize,
) -> Option<Vec<u8>> {
    if base.len() < 16 || target.len() < 16 || max_delta_len < 16 {
        return None;
    }
    let mut out = Vec::with_capacity(max_delta_len.min(target.len() / 2 + 32));
    write_delta_varint(&mut out, base.len());
    write_delta_varint(&mut out, target.len());

    let mut pos = 0usize;
    let mut lit_start = 0usize;
    while pos + 16 <= target.len() {
        let h = chunk_hash16(&target[pos..pos + 16]);
        let mut cur = index.buckets[(h as usize) & index.mask];
        let mut best_off = 0usize;
        let mut best_len = 0usize;
        let mut probes = 0usize;
        while cur != u32::MAX && probes < 8 {
            probes += 1;
            let base_off = (cur as usize) * index.step;
            if base[base_off..base_off + 16] == target[pos..pos + 16] {
                // Extend backward into pending literals if possible, and forward.
                let mut back = 0usize;
                while back < (pos - lit_start)
                    && back < base_off
                    && base[base_off - back - 1] == target[pos - back - 1]
                {
                    back += 1;
                }
                let mut fwd = 16usize;
                let max_fwd = (base.len() - base_off).min(target.len() - pos);
                while fwd + 8 <= max_fwd
                    && base[base_off + fwd..base_off + fwd + 8] == target[pos + fwd..pos + fwd + 8]
                {
                    fwd += 8;
                }
                while fwd < max_fwd && base[base_off + fwd] == target[pos + fwd] {
                    fwd += 1;
                }
                let total = back + fwd;
                if total > best_len {
                    best_len = total;
                    best_off = base_off - back;
                    if total >= 256 {
                        break;
                    }
                }
            }
            cur = index.next[cur as usize];
        }
        if best_len >= 16 {
            // Reconstruct how far backward best_off extended from pos.
            let back = {
                let mut b = 0usize;
                let max_b = (pos - lit_start).min(best_len);
                while b < max_b && base[best_off + b] == target[pos - max_b + b] {
                    b += 1;
                }
                // Exact alignment: find exact split where base[best_off..best_off+best_len] == target[pos-back..]
                let mut exact_back = 0usize;
                for try_b in (0..=max_b).rev() {
                    let start = pos - try_b;
                    if start + best_len <= target.len()
                        && base[best_off..best_off + best_len] == target[start..start + best_len]
                    {
                        exact_back = try_b;
                        break;
                    }
                }
                let _ = b;
                exact_back
            };
            let match_start = pos - back;
            if match_start > lit_start {
                emit_delta_insert(&mut out, &target[lit_start..match_start]);
            }
            emit_delta_copy(&mut out, best_off, best_len);
            pos = match_start + best_len;
            lit_start = pos;
            if out.len() >= max_delta_len {
                return None;
            }
        } else {
            pos += 1;
            if out.len() + (pos - lit_start) >= max_delta_len {
                return None;
            }
        }
    }
    if lit_start < target.len() {
        emit_delta_insert(&mut out, &target[lit_start..]);
    }
    if out.len() >= max_delta_len {
        return None;
    }
    Some(out)
}

/// Build an in-memory standard Git PACK v2 stream and `.idx` v2 table with sliding-window
/// `OFS_DELTA` compression and zlib compression via `makepad-fast-inflate`.
pub fn build_pack_and_index(
    objects: &[PackInputObject],
    opts: PackBuildOptions,
) -> Result<BuiltPack, GitError> {
    use std::cmp::Reverse;
    use std::collections::{HashMap, VecDeque};

    // Deduplicate by exact Git OID while retaining the first path hint seen.
    let mut dedup: HashMap<ObjectId, (ObjectKind, &[u8], &str)> = HashMap::with_capacity(objects.len());
    for obj in objects {
        let oid = crate::oid::hash_object(obj.kind.as_str(), &obj.data);
        let hint = obj.path_hint.as_deref().unwrap_or("");
        dedup.entry(oid).or_insert((obj.kind, obj.data.as_slice(), hint));
    }

    let mut ordered: Vec<(ObjectId, ObjectKind, &[u8], &str)> = dedup
        .into_iter()
        .map(|(oid, (kind, data, hint))| (oid, kind, data, hint))
        .collect();

    // Git's classic heuristic: group by kind, then extension, basename, descending size, OID.
    ordered.sort_unstable_by(|a, b| {
        let kind_rank = |k: ObjectKind| match k {
            ObjectKind::Commit => 0u8,
            ObjectKind::Tag => 1,
            ObjectKind::Tree => 2,
            ObjectKind::Blob => 3,
        };
        fn split_hint(p: &str) -> (&str, &str) {
            let base = p.rsplit('/').next().unwrap_or(p);
            let ext = base.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
            (ext, base)
        }
        let (ae, ab) = split_hint(a.3);
        let (be, bb) = split_hint(b.3);
        (kind_rank(a.1), ae, ab, Reverse(a.2.len()), *a.0.as_bytes()).cmp(&(
            kind_rank(b.1),
            be,
            bb,
            Reverse(b.2.len()),
            *b.0.as_bytes(),
        ))
    });

    let mut pack = Vec::with_capacity(ordered.iter().map(|o| o.2.len() / 3 + 32).sum::<usize>() + 64);
    pack.extend_from_slice(b"PACK");
    pack.extend_from_slice(&2u32.to_be_bytes());
    pack.extend_from_slice(&(ordered.len() as u32).to_be_bytes());

    struct WindowEntry<'a> {
        kind: ObjectKind,
        offset: u64,
        depth: usize,
        data: &'a [u8],
        bloom: u64,
        index: Option<DeltaIndex>,
    }

    let mut window: VecDeque<WindowEntry<'_>> = VecDeque::with_capacity(opts.window + 1);
    let mut idx_entries: Vec<(ObjectId, u64, u64)> = Vec::with_capacity(ordered.len());
    let mut ofs_delta_count = 0u32;

    for (oid, kind, data, _) in ordered {
        let offset = pack.len() as u64;
        let bloom = if opts.use_ofs_delta && data.len() >= 32 && data.len() <= 4 * 1024 * 1024 {
            object_bloom(data)
        } else {
            0
        };

        let mut best: Option<(u64, usize, Vec<u8>)> = None;
        if opts.use_ofs_delta && opts.window > 0 && data.len() >= 32 && data.len() <= 4 * 1024 * 1024 {
            let mut max_len = data.len() * 3 / 4;
            for cand in window.iter_mut().rev() {
                if cand.kind != kind || cand.depth >= opts.max_depth {
                    continue;
                }
                if cand.data.len() < 16 || cand.data.len() > data.len().saturating_mul(4) || data.len() > cand.data.len().saturating_mul(4) {
                    continue;
                }
                let shared = (bloom & cand.bloom).count_ones();
                if bloom != 0 && shared < (bloom.count_ones() / 5).max(1) {
                    continue;
                }
                let index = cand.index.get_or_insert_with(|| DeltaIndex::build(cand.data));
                if let Some(delta) = make_delta_with_index(cand.data, index, data, max_len) {
                    max_len = delta.len();
                    best = Some((cand.offset, cand.depth + 1, delta));
                }
            }
        }

        let depth = if let Some((base_offset, delta_depth, delta)) = best {
            let compressed_delta = makepad_fast_inflate::zlib_compress(&delta, opts.zlib_level);
            let compressed_full = if delta.len() * 2 > data.len() {
                Some(makepad_fast_inflate::zlib_compress(data, opts.zlib_level))
            } else {
                None
            };
            if compressed_full.as_ref().is_some_and(|full| full.len() <= compressed_delta.len() + 8) {
                write_pack_obj_header(&mut pack, kind_to_pack_type(kind), data.len());
                pack.extend_from_slice(compressed_full.as_ref().unwrap());
                0
            } else {
                write_pack_obj_header(&mut pack, 6, delta.len());
                write_ofs_delta_distance(&mut pack, offset - base_offset);
                pack.extend_from_slice(&compressed_delta);
                ofs_delta_count += 1;
                delta_depth
            }
        } else {
            write_pack_obj_header(&mut pack, kind_to_pack_type(kind), data.len());
            pack.extend_from_slice(&makepad_fast_inflate::zlib_compress(data, opts.zlib_level));
            0
        };

        let end = pack.len() as u64;
        idx_entries.push((oid, offset, end));

        if opts.window > 0 && data.len() >= 16 && data.len() <= 4 * 1024 * 1024 {
            if window.len() == opts.window {
                window.pop_front();
            }
            window.push_back(WindowEntry {
                kind,
                offset,
                depth,
                data,
                bloom,
                index: None,
            });
        }
    }

    let mut hasher = crate::sha1::Sha1::new();
    hasher.update(&pack);
    let pack_sha1 = hasher.finalize();
    pack.extend_from_slice(&pack_sha1);

    let idx = build_pack_index_v2(&pack, &idx_entries)?;
    Ok(BuiltPack {
        pack,
        idx,
        pack_sha1,
        object_count: idx_entries.len() as u32,
        ofs_delta_count,
    })
}

/// Verify an incoming thin or self-contained Git PACK v2 stream (SHA-1 trailer, every object
/// zlib stream, every `OFS_DELTA` and `REF_DELTA` resolved against `base_lookup`, commit/tree
/// syntax, and every resolved OID) and build a standard `.idx` v2 over its entries WITHOUT
/// exploding it into loose files.
pub fn verify_and_index_thin_pack(
    pack_bytes: &[u8],
    mut base_lookup: impl FnMut(&ObjectId) -> Option<(ObjectKind, Vec<u8>)>,
) -> Result<VerifiedOverlayPack, GitError> {
    let mut external = |oid: &ObjectId| {
        base_lookup(oid).map(|(kind, data)| Object { kind, data })
    };
    let resolved = crate::http_sync::parse_and_resolve_pack(pack_bytes, &mut external)?;
    let mut idx_entries = Vec::with_capacity(resolved.offsets.len());
    let mut objects = Vec::with_capacity(resolved.offsets.len());

    for (i, &offset) in resolved.offsets.iter().enumerate() {
        let end = resolved.offsets.get(i + 1).copied().unwrap_or(resolved.checksum_at as u64);
        let obj = &resolved.by_offset[&offset];
        // Structurally verify commits and trees so malformed metadata cannot enter an overlay.
        match obj.kind {
            ObjectKind::Commit => {
                crate::commit::parse_commit(&obj.data)?;
            }
            ObjectKind::Tree => {
                crate::tree::parse_tree(&obj.data)?;
            }
            ObjectKind::Blob | ObjectKind::Tag => {}
        }
        idx_entries.push((obj.oid, offset, end));
        objects.push((obj.oid, obj.kind));
    }

    let pack_sha1: [u8; 20] = pack_bytes[resolved.checksum_at..]
        .try_into()
        .map_err(|_| GitError::CorruptPack("invalid pack trailer".into()))?;
    let idx = build_pack_index_v2(pack_bytes, &idx_entries)?;

    Ok(VerifiedOverlayPack {
        pack: pack_bytes.to_vec(),
        idx,
        pack_sha1,
        object_count: objects.len() as u32,
        is_thin: resolved.used_external,
        objects,
    })
}
