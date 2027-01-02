//! The build guests' `/target` disks, each in an extent of the store.
//!
//! A lease of a lane gets the lane's own volume: what Cargo and the JIT left there is warm for the
//! next one. While it is in use, a second lease of the lane gets a disposable volume, as one
//! without a lane does. A volume is kept only when its guest gave it back whole; whatever a crash
//! or a power cut leaves behind is freed at the next start. Kept ones make room, the longest
//! unused first, and never leave the store less than [`floor`].
//!
//! Beside its volume a guest gets room to swap in, which goes with it: see [`SwapDisk`].

use makepad_agent_vm::makepados_vm::swap_offer;
use makepad_agent_vm::vmm::cow_block::{erase_volume, volume_head, word_hash, VolumeDisk, VolumeHead, VOLUME_NAME_MAX, WORD_HASH};
use makepad_agent_vm::vmm::virtio_blk::{BlockBackend, VecBlockBackend};
use makepad_os_core::store::vm_volume_floor as floor;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, TryLockError};
use std::time::{Duration, Instant};

type Disk = Box<dyn BlockBackend>;
type Volume = VolumeDisk<Disk, Disk>;

/// Where volumes lie: numbered extents of the store, or files in the tests.
pub trait VolumeStore: Send + Sync {
    /// How many there can be.
    fn slots(&self) -> u64;
    fn find(&self, slot: u64) -> Result<Option<Disk>, String>;
    /// `false` where it would leave the store less than [`floor`], or finds no room in one piece.
    fn alloc(&self, slot: u64, bytes: u64) -> Result<bool, String>;
    /// Whether there was one. The slot after the last never has any: an error for that one is from a
    /// store that cannot free.
    fn free(&self, slot: u64) -> Result<bool, String>;
    /// Its free and all its bytes.
    fn space(&self) -> Option<(u64, u64)>;
}

/// The largest disk up to `most` a store of `total` bytes holds four of, `least` if only that one fits.
pub fn disk_len(total: u64, least: u64, most: u64) -> Option<u64> {
    let share = total.saturating_sub(floor(total)) / 4;
    let mut len = most.max(least);
    while len > least && Volume::store_len(len)? > share { len = (len / 2).max(least); }
    (Volume::store_len(len)? <= share).then_some(len)
}

/// The image every volume starts as.
pub struct Base {
    pub open: Box<dyn Fn() -> Disk + Send + Sync>,
    id: u64,
    len: u64,
}

impl Base {
    /// `open` gives `image`, or `image` grown. Reads that once: a volume made over another image must
    /// not be taken for one of this. What growing adds follows from the image and the length.
    pub fn new(image: &mut impl BlockBackend, open: impl Fn() -> Disk + Send + Sync + 'static) -> Option<Self> {
        let len = open().len();
        let (mut id, mut at, mut buf) = (word_hash(WORD_HASH, &len.to_le_bytes()), 0, vec![0; 1 << 20]);
        while at < image.len() {
            let n = (image.len() - at).min(buf.len() as u64);
            if !image.read_at(at, &mut buf[..n as usize]) { return None; }
            id = word_hash(id, &buf[..n as usize]);
            at += n;
        }
        Some(Self { open: Box::new(open), id, len })
    }
}

const BLOCK: u64 = 4096;

/// An ext2 image of whole block groups, read as a larger one: more empty groups follow its own.
/// All of them have the same layout, so their metadata is made as it is read and takes no RAM.
#[derive(Clone)]
pub struct GrownExt2<B> {
    inner: B,
    groups: Arc<Groups>,
}

struct Groups {
    superblock: Vec<u8>,
    descriptors: Vec<u8>,
    /// The first ones are the image's own.
    own: u64,
    count: u64,
    blocks: u64,
    /// The bitmaps of an empty group.
    block_map: Vec<u8>,
    inode_map: Vec<u8>,
}

fn u32_at(bytes: &[u8], at: usize) -> u32 { u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) }
fn u16_at(bytes: &[u8], at: usize) -> u16 { u16::from_le_bytes(bytes[at..at + 2].try_into().unwrap()) }

/// A bitmap whose first `used` of `count` bits are set, and all that stand for nothing.
fn bitmap(used: u64, count: u64) -> Vec<u8> {
    let mut bits = vec![0xFF; BLOCK as usize];
    for bit in used..count { bits[bit as usize / 8] &= !(1 << (bit % 8)); }
    bits
}

impl<B: BlockBackend> GrownExt2<B> {
    /// `inner` with as many groups as fit `len` and the blocks its descriptors have. `None` where the
    /// image has anything but the plain layout `vm_img` writes: it is used as it is then.
    pub fn new(mut inner: B, len: u64) -> Option<Self> {
        let mut superblock = vec![0; 1024];
        if inner.len() < 2 * BLOCK || !inner.read_at(1024, &mut superblock) { return None; }
        let sb = |at| u64::from(u32_at(&superblock, at));
        let (inodes, all, blocks, per_group) = (sb(0), sb(4), sb(32), sb(40));
        // Clean, 4 KiB blocks from 0 on, revision 1, and the features `vm_img` sets alone.
        let plain = u16_at(&superblock, 56) == 0xEF53 && u16_at(&superblock, 58) == 1
            && [sb(20), sb(24), sb(28), sb(76), sb(92), sb(96), sb(100)] == [0, 2, 2, 1, 0, 2, 2];
        if !plain || sb(36) != blocks || !(8..=8 * BLOCK).contains(&blocks) || !(8..=8 * BLOCK).contains(&per_group) || all == 0 || all % blocks != 0 { return None; }
        let (own, inode_size) = (all / blocks, u64::from(u16_at(&superblock, 88)));
        if inodes != own * per_group || all * BLOCK != inner.len() || inode_size == 0 { return None; }
        let mut first = [0; 4];
        if !inner.read_at(BLOCK, &mut first) { return None; }
        // The superblock, the descriptors, two bitmaps and the inode table.
        let table = u64::from(u32::from_le_bytes(first)).checked_sub(1).filter(|t| (1..blocks).contains(t))?;
        let overhead = table + 3 + (per_group * inode_size).div_ceil(BLOCK);
        if overhead >= blocks || own * 32 > table * BLOCK { return None; }
        let mut descriptors = vec![0; (table * BLOCK) as usize];
        if !inner.read_at(BLOCK, &mut descriptors) { return None; }
        let maps = |group: u64| [1, 2, 3].map(|n| (group * blocks + table + n) as u32);
        for (group, d) in (0..own).zip(descriptors.chunks_exact(32)) {
            if [u32_at(d, 0), u32_at(d, 4), u32_at(d, 8)] != maps(group) || u16_at(d, 18) != 0 { return None; }
        }
        let count = (len / (blocks * BLOCK)).min(table * BLOCK / 32).min(u64::from(u32::MAX) / blocks.max(per_group))
            // A superblock names its group in 16 bits.
            .min(u64::from(u16::MAX) + 1).max(own);
        for (group, d) in (0..count).zip(descriptors.chunks_exact_mut(32)).skip(own as usize) {
            d.fill(0);
            for (at, map) in d.chunks_exact_mut(4).zip(maps(group)) { at.copy_from_slice(&map.to_le_bytes()); }
            d[12..14].copy_from_slice(&((blocks - overhead) as u16).to_le_bytes());
            d[14..16].copy_from_slice(&(per_group as u16).to_le_bytes());
        }
        let (free_blocks, free_inodes, more) = (sb(12), sb(16), count - own);
        for (at, value) in [(0, count * per_group), (4, count * blocks), (12, free_blocks + more * (blocks - overhead)), (16, free_inodes + more * per_group)] {
            superblock[at..at + 4].copy_from_slice(&u32::try_from(value).ok()?.to_le_bytes());
        }
        let groups = Groups { superblock, descriptors, own, count, blocks, block_map: bitmap(overhead, blocks), inode_map: bitmap(0, per_group) };
        Some(Self { inner, groups: Arc::new(groups) })
    }
}

impl<B: BlockBackend> BlockBackend for GrownExt2<B> {
    fn len(&self) -> u64 { self.groups.count * self.groups.blocks * BLOCK }

    fn read_at(&mut self, mut offset: u64, mut buf: &mut [u8]) -> bool {
        if offset.checked_add(buf.len() as u64).is_none_or(|end| end > self.len()) { return false; }
        let g = &*self.groups;
        let table = g.descriptors.len() as u64 / BLOCK;
        while !buf.is_empty() {
            let (group, block, within) = (offset / BLOCK / g.blocks, offset / BLOCK % g.blocks, (offset % BLOCK) as usize);
            let made = block <= table || group >= g.own && block <= table + 2;
            // The rest of the group from there on is the image's or zeros.
            let n = if made { BLOCK - within as u64 } else { (group + 1) * g.blocks * BLOCK - offset };
            let (now, rest) = buf.split_at_mut(n.min(buf.len() as u64) as usize);
            if !made {
                if group < g.own { if !self.inner.read_at(offset, now) { return false; } } else { now.fill(0); }
            } else {
                let mut copy;
                let bytes = if block == 0 {
                    copy = vec![0; BLOCK as usize];
                    let at = if group == 0 { 1024 } else { 0 };
                    copy[at..at + 1024].copy_from_slice(&g.superblock);
                    copy[at + 90..at + 92].copy_from_slice(&(group as u16).to_le_bytes());
                    &copy
                } else if block <= table {
                    &g.descriptors[((block - 1) * BLOCK) as usize..]
                } else if block == table + 1 { &g.block_map } else { &g.inode_map };
                now.copy_from_slice(&bytes[within..within + now.len()]);
            }
            offset += now.len() as u64;
            buf = rest;
        }
        true
    }

    fn write_at(&mut self, _: u64, data: &[u8]) -> bool { data.is_empty() }
}

