//! The read-only Git tree mounted at `/src` and `/std`.

use super::*;

pub struct MountedPack {
    pub extent_id: u64,
    pub start_lba: u64,
    pub pack_offset: u64,
    pub pack_len: u64,
    pub idx: CompactPackIndex,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitMountEntry {
    pub path: String,
    pub oid: [u8; 20],
    pub mode: u32,
    pub pack_hint: u16,
    pub pack_off: u64,
}

/// Active read-only snapshot of the Git HEAD tree mounted at `/src` (and `/std` alias).
pub struct GitTreeMount {
    pub generation: u64,
    pub head_commit: [u8; 20],
    pub root_tree: [u8; 20],
    pub entries: Vec<GitMountEntry>,
    pub packs: Vec<MountedPack>,
    pub(super) objects: Lock<ObjectLruCache>,
    /// Raw bytes of `packs`, by chunk. A reload builds a new mount, so they never outlive the
    /// packs they were read from.
    pub(super) chunks: Lock<PackChunkCache>,
    pub has_std: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitMountStatus {
    pub generation: u64,
    pub head_commit: [u8; 20],
    pub root_tree: [u8; 20],
    pub file_count: usize,
    pub pack_count: usize,
    pub changed_paths: Vec<String>,
}

#[cfg(test)]
std::thread_local! {
    static EXTENT_READS: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
}

/// The Git extents' device reads while the boot profile runs.
pub(super) static GIT_PACK_READS: IoCount = IoCount::new();

/// Reads an arbitrary byte slice `[byte_off..byte_off+byte_len]` from a store extent at `start_lba`.
fn read_extent_slice(start_lba: u64, byte_off: u64, byte_len: usize) -> Result<Vec<u8>, i32> {
    if byte_len == 0 {
        return Ok(Vec::new());
    }
    #[cfg(test)]
    EXTENT_READS.set(EXTENT_READS.get() + 1);
    let table = pal();
    let blk_sz = STORE_BLOCK_SIZE as u64;
    let first_blk = byte_off / blk_sz;
    let within = (byte_off % blk_sz) as usize;
    let total_bytes = within.checked_add(byte_len).ok_or(EIO)?;
    let num_blks = total_bytes.div_ceil(STORE_BLOCK_SIZE);
    let read_len = num_blks * STORE_BLOCK_SIZE;
    let mut raw = alloc::vec![0u8; read_len];
    unsafe { touch(raw.as_mut_ptr(), read_len) };
    let mut at = 0usize;
    while at < read_len {
        let piece = (read_len - at).min(1 << 20);
        let lba = start_lba + first_blk + (at / STORE_BLOCK_SIZE) as u64;
        if (table.store_read_ext)(lba, unsafe { raw.as_mut_ptr().add(at) }, piece) != 0 {
            return Err(EIO);
        }
        at += piece;
    }
    GIT_PACK_READS.note(read_len);
    raw.truncate(within + byte_len);
    raw.drain(..within);
    Ok(raw)
}

#[derive(Clone, Copy)]
enum PackRead {
    Cluster,
    Tree,
    Exact,
}

const TREE_CHUNK: usize = 64 << 10;
// The high bit is free in every chunk index, even for a u64 extent.
const TREE_KEY: u64 = 1 << 63;

impl GitTreeMount {
    fn find_in_packs(&self, oid: &[u8; 20]) -> Option<(u16, u64)> {
        for (i, pack) in self.packs.iter().enumerate() {
            if let Some(off) = pack.idx.find_offset(oid) {
                return Some((i as u16, off));
            }
        }
        None
    }

    fn read_raw_entry(&self, pack_hint: u16, pack_off: u64, read: PackRead) -> Result<Vec<u8>, i32> {
        let pack = self.packs.get(usize::from(pack_hint)).ok_or(EIO)?;
        let end = pack.idx.entry_end(pack_off, pack.pack_len).ok_or(EIO)?;
        let len = usize::try_from(end.checked_sub(pack_off).ok_or(EIO)?).map_err(|_| EIO)?;
        self.pack_bytes(pack_hint, pack_off, len, read)
    }

    /// The `len` bytes at `pack_off` in pack `pack_hint`, through the chunk cache. A span
    /// larger than a chunk is read straight from the device: it would fill chunks by itself,
    /// and the object inflated from it is what gets kept.
    fn pack_bytes(&self, pack_hint: u16, pack_off: u64, len: usize, read: PackRead) -> Result<Vec<u8>, i32> {
        let pack = self.packs.get(usize::from(pack_hint)).ok_or(EIO)?;
        let at = pack.pack_offset.checked_add(pack_off).ok_or(EIO)?;
        let end = at.checked_add(len as u64).filter(|&end| end <= pack.pack_offset + pack.pack_len).ok_or(EIO)?;
        // A sparse checkout can have just a commit and a few small
        // directory runs in each pack. Keep bulk source reads clustered.
        let chunk_size = if matches!(read, PackRead::Tree) && pack.pack_offset + pack.pack_len > TREE_CHUNK as u64 {
            TREE_CHUNK
        } else { PACK_CHUNK_BYTES };
        if len > chunk_size {
            return read_extent_slice(pack.start_lba, at, len);
        }
        let mut index = at / chunk_size as u64;
        // Font reads and stats are sparse. Reuse an existing chunk but avoid
        // fetching its neighbours just to inspect a header or inflate one file.
        if matches!(read, PackRead::Exact) {
            for (size, tag) in [(PACK_CHUNK_BYTES, 0), (TREE_CHUNK, TREE_KEY)] {
                let hit = self.chunks.lock().get(&(pack_hint, tag | (at / size as u64)));
                let from = (at % size as u64) as usize;
                if let Some(bytes) = hit.as_ref().and_then(|chunk| chunk.get(from..from + len)) {
                    return Ok(bytes.to_vec());
                }
            }
            return read_extent_slice(pack.start_lba, at, len);
        }
        let mut out = Vec::with_capacity(len);
        while out.len() < len {
            let chunk = self.pack_chunk(pack_hint, pack, index, chunk_size)?;
            let base = index * chunk_size as u64;
            let (from, to) = ((at + out.len() as u64 - base) as usize, (end - base).min(chunk.len() as u64) as usize);
            if from >= to { return Err(EIO); }
            out.extend_from_slice(&chunk[from..to]);
            index += 1;
        }
        Ok(out)
    }

