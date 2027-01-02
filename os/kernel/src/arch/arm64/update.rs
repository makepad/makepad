//! A/B update state shared by PAL calls and the board's maintenance responder.
use super::{boot_store::{with_store, StoreDev}, pal_arm64, sched_arm64, timer, Arm64};
use super::vectors::uaccess::{guest_range_ok, try_copy_from_guest, EFAULT};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use makepad_os_core::{
    abi::SelfUpdateStatus, hal::HalError, lockdep::rank, ota::OtaStatus,
    self_update::{check_stage_image, is_resident_image, is_slot_resident_key, KernelImageKind, KernelInterfaces, RecordSeal, SelfUpdateRecord, StageError, Stager,
        UpdateHandoff, UpdateStore, JOURNAL_TAG, PREVIOUS_KEY, SELF_UPDATE_KEY, TICKET_KEY},
    store::Store, sync::RankedIrqSpinLock,
};
#[cfg(not(feature = "board-apple"))]
use makepad_os_core::self_update::PreviousKernel;
#[cfg(feature = "board-apple")]
use super::apple_boot::apple_jit;
#[cfg(any(feature = "board-rk3399", feature = "board-apple"))]
use makepad_os_core::self_update::{ResidentReject, ResidentSource, SlotResident, RESIDENT_KEY, TRIAL_TIMEOUT_KEY};
#[cfg(any(feature = "board-rk3399", feature = "board-apple"))]
use makepad_os_core::ota_phrase::{generate_ota_phrase, read_stored_ota_key, OtaKeyText, StoredOtaKey, OTA_KEY_PATHS};

#[cfg(not(feature = "board-apple"))]
pub(super) const SLOTS: [&[u8]; 2] = [b"/sys/boot/slot-a.Image", b"/sys/boot/slot-b.Image"];
/// The slots Stage-1 and this board's boot selection read.
#[cfg(feature = "board-apple")]
pub(super) const SLOTS: [&[u8]; 2] = [makepad_os_core::store_update::AB_SLOT_A_KEY, makepad_os_core::store_update::AB_SLOT_B_KEY];

pub(super) fn reserved_key(key: &[u8]) -> bool {
    #[cfg(feature = "board-apple")]
    if key == apple_jit::JOURNAL_KEY { return true; }
    // This board's slot images stay writable to the resident, whose own updater stages them.
    #[cfg(not(feature = "board-apple"))]
    if SLOTS.contains(&key) { return true; }
    key == TICKET_KEY || key == SELF_UPDATE_KEY || key == JOURNAL_TAG || key == PREVIOUS_KEY || is_slot_resident_key(key)
}


/// Called under STORE. An OTA writer owns no PAL claim, including when
/// another writer happens to hold a claim on this exact key.
#[cfg(all(feature = "board-rk3399", not(feature = "board-apple")))]
pub(super) fn check_raw_put(key: &[u8]) -> Result<(), HalError> {
    if super::boot_store::pool_holds().lock().protects(key)
        || [makepad_os_core::jit_cache_pack::POOL_DIR, makepad_os_core::jit_cache_pack::RELEASE_DIR].iter().any(|dir| key.starts_with(dir.as_bytes())) {
        return Err(HalError::AlreadyMapped);
    }
    Ok(())
}

#[derive(Clone, Copy)]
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

#[cfg(all(feature = "board-rk3399", not(feature = "board-apple")))]
pub(super) fn persist(caller: UpdateCaller, r: &SelfUpdateRecord, key: &[u8; 32]) -> Result<(), OtaStatus> {
    caller.with_store(|s| { r.stage_authenticated(s, key)?; s.commit() }).map_err(storage_error)
}

#[cfg(any(feature = "board-rk3399", feature = "board-apple"))]
static DERIVED_OTA_KEY: RankedIrqSpinLock<Option<(OtaKeyText, [u8; 32])>, Arm64, { rank::IRQ_DEV }> = RankedIrqSpinLock::new(None);

