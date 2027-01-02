//! Memory: the unit's one reservation ([code][rest]), committed ranges, zeroed read-write
//! pages, code writes, and the compiler's stack segments.
//!
//! - `reserve(code, rest)`: `code` bytes of code memory at the base (executable; written only
//!   through `write_code`), then `rest` bytes of read-write memory, so code reaches its table,
//!   data and statics pc-relatively. Pages may be committed lazily: `commit` makes a range
//!   usable before its first use (no-op where the OS overcommits).
//! - `release(base, code, rest)`: unmaps a whole reservation (an auxiliary unit dropped mid-run).
//! - `alloc_rw(len)`: zeroed read-write pages; `free(addr, len)` returns them.
//! - `write_code(addr, bytes)`: copies machine code into code memory (macOS: through the
//!   writable view; aarch64 Linux/Android: a plain copy, then the icache flush).
//! - `try_reserve_code` / `try_fill_code` / `try_write_code` / `try_sync_icache`: the same,
//!   checked. Each answers a `CodeMemError` where the others panic, and a write is published only
//!   by a sync that succeeded (`code_mem_caps`: what this host can prove).

include!("../rt_abi.rs");
pub use imp::*;

// Only the Linux memfd backend has a shared writable alias to reclaim.
#[cfg(any(not(target_os = "linux"), all(feature = "makepados", makepad_os)))]
pub fn release_rw_alias(_rx_addr: u64, _len: usize) {}
#[cfg(any(not(target_os = "linux"), all(feature = "makepados", makepad_os)))]
pub fn release_rw_alias_whole(_rx_base: u64, _written_len: usize) {}

/// no-codegen mode (RELAX_NO_CODEGEN): reservations get no executable view, and any code
/// write is an error naming its caller -- the process must run without machine code of its own.
static NO_CODEGEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn set_no_codegen() {
    NO_CODEGEN.store(true, std::sync::atomic::Ordering::Release);
}

#[cfg_attr(not(target_vendor = "apple"), allow(dead_code))]
pub fn no_codegen() -> bool {
    NO_CODEGEN.load(std::sync::atomic::Ordering::Acquire)
}

/// The process's executable memory that no loaded image backs (macOS): (start, size, prot) per
/// region. No-codegen mode checks it is empty when the process ends -- generated code anywhere
/// in the process (the JIT, a kernel compiler, a library) shows up here.
#[cfg(target_vendor = "apple")]
pub fn anonymous_exec_regions() -> Vec<(u64, u64, i32)> {
    use super::proc::{dladdr, DlInfo};
    const VM_PROT_EXECUTE: i32 = 4;
    let mut out = Vec::new();
    let mut addr: u64 = 0;
    while let Some((at, size, prot)) = vm_region(addr) {
        if prot & VM_PROT_EXECUTE != 0 {
            let mut d = DlInfo::default();
            // an image's text (or the shared cache) is backed; anything else is generated
            if unsafe { dladdr(at as *const u8, &mut d) } == 0 || d.fname.is_null() {
                out.push((at, size, prot));
            }
        }
        addr = at + size;
    }
    out
}

/// The VM region that holds `addr`, or the first one above it (macOS): (start, size,
/// protection). None past the last one. Takes no lock and allocates nothing.
#[cfg(target_vendor = "apple")]
pub(crate) fn vm_region(addr: u64) -> Option<(u64, u64, i32)> {
    // `vm_region_basic_info_64` as the SDK declares it, under `#pragma pack(4)`: 36 bytes, so
    // `count` is exactly `VM_REGION_BASIC_INFO_COUNT_64` (9).
    #[repr(C, packed(4))]
    #[derive(Default)]
    struct BasicInfo64 {
        protection: i32,
        max_protection: i32,
        inheritance: u32,
        shared: u32,
        reserved: u32,
        offset: u64,
        behavior: i32,
        user_wired_count: u16,
    }
    extern "C" {
        fn mach_task_self() -> u32;
        fn mach_vm_region(task: u32, addr: *mut u64, size: *mut u64, flavor: i32, info: *mut i32, count: *mut u32, object: *mut u32) -> i32;
    }
    const VM_REGION_BASIC_INFO_64: i32 = 9;
    let (mut at, mut size) = (addr, 0u64);
    let mut info = BasicInfo64::default();
    let mut count = (std::mem::size_of::<BasicInfo64>() / 4) as u32;
    let mut object = 0u32;
    // SAFETY: every out-pointer is a local of the size the call writes.
    let found = unsafe { mach_vm_region(mach_task_self(), &mut at, &mut size, VM_REGION_BASIC_INFO_64, (&mut info as *mut BasicInfo64).cast::<i32>(), &mut count, &mut object) } == 0;
    found.then_some((at, size, info.protection))
}

#[track_caller]
#[cold]
#[cfg_attr(not(target_vendor = "apple"), allow(dead_code))]
fn refuse_code(what: &str, addr: u64, len: usize) -> ! {
    panic!("relax run: no-codegen mode: {} of {} bytes at {:#x} (machine code is not allowed in this mode)", what, len, addr)
}

/// Why a checked code-memory call failed (`try_reserve_code`, `try_fill_code`, `try_write_code`,
/// `try_sync_icache`). None of them panics, and each fails before it publishes: a refused
/// reservation leaves nothing mapped, a refused write wrote nothing, and after a failed sync the
/// instruction cache may not hold the bytes, so no slot may point at them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CodeMemError {
    /// No address space or memory for a reservation, or its region table is full.
    OutOfMemory,
    /// A protection change a reservation needs was refused.
    ProtectFailed,
    /// The instruction cache could not be made to see the bytes.
    SyncFailed,
    /// An empty or overflowing range, a code part of no whole number of pages, or a range that
    /// one code region does not hold whole.
    InvalidRange,
    /// This process writes no machine code (no-codegen mode), or this host cannot prove the call.
    Unsupported,
    /// The caller's cancel token fired before the call took effect.
    Cancelled,
}

impl std::fmt::Display for CodeMemError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            CodeMemError::OutOfMemory => "no address space or memory for it",
            CodeMemError::ProtectFailed => "a protection change it needs was refused",
            CodeMemError::SyncFailed => "the instruction cache could not be made to see the code",
            CodeMemError::InvalidRange => "the range is empty, overflows, or is not inside one code region",
            CodeMemError::Unsupported => "this process or host cannot do it checked",
            CodeMemError::Cancelled => "cancelled",
        })
    }
}

impl std::error::Error for CodeMemError {}

/// What the checked calls can prove on this host, known before any effect: a caller that needs
/// more takes another path instead of claiming it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CodeMemCaps {
    /// New code memory is written only through a read-write view of its own: no page is writable
    /// and executable at once. False: one read-write-execute view (RELAX_WX=0, the perf map, no
    /// memfd or placeholder views here), where the checked calls cannot tell code memory from
    /// other memory either.
    pub strict_wx: bool,
    /// `try_sync_icache` answers whether the instruction cache sees what was written. False: it
    /// answers `Unsupported`.
    pub checked_sync: bool,
}

pub fn code_mem_caps() -> CodeMemCaps {
    if no_codegen() {
        return CodeMemCaps { strict_wx: false, checked_sync: false };
    }
    code_caps()
}

/// A reservation `try_reserve_code` made. It is given back (`release`) when it drops, unless
/// `keep` hands it on, so a launch that fails after reserving leaves no code memory behind.
#[must_use = "a dropped reservation is given back"]
#[derive(Debug)]
pub struct CodeReservation {
    base: u64,
    code: usize,
    rest: usize,
}

impl CodeReservation {
    /// The first address of the code part; the read-write part follows it.
    pub fn base(&self) -> u64 {
        self.base
    }

    pub fn code_len(&self) -> usize {
        self.code
    }

    pub fn rest_len(&self) -> usize {
        self.rest
    }

    /// The reservation stays: whoever holds the base gives it back (`release`).
    pub fn keep(self) -> u64 {
        let base = self.base;
        std::mem::forget(self);
        base
    }
}

impl Drop for CodeReservation {
    fn drop(&mut self) {
        release(self.base, self.code, self.rest);
    }
}

/// `code` bytes of code memory (a whole number of pages) and `rest` bytes of read-write memory
/// after them, as `reserve` makes them, or why not. An error leaves nothing mapped.
pub fn try_reserve_code(code: usize, rest: usize) -> Result<CodeReservation, CodeMemError> {
    try_reserve_code_sparing(code, rest, 0)
}

/// [`try_reserve_code`] that leaves `spare` code regions free, where there is a small number of them.
fn try_reserve_code_sparing(code: usize, rest: usize, spare: usize) -> Result<CodeReservation, CodeMemError> {
    if no_codegen() {
        return Err(CodeMemError::Unsupported);
    }
    if code == 0 || code as u64 % page_size() != 0 || code.checked_add(rest).is_none() {
        return Err(CodeMemError::InvalidRange);
    }
    #[cfg(test)]
    inject::check(inject::Op::Reserve, None)?;
    #[cfg(target_vendor = "apple")]
    let base = imp::try_reserve_sparing(code, rest, spare);
    #[cfg(not(target_vendor = "apple"))]
    let base = { let _ = spare; try_reserve(code, rest) };
    base.map(|base| CodeReservation { base, code, rest })
}

/// How many code regions and bands stay free for the units to come, which cannot do without, when
/// something takes one that it can do without.
const SPARE_REGIONS: usize = 8;

/// `len` bytes of code memory that is one sealed band, for code that has a place in its unit too.
/// None: no room, or none that the next units can spare.
pub(crate) fn try_reserve_spare_band(len: usize) -> Option<CodeReservation> {
    // (each count is taken under the lock that the claim is made under)
    let code = try_reserve_code_sparing(len, 0, SPARE_REGIONS).ok()?;
    reserve_band_sparing(code.base(), len, SPARE_REGIONS).then_some(code)
}

/// [`try_reserve_spare_band`] at the first free place from `at` on.
#[cfg(test)]
pub(crate) fn try_reserve_band_above(at: u64, len: usize) -> Option<CodeReservation> {
    let base = (0..1024).map(|i| reserve_at(at.next_multiple_of(1 << 24) + (i << 24), len, 0)).find(|&base| base != 0)?;
    let code = CodeReservation { base, code: len, rest: 0 };
    reserve_sealed_band(base, len).then_some(code)
}

/// Where code [addr, addr + len) is written, or why it is no range to write or sync.
fn checked_span(addr: u64, len: usize) -> Result<u64, CodeMemError> {
    if no_codegen() {
        return Err(CodeMemError::Unsupported);
    }
    if len == 0 || addr == 0 || addr.checked_add(len as u64).is_none() {
        return Err(CodeMemError::InvalidRange);
    }
    code_rw_span(addr, len).ok_or(CodeMemError::InvalidRange)
}

/// The write address of code [addr, addr + len) (`len` > 0, no overflow) where one code view holds
/// all of it; `rw_of(a)` is the write address of code address `a` (None: no code memory there).
pub(crate) fn rw_span(addr: u64, len: usize, rw_of: impl Fn(u64) -> Option<u64>) -> Option<u64> {
    let last = len as u64 - 1;
    let w = rw_of(addr)?;
    (w.checked_add(last)? == rw_of(addr + last)?).then_some(w)
}

/// Writes `len` bytes of machine code at `addr` in place, as `fill_code` does, or says why not:
/// `fill` gets them writable (what they hold before is unspecified). Nothing is published:
/// `try_sync_icache` over the bytes must succeed before any thread may run them. macOS writes
/// through the code's read-write view (never `pthread_jit_write_protect_np`, which flips every
/// MAP_JIT page of the calling thread), Linux through its memfd alias (or the one
/// read-write-execute view), MakepadOS through the kernel's write window.
///
/// # Safety
/// No thread may run [addr, addr + len) while it is written.
pub unsafe fn try_fill_code(addr: u64, len: usize, fill: impl FnOnce(&mut [u8])) -> Result<(), CodeMemError> {
    let w = checked_span(addr, len)?;
    #[cfg(test)]
    inject::check(inject::Op::Write, Some(addr..addr + len as u64))?;
    fill(std::slice::from_raw_parts_mut(w as *mut u8, len));
    Ok(())
}

/// `try_fill_code` with a copy of `b`.
///
/// # Safety
/// As `try_fill_code`.
pub unsafe fn try_write_code(addr: u64, b: &[u8]) -> Result<(), CodeMemError> {
    try_fill_code(addr, b.len(), |w| w.copy_from_slice(b))
}

/// Makes the instruction cache see the code written at [addr, addr + len), or says it could not
/// (then no slot may point into the range). x86-64 keeps it coherent with data writes; AArch64
/// cleans the data cache to the point of unification and invalidates the instruction cache. A
/// thread that enters the code still needs the dispatch's own acquire.
///
/// # Safety
/// [addr, addr + len) is readable code: not held, in a trap fill's transit, or invalidated.
pub unsafe fn try_sync_icache(addr: u64, len: usize) -> Result<(), CodeMemError> {
    checked_span(addr, len)?;
    #[cfg(test)]
    inject::check(inject::Op::Sync, Some(addr..addr + len as u64))?;
    sync_icache_checked(addr, len)
}

/// `try_sync_icache` over every span of one publication: all are checked before the first is
/// synced, and `cancel` is asked before each. Ok: every span is synced.
///
/// # Safety
/// As `try_sync_icache`, for each span.
pub unsafe fn try_sync_icache_all(spans: &[(u64, usize)], cancel: &dyn relax_pool_wire::Cancel) -> Result<(), CodeMemError> {
    for &(addr, len) in spans {
        checked_span(addr, len)?;
    }
    for &(addr, len) in spans {
        if cancel.cancelled() {
            return Err(CodeMemError::Cancelled);
        }
        try_sync_icache(addr, len)?;
    }
    Ok(())
}

/// The process's code epoch: bumped (release) after every instruction-cache synchronisation of
/// written code and before whatever publishes that code, so a thread that read an epoch and then
/// ran an `isb` has synchronised with every code write the epoch's bump followed. Never 0, the
/// value of a thread that never synchronised (`jit::TLS_SYNC_EPOCH`). The pool thunks' receiver
/// (`x64::AppleEpochReceiver`) reads it through `code_sync_epoch_addr`.
static CODE_SYNC_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// The address of the code epoch (`CODE_SYNC_EPOCH`), for the receiver's literal.
pub fn code_sync_epoch_addr() -> u64 {
    &CODE_SYNC_EPOCH as *const std::sync::atomic::AtomicU64 as u64
}

/// Written code was made visible to instruction fetch (`CODE_SYNC_EPOCH`).
pub fn bump_code_sync_epoch() {
    CODE_SYNC_EPOCH.fetch_add(1, std::sync::atomic::Ordering::Release);
}

/// How code is published for a pool thunk's head to branch straight to (`x64::thunk_head`: one
/// `b` patched in place, which the Arm ARM lets one core modify while others run it; on x86-64 one
/// `jmp rel32` in an aligned quadword), so the cores that take that branch need no context
/// synchronisation of their own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Seal {
    /// Not here: every thunk keeps its table-word path.
    None,
    /// Whole pages of a sealed band, inaccessible since the band was taken, turn executable once,
    /// after their code is visible to instruction fetch (macOS arm64, MakepadOS): no core can hold a stale
    /// instruction of a page it could never fetch from.
    Pages,
    /// After the instruction cache is told, every thread of the process context-synchronises
    /// (Linux arm64 and x86-64: `membarrier(MEMBARRIER_CMD_PRIVATE_EXPEDITED_SYNC_CORE)`).
    /// RELAX_X64_DIRECT_CALLS=0 turns it off on x86-64.
    Cores,
}

