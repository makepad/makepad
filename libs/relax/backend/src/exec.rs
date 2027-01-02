//! Executable memory for standalone kernels and epoch-pinned code slabs.
//! macOS uses MAP_JIT with per-thread write protection. Other hosts publish
//! writable pages as execute-read before returning an entry point. A system that maps code
//! twice itself, execute-read for its address and read-write for its bytes, is found by the
//! calls it exports (`wx::Views`): a `CodePool` there writes through the second view and never
//! changes a protection.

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
        #[cfg(any(target_os = "linux", target_os = "android"))]
        pub fn dlsym(handle: *mut c_void, name: *const std::ffi::c_char) -> *mut c_void;
        #[cfg(target_os = "macos")]
        pub fn pthread_jit_write_protect_np(enabled: i32);
        #[cfg(target_os = "macos")]
        pub fn sys_icache_invalidate(start: *mut c_void, len: usize);
    }

    /// Makes the instruction cache see `len` bytes of code just written at `written` and run at
    /// `run` (one address, or two views of the same memory): what libgcc's __clear_cache does
    /// (bionic exports no such symbol). Clean the data cache to the point of unification, then
    /// invalidate the instruction cache, by the line sizes CTR_EL0 reports. The data cache is
    /// physically tagged, so cleaning the written view cleans the other one too.
    ///
    /// # Safety
    /// Both ranges are mapped, and stay so for the call.
    #[cfg(all(any(target_os = "linux", target_os = "android"), target_arch = "aarch64"))]
    pub unsafe fn clear_cache(written: *const u8, run: *const u8, len: usize) {
        let ctr: usize;
        std::arch::asm!("mrs {}, ctr_el0", out(reg) ctr, options(nomem, nostack, preserves_flags));
        let dline = 4usize << ((ctr >> 16) & 0xf);
        let iline = 4usize << (ctr & 0xf);
        let mut a = written as usize & !(dline - 1);
        while a < written as usize + len {
            std::arch::asm!("dc cvau, {}", in(reg) a, options(nostack, preserves_flags));
            a += dline;
        }
        std::arch::asm!("dsb ish", options(nostack, preserves_flags));
        let mut a = run as usize & !(iline - 1);
        while a < run as usize + len {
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

/// Code memory the system itself maps twice. MakepadOS exports these calls; elsewhere `dlsym`
/// finds none of them.
#[cfg(any(target_os = "linux", target_os = "android"))]
mod wx {
    use super::sys;

    #[derive(Clone, Copy)]
    pub struct Views {
        /// `(at, code, rest)`: `code` bytes of code memory, `at` 0 for anywhere. 0: no room.
        pub reserve: extern "C" fn(u64, usize, usize) -> u64,
        /// `(base, code, rest)`: unmaps both views of a reservation and frees its pages.
        pub retire: extern "C" fn(u64, usize, usize),
        /// Where the bytes of a code address are written. 0: it is no code memory.
        pub alias: extern "C" fn(u64) -> u64,
    }

    impl Views {
        /// The running system's. A pool asks once.
        pub fn system() -> Option<Views> {
            type Address = *mut std::ffi::c_void;
            // SAFETY: the names are C strings, and a null handle is RTLD_DEFAULT on both 64-bit
            // systems. No library but MakepadOS's defines `__mkp_` names, and its functions
            // have these signatures.
            unsafe {
                let find = |name: &std::ffi::CStr| {
                    let at = sys::dlsym(std::ptr::null_mut(), name.as_ptr());
                    (!at.is_null()).then_some(at)
                };
                Some(Views {
                    reserve: std::mem::transmute::<Address, extern "C" fn(u64, usize, usize) -> u64>(find(c"__mkp_wx_reserve_unit")?),
                    retire: std::mem::transmute::<Address, extern "C" fn(u64, usize, usize)>(find(c"__mkp_wx_retire_unit")?),
                    alias: std::mem::transmute::<Address, extern "C" fn(u64) -> u64>(find(c"__mkp_code_alias")?),
                })
            }
        }
    }
}

/// Other systems have one view of a mapping, and no value of this type.
#[cfg(not(any(target_os = "linux", target_os = "android")))]
mod wx {
    #[derive(Clone, Copy)]
    pub enum Views {}

    impl Views {
        pub fn system() -> Option<Views> { None }
    }
}

/// The write view of a mapping the system made twice, and the calls it came from.
#[cfg(any(target_os = "linux", target_os = "android"))]
struct WriteView {
    ptr: *mut u8,
    views: wx::Views,
}

struct Mapping {
    /// Where code runs.
    ptr: *mut u8,
    len: usize,
    /// None: `ptr` is written too, while its pages are writable.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    write: Option<WriteView>,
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
            Some(Self {
                ptr: ptr.cast(),
                len,
                #[cfg(not(target_os = "macos"))]
                write: None,
            })
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "android", windows)))]
        {
            None
        }
    }

    /// `len` bytes, a multiple of the page size, in two views. None: the system has no room.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn with_views(len: usize, views: wx::Views) -> Option<Self> {
        let base = (views.reserve)(0, len, 0);
        if base == 0 {
            return None;
        }
        let write = (views.alias)(base);
        if write == 0 || write == base {
            (views.retire)(base, len, 0);
            return None;
        }
        Some(Self { ptr: base as *mut u8, len, write: Some(WriteView { ptr: write as *mut u8, views }) })
    }

    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    fn with_views(_len: usize, views: wx::Views) -> Option<Self> {
        match views {}
    }

    /// Whether code can go next to code that runs: no published page ever loses its execute
    /// permission.
    fn stays_executable(&self) -> bool {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        return self.write.is_some();
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        return cfg!(target_os = "macos");
    }

    /// Copies code to `offset` through the write view and makes it visible to instruction
    /// fetches: no system call. A thread that did not publish it calls `sync_published` before it
    /// runs it, as with every other publication here.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn write_through(&self, view: &WriteView, bytes: &[u8], offset: usize, page: usize) -> bool {
        if offset.checked_add(bytes.len()).is_none_or(|end| end > self.len) {
            return false;
        }
        // SAFETY: the range lies in this reservation, which is mapped until `drop`. Only the owner
        // of the pool writes, and only the suffix no entry was handed out for, so nothing runs or
        // reads these bytes yet; `bytes` is a shared slice and cannot be the unpublished memory.
        // The code view is readable. Reading a byte of each of its pages first makes sure the page
        // is mapped, since a cache operation on an absent one would fault as a write.
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), view.ptr.add(offset), bytes.len());
            #[cfg(target_arch = "aarch64")]
            if !bytes.is_empty() {
                let mut at = offset;
                while at < offset + bytes.len() {
                    std::ptr::read_volatile(self.ptr.add(at));
                    at = (at / page + 1) * page;
                }
                sys::clear_cache(view.ptr.add(offset), self.ptr.add(offset), bytes.len());
            }
        }
        #[cfg(not(target_arch = "aarch64"))]
        let _ = page;
        true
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
        #[cfg(any(target_os = "linux", target_os = "android"))]
        if let Some(view) = &self.write {
            return self.write_through(view, bytes, offset, page).then_some(end.max(rx_frontier));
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
                sys::clear_cache(dst, dst, bytes.len());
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
        #[cfg(any(target_os = "linux", target_os = "android"))]
        if let Some(view) = &self.write {
            // Takes down both views.
            (view.views.retire)(self.ptr as u64, self.len, 0);
            return;
        }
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

/// Code published so far, by all pools and mappings of this copy of the crate.
#[cfg(target_arch = "aarch64")]
static PUBLISHED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Counts code whose cache maintenance is done. Before its entry goes to anyone.
fn count_published() {
    #[cfg(target_arch = "aarch64")]
    PUBLISHED.fetch_add(1, std::sync::atomic::Ordering::Release);
}

/// Before a call into code another thread may have published: after the caller got the entry
/// (by an acquire load, a lock), before it branches there. A load, and an `isb` when anything was
/// published since this thread's last one.
///
/// AArch64 (Arm ARM B2.4.4, concurrent modification and execution of instructions): the writer's
/// `dc cvau; dsb ish; ic ivau; dsb ish` reaches the caches of every core, but its `isb` discards
/// what its own core fetched ahead and no other's. Code goes next to code that runs, so a core
/// there may hold what a new function's bytes were before; it has to synchronise its own context
/// after it saw the publication. A thread that moves to another core does so by the exception
/// return, so a count per thread is enough. x86-64 keeps instruction fetches coherent.
#[inline]
pub fn sync_published() {
    #[cfg(target_arch = "aarch64")]
    {
        std::thread_local! {
            static SYNCED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
        }
        // The caller's entry was counted before it was handed out, so this count includes it.
        let published = PUBLISHED.load(std::sync::atomic::Ordering::Acquire);
        if SYNCED.get() != published {
            // SAFETY: a branch to the next instruction and a context synchronisation. The branch
            // depends on the count, so the `isb` waits until the count is read.
            unsafe {
                std::arch::asm!("cbnz {}, 2f", "2:", "isb", in(reg) published, options(nostack, preserves_flags));
            }
            SYNCED.set(published);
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
        count_published();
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
/// including native returns, and release the function exactly once. A thread
/// other than the one that allocated it calls `sync_published` before it enters.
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
    fn new(code_len: usize, budget_remaining: usize, views: Option<wx::Views>) -> Option<Self> {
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
        let mapping = views.and_then(|views| Mapping::with_views(len, views)).or_else(|| Mapping::new(len))?;
        Some(Self { mapping, page, cursor: 0, rx_frontier: 0, live_funcs: 0 })
    }

    fn append(&mut self, slab_id: u32, bytes: &[u8], in_active_jit: bool) -> Option<CodeSlice> {
        // A live return address can be anywhere before rx_frontier. Skip
        // even the partial page when a write would take its execute permission.
        let offset = if in_active_jit && !self.mapping.stays_executable() {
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
        count_published();
        self.rx_frontier = end;
        self.cursor = next;
        self.live_funcs += 1;
        Some(CodeSlice { ptr: self.mapping.ptr.wrapping_add(offset), len: bytes.len(), slab_id })
    }
}

/// Bump-allocated executable code. An activation pins all retired slabs until
/// the caller observes no active frames and calls `reclaim_retired`.
pub struct CodePool {
    /// How the system maps code twice, where it does.
    views: Option<wx::Views>,
    slabs: Vec<Option<CodeSlab>>,
    active_slab: Option<u32>,
    retired: Vec<(u32, CodeSlab)>,
    free_ids: Vec<u32>,
    total_mapped_bytes: usize,
}

impl Default for CodePool {
    fn default() -> Self {
        Self::new()
    }
}

impl CodePool {
    pub fn new() -> Self {
        Self::with_views(wx::Views::system())
    }

    fn with_views(views: Option<wx::Views>) -> Self {
        Self { views, slabs: Vec::new(), active_slab: None, retired: Vec::new(), free_ids: Vec::new(), total_mapped_bytes: 0 }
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
        let mut slab = CodeSlab::new(bytes.len(), budget_remaining, self.views)?;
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

    /// A leaf that returns `value`.
    fn leaf(value: u16) -> Vec<u8> {
        if cfg!(target_arch = "x86_64") {
            let [lo, hi] = value.to_le_bytes();
            vec![0xb8, lo, hi, 0, 0, 0xc3]
        } else {
            let movz = 0x5280_0000u32 | u32::from(value) << 5;
            [movz, 0xd65f_03c0].into_iter().flat_map(u32::to_le_bytes).collect()
        }
    }

    /// One thread runs the newest function over and over while the other puts the next one right
    /// behind it.
    #[test]
    fn another_thread_runs_each_function_as_it_is_published() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        const COUNT: usize = 1000;
        let (entry, ran) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let mut pool = CodePool::new();
        let got = std::thread::scope(|scope| {
            let reader = scope.spawn(|| {
                let (mut last, mut got) = (0, Vec::new());
                while got.len() < COUNT {
                    let ptr = entry.load(Ordering::Acquire);
                    if ptr == last {
                        std::thread::yield_now();
                        continue;
                    }
                    last = ptr;
                    sync_published();
                    // SAFETY: a published leaf of the C ABI, in a pool that outlives this thread.
                    got.push(unsafe {
                        let f: crate::host_fn_ptr!(fn() -> u32) = std::mem::transmute(ptr as *const u8);
                        f()
                    });
                    ran.store(got.len(), Ordering::Release);
                }
                got
            });
            for i in 0..COUNT {
                let code = pool.alloc(&leaf(i as u16), true, usize::MAX).unwrap();
                entry.store(code.ptr as usize, Ordering::Release);
                while ran.load(Ordering::Acquire) <= i { std::thread::yield_now(); }
            }
            reader.join().unwrap()
        });
        assert!(got.iter().enumerate().all(|(i, &value)| value == i as u32));
    }

    /// Two shared mappings of one memfd stand for MakepadOS's two views: neither is ever
    /// writable and executable.
    #[cfg(target_os = "linux")]
    mod two_views {
        use super::*;
        use std::ffi::{c_char, c_void};
        use std::cell::RefCell;

        extern "C" {
            fn memfd_create(name: *const c_char, flags: u32) -> i32;
            fn ftruncate(fd: i32, len: i64) -> i32;
            fn close(fd: i32) -> i32;
        }

        std::thread_local! {
            /// `(code view, write view, length)` of each live reservation of a test's thread.
            static UNITS: RefCell<Vec<(u64, u64, usize)>> = const { RefCell::new(Vec::new()) };
        }

        extern "C" fn reserve(at: u64, code: usize, rest: usize) -> u64 {
            assert_eq!((at, rest), (0, 0));
            const MAP_SHARED: i32 = 1;
            // SAFETY: a fresh file, mapped where the system likes; the mappings outlive its descriptor.
            let [run, write] = unsafe {
                let fd = memfd_create(c"code".as_ptr(), 0);
                assert!(fd >= 0 && ftruncate(fd, code as i64) == 0);
                let views = [sys::PROT_EXEC, sys::PROT_WRITE].map(|prot| {
                    sys::mmap(std::ptr::null_mut(), code, sys::PROT_READ | prot, MAP_SHARED, fd, 0)
                });
                close(fd);
                views
            };
            assert!(run as isize != -1 && write as isize != -1);
            UNITS.with_borrow_mut(|units| units.push((run as u64, write as u64, code)));
            run as u64
        }

        extern "C" fn retire(base: u64, code: usize, rest: usize) {
            let (run, write, len) = UNITS.with_borrow_mut(|units| {
                let i = units.iter().position(|u| (u.0, u.2, 0) == (base, code, rest)).expect("a whole unit, once");
                units.swap_remove(i)
            });
            for view in [run, write] {
                // SAFETY: `reserve` made this mapping, and it leaves the list here.
                assert_eq!(unsafe { sys::munmap(view as *mut c_void, len) }, 0);
            }
        }

        extern "C" fn alias(addr: u64) -> u64 {
            UNITS.with_borrow(|units| units.iter().find(|u| (u.0..u.0 + u.2 as u64).contains(&addr)).map_or(0, |u| addr - u.0 + u.1))
        }

        const VIEWS: wx::Views = wx::Views { reserve, retire, alias };

        fn run(code: &CodeSlice) -> u32 {
            // SAFETY: `leaf` made it, in a slab that is still mapped.
            let f: crate::host_fn_ptr!(fn() -> u32) = unsafe { std::mem::transmute(code.ptr) };
            // SAFETY: a leaf of the C ABI without arguments.
            unsafe { f() }
        }

        /// The protections the kernel shows for the mapping at `addr`.
        fn protection(addr: u64) -> String {
            let maps = std::fs::read_to_string("/proc/self/maps").unwrap();
            let line = maps.lines().find(|l| l.starts_with(&format!("{addr:x}-"))).expect("a mapping starts here");
            line.split(' ').nth(1).unwrap().to_string()
        }

        #[test]
        fn functions_pack_next_to_running_code() {
            let mut pool = CodePool::with_views(Some(VIEWS));
            const COUNT: usize = SLAB_SIZE / 16;
            let first = pool.alloc(&leaf(0), true, SLAB_SIZE).unwrap();
            let mut codes = vec![first];
            for i in 1..COUNT {
                let code = pool.alloc(&leaf(i as u16), true, 0).expect("it fits the first slab");
                assert_eq!((code.slab_id, code.ptr), (codes[0].slab_id, codes[0].ptr.wrapping_add(16 * i)));
                // The neighbour's page was never taken from it.
                assert_eq!((run(&code), run(&codes[i - 1])), (i as u32, i as u32 - 1));
                codes.push(code);
            }
            assert!(pool.alloc(&leaf(1), true, 0).is_none(), "the slab is full");
            assert!(codes.iter().enumerate().all(|(i, code)| run(code) == i as u32));
            let (code_view, write_view, _) = UNITS.with_borrow(|units| units[0]);
            assert_eq!((protection(code_view), protection(write_view)), ("r-xs".into(), "rw-s".into()));

            for code in codes { pool.release_func(code.slab_id); }
            assert_eq!(UNITS.with_borrow(Vec::len), 1, "code may still return into a retired slab");
            assert_eq!(pool.reclaim_retired(), SLAB_SIZE);
            assert!(UNITS.with_borrow(Vec::is_empty), "both views are gone");
        }

        #[test]
        fn a_large_function_gets_a_slab_and_a_dropped_pool_leaves_nothing() {
            let mut pool = CodePool::with_views(Some(VIEWS));
            let mut large = leaf(7);
            large.resize(SLAB_SIZE + 1, 0);
            assert!(pool.alloc(&large, true, SLAB_SIZE).is_none(), "over the budget");
            let large = pool.alloc(&large, true, 2 * SLAB_SIZE).unwrap();
            let small = pool.alloc(&leaf(9), true, 0).unwrap();
            assert_eq!(small.ptr, large.ptr.wrapping_add(SLAB_SIZE + 16));
            assert_eq!((run(&large), run(&small)), (7, 9));
            drop(pool);
            assert!(UNITS.with_borrow(Vec::is_empty));
        }

        #[test]
        fn without_room_for_two_views_pages_change_their_protection() {
            extern "C" fn full(_: u64, _: usize, _: usize) -> u64 { 0 }
            for views in [None, Some(wx::Views { reserve: full, ..VIEWS })] {
                let mut pool = CodePool::with_views(views);
                let first = pool.alloc(&leaf(1), true, SLAB_SIZE).unwrap();
                let page = pool.slabs[0].as_ref().unwrap().page;
                let next = pool.alloc(&leaf(2), true, 0).unwrap();
                assert_eq!(next.ptr, first.ptr.wrapping_add(page), "running code keeps its page");
                assert_eq!((run(&first), run(&next)), (1, 2));
            }
        }

        #[test]
        fn the_test_host_exports_no_views() {
            assert!(wx::Views::system().is_none());
        }
    }
}
