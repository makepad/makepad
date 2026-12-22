//! PAL handles pin a version of a KV record on the mount on which it was opened.
use super::boot_prof::{self, PalOp};
use super::pal_arm64::{self, bulk_buffer, errno, staging, Kind, Region};
use super::{mm_heap, mmu, sched_arm64, timer, Arm64};
use super::boot_store::{with_store, StoreDev};
#[cfg(feature = "board-apple")]
use super::boot_store::read_shared;
use super::vectors::uaccess::{guest_range_ok, try_copy_from_guest, try_copy_to_guest, EFAULT};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use super::vectors::TrapFrame;
use makepad_os_core::abi::{StoreKvSnap, CORE_PREF_ANY, PAL_MAP_FIXED, PAL_MAP_FIXED_NOREPLACE,
    PAL_PROT_EXEC, PAL_PROT_READ, PAL_PROT_WRITE, SCHED_CLASS_IDLE};
use makepad_os_core::crc32::Crc32;
use makepad_os_core::hal::HalError;
use makepad_os_core::lockdep::rank;
use makepad_os_core::store::inflight::{Claim, InflightTable};
use makepad_os_core::store::mmap_plan::{file_offset_for_va, plan_cluster_window, zero_tail_slice, ClusterPlan};
use makepad_os_core::store::{KvSnapshot, Pin, PinStats, PinTable, Store, STORE_BLOCK_SIZE, STORE_MAX_KEY_LEN};
use makepad_os_core::sync::IrqSpinLock;
#[cfg(feature = "board-apple")]
use makepad_os_core::store::BlockDevice;
#[cfg(feature = "board-apple")]
use makepad_os_usb_class::telemetry::STORE_IO;

static PINS: IrqSpinLock<PinTable, super::Arm64> = IrqSpinLock::new(PinTable::new());
static STORE_MOUNT_SEQ: AtomicU64 = AtomicU64::new(0);
static STORE_SEQ: AtomicU64 = AtomicU64::new(1);
static STORE_SOURCE_SEQ: AtomicU64 = AtomicU64::new(1);
const EBADF: i32 = 9;

pub(super) fn note_store_mounted() {
    STORE_MOUNT_SEQ.fetch_add(1, Ordering::AcqRel);
    STORE_SEQ.fetch_add(1, Ordering::Release);
    STORE_SOURCE_SEQ.fetch_add(1, Ordering::Release);
}
pub(super) fn note_store_gen(before: (u64, u64), after: (u64, u64)) {
    if after.0 != before.0 { STORE_SEQ.fetch_add(after.0.wrapping_sub(before.0), Ordering::Release); }
    if after.1 != before.1 { STORE_SOURCE_SEQ.fetch_add(after.1.wrapping_sub(before.1), Ordering::Release); }
}
pub(super) extern "C" fn store_seq() -> u64 { STORE_SEQ.load(Ordering::Acquire) }
pub(super) extern "C" fn store_source_seq() -> u64 { STORE_SOURCE_SEQ.load(Ordering::Acquire) }
pub(super) fn mount_seq() -> u64 { STORE_MOUNT_SEQ.load(Ordering::Acquire) }
pub(super) fn pin_oracle(start: u64, count: u64) -> Option<core::ops::Range<u64>> {
    PINS.lock().first_pinned(mount_seq(), start, count)
}

pub(super) extern "C" fn store_kv_stat(key: *const u8, key_len: usize, len: *mut u64, ident: *mut u64) -> i32 {
    if sched_arm64::thread_is_rt() != 0 { return -1; }
    if key_len == 0 || key_len > STORE_MAX_KEY_LEN { return -errno(HalError::NotFound); }
    let mut name = [0; STORE_MAX_KEY_LEN];
    if let Err(e) = unsafe { try_copy_from_guest(&mut name[..key_len], key as usize) } { return e; }
    let snap = match with_store(|s| s.snapshot_kv(&name[..key_len])) {
        Ok(snap) => snap,
        Err(e) => return -errno(e),
    };
    for (out, value) in [(len, u64::from(snap.byte_len)), (ident, snap.ident())] {
        if !out.is_null() {
            if let Err(e) = unsafe { try_copy_to_guest(out as usize, &value.to_ne_bytes()) } { return e; }
        }
    }
    0
}

pub(super) extern "C" fn store_kv_open(key: *const u8, key_len: usize, out: *mut StoreKvSnap) -> i32 {
    if sched_arm64::thread_is_rt() != 0 { return -1; }
    boot_prof::measure_status(PalOp::KvOpen, size_of::<StoreKvSnap>(), || open(key, key_len, out))
}