/// This host's `Seal`.
pub fn seal_kind() -> Seal {
    if no_codegen() {
        Seal::None
    } else if cfg!(any(all(target_os = "macos", target_arch = "aarch64"), all(feature = "makepados", makepad_os, target_os = "linux"))) {
        // (MakepadOS: without a checked publication no page could be sealed)
        if code_mem_caps().checked_sync { Seal::Pages } else { Seal::None }
    } else if sync_cores_ready() {
        Seal::Cores
    } else {
        Seal::None
    }
}

/// Sealed bands (`reserve_sealed_band`): (first address, end, frontier: the end of the highest
/// page a seal published so far); an end of 0 is a free slot. Lookups take no lock.
const BANDS_CAP: usize = 64;
static BANDS: [[std::sync::atomic::AtomicU64; 3]; BANDS_CAP] = [const { [const { std::sync::atomic::AtomicU64::new(0) }; 3] }; BANDS_CAP];
static BANDS_N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static BANDS_LOCK: relax_session::sync::Mutex<()> = relax_session::sync::Mutex::new(());

/// Makes code memory [addr, addr + len) (whole pages that nothing was written to or ran in yet) a
/// sealed band: code gets there only through `seal_and_sync_code_pages`, and `sealed_code` names
/// it. Pages: the band stays inaccessible until each of its pages is sealed. False: no band (no
/// `Seal` here, a range that is not code memory, a full band table, or the OS refused).
pub fn reserve_sealed_band(addr: u64, len: usize) -> bool { reserve_band_sparing(addr, len, 0) }

/// How many more sealed bands this process can have. Under `BANDS_LOCK` nothing takes one meanwhile.
fn bands_free() -> usize { BANDS.iter().filter(|b| b[1].load(std::sync::atomic::Ordering::Acquire) == 0).count() }

/// [`reserve_sealed_band`] that leaves `spare` bands free.
fn reserve_band_sparing(addr: u64, len: usize, spare: usize) -> bool {
    use std::sync::atomic::Ordering;
    let seal = seal_kind();
    if seal == Seal::None || len == 0 || (addr | len as u64) % page_size() != 0 || checked_span(addr, len).is_err() {
        return false;
    }
    let _g = BANDS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if spare != 0 && bands_free() <= spare { return false; }
    let used = BANDS_N.load(Ordering::Acquire);
    let n = BANDS[..used].iter().position(|b| b[1].load(Ordering::Acquire) == 0).unwrap_or(used);
    if n == BANDS_CAP {
        return false;
    }
    if seal == Seal::Pages && !close_band(addr, len) {
        return false;
    }
    BANDS[n][0].store(addr, Ordering::Relaxed);
    BANDS[n][2].store(addr, Ordering::Relaxed);
    // the end last: a slot with an end is a band
    BANDS[n][1].store(addr + len as u64, Ordering::Release);
    if n == used {
        BANDS_N.store(n + 1, Ordering::Release);
    }
    true
}

/// Makes the pages of a new band inaccessible to instruction fetch (`Seal::Pages`).
fn close_band(addr: u64, len: usize) -> bool {
    #[cfg(all(feature = "makepados", makepad_os, target_os = "linux"))]
    let closed = imp::close_band(addr, len).is_ok();
    #[cfg(all(unix, not(all(feature = "makepados", makepad_os, target_os = "linux"))))]
    // SAFETY: whole pages of code memory (`reserve_sealed_band` checked them) that nothing was
    // written to and in which nothing runs.
    let closed = unsafe { unix::mprotect(addr as *mut u8, len, 0) } == 0;
    #[cfg(not(unix))]
    let closed = {
        let _ = (addr, len);
        false
    };
    closed
}

/// The band that holds all of [addr, addr + len), if one does.
fn band_of(addr: u64, len: u64) -> Option<&'static [std::sync::atomic::AtomicU64; 3]> {
    use std::sync::atomic::Ordering;
    BANDS[..BANDS_N.load(Ordering::Acquire)].iter().find(|b| {
        let end = b[1].load(Ordering::Acquire);
        addr >= b[0].load(Ordering::Relaxed) && addr < end && end - addr >= len
    })
}

/// Whether `addr` is in a sealed band: what code is there, `seal_and_sync_code_pages` published,
/// so a thunk head may branch straight to it.
pub fn sealed_code(addr: u64) -> bool {
    band_of(addr, 1).is_some()
}

/// The bands of a reservation [lo, hi) that is given back go first (an end of 0: no lookup
/// finds them), so no later reservation at their addresses counts as sealed.
pub(super) fn drop_bands(lo: u64, hi: u64) {
    use std::sync::atomic::Ordering;
    let _g = BANDS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    for b in &BANDS[..BANDS_N.load(Ordering::Acquire)] {
        let start = b[0].load(Ordering::Relaxed);
        if b[1].load(Ordering::Relaxed) != 0 && start >= lo && start < hi {
            b[1].store(0, Ordering::Release);
        }
    }
}

/// Publishes code written at [addr, addr + len) in a sealed band, or says it could not (then no
/// slot may point into the range). Pages: [addr, addr + len) are whole pages no seal published
/// before; they turn read-only, the instruction cache is told, then they turn executable, once. Cores: the instruction cache is told, then
/// every thread of the process context-synchronises. Either way the code epoch moves.
///
/// # Safety
/// [addr, addr + len) is written code of one unpublished batch and nothing else; on Pages, pages
/// that no other batch holds.
pub unsafe fn seal_and_sync_code_pages(addr: u64, len: usize) -> Result<(), CodeMemError> {
    checked_span(addr, len)?;
    let band = band_of(addr, len as u64).ok_or(CodeMemError::InvalidRange)?;
    #[cfg(test)]
    inject::check(inject::Op::Sync, Some(addr..addr + len as u64))?;
    match seal_kind() {
        Seal::None => return Err(CodeMemError::Unsupported),
        Seal::Pages => {
            if (addr | len as u64) % page_size() != 0 {
                return Err(CodeMemError::InvalidRange);
            }
            seal_pages(addr, len)?;
            band[2].fetch_max(addr + len as u64, std::sync::atomic::Ordering::AcqRel);
        }
        Seal::Cores => {
            sync_icache_checked(addr, len)?;
            sync_cores()?;
        }
    }
    bump_code_sync_epoch();
    Ok(())
}

/// Makes [addr, addr + len) of a sealed band, whole pages written as data that code there reads,
/// read-only at that address. They never turn executable.
///
/// # Safety
/// As for `seal_and_sync_code_pages`, and nothing writes the pages any more.
pub(crate) unsafe fn seal_data_pages(addr: u64, len: usize) -> Result<(), CodeMemError> {
    checked_span(addr, len)?;
    let band = band_of(addr, len as u64).ok_or(CodeMemError::InvalidRange)?;
    if seal_kind() == Seal::None { return Err(CodeMemError::Unsupported); }
    if (addr | len as u64) % page_size() != 0 { return Err(CodeMemError::InvalidRange); }
    #[cfg(all(feature = "makepados", makepad_os, target_os = "linux"))]
    // SAFETY: the caller's.
    unsafe { imp::protect_band_data(addr, len) }?;
    #[cfg(all(unix, not(all(feature = "makepados", makepad_os, target_os = "linux"))))]
    // SAFETY: the caller's: whole pages of a band, in which nothing runs.
    if unsafe { unix::mprotect(addr as *mut u8, len, 1) } != 0 { return Err(CodeMemError::ProtectFailed); }
    #[cfg(not(unix))]
    return Err(CodeMemError::Unsupported);
    #[cfg(unix)]
    {
        // (a forked child of a macOS process holds back the pages from here on)
        band[2].fetch_max(addr + len as u64, std::sync::atomic::Ordering::AcqRel);
        Ok(())
    }
}

/// `Seal::Pages` for [addr, addr + len): whole pages of a band, inaccessible so far.
unsafe fn seal_pages(addr: u64, len: usize) -> Result<(), CodeMemError> {
    #[cfg(any(all(target_os = "macos", target_arch = "aarch64"), all(feature = "makepados", makepad_os, target_os = "linux")))]
    let sealed = imp::seal_band_pages(addr, len);
    #[cfg(not(any(all(target_os = "macos", target_arch = "aarch64"), all(feature = "makepados", makepad_os, target_os = "linux"))))]
    let sealed = {
        let _ = (addr, len);
        Err(CodeMemError::Unsupported)
    };
    sealed
}

/// Whether every thread of the process can be made to context-synchronise (`Seal::Cores`): the
/// first call registers the process for it.
fn sync_cores_ready() -> bool {
    #[cfg(all(target_os = "linux", any(target_arch = "aarch64", target_arch = "x86_64"), not(all(feature = "makepados", makepad_os))))]
    let ready = imp::membarrier_sync_core_ready();
    #[cfg(not(all(target_os = "linux", any(target_arch = "aarch64", target_arch = "x86_64"), not(all(feature = "makepados", makepad_os)))))]
    let ready = false;
    ready
}

/// Every thread of the process context-synchronises before this returns (`Seal::Cores`).
pub(crate) fn sync_cores() -> Result<(), CodeMemError> {
    #[cfg(all(target_os = "linux", any(target_arch = "aarch64", target_arch = "x86_64"), not(all(feature = "makepados", makepad_os))))]
    let synced = imp::membarrier_sync_core();
    #[cfg(not(all(target_os = "linux", any(target_arch = "aarch64", target_arch = "x86_64"), not(all(feature = "makepados", makepad_os)))))]
    let synced = Err(CodeMemError::Unsupported);
    synced
}

/// A reservation the legacy calls (`reserve`, `reserve_at`) needed and the OS refused: the run
/// cannot go on.
#[cold]
#[track_caller]
pub(crate) fn reservation_refused(e: CodeMemError, code: usize, rest: usize) -> ! {
    panic!("reservation: {} MB ({} MB of code): {}", code.saturating_add(rest) >> 20, code >> 20, e)
}

/// Failures a test injects into the checked calls, so a failed reserve, write or sync can be
/// shown to publish nothing and roll back. While its guard lives an injection fails every call
/// of its kind: over a range meeting `at` on any thread (a reservation's, for workers), or with
/// no range, those of the thread that injected it (other tests' calls go on).
#[cfg(test)]
pub(crate) mod inject {
    use super::CodeMemError;
    use std::ops::Range;
    use std::sync::Mutex;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum Op {
        Reserve,
        Write,
        Sync,
    }

    struct Fault {
        id: u64,
        op: Op,
        at: Option<Range<u64>>,
        thread: std::thread::ThreadId,
        err: CodeMemError,
        hits: u32,
    }

    /// (the next id, the injections in force)
    static FAULTS: Mutex<(u64, Vec<Fault>)> = Mutex::new((0, Vec::new()));

    /// An injection in force; it ends when this drops.
    #[must_use = "the injection ends when its guard drops"]
    pub(crate) struct Injected(u64);

    impl Injected {
        /// The calls it failed.
        pub(crate) fn hits(&self) -> u32 {
            FAULTS.lock().unwrap_or_else(|e| e.into_inner()).1.iter().find(|f| f.id == self.0).map_or(0, |f| f.hits)
        }
    }

    impl Drop for Injected {
        fn drop(&mut self) {
            FAULTS.lock().unwrap_or_else(|e| e.into_inner()).1.retain(|f| f.id != self.0);
        }
    }

    pub(crate) fn fail(op: Op, at: Option<Range<u64>>, err: CodeMemError) -> Injected {
        let mut faults = FAULTS.lock().unwrap_or_else(|e| e.into_inner());
        faults.0 += 1;
        let id = faults.0;
        faults.1.push(Fault { id, op, at, thread: std::thread::current().id(), err, hits: 0 });
        Injected(id)
    }

    pub(super) fn check(op: Op, at: Option<Range<u64>>) -> Result<(), CodeMemError> {
        let mut faults = FAULTS.lock().unwrap_or_else(|e| e.into_inner());
        let me = std::thread::current().id();
        for f in faults.1.iter_mut().filter(|f| f.op == op) {
            let hit = match (&f.at, &at) {
                (Some(fa), Some(a)) => fa.start < a.end && a.start < fa.end,
                (None, _) => f.thread == me,
                (Some(_), None) => false,
            };
            if hit {
                f.hits += 1;
                return Err(f.err);
            }
        }
        Ok(())
    }
}

/// Replaces the 8 code bytes at `addr` (8-aligned) with one atomic store: a thread executing
/// them meanwhile runs the old or the new instruction, never a mix (x64 thunk heads, entry pads).
#[cfg_attr(target_arch = "aarch64", allow(dead_code))]
pub unsafe fn patch_code_u64(addr: u64, w: u64) {
    debug_assert!(addr & 7 == 0, "patch_code_u64: unaligned {:#x}", addr);
    fill_code(addr, 8, |b| (*(b.as_mut_ptr() as *const std::sync::atomic::AtomicU64)).store(w, std::sync::atomic::Ordering::Release));
}

/// Replaces the instruction at `addr` (4-aligned) with one atomic store, then makes the
/// instruction cache see it (arm64 thunk heads: a `b` may be modified while it runs).
#[cfg_attr(not(target_arch = "aarch64"), allow(dead_code))]
pub unsafe fn patch_code_u32(addr: u64, w: u32) {
    debug_assert!(addr & 3 == 0, "patch_code_u32: unaligned {:#x}", addr);
    fill_code(addr, 4, |b| (*(b.as_mut_ptr() as *const std::sync::atomic::AtomicU32)).store(w, std::sync::atomic::Ordering::Release));
}

/// The steps of a trap fill (invalid.rs) for the code pages it overwrites dead code in.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Transit {
    /// out of every thread's reach while the fill is written: inaccessible where code is written
    /// through a read-write alias; read-write without execute where code has one view (the fill
    /// writes the pages themselves). A fetch or a read faults and waits (jit.rs `transit_retry`).
    Out,
    /// readable, not executable: the instruction cache is told of the fill (arm64's cache
    /// maintenance by address needs the address readable)
    Read,
    /// executable again, as the reservation made them
    Back,
}

/// Sets code pages [addr, addr + len) (whole pages) to a step of a trap fill (`Transit`). A
/// failure is fatal: the dead code would stay runnable, or live code out of reach.
pub fn code_transit(addr: u64, len: usize, step: Transit) {
    if no_codegen() {
        return;
    }
    let single = single_code_view(addr);
    #[cfg(unix)]
    let ok = {
        const PROT_READ: i32 = 1;
        match step {
            Transit::Out => unsafe { unix::mprotect(addr as *mut u8, len, if single { unix::PROT_RW } else { 0 }) == 0 },
            Transit::Read => unsafe { unix::mprotect(addr as *mut u8, len, if single { unix::PROT_RW } else { PROT_READ }) == 0 },
            Transit::Back => code_held(addr, len, false),
        }
    };
    #[cfg(windows)]
    let ok = {
        use crate::os::win32::*;
        let prot = match (step, single) {
            (Transit::Out, false) => PAGE_NOACCESS,
            (Transit::Read, false) => PAGE_READONLY,
            (Transit::Out | Transit::Read, true) => PAGE_READWRITE,
            (Transit::Back, false) => PAGE_EXECUTE_READ,
            (Transit::Back, true) => PAGE_EXECUTE_READWRITE,
        };
        let mut old = 0u32;
        unsafe { VirtualProtect(addr as *mut u8, len, prot, &mut old) != 0 }
    };
    if !ok {
        eprintln!("relax run: code pages at {:#x} ({} bytes) could not be set to {:?} for a trap fill", addr, len, step);
        std::process::abort();
    }
}

