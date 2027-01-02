//! A copy-on-write disk: a read-only base and a private delta that takes every write.
//!
//! [`CowDisk`] never writes its base. The first write to a block copies what the write leaves
//! of it into a free slot of the delta and then points the index at the slot, so a failed or
//! refused write leaves the old block readable. Dropping the index ([`CowDisk::reset`]) is the
//! whole way back to the base image.
//!
//! The index is sparse: a tree of 512-entry leaves, one entry per block, present only where the
//! guest wrote. Its size follows the dirty data (8 bytes per block), never the disk. Larger
//! blocks make it smaller and copy more on a small write.
//!
//! [`BlockBackend::save_state`] writes the index as runs. The delta's bytes are not in it: the
//! host freezes the delta beside the guest's RAM and gives each clone a private view, for
//! which a clone of a [`RamDelta`], a clone of a file or a further `CowDisk` over it all serve.
//! An `Arc<Mutex<RamDelta>>` as the delta leaves the host a handle to clone it by.
//!
//! [`VolumeDisk`] keeps the writes in a store that holds the whole disk instead, and so costs the
//! host next to no RAM and can outlive the machine that wrote it.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::snapshot::{save_count, SaveState, SnapError, StateReader};
use crate::virtio_blk::BlockBackend;

pub const BLOCK_4K: u32 = 4096;
pub const BLOCK_64K: u32 = 65536;

const LEAF: usize = 512;
/// Index entries: the base's block, zeros, or the delta slot `entry - SLOT`.
const BASE: u64 = 0;
const ZERO: u64 = 1;
const SLOT: u64 = 2;

/// Which delta slots hold a block. The lowest free one is always next, so the same index
/// gives the same allocations in the machine that saved it and in every clone.
#[derive(Clone, Default)]
struct Slots {
    words: Vec<u64>,
    /// No word before this one has a free bit.
    first_free: usize,
    used: u64,
}

impl Slots {
    /// Claims `slot`; `false` if it is taken.
    fn claim(&mut self, slot: u64) -> bool {
        let (word, bit) = ((slot / 64) as usize, 1 << (slot % 64));
        if word >= self.words.len() {
            self.words.resize(word + 1, 0);
        }
        let free = self.words[word] & bit == 0;
        self.words[word] |= bit;
        self.used += u64::from(free);
        free
    }

    fn take(&mut self, capacity: u64) -> Option<u64> {
        while self.words.get(self.first_free).is_some_and(|&word| word == u64::MAX) {
            self.first_free += 1;
        }
        let word = self.words.get(self.first_free).copied().unwrap_or(0);
        let slot = self.first_free as u64 * 64 + u64::from(word.trailing_ones());
        (slot < capacity && self.claim(slot)).then_some(slot)
    }

    fn release(&mut self, slot: u64) {
        let word = (slot / 64) as usize;
        self.words[word] &= !(1 << (slot % 64));
        self.first_free = self.first_free.min(word);
        self.used -= 1;
    }
}

pub struct CowDisk<B, D> {
    base: B,
    delta: D,
    len: u64,
    shift: u32,
    index: BTreeMap<u64, Box<[u64; LEAF]>>,
    slots: Slots,
    full: bool,
    /// One block, for a write that covers only part of it.
    scratch: Vec<u8>,
}

/// A stretch of blocks with one source: consecutive in the base, zeros, or consecutive slots.
#[derive(Clone, Copy)]
struct Run {
    block: u64,
    count: u64,
    entry: u64,
}

impl Run {
    /// Whether `entry` at the block after this run continues it.
    fn continues(&self, entry: u64) -> bool {
        entry == if self.entry >= SLOT { self.entry + self.count } else { self.entry }
    }
}

impl<B: BlockBackend, D: BlockBackend> CowDisk<B, D> {
    /// `block_size` is [`BLOCK_4K`], [`BLOCK_64K`] or another power of two from 512 bytes.
    /// `None` for any other size. The delta's length is the most the overlay can hold.
    pub fn new(base: B, delta: D, block_size: u32) -> Option<Self> {
        if !block_size.is_power_of_two() || block_size < 512 {
            return None;
        }
        Some(Self {
            len: base.len(), base, delta, shift: block_size.trailing_zeros(),
            index: BTreeMap::new(), slots: Slots::default(), full: false, scratch: vec![0; block_size as usize],
        })
    }

    /// Forgets every write: the disk is the base image again.
    pub fn reset(&mut self) -> bool {
        self.index.clear();
        let end = (self.slots.words.len() as u64 * 64).min(self.capacity()) << self.shift;
        self.slots = Slots::default();
        self.full = false;
        self.delta.discard(0, end)
    }

    /// Bytes of the delta in use.
    pub fn dirty_bytes(&self) -> u64 {
        self.slots.used << self.shift
    }

    pub fn delta(&self) -> &D {
        &self.delta
    }

    /// Host-only commit for a trusted, stopped guest. The caller must own an
    /// exclusive writable copy of the original base. Ordinary guest flushes
    /// only reach the delta. On failure keep the destination offline and retry.
    pub fn commit_to_exclusive(&mut self, destination: &mut impl BlockBackend) -> bool {
        if destination.len() != self.len { return false; }
        for (&leaf, entries) in &self.index {
            for (i, &entry) in entries.iter().enumerate() {
                if entry == BASE { continue; }
                let offset = (leaf * LEAF as u64 + i as u64) << self.shift;
                let len = (self.len - offset).min(1 << self.shift);
                let buf = &mut self.scratch[..len as usize];
                if entry == ZERO {
                    buf.fill(0);
                } else if !self.delta.read_at((entry - SLOT) << self.shift, buf) {
                    return false;
                }
                if !destination.write_at(offset, buf) { return false; }
            }
        }
        destination.flush()
    }

    fn capacity(&self) -> u64 {
        self.delta.len() >> self.shift
    }

    fn entry(&self, block: u64) -> u64 {
        self.index.get(&(block / LEAF as u64)).map_or(BASE, |leaf| leaf[(block % LEAF as u64) as usize])
    }

    fn set(&mut self, block: u64, entry: u64) {
        self.index.entry(block / LEAF as u64).or_insert_with(|| Box::new([BASE; LEAF]))[(block % LEAF as u64) as usize] = entry;
    }

    fn contains(&self, offset: u64, len: u64) -> bool {
        offset.checked_add(len).is_some_and(|end| end <= self.len)
    }

    /// The blocks wholly inside `offset..end`. The disk's last block may be short.
    fn whole_blocks(&self, offset: u64, end: u64) -> std::ops::Range<u64> {
        let last = if end == self.len { end.div_ceil(1 << self.shift) } else { end >> self.shift };
        offset.div_ceil(1 << self.shift)..last
    }

    /// Writes `data`, whole blocks from `block` on, to runs of consecutive slots. Blocks that
    /// have a slot keep it. An unmapped block is mapped only once its slot holds the data.
    fn write_blocks(&mut self, mut block: u64, mut data: &[u8]) -> bool {
        while !data.is_empty() {
            let mut run: Option<Run> = None;
            let mut fresh = Vec::new();
            for next in block..block + (data.len() as u64).div_ceil(1 << self.shift) {
                let mut entry = self.entry(next);
                let mapped = entry >= SLOT;
                if !mapped {
                    let Some(slot) = self.slots.take(self.capacity()) else {
                        self.full = true;
                        break;
                    };
                    entry = SLOT + slot;
                }
                let continues = match &mut run {
                    None => {
                        run = Some(Run { block: next, count: 1, entry });
                        true
                    }
                    Some(run) if run.continues(entry) => {
                        run.count += 1;
                        true
                    }
                    Some(_) => false,
                };
                if !continues {
                    if !mapped {
                        self.slots.release(entry - SLOT);
                    }
                    break;
                }
                if !mapped {
                    fresh.push((next, entry));
                }
            }
            let Some(run) = run else { return false };
            let (now, rest) = data.split_at(((run.count << self.shift) as usize).min(data.len()));
            if !self.delta.write_at((run.entry - SLOT) << self.shift, now) {
                self.full = self.delta.is_full();
                for (_, entry) in fresh {
                    self.slots.release(entry - SLOT);
                }
                return false;
            }
            for (next, entry) in fresh {
                self.set(next, entry);
            }
            block += run.count;
            data = rest;
        }
        true
    }

