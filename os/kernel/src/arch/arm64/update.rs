//! A/B update state shared by PAL calls and the board's maintenance responder.
use super::{boot_store::{with_store, StoreDev}, pal_arm64, sched_arm64, timer, Arm64};
use super::vectors::uaccess::{guest_range_ok, try_copy_from_guest, EFAULT};
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use makepad_os_core::{
    abi::SelfUpdateStatus, hal::HalError, lockdep::rank, ota::{OtaStatus, Sha256},
    self_update::{check_stage_image, KernelImageKind, PreviousKernel, SelfUpdateRecord,
        UpdateHandoff, COMMIT_OID_KEY, JOURNAL_TAG, PREVIOUS_KEY, SELF_UPDATE_KEY, TICKET_KEY},
    store::Store, sync::RankedIrqSpinLock,
};

pub(super) const SLOTS: [&[u8]; 2] = [b"/sys/boot/slot-a.Image", b"/sys/boot/slot-b.Image"];

pub(super) fn reserved_key(key: &[u8]) -> bool {
    key == TICKET_KEY || key == SELF_UPDATE_KEY || key == JOURNAL_TAG || key == PREVIOUS_KEY || SLOTS.contains(&key)
}


/// Called under STORE. An OTA writer owns no PAL claim, including when
/// another writer happens to hold a claim on this exact key.
pub(super) fn check_raw_put(key: &[u8]) -> Result<(), HalError> {
    if super::boot_store::pool_holds().lock().protects(key) || key.starts_with(b"/cache/code/") {
        return Err(HalError::AlreadyMapped);
    }
    Ok(())
}

pub(super) enum UpdateCaller {
    #[cfg(not(feature = "board-apple"))]
    Responder,
    Background,
}