    /// Chunk `index` of pack `pack_hint`'s extent, up to the end of the pack: one device read
    /// on a miss. The lock is not held across the read; two readers racing for a chunk both
    /// read it, and the second copy replaces the first.
    fn pack_chunk(&self, pack_hint: u16, pack: &MountedPack, index: u64, size: usize) -> Result<Arc<[u8]>, i32> {
        let key = (pack_hint, if size == PACK_CHUNK_BYTES { index } else { index | TREE_KEY });
        if let Some(hit) = self.chunks.lock().get(&key) { return Ok(hit); }
        let start = index * size as u64;
        let end = start.saturating_add(size as u64).min(pack.pack_offset + pack.pack_len);
        let len = usize::try_from(end.checked_sub(start).ok_or(EIO)?).map_err(|_| EIO)?;
        let bytes = read_extent_slice(pack.start_lba, start, len)?;
        Ok(cache_pack_chunk(&self.chunks, key, &bytes))
    }

    /// Reads and iteratively resolves an object at `(pack_hint, pack_off)` across `self.packs`
    /// (`OFS_DELTA` and cross-pack `REF_DELTA`), verifying `expected_kind` and `expected_oid`.
    /// Every entry of the chain is read once: the walk down keeps the deflated deltas.
    fn read_object_at(&self, pack_hint: u16, pack_off: u64, expected_oid: Option<[u8; 20]>, expected_kind: Option<u8>,
        read: PackRead) -> Result<(u8, Vec<u8>), i32> {
        const MAX_DELTA_DEPTH: usize = 256;
        struct Delta {
            raw: Vec<u8>,
            /// Where the deflated delta starts in `raw`.
            body: usize,
            size: usize,
            /// The base to cache when the chain unwinds.
            base: Option<[u8; 20]>,
        }
        let mut chain: Vec<Delta> = Vec::new();
        let mut cur = (pack_hint, pack_off);

        let (kind, mut data) = loop {
            if chain.len() >= MAX_DELTA_DEPTH {
                return Err(EIO);
            }
            let raw = self.read_raw_entry(cur.0, cur.1, read)?;
            let (kind, size, mut pos) = parse_pack_hdr_no_std(&raw)?;
            match kind {
                1..=4 => {
                    let inflated = zlib_inflate_git(&raw[pos..], size)?;
                    if inflated.len() != size {
                        return Err(EIO);
                    }
                    break (kind, inflated);
                }
                6 => {
                    let dist = parse_ofs_dist_no_std(&raw, &mut pos)?;
                    let base_off = cur.1.checked_sub(dist).ok_or(EIO)?;
                    chain.push(Delta { raw, body: pos, size, base: None });
                    cur = (cur.0, base_off);
                }
                7 => {
                    if pos + 20 > raw.len() {
                        return Err(EIO);
                    }
                    let base_oid: [u8; 20] = raw[pos..pos + 20].try_into().unwrap();
                    pos += 20;
                    let hit = self.objects.lock().get(&base_oid);
                    if let Some(hit) = hit {
                        // Cached already: nothing to insert when the chain unwinds.
                        chain.push(Delta { raw, body: pos, size, base: None });
                        break (hit.kind, hit.data.to_vec());
                    }
                    chain.push(Delta { raw, body: pos, size, base: Some(base_oid) });
                    cur = self.find_in_packs(&base_oid).ok_or(EIO)?;
                }
                _ => return Err(EIO),
            }
        };

        while let Some(Delta { raw, body, size, base }) = chain.pop() {
            if let Some(base_oid) = base {
                cache_git_object(&self.objects, base_oid, kind, false, &data);
            }
            let delta = zlib_inflate_git(&raw[body..], size)?;
            if delta.len() != size {
                return Err(EIO);
            }
            data = apply_git_delta_no_std(&data, &delta)?;
        }

        if let Some(want_kind) = expected_kind {
            if kind != want_kind {
                return Err(EIO);
            }
        }
        if let Some(want_oid) = expected_oid {
            let kind_str = pack_kind_str(kind)?;
            if sha1_git_object(kind_str, &data) != want_oid {
                return Err(EIO);
            }
        }
        Ok((kind, data))
    }

    pub fn find_entry(&self, rel: &str) -> Option<usize> {
        self.entries.binary_search_by(|e| e.path.as_bytes().cmp(rel.as_bytes())).ok()
    }

    pub fn lower_bound(&self, prefix: &str) -> usize {
        self.entries.partition_point(|e| e.path.as_bytes() < prefix.as_bytes())
    }

    pub(super) fn lookup(self: Arc<Self>, rel: &str) -> Option<Found> {
        if rel.is_empty() {
            return Some(Found::Dir);
        }
        let idx = self.find_entry(rel)?;
        Some(if self.entries[idx].mode == 0o040000 { Found::Dir } else { Found::GitBlob(self, idx) })
    }

    pub(super) fn list_entries(&self, rel: &str, add: &mut impl FnMut(&[u8], bool)) {
        let mut prefix = String::from(rel);
        if !prefix.is_empty() {
            prefix.push('/');
        }
        for entry in &self.entries[self.lower_bound(&prefix)..] {
            let Some(rest) = entry.path.strip_prefix(prefix.as_str()) else { break };
            add(rest.as_bytes(), entry.mode == 0o040000);
        }
    }