/// The 32 bytes `text` names. A phrase is slow to derive, so the last one is kept.
#[cfg(any(feature = "board-rk3399", feature = "board-apple"))]
pub(super) fn derived_ota_key(text: &OtaKeyText) -> [u8; 32] {
    if let Some((held, key)) = *DERIVED_OTA_KEY.lock() {
        if held == *text { return key; }
    }
    let key = text.key();
    *DERIVED_OTA_KEY.lock() = Some((*text, key));
    key
}

/// The key the store holds. A persistent, writable store without one gets six random words when
/// `mint` is set. A key file that cannot be used stays as it is.
#[cfg(any(feature = "board-rk3399", feature = "board-apple"))]
pub(super) fn stored_ota_key(caller: UpdateCaller, mint: bool) -> Option<OtaKeyText> {
    let read = caller.with_store(|s| Ok((read_stored_ota_key(s), s.device().is_persistent() && s.device().is_ota_writable())));
    match read {
        Ok((StoredOtaKey::Key(text), _)) => Some(text),
        Ok((StoredOtaKey::Unusable, _)) => {
            kprintln!("[ota] the store's key file is neither six words nor 64 hex digits: ignored");
            None
        }
        Ok((StoredOtaKey::Absent, true)) if mint => mint_ota_key(caller),
        _ => None,
    }
}

