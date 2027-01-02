//! Disk cache store files (plans/relax-cache.md): ONE file per crate version under
//! `<target>/relax/cache/<crate>-<16 hex>.rcs` (dirs.rs) (the hex: Relax codegen identity (codegen_id.rs), target and the crate's
//! fingerprint), shared by every program that uses that crate.
//!
//! Layout:
//!   header (HEADER bytes): magic "RCS1", format u32, active slot u32, slot capacity u32 (index
//!     entries per slot), then per slot: entry count u64, data end u64, index checksum u64, where
//!     its unproven payloads begin u64 (Slot::tail), the epoch of the process that committed it
//!     u64 and where the payloads written under that epoch begin u64 (Slot::epoch, epoch_from);
//!     the writing Relax build u64 (the codegen identity's low half, codegen_id.rs: build_of);
//!     header checksum u64 last
//!   index slot 0, index slot 1 (capacity x INDEX_ENTRY bytes each): sorted (key u128, offset u64,
//!     stored length u32, kind u32 with optional KIND_LZ4 flag, checksum of the stored bytes u64)
//!   entries (8-byte aligned payloads) up to the active slot's data end
//! Readers take a shared lock, copy the active slot's index and map the file; payloads below a
//! committed data end never change. A writer (exclusive lock) appends payloads past data end,
//! writes the merged index into the inactive slot, then flips the header: a crash leaves the old
//! header and index valid. Crash safety is detection, not ordering (the stores are a rebuildable
//! cache: a lost payload is a cache miss), and no store write waits on the disk: a write barrier
//! (fsync) forces a journal or transaction commit of the whole filesystem, which on a busy disk
//! took seconds and held every other file operation of the process behind it, its exit's
//! included. Instead a commit records the epoch it was made in (`epoch`: the boot and the mount
//! of the store's folder). While the kernel that took a write still runs and the filesystem is
//! still mounted, a read sees exactly what was written, so a payload of the current epoch needs no
//! check; one of an earlier epoch may have been lost with its machine, and is checked against
//! its checksum at its first read (`Store::get_at`: a mismatch is a miss for that entry alone).
//! A check that passed read the bytes from the disk, which proves them there: the background pass
//! (`seal_suspects`) checks a store's earlier-epoch payloads and moves its `tail` past them with
//! a plain header write. The structure is checked at every open: a torn header fails its
//! checksum (the store is invalid), and a commit whose index fails its checksum or whose data end
//! lies past the file's end gives way to the commit before it, in the other slot (appends write
//! past both slots' data ends, so its payloads are intact). When the merged index does not fit a
//! slot, or dead bytes outgrow a quarter of the live ones (or the store is stale), the store is
//! rewritten whole as its next generation. The newest entry of a key wins.
//!
//! On MakepadOS the filesystem atomically commits whole values and pins a reader's
//! snapshot. Replace the current file directly, including numbered stores from earlier boots.
//!
//! On ordinary filesystems a store is never renamed over or deleted while it may
//! be open. A file another process has mapped or open cannot be replaced on Windows, and a
//! running program keeps its stores open. `<name>` is generation 0, `<name>.<g>` generation g;
//! a rewrite writes the next generation to a temp file and renames it to its own new name, and
//! every reader and appender uses the highest generation present (current()). The lower ones are
//! deleted by the next start's prune (cache.rs) unless that process itself reads them; a delete that
//! fails (a file still open elsewhere on Windows) is retried at the start after. Files are
//! opened with std's default sharing (FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE on
//! Windows), so a reader never blocks those deletes.

use crate::cache::{ident, KIND_CODE_KEYS, KIND_IDENT, KIND_IDENT_HEAD, KIND_PC};
use crate::pack::{Bytes, NewEntry};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

// (relax-session store_file: what tools that share the store read of a header)
pub const MAGIC: &[u8; 4] = relax_session::store_file::MAGIC;
pub(crate) const FORMAT: u32 = relax_session::store_file::FORMAT;
const HEADER: usize = relax_session::store_file::HEADER;
const INDEX_ENTRY: usize = 40;
const MIN_CAP: u32 = 256;
/// Where the header's two slots begin, and the bytes of each.
const SLOTS_AT: usize = 16;
const SLOT: usize = 48;
/// Where the header names the Relax build that wrote the store.
const BUILD_AT: usize = relax_session::store_file::BUILD_AT;

/// This Relax build's codegen identity (codegen_id.rs) as store headers carry it. Every store name hashes it
/// (cache.rs front_store_name, code_store_name, front_graph_key; run stores are one process's),
/// so a store is only ever written by one build.
pub fn this_build() -> u64 {
    crate::codegen_id::id() as u64
}

/// One index entry: (key, offset, length, kind, checksum).
#[derive(Clone, Copy)]
#[repr(C, packed(8))]
pub struct Ix {
    pub key: u128,
    pub off: u64,
    pub len: u32,
    pub kind: u32,
    pub sum: u64,
}

// The disk index is exactly these 40 little-endian bytes, at 8-byte alignment.
unsafe impl crate::image::Pod for Ix {}

/// The payload on disk is a size-prefixed LZ4 block. The entry checksum and length
/// describe that frame; callers see the logical kind and uncompressed bytes.
pub const KIND_LZ4: u32 = 1 << 31;

/// On a whole-file store, a set high bit (outside the file offset range)
/// names an immutable run. The parent still owns the key, kind, stored length
/// and checksum. Older readers reject this offset as out of bounds.
const CODE_RUN: u64 = 1 << 63;
pub(crate) const CODE_RUN_TARGET: u64 = 8 << 20;
const CODE_RUN_LIMIT: u64 = CODE_RUN_TARGET - (HEADER + 2 * INDEX_ENTRY * MIN_CAP as usize) as u64;
const CODE_ROW_OVERHEAD: u64 = (5 * INDEX_ENTRY / 2) as u64;
/// Leave space for the run's header, both index slots and row alignment.
pub(crate) const MAX_CODE_PAYLOAD: usize = ((CODE_RUN_LIMIT - CODE_ROW_OVERHEAD) & !7) as usize;

fn code_run_path(dir: &Path, id: u64) -> PathBuf {
    dir.join(format!("code.run-{id:016x}.rcs"))
}

pub(crate) fn is_code_run(name: &str) -> bool {
    name.starts_with("code.run-")
}

impl Ix {
    pub fn logical_kind(&self) -> u32 { self.kind & !KIND_LZ4 }

    fn in_run(&self) -> bool { self.off & CODE_RUN != 0 && crate::cache::code_run_kind(self.logical_kind()) }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Payload<'a> {
    Mapped(&'a [u8]),
    Owned(Vec<u8>),
}

impl<'a> Payload<'a> {
    pub fn into_owned(self) -> Vec<u8> {
        match self { Self::Mapped(bytes) => bytes.to_vec(), Self::Owned(bytes) => bytes }
    }
}

impl AsRef<[u8]> for Payload<'_> {
    fn as_ref(&self) -> &[u8] {
        match self { Self::Mapped(bytes) => bytes, Self::Owned(bytes) => bytes }
    }
}

impl std::ops::Deref for Payload<'_> {
    type Target = [u8];
    fn deref(&self) -> &[u8] { self.as_ref() }
}

fn decompress(stored: &[u8]) -> Option<Vec<u8>> {
    #[cfg(test)]
    tests::DECOMPRESSIONS.with(|n| n.set(n.get() + 1));
    relax_base::lz4::decompress_framed(stored, u32::MAX as usize)
}

fn payload(kind: u32, stored: &[u8]) -> Option<(u32, Payload<'_>)> {
    if kind & KIND_LZ4 == 0 {
        Some((kind, Payload::Mapped(stored)))
    } else {
        Some((kind & !KIND_LZ4, Payload::Owned(decompress(stored)?)))
    }
}

/// Incremental form of the store checksum. Chunk boundaries do not affect the hash.
struct Sum64 {
    h: [u64; 4],
    tail: [u8; 32],
    used: usize,
    len: u64,
}
const P: u64 = 0x9e37_79b9_7f4a_7c15;
const Q: u64 = 0xc2b2_ae3d_27d4_eb4f;
#[inline]
fn sum_word(h: u64, w: u64) -> u64 { (h ^ w).wrapping_mul(Q).rotate_left(29) }

impl Sum64 {
    fn new() -> Self { Self { h: [P, Q, P ^ Q, P.rotate_left(17)], tail: [0; 32], used: 0, len: 0 } }
    fn block(&mut self, b: &[u8]) {
        for k in 0..4 {
            let w = u64::from_le_bytes(b[k * 8..k * 8 + 8].try_into().unwrap());
            self.h[k] = sum_word(self.h[k], w);
        }
    }
    fn update(&mut self, mut b: &[u8]) {
        self.len += b.len() as u64;
        if self.used != 0 {
            let n = (32 - self.used).min(b.len());
            self.tail[self.used..self.used + n].copy_from_slice(&b[..n]);
            self.used += n;
            b = &b[n..];
            if self.used < 32 { return; }
            self.block(&self.tail.clone());
            self.used = 0;
        }
        let mut chunks = b.chunks_exact(32);
        for b in &mut chunks { self.block(b); }
        let b = chunks.remainder();
        self.tail[..b.len()].copy_from_slice(b);
        self.used = b.len();
    }
    fn finish(mut self) -> u64 {
        self.tail[self.used..].fill(0);
        self.block(&self.tail.clone());
        let mut x = self.len.wrapping_mul(P);
        for h in self.h { x = (x ^ h).wrapping_mul(P).rotate_left(31); }
        x ^ (x >> 29)
    }
}

/// A 64-bit word hash (corruption check; the files are private, so not attack-resistant).
pub fn sum64(b: &[u8]) -> u64 {
    let mut sum = Sum64::new();
    sum.update(b);
    sum.finish()
}

/// Each of the four words depends only on the same word of the preceding block.
/// Keep that order within each lane, then use the streaming checksum's normal tail and fold.
fn sum64_parallel(b: &[u8], workers: usize) -> u64 {
    if workers <= 1 { return sum64(b); }
    let mut sum = Sum64::new();
    let (blocks, tail) = b.as_chunks::<32>();
    let lanes = 4usize.div_ceil(workers.min(4));
    std::thread::scope(|scope| {
        for (group, hs) in sum.h.chunks_mut(lanes).enumerate() {
            scope.spawn(move || {
                for (i, h) in hs.iter_mut().enumerate() {
                    let off = (group * lanes + i) * 8;
                    let mut state = *h;
                    for block in blocks {
                        state = sum_word(state, u64::from_le_bytes(block[off..off + 8].try_into().unwrap()));
                    }
                    *h = state;
                }
            });
        }
    });
    sum.len = (b.len() - tail.len()) as u64;
    sum.update(tail);
    sum.finish()
}

/// The kind of an entry that removes its key from the store instead of adding a payload (an
/// entry superseded under a key nothing names any more): nothing is written for it, and the
/// payload it removes is dead space for the next rewrite.
pub const KIND_REMOVED: u32 = u32::MAX;

/// An entry can encode itself directly into a store, borrowing its existing payload arrays.
pub trait Entry {
    fn key(&self) -> u128;
    fn kind(&self) -> u32;
    fn write_payload(&self, out: &mut dyn Write) -> std::io::Result<()>;
    /// Complete a batch from the locked generation, after any ledger refusal.
    fn complete_batch(_entries: &mut Vec<Self>, _old: &[Ix], _removed: &mut std::collections::HashSet<u128>,
        _previous: impl FnMut(u128, u32) -> Option<Vec<u8>>) -> std::io::Result<()> where Self: Sized { Ok(()) }
    /// Contiguous input for compression. Already encoded entries can lend their bytes.
    fn payload_bytes(&self) -> std::io::Result<std::borrow::Cow<'_, [u8]>> {
        let mut bytes = Vec::new();
        self.write_payload(&mut bytes)?;
        Ok(bytes.into())
    }
}
impl Entry for NewEntry {
    fn key(&self) -> u128 { self.key }
    fn kind(&self) -> u32 { self.kind }
    fn write_payload(&self, out: &mut dyn Write) -> std::io::Result<()> { out.write_all(&self.payload) }
    fn complete_batch(entries: &mut Vec<Self>, old: &[Ix], removed: &mut std::collections::HashSet<u128>,
        mut previous: impl FnMut(u128, u32) -> Option<Vec<u8>>) -> std::io::Result<()> {
        ident::intern_batch(entries, old, removed, &mut previous)?;
        crate::cache::code_keys::merge_code_keys(entries, |key| previous(key, KIND_CODE_KEYS));
        Ok(())
    }
    fn payload_bytes(&self) -> std::io::Result<std::borrow::Cow<'_, [u8]>> { Ok(self.payload.as_slice().into()) }
}

struct PayloadWriter<'a> {
    out: &'a mut dyn Write,
    sum: Sum64,
}
impl Write for PayloadWriter<'_> {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        if self.sum.len + b.len() as u64 > u32::MAX as u64 {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "store payload exceeds u32"));
        }
        let n = self.out.write(b)?;
        self.sum.update(&b[..n]);
        Ok(n)
    }
    fn flush(&mut self) -> std::io::Result<()> { self.out.flush() }
}
/// Minimum entry payload size (in bytes) considered for `KIND_LZ4` compression.
/// Under MakepadOS (`feature = "makepados"`), entries >= 256 bytes use LZ4 to stay within
/// the 160-512 MiB SD store budget.
#[cfg(feature = "makepados")]
pub const COMPRESS_MIN_BYTES: usize = 256;
#[cfg(not(feature = "makepados"))]
pub const COMPRESS_MIN_BYTES: usize = 128;

fn smaller_frame(raw: &[u8]) -> Option<Vec<u8>> {
    if raw.len() < COMPRESS_MIN_BYTES { return None; }
    let frame = relax_base::lz4::compress_framed(raw);
    (frame.len() as u64 * 10 < raw.len() as u64 * 9).then_some(frame)
}

/// Checksum a cache entry as it will be stored, including the frame when compression wins.
#[cfg(test)]
pub(crate) fn stored_sum(kind: u32, raw: &[u8]) -> u64 {
    if crate::cache::compressible_kind(kind) {
        if let Some(frame) = smaller_frame(raw) { return sum64(&frame); }
    }
    sum64(raw)
}

/// Group the cold maps together on append. On rewrite they follow the surviving maps.
fn write_entries<T: Entry>(out: &mut dyn Write, off: &mut u64, ix: &mut Vec<Ix>, mut entries: Vec<T>) -> std::io::Result<()> {
    if !commits_whole() {
        for e in entries.extract_if(.., |e| e.kind() == KIND_PC) {
            ix.push(write_entry(out, off, &e)?);
        }
    }
    for e in entries { ix.push(write_entry(out, off, &e)?); }
    Ok(())
}

fn write_entry(out: &mut dyn Write, off: &mut u64, e: &impl Entry) -> std::io::Result<Ix> {
    let at = align8(*off);
    out.write_all(&[0; 7][..(at - *off) as usize])?;
    let mut w = PayloadWriter { out, sum: Sum64::new() };
    let mut kind = e.kind();
    if kind & KIND_LZ4 != 0 {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "reserved store kind bit"));
    }
    if crate::cache::compressible_kind(kind) {
        let raw = e.payload_bytes()?;
        if raw.len() > u32::MAX as usize {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "store payload exceeds u32"));
        }
        if let Some(frame) = smaller_frame(&raw) {
            kind |= KIND_LZ4;
            w.write_all(&frame)?;
        } else {
            w.write_all(&raw)?;
        }
    } else {
        e.write_payload(&mut w)?;
    }
    let len = w.sum.len as u32;
    let sum = w.sum.finish();
    *off = at + len as u64;
    Ok(Ix { key: e.key(), kind, off: at, len, sum })
}

/// One slot's commit, as the header records it.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
struct Slot {
    /// entries in the slot's index
    n: u64,
    /// the data end it commits
    end: u64,
    /// its index's checksum
    sum: u64,
    /// the payloads below this offset are proven on the disk (sealed: `seal_suspects`)
    tail: u64,
    /// the epoch (`epoch`) of the process that made this commit; 0: one with no epoch
    epoch: u64,
    /// the payloads at or past this offset were written under `epoch` (at most `end`; those below
    /// `tail` are proven whatever their epoch)
    epoch_from: u64,
}

impl Slot {
    /// A slot no commit uses (a fresh rewrite's second one): its data end lies in the header.
    const NONE: Slot = Slot { n: 0, end: 0, sum: 0, tail: 0, epoch: 0, epoch_from: 0 };

    /// Where the payloads a process of epoch `now` may serve with no check begin: those written in
    /// its own epoch. Below it (and past `tail`) they are suspect: checked at their first read.
    fn trusted_from(&self, now: u64) -> u64 {
        if now != 0 && self.epoch == now { self.epoch_from } else { self.end }
    }

    /// The epoch fields of a commit made in epoch `now` on top of this one, whose new payloads
    /// begin at this one's data end.
    fn next_epoch(&self, now: u64) -> (u64, u64) {
        (now, if now != 0 && self.epoch == now { self.epoch_from } else { self.end })
    }
}

struct Header {
    active: u32,
    cap: u32,
    slots: [Slot; 2],
}

fn u32_at(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}
fn u64_at(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

impl Header {
    fn parse(b: &[u8]) -> Option<Header> {
        if b.len() < HEADER || &b[0..4] != MAGIC || u32_at(b, 4) != FORMAT {
            return None;
        }
        if sum64(&b[..HEADER - 8]) != u64_at(b, HEADER - 8) {
            return None;
        }
        let active = u32_at(b, 8);
        let cap = u32_at(b, 12);
        if active > 1 || cap == 0 {
            return None;
        }
        let slot = |k: usize| {
            let o = SLOTS_AT + k * SLOT;
            Slot { n: u64_at(b, o), end: u64_at(b, o + 8), sum: u64_at(b, o + 16), tail: u64_at(b, o + 24),
                epoch: u64_at(b, o + 32), epoch_from: u64_at(b, o + 40) }
        };
        Some(Header { active, cap, slots: [slot(0), slot(1)] })
    }

    fn bytes(&self) -> [u8; HEADER] {
        let mut b = [0u8; HEADER];
        b[0..4].copy_from_slice(MAGIC);
        b[4..8].copy_from_slice(&FORMAT.to_le_bytes());
        b[8..12].copy_from_slice(&self.active.to_le_bytes());
        b[12..16].copy_from_slice(&self.cap.to_le_bytes());
        for (k, s) in self.slots.iter().enumerate() {
            let o = SLOTS_AT + k * SLOT;
            for (i, v) in [s.n, s.end, s.sum, s.tail, s.epoch, s.epoch_from].into_iter().enumerate() {
                b[o + i * 8..o + i * 8 + 8].copy_from_slice(&v.to_le_bytes());
            }
        }
        b[BUILD_AT..BUILD_AT + 8].copy_from_slice(&this_build().to_le_bytes());
        let s = sum64(&b[..HEADER - 8]);
        b[HEADER - 8..].copy_from_slice(&s.to_le_bytes());
        b
    }

    fn slot_off(&self, k: u32) -> u64 {
        HEADER as u64 + k as u64 * self.cap as u64 * INDEX_ENTRY as u64
    }

    fn data_start(&self) -> u64 {
        align8(HEADER as u64 + 2 * self.cap as u64 * INDEX_ENTRY as u64)
    }
}

fn align8(x: u64) -> u64 {
    (x + 7) & !7
}

/// The commit a header names (Store::generation): its bytes without the slots' `tail`, so a
/// seal (`seal_suspects`) keeps it (and a collected program certified against it stays valid).
fn generation(hb: &[u8]) -> u64 {
    let mut b = [0u8; HEADER - 8];
    b.copy_from_slice(&hb[..HEADER - 8]);
    for k in 0..2 {
        let o = SLOTS_AT + k * SLOT + 24;
        b[o..o + 8].fill(0);
    }
    sum64(&b)
}

/// A store write's trace (RELAX_VERBOSE): each one over `SLOW_WRITE_MS` says when it began, its
/// time and where that went.
struct WriteTrace<'a> {
    file: &'a Path,
    at: f64,
    t: std::time::Instant,
    how: &'static str,
    marks: Vec<(&'static str, f64)>,
}

const SLOW_WRITE_MS: f64 = 100.0;

impl<'a> WriteTrace<'a> {
    fn new(file: &'a Path) -> Self {
        WriteTrace { file, at: crate::clock::ms_since_start(), t: std::time::Instant::now(), how: "append", marks: Vec::new() }
    }
    fn mark(&mut self, what: &'static str) {
        self.marks.push((what, self.t.elapsed().as_secs_f64() * 1e3));
    }
}

impl Drop for WriteTrace<'_> {
    fn drop(&mut self) {
        let ms = self.t.elapsed().as_secs_f64() * 1e3;
        if ms < SLOW_WRITE_MS || !crate::run::VERBOSE.load(Ordering::Relaxed) { return; }
        let mut last = 0.0;
        let mut parts: Vec<String> = self.marks.iter().map(|&(w, at)| { let d = at - last; last = at; format!("{w} {d:.1}") }).collect();
        parts.push(format!("the rest {:.1}", ms - last));
        eprintln!("relax store: a slow {} at t={:.0} ms: {ms:.1} ms ({}) {}", self.how, self.at, parts.join(", "),
            self.file.file_name().unwrap_or_default().to_string_lossy());
    }
}

/// Whether `e`'s payload lies within the data end `end` and matches its checksum, read through
/// `f`; Err: the read failed (on Windows a read fails while another process holds the file's lock
/// for a commit), told apart from a payload that does not match.
fn payload_matches(f: &mut std::fs::File, e: &Ix, end: u64) -> std::io::Result<bool> {
    #[cfg(test)]
    tests::PAYLOAD_READS.with(|r| r.set(r.get() + 1));
    if e.off.checked_add(e.len as u64).is_none_or(|x| x > end) {
        return Ok(false);
    }
    f.seek(SeekFrom::Start(e.off))?;
    let mut buf = [0u8; 64 * 1024];
    let mut sum = Sum64::new();
    let mut left = e.len as usize;
    while left != 0 {
        let n = left.min(buf.len());
        f.read_exact(&mut buf[..n])?;
        sum.update(&buf[..n]);
        left -= n;
    }
    Ok(sum.finish() == e.sum)
}

/// Slot `k`'s index, when its commit holds structurally in the `len` bytes of `f`: the index
/// matches its checksum and its data end lies in the file. No payload is read: one of an earlier
/// epoch is checked at its first read (`Store::get_at`).
fn slot_index(f: &mut std::fs::File, h: &Header, k: u32, len: u64) -> Option<Vec<Ix>> {
    let s = h.slots[k as usize];
    // (a seal may move `tail` past `epoch_from`: an earlier epoch's commit is proven to its end)
    if s.n > h.cap as u64 || s.end < h.data_start() || s.end > len || s.tail > s.end || s.epoch_from > s.end {
        return None;
    }
    let mut ib = vec![0u8; s.n as usize * INDEX_ENTRY];
    f.seek(SeekFrom::Start(h.slot_off(k))).ok()?;
    f.read_exact(&mut ib).ok()?;
    if sum64(&ib) != s.sum {
        return None;
    }
    Some(decode_index(&ib))
}

/// The commit a reader or an appender takes, with its index: the active one, or else the one
/// before it, in the other slot.
fn usable_slot(f: &mut std::fs::File, h: &Header, len: u64) -> Option<(u32, Vec<Ix>)> {
    let a = h.active;
    slot_index(f, h, a, len).map(|ix| (a, ix)).or_else(|| slot_index(f, h, 1 - a, len).map(|ix| (1 - a, ix)))
}

/// This process's epoch for the stores in the folder `dir`: a hash of the machine's boot and of
/// the mount of the folder's filesystem (0: none on this platform, or the folder cannot be read).
/// A payload committed in the current epoch is served with no check: the kernel that took its
/// write still runs and the filesystem is still mounted, so a read returns what was written.
///
/// Residual risk (accepted, main 2026-11-17): where the mount instance is not observable (macOS,
/// Windows, Linux before 6.8), a volume that goes away uncleanly and comes back within one boot
/// (an external disk pulled and returned) keeps its epoch, so an image written in the last
/// writeback interval before the pull could be served damaged; code is checked at its use
/// regardless (`get_checked_at`), and the background pass removes such a store. The caches live
/// on the internal disk.
fn epoch(dir: &Path) -> u64 {
    #[cfg(test)]
    {
        let e = tests::EPOCH.load(Ordering::SeqCst);
        if e != 0 {
            return e;
        }
    }
    if let Some(e) = fresh_epoch() {
        return e;
    }
    let mut g = EPOCHS.lock().unwrap_or_else(|e| e.into_inner());
    let map = g.get_or_insert_with(Default::default);
    if let Some(&e) = map.get(dir) {
        return e;
    }
    let Some(boot) = boot() else { return 0 };
    EPOCH_READS.fetch_add(1, Ordering::Relaxed);
    // a folder not there yet: no epoch this time (its commits are checked as an earlier epoch's)
    let Some(mount) = mount_identity(dir) else { return 0 };
    let mut b = boot.to_vec();
    b.push(0);
    b.extend_from_slice(&mount);
    let e = sum64(&b) | 1;
    let _k = crate::zone_alloc::kept();
    map.insert(dir.to_path_buf(), e);
    e
}

/// The machine's boot (`boot_identity`), read once a process.
pub(crate) fn boot() -> Option<&'static [u8]> {
    static BOOT: std::sync::OnceLock<Option<Vec<u8>>> = std::sync::OnceLock::new();
    BOOT.get_or_init(|| {
        let _k = crate::zone_alloc::kept();
        EPOCH_READS.fetch_add(1, Ordering::Relaxed);
        boot_identity()
    }).as_deref()
}

/// The epochs this process found, by folder.
static EPOCHS: relax_session::sync::Mutex<Option<std::collections::HashMap<PathBuf, u64>>> = relax_session::sync::Mutex::new(None);

/// The reads of the system an epoch took (the boot once a process, the mount once a folder).
static EPOCH_READS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// RELAX_STORE_FRESH_EPOCH (a trace switch): this process takes an epoch of its own, so every
/// commit made before it is checked as one of an earlier boot's (the first start after a reboot).
/// Nothing is sealed: what such a check reads may come from the page cache, which proves nothing.
fn fresh_epoch() -> Option<u64> {
    static FRESH: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *FRESH.get_or_init(|| std::env::var_os("RELAX_STORE_FRESH_EPOCH").map(|_| crate::pack::nonce() | 1))
}

/// Only the MakepadOS filesystem publishes a whole file in one copy-on-write commit.
pub(crate) fn commits_whole() -> bool {
    // Unit tests run on the host filesystem. The isolated whole-file
    // fixtures switch the process and its workers to the PAL contract.
    #[cfg(test)]
    if tests::COMMITS_WHOLE.load(Ordering::SeqCst) { return true; }
    cfg!(all(feature = "makepados", makepad_os))
}

/// A whole-file commit can replace the pathname between reading the header and
/// mapping it. Use the same descriptor for both halves of a generation.
fn map_store(path: &Path, file: &std::fs::File, len: u64) -> Option<Bytes> {
    if commits_whole() {
        crate::pack::map_range(file, 0, usize::try_from(len).ok()?)?.0
    } else {
        Bytes::map(path)
    }
}

fn checksum_workers(len: usize, requested: usize) -> usize {
    if len < 1 << 20 || commits_whole() { 1 } else { requested }
}

#[cfg(all(feature = "makepados", makepad_os))]
fn boot_identity() -> Option<Vec<u8>> {
    const MAKEPADOS_STORE_EPOCH: &[u8; 32] = b"makepados-cow-atomic-store-epoch";
    Some(MAKEPADOS_STORE_EPOCH.to_vec())
}

/// The machine's boot: an identity that changes at every kernel start.
#[cfg(all(not(all(feature = "makepados", makepad_os)), any(target_os = "linux", target_os = "android")))]
fn boot_identity() -> Option<Vec<u8>> {
    let b = std::fs::read("/proc/sys/kernel/random/boot_id").ok()?;
    (b.len() >= 32).then_some(b)
}

#[cfg(all(not(all(feature = "makepados", makepad_os)), target_vendor = "apple"))]
fn boot_identity() -> Option<Vec<u8>> {
    // not kern.boottime: it moves when the clock is set
    extern "C" {
        fn sysctlbyname(name: *const std::ffi::c_char, old: *mut std::ffi::c_void, oldlen: *mut usize, new: *mut std::ffi::c_void, newlen: usize) -> i32;
    }
    let mut b = [0u8; 64];
    let mut n = b.len();
    // SAFETY: the kernel writes at most `n` bytes into `b`, and nothing is set.
    let r = unsafe { sysctlbyname(c"kern.bootsessionuuid".as_ptr(), b.as_mut_ptr().cast(), &mut n, std::ptr::null_mut(), 0) };
    (r == 0 && n >= 32).then(|| b[..n].to_vec())
}

#[cfg(all(not(all(feature = "makepados", makepad_os)), windows))]
fn boot_identity() -> Option<Vec<u8>> {
    // SystemTimeOfDayInformation (3): BootTime, CurrentTime, TimeZoneBias (i64 each), TimeZoneId,
    // a reserved u32, BootTimeBias, SleepTimeBias (u64 each). BootTime is the kernel's start in
    // 100 ns units (WMI's LastBootUpTime), one value for every process of a boot. Should a clock
    // step move it, the stores only count as an earlier epoch's: checked, never wrongly trusted.
    #[link(name = "ntdll")]
    extern "system" {
        fn NtQuerySystemInformation(class: u32, info: *mut std::ffi::c_void, len: u32, ret: *mut u32) -> i32;
    }
    let mut b = [0u64; 6];
    let mut ret = 0u32;
    // SAFETY: the call writes at most the 48 bytes of `b`.
    let r = unsafe { NtQuerySystemInformation(3, b.as_mut_ptr().cast(), 48, &mut ret) };
    (r >= 0 && b[0] != 0).then(|| b[0].to_le_bytes().to_vec())
}

#[cfg(not(any(all(feature = "makepados", makepad_os), target_os = "linux", target_os = "android", target_vendor = "apple", windows)))]
fn boot_identity() -> Option<Vec<u8>> {
    None
}

/// The mount of the folder `dir`'s filesystem: its device, and on Linux 6.8+ the mount's unique
/// id, so a filesystem mounted again within one boot is another epoch.
#[cfg(unix)]
fn mount_identity(dir: &Path) -> Option<Vec<u8>> {
    use std::os::unix::fs::MetadataExt;
    let dev = std::fs::metadata(dir).ok()?.dev().to_le_bytes();
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    if let Some(id) = mount_id(dir, STATX_MNT_ID_UNIQUE) {
        return Some([&dev[..], &id.to_le_bytes()].concat());
    }
    Some(dev.to_vec())
}

#[cfg(not(unix))]
fn mount_identity(dir: &Path) -> Option<Vec<u8>> {
    std::fs::metadata(dir).ok().map(|_| Vec::new())
}

/// The mount of `dir`'s filesystem, where no other mount of this boot can be taken for it: by its
/// unique id (Linux 6.8+, glibc), or as the volume the machine runs from, which stays mounted until
/// the machine stops. None: the device may be one that went away and came back (`mount_identity`
/// accepts that), as for any other volume of a Mac and any of Windows.
pub(crate) fn mount_instance(dir: &Path) -> Option<Vec<u8>> {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    if let Some(id) = mount_id(dir, STATX_MNT_ID_UNIQUE) {
        return Some([&b"mount"[..], &id.to_le_bytes()].concat());
    }
    on_system_volume(dir).then(|| b"system".to_vec())
}

/// By the id of the mount (Linux 5.8+), which no other has while the booted one is there. The device is
/// not enough: a bind mount of the same one can go and come back.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn on_system_volume(dir: &Path) -> bool {
    static BOOTED: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    let booted = *BOOTED.get_or_init(|| booted_root(&std::fs::read_to_string("/proc/self/mountinfo").ok()?));
    booted.is_some() && mount_id(dir, STATX_MNT_ID) == booted
}

/// By the kernel's own record of the mount, which no chroot changes: the filesystem it booted, or the
/// data volume beside it. Both are in use until the machine stops.
#[cfg(target_vendor = "apple")]
fn on_system_volume(dir: &Path) -> bool {
    crate::dirs::mounted_on(dir).is_some_and(|(at, booted)| booted || at == b"/System/Volumes/Data")
}

#[cfg(not(any(target_vendor = "apple", all(target_os = "linux", target_env = "gnu"))))]
fn on_system_volume(_: &Path) -> bool {
    false
}

