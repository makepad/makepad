//! `malloc` and `mmap` on the kernel's demand-paged mappings.
//!
//! The kernel's own heap is sized for the kernel; a compiler's allocations go here instead.
//!
//! Small blocks come in size classes (sixteen bytes apart up to 128, then four per doubling
//! up to 128 KiB), cut from 32 MiB chunks of anonymous memory that get frames as they are
//! touched; a freed block goes on its class's list. A larger block is a mapping of its own,
//! unmapped when it is freed, so big buffers give their memory back. Eight bytes before each
//! block say which of the two it is: `class` in the low byte, or `LARGE` with the mapping's
//! length above it, or `SHIFTED` with the distance back to the block an over-aligned pointer
//! was cut from.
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
#[cfg(not(test))]
use crate::{fail, EACCES, ENOMEM, ENOSYS};
#[cfg(test)]
use fs_store::test_env::{fail, EACCES, ENOMEM};
use alloc::vec::Vec;
#[cfg(not(test))]
use core::ffi::c_char;
use core::ffi::{c_int, c_void};
use core::ops::Range;
use core::ptr::{addr_of_mut, null_mut};
use core::sync::atomic::{AtomicUsize, Ordering};
use makepad_os_core::abi::{PAL_MAP_DECOMMIT, PAL_MAP_FIXED, PAL_MAP_FIXED_NOREPLACE};
use makepad_os_core::abi::{PAL_PROT_READ, PAL_PROT_WRITE};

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
/// Bytes of chunks mapped, and bytes of large blocks mapped now (`mallinfo2`).
static CHUNK_BYTES: AtomicUsize = AtomicUsize::new(0);
static LARGE_BYTES: AtomicUsize = AtomicUsize::new(0);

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
    (pal().vm_map_anon)(0, len, PAL_PROT_READ | PAL_PROT_WRITE, 0) as usize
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