    /// Writes part of one block.
    fn write_part(&mut self, offset: u64, data: &[u8]) -> bool {
        let block = offset >> self.shift;
        let within = offset - (block << self.shift);
        let entry = self.entry(block);
        if entry >= SLOT {
            let ok = self.delta.write_at(((entry - SLOT) << self.shift) + within, data);
            self.full = !ok && self.delta.is_full();
            return ok;
        }
        let mut merged = std::mem::take(&mut self.scratch);
        merged.fill(0);
        let start = block << self.shift;
        let valid = (self.len - start).min(1 << self.shift) as usize;
        let ok = entry == ZERO || self.base.read_at(start, &mut merged[..valid]);
        let ok = ok && {
            merged[within as usize..within as usize + data.len()].copy_from_slice(data);
            self.write_blocks(block, &merged)
        };
        self.scratch = merged;
        ok
    }

    /// Splits `offset..offset + len` into the part before the first whole block, the whole
    /// blocks and the rest; each is a byte count.
    fn split(&self, offset: u64, len: u64) -> (u64, u64, u64) {
        let whole = self.whole_blocks(offset, offset + len);
        if whole.is_empty() {
            let head = ((((offset >> self.shift) + 1) << self.shift) - offset).min(len);
            return (head, 0, len - head);
        }
        let head = (whole.start << self.shift) - offset;
        let body = ((whole.end - whole.start) << self.shift).min(len - head);
        (head, body, len - head - body)
    }

    fn runs(&self) -> Vec<Run> {
        let mut runs: Vec<Run> = Vec::new();
        for (leaf, entries) in &self.index {
            for (i, &entry) in entries.iter().enumerate().filter(|(_, &entry)| entry != BASE) {
                let block = leaf * LEAF as u64 + i as u64;
                match runs.last_mut() {
                    Some(run) if run.block + run.count == block && run.continues(entry) => run.count += 1,
                    _ => runs.push(Run { block, count: 1, entry }),
                }
            }
        }
        runs
    }
}

impl<B: BlockBackend, D: BlockBackend> BlockBackend for CowDisk<B, D> {
    fn len(&self) -> u64 {
        self.len
    }

    fn read_at(&mut self, mut offset: u64, mut buf: &mut [u8]) -> bool {
        if !self.contains(offset, buf.len() as u64) {
            return false;
        }
        while !buf.is_empty() {
            let end = offset + buf.len() as u64;
            let block = offset >> self.shift;
            let mut run = Run { block, count: 1, entry: self.entry(block) };
            while (block + run.count) << self.shift < end && run.continues(self.entry(block + run.count)) {
                run.count += 1;
            }
            let n = (((block + run.count) << self.shift).min(end) - offset) as usize;
            let (now, rest) = buf.split_at_mut(n);
            let ok = match run.entry {
                BASE => self.base.read_at(offset, now),
                ZERO => {
                    now.fill(0);
                    true
                }
                slot => self.delta.read_at(((slot - SLOT) << self.shift) + (offset - (block << self.shift)), now),
            };
            if !ok {
                return false;
            }
            offset += n as u64;
            buf = rest;
        }
        true
    }

    fn write_at(&mut self, offset: u64, data: &[u8]) -> bool {
        self.full = false;
        if !self.contains(offset, data.len() as u64) {
            return false;
        }
        let (head, body, tail) = self.split(offset, data.len() as u64);
        let (first, rest) = data.split_at(head as usize);
        let (blocks, last) = rest.split_at(body as usize);
        (head == 0 || self.write_part(offset, first))
            && (body == 0 || self.write_blocks((offset + head) >> self.shift, blocks))
            && (tail == 0 || self.write_part(offset + head + body, last))
    }

    fn flush(&mut self) -> bool {
        self.delta.flush()
    }

    fn is_full(&self) -> bool {
        self.full
    }

    /// Frees the slots of whole blocks. Blocks the guest never wrote stay the base's, so
    /// trimming a large empty volume costs nothing.
    fn discard(&mut self, offset: u64, len: u64) -> bool {
        if !self.contains(offset, len) {
            return false;
        }
        let blocks = self.whole_blocks(offset, offset + len);
        if blocks.is_empty() {
            return true;
        }
        let mut freed = Vec::new();
        for (leaf, entries) in self.index.range_mut(blocks.start / LEAF as u64..=(blocks.end - 1) / LEAF as u64) {
            for (i, entry) in entries.iter_mut().enumerate() {
                if *entry >= SLOT && blocks.contains(&(leaf * LEAF as u64 + i as u64)) {
                    freed.push(*entry - SLOT);
                    *entry = ZERO;
                }
            }
        }
        let mut ok = true;
        for slot in freed {
            self.slots.release(slot);
            ok &= self.delta.discard(slot << self.shift, 1 << self.shift);
        }
        ok
    }

    fn write_zeroes(&mut self, offset: u64, len: u64) -> bool {
        self.full = false;
        if !self.contains(offset, len) {
            return false;
        }
        let (head, body, tail) = self.split(offset, len);
        let zeros = vec![0; head.max(tail) as usize];
        if (head != 0 && !self.write_part(offset, &zeros[..head as usize]))
            || (tail != 0 && !self.write_part(offset + head + body, &zeros[..tail as usize])) {
            return false;
        }
        let first = (offset + head) >> self.shift;
        for block in first..first + body.div_ceil(1 << self.shift) {
            let entry = self.entry(block);
            self.set(block, ZERO);
            if entry >= SLOT {
                self.slots.release(entry - SLOT);
                self.delta.discard((entry - SLOT) << self.shift, 1 << self.shift);
            }
        }
        true
    }

    fn save_state(&self, out: &mut Vec<u8>) -> Result<(), SnapError> {
        true.save(out)?;
        self.len.save(out)?;
        self.shift.save(out)?;
        let runs = self.runs();
        save_count(out, runs.len())?;
        for run in runs {
            run.block.save(out)?;
            run.count.save(out)?;
            run.entry.save(out)?;
        }
        self.delta.save_state(out)?;
        self.base.save_state(out)
    }

    fn load_state(&mut self, r: &mut StateReader<'_>) -> Result<(), SnapError> {
        if !r.read::<bool>()? {
            // The saved disk had no overlay here. This one adds a private, still empty layer.
            return if self.index.is_empty() { Ok(()) } else { Err(SnapError::Layout) };
        }
        if r.read::<u64>()? != self.len || r.read::<u32>()? != self.shift {
            return Err(SnapError::Layout);
        }
        self.index.clear();
        self.slots = Slots::default();
        let blocks = self.len.div_ceil(1 << self.shift);
        let mut next = 0;
        for _ in 0..r.count(usize::MAX)? {
            let run = Run { block: r.read()?, count: r.read()?, entry: r.read()? };
            let end = run.block.checked_add(run.count).filter(|&end| run.count != 0 && run.block >= next && end <= blocks);
            next = end.ok_or(SnapError::Invalid)?;
            if run.entry == BASE {
                return Err(SnapError::Invalid);
            }
            let slots = run.entry >= SLOT;
            if slots && (run.entry - SLOT).checked_add(run.count).is_none_or(|end| end > self.capacity()) {
                return Err(SnapError::Layout);
            }
            for i in 0..run.count {
                if slots && !self.slots.claim(run.entry - SLOT + i) {
                    return Err(SnapError::Invalid);
                }
                self.set(run.block + i, if slots { run.entry + i } else { run.entry });
            }
        }
        self.delta.load_state(r)?;
        self.base.load_state(r)
    }
}