/// The id of the mount at `/` if it is the filesystem the machine booted, by the mounts this process
/// sees: the one mount there, on the kernel's own first mount (1). A container's or a chroot's is on
/// another, or no mount.
#[cfg(any(test, all(target_os = "linux", target_env = "gnu")))]
fn booted_root(mountinfo: &str) -> Option<u64> {
    // (mount id, parent id, device, root, mount point, ..)
    let mut roots = mountinfo.lines().map(|l| l.split(' ').collect::<Vec<_>>()).filter(|f| f.get(4) == Some(&"/"));
    let root = roots.next().filter(|f| f[1] == "1" && roots.next().is_none())?;
    root[0].parse().ok()
}

/// The id of a mount among those there now (Linux 5.8+). One made later can have it again.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
const STATX_MNT_ID: u32 = 0x1000;
/// The id no other mount of this boot ever has (Linux 6.8+).
#[cfg(all(target_os = "linux", target_env = "gnu"))]
const STATX_MNT_ID_UNIQUE: u32 = 0x4000;

/// The id, of this kind, of the mount `dir` is on. None: the kernel does not give it.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn mount_id(dir: &Path, kind: u32) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    extern "C" {
        fn statx(dirfd: i32, path: *const std::ffi::c_char, flags: i32, mask: u32, buf: *mut u64) -> i32;
    }
    const AT_FDCWD: i32 = -100;
    let path = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
    // struct statx: 256 bytes; stx_mask is its first u32, stx_mnt_id the u64 at byte 144
    let mut buf = [0u64; 32];
    // SAFETY: the path ends in a zero and `buf` is a whole struct statx.
    let r = unsafe { statx(AT_FDCWD, path.as_ptr(), 0, kind, buf.as_mut_ptr()) };
    (r == 0 && (buf[0] as u32) & kind != 0).then_some(buf[18])
}

/// The first-read checks of an earlier epoch's payloads (Store::get_at) this process made: what a
/// first start after a reboot pays, for its trace line (`note_checks`).
struct Checks {
    n: std::sync::atomic::AtomicU64,
    bytes: std::sync::atomic::AtomicU64,
    ns: std::sync::atomic::AtomicU64,
    max_ns: std::sync::atomic::AtomicU64,
    main_ns: std::sync::atomic::AtomicU64,
    noted_start: std::sync::atomic::AtomicBool,
}

impl Checks {
    const fn new() -> Self {
        use std::sync::atomic::{AtomicBool, AtomicU64};
        Checks { n: AtomicU64::new(0), bytes: AtomicU64::new(0), ns: AtomicU64::new(0), max_ns: AtomicU64::new(0), main_ns: AtomicU64::new(0), noted_start: AtomicBool::new(false) }
    }

    fn note(&self, bytes: u64, ns: u64) {
        self.n.fetch_add(1, Ordering::Relaxed);
        self.bytes.fetch_add(bytes, Ordering::Relaxed);
        self.ns.fetch_add(ns, Ordering::Relaxed);
        self.max_ns.fetch_max(ns, Ordering::Relaxed);
        if crate::jit::current_thread_id() == crate::jit::MAIN_TID.load(Ordering::Relaxed) {
            self.main_ns.fetch_add(ns, Ordering::Relaxed);
        }
    }
}

static CHECKS: Checks = Checks::new();

/// The trace line (RELAX_VERBOSE) of the first-read checks so far: `when` the start ended (once:
/// its first present, or its quiet) or the exit began.
pub(crate) fn note_checks(when: &str) {
    if !crate::run::VERBOSE.load(Ordering::Relaxed) || (when == "by the start's end" && CHECKS.noted_start.swap(true, Ordering::Relaxed)) {
        return;
    }
    let ms = |a: &std::sync::atomic::AtomicU64| a.load(Ordering::Relaxed) as f64 / 1e6;
    eprintln!("relax store: checked at first read {when} (t={:.0} ms): {} payloads of an earlier boot, {:.1} MB, {:.1} ms in all, the longest {:.1} ms, on the main thread {:.1} ms",
        crate::clock::ms_since_start(), CHECKS.n.load(Ordering::Relaxed), CHECKS.bytes.load(Ordering::Relaxed) as f64 / 1e6, ms(&CHECKS.ns), ms(&CHECKS.max_ns), ms(&CHECKS.main_ns));
}

/// Whether this process may seal: its epoch is a real one (a check that passed then read the disk).
fn may_seal(now: u64) -> bool {
    now != 0 && fresh_epoch().is_none()
}

/// Store files this process opened whose commit holds payloads of an earlier epoch past its
/// `tail` (Store::suspect): the background pass seals them (`seal_suspects`).
static SUSPECTS: relax_session::sync::Mutex<Vec<PathBuf>> = relax_session::sync::Mutex::new(Vec::new());

fn note_suspect(file: &Path) {
    let mut g = SUSPECTS.lock().unwrap_or_else(|e| e.into_inner());
    if !g.iter().any(|p| p == file) {
        let _k = crate::zone_alloc::kept();
        g.push(file.to_path_buf());
    }
}

/// Whether opened stores wait for `seal_suspects`.
pub(crate) fn suspects_pending() -> bool {
    !SUSPECTS.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
}

/// What `seal_suspects` did: stores sealed, payload bytes it checked, stores it removed, and the
/// reads of the system this process's epochs took.
pub(crate) struct Sealed {
    pub stores: usize,
    pub bytes: u64,
    pub removed: usize,
    pub epoch_reads: u64,
}

/// The background pass's seal (cache.rs background_seal, after the start): each opened store
/// with payloads of an earlier epoch past its `tail` has those payloads checked against their
/// checksums. A check that passed read them from the disk (a page of an earlier boot's write is
/// not in this boot's page cache), which proves them there: the header then moves `tail` past
/// them with a plain write, under the file lock, and later opens serve them with no check. No
/// barrier: nothing here waits on a journal or transaction commit. It never moves `tail` into the
/// current epoch's payloads (proven by nothing yet); a payload that fails removes the store (the
/// next run makes its entries again) and is never sealed over. `stop`: checked between payloads
/// (the quit).
pub(crate) fn seal_suspects(stop: &dyn Fn() -> bool) -> Sealed {
    let files = std::mem::take(&mut *SUSPECTS.lock().unwrap_or_else(|e| e.into_inner()));
    let mut done = Sealed { stores: 0, bytes: 0, removed: 0, epoch_reads: 0 };
    for file in files {
        if stop() {
            break;
        }
        match seal_by_evidence(&file, stop) {
            Some(Some(bytes)) => {
                done.stores += 1;
                done.bytes += bytes;
            }
            Some(None) => done.removed += 1,
            None => {}
        }
    }
    done.epoch_reads = EPOCH_READS.load(Ordering::Relaxed);
    done
}

/// `seal_suspects` for one store file: Some(Some(bytes checked)): sealed (or nothing to seal);
/// Some(None): a payload failed and the store was removed; None: not now (stopped, a read failed,
/// or the header moved on in a way the checks do not cover).
fn seal_by_evidence(file: &Path, stop: &dyn Fn() -> bool) -> Option<Option<u64>> {
    let now = epoch(file.parent()?);
    if !may_seal(now) {
        return None;
    }
    let mut f = std::fs::OpenOptions::new().read(true).write(true).open(file).ok()?;
    f.lock_shared().ok()?;
    let read = (|| {
        let mut hb = [0u8; HEADER];
        f.read_exact(&mut hb).ok()?;
        let h = Header::parse(&hb)?;
        let len = f.metadata().ok()?.len();
        let ix = slot_index(&mut f, &h, h.active, len)?;
        Some((hb, h.slots[h.active as usize], ix))
    })();
    let _ = f.unlock();
    let (hb, s, ix) = read?;
    let bound = s.trusted_from(now);
    if s.tail >= bound {
        return Some(Some(0));
    }
    // payloads below a committed end never change: read without the lock
    let mut bytes = 0u64;
    for e in ix.iter().filter(|e| e.off >= s.tail && e.off < bound) {
        if stop() {
            return None;
        }
        // The indexes and identity parts are checked on open. A bad part
        // leaves rows using the valid prefix readable.
        if matches!(e.logical_kind(), KIND_CODE_KEYS | KIND_IDENT | KIND_IDENT_HEAD) { continue; }
        bytes += e.len as u64;
        if !payload_matches(&mut f, e, s.end).ok()? {
            if crate::run::VERBOSE.load(Ordering::Relaxed) {
                eprintln!("relax store: a payload an earlier boot committed to {} does not match its checksum: the store is removed (the next run makes it again)", file.display());
            }
            drop(f);
            return delete_checked(file).then_some(None);
        }
    }
    // under the lock: the commit now must still be the one checked, or one built on it in this
    // epoch (an append keeps `tail` and the payloads below `bound`, and adds its own past them)
    f.lock().ok()?;
    let r = (|| {
        let mut cur = [0u8; HEADER];
        f.seek(SeekFrom::Start(0)).ok()?;
        f.read_exact(&mut cur).ok()?;
        let h = Header::parse(&cur)?;
        let a = h.slots[h.active as usize];
        let built_on = a.epoch == now && a.epoch_from >= bound && a.tail >= s.tail && a.end >= bound;
        if cur != hb && !built_on {
            return None;
        }
        if a.tail < bound {
            let o = SLOTS_AT + h.active as usize * SLOT + 24;
            cur[o..o + 8].copy_from_slice(&bound.to_le_bytes());
            let sum = sum64(&cur[..HEADER - 8]);
            cur[HEADER - 8..].copy_from_slice(&sum.to_le_bytes());
            f.seek(SeekFrom::Start(0)).ok()?;
            f.write_all(&cur).ok()?;
        }
        Some(Some(bytes))
    })();
    let _ = f.unlock();
    r
}

/// What a run in this process sets, as a fresh process has it (a run that ends in place).
pub(crate) unsafe fn reset_statics() {
    relax_session::reset_static(&DESKTOP_POOLS, std::sync::Mutex::new(Vec::new()));
    // Only the resident image owns PAL leases. Dropping one calls the kernel.
    #[cfg(all(feature = "makepados", makepad_os))]
    relax_session::reset_static(&OS_POOL, std::sync::OnceLock::new());
    relax_session::reset_static(&SUSPECTS, relax_session::sync::Mutex::new(Vec::new()));
    relax_session::reset_static(&EPOCHS, relax_session::sync::Mutex::new(None));
    relax_session::reset_static(&CHECKS, Checks::new());
    relax_session::reset_static(&ACTIVE_RUNS, relax_session::sync::Mutex::new(None));
}

fn encode_index(ix: &[Ix]) -> Vec<u8> {
    let mut b = Vec::with_capacity(ix.len() * INDEX_ENTRY);
    for e in ix {
        b.extend_from_slice(&e.key.to_le_bytes());
        b.extend_from_slice(&e.off.to_le_bytes());
        b.extend_from_slice(&e.len.to_le_bytes());
        b.extend_from_slice(&e.kind.to_le_bytes());
        b.extend_from_slice(&e.sum.to_le_bytes());
    }
    b
}

fn decode_index(b: &[u8]) -> Vec<Ix> {
    b.chunks_exact(INDEX_ENTRY)
        .map(|c| Ix {
            key: u128::from_le_bytes(c[0..16].try_into().unwrap()),
            off: u64_at(c, 16),
            len: u32_at(c, 24),
            kind: u32_at(c, 28),
            sum: u64_at(c, 32),
        })
        .collect()
}

/// Store files this process opened or wrote (generation 0 paths). Prune never evicts them, nor
/// any of their generations (cache.rs prune_root): evicting a store the run just restored from
/// made every dependent re-parse on the next run.
static LIVE: relax_session::sync::Mutex<Option<std::collections::HashSet<PathBuf>>> = relax_session::sync::Mutex::new(None);

/// Records the store `base` as used by this run, in this process and in its pass's record
/// (note_in_pass: no running pass's store is evicted). The first time, an opened store's file also
/// gets its modification time stamped: when a run last used it, the order prune evicts in. Only
/// a store of this build is stamped (`stamp`: the callers pass whether it is): another build's
/// store a cross-build lookup reads (a crate's front images, cache.rs candidate_of) ages as that
/// build's use leaves it, so the stores of a build no run uses any more go (cache.rs prune,
/// OTHER_UNUSED_FOR) however often later builds read them.
fn mark_live(base: &Path, opened: Option<&Path>, stamp: Option<&Path>) {
    let _k = crate::zone_alloc::kept();
    if let Some(file) = opened {
        *OPEN_FILES.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(Default::default).entry(file.to_path_buf()).or_insert(0) += 1;
    }
    let new = LIVE.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(Default::default).insert(base.to_path_buf());
    if new {
        if let (Some(dir), Some(name)) = (base.parent(), base.file_name()) {
            note_in_pass(dir, Some(&name.to_string_lossy()));
        }
        if let Some(file) = stamp.filter(|_| !commits_whole()) {
            let _ = std::fs::File::options().write(true).open(file).and_then(|f| f.set_modified(std::time::SystemTime::now()));
        }
    }
}

/// Stamps the store at `path` (its generation 0 path, as `live` lists it) used by this run, as
/// opening it would (mark_live), without reading it: a run that relies on what an earlier run
/// read from it keeps it in use (check_reuse.rs Early).
pub fn stamp_used(path: &Path) {
    let base = base_path(path);
    let Some(file) = current_existing(&base) else { return };
    if let Some(dir) = base.parent() { hold_build(dir); }
    let stamp = (build_of(&file) == Some(this_build())).then_some(file.as_path());
    mark_live(&base, None, stamp);
}

/// Keeps the replay's stores in use by this process and its pass without opening each file.
pub fn note_used_batch<P: AsRef<Path>>(paths: &[P]) {
    use std::collections::HashMap;
    if paths.is_empty() { return; }
    let _k = crate::zone_alloc::kept();
    let bases: Vec<_> = paths.iter().map(|p| base_path(p.as_ref())).collect();
    let mut dir_ok = HashMap::new();
    for dir in bases.iter().filter_map(|p| p.parent()) {
        dir_ok.entry(dir).or_insert_with(|| {
            let exists = dir.is_dir();
            if exists { hold_build(dir); }
            exists
        });
    }
    let mut by_dir: HashMap<&Path, Vec<String>> = HashMap::new();
    {
        let mut live = LIVE.lock().unwrap_or_else(|e| e.into_inner());
        let set = live.get_or_insert_with(Default::default);
        for base in &bases {
            let (Some(dir), Some(name)) = (base.parent(), base.file_name()) else { continue };
            if dir_ok[dir] && set.insert(base.clone()) {
                by_dir.entry(dir).or_default().push(name.to_string_lossy().into_owned());
            }
        }
    }
    for (dir, names) in &by_dir {
        let refs: Vec<_> = names.iter().map(String::as_str).collect();
        note_in_pass_batch(dir, &refs);
    }
}

/// Registers every replay and refreshes the stores' eviction timestamps once per interval.
pub fn stamp_used_throttled<P: AsRef<Path>>(paths: &[P], marker: &Path, interval: std::time::Duration) -> bool {
    note_used_batch(paths);
    let now = std::time::SystemTime::now();
    let fresh = std::fs::metadata(marker).ok().and_then(|m| m.modified().ok())
        .and_then(|t| now.duration_since(t).ok()).is_some_and(|age| age < interval);
    if fresh { return false; }
    let me = this_build();
    let bases: std::collections::HashSet<_> = paths.iter().map(|p| base_path(p.as_ref())).collect();
    for base in bases {
        let Some(file) = current_existing(&base) else { continue };
        if build_of(&file) == Some(me) {
            let _ = std::fs::File::options().write(true).open(&file).and_then(|f| f.set_modified(now));
        }
    }
    touch_stamp_marker(marker);
    true
}

/// Records when the early record's stores last had their timestamps refreshed.
pub fn touch_stamp_marker(marker: &Path) {
    let _ = std::fs::OpenOptions::new().create(true).write(true).truncate(false).open(marker)
        .and_then(|f| f.set_modified(std::time::SystemTime::now()));
}

/// Active `RunStore` writers currently alive in this process (protected from self-reclamation).
static ACTIVE_RUNS: relax_session::sync::Mutex<Option<std::collections::HashSet<PathBuf>>> = relax_session::sync::Mutex::new(None);

/// The generation files this process has open, each with how many of its `Store`s map it (a
/// stale generation it still reads is not deleted). A store's drop takes its count off, so a
/// generation a rewrite replaced goes once its last reader is dropped (cache.rs
/// retire_replaced_unused); a run store's own file stays counted for the process.
static OPEN_FILES: relax_session::sync::Mutex<Option<std::collections::HashMap<PathBuf, usize>>> = relax_session::sync::Mutex::new(None);

/// The generation files this process has open.
pub fn open_files() -> std::collections::HashSet<PathBuf> {
    OPEN_FILES.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(|m| m.keys().cloned().collect()).unwrap_or_default()
}

/// The store files this process opened or wrote (generation 0 paths).
pub fn live() -> std::collections::HashSet<PathBuf> {
    LIVE.lock().unwrap_or_else(|e| e.into_inner()).clone().unwrap_or_default()
}

/// `name` split into its generation 0 name and its generation: `x.rcs.3` -> (`x.rcs`, 3); a
/// name without a generation suffix is generation 0.
pub fn split_gen(name: &str) -> (&str, u32) {
    if let Some((base, g)) = name.rsplit_once('.') {
        if base.ends_with(".rcs") && !g.is_empty() && g.len() <= 9 && g.bytes().all(|b| b.is_ascii_digit()) && !g.starts_with('0') {
            return (base, g.parse().unwrap_or(0));
        }
    }
    (name, 0)
}

/// Generation `g` of the store whose generation 0 is `base`.
pub fn gen_path(base: &Path, g: u32) -> PathBuf {
    if g == 0 {
        return base.to_path_buf();
    }
    let mut n = base.as_os_str().to_os_string();
    n.push(format!(".{g}"));
    PathBuf::from(n)
}

/// The generation 0 path of a store path (any generation).
pub fn base_path(p: &Path) -> PathBuf {
    match p.file_name().and_then(|n| n.to_str()) {
        Some(n) => p.with_file_name(split_gen(n).0),
        None => p.to_path_buf(),
    }
}

/// Highest generation per store, and whether each listed folder has taken its build lock.
static GENS: relax_session::sync::Mutex<Option<(std::collections::HashMap<PathBuf, u32>, std::collections::HashMap<PathBuf, bool>)>> = relax_session::sync::Mutex::new(None);

/// Lists `dir` into GENS (each store's highest generation present), in place of what was known of
/// it: a generation deleted since (a cleared cache, a folder removed and made again) is gone from
/// GENS too, so the store's next write is its lowest free generation, not one above the deleted.
fn list_gens(dir: &Path, gens: &mut std::collections::HashMap<PathBuf, u32>) -> bool {
    gens.retain(|k, _| k.parent() != Some(dir));
    let Ok(rd) = std::fs::read_dir(dir) else { return false };
    for e in rd.flatten() {
        let n = e.file_name();
        let Some(n) = n.to_str() else { continue };
        let (b, g) = split_gen(n);
        let k = gens.entry(dir.join(b)).or_insert(0);
        *k = (*k).max(g);
    }
    true
}

/// The store's current file: its highest generation present (generation 0 when none exists).
pub fn current(path: &Path) -> PathBuf {
    current_gen(path).1
}

fn current_gen(path: &Path) -> (u32, PathBuf) {
    resolve_gen(path, true)
}

/// Probes the current generation without creating the parent directory or taking a build lock.
pub fn current_existing(path: &Path) -> Option<PathBuf> {
    let base = base_path(path);
    if !base.parent().unwrap_or(Path::new(".")).is_dir() { return None; }
    let (_, file) = resolve_gen(&base, false);
    file.is_file().then_some(file)
}

fn resolve_gen(path: &Path, hold: bool) -> (u32, PathBuf) {
    let _k = crate::zone_alloc::kept();
    let base = base_path(path);
    let dir = base.parent().unwrap_or(Path::new(".")).to_path_buf();
    let mut guard = GENS.lock().unwrap_or_else(|e| e.into_inner());
    let (gens, listed) = guard.get_or_insert_with(Default::default);
    match listed.get_mut(&dir) {
        Some(held) => {
            if hold && !*held {
                hold_build(&dir);
                *held = true;
            }
        }
        None => {
            if hold { hold_build(&dir); }
            if !list_gens(&dir, gens) { return (0, base); }
            listed.insert(dir.clone(), hold);
        }
    }
    let mut g = gens.get(&base).copied().unwrap_or(0);
    // another process may have written newer generations, or deleted the one listed
    if !gen_path(&base, g).exists() {
        if !list_gens(&dir, gens) {
            listed.remove(&dir);
            return (0, base);
        }
        g = gens.get(&base).copied().unwrap_or(0);
    }
    while gen_path(&base, g + 1).exists() {
        g += 1;
    }
    let file = gen_path(&base, g);
    if file.exists() { gens.insert(base, g); } else { gens.remove(&base); }
    (g, file)
}

/// The generation a rewrite of the store writes: the current one when it does not exist yet,
/// else the first free one above it.
fn next_gen(base: &Path) -> (u32, PathBuf) {
    let (mut g, p) = current_gen(base);
    if !p.exists() {
        return (g, p);
    }
    loop {
        g += 1;
        let p = gen_path(base, g);
        if !p.exists() {
            return (g, p);
        }
    }
}

fn written_gen(base: &Path, g: u32) {
    let _k = crate::zone_alloc::kept();
    let mut guard = GENS.lock().unwrap_or_else(|e| e.into_inner());
    let (gens, _) = guard.get_or_insert_with(Default::default);
    let k = gens.entry(base.to_path_buf()).or_insert(0);
    *k = (*k).max(g);
}

/// The stores under `dir` whose generation 0 name starts with `prefix` and ends in `.rcs` (one
/// generation 0 path per store, sorted).
pub fn stores_with_prefix(dir: &Path, prefix: &str) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(dir).into_iter().flatten().flatten()
        .filter_map(|e| e.file_name().to_str().map(|n| split_gen(n).0.to_string()))
        .filter(|b| b.starts_with(prefix) && b.ends_with(".rcs"))
        .map(|b| dir.join(b)).collect();
    v.sort();
    v.dedup();
    v
}

/// Remember a mapping's generation without keeping a descriptor for every store.
#[cfg(unix)]
struct ReadSource {
    path: PathBuf,
    identity: (u64, u64),
}
#[cfg(unix)]
impl ReadSource {
    fn new(path: &Path, file: &std::fs::File) -> Option<Self> {
        use std::os::unix::fs::MetadataExt;
        let meta = file.metadata().ok()?;
        Some(Self { path: path.to_owned(), identity: (meta.dev(), meta.ino()) })
    }
    fn open(&self) -> Option<std::fs::File> {
        use std::os::unix::fs::MetadataExt;
        let file = std::fs::File::open(&self.path).ok()?;
        let meta = file.metadata().ok()?;
        // Appends retain the inode and never overwrite committed payloads. A mapping
        // pins that inode even if unlinked, so a replacement cannot reuse its identity.
        ((meta.dev(), meta.ino()) == self.identity).then_some(file)
    }
}

/// A store file opened for reading: its index (copied) and its mapped bytes.
pub struct Store {
    /// the store's generation 0 path (its identity; the file read is its current generation)
    pub path: PathBuf,
    /// the generation file mapped
    file: PathBuf,
    /// the Relax build that last committed it (its header: BUILD_AT)
    build: u64,
    pub index: crate::arena::Arena<Ix>,
    pub(crate) generation: u64,
    data: Bytes,
    /// Only direct children are allowed. Each reader owns its pinned generation.
    runs: std::collections::BTreeMap<u64, std::sync::Arc<Store>>,
    #[cfg(unix)]
    source: Option<ReadSource>,
    data_end: u64,
    /// the payloads at offsets in this range were committed in an earlier epoch and are not
    /// proven on the disk (Slot::tail, trusted_from): each is checked at its first read (`get_at`)
    suspect: (u64, u64),
    /// those checks, per index entry (1: sound, 2: not), made only with a suspect range
    checked: std::sync::OnceLock<Box<[std::sync::atomic::AtomicU8]>>,
    identities: std::sync::OnceLock<ident::IdentTable>,
    /// whether this store is counted in OPEN_FILES (mark_used; its drop takes the count off)
    counted: std::sync::atomic::AtomicBool,
    /// Only the active slot's index belongs to the generation in the header.
    active_slot: bool,
}

impl Drop for Store {
    fn drop(&mut self) {
        if !*self.counted.get_mut() { return; }
        let mut open = OPEN_FILES.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(m) = open.as_mut() {
            if let Some(n) = m.get_mut(&self.file) {
                *n -= 1;
                if *n == 0 { m.remove(&self.file); }
            }
        }
    }
}

impl Store {
    /// Opens `path` (None: missing, unreadable or not a valid store), as used by this run.
    pub fn open(path: &Path) -> Option<Store> {
        Self::open_reusing(path, None)
    }

    pub(crate) fn ident_table(&self) -> &ident::IdentTable {
        self.identities.get_or_init(|| {
            let _k = crate::zone_alloc::kept();
            ident::IdentTable::open(self)
        })
    }

    /// Only IdentTable retains these row numbers, after checking the entire
    /// immutable part against its index checksum and validating the offsets.
    pub(crate) fn ident_part(&self, i: usize) -> Option<&[u8]> {
        let e = self.index.get(i)?;
        if e.kind != KIND_IDENT { return None; }
        Some(self.get_unchecked_at(i, e.key)?.1)
    }

    pub(crate) fn run_files(&self) -> impl ExactSizeIterator<Item = &Path> {
        self.runs.values().map(|r| r.file.as_path())
    }

    /// Keep a borrowed part of a mapped row alive without retaining the other
    /// runs in this generation. The parent owns inline rows directly.
    pub(crate) fn mapping_owner(self: &std::sync::Arc<Self>, bytes: &[u8]) -> std::sync::Arc<Self> {
        let contains = |s: &Self| {
            let offset = (bytes.as_ptr() as usize).wrapping_sub(s.data.as_ptr() as usize);
            offset <= s.data.len() && bytes.len() <= s.data.len() - offset
        };
        if let Some(run) = self.runs.values().find(|r| contains(r)) {
            return run.clone();
        }
        assert!(contains(self), "row outside its store mapping");
        self.clone()
    }

    /// Reuse a still-current immutable run without taking a second device pin.
    pub(crate) fn open_reusing(path: &Path, previous: Option<&Store>) -> Option<Store> {
        let st = Self::open_file(path, true, previous)?;
        st.mark_used();
        Some(st)
    }