    /// Reads, inflates, SHA-1-verifies, and LRU-caches the blob at `entry_idx`.
    /// Returns `Err(EIO)` if the underlying pack bytes were tampered or corrupt.
    pub fn read_blob(&self, entry_idx: usize) -> Result<Arc<[u8]>, i32> {
        let entry = self.entries.get(entry_idx).ok_or(ENOENT)?;
        if entry.mode == 0o040000 {
            return Err(EISDIR);
        }
        let kind = blob_kind(&entry.path);
        let io = &GIT_BLOB_IO[kind];
        let cached = self.objects.lock().get(&entry.oid);
        if let Some(cached) = cached.filter(|o| o.kind == 3) {
            if cached.verified {
                io.hits.note(cached.data.len());
                return Ok(cached.data);
            }
            // A delta base read as a file: check it now. One that fails is read again.
            if sha1_git_object("blob", &cached.data) == entry.oid {
                io.hits.note(cached.data.len());
                let data = cached.data.clone();
                self.objects.lock().insert(entry.oid, CachedObject { verified: true, ..cached });
                return Ok(data);
            }
        }
        let clock = pal().monotonic_ns;
        let started = clock();
        let mode = if kind == FONT_BLOBS { PackRead::Exact } else { PackRead::Cluster };
        let read = self.read_object_at(entry.pack_hint, entry.pack_off, None, Some(3), mode);
        let inflated = clock();
        let bytes = match read {
            Ok((_, bytes)) if sha1_git_object("blob", &bytes) == entry.oid => bytes,
            failed => {
                // Bytes that once read wrong are not kept: the next try reads the device again.
                self.chunks.lock().clear();
                return Err(failed.err().unwrap_or(EIO));
            }
        };
        if io.inflated.note(bytes.len()) {
            let (inflate_ns, verify_ns) = (inflated.saturating_sub(started), clock().saturating_sub(inflated));
            io.inflate_ns.fetch_add(inflate_ns, Ordering::Relaxed);
            io.verify_ns.fetch_add(verify_ns, Ordering::Relaxed);
            if kind != SOURCE_BLOBS {
                let _ = writeln!(crate::Console, "[boot-prof] git-inflate {} {}B inflate={}us verify={}us{}",
                    entry.path, bytes.len(), inflate_ns / 1000, verify_ns / 1000, GitBlobTotals);
            }
        }
        Ok(cache_git_object(&self.objects, entry.oid, 3, true, &bytes))
    }

