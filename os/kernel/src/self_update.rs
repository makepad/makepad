//! On-device kernel self-update, x86_64 (PAL version 9, slots 91..=94).
//!
//! Slots A and B are `EXTENT_KIND_KERNEL_SLOT` extents in the store; the journal is the
//! store's `SelfUpdateRecord`, every transition one copy-on-write commit.
//!
//! - **stage**: copy the image out of the caller's memory, verify the copy (the static verifier,
//!   then the promised SHA-256), journal `Staging`, write the INACTIVE slot, read it back
//!   through the store and journal `Verified` with that digest. The committed slot and the slot
//!   this kernel was booted from are never written. A resident image is staged the same way,
//!   into the slot of a kernel: the one staged before it from the same commit, else a copy of
//!   the active one (`Stager`), so its trial and rollback are a kernel's.
//! - **kexec**: on the boot core (`serve_kexec_request`, from the OTA loop): read the slot back,
//!   verify it again, journal the consumed trial attempt (`TrialBoot`, no tries left) with its
//!   watchdog budget, arm the watchdog and jump. Every failure before the jump rolls the trial
//!   back and returns an errno.
//! - **boot**: the trial kernel finds itself in the journal (`on_boot`: trial flag, slot, and
//!   the digest of its own image) and re-arms the same budget. Any other boot that finds a trial
//!   outstanding ends it: the watchdog or a crash reset the machine, and the firmware started
//!   the known-good kernel again. The firmware knows no slots: a cold boot of the kernel an
//!   update replaced goes on into the active slot (`FirmwareKernel`), a bounded number of times
//!   until the slot's resident starts (`mark_chainload_booted`). Only the kernel that stays
//!   commits what waits in the store (`store::bring_up_to_date`).
//! - **commit**: only the trial boot itself, once its health gate passed: `Confirmed`, and the
//!   trial watchdog is disarmed.
//!
//! The trial watchdog is the progress supervisor of `watchdog::trial_begin`: the resident's commit
//! is the trial's one boot obligation, and its ceiling is absolute, so host traffic cannot keep a
//! trial alive that never commits. A journal write whose outcome the store cannot tell
//! (`CommitOutcome::Unknown`) changes nothing in memory: the trial stays armed, the store takes
//! no further changes, and `kernel_self_update_status` answers `STORE_PUBLISH_INDETERMINATE`
//! until the next mount reads which journal is durable.
//!
//! The journal is not authenticated here: x86_64 has no device key provisioned yet. What keeps
//! a staged image honest is the kernel's own verification, before it is written and again
//! before it is booted.

use crate::arch::x86_64::{time::monotonic_ns, uaccess, watchdog};
use crate::pal::{probe_stack, write_user, APP_BOOT};
use crate::mm::phys_to_virt;
use crate::sched::futex::{futex_wait, futex_wake};
use crate::store::{self, StoreDev};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, Ordering};
use makepad_os_core::abi::{BootInfo, SelfUpdateStatus, BOOT_FLAG_KEXEC, BOOT_FLAG_TRIAL_BOOT, STORE_PUBLISH_INDETERMINATE};
use makepad_os_core::hal::HalError;
use makepad_os_core::kernel_verify::KEXEC_MAX_BYTES;
use makepad_os_core::lz4_boot;
use makepad_os_core::ota::{Sha256, MAX_JIT_IMAGE_BYTES};
use makepad_os_core::safe_hw::poll_bounded;
use makepad_os_core::self_update::{
    check_stage_image, is_resident_image, BootDecision, ChainDecision, ChainStay, FirmwareKernel, KernelImageKind, KernelInterfaces,
    RecordSeal, ResidentReject, ResidentSource, SelfUpdateRecord, SlotKernel, SlotResident, StageError, Stager, UpdatePhase, UpdateStore,
    COMMIT_OID_KEY, FIRMWARE_KERNEL_KEY, SELF_UPDATE_KEY, TRIAL_TIMEOUT_KEY,
};
use makepad_os_core::store::{CommitOutcome, ExtentEntry, Store, EXTENT_KIND_KERNEL_SLOT, STORE_BLOCK_SIZE};

const EPERM: i32 = 1;
const ENOENT: i32 = 2;
const EIO: i32 = 5;
const ENOMEM: i32 = 12;
const EBUSY: i32 = 16;
const EINVAL: i32 = 22;
const EFBIG: i32 = 27;
const ENOSPC: i32 = 28;
const ETIMEDOUT: i32 = 110;

