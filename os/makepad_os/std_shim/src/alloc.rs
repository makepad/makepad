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

use crate::{fail, fs_store, pal, set_errno, status, Lock, EEXIST, EINVAL, ENOMEM, ENOSYS};
use core::ffi::{c_char, c_int, c_void};
use core::sync::atomic::{AtomicUsize, Ordering};
use makepad_os_core::abi::{PAL_MAP_DECOMMIT, PAL_MAP_FIXED, PAL_MAP_FIXED_NOREPLACE, PAL_PROT_READ, PAL_PROT_WRITE};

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

fn map_anon(len: usize) -> usize {
    (pal().vm_map_anon)(0, len, PAL_PROT_READ | PAL_PROT_WRITE, 0) as usize
}

/// Cuts `count` blocks of `size` bytes off the chunk; the first block's start, or 0.
fn carve(size: usize, count: usize) -> (usize, usize) {
    let mut chunk = CHUNKS.lock();
    let mut count = count;
    if chunk.end - chunk.at < size * count {
        count = (chunk.end - chunk.at) / size;
    }
    if count == 0 {
        // What is left of the old chunk is smaller than one block of this class: it stays
        // unused, without frames.
        let base = map_anon(CHUNK);
        if base == 0 {
            return (0, 0);
        }
        CHUNK_BYTES.fetch_add(CHUNK, Ordering::Relaxed);
        // The first block starts one grain in: its header sits in the 8 bytes before it.
        chunk.at = base + GRAIN;
        chunk.end = base + CHUNK;
        count = 1.max((REFILL / size).min((chunk.end - chunk.at) / size));
    }
    let first = chunk.at;
    chunk.at += size * count;
    (first, count)
}

unsafe fn alloc_small(class: usize, size: usize) -> *mut u8 {
    {
        let mut list = FREE[class].lock();
        let block = list.0;
        if !block.is_null() {
            list.0 = (block as *mut *mut u8).read();
            return block;
        }
    }
    let (first, count) = carve(size, (REFILL / size).max(1));
    if count == 0 {
        return core::ptr::null_mut();
    }
    // The first block is the caller's; the others go on the list.
    for i in 0..count {
        ((first + i * size - HEADER) as *mut u64).write(class as u64);
    }
    if count > 1 {
        for i in 1..count - 1 {
            ((first + i * size) as *mut usize).write(first + (i + 1) * size);
        }
        let mut list = FREE[class].lock();
        ((first + (count - 1) * size) as *mut *mut u8).write(list.0);
        list.0 = (first + size) as *mut u8;
    }
    first as *mut u8
}