    /// Returns the uncompressed byte length of the blob at `entry_idx`.
    pub fn blob_size(&self, entry_idx: usize) -> Result<u64, i32> {
        let entry = self.entries.get(entry_idx).ok_or(ENOENT)?;
        if let Some(cached) = self.objects.lock().get(&entry.oid).filter(|o| o.kind == 3 && o.verified) {
            return Ok(cached.data.len() as u64);
        }
        let pack = self.packs.get(usize::from(entry.pack_hint)).ok_or(EIO)?;
        let end = pack.idx.entry_end(entry.pack_off, pack.pack_len).ok_or(EIO)?;
        let span = usize::try_from(end.checked_sub(entry.pack_off).ok_or(EIO)?).map_err(|_| EIO)?;
        // Boot probes the two manifests before opening any source. A stat
        // needs only a header, even if the manifests live in different packs.
        let mode = if blob_kind(&entry.path) == FONT_BLOBS || entry.path.ends_with("/Cargo.toml") {
            PackRead::Exact
        } else { PackRead::Cluster };
        let head = self.pack_bytes(entry.pack_hint, entry.pack_off, span.min(32), mode)?;
        let (kind, size, _) = parse_pack_hdr_no_std(&head)?;
        if kind == 3 {
            return Ok(size as u64);
        }
        // Delta object: read delta header's second varint (result size) without touching base chain.
        let raw = self.read_raw_entry(entry.pack_hint, entry.pack_off, mode)?;
        let (dkind, dsize, mut pos) = parse_pack_hdr_no_std(&raw)?;
        if dkind == 6 {
            let _ = parse_ofs_dist_no_std(&raw, &mut pos)?;
        } else if dkind == 7 {
            pos += 20;
        } else {
            return Err(EIO);
        }
        let delta = zlib_inflate_git(&raw[pos..], dsize)?;
        let mut dp = 0usize;
        let _ = read_delta_varint_git(&delta, &mut dp)?;
        let res_len = read_delta_varint_git(&delta, &mut dp)?;
        Ok(res_len as u64)
    }
}

/// What the Git mounts served while the boot profile runs, by kind of file: opens served
/// from the cache of checked blobs, fresh reads (pack read and inflation, then the SHA-1
/// check, timed apart) and read-only mappings copied straight from an inflated blob.
pub(super) struct BlobIo {
    pub(super) hits: IoCount,
    pub(super) inflated: IoCount,
    pub(super) inflate_ns: AtomicU64,
    pub(super) verify_ns: AtomicU64,
    pub(super) mapped: IoCount,
    pub(super) map_ns: AtomicU64,
}

const BLOB_KINDS: [&str; 4] = ["font", "image", "source", "other"];
const FONT_BLOBS: usize = 0;
/// Source files are many and small: counted, but not named one by one.
const SOURCE_BLOBS: usize = 2;
pub(super) static GIT_BLOB_IO: [BlobIo; BLOB_KINDS.len()] = [const {
    BlobIo {
        hits: IoCount::new(),
        inflated: IoCount::new(),
        inflate_ns: AtomicU64::new(0),
        verify_ns: AtomicU64::new(0),
        mapped: IoCount::new(),
        map_ns: AtomicU64::new(0),
    }
}; BLOB_KINDS.len()];

fn blob_kind(path: &str) -> usize {
    match path.rsplit_once('.').map(|(_, ext)| ext) {
        Some("ttf" | "otf" | "ttc" | "woff" | "woff2") => FONT_BLOBS,
        Some("png" | "jpg" | "jpeg" | "gif" | "webp" | "svg" | "bmp" | "ico" | "ktx2" | "hdr") => 1,
        Some("rs") => SOURCE_BLOBS,
        _ => 3,
    }
}

/// Counts a mapping `mmap` copied straight from the inflated blob `file` holds; while the
/// boot profile runs, names the file too, so each large resource the boot maps is accounted.
pub(crate) fn note_git_blob_map(file: &OpenFile, bytes: usize, ns: u64) {
    let path = String::from_utf8_lossy(&file.path);
    let io = &GIT_BLOB_IO[blob_kind(&path)];
    if io.mapped.note(bytes) {
        io.map_ns.fetch_add(ns, Ordering::Relaxed);
        let _ = writeln!(crate::Console, "[boot-prof] git-map {path} {bytes}B copy={}us{}", ns / 1000, GitBlobTotals);
    }
}

/// The running totals each boot profile Git line ends with, per kind of file:
/// `hits:calls/bytes`, `inflated:calls/bytes/inflate_us/verify_us` and `mapped:calls/bytes/copy_us`,
/// then the device reads of the packs: `pack=reads:calls/bytes`.
pub(super) struct GitBlobTotals;

impl core::fmt::Display for GitBlobTotals {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let count = |n: &AtomicU64| n.load(Ordering::Relaxed);
        for (name, io) in BLOB_KINDS.iter().zip(&GIT_BLOB_IO) {
            write!(
                f,
                " {name}=hits:{}/{}B,inflated:{}/{}B/{}us/{}us,mapped:{}/{}B/{}us",
                count(&io.hits.calls), count(&io.hits.bytes),
                count(&io.inflated.calls), count(&io.inflated.bytes), count(&io.inflate_ns) / 1000, count(&io.verify_ns) / 1000,
                count(&io.mapped.calls), count(&io.mapped.bytes), count(&io.map_ns) / 1000,
            )?;
        }
        write!(f, " pack=reads:{}/{}B", count(&GIT_PACK_READS.calls), count(&GIT_PACK_READS.bytes))
    }
}

pub(super) static GIT_MOUNT: FutexRwLock<Option<Arc<GitTreeMount>>> = FutexRwLock::new(None);
pub(super) static GIT_COMMERCIAL_MOUNT: FutexRwLock<Option<Arc<GitTreeMount>>> = FutexRwLock::new(None);
pub(super) static GIT_APPS_MOUNT: FutexRwLock<Option<Arc<GitTreeMount>>> = FutexRwLock::new(None);
pub(super) const NESTED_GIT: [(&str, u64, &FutexRwLock<Option<Arc<GitTreeMount>>>); 2] = [
    ("commercial", STORE_EXTENT_ID_GIT_PACK_COMMERCIAL, &GIT_COMMERCIAL_MOUNT),
    ("apps", STORE_EXTENT_ID_GIT_PACK_APPS, &GIT_APPS_MOUNT),
];
pub(super) static GIT_MOUNT_TRIED: AtomicBool = AtomicBool::new(false);
pub(super) static GIT_MOUNT_GEN: AtomicU64 = AtomicU64::new(0);

fn load_mounted_pack(extent_id: u64) -> Result<(MountedPack, GitPackExtentHeader), i32> {
    let table = pal();
    let (mut lba, mut blocks, mut byte_len) = (0u64, 0u64, 0u64);
    let rc = (table.store_find_extent)(extent_id, &mut lba, &mut blocks, &mut byte_len);
    if rc != 0 {
        return Err(if -rc == ENOENT { ENOENT } else { EIO });
    }
    let ext_bytes = blocks.checked_mul(STORE_BLOCK_SIZE as u64).ok_or(EIO)?;
    if byte_len < GIT_PACK_HEADER_LEN as u64 || byte_len > ext_bytes {
        return Err(EIO);
    }
    let head = read_extent_slice(lba, 0, GIT_PACK_HEADER_LEN)?;
    let hdr = GitPackExtentHeader::decode(&head, byte_len).map_err(|_| EIO)?;
    let idx_bytes = read_extent_slice(lba, hdr.idx_offset, usize::try_from(hdr.idx_len).map_err(|_| EIO)?)?;
    let idx = CompactPackIndex::parse(&idx_bytes)?;
    Ok((
        MountedPack {
            extent_id,
            start_lba: lba,
            pack_offset: hdr.pack_offset,
            pack_len: hdr.pack_len,
            idx,
        },
        hdr,
    ))
}

fn resolve_head_oid_from_store(fallback_head: [u8; 20]) -> [u8; 20] {
    let Some(head_bytes) = stored_value(GIT_HEAD_KEY) else {
        return fallback_head;
    };
    if let Some(oid) = parse_oid_hex(&head_bytes) {
        return oid;
    }
    if let Ok(text) = core::str::from_utf8(&head_bytes) {
        if let Some(sym) = text.trim().strip_prefix("ref:") {
            let mut key = Vec::with_capacity(5 + sym.trim().len());
            key.extend_from_slice(b"/git/");
            key.extend_from_slice(sym.trim().as_bytes());
            if let Some(ref_val) = stored_value(&key) {
                if let Some(oid) = parse_oid_hex(&ref_val) {
                    return oid;
                }
            }
        }
    }
    fallback_head
}

fn parse_commit_tree_no_std(commit_bytes: &[u8]) -> Result<[u8; 20], i32> {
    let text = core::str::from_utf8(commit_bytes).map_err(|_| EIO)?;
    for line in text.lines() {
        if line.is_empty() {
            break;
        }
        if let Some(hex) = line.strip_prefix("tree ") {
            return parse_oid_hex(hex.as_bytes()).ok_or(EIO);
        }
    }
    Err(EIO)
}

fn walk_sparse_tree(
    mount: &GitTreeMount,
    tree_oid: [u8; 20],
    (pack_hint, pack_off): (u16, u64),
    prefix: &str,
    entries: &mut Vec<GitMountEntry>,
) -> Result<bool, i32> {
    let (_, raw) = mount.read_object_at(pack_hint, pack_off, Some(tree_oid), Some(2), PackRead::Tree)?;
    let mut pos = 0usize;
    let mut materialized_any = false;

    while pos < raw.len() {
        let sp = raw[pos..].iter().position(|&b| b == b' ').ok_or(EIO)? + pos;
        let mode_str = core::str::from_utf8(&raw[pos..sp]).map_err(|_| EIO)?;
        let mode = u32::from_str_radix(mode_str, 8).map_err(|_| EIO)?;
        let nul = raw[sp + 1..].iter().position(|&b| b == 0).ok_or(EIO)? + sp + 1;
        let name = core::str::from_utf8(&raw[sp + 1..nul]).map_err(|_| EIO)?;
        if name.is_empty() || name == "." || name == ".." || name.contains('/') || name.contains('\0') {
            return Err(EIO);
        }
        let sha_start = nul + 1;
        let sha_end = sha_start + 20;
        if sha_end > raw.len() {
            return Err(EIO);
        }
        let oid: [u8; 20] = raw[sha_start..sha_end].try_into().unwrap();
        pos = sha_end;

        // A sparse tree can name many objects absent from the mounted
        // packs. Allocate paths only for entries we can materialize.
        if mode != 0o040000 && mode & 0o170000 != 0o100000 { continue; }
        let Some((pack_hint, pack_off)) = mount.find_in_packs(&oid) else { continue };
        let mut full = String::with_capacity(prefix.len() + name.len() + 1);
        if !prefix.is_empty() {
            full.push_str(prefix);
            full.push('/');
        }
        full.push_str(name);

        if mode == 0o040000 && !walk_sparse_tree(mount, oid, (pack_hint, pack_off), &full, entries)? { continue; }
        entries.push(GitMountEntry { path: full, oid, mode, pack_hint, pack_off });
        materialized_any = true;
    }
    Ok(materialized_any)
}

fn diff_mount_entries(old: &[GitMountEntry], new: &[GitMountEntry]) -> Vec<String> {
    let mut changed = Vec::new();
    let (mut i, mut j) = (0usize, 0usize);
    while i < old.len() && j < new.len() {
        match old[i].path.as_bytes().cmp(new[j].path.as_bytes()) {
            core::cmp::Ordering::Less => {
                if old[i].mode != 0o040000 {
                    changed.push(old[i].path.clone());
                }
                i += 1;
            }
            core::cmp::Ordering::Greater => {
                if new[j].mode != 0o040000 {
                    changed.push(new[j].path.clone());
                }
                j += 1;
            }
            core::cmp::Ordering::Equal => {
                if old[i].mode != 0o040000 && new[j].mode != 0o040000 && old[i].oid != new[j].oid {
                    changed.push(new[j].path.clone());
                }
                i += 1;
                j += 1;
            }
        }
    }
    while i < old.len() {
        if old[i].mode != 0o040000 {
            changed.push(old[i].path.clone());
        }
        i += 1;
    }
    while j < new.len() {
        if new[j].mode != 0o040000 {
            changed.push(new[j].path.clone());
        }
        j += 1;
    }
    changed
}

fn build_git_mount(
    packs: Vec<MountedPack>,
    base_hdr: &GitPackExtentHeader,
    head_commit: [u8; 20],
) -> Result<GitTreeMount, i32> {
    let mut mount = GitTreeMount {
        generation: 0,
        head_commit,
        root_tree: [0u8; 20],
        entries: Vec::new(),
        packs,
        objects: Lock::new(ObjectLruCache::new(git_object_cap())),
        chunks: Lock::new(PackChunkCache::new(pack_chunk_cap())),
        has_std: false,
    };

    let (commit_hint, commit_off) = mount.find_in_packs(&head_commit).ok_or(ENOENT)?;
    let (_, commit_bytes) = mount.read_object_at(commit_hint, commit_off, Some(head_commit), Some(1), PackRead::Tree)?;
    let root_tree = parse_commit_tree_no_std(&commit_bytes)?;
    if head_commit == base_hdr.head_commit_oid && root_tree != base_hdr.root_tree_oid {
        return Err(EIO);
    }
    mount.root_tree = root_tree;

    let mut entries = Vec::new();
    if let Some(location) = mount.find_in_packs(&root_tree) {
        walk_sparse_tree(&mount, root_tree, location, "", &mut entries)?;
    }
    entries.sort_unstable_by(|a, b| a.path.as_bytes().cmp(b.path.as_bytes()));
    mount.has_std = entries
        .iter()
        .any(|e| e.path == STD_IN_GIT_PREFIX || e.path.starts_with("libs/relax/compiler/std/"));
    mount.entries = entries;
    Ok(mount)
}

fn load_nested_mount(id: u64) -> Result<Option<GitTreeMount>, i32> {
    let (pack, hdr) = match load_mounted_pack(id) {
        Err(ENOENT) => return Ok(None),
        result => result?,
    };
    build_git_mount(alloc::vec![pack], &hdr, hdr.head_commit_oid).map(Some)
}

/// Reloads the base repo at its active `/git/HEAD` and optional nested repositories at their
/// packed HEADs. The status describes changes to the base repo for Git sync.
/// Already-open file descriptors keep their own blob snapshots.
pub fn reload_git_mount() -> Result<GitMountStatus, i32> {
    let (base, nested) = load_git_mount()?;
    Ok(publish_git_mount(&mut GIT_MOUNT.write(), base, nested, true))
}

type NestedMounts = [Option<GitTreeMount>; NESTED_GIT.len()];

fn load_git_mount() -> Result<(GitTreeMount, NestedMounts), i32> {
    let (base_pack, base_hdr) = load_mounted_pack(STORE_EXTENT_ID_GIT_PACK)?;
    let mut packs: Vec<MountedPack> = Vec::new();

    // Load overlay packs listed in `/git/packs/manifest.bin` (newest first so newly fetched
    // objects are found on the first probe).
    if let Some(manifest_bytes) = stored_value(GIT_MANIFEST_KEY) {
        if !manifest_bytes.is_empty() {
            let count = decode_overlay_manifest_count(&manifest_bytes).map_err(|_| EIO)?;
            for i in (0..count).rev() {
                let rec = decode_overlay_manifest_entry(&manifest_bytes, i).map_err(|_| EIO)?;
                let (ov_pack, _) = load_mounted_pack(rec.extent_id)?;
                if ov_pack.idx.pack_sha1 != rec.pack_sha1 {
                    return Err(EIO);
                }
                packs.push(ov_pack);
            }
        }
    }
    packs.push(base_pack);

    let head_commit = resolve_head_oid_from_store(base_hdr.head_commit_oid);
    let mount = build_git_mount(packs, &base_hdr, head_commit)?;
    let nested = NESTED_GIT.map(|(name, id, _)| load_nested_mount(id).unwrap_or_else(|err| {
        let _ = writeln!(crate::Console, "makepad-jit: could not mount apps/{name} (errno {err})");
        None
    }));
    Ok((mount, nested))
}

fn publish_git_mount(slot: &mut Option<Arc<GitTreeMount>>, mut mount: GitTreeMount,
    nested: NestedMounts, report_changes: bool) -> GitMountStatus {
    let head_commit = mount.head_commit;
    let root_tree = mount.root_tree;
    let file_count = mount.entries.iter().filter(|e| e.mode != 0o040000).count();
    let pack_count = mount.packs.len();
    let generation = GIT_MOUNT_GEN.fetch_add(1, Ordering::AcqRel) + 1;
    mount.generation = generation;
    let changed_paths = match slot.as_ref() {
        // Lazy first access discards the status, including all path strings.
        _ if !report_changes => Vec::new(),
        Some(prev) => diff_mount_entries(&prev.entries, &mount.entries),
        None => mount.entries.iter().filter(|e| e.mode != 0o040000).map(|e| e.path.clone()).collect(),
    };
    *slot = Some(Arc::new(mount));
    for ((_, _, slot), tree) in NESTED_GIT.into_iter().zip(nested) {
        *slot.write() = tree.map(|mut m| {
            m.generation = generation;
            Arc::new(m)
        });
    }
    source_changed();
    GIT_MOUNT_TRIED.store(true, Ordering::Release);

    GitMountStatus {
        generation,
        head_commit,
        root_tree,
        file_count,
        pack_count,
        changed_paths,
    }
}

/// C-ABI trigger callable from `relax_host` after `git fetch` commits a new ref.
#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn makepad_os_reload_git_mount() -> c_int {
    match reload_git_mount() {
        Ok(st) => {
            let _ = (st.generation, st.head_commit, st.root_tree, st.file_count, st.pack_count, st.changed_paths.len());
            0
        }
        Err(e) => fail(e),
    }
}