unsafe fn alloc_large(size: usize) -> *mut u8 {
    let Some(len) = size.checked_add(2 * HEADER).and_then(page_len) else { return core::ptr::null_mut() };
    let base = map_anon(len);
    if base == 0 {
        return core::ptr::null_mut();
    }
    LARGE_BYTES.fetch_add(len, Ordering::Relaxed);
    ((base + HEADER) as *mut u64).write((len as u64) << 8 | TAG_LARGE);
    (base + 2 * HEADER) as *mut u8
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
#[cfg(not(test))]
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
        alloc_large(size)
    }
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
        let len = (head >> 8) as usize;
        LARGE_BYTES.fetch_sub(len, Ordering::Relaxed);
        (pal().vm_unmap)(block as u64 - 2 * HEADER as u64, len);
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
    let block = malloc(total);
    // A large block is a fresh mapping: zero already.
    if !block.is_null() && total <= SMALL_MAX - HEADER {
        crate::mem::memset(block, 0, total);
    }
    block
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
    let (block, shift) = unshift(old as *mut u8);
    let head = header(block);
    let room = capacity(block) - shift;
    if head & 0xFF == TAG_LARGE {
        let len = (head >> 8) as usize;
        let Some(want) = size.checked_add(shift).and_then(|n| n.checked_add(2 * HEADER)).and_then(page_len) else { return null_mut() };
        let base = block as usize - 2 * HEADER;
        if want == len {
            return old;
        }
        if want < len && size > SMALL_MAX - HEADER {
            // The tail's pages go back.
            if (pal().vm_unmap)((base + want) as u64, len - want) == 0 {
                ((base + HEADER) as *mut u64).write((want as u64) << 8 | TAG_LARGE);
                LARGE_BYTES.fetch_sub(len - want, Ordering::Relaxed);
            }
            return old;
        }
        if want > len {
            // Grow in place when the addresses behind the mapping are free.
            let grown = (pal().vm_map_anon)((base + len) as u64, want - len, PAL_PROT_READ | PAL_PROT_WRITE, PAL_MAP_FIXED_NOREPLACE);
            if grown as usize == base + len {
                ((base + HEADER) as *mut u64).write((want as u64) << 8 | TAG_LARGE);
                LARGE_BYTES.fetch_add(want - len, Ordering::Relaxed);
                return old;
            }
        }
    } else if size <= room && (size >= room / 2 || room <= 2 * LINEAR_MAX) {
        return old;
    }
    let new = malloc(size);
    if !new.is_null() {
        crate::mem::memcpy(new, old, size.min(room));
        free(old);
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

/// What is mapped for small blocks (`arena`, counted as in use: free lists are not walked)
/// and for large ones (`hblkhd`).
#[cfg(not(test))]
#[no_mangle]
pub extern "C" fn mallinfo2() -> Mallinfo2 {
    let (arena, large) = (CHUNK_BYTES.load(Ordering::Relaxed), LARGE_BYTES.load(Ordering::Relaxed));
    Mallinfo2 { arena, ordblks: 0, smblks: 0, hblks: 0, hblkhd: large, usmblks: 0, fsmblks: 0, uordblks: arena, fordblks: 0, keepcost: 0 }
}

/// Nothing to trim: large blocks are unmapped when they are freed.
#[cfg(not(test))]
#[no_mangle]
pub extern "C" fn malloc_trim(_pad: usize) -> c_int {
    0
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
enum FileMapKind { Copy, DirectStore, AnonNonRw }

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
        self.splice(start..end, entry.as_slice());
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

#[cfg(test)]
pub(crate) fn clear_file_maps_for_test() { *VM_CHANGE.lock() = RawMapList::new(); }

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
    if prot & PAL_PROT_WRITE != 0 && prot & makepad_os_core::abi::PAL_PROT_EXEC != 0 {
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
        if prot == PAL_PROT_READ {
            let mut maps = VM_CHANGE.lock();
            if !prepare(&mut maps, true) || (fixed && maps.overlaps_backing(addr as usize, end)) {
                set_errno(ENOMEM);
                return MAP_FAILED;
            }
            if let Some(va) = file.map_lazy(offset as u64, len, pal_flags, addr as u64) {
                let m = FileMap { base: va as usize, len: rounded, kind: FileMapKind::DirectStore, prot };
                maps.replace(m.base, rounded, Some(m));
                return va as *mut c_void;
            }
        }
    }
    // A mounted file may call back into the shim. Stage before locking or replacing
    // the destination. Snapshot reads also populate the last partial page up to EOF.
    struct Staging { bytes: Vec<u8>, secret: bool }
    impl Drop for Staging {
        fn drop(&mut self) {
            if self.secret { makepad_os_core::aead::wipe_bytes(&mut self.bytes); }
        }
    }
    let staging = if let Some(file) = &file {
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
    let kind = if staging.is_some() { Some(FileMapKind::Copy) }
        else if prot != (PAL_PROT_READ | PAL_PROT_WRITE) { Some(FileMapKind::AnonNonRw) } else { None };
    if !prepare(&mut maps, kind.is_some()) || (fixed && maps.overlaps_backing(addr as usize, end)) {
        set_errno(ENOMEM);
        return MAP_FAILED;
    }
    let base = if let Some(staging) = &staging {
        // A snapshot can supply file bytes past len within the same last page.
        let len = len.max(staging.bytes.len());
        (pal().vm_map_copy)(addr as u64, len, prot, pal_flags, staging.bytes.as_ptr(), staging.bytes.len())
    } else { (pal().vm_map_anon)(addr as u64, len, prot, pal_flags) };
    if base == 0 {
        set_errno(if pal_flags == PAL_MAP_FIXED_NOREPLACE { EEXIST } else { ENOMEM });
        return MAP_FAILED;
    }
    if fixed || kind.is_some() {
        maps.replace(base as usize, rounded, kind.map(|kind| FileMap { base: base as usize, len: rounded, kind, prot }));
    }
    if let Some(staging) = &staging { fs_store::note_fallback_mmap_copy(staging.bytes.len()); }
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
    let Some(end) = page_len(len).and_then(|n| base.checked_add(n)) else { return fail(EINVAL) };
    let mut maps = VM_CHANGE.lock();
    let prot = prot as u32 & 7;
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
    let maps = VM_CHANGE.lock();
    let mut cursor = base;
    let discard = |start, stop| start >= stop ||
        (pal().vm_map_anon)(start as u64, stop - start, 0, PAL_MAP_FIXED | PAL_MAP_DECOMMIT) != 0;
    for copy in maps.overlaps(base..end).filter(|m| m.kind == FileMapKind::Copy) {
        if !discard(cursor, copy.base) { return fail(ENOMEM); }
        cursor = copy.base + copy.len;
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

/// Which pages have frames is the kernel's knowledge; no call asks it yet.
#[cfg(not(test))]
#[no_mangle]
pub extern "C" fn mincore(_addr: *mut c_void, _len: usize, _vec: *mut u8) -> c_int {
    fail(ENOSYS)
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
