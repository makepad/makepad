//! Executable memory for standalone kernels and epoch-pinned code slabs.
//! macOS uses MAP_JIT with per-thread write protection. Other hosts publish
//! writable pages as execute-read before returning an entry point.

#[cfg(unix)]
mod sys {
    use std::ffi::c_void;
    // mapping executable memory is done on macOS, Linux and Android (exec_alloc); every unix unmaps
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "android"))]
    pub const PROT_READ: i32 = 1;
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "android"))]
    pub const PROT_WRITE: i32 = 2;
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "android"))]
    pub const PROT_EXEC: i32 = 4;
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "android"))]
    pub const MAP_PRIVATE: i32 = 0x02;
    #[cfg(target_os = "macos")]
    pub const MAP_ANON: i32 = 0x1000;
    #[cfg(target_os = "macos")]
    pub const MAP_JIT: i32 = 0x800;
    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub const MAP_ANON: i32 = 0x20;
    extern "C" {
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "android"))]
        pub fn mmap(addr: *mut c_void, len: usize, prot: i32, flags: i32, fd: i32, off: i64) -> *mut c_void;
        pub fn munmap(addr: *mut c_void, len: usize) -> i32;
        #[cfg(any(target_os = "linux", target_os = "android"))]
        pub fn getpagesize() -> i32;
        #[cfg(any(target_os = "linux", target_os = "android"))]
        pub fn mprotect(addr: *mut c_void, len: usize, prot: i32) -> i32;
        #[cfg(target_os = "macos")]
        pub fn pthread_jit_write_protect_np(enabled: i32);
        #[cfg(target_os = "macos")]
        pub fn sys_icache_invalidate(start: *mut c_void, len: usize);
    }

    /// Makes the instruction cache see code just written at [start, end): what libgcc's
    /// __clear_cache does (bionic exports no such symbol). Clean the data cache to the point of
    /// unification, then invalidate the instruction cache, by the line sizes CTR_EL0 reports.
    #[cfg(all(any(target_os = "linux", target_os = "android"), target_arch = "aarch64"))]
    pub unsafe fn clear_cache(start: *mut c_void, end: *mut c_void) {
        let (start, end) = (start as usize, end as usize);
        let ctr: usize;
        std::arch::asm!("mrs {}, ctr_el0", out(reg) ctr, options(nomem, nostack, preserves_flags));
        let dline = 4usize << ((ctr >> 16) & 0xf);
        let iline = 4usize << (ctr & 0xf);
        let mut a = start & !(dline - 1);
        while a < end {
            std::arch::asm!("dc cvau, {}", in(reg) a, options(nostack, preserves_flags));
            a += dline;
        }
        std::arch::asm!("dsb ish", options(nostack, preserves_flags));
        let mut a = start & !(iline - 1);
        while a < end {
            std::arch::asm!("ic ivau, {}", in(reg) a, options(nostack, preserves_flags));
            a += iline;
        }
        std::arch::asm!("dsb ish", "isb", options(nostack, preserves_flags));
    }
}

#[cfg(windows)]
mod win {
    pub use relax_session::win32::{
        FlushInstructionCache, GetCurrentProcess, VirtualAlloc, VirtualFree, VirtualProtect, MEM_COMMIT, MEM_RELEASE,
        MEM_RESERVE, PAGE_READWRITE,
    };
    pub const PAGE_EXECUTE_READ: u32 = 0x20;
}

struct Mapping {
    ptr: *mut u8,
    len: usize,
}