/// Writes the active `GitTreeMount` HEAD commit OID (20 bytes) into `out_20`; returns 0 or `-1` (`ENOENT`).
#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn makepad_os_git_head_oid(out_20: *mut u8) -> c_int {
    if out_20.is_null() {
        return fail(EINVAL);
    }
    let Some(oid) = git_head_oid() else {
        return fail(ENOENT);
    };
    core::ptr::copy_nonoverlapping(oid.as_ptr(), out_20, 20);
    0
}

/// Active `GitTreeMount` HEAD commit OID (SHA-1), if `MKPGIT01` is mounted.
pub fn git_head_oid() -> Option<[u8; 20]> {
    git_mount(&GIT_MOUNT).map(|m| {
        let _ = m.packs.first().map(|p| p.extent_id);
        m.head_commit
    })
}

/// Active `GitTreeMount` root tree OID (SHA-1), if `MKPGIT01` is mounted.
pub fn git_tree_oid() -> Option<[u8; 20]> {
    git_mount(&GIT_MOUNT).map(|m| m.root_tree)
}

/// Packed commercial HEAD commit OID (SHA-1), if `MKPGIT02` is mounted.
pub fn git_commercial_head_oid() -> Option<[u8; 20]> {
    git_mount(&GIT_COMMERCIAL_MOUNT).map(|m| m.head_commit)
}