    fn still_mapped(&self) -> bool {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            self.source.as_ref().is_some_and(|s| std::fs::metadata(&s.path)
                .is_ok_and(|m| (m.dev(), m.ino()) == s.identity))
        }
        #[cfg(not(unix))]
        { false }
    }

    /// Records this store as used by this run (mark_live): the cap and the replaced-variant
    /// retirement keep it, other runs see it stamped -- a store of this build; another build's
    /// keeps its own build's stamp.
    pub fn mark_used(&self) {
        let stamp = (self.build == this_build()).then_some(self.file.as_path());
        let first = !self.counted.swap(true, std::sync::atomic::Ordering::Relaxed);
        mark_live(&self.path, first.then_some(self.file.as_path()), stamp);
        if first { for run in self.runs.values() { run.mark_used(); } }
    }

    /// When the current generation's file was last written or stamped used (mark_live)
    pub fn modified(&self) -> Option<std::time::SystemTime> {
        std::fs::metadata(&self.file).and_then(|m| m.modified()).ok()
    }

    /// Opens `path` without marking it used: a scan that may reject it (cache.rs candidate).
    pub fn open_unmarked(path: &Path) -> Option<Store> {
        Self::open_file(path, true, None)
    }

    fn open_file(path: &Path, parent: bool, previous: Option<&Store>) -> Option<Store> {
        let base = base_path(path);
        let file = current(&base);
        let mut f = std::fs::File::open(&file).ok()?;
        f.lock_shared().ok()?;
        let r = (|| {
            let mut hb = [0u8; HEADER];
            f.read_exact(&mut hb).ok()?;
            let h = Header::parse(&hb)?;
            let len = f.metadata().ok()?.len();
            let (k, mut ix) = usable_slot(&mut f, &h, len)?;
            let s = h.slots[k as usize];
            let data = map_store(&file, &f, len)?;
            if (data.len() as u64) < s.end {
                return None;
            }
            let dir = base.parent()?;
            let build = u64_at(&hb, BUILD_AT);
            let mut runs = std::collections::BTreeMap::new();
            if !parent {
                // A retained PC map must never pin an unrelated code payload.
                let pc = ix.first().is_some_and(|e| e.kind == KIND_PC);
                if ix.iter().any(|e| (e.kind == KIND_PC) != pc || e.off < h.data_start()
                    || e.off.checked_add(u64::from(e.len)).is_none_or(|end| end > s.end)) { return None; }
            } else if ix.iter().any(Ix::in_run) {
                let ids: std::collections::BTreeSet<_> = ix.iter().filter(|e| e.in_run()).map(|e| e.off).collect();
                for id in ids {
                    let path = code_run_path(dir, id);
                    if let Some(run) = previous.and_then(|st| st.runs.get(&id))
                        .filter(|r| r.path == path && r.build == build && r.still_mapped()) {
                        runs.insert(id, run.clone());
                    } else if let Some(run) = Self::open_file(&path, false, None).filter(|r| r.build == build) {
                        runs.insert(id, std::sync::Arc::new(run));
                    }
                }
                // A missing run is a miss only for its rows. Never advertise
                // them in the index used to retire a previous live mapping.
                ix.retain(|e| !e.in_run() || runs.get(&e.off).and_then(|run| run.row_of(e)).is_some());
            }
            let suspect = (s.tail, if commits_whole() { s.tail } else { s.trusted_from(epoch(dir)) });
            if k == h.active && suspect.0 < suspect.1 {
                note_suspect(&file);
            }
            let active_slot = k == h.active && ix.len() as u64 == s.n;
            Some(Store { path: base.clone(), file: file.clone(), build, index: ix.into(), generation: generation(&hb), data, runs,
                #[cfg(unix)] source: ReadSource::new(&file, &f),
                data_end: s.end, suspect, checked: Default::default(), identities: Default::default(), counted: Default::default(), active_slot })
        })();
        let _ = f.unlock();
        r
    }

    /// Use an immutable index snapshot from a checksummed collected image. The store's
    /// commit header must still identify that exact generation. Appends can overwrite the
    /// store's two index slots, so those slots themselves must never be borrowed by readers.
    pub(crate) fn open_certified(path: &Path, index: &'static [Ix], generation: u64) -> Option<Self> {
        // Only front indexes are certified. Do not bypass run validation here.
        if commits_whole() && index.iter().any(Ix::in_run) { return None; }
        let base = base_path(path);
        let file = current(&base);
        let f = std::fs::File::open(&file).ok()?;
        f.lock_shared().ok()?;
        let result = (|| {
            let data = if commits_whole() { map_store(&file, &f, f.metadata().ok()?.len())? } else { Bytes::map(&file)? };
            let hb = data.get(..HEADER)?;
            let h = Header::parse(hb)?;
            if self::generation(hb) != generation { return None; }
            let s = h.slots[h.active as usize];
            if s.n != index.len() as u64 || s.n > h.cap as u64 || s.end > data.len() as u64 { return None; }
            // an earlier epoch's payloads are checked at their first read (get_at), as an open's are
            let dir = base.parent()?;
            let suspect = (s.tail, if commits_whole() { s.tail } else { s.trusted_from(epoch(dir)) });
            if suspect.0 < suspect.1 { note_suspect(&file); }
            Some(Self { path: base.clone(), file: file.clone(), build: u64_at(hb, BUILD_AT), index: crate::arena::Arena::Mapped(index), generation, data, runs: Default::default(),
                #[cfg(unix)] source: ReadSource::new(&file, &f),
                data_end: s.end, suspect, checked: Default::default(), identities: Default::default(), counted: Default::default(), active_slot: true })
        })();
        let _ = f.unlock();
        if let Some(st) = &result { st.mark_used(); }
        result
    }

    pub(crate) fn is_active_slot(&self) -> bool { self.active_slot }

    /// Reuse an open mapping under the same certificate as open_certified. The generation
    /// binds the active slot's checksum and end, so the snapshot's pages need not be read.
    pub(crate) fn is_certified_match(&self, path: &Path, index: &'static [Ix], generation: u64) -> bool {
        if !(self.active_slot && self.runs.is_empty() && self.path == base_path(path) && self.generation == generation
            && self.index.len() == index.len() && self.data_end <= self.data.len() as u64) {
            return false;
        }
        if !self.counted.load(Ordering::Relaxed) { self.mark_used(); }
        true
    }

    /// The payload of index entry `i` if its key is `key`: bounds-checked, and checksummed only
    /// when an earlier epoch committed it and no seal proved it on the disk since (`suspect`: the
    /// first read checks it, a mismatch is a miss for this entry alone). A store's index and header
    /// are checksummed when it opens, and a rewrite re-checks every payload it carries; the
    /// payload checksums run in the background for front images (`verify_at`), so a warm start
    /// does not read every page of what it maps. A torn write is the store file generations'
    /// business, not the reader's.
    pub fn get_at(&self, i: usize, key: u128) -> Option<(u32, Payload<'_>)> {
        let (kind, stored) = self.stored_at(i, key)?;
        payload(kind, stored)
    }

    /// Exactly `len` leading bytes, under the same epoch and key checks as `get_at`.
    pub fn get_prefix_at(&self, i: usize, key: u128, len: usize) -> Option<Payload<'_>> {
        let (kind, stored) = self.stored_at(i, key)?;
        if kind & KIND_LZ4 == 0 { return Some(Payload::Mapped(stored.get(..len)?)); }
        relax_base::lz4::decompress_framed_prefix(stored, len).map(Payload::Owned)
    }

    /// Verify the physical payload before handing the linker its logical bytes. A raw
    /// entry borrows the immutable mapping. A frame uses the caller's reusable buffer.
    pub(crate) fn checked_code_at<'a>(&'a self, i: usize, key: u128, scratch: &'a mut Vec<u8>) -> Option<&'a [u8]> {
        let (kind, stored) = self.checked_stored_at(i, key)?;
        if kind == crate::cache::KIND_CODE { return (!stored.is_empty()).then_some(stored); }
        if kind != (crate::cache::KIND_CODE | KIND_LZ4) { return None; }
        let len = relax_base::lz4::framed_len(stored, u32::MAX as usize)?;
        if len == 0 { return None; }
        if len > scratch.capacity() {
            scratch.clear();
            // The cache keeps the buffer across compiler jobs.
            crate::zone_alloc::kept_with(|| scratch.try_reserve_exact(len)).ok()?;
        }
        relax_base::lz4::decompress_framed_into(stored, len, scratch).then_some(scratch)
    }

    /// The checked record header and a fingerprint of its entire stored generation.
    /// Both come from one immutable mapping, even across a concurrent replacement.
    pub fn certified_header(&self, key: u128, kind: u32) -> Option<(Payload<'_>, u128)> {
        let (disk_kind, stored) = self.header_record(key, kind)?;
        let mut h = crate::sip::Sip128::new();
        h.u32(disk_kind);
        h.write(stored);
        Some((Self::header_bytes(disk_kind, stored)?, h.finish128()))
    }

    /// Read a record header whose leading u32 gives the header's total length.
    pub fn sized_header(&self, key: u128, kind: u32) -> Option<Payload<'_>> {
        let (disk_kind, stored) = self.header_record(key, kind)?;
        Self::header_bytes(disk_kind, stored)
    }

    fn header_record(&self, key: u128, kind: u32) -> Option<(u32, &[u8])> {
        let i = self.index.binary_search_by_key(&key, |e| e.key).ok()?;
        let ix = self.index[i];
        if ix.logical_kind() != kind { return None; }
        // Verify even the unread suffix before accepting a partial LZ4 decode.
        if ix.kind & KIND_LZ4 != 0 { self.checked_stored_at(i, key) } else { self.stored_at(i, key) }
    }

    fn header_bytes(kind: u32, stored: &[u8]) -> Option<Payload<'_>> {
        if kind & KIND_LZ4 == 0 {
            let n = u32::from_le_bytes(*stored.first_chunk::<4>()?) as usize;
            if n < 4 { return None; }
            return stored.get(..n).map(Payload::Mapped);
        }
        let prefix = relax_base::lz4::decompress_framed_prefix(stored, 4)?;
        let n = u32::from_le_bytes(prefix.as_slice().try_into().ok()?) as usize;
        if n < 4 { return None; }
        relax_base::lz4::decompress_framed_prefix(stored, n).map(Payload::Owned)
    }

    /// Fetch a payload that must borrow from this map. A compressed entry is a miss.
    pub fn get_mapped_at(&self, i: usize, key: u128) -> Option<(u32, &[u8])> {
        if self.index.get(i)?.kind & KIND_LZ4 != 0 { return None; }
        self.stored_at(i, key)
    }

    /// Resolve a raw PC map and its exact backing generation using only the indexes.
    /// The caller checks the code entry's expected CRC on first use of the bytes.
    pub(crate) fn pc_mapping(self: &std::sync::Arc<Self>, key: u128, len: usize) -> Option<(std::sync::Arc<Self>, &[u8])> {
        let i = self.index.binary_search_by_key(&key, |e| e.key).ok()?;
        let e = &self.index[i];
        if e.kind != KIND_PC || e.len as usize != len { return None; }
        let (leaf, row) = if e.in_run() {
            let run = self.runs.get(&e.off)?;
            (run, run.row_of(e)?)
        } else {
            if commits_whole() || !self.runs.is_empty() { return None; }
            (self, i)
        };
        let (_, bytes) = leaf.get_unchecked_at(row, key)?;
        Some((leaf.clone(), bytes))
    }

    fn stored_at(&self, i: usize, key: u128) -> Option<(u32, &[u8])> {
        let got = self.get_unchecked_at(i, key)?;
        let off = self.index[i].off;
        if (off & CODE_RUN != 0 || off >= self.suspect.0 && off < self.suspect.1) && !self.checked_at(i) {
            return None;
        }
        Some(got)
    }

    /// Match the exact physical row, including its encoding. A run can contain
    /// obsolete keys, so its index alone never confers visibility.
    fn row_of(&self, parent: &Ix) -> Option<usize> {
        let i = self.index.binary_search_by_key(&{ parent.key }, |e| e.key).ok()?;
        let e = &self.index[i];
        (e.kind == parent.kind && e.len == parent.len && e.sum == parent.sum
            && e.off.checked_add(u64::from(e.len))? <= self.data_end).then_some(i)
    }

    /// `get_at` without the check of a suspect payload.
    fn get_unchecked_at(&self, i: usize, key: u128) -> Option<(u32, &[u8])> {
        let e = self.index.get(i)?;
        if e.in_run() {
            let run = self.runs.get(&e.off)?;
            return run.get_unchecked_at(run.row_of(e)?, key);
        }
        let end = e.off.checked_add(e.len as u64)?;
        if e.key != key || end > self.data_end {
            return None;
        }
        let p = self.data.get(usize::try_from(e.off).ok()?..usize::try_from(end).ok()?)?;
        Some((e.kind, p))
    }

    /// Whether suspect entry `i` matched its checksum, checked once.
    fn checked_at(&self, i: usize) -> bool {
        use std::sync::atomic::AtomicU8;
        let c = self.checked.get_or_init(|| {
            // (the store's state: it lives as long as the store, past the reader's zone)
            let _k = crate::zone_alloc::kept();
            (0..self.index.len()).map(|_| AtomicU8::new(0)).collect()
        });
        match c[i].load(Ordering::Relaxed) {
            1 => true,
            2 => false,
            _ => {
                let t = std::time::Instant::now();
                let ok = self.verify_at(i);
                c[i].store(if ok { 1 } else { 2 }, Ordering::Relaxed);
                CHECKS.note(self.index[i].len as u64, t.elapsed().as_nanos() as u64);
                ok
            }
        }
    }

    /// Verify the stored bytes before decoding any frame. Code and linked data use
    /// this path even in the current epoch; a checksum mismatch is a miss.
    pub fn get_checked_at(&self, i: usize, key: u128) -> Option<(u32, Payload<'_>)> {
        let (kind, stored) = self.checked_stored_at(i, key)?;
        payload(kind, stored)
    }

    fn checked_stored_at(&self, i: usize, key: u128) -> Option<(u32, &[u8])> {
        let (kind, p) = self.get_unchecked_at(i, key)?;
        (sum64(p) == self.index[i].sum).then_some((kind, p))
    }

    /// `get` with the payload checksum verified (`get_checked_at`).
    pub fn get_payload_checked(&self, key: u128) -> Option<(u32, Payload<'_>)> {
        let i = self.index.binary_search_by(|e| { let k = e.key; k.cmp(&key) }).ok()?;
        self.get_checked_at(i, key)
    }

    /// Verify a raw payload in place, preserving the lifetime of the mapped bytes.
    pub fn get_mapped_checked(&self, key: u128) -> Option<(u32, &[u8])> {
        self.get_mapped_checked_with(key, 1)
    }

    pub(crate) fn get_mapped_checked_with(&self, key: u128, workers: usize) -> Option<(u32, &[u8])> {
        let i = self.index.binary_search_by_key(&key, |e| e.key).ok()?;
        if self.index[i].kind & KIND_LZ4 != 0 { return None; }
        let (kind, p) = self.get_unchecked_at(i, key)?;
        let sum = sum64_parallel(p, checksum_workers(p.len(), workers));
        (sum == self.index[i].sum).then_some((kind, p))
    }

    /// Checked borrowed reads in the check-reuse store namespace.
    pub fn get_checked(&self, key: u128) -> Option<(u32, &[u8])> { self.get_mapped_checked(key) }

    /// Advisory index lookup. A subsequent payload read still verifies its checksum.
    pub fn has_entry(&self, key: u128, kind: u32) -> bool {
        let Ok(i) = self.index.binary_search_by_key(&key, |e| e.key) else { return false };
        let e = &self.index[i];
        e.kind == kind && (e.in_run() && self.runs.contains_key(&e.off)
            || e.off.checked_add(u64::from(e.len)).is_some_and(|end| end <= self.data_end))
    }

    /// Whether index entry `i`'s payload matches its checksum.
    pub fn verify_at(&self, i: usize) -> bool {
        #[cfg(test)]
        tests::PAYLOAD_READS.with(|r| r.set(r.get() + 1));
        let Some(e) = self.index.get(i) else { return false };
        if e.in_run() {
            return self.get_unchecked_at(i, e.key).is_some_and(|(_, p)| sum64(p) == e.sum);
        }
        if e.off.checked_add(e.len as u64).is_none_or(|end| end > self.data_end) { return false; }
        #[cfg(unix)]
        if let Some(file) = self.source.as_ref().filter(|_| !commits_whole()).and_then(ReadSource::open) {
            // Do not fault every mapped payload page into this process just to hash it.
            // Only this verification holds a descriptor, not every pinned Store.
            let mut buf = [0u8; 64 * 1024];
            let mut sum = Sum64::new();
            let mut off = e.off;
            let mut left = e.len as usize;
            while left != 0 {
                let n = left.min(buf.len());
                if std::os::unix::fs::FileExt::read_exact_at(&file, &mut buf[..n], off).is_err() { return false; }
                sum.update(&buf[..n]);
                left -= n;
                off += n as u64;
            }
            return sum.finish() == e.sum;
        }
        // A removed/replaced generation is still pinned by its mapping. If it cannot
        // be reopened, verify those exact bytes. Windows always does: its file locks are
        // mandatory, so a read through a descriptor fails during another writer's commit. The
        // pages hashed leave the working set again, as the descriptor's never entered it.
        let Some(p) = self.data.get(e.off as usize..e.off as usize + e.len as usize) else { return false };
        let same = sum64(p) == e.sum;
        #[cfg(windows)]
        crate::pack::release_pages(p);
        same
    }

    /// Whether the entry `key` holds exactly a payload of `len` bytes with checksum `sum`
    /// (from `entry_sum`), checked against the payload on disk.
    pub fn matches_sum(&self, key: u128, kind: u32, len: u32, sum: u64) -> bool {
        let Ok(i) = self.index.binary_search_by_key(&key, |e| e.key) else { return false; };
        let e = self.index[i];
        if e.logical_kind() != kind { return false; }
        if e.kind & KIND_LZ4 == 0 { return e.len == len && e.sum == sum && self.verify_at(i); }
        self.get_checked_at(i, key).is_some_and(|(_, p)| p.len() == len as usize && sum64(&p) == sum)
    }

    /// Would replacing this store with these new and retained entries change it? A retained
    /// row already has a physical identity. Verify the destination bytes against that row
    /// without inflating either copy. A different encoding may conservatively cause a rewrite.
    pub fn holds_exactly<T: Entry>(&self, entries: &[T], retained: &[(&Store, usize)]) -> bool {
        if self.index.len() != entries.len() + retained.len() { return false; }
        let mut keys: Vec<u128> = entries.iter().map(|e| e.key()).collect();
        for &(store, i) in retained {
            let Some(ix) = store.index.get(i) else { return false };
            let key = ix.key;
            let Ok(j) = self.index.binary_search_by_key(&key, |e| e.key) else { return false };
            let current = self.index[j];
            if (ix.kind, ix.len, ix.sum) != (current.kind, current.len, current.sum) || !self.verify_at(j) { return false; }
            keys.push(key);
        }
        keys.sort_unstable();
        !keys.windows(2).any(|w| w[0] == w[1]) && entries.iter().all(|e| e.kind() != KIND_REMOVED
            && entry_sum(e).is_some_and(|(len, sum)| self.matches_sum(e.key(), e.kind(), len, sum)))
    }

    /// The payload of `key` (binary search).
    pub fn get(&self, key: u128) -> Option<(u32, Payload<'_>)> {
        let i = self.index.binary_search_by(|e| { let k = e.key; k.cmp(&key) }).ok()?;
        self.get_at(i, key)
    }

    pub fn get_mapped(&self, key: u128) -> Option<(u32, &[u8])> {
        let i = self.index.binary_search_by_key(&key, |e| e.key).ok()?;
        self.get_mapped_at(i, key)
    }

    pub fn file_len(&self) -> u64 {
        self.data_end
    }
}

/// The logical length and checksum of an entry's uncompressed payload, from streaming it once.
pub fn entry_sum(entry: &impl Entry) -> Option<(u32, u64)> {
    let mut sink = std::io::sink();
    let mut out = PayloadWriter { out: &mut sink, sum: Sum64::new() };
    entry.write_payload(&mut out).ok()?;
    let len = u32::try_from(out.sum.len).ok()?;
    Some((len, out.sum.finish()))
}

/// The generation (Store::generation: the header checksum) of the store file's current
/// header, read without mapping the file; None: unreadable or not a store.
pub fn header_generation(path: &Path) -> Option<u64> {
    let mut f = std::fs::File::open(current(&base_path(path))).ok()?;
    f.lock_shared().ok()?;
    let mut hb = [0u8; HEADER];
    let r = f.read_exact(&mut hb).ok().and_then(|_| Header::parse(&hb)).map(|_| generation(&hb));
    let _ = f.unlock();
    r
}

/// Adds `entries` to the store at `path` (creating it), newest winning per key; `drop_all`: start
/// from an empty store (its contents were found stale). Atomic: an append commits by flipping
/// the header; a rewrite goes through a temp file and rename.
pub fn append<T: Entry>(path: &Path, entries: Vec<T>, drop_all: bool) -> std::io::Result<()> {
    let base = base_path(path);
    let r = append_inner(&base, entries, drop_all, None).map(|_| ());
    match &r {
        Ok(()) => mark_live(&base, None, None),
        Err(e) => write_failed(&base, e),
    }
    r
}

/// A store write failed (a full volume, a folder it cannot write): the run goes on without what
/// it could not store -- a later run misses it and makes it again, nothing fails. Said once a
/// process, the first failure's store and error.
pub fn write_failed(path: &Path, e: &std::io::Error) {
    static SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if !SAID.swap(true, std::sync::atomic::Ordering::Relaxed) {
        crate::progress::say(&format!("relax cache: a store write failed ({}: {e}): this run goes on without storing it, a later run makes it again", path.display()));
    }
}

/// The merge of a store's ledger under its lock (append_ledgered): its key, and what makes the
/// ledger entry written with a batch from the one on disk (None: the batch is not written).
pub type LedgerMerge<'a, T> = (u128, &'a mut dyn FnMut(Option<&[u8]>) -> Option<T>);

/// `append` for a store whose ledger (the entry under `ledger_key`) is merged under the store's lock,
/// so two processes never write a batch over a ledger they did not check (the shared code stores of
/// Target B): `merge` gets the ledger payload on disk now (None: no store, or no ledger in it) and
/// gives the ledger entry to commit with `entries`, or None: nothing is written and `entries` come
/// back (Ok(Some)). Such a store is never replaced whole on a stale finding.
pub fn append_ledgered<T: Entry>(path: &Path, entries: Vec<T>, ledger_key: u128, merge: &mut dyn FnMut(Option<&[u8]>) -> Option<T>) -> std::io::Result<Option<Vec<T>>> {
    let base = base_path(path);
    let r = append_inner(&base, entries, false, Some((ledger_key, merge)));
    match &r {
        Ok(None) => mark_live(&base, None, None),
        Ok(Some(_)) => {}
        Err(e) => write_failed(&base, e),
    }
    r
}

/// The batch with the merged ledger entry in place of any it held, in key order; None: the merge
/// refused it.
fn with_ledger<T: Entry>(mut entries: Vec<T>, merge: &mut Option<LedgerMerge<'_, T>>, disk: Option<&[u8]>) -> Result<Vec<T>, Vec<T>> {
    let Some((key, f)) = merge.as_mut() else { return Ok(entries) };
    let Some(ledger) = f(disk) else { return Err(entries) };
    let key = *key;
    entries.retain(|e| e.key() != key);
    entries.push(ledger);
    entries.sort_by_key(|a| a.key());
    Ok(entries)
}

/// Entry `e`'s payload read from the locked store file, its checksum verified; None: it does not match.
fn read_payload(f: &mut std::fs::File, e: &Ix) -> std::io::Result<Option<Vec<u8>>> {
    let mut b = vec![0u8; e.len as usize];
    f.seek(SeekFrom::Start(e.off))?;
    f.read_exact(&mut b)?;
    if sum64(&b) != e.sum { return Ok(None); }
    Ok(if e.kind & KIND_LZ4 != 0 { decompress(&b) } else { Some(b) })
}

/// Ok(None): written; Ok(Some): the ledger merge refused the batch, which comes back unwritten.
fn append_inner<T: Entry>(base: &Path, mut entries: Vec<T>, drop_all: bool, mut merge: Option<LedgerMerge<'_, T>>) -> std::io::Result<Option<Vec<T>>> {
    // newest first within this batch: a stable sort keeps the first of equal keys
    entries.sort_by_key(|a| a.key());
    entries.dedup_by(|b, a| a.key() == b.key());
    // removals (KIND_REMOVED): their keys leave the index, nothing is written for them
    let mut removed: std::collections::HashSet<u128> = entries.iter().filter(|e| e.kind() == KIND_REMOVED).map(|e| e.key()).collect();
    entries.retain(|e| e.kind() != KIND_REMOVED);
    let dir = base.parent().unwrap_or(Path::new("."));
    let mut trace = WriteTrace::new(base);
    // the current generation, locked; a newer one written meanwhile (another process's
    // rewrite) is taken instead
    // A writable open on MakepadOS promotes the whole old file into RAM.
    // Atomic replacements only read it, so prefer a pinned snapshot.
    let mut writable = !commits_whole();
    let (mut f, _gen_file) = loop {
        let (g, path) = current_gen(base);
        let f = match std::fs::OpenOptions::new().read(true).write(writable).open(&path) {
            Ok(f) => f,
            Err(e) if commits_whole() && e.kind() != std::io::ErrorKind::NotFound => return Err(e),
            Err(_) => {
                let mut entries = match with_ledger(entries, &mut merge, None) { Ok(e) => e, Err(e) => return Ok(Some(e)) };
                T::complete_batch(&mut entries, &[], &mut removed, |_, _| None)?;
                trace.how = "new store";
                return rewrite(base, dir, Vec::new(), None, entries, removed, false).map(|_| None);
            }
        };
        f.lock()?;
        if !gen_path(base, g + 1).exists() && (!commits_whole() || still_at(&f, &path)) {
            trace.mark("lock");
            break (f, path);
        }
        let _ = f.unlock();
        // When pin slots are exhausted the shim returns a copied snapshot
        // without the store identity. Reopen through its shared RAM file.
        writable = true;
    };
    let path = base;
    let r = (|| -> std::io::Result<Option<(Header, u32, Vec<Ix>)>> {
        let mut hb = [0u8; HEADER];
        if f.read_exact(&mut hb).is_err() {
            return Ok(None);
        }
        let Some(h) = Header::parse(&hb) else { return Ok(None) };
        let len = f.metadata()?.len();
        // the commit to build on: the active one, or the one before it when the active one's
        // index or data did not all reach the disk (they are written over)
        Ok(usable_slot(&mut f, &h, len).map(|(k, ix)| (h, k, ix)))
    })()?;
    trace.mark("read");
    // a merged ledger: the one on disk now, under the lock (a payload that fails its checksum
    // refuses the batch: the merge would drop what it held)
    let mut entries = if merge.is_some() {
        let lk = merge.as_ref().map_or(0, |m| m.0);
        let disk = match &r {
            Some((_, _, old)) => match old.iter().find(|e| { let k = e.key; k == lk }) {
                Some(e) => match read_payload(&mut f, e)? {
                    Some(b) => Some(b),
                    None => { let _ = f.unlock(); return Ok(Some(entries)); }
                },
                None => None,
            },
            None => None,
        };
        match with_ledger(entries, &mut merge, disk.as_deref()) {
            Ok(e) => e,
            Err(e) => { let _ = f.unlock(); return Ok(Some(e)); }
        }
    } else {
        entries
    };
    let prior = r.as_ref().filter(|_| !drop_all).map_or(&[][..], |(_, _, old)| old.as_slice());
    T::complete_batch(&mut entries, prior, &mut removed, |key, kind| {
        let (h, slot, old) = r.as_ref().filter(|_| !drop_all)?;
        let e = &old[old.binary_search_by_key(&key, |e| e.key).ok()?];
        if e.kind != kind || (kind != KIND_IDENT && e.len as usize > MAX_CODE_PAYLOAD) { return None; }
        if !e.in_run() {
            if e.off < h.data_start() || e.off.checked_add(u64::from(e.len))? > h.slots[*slot as usize].end { return None; }
            return read_payload(&mut f, e).ok()?;
        }
        let run = Store::open_file(&code_run_path(dir, e.off), false, None)?;
        Some(run.checked_stored_at(run.row_of(e)?, key)?.1.to_vec())
    })?;
    if commits_whole() {
        let old = r.map(|(_, _, ix)| ix).unwrap_or_default();
        let res = rewrite(path, dir, old, Some(&f), entries, removed, drop_all);
        let _ = f.unlock();
        return res.map(|_| None);
    }
    let (h, k, mut old) = match r {
        Some(x) if !drop_all => x,
        // unreadable or stale: replaced whole
        _ => {
            trace.how = "rewrite (stale)";
            let res = rewrite(path, dir, Vec::new(), None, entries, removed, false);
            let _ = f.unlock();
            return res.map(|_| None);
        }
    };
    let Slot { end, tail, .. } = h.slots[k as usize];
    if !removed.is_empty() { old.retain(|e| !removed.contains(&{ e.key })); }
    // the merged index: new entries replace old ones of the same key
    let new_keys: std::collections::HashSet<u128> = entries.iter().map(|e| e.key()).collect();
    let merged_n = old.iter().filter(|e| !new_keys.contains(&{ e.key })).count() + entries.len();
    if merged_n as u64 > h.cap as u64 {
        trace.how = "rewrite (full)";
        let res = rewrite(path, dir, old, Some(&f), entries, removed, false);
        let _ = f.unlock();
        return res.map(|_| None);
    }
    // A bounded buffer coalesces small fields; large code/image slices go straight to disk.
    let mut off = end;
    f.seek(SeekFrom::Start(off))?;
    let mut ix: Vec<Ix> = old.into_iter().filter(|e| !new_keys.contains(&{ e.key })).collect();
    {
        let mut out = std::io::BufWriter::with_capacity(64 * 1024, &mut f);
        write_entries(&mut out, &mut off, &mut ix, entries)?;
        out.flush()?;
    }
    trace.mark("payloads");
    ix.sort_by_key(|e| e.key);
    // Encoded lengths are now known. Use the same compaction threshold without pre-encoding
    // all new images. Only a dead-space compaction needs to copy the just-appended bytes.
    let live: u64 = ix.iter().map(|e| e.len as u64).sum();
    let dead = end.saturating_sub(h.data_start()).saturating_sub(live.min(end));
    if dead * 4 > live && dead > 1 << 20 {
        trace.how = "rewrite (compaction)";
        let res = rewrite_file::<T>(path, dir, ix, Some(&f), Vec::new()).map(drop);
        let _ = f.unlock();
        return res.map(|_| None);
    }
    crate::memstat::print_tag("cache append", crate::memstat::Tag::CacheStore);
    let ib = encode_index(&ix);
    let next = 1 - k;
    // The commit goes in under the lock with no barrier: nothing waits on the disk (a barrier
    // forces a journal or transaction commit of the whole filesystem, and every open of this
    // store would wait under the lock). Its payloads are this epoch's (epoch_from: at the old end,
    // or earlier when that commit was this epoch's too); those before stay as they were.
    f.seek(SeekFrom::Start(h.slot_off(next)))?;
    f.write_all(&ib)?;
    let mut nh = Header { active: next, cap: h.cap, slots: h.slots };
    let (epoch, epoch_from) = h.slots[k as usize].next_epoch(epoch(dir));
    nh.slots[next as usize] = Slot { n: ix.len() as u64, end: off, sum: sum64(&ib), tail, epoch, epoch_from };
    let hb = nh.bytes();
    f.seek(SeekFrom::Start(0))?;
    f.write_all(&hb)?;
    trace.mark("header");
    let _ = f.unlock();
    Ok(None)
}

/// RELAX_PROFILE is set: the load timeline's spans for the image writes.
pub fn profiling() -> bool {
    static P: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *P.get_or_init(|| std::env::var_os("RELAX_PROFILE").is_some())
}

/// Only freshly written runs belong here. A failed checkpoint can be retried
/// before any pruning, so reclaim its unreferenced bytes immediately.
#[derive(Default)]
struct PendingRuns(Vec<PathBuf>);

fn release_runs(paths: &[PathBuf]) {
    if paths.is_empty() { return; }
    if let Some(live) = LIVE.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        for path in paths { live.remove(path); }
    }
}

impl Drop for PendingRuns {
    fn drop(&mut self) {
        release_runs(&self.0);
        for path in &self.0 { delete_checked(path); }
    }
}

/// Publish ordinary immutable stores first. Only the final parent rename makes
/// their rows visible. A cut at any earlier point leaves unreferenced runs.
fn write_code_run<T: Entry>(dir: &Path, old: Vec<Ix>, from: Option<&std::fs::File>, entries: Vec<T>,
    parent: &mut Vec<Ix>, release: &mut PendingRuns) -> std::io::Result<()> {
    let mut id = CODE_RUN | crate::pack::nonce();
    let path = loop {
        let path = code_run_path(dir, id);
        if !path.try_exists()? { break path; }
        id = CODE_RUN | id.wrapping_add(1);
    };
    release.0.push(path.clone());
    mark_live(&path, None, None);
    let ix = rewrite_file(&path, dir, old, from, entries)?;
    parent.extend(ix.into_iter().map(|e| Ix { off: id, ..e }));
    Ok(())
}

/// Immutable PC runs can be a single map. They never need spare index slots.
fn index_capacity(n: usize, pc_run: bool) -> usize {
    if pc_run { n } else { (n + n / 4).max(MIN_CAP as usize) }
}