/// The extents of slots A and B.
const SLOT_EXTENT_ID: [u64; 2] = [u64::from_be_bytes(*b"MKPKSLTA"), u64::from_be_bytes(*b"MKPKSLTB")];
/// The trial's watchdog budget when the journal carries none.
const DEFAULT_TRIAL_MS: u32 = 60_000;
/// From the jump into the active slot until its kernel has read the journal.
const CHAIN_WATCHDOG_SECS: u16 = 60;
/// One deadline for withdrawal or a reply, including spurious wakes.
const REQUEST_TAKEN_NS: u64 = 30_000_000_000;
const NO_SLOT: u8 = 0xFF;
/// Neither sentinel can alias the negative errno the boot core returns.
const PENDING: u32 = 1;
const DETACHED: u32 = 2;

/// One self-update operation at a time.
static BUSY: AtomicBool = AtomicBool::new(false);
/// This boot is the outstanding trial and has not committed yet.
static TRIAL_RUNNING: AtomicBool = AtomicBool::new(false);
/// The store slot this kernel was booted from, or `NO_SLOT` (the firmware's kernel).
static RUNNING_SLOT: AtomicU8 = AtomicU8::new(NO_SLOT);
static WATCHDOG_ARMED: AtomicBool = AtomicBool::new(false);
/// The firmware's kernel jumped here, and the attempt it counted still stands.
static CHAIN_ARRIVED: AtomicBool = AtomicBool::new(false);
/// The loader's resident was installed after the active slot was filled: it comes first.
static INITRD_IS_NEW: AtomicBool = AtomicBool::new(false);
/// A trial jump asked for through the PAL: its budget in milliseconds, 0 = none.
static KEXEC_REQUEST: AtomicU32 = AtomicU32::new(0);
/// The boot core's answer to a request it took: a negative errno.
static KEXEC_REPLY: AtomicU32 = AtomicU32::new(PENDING);

struct Busy;

impl Busy {
    fn take() -> Result<Self, i32> {
        if BUSY.swap(true, Ordering::AcqRel) { Err(-EBUSY) } else { Ok(Self) }
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        BUSY.store(false, Ordering::Release);
    }
}

fn errno(e: HalError) -> i32 {
    -match e {
        HalError::NotFound => ENOENT,
        HalError::OutOfMemory => ENOMEM,
        HalError::NoSpace => ENOSPC,
        HalError::InvalidArg => EINVAL,
        _ => EIO,
    }
}

fn running_slot() -> Option<u8> {
    Some(RUNNING_SLOT.load(Ordering::Acquire)).filter(|&s| s < 2)
}

/// The journal, or a fresh one for a machine that never staged: the running store slot (else
/// A) is the committed one, with the firmware's kernel (no digest) as its image.
fn load_record(s: &mut Store<'static, StoreDev>) -> Result<SelfUpdateRecord, HalError> {
    match SelfUpdateRecord::read_from(s) {
        Err(HalError::NotFound) => SelfUpdateRecord::new(running_slot().unwrap_or(0), [0; 32], crate::boot_info().boot_epoch).map_err(|_| HalError::Corrupt),
        other => other,
    }
}

/// One copy-on-write commit: the record and the keys that travel with it. An error leaves the
/// caller's in-memory state as it was; after `Unknown` either journal may be the durable one.
fn persist(s: &mut Store<'static, StoreDev>, r: &SelfUpdateRecord, with: &[(&[u8], &[u8])]) -> Result<(), HalError> {
    s.stage_put_kv(SELF_UPDATE_KEY, &r.to_bytes())?;
    for (key, value) in with {
        s.stage_put_kv(key, value)?;
    }
    commit(s)
}

fn commit(s: &mut Store<'_, StoreDev>) -> Result<(), HalError> {
    match s.commit_outcome() {
        CommitOutcome::Committed { .. } => Ok(()),
        CommitOutcome::RolledBack { error } => Err(error),
        CommitOutcome::Unknown { commit, error } => {
            kprintln!(
                "[self-update] journal write {:?}: store generation {} or {} is durable; no changes until the store is mounted again",
                error, commit.prior_generation, commit.attempted_generation
            );
            Err(error)
        }
    }
}

fn padded_len(len: usize) -> usize {
    len.next_multiple_of(STORE_BLOCK_SIZE)
}

fn alloc_buffer(len: usize) -> Result<Vec<u8>, i32> {
    let mut v = Vec::new();
    v.try_reserve_exact(len).map_err(|_| -ENOMEM)?;
    Ok(v)
}

