//! `malloc` and `mmap` on the kernel's demand-paged mappings.
//!
//! The kernel's own heap is sized for the kernel; a compiler's allocations go here instead.
//!
//! Small blocks come in size classes (sixteen bytes apart up to 128, then four per doubling
//! up to 128 KiB), cut from 32 MiB chunks of anonymous memory that get frames as they are
//! touched; a freed block goes on its class's list. A larger block is a mapping of its own.
//! Requests up to 4 MiB have classes too (256 KiB doubling to 4 MiB, plus a page for the
//! header). Reuse keeps the mapping and any resident frames. The lists hold up to
//! `large_cache_cap` bytes; past that, and above 4 MiB, a freed block is unmapped, and
//! `malloc_trim` unmaps what the lists hold. Eight bytes before each block say which of the
//! two it is: `class` in the low byte, or `LARGE` with the mapping's length above it, or
//! `SHIFTED` with the distance back to the block an over-aligned pointer was cut from.
//!
//! Each thread keeps a magazine of free blocks for each of the `TLS_CACHE_CLASSES` smallest
//! classes (blocks up to 10 KiB, every request up to 4 KiB) in its own record
//! (`pthread::current_alloc_cache`): taking a block from it or giving one back takes no lock
//! and no atomic. An empty magazine takes `TLS_MAG_BATCH` blocks from the class's list under
//! one lock; a full one (`TLS_MAG_MAX`) gives `TLS_MAG_BATCH` back the same way, so a thread
//! that frees what others allocated keeps fewer than `TLS_MAG_MAX` blocks of a class. A
//! thread's end gives its magazines back (`flush_thread_cache`).
//!
//! A magazine is touched only with signals held (`pthread::hold_signals`), and every touch
//! leaves it whole before they are released: a handler that runs at the release and calls
//! `malloc` itself finds it consistent. No magazine touch holds signals across a lock or a
//! kernel call.
//!
//! Only the C entry points are resident: the engine below them builds for the host tests too.

use crate::{fs_store, pal, pthread, set_errno, Lock, EEXIST, EINVAL, EOPNOTSUPP};
use crate::sync::FutexRwLock;
#[cfg(not(test))]
use crate::{fail, EACCES, EIO, ENOMEM, ENOSYS};
#[cfg(test)]
use fs_store::test_env::{fail, EACCES, EIO, ENOMEM};
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::sync::Arc;
use alloc::vec::Vec;
#[cfg(not(test))]
use core::ffi::c_char;
use core::ffi::{c_int, c_void};
use core::ops::Range;
use core::ptr::{addr_of_mut, null_mut};
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use makepad_os_core::abi::{PAL_MAP_DECOMMIT, PAL_MAP_FIXED, PAL_MAP_FIXED_NOREPLACE};
use makepad_os_core::abi::{PAL_PROT_EXEC, PAL_PROT_READ, PAL_PROT_WRITE};

const PAGE: usize = 4096;
const HEADER: usize = 8;
/// Blocks are 16 bytes apart and start 8 bytes after a multiple of 16, so what follows the
/// header is 16-aligned.
const GRAIN: usize = 16;
const LINEAR_MAX: usize = 128;
const LINEAR_CLASSES: usize = LINEAR_MAX / GRAIN - 1; // 32, 48, .. 128
const SMALL_MAX: usize = 128 << 10;
const CLASSES: usize = LINEAR_CLASSES + (17 - 7) * 4;
const CHUNK: usize = 32 << 20;
/// How much a class takes from the chunk at a time.
const REFILL: usize = 64 << 10;

const TAG_LARGE: u64 = 0xFF;
const TAG_SHIFTED: u64 = 0xFE;

/// The classes a thread keeps a magazine of: 0..32, blocks of 32 B to 10 KiB (a 4 KiB request
/// is class 27, 5 KiB blocks).
pub const TLS_CACHE_CLASSES: usize = 32;
/// A magazine that reaches this many blocks gives `TLS_MAG_BATCH` of them back.
pub const TLS_MAG_MAX: u16 = 32;
/// How many blocks an empty magazine takes and a full one gives back. Half of `TLS_MAG_MAX`:
/// after either, a run of up to this many allocations or frees takes no lock.
pub const TLS_MAG_BATCH: u16 = 16;

const _: () = assert!(TLS_CACHE_CLASSES <= CLASSES);
const _: () = assert!(TLS_MAG_BATCH > 0 && TLS_MAG_BATCH < TLS_MAG_MAX);

/// One class's magazine: its free blocks linked through their first word, as on `FREE`.
#[derive(Clone, Copy)]
#[repr(C)]
pub struct TlsClassBin {
    pub head: *mut u8,
    pub count: u16,
}

impl TlsClassBin {
    pub const fn new() -> Self {
        Self { head: null_mut(), count: 0 }
    }
}

/// A thread's magazines. Only the thread itself touches them, through a raw pointer and with
/// signals held. Off (`enabled` false) until the thread's record is in place, and again once
/// its end gave them back.
#[repr(C)]
pub struct TlsAllocCache {
    pub bins: [TlsClassBin; TLS_CACHE_CLASSES],
    pub enabled: bool,
}

impl TlsAllocCache {
    pub const fn new() -> Self {
        Self { bins: [TlsClassBin::new(); TLS_CACHE_CLASSES], enabled: false }
    }
}

/// The class of a block of `need` bytes (header included, a multiple of `GRAIN`) and the
/// size its blocks really have.
fn class_of(need: usize) -> (usize, usize) {
    if need <= LINEAR_MAX {
        let need = need.max(2 * GRAIN);
        return (need / GRAIN - 2, need);
    }
    // 2^p < need <= 2^(p+1), in quarter steps of 2^p.
    let p = (usize::BITS - 1 - (need - 1).leading_zeros()) as usize;
    let step = 1usize << (p - 2);
    let quarter = (need - (1 << p)).div_ceil(step);
    (LINEAR_CLASSES + (p - 7) * 4 + quarter - 1, (1 << p) + quarter * step)
}

fn class_size(class: usize) -> usize {
    if class < LINEAR_CLASSES {
        return (class + 2) * GRAIN;
    }
    let (p, quarter) = ((class - LINEAR_CLASSES) / 4 + 7, (class - LINEAR_CLASSES) % 4 + 1);
    (1 << p) + quarter * (1 << (p - 2))
}

/// A class's free blocks, linked through their first word.
struct FreeList(*mut u8);

unsafe impl Send for FreeList {}

/// The chunk small blocks are being cut from.
struct Chunk {
    at: usize,
    end: usize,
}

static FREE: [Lock<FreeList>; CLASSES] = [const { Lock::new(FreeList(core::ptr::null_mut())) }; CLASSES];
static CHUNKS: Lock<Chunk> = Lock::new(Chunk { at: 0, end: 0 });
/// Bytes of chunks mapped, and bytes of the large blocks in use now (`mallinfo2`).
static CHUNK_BYTES: AtomicUsize = AtomicUsize::new(0);
static LARGE_BYTES: AtomicUsize = AtomicUsize::new(0);

/// Payload sizes. The header must not bump power-of-two buffers to the next class.
const LARGE_CLASS_MIN: usize = 256 << 10;
const LARGE_CLASS_MAX: usize = 4 << 20;
const LARGE_CLASSES: usize = (LARGE_CLASS_MAX / LARGE_CLASS_MIN).trailing_zeros() as usize + 1;

/// The freed blocks of each large class, still mapped, linked through their first word.
static LARGE_FREE: [Lock<FreeList>; LARGE_CLASSES] = [const { Lock::new(FreeList(core::ptr::null_mut())) }; LARGE_CLASSES];
/// Bytes of the mappings on `LARGE_FREE`, counted before a block goes on and until after it
/// came off: never less than what the lists hold.
static LARGE_CACHED: AtomicUsize = AtomicUsize::new(0);

/// How many bytes of freed large blocks stay mapped on a machine with `total_ram` bytes. A
/// block that would go past it is unmapped instead.
fn large_cache_cap(total_ram: u64) -> usize {
    if total_ram >= 4 << 30 { 64 << 20 } else { 8 << 20 }
}

/// Round the payload before adding the header page, so even one byte over the last
/// class has a distinct mapping length. The header has 56 bits for that length.
fn large_len(size: usize) -> Option<usize> {
    let room = if size <= LARGE_CLASS_MAX {
        size.next_power_of_two().max(LARGE_CLASS_MIN)
    } else {
        page_len(size)?
    };
    room.checked_add(page_size()).filter(|&len| len <= (u64::MAX >> 8) as usize)
}

/// Recover the bucket from the length already stored in the allocation header.
fn large_class(len: usize) -> Option<usize> {
    let room = len.checked_sub(page_size())?;
    (room.is_power_of_two() && (LARGE_CLASS_MIN..=LARGE_CLASS_MAX).contains(&room)).then(|| (room / LARGE_CLASS_MIN).trailing_zeros() as usize)
}

/// How often a class's list was locked, how many blocks of each class were cut from chunks,
/// and how many refills found their magazine refilled meanwhile: what the host tests count.
#[cfg(test)]
static GLOBAL_FREE_LOCKS: AtomicUsize = AtomicUsize::new(0);
#[cfg(test)]
static CARVED_PER_CLASS: [AtomicUsize; CLASSES] = [const { AtomicUsize::new(0) }; CLASSES];
#[cfg(test)]
static STASH_RETURNED: AtomicUsize = AtomicUsize::new(0);

#[inline]
fn lock_free(class: usize) -> crate::sync::SignalMutexGuard<'static, FreeList> {
    #[cfg(test)]
    GLOBAL_FREE_LOCKS.fetch_add(1, Ordering::Relaxed);
    FREE[class].lock()
}

fn map_anon(len: usize) -> usize {
    let map = || (pal().vm_map_anon)(0, len, PAL_PROT_READ | PAL_PROT_WRITE, 0) as usize;
    let base = map();
    if base == 0 && trim_large_cache() != 0 { map() } else { base }
}

/// Cuts up to `want` blocks of `size` bytes, at least one, off the chunk: the first block's
/// start and how many, or `(0, 0)`. A new chunk is mapped with no lock held; when another
/// thread put one in meanwhile, that one is cut instead and the new mapping goes back.
fn carve(size: usize, want: usize) -> (usize, usize) {
    {
        let mut chunk = CHUNKS.lock();
        let room = (chunk.end - chunk.at) / size;
        if room > 0 {
            return cut(&mut chunk, size, want.max(1).min(room));
        }
    }
    // What is left of the old chunk is smaller than one block of this class: it stays unused,
    // without frames.
    let base = map_anon(CHUNK);
    if base == 0 {
        return (0, 0);
    }
    let (taken, redundant) = {
        let mut chunk = CHUNKS.lock();
        let redundant = (chunk.end - chunk.at) / size > 0;
        if !redundant {
            CHUNK_BYTES.fetch_add(CHUNK, Ordering::Relaxed);
            // The first block starts one grain in: its header sits in the 8 bytes before it.
            chunk.at = base + GRAIN;
            chunk.end = base + CHUNK;
        }
        let room = (chunk.end - chunk.at) / size;
        (cut(&mut chunk, size, want.max(1).min(room)), redundant)
    };
    if redundant {
        (pal().vm_unmap)(base as u64, CHUNK);
    }
    taken
}

/// Takes `count` blocks of `size` bytes off the front of `chunk`, which has room for them.
fn cut(chunk: &mut Chunk, size: usize, count: usize) -> (usize, usize) {
    let first = chunk.at;
    chunk.at += size * count;
    (first, count)
}

/// Cuts a run of `class` blocks of `size` bytes off the chunk and writes their headers: the
/// first block's start and how many, `(0, 0)` when memory ran out.
unsafe fn carve_class(class: usize, size: usize) -> (usize, usize) {
    let (first, count) = carve(size, (REFILL / size).max(1));
    #[cfg(test)]
    CARVED_PER_CLASS[class].fetch_add(count, Ordering::Relaxed);
    for i in 0..count {
        ((first + i * size - HEADER) as *mut u64).write(class as u64);
    }
    (first, count)
}

/// Links blocks `from..to` (`from < to`) of the run cut at `first` into a list that ends in
/// null: its head and its tail.
unsafe fn link_run(first: usize, size: usize, from: usize, to: usize) -> (*mut u8, *mut u8) {
    for i in from..to - 1 {
        ((first + i * size) as *mut usize).write(first + (i + 1) * size);
    }
    let tail = (first + (to - 1) * size) as *mut u8;
    (tail as *mut *mut u8).write(null_mut());
    ((first + from * size) as *mut u8, tail)
}

/// Puts the list `head..=tail` on the front of the class's list: one lock, whatever its length.
unsafe fn push_global_chain(class: usize, head: *mut u8, tail: *mut u8) {
    let mut list = lock_free(class);
    (tail as *mut *mut u8).write(list.0);
    list.0 = head;
}

/// Takes up to `max` (at least one) blocks off the front of the class's list under one lock:
/// a list of them that ends in null, its tail and its length, 0 when the class's list was empty.
unsafe fn pop_global_batch(class: usize, max: usize) -> (*mut u8, *mut u8, usize) {
    let mut list = lock_free(class);
    let head = list.0;
    if head.is_null() {
        return (null_mut(), null_mut(), 0);
    }
    let (mut tail, mut count) = (head, 1);
    while count < max {
        let next = (tail as *mut *mut u8).read();
        if next.is_null() {
            break;
        }
        tail = next;
        count += 1;
    }
    list.0 = (tail as *mut *mut u8).read();
    drop(list);
    (tail as *mut *mut u8).write(null_mut());
    (head, tail, count)
}