/// Repack only when dead bytes outnumber surviving bytes. A partially
/// superseded run is otherwise copied by reference, without reading its data.
fn retain_code_run(dir: &Path, id: u64, rows: Vec<Ix>, parent: &mut Vec<Ix>, release: &mut PendingRuns) -> std::io::Result<bool> {
    if rows.is_empty() { return Ok(false); }
    let path = code_run_path(dir, id);
    let len = match std::fs::metadata(&path) {
        Ok(m) => m.len(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    let cap = index_capacity(rows.len(), rows[0].kind == KIND_PC);
    let live = (HEADER + 2 * INDEX_ENTRY * cap) as u64 + rows.iter().map(|r| align8(r.len as u64)).sum::<u64>();
    if live * 2 >= len {
        mark_live(&path, None, None);
        parent.extend(rows);
        return Ok(true);
    }
    let mut f = std::fs::File::open(&path)?;
    let mut hb = [0; HEADER];
    f.read_exact(&mut hb)?;
    let Some(h) = Header::parse(&hb) else { return Ok(false) };
    let Some((k, ix)) = usable_slot(&mut f, &h, len) else { return Ok(false) };
    let end = h.slots[k as usize].end;
    let old: Vec<_> = rows.into_iter().filter_map(|row| {
        let i = ix.binary_search_by_key(&{ row.key }, |e| e.key).ok()?;
        let e = ix[i];
        (e.kind == row.kind && e.len == row.len && e.sum == row.sum && e.off >= h.data_start()
            && e.off.checked_add(u64::from(e.len))? <= end).then_some(e)
    }).collect();
    if !old.is_empty() { write_code_run(dir, old, Some(&f), Vec::<NewEntry>::new(), parent, release)?; }
    Ok(false)
}

fn rewrite<T: Entry>(base: &Path, dir: &Path, mut old: Vec<Ix>, from: Option<&std::fs::File>, entries: Vec<T>,
    mut replaced: std::collections::HashSet<u128>, drop_all: bool) -> std::io::Result<()> {
    replaced.extend(entries.iter().map(|e| e.key()));
    if !commits_whole() || !(old.iter().any(|e| e.in_run() || crate::cache::identifies_code_store(e.logical_kind()))
        || entries.iter().any(|e| crate::cache::identifies_code_store(e.kind()))) {
        old.retain(|e| !drop_all && !replaced.contains(&{ e.key }));
        return rewrite_file(base, dir, old, from, entries).map(drop);
    }
    // Keep an active tail in the parent to avoid a new mapping per small spill.
    // Account for alignment and both index slots. Compression can only shrink
    // a new row. An oversized row is published intact in a run of its own.
    let mut runs = std::collections::BTreeMap::<u64, Vec<Ix>>::new();
    old.retain(|e| {
        let keep = !drop_all && !replaced.contains(&{ e.key });
        if !e.in_run() { return keep; }
        let rows = runs.entry(e.off).or_default();
        if keep { rows.push(*e); }
        false
    });
    let mut parent = Vec::new();
    let mut retired = Vec::new();
    let mut release = PendingRuns::default();
    for (id, rows) in runs {
        if !retain_code_run(dir, id, rows, &mut parent, &mut release)? { retired.push(code_run_path(dir, id)); }
    }
    let mut local = Vec::new();
    // The slot histories keep PC mappings across replacements. Give them runs
    // of their own, including the final partial run, under the same parent commit.
    let mut code = (Vec::new(), Vec::new(), 0u64);
    let mut maps = (Vec::new(), Vec::new(), 0u64);
    let limit = CODE_RUN_LIMIT;
    // When splitting a legacy store, walk its data once in file order.
    // Partitioning its key-sorted index would revisit pages in every run.
    old.sort_unstable_by_key(|e| e.off);
    enum Row<T> { Old(Ix), New(T) }
    for row in old.into_iter().map(Row::Old).chain(entries.into_iter().map(Row::New)) {
        let (kind, len) = match &row {
            Row::Old(e) if crate::cache::code_run_kind(e.logical_kind()) => (e.logical_kind(), e.len as u64),
            Row::New(e) if crate::cache::code_run_kind(e.kind()) => (e.kind(), e.payload_bytes()?.len() as u64),
            _ => {
                match row { Row::Old(e) => parent.push(e), Row::New(e) => local.push(e) }
                continue;
            }
        };
        let cost = align8(len) + CODE_ROW_OVERHEAD;
        if cost >= limit {
            // Leave an existing small tail inline when a large image arrives.
            let (old, entries) = match row { Row::Old(e) => (vec![e], Vec::new()), Row::New(e) => (Vec::new(), vec![e]) };
            write_code_run(dir, old, from, entries, &mut parent, &mut release)?;
            continue;
        }
        let (copied, added, bytes) = if kind == KIND_PC { &mut maps } else { &mut code };
        if *bytes != 0 && *bytes + cost > limit {
            write_code_run(dir, std::mem::take(copied), from, std::mem::take(added), &mut parent, &mut release)?;
            *bytes = 0;
        }
        match row { Row::Old(e) => copied.push(e), Row::New(e) => added.push(e) }
        *bytes += cost;
    }
    let (copied, added, bytes) = maps;
    if bytes != 0 {
        write_code_run(dir, copied, from, added, &mut parent, &mut release)?;
    }
    let (copied, added, bytes) = code;
    // The parent also holds the index of every immutable run and the ledger.
    // A table that fits in its own run may not fit in the remaining tail.
    let indexed = copied.iter().map(|e| e.kind).chain(added.iter().map(Entry::kind))
        .any(|k| matches!(k, KIND_CODE_KEYS | KIND_IDENT | KIND_IDENT_HEAD));
    let mut spill_tail = bytes >= limit;
    if indexed && !spill_tail {
        let n = parent.len() + local.len() + copied.len() + added.len();
        let mut size = (HEADER + 2 * INDEX_ENTRY * index_capacity(n, false)) as u64
            + bytes - CODE_ROW_OVERHEAD * (copied.len() + added.len()) as u64;
        size += parent.iter().filter(|e| !e.in_run()).map(|e| align8(e.len as u64)).sum::<u64>();
        for e in &local { size += align8(e.payload_bytes()?.len() as u64); }
        spill_tail = size > CODE_RUN_TARGET;
    }
    if spill_tail {
        write_code_run(dir, copied, from, added, &mut parent, &mut release)?;
    } else {
        parent.extend(copied);
        local.extend(added);
    }
    if let Err(e) = rewrite_file(base, dir, parent, from, local) {
        // A rename can fail cleaning up its old name after publishing the
        // destination. Keep the new runs if publication is ambiguous.
        let p = current(base);
        if !from.map_or_else(|| matches!(p.try_exists(), Ok(false)), |f| still_at(f, &p)) { release.0.clear(); }
        return Err(e);
    }
    release.0.clear();
    // Readers holding the old index still protect their files via OPEN_FILES.
    release_runs(&retired);
    Ok(())
}

/// Publish one physical store. The returned index describes exactly what was
/// committed, including compression choices and any corrupt old rows dropped.
fn rewrite_file<T: Entry>(base: &Path, dir: &Path, mut old: Vec<Ix>, from: Option<&std::fs::File>, entries: Vec<T>) -> std::io::Result<Vec<Ix>> {
    let whole = commits_whole();
    if whole {
        old.sort_unstable_by_key(|e| e.off);
    } else if old.iter().any(|e| e.kind == KIND_PC) {
        old.sort_by_key(|e| e.kind == KIND_PC);
    }
    let n = old.len() + entries.len();
    let pc_run = whole && base.file_name().and_then(|n| n.to_str()).is_some_and(is_code_run)
        && old.first().map(|e| e.kind).or_else(|| entries.first().map(Entry::kind)) == Some(KIND_PC);
    let cap = index_capacity(n, pc_run) as u32;
    let mut h = Header { active: 0, cap, slots: [Slot::NONE; 2] };
    let (g, path) = if whole { current_gen(base) } else { next_gen(base) };
    let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let mut ix = Vec::with_capacity(n);
    crate::pack::write_atomic_with(dir, &name, |f| {
        let mut off = h.data_start();
        f.seek(SeekFrom::Start(off))?;
        let mut out = std::io::BufWriter::with_capacity(64 * 1024, f);
        if let Some(mut source) = from {
            let mut buf = [0u8; 64 * 1024];
            // Read surviving rows in file order and skip alignment gaps in
            // the buffer. A seek per entry would cause a store read per row.
            let mut ahead = whole.then(|| std::io::BufReader::with_capacity(buf.len(), source));
            let mut next = None;
            for e in old {
                if e.in_run() { ix.push(e); continue; }
                let at = align8(off);
                out.write_all(&[0; 7][..(at - off) as usize])?;
                if let Some(reader) = &mut ahead {
                    let skip = next.and_then(|pos| e.off.checked_sub(pos));
                    if let Some(gap) = skip.filter(|&n| n <= reader.buffer().len() as u64) {
                        reader.seek_relative(gap as i64)?;
                    } else {
                        reader.seek(SeekFrom::Start(e.off))?;
                    }
                    next = e.off.checked_add(u64::from(e.len));
                } else {
                    source.seek(SeekFrom::Start(e.off))?;
                }
                let mut sum = Sum64::new();
                let mut left = e.len as usize;
                while left != 0 {
                    let n = left.min(buf.len());
                    match &mut ahead {
                        Some(reader) => reader.read_exact(&mut buf[..n])?,
                        None => source.read_exact(&mut buf[..n])?,
                    }
                    sum.update(&buf[..n]);
                    out.write_all(&buf[..n])?;
                    left -= n;
                }
                if sum.finish() == e.sum {
                    ix.push(Ix { off: at, ..e });
                    off = at + e.len as u64;
                } else {
                    // Preserve validation: corrupt old payloads are not carried forward.
                    out.seek(SeekFrom::Start(off))?;
                }
            }
        } else {
            ix.extend(old);
        }
        write_entries(&mut out, &mut off, &mut ix, entries)?;
        ix.sort_by_key(|e| e.key);
        crate::memstat::print_tag("cache rewrite", crate::memstat::Tag::CacheStore);
        let ib = encode_index(&ix);
        // every payload is this epoch's: the old ones were checked as they were copied
        let now = epoch(dir);
        let start = h.data_start();
        h.slots[0] = Slot { n: ix.len() as u64, end: off, sum: sum64(&ib), tail: start, epoch: now, epoch_from: if now != 0 { start } else { off } };
        out.seek(SeekFrom::Start(h.slot_off(0)))?;
        out.write_all(&ib)?;
        out.flush()?;
        out.seek(SeekFrom::Start(0))?;
        out.write_all(&h.bytes())?;
        out.flush()?;
        out.get_mut().set_len(off)?;
        Ok(())
    })?;
    written_gen(base, g);
    Ok(ix)
}

/// Keep a typical front-run value inside the small store's 20 MiB copy-on-write
/// reserve, with room for metadata. A larger image always gets a run of its own.
const WHOLE_RUN_TARGET: u64 = 16 << 20;

/// A run's image store (cache.rs front_run): an ordinary store file that one process creates
/// under a fresh name and only appends to. Payloads go past the data end with positioned writes
/// (the page cache; no sync per payload) and each is mapped read-only right after its write; the
/// index is committed (data synced first, outside the lock, then the inactive slot and the header)
/// only before another store refers to its entries. Never truncated or rewritten: a full index
/// makes the caller start another run store. Other processes read it as any store (Store::open).
pub struct RunStore {
    /// the file name (the run store's identity in references)
    pub name: std::sync::Arc<str>,
    pub path: PathBuf,
    file: std::fs::File,
    cap: u32,
    images: std::sync::Arc<RunImages>,
    /// the epoch its commits are made in (this process's)
    epoch: u64,
    state: relax_session::sync::Mutex<RunState>,
    /// serializes commits (slot alternation)
    commit: relax_session::sync::Mutex<()>,
}

#[derive(Default)]
struct RunState {
    /// the next free byte (payloads in flight included)
    end: u64,
    /// the end of the written payloads
    written: u64,
    /// entries written, in write order; how many of them the active slot holds
    index: Vec<Ix>,
    committed: usize,
    /// payloads being written (their index slots are reserved)
    in_flight: usize,
    /// the written payloads' mappings, by key
    mapped: std::collections::HashMap<u128, std::sync::Arc<RunImage>>,
}

// All the rollover stores of one sink share these buckets. The bucket lock
// serializes only competing parses of the same input and encoded length.
// The first publication streams straight to disk as before.
#[derive(Default)]
pub(crate) struct RunImages {
    by_input: relax_session::sync::Mutex<std::collections::HashMap<(u128, usize), ImageBucket>>,
}
type ImageBucket = std::sync::Arc<relax_session::sync::Mutex<Vec<std::sync::Weak<RunImage>>>>;

struct RunImage {
    store: std::sync::Arc<str>,
    key: u128,
    kind: u32,
    bytes: &'static [u8],
    _view: Option<crate::pack::Bytes>,
}

// Compare the writer's chunks with the mapped image, without assembling it.
// A different cfg or expansion can produce different bytes for the same text.
struct CompareImage<'a> {
    rest: &'a [u8],
    equal: bool,
}
impl Write for CompareImage<'_> {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        if self.equal {
            if let Some(rest) = self.rest.strip_prefix(b) { self.rest = rest; }
            else { self.equal = false; }
        }
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
}

fn run_key(base: u128, len: usize, sum: u64) -> u128 {
    let mut h = crate::sip::Sip128::new();
    h.u128(base);
    h.u64(len as u64);
    h.u64(sum);
    h.finish128()
}

/// Look up the content-specific key of an image from an earlier process.
pub(crate) fn encoded_run_key(base: u128, len: usize, write: &dyn Fn(&mut dyn Write) -> std::io::Result<()>) -> std::io::Result<u128> {
    let mut sink = std::io::sink();
    let mut out = PayloadWriter { out: &mut sink, sum: Sum64::new() };
    write(&mut out)?;
    if out.sum.len != len as u64 { return Err(std::io::Error::other("run store image length")); }
    Ok(run_key(base, len, out.sum.finish()))
}

pub(crate) fn same_image(bytes: &[u8], write: &dyn Fn(&mut dyn Write) -> std::io::Result<()>) -> std::io::Result<bool> {
    let mut cmp = CompareImage { rest: bytes, equal: true };
    write(&mut cmp)?;
    Ok(cmp.equal && cmp.rest.is_empty())
}

/// RunStore::append's outcome
pub enum Appended {
    /// the entry's key and its payload, mapped
    Done(u128, &'static [u8]),
    /// An identical encoded image already in this sink (possibly a full, earlier store).
    Existing(std::sync::Arc<str>, u128, &'static [u8]),
    /// the index is full: use another run store
    Full,
    Failed(std::io::Error),
}

impl RunStore {
    /// A new run store `<prefix>-<16 random hex>.rcs` in `dir` with room for `cap` entries.
    pub fn create(dir: &Path, prefix: &str, cap: u32) -> std::io::Result<RunStore> {
        Self::with_images(dir, prefix, cap, Default::default())
    }

    /// Rollover stores from a single FrontSink. The sink keeps every owner
    /// alive until references can no longer be published.
    pub(crate) fn with_images(dir: &Path, prefix: &str, cap: u32, images: std::sync::Arc<RunImages>) -> std::io::Result<Self> {
        let name = format!("{}-{:016x}.rcs", prefix, crate::pack::nonce());
        let path = dir.join(&name);
        let r = Self::create_at(dir, name, path.clone(), cap, images);
        if let Err(e) = &r {
            write_failed(&path, e);
        }
        r
    }

    fn create_at(dir: &Path, name: String, path: PathBuf, cap: u32, images: std::sync::Arc<RunImages>) -> std::io::Result<RunStore> {
        hold_build(dir);
        // Register this run store in our pass list before the file exists on disk so a concurrent
        // sibling process of the same build never mistakes it for an abandoned orphan.
        note_in_pass(dir, Some(&name));
        let mut o = std::fs::OpenOptions::new();
        o.read(true).write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            o.mode(0o600);
        }
        let file = o.open(&path)?;
        let mut h = Header { active: 0, cap, slots: [Slot::NONE; 2] };
        let start = h.data_start();
        let epoch = epoch(dir);
        h.slots = [Slot { n: 0, end: start, sum: sum64(&[]), tail: start, epoch, epoch_from: start }; 2];
        if let Err(e) = write_at(&file, &h.bytes(), 0) {
            if still_at(&file, &path) { let _ = std::fs::remove_file(&path); }
            return Err(e);
        }
        mark_live(&path, Some(&path), None);
        crate::zone_alloc::kept_with(|| {
            ACTIVE_RUNS.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(Default::default).insert(path.clone());
        });
        Ok(RunStore { name: name.into(), path, file, cap, epoch, images,
            state: relax_session::sync::Mutex::new(RunState { end: start, written: start, ..Default::default() }),
            commit: relax_session::sync::Mutex::new(()) })
    }

    /// Appends a `len`-byte payload streamed by `write` and maps it. Its key: `key` mixed with
    /// the payload's length and checksum (equal payloads, equal keys). Threads append in
    /// parallel: only the range reservation and the index push take the lock.
    pub fn append(&self, key: u128, kind: u32, len: usize, write: &dyn Fn(&mut dyn Write) -> std::io::Result<()>) -> Appended {
        if kind & KIND_LZ4 != 0 { return Appended::Failed(std::io::Error::other("reserved store kind bit")); }
        if u32::try_from(len).is_err() { return Appended::Failed(std::io::Error::other("run store image exceeds u32")); }
        let bucket = self.images.by_input.lock().unwrap_or_else(|e| e.into_inner())
            .entry((key, len)).or_insert_with(|| std::sync::Arc::new(relax_session::sync::Mutex::new(Vec::with_capacity(1)))).clone();
        let mut variants = bucket.lock().unwrap_or_else(|e| e.into_inner());
        if !variants.is_empty() {
            // Large, stable source files can have many byte-distinct parses.
            // Stream the bytes once, independent of how many variants exist.
            let encoded = match encoded_run_key(key, len, write) {
                Ok(key) => key,
                Err(e) => return Appended::Failed(e),
            };
            if let Some(existing) = variants.iter().filter_map(std::sync::Weak::upgrade).find(|image| image.key == encoded) {
                if existing.kind != kind { return Appended::Failed(std::io::Error::other("run image key has another kind")); }
                match same_image(existing.bytes, write) {
                    Ok(true) => return Appended::Existing(existing.store.clone(), encoded, existing.bytes),
                    Ok(false) => return Appended::Failed(std::io::Error::other("run image key collision")),
                    Err(e) => return Appended::Failed(e),
                }
            }
        }
        let off = {
            let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let count = s.index.len() + s.in_flight;
            let off = align8(s.end);
            if count >= self.cap as usize || (commits_whole() && count != 0 && off + len as u64 > WHOLE_RUN_TARGET) {
                return Appended::Full;
            }
            s.end = off + len as u64;
            s.in_flight += 1;
            off
        };
        let r = (|| -> std::io::Result<(u64, Option<crate::pack::Bytes>, &'static [u8])> {
            let s = crate::load_profile::span(profiling(), "run-store-write", "");
            let mut out = PosWriter { file: &self.file, off, len, buf: Vec::with_capacity(64 * 1024), sum: Sum64::new() };
            write(&mut out)?;
            out.flush()?;
            drop(s);
            let _s = crate::load_profile::span(profiling(), "run-store-map", "");
            if out.sum.len != len as u64 {
                return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "run store payload length"));
            }
            let sum = out.sum.finish();
            let (view, bytes) = crate::pack::map_range(&self.file, off, len).ok_or_else(|| std::io::Error::other("cannot map a run store payload"))?;
            Ok((sum, view, bytes))
        })();
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.in_flight -= 1;
        match r {
            Ok((sum, view, bytes)) => {
                let key = run_key(key, len, sum);
                // A content key collision across different inputs must never
                // replace the mapping backing a previously returned slice.
                if s.mapped.contains_key(&key) { return Appended::Failed(std::io::Error::other("run image key collision")); }
                s.index.push(Ix { key, off, len: len as u32, kind, sum });
                s.written = s.written.max(off + len as u64);
                let image = std::sync::Arc::new(RunImage { store: self.name.clone(), key, kind, bytes, _view: view });
                variants.push(std::sync::Arc::downgrade(&image));
                s.mapped.insert(key, image);
                Appended::Done(key, bytes)
            }
            // the reserved range stays a hole: no index entry names it
            Err(e) => {
                write_failed(&self.path, &e);
                Appended::Failed(e)
            }
        }
    }

    /// Makes every payload written so far visible to Store::open: the merged index into the
    /// inactive slot and the header flipped (under the file lock that readers take shared), with
    /// no barrier (`commit_upto`).
    pub fn commit(&self) -> std::io::Result<()> {
        self.commit_upto(usize::MAX)
    }

    /// The payloads written so far (commit_upto's argument for references made now).
    pub fn written(&self) -> usize {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).index.len()
    }

    /// commit, unless the first `n` payloads written are committed already (by a commit that
    /// covered them, perhaps made for another writer meanwhile): one sync covers many writers.
    pub fn commit_upto(&self, n: usize) -> std::io::Result<()> {
        let r = self.commit_as(n);
        if let Err(e) = &r {
            write_failed(&self.path, e);
        }
        r
    }

    /// `commit_upto`. No barrier: a barrier here ran on the cache writer under SPILL_IO (a crate
    /// store's references to these images commit them first: cache.rs append_store), 11.6 s once
    /// on a busy disk while every spill behind it waited. Its payloads are this process's epoch's,
    /// served by later processes of the same boot with no check; one of a later boot checks them
    /// (Store::get_at). The header is read under the lock: another process's seal may have
    /// moved `tail` since.
    fn commit_as(&self, n: usize) -> std::io::Result<()> {
        let _c = self.commit.lock().unwrap_or_else(|e| e.into_inner());
        let (mut ix, end, n, fresh) = {
            let s = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if s.committed >= n.min(s.index.len()) { return Ok(()); }
            // the lowest payload this commit adds: payloads finish out of order, so one may lie
            // below the last commit's end
            let fresh = s.index[s.committed..].iter().map(|e| e.off).min().unwrap_or(s.written);
            (s.index.clone(), s.written, s.index.len(), fresh)
        };
        ix.sort_by_key(|e| e.key);
        ix.dedup_by_key(|e| e.key);
        let ib = encode_index(&ix);
        self.file.lock()?;
        let r = (|| -> std::io::Result<()> {
            let mut now = [0u8; HEADER];
            read_at(&self.file, &mut now, 0)?;
            let was = Header::parse(&now).ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "run store header"))?;
            let next = 1 - was.active;
            let mut h = Header { active: next, cap: self.cap, slots: was.slots };
            let last = was.slots[was.active as usize];
            let (epoch, epoch_from) = last.next_epoch(self.epoch);
            // payloads finish out of order: one this commit adds may lie below the last one's end
            // (both bounds come down to it, and the tail stays at or below where the epoch begins)
            h.slots[next as usize] = Slot { n: ix.len() as u64, end, sum: sum64(&ib), tail: last.tail.min(fresh), epoch, epoch_from: epoch_from.min(fresh) };
            write_at(&self.file, &ib, h.slot_off(next))?;
            write_at(&self.file, &h.bytes(), 0)?;
            Ok(())
        })();
        let _ = self.file.unlock();
        r?;
        self.state.lock().unwrap_or_else(|e| e.into_inner()).committed = n;
        Ok(())
    }

    /// A payload this process appended, by key: its mapping.
    pub fn mapped(&self, key: u128) -> Option<&'static [u8]> {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).mapped.get(&key).map(|image| image.bytes)
    }

}

impl Drop for RunStore {
    fn drop(&mut self) {
        if let Some(active) = ACTIVE_RUNS.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            active.remove(&self.path);
        }
        // Exclusive by ownership. Unlinking the name leaves existing views
        // valid. A store with a published reference must keep its name.
        let state = self.state.get_mut().unwrap_or_else(|e| e.into_inner());
        if state.committed == 0 && still_at(&self.file, &self.path) {
            state.mapped.clear();
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Reclaim a retired front run's uncommitted suffix. A live build holds its
/// lock shared even between commits. Older readers map whole files and release
/// the header lock immediately, so replace the inode instead of shortening a
/// mapping. Returns logical bytes reclaimed, or zero when busy or invalid.
pub fn trim_uncommitted_tail(path: &Path) -> u64 {
    reclaim_retired_run(path, false).unwrap_or(0)
}

/// Removes an unreachable run under the same build and header locks as a tail trim.
pub(crate) fn delete_retired_run(path: &Path) -> bool {
    reclaim_retired_run(path, true).is_some()
}

fn reclaim_retired_run(path: &Path, delete: bool) -> Option<u64> {
    if ACTIVE_RUNS.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|s| s.contains(path)) {
        return None;
    }
    let name = path.file_name()?.to_str()?;
    if !name.starts_with("front_run-") || !name.ends_with(".rcs") || !name_ours(name)
        || !std::fs::symlink_metadata(path).ok()?.is_file() { return None; }
    let dir = path.parent()?;
    let mut f = std::fs::OpenOptions::new().read(true).write(true).open(path).ok()?;
    let mut hb = [0; HEADER];
    read_at(&f, &mut hb, 0).ok()?;
    let build = u64_at(&hb, BUILD_AT);
    if build == 0 { return None; }
    with_build_exclusive(dir, build, || {
        f.try_lock().ok()?;
        if !still_at(&f, path) { return None; }
        read_at(&f, &mut hb, 0).ok()?;
        let h = Header::parse(&hb)?;
        if u64_at(&hb, BUILD_AT) != build { return None; }
        let len = f.metadata().ok()?.len();
        let active = h.slots[h.active as usize];
        if delete || active.n == 0 && h.slots.iter().all(|s| s.n == 0 && s.end == h.data_start() && s.sum == sum64(&[])) {
            std::fs::remove_file(path).ok()?;
            return Some(len);
        }
        if active.n == 0 || active.end >= len || h.slots.iter().any(|s| s.end > active.end || s.n > h.cap as u64) {
            return None;
        }
        slot_index(&mut f, &h, h.active, len)?;
        // Copy both index slots and the committed payloads. Leave unused index
        // capacity sparse, as the original writer does.
        crate::pack::write_atomic_with(dir, name, |out| {
            out.write_all(&hb)?;
            for (at, count) in [(h.slot_off(0), h.slots[0].n * INDEX_ENTRY as u64),
                (h.slot_off(1), h.slots[1].n * INDEX_ENTRY as u64),
                (h.data_start(), active.end - h.data_start())] {
                f.seek(SeekFrom::Start(at))?;
                out.seek(SeekFrom::Start(at))?;
                if std::io::copy(&mut (&mut f).take(count), out)? != count {
                    return Err(std::io::ErrorKind::UnexpectedEof.into());
                }
            }
            out.set_len(active.end)?;
            out.sync_all()
        }).ok()?;
        Some(len - active.end)
    })?
}

/// Buffers small writes; large slices go to the file directly (positioned, no seek).
struct PosWriter<'a> {
    file: &'a std::fs::File,
    off: u64,
    len: usize,
    buf: Vec<u8>,
    sum: Sum64,
}
impl Write for PosWriter<'_> {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        if b.len() as u64 > self.len as u64 - self.sum.len {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "run store payload exceeds its reservation"));
        }
        self.sum.update(b);
        if self.buf.len() + b.len() <= self.buf.capacity() {
            self.buf.extend_from_slice(b);
        } else {
            self.flush()?;
            if b.len() >= self.buf.capacity() {
                write_at(self.file, b, self.off)?;
                self.off += b.len() as u64;
            } else {
                self.buf.extend_from_slice(b);
            }
        }
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        if !self.buf.is_empty() {
            write_at(self.file, &self.buf, self.off)?;
            self.off += self.buf.len() as u64;
            self.buf.clear();
        }
        Ok(())
    }
}

#[cfg(unix)]
fn read_at(file: &std::fs::File, b: &mut [u8], off: u64) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt;
    file.read_exact_at(b, off)
}

#[cfg(not(unix))]
fn read_at(file: &std::fs::File, mut b: &mut [u8], mut off: u64) -> std::io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !b.is_empty() {
        let n = file.seek_read(b, off)?;
        if n == 0 { return Err(std::io::ErrorKind::UnexpectedEof.into()); }
        b = &mut b[n..];
        off += n as u64;
    }
    Ok(())
}

#[cfg(unix)]
fn write_at(file: &std::fs::File, b: &[u8], off: u64) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt;
    file.write_all_at(b, off)
}

#[cfg(not(unix))]
fn write_at(file: &std::fs::File, mut b: &[u8], mut off: u64) -> std::io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !b.is_empty() {
        let n = file.seek_write(b, off)?;
        if n == 0 { return Err(std::io::ErrorKind::WriteZero.into()); }
        b = &b[n..];
        off += n as u64;
    }
    Ok(())
}

/// The Relax build that wrote the store file `p` (its header; 0: written before headers named
/// the build). None: unreadable, not a store, or locked by a writer right now.
/// The store format a file's header names (its magic checked): what a build of another format
/// cannot read (Header::parse). Read without a lock: magic and format are the first bytes a store
/// file is written with and never change; a file that has none yet says None.
pub fn format_of(p: &Path) -> Option<u32> {
    let mut f = std::fs::File::open(p).ok()?;
    let mut b = [0u8; 8];
    f.read_exact(&mut b).ok()?;
    (&b[0..4] == MAGIC).then(|| u32_at(&b, 4))
}

pub fn build_of(p: &Path) -> Option<u64> {
    let mut f = std::fs::File::open(p).ok()?;
    f.try_lock_shared().ok()?;
    let mut hb = [0u8; HEADER];
    let r = f.read_exact(&mut hb).ok().and_then(|_| Header::parse(&hb)).map(|_| u64_at(&hb, BUILD_AT));
    let _ = f.unlock();
    r
}

/// The flights this process leads: (crate set, its lock file, the open lock).
static FLIGHTS: std::sync::Mutex<Vec<(u128, PathBuf, std::fs::File)>> = std::sync::Mutex::new(Vec::new());

/// A first load of crate set `identity` with the stores of `dir` (none of its graphs is
/// stored): one run at a time makes it. The run that finds `<dir>/flight/<32 hex>` free leads:
/// it holds the file locked until it has recorded the set ([`flight_landed`]) or exits (the OS
/// drops the lock with the process, also on a crash). A run that finds it held waits for that,
/// as long as the leader takes, and returns true: the leader's stores are there to restore from,
/// where two runs started together each parsed and recorded the same crates (a leader that ended
/// without recording leaves nothing to restore: the follower then loads on its own). false: this
/// run leads (or no lock file can be made: it loads on its own).
pub fn flight(dir: &Path, identity: u128) -> bool {
    // a set this process leads already: no wait on itself
    if FLIGHTS.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|(id, ..)| *id == identity) { return false; }
    let folder = dir.join("flight");
    if std::fs::create_dir_all(&folder).is_err() { return false; }
    let path = folder.join(format!("{identity:032x}"));
    let Ok(f) = std::fs::OpenOptions::new().create(true).truncate(false).read(true).write(true).open(&path) else { return false };
    if f.try_lock().is_ok() {
        // the file went between the open and the lock: its leader landed
        if !still_at(&f, &path) { return true; }
        FLIGHTS.lock().unwrap_or_else(|e| e.into_inner()).push((identity, path, f));
        return false;
    }
    f.lock().is_ok()
}

/// This process recorded what its flights were for (or will not): their followers go on.
pub fn flight_landed() {
    for (_, path, f) in FLIGHTS.lock().unwrap_or_else(|e| e.into_inner()).drain(..) {
        let _ = std::fs::remove_file(&path);
        let _ = f.unlock();
    }
}

/// Which builds run: every process holds a shared lock on `<cache dir>/live/<build hex>` from
/// the first store it touches in that folder until it exits (the OS drops the lock with the
/// process, also on a crash). retire_build takes a build's lock exclusively, so no process of
/// that build is running while its stores go, and none can start using them meanwhile.
static HELD: relax_session::sync::Mutex<Option<std::collections::HashMap<PathBuf, std::fs::File>>> = relax_session::sync::Mutex::new(None);

fn live_lock(dir: &Path, build: u64) -> PathBuf {
    dir.join("live").join(format!("{build:016x}"))
}

/// Whether the open file `f` still is the file at `p` (retire_build removes a lock file).
fn still_at(f: &std::fs::File, p: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let (Ok(a), Ok(b)) = (f.metadata(), std::fs::metadata(p)) else { return false };
        (a.dev(), a.ino()) == (b.dev(), b.ino())
    }
    #[cfg(windows)]
    {
        fn id(f: &std::fs::File) -> Option<(u32, u32, u32)> {
            use std::os::windows::io::AsRawHandle;
            use makepad_windows_sys::Win32::Foundation::HANDLE;
            use makepad_windows_sys::Win32::Storage::FileSystem::{GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION};
            let mut info = BY_HANDLE_FILE_INFORMATION::default();
            unsafe { GetFileInformationByHandle(HANDLE(f.as_raw_handle()), &mut info) }.ok()?;
            Some((info.dwVolumeSerialNumber, info.nFileIndexHigh, info.nFileIndexLow))
        }
        let Some(opened) = id(f) else { return false };
        std::fs::File::open(p).ok().and_then(|current| id(&current)) == Some(opened)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (f, p);
        true
    }
}

/// Marks this process as a running user of `dir`'s stores of this build (until it exits). A
/// folder it cannot lock in (read-only) is used unmarked.
pub fn hold_build(dir: &Path) {
    let _k = crate::zone_alloc::kept();
    let mut guard = HELD.lock().unwrap_or_else(|e| e.into_inner());
    let held = guard.get_or_insert_with(Default::default);
    if held.contains_key(dir) {
        return;
    }
    let p = live_lock(dir, this_build());
    // a missing store folder is made owner-only, as a run makes its cache folder: made by the
    // create_dir_all below it took the umask's mode, group-writable under umask 002, and the store
    // then refused the folder it had just made (a test's first lookup)
    if !dir.exists() && crate::pack::ensure_private_dir(dir).is_err() {
        return;
    }
    loop {
        if std::fs::create_dir_all(dir.join("live")).is_err() {
            return;
        }
        let Ok(f) = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(&p) else { return };
        if f.lock_shared().is_err() {
            return;
        }
        // a prune that retired this build meanwhile removed the file it held: lock the new one
        if still_at(&f, &p) {
            // stamped when taken: a tool that holds a timed series' builds between its runs
            // (devhub exec.rs hold_series) tells by it which builds a run took
            let _ = f.set_modified(std::time::SystemTime::now());
            held.insert(dir.to_path_buf(), f);
            return;
        }
    }
}

/// The builds with a live lock file in `dir` (running, or ended since the last prune).
pub fn lock_builds(dir: &Path) -> Vec<u64> {
    std::fs::read_dir(dir.join("live")).into_iter().flatten().flatten()
        .filter_map(|e| e.file_name().to_str().filter(|n| n.len() == 16).and_then(|n| u64::from_str_radix(n, 16).ok()))
        .collect()
}

/// Whether a process of `build` is running here (its live lock in `dir` is held).
pub fn build_runs(dir: &Path, build: u64) -> bool {
    let Ok(f) = std::fs::OpenOptions::new().read(true).write(true).open(live_lock(dir, build)) else { return false };
    let held = f.try_lock().is_err();
    let _ = f.unlock();
    held
}

/// Whether *another* process of this build is running in `dir` (excluding this process's own
/// shared lock held in `HELD`). Used so this process can reclaim unreferenced retired `front_run`
/// stores of its own build instead of deadlocking against its own `hold_build` lock.
pub fn other_process_of_this_build_runs(dir: &Path) -> bool {
    let guard = HELD.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(held) = guard.as_ref().and_then(|m| m.get(dir)) {
        #[cfg(unix)]
        {
            if held.try_lock().is_ok() {
                let _ = held.lock_shared();
                return false;
            }
            return true;
        }
        #[cfg(not(unix))]
        {
            let _ = held;
            return true;
        }
    }
    drop(guard);
    build_runs(dir, this_build())
}

/// Runs `f` while holding `dir`'s live lock for `build` exclusively, upgrading this process's own
/// shared lock in place on Unix when `build == this_build()` so a sole running process can safely
/// reclaim retired `front_run` stores of its own build.
fn with_build_exclusive<R>(dir: &Path, build: u64, f: impl FnOnce() -> R) -> Option<R> {
    let lock_path = live_lock(dir, build);
    if build == this_build() {
        let guard = HELD.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(held) = guard.as_ref().and_then(|m| m.get(dir)) {
            #[cfg(unix)]
            {
                held.try_lock().ok()?;
                if !still_at(held, &lock_path) {
                    let _ = held.lock_shared();
                    return None;
                }
                let r = f();
                let _ = held.lock_shared();
                return Some(r);
            }
            #[cfg(not(unix))]
            {
                let _ = held;
                return None;
            }
        }
    }
    std::fs::create_dir_all(dir.join("live")).ok()?;
    let lock = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(&lock_path).ok()?;
    lock.try_lock().ok()?;
    if !still_at(&lock, &lock_path) {
        let _ = lock.unlock();
        return None;
    }
    let r = f();
    let _ = lock.unlock();
    Some(r)
}