/// The code [addr, addr + len) of a run that ended: nothing can execute it any more, while whatever
/// still reads it (a thunk's word, a disassembly) can, and a compile still in flight can finish
/// writing (through the RW alias, which stays). The whole range goes at once, also what no code was
/// placed in yet. Where code has one read-write-execute view (RELAX_WX=0, the perf map) it
/// turns read-write. A failure is fatal: the old run would go on.
pub fn end_code(addr: u64, len: usize) {
    if no_codegen() {
        return;
    }
    #[cfg(unix)]
    let ok = {
        const PROT_READ: i32 = 1;
        unsafe { unix::mprotect(addr as *mut u8, len, if single_code_view(addr) { unix::PROT_RW } else { PROT_READ }) == 0 }
    };
    #[cfg(windows)]
    let ok = end_code_committed(addr, len);
    if !ok {
        eprintln!("relax run: the code of an ended run at {:#x} ({} bytes) could not be made non-executable", addr, len);
        std::process::abort();
    }
}

/// Code memory [addr, addr + len) (whole pages) held back -- inaccessible, a fetch there faults --
/// or given back as its reservation made it (executable; read-write too where code has one
/// view). A table that grows into its reservation keeps the part it has not written held
/// (sandbox.rs: zero bytes are no trap on x86). False: the protection did not change.
#[cfg(unix)]
pub fn code_held(addr: u64, len: usize, held: bool) -> bool {
    const PROT_RX: i32 = 5;
    const PROT_RWX: i32 = 7;
    let prot = if held { 0 } else if single_code_view(addr) { PROT_RWX } else { PROT_RX };
    unsafe { unix::mprotect(addr as *mut u8, len, prot) == 0 }
}

/// Writes held code (`code_held`) and only then lets it run: [addr, addr + len) is readable (and
/// writable where code has one view) while `fill` writes it and the instruction cache is told,
/// then executable. No thread can run the range before it holds what `fill` wrote.
#[cfg(unix)]
pub unsafe fn code_unhold_filled(addr: u64, len: usize, fill: impl FnOnce(&mut [u8])) -> bool {
    const PROT_R: i32 = 1;
    const PROT_RW: i32 = 3;
    let prot = if single_code_view(addr) { PROT_RW } else { PROT_R };
    if unix::mprotect(addr as *mut u8, len, prot) != 0 {
        return false;
    }
    fill_code(addr, len, fill);
    code_held(addr, len, false)
}

/// The OS page size (mprotect's granularity): 4 KB on x86-64, 16 KB on Apple arm64.
pub fn page_size() -> u64 {
    static PAGE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let p = PAGE.load(std::sync::atomic::Ordering::Relaxed);
    if p != 0 {
        return p;
    }
    #[cfg(unix)]
    let p = {
        extern "C" {
            fn sysconf(name: i32) -> i64;
        }
        #[cfg(target_vendor = "apple")]
        const SC_PAGESIZE: i32 = 29;
        #[cfg(target_os = "android")]
        const SC_PAGESIZE: i32 = 0x27;
        #[cfg(not(any(target_vendor = "apple", target_os = "android")))]
        const SC_PAGESIZE: i32 = 30;
        let v = unsafe { sysconf(SC_PAGESIZE) };
        if v > 0 { v as u64 } else { 4096 }
    };
    #[cfg(not(unix))]
    let p = 4096u64;
    PAGE.store(p, std::sync::atomic::Ordering::Relaxed);
    p
}

/// Makes invalidated code [addr, addr + len) (whole pages that hold nothing else, invalid.rs)
/// inaccessible for good: any fetch, read or write there faults (a stale access). Its addresses
/// stay taken. A failure is fatal: the code would stay runnable.
pub fn invalidate_code(addr: u64, len: usize) {
    if no_codegen() {
        return;
    }
    #[cfg(unix)]
    let ok = unsafe { unix::mprotect(addr as *mut u8, len, 0) } == 0;
    #[cfg(windows)]
    let ok = {
        let mut old = 0u32;
        unsafe { crate::os::win32::VirtualProtect(addr as *mut u8, len, crate::os::win32::PAGE_NOACCESS, &mut old) != 0 }
    };
    if !ok {
        eprintln!("relax run: invalidated code at {:#x} ({} bytes) could not be made inaccessible", addr, len);
        std::process::abort();
    }
}

#[cfg(unix)]
mod unix {
    extern "C" {
        pub fn mmap(addr: *mut u8, len: usize, prot: i32, flags: i32, fd: i32, off: i64) -> *mut u8;
        pub fn munmap(addr: *mut u8, len: usize) -> i32;
        pub fn mprotect(addr: *mut u8, len: usize, prot: i32) -> i32;
    }
    pub const PROT_RW: i32 = 3;
    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub const MAP_PRIVATE_ANON: i32 = 0x22;
    #[cfg(target_vendor = "apple")]
    pub const MAP_PRIVATE_ANON: i32 = 0x1002;

    /// Zeroed read-write pages.
    pub fn alloc_rw(size: usize) -> u64 {
        let p = unsafe { mmap(std::ptr::null_mut(), size, PROT_RW, MAP_PRIVATE_ANON, -1, 0) };
        if p as isize == -1 || p.is_null() {
            panic!("mmap failed");
        }
        p as u64
    }

    /// Makes [addr, addr+len) inaccessible (a guard page).
    pub fn guard_page(addr: u64, len: usize) {
        unsafe {
            mprotect(addr as *mut u8, len, 0);
        }
    }

    /// Gives a range's pages back but keeps its addresses taken (PROT_NONE, no reserve): a
    /// retired unit's code addresses are never handed out again, so nothing that names them --
    /// a stale code pointer, a profiler's perf map / symbol table written for that unit --
    /// can be taken for another unit's code (backend2's glyph_cache profile named the program's
    /// hot loop after the freed macro world's HashMap::resize at the same address).
    #[cfg_attr(feature = "makepados", allow(dead_code))] // MakepadOS: the kernel does this itself
    pub fn retire(addr: u64, len: usize) {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        const MAP_FIXED_NORESERVE: i32 = 0x10 | 0x4000;
        #[cfg(target_vendor = "apple")]
        const MAP_FIXED_NORESERVE: i32 = 0x10 | 0x40;
        unsafe {
            if mmap(addr as *mut u8, len, 0, MAP_PRIVATE_ANON | MAP_FIXED_NORESERVE, -1, 0) as u64 == addr {
                return;
            }
            // the pages stay committed, but nothing can execute or name them for other code
            if mprotect(addr as *mut u8, len, 0) != 0 {
                // (a failed MAP_FIXED may already have removed the old mapping: the range could be
                // handed out again while stale return addresses name it. Never contained: abort)
                eprintln!("relax run: retired code memory at {:#x} ({} bytes) could not be made unreachable", addr, len);
                std::process::abort();
            }
        }
    }

    pub fn free(addr: u64, len: usize) {
        unsafe {
            munmap(addr as *mut u8, len);
        }
    }

    extern "C" {
        fn memcpy(d: *mut std::ffi::c_void, s: *const std::ffi::c_void, n: usize) -> *mut std::ffi::c_void;
        fn memmove(d: *mut std::ffi::c_void, s: *const std::ffi::c_void, n: usize) -> *mut std::ffi::c_void;
        fn memset(d: *mut std::ffi::c_void, c: i32, n: usize) -> *mut std::ffi::c_void;
    }

    /// memcpy / memmove / memset as compiled code calls them (Relax's convention = the C one here).
    pub fn mem_fns() -> (u64, u64, u64) {
        (memcpy as *const () as usize as u64, memmove as *const () as usize as u64, memset as *const () as usize as u64)
    }

    /// bytes at the end of the code area the OS layer keeps for itself
    pub const CODE_TAIL: u64 = 0;

    /// Unix overcommits: reserved pages are usable as they are.
    #[inline(always)]
    pub fn commit(_addr: u64, _len: usize) {}

    /// Maps the pages of [addr, addr + len) writable now, in one call, instead of a fault per
    /// page as they are first written (a block about to be filled whole: the startup image's
    /// code and data). Linux 5.14+ (MADV_POPULATE_WRITE); elsewhere, or on an older kernel,
    /// the pages fault in as before.
    #[cfg_attr(feature = "makepados", allow(dead_code))] // MakepadOS: the kernel does this itself
    pub fn prefault(addr: u64, len: usize) {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            extern "C" {
                fn madvise(addr: *mut u8, len: usize, advice: i32) -> i32;
            }
            const MADV_POPULATE_WRITE: i32 = 23;
            let mask = super::page_size() - 1;
            let lo = addr & !mask;
            let hi = (addr + len as u64 + mask) & !mask;
            if hi > lo {
                unsafe { madvise(lo as *mut u8, (hi - lo) as usize, MADV_POPULATE_WRITE) };
            }
        }
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        let _ = (addr, len);
    }
}

/// MakepadOS (os/makepados.rs): the kernel hands out a unit's code views; everything else is
/// the unix half on that system's C library layer.
#[cfg(all(feature = "makepados", makepad_os, target_os = "linux"))]
mod imp {
    pub use super::unix::{alloc_rw, commit, free, guard_page, mem_fns, CODE_TAIL};
    pub use crate::os::makepados::mem::*;
}