/// Packed commercial root tree OID (SHA-1), if `MKPGIT02` is mounted.
pub fn git_commercial_tree_oid() -> Option<[u8; 20]> {
    git_mount(&GIT_COMMERCIAL_MOUNT).map(|m| m.root_tree)
}

/// Writes the active `GitTreeMount` root tree OID (20 bytes) into `out_20`; returns 0 or `-1` (`ENOENT`).
#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn makepad_os_git_tree_oid(out_20: *mut u8) -> c_int {
    if out_20.is_null() {
        return fail(EINVAL);
    }
    let Some(oid) = git_tree_oid() else {
        return fail(ENOENT);
    };
    core::ptr::copy_nonoverlapping(oid.as_ptr(), out_20, 20);
    0
}

pub fn ensure_git_mount() {
    let _ = git_mount(&GIT_MOUNT);
}

pub fn git_mount_has_std() -> bool {
    git_mount(&GIT_MOUNT).is_some_and(|m| m.has_std)
}

pub(super) fn git_mount(slot: &FutexRwLock<Option<Arc<GitTreeMount>>>) -> Option<Arc<GitTreeMount>> {
    if !GIT_MOUNT_TRIED.load(Ordering::Acquire) {
        // All trees share one first load. This lock also orders publication
        // against a reload. Loading uses only raw store keys and extents.
        let mut base = GIT_MOUNT.write();
        if !GIT_MOUNT_TRIED.load(Ordering::Acquire) {
            match load_git_mount() {
                Ok((mount, nested)) => { publish_git_mount(&mut base, mount, nested, false); }
                Err(_) => GIT_MOUNT_TRIED.store(true, Ordering::Release),
            }
        }
    }
    slot.read().clone()
}

pub(super) fn nested_git_path(rel: &str) -> Option<(Arc<GitTreeMount>, &str)> {
    let path = rel.strip_prefix("apps/")?;
    let (repo, inner) = path.split_once('/').unwrap_or((path, ""));
    let (_, _, slot) = NESTED_GIT.iter().find(|(name, _, _)| *name == repo)?;
    Some((git_mount(slot)?, inner))
}

pub(super) fn lookup_src_git(rel: &[u8]) -> Option<Found> {
    let rel = core::str::from_utf8(rel).ok()?;
    if rel == "apps" && NESTED_GIT.iter().any(|(_, _, slot)| git_mount(slot).is_some()) {
        return Some(Found::Dir);
    }
    if let Some((mount, inner)) = nested_git_path(rel) {
        if let Some(found) = mount.lookup(inner) { return Some(found); }
    }
    git_mount(&GIT_MOUNT)?.lookup(rel)
}