/// Without hardware entropy there is no key: a guessable one would let anybody in.
#[cfg(any(feature = "board-rk3399", feature = "board-apple"))]
fn mint_ota_key(caller: UpdateCaller) -> Option<OtaKeyText> {
    let mut random = [0; 16];
    let seeded = crate::entropy::RNG.lock().try_fill_crypto(&mut random);
    let phrase = seeded.then(|| generate_ota_phrase(&random));
    makepad_os_core::aead::wipe_bytes(&mut random);
    let Some(phrase) = phrase else {
        kprintln!("[ota] no hardware random numbers: no key generated, network updates stay off");
        return None;
    };
    // Also the seal of the board's journal: one an unknown key sealed is of no use.
    let key = derived_ota_key(&phrase);
    let stored = caller.with_store(|s| {
        makepad_os_core::self_update::stage_reseal(s, None, &key)?;
        s.put_kv(OTA_KEY_PATHS[0], phrase.as_str().as_bytes())?;
        s.flush()
    });
    match stored {
        Ok(()) => {
            kprintln!("[ota] generated new 6-word /etc/ota.key");
            Some(phrase)
        }
        Err(e) => {
            kprintln!("[ota] cannot store a new key: {:?}", e);
            None
        }
    }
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


/// The board's slots and journal, sealed by the device key.
struct Slots([u8; 32]);

impl UpdateStore for Slots {
    type Dev = StoreDev;
    const KIND: KernelImageKind = KernelImageKind::Arm64Image;

    fn with<T>(&self, f: impl FnOnce(&mut Store<'_, StoreDev>) -> Result<T, HalError>) -> Result<T, HalError> { with_store(|s| f(s)) }
    fn seal(&self) -> RecordSeal<'_> { RecordSeal::DeviceKey(&self.0) }

    fn stage_journal(&self, s: &mut Store<'_, StoreDev>, r: &SelfUpdateRecord) -> Result<(), HalError> {
        #[cfg(feature = "board-apple")]
        return s.stage_put_kv(apple_jit::JOURNAL_KEY, &r.seal(&self.0));
        #[cfg(not(feature = "board-apple"))]
        r.stage_authenticated(s, &self.0)
    }

    fn settle(&self, s: &mut Store<'_, StoreDev>) -> Result<(), HalError> {
        if s.device().is_persistent() { s.flush()?; }
        s.device().invalidate_cache();
        s.forget_index();
        Ok(())
    }

    fn write_kernel(&self, slot: u8, image: &[u8]) -> Result<(), HalError> {
        with_store(|s| { s.put_kv(SLOTS[usize::from(slot)], image)?; self.settle(s) })
    }

    fn read_kernel(&self, _: &SelfUpdateRecord, slot: u8) -> Result<Vec<u8>, HalError> {
        with_store(|s| pal_arm64::read_store_value(s, SLOTS[usize::from(slot)]))
    }

    fn factory_kernel(&self) -> Result<Vec<u8>, HalError> {
        // Its journal always names the active slot's image.
        #[cfg(feature = "board-apple")]
        return Err(HalError::NotFound);
        #[cfg(not(feature = "board-apple"))]
        factory_image(UpdateCaller::Background)
    }
}

/// The kernel the first stage chains into while no slot was ever committed.
#[cfg(not(feature = "board-apple"))]
pub(super) fn factory_image(caller: UpdateCaller) -> Result<Vec<u8>, HalError> {
    let (image, digest) = caller.with_store(|s| Ok((
        pal_arm64::read_store_value(s, b"/boot/kernel.Image")?,
        pal_arm64::read_store_value(s, b"/boot/kernel.sha256")?,
    )))?;
    let expected = core::str::from_utf8(&digest).ok().and_then(|s| makepad_os_core::arm64::parse_hex32(s.trim_ascii()));
    if expected == Some(makepad_os_core::ota::Sha256::digest(&image)) { Ok(image) } else { Err(HalError::Corrupt) }
}

fn stage_errno(e: StageError) -> i32 {
    kprintln!("[self-update] stage refused: {:?}", e);
    match e {
        StageError::Reject(why) => why.errno(),
        StageError::Busy(_) => -SU_EBUSY,
        StageError::Store(e) => -pal_arm64::errno(e),
    }
}

pub(super) fn running_slot() -> Option<u8> {
    BOOTED.lock().map(|t| t.slot).filter(|&s| s < 2)
}

/// Journals `Staging`, writes the slot, and journals `Verified` with the digest the store's read
/// path gives back, not the receive buffer's. The slot is left unpaired: a push over the network
/// stores the shared resident beside its kernel, and that is the one it must boot.
#[cfg(all(feature = "board-rk3399", not(feature = "board-apple")))]
pub(super) fn stage_verified(record: &mut SelfUpdateRecord, slot: u8, sha256: [u8; 32], payload: &[u8], epoch: u64, device_key: &[u8; 32]) -> Result<(), OtaStatus> {
    Stager { store: &Slots(*device_key), running: running_slot(), epoch }.kernel(record, slot, payload, sha256, None, false).map_err(|e| match e {
        StageError::Reject(_) | StageError::Busy(_) => OtaStatus::BadPayload,
        StageError::Store(e) => storage_error(e),
    })
}

/// The resident of this boot.
#[cfg(any(feature = "board-rk3399", feature = "board-apple"))]
#[derive(Clone, Copy)]
pub(super) struct BootResident {
    pub key: &'static [u8],
    /// The pair it belongs to, `None` for the shared one.
    pub pair: Option<SlotResident>,
    /// The boots of a trial read a pair back whole before it is started.
    pub trial: bool,
}

/// Picks the resident of the slot this kernel was booted from, else the shared one. An error is
/// final: a slot's own resident that is refused is never replaced by the shared one.
#[cfg(any(feature = "board-rk3399", feature = "board-apple"))]
pub(super) fn boot_resident(caller: UpdateCaller) -> Result<BootResident, ResidentReject> {
    let key = *SELF_UPDATE_KEY_MATERIAL.lock();
    let slot = running_slot();
    #[cfg(feature = "board-apple")]
    let kernel = slot.and_then(|_| apple_jit::running_kernel_digest());
    let (picked, trial) = caller.with_store(|s| {
        #[cfg(feature = "board-apple")]
        let trial = apple_jit::on_trial();
        #[cfg(not(feature = "board-apple"))]
        let (kernel, trial) = match (slot, key) {
            (Some(slot), Some(key)) => {
                let r = SelfUpdateRecord::read_authenticated(s, &key)?;
                (r.kernel_in(slot), r.phase() == makepad_os_core::self_update::UpdatePhase::TrialBoot)
            }
            _ => (None, false),
        };
        Ok((match (slot, kernel, key) {
            (Some(slot), Some(kernel), Some(key)) => SlotResident::select(s, slot, &kernel, RecordSeal::DeviceKey(&key), &KernelInterfaces::OWN),
            _ => SlotResident::shared(s),
        }, trial))
    }).map_err(ResidentReject::Store)?;
    Ok(match picked? {
        ResidentSource::Paired(pair, key) => BootResident { key, pair: Some(pair), trial },
        ResidentSource::Shared(key) => BootResident { key, pair: None, trial },
        // What a load then reports as absent.
        ResidentSource::Missing => BootResident { key: RESIDENT_KEY, pair: None, trial },
    })
}

/// The value of [`TRIAL_TIMEOUT_KEY`]: the trial's budget, bound to the journal generation of
/// the attempt it was written for, so a later trial pushed over the network (which writes none)
/// never inherits it.
#[cfg(any(feature = "board-rk3399", feature = "board-apple"))]
pub(super) fn trial_budget(budget_ms: u32, generation: u64) -> [u8; 12] {
    let mut budget = [0; 12];
    budget[..4].copy_from_slice(&budget_ms.to_le_bytes());
    budget[4..].copy_from_slice(&generation.to_le_bytes());
    budget
}

#[cfg(any(feature = "board-rk3399", feature = "board-apple"))]
pub(super) fn start_trial_deadline(s: &mut Store<'_, StoreDev>, generation: u64) {
    let mut b = [0; 12];
    let budget = match s.get_kv(TRIAL_TIMEOUT_KEY, &mut b) {
        Ok(12) if b[4..] == generation.to_le_bytes() => u32::from_le_bytes(b[..4].try_into().unwrap()).max(1),
        _ => return,
    };
    TRIAL_DEADLINE_NS.store(timer::monotonic_ns().saturating_add(u64::from(budget) * 1_000_000), Ordering::Release);
    kprintln!("[self-update] trial boot: commit within {} ms or the board resets and rolls back", budget);
}

#[cfg(feature = "board-apple")]
pub(super) fn trial_expired() -> bool {
    let deadline = TRIAL_DEADLINE_NS.load(Ordering::Acquire);
    deadline != 0 && timer::monotonic_ns() > deadline
}

/// Answers the thread in `wait_request`.
#[cfg(any(feature = "board-rk3399", feature = "board-apple"))]
pub(super) fn answer_kexec(rc: i32) {
    KEXEC_REPLY.store(rc as u32, Ordering::Release);
    sched_arm64::futex_wake(KEXEC_REPLY.as_ptr(), u32::MAX);
}

#[cfg(not(feature = "board-apple"))]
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
#[cfg(not(feature = "board-rk3566"))]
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

#[cfg(feature = "board-apple")]
use apple_jit::read_journal;

#[cfg(not(feature = "board-apple"))]
pub(super) fn read_journal(caller: UpdateCaller, key: &[u8; 32]) -> Result<SelfUpdateRecord, i32> {
    match caller.with_store(|s| SelfUpdateRecord::read_authenticated(s, key)) {
        Ok(r) => Ok(r),
        Err(HalError::NotFound) => Ok(SelfUpdateRecord::default()),
        Err(_) => Err(-SU_EIO),
    }
}

/// Stages a kernel, or the resident image `is_resident_image` recognizes.
pub extern "C" fn kernel_self_update_stage(img: *const u8, len: usize, expected_sha256: *const u8, commit_oid: *const u8) -> i32 {
    if sched_arm64::thread_is_rt() != 0 { return -SU_EPERM; }
    if img.is_null() || expected_sha256.is_null() {
        return -SU_EINVAL;
    }
    let mut head = [0; 64];
    let peek = len.min(head.len());
    // SAFETY: a fixed-size kernel copy, faultable only through uaccess.
    if let Err(e) = unsafe { try_copy_from_guest(&mut head[..peek], img as usize) } { return e; }
    if is_resident_image(&head[..peek]) { return kernel_self_update_stage_resident(img, len, expected_sha256, commit_oid); }
    if len > makepad_os_core::kernel_verify::KEXEC_MAX_BYTES {
        return -SU_EFBIG;
    }
    if !guest_range_ok(img as usize, len) { return EFAULT; }
    let run = || -> Result<i32, i32> {
        let (expected, oid) = stage_args(expected_sha256, commit_oid)?;
        let _busy = SelfUpdateBusy::take()?;
        let key = SELF_UPDATE_KEY_MATERIAL.lock().ok_or(-SU_EPERM)?;
        // The kernel's own copy: the caller's memory is never read twice.
        let mut copy = pal_arm64::staging(len).map_err(|_| -SU_ENOMEM)?;
        // SAFETY: uaccess reads the caller's image into private storage before taking STORE.
        unsafe { try_copy_from_guest(&mut copy, img as usize) }?;
        let digest = check_stage_image(KernelImageKind::Arm64Image, &copy, &expected).map_err(|e| stage_errno(e.into()))?;
        #[cfg(feature = "board-apple")]
        apple_jit::check_page_size(&copy)?;
        let mut record = read_journal(UpdateCaller::Background, &key)?;
        let slot = record.stage_target(running_slot()).map_err(|why| stage_errno(StageError::Busy(why)))?;
        stager(&Slots(key)).kernel(&mut record, slot, &copy, digest, Some(&oid), true).map_err(stage_errno)?;
        kprintln!("[self-update] staged slot {}: {} KiB", slot, len >> 10);
        Ok(i32::from(slot))
    };
    run().unwrap_or_else(|e| e)
}

fn stage_args(expected_sha256: *const u8, commit_oid: *const u8) -> Result<([u8; 32], [u8; 20]), i32> {
    let mut expected = [0; 32];
    let mut oid = [0; 20];
    // SAFETY: fixed-size kernel copies, faultable only through uaccess.
    unsafe {
        try_copy_from_guest(&mut expected, expected_sha256 as usize)?;
        if !commit_oid.is_null() { try_copy_from_guest(&mut oid, commit_oid as usize)?; }
    }
    Ok((expected, oid))
}

fn stager(slots: &Slots) -> Stager<'_, Slots> {
    Stager { store: slots, running: running_slot(), epoch: pal_arm64::boot_epoch() }
}

/// Stages a resident image for the kernel staged before it from the same commit, else for the
/// active kernel. Returns the slot, whose trial `kernel_self_update_kexec` starts.
pub extern "C" fn kernel_self_update_stage_resident(img: *const u8, len: usize, expected_sha256: *const u8, commit_oid: *const u8) -> i32 {
    if sched_arm64::thread_is_rt() != 0 { return -SU_EPERM; }
    if img.is_null() || expected_sha256.is_null() {
        return -SU_EINVAL;
    }
    if !guest_range_ok(img as usize, len) { return EFAULT; }
    let run = || -> Result<i32, i32> {
        let (expected, oid) = stage_args(expected_sha256, commit_oid)?;
        let _busy = SelfUpdateBusy::take()?;
        let key = SELF_UPDATE_KEY_MATERIAL.lock().ok_or(-SU_EPERM)?;
        let mut record = read_journal(UpdateCaller::Background, &key)?;
        // SAFETY: into the stager's own buffer. What it stores is judged by its digest there.
        let mut read = |off: usize, out: &mut [u8]| unsafe { try_copy_from_guest(out, img as usize + off) }.is_ok();
        let slot = stager(&Slots(key)).resident(&mut record, len, &mut read, expected, &oid, &KernelInterfaces::OWN).map_err(stage_errno)?;
        kprintln!("[self-update] staged slot {}: resident of {} KiB", slot, len >> 10);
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
    #[cfg(feature = "board-apple")]
    apple_jit::wake_house();
    #[cfg(all(feature = "board-rk3399", not(feature = "board-apple")))]
    super::raw_net::wake_service();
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
    #[cfg(feature = "board-apple")]
    let committed = apple_jit::commit_booted();
    #[cfg(not(feature = "board-apple"))]
    let committed = {
        let key = *SELF_UPDATE_KEY_MATERIAL.lock();
        let booted = *BOOTED.lock();
        commit_booted(UpdateCaller::Background, booted, key.as_ref())
    };
    match committed {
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