#[cfg(all(any(target_os = "linux", target_os = "android"), not(all(feature = "makepados", makepad_os, target_os = "linux"))))]
mod imp {
    pub use super::unix::{alloc_rw, commit, free, guard_page, mem_fns, CODE_TAIL};
    use super::unix::{mmap, mprotect, munmap, PROT_RW};
    use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};

    // W^X (JITSAFE fix 15): code memory is two views of one memfd -- the read-execute view at the
    // code addresses (what everyone calls and patches by address) and a read-write alias that
    // only `write_code` / `fill_code` write through. No page of the process is writable and
    // executable at once, so a stray write in the program or the JIT cannot become code.
    // RELAX_WX=0 (and the perf map, whose JIT symbols perf applies only to anonymous
    // memory) keeps the single read-write-execute view. A program's fork gives the child copies
    // (fork_prepare / fork_child).

    extern "C" {
        fn syscall(n: i64, ...) -> i64;
        fn ftruncate(fd: i32, len: i64) -> i32;
        fn close(fd: i32) -> i32;
        fn lseek(fd: i32, off: i64, whence: i32) -> i64;
        fn pwrite(fd: i32, buf: *const u8, n: usize, off: i64) -> isize;
        fn write(fd: i32, buf: *const core::ffi::c_void, n: usize) -> isize;
        fn _exit(code: i32) -> !;
    }
    #[cfg(target_arch = "x86_64")]
    const SYS_MEMFD_CREATE: i64 = 319;
    #[cfg(target_arch = "aarch64")]
    const SYS_MEMFD_CREATE: i64 = 279;
    const MFD_CLOEXEC: i64 = 1;
    const PROT_RX: i32 = 5;
    const PROT_RWX: i32 = 7;
    const MAP_SHARED: i32 = 0x01;
    const MAP_FIXED: i32 = 0x10;
    const MAP_NORESERVE: i32 = 0x4000;
    const SEEK_DATA: i32 = 3;
    const SEEK_HOLE: i32 = 4;

    /// Code regions: (RX base, size, RW base, memfd), published by REGIONS_N. A released region's
    /// slot is emptied (size 0: no lookup or forked child sees it) and reused by the next one.
    const REGIONS_CAP: usize = 4096;
    static REGIONS: [[AtomicU64; 3]; REGIONS_CAP] = [const { [const { AtomicU64::new(0) }; 3] }; REGIONS_CAP];
    static REGION_FD: [AtomicI64; REGIONS_CAP] = [const { AtomicI64::new(-1) }; REGIONS_CAP];
    static REGIONS_N: AtomicUsize = AtomicUsize::new(0);
    static REGIONS_LOCK: relax_session::sync::Mutex<()> = relax_session::sync::Mutex::new(());

    /// W^X is on (decided once: before the first reservation).
    fn wx() -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| !std::env::var_os("RELAX_WX").is_some_and(|v| v == "0") && !crate::jit::perf_map_on())
    }
    static WX_FAILED: AtomicBool = AtomicBool::new(false);

    /// A copy of every code region in a new memfd, made by `fork_prepare` for the child of a
    /// program's fork (jit.rs relax_fork): -1 none.
    static FORK_FD: [AtomicI64; REGIONS_CAP] = [const { AtomicI64::new(-1) }; REGIONS_CAP];

    /// A memfd holding what code region `r` (memfd `old`) holds now: the written ranges only, the
    /// rest stays a hole (zero pages). -1: no memfd.
    unsafe fn copy_region(r: &[AtomicU64; 3], old: i32) -> i32 {
        let (size, rw) = (r[1].load(Ordering::Relaxed), r[2].load(Ordering::Relaxed));
        let fd = syscall(SYS_MEMFD_CREATE, c"relax-jit-code".as_ptr(), MFD_CLOEXEC) as i32;
        let mut ok = fd >= 0 && ftruncate(fd, size as i64) == 0;
        let mut at = 0i64;
        while ok && (at as u64) < size {
            let d = lseek(old, at, SEEK_DATA);
            if d < 0 {
                break;
            }
            let h = lseek(old, d, SEEK_HOLE).min(size as i64);
            let mut o = d;
            while ok && o < h {
                let w = pwrite(fd, (rw + o as u64) as *const u8, (h - o) as usize, o);
                ok = w > 0;
                o += w.max(0) as i64;
            }
            at = h;
        }
        if !ok && fd >= 0 {
            close(fd);
            return -1;
        }
        fd
    }

    /// Before a program's fork (every code writer paused: jit.rs fork_prepare): each code region
    /// is copied into a memfd of its own for the child. MAP_SHARED views would otherwise share
    /// the parent's code pages with the child, which compiles on (a lazy compile in the child)
    /// and would write into the parent's code. A fork for an exec (the program's pre_exec spawn,
    /// forkexec.rs; the loader's own native code's) never writes code: it shares the pages,
    /// nothing is copied.
    pub fn fork_prepare() {
        let n = REGIONS_N.load(Ordering::Acquire);
        for (k, (r, fd)) in REGIONS[..n].iter().zip(&REGION_FD[..n]).enumerate() {
            let old = fd.load(Ordering::Relaxed) as i32;
            if r[1].load(Ordering::Acquire) != 0 && old >= 0 {
                FORK_FD[k].store(unsafe { copy_region(r, old) } as i64, Ordering::Relaxed);
            }
        }
    }

    /// The parent after the fork: the copies are the child's.
    pub fn fork_parent() {
        for fd in &FORK_FD[..REGIONS_N.load(Ordering::Acquire)] {
            let f = fd.swap(-1, Ordering::Relaxed);
            if f >= 0 {
                unsafe { close(f as i32) };
            }
        }
    }

    /// The child after the fork (its one thread, before it writes any code): both views of every
    /// region are mapped again, at the same addresses, from the copy fork_prepare made.
    pub fn fork_child() {
        let n = REGIONS_N.load(Ordering::Acquire);
        for (k, (r, fdc)) in REGIONS[..n].iter().zip(&REGION_FD[..n]).enumerate() {
            let (rx, size, rw) = (r[0].load(Ordering::Relaxed), r[1].load(Ordering::Relaxed), r[2].load(Ordering::Relaxed));
            if size == 0 || fdc.load(Ordering::Relaxed) < 0 {
                continue;
            }
            unsafe {
                let fd = FORK_FD[k].swap(-1, Ordering::Relaxed) as i32;
                let ok = fd >= 0
                    && mmap(rx as *mut u8, size as usize, PROT_RX, MAP_SHARED | MAP_FIXED, fd, 0) as u64 == rx
                    && mmap(rw as *mut u8, size as usize, PROT_RW, MAP_SHARED | MAP_FIXED, fd, 0) as u64 == rw;
                if !ok {
                    let msg = b"relax run: the forked child has no copy of its code memory, exiting\n";
                    write(2, msg.as_ptr().cast(), msg.len());
                    _exit(134);
                }
                close(fdc.swap(fd as i64, Ordering::Relaxed) as i32);
            }
        }
    }

    /// Code memory at `base` (already reserved read-write): the read-execute view of a new memfd
    /// replaces it, and its read-write alias goes elsewhere. false: no memfd here (old kernel,
    /// seccomp) -- the caller keeps the single read-write-execute view. Err: the region table is
    /// full (nothing changed).
    fn code_views(base: u64, size: usize) -> Result<bool, super::CodeMemError> {
        let _g = REGIONS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let used = REGIONS_N.load(Ordering::Acquire);
        // a slot a released region emptied, else the next one
        let n = REGIONS[..used].iter().position(|r| r[1].load(Ordering::Acquire) == 0).unwrap_or(used);
        if n == REGIONS_CAP {
            eprintln!("relax run: code memory: more than {} code reservations in this process", REGIONS_CAP);
            return Err(super::CodeMemError::OutOfMemory);
        }
        unsafe {
            let fd = syscall(SYS_MEMFD_CREATE, c"relax-jit-code".as_ptr(), MFD_CLOEXEC) as i32;
            if fd < 0 {
                return Ok(false);
            }
            if ftruncate(fd, size as i64) != 0 {
                close(fd);
                return Ok(false);
            }
            let rw = mmap(std::ptr::null_mut(), size, PROT_RW, MAP_SHARED, fd, 0);
            if rw as isize == -1 || rw.is_null() {
                close(fd);
                return Ok(false);
            }
            if mmap(base as *mut u8, size, PROT_RX, MAP_SHARED | MAP_FIXED, fd, 0) as u64 != base {
                // MAP_FIXED failing may have unmapped the range: take it back as before
                munmap(rw, size);
                close(fd);
                if mmap(base as *mut u8, size, PROT_RWX, super::unix::MAP_PRIVATE_ANON | MAP_FIXED | MAP_NORESERVE, -1, 0) as u64 != base {
                    // (the range may be another mapping's by now: nothing can be given back)
                    panic!("reservation: code memory lost while mapping its views");
                }
                return Ok(false);
            }
            REGIONS[n][0].store(base, Ordering::Relaxed);
            REGIONS[n][2].store(rw as u64, Ordering::Relaxed);
            REGION_FD[n].store(fd as i64, Ordering::Relaxed);
            // the size last: a slot with a size has its views
            REGIONS[n][1].store(size as u64, Ordering::Release);
            REGIONS_N.store(used.max(n + 1), Ordering::Release);
        }
        Ok(true)
    }

    /// The region code_rw_of found last (writes come in runs into one region: no scan then).
    static LAST: AtomicUsize = AtomicUsize::new(0);

    /// The RW alias of code address `addr` (None: no W^X view holds it).
    #[inline]
    fn code_rw_of(addr: u64) -> Option<u64> {
        code_rw_range(addr).map(|(rw, _)| rw)
    }

    /// The writable address and the end of its view.
    #[inline]
    fn code_rw_range(addr: u64) -> Option<(u64, u64)> {
        let hit = |r: &[AtomicU64; 3]| {
            let size = r[1].load(Ordering::Acquire);
            let base = r[0].load(Ordering::Relaxed);
            (addr >= base && addr - base < size).then(|| {
                let rw = r[2].load(Ordering::Relaxed);
                (rw + (addr - base), rw + size)
            })
        };
        let n = REGIONS_N.load(Ordering::Acquire);
        let last = LAST.load(Ordering::Relaxed);
        if last < n {
            if let Some(w) = hit(&REGIONS[last]) {
                return Some(w);
            }
        }
        for (k, r) in REGIONS[..n].iter().enumerate() {
            if let Some(w) = hit(r) {
                LAST.store(k, Ordering::Relaxed);
                return Some(w);
            }
        }
        None
    }

    /// After a successful icache sync, release only whole pages inside a
    /// finished code span. No writer should still be using those pages.
    #[cfg(target_os = "linux")]
    pub fn release_rw_alias(rx_addr: u64, len: usize) {
        if len as u64 >= super::page_size() {
            release_rw_pages(rx_addr, len, false);
        }
    }

    /// A sealed, page-aligned batch after icache sync. The caller has finished
    /// all writes to the final partial page too, so release it with the rest.
    #[cfg(target_os = "linux")]
    pub fn release_rw_alias_whole(rx_base: u64, written_len: usize) {
        if written_len != 0 && rx_base % super::page_size() == 0 {
            release_rw_pages(rx_base, written_len, true);
        }
    }

    #[cfg(target_os = "linux")]
    fn release_rw_pages(addr: u64, len: usize, include_tail: bool) {
        extern "C" {
            fn madvise(addr: *mut u8, len: usize, advice: i32) -> i32;
        }
        const MADV_DONTNEED: i32 = 4;
        let mask = super::page_size() - 1;
        // Keep release() from unmapping the alias and recycling its address.
        let _guard = REGIONS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let Some((rw, end)) = code_rw_range(addr) else { return };
        let lo = (rw + mask) & !mask;
        let limit = rw.saturating_add(len as u64).min(end);
        let hi = if include_tail { (limit + mask) & !mask } else { limit & !mask };
        if lo < hi {
            // SAFETY: this range lies entirely in the locked MAP_SHARED memfd
            // view. Linux MADV_DONTNEED drops only the rw-s PTEs, preserving
            // the shmem backing pages and r-xs mapping for execution and later writes.
            unsafe { madvise(lo as *mut u8, (hi - lo) as usize, MADV_DONTNEED) };
        }
    }

    /// The code part of a fresh reservation: W^X views, or (W^X off or unavailable) one RWX view,
    /// uncharged as the views are (MAP_NORESERVE: overcommit accounting charges it page by page as
    /// code lands, never the whole window at once). Err: nothing changed.
    fn make_code(base: u64, code: usize) -> Result<(), super::CodeMemError> {
        if code == 0 {
            return Ok(());
        }
        if wx() && !WX_FAILED.load(Ordering::Relaxed) {
            if code_views(base, code)? {
                return Ok(());
            }
            WX_FAILED.store(true, Ordering::Relaxed);
            eprintln!("relax run: no memfd for W^X code memory here: code pages are read-write-execute");
        }
        if unsafe { mmap(base as *mut u8, code, PROT_RWX, super::unix::MAP_PRIVATE_ANON | MAP_FIXED | MAP_NORESERVE, -1, 0) } as u64 != base {
            // (a failed MAP_FIXED may have unmapped the range: nothing can be given back)
            panic!("reservation: the RWX code view failed");
        }
        Ok(())
    }

    /// A reservation's addresses, at `at` (MAP_FIXED_NOREPLACE) or anywhere: PROT_NONE, which the
    /// overcommit accounting does not charge, then its data part read-write, the one part it
    /// charges. (One writable mapping of the whole of it was charged at once: arm64's 3-GB code
    /// window and its data, 4 GB, can be refused at start where RAM and swap are less than that,
    /// a phone or a headset.) OutOfMemory: no room, or `at` is taken; an error leaves nothing
    /// mapped.
    fn reserve_parts(at: Option<u64>, code: usize, rest: usize) -> Result<u64, super::CodeMemError> {
        const MAP_FIXED_NOREPLACE: i32 = 0x100000;
        let (hint, flags) = match at {
            Some(a) => (a as *mut u8, super::unix::MAP_PRIVATE_ANON | MAP_FIXED_NOREPLACE),
            None => (std::ptr::null_mut(), super::unix::MAP_PRIVATE_ANON),
        };
        let p = unsafe { mmap(hint, code + rest, 0, flags, -1, 0) };
        if p as isize == -1 || p.is_null() || at.is_some_and(|a| p as u64 != a) {
            // (a kernel without MAP_FIXED_NOREPLACE takes `at` as a hint: elsewhere is no use)
            if p as isize != -1 && !p.is_null() {
                unsafe { munmap(p, code + rest) };
            }
            return Err(super::CodeMemError::OutOfMemory);
        }
        let base = p as u64;
        if rest != 0 && unsafe { mprotect((base + code as u64) as *mut u8, rest, PROT_RW) } != 0 {
            unsafe { munmap(p, code + rest) };
            return Err(super::CodeMemError::ProtectFailed);
        }
        Ok(base)
    }

    pub(super) fn try_reserve(code: usize, rest: usize) -> Result<u64, super::CodeMemError> {
        let base = reserve_parts(None, code, rest)?;
        crate::memstat::name_mapping(base as usize + code, rest, c"relax-jit-data");
        if let Err(e) = make_code(base, code) {
            unsafe { munmap(base as *mut u8, code + rest) };
            return Err(e);
        }
        // perf names samples in anonymous memory from /tmp/perf-<pid>.map, but only for mappings
        // it sees as anonymous ("//anon"): a prctl-named mapping ("[anon:relax-jit-code]") is a
        // DSO to it, and the JIT's names would never appear. With the perf map on, the code
        // stays unnamed (and W^X is off: a memfd view is a file to perf too).
        if !crate::jit::perf_map_on() && code_rw_of(base).is_none() {
            crate::memstat::name_mapping(base as usize, code, c"relax-jit-code");
        }
        huge_code_pages(base, code);
        Ok(base)
    }

    pub fn reserve(code: usize, rest: usize) -> u64 {
        try_reserve(code, rest).unwrap_or_else(|e| super::reservation_refused(e, code, rest))
    }

    pub(super) fn code_caps() -> super::CodeMemCaps {
        super::CodeMemCaps { strict_wx: wx() && !WX_FAILED.load(Ordering::Relaxed), checked_sync: true }
    }

    /// Where code [addr, addr + len) is written: its RW alias when one region holds all of it,
    /// else (code has one read-write-execute view here) the address itself.
    pub(super) fn code_rw_span(addr: u64, len: usize) -> Option<u64> {
        match code_rw_of(addr) {
            Some(_) => super::rw_span(addr, len, code_rw_of),
            None if !wx() || WX_FAILED.load(Ordering::Relaxed) => Some(addr),
            None => None,
        }
    }

    /// `flush_icache`, which cannot fail here.
    pub(super) unsafe fn sync_icache_checked(addr: u64, len: usize) -> Result<(), super::CodeMemError> {
        flush_icache(addr, len);
        Ok(())
    }

    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    const SYS_MEMBARRIER: i64 = 283;
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    const SYS_MEMBARRIER: i64 = 324;
    #[cfg(all(target_os = "linux", any(target_arch = "aarch64", target_arch = "x86_64")))]
    const MEMBARRIER_CMD_QUERY: i64 = 0;
    #[cfg(all(target_os = "linux", any(target_arch = "aarch64", target_arch = "x86_64")))]
    const MEMBARRIER_CMD_PRIVATE_EXPEDITED_SYNC_CORE: i64 = 1 << 5;
    #[cfg(all(target_os = "linux", any(target_arch = "aarch64", target_arch = "x86_64")))]
    const MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED_SYNC_CORE: i64 = 1 << 6;

    /// Whether the kernel makes every thread of the process context-synchronise on request
    /// (`membarrier_sync_core`). The first call asks and registers the process, once.
    #[cfg(all(target_os = "linux", any(target_arch = "aarch64", target_arch = "x86_64")))]
    pub(super) fn membarrier_sync_core_ready() -> bool {
        static READY: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *READY.get_or_init(|| unsafe {
            if cfg!(target_arch = "x86_64") && std::env::var_os("RELAX_X64_DIRECT_CALLS").is_some_and(|v| v == "0") { return false; }
            let want = MEMBARRIER_CMD_PRIVATE_EXPEDITED_SYNC_CORE | MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED_SYNC_CORE;
            let cmds = syscall(SYS_MEMBARRIER, MEMBARRIER_CMD_QUERY, 0i64, 0i64);
            cmds >= 0 && cmds & want == want
                && syscall(SYS_MEMBARRIER, MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED_SYNC_CORE, 0i64, 0i64) == 0
        })
    }

    /// Every running thread of the process context-synchronises before this returns, and every
    /// other one does before it runs again (`membarrier_sync_core_ready` said yes).
    #[cfg(all(target_os = "linux", any(target_arch = "aarch64", target_arch = "x86_64")))]
    pub(super) fn membarrier_sync_core() -> Result<(), super::CodeMemError> {
        match unsafe { syscall(SYS_MEMBARRIER, MEMBARRIER_CMD_PRIVATE_EXPEDITED_SYNC_CORE, 0i64, 0i64) } {
            0 => Ok(()),
            _ => Err(super::CodeMemError::SyncFailed),
        }
    }

    /// Code memory in 2-MB pages where the kernel gives them (MADV_HUGEPAGE: THP with direct
    /// compaction for this range, khugepaged collapses the rest): the JIT's hot code is spread
    /// over ~1.8x the 4-KB pages of a rustc binary's (installs land in time order, between cold
    /// code), and the race's UI thread took 2.2x native's L1 iTLB misses (RACEPAR, Zen 5). With
    /// THP `always` but defrag `madvise` the code region stayed all 4-KB pages. A no-op where THP
    /// is off; costs up to one partly used 2-MB page per touched region in RSS. (A W^X memfd is
    /// shmem: its huge pages follow /sys/kernel/mm/transparent_hugepage/shmem_enabled.)
    fn huge_code_pages(addr: u64, len: usize) {
        extern "C" {
            fn madvise(addr: *mut u8, len: usize, advice: i32) -> i32;
        }
        const MADV_HUGEPAGE: i32 = 14;
        unsafe { madvise(addr as *mut u8, len, MADV_HUGEPAGE) };
    }

    /// `reserve` at exactly `at` (the wasm32 web target's window, web32.rs); 0 when the range is
    /// taken.
    #[cfg(test)]
    mod tests {
        #[cfg(target_os = "linux")]
        #[test]
        fn release_rw_alias_drops_rw_rss_keeps_rx_intact() {
            use super::super::{page_size, try_fill_code, try_reserve_code, try_sync_icache};
            let page = page_size() as usize;
            let region = try_reserve_code(3 * page, 0).unwrap();
            let rx = region.base();
            let rw = super::code_rw_of(rx).expect("Linux memfd alias");
            let len = region.code_len() - 17;
            let rss = |base: u64, perms: &str| {
                let maps = std::fs::read_to_string("/proc/self/smaps").unwrap();
                let mut lines = maps.lines();
                let prefix = format!("{base:x}-");
                let header = lines.find(|l| l.starts_with(&prefix)).unwrap();
                assert!(header.contains("/memfd:relax-jit-code") && header.split_whitespace().nth(1) == Some(perms), "{header}");
                lines.find_map(|l| l.strip_prefix("Rss:")).unwrap().split_whitespace().next().unwrap().parse::<usize>().unwrap()
            };
            let write = |byte| {
                // SAFETY: this test owns the entire reservation and never executes it.
                unsafe {
                    try_fill_code(rx, len, |b| b.fill(byte)).unwrap();
                    try_sync_icache(rx, len).unwrap();
                }
            };
            let check = |byte| {
                // SAFETY: the RX view remains live and the write has completed.
                let bytes = unsafe { std::slice::from_raw_parts(rx as *const u8, len) };
                assert!(bytes.iter().all(|&b| b == byte));
            };
            write(0x5a);
            check(0x5a);
            let before = rss(rw, "rw-s");
            assert_eq!(before, 3 * page / 1024);
            super::release_rw_alias(rx + 1, len - 1);
            let interior = rss(rw, "rw-s");
            assert_eq!(interior, 2 * page / 1024);
            super::release_rw_alias_whole(rx, len);
            let after = rss(rw, "rw-s");
            let executable = rss(rx, "r-xs");
            assert_eq!(after, 0);
            assert_eq!(executable, before);
            check(0x5a);
            write(0xa5);
            check(0xa5);
            let rewritten = rss(rw, "rw-s");
            assert_eq!(rewritten, before);
            eprintln!("memfd smaps KiB: rw={before} interior={interior} whole={after} rx={executable} rewritten={rewritten}");
        }

        /// The bytes of [lo, hi) the overcommit accounting charged (/proc/self/smaps: the
        /// mappings flagged `ac`) and the bytes mapped there at all.
        fn charged(lo: u64, hi: u64) -> (u64, u64) {
            let smaps = std::fs::read_to_string("/proc/self/smaps").unwrap();
            let (mut charged, mut mapped, mut cur) = (0, 0, None);
            for line in smaps.lines() {
                let range = line.split(' ').next().and_then(|r| r.split_once('-')).and_then(|(a, b)| Some((u64::from_str_radix(a, 16).ok()?, u64::from_str_radix(b, 16).ok()?)));
                if let Some((a, b)) = range.filter(|_| !line.starts_with("VmFlags")) {
                    // (its part in [lo, hi): a neighbour of the same kind may be merged with it)
                    cur = (a < hi && b > lo).then(|| b.min(hi) - a.max(lo));
                    mapped += cur.unwrap_or(0);
                } else if let (Some(len), Some(flags)) = (cur, line.strip_prefix("VmFlags:")) {
                    if flags.split_whitespace().any(|f| f == "ac") {
                        charged += len;
                    }
                }
            }
            (charged, mapped)
        }

        /// A unit's reservation is charged only for its data part, with W^X views and with the
        /// one RWX view alike, so one larger than the machine's RAM and swap together is taken:
        /// charged whole at its mmap (arm64's code window and data, 4 GB), the overcommit
        /// heuristic refuses it where RAM and swap are less (a phone, a headset).
        #[test]
        fn a_reservation_charges_only_its_data_part() {
            isolated_test!(a_reservation_charges_only_its_data_part);
            let meminfo = std::fs::read_to_string("/proc/meminfo").unwrap();
            let kb = |key: &str| meminfo.lines().find_map(|l| l.strip_prefix(key)?.trim().strip_suffix(" kB")?.trim().parse::<u64>().ok()).unwrap_or(0) << 10;
            let huge = 2u64 << 20;
            let code = ((kb("MemTotal:") + kb("SwapTotal:") + (1 << 30) + huge - 1) & !(huge - 1)) as usize;
            let rest = 64usize << 20;
            // the addresses as they are taken, before the code part has a view
            let base = super::reserve_parts(None, code, rest).unwrap();
            assert_eq!(charged(base, base + (code + rest) as u64), (rest as u64, (code + rest) as u64), "taken whole, charged for its data part");
            unsafe { super::munmap(base as *mut u8, code + rest) };
            for single_view in [false, true] {
                super::WX_FAILED.store(single_view, std::sync::atomic::Ordering::Relaxed);
                let base = super::reserve(code, rest);
                let (charged, mapped) = charged(base, base + (code + rest) as u64);
                assert_eq!(mapped, (code + rest) as u64, "all of it is taken (single view: {single_view})");
                assert_eq!(charged, rest as u64, "only the data part is charged (single view: {single_view})");
                super::release(base, code, rest);
            }
        }
    }

    pub fn reserve_at(at: u64, code: usize, rest: usize) -> u64 {
        match reserve_parts(Some(at), code, rest) {
            Ok(_) => {}
            Err(super::CodeMemError::OutOfMemory) => return 0,
            Err(e) => super::reservation_refused(e, code, rest),
        }
        crate::memstat::name_mapping(at as usize + code, rest, c"relax-jit-data");
        if let Err(e) = make_code(at, code) {
            unsafe { munmap(at as *mut u8, code + rest) };
            super::reservation_refused(e, code, rest);
        }
        if code_rw_of(at).is_none() {
            crate::memstat::name_mapping(at as usize, code, c"relax-jit-code");
        }
        at
    }

    /// Gives a reservation back: its code views (the alias and the memfd go) and the rest.
    pub fn release(base: u64, code: usize, rest: usize) {
        super::drop_bands(base, base + code as u64);
        {
            let _g = REGIONS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let n = REGIONS_N.load(Ordering::Acquire);
            for (r, fd) in REGIONS[..n].iter().zip(&REGION_FD[..n]) {
                if r[0].load(Ordering::Relaxed) == base && r[1].load(Ordering::Relaxed) != 0 {
                    let rw = r[2].load(Ordering::Relaxed);
                    r[1].store(0, Ordering::Release);
                    // (the alias's addresses are the system's again: an empty slot names none)
                    r[2].store(0, Ordering::Relaxed);
                    unsafe {
                        munmap(rw as *mut u8, code);
                        close(fd.swap(-1, Ordering::Relaxed) as i32);
                    }
                    break;
                }
            }
        }
        super::unix::retire(base, code + rest);
    }

    /// unix::prefault for code memory too: a W^X range's pages are made in its RW alias (which
    /// the write goes through) and mapped in its RX view (read: the view is not writable).
    pub fn prefault(addr: u64, len: usize) {
        extern "C" {
            fn madvise(addr: *mut u8, len: usize, advice: i32) -> i32;
        }
        const MADV_POPULATE_READ: i32 = 22;
        match code_rw_of(addr) {
            Some(w) => {
                super::unix::prefault(w, len);
                let mask = super::page_size() - 1;
                let lo = addr & !mask;
                let hi = (addr + len as u64 + mask) & !mask;
                if hi > lo {
                    unsafe { madvise(lo as *mut u8, (hi - lo) as usize, MADV_POPULATE_READ) };
                }
            }
            None => super::unix::prefault(addr, len),
        }
    }

    /// Whether code at `addr` has one read-write-execute view (written where it runs).
    pub(super) fn single_code_view(addr: u64) -> bool {
        code_rw_of(addr).is_none()
    }

    /// Where code bytes at `addr` are written: the RW alias, or (single RWX view) the address.
    #[inline]
    #[track_caller]
    fn writable(addr: u64, len: usize) -> u64 {
        match code_rw_of(addr) {
            Some(w) => {
                debug_assert!(code_rw_of(addr + len.max(1) as u64 - 1) == Some(w + len.max(1) as u64 - 1), "code write across regions at {:#x}", addr);
                w
            }
            None if !wx() || WX_FAILED.load(Ordering::Relaxed) => addr,
            None => panic!("write_code: {:#x} is not code memory", addr),
        }
    }

    /// Writes machine code: a copy through the RW alias, then the icache flush for the RX range.
    #[track_caller]
    pub unsafe fn write_code(addr: u64, b: &[u8]) {
        std::ptr::copy_nonoverlapping(b.as_ptr(), writable(addr, b.len()) as *mut u8, b.len());
        flush_icache(addr, b.len());
    }

    /// Writes `len` bytes of machine code at `addr` in place (`fill` gets them writable, through
    /// the RW alias; what they hold before is unspecified), as `write_code` would.
    #[track_caller]
    pub unsafe fn fill_code(addr: u64, len: usize, fill: impl FnOnce(&mut [u8])) {
        fill(std::slice::from_raw_parts_mut(writable(addr, len) as *mut u8, len));
        flush_icache(addr, len);
    }

    /// Makes the instruction cache see code just written at [start, end) (what libgcc's
    /// __clear_cache does; bionic has no such symbol): clean the data cache to the point of
    /// unification, then invalidate the instruction cache, by the line sizes CTR_EL0 reports.
    #[cfg(target_arch = "aarch64")]
    unsafe fn clear_cache(start: usize, end: usize) {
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

    /// `write_code` in two halves, for a write while the code's pages are out of reach (a trap
    /// fill, invalid.rs): where bytes [addr, addr + len) are written (the RW alias; with one view,
    /// the address) ...
    #[track_caller]
    pub fn code_alias(addr: u64, len: usize) -> u64 {
        writable(addr, len)
    }

    /// ... and the instruction cache told of what was written there (`addr` readable).
    pub unsafe fn flush_code(addr: u64, len: usize) {
        flush_icache(addr, len);
    }

    /// aarch64 does not keep the instruction cache coherent with data writes (x86-64 does).
    #[inline(always)]
    unsafe fn flush_icache(addr: u64, len: usize) {
        #[cfg(target_arch = "aarch64")]
        {
            clear_cache(addr as usize, addr as usize + len);
        }
        #[cfg(not(target_arch = "aarch64"))]
        let _ = (addr, len);
    }
}