/// Puts the list `head..=tail` of `count` blocks in the calling thread's magazine for `class`;
/// back on the class's list instead when the magazine is off or would fill up (a signal
/// handler may have refilled it since it was found empty).
unsafe fn stash_or_return_chain(class: usize, head: *mut u8, tail: *mut u8, count: u16) {
    let mut stashed = false;
    pthread::hold_signals();
    if let Some(cache) = pthread::current_alloc_cache() {
        if (*cache).enabled {
            let bin = addr_of_mut!((*cache).bins[class]);
            if (*bin).count.saturating_add(count) < TLS_MAG_MAX {
                (tail as *mut *mut u8).write((*bin).head);
                (*bin).head = head;
                (*bin).count += count;
                stashed = true;
            } else {
                #[cfg(test)]
                STASH_RETURNED.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
    pthread::release_signals();
    if !stashed {
        push_global_chain(class, head, tail);
    }
}

/// A block of `class` from the calling thread's magazine, with no lock; refilled when empty.
/// A thread without magazines, and a class past them, take one from the class's list.
#[inline]
unsafe fn alloc_small(class: usize, size: usize) -> *mut u8 {
    if class < TLS_CACHE_CLASSES {
        let (mut hit, mut refill) = (null_mut(), false);
        pthread::hold_signals();
        if let Some(cache) = pthread::current_alloc_cache() {
            if (*cache).enabled {
                let bin = addr_of_mut!((*cache).bins[class]);
                hit = (*bin).head;
                if hit.is_null() {
                    refill = true;
                } else {
                    (*bin).head = (hit as *mut *mut u8).read();
                    (*bin).count -= 1;
                }
            }
        }
        pthread::release_signals();
        if !hit.is_null() {
            return hit;
        }
        if refill {
            return alloc_small_tls_refill(class, size);
        }
    }
    alloc_small_global(class, size)
}

/// An empty magazine: `TLS_MAG_BATCH` blocks from the class's list under one lock, or else a
/// run cut from the chunk. The first is the caller's, the magazine takes the others (up to
/// `TLS_MAG_BATCH - 1` of a run) and the class's list what is left of a run.
#[cold]
#[inline(never)]
unsafe fn alloc_small_tls_refill(class: usize, size: usize) -> *mut u8 {
    let (head, tail, popped) = pop_global_batch(class, TLS_MAG_BATCH as usize);
    if popped > 0 {
        if popped > 1 {
            stash_or_return_chain(class, (head as *mut *mut u8).read(), tail, (popped - 1) as u16);
        }
        return head;
    }
    let (first, count) = carve_class(class, size);
    if count == 0 {
        return null_mut();
    }
    // A run of one block (the chunk's last room), or of fewer than a batch (the classes of
    // 5 KiB and up), leaves the magazine less or nothing.
    let keep = (count - 1).min(TLS_MAG_BATCH as usize - 1);
    if keep > 0 {
        let (head, tail) = link_run(first, size, 1, 1 + keep);
        stash_or_return_chain(class, head, tail, keep as u16);
    }
    if 1 + keep < count {
        let (head, tail) = link_run(first, size, 1 + keep, count);
        push_global_chain(class, head, tail);
    }
    first as *mut u8
}

/// One block from the class's list, or a run cut from the chunk whose others go on the list.
unsafe fn alloc_small_global(class: usize, size: usize) -> *mut u8 {
    {
        let mut list = lock_free(class);
        let block = list.0;
        if !block.is_null() {
            list.0 = (block as *mut *mut u8).read();
            return block;
        }
    }
    let (first, count) = carve_class(class, size);
    if count == 0 {
        return null_mut();
    }
    // The first block is the caller's; the others go on the list.
    if count > 1 {
        let (head, tail) = link_run(first, size, 1, count);
        push_global_chain(class, head, tail);
    }
    first as *mut u8
}

/// Gives a block of `class` back: into the calling thread's magazine with no lock, a batch of
/// which goes to the class's list when it fills up; straight to the list otherwise.
#[inline]
unsafe fn free_small(class: usize, block: *mut u8) {
    if class < TLS_CACHE_CLASSES {
        let (mut cached, mut spill) = (false, None);
        pthread::hold_signals();
        if let Some(cache) = pthread::current_alloc_cache() {
            if (*cache).enabled {
                let bin = addr_of_mut!((*cache).bins[class]);
                (block as *mut *mut u8).write((*bin).head);
                (*bin).head = block;
                (*bin).count += 1;
                if (*bin).count >= TLS_MAG_MAX {
                    spill = Some(splice_batch(bin));
                }
                cached = true;
            }
        }
        pthread::release_signals();
        if let Some((head, tail)) = spill {
            push_global_chain(class, head, tail);
        }
        if cached {
            return;
        }
    }
    push_global_chain(class, block, block);
}

/// Takes the newest `TLS_MAG_BATCH` blocks off a full magazine: a list of them that ends in
/// null, its head and its tail.
#[cold]
#[inline(never)]
unsafe fn splice_batch(bin: *mut TlsClassBin) -> (*mut u8, *mut u8) {
    let head = (*bin).head;
    let mut tail = head;
    for _ in 1..TLS_MAG_BATCH {
        tail = (tail as *mut *mut u8).read();
    }
    (*bin).head = (tail as *mut *mut u8).read();
    (tail as *mut *mut u8).write(null_mut());
    (*bin).count -= TLS_MAG_BATCH;
    (head, tail)
}

/// Turns the magazines of `cache` off and gives every block in them back to its class's list,
/// one lock per class that had any: how many blocks went back. What the thread frees from
/// here on goes straight to the lists, and a second call gives back nothing.
///
/// # Safety
/// `cache` is null or the calling thread's own magazines.
pub(crate) unsafe fn flush_thread_cache(cache: *mut TlsAllocCache) -> usize {
    if cache.is_null() {
        return 0;
    }
    let mut lists = [(null_mut::<u8>(), 0u16); TLS_CACHE_CLASSES];
    pthread::hold_signals();
    // Off first: a handler that runs at the release below takes and gives back on the lists.
    (*cache).enabled = false;
    for (class, list) in lists.iter_mut().enumerate() {
        let bin = addr_of_mut!((*cache).bins[class]);
        *list = ((*bin).head, (*bin).count);
        (*bin).head = null_mut();
        (*bin).count = 0;
    }
    pthread::release_signals();
    let mut flushed = 0;
    for (class, &(head, count)) in lists.iter().enumerate() {
        if head.is_null() {
            continue;
        }
        let (mut tail, mut seen) = (head, 1);
        loop {
            let next = (tail as *mut *mut u8).read();
            if next.is_null() {
                break;
            }
            tail = next;
            seen += 1;
        }
        debug_assert_eq!(seen, count as usize, "magazine {class}: its count and its list disagree");
        push_global_chain(class, head, tail);
        flushed += seen;
    }
    flushed
}

/// Reuse a mapping of the same class, or reserve fresh zero-filled pages.
unsafe fn alloc_large(size: usize, zeroed: bool) -> *mut u8 {
    let Some(len) = large_len(size) else { return null_mut() };
    if let Some(class) = large_class(len) {
        let block = take_recycled(class, len);
        if !block.is_null() {
            LARGE_BYTES.fetch_add(len, Ordering::Relaxed);
            // What its last owner left is still in it; a new mapping is zero already.
            if zeroed {
                core::ptr::write_bytes(block, 0, size);
            }
            return block;
        }
    }
    let base = map_anon(len);
    if base == 0 {
        return core::ptr::null_mut();
    }
    LARGE_BYTES.fetch_add(len, Ordering::Relaxed);
    ((base + HEADER) as *mut u64).write((len as u64) << 8 | TAG_LARGE);
    (base + 2 * HEADER) as *mut u8
}

/// Pop a mapping without changing its header. A null result means a cache miss.
unsafe fn take_recycled(class: usize, len: usize) -> *mut u8 {
    let block = {
        let mut list = LARGE_FREE[class].lock();
        let block = list.0;
        if !block.is_null() {
            // SAFETY: the list owns each mapped block until it is detached under this lock.
            list.0 = block.cast::<*mut u8>().read();
        }
        block
    };
    if !block.is_null() {
        LARGE_CACHED.fetch_sub(len, Ordering::Relaxed);
    }
    block
}

/// The caller owns the block and has charged its mapping to LARGE_CACHED.
unsafe fn push_recycled(class: usize, block: *mut u8) {
    let mut list = LARGE_FREE[class].lock();
    // SAFETY: the payload is unused and aligned for the list link.
    block.cast::<*mut u8>().write(list.0);
    list.0 = block;
}

/// Keep the mapping only if its class fits in the remaining cache budget.
unsafe fn free_large(block: *mut u8, len: usize) {
    LARGE_BYTES.fetch_sub(len, Ordering::Relaxed);
    if let Some(class) = large_class(len) {
        let cap = large_cache_cap(pal().total_ram_bytes);
        let held = LARGE_CACHED.try_update(Ordering::Relaxed, Ordering::Relaxed, |held| held.checked_add(len).filter(|&sum| sum <= cap));
        if held.is_ok() {
            push_recycled(class, block);
            return;
        }
    }
    (pal().vm_unmap)(block as u64 - 2 * HEADER as u64, len);
}

/// Return cached mappings to the kernel and report bytes released. Detach one
/// list at a time and never hold a class lock across an unmap.
pub(crate) fn trim_large_cache() -> usize {
    if LARGE_CACHED.load(Ordering::Relaxed) == 0 { return 0; }
    let mut freed = 0;
    for (class, list) in LARGE_FREE.iter().enumerate() {
        let len = (LARGE_CLASS_MIN << class) + page_size();
        let mut block = core::mem::replace(&mut list.lock().0, null_mut());
        while !block.is_null() {
            // SAFETY: a block on the list is a whole mapping of its class whose first word
            // links the next one; it is read before the mapping goes.
            let next = unsafe { block.cast::<*mut u8>().read() };
            if (pal().vm_unmap)(block as u64 - 2 * HEADER as u64, len) == 0 {
                LARGE_CACHED.fetch_sub(len, Ordering::Relaxed);
                freed += len;
            } else {
                // SAFETY: a failed unmap leaves the detached block mapped and charged.
                unsafe { push_recycled(class, block); }
            }
            block = next;
        }
    }
    freed
}

#[inline]
unsafe fn header(block: *mut u8) -> u64 {
    (block.sub(HEADER) as *const u64).read()
}

/// The block an over-aligned pointer was cut from, and how far into it the pointer is.
#[inline]
unsafe fn unshift(block: *mut u8) -> (*mut u8, usize) {
    let head = header(block);
    if head & 0xFF == TAG_SHIFTED {
        let shift = (head >> 8) as usize;
        (block.sub(shift), shift)
    } else {
        (block, 0)
    }
}

/// How many bytes the unshifted block `block` can hold.
#[inline]
unsafe fn capacity(block: *mut u8) -> usize {
    let head = header(block);
    if head & 0xFF == TAG_LARGE {
        (head >> 8) as usize - 2 * HEADER
    } else {
        class_size(head as usize & 0xFF) - HEADER
    }
}

/// A block for `size` bytes, or null when memory ran out: `malloc` without `errno`.
#[inline]
pub(crate) unsafe fn alloc_block(size: usize) -> *mut u8 {
    if size <= SMALL_MAX - HEADER {
        let (class, block_size) = class_of((size + HEADER + GRAIN - 1) & !(GRAIN - 1));
        alloc_small(class, block_size)
    } else {
        alloc_large(size, false)
    }
}

/// A block of `size` zero bytes, or null when memory ran out: `calloc` without `errno`.
unsafe fn alloc_block_zeroed(size: usize) -> *mut u8 {
    if size > SMALL_MAX - HEADER {
        return alloc_large(size, true);
    }
    let block = alloc_block(size);
    if !block.is_null() {
        core::ptr::write_bytes(block, 0, size);
    }
    block
}

/// Gives back a block `alloc_block` (or `posix_memalign`) handed out; null is ignored.
#[inline]
pub(crate) unsafe fn free_block(block: *mut u8) {
    if block.is_null() {
        return;
    }
    let (block, _) = unshift(block);
    let head = header(block);
    if head & 0xFF == TAG_LARGE {
        free_large(block, (head >> 8) as usize);
        return;
    }
    free_small(head as usize & 0xFF, block);
}

#[cfg(not(test))]
#[no_mangle]
pub unsafe extern "C" fn malloc(size: usize) -> *mut c_void {
    let block = alloc_block(size);
    if block.is_null() {
        set_errno(ENOMEM);
    }
    block as *mut c_void
}

#[cfg(not(test))]
#[no_mangle]
pub unsafe extern "C" fn free(block: *mut c_void) {
    free_block(block as *mut u8)
}

#[cfg(not(test))]
#[no_mangle]
pub unsafe extern "C" fn calloc(count: usize, size: usize) -> *mut c_void {
    let Some(total) = count.checked_mul(size) else {
        set_errno(ENOMEM);
        return core::ptr::null_mut();
    };
    let block = alloc_block_zeroed(total);
    if block.is_null() {
        set_errno(ENOMEM);
    }
    block as *mut c_void
}

#[cfg(not(test))]
#[no_mangle]
pub unsafe extern "C" fn realloc(old: *mut c_void, size: usize) -> *mut c_void {
    if old.is_null() {
        return malloc(size);
    }
    if size == 0 {
        free(old);
        return core::ptr::null_mut();
    }
    let new = realloc_block(old as *mut u8, size);
    if new.is_null() {
        set_errno(ENOMEM);
    }
    new as *mut c_void
}

/// Resize a live allocation to a nonzero size. Failure leaves the old block intact.
unsafe fn realloc_block(old: *mut u8, size: usize) -> *mut u8 {
    let (block, shift) = unshift(old);
    let head = header(block);
    let room = capacity(block) - shift;
    let large = head & 0xFF == TAG_LARGE;
    if large && size > SMALL_MAX - HEADER {
        let len = (head >> 8) as usize;
        let Some(want) = size.checked_add(shift).and_then(large_len) else { return null_mut() };
        let base = block as usize - 2 * HEADER;
        if want >= len && size <= room {
            return old;
        }
        if want < len {
            // The tail's pages go back.
            if (pal().vm_unmap)((base + want) as u64, len - want) == 0 {
                ((base + HEADER) as *mut u64).write((want as u64) << 8 | TAG_LARGE);
                LARGE_BYTES.fetch_sub(len - want, Ordering::Relaxed);
            }
            return old;
        }
        // Grow in place when the addresses behind the mapping are free.
        let grown = (pal().vm_map_anon)((base + len) as u64, want - len, PAL_PROT_READ | PAL_PROT_WRITE, PAL_MAP_FIXED_NOREPLACE);
        if grown as usize == base + len {
            ((base + HEADER) as *mut u64).write((want as u64) << 8 | TAG_LARGE);
            LARGE_BYTES.fetch_add(want - len, Ordering::Relaxed);
            return old;
        }
    } else if !large && size <= room && (size >= room / 2 || room <= 2 * LINEAR_MAX) {
        return old;
    }
    let new = alloc_block(size);
    if !new.is_null() {
        core::ptr::copy_nonoverlapping(old, new, size.min(room));
        free_block(old);
    }
    new
}

#[cfg(not(test))]
#[no_mangle]
pub unsafe extern "C" fn posix_memalign(out: *mut *mut c_void, align: usize, size: usize) -> c_int {
    if !align.is_power_of_two() || align % core::mem::size_of::<usize>() != 0 {
        return EINVAL;
    }
    if align <= GRAIN {
        let block = malloc(size);
        if block.is_null() {
            return ENOMEM;
        }
        out.write(block);
        return 0;
    }
    // Room to move the pointer up to the alignment, with a header of its own before it.
    let Some(padded) = size.checked_add(align + GRAIN) else { return ENOMEM };
    let block = malloc(padded) as usize;
    if block == 0 {
        return ENOMEM;
    }
    let aligned = (block + GRAIN + align - 1) & !(align - 1);
    ((aligned - HEADER) as *mut u64).write(((aligned - block) as u64) << 8 | TAG_SHIFTED);
    out.write(aligned as *mut c_void);
    0
}

#[cfg(not(test))]
#[no_mangle]
pub unsafe extern "C" fn malloc_usable_size(block: *mut c_void) -> usize {
    if block.is_null() {
        return 0;
    }
    let (block, shift) = unshift(block as *mut u8);
    capacity(block) - shift
}

/// glibc's `struct mallinfo2`.
#[cfg(not(test))]
#[repr(C)]
pub struct Mallinfo2 {
    arena: usize,
    ordblks: usize,
    smblks: usize,
    hblks: usize,
    hblkhd: usize,
    usmblks: usize,
    fsmblks: usize,
    uordblks: usize,
    fordblks: usize,
    keepcost: usize,
}

/// What is mapped for small blocks (`arena`, counted as in use: free lists are not walked),
/// for the large ones in use (`hblkhd`) and for the freed large ones still mapped
/// (`fordblks`, all of it what `malloc_trim` gives back: `keepcost`).
#[cfg(not(test))]
#[no_mangle]
pub extern "C" fn mallinfo2() -> Mallinfo2 {
    let (arena, large) = (CHUNK_BYTES.load(Ordering::Relaxed), LARGE_BYTES.load(Ordering::Relaxed));
    let cached = LARGE_CACHED.load(Ordering::Relaxed);
    Mallinfo2 { arena, ordblks: 0, smblks: 0, hblks: 0, hblkhd: large, usmblks: 0, fsmblks: 0, uordblks: arena, fordblks: cached, keepcost: cached }
}

/// Unmaps the freed large blocks that were kept mapped: 1 when memory went back to the
/// kernel, 0 when there was none to give.
#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn malloc_trim(_pad: usize) -> c_int {
    c_int::from(trim_large_cache() != 0)
}

/// There is no C stream to write the report to.
#[cfg(not(test))]
#[no_mangle]
pub extern "C" fn malloc_info(_options: c_int, _stream: *mut c_void) -> c_int {
    fail(ENOSYS)
}

// ---------------------------------------------------------------------------------------------
// mmap
// ---------------------------------------------------------------------------------------------

pub(crate) const MAP_FAILED: *mut c_void = usize::MAX as *mut c_void;
pub(crate) const MAP_ANONYMOUS: c_int = 0x20;
pub(crate) const MAP_FIXED: c_int = 0x10;
const MAP_FIXED_NOREPLACE: c_int = 0x10_0000;
pub(crate) const MADV_DONTNEED: c_int = 4;
pub(crate) const MADV_FREE: c_int = 8;
const MREMAP_MAYMOVE: c_int = 1;
const MREMAP_FIXED: c_int = 2;
const MREMAP_DONTUNMAP: c_int = 4;

#[derive(Clone, Copy, PartialEq, Eq)]
enum FileMapKind { Copy, DirectStore, AnonNonRw, Paged(u32) }

#[derive(Clone, Copy)]
struct FileMap {
    base: usize,
    len: usize,
    kind: FileMapKind,
    prot: u32,
}

impl FileMap {
    fn overlap(&self, range: &Range<usize>) -> Option<Range<usize>> {
        let part = self.base.max(range.start)..(self.base + self.len).min(range.end);
        (!part.is_empty()).then_some(part)
    }

    fn part(&self, range: Range<usize>) -> Self {
        Self { base: range.start, len: range.len(), ..*self }
    }

    /// Do not discard file bytes as if they were zero-filled anonymous pages.
    /// The snapshot pager can separately drop and restore clean shared bytes.
    fn holds_file_bytes(&self) -> bool {
        matches!(self.kind, FileMapKind::Copy | FileMapKind::Paged(_))
    }
}

// Sorted, disjoint ranges. VM operations may run with the caller's global allocator
// locked, so even the bookkeeping must go directly to the PAL.
struct RawMapList {
    ptr: core::ptr::NonNull<FileMap>,
    len: usize,
    bytes: usize,
}

// The allocation is owned by this list, and all access to VM_CHANGE takes its lock.
unsafe impl Send for RawMapList {}

impl RawMapList {
    const fn new() -> Self {
        Self { ptr: core::ptr::NonNull::dangling(), len: 0, bytes: 0 }
    }

    fn entries(&self) -> &[FileMap] {
        unsafe { core::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }

    fn overlaps_backing(&self, start: usize, end: usize) -> bool {
        self.bytes != 0 && {
            let base = self.ptr.as_ptr() as usize;
            base < end && start < base + self.bytes
        }
    }

    fn pager(&self, range: Range<usize>) -> Option<u32> {
        self.overlaps(range).find_map(|m| match m.kind {
            FileMapKind::Paged(mount) => Some(mount),
            _ => None,
        })
    }

    fn fixed_conflict(&self, start: usize, end: usize) -> bool {
        self.overlaps_backing(start, end) || self.pager(start..end).is_some()
    }

    fn reserve(&mut self, extra: usize) -> bool {
        let Some(need) = self.len.checked_add(extra).and_then(|n| n.checked_mul(size_of::<FileMap>())) else { return false };
        if need <= self.bytes { return true; }
        let Some(bytes) = page_len(need.max(self.bytes.saturating_mul(2))).filter(|&n| n <= isize::MAX as usize) else { return false };
        let va = (pal().vm_map_anon)(0, bytes, PAL_PROT_READ | PAL_PROT_WRITE, 0);
        let Some(ptr) = core::ptr::NonNull::new(va as *mut FileMap) else { return false };
        unsafe { self.ptr.as_ptr().copy_to_nonoverlapping(ptr.as_ptr(), self.len); }
        if self.bytes != 0 && (pal().vm_unmap)(self.ptr.as_ptr() as u64, self.bytes) < 0 {
            (pal().vm_unmap)(va, bytes);
            return false;
        }
        self.ptr = ptr;
        self.bytes = bytes;
        true
    }

    // Replace an initialized subrange. The caller has reserved all required space.
    fn splice(&mut self, range: Range<usize>, insert: &[FileMap]) {
        let len = self.len - range.len() + insert.len();
        assert!(len <= self.bytes / size_of::<FileMap>());
        unsafe {
            let ptr = self.ptr.as_ptr();
            ptr.add(range.end).copy_to(ptr.add(range.start + insert.len()), self.len - range.end);
            insert.as_ptr().copy_to_nonoverlapping(ptr.add(range.start), insert.len());
        }
        self.len = len;
    }

    fn boundary(&self, at: usize) -> usize {
        self.entries().partition_point(|m| m.base + m.len <= at)
    }

    fn splits_at(&self, at: usize) -> bool {
        self.entries().get(self.boundary(at)).is_some_and(|m| m.base < at)
    }

    fn split(&mut self, at: usize) -> usize {
        let i = self.boundary(at);
        if let Some(&m) = self.entries().get(i).filter(|m| m.base < at) {
            self.splice(i..i + 1, &[m.part(m.base..at), m.part(at..m.base + m.len)]);
            i + 1
        } else { i }
    }

    fn reserve_edit(&mut self, start: usize, end: usize, extra: usize) -> bool {
        self.reserve(usize::from(self.splits_at(start)) + usize::from(self.splits_at(end)) + extra)
    }

    fn replace(&mut self, base: usize, len: usize, entry: Option<FileMap>) {
        let start = self.split(base);
        let end = self.split(base + len);
        let gone: usize = self.entries()[start..end].iter().filter(|m| m.holds_file_bytes()).map(|m| m.len).sum();
        let added = entry.filter(FileMap::holds_file_bytes).map_or(0, |m| m.len);
        self.splice(start..end, entry.as_slice());
        // VM_CHANGE serializes writers. Counting bytes survives splits and partial unmaps.
        if added != gone {
            let previous = FILE_MAP_BYTES.load(Ordering::Relaxed);
            FILE_MAP_BYTES.store(previous - gone + added, Ordering::Release);
        }
    }

    fn overlaps(&self, range: Range<usize>) -> impl Iterator<Item = FileMap> + '_ {
        self.entries()[self.boundary(range.start)..].iter()
            .take_while(move |m| m.base < range.end)
            .filter_map(move |m| Some(m.part(m.overlap(&range)?)))
    }

    fn protect(&mut self, base: usize, end: usize, prot: u32, gaps: usize) {
        let first = self.split(base);
        let last = self.split(end);
        let rw = PAL_PROT_READ | PAL_PROT_WRITE;
        // Move the input up by the number of gaps to fill. Output never overtakes
        // unread input, and each original entry is copied at most once.
        unsafe {
            let ptr = self.ptr.as_ptr();
            ptr.add(first).copy_to(ptr.add(first + gaps), self.len - first);
            self.len += gaps;
            let mut out = first;
            let mut cursor = base;
            for i in first + gaps..last + gaps {
                let mut m = ptr.add(i).read();
                if prot != rw && cursor < m.base {
                    ptr.add(out).write(FileMap { base: cursor, len: m.base - cursor, kind: FileMapKind::AnonNonRw, prot });
                    out += 1;
                }
                cursor = m.base + m.len;
                if prot != rw || m.kind != FileMapKind::AnonNonRw {
                    m.prot = prot;
                    ptr.add(out).write(m);
                    out += 1;
                }
            }
            if prot != rw && cursor < end {
                ptr.add(out).write(FileMap { base: cursor, len: end - cursor, kind: FileMapKind::AnonNonRw, prot });
                out += 1;
            }
            self.splice(out..last + gaps, &[]);
        }
    }
}

impl Drop for RawMapList {
    fn drop(&mut self) {
        if self.bytes != 0 { (pal().vm_unmap)(self.ptr.as_ptr() as u64, self.bytes); }
    }
}

static VM_CHANGE: Lock<RawMapList> = Lock::new(RawMapList::new());
/// Bytes of `VM_CHANGE`'s entries that hold file bytes (`FileMap::holds_file_bytes`), kept by
/// `RawMapList::replace`, the one place such an entry comes or goes.
static FILE_MAP_BYTES: AtomicUsize = AtomicUsize::new(0);

// A discard that saw zero must finish before the first copy or paged mapping can
// replace those addresses. Writers take VM_CHANGE first. Readers never take it
// with this guard held, and can decommit independent ranges concurrently.
static ANON_DISCARDS: FutexRwLock<()> = FutexRwLock::new(());

fn installing_first_file_map() -> Option<crate::sync::FutexRwWriteGuard<'static, ()>> {
    (FILE_MAP_BYTES.load(Ordering::Relaxed) == 0).then(|| ANON_DISCARDS.write())
}

// VM_CHANGE records which volume owns each reservation. Drop it before acquiring
// a pager. A pager serializes faults, invalidation and writeback with changes to
// that volume's file data. No registry lock is held during a driver call.
static PAGERS: Lock<BTreeMap<u32, Arc<FutexRwLock<Pager>>>> = Lock::new(BTreeMap::new());
static PAGED_BYTES: AtomicUsize = AtomicUsize::new(0);

pub(crate) fn register_pager(mount: u32) {
    let pager = Arc::new(FutexRwLock::new(Pager::default()));
    PAGERS.lock().insert(mount, pager);
}

pub(crate) fn unregister_pager(mount: u32) {
    let removed = PAGERS.lock().remove(&mount);
    drop(removed);
}

fn pager(mount: u32) -> Option<Arc<FutexRwLock<Pager>>> {
    PAGERS.lock().get(&mount).cloned()
}

// Volume ids start at one. Immutable snapshots have no dirty cache or
// writeback. The store handle pins the record even after the fd closes.
const SNAPSHOT_PAGER: u32 = 0;
const SNAPSHOT_READ: usize = 256 << 10;

struct SnapshotPages {
    offset: u64,
    present: Vec<AtomicBool>,
}

#[derive(Clone)]
struct View {
    base: usize,
    end: usize,
    offset: u64,
    ino: u64,
    file: Arc<fs_store::OpenFile>,
    snapshot: Option<Arc<SnapshotPages>>,
    prot: u32,
    shared: bool,
    refs: usize,
}

impl View {
    fn at(&self, addr: usize) -> u64 { self.offset + (addr - self.base) as u64 }

    fn span(&self, bytes: &Range<u64>) -> Option<Range<usize>> {
        let lo = self.offset.max(bytes.start);
        let hi = self.at(self.end).min(bytes.end);
        if lo >= hi { return None; }
        let start = (lo - self.offset) as usize;
        Some(self.base + start - start % page_size()..self.base + (hi - self.offset) as usize)
    }
}

struct Frame {
    age: u64,
    // Shared pages become dirty on a write fault. A private write fault
    // instead makes the page anonymous, with no eviction or writeback.
    dirty: bool,
}

#[derive(Clone, Copy)]
enum FileAccess { Read, Write, SharedWrite }

#[derive(Default)]
struct Pager {
    views: BTreeMap<usize, View>,
    snapshot_read: Vec<u8>,
    by_inode: BTreeSet<(u64, usize)>,
    frames: BTreeMap<usize, Frame>,
    dirty_shared: BTreeSet<usize>,
    reclaim: BTreeMap<u64, usize>,
    reserved: usize,
    age: u64,
}

fn protect(addr: usize, len: usize, prot: u32) -> Result<(), i32> {
    let rc = (pal().vm_protect)(addr as u64, len, prot);
    if rc < 0 { Err(-rc) } else { Ok(()) }
}

impl Pager {
    fn insert_view(&mut self, view: View) {
        self.by_inode.insert((view.ino, view.base));
        self.views.insert(view.base, view);
    }

    fn inode_views(&self, ino: u64, from: usize) -> impl Iterator<Item = &View> {
        self.by_inode.range((ino, from)..=(ino, usize::MAX)).map(move |(_, base)| &self.views[base])
    }

    fn view(&self, addr: usize) -> Option<&View> {
        self.views.range(..=addr).next_back().map(|(_, v)| v).filter(|v| addr < v.end)
    }

    fn split(&mut self, at: usize) {
        let Some(mut right) = self.view(at).filter(|v| v.base < at).cloned() else { return };
        self.views.get_mut(&right.base).unwrap().end = at;
        right.offset = right.at(at);
        right.base = at;
        self.insert_view(right);
    }

    fn join(&mut self, at: usize) {
        let Some(right) = self.views.get(&at) else { return };
        let Some((_, left)) = self.views.range(..at).next_back() else { return };
        if left.end != at || left.refs != right.refs || left.prot != right.prot || left.shared != right.shared
            || left.at(at) != right.offset || !Arc::ptr_eq(&left.file, &right.file) { return; }
        if let Some(pages) = &left.snapshot {
            if !right.snapshot.as_ref().is_some_and(|p| Arc::ptr_eq(p, pages)) { return; }
        }
        let base = left.base;
        let right = self.views.remove(&at).unwrap();
        self.by_inode.remove(&(right.ino, at));
        self.views.get_mut(&base).unwrap().end = right.end;
    }

    fn visit(&self, range: Range<usize>, mut check: impl FnMut(&View) -> Result<(), i32>) -> Result<(), i32> {
        let mut at = range.start;
        while at < range.end {
            let view = self.view(at).ok_or(ENOMEM)?;
            check(view)?;
            at = view.end;
        }
        Ok(())
    }

    // The PAL has no alias operation. Shared views of the same bytes therefore
    // reuse their canonical address. Never silently create a second, stale copy.
    fn alias(&mut self, ino: u64, bytes: Range<u64>, prot: u32, flags: u32) -> Result<Option<usize>, i32> {
        let Some(first) = self.inode_views(ino, 0).find(|v|
            v.shared && v.span(&bytes).is_some()) else { return Ok(None) };
        if flags != 0 || bytes.start < first.offset { return Err(EOPNOTSUPP); }
        let base = first.base + (bytes.start - first.offset) as usize;
        let end = base.checked_add((bytes.end - bytes.start) as usize).ok_or(EINVAL)?;
        self.visit(base..end, |v| {
            let at = base.max(v.base);
            if !v.shared || v.ino != ino || v.prot != prot || v.refs == usize::MAX
                || v.at(at) != bytes.start + (at - base) as u64 {
                return Err(EOPNOTSUPP);
            }
            Ok(())
        })?;
        self.split(base);
        self.split(end);
        for (_, v) in self.views.range_mut(base..end) { v.refs += 1; }
        Ok(Some(base))
    }

    fn forget(&mut self, addr: usize) {
        if let Some(frame) = self.frames.remove(&addr) { self.reclaim.remove(&frame.age); }
        self.dirty_shared.remove(&addr);
    }

    fn flush(&mut self, addr: usize, invalidate: bool) -> Result<(), i32> {
        let v = self.view(addr).ok_or(EINVAL)?;
        let page = page_size();
        if self.frames[&addr].dirty {
            if !v.shared { return Ok(()); }
            // Revoke write permission (including remote TLBs) before reading.
            // Concurrent writers fault and wait for this pager to be released.
            protect(addr, page, PAL_PROT_READ)?;
            let offset = v.at(addr);
            let n = v.file.map_len()?.saturating_sub(offset).min(page as u64) as usize;
            // SAFETY: this is a populated, read-only page. The pager pins the
            // reservation and excludes unmap, protection changes and evictions.
            let data = unsafe { core::slice::from_raw_parts(addr as *const u8, n) };
            if n != 0 && v.file.map_write(offset, data)? != n { return Err(EIO); }
            self.frames.get_mut(&addr).unwrap().dirty = false;
            self.dirty_shared.remove(&addr);
        }
        if invalidate {
            protect(addr, page, 0)?;
            if (pal().vm_map_anon)(addr as u64, page, 0, PAL_MAP_FIXED | PAL_MAP_DECOMMIT) == 0 {
                return Err(ENOMEM);
            }
            self.forget(addr);
        }
        Ok(())
    }

    fn flush_range(&mut self, range: Range<usize>, invalidate: bool) -> Result<(), i32> {
        let mut at = range.start;
        loop {
            let Some(&addr) = (if invalidate {
                self.frames.range(at..range.end).next().map(|(addr, _)| addr)
            } else {
                self.dirty_shared.range(at..range.end).next()
            }) else { break };
            self.flush(addr, invalidate)?;
            at = addr + 1;
        }
        Ok(())
    }

    // Iterate only intersecting, resident pages, never the length of a sparse file.
    fn file_io(&mut self, ino: u64, bytes: Range<u64>, access: FileAccess) -> Result<(), i32> {
        let mut at = 0;
        loop {
            let view = self.inode_views(ino, at).next();
            let Some(view) = view else { break };
            at = view.end;
            let invalidate = match access {
                FileAccess::Read if view.shared => false,
                FileAccess::Write => true,
                // Private pages follow the file until their first write.
                FileAccess::SharedWrite if !view.shared => true,
                _ => continue,
            };
            if let Some(span) = view.span(&bytes) { self.flush_range(span, invalidate)?; }
        }
        Ok(())
    }

    fn evict(&mut self) -> Result<(), i32> {
        let (_, &addr) = self.reclaim.first_key_value().ok_or(ENOMEM)?;
        self.flush(addr, true)
    }

    /// Only shared immutable pages are reconstructible. Faults serialize
    /// with the revoke and discard, so nobody can read a zero-filled hole.
    fn discard_snapshot(&mut self, range: Range<usize>) -> Result<(), i32> {
        self.visit(range.clone(), |v| {
            let Some(pages) = v.snapshot.as_ref().filter(|_| v.shared) else { return Ok(()) };
            let (lo, hi) = (v.base.max(range.start), v.end.min(range.end));
            let index = |at| (v.at(at) - pages.offset) as usize / page_size();
            let present = &pages.present[index(lo)..index(hi)];
            if !present.iter().any(|f| f.load(Ordering::Relaxed)) { return Ok(()); }
            protect(lo, hi - lo, 0)?;
            // A partial discard can still be recovered from the pinned file.
            for f in present { f.store(false, Ordering::Relaxed); }
            if (pal().vm_map_anon)(lo as u64, hi - lo, 0, PAL_MAP_FIXED | PAL_MAP_DECOMMIT) == 0 {
                return Err(ENOMEM);
            }
            Ok(())
        })
    }

    // The PAL may have no direct store pager. Read just the faulting
    // cluster, clipped to this protection view. No allocation on a fault,
    // and no second fill of a resident page after a split or mprotect.
    fn snapshot_fault(&mut self, view: &View, pages: &SnapshotPages, addr: usize) -> Result<(), i32> {
        let page = page_size();
        let index = |at| (view.at(at) - pages.offset) as usize / page;
        let present = |at| pages.present[index(at)].load(Ordering::Relaxed);
        if present(addr) { return protect(addr, page, view.prot); }
        let cluster = self.snapshot_read.len();
        let mut start = addr;
        let mut end = addr + page;
        let before = index(addr) * page % cluster;
        let lo = addr.saturating_sub(before).max(view.base);
        let hi = addr.saturating_add(cluster - before).min(view.end);
        while start > lo && !present(start - page) { start -= page; }
        while end < hi && !present(end) { end += page; }
        let len = end - start;
        let data = &mut self.snapshot_read[..len];
        let got = view.file.read_pool_snapshot(view.at(start), data)?;
        let base = (pal().vm_map_copy)(start as u64, len, view.prot, PAL_MAP_FIXED, data.as_ptr(), got);
        if base == 0 { return Err(ENOMEM); }
        for flag in &pages.present[index(start)..index(end)] { flag.store(true, Ordering::Relaxed); }
        Ok(())
    }

    fn fault(&mut self, addr: usize, access: u32) -> Result<(), i32> {
        let view = self.view(addr).ok_or(EINVAL)?.clone();
        if view.prot & access == 0 { return Err(EACCES); }
        if let Some(pages) = &view.snapshot { return self.snapshot_fault(&view, pages, addr); }
        let write = access == PAL_PROT_WRITE;
        let page = page_size();
        let offset = view.at(addr);
        if !view.shared && !self.frames.contains_key(&addr) {
            // A private page starts with the latest shared bytes.
            self.file_io(view.ino, offset..offset + page as u64, FileAccess::Read)?;
        } else if view.shared && write {
            self.file_io(view.ino, offset..offset + page as u64, FileAccess::SharedWrite)?;
        }
        let dirty = write || self.frames.get(&addr).is_some_and(|f| f.dirty);
        let prot = if dirty { view.prot } else { view.prot & !PAL_PROT_WRITE };
        if self.frames.contains_key(&addr) {
            protect(addr, page, prot)?;
            self.forget(addr);
        } else {
            if view.shared || !write {
                let limit = (view.file.map_budget() / page / 2).max(1);
                while self.reclaim.len() >= limit { self.evict()?; }
                let needed = (self.reclaim.len() + 1) * page;
                if needed > self.reserved {
                    view.file.reserve_mapped(needed)?;
                    self.reserved = needed;
                }
            }
            let mut data = Vec::new();
            data.try_reserve_exact(page).map_err(|_| ENOMEM)?;
            data.resize(page, 0);
            let got = view.file.read_at(offset, &mut data)?;
            if got == 0 { return Err(EIO); }
            // A page is inaccessible until fully populated. A fragmented VM
            // table can need reclamation even before reaching the byte budget.
            while (pal().vm_map_copy)(addr as u64, page, prot, PAL_MAP_FIXED, data.as_ptr(), got) == 0 {
                self.evict()?;
            }
            // The x86 PAL coalesces equal-protection neighbours on protect,
            // but not on copy. Keep a sequential run in one VM reservation.
            #[cfg(target_arch = "x86_64")]
            if self.frames.contains_key(&(addr - page)) || self.frames.contains_key(&(addr + page)) {
                let _ = protect(addr, page, prot);
            }
        }
        self.age = self.age.wrapping_add(1);
        self.frames.insert(addr, Frame { dirty, age: self.age });
        if view.shared || !dirty { self.reclaim.insert(self.age, addr); }
        if view.shared && dirty { self.dirty_shared.insert(addr); }
        Ok(())
    }

    fn sync_range(&mut self, range: Range<usize>) -> Result<(), i32> {
        let mut file = None;
        self.visit(range.clone(), |v| {
            if v.shared && v.snapshot.is_none() && file.is_none() { file = Some(v.file.clone()); }
            Ok(())
        })?;
        self.flush_range(range, false)?;
        if let Some(file) = file { file.map_sync()?; }
        Ok(())
    }

    fn unmap(&mut self, range: Range<usize>) -> Result<(), i32> {
        self.sync_range(range.clone())?;
        self.split(range.start);
        self.split(range.end);
        let mut at = range.start;
        while at < range.end {
            let v = self.views.get_mut(&at).ok_or(EINVAL)?;
            let mut end = v.end;
            if v.refs > 1 {
                v.refs -= 1;
            } else {
                while end < range.end && self.views[&end].refs == 1 { end = self.views[&end].end; }
                {
                    let mut maps = VM_CHANGE.lock();
                    if !maps.reserve_edit(at, end, 0) { return Err(ENOMEM); }
                    let rc = (pal().vm_unmap)(at as u64, end - at);
                    if rc < 0 { return Err(-rc); }
                    maps.replace(at, end - at, None);
                    PAGED_BYTES.fetch_sub(end - at, Ordering::Release);
                }
                while let Some((&addr, _)) = self.frames.range(at..end).next() { self.forget(addr); }
                while at < end {
                    let v = self.views.remove(&at).unwrap();
                    self.by_inode.remove(&(v.ino, at));
                    at = v.end;
                    if self.views.is_empty() && self.reserved != 0 {
                        v.file.reserve_mapped(0)?;
                        self.reserved = 0;
                    }
                }
            }
            at = end;
        }
        self.join(range.start);
        self.join(range.end);
        Ok(())
    }

    fn change_prot(&mut self, range: Range<usize>, prot: u32) -> Result<(), i32> {
        if prot & PAL_PROT_WRITE != 0 && prot & PAL_PROT_EXEC != 0 { return Err(EINVAL); }
        self.visit(range.clone(), |v| {
            if v.refs > 1 && prot != v.prot { return Err(EOPNOTSUPP); }
            if !v.file.can_map(v.shared && prot & PAL_PROT_WRITE != 0) { return Err(EACCES); }
            Ok(())
        })?;
        self.flush_range(range.clone(), false)?;
        // Keep private copies; the next access reinstates the new permissions.
        protect(range.start, range.len(), 0)?;
        self.split(range.start);
        self.split(range.end);
        for (_, v) in self.views.range_mut(range.clone()) { v.prot = prot; }
        self.join(range.start);
        self.join(range.end);
        Ok(())
    }
}

fn map_paged(file: &Arc<fs_store::OpenFile>, (mount, ino): (u32, u64), hint: usize,
    len: usize, offset: u64, prot: u32, flags: c_int, pal_flags: u32) -> Result<usize, i32> {
    let shared = match flags & 3 {
        1 => true,
        2 => false,
        _ => return Err(EINVAL),
    };
    if !file.can_map(shared && prot & PAL_PROT_WRITE != 0) { return Err(EACCES); }
    let end = offset.checked_add(len as u64).ok_or(EINVAL)?;
    let pager = if mount == SNAPSHOT_PAGER {
        PAGERS.lock().entry(mount).or_insert_with(|| Arc::new(FutexRwLock::new(Pager::default()))).clone()
    } else { pager(mount).ok_or(EIO)? };
    let mut p = pager.write();
    let snapshot = if mount == SNAPSHOT_PAGER {
        if p.snapshot_read.is_empty() {
            let bytes = page_len(SNAPSHOT_READ).ok_or(ENOMEM)?;
            p.snapshot_read.try_reserve_exact(bytes).map_err(|_| ENOMEM)?;
            p.snapshot_read.resize(bytes, 0);
        }
        let mut present = Vec::new();
        present.try_reserve_exact(len / page_size()).map_err(|_| ENOMEM)?;
        present.resize_with(len / page_size(), || AtomicBool::new(false));
        Some(Arc::new(SnapshotPages { offset, present }))
    } else {
        if shared {
            if let Some(base) = p.alias(ino, offset..end, prot, pal_flags)? { return Ok(base); }
        }
        None
    };
    let base = {
        let mut maps = VM_CHANGE.lock();
        if pal_flags == PAL_MAP_FIXED {
            let end = hint.checked_add(len).ok_or(EINVAL)?;
            if maps.fixed_conflict(hint, end) { return Err(EOPNOTSUPP); }
            if !maps.reserve_edit(hint, end, 1) { return Err(ENOMEM); }
        } else if !maps.reserve(1) { return Err(ENOMEM); }
        let _install = installing_first_file_map();
        let base = (pal().vm_map_anon)(hint as u64, len, 0, pal_flags) as usize;
        if base == 0 { return Err(if pal_flags == PAL_MAP_FIXED_NOREPLACE { EEXIST } else { ENOMEM }); }
        maps.replace(base, len, Some(FileMap { base, len, kind: FileMapKind::Paged(mount), prot }));
        PAGED_BYTES.fetch_add(len, Ordering::Release);
        base
    };
    p.insert_view(View { base, end: base + len, offset, ino, file: file.clone(), snapshot, prot, shared, refs: 1 });
    Ok(base)
}

pub(crate) fn is_file_map(ptr: *const u8, len: usize) -> bool {
    if PAGED_BYTES.load(Ordering::Acquire) == 0 { return false; }
    let base = ptr as usize;
    VM_CHANGE.lock().pager(base..base.saturating_add(len)).is_some()
}

fn handle_file_fault(addr: usize, access: u32) -> bool {
    if PAGED_BYTES.load(Ordering::Acquire) == 0 { return false; }
    let page = addr - addr % page_size();
    let mount = VM_CHANGE.lock().pager(page..page + 1);
    mount.and_then(pager).is_some_and(|p| p.write().fault(page, access).is_ok())
}

pub(crate) fn file_fault(addr: usize, write: bool) -> bool {
    handle_file_fault(addr, if write { PAL_PROT_WRITE } else { PAL_PROT_READ })
}

#[cfg(not(test))]
pub(crate) fn file_exec_fault(addr: usize) -> bool {
    handle_file_fault(addr, PAL_PROT_EXEC)
}

pub(crate) fn mapped_io<T>((mount, ino): (u32, u64), bytes: Range<u64>, writing: bool,
    io: impl FnOnce() -> Result<T, i32>) -> Result<T, i32> {
    let Some(pager) = pager(mount) else { return io() };
    let p = pager.read();
    if !p.inode_views(ino, 0).any(|v| v.span(&bytes).is_some()) { return io(); }
    drop(p);
    let mut p = pager.write();
    p.file_io(ino, bytes, if writing { FileAccess::Write } else { FileAccess::Read })?;
    io()
}

pub(crate) fn flush_maps(mount: u32, ino: Option<u64>) -> Result<(), i32> {
    if let Some(pager) = pager(mount) {
        let mut p = pager.write();
        if let Some(ino) = ino { p.file_io(ino, 0..u64::MAX, FileAccess::Read)?; }
        else { p.flush_range(0..usize::MAX, false)?; }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn resident_pages(mount: u32) -> usize {
    pager(mount).map_or(0, |p| p.read().frames.len())
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn msync(addr: *mut c_void, len: usize, flags: c_int) -> c_int {
    let base = addr as usize;
    if flags & !7 != 0 || flags & 5 == 5 || base % page_size() != 0 { return fail(EINVAL); }
    let Some(end) = page_len(len).and_then(|n| base.checked_add(n)) else { return fail(EINVAL) };
    let mount = VM_CHANGE.lock().pager(base..end);
    let Some(p) = mount.and_then(pager) else { return 0 };
    let rc = p.write().sync_range(base..end);
    rc.map_or_else(fail, |_| 0)
}

#[cfg(test)]
pub(crate) fn clear_file_maps_for_test() {
    *VM_CHANGE.lock() = RawMapList::new();
    PAGED_BYTES.store(0, Ordering::Release);
    FILE_MAP_BYTES.store(0, Ordering::Release);
}

pub(crate) fn page_size() -> usize {
    #[cfg(not(test))]
    let page = crate::installed_page_size();
    #[cfg(test)]
    let page = pal().page_size as usize;
    if page == 0 { PAGE } else { page }
}

fn page_len(len: usize) -> Option<usize> {
    len.checked_next_multiple_of(page_size())
}

#[cfg(not(test))]
#[no_mangle]
pub extern "C" fn getpagesize() -> c_int {
    page_size() as c_int
}

#[cfg(not(test))]
#[no_mangle]
pub unsafe extern "C" fn mmap(addr: *mut c_void, len: usize, prot: c_int, flags: c_int, fd: c_int, offset: i64) -> *mut c_void {
    mmap_impl(addr, len, prot, flags, fd, offset)
}

pub(crate) unsafe fn mmap_impl(addr: *mut c_void, len: usize, prot: c_int, flags: c_int, fd: c_int, offset: i64) -> *mut c_void {
    let Some(rounded) = page_len(len).filter(|&n| n != 0 && n <= isize::MAX as usize) else {
        set_errno(EINVAL);
        return MAP_FAILED;
    };
    let file = if flags & MAP_ANONYMOUS == 0 {
        let Some(file) = fs_store::mmap_file(fd).filter(|_| offset >= 0 && offset as usize % page_size() == 0) else {
            set_errno(EINVAL);
            return MAP_FAILED;
        };
        Some(file)
    } else { None };
    let pal_flags = if flags & MAP_FIXED_NOREPLACE != 0 {
        PAL_MAP_FIXED_NOREPLACE
    } else if flags & MAP_FIXED != 0 {
        PAL_MAP_FIXED
    } else {
        0
    };
    let prot = prot as u32 & 7;
    if (prot & PAL_PROT_WRITE != 0 && prot & PAL_PROT_EXEC != 0)
        || (pal_flags != 0 && addr as usize % page_size() != 0) {
        set_errno(EINVAL);
        return MAP_FAILED;
    }
    let fixed = pal_flags == PAL_MAP_FIXED;
    let Some(end) = (if fixed { (addr as usize).checked_add(rounded) } else { Some(0) }) else {
        set_errno(EINVAL);
        return MAP_FAILED;
    };
    let prepare = |maps: &mut RawMapList, tracked: bool| {
        if fixed { maps.reserve_edit(addr as usize, end, usize::from(tracked)) }
        else { maps.reserve(usize::from(tracked)) }
    };
    if let Some(file) = &file {
        let paged = |key| match map_paged(file, key, addr as usize, rounded, offset as u64, prot, flags, pal_flags) {
            Ok(base) => base as *mut c_void,
            Err(e) => { set_errno(e); MAP_FAILED }
        };
        if let Some(key) = file.mapped_inode() { return paged(key); }
        if prot == PAL_PROT_READ {
            let mut maps = VM_CHANGE.lock();
            if !prepare(&mut maps, true) || (fixed && maps.fixed_conflict(addr as usize, end)) {
                set_errno(ENOMEM);
                return MAP_FAILED;
            }
            if let Some(va) = file.map_lazy(offset as u64, len, pal_flags, addr as u64) {
                let m = FileMap { base: va as usize, len: rounded, kind: FileMapKind::DirectStore, prot };
                maps.replace(m.base, rounded, Some(m));
                return va as *mut c_void;
            }
            drop(maps);
            if pal_flags == 0 && rounded > SNAPSHOT_READ {
                if let Some(handle) = file.pool_snapshot(offset as u64, len) {
                    return paged((SNAPSHOT_PAGER, handle));
                }
            }
        }
    }
    // A mounted file may call back into the shim. Stage before locking or replacing
    // the destination. Snapshot reads also populate the last partial page up to EOF.
    // An inflated Git blob is already whole in memory: it is copied from directly.
    struct Staging { bytes: Vec<u8>, secret: bool }
    impl Drop for Staging {
        fn drop(&mut self) {
            if self.secret { makepad_os_core::aead::wipe_bytes(&mut self.bytes); }
        }
    }
    let blob = file.as_ref().and_then(|file| file.inflated_blob()).map(|bytes| {
        let from = (offset as usize).min(bytes.len());
        &bytes[from..bytes.len().min(from.saturating_add(len))]
    });
    let staging = if let Some(file) = file.as_ref().filter(|_| blob.is_none()) {
        let size = if file.is_snapshot() { rounded } else { len };
        let mut staging = Staging { bytes: Vec::new(), secret: file.is_secret() };
        if staging.bytes.try_reserve_exact(size).is_err() { set_errno(ENOMEM); return MAP_FAILED; }
        staging.bytes.resize(size, 0);
        match file.read_at(offset as u64, &mut staging.bytes) {
            Ok(n) => staging.bytes.truncate(n),
            Err(e) => { set_errno(e); return MAP_FAILED; }
        }
        Some(staging)
    } else { None };
    let mut maps = VM_CHANGE.lock();
    let kind = if staging.is_some() || blob.is_some() { Some(FileMapKind::Copy) }
        else if prot != (PAL_PROT_READ | PAL_PROT_WRITE) { Some(FileMapKind::AnonNonRw) } else { None };
    if !prepare(&mut maps, kind.is_some()) || (fixed && maps.fixed_conflict(addr as usize, end)) {
        set_errno(ENOMEM);
        return MAP_FAILED;
    }
    let started = blob.is_some().then(|| (pal().monotonic_ns)());
    let copied = blob.or(staging.as_ref().map(|staging| &staging.bytes[..]));
    let install = copied.and_then(|_| installing_first_file_map());
    let base = if let Some(copied) = copied {
        // A snapshot can supply file bytes past len within the same last page.
        let len = len.max(copied.len());
        (pal().vm_map_copy)(addr as u64, len, prot, pal_flags, copied.as_ptr(), copied.len())
    } else { (pal().vm_map_anon)(addr as u64, len, prot, pal_flags) };
    if base == 0 {
        set_errno(if pal_flags == PAL_MAP_FIXED_NOREPLACE { EEXIST } else { ENOMEM });
        return MAP_FAILED;
    }
    if fixed || kind.is_some() {
        maps.replace(base as usize, rounded, kind.map(|kind| FileMap { base: base as usize, len: rounded, kind, prot }));
    }
    drop(install);
    drop(maps);
    if let (Some(file), Some(copied)) = (&file, copied) {
        fs_store::note_fallback_mmap_copy(file, copied.len());
        if let Some(started) = started {
            fs_store::note_git_blob_map(file, copied.len(), (pal().monotonic_ns)().saturating_sub(started));
        }
    }
    base as *mut c_void
}

#[cfg(not(test))]
#[no_mangle]
pub unsafe extern "C" fn mmap64(addr: *mut c_void, len: usize, prot: c_int, flags: c_int, fd: c_int, offset: i64) -> *mut c_void {
    mmap(addr, len, prot, flags, fd, offset)
}

#[cfg(not(test))]
#[no_mangle]
pub extern "C" fn munmap(addr: *mut c_void, len: usize) -> c_int {
    munmap_impl(addr, len)
}

pub(crate) fn munmap_impl(addr: *mut c_void, len: usize) -> c_int {
    let base = addr as usize;
    let Some(end) = page_len(len).and_then(|n| base.checked_add(n)) else { return fail(EINVAL) };
    let mut maps = VM_CHANGE.lock();
    if let Some(mount) = maps.pager(base..end) {
        drop(maps);
        if base % page_size() != 0 { return fail(EINVAL); }
        let Some(p) = pager(mount) else { return fail(EIO) };
        let rc = p.write().unmap(base..end);
        return rc.map_or_else(fail, |_| 0);
    }
    if !maps.reserve_edit(base, end, 0) { return fail(ENOMEM); }
    if maps.overlaps_backing(base, end) { return fail(EINVAL); }
    let rc = (pal().vm_unmap)(addr as u64, len);
    if rc < 0 { return fail(-rc); }
    maps.replace(base, end - base, None);
    0
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn mprotect(addr: *mut c_void, len: usize, prot: c_int) -> c_int {
    if len == 0 {
        return 0;
    }
    let base = addr as usize;
    if base % page_size() != 0 { return fail(EINVAL); }
    let Some(end) = page_len(len).and_then(|n| base.checked_add(n)) else { return fail(EINVAL) };
    let mut maps = VM_CHANGE.lock();
    let prot = prot as u32 & 7;
    if let Some(mount) = maps.pager(base..end) {
        drop(maps);
        let Some(p) = pager(mount) else { return fail(EIO) };
        let rc = p.write().change_prot(base..end, prot);
        return rc.map_or_else(fail, |_| 0);
    }
    let mut gaps = 0;
    let mut changed = false;
    let track_gaps = prot != (PAL_PROT_READ | PAL_PROT_WRITE);
    let mut cursor = base;
    for m in maps.overlaps(base..end) {
        changed |= m.prot != prot;
        gaps += usize::from(track_gaps && cursor < m.base);
        cursor = m.base + m.len;
    }
    gaps += usize::from(track_gaps && cursor < end);
    let edit = changed || gaps != 0;
    if edit && !maps.reserve_edit(base, end, gaps) { return fail(ENOMEM); }
    if maps.overlaps_backing(base, end) { return fail(EINVAL); }
    let rc = (pal().vm_protect)(addr as u64, len, prot);
    if rc < 0 { return fail(-rc); }
    if edit { maps.protect(base, end, prot, gaps); }
    0
}

#[cfg(not(test))]
#[no_mangle]
pub extern "C" fn madvise(addr: *mut c_void, len: usize, advice: c_int) -> c_int {
    madvise_impl(addr, len, advice)
}

pub(crate) fn madvise_impl(addr: *mut c_void, len: usize, advice: c_int) -> c_int {
    if len == 0 || !matches!(advice, MADV_DONTNEED | MADV_FREE) { return 0; }
    let base = addr as usize;
    let Some(end) = page_len(len).and_then(|n| base.checked_add(n)) else { return fail(EINVAL) };
    if base % page_size() != 0 { return fail(EINVAL); }
    let discard = |start, stop| start >= stop ||
        (pal().vm_map_anon)(start as u64, stop - start, 0, PAL_MAP_FIXED | PAL_MAP_DECOMMIT) != 0;
    // Recheck after admission in case a first file mapping just finished.
    if FILE_MAP_BYTES.load(Ordering::Acquire) == 0 {
        let _discard = ANON_DISCARDS.read();
        if FILE_MAP_BYTES.load(Ordering::Relaxed) == 0 {
            return if discard(base, end) { 0 } else { fail(ENOMEM) };
        }
    }
    let mut maps = VM_CHANGE.lock();
    let mut cursor = base;
    loop {
        let Some(copy) = maps.overlaps(cursor..end).find(FileMap::holds_file_bytes) else { break };
        if !discard(cursor, copy.base) { return fail(ENOMEM); }
        cursor = copy.base + copy.len;
        if advice == MADV_DONTNEED && matches!(copy.kind, FileMapKind::Paged(SNAPSHOT_PAGER)) {
            drop(maps);
            let Some(p) = pager(SNAPSHOT_PAGER) else { return fail(EIO) };
            if let Err(e) = p.write().discard_snapshot(copy.base..cursor) { return fail(e); }
            maps = VM_CHANGE.lock();
        }
    }
    if discard(cursor, end) { 0 } else { fail(ENOMEM) }
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn mremap(old: *mut c_void, old_len: usize, new_len: usize, flags: c_int, _new_addr: *mut c_void) -> *mut c_void {
    let (Some(old_len), Some(new_len)) = (page_len(old_len), page_len(new_len)) else {
        set_errno(EINVAL);
        return MAP_FAILED;
    };
    let Some(tail) = (old as usize).checked_add(old_len) else {
        set_errno(EINVAL);
        return MAP_FAILED;
    };
    if new_len == 0 || old as usize % page_size() != 0 {
        set_errno(EINVAL);
        return MAP_FAILED;
    }
    if flags & !(MREMAP_MAYMOVE | MREMAP_FIXED | MREMAP_DONTUNMAP) != 0 {
        set_errno(EINVAL);
        return MAP_FAILED;
    }
    if flags & (MREMAP_FIXED | MREMAP_DONTUNMAP) != 0 {
        set_errno(if flags & MREMAP_MAYMOVE == 0 { EINVAL } else { EOPNOTSUPP });
        return MAP_FAILED;
    }
    let mut maps = VM_CHANGE.lock();
    let from = old as usize..tail;
    if new_len <= old_len {
        if new_len < old_len {
            if maps.pager(old as usize + new_len..tail).is_some() {
                drop(maps);
                return if munmap_impl(old.add(new_len), old_len - new_len) == 0 { old } else { MAP_FAILED };
            }
            if !maps.reserve_edit(old as usize + new_len, tail, 0) { set_errno(ENOMEM); return MAP_FAILED; }
            if maps.overlaps_backing(old as usize + new_len, tail) { set_errno(EINVAL); return MAP_FAILED; }
            let rc = (pal().vm_unmap)(old.add(new_len) as u64, old_len - new_len);
            if rc < 0 {
                set_errno(-rc);
                return MAP_FAILED;
            }
            maps.replace(old as usize + new_len, old_len - new_len, None);
        }
        return old;
    }
    // Neither direct store mappings nor fallback file copies can be grown with anonymous pages.
    if maps.overlaps(from.clone()).next().is_some() {
        set_errno(EACCES);
        return MAP_FAILED;
    }
    let rw = PAL_PROT_READ | PAL_PROT_WRITE;
    if (pal().vm_map_anon)(tail as u64, new_len - old_len, rw, PAL_MAP_FIXED_NOREPLACE) == tail as u64 {
        return old;
    }
    if flags & MREMAP_MAYMOVE == 0 {
        set_errno(ENOMEM);
        return MAP_FAILED;
    }
    let new = (pal().vm_map_anon)(0, new_len, rw, 0);
    if new == 0 {
        set_errno(ENOMEM);
        return MAP_FAILED;
    }
    core::ptr::copy_nonoverlapping(from.start as *const u8, new as *mut u8, old_len);
    let rc = (pal().vm_unmap)(old as u64, old_len);
    if rc < 0 {
        (pal().vm_unmap)(new, new_len);
        set_errno(-rc);
        return MAP_FAILED;
    }
    new as *mut c_void
}

/// Only the kernel sees first touches and decommits, including anonymous RW
/// mappings that need no entry in the shim's file map list.
#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn mincore(addr: *mut c_void, len: usize, vec: *mut u8) -> c_int {
    let pages = len.div_ceil(page_size());
    let rc = (pal().vm_mincore)(addr as u64, len as u64, vec, pages as u64);
    if rc < 0 { fail(-rc) } else { 0 }
}

/// An anonymous file: one in RAM that has no name.
#[cfg(not(test))]
#[no_mangle]
pub unsafe extern "C" fn memfd_create(_name: *const c_char, _flags: u32) -> c_int {
    fs_store::open_anonymous()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs_store::test_env::pthread::{current_alloc_cache, flush_current_thread_cache, inject_kicks_on_hold, lock_depth, set_tls_cache_enabled, signal_hook};
    use crate::fs_store::test_env::{self, kick, TEST_SERIAL};
    use core::cell::RefCell;
    use std::collections::HashSet;
    use std::sync::atomic::AtomicBool;
    use std::sync::{mpsc, Mutex};
    use std::time::Duration;

    #[test]
    fn large_classes_reuse_resident_pages_and_zero_dirty_payloads() {
        let _serial = TEST_SERIAL.lock().unwrap();
        for page in [PAGE, 16384] {
            test_env::USE_16K.set(page == 16384);
            for class in 0..LARGE_CLASSES {
                let size = LARGE_CLASS_MIN << class;
                let len = size + page;
                let [maps, unmaps, released] = test_env::vm_counts();
                // SAFETY: only the current owner touches the payload. Each allocation
                // is returned once, before the next request or change of page size.
                unsafe {
                    let first = alloc_block(size);
                    assert!(!first.is_null());
                    assert_eq!(capacity(first), len - 2 * HEADER);
                    first.write_bytes(0xa5, size);
                    free_block(first);
                    assert_eq!(LARGE_BYTES.load(Ordering::Relaxed), 0);
                    assert_eq!(LARGE_CACHED.load(Ordering::Relaxed), len);
                    #[cfg(target_os = "linux")]
                    if page == PAGE {
                        let mut resident = vec![0; len / page];
                        let base = first.sub(2 * HEADER).cast();
                        assert_eq!(mincore(base, len, resident.as_mut_ptr()), 0);
                        assert!(resident.iter().all(|&b| b & 1 != 0), "cached pages were decommitted");
                    }
                    let second = alloc_block(size / 2 + 1);
                    assert_eq!(second, first);
                    assert_eq!(LARGE_BYTES.load(Ordering::Relaxed), len);
                    assert_eq!(LARGE_CACHED.load(Ordering::Relaxed), 0);
                    free_block(second);
                    let zeroed = alloc_block_zeroed(size);
                    assert_eq!(zeroed, first);
                    assert!(core::slice::from_raw_parts(zeroed, size).iter().all(|&b| b == 0));
                    free_block(zeroed);
                }
                assert_eq!(test_env::vm_counts(), [maps + 1, unmaps, released]);
                assert_eq!(malloc_trim(0), 1);
                assert_eq!(malloc_trim(0), 0);
                assert_eq!(test_env::vm_counts(), [maps + 1, unmaps + 1, released + 1]);
            }
        }
        test_env::USE_16K.set(false);
    }

    #[test]
    fn large_cache_budget_is_shared_across_classes() {
        let _serial = TEST_SERIAL.lock().unwrap();
        assert_eq!(large_cache_cap((4 << 30) - 1), 8 << 20);
        assert_eq!(large_cache_cap(4 << 30), 64 << 20);
        let [maps, unmaps, released] = test_env::vm_counts();
        // SAFETY: allocate all four at once, then free each exactly once.
        unsafe {
            let blocks = [LARGE_CLASS_MAX + 1, 4 << 20, 2 << 20, 2 << 20].map(|size| alloc_block_zeroed(size));
            assert!(blocks.iter().all(|p| !p.is_null()));
            for p in blocks { free_block(p); }
        }
        assert_eq!(LARGE_BYTES.load(Ordering::Relaxed), 0);
        assert_eq!(test_env::vm_counts(), [maps + 4, unmaps + 2, released + 2]);
        let kept = (6 << 20) + 2 * page_size();
        assert_eq!(LARGE_CACHED.load(Ordering::Relaxed), kept);
        assert_eq!(trim_large_cache(), kept);
        assert_eq!(LARGE_CACHED.load(Ordering::Relaxed), 0);
        assert_eq!(test_env::vm_counts(), [maps + 4, unmaps + 4, released + 4]);
    }

    #[test]
    fn large_cache_concurrent_free_reuse_and_trim() {
        let _serial = TEST_SERIAL.lock().unwrap();
        let [maps, _, released] = test_env::vm_counts();
        let start = std::sync::Barrier::new(4);
        std::thread::scope(|s| {
            for worker in 0..4 {
                let start = &start;
                s.spawn(move || {
                    start.wait();
                    for i in 0..32 {
                        let size = LARGE_CLASS_MIN << ((worker + i) % LARGE_CLASSES);
                        // SAFETY: only this thread owns the live block, including during trim.
                        unsafe {
                            let block = alloc_block(size);
                            let tag = (worker * 32 + i) as u64;
                            tag_block(block, size, tag);
                            if i % 8 == 0 { trim_large_cache(); }
                            assert!(tag_ok(block, size, tag));
                            free_block(block);
                        }
                        assert!(LARGE_CACHED.load(Ordering::Relaxed) <= large_cache_cap(pal().total_ram_bytes));
                    }
                });
            }
        });
        trim_large_cache();
        assert_eq!(LARGE_CACHED.load(Ordering::Relaxed), 0);
        assert_eq!(LARGE_BYTES.load(Ordering::Relaxed), 0);
        let [after, _, returned] = test_env::vm_counts();
        assert_eq!(after - maps, returned - released);
    }

    #[test]
    fn large_realloc_keeps_capacity_and_updates_the_recycled_class() {
        let _serial = TEST_SERIAL.lock().unwrap();
        let size = LARGE_CLASS_MIN;
        // SAFETY: the old pointer is used only after an in-place resize or a failed one.
        unsafe {
            let block = alloc_block(2 * size);
            tag_block(block, size, 42);
            let counts = test_env::vm_counts();
            assert_eq!(realloc_block(block, size + 1), block);
            assert_eq!(realloc_block(block, capacity(block)), block);
            assert!(realloc_block(block, usize::MAX).is_null());
            assert_eq!(test_env::vm_counts(), counts);
            assert_eq!(realloc_block(block, size), block);
            assert_eq!(capacity(block), size + page_size() - 2 * HEADER);
            assert_eq!(LARGE_BYTES.load(Ordering::Relaxed), size + page_size());
            assert_eq!(realloc_block(block, 2 * size), block, "the mock PAL can grow into the released suffix");
            assert_eq!(LARGE_BYTES.load(Ordering::Relaxed), 2 * size + page_size());
            assert!(tag_ok(block, size, 42));
            assert_eq!(realloc_block(block, size), block);
            free_block(block);
            let recycled = alloc_block(size);
            assert_eq!(recycled, block);
            tag_block(recycled, 64, 43);
            let small = realloc_block(recycled, 64);
            assert!(!small.is_null() && tag_ok(small, 64, 43));
            free_block(small);
        }
        assert_eq!(LARGE_BYTES.load(Ordering::Relaxed), 0);
        assert_eq!(trim_large_cache(), size + page_size());
    }

    #[test]
    fn anonymous_discard_bypasses_vm_change_after_last_file_page() {
        let _serial = TEST_SERIAL.lock().unwrap();
        test_env::install_fresh_store(64);
        let rw = (PAL_PROT_READ | PAL_PROT_WRITE) as c_int;
        // SAFETY: this test owns the mapping and replaces only its own pages.
        let base = unsafe {
            let fd = fs_store::open(c"/proc/sys/kernel/random/boot_id".as_ptr(), 0, 0);
            assert!(fd >= 0);
            let p = mmap_impl(null_mut(), 3 * PAGE, rw, 2, fd, 0);
            assert_ne!(p, MAP_FAILED);
            assert_eq!(fs_store::close(fd), 0);
            assert_eq!(FILE_MAP_BYTES.load(Ordering::Acquire), 3 * PAGE);
            let middle = p.add(PAGE);
            let flags = MAP_FIXED | MAP_ANONYMOUS;
            assert_eq!(mmap_impl(middle, PAGE, rw, flags, -1, 0), middle);
            assert_eq!(FILE_MAP_BYTES.load(Ordering::Acquire), 2 * PAGE);
            assert_eq!(mmap_impl(p, 3 * PAGE, rw, flags, -1, 0), p);
            assert_eq!(FILE_MAP_BYTES.load(Ordering::Acquire), 0);
            p as usize
        };
        let (done, result) = mpsc::channel();
        let held = VM_CHANGE.lock();
        let worker = std::thread::spawn(move || {
            done.send(madvise_impl(base as *mut _, 3 * PAGE, MADV_DONTNEED)).unwrap();
        });
        let rc = result.recv_timeout(Duration::from_secs(2));
        drop(held);
        worker.join().unwrap();
        assert_eq!(rc, Ok(0), "anonymous discard waited for VM_CHANGE");
        assert_eq!(munmap_impl(base as *mut _, 3 * PAGE), 0);
    }

    #[test]
    fn mincore_rejects_bad_ranges_and_short_vectors() {
        let _serial = TEST_SERIAL.lock().unwrap();
        let mut result = [0xa5; 2];
        for page in [PAGE, 16384] {
            test_env::USE_16K.set(page == 16384);
            for (addr, len, error) in [
                (page + 1, page, EINVAL),
                (page, page, ENOMEM),
                (usize::MAX - page + 1, page, ENOMEM),
                (page, usize::MAX, ENOMEM),
            ] {
                assert_eq!(mincore(addr as *mut _, len, result.as_mut_ptr()), -1);
                assert_eq!(test_env::last_errno(), error);
            }
            assert_eq!(mincore(page as *mut _, 1, null_mut()), -1);
            assert_eq!(test_env::last_errno(), test_env::EFAULT);
            assert_eq!((pal().vm_mincore)(page as u64, page as u64 + 1, result.as_mut_ptr(), 1), -EINVAL);
            assert_eq!(result, [0xa5; 2]);
        }
        test_env::USE_16K.set(false);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn mincore_observes_first_writes_and_discard() {
        let _serial = TEST_SERIAL.lock().unwrap();
        let page = page_size();
        let rw = (PAL_PROT_READ | PAL_PROT_WRITE) as c_int;
        // SAFETY: the three pages are exclusively owned until munmap.
        let base = unsafe { mmap_impl(null_mut(), 3 * page, rw, MAP_ANONYMOUS, -1, 0) };
        assert_ne!(base, MAP_FAILED);
        assert_eq!(mincore(base, page, 1 as *mut _), -1);
        assert_eq!(test_env::last_errno(), test_env::EFAULT);
        let mut result = [0xa5; 4];
        let mut check = |expected| {
            assert_eq!(mincore(base, 2 * page + 1, result.as_mut_ptr()), 0);
            assert_eq!(result, expected);
        };
        check([0, 0, 0, 0xa5]);
        unsafe {
            base.cast::<u8>().write_volatile(0);
            base.cast::<u8>().add(2 * page).write_volatile(42);
        }
        check([1, 0, 1, 0xa5]);
        assert_eq!(madvise_impl(base, page, MADV_DONTNEED), 0);
        check([0, 0, 1, 0xa5]);
        assert_eq!(madvise_impl(base, 3 * page, MADV_DONTNEED), 0);
        check([0, 0, 0, 0xa5]);
        assert_eq!(munmap_impl(base, 3 * page), 0);
        assert_eq!(mincore(base, page, result.as_mut_ptr()), -1);
        assert_eq!(test_env::last_errno(), ENOMEM);
    }

    #[test]
    fn raw_map_list_grows_and_releases_pal_storage() {
        let _serial = TEST_SERIAL.lock().unwrap();
        clear_file_maps_for_test();
        let [before, _, released] = test_env::vm_counts();
        let len = 1201 * PAGE;
        let base = unsafe { mmap_impl(null_mut(), len, 0, MAP_ANONYMOUS, -1, 0) };
        assert_ne!(base, MAP_FAILED);
        let rw = (PAL_PROT_READ | PAL_PROT_WRITE) as c_int;
        for i in (1..1201).step_by(2) {
            assert_eq!(mprotect(unsafe { base.add(i * PAGE) }, PAGE, rw), 0);
        }
        {
            let maps = VM_CHANGE.lock();
            assert_eq!(maps.len, 601);
            assert!(maps.entries().iter().enumerate().all(|(i, m)| m.base == base as usize + 2 * i * PAGE && m.len == PAGE && m.prot == 0));
        }
        let allocations = test_env::vm_counts()[0] - before;
        assert!(allocations > 2, "both the data and multiple metadata mappings were allocated");
        assert_eq!(mprotect(base, len, rw), 0);
        assert!(VM_CHANGE.lock().entries().is_empty());
        assert_eq!(madvise_impl(base, len, MADV_DONTNEED), 0);
        assert_eq!(munmap_impl(base, len), 0);
        clear_file_maps_for_test();
        assert_eq!(test_env::vm_counts()[2] - released, allocations);
    }

    /// The largest request a class serves.
    fn user_size(class: usize) -> usize {
        class_size(class) - HEADER
    }

    fn locks() -> usize {
        GLOBAL_FREE_LOCKS.load(Ordering::Relaxed)
    }

    fn carved(class: usize) -> usize {
        CARVED_PER_CLASS[class].load(Ordering::Relaxed)
    }

    /// How many blocks the calling thread's magazine for `class` holds, checked against its list.
    fn bin_count(class: usize) -> u16 {
        let cache = current_alloc_cache().unwrap();
        unsafe {
            let bin = addr_of_mut!((*cache).bins[class]);
            let (mut at, mut len) = ((*bin).head, 0);
            while !at.is_null() {
                assert!(len < TLS_MAG_MAX as usize, "cycle or excess block in magazine {class}");
                assert_eq!(header(at), class as u64, "a block in magazine {class} has another class's header");
                len += 1;
                at = (at as *mut *mut u8).read();
            }
            assert_eq!((*bin).count as usize, len, "magazine {class}: its count and its list disagree");
            (*bin).count
        }
    }

    fn cached_total() -> usize {
        (0..TLS_CACHE_CLASSES).map(|class| bin_count(class) as usize).sum()
    }

    /// The calling thread's end: its magazines give back exactly what they held, are off and
    /// empty, and a second flush gives back nothing.
    unsafe fn flush_and_check() {
        let cached = cached_total();
        assert_eq!(flush_current_thread_cache(), cached, "the flush gives back exactly the cached blocks");
        let cache = current_alloc_cache().unwrap();
        assert!(!(*cache).enabled, "the flush turns the magazines off");
        assert!((*cache).bins.iter().all(|bin| bin.head.is_null() && bin.count == 0), "the flush empties every magazine");
        assert_eq!(flush_current_thread_cache(), 0, "a second flush gives back nothing");
    }

    /// Every block ever cut for a class is on the class's list, once: none leaked, none still
    /// cached, no list cut short or looped.
    fn assert_zero_leaks_all_classes() {
        for class in 0..CLASSES {
            let expected = carved(class);
            let list = FREE[class].lock();
            let (mut at, mut seen) = (list.0, 0);
            while !at.is_null() {
                assert!(seen < expected, "cycle or excess block in FREE[{class}]");
                assert_eq!(unsafe { header(at) }, class as u64, "a block on FREE[{class}] has another class's header");
                seen += 1;
                at = unsafe { (at as *mut *mut u8).read() };
            }
            drop(list);
            assert_eq!(seen, expected, "FREE[{class}] lacks blocks: leaked, or left in a magazine");
        }
    }

    /// Marks the first and the last word of a block of `size` (at least 16) bytes.
    unsafe fn tag_block(block: *mut u8, size: usize, tag: u64) {
        assert!(!block.is_null() && block as usize % GRAIN == 0, "a block is null or misaligned");
        (block as *mut u64).write(tag);
        (block.add((size - 8) & !7) as *mut u64).write(!tag);
    }

    unsafe fn tag_ok(block: *mut u8, size: usize, tag: u64) -> bool {
        (block as *const u64).read() == tag && (block.add((size - 8) & !7) as *const u64).read() == !tag
    }

    /// Takes a class's whole list off, so the next refill cuts a run from the chunk.
    fn take_list(class: usize) -> *mut u8 {
        core::mem::replace(&mut FREE[class].lock().0, null_mut())
    }

    /// Puts a list `take_list` took back.
    unsafe fn put_list(class: usize, head: *mut u8) {
        if !head.is_null() {
            let mut tail = head;
            while !(tail as *mut *mut u8).read().is_null() {
                tail = (tail as *mut *mut u8).read();
            }
            let mut list = FREE[class].lock();
            (tail as *mut *mut u8).write(list.0);
            list.0 = head;
        }
    }

    static CHUNKS_PROBES: AtomicUsize = AtomicUsize::new(0);
    static CHUNKS_HELD: AtomicUsize = AtomicUsize::new(0);
    static INSTALL_AT: AtomicUsize = AtomicUsize::new(0);
    static INSTALL_END: AtomicUsize = AtomicUsize::new(0);

    /// A `vm_map_anon` / `vm_unmap` hook: locks CHUNKS from another thread, as a concurrent
    /// allocator would, and puts the chunk `INSTALL_AT..INSTALL_END` in when one is set. A lock
    /// that stays taken counts in `CHUNKS_HELD`: the caller held it across the kernel call.
    fn probe_chunks() {
        CHUNKS_PROBES.fetch_add(1, Ordering::Relaxed);
        let (done, took) = mpsc::channel();
        let other = std::thread::spawn(move || {
            let mut chunk = CHUNKS.lock();
            let (at, end) = (INSTALL_AT.swap(0, Ordering::Relaxed), INSTALL_END.swap(0, Ordering::Relaxed));
            if end != 0 {
                *chunk = Chunk { at, end };
            }
            drop(chunk);
            let _ = done.send(());
        });
        match took.recv_timeout(Duration::from_secs(10)) {
            Ok(()) => other.join().unwrap(),
            Err(_) => {
                CHUNKS_HELD.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// `carve` maps a chunk with CHUNKS free, and a mapping that another thread's chunk beat
    /// goes back, CHUNKS free again, while that chunk is cut instead.
    fn check_carve_maps_and_unmaps_unlocked() {
        CHUNKS_PROBES.store(0, Ordering::Relaxed);
        CHUNKS_HELD.store(0, Ordering::Relaxed);
        // An exhausted chunk (what was left of the old one goes unused, as it would).
        *CHUNKS.lock() = Chunk { at: 0, end: 0 };
        let _hooks = test_env::set_vm_hooks(Some(probe_chunks), Some(probe_chunks));
        let (chunk_bytes, [maps, unmaps, released]) = (CHUNK_BYTES.load(Ordering::Relaxed), test_env::vm_counts());

        let (first, count) = carve(64, 1);
        assert_eq!(count, 1);
        assert_eq!(test_env::vm_counts(), [maps + 1, unmaps, released], "an exhausted chunk maps one new chunk");
        assert_eq!(CHUNK_BYTES.load(Ordering::Relaxed) - chunk_bytes, CHUNK);
        let fresh = {
            let chunk = CHUNKS.lock();
            (chunk.at, chunk.end)
        };
        assert_eq!((first % GRAIN, fresh.0, fresh.1), (0, first + 64, first - GRAIN + CHUNK), "the new chunk is put in and cut");

        // Another thread puts a chunk in while this one maps: that one is cut.
        *CHUNKS.lock() = Chunk { at: 0, end: 0 };
        INSTALL_AT.store(fresh.0, Ordering::Relaxed);
        INSTALL_END.store(fresh.1, Ordering::Relaxed);
        assert_eq!(carve(64, 1), (fresh.0, 1), "the chunk the other thread put in is cut");
        assert_eq!(test_env::vm_counts(), [maps + 2, unmaps + 1, released + 1], "the redundant mapping is given back whole");
        assert_eq!(CHUNK_BYTES.load(Ordering::Relaxed) - chunk_bytes, CHUNK, "a redundant mapping is not counted");
        assert_eq!(CHUNKS_PROBES.load(Ordering::Relaxed), 3);
        assert_eq!(CHUNKS_HELD.load(Ordering::Relaxed), 0, "CHUNKS was held across vm_map_anon or vm_unmap");
    }

    #[test]
    fn test_tls_magazine_fastpath_batch_refill_and_flush() {
        let _serial = TEST_SERIAL.lock().unwrap();
        const CLASS: usize = 9; // 224-byte blocks
        let size = user_size(CLASS);
        unsafe {
            // At least 64 blocks on FREE[CLASS], whatever ran before: the magazines are off.
            let primed: Vec<_> = (0..64).map(|_| alloc_block(size)).collect();
            primed.iter().for_each(|&block| free_block(block));
            assert_eq!(cached_total(), 0);

            set_tls_cache_enabled(true);
            let mut live = Vec::new();
            for round in 0..2 {
                let before = locks();
                live.push(alloc_block(size));
                assert_eq!(locks() - before, 1, "an empty magazine refills under one lock (round {round})");
                assert_eq!(bin_count(CLASS), TLS_MAG_BATCH - 1);
                let before = locks();
                live.extend((1..TLS_MAG_BATCH).map(|_| alloc_block(size)));
                assert_eq!(locks(), before, "allocations from the magazine take no lock (round {round})");
                assert_eq!(bin_count(CLASS), 0);
            }
            assert_eq!(live.iter().collect::<HashSet<_>>().len(), TLS_MAG_MAX as usize, "every block is handed out once");
            let before = locks();
            live[..TLS_MAG_MAX as usize - 1].iter().for_each(|&block| free_block(block));
            assert_eq!(locks(), before, "frees into the magazine take no lock");
            assert_eq!(bin_count(CLASS), TLS_MAG_MAX - 1);
            free_block(live[TLS_MAG_MAX as usize - 1]);
            assert_eq!(locks() - before, 1, "a full magazine gives a batch back under one lock");
            assert_eq!(bin_count(CLASS), TLS_MAG_MAX - TLS_MAG_BATCH);
            live.clear();

            let before = locks();
            for _ in 0..1000 {
                live.extend((0..TLS_MAG_BATCH).map(|_| alloc_block(size)));
                live.drain(..).for_each(|block| free_block(block));
            }
            assert_eq!(locks(), before, "alternating bursts of a batch never take the class's lock");
            assert_eq!(cached_total(), (TLS_MAG_MAX - TLS_MAG_BATCH) as usize);

            // Classes past the magazines, and large blocks, go to the lists and the kernel.
            for size in [16 << 10, 64 << 10] {
                assert!(class_of((size + HEADER + GRAIN - 1) & !(GRAIN - 1)).0 >= TLS_CACHE_CLASSES);
                let block = alloc_block(size);
                tag_block(block, size, 7);
                let before = locks();
                free_block(block);
                assert_eq!(locks() - before, 1, "a {size}-byte block goes straight back to its class's list");
            }
            let [maps, unmaps, released] = test_env::vm_counts();
            free_block(alloc_block(SMALL_MAX));
            assert_eq!(test_env::vm_counts(), [maps + 1, unmaps, released], "the first large class stays mapped");
            assert_eq!(trim_large_cache(), LARGE_CLASS_MIN + page_size());
            assert_eq!(test_env::vm_counts(), [maps + 1, unmaps + 1, released + 1], "a large block is a mapping of its own");
            assert_eq!(cached_total(), (TLS_MAG_MAX - TLS_MAG_BATCH) as usize, "no magazine took a block past the cached classes");
            assert_eq!(flush_current_thread_cache(), (TLS_MAG_MAX - TLS_MAG_BATCH) as usize);
            assert_eq!(flush_current_thread_cache(), 0);
        }

        check_carve_maps_and_unmaps_unlocked();

        // Refills that cut runs off the (fresh) chunk: of 2048 blocks (class 0), of 6 (class
        // 31, fewer than a batch) and of 1 (the chunk's last room).
        unsafe {
            let aside = [take_list(0), take_list(31)];
            set_tls_cache_enabled(true);
            let at = CHUNKS.lock().at;
            let end = core::mem::replace(&mut CHUNKS.lock().end, at + class_size(31));
            let (before, carved_31) = (locks(), carved(31));
            let last = alloc_block(user_size(31));
            assert_eq!(last as usize, at, "the chunk's last room is cut");
            assert_eq!((locks() - before, carved(31) - carved_31, bin_count(31)), (1, 1, 0), "a run of one leaves the magazine empty");
            CHUNKS.lock().end = end;
            let (before, carved_31) = (locks(), carved(31));
            let block = alloc_block(user_size(31));
            assert_eq!((locks() - before, carved(31) - carved_31, bin_count(31)), (1, 6, 5), "a run of 6 leaves the magazine 5");
            free_block(last);
            free_block(block);

            let (before, carved_0) = (locks(), carved(0));
            let block = alloc_block(1);
            assert_eq!(carved(0) - carved_0, REFILL / class_size(0));
            assert_eq!((locks() - before, bin_count(0)), (2, TLS_MAG_BATCH - 1), "a run of 2048 fills a batch and puts the rest on the list");
            free_block(block);
            assert_eq!(flush_current_thread_cache(), 7 + TLS_MAG_BATCH as usize);
            put_list(0, aside[0]);
            put_list(31, aside[1]);
        }
        assert_zero_leaks_all_classes();
    }

    /// A thread that leaves `1..32` blocks in each of its magazines, through refills and
    /// spills, and then ends.
    unsafe fn leave_varied_magazines_and_exit(thread: usize) {
        set_tls_cache_enabled(true);
        let mut kept = Vec::new();
        let mut expected = 0;
        for class in 0..TLS_CACHE_CLASSES {
            let size = user_size(class);
            let blocks: Vec<_> = (0..40u64)
                .map(|i| {
                    let (block, tag) = (alloc_block(size), (thread as u64) << 32 | (class as u64) << 16 | i);
                    tag_block(block, size, tag);
                    (block, tag)
                })
                .collect();
            for (block, tag) in blocks {
                assert!(tag_ok(block, size, tag), "thread {thread}: a class {class} block was written by someone else");
                free_block(block);
            }
            let target = 1 + (thread * 7 + class * 5) % (TLS_MAG_MAX as usize - 1);
            let have = bin_count(class) as usize;
            if have > target {
                kept.extend((target..have).map(|_| (alloc_block(size), size)));
            } else {
                set_tls_cache_enabled(false);
                let extra: Vec<_> = (have..target).map(|_| alloc_block(size)).collect();
                set_tls_cache_enabled(true);
                extra.into_iter().for_each(|block| free_block(block));
            }
            assert_eq!(bin_count(class) as usize, target);
            expected += target;
        }
        assert_eq!(cached_total(), expected);
        flush_and_check();
        // What the thread frees and allocates after its end goes to the lists.
        kept.into_iter().for_each(|(block, _)| free_block(block));
        free_block(alloc_block(user_size(3)));
        assert_eq!(cached_total(), 0, "the magazines stay off after the flush");
        assert_eq!(flush_current_thread_cache(), 0);
    }

    #[test]
    fn test_tls_magazine_thread_exit_drain_zero_leak() {
        let _serial = TEST_SERIAL.lock().unwrap();
        std::thread::scope(|s| {
            for thread in 0..8 {
                s.spawn(move || unsafe { leave_varied_magazines_and_exit(thread) });
            }
        });
        assert_zero_leaks_all_classes();
    }

    struct Rng(u64);

    impl Rng {
        fn below(&mut self, n: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % n as u64) as usize
        }
    }

    /// The classes of requests from 16 B to 4 KiB.
    const STRESS_CLASSES: usize = 28;

    /// A request of a class picked uniformly from `STRESS_CLASSES`, of 16 or more bytes.
    fn stress_size(rng: &mut Rng) -> usize {
        user_size(rng.below(STRESS_CLASSES)) - rng.below(8)
    }

    /// `pairs` allocations and frees: a random mix over up to 64 live blocks, with bursts of
    /// 40 of one class.
    unsafe fn churn(thread: usize, pairs: usize) {
        set_tls_cache_enabled(true);
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15 ^ (thread as u64 + 1) << 40);
        let mut live: Vec<(*mut u8, usize, u64)> = Vec::with_capacity(64);
        let (mut allocs, mut step) = (0, 0u64);
        let alloc = |size: usize, allocs: &mut usize| {
            let tag = (thread as u64) << 48 | *allocs as u64;
            let block = alloc_block(size);
            tag_block(block, size, tag);
            *allocs += 1;
            (block, size, tag)
        };
        let free = |(block, size, tag): (*mut u8, usize, u64)| {
            assert!(tag_ok(block, size, tag), "thread {thread}: a live block was written by someone else");
            free_block(block);
        };
        while allocs < pairs {
            step += 1;
            if step % 997 == 0 && pairs - allocs >= 40 {
                let size = stress_size(&mut rng);
                let burst: Vec<_> = (0..40).map(|_| alloc(size, &mut allocs)).collect();
                burst.into_iter().for_each(free);
            } else if live.len() < 64 && (live.is_empty() || rng.below(2) == 0) {
                let size = stress_size(&mut rng);
                live.push(alloc(size, &mut allocs));
            } else {
                let at = rng.below(live.len());
                free(live.swap_remove(at));
            }
        }
        live.into_iter().for_each(free);
        flush_and_check();
    }

    type Batch = Vec<(usize, usize, u64)>;

    unsafe fn produce(producer: usize, count: usize, to: mpsc::SyncSender<Batch>) -> usize {
        set_tls_cache_enabled(true);
        let mut rng = Rng(0xD1B5_4A32_D192_ED03 ^ (producer as u64 + 1) << 40);
        let mut batch = Batch::with_capacity(64);
        for i in 0..count {
            let size = stress_size(&mut rng);
            let (block, tag) = (alloc_block(size), (producer as u64 + 100) << 48 | i as u64);
            tag_block(block, size, tag);
            batch.push((block as usize, size, tag));
            if batch.len() == 64 || i + 1 == count {
                to.send(core::mem::replace(&mut batch, Batch::with_capacity(64))).unwrap();
            }
        }
        flush_and_check();
        count
    }

    unsafe fn consume(from: &Mutex<mpsc::Receiver<Batch>>) -> usize {
        set_tls_cache_enabled(true);
        let mut freed = 0;
        loop {
            let Ok(batch) = from.lock().unwrap().recv() else { break };
            for (block, size, tag) in batch {
                assert!(tag_ok(block as *mut u8, size, tag), "a block crossing threads was written by someone else");
                free_block(block as *mut u8);
                freed += 1;
            }
        }
        flush_and_check();
        freed
    }

    #[test]
    fn test_tls_magazine_alloc_no_global_contention() {
        let _serial = TEST_SERIAL.lock().unwrap();
        const THREADS: usize = 8;
        const PAIRS: usize = 100_000;
        const PRODUCERS: usize = 4;
        const PER_PRODUCER: usize = 50_000;
        // The steady state, not a cold heap's carving: enough blocks of every class on the lists
        // for what is in flight, put there with the magazines off.
        unsafe {
            for class in 0..STRESS_CLASSES {
                let blocks: Vec<_> = (0..512).map(|_| alloc_block(user_size(class))).collect();
                blocks.into_iter().for_each(|block| free_block(block));
            }
        }

        // Phase A: every thread allocates and frees its own blocks.
        let start = locks();
        std::thread::scope(|s| {
            for thread in 0..THREADS {
                s.spawn(move || unsafe { churn(thread, PAIRS) });
            }
        });
        let phase_a = locks() - start;

        // Phase B: what producers allocate, consumers free.
        let start = locks();
        let (to, from) = mpsc::sync_channel::<Batch>(24);
        let from = Mutex::new(from);
        let (produced, consumed) = std::thread::scope(|s| {
            let producers: Vec<_> = (0..PRODUCERS).map(|p| (p, to.clone())).map(|(p, to)| s.spawn(move || unsafe { produce(p, PER_PRODUCER, to) })).collect();
            drop(to);
            let consumers: Vec<_> = (0..PRODUCERS).map(|_| s.spawn(|| unsafe { consume(&from) })).collect();
            let sum = |threads: Vec<std::thread::ScopedJoinHandle<'_, usize>>| threads.into_iter().map(|t| t.join().unwrap()).sum::<usize>();
            (sum(producers), sum(consumers))
        });
        let phase_b = locks() - start;
        assert_eq!((produced, consumed), (PRODUCERS * PER_PRODUCER, PRODUCERS * PER_PRODUCER));

        // Without magazines, every allocation and every free takes its class's lock.
        let total = THREADS * PAIRS + PRODUCERS * PER_PRODUCER;
        assert_eq!(total, 1_000_000);
        assert!(15 * (phase_a + phase_b) <= 2 * total, "{} lock acquisitions for {total} allocations and frees", phase_a + phase_b);
        assert!(15 * phase_b <= 2 * PRODUCERS * PER_PRODUCER, "{phase_b} lock acquisitions for {} cross-thread allocations and frees", PRODUCERS * PER_PRODUCER);
        assert_zero_leaks_all_classes();
    }

    static HANDLER_CALLS: AtomicUsize = AtomicUsize::new(0);
    static HANDLER_AT_DEPTH: AtomicUsize = AtomicUsize::new(0);
    static HANDLER_CORRUPT: AtomicUsize = AtomicUsize::new(0);
    /// The class the interrupted code is working on.
    static WORKER_CLASS: AtomicUsize = AtomicUsize::new(0);

    std::thread_local! {
        /// Blocks a handler keeps until its next call. Taking and giving back the same number
        /// leaves a magazine on the batch-sized steps refills and spills move it by; these
        /// move it off them, so a refill the handler interrupts can find its magazine too full.
        static HANDLER_HELD: RefCell<Vec<(*mut u8, usize, u64)>> = const { RefCell::new(Vec::new()) };
    }

    /// Frees what the handler kept, its tags checked.
    unsafe fn free_handler_held() {
        loop {
            let held = HANDLER_HELD.with(RefCell::take);
            if held.is_empty() {
                return;
            }
            for (block, size, tag) in held {
                if !tag_ok(block, size, tag) {
                    HANDLER_CORRUPT.fetch_add(1, Ordering::Relaxed);
                }
                free_block(block);
            }
        }
    }

    /// A signal handler that allocates: frees what its last call kept, then takes 1 to 40
    /// tagged blocks of the class the interrupted code is in the middle of (its magazine, its
    /// refill, its spill) and frees all but up to 4 of them.
    fn allocating_handler() {
        if lock_depth() != 0 {
            HANDLER_AT_DEPTH.fetch_add(1, Ordering::Relaxed);
        }
        let call = HANDLER_CALLS.fetch_add(1, Ordering::Relaxed);
        let size = user_size(WORKER_CLASS.load(Ordering::Relaxed));
        unsafe {
            free_handler_held();
            let blocks: Vec<(*mut u8, usize, u64)> = (0..1 + call as u64 % 40)
                .map(|i| {
                    let (block, tag) = (alloc_block(size), (call as u64) << 8 | i | 1 << 62);
                    tag_block(block, size, tag);
                    (block, size, tag)
                })
                .collect();
            let mut keep = Vec::new();
            for (i, (block, size, tag)) in blocks.into_iter().enumerate() {
                if !tag_ok(block, size, tag) {
                    HANDLER_CORRUPT.fetch_add(1, Ordering::Relaxed);
                }
                if i < call % 5 {
                    keep.push((block, size, tag));
                } else {
                    free_block(block);
                }
            }
            HANDLER_HELD.with(|held| held.borrow_mut().extend(keep));
        }
    }

    const INJECTED_KICKS: usize = 1_500;
    const RAISED_SIGNALS: usize = 300;

    /// Alloc and free bursts over every cached class (magazine hits, refills, spills), with
    /// kicks arriving mid-hold and signals raised from another thread, then the thread's end
    /// with a kick arriving in its flush. How many blocks it found written by someone else.
    unsafe fn signalled_worker(raiser_done: &AtomicBool) -> usize {
        set_tls_cache_enabled(true);
        let _hook = signal_hook(allocating_handler, INJECTED_KICKS);
        let mut corrupt = 0;
        let mut round = 0;
        while round < 4 || !raiser_done.load(Ordering::Acquire) {
            for class in 0..TLS_CACHE_CLASSES {
                WORKER_CLASS.store(class, Ordering::Relaxed);
                let size = user_size(class);
                let burst = 1 + (round * 13 + class * 7) % 48;
                let blocks: Vec<_> = (0..burst as u64)
                    .map(|i| {
                        let (block, tag) = (alloc_block(size), (round as u64) << 32 | (class as u64) << 16 | i);
                        tag_block(block, size, tag);
                        (block, tag)
                    })
                    .collect();
                for (block, tag) in blocks {
                    corrupt += usize::from(!tag_ok(block, size, tag));
                    free_block(block);
                }
            }
            // What was raised meanwhile is taken at the next kick.
            inject_kicks_on_hold(1);
            round += 1;
        }
        inject_kicks_on_hold(1);
        free_block(alloc_block(16));
        free_handler_held();
        inject_kicks_on_hold(1);
        flush_and_check();
        // What the handler kept from the flush goes to the lists.
        free_handler_held();
        assert_eq!(cached_total(), 0);
        corrupt
    }

    #[test]
    fn test_tls_magazine_signal_reentrancy_safe() {
        let _serial = TEST_SERIAL.lock().unwrap();
        for counter in [&HANDLER_CALLS, &HANDLER_AT_DEPTH, &HANDLER_CORRUPT] {
            counter.store(0, Ordering::Relaxed);
        }
        let (delivered, stash_returned) = (test_env::signals_delivered(), STASH_RETURNED.load(Ordering::Relaxed));
        let raiser_done = &AtomicBool::new(false);
        let corrupt = std::thread::scope(|s| {
            let worker = s.spawn(|| unsafe { signalled_worker(raiser_done) });
            let target = worker.thread().id();
            s.spawn(move || {
                for _ in 0..RAISED_SIGNALS {
                    kick(target);
                    std::thread::yield_now();
                }
                raiser_done.store(true, Ordering::Release);
            });
            worker.join().unwrap()
        });
        assert!(HANDLER_CALLS.load(Ordering::Relaxed) >= 1_000, "{} handlers ran", HANDLER_CALLS.load(Ordering::Relaxed));
        assert_eq!(HANDLER_AT_DEPTH.load(Ordering::Relaxed), 0, "a handler ran while a lock or a magazine was held");
        assert_eq!(test_env::signals_delivered() - delivered, RAISED_SIGNALS, "every raised signal had its handler run");
        assert_eq!((corrupt, HANDLER_CORRUPT.load(Ordering::Relaxed)), (0, 0), "a live block was written by someone else");
        assert!(STASH_RETURNED.load(Ordering::Relaxed) > stash_returned, "no handler refilled a magazine in the middle of its refill");
        assert_zero_leaks_all_classes();
    }
}