impl Mapping {
    fn new(len: usize) -> Option<Self> {
        if len == 0 || len > isize::MAX as usize {
            return None;
        }
        #[cfg(windows)]
        // SAFETY: reserve and commit a fresh private range, with no requested address.
        unsafe {
            let ptr = win::VirtualAlloc(std::ptr::null_mut(), len, win::MEM_COMMIT | win::MEM_RESERVE, win::PAGE_READWRITE);
            if ptr.is_null() { None } else { Some(Self { ptr, len }) }
        }
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "android"))]
        // SAFETY: the OS chooses a fresh anonymous mapping. No existing range is replaced.
        unsafe {
            let prot = sys::PROT_READ | sys::PROT_WRITE;
            let flags = sys::MAP_PRIVATE | sys::MAP_ANON;
            #[cfg(target_os = "macos")]
            let (prot, flags) = (prot | sys::PROT_EXEC, flags | sys::MAP_JIT);
            let ptr = sys::mmap(std::ptr::null_mut(), len, prot, flags, -1, 0);
            if ptr as isize == -1 {
                return None;
            }
            if ptr.is_null() {
                sys::munmap(ptr, len);
                return None;
            }
            Some(Self { ptr: ptr.cast(), len })
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "android", windows)))]
        {
            None
        }
    }

    #[cfg(not(target_os = "macos"))]
    fn protect(&mut self, start: usize, end: usize, executable: bool) -> bool {
        assert!(start < end && end <= self.len);
        let ptr = self.ptr.wrapping_add(start);
        #[cfg(windows)]
        // SAFETY: this aligned range is committed in one reservation. The caller
        // only reopens published pages when no thread is executing this pool.
        unsafe {
            let mode = if executable { win::PAGE_EXECUTE_READ } else { win::PAGE_READWRITE };
            win::VirtualProtect(ptr, end - start, mode, &mut 0) != 0
        }
        #[cfg(any(target_os = "linux", target_os = "android"))]
        // SAFETY: the page range belongs to this mapping. Published pages can
        // only be reopened outside an activation, and no mode grants W+X.
        unsafe {
            let mode = if executable { sys::PROT_EXEC } else { sys::PROT_WRITE };
            sys::mprotect(ptr.cast(), end - start, sys::PROT_READ | mode) == 0
        }
        #[cfg(not(any(target_os = "linux", target_os = "android", windows)))]
        {
            let _ = (ptr, executable);
            false
        }
    }

    /// Append to a writable suffix, returning the new page-aligned RX frontier.
    /// A caller with active code must start at the frontier on page-protected hosts.
    fn publish(&mut self, bytes: &[u8], offset: usize, rx_frontier: usize, page: usize) -> Option<usize> {
        let end = offset.checked_add(bytes.len().max(1))?.checked_next_multiple_of(page)?;
        if end > self.len {
            return None;
        }
        let dst = self.ptr.wrapping_add(offset);
        #[cfg(target_os = "macos")]
        {
            let _ = rx_frontier;
            // SAFETY: only this thread enters MAP_JIT write mode. Copy into the
            // unused suffix without calling generated code or unwinding, then
            // restore execution and invalidate the affected instruction lines.
            unsafe {
                sys::pthread_jit_write_protect_np(0);
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), dst, bytes.len());
                sys::pthread_jit_write_protect_np(1);
                sys::sys_icache_invalidate(dst.cast(), bytes.len());
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let start = offset - offset % page;
            if start < rx_frontier && !self.protect(start, rx_frontier, false) {
                return None;
            }
            // SAFETY: the range fits in the unused suffix, which is writable
            // from start through end. Input bytes cannot overlap unpublished code.
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), dst, bytes.len()) };
            if !self.protect(start, end, true) {
                // A failed protection change may have split the range. Restore
                // the old tail page before handing control back to its callers.
                if start < rx_frontier && !self.protect(start, rx_frontier, true) {
                    eprintln!("relax: failed to restore executable protection on published code");
                    std::process::abort();
                }
                return None;
            }
            #[cfg(all(any(target_os = "linux", target_os = "android"), target_arch = "aarch64"))]
            // SAFETY: the freshly published range is resident and readable.
            unsafe {
                sys::clear_cache(dst.cast(), dst.add(bytes.len()).cast());
            }
            #[cfg(windows)]
            // SAFETY: the range is committed in the current process and now RX.
            unsafe {
                if win::FlushInstructionCache(win::GetCurrentProcess(), dst, bytes.len()) == 0 {
                    return None;
                }
            }
        }
        Some(end)
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        #[cfg(unix)]
        // SAFETY: sole owner of the original mmap range, past its last activation.
        unsafe {
            sys::munmap(self.ptr.cast(), self.len);
        }
        #[cfg(windows)]
        // SAFETY: sole owner of the original reservation, past its last activation.
        unsafe {
            win::VirtualFree(self.ptr, 0, win::MEM_RELEASE);
        }
    }
}

/// Machine code in its own executable mapping. Immutable once built; unmapped on drop.
pub struct Code {
    mapping: Mapping,
    len: usize,
}

// SAFETY: the mapping is immutable after construction and has no thread affinity.
unsafe impl Send for Code {}
// SAFETY: shared access only reads immutable code. Mutable data is passed as arguments.
unsafe impl Sync for Code {}

impl Code {
    /// Maps `bytes` as executable code (None where executable memory is unavailable).
    pub fn new(bytes: &[u8]) -> Option<Code> {
        let unit = if cfg!(windows) { 65536 } else { 16384 };
        let len = bytes.len().max(1).checked_next_multiple_of(unit)?;
        let mut mapping = Mapping::new(len)?;
        mapping.publish(bytes, 0, 0, unit)?;
        Some(Code { mapping, len: bytes.len() })
    }