/// A slot's extent with room for `len` bytes, made (again) when it has none.
fn slot_extent(s: &mut Store<'static, StoreDev>, slot: u8, len: usize) -> Result<ExtentEntry, HalError> {
    let id = SLOT_EXTENT_ID[slot as usize];
    match s.find_extent(id)? {
        Some(e) if e.kind == EXTENT_KIND_KERNEL_SLOT && e.byte_len >= len as u64 => return Ok(e),
        Some(_) => s.free_extent(id)?,
        None => {}
    }
    s.alloc_extent(id, len as u64, false, EXTENT_KIND_KERNEL_SLOT)
}

/// The first `len` bytes of a slot, read through the store.
fn read_slot(slot: u8, len: usize) -> Result<Vec<u8>, HalError> {
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(padded_len(len)).map_err(|_| HalError::OutOfMemory)?;
    bytes.resize(padded_len(len), 0);
    store::with(|s| {
        let e = s.find_extent(SLOT_EXTENT_ID[slot as usize])?.ok_or(HalError::NotFound)?;
        if e.kind != EXTENT_KIND_KERNEL_SLOT || e.byte_len < len as u64 {
            return Err(HalError::Corrupt);
        }
        s.read_extent(&e, 0, &mut bytes)
    })?;
    bytes.truncate(len);
    Ok(bytes)
}

/// The slot extents and the journal, as `Stager` fills them.
struct Slots;

impl UpdateStore for Slots {
    type Dev = StoreDev;
    const KIND: KernelImageKind = KernelImageKind::X86_64Elf;