/// A delta in host memory. It takes memory only for chunks written, gives it back on discard,
/// and a clone shares every chunk until either side writes it.
#[derive(Clone, Default)]
pub struct RamDelta {
    chunks: Vec<Option<Arc<Vec<u8>>>>,
    len: u64,
    full: bool,
}

/// The unit it shares and frees in: no larger than the smallest block size in common use.
const CHUNK: usize = BLOCK_4K as usize;
// The resident heap rounds a power-of-two request plus its allocation
// header up one quarter step (a 4 KiB payload occupies a 5 KiB block).
const fn heap_block(bytes: u64) -> u64 { bytes + bytes / 4 }

// Include the separately allocated Arc and Vec, the growing handle and
// slot tables, and transient fresh-slot records on sequential writes.
const CHUNK_CHARGE: u64 = heap_block(CHUNK as u64) + 16 * std::mem::size_of::<usize>() as u64;

fn ram_overhead(len: u64, size: u64) -> u64 {
    let leaves = len.div_ceil(size * LEAF as u64);
    // One leaf's worth of headroom per leaf for tree nodes, plus
    // scratch, a partial zero write and one store bounce buffer.
    leaves * 2 * heap_block(std::mem::size_of::<[u64; LEAF]>() as u64) + 3 * heap_block(size)
}

impl<B: BlockBackend> CowDisk<B, RamDelta> {
    /// Size a lazy overlay that can dirty every sector the disk exposes.
    /// Hosts charge the returned RAM on admission, before guest I/O starts.
    pub fn with_full_overlay(base: B) -> Option<(Self, u64)> {
        let chunks = base.len().div_ceil(CHUNK as u64);
        let budget = chunks.checked_mul(CHUNK_CHARGE)?.checked_add(ram_overhead(base.len(), CHUNK as u64))?;
        let disk = Self::with_ram_budget(base, budget)?;
        (disk.delta.len() >= disk.len).then_some((disk, budget))
    }

    /// Reserve space even for a sparse guest that writes a zero into every
    /// index leaf. Prefer the block size allowing more independent small writes.
    pub fn with_ram_budget(base: B, bytes: u64) -> Option<Self> {
        let capacity = |block: u32| {
            let size = u64::from(block);
            let available = bytes.saturating_sub(ram_overhead(base.len(), size));
            let pages = available / CHUNK_CHARGE;
            (pages / (size / CHUNK as u64)).min(base.len().div_ceil(size))
        };
        let (small, large) = (capacity(BLOCK_4K), capacity(BLOCK_64K));
        let (slots, block) = if small >= large { (small, BLOCK_4K) } else { (large, BLOCK_64K) };
        if slots == 0 { return None; }
        Self::new(base, RamDelta::new(slots * u64::from(block)), block)
    }

    /// Copy the paused guest's index and share its delta pages until written.
    /// Each worker owns a separate handle to the immutable base.
    pub fn fork(&self) -> Self where B: Clone {
        Self {
            base: self.base.clone(), delta: self.delta.clone(), len: self.len, shift: self.shift,
            index: self.index.clone(), slots: self.slots.clone(), full: false, scratch: vec![0; self.scratch.len()],
        }
    }
}

impl RamDelta {
    /// `len` is the most it may hold.
    pub fn new(len: u64) -> Self {
        Self { len, ..Self::default() }
    }

    /// Payload bytes in allocated chunks, shared ones included. Excludes allocator overhead.
    pub fn resident_bytes(&self) -> u64 {
        self.chunks.iter().flatten().count() as u64 * CHUNK as u64
    }

    fn contains(&self, offset: u64, len: usize) -> bool {
        offset.checked_add(len as u64).is_some_and(|end| end <= self.len)
    }

    /// A chunk this delta alone owns, or `None` when the host has no memory for it.
    fn chunk_mut(&mut self, index: usize) -> Option<&mut Vec<u8>> {
        if index >= self.chunks.len() {
            self.chunks.try_reserve(index + 1 - self.chunks.len()).ok()?;
            self.chunks.resize(index + 1, None);
        }
        let chunk = &mut self.chunks[index];
        if chunk.as_mut().is_none_or(|bytes| Arc::get_mut(bytes).is_none()) {
            let mut bytes = Vec::new();
            bytes.try_reserve_exact(CHUNK).ok()?;
            match chunk {
                Some(shared) => bytes.extend_from_slice(shared),
                None => bytes.resize(CHUNK, 0),
            }
            *chunk = Some(Arc::new(bytes));
        }
        Arc::get_mut(chunk.as_mut()?)
    }
}

impl BlockBackend for RamDelta {
    fn len(&self) -> u64 {
        self.len
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> bool {
        if !self.contains(offset, buf.len()) {
            return false;
        }
        let (mut at, mut rest) = (offset as usize, buf);
        while !rest.is_empty() {
            let within = at % CHUNK;
            let (now, later) = rest.split_at_mut((CHUNK - within).min(rest.len()));
            match self.chunks.get(at / CHUNK).and_then(Option::as_ref) {
                Some(bytes) => now.copy_from_slice(&bytes[within..within + now.len()]),
                None => now.fill(0),
            }
            at += now.len();
            rest = later;
        }
        true
    }

    fn write_at(&mut self, offset: u64, data: &[u8]) -> bool {
        self.full = false;
        if !self.contains(offset, data.len()) {
            return false;
        }
        let (mut at, mut rest) = (offset as usize, data);
        while !rest.is_empty() {
            let within = at % CHUNK;
            let (now, later) = rest.split_at((CHUNK - within).min(rest.len()));
            let Some(bytes) = self.chunk_mut(at / CHUNK) else {
                self.full = true;
                return false;
            };
            bytes[within..within + now.len()].copy_from_slice(now);
            at += now.len();
            rest = later;
        }
        true
    }

    fn is_full(&self) -> bool {
        self.full
    }

    fn discard(&mut self, offset: u64, len: u64) -> bool {
        if !self.contains(offset, usize::try_from(len).unwrap_or(usize::MAX)) {
            return false;
        }
        let first = offset.div_ceil(CHUNK as u64) as usize;
        let end = (((offset + len) / CHUNK as u64) as usize).min(self.chunks.len());
        if first < end {
            self.chunks[first..end].fill(None);
        }
        true
    }
}

/// The unit a [`VolumeDisk`] copies up and keeps two bits for: 64 KiB of index for 16 GiB.
const UNIT: u64 = BLOCK_64K as u64;
const UNIT_BASE: u64 = 0;
const UNIT_ZERO: u64 = 1;
const UNIT_OWN: u64 = 2;
const VOLUME_MAGIC: [u8; 8] = *b"MKPVOL01";
const VOLUME_HEAD: usize = BLOCK_4K as usize;
/// The longest name a volume keeps.
pub const VOLUME_NAME_MAX: usize = 128;

/// What a volume's store says about it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VolumeHead {
    /// Whose volume it is; empty for a disposable one.
    pub name: String,
    /// The disk's length.
    pub len: u64,
    /// The base image it was made over. Over another one its blocks mean nothing.
    pub base: u64,
    /// Set by [`VolumeDisk::close`] alone: the guest had let go of it, so its file system is whole.
    pub clean: bool,
    /// The host's own notes: when it was last used, and what for.
    pub used_ms: u64,
    pub note: [u64; 2],
}