    /// Entry address.
    pub fn ptr(&self) -> *const u8 {
        self.mapping.ptr
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The code bytes (disassembly, tests).
    pub fn bytes(&self) -> &[u8] {
        // SAFETY: the mapping holds `len` readable bytes for the life of `self`.
        unsafe { std::slice::from_raw_parts(self.ptr(), self.len) }
    }
}

pub const SLAB_SIZE: usize = 256 * 1024;

/// Non-owning code range. The caller must pin the pool through every use,
/// including native returns, and release the function exactly once.
pub struct CodeSlice {
    pub ptr: *const u8,
    pub len: usize,
    pub slab_id: u32,
}

struct CodeSlab {
    mapping: Mapping,
    page: usize,
    cursor: usize,
    rx_frontier: usize,
    live_funcs: usize,
}

impl CodeSlab {
    fn new(code_len: usize, budget_remaining: usize) -> Option<Self> {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        // SAFETY: getpagesize has no pointer arguments or caller preconditions.
        let page = usize::try_from(unsafe { sys::getpagesize() }).ok()?;
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        let page: usize = if cfg!(windows) { 65536 } else { 16384 };
        if !page.is_power_of_two() {
            return None;
        }
        let len = code_len.max(SLAB_SIZE).checked_next_multiple_of(page)?;
        if len > budget_remaining {
            return None;
        }
        Some(Self { mapping: Mapping::new(len)?, page, cursor: 0, rx_frontier: 0, live_funcs: 0 })
    }

    fn append(&mut self, slab_id: u32, bytes: &[u8], in_active_jit: bool) -> Option<CodeSlice> {
        // A live return address can be anywhere before rx_frontier. Skip
        // even the partial page when permissions are shared across threads.
        let offset = if in_active_jit && !cfg!(target_os = "macos") {
            self.rx_frontier
        } else {
            self.cursor
        };
        let next = offset.checked_add(bytes.len().max(1))?.checked_next_multiple_of(16)?;
        if next > self.mapping.len {
            return None;
        }
        let Some(end) = self.mapping.publish(bytes, offset, self.rx_frontier, self.page) else {
            // No subsequent write may assume anything about suffix permissions.
            self.cursor = self.mapping.len;
            self.rx_frontier = self.mapping.len;
            return None;
        };
        self.rx_frontier = end;
        self.cursor = next;
        self.live_funcs += 1;
        Some(CodeSlice { ptr: self.mapping.ptr.wrapping_add(offset), len: bytes.len(), slab_id })
    }
}

/// Bump-allocated executable code. An activation pins all retired slabs until
/// the caller observes no active frames and calls `reclaim_retired`.
#[derive(Default)]
pub struct CodePool {
    slabs: Vec<Option<CodeSlab>>,
    active_slab: Option<u32>,
    retired: Vec<(u32, CodeSlab)>,
    free_ids: Vec<u32>,
    total_mapped_bytes: usize,
}

impl CodePool {
    pub fn new() -> Self {
        Self::default()
    }

    /// Append 16-byte aligned code. Pass `in_active_jit` whenever any thread
    /// might execute or return to this pool during allocation. The budget
    /// covers new mappings only. Existing free space carries no extra charge.
    pub fn alloc(&mut self, bytes: &[u8], in_active_jit: bool, budget_remaining: usize) -> Option<CodeSlice> {
        if let Some(id) = self.active_slab {
            if let Some(slice) = self.slabs[id as usize].as_mut()?.append(id, bytes, in_active_jit) {
                return Some(slice);
            }
        }
        // A large function can leave a useful suffix in a previous slab.
        // On a miss, try those suffixes before charging a fresh mapping.
        for (index, slot) in self.slabs.iter_mut().enumerate() {
            let Some(slab) = slot else { continue };
            let id = index as u32;
            if self.active_slab == Some(id) { continue; }
            if let Some(slice) = slab.append(id, bytes, in_active_jit) {
                self.active_slab = Some(id);
                return Some(slice);
            }
        }
        let id = match self.free_ids.last() {
            Some(&id) => id,
            None => u32::try_from(self.slabs.len()).ok()?,
        };
        let mut slab = CodeSlab::new(bytes.len(), budget_remaining)?;
        let total = self.total_mapped_bytes.checked_add(slab.mapping.len)?;
        let slice = slab.append(id, bytes, in_active_jit)?;
        if self.free_ids.pop().is_some() {
            self.slabs[id as usize] = Some(slab);
        } else {
            self.slabs.push(Some(slab));
        }
        self.active_slab = Some(id);
        self.total_mapped_bytes = total;
        Some(slice)
    }

    /// Retire the entire slab when its last installed function dies.
    pub fn release_func(&mut self, slab_id: u32) {
        let slot = &mut self.slabs[slab_id as usize];
        let slab = slot.as_mut().expect("release requires a live slab");
        slab.live_funcs -= 1;
        if slab.live_funcs == 0 {
            if self.active_slab == Some(slab_id) {
                self.active_slab = None;
            }
            self.retired.push((slab_id, slot.take().unwrap()));
        }
    }