/// macOS (Apple Silicon): code memory as two views of the same pages, executed through the
/// RX view (the address everyone uses) and written through the RW view by `write_code`
/// (sys_icache_invalidate after a write). Not MAP_JIT: the program's own
/// `pthread_jit_write_protect_np(0)` (makepad's compute-kernel JIT writing its MAP_JIT pages)
/// flips every MAP_JIT page of the thread to non-executable, which faulted the JIT code making
/// that call.
#[cfg(target_vendor = "apple")]
mod imp {
    pub use super::unix::{alloc_rw, commit, free, guard_page, mem_fns, prefault, CODE_TAIL};
    use super::unix::mprotect;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    extern "C" {
        fn sys_icache_invalidate(start: *mut u8, len: usize);
        fn mach_task_self() -> u32;
        fn mach_vm_allocate(task: u32, addr: *mut u64, size: u64, flags: i32) -> i32;
        #[allow(clippy::too_many_arguments)]
        fn mach_vm_remap(target: u32, addr: *mut u64, size: u64, mask: u64, flags: i32, src_task: u32, src_addr: u64, copy: i32, cur: *mut i32, max: *mut i32, inherit: u32) -> i32;
        fn pthread_atfork(prepare: Option<extern "C" fn()>, parent: Option<extern "C" fn()>, child: Option<extern "C" fn()>) -> i32;
        fn write(fd: i32, buf: *const core::ffi::c_void, n: usize) -> isize;
        fn _exit(code: i32) -> !;
    }

    /// Code regions: (RX base, size, RW base); append-only, published by CODE_REGIONS_N.
    const CODE_REGIONS_CAP: usize = 64;
    static CODE_REGIONS: [[AtomicU64; 3]; CODE_REGIONS_CAP] = [const { [const { AtomicU64::new(0) }; 3] }; CODE_REGIONS_CAP];
    static CODE_REGIONS_N: AtomicUsize = AtomicUsize::new(0);
    static CODE_REGIONS_LOCK: relax_session::sync::Mutex<()> = relax_session::sync::Mutex::new(());

    /// After fork() the child has its own copy-on-write copy of each RW view, but no RX view
    /// (it is mapped VM_INHERIT_NONE: an inherited alias would share or copy the parent's pages
    /// and stop tracking the child's RW copy). The child handler maps the RX alias again, at the
    /// same address, onto the child's RW pages, so forked children run (and compile) their own code.
    extern "C" fn code_regions_after_fork() {
        const VM_FLAGS_FIXED: i32 = 0;
        const VM_INHERIT_NONE: u32 = 2;
        let n = CODE_REGIONS_N.load(Ordering::Acquire);
        unsafe {
            let task = mach_task_self();
            for r in &CODE_REGIONS[..n] {
                let (context, size, rw) = (r[0].load(Ordering::Relaxed), r[1].load(Ordering::Relaxed), r[2].load(Ordering::Relaxed));
                // released
                if size == 0 {
                    continue;
                }
                let mut at = context;
                let (mut cur, mut max) = (0i32, 0i32);
                if mach_vm_remap(task, &mut at, size, 0, VM_FLAGS_FIXED, task, rw, 0, &mut cur, &mut max, VM_INHERIT_NONE) != 0 || at != context || mprotect(context as *mut u8, size as usize, 5) != 0 {
                    let msg = b"relax: forked child cannot map its code memory, exiting\n";
                    write(2, msg.as_ptr().cast(), msg.len());
                    _exit(134);
                }
            }
            // A sealed band's pages past its frontier stay inaccessible, as no seal has published
            // them (`super::reserve_sealed_band`). A page below it that a parent thread had not
            // sealed yet is no thread's here: nothing publishes into it.
            for b in &super::BANDS[..super::BANDS_N.load(Ordering::Acquire)] {
                let (end, frontier) = (b[1].load(Ordering::Relaxed), b[2].load(Ordering::Relaxed));
                if end > frontier && mprotect(frontier as *mut u8, (end - frontier) as usize, 0) != 0 {
                    let msg = b"relax: forked child cannot hold back its sealed code band, exiting\n";
                    write(2, msg.as_ptr().cast(), msg.len());
                    _exit(134);
                }
            }
            // The child inherits the current thread's synchronized targets.
            // Re-establish that synchronization after mapping their RX views.
            #[cfg(all(target_os = "macos", target_arch = "aarch64", not(relax), not(feature = "makepados")))]
            core::arch::asm!("isb", options(nostack, preserves_flags));
        }
    }

    /// One reservation for a unit: `code` bytes of code memory (RX view, written through its RW
    /// alias) at the start, then `rest` bytes of plain read-write memory right after it, so code
    /// can reach its table, data and statics pc-relatively. Returns the base; an error leaves
    /// nothing mapped.
    pub(super) fn try_reserve(code: usize, rest: usize) -> Result<u64, super::CodeMemError> { try_reserve_sparing(code, rest, 0) }

    /// [`try_reserve`] that leaves `spare` code regions free.
    pub(super) fn try_reserve_sparing(code: usize, rest: usize, spare: usize) -> Result<u64, super::CodeMemError> {
        const VM_FLAGS_ANYWHERE: i32 = 1;
        unsafe {
            let task = mach_task_self();
            let mut base: u64 = 0;
            if mach_vm_allocate(task, &mut base, (code + rest) as u64, VM_FLAGS_ANYWHERE) != 0 {
                return Err(super::CodeMemError::OutOfMemory);
            }
            // no-codegen: the code part stays plain read-write memory (never executed)
            if super::no_codegen() {
                return Ok(base);
            }
            if let Err(e) = code_alloc_at(code, base, spare) {
                free(base, code + rest);
                return Err(e);
            }
            Ok(base)
        }
    }

    pub fn reserve(code: usize, rest: usize) -> u64 {
        try_reserve(code, rest).unwrap_or_else(|e| super::reservation_refused(e, code, rest))
    }

    /// `reserve` at exactly `at` (the wasm32 web target's window, web32.rs); 0 when the range is
    /// taken.
    pub fn reserve_at(at: u64, code: usize, rest: usize) -> u64 {
        const VM_FLAGS_FIXED: i32 = 0;
        unsafe {
            let task = mach_task_self();
            let mut base: u64 = at;
            if mach_vm_allocate(task, &mut base, (code + rest) as u64, VM_FLAGS_FIXED) != 0 || base != at {
                return 0;
            }
            if super::no_codegen() {
                return base;
            }
            if let Err(e) = code_alloc_at(code, base, 0) {
                super::reservation_refused(e, code, rest);
            }
            base
        }
    }

