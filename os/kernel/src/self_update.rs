//! On-device kernel self-update, x86_64 (PAL version 9, slots 91..=94).
//!
//! Slots A and B are `EXTENT_KIND_KERNEL_SLOT` extents in the store; the journal is the
//! store's `SelfUpdateRecord`, every transition one copy-on-write commit.
//!
//! - **stage**: copy the image out of the caller's memory, verify the copy (the static verifier,
//!   then the promised SHA-256), journal `Staging`, write the INACTIVE slot, read it back
//!   through the store and journal `Verified` with that digest. The committed slot and the slot
//!   this kernel was booted from are never written.
//! - **kexec**: on the boot core (`serve_kexec_request`, from the OTA loop): read the slot back,
//!   verify it again, journal the consumed trial attempt (`TrialBoot`, no tries left) with its
//!   watchdog budget, arm the watchdog and jump. Every failure before the jump rolls the trial
//!   back and returns an errno.
//! - **boot**: the trial kernel finds itself in the journal (`on_boot`: trial flag, slot, and
//!   the digest of its own image) and re-arms the same budget. Any other boot that finds a trial
//!   outstanding ends it: the watchdog or a crash reset the machine, and the firmware started
//!   the known-good kernel again.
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
use makepad_os_core::ota::Sha256;
use makepad_os_core::safe_hw::poll_bounded;
use makepad_os_core::self_update::{
    check_stage_image, BootDecision, KernelImageKind, SelfUpdateRecord, UpdatePhase, COMMIT_OID_KEY, SELF_UPDATE_KEY, TRIAL_TIMEOUT_KEY,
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
fn read_slot(slot: u8, len: usize) -> Result<Vec<u8>, i32> {
    let mut bytes = alloc_buffer(padded_len(len))?;
    bytes.resize(padded_len(len), 0);
    store::with(|s| {
        let e = s.find_extent(SLOT_EXTENT_ID[slot as usize])?.ok_or(HalError::NotFound)?;
        if e.kind != EXTENT_KIND_KERNEL_SLOT || e.byte_len < len as u64 {
            return Err(HalError::Corrupt);
        }
        s.read_extent(&e, 0, &mut bytes)
    })
    .map_err(errno)?;
    bytes.truncate(len);
    Ok(bytes)
}

fn hex8(d: &[u8]) -> u64 {
    u64::from_be_bytes(d[..8].try_into().unwrap())
}

/// SHA-256 of the image this kernel was started from (a kexec hands its copy over).
fn own_image_digest(bi: &BootInfo) -> Option<[u8; 32]> {
    if bi.kernel_elf_phys == 0 || bi.kernel_elf_len == 0 {
        return None;
    }
    let image = unsafe { core::slice::from_raw_parts(phys_to_virt(bi.kernel_elf_phys), bi.kernel_elf_len as usize) };
    Some(Sha256::digest(image))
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
/// A trial that is outstanding while some other kernel boots never committed: it ends here.
pub fn on_boot(bi: &BootInfo) {
    let record = match store::with(|s| SelfUpdateRecord::read_from(s)) {
        Ok(r) => r,
        Err(HalError::NotFound) => return,
        Err(e) => {
            kprintln!("[self-update] journal unreadable ({:?}): staging is refused until it is repaired", e);
            return;
        }
    };
    let flags = BOOT_FLAG_KEXEC | BOOT_FLAG_TRIAL_BOOT;
    let booted_from_store = bi.boot_flags & BOOT_FLAG_KEXEC != 0 && bi.boot_slot < 2;
    match record.phase() {
        UpdatePhase::Armed | UpdatePhase::TrialBoot => {
            let slot = record.pending_slot();
            let is_trial = record.phase() == UpdatePhase::TrialBoot
                && bi.boot_flags & flags == flags
                && bi.boot_slot == u32::from(slot)
                && own_image_digest(bi) == Some(record.pending_sha256());
            if is_trial {
                RUNNING_SLOT.store(slot, Ordering::Release);
                TRIAL_RUNNING.store(true, Ordering::Release);
                let mut b = [0; 4];
                let budget = match store::with(|s| s.get_kv(TRIAL_TIMEOUT_KEY, &mut b)) {
                    Ok(4) => u32::from_le_bytes(b).max(1),
                    _ => DEFAULT_TRIAL_MS,
                };
                arm_watchdog(budget);
                kprintln!("[self-update] trial boot of slot {}: commit within {} ms or the watchdog rolls it back", slot, budget);
                return;
            }
            let mut r = record;
            r.end_unconfirmed_trial();
            match store::with(|s| persist(s, &r, &[])) {
                Ok(()) => kprintln!("[self-update] the trial of slot {} never committed: rolled back, slot {} stays active", slot, r.active_slot()),
                Err(e) => kprintln!("[self-update] the trial of slot {} never committed; journaling the rollback failed: {:?}", slot, e),
            }
        }
        _ if booted_from_store && bi.boot_slot == u32::from(record.active_slot()) && own_image_digest(bi) == Some(record.active_sha256()) => {
            RUNNING_SLOT.store(record.active_slot(), Ordering::Release);
        }
        _ => {}
    }
}

// ---------------------------------------------------------------------------------------------
// PAL entries
// ---------------------------------------------------------------------------------------------

pub extern "C" fn kernel_self_update_stage(img: *const u8, len: usize, expected_sha256: *const u8, commit_oid: *const u8) -> i32 {
    probe_stack();
    if img.is_null() || expected_sha256.is_null() {
        return -EINVAL;
    }
    if len > KEXEC_MAX_BYTES {
        return -EFBIG;
    }
    let mut expected = [0; 32];
    let mut oid = [0; 20];
    // SAFETY: copy into private storage before verification or any journal operation.
    if let Err(e) = unsafe { uaccess::try_copy_from_user(&mut expected, expected_sha256 as usize) } { return e; }
    if !commit_oid.is_null() {
        if let Err(e) = unsafe { uaccess::try_copy_from_user(&mut oid, commit_oid as usize) } { return e; }
    }
    if !uaccess::user_range_ok(img as usize, len) { return uaccess::EFAULT; }
    let mut copy = match alloc_buffer(padded_len(len)) { Ok(v) => v, Err(e) => return e };
    copy.resize(len, 0);
    if let Err(e) = unsafe { uaccess::try_copy_from_user(&mut copy, img as usize) } { return e; }
    match stage(copy, &expected, &oid) {
        Ok(slot) => i32::from(slot),
        Err(e) => e,
    }
}

fn stage(mut copy: Vec<u8>, expected: &[u8; 32], oid: &[u8; 20]) -> Result<u8, i32> {
    let _busy = Busy::take()?;
    let len = copy.len();
    let digest = check_stage_image(KernelImageKind::X86_64Elf, &copy, expected).map_err(|e| {
        kprintln!("[self-update] stage refused: {:?}", e);
        e.errno()
    })?;
    let mut r = store::with(load_record).map_err(errno)?;
    let slot = r.stage_target(running_slot()).map_err(|why| {
        kprintln!("[self-update] stage refused: {}", why);
        -EBUSY
    })?;
    let epoch = r.active_epoch().max(crate::boot_info().boot_epoch).saturating_add(1);
    r.begin_stage(slot, digest, len as u64, epoch).map_err(|_| -EINVAL)?;
    store::with(|s| persist(s, &r, &[])).map_err(errno)?;
    copy.resize(padded_len(len), 0);
    store::with(|s| {
        let e = slot_extent(s, slot, len)?;
        s.write_extent(&e, 0, &copy)?;
        s.flush()
    })
    .map_err(errno)?;
    drop(copy);
    // What a later boot reads is the store's copy: verify that one.
    let stored = read_slot(slot, len)?;
    r.mark_verified(Sha256::digest(&stored)).map_err(|_| -EIO)?;
    store::with(|s| persist(s, &r, &[(COMMIT_OID_KEY, oid)])).map_err(errno)?;
    kprintln!("[self-update] staged slot {}: {} KiB, sha256 {:016x}.., commit {:016x}..", slot, len >> 10, hex8(&digest), hex8(oid));
    Ok(slot)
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
        Err(e) => return e,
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
        let status = crate::kexec::execute_trial_kexec(&image, u32::from(slot));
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