/// Whether the ext file system on `disk` can serve another lease; why not, if it cannot. Returns
/// the second it was last mounted or written in, by its guest's clock.
fn reusable(disk: &mut impl BlockBackend) -> Result<u64, &'static str> {
    let mut sb = [0; 64];
    if !disk.read_at(1024, &mut sb) { return Err("its superblock cannot be read"); }
    if u16_at(&sb, 56) != 0xEF53 { return Err("it holds no ext file system"); }
    // `s_state`: 1 is unmounted whole, 2 is errors found, 4 is orphans being recovered. The guest's
    // kernel clears the first while it writes, and sets it again when it goes read-only.
    if u16_at(&sb, 58) != 1 { return Err("its file system is not clean"); }
    // A fuller one would fail the build after next; one that starts empty costs less than that.
    if u32_at(&sb, 12) < u32_at(&sb, 4) / 4 { return Err("its file system is almost full"); }
    // `s_mtime` and `s_wtime`.
    Ok(u64::from(u32_at(&sb, 44).max(u32_at(&sb, 48))))
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Use { Held, Saving, Idle }

struct Slot {
    id: u64,
    /// Empty for a disposable one.
    lane: String,
    state: Use,
    /// When its last lease ended, and no earlier than anything a guest wrote to it.
    used_ms: u64,
    note: [u64; 2],
}

#[derive(Default)]
struct Table {
    slots: Vec<Slot>,
    /// Leases that were granted and have yet to open their volume.
    promised: u64,
    /// Those that have opened it and have yet to ask for their swap.
    swapless: u64,
    /// The numbers and sizes of the swap extents in use. One that could not be freed has no size:
    /// its space does not come back.
    swaps: Vec<(u64, u64)>,
    space: Option<(Instant, u64, u64)>,
}

/// How long a reading of the store's free space serves: it takes reading its whole bitmap.
const SPACE: Duration = Duration::from_secs(10);
/// How long a lease waits for the last one of its lane to give the volume back.
const SAVING: Duration = Duration::from_secs(20);

pub struct Volumes {
    store: Box<dyn VolumeStore>,
    base: Base,
    /// The lanes' folders on this node. Dropping a lane takes its folder, and so the volume's marker.
    lanes: PathBuf,
    table: Mutex<Table>,
    saved: Condvar,
    /// The last answer of [`Self::room`].
    room: AtomicBool,
    swaps: Option<Swaps>,
}

/// Where the guests' swap lies.
struct Swaps {
    store: Box<dyn VolumeStore>,
    /// The size of every swap disk, which a template and its clones must agree on. What is behind
    /// one may be less.
    len: u64,
    /// The last answers of [`Volumes::swap_room`].
    room: AtomicU64,
    share: AtomicU64,
    /// The node names its swap: no lease starts without its share.
    promised: AtomicBool,
}

impl Swaps {
    /// What a guest gets where `left` bytes are to be had: all of a disk, half, or none.
    fn size(&self, left: u64) -> u64 { [self.len, self.len / 2].into_iter().find(|size| *size <= left).unwrap_or(0) }
}

/// The first block of a swap disk with `bytes` behind it.
fn offer(bytes: u64) -> [u8; BLOCK as usize] {
    let mut head = [0; BLOCK as usize];
    head[..16].copy_from_slice(&swap_offer(bytes));
    head
}

impl Volumes {
    /// Finds the volumes that were kept and frees the rest, and all swap. `swaps` says where that
    /// goes and how much a guest gets at most.
    pub fn start(store: Box<dyn VolumeStore>, base: Base, lanes: PathBuf, swaps: Option<(Box<dyn VolumeStore>, u64)>) -> Result<Arc<Self>, String> {
        // A store that cannot free volumes gets none, and none it has is touched.
        store.free(store.slots())?;
        let swaps = swaps.and_then(|(store, len)| match reap(&*store) {
            Ok(freed) => {
                eprintln!("[devhub] VM swap: up to {} MiB for a guest, {freed} left ones freed", len >> 20);
                Some(Swaps { store, len, room: AtomicU64::new(0), share: AtomicU64::new(0), promised: AtomicBool::new(false) })
            }
            Err(e) => { eprintln!("[devhub] VM guests get no swap: {e}"); None }
        });
        let volumes = Self { store, base, lanes, table: Mutex::default(), saved: Condvar::new(), room: AtomicBool::new(false), swaps };
        let mut table = volumes.lock();
        for id in 0..volumes.store.slots() {
            let Some(mut disk) = volumes.store.find(id)? else { continue };
            let kept = volume_head(&mut disk).filter(|h| h.clean && h.base == volumes.base.id && h.len == volumes.base.len
                && lane_name(&h.name) && !volumes.dropped(&h.name));
            let twin = kept.as_ref().and_then(|h| table.slots.iter().position(|s| s.lane == h.name));
            let newer = |h: &VolumeHead| twin.is_none_or(|i| table.slots[i].used_ms < h.used_ms);
            let Some(head) = kept.filter(newer) else {
                volumes.erase(id, Some(disk));
                continue;
            };
            if let Some(i) = twin { volumes.evict(&mut table, i); }
            table.slots.push(Slot { id, lane: head.name, state: Use::Idle, used_ms: head.used_ms, note: head.note });
        }
        eprintln!("[devhub] VM volumes: {} kept, {} MiB each", table.slots.len(), volumes.base.len >> 20);
        drop(table);
        Ok(Arc::new(volumes))
    }

    /// The host RAM a guest's open volume and its swap take.
    pub fn ram(&self) -> u64 { Volume::ram(self.base.len) + self.swaps.as_ref().map_or(0, |s| s.len.div_ceil(BLOCK * 8)) }

    /// The disk of a guest that is not on a lease yet.
    pub fn unbound(&self) -> TargetDisk {
        TargetDisk { len: self.base.len, state: Arc::new(Mutex::new(Bound { base: (self.base.open)(), volume: None, written: false })) }
    }

    /// The swap disk of a guest that is not on a lease yet: it offers nothing.
    pub fn unbound_swap(&self) -> Option<SwapDisk> {
        self.swaps.as_ref().map(|s| SwapDisk { len: s.len, state: Arc::default() })
    }

    /// A swap disk with a little of the host's RAM behind it, to see whether a guest swaps at all.
    pub fn trial_swap(&self) -> Option<SwapDisk> {
        let swap = self.unbound_swap()?;
        let len = swap.len.min(1 << 20);
        let mut bytes = vec![0; len as usize];
        bytes[..BLOCK as usize].copy_from_slice(&offer(len));
        *swap.lock() = Some(Backing::new(0, len, Box::new(VecBlockBackend::new(bytes))));
        Some(swap)
    }

    fn lock(&self) -> MutexGuard<'_, Table> { self.table.lock().unwrap_or_else(|e| e.into_inner()) }

    fn marker(&self, lane: &str) -> PathBuf { self.lanes.join(lane).join("vm-target") }

    /// Whether the lane went since it got its volume. One that cannot be looked up stays.
    fn dropped(&self, lane: &str) -> bool { matches!(self.marker(lane).try_exists(), Ok(false)) }

    fn mark(&self, lane: &str) {
        let path = self.marker(lane);
        if let Err(e) = std::fs::create_dir_all(self.lanes.join(lane)).and_then(|()| std::fs::write(&path, "")) {
            eprintln!("[devhub] {}: {e}", path.display());
        }
    }

    fn erase(&self, id: u64, disk: Option<Disk>) {
        if let Some(mut disk) = disk.or_else(|| self.store.find(id).ok().flatten()) {
            if !erase_volume(&mut disk) { eprintln!("[devhub] VM volume {id} not erased"); }
        }
        if let Err(e) = self.store.free(id) { eprintln!("[devhub] VM volume {id} not freed: {e}"); }
    }

    fn evict(&self, table: &mut Table, index: usize) {
        let slot = table.slots.swap_remove(index);
        self.erase(slot.id, None);
        table.space = None;
    }

    /// The store's free and all its bytes; `None` if it cannot tell now.
    fn space(&self, table: &mut Table) -> Option<(u64, u64)> {
        if table.space.is_none_or(|(read, ..)| read.elapsed() >= SPACE) {
            table.space = self.store.space().map(|(free, total)| (Instant::now(), free, total));
        }
        table.space.map(|(_, free, total)| (free, total))
    }

    fn need(&self) -> u64 { Volume::store_len(self.base.len).unwrap_or(u64::MAX) }

    /// The idle volume unused for the longest time, skipping `keep` when one is protected.
    fn oldest(table: &Table, keep: Option<u64>) -> Option<usize> {
        (0..table.slots.len())
            .filter(|&i| table.slots[i].state == Use::Idle && Some(table.slots[i].id) != keep)
            .min_by_key(|&i| table.slots[i].used_ms)
    }

    fn fits(&self, table: &mut Table) -> bool {
        let Some((free, total)) = self.space(table) else { return false };
        let idle = table.slots.iter().filter(|s| s.state == Use::Idle).count() as u64;
        let more = table.promised + 1;
        table.slots.len() as u64 - idle + more <= self.store.slots()
            && (free + idle * self.need()).saturating_sub(floor(total)) >= more.saturating_mul(self.need())
    }

    /// Whether one more guest finds a volume, if the idle ones make room. While a volume is being
    /// made or freed this is the last answer: a node's status must not wait for the disk.
    /// [`Self::target`] asks again.
    pub fn room(&self) -> bool {
        let mut table = match self.table.try_lock() {
            Ok(table) => table,
            Err(TryLockError::Poisoned(e)) => e.into_inner(),
            Err(TryLockError::WouldBlock) => return self.room.load(Ordering::Relaxed),
        };
        let room = self.fits(&mut table);
        self.room.store(room, Ordering::Relaxed);
        room
    }

    /// The bytes left for swap beside the volumes of `guests` that have yet to open theirs. Idle
    /// volumes but `keep` would make room, being caches that a lane can build again.
    fn swap_space(&self, table: &mut Table, guests: u64, keep: Option<u64>) -> u64 {
        let Some((free, total)) = self.space(table) else { return 0 };
        let idle = table.slots.iter().filter(|s| s.state == Use::Idle && Some(s.id) != keep).count() as u64;
        (free + idle * self.need()).saturating_sub(floor(total)).saturating_sub(guests.saturating_mul(self.need()))
    }