pub(super) fn open_snapshot(name: &[u8]) -> Result<StoreKvSnap, HalError> {
    with_store(|s| {
        let snap = s.snapshot_kv(name)?;
        let handle = PINS.lock().open(snap, mount_seq(), name).ok_or(HalError::OutOfMemory)?;
        Ok(StoreKvSnap { handle, byte_len: u64::from(snap.byte_len), ident: snap.ident() })
    })
}

/// A kernel reader owns a pin independently of PAL handles and mapping GC.
/// Close the original handle so even a guessed ID cannot release this reader.
pub(super) struct ImagePin {
    snap: StoreKvSnap,
    pub(super) crc: u32,
}

impl ImagePin {
    pub(super) fn open(key: &[u8]) -> Result<Self, HalError> {
        let snap = open_snapshot(key)?;
        let mut pins = PINS.lock();
        let reader = pins.inc_reader(snap.handle);
        pins.close(snap.handle);
        let (record, _) = reader.ok_or(HalError::NotFound)?;
        Ok(Self { snap, crc: record.payload_crc32 })
    }

    pub(super) fn len(&self) -> usize { self.snap.byte_len as usize }

    pub(super) fn read_blocks(&self, first: usize, dst: &mut [u8]) -> Result<(), HalError> {
        read_cluster(self.snap.handle, first as u64, dst)
    }
}

impl Drop for ImagePin {
    fn drop(&mut self) { PINS.lock().dec_reader(self.snap.handle); }
}

fn open(key: *const u8, key_len: usize, out: *mut StoreKvSnap) -> i32 {
    if key_len == 0 || key_len > STORE_MAX_KEY_LEN { return -errno(HalError::NotFound); }
    if !guest_range_ok(out as usize, size_of::<StoreKvSnap>()) { return EFAULT; }
    let mut name = [0; STORE_MAX_KEY_LEN];
    let name = &mut name[..key_len];
    if let Err(e) = unsafe { try_copy_from_guest(name, key as usize) } { return e; }
    let meta = match open_snapshot(name) { Ok(meta) => meta, Err(e) => return -errno(e) };
    let rc = pal_arm64::write_guest(out, meta);
    if rc != 0 { PINS.lock().close(meta.handle); }
    rc
}

pub(super) extern "C" fn store_read_kv_range(handle: u64, off: u64, out: *mut u8, len: usize) -> i64 {
    if sched_arm64::thread_is_rt() != 0 { return -1; }
    boot_prof::measure_read(PalOp::KvReadRange, len, || read_pinned(handle, off, out, len))
}

pub(super) fn read_pinned(handle: u64, off: u64, out: *mut u8, len: usize) -> i64 {
    // A racing close must not release the blocks between two chunks of this read.
    let Some((snap, mount)) = PINS.lock().inc_reader(handle) else { return -i64::from(EBADF) };
    let result = read_range(&snap, mount, off, out as usize, len);
    PINS.lock().dec_reader(handle);
    result.map_or_else(i64::from, |n| n as i64)
}

/// Where the blocks of a pin are read.
enum PinSource<'a> {
    /// The device itself, beside every other reader. `STORE` is not held.
    #[cfg(feature = "board-apple")]
    Shared { dev: &'a mut dyn BlockDevice, blocks: u64 },
    /// The mounted store, under `STORE`.
    Locked(&'a mut Store<'static, StoreDev>),
}

impl PinSource<'_> {
    fn read(&mut self, snap: &KvSnapshot, off: u64, out: &mut [u8]) -> Result<usize, HalError> {
        match self {
            #[cfg(feature = "board-apple")]
            Self::Shared { dev, blocks } => {
                let n = snap.read(*dev, *blocks, &mut [0; STORE_BLOCK_SIZE], off, out)?;
                STORE_IO.note_read(n);
                Ok(n)
            }
            Self::Locked(s) => s.read_snapshot(snap, off, out),
        }
    }

    fn read_blocks(&mut self, snap: &KvSnapshot, first: u64, out: &mut [u8]) -> Result<(), HalError> {
        match self {
            #[cfg(feature = "board-apple")]
            Self::Shared { dev, blocks } => {
                snap.read_blocks(*dev, *blocks, first, out)?;
                STORE_IO.note_read(out.len());
                Ok(())
            }
            Self::Locked(s) => s.read_snapshot_blocks(snap, first, out),
        }
    }
}