/// A copy-on-write disk with a store of its own: an extent or a file that holds a whole disk.
///
/// A block lies at the same place in the store as on the disk, so the index is two bits a block
/// (the base's, zeros or the store's own) and the store can never run out of room. The first
/// write to a block copies the rest of it from the base.
///
/// The store starts with two copies of a head and the index, written in turn. A flush makes the
/// data durable before the index that names it, so after a power cut the disk reads as at some
/// moment since its last flush, as a disk with a write cache does. A volume in use is never
/// `clean` in its store: whoever finds it so after a crash makes a new one.
pub struct VolumeDisk<B, S> {
    base: B,
    store: S,
    head: VolumeHead,
    generation: u64,
    index: Vec<u64>,
    /// The index in RAM is not the one in the store.
    stale: bool,
    /// A read, write or flush went wrong: what the guest thinks is on the disk may not be. For good,
    /// as a later one that works does not bring back what was lost.
    failed: bool,
    scratch: Vec<u8>,
}

/// Bytes of one copy of the head and the index, and where the data starts.
fn volume_layout(len: u64) -> (u64, u64) {
    let index = len.div_ceil(UNIT).div_ceil(32) * 8;
    let copy = VOLUME_HEAD as u64 + index.next_multiple_of(u64::from(BLOCK_4K));
    (copy, (2 * copy).next_multiple_of(UNIT))
}

fn volume_len(len: u64) -> Option<u64> {
    len.checked_next_multiple_of(UNIT)?.checked_add(volume_layout(len).1)
}

/// The length a volume's first sector states, if `store` can hold a volume of it.
fn stated_len(first: &[u8], store: &impl BlockBackend) -> Option<u64> {
    let len = u64::from_le_bytes(first[24..32].try_into().unwrap());
    let fits = first[..8] == VOLUME_MAGIC && len != 0 && volume_len(len).is_some_and(|need| need <= store.len());
    fits.then_some(len)
}

/// FNV-1a over little-endian words: tells a torn copy from a whole one, and images apart.
pub fn word_hash(mut hash: u64, bytes: &[u8]) -> u64 {
    for chunk in bytes.chunks(8) {
        let mut word = [0; 8];
        word[..chunk.len()].copy_from_slice(chunk);
        hash = (hash ^ u64::from_le_bytes(word)).wrapping_mul(0x0000_0100_0000_01B3);
        hash ^= hash >> 32;
    }
    hash
}
pub const WORD_HASH: u64 = 0xCBF2_9CE4_8422_2325;

const HEAD_SUM: usize = 8;
const HEAD_NAME: usize = 80;

fn encode_volume(head: &VolumeHead, generation: u64, index: &[u64]) -> Vec<u8> {
    let mut out = vec![0; volume_layout(head.len).0 as usize];
    out[..8].copy_from_slice(&VOLUME_MAGIC);
    let words = [generation, head.len, head.base, u64::from(head.clean), head.used_ms, head.note[0], head.note[1], head.name.len() as u64];
    for (at, word) in out[16..].chunks_exact_mut(8).zip(words) { at.copy_from_slice(&word.to_le_bytes()); }
    out[HEAD_NAME..HEAD_NAME + head.name.len()].copy_from_slice(head.name.as_bytes());
    for (at, word) in out[VOLUME_HEAD..].chunks_exact_mut(8).zip(index) { at.copy_from_slice(&word.to_le_bytes()); }
    let sum = word_hash(WORD_HASH, &out);
    out[HEAD_SUM..16].copy_from_slice(&sum.to_le_bytes());
    out
}

fn decode_volume(bytes: &mut [u8]) -> Option<(VolumeHead, u64, Vec<u64>)> {
    let word = |bytes: &[u8], at: usize| u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap());
    let sum = word(bytes, HEAD_SUM);
    bytes[HEAD_SUM..16].fill(0);
    if bytes[..8] != VOLUME_MAGIC || word_hash(WORD_HASH, bytes) != sum { return None; }
    let field = |i: usize| word(bytes, 16 + i * 8);
    let name = bytes[HEAD_NAME..].get(..usize::try_from(field(7)).ok().filter(|&n| n <= VOLUME_NAME_MAX)?)?;
    let head = VolumeHead {
        name: String::from_utf8(name.to_vec()).ok()?, len: field(1), base: field(2), clean: field(3) == 1,
        used_ms: field(4), note: [field(5), field(6)],
    };
    let words = head.len.div_ceil(UNIT).div_ceil(32) as usize;
    let index = bytes[VOLUME_HEAD..].chunks_exact(8).take(words).map(|b| u64::from_le_bytes(b.try_into().unwrap())).collect();
    Some((head, field(0), index))
}

/// The newest whole copy in `store`. The length it states has to be the one the store was made for.
fn read_volume(store: &mut impl BlockBackend) -> Option<(VolumeHead, u64, Vec<u64>)> {
    let mut first = [0; VOLUME_HEAD];
    let mut best: Option<(VolumeHead, u64, Vec<u64>)> = None;
    // The second copy's place follows from the length. A torn first copy still states it: every
    // copy of a volume has the same one, in a sector that is never written with another.
    if !store.read_at(0, &mut first) { return None; }
    let len = stated_len(&first, store)?;
    let (copy, _) = volume_layout(len);
    for at in [0, copy] {
        let mut bytes = vec![0; copy as usize];
        if !store.read_at(at, &mut bytes) { continue; }
        let Some(found) = decode_volume(&mut bytes).filter(|(head, ..)| head.len == len) else { continue };
        if best.as_ref().is_none_or(|(_, generation, _)| found.1 > *generation) { best = Some(found); }
    }
    best
}

/// The head of the volume in `store`, if there is a whole one.
pub fn volume_head(store: &mut impl BlockBackend) -> Option<VolumeHead> {
    read_volume(store).map(|(head, ..)| head)
}

/// Makes `store` hold no volume, before its blocks go back to a pool.
pub fn erase_volume(store: &mut impl BlockBackend) -> bool {
    let zeros = [0; VOLUME_HEAD];
    let mut first = [0; VOLUME_HEAD];
    if !store.read_at(0, &mut first) { return false; }
    let second = stated_len(&first, store).map(|len| volume_layout(len).0);
    second.is_none_or(|at| store.write_at(at, &zeros)) && store.write_at(0, &zeros) && store.flush()
}

impl<B: BlockBackend, S: BlockBackend> VolumeDisk<B, S> {
    /// The bytes a store needs for a disk of `len`.
    pub fn store_len(len: u64) -> Option<u64> {
        volume_len(len)
    }

    /// The host RAM an open volume of `len` takes: its index, the copy a flush writes, one block
    /// and the staging of a base or store that moves whole blocks.
    pub fn ram(len: u64) -> u64 {
        2 * heap_block(volume_layout(len).0) + 3 * heap_block(UNIT)
    }

    /// A new volume over `base`, whatever `store` held. `None` if it does not fit or cannot be written.
    pub fn create(base: B, mut store: S, head: VolumeHead) -> Option<Self> {
        if head.len == 0 || head.len != base.len() || head.name.len() > VOLUME_NAME_MAX || store.len() < Self::store_len(head.len)? { return None; }
        if !erase_volume(&mut store) { return None; }
        let index = vec![0; head.len.div_ceil(UNIT).div_ceil(32) as usize];
        let mut disk = Self { base, store, head, generation: 0, index, stale: true, failed: false, scratch: vec![0; UNIT as usize] };
        disk.head.clean = false;
        // Both copies, so that neither place holds what an older volume left there.
        (disk.persist() && disk.persist()).then_some(disk)
    }