unsafe fn alloc_large(size: usize) -> *mut u8 {
    let Some(len) = size.checked_add(2 * HEADER + PAGE - 1).map(|n| n & !(PAGE - 1)) else { return core::ptr::null_mut() };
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
#[inline]
unsafe fn capacity(block: *mut u8) -> usize {
    let head = header(block);
    if head & 0xFF == TAG_LARGE {
        (head >> 8) as usize - 2 * HEADER
    } else {
        class_size(head as usize & 0xFF) - HEADER
    }
}

#[no_mangle]
pub unsafe extern "C" fn malloc(size: usize) -> *mut c_void {
    let block = if size <= SMALL_MAX - HEADER {
        let (class, block_size) = class_of((size + HEADER + GRAIN - 1) & !(GRAIN - 1));
        alloc_small(class, block_size)
    } else {
        alloc_large(size)
    };
    if block.is_null() {
        set_errno(ENOMEM);
    }
    block as *mut c_void
}

#[no_mangle]
pub unsafe extern "C" fn free(block: *mut c_void) {
    if block.is_null() {
        return;
    }
    let (block, _) = unshift(block as *mut u8);
    let head = header(block);
    if head & 0xFF == TAG_LARGE {
        let len = (head >> 8) as usize;
        LARGE_BYTES.fetch_sub(len, Ordering::Relaxed);
        (pal().vm_unmap)(block as u64 - 2 * HEADER as u64, len);
        return;
    }
    let mut list = FREE[head as usize & 0xFF].lock();
    (block as *mut *mut u8).write(list.0);
    list.0 = block;
}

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
        let want = (size + shift + 2 * HEADER + PAGE - 1) & !(PAGE - 1);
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

#[no_mangle]
pub unsafe extern "C" fn malloc_usable_size(block: *mut c_void) -> usize {
    if block.is_null() {
        return 0;
    }
    let (block, shift) = unshift(block as *mut u8);
    capacity(block) - shift
}

/// glibc's `struct mallinfo2`.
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
#[no_mangle]
pub extern "C" fn mallinfo2() -> Mallinfo2 {
    let (arena, large) = (CHUNK_BYTES.load(Ordering::Relaxed), LARGE_BYTES.load(Ordering::Relaxed));
    Mallinfo2 { arena, ordblks: 0, smblks: 0, hblks: 0, hblkhd: large, usmblks: 0, fsmblks: 0, uordblks: arena, fordblks: 0, keepcost: 0 }
}

/// Nothing to trim: large blocks are unmapped when they are freed.
#[no_mangle]
pub extern "C" fn malloc_trim(_pad: usize) -> c_int {
    0
}

/// There is no C stream to write the report to.
#[no_mangle]
pub extern "C" fn malloc_info(_options: c_int, _stream: *mut c_void) -> c_int {
    fail(ENOSYS)
}

// ---------------------------------------------------------------------------------------------
// mmap
// ---------------------------------------------------------------------------------------------

const MAP_FAILED: *mut c_void = usize::MAX as *mut c_void;
const MAP_ANONYMOUS: c_int = 0x20;
const MAP_FIXED: c_int = 0x10;
const MAP_FIXED_NOREPLACE: c_int = 0x10_0000;
const MADV_DONTNEED: c_int = 4;
const MADV_FREE: c_int = 8;
const MREMAP_MAYMOVE: c_int = 1;

#[no_mangle]
pub extern "C" fn getpagesize() -> c_int {
    PAGE as c_int
}

/// Anonymous memory, or a private copy of an open file's bytes (the files here are in RAM
/// already; a mapping of one is a snapshot).
#[no_mangle]
pub unsafe extern "C" fn mmap(addr: *mut c_void, len: usize, prot: c_int, flags: c_int, fd: c_int, offset: i64) -> *mut c_void {
    if len == 0 {
        set_errno(EINVAL);
        return MAP_FAILED;
    }
    let file_backed = flags & MAP_ANONYMOUS == 0;
    if file_backed && (offset < 0 || offset as usize % PAGE != 0 || !fs_store::is_file(fd)) {
        set_errno(EINVAL);
        return MAP_FAILED;
    }
    let pal_flags = if flags & MAP_FIXED_NOREPLACE != 0 {
        PAL_MAP_FIXED_NOREPLACE
    } else if flags & MAP_FIXED != 0 {
        PAL_MAP_FIXED
    } else {
        0
    };
    let prot = prot as u32 & 7;
    // A file's bytes are copied in through a writable mapping, which then takes its protection.
    let first_prot = if file_backed { PAL_PROT_READ | PAL_PROT_WRITE } else { prot };
    let base = (pal().vm_map_anon)(addr as u64, len, first_prot, pal_flags);
    if base == 0 {
        set_errno(if pal_flags == PAL_MAP_FIXED_NOREPLACE { EEXIST } else { ENOMEM });
        return MAP_FAILED;
    }
    if file_backed {
        if let Err(e) = fs_store::read_at(fd, offset as u64, core::slice::from_raw_parts_mut(base as *mut u8, len)) {
            (pal().vm_unmap)(base, len);
            set_errno(e);
            return MAP_FAILED;
        }
        if first_prot != prot {
            (pal().vm_protect)(base, len, prot);
        }
    }
    base as *mut c_void
}

#[no_mangle]
pub unsafe extern "C" fn mmap64(addr: *mut c_void, len: usize, prot: c_int, flags: c_int, fd: c_int, offset: i64) -> *mut c_void {
    mmap(addr, len, prot, flags, fd, offset)
}

#[no_mangle]
pub extern "C" fn munmap(addr: *mut c_void, len: usize) -> c_int {
    status((pal().vm_unmap)(addr as u64, len))
}

#[no_mangle]
pub extern "C" fn mprotect(addr: *mut c_void, len: usize, prot: c_int) -> c_int {
    if len == 0 {
        return 0;
    }
    status((pal().vm_protect)(addr as u64, len, prot as u32 & 7))
}

/// `MADV_DONTNEED` and `MADV_FREE` give the range's frames back (it reads as zero after);
/// every other advice is advice.
#[no_mangle]
pub extern "C" fn madvise(addr: *mut c_void, len: usize, advice: c_int) -> c_int {
    if (advice == MADV_DONTNEED || advice == MADV_FREE) && len != 0 {
        if addr as usize % PAGE != 0 {
            return fail(EINVAL);
        }
        (pal().vm_map_anon)(addr as u64, len, 0, PAL_MAP_FIXED | PAL_MAP_DECOMMIT);
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn mremap(old: *mut c_void, old_len: usize, new_len: usize, flags: c_int, _new_addr: *mut c_void) -> *mut c_void {
    let round = |len: usize| (len + PAGE - 1) & !(PAGE - 1);
    let (old_len, new_len) = (round(old_len), round(new_len));
    if new_len == 0 || old as usize % PAGE != 0 {
        set_errno(EINVAL);
        return MAP_FAILED;
    }
    if new_len <= old_len {
        if new_len < old_len {
            (pal().vm_unmap)(old as u64 + new_len as u64, old_len - new_len);
        }
        return old;
    }
    let rw = PAL_PROT_READ | PAL_PROT_WRITE;
    let tail = old as u64 + old_len as u64;
    if (pal().vm_map_anon)(tail, new_len - old_len, rw, PAL_MAP_FIXED_NOREPLACE) == tail {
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
    crate::mem::memcpy(new as *mut c_void, old, old_len);
    (pal().vm_unmap)(old as u64, old_len);
    new as *mut c_void
}

/// Which pages have frames is the kernel's knowledge; no call asks it yet.
#[no_mangle]
pub extern "C" fn mincore(_addr: *mut c_void, _len: usize, _vec: *mut u8) -> c_int {
    fail(ENOSYS)
}

/// An anonymous file: one in RAM that has no name.
#[no_mangle]
pub unsafe extern "C" fn memfd_create(_name: *const c_char, _flags: u32) -> c_int {
    fs_store::open_anonymous()
}