impl UpdateCaller {
    pub(super) fn with_store<T>(self, f: impl FnOnce(&mut Store<'static, StoreDev>) -> Result<T, HalError>) -> Result<T, HalError> {
        match self {
            #[cfg(not(feature = "board-apple"))]
            Self::Responder => super::rk3399_boot::with_store_kicking(f),
            Self::Background => with_store(f),
        }
    }
}

pub(super) fn persist(caller: UpdateCaller, r: &SelfUpdateRecord, key: &[u8; 32]) -> Result<(), OtaStatus> {
    caller.with_store(|s| { r.stage_authenticated(s, key)?; s.commit() }).map_err(storage_error)
}

pub(super) fn storage_error(e: HalError) -> OtaStatus {
    match e {
        HalError::AlreadyMapped => OtaStatus::Protected,
        HalError::InvalidArg | HalError::NotFound => OtaStatus::BadPayload,
        HalError::OutOfMemory | HalError::NoSpace => OtaStatus::OutOfMemory,
        HalError::Corrupt => OtaStatus::BadDigest,
        HalError::Unsupported => OtaStatus::UnsupportedKind,
        _ => OtaStatus::InternalError,
    }
}


/// Journals `Staging`, writes the slot, and journals `Verified` with the digest the store's read
/// path gives back (data CRC and SHA-256), not the receive buffer's.
pub(super) fn stage_verified(record: &mut SelfUpdateRecord, slot: u8, sha256: [u8; 32], payload: &[u8], epoch: u64, device_key: &[u8; 32], with: &[(&[u8], &[u8])]) -> Result<(), OtaStatus> {
    let key = *SLOTS.get(slot as usize).ok_or(OtaStatus::BadPayload)?;
    let next = epoch.max(record.active_epoch()).checked_add(1).ok_or(OtaStatus::InternalError)?;
    record.begin_stage(slot, sha256, payload.len() as u64, next).map_err(|_| OtaStatus::BadPayload)?;
    persist(UpdateCaller::Background, record, device_key)?;
    let actual = with_store(|s| {
        s.put_kv(key, payload)?;
        if s.device().is_persistent() { s.flush()?; }
        s.device().invalidate_cache();
        s.forget_index();
        pal_arm64::read_store_value(s, key)
    }).map_err(storage_error)?;
    record.mark_verified(Sha256::digest(&actual)).map_err(|_| OtaStatus::BadDigest)?;
    with_store(|s| {
        for (k, _) in with { check_raw_put(k)?; }
        record.stage_authenticated(s, device_key)?;
        for (k, v) in with {
            s.stage_put_kv(k, v)?;
        }
        s.commit()?;
        if s.device().is_persistent() { s.flush()?; }
        Ok(())
    })
    .map_err(storage_error)
}


pub(super) fn commit_booted(caller: UpdateCaller, booted: Option<UpdateHandoff>, key: Option<&[u8; 32]>) -> Result<u32, OtaStatus> {
    let proof = booted.filter(|t| t.slot < 2).ok_or(OtaStatus::BadPayload)?;
    let key = key.ok_or(OtaStatus::BadSignature)?;
    let slot = caller.with_store(|s| {
        let mut r = SelfUpdateRecord::read_authenticated(s, key)?;
        let previous = r.generation();
        let replaced = PreviousKernel::replaced_by(&r);
        let slot = proof.confirm(&mut r).map_err(|_| HalError::InvalidArg)?;
        if r.generation() != previous {
            // The kernel this one replaced, for a rollback from safe mode.
            r.stage_authenticated(s, key)?;
            replaced.stage_authenticated(s, key, &r)?;
            s.commit()?;
        }
        Ok(u32::from(slot))
    }).map_err(storage_error)?;
    TRIAL_DEADLINE_NS.store(0, Ordering::Release);
    Ok(slot)
}


pub(super) const SU_EPERM: i32 = 1;
#[cfg(not(feature = "board-apple"))]
pub(super) const SU_ENOENT: i32 = 2;
pub(super) const SU_EIO: i32 = 5;
pub(super) const SU_ENOMEM: i32 = 12;
pub(super) const SU_EBUSY: i32 = 16;
pub(super) const SU_EINVAL: i32 = 22;
pub(super) const SU_EFBIG: i32 = 27;
pub(super) const SU_ETIMEDOUT: i32 = 110;
pub(super) const REQUEST_TAKEN_NS: u64 = 30_000_000_000;
pub(super) const PENDING: u32 = u32::MAX;

pub(super) static SELF_UPDATE_KEY_MATERIAL: RankedIrqSpinLock<Option<[u8; 32]>, Arm64, { rank::IRQ_DEV }> = RankedIrqSpinLock::new(None);
pub(super) static BOOTED: RankedIrqSpinLock<Option<UpdateHandoff>, Arm64, { rank::IRQ_DEV }> = RankedIrqSpinLock::new(None);
pub(super) static SELF_UPDATE_BUSY: AtomicBool = AtomicBool::new(false);
/// When the running trial must have committed (monotonic ns), 0 = no trial running.
pub(super) static TRIAL_DEADLINE_NS: AtomicU64 = AtomicU64::new(0);
pub(super) static KEXEC_REQUEST: AtomicU32 = AtomicU32::new(0);
pub(super) static KEXEC_REPLY: AtomicU32 = AtomicU32::new(PENDING);


pub(super) struct SelfUpdateBusy;

impl SelfUpdateBusy {
    pub(super) fn take() -> Result<Self, i32> {
        if SELF_UPDATE_BUSY.swap(true, Ordering::AcqRel) { Err(-SU_EBUSY) } else { Ok(Self) }
    }
}

impl Drop for SelfUpdateBusy {
    fn drop(&mut self) {
        SELF_UPDATE_BUSY.store(false, Ordering::Release);
    }
}

pub(super) fn ota_errno(e: OtaStatus) -> i32 {
    -match e {
        OtaStatus::OutOfMemory => SU_ENOMEM,
        OtaStatus::BadSignature => SU_EPERM,
        OtaStatus::BadPayload => SU_EINVAL,
        _ => SU_EIO,
    }
}

pub(super) fn read_journal(caller: UpdateCaller, key: &[u8; 32]) -> Result<SelfUpdateRecord, i32> {
    match caller.with_store(|s| SelfUpdateRecord::read_authenticated(s, key)) {
        Ok(r) => Ok(r),
        Err(HalError::NotFound) => Ok(SelfUpdateRecord::default()),
        Err(_) => Err(-SU_EIO),
    }
}

pub extern "C" fn kernel_self_update_stage(img: *const u8, len: usize, expected_sha256: *const u8, commit_oid: *const u8) -> i32 {
    if sched_arm64::thread_is_rt() != 0 { return -SU_EPERM; }
    if img.is_null() || expected_sha256.is_null() {
        return -SU_EINVAL;
    }
    if len > makepad_os_core::kernel_verify::KEXEC_MAX_BYTES {
        return -SU_EFBIG;
    }
    if !guest_range_ok(img as usize, len) { return EFAULT; }
    let run = || -> Result<i32, i32> {
        let mut expected = [0; 32];
        let mut oid = [0; 20];
        // SAFETY: fixed-size kernel copies, faultable only through uaccess.
        unsafe {
            try_copy_from_guest(&mut expected, expected_sha256 as usize)?;
            if !commit_oid.is_null() { try_copy_from_guest(&mut oid, commit_oid as usize)?; }
        }
        let _busy = SelfUpdateBusy::take()?;
        let key = SELF_UPDATE_KEY_MATERIAL.lock().ok_or(-SU_EPERM)?;
        // The kernel's own copy: the caller's memory is never read twice.
        let mut copy = pal_arm64::staging(len).map_err(|_| -SU_ENOMEM)?;
        // SAFETY: uaccess reads the caller's image into private storage before taking STORE.
        unsafe { try_copy_from_guest(&mut copy, img as usize) }?;
        let digest = check_stage_image(KernelImageKind::Arm64Image, &copy, &expected).map_err(|e| {
            kprintln!("[self-update] stage refused: {:?}", e);
            e.errno()
        })?;
        let mut record = read_journal(UpdateCaller::Background, &key)?;
        let running = BOOTED.lock().map(|t| t.slot).filter(|&s| s < 2);
        let slot = record.stage_target(running).map_err(|_| -SU_EBUSY)?;
        let epoch = pal_arm64::boot_epoch();
        stage_verified(&mut record, slot, digest, &copy, epoch, &key, &[(COMMIT_OID_KEY, &oid)]).map_err(ota_errno)?;
        kprintln!("[self-update] staged slot {}: {} KiB", slot, len >> 10);
        Ok(i32::from(slot))
    };
    run().unwrap_or_else(|e| e)
}

pub extern "C" fn kernel_self_update_kexec(trial_timeout_ms: u32) -> i32 {
    if sched_arm64::thread_is_rt() != 0 { return -SU_EPERM; }
    let _busy = match SelfUpdateBusy::take() {
        Ok(b) => b,
        Err(e) => return e,
    };
    KEXEC_REPLY.store(PENDING, Ordering::Release);
    KEXEC_REQUEST.store(trial_timeout_ms.max(1), Ordering::Release);
    wait_request(&KEXEC_REQUEST, &KEXEC_REPLY)
}

pub(super) fn wait_request(request: &AtomicU32, reply_word: &AtomicU32) -> i32 {
    let deadline = timer::monotonic_ns().saturating_add(REQUEST_TAKEN_NS);
    loop {
        let reply = reply_word.load(Ordering::Acquire);
        if reply != PENDING {
            return reply as i32;
        }
        let now = timer::monotonic_ns();
        let wait = if now >= deadline {
            // Not taken in time: withdraw it. Taken: the responder answers or jumps.
            if request.swap(0, Ordering::AcqRel) != 0 {
                return -SU_ETIMEDOUT;
            }
            -1
        } else {
            (deadline - now) as i64
        };
        sched_arm64::futex_wait(reply_word.as_ptr(), PENDING, wait);
    }
}

pub extern "C" fn kernel_self_update_commit() -> i32 {
    if sched_arm64::thread_is_rt() != 0 { return -SU_EPERM; }
    let _busy = match SelfUpdateBusy::take() {
        Ok(b) => b,
        Err(e) => return e,
    };
    let key = *SELF_UPDATE_KEY_MATERIAL.lock();
    let booted = *BOOTED.lock();
    match commit_booted(UpdateCaller::Background, booted, key.as_ref()) {
        Ok(slot) => {
            kprintln!("[self-update] committed slot {}", slot);
            slot as i32
        }
        Err(e) => ota_errno(e),
    }
}

pub extern "C" fn kernel_self_update_status(out: *mut SelfUpdateStatus) -> i32 {
    if sched_arm64::thread_is_rt() != 0 { return -SU_EPERM; }
    if out.is_null() {
        return -SU_EINVAL;
    }
    let Some(key) = *SELF_UPDATE_KEY_MATERIAL.lock() else { return -SU_EPERM };
    match read_journal(UpdateCaller::Background, &key) {
        Ok(r) => pal_arm64::write_guest(out, r.status(TRIAL_DEADLINE_NS.load(Ordering::Acquire) != 0)),
        Err(e) => e,
    }
}