    /// The volume in `store` again, if it was closed over the same base. It is in use from here on.
    pub fn open(base: B, mut store: S, image: u64) -> Option<Self> {
        let (head, generation, index) = read_volume(&mut store)?;
        if !head.clean || head.base != image || head.len != base.len() { return None; }
        let mut disk = Self { base, store, head, generation, index, stale: true, failed: false, scratch: vec![0; UNIT as usize] };
        disk.head.clean = false;
        // Both copies: with one unreadable the other must not call it clean.
        (disk.persist() && disk.persist()).then_some(disk)
    }

    pub fn head(&self) -> &VolumeHead { &self.head }

    /// Bytes of the disk that lie in the store.
    pub fn own_bytes(&self) -> u64 {
        self.index.iter().map(|w| (w & 0xAAAA_AAAA_AAAA_AAAA).count_ones() as u64).sum::<u64>() * UNIT
    }

    /// The guest has let go of the disk: keeps it for a later [`Self::open`]. After a `false`
    /// the store holds a volume in use, or one closed whole. One that ever failed is not kept.
    pub fn close(mut self, used_ms: u64, note: [u64; 2]) -> bool {
        // A copy that calls it clean goes out only when every byte it names is durable.
        if self.failed || !self.flush() { return false; }
        (self.head.clean, self.head.used_ms, self.head.note, self.stale) = (true, used_ms, note, true);
        self.persist()
    }

    fn persist(&mut self) -> bool {
        let (copy, _) = volume_layout(self.head.len);
        self.generation += 1;
        let bytes = encode_volume(&self.head, self.generation, &self.index);
        let ok = self.store.write_at(self.generation % 2 * copy, &bytes) && self.store.flush();
        self.stale = !ok;
        ok
    }

    fn unit(&self, unit: u64) -> u64 { self.index[(unit / 32) as usize] >> (unit % 32 * 2) & 3 }

    fn set_unit(&mut self, unit: u64, to: u64) {
        if self.unit(unit) == to { return; }
        let (word, shift) = ((unit / 32) as usize, unit % 32 * 2);
        self.index[word] = self.index[word] & !(3 << shift) | to << shift;
        self.stale = true;
    }

    fn contains(&self, offset: u64, len: u64) -> bool {
        offset.checked_add(len).is_some_and(|end| end <= self.head.len)
    }

    fn data(&self) -> u64 { volume_layout(self.head.len).1 }

    /// Bytes from `offset` on, up to `len`, whose units pass `same` as the first one does.
    fn stretch(&self, offset: u64, len: u64, same: impl Fn(u64) -> bool) -> u64 {
        let mut end = (offset / UNIT + 1) * UNIT;
        while end < offset + len && same(self.unit(end / UNIT)) { end += UNIT; }
        end.min(offset + len) - offset
    }

    /// Gives a unit that is not the store's own a whole block there, with `data` at `within`.
    fn copy_up(&mut self, unit: u64, within: usize, data: &[u8]) -> bool {
        let start = unit * UNIT;
        let valid = (self.head.len - start).min(UNIT) as usize;
        let mut block = std::mem::take(&mut self.scratch);
        let ok = if data.len() == valid || self.unit(unit) == UNIT_ZERO {
            block.fill(0);
            true
        } else {
            block[valid..].fill(0);
            self.base.read_at(start, &mut block[..valid])
        };
        let ok = ok && {
            block[within..within + data.len()].copy_from_slice(data);
            self.store.write_at(self.data() + start, &block)
        };
        self.scratch = block;
        if ok { self.set_unit(unit, UNIT_OWN); }
        ok
    }

    /// Remembers that the base or the store let the guest down.
    fn track(&mut self, ok: bool) -> bool {
        self.failed |= !ok;
        ok
    }
}

impl<B: BlockBackend, S: BlockBackend> BlockBackend for VolumeDisk<B, S> {
    fn len(&self) -> u64 { self.head.len }

    fn read_at(&mut self, mut offset: u64, mut buf: &mut [u8]) -> bool {
        if !self.contains(offset, buf.len() as u64) { return false; }
        while !buf.is_empty() {
            let kind = self.unit(offset / UNIT);
            let n = self.stretch(offset, buf.len() as u64, |unit| unit == kind);
            let (now, rest) = buf.split_at_mut(n as usize);
            let ok = match kind {
                UNIT_OWN => self.store.read_at(self.data() + offset, now),
                UNIT_BASE => self.base.read_at(offset, now),
                _ => { now.fill(0); true }
            };
            if !self.track(ok) { return false; }
            offset += n;
            buf = rest;
        }
        true
    }

    fn write_at(&mut self, mut offset: u64, mut data: &[u8]) -> bool {
        if !self.contains(offset, data.len() as u64) { return false; }
        while !data.is_empty() {
            let unit = offset / UNIT;
            let own = self.unit(unit) == UNIT_OWN;
            let n = if own {
                self.stretch(offset, data.len() as u64, |unit| unit == UNIT_OWN)
            } else {
                (UNIT - offset % UNIT).min(data.len() as u64)
            };
            let (now, rest) = data.split_at(n as usize);
            let ok = if own { self.store.write_at(self.data() + offset, now) } else { self.copy_up(unit, (offset % UNIT) as usize, now) };
            if !self.track(ok) { return false; }
            offset += n;
            data = rest;
        }
        true
    }

    fn flush(&mut self) -> bool {
        let ok = self.store.flush() && (!self.stale || self.persist());
        self.track(ok)
    }

    /// Whole units of the store read as zeros from now on. The base's are left alone.
    fn discard(&mut self, offset: u64, len: u64) -> bool {
        if !self.contains(offset, len) { return false; }
        let end = if offset + len == self.head.len { (offset + len).div_ceil(UNIT) } else { (offset + len) / UNIT };
        for unit in offset.div_ceil(UNIT)..end {
            if self.unit(unit) == UNIT_OWN { self.set_unit(unit, UNIT_ZERO); }
        }
        true
    }
}

/// A file as a disk or as the store of one.
#[cfg(unix)]
pub struct FileDisk {
    file: std::fs::File,
    len: u64,
}

#[cfg(unix)]
impl FileDisk {
    pub fn new(file: std::fs::File) -> std::io::Result<Self> {
        Ok(Self { len: file.metadata()?.len(), file })
    }
}

#[cfg(unix)]
impl BlockBackend for FileDisk {
    fn len(&self) -> u64 { self.len }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> bool {
        std::os::unix::fs::FileExt::read_exact_at(&self.file, buf, offset).is_ok()
    }

    // A disk never grows by a write past its end.
    fn write_at(&mut self, offset: u64, data: &[u8]) -> bool {
        offset.checked_add(data.len() as u64).is_some_and(|end| end <= self.len)
            && std::os::unix::fs::FileExt::write_all_at(&self.file, data, offset).is_ok()
    }