    /// The bytes that a guest can swap to when no other is there: what this node has to offer, however
    /// many run now. A lease waits until they are there for it ([`Self::swap_ready`]).
    pub fn swap_share(&self) -> u64 { self.swap_room().1 }

    /// Whether the next lease's guest gets all of [`Self::swap_share`].
    pub fn swap_ready(&self) -> bool {
        let (next, share) = self.swap_room();
        next >= share
    }

    /// The bytes that the next lease's guest can swap to now, none without room for its volume, and
    /// what it could with all others gone. As in [`Self::room`], this is the last answer while the
    /// disk is busy.
    fn swap_room(&self) -> (u64, u64) {
        let Some(swaps) = &self.swaps else { return (0, 0) };
        if let Ok(mut table) = self.table.try_lock() {
            let (next, share) = self.swap_left(swaps, &mut table);
            swaps.room.store(next, Ordering::Relaxed);
            swaps.share.store(share, Ordering::Relaxed);
        }
        (swaps.room.load(Ordering::Relaxed), swaps.share.load(Ordering::Relaxed))
    }

    /// [`Self::swap_room`] as the table has it.
    fn swap_left(&self, swaps: &Swaps, table: &mut Table) -> (u64, u64) {
        let waiting = table.promised + table.swapless;
        let next = if self.fits(table) && table.swaps.len() as u64 + waiting < swaps.store.slots() {
            let promised = table.promised;
            let mut left = self.swap_space(table, promised + 1, None);
            // The leases that were granted before it take their swap first.
            for _ in 0..waiting { left -= swaps.size(left); }
            swaps.size(left)
        } else { 0 };
        let lost = table.swaps.iter().filter(|s| s.1 == 0).count() as u64;
        let share = match self.space(table) {
            Some((free, total)) if lost < swaps.store.slots() => {
                let held = table.slots.len() as u64 * self.need() + table.swaps.iter().map(|s| s.1).sum::<u64>();
                swaps.size((free + held).saturating_sub(floor(total)).saturating_sub(self.need()))
            }
            _ => 0,
        };
        (next, share)
    }

    /// From now on a claim to a volume is one to [`Self::swap_share`] too: leases are placed by it.
    pub fn promise_swap(&self) {
        if let Some(swaps) = &self.swaps { swaps.promised.store(true, Ordering::Release); }
    }

    /// Makes an extent to swap to, leaving the volume `keep` alone. A guest works without one, so
    /// there is no error to it. The lease counts as `swapless` until the table has the extent.
    fn open_swap(&self, keep: Option<u64>) -> Option<Backing> {
        let swaps = self.swaps.as_ref()?;
        let mut table = self.lock();
        table.swapless -= 1;
        let id = (0..swaps.store.slots()).find(|id| table.swaps.iter().all(|s| s.0 != *id))?;
        let promised = table.promised;
        let most = swaps.size(self.swap_space(&mut table, promised, keep));
        for bytes in [most, most / 2].into_iter().filter(|b| *b >= swaps.len / 2 && *b != 0) {
            while self.space(&mut table).is_some_and(|(free, total)| free < floor(total) + bytes) {
                let Some(oldest) = Self::oldest(&table, keep) else { break };
                eprintln!("[devhub] VM volume of lane {} freed for swap", table.slots[oldest].lane);
                self.evict(&mut table, oldest);
            }
            match swaps.store.alloc(id, bytes) {
                Ok(true) => {}
                // Not in one piece: half of it may be.
                Ok(false) => continue,
                Err(e) => { eprintln!("[devhub] VM swap: {e}"); return None; }
            }
            table.space = None;
            table.swaps.push((id, bytes));
            let mut disk = swaps.store.find(id).ok().flatten();
            if let Some(disk) = disk.take_if(|d| d.write_at(0, &offer(bytes))) { return Some(Backing::new(id, bytes, disk)); }
            eprintln!("[devhub] VM swap {id} cannot be written");
            drop(table);
            self.free_swap(id);
            return None;
        }
        eprintln!("[devhub] VM swap: no room in the store");
        None
    }

    fn free_swap(&self, id: u64) {
        let Some(swaps) = &self.swaps else { return };
        let mut table = self.lock();
        table.space = None;
        match swaps.store.free(id) {
            Ok(_) => table.swaps.retain(|s| s.0 != id),
            // Its number stays taken until the next start.
            Err(e) => {
                eprintln!("[devhub] VM swap {id} not freed: {e}");
                for swap in table.swaps.iter_mut().filter(|s| s.0 == id) { swap.1 = 0; }
            }
        }
    }

    /// Frees the volumes of dropped lanes, and idle ones while the store is short of space.
    pub fn sweep(&self) {
        let mut table = self.lock();
        while let Some(gone) = table.slots.iter().position(|s| s.state == Use::Idle && self.dropped(&s.lane)) {
            eprintln!("[devhub] VM volume of lane {} freed with its lane", table.slots[gone].lane);
            self.evict(&mut table, gone);
        }
        loop {
            let Some((free, total)) = self.space(&mut table) else { return };
            let Some(oldest) = Self::oldest(&table, None).filter(|_| free < floor(total)) else { return };
            eprintln!("[devhub] VM volume of lane {} freed for space", table.slots[oldest].lane);
            self.evict(&mut table, oldest);
        }
    }

    /// A guest's claim to a volume and its swap, made before the guest starts. [`Self::swap_ready`] may
    /// have been an old answer: the table decides.
    pub fn target(self: &Arc<Self>) -> Result<Arc<Target>, String> {
        let mut table = self.lock();
        if !self.fits(&mut table) { return Err("busy: no disk space for a VM target".into()); }
        if let Some(swaps) = self.swaps.as_ref().filter(|s| s.promised.load(Ordering::Acquire)) {
            let (next, share) = self.swap_left(swaps, &mut table);
            if next < share { return Err("busy: guests hold the swap space".into()); }
        }
        table.promised += 1;
        Ok(Arc::new(Target { volumes: self.clone(), disk: self.unbound(), swap: self.unbound_swap(), wanted: OnceLock::new(), opened: Mutex::new(false) }))
    }

    /// The modification time to show `source` with. Cargo takes what it built for fresh if the lane's
    /// volume last served this very source at this very time, and builds what a later one brings.
    fn stamp(&self, lane: &str, source: u64, now_s: u64) -> u64 {
        let table = self.lock();
        match table.slots.iter().find(|s| !lane.is_empty() && s.lane == lane) {
            Some(slot) if slot.note[0] == source && slot.note[1] != 0 => slot.note[1],
            // Neither a clock that went back nor a lease within the same second may make a changed
            // source look as old as the last one or what that built.
            Some(slot) => now_s.max(slot.used_ms / 1000 + 1).max(slot.note[1] + 1),
            None => now_s,
        }
    }

    /// The lane's volume, or a disposable one while another lease has that. `active` turns false
    /// when the lease ends.
    fn open(&self, wanted: &Wanted, active: &dyn Fn() -> bool) -> Result<(Opened, Volume), String> {
        let mut table = self.lock();
        let mut lane = if lane_name(&wanted.lane) { wanted.lane.as_str() } else { "" };
        let mut keep = None;
        let started = Instant::now();
        while !lane.is_empty() {
            let Some(at) = table.slots.iter().position(|s| s.lane == lane) else { break };
            match table.slots[at].state {
                Use::Saving if started.elapsed() < SAVING && active() => {
                    table = self.saved.wait_timeout(table, Duration::from_millis(100)).unwrap_or_else(|e| e.into_inner()).0;
                }
                // Another lease used it since this one's source got its time: Cargo would take what
                // that one built for newer than the source.
                Use::Idle if table.slots[at].note != wanted.note()
                    && (table.slots[at].used_ms / 1000 >= wanted.mtime_s || table.slots[at].note[1] >= wanted.mtime_s) => lane = "",
                Use::Idle => match self.marker(lane).try_exists() {
                    Ok(true) => {
                        let changed = table.slots[at].note != wanted.note();
                        let opened = self.store.find(table.slots[at].id)?.and_then(|disk| Volume::open((self.base.open)(), disk, self.base.id))
                            .ok_or("it cannot be opened").and_then(|mut volume| match reusable(&mut volume)? {
                                written_s if changed && written_s >= wanted.mtime_s => Err("it was written later than the source is shown"),
                                written_s => Ok((volume, written_s)),
                            });
                        match opened {
                            Ok((volume, written_s)) => {
                                table.slots[at].used_ms = table.slots[at].used_ms.max(written_s.saturating_mul(1000));
                                table.slots[at].state = Use::Held;
                                return Ok((Opened { id: table.slots[at].id, lane: lane.into(), warm: true, keep }, volume));
                            }
                            Err(why) => {
                                eprintln!("[devhub] VM volume of lane {lane} not used again: {why}");
                                self.evict(&mut table, at);
                                break;
                            }
                        }
                    }
                    Ok(false) => { self.evict(&mut table, at); break; }
                    // Nobody knows whether this is still the lane that built it.
                    Err(e) => {
                        eprintln!("[devhub] VM volume of lane {lane} left alone: {}: {e}", self.marker(lane).display());
                        keep = Some(table.slots[at].id);
                        lane = "";
                    }
                },
                _ => lane = "",
            }
        }
        if !active() { return Err("VM lease ended".into()); }
        loop {
            let mut unused = None;
            for id in (0..self.store.slots()).filter(|id| table.slots.iter().all(|s| s.id != *id)) {
                if self.store.find(id)?.is_none() { unused = Some(id); break; }
            }
            if let Some(id) = unused {
                // Only the store knows what else is being written: it keeps the floor.
                if self.store.alloc(id, self.need())? {
                    let head = VolumeHead { name: lane.into(), len: self.base.len, base: self.base.id, ..VolumeHead::default() };
                    let volume = self.store.find(id).ok().flatten().and_then(|disk| Volume::create((self.base.open)(), disk, head));
                    let Some(volume) = volume else {
                        self.erase(id, None);
                        return Err("the store cannot write a VM target".into());
                    };
                    table.space = None;
                    table.slots.push(Slot { id, lane: lane.into(), state: Use::Held, used_ms: 0, note: [0; 2] });
                    if !lane.is_empty() { self.mark(lane); }
                    return Ok((Opened { id, lane: lane.into(), warm: false, keep }, volume));
                }
            }
            // No room, or none in one piece.
            let oldest = Self::oldest(&table, keep).ok_or("no disk space for a VM target")?;
            eprintln!("[devhub] VM volume of lane {} freed for another", table.slots[oldest].lane);
            self.evict(&mut table, oldest);
        }
    }