/// One step of a pinned read on mount `mount`; the caller holds a reader of the pin, so no
/// transaction writes its blocks meanwhile. `Ok(false)`, at most once per read: the medium
/// failed in a way worth another try, start over.
fn read_pin_step(mount: u64, retried: &mut bool, mut read: impl FnMut(&mut PinSource<'_>) -> Result<(), HalError>) -> Result<bool, HalError> {
    #[cfg(feature = "board-apple")]
    if let Some(result) = read_shared(mount, |dev, blocks| read(&mut PinSource::Shared { dev, blocks })) {
        return match result {
            Err(HalError::Corrupt) if !*retried => { *retried = true; Ok(false) }
            r => r.map(|()| true),
        };
    }
    with_store(|s| {
        if mount_seq() != mount { return Err(HalError::Io); }
        let fast_sd = fast_sd(s.device());
        match read(&mut PinSource::Locked(s)) {
            Err(e) if !*retried && (e == HalError::Corrupt || (e == HalError::Io && fast_sd)) => {
                super::boot_store::recover_store_corrupt(s)?;
                *retried = true;
                Ok(false)
            }
            r => r.map(|()| true),
        }
    })
}

/// A reader of a pin, released on drop.
struct PinReader { id: u64, snap: KvSnapshot, mount: u64 }

impl PinReader {
    fn new(id: u64) -> Option<Self> {
        let (snap, mount) = PINS.lock().hold(id)?;
        Some(Self { id, snap, mount })
    }
}

impl Drop for PinReader {
    fn drop(&mut self) { PINS.lock().dec_reader(self.id); }
}

/// Reads whole blocks of an extent from `rel` on: `find` looks the extent up under `STORE`, then
/// a pin keeps its blocks from being handed out again while the device is read without it.
/// `None`: `find` wants the lock kept, or the device is not shared. The caller reads under it.
#[cfg(feature = "board-apple")]
pub(super) fn read_extent_shared(out: &mut [u8],
    find: impl FnOnce(&mut Store<'static, StoreDev>) -> Result<Option<u64>, HalError>) -> Option<Result<(), HalError>> {
    let pinned = with_store(|s| {
        let Some(start_block) = find(s)? else { return Ok(None) };
        let snap = KvSnapshot { start_block, block_count: (out.len() / STORE_BLOCK_SIZE) as u32, byte_len: out.len() as u32, payload_crc32: 0 };
        let mut pins = PINS.lock();
        let id = pins.open(snap, mount_seq(), b"extent").ok_or(HalError::OutOfMemory)?;
        let held = pins.hold(id);
        pins.close(id);
        let (snap, mount) = held.ok_or(HalError::OutOfMemory)?;
        Ok(Some(PinReader { id, snap, mount }))
    });
    let pin = match pinned { Ok(p) => p?, Err(e) => return Some(Err(e)) };
    // An extent has no payload CRC: read its blocks as they are.
    read_shared(pin.mount, |dev, blocks| {
        let end = pin.snap.start_block + u64::from(pin.snap.block_count);
        if end > blocks { return Err(HalError::Corrupt); }
        dev.read_blocks(pin.snap.start_block, out)?;
        STORE_IO.note_read(out.len());
        Ok(())
    })
}

fn read_range(snap: &KvSnapshot, mount: u64, off: u64, out: usize, len: usize) -> Result<usize, i32> {
    if mount != mount_seq() { return Err(-errno(HalError::Io)); }
    let count = len.min(u64::from(snap.byte_len).saturating_sub(off) as usize);
    if count == 0 { return Ok(0); }
    if !guest_range_ok(out, count) { return Err(EFAULT); }
    let mut bounce = bulk_buffer(count).map_err(|e| -errno(e))?;
    let streaming_crc = off == 0 && count == snap.byte_len as usize && count > bounce.len();
    let mut retried = false;
    'read: loop {
        let mut crc = Crc32::new();
        let mut copied = 0;
        while copied < count {
            let n = bounce.len().min(count - copied);
            let read = read_pin_step(mount, &mut retried, |source| {
                if source.read(snap, off + copied as u64, &mut bounce[..n])? != n { return Err(HalError::Io); }
                if streaming_crc {
                    crc.update(&bounce[..n]);
                    if copied + n == count && crc.finish() != snap.payload_crc32 {
                        return Err(HalError::Corrupt);
                    }
                }
                Ok(())
            }).map_err(|e| -errno(e))?;
            if !read { continue 'read; }
            unsafe { try_copy_to_guest(out + copied, &bounce[..n]) }?;
            copied += n;
        }
        return Ok(copied);
    }
}

pub(super) extern "C" fn store_kv_close(handle: u64) -> i32 {
    if sched_arm64::thread_is_rt() != 0 { return -1; }
    if PINS.lock().close(handle) { 0 } else { -EBADF }
}

// RK's MMU leaf stays 4 KiB in the 16 KiB build. A fill owns one entire allocator
// frame per entry; map_mmap_page publishes its four RK leaves or one Apple leaf.
pub(super) const PAGE: u64 = mm_heap::PAGE as u64;
const MAX_PAGES: usize = (256 << 10) / PAGE as usize;
const _: () = assert!(PAGE == mm_heap::PAGE as u64 && (256 << 10) % PAGE == 0 && size_of::<FillFrames>() <= 512);
static CLUSTER_KIB: AtomicU32 = AtomicU32::new(0);
static CLUSTER_OVERRIDE: AtomicBool = AtomicBool::new(false);
static SCRUB: AtomicBool = AtomicBool::new(false);
static NEXT_SEQ: AtomicU64 = AtomicU64::new(1);

#[cfg(not(feature = "board-apple"))]
pub(super) fn set_cluster_kib(kib: u32) {
    if kib != 0 {
        CLUSTER_KIB.store(kib.min(256), Ordering::Relaxed);
        CLUSTER_OVERRIDE.store(true, Ordering::Release);
    }
}
#[cfg(not(feature = "board-apple"))]
pub(super) fn enable_scrub() { SCRUB.store(true, Ordering::Relaxed); }

fn fast_sd(dev: &StoreDev) -> bool {
    match dev {
        #[cfg(not(feature = "board-apple"))]
        StoreDev::Sd(d) => d.inner().host.fast_path_active(),
        #[cfg(not(feature = "board-apple"))]
        StoreDev::SdExt4(d) => d.inner().host().fast_path_active(),
        _ => false,
    }
}

pub(super) extern "C" fn vm_map_store_kv(handle: u64, file_off: u64, len: usize, prot: u32, flags: u32, hint: u64) -> u64 {
    if sched_arm64::thread_is_rt() != 0 { return 0; }
    if prot != PAL_PROT_READ || file_off % PAGE != 0 || flags & !(PAL_MAP_FIXED | PAL_MAP_FIXED_NOREPLACE) != 0
        || len == 0 || file_off.checked_add(len as u64 - 1).is_none() { return 0; }
    pal_arm64::map_mmap_region(hint, len, flags, |base| {
        // REGIONS owns the VA and has reserved space for all splits and the new entry.
        let seq = NEXT_SEQ.try_update(Ordering::Relaxed, Ordering::Relaxed, |s| s.checked_add(1)).ok()?;
        PINS.lock().inc_map(handle)?;
        Some(Kind::StoreFile { pin: handle, seq, va_origin: base, file_origin: file_off, prot })
    })
}

#[derive(Default)]
pub(super) struct RemovedPins {
    ids: [u64; 16],
    len: usize,
    overflow: bool,
}

impl RemovedPins {
    pub(super) fn record(&mut self, id: u64) {
        if self.overflow || self.ids[..self.len].contains(&id) { return; }
        if self.len == self.ids.len() { self.overflow = true; return; }
        self.ids[self.len] = id;
        self.len += 1;
    }
}

pub(super) fn gc_removed_pins(regions: &[Region], removed: &RemovedPins) {
    if removed.len == 0 { return; }
    let mapped = |id| regions.iter().any(|r| matches!(r.kind, Kind::StoreFile { pin, .. } if pin == id));
    let mut pins = PINS.lock();
    if removed.overflow {
        // gc may remove a pin. A backwards walk only moves already-visited pins.
        for i in (0..pins.len()).rev() {
            let pin = pins.iter().nth(i).unwrap();
            if pin.maps != 0 {
                let id = pin.id;
                pins.gc(id, mapped(id));
            }
        }
    } else {
        for &id in &removed.ids[..removed.len] { pins.gc(id, mapped(id)); }
    }
}

pub(super) struct StoreFillReq {
    pin: u64,
    seq: u64,
    fault_page: u64,
    start: u64,
    len: u64,
    file_len: u64,
}

/// REGIONS is held by page_in_step. Advance the pin's stream exactly once per plan.
pub(super) fn plan_window(r: Region, fault_page: u64) -> Option<StoreFillReq> {
    let Kind::StoreFile { pin, seq, va_origin, file_origin, .. } = r.kind else { return None };
    let mut pins = PINS.lock();
    let p = pins.get_mut(pin)?;
    let (start, len) = if CLUSTER_OVERRIDE.load(Ordering::Acquire) {
        let len = (u64::from(CLUSTER_KIB.load(Ordering::Relaxed)) << 10).next_multiple_of(PAGE);
        (fault_page - fault_page % len, len)
    } else {
        let off = file_offset_for_va(fault_page, va_origin, file_origin)?;
        let (file_start, len) = p.ra_plan(off, PAGE, 16 << 10, 256 << 10);
        let behind = off - file_start;
        let back = behind.min(fault_page - r.base);
        (fault_page - back, u64::from(len) - (behind - back))
    };
    Some(StoreFillReq { pin, seq, fault_page, start, len, file_len: u64::from(p.snap.byte_len) })
}

fn may_sleep(frame: &TrapFrame) -> bool {
    let storage_mask = (1u64 << (rank::KMUTEX_STORAGE - rank::KMUTEX_MIN + 1)) - 1;
    Arm64::spsr_irqs_enabled(frame.spsr) && sched_arm64::thread_current() != 0 && sched_arm64::thread_is_rt() == 0
        && sched_arm64::held_sleep_locks() & storage_mask == 0
}

/// As for StoreFile, the fault arrived masked. No region lock may cross this call.
pub(super) fn image_fault(frame: &TrapFrame, fill: impl FnOnce() -> Result<(), HalError>) -> pal_arm64::PageIn {
    if !may_sleep(frame) { return pal_arm64::PageIn::NotMapped; }
    let _irq = IrqUnmaskGuard::enter();
    match fill() {
        Ok(()) => pal_arm64::PageIn::Mapped,
        Err(e) => pal_arm64::PageIn::Unbacked(e),
    }
}

/// Interrupts on again for work that needs neither a lock nor the fault's atomicity.
#[cfg(feature = "board-apple")]
pub(super) fn unmask_if_sleepable(frame: &TrapFrame) -> Option<IrqUnmaskGuard> {
    may_sleep(frame).then(IrqUnmaskGuard::enter)
}

/// Runs `f` with the test for regions whose pages can be dropped and read again: readable file
/// pages (`fill` serves no other protection) of the store that is mounted now.
#[cfg(feature = "board-apple")]
pub(super) fn with_evictable<T>(f: impl FnOnce(&dyn Fn(&Region) -> bool) -> T) -> T {
    let (pins, mount) = (PINS.lock(), mount_seq());
    f(&|r| matches!(r.kind, Kind::StoreFile { pin, prot: PAL_PROT_READ, .. } if pins.evictable(pin, mount)))
}

pub(super) struct IrqUnmaskGuard;
impl IrqUnmaskGuard {
    fn enter() -> Self {
        use makepad_os_core::hal::Arch;
        // Only on the interrupted thread's kernel stack after may_sleep and outside REGIONS.
        Arm64::enable_irqs();
        Self
    }
}
impl Drop for IrqUnmaskGuard {
    fn drop(&mut self) {
        use makepad_os_core::hal::Arch;
        let _ = Arm64::disable_irqs();
    }
}

// Leaf lock. Each futex word mirrors the release generation in its table slot.
static INFLIGHT: IrqSpinLock<InflightTable<32>, Arm64> = IrqSpinLock::new(InflightTable::new());
static INFLIGHT_WAKE: [AtomicU32; 32] = [const { AtomicU32::new(0) }; 32];
static INFLIGHT_WAITS: AtomicU64 = AtomicU64::new(0);
static INFLIGHT_FULL: AtomicU64 = AtomicU64::new(0);

struct InflightOwnerGuard(usize);
impl Drop for InflightOwnerGuard {
    fn drop(&mut self) {
        let wake = &INFLIGHT_WAKE[self.0];
        {
            let mut table = INFLIGHT.lock();
            wake.store(table.release(self.0), Ordering::Release);
        }
        sched_arm64::futex_wake(wake.as_ptr(), u32::MAX);
    }
}

// Until publication each frame belongs exclusively to this fault. Zero entries
// have transferred ownership to a PTE or have already been returned to the buddy.
struct FillFrames([u64; MAX_PAGES]);
impl Drop for FillFrames {
    fn drop(&mut self) {
        for &pa in &self.0 { if pa != 0 { mm_heap::free_frames(pa, 0); } }
    }
}
impl FillFrames {
    fn shrink(&mut self, plan: &mut ClusterPlan, fault_page: u64) {
        for pa in &mut self.0[1..plan.page_count] {
            if *pa != 0 { mm_heap::free_frames(core::mem::take(pa), 0); }
        }
        let offset = fault_page - plan.start_va;
        plan.start_va = fault_page;
        plan.page_count = 1;
        plan.file_off += offset;
        plan.file_valid_bytes = plan.file_valid_bytes.saturating_sub(offset as usize).min(PAGE as usize);
        plan.disk_blocks = plan.file_valid_bytes.div_ceil(STORE_BLOCK_SIZE);
    }
}

fn read_cluster(pin: u64, first_block: u64, buf: &mut [u8]) -> Result<(), HalError> {
    // The reader keeps the blocks from reuse even if the mapping goes away.
    let pin = PinReader::new(pin).filter(|p| p.mount == mount_seq()).ok_or(HalError::NotFound)?;
    let mut retried = false;
    while !read_pin_step(pin.mount, &mut retried, |source| source.read_blocks(&pin.snap, first_block, buf))? {}
    Ok(())
}

/// The frame of the page that faulted. Clean file pages make room for it before the reserve does.
fn fault_frame() -> Option<u64> {
    #[cfg(feature = "board-apple")]
    {
        let mut retry = makepad_os_core::reclaim::Retry::new();
        loop {
            if let Some(pa) = mm_heap::alloc_frames(0) { return Some(pa); }
            if !super::reclaim::on_oom(&mut retry) { break; }
        }
    }
    mm_heap::alloc_frames(0).or_else(mm_heap::alloc_fill_frame)
}

pub(super) fn fill(frame: &TrapFrame, req: StoreFillReq) -> bool {
    if !may_sleep(frame) {
        if let Some(p) = PINS.lock().get_mut(req.pin) { p.stats.refused += 1; }
        return false;
    }
    let start = timer::monotonic_ns();
    // Revalidate the original window and claim the actual missing run atomically with
    // respect to publication/unmap. No region, pin or directory lock crosses sleep or I/O.
    let (mut plan, claim) = {
        let regions = pal_arm64::lock_regions();
        let Some(r) = pal_arm64::find(&regions, req.fault_page) else { return true };
        let Kind::StoreFile { seq, va_origin, file_origin, .. } = r.kind else { return true };
        if seq != req.seq || pal_arm64::mmap_page_present(req.fault_page) { return true; }
        let Some(plan) = plan_cluster_window(req.fault_page, r.base, r.len, va_origin, file_origin,
            req.file_len, PAGE, req.start, req.len, pal_arm64::mmap_page_present) else { return false };
        let claim = INFLIGHT.lock().claim_span(seq, plan.start_va, plan.page_count as u64 * PAGE);
        (plan, claim)
    };
    let _owner = match claim {
        Claim::Wait { slot, word } => {
            INFLIGHT_WAITS.fetch_add(1, Ordering::Relaxed);
            let _irq = IrqUnmaskGuard::enter();
            sched_arm64::futex_wait(INFLIGHT_WAKE[slot].as_ptr(), word, 1_000_000_000);
            return true;
        }
        Claim::Owner(slot) => Some(InflightOwnerGuard(slot)),
        Claim::Full => {
            INFLIGHT_FULL.fetch_add(1, Ordering::Relaxed);
            None
        }
    };
    // may_sleep validated the interrupted state. Allocation, storage I/O,
    // clearing and copying private frames can all run preemptibly. Each
    // publication below rechecks this mapping under REGIONS.
    let _irq = IrqUnmaskGuard::enter();
    let mut frames = FillFrames([0; MAX_PAGES]);
    for i in 0..plan.page_count {
        let Some(pa) = (if i == 0 { fault_frame() } else { mm_heap::alloc_frames(0) }) else {
            if i == 0 { return false; }
            frames.shrink(&mut plan, req.fault_page);
            break;
        };
        frames.0[i] = pa;
    }
    let mut staged = Vec::new();
    let mut in_place = false;
    while plan.disk_blocks != 0 {
        match staging(plan.disk_blocks * STORE_BLOCK_SIZE) {
            Ok(b) => { staged = b; break; }
            Err(_) if plan.page_count > 1 => frames.shrink(&mut plan, req.fault_page),
            // No heap left: read the one page straight into its frame.
            Err(_) => { in_place = true; break; }
        }
    }
    let bytes = if in_place {
        const _: () = assert!(PAGE as usize % STORE_BLOCK_SIZE == 0);
        // SAFETY: the frame is this fault's alone until it is mapped, and one page holds the
        // blocks of one page.
        unsafe { core::slice::from_raw_parts_mut(mmu::phys_to_virt(frames.0[0]) as *mut u8, plan.disk_blocks * STORE_BLOCK_SIZE) }
    } else { &mut staged[..] };
    if !bytes.is_empty() && read_cluster(req.pin, plan.file_off / STORE_BLOCK_SIZE as u64, bytes).is_err() {
        let regions = pal_arm64::lock_regions();
        if !matches!(pal_arm64::find(&regions, req.fault_page).map(|r| r.kind),
            Some(Kind::StoreFile { seq, pin, prot, .. }) if seq == req.seq && pin == req.pin && prot != 0) {
            return true;
        }
        if let Some(p) = PINS.lock().get_mut(req.pin) { p.stats.io_err += 1; }
        return false;
    }
    // Discard on-disk padding before copying. Initialize the rest of each private
    // frame, including entire pages past EOF, without reading its old contents.
    zero_tail_slice(bytes, plan.file_valid_bytes);
    for (i, &pa) in frames.0[..plan.page_count].iter().enumerate() {
        let dst = mmu::phys_to_virt(pa) as *mut u8;
        let offset = i * PAGE as usize;
        let n = bytes.len().saturating_sub(offset).min(PAGE as usize);
        unsafe {
            if n != 0 && !in_place { core::ptr::copy_nonoverlapping(bytes.as_ptr().add(offset), dst, n); }
            core::ptr::write_bytes(dst.add(n), 0, PAGE as usize - n);
        }
    }
    let mut mapped = 0;
    let mut zero_pages = 0;
    let mut raced = 0;
    let mut fault_map_error = None;
    for (i, pa) in frames.0[..plan.page_count].iter_mut().enumerate() {
        let p = plan.start_va + i as u64 * PAGE;
        let regions = pal_arm64::lock_regions();
        let region = pal_arm64::find(&regions, p);
        let flags = region.and_then(|r| match r.kind {
            Kind::StoreFile { seq, prot, .. } if seq == req.seq && prot & (PAL_PROT_WRITE | PAL_PROT_EXEC) == 0 => {
                pal_arm64::anon_flags(prot)
            }
            _ => None,
        });
        if let Some(flags) = flags.filter(|_| !pal_arm64::mmap_page_present(p)) {
            match pal_arm64::map_mmap_page(p, *pa, flags) {
                Ok(()) => {
                    *pa = 0;
                    mapped += 1;
                    if i * PAGE as usize >= plan.file_valid_bytes { zero_pages += 1; }
                    #[cfg(feature = "board-apple")]
                    if let Some(r) = region { super::reclaim::note_filled(&r, p); }
                    continue;
                }
                Err(e) if p == req.fault_page => fault_map_error = Some(e),
                Err(_) => {}
            }
        }
        raced += 1;
    }
    if let Some(p) = PINS.lock().get_mut(req.pin) {
        let dt = timer::monotonic_ns().saturating_sub(start);
        let s = &mut p.stats;
        s.faults += 1;
        s.clusters += 1;
        s.pages += mapped;
        s.read_bytes += bytes.len() as u64;
        s.zero_pages += zero_pages;
        s.raced += raced;
        s.fill_ns_total += dt;
        s.fill_ns_max = s.fill_ns_max.max(dt);
    }
    match fault_map_error {
        None => true,
        // The page table had no frame. The access faults again once there is one.
        #[cfg(feature = "board-apple")]
        Some(HalError::OutOfMemory) => {
            drop(frames);
            super::reclaim::on_oom(&mut makepad_os_core::reclaim::Retry::new())
        }
        Some(_) => false,
    }
}

// Only the first-frame notification can publish a scrub job.
static SCRUB_JOB: IrqSpinLock<Vec<Pin>, Arm64> = IrqSpinLock::new(Vec::new());

const GROUPS: [&str; 4] = ["front_run", "collected_graph", "makepad_dso", "other"];

fn add_stats(total: &mut PinStats, s: &PinStats) {
    total.faults += s.faults;
    total.pages += s.pages;
    total.read_bytes += s.read_bytes;
    total.clusters += s.clusters;
    total.zero_pages += s.zero_pages;
    total.raced += s.raced;
    total.refused += s.refused;
    total.io_err += s.io_err;
    total.fill_ns_total += s.fill_ns_total;
    total.fill_ns_max = total.fill_ns_max.max(s.fill_ns_max);
}

fn print_stats(label: &str, key: &str, len: u64, s: &PinStats) {
    kprintln!("[boot-prof] mmap-{}: {} len={} faults={} pages={} read_bytes={} read_MiB={}.{:03} clusters={} zero_pages={} raced={} refused={} io_err={} fill_ns_total={} fill_ns_max={}",
        label, key, len, s.faults, s.pages, s.read_bytes, s.read_bytes >> 20, ((s.read_bytes % (1 << 20)) * 1000) >> 20,
        s.clusters, s.zero_pages, s.raced, s.refused, s.io_err, s.fill_ns_total, s.fill_ns_max);
}

pub(super) fn dump_stats_at_first_frame() {
    pal_arm64::log_memory("first frame");
    let (live, peak) = { let pins = PINS.lock(); (pins.len(), pins.peak()) };
    kprintln!("[boot-prof] mmap: inflight_waits={} inflight_full={} pins={live} pins_peak={peak}",
        INFLIGHT_WAITS.load(Ordering::Relaxed), INFLIGHT_FULL.load(Ordering::Relaxed));
    let mut snapshot = Vec::new();
    let scrub = SCRUB.load(Ordering::Relaxed);
    {
        let mut pins = PINS.lock();
        if snapshot.try_reserve_exact(pins.len()).is_err() {
            drop(pins);
            kprintln!("[boot-prof] mmap: no memory for pin snapshot");
            return;
        }
        snapshot.extend(pins.iter().cloned());
        if scrub {
            // Internal readers may retain a live map after its guest handle closed.
            // Reserve their ownership before returning to the first-frame caller.
            for p in &mut snapshot {
                let live = pins.get_mut(p.id).unwrap();
                if let Some(n) = live.readers.checked_add(1) { live.readers = n; }
                else { p.id = 0; } // Refcount exhausted. The worker reports this record.
            }
        }
    }
    snapshot.sort_unstable_by_key(|p| core::cmp::Reverse(p.stats.read_bytes));
    let mut totals = [PinStats::default(); 4];
    let mut sizes = [0; 4];
    for p in &snapshot {
        let group = GROUPS[..3].iter().position(|name| p.key_str().contains(name)).unwrap_or(3);
        add_stats(&mut totals[group], &p.stats);
        sizes[group] += u64::from(p.snap.byte_len);
    }
    for p in snapshot.iter().filter(|p| p.stats != PinStats::default()).take(20) {
        print_stats("pin", p.key_str(), u64::from(p.snap.byte_len), &p.stats);
    }
    for (i, label) in GROUPS.iter().enumerate() { print_stats("group", label, sizes[i], &totals[i]); }
    if scrub && !snapshot.is_empty() {
        *SCRUB_JOB.lock() = snapshot;
        if sched_arm64::spawn_kernel_thread(scrub_worker, core::ptr::null_mut(), None).is_none() {
            let job = core::mem::take(&mut *SCRUB_JOB.lock());
            for p in job { PINS.lock().dec_reader(p.id); }
            kprintln!("[boot-prof] scrub: cannot create worker");
        }
    }
}

fn scrub_pin(p: &Pin, buf: &mut [u8]) -> Result<(), HalError> {
    if p.id == 0 { return Err(HalError::NoSpace); }
    let mut crc = Crc32::new();
    let len = p.snap.byte_len as usize;
    for off in (0..len).step_by(buf.len()) {
        let n = (len - off).min(buf.len());
        // A scrub reports what the medium holds: no second try.
        read_pin_step(p.mount, &mut true, |source| {
            if source.read(&p.snap, off as u64, &mut buf[..n])? != n { return Err(HalError::Io); }
            Ok(())
        })?;
        // A single read already checked the complete payload CRC inside read_snapshot.
        if n == len { return Ok(()); }
        crc.update(&buf[..n]);
        sched_arm64::yield_now();
    }
    if crc.finish() != p.snap.payload_crc32 { return Err(HalError::Corrupt); }
    Ok(())
}

extern "C" fn scrub_worker(_: *mut u8) {
    let pins = core::mem::take(&mut *SCRUB_JOB.lock());
    sched_arm64::thread_set_sched(SCHED_CLASS_IDLE, CORE_PREF_ANY);
    let largest = pins.iter().map(|p| p.snap.byte_len as usize).max().unwrap_or(0);
    let mut buf = bulk_buffer(largest.max(1));
    let mut checked = 0;
    let mut errors = 0;
    for p in pins.iter() {
        let result = match &mut buf { Ok(b) => scrub_pin(p, b), Err(e) => Err(*e) };
        PINS.lock().dec_reader(p.id);
        match result {
            Ok(()) => checked += 1,
            Err(e) => {
                errors += 1;
                kprintln!("[boot-prof] scrub: {} len={} error={:?}", p.key_str(), p.snap.byte_len, e);
            }
        }
    }
    kprintln!("[boot-prof] scrub: checked={} errors={}", checked, errors);
}
