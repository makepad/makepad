//! MakepadOS: the part of the OS layer the kernel serves in its own way (feature `makepados`).
//!
//! The compiler runs there inside the kernel's resident JIT image, a Linux x86-64 build linked
//! against that system's own C library layer (os/makepad_os/std_shim) instead of glibc. That
//! layer answers the calls the Linux halves of these modules make (mmap, mprotect, sigaction,
//! pthread, dlsym), so they run as they are. Code memory is the exception: the kernel hands
//! out a unit's two views itself (read+execute at the code's address, read+write at a fixed
//! distance above it; a page gets its frame when either view is first touched), where Linux
//! maps a memfd twice. This module holds no state: a view's address is arithmetic.

// The kernel's calls, as the C library layer exports them (no crate dependency).
extern "C" {
    /// `code` bytes of code memory and `rest` bytes of read-write data after it, at `at` (0:
    /// anywhere). 0: `at` is taken, or there is no room.
    fn __mkp_wx_reserve_unit(at: u64, code: usize, rest: usize) -> u64;
    /// Returns a reservation's frames; its addresses are never handed out again.
    fn __mkp_wx_retire_unit(base: u64, code: usize, rest: usize);
    /// Where the bytes of code address `addr` are written (0: `addr` is no code memory).
    fn __mkp_code_alias(addr: u64) -> u64;
    /// Synchronises data and instruction caches for `[addr, addr + len)` (needed on AArch64).
    fn __mkp_icache_sync(addr: u64, len: usize);
}

pub(crate) mod mem {
    #[cfg(target_arch = "aarch64")]
    use super::__mkp_icache_sync;
    use super::{__mkp_code_alias, __mkp_wx_reserve_unit, __mkp_wx_retire_unit};

    pub fn reserve(code: usize, rest: usize) -> u64 {
        let base = unsafe { __mkp_wx_reserve_unit(0, code, rest) };
        if base == 0 {
            panic!("reservation: no {} MB of address space", (code + rest) >> 20);
        }
        base
    }

    /// `reserve` at exactly `at`; 0 when the range is taken.
    pub fn reserve_at(at: u64, code: usize, rest: usize) -> u64 {
        unsafe { __mkp_wx_reserve_unit(at, code, rest) }
    }

    /// Gives a reservation back: both views of its code and its data.
    pub fn release(base: u64, code: usize, rest: usize) {
        unsafe { __mkp_wx_retire_unit(base, code, rest) }
    }

    /// Pages come as they are touched: one fault per page, no call that makes a range at once.
    pub fn prefault(_addr: u64, _len: usize) {}

    /// Code always has its two views here.
    pub(crate) fn single_code_view(_addr: u64) -> bool {
        false
    }

    #[inline]
    #[track_caller]
    fn writable(addr: u64) -> u64 {
        match unsafe { __mkp_code_alias(addr) } {
            0 => panic!("write_code: {:#x} is not code memory", addr),
            w => w,
        }
    }

    /// Writes machine code: a copy through the read-write view (x86-64 keeps the instruction
    /// cache coherent with it; AArch64 syncs the data and instruction caches afterwards).
    #[track_caller]
    pub unsafe fn write_code(addr: u64, b: &[u8]) {
        std::ptr::copy_nonoverlapping(b.as_ptr(), writable(addr) as *mut u8, b.len());
        #[cfg(target_arch = "aarch64")]
        __mkp_icache_sync(addr, b.len());
    }

    /// Writes `len` bytes of machine code at `addr` in place, as `write_code` would.
    #[track_caller]
    pub unsafe fn fill_code(addr: u64, len: usize, fill: impl FnOnce(&mut [u8])) {
        fill(std::slice::from_raw_parts_mut(writable(addr) as *mut u8, len));
        #[cfg(target_arch = "aarch64")]
        __mkp_icache_sync(addr, len);
    }

    /// `write_code` in two halves (a trap fill, invalid.rs): where the bytes are written ...
    #[track_caller]
    pub fn code_alias(addr: u64, _len: usize) -> u64 {
        writable(addr)
    }

    /// ... and the instruction cache told (nothing to tell on x86-64; synced on AArch64).
    pub unsafe fn flush_code(addr: u64, len: usize) {
        #[cfg(target_arch = "aarch64")]
        __mkp_icache_sync(addr, len);
        #[cfg(not(target_arch = "aarch64"))]
        let _ = (addr, len);
    }

    /// No program forks here: one address space, no processes.
    pub fn fork_prepare() {}
    pub fn fork_parent() {}
    pub fn fork_child() {}
}