    /// Unmap retired slabs and return the released bytes. The caller must
    /// exclude all outstanding activations and future entries into retired code.
    pub fn reclaim_retired(&mut self) -> usize {
        let before = self.total_mapped_bytes;
        for (id, slab) in self.retired.drain(..) {
            self.total_mapped_bytes -= slab.mapping.len;
            self.free_ids.push(id);
        }
        before - self.total_mapped_bytes
    }

    /// Resident mapping charges include all slabs pinned by the current epoch.
    pub fn mapped_bytes(&self) -> usize {
        self.total_mapped_bytes
    }

    pub fn mapped_slabs(&self) -> usize {
        self.slabs.len() - self.free_ids.len()
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "android", target_os = "macos", windows),
    any(target_arch = "aarch64", target_arch = "x86_64")))]
mod tests {
    use super::*;

    #[test]
    fn code_pool_wx_and_epoch_reclamation() {
        // Return 42 without using the stack or modifying callee-saved registers.
        #[cfg(target_arch = "x86_64")]
        let body = [0xb8, 42, 0, 0, 0, 0xc3];
        #[cfg(target_arch = "aarch64")]
        let body = [0x40, 0x05, 0x80, 0x52, 0xc0, 0x03, 0x5f, 0xd6];

        let mut pool = CodePool::new();
        assert!(pool.alloc(&body, false, SLAB_SIZE - 1).is_none());
        assert_eq!(pool.mapped_bytes(), 0);
        let first = pool.alloc(&body, false, SLAB_SIZE).unwrap();
        for i in 1..200 {
            let code = pool.alloc(&body, false, 0).unwrap();
            assert_eq!(code.slab_id, first.slab_id);
            assert_eq!(code.ptr, first.ptr.wrapping_add(i * 16));
            assert_eq!(code.len, body.len());
        }
        assert_eq!(pool.mapped_bytes(), SLAB_SIZE);
        let slab = pool.slabs[first.slab_id as usize].as_ref().unwrap();
        let offset = if cfg!(target_os = "macos") { slab.cursor } else { slab.rx_frontier };
        let nested = pool.alloc(&body, true, 0).unwrap();
        assert_eq!(nested.ptr, first.ptr.wrapping_add(offset));
        for ptr in [first.ptr, nested.ptr] {
            // SAFETY: both entries point to the ABI-compatible leaf above, in
            // a live published slab. No writes or reclamation occur during calls.
            unsafe {
                let f: crate::host_fn_ptr!(fn() -> u32) = std::mem::transmute(ptr);
                assert_eq!(f(), 42);
            }
        }
        for _ in 0..200 {
            pool.release_func(first.slab_id);
        }
        assert_eq!(pool.reclaim_retired(), 0);
        pool.release_func(nested.slab_id);
        assert_eq!(pool.mapped_slabs(), 1);
        assert_eq!(pool.mapped_bytes(), SLAB_SIZE);
        assert!(pool.alloc(&body, true, 0).is_none());
        assert_eq!(pool.reclaim_retired(), SLAB_SIZE);
        assert_eq!(pool.mapped_bytes(), 0);
        assert_eq!(pool.mapped_slabs(), 0);

        // A full second slab must not strand the first slab's writable suffix.
        let small = pool.alloc(&body, false, SLAB_SIZE).unwrap();
        let full = pool.alloc(&vec![0; SLAB_SIZE], true, SLAB_SIZE).unwrap();
        let tail = pool.alloc(&body, true, 0).unwrap();
        assert_ne!(small.slab_id, full.slab_id);
        assert_eq!(tail.slab_id, small.slab_id);
        let gap = if cfg!(target_os = "macos") { 16 } else { offset };
        assert_eq!(tail.ptr, small.ptr.wrapping_add(gap));
        for slice in [full, small, tail] {
            pool.release_func(slice.slab_id);
        }
        assert_eq!(pool.reclaim_retired(), 2 * SLAB_SIZE);

        let large = vec![0; SLAB_SIZE + 1];
        assert!(pool.alloc(&large, false, SLAB_SIZE).is_none());
        let code = pool.alloc(&large, false, 2 * SLAB_SIZE).unwrap();
        assert_eq!(code.slab_id, first.slab_id);
        let bytes = pool.mapped_bytes();
        assert!(bytes >= large.len());
        pool.release_func(code.slab_id);
        assert_eq!(pool.reclaim_retired(), bytes);
        assert_eq!(pool.mapped_slabs(), 0);
    }
}