pub(super) fn std_git_path(rel: &[u8]) -> Option<String> {
    let rel_str = core::str::from_utf8(rel).ok()?;
    if rel_str.is_empty() {
        return Some(String::from(STD_IN_GIT_PREFIX));
    }
    let mut s = String::with_capacity(STD_IN_GIT_PREFIX.len() + 1 + rel_str.len());
    s.push_str(STD_IN_GIT_PREFIX);
    s.push('/');
    s.push_str(rel_str);
    Some(s)
}

#[cfg(all(test, feature = "self-tests"))]
mod tests {
    use super::*;
    use makepad_git::test_support::{build_pack_bytes, PackEntry};
    use makepad_git::{make_delta_bytes, oid::hash_object, verify_and_index_thin_pack, ObjectKind};

    /// Four versions of a 6 KB blob, each a small edit of the one before.
    fn versions() -> Vec<Vec<u8>> {
        let mut seed = 1u32;
        let base: Vec<u8> = (0..6000).map(|_| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (seed >> 16) as u8
        }).collect();
        let mut versions = alloc::vec![base];
        for i in 0..3usize {
            let mut next = versions[i].clone();
            next[1000 * (i + 1)] ^= 0xff;
            next.extend_from_slice(&[i as u8; 40]);
            versions.push(next);
        }
        versions
    }

    /// The versions as a full object, two ref deltas and an ofs delta, after `blobs` full blobs.
    fn chain_pack(versions: &[Vec<u8>], blobs: &[Vec<u8>]) -> Vec<u8> {
        let oids: Vec<_> = versions.iter().map(|v| hash_object("blob", v)).collect();
        let delta = |i: usize| make_delta_bytes(&versions[i - 1], &versions[i]).unwrap();
        let (kind, result) = (ObjectKind::Blob, |i: usize| versions[i].clone());
        let first = blobs.len();
        let mut entries: Vec<PackEntry> = blobs.iter().map(|b| PackEntry::Full(kind, b.clone())).collect();
        entries.extend([
            PackEntry::Full(kind, result(0)),
            PackEntry::RefDelta { kind, base: oids[0], delta: delta(1), result: result(1) },
            PackEntry::RefDelta { kind, base: oids[1], delta: delta(2), result: result(2) },
            PackEntry::OfsDelta { kind, base_index: first + 2, delta: delta(3), result: result(3) },
        ]);
        build_pack_bytes(&entries).0
    }

    /// `pack` alone in a fresh extent, mounted with a chunk cache of `chunk_cap` bytes and one
    /// file per blob in `files`.
    fn mount_pack(pack: &[u8], files: &[&[u8]], chunk_cap: usize) -> GitTreeMount {
        let verified = verify_and_index_thin_pack(pack, |_| None).unwrap();
        let mut image = pack.to_vec();
        image.resize(pack.len().next_multiple_of(STORE_BLOCK_SIZE), 0);
        let start_lba = test_env::with_store(|store| {
            let _ = store.free_extent(77);
            let e = store.alloc_extent(77, image.len() as u64, false, makepad_os_core::store::EXTENT_KIND_GIT_PACK).unwrap();
            store.write_extent(&e, 0, &image).unwrap();
            e.start_block
        });
        let idx = CompactPackIndex::parse(&verified.idx).unwrap();
        let entries = files.iter().enumerate().map(|(i, data)| {
            let oid = *hash_object("blob", data).as_bytes();
            GitMountEntry { path: alloc::format!("f{i:02}"), oid, mode: 0o100644, pack_hint: 0, pack_off: idx.find_offset(&oid).unwrap() }
        }).collect();
        GitTreeMount {
            generation: 0, head_commit: [0; 20], root_tree: [0; 20], entries, has_std: false,
            packs: alloc::vec![MountedPack { extent_id: 77, start_lba, pack_offset: 0, pack_len: pack.len() as u64, idx }],
            objects: Lock::new(ObjectLruCache::new(git_object_cap())),
            chunks: Lock::new(PackChunkCache::new(chunk_cap)),
        }
    }

    #[test]
    fn concurrent_first_lookups_share_a_failed_mount() {
        let _guard = test_env::TEST_SERIAL.lock().unwrap();
        test_env::install_fresh_store(64);
        test_env::with_store(|store| {
            let e = store.alloc_extent(STORE_EXTENT_ID_GIT_PACK, STORE_BLOCK_SIZE as u64, false,
                makepad_os_core::store::EXTENT_KIND_GIT_PACK).unwrap();
            store.write_extent(&e, 0, &[0; STORE_BLOCK_SIZE]).unwrap();
        });
        let start = std::sync::Barrier::new(4);
        std::thread::scope(|scope| {
            let readers: Vec<_> = [&GIT_MOUNT, &GIT_COMMERCIAL_MOUNT, &GIT_MOUNT, &GIT_APPS_MOUNT]
                .into_iter().map(|slot| scope.spawn(|| {
                    start.wait();
                    assert!(git_mount(slot).is_none());
                    EXTENT_READS.get()
                })).collect();
            assert_eq!(readers.into_iter().map(|r| r.join().unwrap()).sum::<usize>(), 1);
        });
        assert_eq!(GIT_MOUNT_GEN.load(Ordering::Acquire), 0);
    }

    #[test]
    fn delta_chain_reads_each_pack_entry_once() {
        let _guard = test_env::TEST_SERIAL.lock().unwrap();
        test_env::install_fresh_store(64);
        let versions = versions();
        let pack = chain_pack(&versions, &[]);
        let tip = *hash_object("blob", &versions[3]).as_bytes();
        // Without chunks every entry is a device read; with them the pack is one.
        for (chunk_cap, reads) in [(0, [4, 2]), (pack_chunk_cap(), [1, 0])] {
            let mount = mount_pack(&pack, &[], chunk_cap);
            let (hint, off) = mount.find_in_packs(&tip).unwrap();
            for (reads, why) in reads.into_iter().zip(["each of the four entries once", "the walk stops at the first cached base"]) {
                EXTENT_READS.set(0);
                assert_eq!(mount.read_object_at(hint, off, Some(tip), Some(3), PackRead::Cluster), Ok((3, versions[3].clone())));
                assert_eq!(EXTENT_READS.get(), reads, "{why}, chunk budget {chunk_cap}");
            }
        }
    }

    #[test]
    fn sparse_stats_and_fonts_keep_only_verified_blobs() {
        let _guard = test_env::TEST_SERIAL.lock().unwrap();
        test_env::install_fresh_store(64);
        let versions = versions();
        let pack = chain_pack(&versions, &[]);
        let mut mount = mount_pack(&pack, &[&versions[0], &versions[3]], pack_chunk_cap());
        mount.entries[0].path = "crate/Cargo.toml".into();
        assert_eq!(mount.blob_size(0), Ok(versions[0].len() as u64));
        assert_eq!(mount.chunks.lock().used_bytes, 0);
        mount.entries[0].path = "a.ttf".into();
        mount.entries[1].path = "b.ttf".into();
        assert_eq!(mount.blob_size(0), Ok(versions[0].len() as u64));
        assert_eq!(mount.blob_size(1), Ok(versions[3].len() as u64));
        assert_eq!(mount.chunks.lock().used_bytes, 0);

        mount.entries[0].oid[0] ^= 1;
        assert_eq!(mount.read_blob(0), Err(EIO));
        assert_eq!(mount.objects.lock().used_bytes, 0);
        mount.entries[0].oid[0] ^= 1;
        assert_eq!(mount.read_blob(0).as_deref(), Ok(versions[0].as_slice()));
        assert_eq!(mount.read_blob(1).as_deref(), Ok(versions[3].as_slice()));
        assert_eq!(mount.chunks.lock().used_bytes, 0);
        EXTENT_READS.set(0);
        assert_eq!(mount.read_blob(1).as_deref(), Ok(versions[3].as_slice()));
        assert_eq!(EXTENT_READS.get(), 0, "the second open reuses the verified font");
    }

    #[test]
    fn sparse_tree_reads_share_headers_and_keep_bulk_offsets_distinct() {
        let _guard = test_env::TEST_SERIAL.lock().unwrap();
        test_env::install_fresh_store(128);
        let versions = versions();
        let blobs: Vec<_> = (1..=15).map(|i| {
            let mut blob = versions[0].clone();
            blob[0] ^= i;
            blob
        }).collect();
        let pack = chain_pack(&versions, &blobs);
        let mount = mount_pack(&pack, &[], pack_chunk_cap());
        let read = |at: usize, mode| {
            assert_eq!(mount.pack_bytes(0, at as u64, 32, mode).unwrap(), pack[at..at + 32]);
        };
        EXTENT_READS.set(0);
        read(0, PackRead::Tree);
        assert_eq!(mount.chunks.lock().used_bytes, TREE_CHUNK);
        read(0, PackRead::Exact);
        assert_eq!(EXTENT_READS.get(), 1);
        read(TREE_CHUNK - 16, PackRead::Tree);
        read(TREE_CHUNK, PackRead::Cluster);
        assert_eq!(EXTENT_READS.get(), 3);
    }

    #[test]
    fn pack_chunks_serve_many_objects_from_one_device_read() {
        let _guard = test_env::TEST_SERIAL.lock().unwrap();
        test_env::install_fresh_store(64);
        let versions = versions();
        let blobs: Vec<Vec<u8>> = (0..12).map(|i| alloc::format!("[package]\nname = \"crate-{i}\"\n").repeat(i + 1).into_bytes()).collect();
        let pack = chain_pack(&versions, &blobs);
        let mut files: Vec<&[u8]> = blobs.iter().map(|b| b.as_slice()).collect();
        files.push(&versions[3]);
        let read_all = |mount: &GitTreeMount| {
            EXTENT_READS.set(0);
            for (i, want) in files.iter().enumerate() {
                assert_eq!(mount.read_blob(i).as_deref(), Ok(*want), "file {i}");
            }
            EXTENT_READS.get()
        };

        // A budget smaller than the pack's one chunk keeps nothing: every entry is a device read.
        let uncached = mount_pack(&pack, &files, pack.len() - 1);
        assert_eq!(read_all(&uncached), 12 + 4, "twelve blobs and the four entries of the chain");
        assert_eq!(uncached.chunks.lock().used_bytes, 0);

        let stats = mount_pack(&pack, &files, pack_chunk_cap());
        EXTENT_READS.set(0);
        for (i, file) in files.iter().enumerate() {
            assert_eq!(stats.blob_size(i), Ok(file.len() as u64));
        }
        assert_eq!(EXTENT_READS.get(), 1, "bulk stats share the same chunk");
        assert_eq!(read_all(&stats), 0, "bulk stats warmed the shared chunk");
        let mount = mount_pack(&pack, &files, pack_chunk_cap());
        assert_eq!(read_all(&mount), 1, "the whole pack is one chunk");
        assert_eq!(mount.chunks.lock().used_bytes, pack.len());
        mount.objects.lock().map.clear();
        mount.objects.lock().used_bytes = 0;
        assert_eq!(read_all(&mount), 0, "inflated again from the chunk alone");

        // Damage to the bytes in RAM is caught by the OID check, and the next read goes back
        // to the device.
        let mut damaged = mount.chunks.lock().get(&(0, 0)).unwrap().to_vec();
        damaged[usize::try_from(mount.entries[0].pack_off).unwrap() + 6] ^= 0x55;
        mount.chunks.lock().insert((0, 0), damaged.into());
        mount.objects.lock().map.clear();
        mount.objects.lock().used_bytes = 0;
        assert_eq!(mount.read_blob(0), Err(EIO));
        assert_eq!(mount.chunks.lock().used_bytes, 0, "a failed read forgets the chunks");
        EXTENT_READS.set(0);
        assert_eq!(mount.read_blob(0).as_deref(), Ok(files[0]));
        assert_eq!(EXTENT_READS.get(), 1);
    }
}