    /// Takes a volume back: `whole` says its guest let go of it.
    fn close(&self, opened: &Opened, mut volume: Volume, whole: bool, note: [u64; 2]) {
        // Never earlier than before or than the guest's last write: a clock that went back must not
        // hide what was built since. The note keeps the time the source was shown with: at a later
        // one, Cargo would build all of the same source again.
        let before = self.lock().slots.iter().find(|s| s.id == opened.id).map_or(0, |s| s.used_ms);
        let mut kept = None;
        if whole && !opened.lane.is_empty() && !self.dropped(&opened.lane) {
            match reusable(&mut volume).and_then(|written_s| {
                let used_ms = makepad_devhub::proto::wall_ms().max(before).max(written_s * 1000);
                volume.close(used_ms, note).then_some(used_ms).ok_or("its disk failed")
            }) {
                Ok(used_ms) => kept = Some(used_ms),
                Err(why) => eprintln!("[devhub] VM volume of lane {} not kept: {why}", opened.lane),
            }
        }
        let mut table = self.lock();
        let Some(at) = table.slots.iter().position(|s| s.id == opened.id) else { return };
        if let Some(used_ms) = kept {
            let slot = &mut table.slots[at];
            (slot.state, slot.used_ms, slot.note) = (Use::Idle, used_ms, note);
        } else {
            self.evict(&mut table, at);
        }
        drop(table);
        self.saved.notify_all();
        self.sweep();
    }
}

/// Frees every extent of `store`: none outlives the guest it was for. Returns how many there were.
fn reap(store: &dyn VolumeStore) -> Result<usize, String> {
    // Whether it can free at all, before anything is touched.
    store.free(store.slots())?;
    (0..store.slots()).try_fold(0, |freed, id| Ok(freed + usize::from(store.free(id)?)))
}

/// Whether `lane` can name a volume and a folder.
fn lane_name(lane: &str) -> bool {
    !lane.is_empty() && lane.len() <= VOLUME_NAME_MAX && !lane.starts_with('.')
        && lane.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.+".contains(&b))
}

struct Opened {
    id: u64,
    lane: String,
    /// It has served the lane before.
    warm: bool,
    /// The volume that may be the lane's own, and must not make room for this lease.
    keep: Option<u64>,
}

/// What a lease wants of its volume, known at its first run.
struct Wanted {
    lane: String,
    source: u64,
    mtime_s: u64,
}

impl Wanted {
    fn note(&self) -> [u64; 2] { [self.source, self.mtime_s] }
}

/// One guest's `/target`: a claim, then a volume, then nothing.
pub struct Target {
    volumes: Arc<Volumes>,
    disk: TargetDisk,
    swap: Option<SwapDisk>,
    wanted: OnceLock<Wanted>,
    /// The claim has been used.
    opened: Mutex<bool>,
}

impl Target {
    /// Names the lane, once, empty for a disposable volume. Returns the time to show the source with.
    pub fn want(&self, lane: &str, source_id: &str) -> u64 {
        self.wanted.get_or_init(|| {
            let source = word_hash(WORD_HASH, source_id.as_bytes());
            let now = makepad_devhub::proto::wall_ms() / 1000;
            Wanted { lane: lane.into(), source, mtime_s: self.volumes.stamp(lane, source, now) }
        }).mtime_s
    }

    pub fn wanted(&self) -> bool { self.wanted.get().is_some() }

    /// Gives the guest's disk its volume. Before its first mount: the disk was the bare image so far.
    pub fn open(&self, active: &dyn Fn() -> bool) -> Result<(), String> {
        let wanted = self.wanted.get().ok_or("no run named the VM target")?;
        let mut done = self.opened.lock().unwrap();
        if std::mem::replace(&mut *done, true) { return Err("the VM target was opened before".into()); }
        let opened = self.volumes.open(wanted, active);
        {
            let mut table = self.volumes.lock();
            table.promised -= 1;
            // Its swap is still to come, and nobody else's until then.
            if opened.is_ok() && self.swap.is_some() { table.swapless += 1; }
        }
        let (opened, volume) = opened?;
        eprintln!("[devhub] VM target: volume {} {}", opened.id, match (opened.lane.as_str(), opened.warm) {
            ("", _) => "for this lease alone".into(),
            (lane, true) => format!("of lane {lane} again"),
            (lane, false) => format!("new for lane {lane}"),
        });
        let keep = opened.keep;
        let mut bound = self.disk.lock();
        (bound.volume, bound.written) = (Some((opened, volume)), false);
        drop(bound);
        // The volume first: a build needs that.
        if let Some(swap) = &self.swap { *swap.lock() = self.volumes.open_swap(keep); }
        Ok(())
    }

    pub fn disk(&self) -> TargetDisk { self.disk.clone() }

    pub fn swap(&self) -> Option<SwapDisk> { self.swap.clone() }

    /// Whether the volume is to outlive its lease. It is `Saving` from then on: the lane's next
    /// lease waits for it.
    pub fn save(&self) -> bool {
        let bound = self.disk.lock();
        let Some((opened, _)) = bound.volume.as_ref().filter(|(o, _)| !o.lane.is_empty()) else { return false };
        let mut table = self.volumes.lock();
        let Some(slot) = table.slots.iter_mut().find(|s| s.id == opened.id) else { return false };
        slot.state = Use::Saving;
        if let Some(w) = self.wanted.get() { slot.note = w.note(); }
        true
    }

    /// Ends the guest's use of the disk; whatever it still writes fails. The volume is kept if the
    /// guest `released` it or never wrote to it, the swap never.
    pub fn close(&self, released: bool) {
        // No write is under way once the lock was had, and none starts without the backing.
        let swap = self.swap.as_ref().and_then(|s| s.lock().take());
        if let Some(Backing { id, disk, .. }) = swap {
            drop(disk);
            self.volumes.free_swap(id);
        }
        let (volume, whole) = {
            let mut bound = self.disk.lock();
            (bound.volume.take(), released || !bound.written)
        };
        let Some((opened, volume)) = volume else { return };
        // A volume made for nothing holds nothing to keep.
        let whole = whole && volume.own_bytes() != 0;
        let note = self.wanted.get().map_or([0; 2], Wanted::note);
        self.volumes.close(&opened, volume, whole, note);
    }
}

impl Drop for Target {
    fn drop(&mut self) {
        self.close(false);
        if !*self.opened.get_mut().unwrap_or_else(|e| e.into_inner()) { self.volumes.lock().promised -= 1; }
    }
}

struct Bound {
    base: Disk,
    volume: Option<(Opened, Volume)>,
    written: bool,
}

/// The guest's block device. It reads as the image, and takes no write, until a volume is behind it:
/// a template is frozen with one, and each clone brings its own.
#[derive(Clone)]
pub struct TargetDisk {
    len: u64,
    state: Arc<Mutex<Bound>>,
}

impl TargetDisk {
    fn lock(&self) -> MutexGuard<'_, Bound> { self.state.lock().unwrap_or_else(|e| e.into_inner()) }
}

impl BlockBackend for TargetDisk {
    fn len(&self) -> u64 { self.len }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> bool {
        let mut bound = self.lock();
        let bound = &mut *bound;
        match &mut bound.volume { Some((_, volume)) => volume.read_at(offset, buf), None => bound.base.read_at(offset, buf) }
    }

    fn write_at(&mut self, offset: u64, data: &[u8]) -> bool {
        let mut bound = self.lock();
        bound.written = true;
        bound.volume.as_mut().is_some_and(|(_, volume)| volume.write_at(offset, data))
    }

    fn flush(&mut self) -> bool { self.lock().volume.as_mut().is_none_or(|(_, volume)| volume.flush()) }

    fn discard(&mut self, offset: u64, len: u64) -> bool {
        let mut bound = self.lock();
        bound.written = true;
        bound.volume.as_mut().is_none_or(|(_, volume)| volume.discard(offset, len))
    }
}

/// The extent behind a [`SwapDisk`].
struct Backing {
    id: u64,
    bytes: u64,
    disk: Disk,
    /// A bit for each block that the guest wrote.
    written: Vec<u64>,
}

impl Backing {
    /// `disk` starts with its offer.
    fn new(id: u64, bytes: u64, disk: Disk) -> Self {
        let mut written = vec![0; bytes.div_ceil(BLOCK * 64) as usize];
        written[0] = 1;
        Self { id, bytes, disk, written }
    }

    fn written(&self, block: u64) -> bool { self.written[block as usize / 64] >> (block % 64) & 1 != 0 }

    /// The end of the run of blocks from `block` on, up to `end`, that are all written or all not.
    fn run(&self, block: u64, end: u64) -> u64 {
        let written = self.written(block);
        (block + 1..end).find(|&b| self.written(b) != written).unwrap_or(end)
    }

    fn write(&mut self, offset: u64, data: &[u8]) -> bool {
        let Some(end) = offset.checked_add(data.len() as u64).filter(|end| *end <= self.bytes) else { return false };
        if data.is_empty() { return true; }
        // The rest of a block that is written in part for the first time must not show what the store
        // had there.
        for (block, part) in [(offset / BLOCK, offset % BLOCK != 0), ((end - 1) / BLOCK, end % BLOCK != 0)] {
            if part && !self.written(block) {
                let at = block * BLOCK;
                if !self.disk.write_at(at, &[0; BLOCK as usize][..BLOCK.min(self.bytes - at) as usize]) { return false; }
                self.written[block as usize / 64] |= 1 << (block % 64);
            }
        }
        if !self.disk.write_at(offset, data) { return false; }
        for block in offset / BLOCK..end.div_ceil(BLOCK) { self.written[block as usize / 64] |= 1 << (block % 64); }
        true
    }