    fn with<T>(&self, f: impl FnOnce(&mut Store<'_, StoreDev>) -> Result<T, HalError>) -> Result<T, HalError> { store::with(|s| f(s)) }
    fn seal(&self) -> RecordSeal<'_> { RecordSeal::Digest }
    fn stage_journal(&self, s: &mut Store<'_, StoreDev>, r: &SelfUpdateRecord) -> Result<(), HalError> { s.stage_put_kv(SELF_UPDATE_KEY, &r.to_bytes()) }
    fn commit(&self, s: &mut Store<'_, StoreDev>) -> Result<(), HalError> { commit(s) }

    fn write_kernel(&self, slot: u8, image: &[u8]) -> Result<(), HalError> {
        let whole = image.len() / STORE_BLOCK_SIZE * STORE_BLOCK_SIZE;
        let mut last = [0; STORE_BLOCK_SIZE];
        last[..image.len() - whole].copy_from_slice(&image[whole..]);
        let bi = crate::boot_info();
        let own = if started_by_firmware(bi) { own_image_digest(bi) } else { None };
        store::with(|s| {
            let e = slot_extent(s, slot, image.len())?;
            if whole != 0 { s.write_extent(&e, 0, &image[..whole])?; }
            if whole != image.len() { s.write_extent(&e, (whole / STORE_BLOCK_SIZE) as u64, &last)?; }
            let mut firmware = FirmwareKernel::read_from(s)?;
            firmware.slot_len[usize::from(slot)] = image.len() as u64;
            if let Some(own) = own { (firmware.sha256, firmware.initrd) = (own, initrd_identity(bi)); }
            s.put_kv(FIRMWARE_KERNEL_KEY, &firmware.to_bytes())?;
            s.flush()
        })
    }

    fn read_kernel(&self, r: &SelfUpdateRecord, slot: u8) -> Result<Vec<u8>, HalError> {
        let known = store::with(|s| FirmwareKernel::read_from(s))?.slot_len[usize::from(slot)];
        // The journal has the length of the image it staged last.
        let len = if slot == r.pending_slot() && r.pending_size() != 0 { r.pending_size() } else { known };
        if len == 0 { return Err(HalError::NotFound); }
        if len > KEXEC_MAX_BYTES as u64 { return Err(HalError::Corrupt); }
        read_slot(slot, len as usize)
    }

    /// The firmware's own kernel, which a kernel pushed over it cannot name.
    fn factory_kernel(&self) -> Result<Vec<u8>, HalError> {
        let bi = crate::boot_info();
        let image = own_image(bi).filter(|_| started_by_firmware(bi)).ok_or(HalError::NotFound)?;
        let mut copy = Vec::new();
        copy.try_reserve_exact(image.len()).map_err(|_| HalError::OutOfMemory)?;
        copy.extend_from_slice(image);
        Ok(copy)
    }
}

fn hex8(d: &[u8]) -> u64 {
    u64::from_be_bytes(d[..8].try_into().unwrap())
}

/// No kernel jumped to this one.
fn started_by_firmware(bi: &BootInfo) -> bool {
    bi.boot_flags & BOOT_FLAG_KEXEC == 0
}

/// The image this kernel was started from (a kexec hands its copy over).
fn own_image(bi: &BootInfo) -> Option<&'static [u8]> {
    if bi.kernel_elf_phys == 0 || bi.kernel_elf_len == 0 {
        return None;
    }
    // SAFETY: the loader's or the last kexec's copy, which no allocator hands out or writes.
    Some(unsafe { core::slice::from_raw_parts(phys_to_virt(bi.kernel_elf_phys), bi.kernel_elf_len as usize) })
}

fn own_image_digest(bi: &BootInfo) -> Option<[u8; 32]> {
    own_image(bi).map(Sha256::digest)
}

/// Which resident the loader brought, zero for none. A packed one names its contents.
fn initrd_identity(bi: &BootInfo) -> [u8; 32] {
    if bi.initrd_phys == 0 || bi.initrd_len == 0 { return [0; 32]; }
    // SAFETY: the loader's image, which no allocator hands out or writes.
    let image = unsafe { core::slice::from_raw_parts(phys_to_virt(bi.initrd_phys), bi.initrd_len as usize) };
    lz4_boot::parse_header(image, MAX_JIT_IMAGE_BYTES).map_or_else(|_| Sha256::digest(image), |hdr| hdr.payload_sha256)
}

/// The trial owns the timer even during the outgoing kernel's jump to the new slot.
pub(crate) fn trial_running() -> bool {
    TRIAL_RUNNING.load(Ordering::Acquire) || WATCHDOG_ARMED.load(Ordering::Acquire)
}

fn arm_watchdog(budget_ms: u32) {
    let _app = APP_BOOT.lock();
    watchdog::trial_begin(budget_ms);
    WATCHDOG_ARMED.store(true, Ordering::Release);
}

/// Restore the app's boot policy after commit or a failed jump.
fn restore_watchdog() {
    let app = APP_BOOT.lock();
    watchdog::trial_end();
    if app.app_failsafe_disarmed() {
        watchdog::system_disarm();
    } else {
        watchdog::system_arm(crate::boot_info().net.watchdog_secs());
    }
    WATCHDOG_ARMED.store(false, Ordering::Release);
}

/// After the store is mounted, before the JIT image starts: is this boot the outstanding trial?
/// A trial that is outstanding while some other kernel boots never committed: it ends here. A
/// kernel the firmware started then goes on into the active slot, which does not return. The
/// kernel that stays brings the store up to date.
pub fn on_boot(bi: &BootInfo) {
    let trial_budget = settle_boot(bi);
    // A trial boot on a host with watchdog_secs == 0 arrived with the hardware WDT still
    // counting down from the outgoing kernel; arm the failsafe timer so bring_up_to_date can
    // feed it until arm_watchdog locks in the trial budget below.
    if trial_budget.is_some() {
        watchdog::system_arm(CHAIN_WATCHDOG_SECS);
    }
    store::bring_up_to_date(bi);
    // The jump's own deadline covered the boot so far. The resident gets the whole budget.
    if let Some(budget) = trial_budget {
        arm_watchdog(budget);
        kprintln!("[self-update] trial boot of slot {}: commit within {} ms or the watchdog rolls it back", RUNNING_SLOT.load(Ordering::Acquire), budget);
    }
}

/// Returns the budget in milliseconds when this boot is the outstanding trial.
fn settle_boot(bi: &BootInfo) -> Option<u32> {
    let record = match store::with(|s| SelfUpdateRecord::read_from(s)) {
        Ok(r) => r,
        Err(HalError::NotFound) => SelfUpdateRecord::default(),
        Err(e) => {
            kprintln!("[self-update] journal unreadable ({:?}): staging is refused until it is repaired", e);
            return None;
        }
    };
    let flags = BOOT_FLAG_KEXEC | BOOT_FLAG_TRIAL_BOOT;
    let own = own_image_digest(bi);
    let mut r = record;
    match r.phase() {
        UpdatePhase::Armed | UpdatePhase::TrialBoot => {
            let slot = r.pending_slot();
            let is_trial = r.phase() == UpdatePhase::TrialBoot
                && bi.boot_flags & flags == flags
                && bi.boot_slot == u32::from(slot)
                && own == Some(r.pending_sha256());
            if is_trial {
                RUNNING_SLOT.store(slot, Ordering::Release);
                TRIAL_RUNNING.store(true, Ordering::Release);
                let mut b = [0; 4];
                let budget = match store::with(|s| s.get_kv(TRIAL_TIMEOUT_KEY, &mut b)) {
                    Ok(4) => u32::from_le_bytes(b).max(1),
                    _ => DEFAULT_TRIAL_MS,
                };
                return Some(budget);
            }
            r.end_unconfirmed_trial();
            match store::with(|s| persist(s, &r, &[])) {
                Ok(()) => kprintln!("[self-update] the trial of slot {} never committed: rolled back, slot {} stays active", slot, r.active_slot()),
                Err(e) => {
                    kprintln!("[self-update] the trial of slot {} never committed; journaling the rollback failed: {:?}", slot, e);
                    return None;
                }
            }
        }
        _ => {}
    }
    let own = own?;
    let firmware = match store::with(|s| FirmwareKernel::read_from(s)) {
        Ok(f) => f,
        Err(e) => {
            kprintln!("[self-update] cannot look for the active slot: {:?}", e);
            return None;
        }
    };
    let initrd = initrd_identity(bi);
    match firmware.decide(&r, &own, &initrd, started_by_firmware(bi)) {
        ChainDecision::IsActive => {
            RUNNING_SLOT.store(r.active_slot(), Ordering::Release);
            if firmware.initrd_is_new(&initrd) {
                kprintln!("[self-update] the loader brings a newer resident ({:016x}..) than slot {}'s: it comes first", hex8(&initrd), r.active_slot());
                INITRD_IS_NEW.store(true, Ordering::Release);
            }
            if !started_by_firmware(bi) && firmware.attempts_for(&r) != 0 {
                // The kernel that jumped here left its watchdog armed. Keep failsafe armed until
                // mark_chainload_booted() confirms the resident started, so a hang or refused
                // resident resets and burns through MAX_CHAIN_ATTEMPTS.
                watchdog::system_arm(CHAIN_WATCHDOG_SECS);
                CHAIN_ARRIVED.store(true, Ordering::Release);
            }
        }
        ChainDecision::Chainload(target) => chainload(target, &r, firmware),
        // The kernel a first update replaces, though a pushed one may be what stages it.
        ChainDecision::Stay(ChainStay::Factory) if started_by_firmware(bi) && (firmware.sha256, firmware.initrd) != (own, initrd) => {
            let noted = FirmwareKernel { sha256: own, initrd, ..firmware };
            if let Err(e) = store::with(|s| s.put_kv(FIRMWARE_KERNEL_KEY, &noted.to_bytes())) {
                kprintln!("[self-update] cannot note the firmware's kernel: {:?}", e);
            }
        }
        ChainDecision::Stay(ChainStay::Factory) => {}
        ChainDecision::Stay(why) => kprintln!("[self-update] active slot {} ({:016x}..) not booted: {:?}", r.active_slot(), hex8(&r.active_sha256()), why),
    }
    None
}

/// The resident of this boot runs. If the firmware's kernel handed over to this one, the slot has
/// proven that it boots, and its attempts count afresh. Not before: a slot whose resident is
/// refused, or that hangs on the way to it, uses them up and the firmware's kernel stays.
pub fn mark_chainload_booted() {
    if !CHAIN_ARRIVED.swap(false, Ordering::AcqRel) { return; }
    let noted = store::with(|s| {
        let firmware = FirmwareKernel { attempts: 0, ..FirmwareKernel::read_from(s)? };
        s.put_kv(FIRMWARE_KERNEL_KEY, &firmware.to_bytes())
    });
    if let Err(e) = noted { kprintln!("[self-update] cannot note that the active slot booted: {:?}", e); }
    let app = APP_BOOT.lock();
    if !app.app_failsafe_disarmed() {
        watchdog::system_arm(crate::boot_info().net.watchdog_secs());
    }
}

/// Jumps into the committed slot; returns when that is not possible, and this kernel stays. The
/// attempt is on the disk first, so a slot that hangs or resets cannot hold the machine.
fn chainload(target: SlotKernel, r: &SelfUpdateRecord, firmware: FirmwareKernel) {
    let slot = target.slot;
    if target.len > KEXEC_MAX_BYTES as u64 {
        kprintln!("[self-update] slot {} not booted: {} bytes", slot, target.len);
        return;
    }
    let image = match read_slot(slot, target.len as usize) {
        Ok(image) => image,
        Err(e) => {
            kprintln!("[self-update] active slot {} cannot be read: {:?}", slot, e);
            return;
        }
    };
    if let Err(e) = check_stage_image(KernelImageKind::X86_64Elf, &image, &target.sha256) {
        kprintln!("[self-update] active slot {} no longer verifies: {:?}", slot, e);
        return;
    }
    let tried = firmware.attempt(r);
    if let Err(e) = store::with(|s| { s.put_kv(FIRMWARE_KERNEL_KEY, &tried.to_bytes())?; s.flush() }) {
        kprintln!("[self-update] active slot {} not booted, the attempt cannot be recorded: {:?}", slot, e);
        return;
    }
    kprintln!("[self-update] the firmware's kernel goes on into active slot {} ({} KiB, sha256 {:016x}..)", slot, image.len() >> 10, hex8(&target.sha256));
    watchdog::system_arm(CHAIN_WATCHDOG_SECS);
    let status = crate::kexec::execute_slot_kexec(&image, u32::from(slot), false);
    restore_watchdog();
    kprintln!("[self-update] active slot {} not booted: {:?}", slot, status);
}

/// The resident of the slot this kernel was booted from, `None` when the slot names none (or no
/// slot was booted, or the loader brings a newer one): the loader's or the shared one is next.
pub fn slot_resident() -> Result<Option<(SlotResident, &'static [u8])>, ResidentReject> {
    let Some(slot) = running_slot().filter(|_| !INITRD_IS_NEW.load(Ordering::Acquire)) else { return Ok(None) };
    let picked = store::with(|s| {
        let Some(kernel) = SelfUpdateRecord::read_from(s)?.kernel_in(slot) else { return Ok(Ok(ResidentSource::Missing)) };
        Ok(SlotResident::select(s, slot, &kernel, RecordSeal::Digest, &KernelInterfaces::OWN))
    });
    Ok(match picked.map_err(ResidentReject::Store)?? {
        ResidentSource::Paired(pair, key) => Some((pair, key)),
        ResidentSource::Shared(_) | ResidentSource::Missing => None,
    })
}

// ---------------------------------------------------------------------------------------------
// PAL entries
// ---------------------------------------------------------------------------------------------

/// Stages a kernel, or the resident image `is_resident_image` recognizes.
pub extern "C" fn kernel_self_update_stage(img: *const u8, len: usize, expected_sha256: *const u8, commit_oid: *const u8) -> i32 {
    probe_stack();
    if img.is_null() || expected_sha256.is_null() {
        return -EINVAL;
    }
    let mut head = [0; 64];
    let peek = len.min(head.len());
    // SAFETY: private storage; the caller's memory may be anything.
    if let Err(e) = unsafe { uaccess::try_copy_from_user(&mut head[..peek], img as usize) } { return e; }
    if is_resident_image(&head[..peek]) { return kernel_self_update_stage_resident(img, len, expected_sha256, commit_oid); }
    if len > KEXEC_MAX_BYTES {
        return -EFBIG;
    }
    let (expected, oid) = match stage_args(expected_sha256, commit_oid) { Ok(v) => v, Err(e) => return e };
    if !uaccess::user_range_ok(img as usize, len) { return uaccess::EFAULT; }
    let mut copy = match alloc_buffer(len) { Ok(v) => v, Err(e) => return e };
    copy.resize(len, 0);
    if let Err(e) = unsafe { uaccess::try_copy_from_user(&mut copy, img as usize) } { return e; }
    match stage(copy, &expected, &oid) {
        Ok(slot) => i32::from(slot),
        Err(e) => e,
    }
}

fn stage_args(expected_sha256: *const u8, commit_oid: *const u8) -> Result<([u8; 32], [u8; 20]), i32> {
    let mut expected = [0; 32];
    let mut oid = [0; 20];
    // SAFETY: copy into private storage before verification or any journal operation.
    unsafe {
        uaccess::try_copy_from_user(&mut expected, expected_sha256 as usize)?;
        if !commit_oid.is_null() { uaccess::try_copy_from_user(&mut oid, commit_oid as usize)?; }
    }
    Ok((expected, oid))
}

/// The journal to stage into. While the firmware's kernel, or the loader's resident, runs in place
/// of the active slot's, it is the one a rollback must return to.
fn stage_record() -> Result<SelfUpdateRecord, i32> {
    let bi = crate::boot_info();
    let mut r = store::with(load_record).map_err(errno)?;
    let replaced = || INITRD_IS_NEW.load(Ordering::Acquire) || own_image_digest(bi) != Some(r.active_sha256());
    if started_by_firmware(bi) && r.active_sha256() != [0; 32] && replaced() {
        r.stage_target(running_slot()).map_err(|_| -EBUSY)?;
        r.rebase_on_firmware();
    }
    Ok(r)
}

fn stage_errno(e: StageError) -> i32 {
    kprintln!("[self-update] stage refused: {:?}", e);
    match e {
        StageError::Reject(why) => why.errno(),
        StageError::Busy(_) => -EBUSY,
        StageError::Store(e) => errno(e),
    }
}

fn stager() -> Stager<'static, Slots> {
    Stager { store: &Slots, running: running_slot(), epoch: crate::boot_info().boot_epoch }
}

fn stage(copy: Vec<u8>, expected: &[u8; 32], oid: &[u8; 20]) -> Result<u8, i32> {
    let _busy = Busy::take()?;
    let digest = check_stage_image(KernelImageKind::X86_64Elf, &copy, expected).map_err(|e| stage_errno(e.into()))?;
    let mut r = stage_record()?;
    let slot = r.stage_target(running_slot()).map_err(|why| stage_errno(StageError::Busy(why)))?;
    stager().kernel(&mut r, slot, &copy, digest, Some(oid), true).map_err(stage_errno)?;
    kprintln!("[self-update] staged slot {}: {} KiB, sha256 {:016x}.., commit {:016x}..", slot, copy.len() >> 10, hex8(&digest), hex8(oid));
    Ok(slot)
}

/// Stages a resident image for the kernel staged before it from the same commit, else for the
/// active kernel. Returns the slot, whose trial `kernel_self_update_kexec` starts.
pub extern "C" fn kernel_self_update_stage_resident(img: *const u8, len: usize, expected_sha256: *const u8, commit_oid: *const u8) -> i32 {
    probe_stack();
    if img.is_null() || expected_sha256.is_null() {
        return -EINVAL;
    }
    if !uaccess::user_range_ok(img as usize, len) { return uaccess::EFAULT; }
    let run = || -> Result<i32, i32> {
        let (expected, oid) = stage_args(expected_sha256, commit_oid)?;
        let _busy = Busy::take()?;
        let mut r = stage_record()?;
        // SAFETY: into the stager's own buffer. What it stores is judged by its digest there.
        let mut read = |off: usize, out: &mut [u8]| unsafe { uaccess::try_copy_from_user(out, img as usize + off) }.is_ok();
        let slot = stager().resident(&mut r, len, &mut read, expected, &oid, &KernelInterfaces::OWN).map_err(stage_errno)?;
        kprintln!("[self-update] staged slot {}: resident of {} KiB, sha256 {:016x}.., on kernel {:016x}..", slot, len >> 10, hex8(&expected), hex8(&r.pending_sha256()));
        Ok(i32::from(slot))
    };
    run().unwrap_or_else(|e| e)
}

pub extern "C" fn kernel_self_update_kexec(trial_timeout_ms: u32) -> i32 {
    probe_stack();
    let _busy = match Busy::take() {
        Ok(b) => b,
        Err(e) => return e,
    };
    KEXEC_REPLY.store(PENDING, Ordering::Release);
    KEXEC_REQUEST.store(trial_timeout_ms.max(1), Ordering::Release);
    let start = monotonic_ns();
    let result = poll_bounded(monotonic_ns, REQUEST_TAKEN_NS, 1_000_000, || {
        let reply = KEXEC_REPLY.load(Ordering::Acquire);
        if reply != PENDING { return Ok(Some(reply as i32)); }
        let left = REQUEST_TAKEN_NS.saturating_sub(monotonic_ns().wrapping_sub(start));
        if left > 0 { futex_wait(&KEXEC_REPLY, PENDING, Some(left)); }
        Ok(None)
    }, crate::mm::vmm::service_shootdown);
    if let Ok(reply) = result { return reply; }
    if KEXEC_REQUEST.swap(0, Ordering::AcqRel) != 0 { return -ETIMEDOUT; }
    match KEXEC_REPLY.compare_exchange(PENDING, DETACHED, Ordering::AcqRel, Ordering::Acquire) {
        // The boot core took this request. It now owns BUSY until it
        // finishes rolling back, so a late reply cannot reach a new caller.
        Ok(_) => { core::mem::forget(_busy); -ETIMEDOUT }
        Err(reply) => reply as i32,
    }
}

/// On the boot core, from the OTA loop: takes a pending trial-jump request. Returns only when
/// the jump did not happen, after answering the caller.
pub fn serve_kexec_request() {
    let budget = KEXEC_REQUEST.swap(0, Ordering::AcqRel);
    if budget == 0 {
        return;
    }
    let rc = trial_kexec(budget);
    if KEXEC_REPLY.swap(rc as u32, Ordering::AcqRel) == DETACHED {
        drop(Busy);
    } else {
        futex_wake(&KEXEC_REPLY, u32::MAX);
    }
}

fn trial_kexec(budget_ms: u32) -> i32 {
    let mut r = match store::with(|s| SelfUpdateRecord::read_from(s)) {
        Ok(r) => r,
        Err(e) => return errno(e),
    };
    if r.phase() != UpdatePhase::Verified {
        return -ENOENT;
    }
    let slot = r.pending_slot();
    if Some(slot) == running_slot() || slot == r.active_slot() {
        return -EPERM;
    }
    // The defence in depth: what is booted is what the store holds now, verified again.
    if r.pending_size() > KEXEC_MAX_BYTES as u64 { return -EFBIG; }
    let image = match read_slot(slot, r.pending_size() as usize) {
        Ok(b) => b,
        Err(e) => return errno(e),
    };
    if let Err(e) = check_stage_image(KernelImageKind::X86_64Elf, &image, &r.pending_sha256()) {
        kprintln!("[self-update] slot {} no longer verifies: {:?}", slot, e);
        return e.errno();
    }
    if KEXEC_REPLY.load(Ordering::Acquire) == DETACHED { return -ETIMEDOUT; }
    if r.arm_trial(1).is_err() || r.on_boot_start() != BootDecision::BootTrial(slot) {
        return -EIO;
    }
    // The attempt is spent before control moves: a trial that hangs is never retried.
    if let Err(e) = store::with(|s| persist(s, &r, &[(TRIAL_TIMEOUT_KEY, &budget_ms.to_le_bytes())])) {
        return errno(e);
    }
    let status = if KEXEC_REPLY.load(Ordering::Acquire) == DETACHED {
        // The journal write outlasted the request. Roll it back before
        // releasing BUSY, without attempting a late trial boot.
        makepad_os_core::ota::OtaStatus::InternalError
    } else {
        arm_watchdog(budget_ms);
        kprintln!("[self-update] trial kexec into slot {} ({} KiB, sha256 {:016x}..), {} ms to commit", slot, image.len() >> 10, hex8(&r.pending_sha256()), budget_ms);
        let status = crate::kexec::execute_slot_kexec(&image, u32::from(slot), true);
        restore_watchdog();
        status
    };
    kprintln!("[self-update] trial kexec into slot {} failed: {:?}; rolled back", slot, status);
    let _ = r.reject_trial(status as u32);
    if let Err(e) = store::with(|s| persist(s, &r, &[])) {
        kprintln!("[self-update] journaling the rollback failed: {:?}", e);
    }
    -EIO
}

pub extern "C" fn kernel_self_update_commit() -> i32 {
    probe_stack();
    let _busy = match Busy::take() {
        Ok(b) => b,
        Err(e) => return e,
    };
    let Some(slot) = running_slot() else { return -EPERM };
    let result = store::with(|s| {
        let mut r = SelfUpdateRecord::read_from(s)?;
        if !TRIAL_RUNNING.load(Ordering::Acquire) {
            // Repeating a commit that went through is harmless.
            return Ok(r.phase() == UpdatePhase::Confirmed && r.active_slot() == slot);
        }
        if r.phase() != UpdatePhase::TrialBoot || r.pending_slot() != slot || r.confirm_healthy().is_err() {
            return Ok(false);
        }
        persist(s, &r, &[])?;
        Ok(true)
    });
    match result {
        Ok(true) => {
            if TRIAL_RUNNING.swap(false, Ordering::AcqRel) {
                watchdog::trial_committed();
                restore_watchdog();
                let mut oid = [0; 20];
                let _ = store::with(|s| s.get_kv(COMMIT_OID_KEY, &mut oid));
                kprintln!("[self-update] committed slot {}: self-compiled kernel of commit {:016x}..", slot, hex8(&oid));
            }
            i32::from(slot)
        }
        Ok(false) => -EPERM,
        Err(e) => {
            if store::with(|s| Ok(s.uncertain_commit().is_some())) == Ok(true) {
                kprintln!("[self-update] the commit of slot {} may or may not be durable: the trial stays armed and the next boot decides", slot);
            }
            errno(e)
        }
    }
}

/// 0, `STORE_PUBLISH_INDETERMINATE` while a journal write's outcome is unknown (what the store
/// holds in memory may not be what the disk holds), or a negative errno: `-ENOENT` when no
/// store is mounted.
pub extern "C" fn kernel_self_update_status(out: *mut SelfUpdateStatus) -> i32 {
    probe_stack();
    if out.is_null() {
        return -EINVAL;
    }
    let read = store::with(|s| match s.uncertain_commit() {
        Some(_) => Ok(None),
        None => load_record(s).map(Some),
    });
    match read {
        Ok(Some(r)) => {
            let status = r.status(WATCHDOG_ARMED.load(Ordering::Acquire));
            // SAFETY: SelfUpdateStatus is a padding-free repr(C) ABI record.
            unsafe { write_user(out, &status) }.err().unwrap_or(0)
        }
        Ok(None) => STORE_PUBLISH_INDETERMINATE,
        Err(e) => errno(e),
    }
}