/// When no process of `build` is running (its live lock in `dir` is free), runs `retire` under
/// that lock held exclusively, then removes the lock file; false: the build is running.
pub fn retire_build(dir: &Path, build: u64, retire: impl FnOnce()) -> bool {
    let p = live_lock(dir, build);
    let _ = std::fs::create_dir_all(dir.join("live"));
    let Ok(f) = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(&p) else { return false };
    if f.try_lock().is_err() || !still_at(&f, &p) {
        return false;
    }
    retire();
    // holders check the file is still there after locking (hold_build); on Windows an open
    // file's name stays taken until it closes, so the empty lock file stays
    #[cfg(unix)]
    let _ = std::fs::remove_file(&p);
    let _ = f.unlock();
    true
}

/// Passes: the stores a pass touched stay while it runs (cache.rs prune). A pass is one command:
/// a `check -p` command and all its children (RELAX_CHECK_GROUP, the command's pid: the command
/// holds the pass from its first child to its last, hold_pass), else one process. In
/// each store folder a pass uses, `passes/<pass>` lists the stores it touched (a name a line,
/// appended by each of its processes) and `passes/<pass>.held` is held (a shared lock) by each of
/// them until it exits (the OS drops the lock with the process, also on a crash). A record whose
/// lock nobody holds is of a pass that ended: the next prune removes it.
static PASSES: relax_session::sync::Mutex<Option<std::collections::HashMap<PathBuf, Option<(std::fs::File, std::fs::File)>>>> = relax_session::sync::Mutex::new(None);

/// This process's pass: RELAX_CHECK_GROUP (set by a `check -p` command for its children), else
/// this process's pid.
pub fn pass_token() -> String {
    std::env::var("RELAX_CHECK_GROUP").ok()
        .filter(|g| !g.is_empty() && g.len() <= 64 && g.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.'))
        .unwrap_or_else(|| std::process::id().to_string())
}

/// Holds this process's pass in store folder `dir` (until it exits) and appends `name` to the
/// stores its record lists. The pass's first process (the command: its own pid is the pass)
/// starts the list empty. A folder it cannot write is used unrecorded.
fn note_in_pass(dir: &Path, name: Option<&str>) {
    note_in_pass_batch(dir, name.as_slice());
}

/// Append whole filename lines in each write so processes sharing the pass can interleave.
fn note_in_pass_batch(dir: &Path, names: &[&str]) {
    const PASS_WRITE_CHUNK: usize = 4096;
    let _k = crate::zone_alloc::kept();
    let mut guard = PASSES.lock().unwrap_or_else(|e| e.into_inner());
    let held = guard.get_or_insert_with(Default::default);
    if !held.contains_key(dir) {
        // None: the folder takes no record (read-only), tried once
        held.insert(dir.to_path_buf(), open_pass(dir));
    }
    if let Some(Some((_, list))) = held.get(dir) {
        let mut buf = Vec::new();
        for name in names {
            if !buf.is_empty() && buf.len() + name.len() + 1 > PASS_WRITE_CHUNK {
                let _ = (&*list).write_all(&buf);
                buf.clear();
            }
            buf.extend_from_slice(name.as_bytes());
            buf.push(b'\n');
        }
        if !buf.is_empty() { let _ = (&*list).write_all(&buf); }
    }
}

/// The pass record of this process's pass in `dir`: its held lock and its list (opened to append).
fn open_pass(dir: &Path) -> Option<(std::fs::File, std::fs::File)> {
    let token = pass_token();
    let passes = dir.join("passes");
    let held = passes.join(format!("{token}.held"));
    if !dir.exists() && crate::pack::ensure_private_dir(dir).is_err() {
        return None;
    }
    let lock = loop {
        std::fs::create_dir_all(&passes).ok()?;
        let f = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(&held).ok()?;
        f.lock_shared().ok()?;
        // a prune that found the pass ended removed the file between the open and the lock
        if still_at(&f, &held) {
            break f;
        }
    };
    let first = token == std::process::id().to_string();
    let list = std::fs::OpenOptions::new().read(true).append(true).create(true).open(passes.join(&token)).ok()?;
    if first {
        let _ = list.set_len(0);
    }
    Some((lock, list))
}

/// Holds this process's pass in store folder `dir` before any store there is touched: a `check
/// -p` command, whose children use the stores, holds their pass from the first to the last.
pub fn hold_pass(dir: &Path) {
    note_in_pass(dir, None);
}

/// The lists of the running passes of store folder `dir` (pass_lists reads them); the records of
/// passes that ended go. A process that is its pass alone is left out: what it touched is its
/// live set (prune's `live`).
pub fn running_passes(dir: &Path) -> Vec<PathBuf> {
    let passes = dir.join("passes");
    let me = std::process::id().to_string();
    let alone = pass_token() == me;
    let mut lists = Vec::new();
    for e in std::fs::read_dir(&passes).into_iter().flatten().flatten() {
        let n = e.file_name().to_string_lossy().into_owned();
        let Some(token) = n.strip_suffix(".held") else { continue };
        if alone && token == me {
            continue;
        }
        let (held, list) = (passes.join(&n), passes.join(token));
        let Ok(f) = std::fs::OpenOptions::new().read(true).write(true).open(&held) else { continue };
        if f.try_lock().is_ok() {
            // ended: no process of it holds the record (one starting now finds the file gone
            // and makes it again: open_pass)
            let _ = std::fs::remove_file(&list);
            let _ = std::fs::remove_file(&held);
            let _ = f.unlock();
            continue;
        }
        lists.push(list);
    }
    lists
}

/// The store names the pass lists `lists` (running_passes) hold.
pub fn pass_lists(lists: &[PathBuf]) -> std::collections::HashSet<String> {
    lists.iter().flat_map(|l| std::fs::read_to_string(l).unwrap_or_default().lines().map(str::to_string).collect::<Vec<_>>()).collect()
}

/// The programs this process runs (each one's root crate identity, cache.rs open) with the
/// store each of their roles uses (role -> store file name: a crate's front or code store, the
/// program's graph stores): their store sets (cache.rs write_sets).
static PROGRAMS: relax_session::sync::Mutex<Option<std::collections::BTreeMap<u64, std::collections::BTreeMap<String, String>>>> = relax_session::sync::Mutex::new(None);

/// Records the stores program `key` uses, by role (a later call for the same program, after a
/// live edit, replaces them).
pub fn note_program(key: u64, roles: &std::collections::BTreeMap<String, String>) {
    // process state: copied on the kept heap
    let _k = crate::zone_alloc::kept();
    let roles: std::collections::BTreeMap<String, String> = roles.iter().map(|(r, n)| (r.as_str().to_owned(), n.as_str().to_owned())).collect();
    PROGRAMS.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(Default::default).insert(key, roles);
}

/// The programs this process runs, with their stores by role.
pub fn programs() -> Vec<(u64, std::collections::BTreeMap<String, String>)> {
    PROGRAMS.lock().unwrap_or_else(|e| e.into_inner()).iter().flatten().map(|(k, v)| (*k, v.clone())).collect()
}

/// The payloads of the entries of `kind` in the store file `p`, read (not mapped, and not marking
/// the store as used by this run); None when it is unreadable or locked by a writer right now.
pub fn peek(p: &Path, kind: u32) -> Option<Vec<Vec<u8>>> {
    let mut f = std::fs::File::open(p).ok()?;
    f.try_lock_shared().ok()?;
    let r = (|| -> Option<Vec<Vec<u8>>> {
        let mut hb = [0u8; HEADER];
        f.read_exact(&mut hb).ok()?;
        let h = Header::parse(&hb)?;
        let len = f.metadata().ok()?.len();
        let (k, ix) = usable_slot(&mut f, &h, len)?;
        let end = h.slots[k as usize].end;
        let mut out = Vec::new();
        for e in ix.into_iter().filter(|e| e.logical_kind() == kind && e.off.checked_add(e.len as u64).is_some_and(|x| x <= end)) {
            if let Some(b) = read_payload(&mut f, &e).ok()? { out.push(b); }
        }
        Some(out)
    })();
    let _ = f.unlock();
    r
}

/// Test only: rewrites `p`'s header as if `build` had written it.
#[cfg(test)]
pub fn set_build_for_test(p: &Path, build: u64) {
    let mut b = std::fs::read(p).unwrap();
    b[BUILD_AT..BUILD_AT + 8].copy_from_slice(&build.to_le_bytes());
    let s = sum64(&b[..HEADER - 8]);
    b[HEADER - 8..HEADER].copy_from_slice(&s.to_le_bytes());
    std::fs::write(p, b).unwrap();
}

/// A store file name this cache writes: `<crate name>-<16 hex>.rcs` (crate names: letters,
/// digits, `_`), with or without a generation suffix (`.<g>`). The dot in
/// `code.run` reserves a family that cannot be a Rust crate name.
pub fn name_ours(n: &str) -> bool {
    let Some(stem) = split_gen(n).0.strip_suffix(".rcs") else { return false };
    let Some((c, h)) = stem.rsplit_once('-') else { return false };
    let family = c == "code.run" || !c.is_empty() && c.len() <= 128 && c.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
    family && h.len() == 16 && h.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Deletes one store file after checking it is one: a regular file with our name whose header
/// carries the store magic. Hold its header lock through unlink so a busy writer or a
/// replacement that won the race to this name keeps its file.
pub fn delete_checked(p: &Path) -> bool {
    if !p.file_name().is_some_and(|n| name_ours(&n.to_string_lossy())) || !std::fs::symlink_metadata(p).is_ok_and(|m| m.is_file()) {
        return false;
    }
    // A concurrent prune can have taken its live set before this writer
    // reserved an immutable name, then scanned the directory after its put.
    if p.file_name().and_then(|n| n.to_str()).is_some_and(is_code_run)
        && (LIVE.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|s| s.contains(p))
            || OPEN_FILES.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|m| m.contains_key(p))) {
        return false;
    }
    let Ok(mut f) = std::fs::File::open(p) else { return false };
    let mut magic = [0; 4];
    f.try_lock().is_ok() && f.read_exact(&mut magic).is_ok() && &magic == MAGIC && still_at(&f, p) && std::fs::remove_file(p).is_ok()
}

/// Summary returned by [`prune_to_budget`] and [`prune_non_live`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PruneReport {
    pub bytes_before: u64,
    pub bytes_after: u64,
    pub files_removed: usize,
    pub stale_generations_removed: usize,
    pub other_build_removed: usize,
    pub lru_removed: usize,
    pub unit_graphs_removed: usize,
}

// A generation-zero name may already be unlinked while a newer generation remains live.
fn canonical_store_path(p: &Path) -> Option<PathBuf> {
    Some(std::fs::canonicalize(p.parent()?).ok()?.join(p.file_name()?))
}

/// Prune superseded, other-build, then least-recently-used stores. Keep mapped files and
/// active runs in every pass, and the newest generation of every store in the live boot set.
pub fn prune_to_budget(dir: &Path, max_bytes: u64) -> PruneReport {
    prune_dir(dir, max_bytes, false)
}

/// Prune all non-live stores (`.rcs`, `front_graph-*`, `collected_graph-*`) and superseded
/// `unit-graph-*` files outside the active boot set, while keeping open/mapped files, active runs,
/// the newest generation of every live store, and active unit-graph files intact.
pub fn prune_non_live(dir: &Path) -> PruneReport {
    prune_dir(dir, 0, true)
}

fn prune_dir(dir: &Path, max_bytes: u64, evict_all_non_live: bool) -> PruneReport {
    use relax_base::unit_cache::{is_unit_graph_file, is_unit_graph_tmp, live_unit_graph_files};

    struct Entry {
        path: PathBuf,
        base: PathBuf,
        gen_num: u32,
        len: u64,
        mtime: std::time::SystemTime,
    }

    let mut scan_dirs = Vec::new();
    if dir.is_dir() {
        scan_dirs.push(dir.to_path_buf());
    }
    let nested = dir.join("cache");
    if nested.is_dir() {
        scan_dirs.push(nested);
    }

    let mut files: Vec<Entry> = Vec::new();
    let mut unit_graphs: Vec<(PathBuf, u64)> = Vec::new();
    let mut unit_graph_tmps: Vec<(PathBuf, u64, std::time::SystemTime)> = Vec::new();
    let mut seen_paths = std::collections::HashSet::new();
    for d in &scan_dirs {
        let Ok(rd) = std::fs::read_dir(d) else { continue };
        for ent in rd.flatten() {
            let p = ent.path();
            if !seen_paths.insert(p.clone()) {
                continue;
            }
            let Ok(name) = ent.file_name().into_string() else { continue };
            let is_store = name_ours(&name);
            let is_ug = !is_store && is_unit_graph_file(&name);
            let is_ug_tmp = !is_store && !is_ug && is_unit_graph_tmp(&name);
            if !is_store && !is_ug && !is_ug_tmp {
                continue;
            }
            let Ok(meta) = std::fs::symlink_metadata(&p) else { continue };
            if !meta.file_type().is_file() {
                continue;
            }
            let mtime = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
            if is_store {
                let (base_name, gen_num) = split_gen(&name);
                let base = d.join(base_name);
                files.push(Entry { path: p, base, gen_num, len: meta.len(), mtime });
            } else if is_ug {
                unit_graphs.push((p, meta.len()));
            } else {
                unit_graph_tmps.push((p, meta.len(), mtime));
            }
        }
    }

    let bytes_before: u64 = files.iter().map(|e| e.len).sum::<u64>()
        + unit_graphs.iter().map(|(_, len)| *len).sum::<u64>()
        + unit_graph_tmps.iter().map(|(_, len, _)| *len).sum::<u64>();
    let mut report = PruneReport { bytes_before, bytes_after: bytes_before, ..Default::default() };
    if files.is_empty() && unit_graphs.is_empty() && unit_graph_tmps.is_empty() {
        return report;
    }

    let with_aliases = |mut paths: std::collections::HashSet<PathBuf>| {
        let canonical: Vec<_> = paths.iter().filter_map(|p| canonical_store_path(p)).collect();
        paths.extend(canonical);
        paths
    };
    let open = with_aliases(open_files());
    let live_bases = with_aliases(live());
    let live_unit_graphs = with_aliases(live_unit_graph_files());
    let mut runs = ACTIVE_RUNS.lock().unwrap_or_else(|e| e.into_inner()).clone().unwrap_or_default();
    let bases: Vec<_> = runs.iter().map(|p| base_path(p)).collect();
    runs.extend(bases);
    let active = with_aliases(runs);
    // Canonicalize each scanned directory once, including when a later pass unlinks gen 0.
    let dirs: std::collections::HashMap<_, _> = scan_dirs.iter().filter_map(|d|
        Some((d.as_path(), std::fs::canonicalize(d).ok()?))).collect();
    let contains = |paths: &std::collections::HashSet<PathBuf>, p: &Path| {
        paths.contains(p) || p.parent().and_then(|d| dirs.get(d)).zip(p.file_name())
            .is_some_and(|(d, name)| paths.contains(&d.join(name)))
    };
    let pinned = |e: &Entry| contains(&open, &e.path) || contains(&active, &e.path);
    let protected = |e: &Entry| pinned(e) || contains(&live_bases, &e.base);

    // Pass 1: a live base alone does not pin its superseded generations.
    let mut newest: std::collections::HashMap<PathBuf, u32> = std::collections::HashMap::new();
    for e in &files {
        let slot = newest.entry(e.base.clone()).or_insert(0);
        *slot = (*slot).max(e.gen_num);
    }
    files.retain(|e| {
        if e.gen_num < newest[&e.base] && !pinned(e) && delete_checked(&e.path) {
            report.bytes_after = report.bytes_after.saturating_sub(e.len);
            report.files_removed += 1;
            report.stale_generations_removed += 1;
            return false;
        }
        true
    });

    // Pass 1b: remove orphaned unit-graph temps and superseded unit-graph cache files.
    let now = std::time::SystemTime::now();
    for (p, len, mtime) in unit_graph_tmps {
        let stale_tmp = evict_all_non_live
            || now.duration_since(mtime).unwrap_or_default() >= std::time::Duration::from_secs(3600);
        if stale_tmp && std::fs::symlink_metadata(&p).is_ok_and(|m| m.is_file()) && std::fs::remove_file(&p).is_ok() {
            report.bytes_after = report.bytes_after.saturating_sub(len);
            report.files_removed += 1;
            report.unit_graphs_removed += 1;
        }
    }
    if evict_all_non_live || !live_unit_graphs.is_empty() {
        for (p, len) in unit_graphs {
            if !contains(&live_unit_graphs, &p)
                && std::fs::symlink_metadata(&p).is_ok_and(|m| m.is_file())
                && std::fs::remove_file(&p).is_ok()
            {
                report.bytes_after = report.bytes_after.saturating_sub(len);
                report.files_removed += 1;
                report.unit_graphs_removed += 1;
            }
        }
    }

    // Pass 2: remove other-build / older-format `.rcs` files first (oldest first).
    files.sort_by(|a, b| a.mtime.cmp(&b.mtime).then_with(|| a.path.cmp(&b.path)));
    let me = this_build();
    files.retain(|e| {
        if protected(e) {
            return true;
        }
        let other_build = match build_of(&e.path) {
            Some(b) => b != me,
            None => format_of(&e.path).is_some_and(|f| f != FORMAT),
        };
        if other_build && delete_checked(&e.path) {
            report.bytes_after = report.bytes_after.saturating_sub(e.len);
            report.files_removed += 1;
            report.other_build_removed += 1;
            return false;
        }
        true
    });

    // Pass 3: remove non-live current-build `.rcs` files (all on commit-change prune, else LRU to budget).
    if evict_all_non_live || report.bytes_after > max_bytes {
        files.retain(|e| {
            if (!evict_all_non_live && report.bytes_after <= max_bytes) || protected(e) {
                return true;
            }
            if delete_checked(&e.path) {
                report.bytes_after = report.bytes_after.saturating_sub(e.len);
                report.files_removed += 1;
                report.lru_removed += 1;
                return false;
            }
            true
        });
    }

    if report.files_removed > 0 {
        let mut guard = GENS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((gens, listed)) = guard.as_mut() {
            for d in &scan_dirs {
                gens.retain(|k, _| k.parent() != Some(d.as_path()));
                listed.remove(d);
            }
        }
    }

    report
}

/// Probe whether store `p` (written by `this_build()`) contains a valid
/// uncompressed entry of `expected_kind` whose payload starts with `expected_prefix`.
pub(crate) fn has_entry_with_header(p: &Path, expected_kind: u32, expected_prefix: &[u8]) -> bool {
    let Ok(mut f) = std::fs::File::open(p) else { return false };
    let Ok(()) = f.lock_shared() else { return false };
    let found = (|| {
        let mut hb = [0u8; HEADER];
        f.read_exact(&mut hb).ok()?;
        let h = Header::parse(&hb)?;
        if u64_at(&hb, BUILD_AT) != this_build() {
            return Some(false);
        }
        let len = f.metadata().ok()?.len();
        let (k, ix) = usable_slot(&mut f, &h, len)?;
        let end = h.slots[k as usize].end;
        let mut head = vec![0u8; expected_prefix.len()];
        for e in ix {
            if e.kind == expected_kind && e.in_run() {
                let path = code_run_path(p.parent()?, e.off);
                let Some(run) = Store::open_file(&path, false, None).filter(|r| r.build == this_build()) else { continue };
                if run.row_of(&e).and_then(|i| run.get_unchecked_at(i, e.key))
                    .is_some_and(|(_, p)| p.starts_with(expected_prefix)) { return Some(true); }
                continue;
            }
            if e.kind == expected_kind
                && (e.len as usize) >= expected_prefix.len()
                && e.off.checked_add(e.len as u64).is_some_and(|x| x <= end)
            {
                f.seek(SeekFrom::Start(e.off)).ok()?;
                f.read_exact(&mut head).ok()?;
                if head.as_slice() == expected_prefix {
                    return Some(true);
                }
            }
        }
        Some(false)
    })()
    .unwrap_or(false);
    let _ = f.unlock();
    found
}

/// Tests: the payload reads this thread made since the last call (payload_matches,
/// Store::verify_at).
#[cfg(test)]
pub(crate) fn payload_reads() -> u32 {
    tests::PAYLOAD_READS.with(|r| r.replace(0))
}