    fn read(&mut self, mut offset: u64, mut buf: &mut [u8]) -> bool {
        while !buf.is_empty() {
            let end = offset + buf.len() as u64;
            // Past what is behind the disk there are zeros too.
            let blocks = self.bytes.div_ceil(BLOCK);
            let (block, last) = (offset / BLOCK, end.div_ceil(BLOCK).min(blocks));
            let (written, to) = if block < last { (self.written(block), (self.run(block, last) * BLOCK).min(end)) } else { (false, end) };
            let (now, rest) = buf.split_at_mut((to - offset) as usize);
            if !written { now.fill(0); } else if !self.disk.read_at(offset, now) { return false; }
            (offset, buf) = (to, rest);
        }
        true
    }
}

/// Where a guest pages to when its RAM is full. All that it has not written itself reads as zeros,
/// never as what the store held there before. It takes no write until an extent is behind it, which
/// is gone when its guest is: nothing on it is worth keeping or safe to give another.
#[derive(Clone)]
pub struct SwapDisk {
    len: u64,
    state: Arc<Mutex<Option<Backing>>>,
}

impl SwapDisk {
    fn lock(&self) -> MutexGuard<'_, Option<Backing>> { self.state.lock().unwrap_or_else(|e| e.into_inner()) }
}

impl BlockBackend for SwapDisk {
    fn len(&self) -> u64 { self.len }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> bool {
        if offset.checked_add(buf.len() as u64).is_none_or(|end| end > self.len) { return false; }
        match &mut *self.lock() {
            Some(backing) => backing.read(offset, buf),
            None => { buf.fill(0); true }
        }
    }

    fn write_at(&mut self, offset: u64, data: &[u8]) -> bool { self.lock().as_mut().is_some_and(|b| b.write(offset, data)) }