    /// Gives a reservation back: both views of its code pages and the rest. Its code region
    /// slot is emptied first (size 0: no lookup or forked child sees it) and reused by the next
    /// code region.
    pub fn release(base: u64, code: usize, rest: usize) {
        super::drop_bands(base, base + code as u64);
        let _g = CODE_REGIONS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let n = CODE_REGIONS_N.load(Ordering::Acquire);
        for r in &CODE_REGIONS[..n] {
            if r[0].load(Ordering::Relaxed) == base && r[1].load(Ordering::Relaxed) != 0 {
                let rw = r[2].load(Ordering::Relaxed);
                r[1].store(0, Ordering::Release);
                // (the alias's addresses are the system's again: an empty slot names none)
                r[2].store(0, Ordering::Relaxed);
                // the RW alias is never executed: it goes
                free(rw, code);
                break;
            }
        }
        super::unix::retire(base, code + rest);
    }

    /// How many more code regions this process can have. Under `CODE_REGIONS_LOCK` nothing takes one
    /// meanwhile.
    pub(super) fn code_regions_free() -> usize {
        CODE_REGIONS.iter().filter(|r| r[1].load(Ordering::Acquire) == 0).count()
    }

    /// Code memory whose RX view replaces the pages at `at` (a reservation's own). On an error no
    /// RW view is left, and `at`'s range is still the caller's to free. `spare`: how many regions it
    /// leaves free.
    fn code_alloc_at(size: usize, at: u64, spare: usize) -> Result<(), super::CodeMemError> {
        static ATFORK: std::sync::Once = std::sync::Once::new();
        ATFORK.call_once(|| unsafe {
            pthread_atfork(None, None, Some(code_regions_after_fork));
        });
        const VM_FLAGS_ANYWHERE: i32 = 1;
        const VM_INHERIT_NONE: u32 = 2;
        let _g = CODE_REGIONS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if spare != 0 && code_regions_free() <= spare { return Err(super::CodeMemError::OutOfMemory); }
        let used = CODE_REGIONS_N.load(Ordering::Acquire);
        // a slot a released reservation emptied, else the next one
        let n = CODE_REGIONS[..used].iter().position(|r| r[1].load(Ordering::Acquire) == 0).unwrap_or(used);
        if n == CODE_REGIONS_CAP {
            eprintln!("relax run: code memory: more than {} regions", CODE_REGIONS_CAP);
            return Err(super::CodeMemError::OutOfMemory);
        }
        unsafe {
            let task = mach_task_self();
            let mut rw: u64 = 0;
            if mach_vm_allocate(task, &mut rw, size as u64, VM_FLAGS_ANYWHERE) != 0 {
                return Err(super::CodeMemError::OutOfMemory);
            }
            // the second view shares the pages (copy = false); a failed overwrite keeps the old
            // pages, as the kernel puts them back
            const VM_FLAGS_FIXED_OVERWRITE: i32 = 0x4000;
            let mut context: u64 = at;
            let (mut cur, mut max) = (0i32, 0i32);
            if mach_vm_remap(task, &mut context, size as u64, 0, VM_FLAGS_FIXED_OVERWRITE, task, rw, 0, &mut cur, &mut max, VM_INHERIT_NONE) != 0 {
                free(rw, size);
                return Err(super::CodeMemError::OutOfMemory);
            }
            debug_assert_eq!(context, at, "reservation: code view not at the base");
            if mprotect(at as *mut u8, size, 5) != 0 {
                free(rw, size);
                return Err(super::CodeMemError::ProtectFailed);
            }
            // the size last: a slot with a size has its views
            CODE_REGIONS[n][0].store(at, Ordering::Relaxed);
            CODE_REGIONS[n][2].store(rw, Ordering::Relaxed);
            CODE_REGIONS[n][1].store(size as u64, Ordering::Release);
            if n == used {
                CODE_REGIONS_N.store(n + 1, Ordering::Release);
            }
            Ok(())
        }
    }

    /// The RW view of code address `addr`, if it is code memory.
    fn code_rw_of(addr: u64) -> Option<u64> {
        let n = CODE_REGIONS_N.load(Ordering::Acquire);
        for r in &CODE_REGIONS[..n] {
            let size = r[1].load(Ordering::Acquire);
            let base = r[0].load(Ordering::Relaxed);
            if addr >= base && addr - base < size {
                return Some(addr - base + r[2].load(Ordering::Relaxed));
            }
        }
        None
    }

    /// Whether code at `addr` has one read-write-execute view (never here: the RW alias is the
    /// only way code is written).
    pub(super) fn single_code_view(_addr: u64) -> bool {
        false
    }

    pub(super) fn code_caps() -> super::CodeMemCaps {
        super::CodeMemCaps { strict_wx: true, checked_sync: true }
    }

    /// Where code [addr, addr + len) is written: its RW view, when one region holds all of it.
    pub(super) fn code_rw_span(addr: u64, len: usize) -> Option<u64> {
        super::rw_span(addr, len, code_rw_of)
    }

    /// sys_icache_invalidate, which cannot fail.
    pub(super) unsafe fn sync_icache_checked(addr: u64, len: usize) -> Result<(), super::CodeMemError> {
        icache_synced(addr, len);
        Ok(())
    }

    /// The instruction cache told of code written at [addr, addr + len) (readable), then the code
    /// epoch bumped: every write of code here ends in this, so no thread's receiver skips its
    /// `isb` for code written after the epoch it synchronised at.
    unsafe fn icache_synced(addr: u64, len: usize) {
        sys_icache_invalidate(addr as *mut u8, len);
        super::bump_code_sync_epoch();
    }

    /// `Seal::Pages` for [addr, addr + len): whole pages of a band that nothing could fetch from
    /// since it was taken. Readable first, so the instruction cache can be told of their code
    /// (`sys_icache_invalidate` knows what this machine's caches need; EL0 may not read
    /// `CTR_EL0` here), then executable. A refused protection leaves them not executable.
    #[cfg(target_arch = "aarch64")]
    pub(super) unsafe fn seal_band_pages(addr: u64, len: usize) -> Result<(), super::CodeMemError> {
        const PROT_READ: i32 = 1;
        if mprotect(addr as *mut u8, len, PROT_READ) != 0 {
            return Err(super::CodeMemError::ProtectFailed);
        }
        sys_icache_invalidate(addr as *mut u8, len);
        if mprotect(addr as *mut u8, len, 5) != 0 {
            return Err(super::CodeMemError::ProtectFailed);
        }
        Ok(())
    }

    /// Writes machine code: copies through the RW view, then invalidates the instruction cache
    /// for the RX range.
    #[track_caller]
    pub unsafe fn write_code(addr: u64, b: &[u8]) {
        if super::no_codegen() {
            super::refuse_code("write_code", addr, b.len());
        }
        let w = match code_rw_of(addr) {
            Some(w) => w,
            None => panic!("write_code: {:#x} is not code memory", addr),
        };
        std::ptr::copy_nonoverlapping(b.as_ptr(), w as *mut u8, b.len());
        icache_synced(addr, b.len());
    }

    /// Writes `len` bytes of machine code at `addr` in place through the RW view (`fill` gets
    /// them writable; what they hold before is unspecified), then invalidates the instruction
    /// cache for the RX range, as `write_code` does.
    #[track_caller]
    pub unsafe fn fill_code(addr: u64, len: usize, fill: impl FnOnce(&mut [u8])) {
        if super::no_codegen() {
            super::refuse_code("fill_code", addr, len);
        }
        let w = match code_rw_of(addr) {
            Some(w) => w,
            None => panic!("fill_code: {:#x} is not code memory", addr),
        };
        fill(std::slice::from_raw_parts_mut(w as *mut u8, len));
        icache_synced(addr, len);
    }

    /// `write_code` in two halves, for a write while the code's pages are out of reach (a trap
    /// fill, invalid.rs): where bytes [addr, addr + len) are written (the RW view) ...
    #[track_caller]
    pub fn code_alias(addr: u64, len: usize) -> u64 {
        if super::no_codegen() {
            super::refuse_code("code_alias", addr, len);
        }
        match code_rw_of(addr) {
            Some(w) => w,
            None => panic!("code_alias: {:#x} is not code memory", addr),
        }
    }

    /// ... and the instruction cache told of what was written there (`addr` readable).
    pub unsafe fn flush_code(addr: u64, len: usize) {
        icache_synced(addr, len);
    }
}

/// Windows: one reservation (MEM_RESERVE) whose pages are committed on demand in 1 MB granules
/// (`commit`, called by the unit's bump allocators and for its fixed parts) -- committing the
/// whole 1.8 GB up front would charge it against the commit limit. Code pages are committed
/// read-write-execute (no W^X: Windows allows RWX for ordinary processes; ACG-enabled hosts are
/// not supported), the rest read-write.
#[cfg(windows)]
mod imp {
    use crate::os::win32::*;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    const GRANULE: u64 = 1 << 20;
    /// the last page of the code area holds its unwind table entry (register_unwind)
    pub const CODE_TAIL: u64 = 4096;
    const REGIONS: usize = 1024;
    /// (base, code bytes, total bytes, RW alias of the code or 0, section handle) of each
    /// reservation; lookups read entries without the lock. A released one's slot is emptied
    /// (total 0: no lookup sees it) and reused by the next reservation.
    static RES: [[AtomicU64; 5]; REGIONS] = [const { [const { AtomicU64::new(0) }; 5] }; REGIONS];
    /// Per reservation: where its ended code starts (`end_code_committed`), 0: it runs.
    static ENDED_FROM: [AtomicU64; REGIONS] = [const { AtomicU64::new(0) }; REGIONS];
    static RES_N: AtomicUsize = AtomicUsize::new(0);