/// Tests: every store this process opens or writes is taken to be of the epoch `e` (0: the
/// real one); a test that sets it runs in a process of its own.
#[cfg(test)]
pub(crate) fn set_epoch(e: u64) {
    tests::EPOCH.store(e, Ordering::SeqCst);
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Only a mount that no other of this boot can be taken for has an identity.
    #[test]
    fn a_mount_instance_is_unique_in_its_boot() {
        let booted = "22 29 0:20 / /proc rw - proc proc rw\n29 1 8:2 / / rw,relatime shared:1 - ext4 /dev/sda2 rw\n";
        assert_eq!(booted_root(booted), Some(29));
        assert_eq!(booted_root(&format!("{booted}40 29 8:2 /srv /cache/slabs rw - ext4 /dev/sda2 rw\n")), Some(29), "not the id of a bind mount of its device");
        assert_eq!(booted_root("812 700 0:52 / / rw - overlay overlay rw\n"), None, "a container's");
        assert_eq!(booted_root("22 29 0:20 / /proc rw - proc proc rw\n"), None, "a chroot's: no mount at its root");
        assert_eq!(booted_root(&format!("{booted}40 29 8:3 / / rw - ext4 /dev/sda3 rw\n")), None, "another over it");
        assert_eq!(mount_instance(Path::new("/no/such/folder")), None);
        #[cfg(target_os = "macos")]
        assert!(mount_instance(Path::new("/")).is_some());
        #[cfg(target_os = "macos")]
        assert_eq!(mount_instance(Path::new("/dev")), None, "a device folder is no system volume");
        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        {
            let id = |dir: &str, kind| mount_id(Path::new(dir), kind);
            assert_eq!(mount_instance(Path::new("/proc")).is_some(), id("/proc", STATX_MNT_ID_UNIQUE).is_some(), "/proc is no system volume");
            assert!(!on_system_volume(Path::new("/proc")));
            for kind in [STATX_MNT_ID, STATX_MNT_ID_UNIQUE] {
                if let Some(root) = id("/", kind) { assert_ne!(id("/proc", kind), Some(root)); }
            }
            let mounts = std::fs::read_to_string("/proc/self/mountinfo").unwrap();
            if let (Some(root), Some(at)) = (booted_root(&mounts), id("/", STATX_MNT_ID)) { assert_eq!(root, at); }
        }
    }

    pub(crate) static COMMITS_WHOLE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    /// Simulate a whole-file store in an isolated test, including its pool workers.
    pub(crate) fn whole_file_commits() -> impl Drop {
        struct Reset(bool);
        impl Drop for Reset {
            fn drop(&mut self) { COMMITS_WHOLE.store(self.0, Ordering::SeqCst); }
        }
        Reset(COMMITS_WHOLE.swap(true, Ordering::SeqCst))
    }

    pub(crate) fn first_read_checks() -> u64 { CHECKS.n.load(Ordering::Relaxed) }

    #[test]
    fn whole_file_replacements_preserve_held_readers_and_bound_disk_use() {
        isolated_test!(whole_file_replacements_preserve_held_readers_and_bound_disk_use);
        let _whole = whole_file_commits();
        let dir = tmpdir("whole-replace");
        let p = dir.join("app-0000000000000001.rcs");
        let entry = |key, b| NewEntry { key, kind: 1, payload: vec![b; 16384] };
        append(&p, vec![entry(1, 1), entry(2, 2)], false).unwrap();
        let numbered = gen_path(&p, 3);
        std::fs::rename(&p, &numbered).unwrap();
        let first = Store::open(&p).unwrap();
        let held = std::fs::File::open(&numbered).unwrap();
        let old_index = Box::leak(first.index.to_vec().into_boxed_slice());
        let old_len = first.file_len();
        for b in 3..12 {
            append(&p, vec![entry(1, b)], false).unwrap();
            let next = Store::open(&p).unwrap();
            assert_eq!(next.get_checked(1).unwrap().1.as_ref(), &[b; 16384]);
            assert_eq!(next.get_checked(2).unwrap().1.as_ref(), &[2; 16384]);
            assert_eq!(next.file_len(), old_len, "only live bytes are retained");
            assert_eq!(current(&p), numbered);
            assert!(!gen_path(&p, 4).exists());
        }
        assert_eq!(first.get_checked(1).unwrap().1.as_ref(), &[1; 16384]);
        assert!(Store::open_certified(&p, old_index, first.generation).is_none());
        let old = map_store(&numbered, &held, old_len).unwrap();
        assert_eq!(&old[..], &first.data[..], "mapping follows the descriptor across rename");

        let before = std::fs::read(&numbered).unwrap();
        let invalid = NewEntry { key: 1, kind: KIND_LZ4, payload: vec![0] };
        assert!(append(&p, vec![entry(0, 3), invalid], false).is_err());
        assert_eq!(std::fs::read(&numbered).unwrap(), before);
        assert!(std::fs::read_dir(&dir).unwrap().flatten().all(|e| !e.file_name().to_string_lossy().starts_with(".tmp-")));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn whole_file_merge_reads_interleaved_rows_across_buffers() {
        isolated_test!(whole_file_merge_reads_interleaved_rows_across_buffers);
        let _whole = whole_file_commits();
        let dir = tmpdir("whole-buffered");
        let p = dir.join("app-0000000000000001.rcs");
        let entry = |key, b| NewEntry { key, kind: 1, payload: vec![b; 3003 + key as usize] };
        append(&p, (0..64).step_by(2).map(|k| entry(k, k as u8)).collect(), false).unwrap();
        append(&p, (1..64).step_by(2).map(|k| entry(k, k as u8)).collect(), false).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o400)).unwrap();
        }
        append(&p, vec![entry(8, 77)], false).unwrap();
        let merged = Store::open(&p).unwrap();
        assert_eq!(merged.index.len(), 64);
        for k in 0..64 {
            let b = if k == 8 { 77 } else { k as u8 };
            assert_eq!(merged.get_checked(k).unwrap().1, entry(k, b).payload.as_slice());
        }
        drop(merged);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn whole_file_pc_rows_keep_only_their_immutable_leaf() {
        isolated_test!(whole_file_pc_rows_keep_only_their_immutable_leaf);
        use std::sync::Arc;
        let _whole = whole_file_commits();
        let dir = tmpdir("pc-leaf");
        let p = dir.join("app-0000000000000001.rcs");
        let rows = |byte| vec![
            NewEntry { key: 1, kind: KIND_PC, payload: vec![byte; 512] },
            NewEntry { key: 2, kind: crate::cache::KIND_CODE, payload: vec![byte; 64] },
            NewEntry { key: 3, kind: KIND_PC, payload: vec![byte; 512] },
        ];
        append(&p, rows(7), false).unwrap();
        let parent = Arc::new(Store::open(&p).unwrap());
        let weak = Arc::downgrade(&parent);
        assert_eq!(parent.runs.len(), 1);
        assert!(!parent.index[1].in_run());
        assert!(parent.pc_mapping(1, 511).is_none());
        assert!(parent.pc_mapping(2, 64).is_none());
        payload_reads();
        let (held, bytes) = parent.pc_mapping(1, 512).unwrap();
        let old_ptr = bytes.as_ptr();
        assert_eq!(payload_reads(), 0);
        assert!(Arc::ptr_eq(&held, &parent.pc_mapping(3, 512).unwrap().0));
        assert!(held.runs.is_empty() && held.index.iter().all(|e| e.kind == KIND_PC));
        assert_eq!(held.file_len(), (HEADER + 4 * INDEX_ENTRY + 1024) as u64);
        drop(parent);
        assert!(weak.upgrade().is_none());

        append(&p, rows(9), false).unwrap();
        let current = Arc::new(Store::open(&p).unwrap());
        prune_non_live(&dir);
        let (new, bytes) = current.pc_mapping(1, 512).unwrap();
        assert_ne!(new.path, held.path);
        assert_eq!(bytes, &[9; 512]);
        let old = held.get_mapped_checked(1).unwrap().1;
        assert_eq!(old.as_ptr(), old_ptr);
        assert_eq!(old, &[7; 512]);
        let path = held.path.clone();
        drop(held);
        prune_non_live(&dir);
        assert!(!path.exists() && new.path.exists());
        drop((new, current));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(not(all(feature = "makepados", makepad_os)))]
    #[test]
    fn desktop_pc_rows_group_and_import_into_whole_file_store() {
        isolated_test!(desktop_pc_rows_group_and_import_into_whole_file_store);
        use std::sync::Arc;
        let dir = tmpdir("pc-inline");
        let p = dir.join("app-0000000000000001.rcs");
        let row = |key| NewEntry { key, kind: if key % 2 == 0 { KIND_PC } else { crate::cache::KIND_CODE }, payload: vec![key as u8; 32] };
        append(&p, (0..4).map(row).collect(), false).unwrap();
        append(&p, (4..8).map(row).collect(), false).unwrap();
        let desktop = Arc::new(Store::open(&p).unwrap());
        assert_eq!(desktop.index[6].off - desktop.index[4].off, 32);
        assert!(Arc::ptr_eq(&desktop, &desktop.pc_mapping(6, 32).unwrap().0));
        drop(desktop);
        // Force a rewrite with both retained and new maps.
        append(&p, (8..=u128::from(MIN_CAP)).map(row).collect(), false).unwrap();
        let desktop = Store::open(&p).unwrap();
        let offsets: Vec<_> = desktop.index.iter().filter(|e| e.kind == KIND_PC).map(|e| e.off).collect();
        assert!(offsets.windows(2).all(|w| w[1] == w[0] + 32));
        drop(desktop);

        let _whole = whole_file_commits();
        let imported = Arc::new(Store::open(&p).unwrap());
        assert!(imported.pc_mapping(6, 32).is_none(), "copy an imported inline map after checking it");
        assert_eq!(imported.get_mapped_checked(6), Some((KIND_PC, &[6; 32][..])));
        drop(imported);
        append(&p, vec![row(1)], false).unwrap();
        let migrated = Arc::new(Store::open(&p).unwrap());
        assert_eq!(migrated.pc_mapping(6, 32).unwrap().1, &[6; 32]);
        drop(migrated);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn whole_file_code_runs_compact_without_invalidating_held_readers() {
        isolated_test!(whole_file_code_runs_compact_without_invalidating_held_readers);
        let _whole = whole_file_commits();
        let dir = tmpdir("whole-code-compact");
        let p = dir.join("app-0000000000000001.rcs");
        let entry = |key, kind, n| NewEntry { key, kind, payload: vec![key as u8; n] };
        use crate::cache::{KIND_CODE, KIND_LEDGER, KIND_MANIFEST};
        append(&p, vec![entry(1, KIND_CODE, 4096), entry(2, KIND_MANIFEST, 6 << 20),
            entry(3, KIND_MANIFEST, 3 << 20), entry(4, KIND_LEDGER, 24)], false).unwrap();
        let first = Store::open(&p).unwrap();
        assert_eq!(first.runs.len(), 1);
        let run = first.runs.values().next().unwrap();
        assert!(run.file_len() < CODE_RUN_TARGET && first.file_len() < 4 << 20);
        assert!(!first.index[3].in_run(), "the ledger stays in the parent");
        let old_path = run.path.clone();
        let mut scratch = Vec::new();
        assert_eq!(first.checked_code_at(0, 1, &mut scratch).unwrap(), &[1; 4096]);
        append(&p, vec![entry(5, KIND_CODE, 512)], false).unwrap();
        let second = Store::open_reusing(&p, Some(&first)).unwrap();
        assert_eq!(second.runs[&first.index[0].off].path, old_path);
        #[cfg(unix)]
        assert!(std::sync::Arc::ptr_eq(&second.runs[&first.index[0].off], run));
        assert_eq!(second.get_payload_checked(5).unwrap().1.as_ref(), &[5; 512]);
        drop(second);

        // Only a compressed code row remains in the first run. Compact it to
        // a new name, keeping the old mapping through an aggressive prune.
        append(&p, vec![entry(2, KIND_REMOVED, 0)], false).unwrap();
        let compact = Store::open(&p).unwrap();
        assert!(compact.get(2).is_none());
        let new_run = compact.runs.values().next().unwrap();
        assert!(new_run.file_len() < 64 << 10);
        assert_ne!(new_run.path, old_path);
        assert_eq!(compact.checked_code_at(0, 1, &mut scratch).unwrap(), &[1; 4096]);
        prune_non_live(&dir);
        assert!(old_path.exists());
        assert_eq!(first.get_mapped_checked(2).unwrap().1.len(), 6 << 20);
        drop(first);
        prune_non_live(&dir);
        assert!(!old_path.exists() && new_run.path.exists());
        drop(compact);

        append(&p, vec![entry(9, KIND_CODE, 64)], true).unwrap();
        prune_non_live(&dir);
        let reset = Store::open(&p).unwrap();
        assert_eq!(reset.index.len(), 1);
        assert_eq!(reset.get_payload_checked(9).unwrap().1.as_ref(), &[9; 64]);
        assert!(stores_with_prefix(&dir, "code.run-").is_empty());
        drop(reset);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn whole_file_code_runs_oversized_missing_and_corrupt_rows() {
        isolated_test!(whole_file_code_runs_oversized_missing_and_corrupt_rows);
        let _whole = whole_file_commits();
        let dir = tmpdir("whole-code-large");
        let p = dir.join("app-0000000000000002.rcs");
        let large = CODE_RUN_TARGET as usize + 1;
        let big = NewEntry { key: 1, kind: crate::cache::KIND_MANIFEST, payload: vec![7; large] };
        let small = NewEntry { key: 2, kind: crate::cache::KIND_CODE, payload: vec![8; 64] };
        append(&p, vec![big, small], false).unwrap();
        let st = Store::open(&p).unwrap();
        let run = st.runs.values().next().unwrap();
        assert_eq!(run.index.len(), 1);
        assert!(run.file_len() > CODE_RUN_TARGET && st.file_len() < 64 << 10);
        assert_eq!(st.get_mapped_checked(1).unwrap().1.len(), large);
        let (path, off) = (run.path.clone(), run.index[0].off);
        drop(st);
        assert!(has_entry_with_header(&p, crate::cache::KIND_MANIFEST, &[7; 8]));
        let mut f = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        f.seek(SeekFrom::Start(off + large as u64 - 1)).unwrap();
        f.write_all(&[0]).unwrap();
        drop(f);
        let corrupt = Store::open(&p).unwrap();
        assert!(corrupt.get(1).is_none() && corrupt.get_mapped_checked(1).is_none());
        drop(corrupt);
        std::fs::remove_file(&path).unwrap();
        let missing = Store::open(&p).unwrap();
        assert!(!missing.has_entry(1, crate::cache::KIND_MANIFEST));
        assert!(!missing.is_active_slot());
        assert_eq!(missing.get_checked(2).unwrap().1, &[8; 64]);
        assert!(!has_entry_with_header(&p, crate::cache::KIND_MANIFEST, &[7; 8]));
        drop(missing);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn whole_file_run_rolls_over_by_bytes_but_accepts_large_images() {
        isolated_test!(whole_file_run_rolls_over_by_bytes_but_accepts_large_images);
        let _whole = whole_file_commits();
        let dir = tmpdir("whole-roll");
        let run = RunStore::create(&dir, "front_run", 32).unwrap();
        let large = WHOLE_RUN_TARGET as usize + 1;
        // An empty run offers even an oversized record to the writer. Interrupt
        // before filling it so the test stays small.
        assert!(matches!(run.append(1, 6, large, &|_| Err(std::io::Error::other("cut"))), Appended::Failed(_)));
        let run = RunStore::create(&dir, "front_run", 32).unwrap();
        assert!(matches!(run.append(2, 6, 3, &|out| out.write_all(b"old")), Appended::Done(..)));
        assert!(matches!(run.append(3, 6, large, &|_| panic!("must roll over first")), Appended::Full));
        run.commit().unwrap();
        assert_eq!(Store::open(&run.path).unwrap().index.len(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn whole_file_checksum_single_worker() {
        isolated_test!(whole_file_checksum_single_worker);
        assert_eq!(checksum_workers((1 << 20) - 1, 4), 1);
        if !cfg!(all(feature = "makepados", makepad_os)) {
            assert_eq!(checksum_workers(1 << 20, 4), 4);
        }
        let _whole = whole_file_commits();
        assert_eq!(checksum_workers(1 << 20, 4), 1);
    }

    thread_local! {
        /// The payload reads this thread made (payload_matches, Store::verify_at)
        pub(super) static PAYLOAD_READS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
        pub(super) static DECOMPRESSIONS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    }

    /// The epoch every store of this process is taken to be of (`set_epoch`; 0: the real one).
    pub(super) static EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rcs-test-{}-{}", tag, std::process::id()));
        let _ = std::fs::create_dir_all(&d);
        d
    }

    #[test]
    fn store_has_entry_matches_get_checked() {
        let dir = tmpdir("has-entry");
        let path = dir.join("check-0000000000000001.rcs");
        let (table, krate) = (3, 1);
        append(&path, vec![
            NewEntry { key: 10, kind: table, payload: vec![1, 2] },
            NewEntry { key: 20, kind: krate, payload: vec![3] },
        ], false).unwrap();
        let mut store = Store::open(&path).unwrap();
        for (key, kind, expected) in [(10, table, true), (20, krate, true), (10, krate, false), (30, table, false)] {
            assert_eq!(store.has_entry(key, kind), expected, "index key {key}, kind {kind}");
            assert_eq!(store.get_checked(key).is_some_and(|(k, _)| k == kind), expected);
        }
        store.data_end = store.index[0].off + 1;
        assert!(!store.has_entry(10, table));
        assert!(store.get_checked(10).is_none());
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn mtime(path: &Path) -> std::time::SystemTime {
        std::fs::metadata(path).unwrap().modified().unwrap()
    }

    fn set_mtime(path: &Path, time: std::time::SystemTime) {
        std::fs::File::options().write(true).open(path).unwrap().set_modified(time).unwrap();
    }

    #[test]
    fn stamp_used_throttled_leaves_deleted_dir_absent_and_stamps_latest_gen() {
        isolated_test!(stamp_used_throttled_leaves_deleted_dir_absent_and_stamps_latest_gen);
        let root = tmpdir("stamp-generation");
        let dir = root.join("cache");
        std::fs::create_dir(&dir).unwrap();
        let deleted = root.join("deleted");
        std::fs::create_dir(&deleted).unwrap();
        std::fs::remove_dir(&deleted).unwrap();
        let missing = deleted.join("absent-0000000000000001.rcs");

        // Stage both generations outside the probed folder, as if another process wrote them.
        let seed = root.join("sample-0000000000000002.rcs");
        let entry = |v| NewEntry { key: 1, kind: 1, payload: vec![v] };
        append(&seed, vec![entry(1)], false).unwrap();
        append(&seed, vec![entry(2)], true).unwrap();
        let base = dir.join(seed.file_name().unwrap());
        let latest = gen_path(&base, 1);
        std::fs::copy(&seed, &base).unwrap();
        std::fs::copy(gen_path(&seed, 1), &latest).unwrap();
        let other = dir.join("another-0000000000000003.rcs");
        std::fs::copy(&base, &other).unwrap();
        set_build_for_test(&other, this_build() ^ 1);
        let hour = std::time::Duration::from_secs(3600);
        let old = std::time::SystemTime::now() - 2 * hour;
        for p in [&base, &latest, &other] { set_mtime(p, old); }
        let original = mtime(&base);
        let foreign = mtime(&other);
        assert_eq!(current_existing(&base), Some(latest.clone()));
        assert!(!build_runs(&dir, this_build()), "the probe is non-creating");
        assert_eq!(current(&base), latest);
        assert!(build_runs(&dir, this_build()), "a normal lookup upgrades a probed folder");

        stamp_used(&missing);
        assert!(!deleted.exists());
        assert!(stamp_used_throttled(&[&base, &latest, &other, &missing], &root.join("early.stamp"), hour));
        assert!(!deleted.exists(), "stamping must leave a removed folder absent");
        assert!(mtime(&latest) > old + hour, "the current generation was refreshed");
        assert_eq!(mtime(&base), original, "the old generation kept its timestamp");
        assert_eq!(mtime(&other), foreign, "the other build ages independently");
        assert!(build_runs(&dir, this_build()));
        assert_eq!(current(&base), latest);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn stamp_used_throttled_respects_throttle_window() {
        let dir = tmpdir("stamp-window");
        let path = dir.join("sample-0000000000000001.rcs");
        append(&path, vec![NewEntry { key: 1, kind: 1, payload: vec![1] }], false).unwrap();
        let marker = dir.join("early.stamp");
        let hour = std::time::Duration::from_secs(3600);
        let now = std::time::SystemTime::now();
        let old = now - 2 * hour;
        touch_stamp_marker(&marker);
        set_mtime(&marker, now - std::time::Duration::from_secs(60));
        set_mtime(&path, old);
        let before = (mtime(&path), mtime(&marker));
        let replay = || stamp_used_throttled(std::slice::from_ref(&path), &marker, hour);
        assert!(!replay());
        assert_eq!((mtime(&path), mtime(&marker)), before, "the fresh marker cannot slide on replay");
        for stale in [old, now + 2 * hour] {
            set_mtime(&path, old);
            set_mtime(&marker, stale);
            assert!(replay(), "an expired or future marker requires a refresh");
            for p in [&path, &marker] {
                let t = mtime(p);
                assert!(t > old + hour && t < now + hour, "refreshed {p:?}: {t:?}");
            }
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A first load is led by one run: its flight file stays locked until the leader has recorded
    /// the set (what another run's lock waits for), the leader does not wait on itself, and a
    /// landing leaves no file, so the next run leads.
    #[test]
    fn a_flight_is_held_by_its_leader_until_it_lands() {
        let d = tmpdir("flight");
        let identity = 0x00f1_1957_u128 << 64 | std::process::id() as u128;
        let file = d.join("flight").join(format!("{identity:032x}"));
        assert!(!flight(&d, identity), "the first run leads");
        let other = std::fs::OpenOptions::new().read(true).write(true).open(&file).unwrap();
        assert!(other.try_lock().is_err(), "another run finds it held, and waits");
        assert!(!flight(&d, identity), "the leader does not wait on itself");
        flight_landed();
        assert!(other.try_lock().is_ok(), "landed: the waiting run goes on");
        assert!(!file.exists(), "a landed flight leaves no file");
        assert!(!flight(&d, identity), "a run after the landing leads again");
        flight_landed();
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn run_store_appends_maps_and_commits() {
        let d = tmpdir("run");
        let run = RunStore::create(&d, "front_run", 2).unwrap();
        assert!(name_ours(&run.name));
        let put = |payload: &'static [u8]| match run.append(1, 6, payload.len(), &|out| out.write_all(payload)) {
            Appended::Done(key, bytes) => { assert_eq!(bytes, payload); assert_eq!(bytes.as_ptr() as usize % 8, 0); key }
            _ => panic!("append"),
        };
        let a = put(b"first payload");
        let after_first = run.file.metadata().unwrap().len();
        let Appended::Existing(name, key, bytes) = run.append(1, 6, 13, &|out| {
            out.write_all(b"first ")?;
            out.write_all(b"payload")
        }) else { panic!("unchanged image must be reused"); };
        assert_eq!((name.as_ref(), key), (run.name.as_ref(), a));
        assert_eq!(bytes.as_ptr(), run.mapped(a).unwrap().as_ptr());
        assert!(matches!(run.append(1, 7, 13, &|out| out.write_all(bytes)), Appended::Failed(_)),
            "an ambiguous kind cannot replace a live image");
        assert_eq!((run.written(), run.file.metadata().unwrap().len()), (1, after_first));
        let b = put(b"second");
        assert_ne!(a, b, "the payload is part of the key");
        assert!(matches!(run.append(1, 6, 3, &|out| out.write_all(b"one")), Appended::Full));
        assert!(Store::open(&run.path).is_some_and(|st| st.index.is_empty()), "nothing is visible before a commit");
        run.commit().unwrap();
        let st = Store::open(&run.path).unwrap();
        assert_eq!(st.get_mapped(a).map(|x| x.1), Some(&b"first payload"[..]));
        assert_eq!(st.get_mapped(b).map(|x| x.1), Some(&b"second"[..]));
        assert!((0..st.index.len()).all(|i| st.verify_at(i)));
        // a commit with nothing new changes nothing
        run.commit().unwrap();
        assert_eq!(Store::open(&run.path).unwrap().generation, st.generation);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn retired_run_tail_preserves_the_committed_snapshot() {
        let d = tmpdir("trim-run");
        let images = Default::default();
        let run = RunStore::with_images(&d, "front_run", 2, std::sync::Arc::clone(&images)).unwrap();
        let write = |out: &mut dyn Write| out.write_all(b"image A");
        let Appended::Done(key, first) = run.append(7, 6, 7, &write) else { panic!("append") };
        run.commit().unwrap();
        let end = run.file.metadata().unwrap().len();
        assert!(matches!(run.append(7, 6, 7, &|out| out.write_all(b"image B")), Appended::Done(..)),
            "a different parse of the same text has its own bytes");
        let len = run.file.metadata().unwrap().len();
        assert!(len > end);
        let empty = RunStore::with_images(&d, "front_run", 2, images).unwrap();
        let Appended::Existing(name, k, reused) = empty.append(7, 6, 7, &write) else { panic!("rollover reuse") };
        assert_eq!((name.as_ref(), k, reused.as_ptr()), (run.name.as_ref(), key, first.as_ptr()));
        assert_eq!(empty.written(), 0);
        let empty_path = empty.path.clone();
        let orphan = d.join("front_run-0000000000000001.rcs");
        assert!(matches!(empty.append(9, 6, 7, &write), Appended::Done(..)));
        std::fs::copy(&empty_path, &orphan).unwrap();
        drop(empty);
        assert!(!empty_path.exists(), "an unpublished run is unlinked at retirement");
        assert_eq!(trim_uncommitted_tail(&run.path), 0, "writer holds the build lock");
        let retired = d.join("front_run-0000000000000002.rcs");
        std::fs::copy(&run.path, &retired).unwrap();
        // Both crash snapshots belong to a build other than this live test.
        let old = this_build() ^ 1;
        set_build_for_test(&orphan, old);
        set_build_for_test(&retired, old);
        let guard_path = live_lock(&d, old);
        let guard = std::fs::OpenOptions::new().create(true).truncate(false).read(true).write(true).open(guard_path).unwrap();
        guard.lock_shared().unwrap();
        assert_eq!(trim_uncommitted_tail(&retired), 0, "another live build");
        drop(guard);
        let orphan_len = orphan.metadata().unwrap().len();
        assert_eq!(trim_uncommitted_tail(&orphan), orphan_len);
        assert!(!orphan.exists(), "a crashed writer published no entries");
        let writer = std::fs::OpenOptions::new().read(true).write(true).open(&retired).unwrap();
        writer.lock().unwrap();
        assert_eq!(trim_uncommitted_tail(&retired), 0, "locked store header");
        drop(writer);
        let reader = Store::open(&retired).unwrap();
        #[cfg(unix)]
        assert_eq!(trim_uncommitted_tail(&retired), len - end);
        assert_eq!(reader.get_checked(key).unwrap().1, b"image A");
        drop(reader);
        // Windows cannot replace a file while a reader has mapped it.
        #[cfg(not(unix))]
        assert_eq!(trim_uncommitted_tail(&retired), len - end);
        assert_eq!(retired.metadata().unwrap().len(), end);
        let reopened = Store::open(&retired).unwrap();
        assert_eq!(reopened.index.len(), 1);
        assert_eq!(reopened.get_checked(key).unwrap().1, b"image A");
        assert_eq!(trim_uncommitted_tail(&retired), 0);
        drop((reopened, run));
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn a_corrupt_payload_is_a_checked_miss() {
        let d = tmpdir("checked");
        let p = d.join("core-00112233445566aa.rcs");
        append(&p, vec![NewEntry { key: 7, kind: 1, payload: b"code bytes that run".to_vec() }], false).unwrap();
        // (a payload of this process's epoch: its unchecked reads do not check it)
        let off = {
            let s = Store::open(&p).unwrap();
            assert_eq!(s.get_checked(7).unwrap().1, b"code bytes that run");
            s.index[0].off as usize
        };
        // one flipped payload byte: the header and index checksums still pass
        let mut b = std::fs::read(&p).unwrap();
        b[off + 3] ^= 0x40;
        std::fs::write(&p, &b).unwrap();
        let s = Store::open(&p).unwrap();
        assert!(s.get(7).is_some(), "the unchecked read still finds it");
        assert!(s.get_checked(7).is_none(), "a corrupt payload must never be linked");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn compressed_entries_preserve_logical_bytes_and_their_storage_policy() {
        let d = tmpdir("compression");
        // A crate named check uses the compiler cache namespace. Check-reuse owns a
        // separate store whose name has the same shape and whose records are borrowed.
        let p = d.join("check-0000000000000001.rcs");
        let check = d.join("check-0000000000000002.rcs");
        // This block saves a few bytes, less than the required 10% including its frame.
        assert_eq!(COMPRESS_MIN_BYTES, if cfg!(feature = "makepados") { 256 } else { 128 });
        let barely = (0..COMPRESS_MIN_BYTES).map(|i| i as u8).chain([0; 20]).collect::<Vec<_>>();
        let encoded = relax_base::lz4::compress_framed(&barely).len();
        assert!(encoded < barely.len() && encoded * 10 >= barely.len() * 9);
        let entries = || vec![
            NewEntry { key: 1, kind: crate::cache::KIND_CODE, payload: vec![0x31; COMPRESS_MIN_BYTES] },
            NewEntry { key: 2, kind: crate::cache::KIND_CODE, payload: vec![0x32; COMPRESS_MIN_BYTES - 1] },
            NewEntry { key: 3, kind: crate::cache::KIND_CODE, payload: (0..=255).collect() },
            NewEntry { key: 4, kind: 6, payload: vec![0x34; 256] },
            NewEntry { key: 5, kind: crate::cache::KIND_LEDGER, payload: barely.clone() },
        ];
        append(&p, entries(), false).unwrap();
        let st = Store::open(&p).unwrap();
        let originals = entries();
        assert!(st.holds_exactly(&originals, &[]), "logical lengths and checksums match every entry");
        let before = DECOMPRESSIONS.with(|n| n.get());
        assert!(st.holds_exactly(&originals[1..], &[(&st, 0)]), "carry the unchanged physical frame");
        assert_eq!(before, DECOMPRESSIONS.with(|n| n.get()), "no full retained frame decode");
        assert!(!st.holds_exactly(&originals[1..], &[(&st, 1)]), "duplicate keys cannot replace an absent entry");
        for (i, entry) in originals.iter().enumerate() {
            let ix = st.index[i];
            assert_eq!(ix.kind & KIND_LZ4 != 0, i == 0, "incorrect storage for key {}", entry.key);
            let (kind, got) = st.get_payload_checked(entry.key).unwrap();
            assert_eq!(kind, entry.kind);
            assert_eq!(got.as_ref(), entry.payload);
            assert_eq!(matches!(got, Payload::Owned(_)), i == 0);
            assert_eq!(st.get_mapped_at(i, entry.key).is_some(), i != 0);
            assert_eq!(&*st.get_prefix_at(i, entry.key, 8).unwrap(), &entry.payload[..8]);
            assert!(st.get_prefix_at(i, entry.key, entry.payload.len() + 1).is_none());
            if kind == crate::cache::KIND_CODE {
                let mut scratch = Vec::new();
                assert_eq!(st.checked_code_at(i, entry.key, &mut scratch).unwrap(), entry.payload);
                let old = scratch.as_ptr();
                assert_eq!(st.checked_code_at(i, entry.key, &mut scratch).unwrap(), entry.payload);
                assert_eq!(old, scratch.as_ptr(), "repeated lookups reuse the allocation");
            }
            let (_, stored) = st.get_unchecked_at(i, entry.key).unwrap();
            assert_eq!(sum64(stored), { ix.sum });
            assert_eq!(stored_sum(kind, &entry.payload), { ix.sum });
        }
        assert!(st.get_mapped_checked(1).is_none());
        assert_eq!(peek(&p, crate::cache::KIND_CODE).unwrap(), originals[..3].iter().map(|e| e.payload.clone()).collect::<Vec<_>>());
        let mut changed = originals;
        changed[0].payload[0] ^= 1;
        assert!(!st.holds_exactly(&changed, &[]), "same logical length, different contents");
        append(&check, vec![NewEntry { key: 1, kind: 1, payload: vec![0x31; COMPRESS_MIN_BYTES] }], false).unwrap();
        let check_store = Store::open(&check).unwrap();
        assert_eq!(check_store.get_mapped_checked(1).unwrap().1, &[0x31; COMPRESS_MIN_BYTES]);
        drop((st, check_store));
        append(&p, vec![NewEntry { key: 6, kind: crate::cache::KIND_LEDGER, payload: vec![0x31; COMPRESS_MIN_BYTES] }], false).unwrap();
        let mut merge = |disk: Option<&[u8]>| {
            assert_eq!(disk, Some(&[0x31; COMPRESS_MIN_BYTES][..]), "the ledger merge sees logical bytes");
            Some(NewEntry { key: 6, kind: crate::cache::KIND_LEDGER, payload: vec![0x41; COMPRESS_MIN_BYTES] })
        };
        assert!(append_ledgered(&p, vec![], 6, &mut merge).unwrap().is_none());
        assert_eq!(Store::open(&p).unwrap().get_payload_checked(6).unwrap().1.as_ref(), &[0x41; COMPRESS_MIN_BYTES]);
        let header = 23u32.to_le_bytes();
        let body = [header.as_slice(), &[0x51; 512]].concat();
        for (key, kind) in [(7, crate::cache::KIND_LEDGER), (8, 6)] {
            append(&p, vec![NewEntry { key, kind, payload: body.clone() }], false).unwrap();
            let st = Store::open(&p).unwrap();
            let head = st.sized_header(key, kind).unwrap();
            assert_eq!(head.as_ref(), &body[..23]);
            assert_eq!(matches!(head, Payload::Owned(_)), kind == crate::cache::KIND_LEDGER);
            assert!(st.sized_header(key, 0).is_none());
        }
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn compressed_checks_seals_and_rewrites_operate_on_stored_bytes() {
        isolated_test!(compressed_checks_seals_and_rewrites_operate_on_stored_bytes);
        let d = tmpdir("compressed-seal");
        let p = d.join("core-0000000000000003.rcs");
        set_epoch(1);
        let entry = |key| NewEntry { key, kind: crate::cache::KIND_CODE, payload: vec![key as u8; 500] };
        append(&p, vec![entry(1), entry(2)], false).unwrap();
        set_epoch(2);
        DECOMPRESSIONS.with(|c| c.set(0));
        let st = Store::open(&p).unwrap();
        let stored = st.get_unchecked_at(0, 1).unwrap().1.to_vec();
        assert!(stored.len() < 500);
        let sealed = seal_suspects(&|| false);
        assert_eq!((sealed.stores, sealed.bytes), (1, st.index.iter().map(|e| e.len as u64).sum()));
        assert!(st.verify_at(1));
        let bad_at = st.index[1].off + st.index[1].len as u64 - 1;
        drop(st);
        // Change just a final literal. The block still decodes to its promised length.
        let f = std::fs::OpenOptions::new().write(true).open(&p).unwrap();
        write_at(&f, &[19], bad_at).unwrap();
        drop(f);
        let st = Store::open(&p).unwrap();
        assert!(!st.verify_at(1));
        assert!(st.get_checked_at(1, 2).is_none());
        assert!(st.get_payload_checked(2).is_none());
        assert!(!st.matches_sum(2, crate::cache::KIND_CODE, 500, sum64(&entry(2).payload)));
        assert_eq!(DECOMPRESSIONS.with(|c| c.get()), 0, "seal and failed checks must precede decoding");
        assert_eq!(st.get(2).unwrap().1.last(), Some(&19), "the checksum alone caught the corruption");
        drop(st);
        // Force a capacity rewrite. It must keep the original frame and drop the torn one.
        DECOMPRESSIONS.with(|c| c.set(0));
        append(&p, (3..=MIN_CAP as u128 + 1).map(|key| NewEntry { key, kind: crate::cache::KIND_CODE, payload: vec![] }).collect(), false).unwrap();
        let st = Store::open(&p).unwrap();
        assert_eq!(st.get_unchecked_at(0, 1), Some((crate::cache::KIND_CODE | KIND_LZ4, stored.as_slice())));
        assert!(st.get(2).is_none());
        assert_eq!(DECOMPRESSIONS.with(|c| c.get()), 0, "generation rewrites copy frames directly");
        assert_eq!(st.get_payload_checked(1).unwrap().1.as_ref(), &entry(1).payload);
        drop(st);
        std::fs::remove_dir_all(d).unwrap();
    }

    /// An update replaces and deletes store files that running programs have mapped: neither may
    /// fail, what the programs hold stays readable, and a new program opens what is there now.
    #[test]
    fn a_mapped_store_can_be_replaced_and_deleted() {
        let d = tmpdir("mapped");
        let name = "core-0123456789abcdef.rcs";
        let p = d.join(name);
        append(&p, vec![NewEntry { key: 5, kind: 1, payload: b"held".to_vec() }], false).unwrap();
        let held = Store::open(&p).unwrap();
        let q = d.join("next-0123456789abcdef.rcs");
        append(&q, vec![NewEntry { key: 5, kind: 1, payload: b"next".to_vec() }], false).unwrap();
        crate::pack::write_atomic(&d, name, &std::fs::read(&q).unwrap()).unwrap();
        assert_eq!(held.get(5).unwrap().1.as_ref(), b"held");
        let next = Store::open(&p).unwrap();
        assert_eq!(next.get(5).unwrap().1.as_ref(), b"next");
        assert!(delete_checked(&p), "a mapped store is deleted");
        assert!(!p.exists());
        assert_eq!(held.get(5).unwrap().1.as_ref(), b"held");
        assert_eq!(next.get(5).unwrap().1.as_ref(), b"next");
        // the name is free at once, for a store of that name written while the old one is mapped
        append(&p, vec![NewEntry { key: 5, kind: 1, payload: b"new".to_vec() }], false).unwrap();
        assert_eq!(Store::open(&p).unwrap().get(5).unwrap().1.as_ref(), b"new");
        assert_eq!(held.get(5).unwrap().1.as_ref(), b"held");
        drop((held, next));
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A writer's lock on the file (mandatory on Windows) does not stop a reader of the mapped bytes.
    #[test]
    fn a_mapped_store_is_read_and_verified_under_a_writers_lock() {
        let d = tmpdir("locked");
        let p = d.join("core-0123456789abcdef.rcs");
        append(&p, vec![NewEntry { key: 5, kind: 1, payload: b"five".to_vec() }], false).unwrap();
        let s = Store::open(&p).unwrap();
        let writer = std::fs::OpenOptions::new().read(true).write(true).open(&p).unwrap();
        writer.lock().unwrap();
        assert_eq!(s.get(5).unwrap().1.as_ref(), b"five");
        assert!(s.verify_at(0));
        assert_eq!(Bytes::map(&p).unwrap().len() as u64, std::fs::metadata(&p).unwrap().len(), "and it is mapped under that lock");
        writer.unlock().unwrap();
        drop((s, writer));
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A payload's mapping holds its bytes wherever it lies: a view starts on the system's
    /// granularity (64 KB on Windows), a payload does not, and the file grows while views exist.
    #[test]
    fn run_store_payloads_map_at_any_offset() {
        let d = tmpdir("run-map");
        let run = RunStore::create(&d, "front_run", 64).unwrap();
        let payload = |i: usize| vec![i as u8 + 1; 30_000 + i * 977];
        let mapped: Vec<(usize, &'static [u8])> = (0..40).map(|i| {
            let p = payload(i);
            let Appended::Done(_, bytes) = run.append(i as u128, 1, p.len(), &|w| w.write_all(&p)) else { panic!("append {i}") };
            (i, bytes)
        }).collect();
        for (i, bytes) in mapped {
            assert_eq!(bytes, &payload(i)[..]);
            assert_eq!(bytes.as_ptr() as usize % 8, 0, "8-byte aligned, as a store payload is");
        }
    }

    #[test]
    fn append_compact_newest_wins() {
        let d = tmpdir("a");
        let p = d.join("core-0123456789abcdef.rcs");
        append(&p, vec![NewEntry { key: 5, kind: 1, payload: b"five".to_vec() }, NewEntry { key: 2, kind: 1, payload: b"two".to_vec() }], false).unwrap();
        let s = Store::open(&p).unwrap();
        assert_eq!(s.get(5).unwrap().1.as_ref(), b"five");
        assert_eq!(s.get(2).unwrap().1.as_ref(), b"two");
        let snapshot = Box::leak(s.index.to_vec().into_boxed_slice());
        let certified = Store::open_certified(&p, snapshot, s.generation).unwrap();
        assert!(certified.index.is_mapped());
        // appends past the end; the old mapping stays valid
        append(&p, vec![NewEntry { key: 5, kind: 1, payload: b"FIVE".to_vec() }, NewEntry { key: 9, kind: 2, payload: vec![9; 100] }], false).unwrap();
        assert_eq!(s.get(5).unwrap().1.as_ref(), b"five");
        assert!(Store::open_certified(&p, snapshot, s.generation).is_none());
        assert_eq!(certified.get(5).unwrap().1.as_ref(), b"five");
        let s2 = Store::open(&p).unwrap();
        assert_eq!(s2.get(5).unwrap().1.as_ref(), b"FIVE");
        assert_eq!(s2.get(9).unwrap().1.len(), 100);
        assert_eq!(s2.get(2).unwrap().1.as_ref(), b"two");
        // many entries: the index slot overflows and the file is rewritten
        let many: Vec<NewEntry> = (100..1100u128).map(|k| NewEntry { key: k, kind: 1, payload: k.to_le_bytes().to_vec() }).collect();
        append(&p, many, false).unwrap();
        let s3 = Store::open(&p).unwrap();
        assert_eq!(s3.index.len(), 1003);
        assert_eq!(s3.get(777).unwrap().1.as_ref(), 777u128.to_le_bytes());
        assert_eq!(s3.get(5).unwrap().1.as_ref(), b"FIVE");
        // drop_all replaces the contents
        append(&p, vec![NewEntry { key: 1, kind: 1, payload: b"one".to_vec() }], true).unwrap();
        let s4 = Store::open(&p).unwrap();
        assert_eq!(s4.index.len(), 1);
        // each rewrite wrote a new generation; none replaced a file another reader holds
        assert!(gen_path(&p, 1).is_file() && gen_path(&p, 2).is_file());
        assert_eq!(current(&p), gen_path(&p, 2));
        assert_eq!(s2.get(5).unwrap().1.as_ref(), b"FIVE");
        assert_eq!(s3.get(777).unwrap().1.as_ref(), 777u128.to_le_bytes());
        for g in 0..3 {
            assert!(delete_checked(&gen_path(&p, g)));
        }
        // the folder also holds this process's live lock (hold_build)
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn checksum_matches_original_for_arbitrary_chunks() {
        // Independent original algorithm: the final zero-padded block is hashed even for
        // an empty payload or an exact multiple of 32 bytes.
        fn original(b: &[u8]) -> u64 {
            let mut h = [P, Q, P ^ Q, P.rotate_left(17)];
            let mut blocks = b.chunks_exact(32);
            for block in &mut blocks {
                for k in 0..4 {
                    let w = u64::from_le_bytes(block[k * 8..k * 8 + 8].try_into().unwrap());
                    h[k] = (h[k] ^ w).wrapping_mul(Q).rotate_left(29);
                }
            }
            let mut tail = [0; 32];
            tail[..blocks.remainder().len()].copy_from_slice(blocks.remainder());
            for k in 0..4 {
                let w = u64::from_le_bytes(tail[k * 8..k * 8 + 8].try_into().unwrap());
                h[k] = (h[k] ^ w).wrapping_mul(Q).rotate_left(29);
            }
            let mut x = (b.len() as u64).wrapping_mul(P);
            for h in h { x = (x ^ h).wrapping_mul(P).rotate_left(31); }
            x ^ (x >> 29)
        }
        let bytes: Vec<_> = (0..131_079).map(|i| (i * 31) as u8).collect();
        for n in [0, 1, 7, 31, 32, 33, 63, 64, 65, 65535, 65536, bytes.len()] {
            let expected = original(&bytes[..n]);
            assert_eq!(sum64(&bytes[..n]), expected);
            for workers in [1, 2, 3, 4] {
                assert_eq!(sum64_parallel(&bytes[..n], workers), expected, "length {n}, {workers} workers");
            }
            for size in [1, 7, 31, 32, 33, 1024, 65536] {
                let mut sum = Sum64::new();
                for b in bytes[..n].chunks(size) { sum.update(b); }
                assert_eq!(sum.finish(), expected, "length {n}, chunk {size}");
            }
        }
    }

    #[test]
    fn streamed_failure_and_corrupt_compaction_preserve_committed_entries() {
        struct Fails;
        impl Entry for Fails {
            fn key(&self) -> u128 { 42 }
            fn kind(&self) -> u32 { 1 }
            fn write_payload(&self, w: &mut dyn Write) -> std::io::Result<()> {
                w.write_all(&[7; 131_072])?;
                Err(std::io::Error::other("injected encoding failure"))
            }
        }
        let d = tmpdir("stream");
        let p = d.join("core-0123456789abcdef.rcs");
        let entry = |key, payload| NewEntry { key, kind: 1, payload };
        append(&p, vec![entry(1, vec![1; 131_079]), entry(2, vec![2; 131_077])], false).unwrap();
        let before = Store::open(&p).unwrap();
        assert!(append(&p, vec![Fails], false).is_err());
        let after = Store::open(&p).unwrap();
        assert_eq!(after.get(1).unwrap().1.as_ref(), before.get(1).unwrap().1.as_ref());
        assert!(after.get(42).is_none());
        // A failed rewrite must leave the original inode and no temporary file behind.
        assert!(append(&p, vec![Fails], true).is_err());
        // (the store, this process's live lock folder (hold_build) and its pass record (note_in_pass))
        assert_eq!(std::fs::read_dir(&d).unwrap().flatten().filter(|e| e.file_name() != "live" && e.file_name() != "passes").count(), 1);
        assert!(Store::open(&p).unwrap().get(2).is_some());
        // Corrupt a retained payload and force capacity growth; only that entry is dropped.
        let mut file = std::fs::OpenOptions::new().write(true).open(&p).unwrap();
        file.seek(SeekFrom::Start(after.index[0].off)).unwrap();
        file.write_all(&[99]).unwrap();
        drop(file);
        append(&p, (100..400).map(|k| entry(k, vec![k as u8; 37])).collect(), false).unwrap();
        let grown = Store::open(&p).unwrap();
        assert!(grown.get(1).is_none());
        assert_eq!(grown.get(2).unwrap().1.as_ref(), &[2; 131_077]);
        assert_eq!(grown.get(399).unwrap().1.as_ref(), &[399u32 as u8; 37]);
        // Dead-space compaction also handles newly streamed replacements and empty payloads.
        append(&p, vec![entry(2, vec![3; 3 << 20])], false).unwrap();
        append(&p, vec![entry(2, Vec::new())], false).unwrap();
        let compact = Store::open(&p).unwrap();
        assert_eq!(compact.get(2).unwrap().1.as_ref(), &[]);
        assert!(compact.file_len() < 1 << 20);
        assert_eq!(grown.get(2).unwrap().1.as_ref(), &[2; 131_077]);
        for g in 0..8 {
            let f = gen_path(&p, g);
            assert!(!f.exists() || delete_checked(&f));
        }
        // the folder also holds this process's live lock (hold_build)
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn names() {
        assert!(name_ours("makepad_widgets-0123456789abcdef.rcs"));
        assert!(name_ours("code.run-8123456789abcdef.rcs"));
        assert!(name_ours("code_run-8123456789abcdef.rcs"));
        assert!(!is_code_run("code_run-8123456789abcdef.rcs"));
        assert!(!name_ours("other.run-8123456789abcdef.rcs"));
        assert!(!name_ours("x.rcs"));
        assert!(!name_ours("a-b-0123456789abcdeg.rcs"));
        assert!(!name_ours("../a-0123456789abcdef.rcs"));
        assert!(name_ours("makepad_widgets-0123456789abcdef.rcs.12"));
        assert!(!name_ours("makepad_widgets-0123456789abcdef.rcs.012"));
        assert!(!name_ours("makepad_widgets-0123456789abcdef.rcs.x"));
        assert_eq!(split_gen("a-0123456789abcdef.rcs.7"), ("a-0123456789abcdef.rcs", 7));
        assert_eq!(split_gen("a-0123456789abcdef.rcs"), ("a-0123456789abcdef.rcs", 0));
        assert_eq!(base_path(Path::new("/c/a.rcs.3")), Path::new("/c/a.rcs"));
    }

    /// Another process's rewrite: this process's listing is stale, a newer generation appears;
    /// appends and opens follow it, and the old generation's file is never touched.
    #[test]
    fn newer_generation_written_elsewhere_is_followed() {
        let d = tmpdir("gen");
        let p = d.join("core-00000000000000ab.rcs");
        append(&p, vec![NewEntry { key: 1, kind: 1, payload: b"old".to_vec() }], false).unwrap();
        let held = Store::open(&p).unwrap();
        // the other process: a whole new generation 1 (as its rewrite writes it)
        std::fs::copy(&p, gen_path(&p, 1)).unwrap();
        append(&p, vec![NewEntry { key: 2, kind: 1, payload: b"two".to_vec() }], false).unwrap();
        assert_eq!(current(&p), gen_path(&p, 1));
        let s = Store::open(&p).unwrap();
        assert_eq!(s.get(2).unwrap().1.as_ref(), b"two");
        assert!(Store::open_certified(&gen_path(&p, 0), Box::leak(held.index.to_vec().into_boxed_slice()), held.generation).is_none());
        // generation 0 is as it was
        let g0 = std::fs::read(&p).unwrap();
        assert!(g0.windows(3).any(|w| w == b"old") && !g0.windows(3).any(|w| w == b"two"));
        assert_eq!(held.get(1).unwrap().1.as_ref(), b"old");
        drop((held, s));
        for g in 0..2 {
            assert!(delete_checked(&gen_path(&p, g)));
        }
        // the folder also holds this process's live lock (hold_build)
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// A generation file stays counted open only while a `Store` of this process maps it: once
    /// the store over a replaced generation is dropped, the mid-run retirement deletes its file,
    /// and the generation a store still maps stays.
    #[test]
    fn open_files_refcount_releases_dropped_generation() {
        let d = tmpdir("openref");
        let p = d.join("core-00000000000000cd.rcs");
        append(&p, vec![NewEntry { key: 1, kind: 1, payload: b"old".to_vec() }], false).unwrap();
        let gen0 = Store::open(&p).unwrap();
        let again = Store::open(&p).unwrap();
        // a rewrite: the whole store as generation 1
        append(&p, vec![NewEntry { key: 2, kind: 1, payload: b"two".to_vec() }], true).unwrap();
        assert_eq!(current(&p), gen_path(&p, 1));
        let gen1 = Store::open(&p).unwrap();
        crate::cache::retire_replaced_unused(&d);
        assert!(p.is_file(), "a generation two stores still map stays");
        drop(gen0);
        crate::cache::retire_replaced_unused(&d);
        assert!(p.is_file() && open_files().contains(&p), "one store still maps it: counted, kept");
        assert_eq!(again.get(1).unwrap().1.as_ref(), b"old");
        drop(again);
        assert!(!open_files().contains(&p), "its last store's drop takes the count off");
        crate::cache::retire_replaced_unused(&d);
        assert!(!p.exists(), "the replaced generation no store maps is deleted");
        assert!(gen_path(&p, 1).is_file() && open_files().contains(&gen_path(&p, 1)), "the pinned generation stays");
        assert_eq!(gen1.get(2).unwrap().1.as_ref(), b"two");
        drop(gen1);
        assert!(delete_checked(&gen_path(&p, 1)));
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// The active commit of the store file at `p` and its index, read as an open reads them but
    /// without opening it.
    fn active(p: &Path) -> (Slot, Vec<Ix>) {
        let mut f = std::fs::File::open(current(&base_path(p))).unwrap();
        let mut hb = [0u8; HEADER];
        f.read_exact(&mut hb).unwrap();
        let h = Header::parse(&hb).unwrap();
        let len = f.metadata().unwrap().len();
        (h.slots[h.active as usize], slot_index(&mut f, &h, h.active, len).unwrap())
    }

    /// The payload reads this thread made since the last call.
    fn reads() -> u32 {
        PAYLOAD_READS.with(|r| r.replace(0))
    }

    /// No store write waits on the disk (a barrier forces a journal commit of the whole
    /// filesystem; on a busy disk the exit's waited behind one long enough to be killed). What a
    /// commit holds is trusted by its epoch instead: payloads written in this process's epoch (this
    /// boot, this mount of the folder) are served with no check, so an open and its reads read none
    /// of them. A commit on top of one of an earlier epoch says where its own payloads begin, and
    /// the earlier ones stay suspect: a process of a later epoch checks each once, at its first
    /// read, and one that did not reach the disk (zeroed: the machine went down before its
    /// writeback) is a miss for that entry alone while the others are served, through an open and
    /// a collected program's certified index alike. The background pass (`seal_suspects`) proves
    /// the clean ones with a plain header write that keeps the commit's generation, never into its
    /// own epoch's payloads, so later opens check nothing of them; a store with a failed payload is
    /// removed, never sealed over. A run store's commits are its process's epoch's.
    #[test]
    fn an_earlier_epochs_payloads_are_checked_at_first_read_and_sealed_by_evidence() {
        isolated_test!(an_earlier_epochs_payloads_are_checked_at_first_read_and_sealed_by_evidence);
        const A: u64 = 0xa1;
        const B: u64 = 0xb1;
        const C: u64 = 0xc1;
        let d = tmpdir("epochs");
        let entry = |key: u128, b: u8| NewEntry { key, kind: 1, payload: vec![b; 5000] };
        let payload = |b: u8| vec![b; 5000];
        let at = |ix: &[Ix], key: u128| ix.iter().find(|e| e.key == key).unwrap().off;

        // epoch A: a new store (a rewrite), then an append to it
        set_epoch(A);
        let p = d.join("core-00112233445566a1.rcs");
        append(&p, vec![entry(1, 1), entry(2, 2)], false).unwrap();
        append(&p, vec![entry(3, 3)], false).unwrap();
        let (a, _) = active(&p);
        assert_eq!((a.epoch, a.epoch_from), (A, a.tail), "an append in the commit's own epoch keeps where its payloads begin");
        reads();
        let st = Store::open(&p).unwrap();
        assert_eq!((st.get(1).unwrap().1.as_ref(), st.get(2).unwrap().1.as_ref(), st.get(3).unwrap().1.as_ref()), (&payload(1)[..], &payload(2)[..], &payload(3)[..]));
        assert_eq!(reads(), 0, "an open and reads of the current epoch's payloads read none of them");
        assert!(!suspects_pending(), "nothing of the current epoch's waits for a seal");
        drop(st);

        // epoch B (the next boot): an append over A's commit
        set_epoch(B);
        append(&p, vec![entry(4, 4)], false).unwrap();
        let (b, ix) = active(&p);
        assert_eq!((b.epoch, b.epoch_from, b.tail), (B, a.end, a.tail), "B's payloads begin at A's end; A's stay suspect");
        // key 2's payload never reached the disk
        let f = std::fs::OpenOptions::new().write(true).open(&p).unwrap();
        write_at(&f, &[0; 5000], at(&ix, 2)).unwrap();
        drop(f);
        reads();
        let st = Store::open(&p).unwrap();
        assert_eq!(st.get(4).unwrap().1.as_ref(), &payload(4)[..]);
        assert_eq!(reads(), 0, "the open and the current epoch's payload read nothing");
        assert_eq!(st.get(1).unwrap().1.as_ref(), &payload(1)[..]);
        assert_eq!(reads(), 1, "an earlier epoch's payload is checked at its first read");
        assert!(st.get(2).is_none(), "a suspect payload that did not reach the disk is a miss");
        assert_eq!(st.get(3).unwrap().1.as_ref(), &payload(3)[..], "and the others are served");
        assert_eq!(reads(), 2);
        assert!(st.get(1).is_some() && st.get(2).is_none() && st.get(3).is_some());
        assert_eq!(reads(), 0, "each is checked once");
        let certified = Store::open_certified(&p, Box::leak(st.index.to_vec().into_boxed_slice()), st.generation).unwrap();
        assert!(certified.get(2).is_none() && certified.get(1) == st.get(1), "a certified index's reads are checked alike");
        drop((st, certified));
        assert!(suspects_pending());
        let sealed = seal_suspects(&|| false);
        assert_eq!((sealed.stores, sealed.removed), (0, 1));
        assert!(!p.exists(), "a store with a failed payload is removed, not sealed over");

        // a clean store wholly of A's: sealed to its end, and it still opens and serves unchecked
        set_epoch(A);
        let r = d.join("core-00112233445566a3.rcs");
        append(&r, vec![entry(1, 1)], false).unwrap();
        set_epoch(B);
        drop(Store::open(&r).unwrap());
        assert_eq!(seal_suspects(&|| false).stores, 1);
        let (s, _) = active(&r);
        assert_eq!(s.tail, s.end, "an earlier epoch's whole commit is sealed to its end");
        let st = Store::open(&r).expect("a store sealed to its end opens");
        reads();
        assert_eq!(st.get(1).unwrap().1.as_ref(), &payload(1)[..]);
        assert_eq!(reads(), 0, "and its reads check nothing");
        drop(st);

        // a clean store of A's, appended to in B: sealed up to B's own payloads, by a header write
        set_epoch(A);
        let q = d.join("core-00112233445566a2.rcs");
        append(&q, vec![entry(1, 1), entry(2, 2)], false).unwrap();
        set_epoch(B);
        append(&q, vec![entry(3, 3)], false).unwrap();
        let (before, _) = active(&q);
        let generation = header_generation(&q).unwrap();
        let st = Store::open(&q).unwrap();
        let sealed = seal_suspects(&|| false);
        assert_eq!((sealed.stores, sealed.bytes, sealed.removed), (1, 10_000, 0));
        let (s, _) = active(&q);
        assert_eq!(s.tail, before.epoch_from, "sealed up to the current epoch's payloads, not into them");
        assert!(s.tail < s.end);
        assert_eq!(header_generation(&q), Some(generation), "a seal keeps the commit's generation");
        drop(st);
        reads();
        let st = Store::open(&q).unwrap();
        assert!((1..=3).all(|k| st.get(k).is_some()));
        assert_eq!(reads(), 0, "a sealed store's reads check nothing");
        assert!(!suspects_pending(), "nothing left to seal");
        drop(st);
        // A new reader of an atomic whole-file commit still tracks the generation in use.
        set_epoch(A);
        let fresh = d.join("core-00112233445566a4.rcs");
        append(&fresh, vec![entry(1, 1), entry(2, 2)], false).unwrap();
        let file = d.join("core-00112233445566a5.rcs");
        std::fs::rename(&fresh, &file).unwrap(); // a base this process has never marked live
        let (_, ix) = active(&file);
        let f = std::fs::File::options().write(true).open(&file).unwrap();
        write_at(&f, &[0; 5000], at(&ix, 2)).unwrap();
        f.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(86400)).unwrap();
        let stamp = f.metadata().unwrap().modified().unwrap();
        drop(f);
        {
            let _whole = whole_file_commits();
            set_epoch(C);
            reads();
            let st = Store::open(&file).unwrap();
            assert!(!suspects_pending());
            assert_eq!(st.get(1).unwrap().1.as_ref(), &payload(1)[..]);
            assert_eq!(reads(), 0, "an older whole-file commit needs no first-read checksum");
            st.mark_used();
            assert_eq!(st.modified(), Some(stamp));
            assert!(live().contains(&file) && open_files().contains(&file));
            assert!(!st.verify_at(ix.iter().position(|e| e.key == 2).unwrap()), "explicit mapping check detects damage");
            assert_eq!(reads(), 1, "only the explicit check read a payload");
        }
        // epoch C: B's payloads are an earlier epoch's now; the sealed ones are proven
        set_epoch(C);
        let st = Store::open(&q).unwrap();
        assert!(st.get(1).is_some() && st.get(2).is_some());
        assert_eq!(reads(), 0, "sealed payloads are not checked again");
        assert_eq!(st.get(3).unwrap().1.as_ref(), &payload(3)[..]);
        assert_eq!(reads(), 1);
        drop(st);

        // a run store: its commits are its process's epoch's
        set_epoch(A);
        let run = RunStore::create(&d, "front_run", 8).unwrap();
        let Appended::Done(one, _) = run.append(1, 6, 3000, &|out| out.write_all(&[1; 3000])) else { panic!("append") };
        run.commit().unwrap();
        reads();
        let st = Store::open(&run.path).unwrap();
        assert_eq!(st.get(one).unwrap().1.as_ref(), &[1u8; 3000][..]);
        assert_eq!(reads(), 0, "a run store's reads in its own epoch check nothing");
        drop(st);
        set_epoch(B);
        let st = Store::open(&run.path).unwrap();
        assert_eq!(st.get(one).unwrap().1.as_ref(), &[1u8; 3000][..]);
        assert_eq!(reads(), 1, "an earlier epoch's run store is checked at its reads");
        drop((st, run));
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A commit whose data end lies past the file's end (the file's growth did not reach the disk
    /// before its header did) gives way to the commit before it, in the other slot: nothing of it
    /// is served (by an open, a collected program's certified index, or a peek), the commit before
    /// stays warm, and the next commit builds on it.
    #[test]
    fn a_commit_past_the_files_end_falls_back_to_the_one_before() {
        let d = tmpdir("past-end");
        let p = d.join("core-00112233445566cc.rcs");
        append(&p, vec![NewEntry { key: 1, kind: 1, payload: vec![1; 5000] }], false).unwrap();
        append(&p, vec![NewEntry { key: 2, kind: 1, payload: vec![2; 5000] }], false).unwrap();
        let (_, ix) = active(&p);
        let two = ix.iter().find(|e| e.key == 2).unwrap().off;
        let generation = header_generation(&p).unwrap();
        std::fs::OpenOptions::new().write(true).open(&p).unwrap().set_len(two + 2500).unwrap();
        let st = Store::open(&p).expect("the commit before");
        assert_eq!(st.get(1).unwrap().1.as_ref(), &[1u8; 5000][..], "the commit before stays warm");
        assert!(st.get(2).is_none(), "nothing of a commit past the file's end is served");
        assert!(Store::open_certified(&p, Box::leak(ix.into_boxed_slice()), generation).is_none());
        assert_eq!(peek(&p, 1).unwrap(), vec![vec![1u8; 5000]], "a peek reads the commit before");
        append(&p, vec![NewEntry { key: 3, kind: 1, payload: vec![3; 100] }], false).unwrap();
        let next = Store::open(&p).unwrap();
        assert_eq!(next.get(1).unwrap().1.as_ref(), &[1u8; 5000][..]);
        assert_eq!(next.get(3).unwrap().1.as_ref(), &[3u8; 100][..]);
        assert!(next.get(2).is_none());
        drop((st, next));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_replacement_with_the_same_index_length_cannot_certify_the_previous_slot() {
        let d = tmpdir("replaced-slot");
        let p = d.join("core-00112233445566cc.rcs");
        for value in [b"old", b"new"] {
            append(&p, vec![NewEntry { key: 1, kind: 1, payload: value.to_vec() }], false).unwrap();
        }
        let (slot, ix) = active(&p);
        let snapshot = Box::leak(ix.into_boxed_slice());
        let generation = header_generation(&p).unwrap();
        let st = Store::open_unmarked(&p).unwrap();
        assert!(st.is_active_slot());
        assert!(!st.is_certified_match(&d.join("other.rcs"), snapshot, generation));
        assert!(!st.is_certified_match(&p, snapshot, generation ^ 1));
        assert!(!st.is_certified_match(&p, &[], generation));
        assert!(!st.counted.load(Ordering::Relaxed));
        assert!(st.is_certified_match(&p, snapshot, generation));
        assert!(st.counted.load(Ordering::Relaxed), "certified reuse marks an unmarked store used");
        assert_eq!(st.get(1).unwrap().1.as_ref(), b"new");
        drop(st);

        std::fs::OpenOptions::new().write(true).open(&p).unwrap().set_len(slot.end - 1).unwrap();
        let st = Store::open(&p).unwrap();
        assert_eq!((&st.path, st.generation, st.index.len()), (&p, generation, 1));
        assert_eq!(st.get(1).unwrap().1.as_ref(), b"old");
        assert!(!st.is_active_slot());
        assert!(!st.is_certified_match(&p, snapshot, generation));
        drop(st);
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn prune_to_budget_never_evicts_live_front_graph_or_collected_stores() {
        isolated_test!(prune_to_budget_never_evicts_live_front_graph_or_collected_stores);
        let d = tmpdir("prune-boot-set");
        let graph = d.join("front_graph-0000000000000001.rcs");
        let collected = d.join("collected_graph-0000000000000002.rcs");
        let entry = |key| vec![NewEntry { key, kind: 1, payload: vec![key as u8; 8] }];
        append(&graph, entry(1), false).unwrap();
        append(&graph, entry(2), true).unwrap();
        append(&collected, entry(3), false).unwrap();
        let run = RunStore::create(&d, "front_run", 2).unwrap();
        let newest = gen_path(&graph, 1);
        let live_paths = [&newest, &collected, &run.path];
        let before = live_paths.map(|p| std::fs::read(p).unwrap());
        let stale = ["abandoned-0000000000000003.rcs", "abandoned-0000000000000004.rcs"];
        for name in stale {
            let path = d.join(name);
            std::fs::copy(&collected, &path).unwrap();
            std::fs::File::options().write(true).open(path).unwrap().set_modified(std::time::UNIX_EPOCH).unwrap();
        }
        // Scan through another spelling to exercise matching after the base file disappears.
        #[cfg(unix)]
        let scan = {
            let alias = d.join("alias");
            std::os::unix::fs::symlink(&d, &alias).unwrap();
            alias
        };
        #[cfg(not(unix))]
        let scan = d.clone();
        let report = prune_to_budget(&scan, 1);
        assert_eq!(report.bytes_after, before.iter().map(|bytes| bytes.len() as u64).sum::<u64>());
        assert_eq!(report.stale_generations_removed, 1);
        assert!(!graph.exists());
        assert!(stale.iter().all(|name| !d.join(name).exists()));
        assert_eq!(live_paths.map(|p| std::fs::read(p).unwrap()), before);
        drop(run);
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn store_prune_respects_cow_budget_and_keeps_live_files() {
        isolated_test!(store_prune_respects_cow_budget_and_keeps_live_files);
        let d = tmpdir("prune-cow-budget");
        let chunk = vec![0xABu8; 256 * 1024]; // 256 KiB payload per test store

        // 1. Old-build store (must be removed first before touching current-build stores).
        let old_build = d.join("oldcrate-0000000000000001.rcs");
        append(&old_build, vec![NewEntry { key: 1, kind: 1, payload: chunk.clone() }], false).unwrap();
        set_build_for_test(&old_build, this_build() ^ 0xDEAD_BEEF);

        // 2. Store with 3 generations: gen 0 (stale, NOT open -> deleted), gen 1 (stale, HELD OPEN
        //    in OPEN_FILES -> preserved!), gen 2 (newest -> kept).
        let gen_base = d.join("gencrate-0000000000000002.rcs");
        append(&gen_base, vec![NewEntry { key: 1, kind: 1, payload: vec![1u8; 64 * 1024] }], false).unwrap();
        // Rewrite to generation 1, then open gen 1 so OPEN_FILES pins it.
        append(&gen_base, vec![NewEntry { key: 1, kind: 1, payload: vec![2u8; 64 * 1024] }], true).unwrap();
        let gen1_path = gen_path(&gen_base, 1);
        assert!(gen1_path.is_file(), "gen 1 must exist");
        let pinned_gen1 = Store::open(&gen_base).unwrap();
        assert!(open_files().contains(&gen1_path), "gen 1 must be tracked in OPEN_FILES");
        // Rewrite again to generation 2 (newest).
        append(&gen_base, vec![NewEntry { key: 1, kind: 1, payload: vec![3u8; 64 * 1024] }], true).unwrap();
        let gen2_path = gen_path(&gen_base, 2);
        assert!(gen2_path.is_file(), "gen 2 must exist");

        // 3. Current-build store held open in OPEN_FILES (must NEVER be evicted even if oldest).
        let live_open = d.join("liveopen-0000000000000003.rcs");
        append(&live_open, vec![NewEntry { key: 1, kind: 1, payload: chunk.clone() }], false).unwrap();
        let pinned_live = Store::open(&live_open).unwrap();
        assert!(open_files().contains(&live_open));

        // 4. Four closed current-build stores with strictly ordered mtimes (oldest -> newest).
        let mut closed_paths = Vec::new();
        let base_time = std::time::SystemTime::now() - std::time::Duration::from_secs(600);
        for i in 0..4u64 {
            let p = d.join(format!("curcrate{i}-00000000000000{:02x}.rcs", 0x10 + i));
            append(&p, vec![NewEntry { key: i as u128 + 1, kind: 1, payload: chunk.clone() }], false).unwrap();
            let t = base_time + std::time::Duration::from_secs(i * 60);
            std::fs::File::options().write(true).open(&p).unwrap().set_modified(t).unwrap();
            closed_paths.push(p);
        }
        // Make `live_open` have the very oldest mtime to prove OPEN_FILES overrides LRU order.
        let oldest_t = base_time - std::time::Duration::from_secs(120);
        std::fs::File::options().write(true).open(&live_open).unwrap().set_modified(oldest_t).unwrap();
        // Make `gen2_path` newest so it stays.
        let newest_t = base_time + std::time::Duration::from_secs(600);
        std::fs::File::options().write(true).open(&gen2_path).unwrap().set_modified(newest_t).unwrap();

        // Budget allows: pinned_gen1 (~85 KiB) + gen2 (~85 KiB) + pinned_live (~277 KiB) + newest 2 closed (~554 KiB)
        // Compute exact budget = sum(pinned_gen1 + gen2 + pinned_live + closed[2] + closed[3]) + 16 KiB.
        let size_of = |p: &Path| std::fs::metadata(p).unwrap().len();
        let budget_bytes = size_of(&gen1_path)
            + size_of(&gen2_path)
            + size_of(&live_open)
            + size_of(&closed_paths[2])
            + size_of(&closed_paths[3])
            + 16 * 1024;

        // These five stores simulate files last used by a previous process.
        if let Some(paths) = LIVE.lock().unwrap().as_mut() {
            paths.remove(&old_build);
            for p in &closed_paths { paths.remove(p); }
        }
        let report = prune_to_budget(&d, budget_bytes);
        assert!(report.bytes_before > budget_bytes, "fixture must initially exceed budget");
        assert!(report.bytes_after <= budget_bytes, "after prune ({}) must be <= budget ({budget_bytes})", report.bytes_after);
        assert_eq!(report.stale_generations_removed, 1, "gen 0 (unopened stale gen) removed");
        assert_eq!(report.other_build_removed, 1, "old-build store removed first");
        assert_eq!(report.lru_removed, 2, "two oldest closed current-build stores LRU-evicted");

        // Verify exact survivors and removals on disk.
        assert!(!gen_base.exists(), "superseded unopened gen 0 must be deleted");
        assert!(gen1_path.is_file(), "superseded gen 1 in OPEN_FILES must be preserved");
        assert!(gen2_path.is_file(), "newest gen 2 must be preserved");
        assert!(!old_build.exists(), "other-build .rcs must be deleted");
        assert!(live_open.is_file(), "live OPEN_FILES store must be preserved despite oldest mtime");
        assert!(!closed_paths[0].exists(), "oldest closed store must be LRU-evicted");
        assert!(!closed_paths[1].exists(), "second-oldest closed store must be LRU-evicted");
        assert!(closed_paths[2].is_file(), "newer closed store must survive");
        assert!(closed_paths[3].is_file(), "newest closed store must survive");

        let actual_bytes: u64 = std::fs::read_dir(&d)
            .unwrap()
            .flatten()
            .filter_map(|e| {
                let n = e.file_name().into_string().ok()?;
                name_ours(&n).then(|| e.metadata().ok().map(|m| m.len())).flatten()
            })
            .sum();
        assert_eq!(actual_bytes, report.bytes_after);
        assert!(actual_bytes <= budget_bytes);

        drop((pinned_gen1, pinned_live));
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn prune_non_live_cleans_superseded_commit_stores_and_unit_graphs_keeping_live_set() {
        isolated_test!(prune_non_live_cleans_superseded_commit_stores_and_unit_graphs_keeping_live_set);
        let d = tmpdir("prune-non-live");
        let cache = d.join("cache");
        std::fs::create_dir_all(&cache).unwrap();

        let entry = |key| vec![NewEntry { key, kind: 1, payload: vec![key as u8; 4096] }];

        // Old-commit stores left over on disk from a previous git tree (not in LIVE / OPEN).
        let dead_crate = d.join("oldcrate-0000000000000001.rcs");
        let dead_front = d.join("front_graph-0000000000000002.rcs");
        let dead_collected = d.join("collected_graph-0000000000000003.rcs");
        for (i, p) in [&dead_crate, &dead_front, &dead_collected].into_iter().enumerate() {
            append(p, entry(i as u128 + 1), false).unwrap();
        }
        // Clear LIVE to simulate files written by an earlier boot/process.
        if let Some(paths) = LIVE.lock().unwrap().as_mut() {
            for p in [&dead_crate, &dead_front, &dead_collected] {
                paths.remove(p);
            }
        }
        // Opening the old front_graph unmarked (like `recipe.base` during incremental rebuild)
        // must NOT mark it live once closed.
        let base_handle = Store::open_unmarked(&dead_front).unwrap();
        drop(base_handle);

        // New-commit live boot set: crate store, front_graph, collected_graph, active run, open store.
        let live_crate = d.join("livecrate-0000000000000010.rcs");
        let live_front = d.join("front_graph-0000000000000011.rcs");
        let live_collected = d.join("collected_graph-0000000000000012.rcs");
        append(&live_crate, entry(10), false).unwrap();
        append(&live_front, entry(11), false).unwrap();
        append(&live_collected, entry(12), false).unwrap();
        // A store this process maps (OPEN_FILES) stays even once it is no longer live.
        let open_store = d.join("openonly-0000000000000013.rcs");
        append(&open_store, entry(13), false).unwrap();
        let open_guard = Store::open(&open_store).unwrap();
        if let Some(paths) = LIVE.lock().unwrap().as_mut() {
            paths.remove(&open_store);
        }
        let active_run = RunStore::create(&d, "front_run", 7).unwrap();

        // Unit-graph files under `<dir>/cache`: one active, one superseded from an old commit, one stale `.tmp`.
        let active_ug = cache.join("unit-graph-aaaaaaaaaaaaaaaa.bin");
        let dead_ug = cache.join("unit-graph-bbbbbbbbbbbbbbbb.bin");
        let dead_ug_tmp = cache.join("unit-graph-cccccccccccccccc.1.1.0.tmp");
        let unrelated = cache.join("keep-me.bin");
        std::fs::write(&active_ug, b"RLXUG002active").unwrap();
        std::fs::write(&dead_ug, b"RLXUG002stale-commit").unwrap();
        std::fs::write(&dead_ug_tmp, b"partial-tmp").unwrap();
        std::fs::write(&unrelated, b"unrelated").unwrap();
        relax_base::unit_cache::mark_unit_graph_live(&active_ug);

        // First confirm prune_to_budget with a huge budget also prunes superseded unit-graphs
        // when a live unit-graph is recorded, without touching unrelated files.
        let huge = prune_to_budget(&d, u64::MAX);
        assert_eq!(huge.unit_graphs_removed, 1, "superseded unit-graph .bin pruned even under budget");
        assert!(!dead_ug.exists());
        assert!(active_ug.is_file());
        assert!(dead_crate.is_file(), "under budget, non-live .rcs waits for prune_non_live");

        // Re-create dead unit-graph .bin and run commit-change prune_non_live.
        std::fs::write(&dead_ug, b"RLXUG002stale-commit").unwrap();
        let report = prune_non_live(&d);
        assert_eq!(report.lru_removed, 3, "dead crate + front_graph + collected_graph removed");
        assert_eq!(report.unit_graphs_removed, 2, "dead unit-graph .bin and .tmp removed");
        assert_eq!(report.files_removed, 5);
        assert!(!dead_crate.exists() && !dead_front.exists() && !dead_collected.exists());
        assert!(!dead_ug.exists() && !dead_ug_tmp.exists());

        // Every live/open/active store, active unit-graph, and unrelated file survives intact.
        assert!(live_crate.is_file());
        assert!(live_front.is_file());
        assert!(live_collected.is_file());
        assert!(open_store.is_file());
        assert!(active_run.path.is_file());
        assert!(active_ug.is_file());
        assert!(unrelated.is_file());

        drop((open_guard, active_run));
        std::fs::remove_dir_all(d).unwrap();
    }
}

// The code pool owns no front Store, generation list or build pin. Keep the
// authority per root for the whole run, including across app/domain teardown.
use crate::cache::pool_desktop::DesktopPool;
use crate::cache::pool_publish::PoolPublisher;
use std::sync::Arc;

static DESKTOP_POOLS: std::sync::Mutex<Vec<(PathBuf, Arc<PoolPublisher<DesktopPool>>)>> = std::sync::Mutex::new(Vec::new());

/// Prepare the cold reader under the launch lease. Both the desktop and
/// PAL backends detach open handles with their lengths, so demand never
/// consults a path or the current selector again.
pub fn detach_pack<B: crate::cache::pool_runtime::LiveBackend>(
    pin: &crate::cache::pool_runtime::PoolGenerationLease<PoolPublisher<B>>,
    pack: relax_pool_wire::page::BlockPack, cancel: &dyn relax_pool_wire::Cancel,
) -> Result<crate::cache::pool_pack::DetachedPack, crate::cache::pool_pack::PoolOpError> {
    use relax_pool_wire::{PoolFile, PoolFileKind, WireError};
    crate::cache::pool_io::check_cancel(cancel)?;
    let (pool, lease) = pin.backend();
    let file = PoolFile { kind: PoolFileKind::Pack, id: pack.entry.pack_id };
    if lease.file_len(file)? != pack.entry.file_len {
        return Err(WireError::Invalid { field: "detached pack length" }.into());
    }
    crate::cache::pool_pack::DetachedPack::open(pack, pool.detach(lease, &[file])?, cancel)
}

/// Open the writable authority. Read-only and verify readers use DesktopPool directly.
pub fn desktop_pool(root: &Path) -> Result<Arc<PoolPublisher<DesktopPool>>, String> {
    // (this settles the root for a publisher that is found below too)
    let backend = DesktopPool::open(root, crate::cache::Mode::On)?;
    let path = root.canonicalize().map_err(|e| e.to_string())?;
    let mut pools = DESKTOP_POOLS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, p)) = pools.iter().find(|(k, _)| k == &path) { return Ok(p.clone()) }
    let pool = Arc::new(PoolPublisher::new(backend));
    pools.push((path, pool.clone()));
    Ok(pool)
}

/// Reopen after an uncertain rename. Keep the old authority frozen for any
/// outstanding clients. Never hold the registry lock across disk I/O.
pub fn recover_desktop_pool(root: &Path, cancel: &dyn relax_pool_wire::Cancel) -> Result<Arc<PoolPublisher<DesktopPool>>, String> {
    let old = desktop_pool(root)?;
    if !old.is_frozen() { return Ok(old) }
    let fresh = Arc::new(old.recover(cancel)?);
    let mut pools = DESKTOP_POOLS.lock().unwrap_or_else(|e| e.into_inner());
    let Some((_, slot)) = pools.iter_mut().find(|(_, p)| Arc::ptr_eq(p, &old)) else {
        drop(pools);
        return desktop_pool(root);
    };
    *slot = fresh.clone();
    Ok(fresh)
}

#[cfg(feature = "makepados")]
static OS_POOL: std::sync::OnceLock<Arc<PoolPublisher<pool_pal::PoolStore>>> = std::sync::OnceLock::new();

/// One authority for the boot-scoped PAL namespace. A failed Store is writable
/// again only after remount. The JIT host passes its pinned source_versions pair.
#[cfg(feature = "makepados")]
pub fn makepados_pool() -> &'static Arc<PoolPublisher<pool_pal::PoolStore>> {
    OS_POOL.get_or_init(|| crate::zone_alloc::kept_with(|| Arc::new(pool_pal::publisher())))
}

// Keep the PAL file path testable without linking the kernel's hold/publish ABI.
#[cfg(any(feature = "makepados", test))]
mod pool_pal_files {
    use crate::cache::pool_io::{pool_error, read_exact_at, PoolLayout};
    use crate::pack::Bytes;
    use relax_pool_wire::{checked_range, MappedBytes, PoolError, PoolFile};
    use relax_session::sync::Mutex;
    use std::collections::VecDeque;
    use std::fs::File;
    use std::sync::{Arc, OnceLock, Weak};

    // Bound only idle descriptor retention. Detached readers and mappings
    // keep their own references and can outlive eviction or collection.
    const KEEP_OPEN: usize = 32;

    #[derive(Default)]
    pub(super) struct OpenFiles(Mutex<VecDeque<Arc<Slot>>>);

    struct Slot {
        key: PoolFile,
        opened: OnceLock<Result<Arc<OpenFile>, PoolError>>,
    }

    pub(super) struct OpenFile {
        file: File,
        pub(super) len: u64,
        map: OnceLock<Mutex<Weak<Bytes>>>,
    }

    impl OpenFiles {
        // A PoolFile is the complete path within this pool. Only the thread
        // opening a new slot formats it, outside the cache lock.
        pub(super) fn open(&self, layout: &PoolLayout, key: PoolFile) -> Result<Arc<OpenFile>, PoolError> {
            let _kept = crate::zone_alloc::kept();
            let mut files = self.0.lock().unwrap_or_else(|e| e.into_inner());
            let slot = match files.iter().position(|s| s.key == key) {
                Some(i) => files.remove(i).unwrap(),
                None => Arc::new(Slot { key, opened: OnceLock::new() }),
            };
            let evicted = if files.len() == KEEP_OPEN { files.pop_back() } else { None };
            files.push_front(slot.clone());
            drop(files);
            drop(evicted);

            let result = slot.opened.get_or_init(|| {
                let file = File::open(layout.file(key)).map_err(pool_error)?;
                let len = file.metadata().map_err(pool_error)?.len();
                Ok(Arc::new(OpenFile { file, len, map: OnceLock::new() }))
            });
            if result.is_err() {
                // Retry a transient failure next time, without removing a
                // replacement installed after this slot was invalidated.
                self.0.lock().unwrap_or_else(|e| e.into_inner()).retain(|s| !Arc::ptr_eq(s, &slot));
            }
            result.clone()
        }

        pub(super) fn invalidate(&self, key: PoolFile) {
            let mut files = self.0.lock().unwrap_or_else(|e| e.into_inner());
            let removed = files.iter().position(|s| s.key == key).and_then(|i| files.remove(i));
            drop(files);
            drop(removed);
        }
    }

    impl OpenFile {
        pub(super) fn read_at(&self, offset: u64, out: &mut [u8]) -> Result<(), PoolError> {
            let end = checked_range(offset, out.len() as u64, self.len, "pool read")?;
            // Share a live view for ranges. Leave whole reads to the PAL
            // for its record CRC, and never wait for or create a mapping.
            if out.len() as u64 != self.len {
                if let Some(bytes) = self.map.get().and_then(|m| m.try_lock().ok()?.upgrade()) {
                    out.copy_from_slice(&bytes[offset as usize..end as usize]);
                    return Ok(());
                }
            }
            read_exact_at(&self.file, offset, out).map_err(pool_error)
        }

        pub(super) fn map(&self) -> Option<Arc<dyn MappedBytes>> {
            let len = usize::try_from(self.len).ok()?;
            if len > isize::MAX as usize { return None; }
            let _kept = crate::zone_alloc::kept();
            let mut slot = self.map.get_or_init(Mutex::default).lock().unwrap_or_else(|e| e.into_inner());
            if let Some(map) = slot.upgrade() { return Some(map); }
            // PAL snapshots and immutable pool files never shrink. Map the
            // same handle whose length was checked, and share the owning
            // view without retaining an unused mapping in the cache.
            let (Some(bytes), _) = crate::pack::map_range(&self.file, 0, len)? else { return None };
            let map = Arc::new(bytes);
            *slot = Arc::downgrade(&map);
            Some(map)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use relax_pool_wire::{FileId16, PoolFileKind};
        use std::fs;

        fn layout() -> PoolLayout {
            let root = std::env::temp_dir().join(format!("relax-pool-pal-{}-{}", std::process::id(), crate::pack::nonce()));
            let layout = PoolLayout::new(&root);
            for kind in [PoolFileKind::Pack, PoolFileKind::Index] { fs::create_dir_all(layout.kind_dir(kind)).unwrap(); }
            layout
        }

        #[test]
        fn pool_store_shares_handles_and_maps_until_replaced() {
            let layout = layout();
            let files = OpenFiles::default();
            let key = PoolFile { kind: PoolFileKind::Index, id: FileId16([1; 16]) };
            let path = layout.file(key);
            assert!(matches!(files.open(&layout, key), Err(PoolError::NotFound)));
            let data: Vec<_> = (0..32773).map(|i| (i * 13) as u8).collect();
            fs::write(&path, &data).unwrap();
            let opened = files.open(&layout, key).unwrap();
            let mut prefix = [0; 8];
            opened.read_at(0, &mut prefix).unwrap();
            assert_eq!(prefix, data[..8]);
            assert!(opened.map.get().is_none(), "a range read must not map the whole file");
            let map = opened.map().unwrap();
            assert_eq!(map.as_ref().as_ref(), data);
            let check = |offset: usize| {
                let f = files.open(&layout, key).unwrap();
                assert!(Arc::ptr_eq(&f, &opened));
                assert!(Arc::ptr_eq(&f.map().unwrap(), &map));
                let mut out = [0; 8];
                f.read_at(offset as u64, &mut out).unwrap();
                assert_eq!(out, data[offset..offset + 8]);
            };
            std::thread::scope(|s| {
                for offset in [0, 4093, 8189, 16381, 32765] { s.spawn(move || check(offset)); }
            });
            opened.read_at(opened.len, &mut []).unwrap();
            assert!(opened.read_at(opened.len, &mut [0]).is_err());
            assert!(opened.read_at(u64::MAX, &mut [0]).is_err());

            // Replace, never truncate a mapped file. A reader of the old
            // snapshot keeps its bytes even after both descriptors close.
            let next = layout.root().join("next");
            fs::write(&next, b"new").unwrap();
            fs::rename(next, &path).unwrap();
            files.invalidate(key);
            drop(opened);
            let replacement = files.open(&layout, key).unwrap();
            assert_eq!(replacement.len, 3);
            let new = replacement.map().unwrap();
            assert_eq!(new.as_ref().as_ref(), b"new");
            let weak = Arc::downgrade(&new);
            drop(new);
            assert!(weak.upgrade().is_none(), "an idle descriptor must not pin mapped pages");
            replacement.read_at(1, &mut prefix[..2]).unwrap();
            assert_eq!(&prefix[..2], b"ew");
            drop(replacement);
            fs::remove_file(&path).unwrap();
            files.invalidate(key);
            assert!(matches!(files.open(&layout, key), Err(PoolError::NotFound)));
            drop(files);
            assert_eq!(map.as_ref().as_ref(), data);
            drop(map);
            fs::remove_dir_all(layout.root()).unwrap();
        }

        #[test]
        fn pool_store_eviction_preserves_live_readers() {
            let layout = layout();
            let files = OpenFiles::default();
            let pack = |i| PoolFile { kind: PoolFileKind::Pack, id: FileId16([i; 16]) };
            let index = PoolFile { kind: PoolFileKind::Index, ..pack(0) };
            fs::write(layout.file(index), []).unwrap();
            let first = files.open(&layout, index).unwrap();
            assert!(first.map().is_none());
            for i in 0..KEEP_OPEN as u8 {
                fs::write(layout.file(pack(i)), [i]).unwrap();
                assert_eq!(files.open(&layout, pack(i)).unwrap().len, 1);
            }
            assert_eq!(Arc::strong_count(&first), 1);
            first.read_at(0, &mut []).unwrap();
            let last = Arc::downgrade(&files.open(&layout, pack(KEEP_OPEN as u8 - 1)).unwrap());
            assert!(last.upgrade().is_some());
            drop(files);
            assert!(last.upgrade().is_none());
            drop(first);
            fs::remove_dir_all(layout.root()).unwrap();
        }
    }
}

// The compiler's makepados feature is also checked without the kernel's custom cfg.
#[cfg(feature = "makepados")]
pub mod pool_pal {
    use super::pool_pal_files::OpenFiles;
    use crate::cache::pool_gc::{self, parse_file_name, CollectBackend, CollectSession, Debris, GcPolicy, GcReport, PoolScan};
    use crate::cache::pool_desktop::IndexSpan;
    use crate::cache::pool_io::{check_cancel, compare_stream, pool_error, PoolLayout};
    use crate::cache::pool_pack::{MutationGate, PoolOpError};
    use crate::cache::pool_live::ReadFile;
    use crate::cache::pool_publish::{write_parts, PoolBackend, PoolPublisher, StageFill, StageWriter, STAGE_CHUNK};
    use crate::cache::pool_runtime::LiveBackend;
    use relax_pool_wire::{Cancel, MappedBytes, PoolError, PoolFile, PoolFileKind, PoolLease, PoolReader, PoolStager, PublishOutcome,
        SelectorV2, SourceFence, StageOutcome, WireError, WireReader, SELECTOR_LEN};
    use relax_session::sync::Mutex;
    use std::collections::HashMap;
    use std::fs;
    use std::path::Path;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Weak};

    const POOL: &[u8] = b"/cache/code/selector.bin";
    const LEASE: u32 = 1;
    const CLAIM: u32 = 2;
    const COLLECT: u32 = 3;

    // PAL v20 StoreHold and StorePublishResult (os/abi). The compiler does
    // not depend on the kernel. Keep the explicit padding and size checks.
    #[repr(C)]
    struct HoldResult {
        handle: u64,
        len: u32,
        pad: u32,
        selector: [u8; SELECTOR_LEN],
    }

    #[repr(C)]
    struct PublishResult {
        generation: u64,
        store_seq: u64,
        source_seq: u64,
        len: u32,
        pad: u32,
        observed: [u8; SELECTOR_LEN],
    }

    const _: () = assert!(std::mem::size_of::<HoldResult>() == 208 && std::mem::size_of::<PublishResult>() == 224);

    #[cfg(test)]
    mod test_pal;
    #[cfg(test)]
    pub(crate) use test_pal::test_publisher;
    #[cfg(test)]
    use test_pal::*;

    #[cfg(not(test))]
    unsafe extern "C" {
        fn __mkp_store_hold(kind: u32, pool: *const u8, pool_len: usize, key: *const u8, key_len: usize, out: *mut HoldResult) -> i32;
        fn __mkp_store_release(handle: u64) -> i32;
        fn __mkp_store_list_holds(pool: *const u8, pool_len: usize, out: *mut u8, cap: usize) -> i64;
        fn __mkp_store_stage_open(key: *const u8, key_len: usize, total_len: u64, out_handle: *mut u64) -> i32;
        fn __mkp_store_stage_write(handle: u64, data: *const u8, len: usize) -> i32;
        fn __mkp_store_stage_close(handle: u64, commit: u32, out_ident: *mut u64) -> i32;
        fn __mkp_store_collect_delete(handle: u64, key: *const u8, key_len: usize) -> i32;
        fn __mkp_store_compare_publish(key: *const u8, key_len: usize, expected: *const u8, candidate: *const u8,
            source_seq: u64, overlay_gen: u64, out: *mut PublishResult) -> i32;
    }

    fn error(status: i32) -> PoolError {
        match status {
            -2 => PoolError::NotFound,
            -12 | -28 => PoolError::NoSpace,
            -13 | -30 => PoolError::ReadOnly,
            -17 => PoolError::Exists,
            -74 => WireError::Invalid { field: "PAL selector" }.into(),
            _ => PoolError::Io,
        }
    }

    fn selector(len: u32, bytes: &[u8; SELECTOR_LEN]) -> Result<Option<SelectorV2>, PoolError> {
        if len == 0 { return Ok(None) }
        if len as usize != SELECTOR_LEN { return Err(PoolError::Io) }
        Ok(Some(SelectorV2::decode(bytes)?))
    }

    struct Hold { handle: u64, lease: bool }

    static LEASES_ENDED: AtomicU64 = AtomicU64::new(0);

    /// How many leases of a generation ended. Files that a sweep left because a lease reads them
    /// can go only once this has changed.
    pub fn leases_ended() -> u64 { LEASES_ENDED.load(Ordering::Acquire) }

    impl Drop for Hold {
        fn drop(&mut self) {
            // SAFETY: this is the unique owner of the handle returned by store_hold.
            let status = unsafe { __mkp_store_release(self.handle) };
            if status != 0 { eprintln!("pool hold release failed ({status})"); }
            if self.lease { LEASES_ENDED.fetch_add(1, Ordering::Release); }
        }
    }

    fn hold(kind: u32, key: &[u8]) -> Result<(Hold, Option<SelectorV2>), PoolError> {
        let mut out = HoldResult { handle: 0, len: 0, pad: 0, selector: [0; SELECTOR_LEN] };
        // SAFETY: both slices and the full output object live across the synchronous call.
        let status = unsafe { __mkp_store_hold(kind, POOL.as_ptr(), POOL.len(), key.as_ptr(), key.len(), &mut out) };
        if status != 0 { return Err(error(status)) }
        let guard = Hold { handle: out.handle, lease: kind == LEASE };
        Ok((guard, selector(out.len, &out.selector)?))
    }

    pub struct PoolStore {
        layout: PoolLayout,
        open: Mutex<Weak<OpenFiles>>,
    }

    impl PoolStore {
        // The authority lives for the boot. Share immutable snapshots across
        // active readers but close them when the last lease goes away.
        fn files(&self) -> Arc<OpenFiles> {
            let mut open = self.open.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(files) = open.upgrade() { return files; }
            let files = crate::zone_alloc::kept_with(|| Arc::new(OpenFiles::default()));
            *open = Arc::downgrade(&files);
            files
        }
    }

    pub(super) fn publisher() -> PoolPublisher<PoolStore> {
        PoolPublisher::new(PoolStore { layout: PoolLayout::new(Path::new("/cache/code")), open: Mutex::default() })
    }

    pub struct Lease {
        files: Arc<OpenFiles>,
        hold: Arc<Hold>,
        selector: SelectorV2,
    }

    impl PoolLease for Lease {
        fn selector(&self) -> &SelectorV2 { &self.selector }
    }

    impl PoolReader for PoolStore {
        type Lease = Lease;

        fn pin_generation(&self) -> Result<Option<Lease>, PoolError> {
            let _kept = crate::zone_alloc::kept();
            match hold(LEASE, &[]) {
                Ok((guard, Some(selector))) => Ok(Some(Lease { files: self.files(), hold: Arc::new(guard), selector })),
                Ok((_, None)) => Err(PoolError::Io),
                Err(PoolError::NotFound) => Ok(None),
                Err(e) => Err(e),
            }
        }

        fn file_len(&self, lease: &Lease, file: PoolFile) -> Result<u64, PoolError> {
            Ok(lease.files.open(&self.layout, file)?.len)
        }

        fn map_file(&self, lease: &Lease, file: PoolFile) -> Result<Option<Arc<dyn MappedBytes>>, PoolError> {
            Ok(lease.files.open(&self.layout, file)?.map())
        }

        fn read_at(&self, lease: &Lease, file: PoolFile, offset: u64, out: &mut [u8]) -> Result<(), PoolError> {
            lease.files.open(&self.layout, file)?.read_at(offset, out)
        }
    }

    impl LiveBackend for PoolStore {
        /// Each file is opened once, and the generation stays leased as long as the reader is kept.
        fn detach(&self, lease: &Lease, files: &[PoolFile]) -> Result<ReadFile, PoolError> {
            let _kept = crate::zone_alloc::kept();
            let mut open = HashMap::with_capacity(files.len());
            for &file in files {
                match lease.files.open(&self.layout, file) {
                    Ok(f) => { open.insert(file, f); }
                    Err(PoolError::NotFound) => {}
                    Err(e) => return Err(e),
                }
            }
            let hold = lease.hold.clone();
            Ok(Box::new(move |file, offset, out| {
                let _held = &hold;
                open.get(&file).ok_or(PoolError::NotFound)?.read_at(offset, out)
            }))
        }
    }

    pub struct Stage(Vec<Hold>);

    impl PoolStager for PoolStore {
        type Stage = Stage;

        fn paged_index(&self) -> bool { true }

        fn begin_stage(&self) -> Result<Stage, PoolError> { Ok(Stage(Vec::new())) }

        fn stage_immutable(&self, stage: &mut Stage, file: PoolFile, bytes: &[u8], cancel: &dyn Cancel) -> Result<StageOutcome, PoolError> {
            self.stage_page_stream(stage, file, bytes.len() as u64, &mut write_parts(&[bytes]), cancel)
        }
    }

    /// A pool file streamed into the store (PAL v23). Dropped before its commit, it leaves
    /// nothing behind.
    struct StoreStream(u64);

    impl StoreStream {
        /// A stream of `len` bytes for the new `key`; None when the key is present. Waits while
        /// every kernel stream is in use.
        fn open(key: &[u8], len: u64, cancel: &dyn Cancel) -> Result<Option<Self>, PoolError> {
            let mut waited = false;
            loop {
                check_cancel(cancel)?;
                let mut handle = 0;
                // SAFETY: the key and the handle slot live across the synchronous call.
                match unsafe { __mkp_store_stage_open(key.as_ptr(), key.len(), len, &mut handle) } {
                    0 => return Ok(Some(Self(handle))),
                    -17 => return Ok(None),
                    -11 => {
                        if !waited { eprintln!("relax pool: every store stream is in use; waiting for one"); }
                        waited = true;
                        std::thread::sleep(std::time::Duration::from_millis(1));
                    }
                    n => return Err(error(n)),
                }
            }
        }

        fn write(&mut self, chunk: &[u8]) -> Result<(), PoolError> {
            // SAFETY: the chunk lives across the synchronous call.
            match unsafe { __mkp_store_stage_write(self.0, chunk.as_ptr(), chunk.len()) } {
                0 => Ok(()),
                n => Err(error(n)),
            }
        }

        /// Creates the key in one store commit: false when it appeared meanwhile.
        fn commit(self) -> Result<bool, PoolError> {
            let handle = std::mem::ManuallyDrop::new(self).0;
            // SAFETY: closing ends the handle; a null identity slot is allowed.
            match unsafe { __mkp_store_stage_close(handle, 1, std::ptr::null_mut()) } {
                0 => Ok(true),
                -17 => Ok(false),
                n => Err(error(n)),
            }
        }
    }

    impl Drop for StoreStream {
        fn drop(&mut self) {
            // SAFETY: the stream's only owner ends it without creating its key.
            let status = unsafe { __mkp_store_stage_close(self.0, 0, std::ptr::null_mut()) };
            // -EBADF: a failed write already ended it.
            if status != 0 && status != -9 { eprintln!("pool stream discard failed ({status})"); }
        }
    }

    /// Hands a streamed file to the store in whole `STAGE_CHUNK` writes, the last one shorter.
    /// Smaller pieces wait in one carry buffer of at most that size.
    struct StreamWriter<'a> {
        stream: StoreStream,
        carry: Vec<u8>,
        left: u64,
        cancel: &'a dyn Cancel,
    }

    impl StreamWriter<'_> {
        fn send(stream: &mut StoreStream, cancel: &dyn Cancel, chunk: &[u8]) -> Result<(), PoolError> {
            check_cancel(cancel)?;
            stream.write(chunk)
        }

        fn finish(mut self) -> Result<StoreStream, PoolError> {
            if self.left != 0 { return Err(WireError::Invalid { field: "staged file length" }.into()) }
            if !self.carry.is_empty() { Self::send(&mut self.stream, self.cancel, &self.carry)?; }
            Ok(self.stream)
        }
    }

    impl StageWriter for StreamWriter<'_> {
        fn write(&mut self, mut bytes: &[u8]) -> Result<(), PoolError> {
            if bytes.len() as u64 > self.left { return Err(WireError::Invalid { field: "staged file length" }.into()) }
            let total = bytes.len() as u64 + self.left;
            self.left -= bytes.len() as u64;
            while !bytes.is_empty() {
                if self.carry.is_empty() && bytes.len() >= STAGE_CHUNK {
                    let (chunk, rest) = bytes.split_at(STAGE_CHUNK);
                    Self::send(&mut self.stream, self.cancel, chunk)?;
                    bytes = rest;
                    continue;
                }
                if self.carry.capacity() == 0 {
                    self.carry.try_reserve_exact((STAGE_CHUNK as u64).min(total) as usize).map_err(|_| PoolError::NoSpace)?;
                }
                let (now, rest) = bytes.split_at((STAGE_CHUNK - self.carry.len()).min(bytes.len()));
                self.carry.extend_from_slice(now);
                bytes = rest;
                if self.carry.len() == STAGE_CHUNK {
                    Self::send(&mut self.stream, self.cancel, &self.carry)?;
                    self.carry.clear();
                }
            }
            Ok(())
        }
    }

    impl PoolBackend for PoolStore {
        fn layout(&self) -> Option<&PoolLayout> { Some(&self.layout) }

        fn stage_page(&self, stage: &mut Stage, file: PoolFile, parts: &[&[u8]], span: Option<IndexSpan<'_>>,
            cancel: &dyn Cancel) -> Result<StageOutcome, PoolError> {
            if span.is_some() { return Err(WireError::Invalid { field: "staged index span" }.into()) }
            let len = parts.iter().try_fold(0u64, |len, part| len.checked_add(part.len() as u64))
                .ok_or(WireError::Overflow { field: "staged file length" })?;
            self.stage_page_stream(stage, file, len, &mut write_parts(parts), cancel)
        }

        /// Streams the file into the store a `STAGE_CHUNK` at a time: neither this process nor the
        /// kernel holds it whole. A file already there is compared a `CHUNK` at a time instead.
        fn stage_page_stream(&self, stage: &mut Stage, file: PoolFile, len: u64, fill: &mut StageFill<'_>,
            cancel: &dyn Cancel) -> Result<StageOutcome, PoolError> {
            check_cancel(cancel)?;
            let path = self.layout.file(file);
            let key = path.as_os_str().as_encoded_bytes();
            let (claim, _) = hold(CLAIM, key)?;
            stage.0.try_reserve(1).map_err(|_| PoolError::NoSpace)?;
            let written = match StoreStream::open(key, len, cancel)? {
                Some(stream) => {
                    let mut writer = StreamWriter { stream, carry: Vec::new(), left: len, cancel };
                    fill(&mut writer)?;
                    writer.finish()?.commit()?
                }
                None => false,
            };
            let outcome = if written {
                // The commit holds exactly the bytes streamed: reading them back proves nothing more.
                let open = self.open.lock().unwrap_or_else(|e| e.into_inner()).upgrade();
                if let Some(files) = open { files.invalidate(file); }
                StageOutcome::Written
            } else {
                compare_stream(&path, len, fill, cancel)?.ok_or(PoolError::NotFound)?
            };
            stage.0.push(claim);
            Ok(outcome)
        }

        fn compare(&self, expected: Option<&SelectorV2>, source: &SourceFence, overlay_gen: u64, candidate: &SelectorV2)
            -> Result<PublishOutcome, PoolError> {
            // u64::MAX is the PAL's explicit fence bypass, never a proof.
            if source.sequence == u64::MAX { return Err(PoolError::ReadOnly) }
            SelectorV2::validate_advance(expected, candidate)?;
            let old = expected.map(SelectorV2::encode).transpose()?;
            let next = candidate.encode()?;
            let mut out = PublishResult { generation: 0, store_seq: 0, source_seq: 0, len: 0, pad: 0, observed: [0; SELECTOR_LEN] };
            // SAFETY: nullable expected and candidate each point to a complete encoded
            // selector when present. The shim writes exactly one v20 result.
            let status = unsafe { __mkp_store_compare_publish(POOL.as_ptr(), POOL.len(), old.as_ref().map_or(std::ptr::null(), |b| b.as_ptr()),
                next.as_ptr(), source.sequence, overlay_gen, &mut out) };
            match status {
                0 if out.generation == candidate.current.generation => Ok(PublishOutcome::Committed { generation: out.generation }),
                1 => Ok(PublishOutcome::Unchanged { observed: selector(out.len, &out.observed)? }),
                n if n < 0 => Err(error(n)),
                // INDETERMINATE (2), or an unrecognizable post-write response.
                _ => Ok(PublishOutcome::Unknown),
            }
        }

        fn collect(&self, gate: &MutationGate, policy: &GcPolicy, cancel: &dyn Cancel) -> Result<GcReport, PoolOpError> {
            loop {
                check_cancel(cancel)?;
                match pool_gc::collect(self, gate, policy, cancel) {
                    // A competing hold invalidated our mark. The old COLLECT was
                    // dropped on return. Acquire a new one and rescan from scratch.
                    Err(PoolOpError::Pool(PoolError::Exists)) => continue,
                    result => return result,
                }
            }
        }
    }

    pub struct Collector<'a> {
        layout: &'a PoolLayout,
        files: Arc<OpenFiles>,
        guard: Hold,
        selector: Option<SelectorV2>,
    }

    impl CollectBackend for PoolStore {
        type Session<'a> = Collector<'a>;

        fn begin_collect(&self) -> Result<Collector<'_>, PoolError> {
            let (guard, selector) = hold(COLLECT, &[])?;
            Ok(Collector { layout: &self.layout, files: self.files(), guard, selector })
        }
    }

    fn list_holds() -> Result<Vec<u8>, PoolError> {
        let mut bytes = Vec::new();
        loop {
            // SAFETY: the shim writes only when the slice is large enough, otherwise
            // returning the new size (the set may grow between the two calls).
            let n = unsafe { __mkp_store_list_holds(POOL.as_ptr(), POOL.len(), bytes.as_mut_ptr(), bytes.len()) };
            if n < 0 { return Err(error(n as i32)) }
            let n = usize::try_from(n).map_err(|_| PoolError::NoSpace)?;
            if n <= bytes.len() {
                bytes.truncate(n);
                return Ok(bytes);
            }
            bytes.try_reserve_exact(n - bytes.len()).map_err(|_| PoolError::NoSpace)?;
            bytes.resize(n, 0);
        }
    }

    impl CollectSession for Collector<'_> {
        fn scan(&mut self) -> Result<PoolScan, PoolError> {
            let mut scan = PoolScan { selector: self.selector, ..PoolScan::default() };
            for kind in [PoolFileKind::Index, PoolFileKind::Pack] {
                let entries = match fs::read_dir(self.layout.kind_dir(kind)) {
                    Ok(entries) => entries,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(e) => return Err(pool_error(e)),
                };
                for entry in entries {
                    let entry = entry.map_err(pool_error)?;
                    let Some(file) = entry.file_name().to_str().and_then(parse_file_name).filter(|f| f.kind == kind) else { continue };
                    scan.files.push((file, entry.metadata().map_err(pool_error)?.len()));
                }
            }
            let bytes = list_holds()?;
            let mut r = WireReader::new(&bytes);
            while r.remaining() != 0 {
                let kind = u32::from(r.u8()?);
                let len = usize::from(r.u8()?);
                let data = r.take(len)?;
                match kind {
                    LEASE => scan.leases.push(SelectorV2::decode(data)?),
                    CLAIM => {
                        let path = Path::new(std::str::from_utf8(data).map_err(|_| PoolError::Io)?);
                        if let Some(file) = path.file_name().and_then(|n| n.to_str()).and_then(parse_file_name) {
                            if self.layout.file(file) == path { scan.claims.push(file); }
                        }
                    }
                    _ => return Err(PoolError::Io),
                }
            }
            Ok(scan)
        }

        fn read_at(&mut self, file: PoolFile, offset: u64, out: &mut [u8]) -> Result<(), PoolError> {
            self.files.open(self.layout, file)?.read_at(offset, out)
        }

        fn remove(&mut self, file: PoolFile) -> Result<(), PoolError> {
            let path = self.layout.file(file);
            let key = path.as_os_str().as_encoded_bytes();
            // SAFETY: the session owns the collector and the key lives until return.
            match unsafe { __mkp_store_collect_delete(self.guard.handle, key.as_ptr(), key.len()) } {
                0 => { self.files.invalidate(file); Ok(()) }
                -11 | -16 => Err(PoolError::Exists), // EAGAIN or EBUSY: new lease or claim
                status => Err(error(status)),
            }
        }

        fn clean_debris(&mut self) -> Result<Debris, PoolError> { Ok(Debris::default()) }
    }
}