    fn flush(&mut self) -> bool { self.file.sync_data().is_ok() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::virtio_blk::VecBlockBackend;

    const B: u64 = BLOCK_4K as u64;

    fn pattern(len: usize, seed: usize) -> Vec<u8> {
        (0..len).map(|i| ((i * 7 + i / 251 + seed) % 256) as u8).collect()
    }

    fn read(disk: &mut impl BlockBackend, offset: u64, len: usize) -> Vec<u8> {
        let mut out = vec![0xEE; len];
        assert!(disk.read_at(offset, &mut out), "read {len} at {offset}");
        out
    }

    #[test]
    fn ram_forks_inherit_only_the_frozen_target_and_flush_privately() {
        let image = pattern((3 * B + 512) as usize, 23);
        let base = Arc::new(std::sync::Mutex::new(VecBlockBackend::new(image.clone())));
        let mut frozen = CowDisk::with_ram_budget(base.clone(), 1 << 20).unwrap();
        assert!(frozen.write_at(B - 2, &[1, 2, 3, 4]));
        let mut a = frozen.fork();
        let mut b = frozen.fork();
        assert_eq!(read(&mut a, B - 2, 4), [1, 2, 3, 4]);
        assert!(a.write_at(B - 2, &[9, 8, 7, 6]));
        assert!(a.write_zeroes(2 * B, B));
        assert!(a.write_at(3 * B, &[5; 512]));
        assert!(a.flush());
        assert_eq!(read(&mut b, B - 2, 4), [1, 2, 3, 4]);
        assert_eq!(read(&mut b, 2 * B, 8), image[2 * B as usize..][..8]);
        assert!(b.discard(0, B));
        assert!(b.flush());
        assert_eq!(read(&mut a, B - 2, 4), [9, 8, 7, 6]);
        assert_eq!(read(&mut frozen, B - 2, 4), [1, 2, 3, 4]);
        let mut trusted = VecBlockBackend::new(image.clone());
        assert!(!a.commit_to_exclusive(&mut VecBlockBackend::default()));
        assert!(a.commit_to_exclusive(&mut trusted));
        assert_eq!(trusted.bytes, read(&mut a, 0, image.len()));
        assert_eq!(trusted.flushes, 1);
        drop((a, b, frozen));
        assert_eq!(*base.lock().unwrap(), VecBlockBackend::new(image));
    }

    #[test]
    fn every_sector_of_a_full_overlay_can_change_in_each_clone() {
        for len in [512usize, 4096, (2 << 20) + 512] {
            let base = Arc::new(std::sync::Mutex::new(VecBlockBackend::new(vec![8; len])));
            let (frozen, charge) = CowDisk::with_full_overlay(base.clone()).unwrap();
            assert!(charge > len.div_ceil(CHUNK) as u64 * 5120, "data allocation classes plus metadata");
            assert_eq!(frozen.delta().resident_bytes(), 0);
            let mut a = frozen.fork();
            let mut b = frozen.fork();
            for offset in (0..len).step_by(512) {
                assert!(a.write_at(offset as u64, &[1; 512]));
                assert!(b.write_at(offset as u64, &[2; 512]));
            }
            assert_eq!(read(&mut a, 0, len), vec![1; len]);
            assert_eq!(read(&mut b, 0, len), vec![2; len]);
            assert_eq!(*base.lock().unwrap(), VecBlockBackend::new(vec![8; len]));
        }
    }

    #[test]
    fn ram_budget_includes_the_sparse_zero_index_and_recovers_on_trim() {
        let disk = || VecBlockBackend::new(vec![3; 4 << 20]);
        assert!(CowDisk::with_ram_budget(disk(), B).is_none());
        let budget = 64 << 10;
        let mut cow = CowDisk::with_ram_budget(disk(), budget).unwrap();
        assert!(cow.write_zeroes(0, cow.len()));
        assert_eq!(cow.index.len(), 2);
        let capacity = cow.capacity();
        assert!(capacity > 0 && capacity * B < budget);
        for i in 0..capacity {
            assert!(cow.write_at(i * B, &[7]));
        }
        assert!(!cow.write_at(capacity * B, &[6]));
        assert!(cow.is_full());
        assert_eq!(read(&mut cow, capacity * B, 1), [0]);
        assert_eq!(cow.delta().resident_bytes(), capacity * B);
        assert!(cow.discard(0, B));
        assert!(cow.write_at(capacity * B, &[6]));
        assert_eq!(read(&mut cow, 0, 1), [0]);
        assert_eq!(read(&mut cow, capacity * B, 1), [6]);
        assert!(cow.reset());
        assert_eq!(cow.delta().resident_bytes(), 0);
        assert_eq!(read(&mut cow, capacity * B, 1), [3]);
    }

    /// A base that refuses writes, so a test fails if the overlay ever tries one.
    struct Golden(Vec<u8>);

    impl BlockBackend for Golden {
        fn len(&self) -> u64 {
            self.0.len() as u64
        }
        fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> bool {
            buf.copy_from_slice(&self.0[offset as usize..offset as usize + buf.len()]);
            true
        }
        fn write_at(&mut self, _: u64, _: &[u8]) -> bool {
            panic!("the base is read-only")
        }
        fn discard(&mut self, _: u64, _: u64) -> bool {
            panic!("the base is read-only")
        }
    }

    #[test]
    fn overlay_matches_a_flat_disk_under_mixed_operations() {
        // The last block is short: the disk ends inside it.
        let len = 70 * B + 512;
        for block in [BLOCK_4K, BLOCK_64K] {
            let mut flat = pattern(len as usize, 3);
            let mut disk = CowDisk::new(Golden(flat.clone()), RamDelta::new(1 << 30), block).unwrap();
            let mut random = 0x9E37_79B9_7F4A_7C15u64;
            for step in 0..400usize {
                random = random.wrapping_mul(0xD134_2543_DE82_EF95).wrapping_add(1);
                let offset = (random >> 20) % (len / 512) * 512;
                let n = (((random >> 40) % 40 + 1) * 512).min(len - offset);
                let range = offset as usize..(offset + n) as usize;
                match step % 5 {
                    4 => {
                        assert!(disk.write_zeroes(offset, n));
                        flat[range].fill(0);
                    }
                    3 => {
                        assert!(disk.discard(offset, n));
                        // A discarded range reads zeros or its last data: accept what it is.
                        let now = read(&mut disk, offset, n as usize);
                        for (old, new) in flat[range].iter_mut().zip(now) {
                            assert!(new == *old || new == 0);
                            *old = new;
                        }
                    }
                    _ => {
                        let data = pattern(n as usize, step);
                        assert!(disk.write_at(offset, &data));
                        flat[range].copy_from_slice(&data);
                    }
                }
            }
            assert_eq!(read(&mut disk, 0, len as usize), flat, "block size {block}");
            assert!(!disk.write_at(len - 511, &[0; 512]) && !disk.read_at(len, &mut [0]) && !disk.is_full());
            assert!(disk.reset());
            assert_eq!(read(&mut disk, 0, len as usize), pattern(len as usize, 3), "reset is the base");
            assert_eq!((disk.dirty_bytes(), disk.delta().resident_bytes()), (0, 0));
        }
        assert!(CowDisk::new(Golden(vec![]), RamDelta::new(0), 3000).is_none());
    }

    #[test]
    fn sequential_writes_reach_the_delta_as_one_run() {
        struct Counting(VecBlockBackend, u32);
        impl BlockBackend for Counting {
            fn len(&self) -> u64 { self.0.len() }
            fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> bool { self.1 += 1; self.0.read_at(offset, buf) }
            fn write_at(&mut self, offset: u64, data: &[u8]) -> bool { self.1 += 1; self.0.write_at(offset, data) }
        }
        let mut disk = CowDisk::new(Golden(vec![1; 64 * B as usize]), Counting(VecBlockBackend::new(vec![0; 64 * B as usize]), 0), BLOCK_4K).unwrap();
        let data = pattern(32 * B as usize, 1);
        assert!(disk.write_at(8 * B, &data));
        assert_eq!(read(&mut disk, 8 * B, data.len()), data);
        assert!(disk.write_at(8 * B, &data), "rewritten in place");
        assert_eq!(disk.delta().1, 3);
        assert_eq!(disk.dirty_bytes(), 32 * B);
    }

    #[test]
    fn full_delta_refuses_the_write_and_keeps_every_block() {
        let base = pattern(8 * B as usize, 9);
        let mut disk = CowDisk::new(Golden(base.clone()), RamDelta::new(2 * B), BLOCK_4K).unwrap();
        assert!(disk.write_at(0, &[7; 2 * BLOCK_4K as usize]));
        assert!(!disk.write_at(4 * B + 512, &[8; 512]));
        assert!(disk.is_full());
        assert_eq!(read(&mut disk, 2 * B, 6 * B as usize), base[2 * B as usize..], "nothing lost");
        assert!(disk.write_at(512, &[9; 512]), "a block with a slot still takes writes");
        assert!(!disk.is_full());
        // Trimming a block makes room again.
        assert!(disk.discard(0, B));
        assert!(disk.write_at(4 * B, &[8; BLOCK_4K as usize]));
        assert_eq!(read(&mut disk, 0, 1), [0]);
        assert_eq!(read(&mut disk, 4 * B, 1), [8]);

        // A delta that fails mid-life: the block still reads as the base has it.
        struct Broken;
        impl BlockBackend for Broken {
            fn len(&self) -> u64 { 1 << 20 }
            fn read_at(&mut self, _: u64, _: &mut [u8]) -> bool { false }
            fn write_at(&mut self, _: u64, _: &[u8]) -> bool { false }
        }
        let mut disk = CowDisk::new(Golden(base.clone()), Broken, BLOCK_4K).unwrap();
        assert!(!disk.write_at(0, &[1; BLOCK_4K as usize]) && !disk.is_full());
        assert_eq!((read(&mut disk, 0, base.len()), disk.dirty_bytes()), (base, 0));
    }

    #[test]
    fn saved_index_restores_exactly_and_clones_diverge() {
        let base = pattern(2048 * B as usize, 5);
        let mut disk = CowDisk::new(Golden(base.clone()), RamDelta::new(1 << 30), BLOCK_4K).unwrap();
        for (offset, byte) in [(3 * B, 1), (700 * B + 512, 2), (4 * B, 3), (2047 * B, 4)] {
            assert!(disk.write_at(offset, &vec![byte; 1024]));
        }
        assert!(disk.write_zeroes(1000 * B, 600 * B) && disk.discard(4 * B, B));
        let mut saved = Vec::new();
        disk.save_state(&mut saved).unwrap();
        assert!(saved.len() < 256, "runs, not blocks: {} bytes", saved.len());
        let image = read(&mut disk, 0, base.len());
        let restore = |bytes: &[u8], delta: RamDelta| {
            let mut disk = CowDisk::new(Golden(base.clone()), delta, BLOCK_4K).unwrap();
            let mut r = StateReader::new(bytes);
            disk.load_state(&mut r)?;
            r.finish().map(|()| disk)
        };
        let mut a = restore(&saved, disk.delta().clone()).unwrap();
        let mut again = Vec::new();
        a.save_state(&mut again).unwrap();
        assert_eq!(again, saved);
        assert_eq!(read(&mut a, 0, base.len()), image);
        // Both allocate the same slot next, and neither sees the other's write.
        assert!(a.write_at(9 * B, &[0xAA; 512]) && disk.write_at(9 * B, &[0xBB; 512]));
        assert_eq!(a.entry(9), disk.entry(9));
        assert_eq!((read(&mut a, 9 * B, 1), read(&mut disk, 9 * B, 1)), (vec![0xAA], vec![0xBB]));

        // A second overlay over the frozen delta is a private view too.
        let frozen = restore(&saved, disk.delta().clone()).unwrap().delta;
        let view = CowDisk::new(frozen, RamDelta::new(1 << 30), BLOCK_4K).unwrap();
        let mut nested = CowDisk::new(Golden(base.clone()), view, BLOCK_4K).unwrap();
        nested.load_state(&mut StateReader::new(&saved)).unwrap();
        assert_eq!(read(&mut nested, 700 * B, 1024), image[700 * B as usize..][..1024]);

        for n in 0..saved.len() {
            assert!(restore(&saved[..n], RamDelta::new(1 << 30)).is_err(), "prefix {n}");
        }
        let edit = |at: usize, byte: u8| {
            let mut bad = saved.clone();
            bad[at] ^= byte;
            restore(&bad, RamDelta::new(1 << 30)).err()
        };
        // Length, block size, then the first run: block, count and entry.
        assert_eq!([edit(1, 1), edit(9, 1)], [Some(SnapError::Layout); 2]);
        assert_eq!([edit(17 + 7, 0x80), edit(25, 1), edit(33 + 7, 0x80)], [Some(SnapError::Invalid), Some(SnapError::Invalid), Some(SnapError::Layout)]);
        assert_eq!(restore(&saved, RamDelta::new(B)).err(), Some(SnapError::Layout), "delta too small");
        assert_eq!(VecBlockBackend::default().load_state(&mut StateReader::new(&saved)), Err(SnapError::Layout));
    }

    /// A store that can lose what was not flushed: any of it, as a power cut does.
    #[derive(Clone, Default)]
    struct Cached {
        durable: Vec<u8>,
        pending: Vec<(u64, Vec<u8>)>,
        /// Writes left before the power goes.
        left: usize,
    }

    impl Cached {
        fn new(len: u64) -> Self { Self { durable: vec![0xA5; len as usize], pending: Vec::new(), left: usize::MAX } }

        fn cut(mut self, keep: impl Fn(usize) -> bool) -> VecBlockBackend {
            for (i, (at, data)) in self.pending.iter().enumerate() {
                if keep(i) { self.durable[*at as usize..*at as usize + data.len()].copy_from_slice(data); }
            }
            VecBlockBackend::new(self.durable)
        }
    }

    impl BlockBackend for Arc<std::sync::Mutex<Cached>> {
        fn len(&self) -> u64 { self.lock().unwrap().durable.len() as u64 }
        fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> bool {
            let store = self.lock().unwrap();
            buf.copy_from_slice(&store.durable[offset as usize..][..buf.len()]);
            for (at, data) in &store.pending {
                let (from, to) = (offset.max(*at), (offset + buf.len() as u64).min(at + data.len() as u64));
                if from < to { buf[(from - offset) as usize..(to - offset) as usize].copy_from_slice(&data[(from - at) as usize..(to - at) as usize]); }
            }
            true
        }
        fn write_at(&mut self, offset: u64, data: &[u8]) -> bool {
            let mut store = self.lock().unwrap();
            if store.left == 0 { return false; }
            store.left -= 1;
            store.pending.push((offset, data.to_vec()));
            true
        }
        fn flush(&mut self) -> bool {
            let mut store = self.lock().unwrap();
            if store.left == 0 { return false; }
            for (at, data) in std::mem::take(&mut store.pending) { store.durable[at as usize..at as usize + data.len()].copy_from_slice(&data); }
            true
        }
    }

    type Volume<S> = VolumeDisk<Golden, S>;

    fn named(len: u64) -> VolumeHead { VolumeHead { name: "lane".into(), len, base: 7, ..VolumeHead::default() } }

    #[cfg(unix)]
    #[test]
    fn volume_matches_a_flat_disk_and_reopens_only_after_a_close() {
        let len = 5 * UNIT + 512;
        let image = pattern(len as usize, 3);
        let mut flat = image.clone();
        let path = std::env::temp_dir().join(format!("vmm-volume-{}", std::process::id()));
        let file = || FileDisk::new(std::fs::File::options().read(true).write(true).open(&path).unwrap()).unwrap();
        std::fs::File::create(&path).unwrap().set_len(Volume::<FileDisk>::store_len(len).unwrap()).unwrap();
        let mut disk = Volume::create(Golden(image.clone()), file(), named(len)).unwrap();
        assert_eq!(disk.own_bytes(), 0);
        let mut random = 0x9E37_79B9_7F4A_7C15u64;
        for step in 0..300usize {
            random = random.wrapping_mul(0xD134_2543_DE82_EF95).wrapping_add(1);
            let offset = (random >> 20) % (len / 512) * 512;
            let n = (((random >> 40) % 300 + 1) * 512).min(len - offset);
            let range = offset as usize..(offset + n) as usize;
            if step % 7 == 6 {
                assert!(disk.discard(offset, n));
                for (old, new) in flat[range].iter_mut().zip(read(&mut disk, offset, n as usize)) {
                    assert!(new == *old || new == 0);
                    *old = new;
                }
            } else {
                let data = pattern(n as usize, step);
                assert!(disk.write_at(offset, &data));
                flat[range].copy_from_slice(&data);
            }
            if step % 50 == 0 { assert!(disk.flush()); }
            assert_eq!(read(&mut disk, 0, len as usize), flat, "step {step}");
        }
        assert!(!disk.write_at(len - 511, &[0; 512]) && !disk.read_at(len, &mut [0]) && !file().write_at(1 << 40, &[0]));
        // In use, its store is not one to open again.
        assert!(disk.flush() && !volume_head(&mut file()).unwrap().clean);
        assert!(Volume::open(Golden(image.clone()), file(), 7).is_none());
        assert!(disk.close(99, [4, 5]));
        assert_eq!(volume_head(&mut file()).unwrap(), VolumeHead { clean: true, used_ms: 99, note: [4, 5], ..named(len) });
        assert!(Volume::open(Golden(image.clone()), file(), 8).is_none(), "made over another image");
        assert!(Volume::open(Golden(pattern(len as usize - 512, 3)), file(), 7).is_none(), "another length");
        let mut again = Volume::open(Golden(image.clone()), file(), 7).unwrap();
        assert_eq!(read(&mut again, 0, len as usize), flat);
        assert!(Volume::open(Golden(image.clone()), file(), 7).is_none(), "one user at a time");
        // A new volume in the same store shows nothing of the old one, and an erased store holds none.
        drop(again);
        let mut fresh = Volume::create(Golden(image.clone()), file(), named(len)).unwrap();
        assert_eq!(read(&mut fresh, 0, len as usize), image);
        assert!(erase_volume(&mut file()) && volume_head(&mut file()).is_none());
        // The head of a larger volume in a store cut from its blocks: its second copy lies past the end.
        for stale in [file().len(), 1 << 40, u64::MAX] {
            let mut head = encode_volume(&named(len), 1, &[]);
            head[24..32].copy_from_slice(&stale.to_le_bytes());
            assert!(file().write_at(0, &head) && volume_head(&mut file()).is_none());
            assert!(Volume::create(Golden(image.clone()), file(), named(len)).is_some(), "{stale}");
        }
        let mut short = VecBlockBackend::new(encode_volume(&named(2 * UNIT), 1, &[0])[..BLOCK_4K as usize].to_vec());
        assert!(erase_volume(&mut short) && volume_head(&mut short).is_none());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn a_volume_keeps_every_flushed_write_through_a_power_cut() {
        let len = 4 * UNIT;
        let image = pattern(len as usize, 1);
        let (first, second) = (pattern(9000, 40), pattern(70_000, 41));
        for left in 0..24 {
            for lose in 0..3 {
                let store = Arc::new(std::sync::Mutex::new(Cached::new(Volume::<VecBlockBackend>::store_len(len).unwrap())));
                let mut disk = Volume::create(Golden(image.clone()), store.clone(), named(len)).unwrap();
                store.lock().unwrap().left = left;
                let one = disk.write_at(4000, &first) && disk.flush();
                let two = one && disk.write_at(UNIT + 100, &second) && disk.flush();
                let closed = two && disk.close(1, [0; 2]);
                let mut cut = store.lock().unwrap().clone().cut(|i| lose != 0 && (lose == 2 || i % 2 == 0));
                // Either copy of the head may be the one that was being written.
                let head = volume_head(&mut cut).unwrap();
                assert!(head.clean || !closed, "{left} {lose}");
                if head.clean { assert!(two, "{left}: a volume is clean only after its last flush"); }
                let (_, generation, index) = read_volume(&mut cut).unwrap();
                let mut back = VolumeDisk { base: Golden(image.clone()), store: cut, head, generation, index, stale: false, failed: false, scratch: vec![0; UNIT as usize] };
                if one { assert_eq!(read(&mut back, 4000, first.len()), first, "{left} {lose}"); }
                if two { assert_eq!(read(&mut back, UNIT + 100, second.len()), second, "{left} {lose}"); }
                assert_eq!(read(&mut back, 3 * UNIT, UNIT as usize), image[3 * UNIT as usize..], "{left} {lose}");
            }
        }
    }

    #[test]
    fn a_volume_that_failed_once_is_never_closed_clean() {
        #[derive(PartialEq, Debug, Clone, Copy)]
        enum Op { Read, Write, Flush }
        /// Fails one kind of call while told to; a write leaves its first half behind, as a torn one does.
        struct Faulty(Arc<std::sync::Mutex<(VecBlockBackend, Option<Op>)>>);
        impl BlockBackend for Faulty {
            fn len(&self) -> u64 { self.0.lock().unwrap().0.len() }
            fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> bool {
                let (store, fail) = &mut *self.0.lock().unwrap();
                *fail != Some(Op::Read) && store.read_at(offset, buf)
            }
            fn write_at(&mut self, offset: u64, data: &[u8]) -> bool {
                let (store, fail) = &mut *self.0.lock().unwrap();
                let torn = *fail == Some(Op::Write);
                store.write_at(offset, &data[..if torn { data.len() / 2 } else { data.len() }]) && !torn
            }
            fn flush(&mut self) -> bool {
                let (store, fail) = &mut *self.0.lock().unwrap();
                *fail != Some(Op::Flush) && store.flush()
            }
        }
        let len = 4 * UNIT;
        // The first unit is the store's own by then, the second is copied up.
        for (fail, at) in [(None, 0), (Some(Op::Read), 0), (Some(Op::Write), 0), (Some(Op::Write), UNIT), (Some(Op::Flush), 0)] {
            let store = Arc::new(std::sync::Mutex::new((VecBlockBackend::new(vec![0; Volume::<Faulty>::store_len(len).unwrap() as usize]), None)));
            let mut disk = Volume::create(Golden(pattern(len as usize, 1)), Faulty(store.clone()), named(len)).unwrap();
            assert!(disk.write_at(0, &[1; 4096]) && disk.flush());
            // The guest's own mistake is no fault of the disk.
            assert!(!disk.write_at(len, &[1]) && !disk.read_at(len, &mut [0]));
            store.lock().unwrap().1 = fail;
            let ok = match fail {
                Some(Op::Read) => disk.read_at(at, &mut [0; 512]),
                Some(Op::Flush) => disk.flush(),
                _ => disk.write_at(at, &[2; 4096]),
            };
            assert_eq!(ok, fail.is_none(), "{fail:?} {at}");
            // All works again, and the guest's retry too.
            store.lock().unwrap().1 = None;
            assert!(disk.write_at(at, &[3; 4096]) && disk.flush());
            assert_eq!(disk.close(1, [0; 2]), fail.is_none(), "{fail:?} {at}");
            assert_eq!(volume_head(&mut Faulty(store.clone())).unwrap().clean, fail.is_none(), "{fail:?} {at}");
            assert_eq!(Volume::open(Golden(pattern(len as usize, 1)), Faulty(store), 7).is_some(), fail.is_none(), "{fail:?} {at}");
        }
    }

    #[test]
    fn a_large_volume_costs_its_index_in_ram() {
        const GIB: u64 = 1 << 30;
        for (gib, most) in [(2, 300 << 10), (16, 420 << 10), (32, 600 << 10), (64, 1 << 20)] {
            assert!(VolumeDisk::<Golden, Golden>::ram(gib * GIB) <= most, "{gib} GiB");
            let store = VolumeDisk::<Golden, Golden>::store_len(gib * GIB).unwrap();
            assert!(store - gib * GIB <= 1 << 20, "{gib} GiB");
        }
        assert_eq!(VolumeDisk::<Golden, Golden>::store_len(u64::MAX), None);
    }
}
