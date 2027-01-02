//! MakepadOS: the part of the OS layer the kernel serves in its own way (feature `makepados`).
//!
//! The compiler runs there inside the kernel's resident JIT image, a Linux x86-64 build linked
//! against that system's own C library layer (os/std_shim) instead of glibc. That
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
    /// Makes code just written through its write view at `[addr, addr + len)` executable (PAL v20):
    /// 0, or a negative errno.
    fn __mkp_code_publish_sync(addr: u64, len: usize) -> i32;
    /// The protection of the execute view of whole code pages: `PROT_NONE`, `PROT_R` or `PROT_RX`.
    /// 0, or a negative errno.
    fn __mkp_wx_protect_rx(addr: u64, len: usize, prot: u8) -> i32;
    /// What `__mkp_code_publish_sync` provides: the PAL's `PAL_CODE_SYNC_*` bits.
    fn __mkp_code_publish_caps() -> u32;
}

pub(crate) mod mem {
    #[cfg(target_arch = "aarch64")]
    use super::__mkp_icache_sync;
    use super::{__mkp_code_alias, __mkp_code_publish_caps, __mkp_code_publish_sync, __mkp_wx_protect_rx, __mkp_wx_reserve_unit, __mkp_wx_retire_unit};
    use crate::os::mem::{CodeMemCaps, CodeMemError};

    /// os/abi's `PAL_CODE_SYNC_CHECKED`: the kernel's code publication checks its range and reports
    /// every failure.
    const CODE_SYNC_CHECKED: u32 = 1 << 0;
    // The errnos `__mkp_code_publish_sync` answers with, negated.
    const EPERM: i32 = 1;
    const EFAULT: i32 = 14;
    const EINVAL: i32 = 22;
    // `__mkp_wx_protect_rx`'s protections.
    const PROT_NONE: u8 = 0;
    const PROT_R: u8 = 1;
    const PROT_RX: u8 = 2;

    /// A unit's reservation, or OutOfMemory: the kernel has no room (and reserved nothing).
    pub(crate) fn try_reserve(code: usize, rest: usize) -> Result<u64, CodeMemError> {
        match unsafe { __mkp_wx_reserve_unit(0, code, rest) } {
            0 => Err(CodeMemError::OutOfMemory),
            base => Ok(base),
        }
    }

    pub fn reserve(code: usize, rest: usize) -> u64 {
        try_reserve(code, rest).unwrap_or_else(|e| crate::os::mem::reservation_refused(e, code, rest))
    }

    /// Code always has its two views here; a sync is checked when the kernel says its code
    /// publication is (PAL v20 on both architectures).
    pub(crate) fn code_caps() -> CodeMemCaps {
        CodeMemCaps { strict_wx: true, checked_sync: unsafe { __mkp_code_publish_caps() } & CODE_SYNC_CHECKED != 0 }
    }

    /// Where code [addr, addr + len) is written: its write view, when one unit's code holds all
    /// of it.
    pub(crate) fn code_rw_span(addr: u64, len: usize) -> Option<u64> {
        crate::os::mem::rw_span(addr, len, |a| match unsafe { __mkp_code_alias(a) } {
            0 => None,
            w => Some(w),
        })
    }

    /// The kernel's checked code publication. x86-64 serialises every core that runs JIT code;
    /// AArch64 cleans and invalidates to the point of unification and synchronises this core
    /// only, so a reader on another core synchronises itself after it acquires the code (as on
    /// Linux; the immutable dispatch's receivers do, `ReceiverSync::Isb`). A range that is not
    /// all JIT code is refused, and a Hard-RT thread cannot publish.
    pub(crate) unsafe fn sync_icache_checked(addr: u64, len: usize) -> Result<(), CodeMemError> {
        if !code_caps().checked_sync {
            return Err(CodeMemError::Unsupported);
        }
        checked(__mkp_code_publish_sync(addr, len))
    }

    fn checked(status: i32) -> Result<(), CodeMemError> {
        match status {
            0 => Ok(()),
            e if e == -EINVAL || e == -EFAULT => Err(CodeMemError::InvalidRange),
            e if e == -EPERM => Err(CodeMemError::Unsupported),
            _ => Err(CodeMemError::SyncFailed),
        }
    }

    /// No core can fetch from the band's pages until each is sealed. The write view stays.
    pub(crate) fn close_band(addr: u64, len: usize) -> Result<(), CodeMemError> {
        // SAFETY: a plain call: the kernel refuses a range that is not whole pages of code memory,
        // and nothing runs in these (`reserve_sealed_band`).
        checked(unsafe { __mkp_wx_protect_rx(addr, len, PROT_NONE) })
    }

    /// Pages of a band that code there reads: no core ever fetches from them.
    ///
    /// # Safety
    /// As for `os::mem::seal_data_pages`.
    pub(crate) unsafe fn protect_band_data(addr: u64, len: usize) -> Result<(), CodeMemError> {
        // SAFETY: as for `close_band`.
        checked(unsafe { __mkp_wx_protect_rx(addr, len, PROT_R) })
    }

    /// `Seal::Pages`: the caches are told of the code through its write view while no core can
    /// fetch it, then its pages turn executable on every core.
    ///
    /// # Safety
    /// As for `os::mem::seal_and_sync_code_pages`.
    pub(crate) unsafe fn seal_band_pages(addr: u64, len: usize) -> Result<(), CodeMemError> {
        // SAFETY: the caller's: the pages hold whole code that no core can fetch yet.
        unsafe { sync_icache_checked(addr, len) }?;
        // SAFETY: as for `close_band`. The caches know the code by now.
        checked(unsafe { __mkp_wx_protect_rx(addr, len, PROT_RX) })
    }

    /// `reserve` at exactly `at`; 0 when the range is taken.
    pub fn reserve_at(at: u64, code: usize, rest: usize) -> u64 {
        unsafe { __mkp_wx_reserve_unit(at, code, rest) }
    }

    /// Gives a reservation back: both views of its code and its data.
    pub fn release(base: u64, code: usize, rest: usize) {
        crate::os::mem::drop_bands(base, base + code as u64);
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