    // W^X (JITSAFE fix 15): the code part of a reservation is two views of one pagefile-backed
    // section -- read-execute at the code addresses (what everyone calls and patches by address)
    // and a read-write alias elsewhere that only write_code / fill_code / the unwind entry write
    // through. The views replace a placeholder (VirtualAlloc2 / MapViewOfFile3), so the code
    // stays right below the reservation's data. No page is writable and executable at once.
    // RELAX_WX=0, or a system without placeholders / sections, keeps one
    // PAGE_EXECUTE_READWRITE view.
    fn wx() -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| !std::env::var_os("RELAX_WX").is_some_and(|v| v == "0"))
    }
    static WX_FAILED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    /// [base, base + code + rest) with the code part as an RX view and an RW alias of one
    /// section: (base, alias, section). None: no placeholders here or `at` unavailable (nothing is left reserved).
    unsafe fn reserve_views(at: Option<u64>, code: usize, rest: usize) -> Option<(u64, u64, u64)> {
        let me = GetCurrentProcess();
        let total = code + rest;
        let hint = at.map_or(std::ptr::null_mut(), |a| a as *mut u8);
        let base = VirtualAlloc2(me, hint, total, MEM_RESERVE | MEM_RESERVE_PLACEHOLDER, PAGE_NOACCESS, std::ptr::null_mut(), 0);
        if base.is_null() {
            return None;
        }
        if at.is_some_and(|a| base as u64 != a) {
            VirtualFree(base, 0, MEM_RELEASE);
            return None;
        }
        // the code placeholder and the rest's
        if rest != 0 && VirtualFree(base, code, MEM_RELEASE | MEM_PRESERVE_PLACEHOLDER) == 0 {
            VirtualFree(base, 0, MEM_RELEASE);
            return None;
        }
        let undo = |code_too: bool| {
            if code_too {
                VirtualFree(base, 0, MEM_RELEASE);
            }
            if rest != 0 {
                VirtualFree(base.add(code), 0, MEM_RELEASE);
            }
        };
        let sec = CreateFileMappingW(INVALID_HANDLE_VALUE, std::ptr::null(), PAGE_EXECUTE_READWRITE | SEC_RESERVE, (code as u64 >> 32) as u32, code as u32, std::ptr::null());
        if sec == 0 {
            undo(true);
            return None;
        }
        let rx = MapViewOfFile3(sec, me, base, 0, code, MEM_REPLACE_PLACEHOLDER, PAGE_EXECUTE_READ, std::ptr::null_mut(), 0);
        if rx != base {
            CloseHandle(sec);
            undo(true);
            return None;
        }
        let rw = MapViewOfFile3(sec, me, std::ptr::null_mut(), 0, code, 0, PAGE_READWRITE, std::ptr::null_mut(), 0);
        let rest_ok = rest == 0 || VirtualAlloc2(me, base.add(code), rest, MEM_RESERVE | MEM_REPLACE_PLACEHOLDER, PAGE_NOACCESS, std::ptr::null_mut(), 0) == base.add(code);
        if rw.is_null() || !rest_ok {
            if !rw.is_null() {
                UnmapViewOfFile(rw);
            }
            UnmapViewOfFile2(me, base, 0);
            CloseHandle(sec);
            if !rest_ok && rest != 0 {
                VirtualFree(base.add(code), 0, MEM_RELEASE);
            }
            return None;
        }
        Some((base as u64, rw as u64, sec as u64))
    }

    /// The RW alias of code address `addr` (None: no W^X view holds it).
    fn code_rw_of(addr: u64) -> Option<u64> {
        let n = RES_N.load(Ordering::Acquire);
        for r in &RES[..n] {
            if r[2].load(Ordering::Acquire) == 0 {
                continue;
            }
            let (base, code, rw) = (r[0].load(Ordering::Relaxed), r[1].load(Ordering::Relaxed), r[3].load(Ordering::Relaxed));
            if rw != 0 && addr >= base && addr - base < code {
                return Some(addr - base + rw);
            }
        }
        None
    }

    /// Whether code at `addr` has one read-write-execute view (written where it runs).
    pub(super) fn single_code_view(addr: u64) -> bool {
        code_rw_of(addr).is_none()
    }

    pub(super) fn code_caps() -> super::CodeMemCaps {
        super::CodeMemCaps { strict_wx: wx() && !WX_FAILED.load(Ordering::Relaxed), checked_sync: true }
    }

    /// Where code [addr, addr + len) is written: its RW alias when one reservation holds all of
    /// it, else (code has one read-write-execute view here) the address itself.
    pub(super) fn code_rw_span(addr: u64, len: usize) -> Option<u64> {
        match code_rw_of(addr) {
            Some(_) => super::rw_span(addr, len, code_rw_of),
            None if !wx() || WX_FAILED.load(Ordering::Relaxed) => Some(addr),
            None => None,
        }
    }

    /// FlushInstructionCache, which says whether it flushed.
    pub(super) unsafe fn sync_icache_checked(addr: u64, len: usize) -> Result<(), super::CodeMemError> {
        if FlushInstructionCache(GetCurrentProcess(), addr as *const u8, len) == 0 {
            return Err(super::CodeMemError::SyncFailed);
        }
        Ok(())
    }

    /// `write_code` in two halves, for a write while the code's pages are out of reach (a trap
    /// fill, invalid.rs): where bytes [addr, addr + len) are written (the RW alias; with one view,
    /// the address) ...
    #[track_caller]
    pub fn code_alias(addr: u64, _len: usize) -> u64 {
        writable(addr)
    }

    /// ... and the instruction cache told of what was written there.
    pub unsafe fn flush_code(addr: u64, len: usize) {
        FlushInstructionCache(GetCurrentProcess(), addr as *const u8, len);
    }

    /// Where code bytes at `addr` are written: the RW alias, or (single RWX view) the address.
    #[track_caller]
    fn writable(addr: u64) -> u64 {
        match code_rw_of(addr) {
            Some(w) => w,
            None if !wx() || WX_FAILED.load(Ordering::Relaxed) => addr,
            None => panic!("write_code: {:#x} is not code memory", addr),
        }
    }
    /// committed granules: one bit each, per reservation (up to 4 GB each)
    static BITS: [[AtomicU64; 64]; REGIONS] = [const { [const { AtomicU64::new(0) }; 64] }; REGIONS];

    /// The code area's function table, a callback (RtlInstallFunctionTableCallback,
    /// `function_entry`): an asm function's own entry (`add_asm_unwind`), else one
    /// RUNTIME_FUNCTION for the whole area, its UNWIND_INFO describing the frame every Relax
    /// function has (`push rbp; mov rbp, rsp; ...`): unwinding a JIT frame sets rsp = rbp, pops
    /// rbp and returns -- exact for rip / rsp / rbp in every function body, so the SEH
    /// dispatcher and RtlVirtualUnwind walk through JIT frames instead of stopping at them. Not
    /// described: callee-saved registers other than rbp (only a handler that resumes in a frame
    /// above JIT code would need them; Rust panics never cross JIT frames) and the first 4 bytes
    /// of each prologue / frameless glue (there the walk skips one frame).
    fn register_unwind(base: u64, code: usize) -> Result<(), super::CodeMemError> {
        // [RUNTIME_FUNCTION { begin, end, unwind rva }][UNWIND_INFO]: in the last page of the code
        // area, which the unit's code allocator leaves alone (CODE_TAIL)
        let len = code.checked_sub(4096).and_then(|n| u32::try_from(n).ok()).ok_or(super::CodeMemError::InvalidRange)?;
        let at = base + code as u64 - 4096;
        try_commit(at, 4096)?;
        let info_rva = (at - base) as u32 + 16;
        unsafe {
            // written through the RW alias (W^X); the system reads it at `at`
            let rf = writable(at) as *mut u32;
            *rf = 0;
            *rf.add(1) = (code - 4096) as u32;
            *rf.add(2) = info_rva;
            // UNWIND_INFO: version 1, flags 0, prolog 4 bytes, 2 codes, frame register rbp (5) at offset 0
            let ui = (rf as *mut u8).add(16);
            *ui = 1;
            *ui.add(1) = 4;
            *ui.add(2) = 2;
            *ui.add(3) = 5;
            // codes in reverse prologue order: UWOP_SET_FPREG (3) at 4, UWOP_PUSH_NONVOL (0) rbp at 1
            *ui.add(4) = 4;
            *ui.add(5) = 3;
            *ui.add(6) = 1;
            *ui.add(7) = (5 << 4) | 0;
            if RtlInstallFunctionTableCallback(base | 3, base, len, function_entry, at as *mut u8, std::ptr::null()) == 0 {
                eprintln!("relax run: RtlInstallFunctionTableCallback failed for the code area at {:#x}", base);
                return Err(super::CodeMemError::OutOfMemory);
            }
        }
        Ok(())
    }

    /// An asm function's unwind entry (`.seh_proc`, global_asm.rs): its range, and its
    /// RUNTIME_FUNCTION relative to its code area's base.
    #[derive(Clone, Copy)]
    struct AsmEntry {
        begin: u64,
        end: u64,
        rf: [u32; 3],
    }
    /// The asm functions' entries, sorted by address. `function_entry` reads them with no lock
    /// and no allocation (it runs inside exception dispatch and stack walks, on any thread, one
    /// that faulted holding a lock included): a change publishes a new table, and the old one is
    /// never freed (a lookup may be reading it; tables change when a unit places its global asm
    /// or gives its code area back: a few per process).
    static ASM_UNWIND: std::sync::atomic::AtomicPtr<Vec<AsmEntry>> = std::sync::atomic::AtomicPtr::new(std::ptr::null_mut());
    static ASM_UNWIND_LOCK: relax_session::sync::Mutex<()> = relax_session::sync::Mutex::new(());

    /// A code area's function table callback: the entry of the asm function holding `pc`, else
    /// the area's own (`context`, register_unwind).
    unsafe extern "system" fn function_entry(pc: u64, context: *mut u8) -> *mut u32 {
        let t = ASM_UNWIND.load(Ordering::Acquire);
        if !t.is_null() {
            let t = &*t;
            let i = t.partition_point(|e| e.begin <= pc);
            if i > 0 && pc < t[i - 1].end {
                return t[i - 1].rf.as_ptr() as *mut u32;
            }
        }
        context as *mut u32
    }

    fn publish_asm_unwind(change: impl FnOnce(&mut Vec<AsmEntry>)) {
        let _g = ASM_UNWIND_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let old = ASM_UNWIND.load(Ordering::Acquire);
        let mut t = if old.is_null() { Vec::new() } else { unsafe { (*old).clone() } };
        change(&mut t);
        t.sort_unstable_by_key(|e| e.begin);
        ASM_UNWIND.store(Box::into_raw(Box::new(t)), Ordering::Release);
    }

    /// The base of the code area holding `addr`: what its function table's entries are
    /// relative to.
    pub fn code_base(addr: u64) -> Option<u64> {
        let n = RES_N.load(Ordering::Acquire);
        RES[..n].iter().find(|r| r[2].load(Ordering::Acquire) != 0 && addr >= r[0].load(Ordering::Relaxed) && addr - r[0].load(Ordering::Relaxed) < r[1].load(Ordering::Relaxed)).map(|r| r[0].load(Ordering::Relaxed))
    }

    /// Asm functions' own unwind entries: (first byte, byte past the last, UNWIND_INFO) each, in
    /// code memory. Err: one is not, or is out of its code area's reach (RVAs are 32-bit).
    pub fn add_asm_unwind(entries: &[[u64; 3]]) -> Result<(), String> {
        let mut add = Vec::with_capacity(entries.len());
        for &[begin, end, info] in entries {
            let base = code_base(begin).ok_or_else(|| format!("{:#x} is not code memory", begin))?;
            let rva = |a: u64| a.checked_sub(base).and_then(|r| u32::try_from(r).ok()).ok_or_else(|| format!("{:#x} is out of reach of its code area at {:#x}", a, base));
            add.push(AsmEntry { begin, end, rf: [rva(begin)?, rva(end)?, rva(info)?] });
        }
        publish_asm_unwind(|t| t.extend(add));
        Ok(())
    }

    /// reserve / release
    static RES_LOCK: relax_session::sync::Mutex<()> = relax_session::sync::Mutex::new(());

    /// A reservation, or why not: its slot is found first (a full table refuses before anything
    /// is mapped), and a function table that cannot be installed gives the reservation back.
    pub(super) fn try_reserve(code: usize, rest: usize) -> Result<u64, super::CodeMemError> {
        try_reserve_inner(None, code, rest)
    }

    fn try_reserve_inner(at: Option<u64>, code: usize, rest: usize) -> Result<u64, super::CodeMemError> {
        let total = code + rest;
        if total as u64 > 64 * 64 * GRANULE {
            return Err(super::CodeMemError::InvalidRange);
        }
        let _g = RES_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let used = RES_N.load(Ordering::Acquire);
        // a slot a released reservation emptied, else the next one
        let n = RES[..used].iter().position(|r| r[2].load(Ordering::Acquire) == 0).unwrap_or(used);
        if n >= REGIONS {
            eprintln!("relax run: more than {} code reservations in this process", REGIONS);
            return Err(super::CodeMemError::OutOfMemory);
        }
        let mut views = None;
        if code != 0 && wx() && !WX_FAILED.load(Ordering::Relaxed) {
            views = unsafe { reserve_views(at, code, rest) };
            if views.is_none() {
                if at.is_some() {
                    return Err(super::CodeMemError::OutOfMemory);
                }
                WX_FAILED.store(true, Ordering::Relaxed);
                eprintln!("relax run: no placeholder views for W^X code memory here: code pages are read-write-execute");
            }
        }
        let (base, rw, sec) = match views {
            Some(v) => v,
            None => {
                let hint = at.map_or(std::ptr::null_mut(), |a| a as *mut u8);
                let base = unsafe { VirtualAlloc(hint, total, MEM_RESERVE, PAGE_NOACCESS) };
                if base.is_null() {
                    return Err(super::CodeMemError::OutOfMemory);
                }
                if at.is_some_and(|a| base as u64 != a) {
                    unsafe { VirtualFree(base, 0, MEM_RELEASE); }
                    return Err(super::CodeMemError::OutOfMemory);
                }
                (base as u64, 0, 0)
            }
        };
        for w in &BITS[n] {
            w.store(0, Ordering::Relaxed);
        }
        ENDED_FROM[n].store(0, Ordering::SeqCst);
        RES[n][0].store(base, Ordering::Relaxed);
        RES[n][1].store(code as u64, Ordering::Relaxed);
        RES[n][3].store(rw, Ordering::Relaxed);
        RES[n][4].store(sec, Ordering::Relaxed);
        // the size last: an entry with a size is live
        RES[n][2].store(total as u64, Ordering::Release);
        RES_N.store(used.max(n + 1), Ordering::Release);
        drop(_g);
        if let Err(e) = register_unwind(base, code) {
            release(base, code, rest);
            return Err(e);
        }
        Ok(base)
    }

    pub fn reserve(code: usize, rest: usize) -> u64 {
        try_reserve(code, rest).unwrap_or_else(|e| super::reservation_refused(e, code, rest))
    }

    /// `reserve` at exactly `at`; 0 when the range is taken.
    pub fn reserve_at(at: u64, code: usize, rest: usize) -> u64 {
        try_reserve_inner(Some(at), code, rest).unwrap_or(0)
    }

    /// Gives a reservation back (an auxiliary unit dropped mid-run): its function table and asm
    /// unwind entries, its slot (emptied, reused by the next reservation) and its address space.
    pub fn release(base: u64, code: usize, _rest: usize) {
        super::drop_bands(base, base + code as u64);
        let _g = RES_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let n = RES_N.load(Ordering::Acquire);
        for r in 0..n {
            if RES[r][0].load(Ordering::Relaxed) == base && RES[r][2].load(Ordering::Relaxed) != 0 {
                let total = RES[r][2].load(Ordering::Relaxed) as usize;
                let (rw, sec) = (RES[r][3].load(Ordering::Relaxed), RES[r][4].load(Ordering::Relaxed));
                RES[r][2].store(0, Ordering::Release);
                unsafe {
                    RtlDeleteFunctionTable((base | 3) as *const u32);
                    publish_asm_unwind(|t| t.retain(|e| e.begin < base || e.begin - base >= code as u64));
                    // decommitted, still reserved: its addresses are never handed out again
                    // (see unix::retire); W^X views: the alias goes, the RX view becomes a
                    // placeholder again (reserved, nothing maps there unless asked to)
                    if rw != 0 {
                        UnmapViewOfFile(rw as *mut u8);
                        UnmapViewOfFile2(GetCurrentProcess(), base as *mut u8, MEM_PRESERVE_PLACEHOLDER);
                        CloseHandle(sec as HANDLE);
                        if total > code {
                            VirtualFree((base + code as u64) as *mut u8, total - code, MEM_DECOMMIT);
                        }
                    } else {
                        VirtualFree(base as *mut u8, total, MEM_DECOMMIT);
                    }
                }
                return;
            }
        }
    }

    /// `super::end_code`: only committed pages can change, the ones committed later come up
    /// non-executable (`commit`, which reads ENDED_FROM after it sets a granule's bit, as this reads
    /// the bits after it set ENDED_FROM: one of the two protects each granule).
    pub(super) fn end_code_committed(addr: u64, len: usize) -> bool {
        let n = RES_N.load(Ordering::Acquire);
        for r in 0..n {
            let (base, code, rw) = (RES[r][0].load(Ordering::Relaxed), RES[r][1].load(Ordering::Relaxed), RES[r][3].load(Ordering::Relaxed));
            if RES[r][2].load(Ordering::Acquire) == 0 || addr < base || addr - base >= code {
                continue;
            }
            ENDED_FROM[r].store(addr, Ordering::SeqCst);
            let end = addr + len as u64;
            let mut g = (addr - base) / GRANULE;
            while base + g * GRANULE < end {
                if BITS[r][(g / 64) as usize].load(Ordering::SeqCst) & (1u64 << (g % 64)) != 0 {
                    let lo = (base + g * GRANULE).max(addr);
                    let hi = (base + (g + 1) * GRANULE).min(end);
                    let mut old = 0u32;
                    if unsafe { VirtualProtect(lo as *mut u8, (hi - lo) as usize, if rw != 0 { PAGE_READONLY } else { PAGE_READWRITE }, &mut old) } == 0 {
                        return false;
                    }
                }
                g += 1;
            }
            return true;
        }
        false
    }

    /// Committed pages fault in as they are first written (see unix::prefault).
    pub fn prefault(_addr: u64, _len: usize) {}

    /// Makes [addr, addr + len) of a reservation usable (whole granules, once each).
    pub fn commit(addr: u64, len: usize) {
        if try_commit(addr, len).is_err() {
            panic!("out of memory: committing {:#x} (+{:#x})", addr, len);
        }
    }

    /// `commit`, or OutOfMemory: the granules committed before the one that failed stay so.
    fn try_commit(addr: u64, len: usize) -> Result<(), super::CodeMemError> {
        if len == 0 {
            return Ok(());
        }
        let n = RES_N.load(Ordering::Acquire);
        for r in 0..n {
            let total = RES[r][2].load(Ordering::Acquire);
            let (base, code, rw) = (RES[r][0].load(Ordering::Relaxed), RES[r][1].load(Ordering::Relaxed), RES[r][3].load(Ordering::Relaxed));
            if addr < base || addr - base >= total {
                continue;
            }
            let first = (addr - base) / GRANULE;
            let last = (addr - base + len as u64 - 1).min(total - 1) / GRANULE;
            for g in first..=last {
                let (w, b) = ((g / 64) as usize, 1u64 << (g % 64));
                if BITS[r][w].load(Ordering::Acquire) & b != 0 {
                    continue;
                }
                let at = base + g * GRANULE;
                let size = GRANULE.min(base + total - at);
                // the granule's code part and its data part (one of them may be empty)
                let split = (base + code).clamp(at, at + size);
                let (csize, dsize) = ((split - at) as usize, (at + size - split) as usize);
                let mut ok = dsize == 0 || !unsafe { VirtualAlloc(split as *mut u8, dsize, MEM_COMMIT, PAGE_READWRITE) }.is_null();
                if csize != 0 {
                    ok &= if rw != 0 {
                        // the section's pages, committed through the alias (read-write) and the
                        // code view (read-execute)
                        unsafe { !VirtualAlloc((rw + (at - base)) as *mut u8, csize, MEM_COMMIT, PAGE_READWRITE).is_null() && !VirtualAlloc(at as *mut u8, csize, MEM_COMMIT, PAGE_EXECUTE_READ).is_null() }
                    } else {
                        !unsafe { VirtualAlloc(at as *mut u8, csize, MEM_COMMIT, PAGE_EXECUTE_READWRITE) }.is_null()
                    };
                }
                if !ok {
                    return Err(super::CodeMemError::OutOfMemory);
                }
                BITS[r][w].fetch_or(b, Ordering::AcqRel);
                // the run ended while this was being committed, or before: nothing runs here
                let from = ENDED_FROM[r].load(Ordering::SeqCst);
                if from != 0 && csize != 0 && split > from {
                    let lo = at.max(from);
                    let mut old = 0u32;
                    unsafe { VirtualProtect(lo as *mut u8, (split - lo) as usize, if rw != 0 { PAGE_READONLY } else { PAGE_READWRITE }, &mut old) };
                }
            }
            return Ok(());
        }
        Ok(())
    }

    pub fn alloc_rw(size: usize) -> u64 {
        let p = unsafe { VirtualAlloc(std::ptr::null_mut(), size, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) };
        if p.is_null() {
            panic!("VirtualAlloc failed");
        }
        p as u64
    }

    pub fn free(addr: u64, _len: usize) {
        unsafe {
            VirtualFree(addr as *mut u8, 0, MEM_RELEASE);
        }
    }

    /// Writes machine code: a copy through the RW alias (W^X; the RWX view itself without it),
    /// then the instruction cache flush the docs ask for after writing code (FlushInstructionCache).
    #[track_caller]
    pub unsafe fn write_code(addr: u64, b: &[u8]) {
        std::ptr::copy_nonoverlapping(b.as_ptr(), writable(addr) as *mut u8, b.len());
        FlushInstructionCache(GetCurrentProcess(), addr as *const u8, b.len());
    }

    /// Writes `len` bytes of machine code at `addr` in place (`fill` gets them writable; what
    /// they hold before is unspecified), as `write_code` would.
    #[track_caller]
    pub unsafe fn fill_code(addr: u64, len: usize, fill: impl FnOnce(&mut [u8])) {
        fill(std::slice::from_raw_parts_mut(writable(addr) as *mut u8, len));
        FlushInstructionCache(GetCurrentProcess(), addr as *const u8, len);
    }

    rt_fn! {
        leaf fn rt_memcpy(d: *mut u8, s: *const u8, n: usize) -> *mut u8 {
            unsafe { std::ptr::copy_nonoverlapping(s, d, n) };
            d
        }
    }
    rt_fn! {
        leaf fn rt_memmove(d: *mut u8, s: *const u8, n: usize) -> *mut u8 {
            unsafe { std::ptr::copy(s, d, n) };
            d
        }
    }
    rt_fn! {
        leaf fn rt_memset(d: *mut u8, c: i32, n: usize) -> *mut u8 {
            unsafe { std::ptr::write_bytes(d, c as u8, n) };
            d
        }
    }

    /// memcpy / memmove / memset in Relax's convention (SysV): the C runtime's are Win64.
    pub fn mem_fns() -> (u64, u64, u64) {
        (rt_memcpy as *const () as usize as u64, rt_memmove as *const () as usize as u64, rt_memset as *const () as usize as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::inject::{self, Op};
    use super::{code_mem_caps, code_sync_epoch_addr, commit, page_size, reserve_sealed_band, seal_and_sync_code_pages, seal_kind, sealed_code};
    use super::{try_reserve_code, try_sync_icache, try_sync_icache_all, try_write_code, CodeMemError, CodeReservation, Seal};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    /// `fn() -> u32` returning 42: what a valid write and sync leave runnable.
    #[cfg(target_arch = "x86_64")]
    const RET_42: &[u8] = &[0xb8, 42, 0, 0, 0, 0xc3]; // mov eax, 42; ret
    #[cfg(target_arch = "aarch64")]
    const RET_42: &[u8] = &[0x40, 0x05, 0x80, 0x52, 0xc0, 0x03, 0x5f, 0xd6]; // mov w0, #42; ret

    /// Two pages of code (Windows keeps the last one for the area's function table), the first
    /// committed, and `rest` bytes of data after them.
    fn reserve_with(rest: usize) -> CodeReservation {
        let page = page_size() as usize;
        let r = try_reserve_code(2 * page, rest).expect("code memory");
        commit(r.base(), page);
        r
    }

    fn reserve() -> CodeReservation {
        reserve_with(0)
    }

    /// However many take what can be done without at once, the places for the units to come stay free.
    #[test]
    fn spare_places_stay_free_when_many_take_at_once() {
        isolated_test!(spare_places_stay_free_when_many_take_at_once);
        if seal_kind() == Seal::None { return; }
        let free = || {
            #[cfg(target_vendor = "apple")]
            return super::bands_free().min(super::imp::code_regions_free());
            #[cfg(not(target_vendor = "apple"))]
            super::bands_free()
        };
        let page = page_size() as usize;
        let take = || super::try_reserve_spare_band(page);
        let mut taken: Vec<_> = std::iter::from_fn(take).collect();
        assert_eq!(free(), super::SPARE_REGIONS);
        // One more than may stay: of all that want it, one gets it. They meet at the lock, past
        // whatever was looked at before it.
        taken.pop();
        let got: Vec<_> = std::thread::scope(|s| {
            let held = super::BANDS_LOCK.lock().unwrap();
            let all: Vec<_> = (0..8).map(|_| s.spawn(take)).collect();
            std::thread::sleep(std::time::Duration::from_millis(50));
            drop(held);
            all.into_iter().filter_map(|t| t.join().unwrap()).collect()
        });
        assert_eq!((got.len(), free()), (1, super::SPARE_REGIONS));
    }

    /// A launch's publication, as a linker publishes a target: its code written, synced, and only
    /// then its address set in `slot`. An error publishes nothing.
    fn publish(r: &CodeReservation, code: &[u8], slot: &AtomicU64) -> Result<(), CodeMemError> {
        unsafe {
            try_write_code(r.base(), code)?;
            try_sync_icache(r.base(), code.len())?;
        }
        slot.store(r.base(), Ordering::Release);
        Ok(())
    }

    fn run(slot: &AtomicU64) -> u32 {
        let f: rt_fn_ty!(fn() -> u32) = unsafe { std::mem::transmute(slot.load(Ordering::Acquire) as usize) };
        f()
    }

    fn untouched(r: &CodeReservation) -> bool {
        unsafe { std::slice::from_raw_parts(r.base() as *const u8, page_size() as usize) }.iter().all(|&b| b == 0)
    }

    /// Empty, overflowing and partial ranges are refused before any effect, and so is a
    /// reservation with no code part or one of no whole number of pages.
    #[test]
    fn checked_calls_refuse_bad_ranges() {
        let page = page_size() as usize;
        assert_eq!(try_reserve_code(0, page).err(), Some(CodeMemError::InvalidRange), "no code part");
        assert_eq!(try_reserve_code(page + 1, 0).err(), Some(CodeMemError::InvalidRange), "a code part of no whole pages");
        assert_eq!(try_reserve_code(usize::MAX - page + 1, page).err(), Some(CodeMemError::InvalidRange), "a size past the address space");
        // (past the code part is this reservation's own data, never another's code)
        let r = reserve_with(page);
        let end = r.base() + r.code_len() as u64;
        let mut bad = vec![(r.base(), 0, "an empty range"), (0, 4, "address zero"), (u64::MAX - 1, 4, "a range past the address space")];
        if code_mem_caps().strict_wx {
            bad.extend([(end - 2, 4, "a range across the code part's end"), (end, 4, "the data part")]);
        }
        for (addr, len, what) in bad {
            assert_eq!(unsafe { try_write_code(addr, &vec![0xcc; len]) }, Err(CodeMemError::InvalidRange), "write: {what}");
            assert_eq!(unsafe { try_sync_icache(addr, len) }, Err(CodeMemError::InvalidRange), "sync: {what}");
        }
        assert!(untouched(&r), "a refused write writes nothing");
    }

    /// A small code buffer writes, syncs and runs; one publication of several spans is checked
    /// whole before any is synced, and asks its cancel before each.
    #[test]
    fn a_valid_write_syncs_and_runs() {
        let r = reserve();
        let slot = AtomicU64::new(0);
        publish(&r, RET_42, &slot).expect("a small code buffer writes and syncs");
        assert_eq!(unsafe { std::slice::from_raw_parts(r.base() as *const u8, RET_42.len()) }, RET_42, "the code address reads what was written");
        assert_eq!(run(&slot), 42, "the published code runs");
        let spans = [(r.base(), 1), (r.base() + 1, RET_42.len() - 1)];
        assert_eq!(unsafe { try_sync_icache_all(&spans, &relax_pool_wire::NeverCancel) }, Ok(()));
        assert_eq!(unsafe { try_sync_icache_all(&spans, &AtomicBool::new(true)) }, Err(CodeMemError::Cancelled));
        assert_eq!(unsafe { try_sync_icache_all(&[spans[0], (r.base(), 0)], &AtomicBool::new(true)) }, Err(CodeMemError::InvalidRange), "every span is checked before the cancel is asked");
    }

    /// G4: an injected failure of a reserve, a write or a sync publishes nothing and rolls back on
    /// whichever thread meets it, other launches go on, and the next launch succeeds.
    #[test]
    fn injected_failures_publish_nothing_and_roll_back() {
        {
            let fault = inject::fail(Op::Reserve, None, CodeMemError::OutOfMemory);
            assert_eq!(try_reserve_code(2 * page_size() as usize, 0).err(), Some(CodeMemError::OutOfMemory));
            std::thread::scope(|s| s.spawn(|| reserve().base()).join().unwrap());
            assert_eq!(fault.hits(), 1, "only the injecting thread's reservation fails");
        }
        let (good, bad_write, bad_sync) = (reserve(), reserve(), reserve());
        let code = |r: &CodeReservation| Some(r.base()..r.base() + r.code_len() as u64);
        let write_fault = inject::fail(Op::Write, code(&bad_write), CodeMemError::ProtectFailed);
        let sync_fault = inject::fail(Op::Sync, code(&bad_sync), CodeMemError::SyncFailed);
        let slots = [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)];
        let results: Vec<_> = std::thread::scope(|s| {
            let workers: Vec<_> = [&good, &bad_write, &bad_sync].into_iter().zip(&slots).map(|(r, slot)| s.spawn(move || publish(r, RET_42, slot))).collect();
            workers.into_iter().map(|w| w.join().unwrap()).collect()
        });
        assert_eq!(results, [Ok(()), Err(CodeMemError::ProtectFailed), Err(CodeMemError::SyncFailed)]);
        assert_eq!((write_fault.hits(), sync_fault.hits()), (1, 1));
        assert_eq!(run(&slots[0]), 42, "the launch with no fault publishes and runs");
        assert_eq!(slots[1].load(Ordering::Acquire), 0, "a failed write publishes nothing");
        assert_eq!(slots[2].load(Ordering::Acquire), 0, "a failed sync publishes nothing");
        assert!(untouched(&bad_write), "a refused write writes nothing");
        let gone = [bad_write.base(), bad_sync.base()];
        drop((bad_write, bad_sync, write_fault, sync_fault));
        if code_mem_caps().strict_wx {
            for base in gone {
                assert_eq!(unsafe { try_write_code(base, RET_42) }, Err(CodeMemError::InvalidRange), "a failed launch's code memory is given back");
            }
        }
        let (next, slot) = (reserve(), AtomicU64::new(0));
        publish(&next, RET_42, &slot).expect("the next launch publishes");
        assert_eq!(run(&slot), 42);
    }

    /// The protection of the page at `addr` (macOS), None where nothing is mapped.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    fn prot_at(addr: u64) -> Option<i32> {
        super::vm_region(addr).filter(|&(start, _, _)| start <= addr).map(|(_, _, prot)| prot)
    }

    /// A sealed band publishes its pages sealed (`seal_and_sync_code_pages`), and they run; a page
    /// no seal published stays out of every core's reach (macOS: inaccessible); a range outside
    /// the band, or part of a page where pages seal, is refused; a band given back seals no more.
    /// Where nothing seals there is no band.
    #[test]
    fn a_sealed_band_publishes_its_pages_once() {
        let page = page_size();
        let r = try_reserve_code(4 * page as usize, 0).expect("code memory");
        let band = r.base() + page;
        let epoch = || unsafe { &*(code_sync_epoch_addr() as *const AtomicU64) }.load(Ordering::Acquire);
        if seal_kind() == Seal::None {
            assert!(!reserve_sealed_band(band, 2 * page as usize), "no band where nothing seals");
            assert_eq!(unsafe { seal_and_sync_code_pages(band, page as usize) }, Err(CodeMemError::InvalidRange));
            return;
        }
        assert!(!reserve_sealed_band(band + 4, page as usize), "a band is whole pages");
        assert!(reserve_sealed_band(band, 2 * page as usize));
        assert!(sealed_code(band) && sealed_code(band + 2 * page - 1) && !sealed_code(r.base()) && !sealed_code(band + 2 * page));
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        assert_eq!(prot_at(band), Some(0), "a page no seal published is inaccessible");
        unsafe { try_write_code(band, RET_42) }.expect("a band page is written through its writable view");
        assert_eq!(unsafe { seal_and_sync_code_pages(r.base(), page as usize) }, Err(CodeMemError::InvalidRange), "a range outside the band");
        if seal_kind() == Seal::Pages {
            assert_eq!(unsafe { seal_and_sync_code_pages(band, RET_42.len()) }, Err(CodeMemError::InvalidRange), "part of a page");
        }
        let before = epoch();
        unsafe { seal_and_sync_code_pages(band, page as usize) }.expect("a written page seals");
        assert!(epoch() > before, "a seal moves the code epoch");
        assert_eq!(run(&AtomicU64::new(band)), 42, "sealed code runs");
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        assert_eq!((prot_at(band), prot_at(band + page)), (Some(5), Some(0)), "only the sealed page turned executable");
        drop(r);
        assert!(!sealed_code(band), "a band given back seals no more");
    }

    /// A forked child maps its code views executable again (`code_regions_after_fork`), all but
    /// the sealed band's pages that no seal published: those stay inaccessible there too.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    fn a_forked_child_keeps_unsealed_band_pages_inaccessible() {
        extern "C" {
            fn waitpid(pid: i32, status: *mut i32, options: i32) -> i32;
            fn kill(pid: i32, sig: i32) -> i32;
        }
        const WNOHANG: i32 = 1;
        const SIGKILL: i32 = 9;
        let page = page_size();
        let r = try_reserve_code(3 * page as usize, 0).expect("code memory");
        assert!(reserve_sealed_band(r.base(), 3 * page as usize));
        unsafe {
            try_write_code(r.base(), RET_42).unwrap();
            seal_and_sync_code_pages(r.base(), page as usize).unwrap();
        }
        let pid = crate::os::thread::fork();
        if pid == 0 {
            // (the child: no allocation, no lock)
            let code = if prot_at(r.base()) != Some(5) {
                1
            } else if prot_at(r.base() + page) != Some(0) || prot_at(r.base() + 2 * page) != Some(0) {
                2
            } else {
                0
            };
            crate::os::thread::exit_now(code);
        }
        assert!(pid > 0, "fork failed");
        let (mut status, t0) = (0, std::time::Instant::now());
        while unsafe { waitpid(pid, &mut status, WNOHANG) } == 0 {
            if t0.elapsed().as_secs() >= 30 {
                unsafe {
                    kill(pid, SIGKILL);
                    waitpid(pid, &mut status, 0);
                }
                panic!("the forked child did not exit");
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_eq!(status, 0, "child exit {} (1: the sealed page is not executable, 2: an unsealed page is reachable)", status >> 8);
        assert_eq!(run(&AtomicU64::new(r.base())), 42, "the parent runs on");
    }
}