    fn flush(&mut self) -> bool { self.lock().as_mut().is_none_or(|b| b.disk.flush()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub const GIB: u64 = 1 << 30;

    pub const BLOCKS: u64 = 64;
    const INODES: u64 = 16;
    /// Superblock, descriptors, two bitmaps and one block of inodes.
    const OVERHEAD: u64 = 5;

    /// An image as `vm_img` writes one, of tiny groups, the first with `data` blocks in use.
    pub fn ext2(groups: u64, data: u64) -> Vec<u8> {
        let mut image = vec![0; (groups * BLOCKS * BLOCK) as usize];
        let mut sb = vec![0u8; 1024];
        let words = [(0, groups * INODES), (4, groups * BLOCKS), (12, groups * (BLOCKS - OVERHEAD) - data), (16, groups * INODES - 11),
            (24, 2), (28, 2), (32, BLOCKS), (36, BLOCKS), (40, INODES), (76, 1), (84, 11), (96, 2), (100, 2)];
        for (at, value) in words { sb[at..at + 4].copy_from_slice(&(value as u32).to_le_bytes()); }
        for (at, value) in [(54, 0xFFFF), (56, 0xEF53), (58, 1), (60, 2), (88, 256u16)] { sb[at..at + 2].copy_from_slice(&value.to_le_bytes()); }
        let mut table = vec![0u8; BLOCK as usize];
        for group in 0..groups {
            let (used, inodes) = if group == 0 { (OVERHEAD + data, 11) } else { (OVERHEAD, 0) };
            let d = &mut table[group as usize * 32..];
            for n in 0..3 { d[n * 4..n * 4 + 4].copy_from_slice(&((group * BLOCKS) as u32 + 2 + n as u32).to_le_bytes()); }
            d[12..14].copy_from_slice(&((BLOCKS - used) as u16).to_le_bytes());
            d[14..16].copy_from_slice(&((INODES - inodes) as u16).to_le_bytes());
            let maps = ((group * BLOCKS + 2) * BLOCK) as usize;
            image[maps..][..BLOCK as usize].copy_from_slice(&bitmap(used, BLOCKS));
            image[maps + BLOCK as usize..][..BLOCK as usize].copy_from_slice(&bitmap(inodes, INODES));
        }
        for group in 0..groups {
            sb[90..92].copy_from_slice(&(group as u16).to_le_bytes());
            let at = (group * BLOCKS * BLOCK) as usize;
            image[if group == 0 { 1024 } else { at }..][..1024].copy_from_slice(&sb);
            image[at + BLOCK as usize..][..BLOCK as usize].copy_from_slice(&table);
        }
        for block in OVERHEAD..OVERHEAD + data { image[(block * BLOCK) as usize..][..BLOCK as usize].fill(block as u8 + 1); }
        image
    }

    pub fn read(disk: &mut impl BlockBackend, offset: u64, len: usize) -> Vec<u8> {
        let mut out = vec![0xEE; len];
        assert!(disk.read_at(offset, &mut out));
        out
    }

    #[test]
    fn a_grown_image_is_the_one_written_at_that_size() {
        let grow = |image: Vec<u8>, groups: u64| GrownExt2::new(VecBlockBackend::new(image), groups * BLOCKS * BLOCK);
        let (small, large) = (ext2(2, 9), ext2(7, 9));
        let mut grown = grow(small.clone(), 7).unwrap();
        assert_eq!(grown.len(), large.len() as u64);
        for step in [512, 5000, 300_000, large.len()] {
            for (i, part) in large.chunks(step).enumerate() { assert!(read(&mut grown, (i * step) as u64, part.len()) == part, "{step} {i}"); }
        }
        assert!(!grown.read_at(large.len() as u64 - 1, &mut [0; 2]) && !grown.write_at(0, &[1]));
        assert_eq!(grow(small.clone(), 1).unwrap().len(), small.len() as u64, "never smaller");
        assert_eq!(grow(small.clone(), 1000).unwrap().len(), 128 * BLOCKS * BLOCK, "one block of descriptors");
        // Dirty, journalled, 64-bit, another block size, a moved bitmap, a partial group: left as they are.
        for (at, byte) in [(1024 + 58, 0), (1024 + 36, 1), (1024 + 92, 4), (1024 + 96, 0x82), (1024 + 24, 0), (4096 + 32, 77), (1024 + 4, 100)] {
            let mut odd = small.clone();
            odd[at] = byte;
            assert!(grow(odd, 7).is_none(), "{at}");
        }
        assert!(grow(vec![0; 1 << 16], 7).is_none() && grow(Vec::new(), 7).is_none());
    }

    #[test]
    fn a_target_takes_a_quarter_of_the_store_at_most() {
        assert_eq!([10, 100, 1000].map(|gib| floor(gib * GIB) / GIB), [4, 10, 32]);
        assert_eq!(disk_len(512 * GIB, 2 * GIB, 16 * GIB), Some(16 * GIB));
        assert_eq!(disk_len(512 * GIB, 64 * GIB, 16 * GIB), Some(64 * GIB), "a large image serves as it is");
        assert_eq!(disk_len(60 * GIB, 2 * GIB, 16 * GIB), Some(8 * GIB));
        assert_eq!(disk_len(14 * GIB, 2 * GIB, 16 * GIB), Some(2 * GIB));
        assert_eq!(disk_len(8 * GIB, 2 * GIB, 16 * GIB), None);
        assert_eq!(disk_len(0, 2 * GIB, 16 * GIB), None);
    }
}

/// With volumes in files, which only Unix has a [`FileDisk`] for.
#[cfg(all(test, unix))]
pub mod file_tests {
    use super::tests::{ext2, read, BLOCKS, GIB};
    use super::*;
    use makepad_agent_vm::vmm::cow_block::FileDisk;
    use std::path::Path;
    use std::sync::atomic::AtomicU64;

    /// Volumes as files, in a store that has room for some of them over its floor.
    struct Files {
        dir: PathBuf,
        room: Arc<AtomicU64>,
        kind: &'static str,
    }

    impl Files {
        fn path(&self, slot: u64) -> PathBuf { self.dir.join(format!("{}-{slot}", self.kind)) }
        /// What either kind takes.
        fn used(&self) -> u64 {
            let taken = |kind| (0..self.slots()).filter_map(move |n| self.dir.join(format!("{kind}-{n}")).metadata().ok()).map(|m| m.len());
            taken("volume").chain(taken("swap")).sum()
        }
    }

    impl VolumeStore for Files {
        fn slots(&self) -> u64 { 8 }
        fn find(&self, slot: u64) -> Result<Option<Disk>, String> {
            match std::fs::File::options().read(true).write(true).open(self.path(slot)) {
                Ok(file) => Ok(Some(Box::new(FileDisk::new(file).unwrap()))),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(e.to_string()),
            }
        }
        fn alloc(&self, slot: u64, bytes: u64) -> Result<bool, String> {
            if self.used() + bytes > self.room.load(Ordering::Relaxed) * need() { return Ok(false); }
            std::fs::File::create_new(self.path(slot)).and_then(|f| f.set_len(bytes)).map(|()| true).map_err(|e| e.to_string())
        }
        fn free(&self, slot: u64) -> Result<bool, String> {
            if self.dir.join("cannot-free").exists() { return Err("the kernel cannot free an extent".into()); }
            Ok(std::fs::remove_file(self.path(slot)).is_ok())
        }
        fn space(&self) -> Option<(u64, u64)> {
            if self.dir.join("no-reading").exists() { return None; }
            Some(((4 * GIB + self.room.load(Ordering::Relaxed) * need()).saturating_sub(self.used()), 40 * GIB))
        }
    }

    fn need() -> u64 { Volume::store_len(4 * BLOCKS * BLOCK).unwrap() }

    /// The volumes of `dir`, in a store with room for `room` of them.
    pub fn volumes(dir: &Path, room: &Arc<AtomicU64>, data: u64) -> Arc<Volumes> { start(dir, room, data).unwrap() }

    fn start(dir: &Path, room: &Arc<AtomicU64>, data: u64) -> Result<Arc<Volumes>, String> {
        let image = VecBlockBackend::new(ext2(1, data));
        let base = Base::new(&mut image.clone(), move || Box::new(GrownExt2::new(image.clone(), 4 * BLOCKS * BLOCK).unwrap())).unwrap();
        let files = |kind| Box::new(Files { dir: dir.into(), room: room.clone(), kind });
        // Only the tests of swap have it: the others count the room for volumes.
        let swaps = dir.join("swaps").exists().then(|| (files("swap") as Box<dyn VolumeStore>, SWAP));
        Volumes::start(files("volume"), base, dir.join("lane"), swaps)
    }

    /// Half a volume or more, in whole blocks.
    const SWAP: u64 = 2 * BLOCKS * BLOCK;

    fn count(dir: &Path, kind: &str) -> usize {
        std::fs::read_dir(dir).unwrap().filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().starts_with(kind)).count()
    }

    pub fn files(dir: &Path) -> usize { count(dir, "volume-") }

    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!("devhub-volumes-{name}-{}", std::process::id()));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) { std::fs::remove_dir_all(&self.0).unwrap(); }
    }

    fn lease(volumes: &Arc<Volumes>, lane: &str, source: &str) -> (Arc<Target>, u64) {
        let target = volumes.target().unwrap();
        let shown = target.want(lane, source);
        target.open(&|| true).unwrap();
        (target, shown)
    }

    const AT: u64 = 20 * BLOCK;

    #[test]
    fn a_lane_finds_its_volume_again_and_shares_it_with_nobody() {
        let dir = Dir::new("lane");
        let room = Arc::new(AtomicU64::new(8));
        let volumes = volumes(&dir.0, &room, 3);
        let claim = volumes.target().unwrap();
        assert!(!claim.disk().write_at(AT, &[1; 512]), "a disk without a volume takes no write");
        assert_eq!(read(&mut claim.disk(), 5 * BLOCK, 512), [6; 512]);
        drop(claim);

        let (first, shown) = lease(&volumes, "a", "source");
        assert!(first.open(&|| true).is_err(), "opened once");
        let mut disk = first.disk();
        assert!(disk.write_at(AT, &[7; 4096]) && disk.flush());
        // A second lease at the same time gets a clean one, as does one without a lane or with a bad name.
        for lane in ["a", "", "../a", "a/b", ".."] {
            let (other, _) = lease(&volumes, lane, "source");
            assert_eq!(read(&mut other.disk(), AT, 4096), [0; 4096], "{lane:?}");
            assert!(other.disk().write_at(AT, &[8; 4096]) && (lane == "a" || !other.save()));
            other.close(true);
            assert_eq!(files(&dir.0), 1, "{lane:?}: gone with its lease");
        }
        assert!(first.save());
        first.close(true);
        assert!(!disk.write_at(AT, &[9; 512]), "the guest has given it back");

        // The same source again keeps its time, so Cargo takes the lane's build for fresh.
        let (again, same) = lease(&volumes, "a", "source");
        assert_eq!((read(&mut again.disk(), AT, 4096), same), (vec![7; 4096], shown));
        assert!(again.disk().write_at(AT + 4096, &[5; 512]));
        again.save();
        again.close(true);
        // Another one is newer than all that the lane has built, whatever the clock says.
        let (changed, later) = lease(&volumes, "a", "changed");
        assert!(later > shown);
        assert_eq!(read(&mut changed.disk(), AT + 4096, 512), [5; 512]);
        // Untouched, it needs no guest to give it back.
        changed.close(false);
        assert_eq!(files(&dir.0), 1);
        // One whose source got its time before the lane's last build must not see that build.
        let early = volumes.target().unwrap();
        early.wanted.get_or_init(|| Wanted { lane: "a".into(), source: 1, mtime_s: 1 });
        early.open(&|| true).unwrap();
        assert_eq!(read(&mut early.disk(), AT, 4096), [0; 4096]);
        drop(early);

        // A guest that never answered leaves nothing, and neither does a dropped lane.
        let (torn, _) = lease(&volumes, "a", "source");
        assert!(torn.disk().write_at(AT, &[1; 512]) && torn.save());
        drop(torn);
        assert_eq!(files(&dir.0), 0);
        for held in [false, true] {
            let (kept, _) = lease(&volumes, "b", "source");
            assert!(kept.disk().write_at(AT, &[1; 512]));
            if held { std::fs::remove_dir_all(dir.0.join("lane/b")).unwrap(); }
            kept.close(true);
            assert_eq!(files(&dir.0), usize::from(!held));
            if !held { std::fs::remove_dir_all(dir.0.join("lane/b")).unwrap(); }
            volumes.sweep();
            assert_eq!(files(&dir.0), 0);
        }
        assert!(volumes.lock().promised == 0 && volumes.lock().slots.is_empty());
    }

    #[test]
    fn swap_lasts_as_long_as_its_guest_and_shows_only_what_that_wrote() {
        let dir = Dir::new("swap");
        std::fs::write(dir.0.join("swaps"), "").unwrap();
        let room = Arc::new(AtomicU64::new(8));
        let before = volumes(&dir.0, &room, 3);
        assert_eq!(before.swap_room().0, SWAP);
        assert!(before.ram() > Volume::ram(4 * BLOCKS * BLOCK));
        // A template's disk: as large, empty and read-only.
        let mut idle = before.unbound_swap().unwrap();
        assert!(idle.len() == SWAP && !idle.write_at(0, &[1; 512]) && idle.flush());
        assert_eq!(read(&mut idle, 0, SWAP as usize), vec![0; SWAP as usize]);
        assert!(!idle.read_at(SWAP - 1, &mut [0; 2]));

        let (first, _) = lease(&before, "a", "source");
        let mut swap = first.swap().unwrap();
        assert_eq!((swap.len(), count(&dir.0, "swap-")), (SWAP, 1));
        assert_eq!(read(&mut swap, 0, 16), swap_offer(SWAP));
        // The store had something else there once.
        std::fs::write(dir.0.join("swap-0"), vec![0xAB; SWAP as usize]).unwrap();
        assert_eq!(read(&mut swap, BLOCK, (SWAP - BLOCK) as usize), vec![0; (SWAP - BLOCK) as usize]);
        assert!(swap.write_at(3 * BLOCK + 512, &[7; 4096]) && swap.write_at(SWAP - 512, &[8; 512]) && swap.flush());
        let all = read(&mut swap, BLOCK, (SWAP - BLOCK) as usize);
        let at = |offset: u64| (offset - BLOCK) as usize;
        assert!(all[at(3 * BLOCK + 512)..][..4096].iter().all(|&b| b == 7) && all[at(SWAP - 512)..].iter().all(|&b| b == 8));
        assert_eq!(all.iter().filter(|&&b| b != 0).count(), 4096 + 512);
        assert!(!swap.write_at(SWAP - 512, &[1; 1024]) && !swap.write_at(u64::MAX, &[1; 2]));
        // The volume stays with the lane, the swap goes, and a late write reaches neither.
        assert!(first.disk().write_at(AT, &[7; 512]) && first.save());
        first.close(true);
        assert_eq!((files(&dir.0), count(&dir.0, "swap-")), (1, 0));
        assert!(!swap.write_at(BLOCK, &[1; 512]));
        assert_eq!(read(&mut swap, 0, 512), [0; 512]);

        // The power goes: the lane's volume is found again, no swap is.
        let (torn, _) = lease(&before, "", "source");
        std::mem::forget(torn);
        assert_eq!(count(&dir.0, "swap-"), 1);
        let after = volumes(&dir.0, &room, 3);
        assert_eq!((files(&dir.0), count(&dir.0, "swap-")), (1, 0));
        let (again, _) = lease(&after, "a", "source");
        assert_eq!(read(&mut again.disk(), AT, 512), [7; 512]);
        drop(again);
        assert_eq!(count(&dir.0, "swap-"), 0, "gone with a guest that never answered");
        assert!(after.lock().swaps.is_empty() && after.lock().promised == 0);
    }

    #[test]
    fn swap_shrinks_with_the_store_and_idle_volumes_make_room_for_it() {
        let dir = Dir::new("tight-swap");
        std::fs::write(dir.0.join("swaps"), "").unwrap();
        // The most of it a store with room for two volumes has beside one.
        assert!(SWAP <= need() && need() < 2 * SWAP + SWAP / 2);
        let room = Arc::new(AtomicU64::new(2));
        let volumes = volumes(&dir.0, &room, 3);
        let (old, _) = lease(&volumes, "old", "source");
        assert!(old.disk().write_at(AT, &[7; 512]));
        old.close(true);
        // Its cache goes for the next lease's swap, one in use would not.
        let (held, _) = lease(&volumes, "new", "source");
        assert_eq!((files(&dir.0), count(&dir.0, "swap-")), (1, 1));
        assert!(volumes.lock().slots[0].lane == "new");
        // Another would find no volume, and so no swap either.
        assert_eq!((volumes.room(), volumes.swap_room().0), (false, 0));
        held.close(true);
        assert_eq!(volumes.swap_room().0, SWAP);

        // Half of it, and then none: the guest works without.
        let taken = |bytes: u64| {
            std::fs::File::create(dir.0.join("volume-7")).unwrap().set_len(bytes).unwrap();
            volumes.lock().space = None;
        };
        for (left, size) in [(SWAP, SWAP), (SWAP - 1, SWAP / 2), (SWAP / 2, SWAP / 2), (SWAP / 2 - 1, 0)] {
            taken(need() - left);
            assert_eq!(volumes.swap_room().0, size, "{left}");
            let (target, _) = lease(&volumes, "", "source");
            let mut swap = target.swap().unwrap();
            assert_eq!(swap.len(), SWAP, "as its template");
            assert_eq!(read(&mut swap, 0, 16), if size == 0 { [0; 16] } else { swap_offer(size) });
            assert_eq!(count(&dir.0, "swap-"), usize::from(size != 0));
            if size == SWAP / 2 {
                assert!(swap.write_at(size - 512, &[1; 512]) && !swap.write_at(size, &[1; 512]));
                assert_eq!(read(&mut swap, size - 512, 1024), [[1; 512], [0; 512]].concat());
            }
            assert!(target.disk().write_at(AT, &[1; 512]));
        }
        // A store that cannot free gets no swap, and what lies there stays.
        std::fs::write(dir.0.join("swap-3"), [1; 512]).unwrap();
        std::fs::write(dir.0.join("cannot-free"), "").unwrap();
        assert!(reap(&Files { dir: dir.0.clone(), room, kind: "swap" }).is_err());
        assert_eq!(count(&dir.0, "swap-"), 1);
    }

    #[test]
    fn the_swap_a_node_names_is_what_its_next_lease_gets() {
        let dir = Dir::new("next-swap");
        std::fs::write(dir.0.join("swaps"), "").unwrap();
        // Beside four volumes' room less three volumes there are two swaps and less than half of one.
        assert!((2 * SWAP..2 * SWAP + SWAP / 2).contains(&need()));
        let volumes = volumes(&dir.0, &Arc::new(AtomicU64::new(4)), 3);
        let offered = |target: &Target| u64::from_le_bytes(read(&mut target.swap().unwrap(), 8, 8).try_into().unwrap());
        assert_eq!(volumes.swap_room().0, SWAP);
        // Leases count from their grant on, before they open anything.
        let mut claims = Vec::new();
        for left in [SWAP, 0, 0] {
            claims.push(volumes.target().unwrap());
            assert_eq!((volumes.room(), volumes.swap_room().0), (true, left), "{} granted", claims.len());
        }
        claims.pop();
        for (n, claim) in claims.iter().enumerate() {
            claim.want("", "source");
            claim.open(&|| true).unwrap();
            assert_eq!((offered(claim), count(&dir.0, "swap-")), (SWAP, n + 1));
        }
        // They have theirs, and the next one works without. The node still has it to offer.
        assert_eq!((volumes.room(), volumes.swap_room().0), (true, 0));
        assert_eq!((volumes.swap_share(), volumes.swap_ready()), (SWAP, false));
        let (next, _) = lease(&volumes, "", "source");
        assert_eq!((offered(&next), count(&dir.0, "swap-")), (0, 2));
        drop((next, claims.pop()));
        assert_eq!((volumes.swap_room().0, volumes.swap_ready()), (SWAP, true));
        assert_eq!(offered(&lease(&volumes, "", "source").0), SWAP);

        // Between its volume and its swap a lease keeps its claim to that.
        let opening = volumes.target().unwrap();
        opening.want("", "source");
        let disk = opening.disk();
        let bound = disk.lock();
        let opener = { let opening = opening.clone(); std::thread::spawn(move || opening.open(&|| true)) };
        while volumes.lock().swapless == 0 { std::thread::yield_now(); }
        assert_eq!((volumes.lock().promised, count(&dir.0, "swap-")), (0, 1));
        assert_eq!((volumes.swap_room().0, volumes.swap_share()), (0, SWAP));
        drop(bound);
        opener.join().unwrap().unwrap();
        assert_eq!((offered(&opening), volumes.swap_room().0, volumes.lock().swapless), (SWAP, 0, 0));
        // An extent that cannot be freed is lost, and no lease waits for it.
        std::fs::write(dir.0.join("cannot-free"), "").unwrap();
        drop((opening, claims));
        assert_eq!(volumes.lock().swaps.iter().map(|s| s.1).sum::<u64>(), 0);
        assert!(volumes.swap_ready());
    }

    #[test]
    fn leases_that_race_for_the_last_swap_do_not_share_it() {
        let dir = Dir::new("swap-race");
        std::fs::write(dir.0.join("swaps"), "").unwrap();
        // Room for four volumes, or for three and two swaps.
        let volumes = volumes(&dir.0, &Arc::new(AtomicU64::new(4)), 3);
        let unnamed: Vec<_> = (0..3).map(|_| volumes.target().unwrap()).collect();
        drop(unnamed);
        volumes.promise_swap();
        let first = volumes.target().unwrap();
        let start = std::sync::Barrier::new(4);
        let claims: Vec<_> = std::thread::scope(|s| {
            let racers: Vec<_> = (0..4).map(|_| s.spawn(|| {
                assert!(volumes.swap_ready());
                start.wait();
                volumes.target()
            })).collect();
            racers.into_iter().map(|r| r.join().unwrap()).collect()
        });
        let (won, lost): (Vec<_>, Vec<_>) = claims.into_iter().partition(|c| c.is_ok());
        assert_eq!((won.len(), lost.len()), (1, 3));
        for claim in lost { assert_eq!(claim.err().unwrap(), "busy: guests hold the swap space"); }
        // Each that was granted has all of it, and the next one's turn comes when one ends.
        let second = won.into_iter().next().unwrap().unwrap();
        for claim in [&first, &second] {
            claim.want("", "source");
            claim.open(&|| true).unwrap();
            assert_eq!(read(&mut claim.swap().unwrap(), 0, 16), swap_offer(SWAP));
        }
        assert!(volumes.room() && volumes.target().is_err());
        drop(first);
        assert!(volumes.target().is_ok());
    }

    #[test]
    fn a_trial_swap_offers_a_little_ram_and_takes_nothing_from_the_store() {
        let dir = Dir::new("trial-swap");
        let room = Arc::new(AtomicU64::new(8));
        assert!(volumes(&dir.0, &room, 3).trial_swap().is_none());
        std::fs::write(dir.0.join("swaps"), "").unwrap();
        let volumes = volumes(&dir.0, &room, 3);
        let mut swap = volumes.trial_swap().unwrap();
        assert_eq!((swap.len(), read(&mut swap, 0, 16)), (SWAP, swap_offer(SWAP).to_vec()));
        assert!(swap.write_at(BLOCK, &[7; 512]));
        assert_eq!(read(&mut swap, BLOCK, 512), [7; 512]);
        assert_eq!((count(&dir.0, "swap-"), volumes.swap_room().0), (0, SWAP));
    }

    #[test]
    fn a_volume_whose_file_system_is_not_clean_is_not_kept() {
        let dir = Dir::new("state");
        let volumes = volumes(&dir.0, &Arc::new(AtomicU64::new(8)), 3);
        // Clean; clean with errors; errors alone; still mounted; clean with orphans.
        for (state, kept) in [(1u16, true), (3, false), (2, false), (0, false), (5, false)] {
            let (target, _) = lease(&volumes, "a", "source");
            assert!(target.disk().write_at(AT, &[7; 512]) && target.disk().write_at(1024 + 58, &state.to_le_bytes()));
            assert!(target.save());
            target.close(true);
            assert_eq!(files(&dir.0), usize::from(kept), "{state}");
            let (next, _) = lease(&volumes, "a", "source");
            assert_eq!(read(&mut next.disk(), AT, 512), [if kept { 7 } else { 0 }; 512], "{state}");
        }
    }

    /// Changes the one volume, and when it was used last, as another version would have left it.
    fn rewrite(volumes: &Volumes, at: u64, data: &[u8], used_ms: u64) {
        let slot = &mut volumes.lock().slots[0];
        let disk = volumes.store.find(slot.id).unwrap().unwrap();
        let mut volume = Volume::open((volumes.base.open)(), disk, volumes.base.id).unwrap();
        assert!(volume.write_at(at, data) && volume.close(used_ms, slot.note));
        slot.used_ms = used_ms;
    }

    #[test]
    fn a_stored_volume_is_checked_before_a_lease_gets_it() {
        let dir = Dir::new("reopen");
        let room = Arc::new(AtomicU64::new(8));
        // As it was; errors found; still mounted; no ext file system; full.
        for (at, data, kept) in [(58, &[1, 0][..], true), (58, &[3, 0], false), (58, &[0, 0], false), (56, &[0, 0], false), (12, &[0; 4], false)] {
            let before = volumes(&dir.0, &room, 3);
            let (target, _) = lease(&before, "a", "source");
            assert!(target.disk().write_at(AT, &[7; 512]));
            target.close(true);
            rewrite(&before, 1024 + at, data, 1);
            drop((target, before));
            let after = volumes(&dir.0, &room, 3);
            assert_eq!(files(&dir.0), 1);
            let (next, _) = lease(&after, "a", "source");
            assert_eq!(read(&mut next.disk(), AT, 512), [if kept { 7 } else { 0 }; 512], "{at} {data:?}");
            assert_eq!(files(&dir.0), 1, "the refused one is gone");
        }
    }

    #[test]
    fn a_lane_that_cannot_be_looked_up_keeps_its_volume_and_gets_another() {
        let dir = Dir::new("marker");
        std::fs::write(dir.0.join("swaps"), "").unwrap();
        let room = Arc::new(AtomicU64::new(8));
        let before = volumes(&dir.0, &room, 3);
        let (first, _) = lease(&before, "a", "source");
        assert!(first.disk().write_at(AT, &[7; 512]));
        first.close(true);
        drop((first, before));
        // A file where the lane's folder was: looking inside fails, which is not the same as absent.
        let (folder, aside) = (dir.0.join("lane/a"), dir.0.join("aside"));
        std::fs::rename(&folder, &aside).unwrap();
        std::fs::write(&folder, "").unwrap();
        let after = volumes(&dir.0, &room, 3);
        after.sweep();
        // When no spare slot exists, the uncertain volume must not be evicted for its own replacement.
        room.store(1, Ordering::Relaxed);
        after.lock().space = None;
        let tight = after.target().unwrap();
        tight.want("a", "source");
        assert!(tight.open(&|| true).unwrap_err().contains("no disk space"));
        drop(tight);
        assert_eq!(files(&dir.0), 1);
        // Nor for the swap of that, where there is room for two volumes: the lease has none then.
        room.store(2, Ordering::Relaxed);
        after.lock().space = None;
        let (beside, _) = lease(&after, "a", "source");
        assert_eq!((files(&dir.0), count(&dir.0, "swap-")), (2, 0));
        assert_eq!(read(&mut beside.swap().unwrap(), 0, 16), [0; 16]);
        drop(beside);
        assert_eq!(files(&dir.0), 1);
        room.store(8, Ordering::Relaxed);
        after.lock().space = None;
        let (other, _) = lease(&after, "a", "source");
        assert_eq!(read(&mut other.disk(), AT, 512), [0; 512]);
        assert!(!other.save(), "for this lease alone");
        other.close(true);
        assert_eq!(files(&dir.0), 1);
        std::fs::remove_file(&folder).unwrap();
        std::fs::rename(&aside, &folder).unwrap();
        let (again, _) = lease(&after, "a", "source");
        assert_eq!(read(&mut again.disk(), AT, 512), [7; 512]);
    }

    #[test]
    fn a_waiting_lease_gets_the_volume_its_lanes_last_one_is_saving() {
        let dir = Dir::new("saving");
        let volumes = volumes(&dir.0, &Arc::new(AtomicU64::new(8)), 3);
        let (first, _) = lease(&volumes, "a", "source");
        assert!(first.disk().write_at(AT, &[7; 512]) && first.save());
        let next = volumes.target().unwrap();
        next.want("a", "source");
        assert!(next.open(&|| false).is_err(), "a lease that ended does not wait");
        let next = volumes.target().unwrap();
        next.want("a", "source");
        let waiting = { let next = next.clone(); std::thread::spawn(move || next.open(&|| true)) };
        std::thread::sleep(Duration::from_millis(20));
        first.close(true);
        waiting.join().unwrap().unwrap();
        assert_eq!(read(&mut next.disk(), AT, 512), [7; 512]);
    }

    #[test]
    fn a_start_keeps_whole_volumes_and_frees_all_others() {
        let dir = Dir::new("recover");
        let room = Arc::new(AtomicU64::new(8));
        let before = volumes(&dir.0, &room, 3);
        for lane in ["whole", "torn"] {
            let (target, _) = lease(&before, lane, "source");
            assert!(target.disk().write_at(AT, &[7; 512]));
            target.close(true);
        }
        let (torn, _) = lease(&before, "torn", "source");
        let (alone, _) = lease(&before, "", "source");
        assert!(torn.disk().write_at(AT, &[8; 512]) && torn.disk().flush() && alone.disk().flush());
        // The power goes: nobody closes anything.
        std::mem::forget((torn, alone));
        std::fs::write(dir.0.join("volume-7"), [0; 9000]).unwrap();
        assert_eq!(files(&dir.0), 4);
        let after = volumes(&dir.0, &room, 3);
        assert_eq!(files(&dir.0), 1);
        after.sweep();
        for (lane, first) in [("whole", 7), ("torn", 0)] {
            let (target, _) = lease(&after, lane, "source");
            assert_eq!(read(&mut target.disk(), AT, 512), [first; 512], "{lane}");
        }
        // Another image: what lies in the store belongs to none of its files.
        assert_eq!(files(&dir.0), 1, "an untouched reused volume stays, an empty new one goes");
        drop(volumes(&dir.0, &room, 4));
        assert_eq!(files(&dir.0), 0);
    }

    #[test]
    fn a_dropped_lane_stays_dropped_and_a_store_that_cannot_free_is_left_alone() {
        let dir = Dir::new("dropped");
        let room = Arc::new(AtomicU64::new(8));
        let before = volumes(&dir.0, &room, 3);
        for n in 0..8 {
            let (target, _) = lease(&before, &format!("l{n}"), "source");
            assert!(target.disk().write_at(AT, &[7; 512]));
            target.close(true);
        }
        drop(before);
        std::fs::remove_dir_all(dir.0.join("lane/l3")).unwrap();
        // Every slot is taken, and this kernel cannot free: nothing is erased.
        let contents = || (0..8).map(|n| std::fs::read(dir.0.join(format!("volume-{n}"))).unwrap()).collect::<Vec<_>>();
        let all = contents();
        std::fs::write(dir.0.join("cannot-free"), "").unwrap();
        assert!(start(&dir.0, &room, 3).is_err() && start(&dir.0, &room, 4).is_err());
        assert!(contents() == all);
        std::fs::remove_file(dir.0.join("cannot-free")).unwrap();
        // The lane went before the restart, so its cache goes too.
        let after = volumes(&dir.0, &room, 3);
        assert_eq!(files(&dir.0), 7);
        let (reused, _) = lease(&after, "l3", "source");
        assert_eq!(read(&mut reused.disk(), AT, 512), [0; 512]);
    }

    #[test]
    fn a_changed_source_is_newer_than_all_its_lane_built_whatever_the_clock_says() {
        let dir = Dir::new("clock");
        let volumes = volumes(&dir.0, &Arc::new(AtomicU64::new(8)), 3);
        let (first, _) = lease(&volumes, "a", "one");
        assert!(first.disk().write_at(AT, &[7; 512]));
        first.close(true);
        // The clock was ahead at the last lease, and that one's source further still.
        let ahead = makepad_devhub::proto::wall_ms() + 3_600_000;
        {
            let slot = &mut volumes.lock().slots[0];
            (slot.used_ms, slot.note[1]) = (ahead, ahead / 1000 + 5);
        }
        let (now, two) = (makepad_devhub::proto::wall_ms() / 1000, word_hash(WORD_HASH, b"two"));
        assert_eq!(volumes.stamp("a", two, now), ahead / 1000 + 6);
        let early = volumes.target().unwrap();
        early.wanted.get_or_init(|| Wanted { lane: "a".into(), source: two, mtime_s: ahead / 1000 + 5 });
        early.open(&|| true).unwrap();
        assert_eq!(read(&mut early.disk(), AT, 512), [0; 512], "as old as the last source");
        drop(early);
        let (next, shown) = lease(&volumes, "a", "two");
        assert_eq!((read(&mut next.disk(), AT, 512), shown), (vec![7; 512], ahead / 1000 + 6));
        assert!(next.disk().write_at(AT, &[8; 512]));
        next.close(true);
        assert_eq!(volumes.lock().slots[0].used_ms, ahead);
    }

    #[test]
    fn a_changed_source_is_newer_than_what_the_guest_wrote_though_the_hosts_clock_went_back() {
        let dir = Dir::new("rollback");
        let volumes = volumes(&dir.0, &Arc::new(AtomicU64::new(8)), 3);
        let two = word_hash(WORD_HASH, b"two");
        // The guest wrote an hour after the time the host has when the lease ends.
        for at in [44, 48] {
            let (first, shown) = lease(&volumes, "a", "one");
            let written = shown + 3600;
            assert!(first.disk().write_at(AT, &[7; 512]) && first.disk().write_at(1024 + at, &(written as u32).to_le_bytes()));
            first.close(true);
            assert_eq!(volumes.lock().slots[0].used_ms, written * 1000);
            assert_eq!(volumes.stamp("a", two, shown - 10), written + 1);
            assert_eq!(volumes.stamp("a", word_hash(WORD_HASH, b"one"), shown - 10), shown, "the same source stays fresh");

            // A volume that was closed without a look at the guest's time, then remounted with an earlier clock.
            rewrite(&volumes, AT, &[7; 512], shown * 1000);
            let (same, _) = lease(&volumes, "a", "one");
            assert_eq!(read(&mut same.disk(), AT, 512), [7; 512]);
            assert!(same.disk().write_at(1024 + at, &(shown as u32).to_le_bytes()));
            same.close(true);
            assert_eq!(volumes.lock().slots[0].used_ms, written * 1000);
            assert_eq!(volumes.stamp("a", two, shown - 10), written + 1);
            assert_eq!(volumes.stamp("a", word_hash(WORD_HASH, b"one"), shown - 10), shown, "the same source stays fresh");
            rewrite(&volumes, 1024 + at, &(written as u32).to_le_bytes(), shown * 1000);
            let (changed, early) = lease(&volumes, "a", "two");
            assert!(early <= written);
            assert_eq!(read(&mut changed.disk(), AT, 512), [0; 512]);
            changed.close(false);
            assert_eq!(files(&dir.0), 0);
        }
    }

    #[test]
    fn the_oldest_idle_volumes_make_room_and_the_floor_stays_free() {
        let dir = Dir::new("room");
        let room = Arc::new(AtomicU64::new(3));
        let volumes = volumes(&dir.0, &room, 3);
        for lane in ["old", "mid", "new"] {
            let (target, _) = lease(&volumes, lane, "source");
            assert!(target.disk().write_at(AT, &[7; 512]));
            target.close(true);
            std::thread::sleep(Duration::from_millis(3));
        }
        let lanes = || { let mut l: Vec<_> = volumes.lock().slots.iter().map(|s| s.lane.clone()).collect(); l.sort(); l };
        let (a, _) = lease(&volumes, "a", "source");
        assert_eq!(lanes(), ["a", "mid", "new"]);
        // Granted guests count before they open anything.
        let claims = [volumes.target().unwrap(), volumes.target().unwrap()];
        assert!(!volumes.room());
        assert!(volumes.target().err().unwrap().starts_with("busy: no disk space"));
        drop(claims);
        assert!(volumes.room());
        // Nobody waits for the volume that is being made, and an unknown amount of space frees nothing.
        let busy = volumes.lock();
        assert!(volumes.room());
        drop(busy);
        std::fs::write(dir.0.join("no-reading"), "").unwrap();
        volumes.lock().space = None;
        volumes.sweep();
        assert!(!volumes.room());
        assert_eq!(lanes(), ["a", "mid", "new"]);
        std::fs::remove_file(dir.0.join("no-reading")).unwrap();
        // Something else fills the store: idle volumes go, the one in use stays.
        room.store(2, Ordering::Relaxed);
        volumes.lock().space = None;
        volumes.sweep();
        assert_eq!(lanes(), ["a", "new"]);
        let late = volumes.target().unwrap();
        late.want("late", "source");
        room.store(0, Ordering::Relaxed);
        assert!(late.open(&|| true).unwrap_err().contains("no disk space"));
        assert_eq!(lanes(), ["a"]);
        assert!(!volumes.room() && a.disk().write_at(AT, &[1; 512]), "a running guest never runs out of what it has");
        // A full file system is not worth keeping.
        let mut sb = read(&mut a.disk(), 1024, 1024);
        sb[12..16].fill(0);
        assert!(a.disk().write_at(1024, &sb));
        a.close(true);
        assert_eq!(files(&dir.0), 0);
    }
}
