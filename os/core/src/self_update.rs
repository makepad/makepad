//! A/B kernel update journal. Persist each transition with a single store `put_kv`.
//! In particular, commit the consumed trial attempt before transferring control to it.
//! On a write error, keep running the known-good image and reload the journal before retrying.
//! The new superblock may have reached the device even if its final flush reported an error.

use crate::abi::{crc32_ieee, SelfUpdateStatus};
use crate::hal::HalError;
use crate::kernel_verify::{self, KernelVerifyError};
use crate::store::{BlockDevice, Store};

pub const JOURNAL_TAG: &[u8] = b"/sys/boot/self_update.mac";
pub const TICKET_KEY: &[u8] = b"/sys/boot/handoff.bin";
pub const SELF_UPDATE_KEY: &[u8] = b"/sys/boot/self_update.bin";
/// The trial's watchdog budget (u32 LE milliseconds), written with the trial attempt, so the
/// trial kernel arms the same deadline its predecessor promised.
pub const TRIAL_TIMEOUT_KEY: &[u8] = b"/sys/boot/self_update.trial";
/// The 20-byte source commit the staged image was built from.
pub const COMMIT_OID_KEY: &[u8] = b"/sys/boot/self_update.oid";
/// `last_error` of a trial that booted but never committed (a hang the watchdog reset, a crash,
/// or a failed health gate): the next boot that is not the trial rolls it back with this code.
/// Distinct from every `OtaStatus` value.
pub const ERR_TRIAL_UNCONFIRMED: u32 = 0x100;
/// `last_error` after the user rolled a confirmed update back from safe mode.
pub const ERR_USER_ROLLBACK: u32 = 0x101;
/// The kernel the last confirmed update replaced (`PreviousKernel`), for a user rollback.
pub const PREVIOUS_KEY: &[u8] = b"/sys/boot/self_update.prev";
const MAGIC: [u8; 8] = *b"MKPUPD01";
const VERSION: u32 = 1;
const MAX_TRIES: u8 = 5;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum UpdatePhase {
    Idle = 0,
    Staging = 1,
    Verified = 2,
    Armed = 3,
    TrialBoot = 4,
    Confirmed = 5,
    RolledBack = 6,
}

impl UpdatePhase {
    fn decode(value: u8) -> Option<Self> {
        Some(match value {
            0 => Self::Idle,
            1 => Self::Staging,
            2 => Self::Verified,
            3 => Self::Armed,
            4 => Self::TrialBoot,
            5 => Self::Confirmed,
            6 => Self::RolledBack,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BootDecision {
    BootActive(u8),
    BootTrial(u8),
    RollbackToActive(u8),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SelfUpdateRecord {
    magic: [u8; 8],
    version: u32,
    generation: u64,
    active_slot: u8,
    pending_slot: u8,
    tries_remaining: u8,
    phase: u8,
    active_epoch: u64,
    pending_epoch: u64,
    active_sha256: [u8; 32],
    pending_sha256: [u8; 32],
    pending_size: u64,
    rollback_count: u32,
    last_error: u32,
    crc32: u32,
}

impl Default for SelfUpdateRecord {
    fn default() -> Self {
        Self::new(0, [0; 32], 0).unwrap()
    }
}

impl SelfUpdateRecord {
    pub const SIZE: usize = 124;

    pub fn active_slot(&self) -> u8 { self.active_slot }
    pub fn pending_slot(&self) -> u8 { self.pending_slot }
    pub fn phase(&self) -> UpdatePhase { UpdatePhase::decode(self.phase).unwrap() }
    pub fn generation(&self) -> u64 { self.generation }
    pub fn tries_remaining(&self) -> u8 { self.tries_remaining }
    pub fn active_epoch(&self) -> u64 { self.active_epoch }
    pub fn pending_epoch(&self) -> u64 { self.pending_epoch }
    pub fn active_sha256(&self) -> [u8; 32] { self.active_sha256 }
    pub fn pending_sha256(&self) -> [u8; 32] { self.pending_sha256 }
    pub fn pending_size(&self) -> u64 { self.pending_size }
    pub fn rollback_count(&self) -> u32 { self.rollback_count }
    pub fn last_error(&self) -> u32 { self.last_error }

    /// A missing record and a damaged one are distinct boot outcomes.
    pub fn read_from<D: BlockDevice>(store: &mut Store<'_, D>) -> Result<Self, HalError> {
        let mut bytes = [0; Self::SIZE];
        let n = store.get_kv(SELF_UPDATE_KEY, &mut bytes).map_err(|e| {
            if e == HalError::InvalidArg { HalError::Corrupt } else { e }
        })?;
        Self::from_bytes(&bytes[..n]).map_err(|_| HalError::Corrupt)
    }

    pub fn read_authenticated<D: BlockDevice>(s: &mut Store<'_, D>, key: &[u8; 32]) -> Result<Self, HalError> {
        let record = Self::read_from(s)?;
        let mut tag = [0; 32];
        if s.get_kv(JOURNAL_TAG, &mut tag).map_err(|_| HalError::Corrupt)? != tag.len() || !record.verify_tag(key, &tag) {
            return Err(HalError::Corrupt);
        }
        Ok(record)
    }

    /// The caller can stage a kexec receipt in the same store transaction.
    pub fn stage_authenticated<D: BlockDevice>(&self, s: &mut Store<'_, D>, key: &[u8; 32]) -> Result<(), HalError> {
        s.stage_put_kv(SELF_UPDATE_KEY, &self.to_bytes())?;
        s.stage_put_kv(JOURNAL_TAG, &self.authentication_tag(key))
    }

    pub fn write_to<D: BlockDevice>(&self, store: &mut Store<'_, D>) -> Result<(), HalError> {
        store.put_kv(SELF_UPDATE_KEY, &self.to_bytes())
    }

    pub fn new(active_slot: u8, active_sha256: [u8; 32], active_epoch: u64) -> Result<Self, &'static str> {
        if active_slot > 1 {
            return Err("invalid active slot");
        }
        let mut r = Self {
            magic: MAGIC, version: VERSION, generation: 0, active_slot, pending_slot: active_slot,
            tries_remaining: 0, phase: UpdatePhase::Idle as u8, active_epoch, pending_epoch: 0,
            active_sha256, pending_sha256: [0; 32], pending_size: 0, rollback_count: 0,
            last_error: 0, crc32: 0,
        };
        r.crc32 = r.checksum();
        Ok(r)
    }

    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut b = [0; Self::SIZE];
        b[..8].copy_from_slice(&self.magic);
        b[8..12].copy_from_slice(&self.version.to_le_bytes());
        b[12..20].copy_from_slice(&self.generation.to_le_bytes());
        b[20..24].copy_from_slice(&[self.active_slot, self.pending_slot, self.tries_remaining, self.phase]);
        b[24..32].copy_from_slice(&self.active_epoch.to_le_bytes());
        b[32..40].copy_from_slice(&self.pending_epoch.to_le_bytes());
        b[40..72].copy_from_slice(&self.active_sha256);
        b[72..104].copy_from_slice(&self.pending_sha256);
        b[104..112].copy_from_slice(&self.pending_size.to_le_bytes());
        b[112..116].copy_from_slice(&self.rollback_count.to_le_bytes());
        b[116..120].copy_from_slice(&self.last_error.to_le_bytes());
        b[120..].copy_from_slice(&self.crc32.to_le_bytes());
        b
    }

    /// The record magic separates this HMAC input from OTA commands and boot receipts.
    pub fn authentication_tag(&self, key: &[u8; 32]) -> [u8; 32] {
        crate::arm64::hmac_sha256(key, &self.to_bytes())
    }

    pub fn verify_tag(&self, key: &[u8; 32], tag: &[u8; 32]) -> bool {
        let diff = self.authentication_tag(key).iter().zip(tag).fold(0u8, |d, (a, b)| d | (a ^ b));
        core::hint::black_box(diff) == 0
    }

    fn checksum(&self) -> u32 {
        crc32_ieee(&self.to_bytes()[..120])
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, &'static str> {
        let b: &[u8; Self::SIZE] = bytes.try_into().map_err(|_| "invalid journal length")?;
        if b[..8] != MAGIC || b[8..12] != VERSION.to_le_bytes() || b[120..] != crc32_ieee(&b[..120]).to_le_bytes() {
            return Err("invalid journal header or checksum");
        }
        let r = Self {
            magic: MAGIC, version: VERSION, generation: u64::from_le_bytes(b[12..20].try_into().unwrap()),
            active_slot: b[20], pending_slot: b[21], tries_remaining: b[22], phase: b[23],
            active_epoch: u64::from_le_bytes(b[24..32].try_into().unwrap()),
            pending_epoch: u64::from_le_bytes(b[32..40].try_into().unwrap()),
            active_sha256: b[40..72].try_into().unwrap(), pending_sha256: b[72..104].try_into().unwrap(),
            pending_size: u64::from_le_bytes(b[104..112].try_into().unwrap()),
            rollback_count: u32::from_le_bytes(b[112..116].try_into().unwrap()),
            last_error: u32::from_le_bytes(b[116..120].try_into().unwrap()),
            crc32: u32::from_le_bytes(b[120..].try_into().unwrap()),
        };
        let same = r.active_slot == r.pending_slot;
        let valid = match UpdatePhase::decode(r.phase).ok_or("unknown update phase")? {
            UpdatePhase::Idle => same && r.tries_remaining == 0 && r.pending_size == 0,
            UpdatePhase::Staging | UpdatePhase::Verified | UpdatePhase::RolledBack => !same && r.pending_size > 0 && r.tries_remaining == 0,
            UpdatePhase::Armed => !same && r.pending_size > 0 && (1..=MAX_TRIES).contains(&r.tries_remaining),
            UpdatePhase::TrialBoot => !same && r.pending_size > 0 && r.tries_remaining < MAX_TRIES,
            UpdatePhase::Confirmed => same && r.pending_size > 0 && r.tries_remaining == 0
                && r.active_epoch == r.pending_epoch && r.active_sha256 == r.pending_sha256,
        };
        if r.active_slot > 1 || r.pending_slot > 1 || !valid {
            return Err("invalid update state");
        }
        Ok(r)
    }

    fn transition(&mut self, phase: UpdatePhase) {
        self.phase = phase as u8;
        self.generation = self.generation.wrapping_add(1);
        self.crc32 = self.checksum();
    }

    pub fn begin_stage(&mut self, slot: u8, sha256: [u8; 32], size: u64, epoch: u64) -> Result<(), &'static str> {
        if slot > 1 || slot == self.active_slot || size == 0 {
            return Err("staging requires an inactive slot and a nonempty image");
        }
        if self.phase == UpdatePhase::Armed as u8 || self.phase == UpdatePhase::TrialBoot as u8 {
            return Err("a trial is outstanding");
        }
        self.pending_slot = slot;
        self.pending_sha256 = sha256;
        self.pending_size = size;
        self.pending_epoch = epoch;
        self.tries_remaining = 0;
        self.last_error = 0;
        self.transition(UpdatePhase::Staging);
        Ok(())
    }

    pub fn mark_verified(&mut self, computed_sha256: [u8; 32]) -> Result<(), &'static str> {
        if self.phase != UpdatePhase::Staging as u8 || self.pending_sha256 != computed_sha256 {
            return Err("staged image required with matching SHA-256");
        }
        self.transition(UpdatePhase::Verified);
        Ok(())
    }

    pub fn arm_trial(&mut self, tries: u8) -> Result<(), &'static str> {
        if self.phase != UpdatePhase::Verified as u8 {
            return Err("verified image required");
        }
        self.tries_remaining = tries.clamp(1, MAX_TRIES);
        self.transition(UpdatePhase::Armed);
        Ok(())
    }

    pub fn on_boot_start(&mut self) -> BootDecision {
        if self.phase != UpdatePhase::Armed as u8 && self.phase != UpdatePhase::TrialBoot as u8 {
            return BootDecision::BootActive(self.active_slot);
        }
        if self.tries_remaining > 0 {
            self.tries_remaining -= 1;
            self.transition(UpdatePhase::TrialBoot);
            return BootDecision::BootTrial(self.pending_slot);
        }
        self.rollback_count = self.rollback_count.saturating_add(1);
        self.transition(UpdatePhase::RolledBack);
        BootDecision::RollbackToActive(self.active_slot)
    }

    /// A trial image that no longer reads back with its verified digest cannot
    /// benefit from another attempt. Preserve the active identity and record why.
    pub fn reject_trial(&mut self, error: u32) -> Result<u8, &'static str> {
        if self.phase() != UpdatePhase::TrialBoot { return Err("no trial in progress"); }
        self.tries_remaining = 0;
        self.rollback_count = self.rollback_count.saturating_add(1);
        self.last_error = error;
        self.transition(UpdatePhase::RolledBack);
        Ok(self.active_slot)
    }

    pub fn confirm_healthy(&mut self) -> Result<u8, &'static str> {
        if self.phase != UpdatePhase::TrialBoot as u8 {
            return Err("confirmation requires a running trial");
        }
        self.active_slot = self.pending_slot;
        self.active_epoch = self.pending_epoch;
        self.active_sha256 = self.pending_sha256;
        self.tries_remaining = 0;
        self.transition(UpdatePhase::Confirmed);
        Ok(self.active_slot)
    }
}

impl SelfUpdateRecord {
    /// The PAL's view of the journal. `watchdog_active` is the kernel's to say.
    pub fn status(&self, watchdog_active: bool) -> SelfUpdateStatus {
        use crate::abi::*;
        let phase = self.phase();
        let (state, staged) = match phase {
            UpdatePhase::Idle => (SELF_UPDATE_STATE_IDLE, false),
            UpdatePhase::Staging | UpdatePhase::Verified => (SELF_UPDATE_STATE_STAGING, true),
            UpdatePhase::Armed | UpdatePhase::TrialBoot => (SELF_UPDATE_STATE_TRIAL_ARMED, true),
            UpdatePhase::Confirmed => (SELF_UPDATE_STATE_COMMITTED, false),
            UpdatePhase::RolledBack => (SELF_UPDATE_STATE_ROLLED_BACK, false),
        };
        SelfUpdateStatus {
            active_slot: self.active_slot,
            trial_slot: if staged { self.pending_slot } else { SELF_UPDATE_NO_SLOT },
            state,
            watchdog_active: u8::from(watchdog_active),
            boot_generation: self.generation as u32,
            active_digest: self.active_sha256,
            staged_digest: if phase == UpdatePhase::Idle { [0; 32] } else { self.pending_sha256 },
            last_error: self.last_error,
        }
    }

    /// The slot a new image may be staged into: the inactive one, never the committed slot (the
    /// rollback target) and never `running_slot`, the store slot this kernel was booted from.
    pub fn stage_target(&self, running_slot: Option<u8>) -> Result<u8, &'static str> {
        if matches!(self.phase(), UpdatePhase::Armed | UpdatePhase::TrialBoot) {
            return Err("a trial is outstanding");
        }
        let slot = 1 - self.active_slot;
        if running_slot == Some(slot) {
            return Err("the inactive slot holds the running kernel");
        }
        Ok(slot)
    }

    /// Called by a boot that is NOT the outstanding trial: that trial never committed, so it
    /// ends here and the committed slot stays active. Returns whether the record changed.
    pub fn end_unconfirmed_trial(&mut self) -> bool {
        if self.phase() == UpdatePhase::Armed {
            self.on_boot_start();
        }
        self.reject_trial(ERR_TRIAL_UNCONFIRMED).is_ok()
    }
}

/// The kernel identity a confirmed update replaced, bound to the generation of the journal that
/// confirmed it: once the journal moves on (a new image is staged over that slot), it no longer
/// names anything to roll back to. An all-zero digest is the factory kernel, which has no slot
/// image.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PreviousKernel {
    pub slot: u8,
    pub epoch: u64,
    pub sha256: [u8; 32],
    /// The `SelfUpdateRecord` generation of the confirmation that replaced it.
    pub generation: u64,
}

const PREVIOUS_MAGIC: [u8; 8] = *b"MKPPRV01";

impl PreviousKernel {
    const BODY: usize = 64;
    pub const SIZE: usize = Self::BODY + 32;

    /// The active identity of `r`, before `r` confirms its trial.
    pub fn replaced_by(r: &SelfUpdateRecord) -> Self {
        Self { slot: r.active_slot, epoch: r.active_epoch, sha256: r.active_sha256, generation: 0 }
    }

    pub fn is_factory(&self) -> bool {
        self.sha256 == [0; 32]
    }

    fn body(&self) -> [u8; Self::BODY] {
        let mut b = [0; Self::BODY];
        b[..8].copy_from_slice(&PREVIOUS_MAGIC);
        b[8] = self.slot;
        b[16..24].copy_from_slice(&self.epoch.to_le_bytes());
        b[24..32].copy_from_slice(&self.generation.to_le_bytes());
        b[32..].copy_from_slice(&self.sha256);
        b
    }

    /// The body, then its HMAC under the device key (the magic separates it from the journal's).
    pub fn encode(&self, key: &[u8; 32]) -> [u8; Self::SIZE] {
        let mut b = [0; Self::SIZE];
        let body = self.body();
        b[..Self::BODY].copy_from_slice(&body);
        b[Self::BODY..].copy_from_slice(&crate::arm64::hmac_sha256(key, &body));
        b
    }

    pub fn decode(b: &[u8], key: &[u8; 32]) -> Option<Self> {
        let b: &[u8; Self::SIZE] = b.try_into().ok()?;
        let p = Self {
            slot: b[8],
            epoch: u64::from_le_bytes(b[16..24].try_into().unwrap()),
            generation: u64::from_le_bytes(b[24..32].try_into().unwrap()),
            sha256: b[32..64].try_into().unwrap(),
        };
        let diff = p.encode(key).iter().zip(b).fold(0u8, |d, (x, y)| d | (x ^ y));
        (core::hint::black_box(diff) == 0 && p.slot <= 1).then_some(p)
    }

    /// Stages the record for the journal `confirmed` (already confirmed) in the same transaction.
    pub fn stage_authenticated<D: BlockDevice>(self, s: &mut Store<'_, D>, key: &[u8; 32], confirmed: &SelfUpdateRecord) -> Result<(), HalError> {
        s.stage_put_kv(PREVIOUS_KEY, &Self { generation: confirmed.generation, ..self }.encode(key))
    }

    /// None when there is none, or none that reads back whole and authenticates.
    pub fn read_authenticated<D: BlockDevice>(s: &mut Store<'_, D>, key: &[u8; 32]) -> Result<Option<Self>, HalError> {
        let mut b = [0; Self::SIZE];
        match s.get_kv(PREVIOUS_KEY, &mut b) {
            Ok(n) => Ok(Self::decode(&b[..n], key)),
            // InvalidArg: longer than a record.
            Err(HalError::NotFound | HalError::InvalidArg | HalError::Corrupt) => Ok(None),
            Err(e) => Err(e),
        }
    }
}

impl SelfUpdateRecord {
    /// Where a user rollback goes: the kernel `prev` names, if this journal is the very
    /// confirmation that replaced it and it lives in the other slot.
    pub fn rollback_target(&self, prev: Option<&PreviousKernel>) -> Option<PreviousKernel> {
        let prev = *prev?;
        (self.phase() == UpdatePhase::Confirmed && prev.generation == self.generation && prev.slot == 1 - self.active_slot)
            .then_some(prev)
    }

    /// Makes `target` (from `rollback_target`) the active kernel again, with no update pending.
    pub fn roll_back_to(&mut self, target: &PreviousKernel) -> Result<u8, &'static str> {
        if self.rollback_target(Some(target)) != Some(*target) {
            return Err("nothing to roll back to");
        }
        self.active_slot = target.slot;
        self.pending_slot = target.slot;
        self.active_epoch = target.epoch;
        self.active_sha256 = target.sha256;
        self.pending_epoch = 0;
        self.pending_sha256 = [0; 32];
        self.pending_size = 0;
        self.tries_remaining = 0;
        self.rollback_count = self.rollback_count.saturating_add(1);
        self.last_error = ERR_USER_ROLLBACK;
        self.transition(UpdatePhase::Idle);
        Ok(self.active_slot)
    }
}

/// Why a user rollback did not happen. Nothing was written.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RollbackRefusal {
    /// No journal, or no replaced kernel it still points at.
    NoAlternate,
    /// The replaced kernel's slot no longer reads back as the image that was confirmed away.
    BadImage,
    Store(HalError),
}

impl RollbackRefusal {
    /// The PAL's negative errno.
    pub fn errno(self) -> i32 {
        match self {
            Self::NoAlternate => -2,  // ENOENT
            Self::BadImage => -74,    // EBADMSG
            Self::Store(_) => -5,     // EIO
        }
    }
}

/// The target of a user rollback, read from the store (journal and `PreviousKernel`).
pub fn rollback_target<D: BlockDevice>(s: &mut Store<'_, D>, key: &[u8; 32]) -> Result<(SelfUpdateRecord, PreviousKernel), RollbackRefusal> {
    let r = match SelfUpdateRecord::read_authenticated(s, key) {
        Ok(r) => r,
        Err(HalError::NotFound) => return Err(RollbackRefusal::NoAlternate),
        Err(e) => return Err(RollbackRefusal::Store(e)),
    };
    let prev = PreviousKernel::read_authenticated(s, key).map_err(RollbackRefusal::Store)?;
    let target = r.rollback_target(prev.as_ref()).ok_or(RollbackRefusal::NoAlternate)?;
    Ok((r, target))
}

/// Rolls the journal back to the kernel the last confirmed update replaced, in one transaction
/// that also drops the `PreviousKernel` record. `image_ok` reads the target's slot back against
/// its digest (never asked for the factory kernel). Returns the slot now active.
pub fn roll_back_journal<D: BlockDevice>(
    s: &mut Store<'_, D>,
    key: &[u8; 32],
    image_ok: impl FnOnce(&mut Store<'_, D>, &PreviousKernel) -> bool,
) -> Result<u8, RollbackRefusal> {
    let (mut r, target) = rollback_target(s, key)?;
    if !target.is_factory() && !image_ok(s, &target) {
        return Err(RollbackRefusal::BadImage);
    }
    let slot = r.roll_back_to(&target).map_err(|_| RollbackRefusal::NoAlternate)?;
    let staged = r.stage_authenticated(s, key).and_then(|()| s.stage_delete_kv(PREVIOUS_KEY)).and_then(|()| s.commit());
    staged.map_err(RollbackRefusal::Store)?;
    Ok(slot)
}

/// The two kinds of kernel image a slot holds.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum KernelImageKind {
    X86_64Elf,
    Arm64Image,
}

/// Why `check_stage_image` refused an image.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StageReject {
    Empty,
    TooLarge,
    BadImage(KernelVerifyError),
    DigestMismatch,
}

impl StageReject {
    /// The PAL's negative errno.
    pub fn errno(self) -> i32 {
        match self {
            Self::Empty => -22,          // EINVAL
            Self::TooLarge => -27,       // EFBIG
            Self::BadImage(_) => -8,     // ENOEXEC
            Self::DigestMismatch => -74, // EBADMSG
        }
    }
}

/// The kernel's own check of an image before it is staged or booted: the static verifier
/// (headers, W^X, link base, and on x86_64 no SIMD/x87 at any instruction boundary), then the
/// SHA-256 the builder promised. Returns that digest.
pub fn check_stage_image(kind: KernelImageKind, img: &[u8], expected_sha256: &[u8; 32]) -> Result<[u8; 32], StageReject> {
    if img.is_empty() {
        return Err(StageReject::Empty);
    }
    if img.len() > kernel_verify::KEXEC_MAX_BYTES {
        return Err(StageReject::TooLarge);
    }
    match kind {
        KernelImageKind::X86_64Elf => kernel_verify::verify_x86_64_kernel_elf(img),
        KernelImageKind::Arm64Image => kernel_verify::verify_arm64_kernel_image(img),
    }
    .map_err(StageReject::BadImage)?;
    let digest = crate::ota::Sha256::digest(img);
    let diff = digest.iter().zip(expected_sha256).fold(0u8, |d, (a, b)| d | (a ^ b));
    if diff != 0 {
        return Err(StageReject::DigestMismatch);
    }
    Ok(digest)
}

/// Authenticated RAM kexec receipt. A direct maintenance boot has no A/B slot.
/// The journal and this receipt are committed together before the trampoline runs.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct UpdateHandoff {
    pub slot: u8,
    pub generation: u64,
}

impl UpdateHandoff {
    pub const DIRECT: u8 = 255;
    pub const SIZE: usize = 72;

    pub fn encode(self, key: &[u8; 32], epoch: u64, destination: u64) -> [u8; Self::SIZE] {
        let mut b = [0; Self::SIZE];
        b[..8].copy_from_slice(b"MKPKEX01");
        b[8..16].copy_from_slice(&epoch.to_le_bytes());
        b[16..24].copy_from_slice(&destination.to_le_bytes());
        b[24] = self.slot;
        b[32..40].copy_from_slice(&self.generation.to_le_bytes());
        let tag = crate::arm64::hmac_sha256(key, &b[..40]);
        b[40..].copy_from_slice(&tag);
        b
    }

    pub fn decode(b: &[u8; Self::SIZE], key: &[u8; 32], epoch: u64, destination: u64) -> Option<Self> {
        let ticket = Self { slot: b[24], generation: u64::from_le_bytes(b[32..40].try_into().unwrap()) };
        if ticket.slot > 1 && ticket.slot != Self::DIRECT { return None; }
        let expected = ticket.encode(key, epoch, destination);
        let diff = b.iter().zip(expected).fold(0u8, |d, (a, b)| d | (a ^ b));
        (core::hint::black_box(diff) == 0).then_some(ticket)
    }

    /// Repeating the successful commit is harmless, including a lost UDP ACK.
    pub fn confirm(self, r: &mut SelfUpdateRecord) -> Result<u8, &'static str> {
        if r.phase() == UpdatePhase::Confirmed && r.active_slot() == self.slot && r.generation() == self.generation.wrapping_add(1) {
            return Ok(self.slot);
        }
        if self.slot != r.pending_slot() || self.generation != r.generation() { return Err("wrong trial boot"); }
        r.confirm_healthy()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn restart(r: &SelfUpdateRecord) -> SelfUpdateRecord {
        SelfUpdateRecord::from_bytes(&r.to_bytes()).unwrap()
    }

    #[test]
    fn restart_during_staging_then_confirm_trial() {
        let mut r = SelfUpdateRecord::new(0, [1; 32], 10).unwrap();
        assert!(r.begin_stage(0, [2; 32], 123, 11).is_err());
        r.begin_stage(1, [2; 32], 123, 11).unwrap();
        let mut r = restart(&r);
        let staging = r.to_bytes();
        assert_eq!(r.on_boot_start(), BootDecision::BootActive(0));
        assert!(r.mark_verified([3; 32]).is_err());
        assert!(r.arm_trial(1).is_err());
        assert_eq!(r.to_bytes(), staging);
        r.mark_verified([2; 32]).unwrap();
        let mut r = restart(&r);
        assert_eq!(r.on_boot_start(), BootDecision::BootActive(0));
        r.arm_trial(0).unwrap();
        let mut r = restart(&r);
        assert_eq!(r.tries_remaining, 1);
        assert!(r.confirm_healthy().is_err());
        assert_eq!(r.on_boot_start(), BootDecision::BootTrial(1));
        assert_eq!(r.active_slot, 0);
        assert!(r.begin_stage(1, [4; 32], 25, 12).is_err());
        assert_eq!(r.confirm_healthy(), Ok(1));
        let mut r = restart(&r);
        assert_eq!((r.active_sha256, r.active_epoch, r.tries_remaining), ([2; 32], 11, 0));
        assert_eq!(r.on_boot_start(), BootDecision::BootActive(1));
        assert!(r.begin_stage(1, [4; 32], 25, 12).is_err());
        r.begin_stage(0, [4; 32], 25, 12).unwrap();
    }

    #[test]
    fn persisted_trials_exhaust_once() {
        let mut r = SelfUpdateRecord::default();
        r.begin_stage(1, [2; 32], 100, 1).unwrap();
        r.mark_verified([2; 32]).unwrap();
        r.arm_trial(255).unwrap();
        for remaining in (0..5).rev() {
            r = restart(&r);
            assert_eq!(r.on_boot_start(), BootDecision::BootTrial(1));
            assert_eq!(r.tries_remaining, remaining);
        }
        let mut r = restart(&r);
        assert_eq!(r.on_boot_start(), BootDecision::RollbackToActive(0));
        assert_eq!((r.phase, r.rollback_count, r.active_epoch), (UpdatePhase::RolledBack as u8, 1, 0));
        let mut r = restart(&r);
        assert_eq!(r.on_boot_start(), BootDecision::BootActive(0));
        assert_eq!(r.rollback_count, 1);
        assert!(r.confirm_healthy().is_err());
    }

    #[test]
    fn power_cut_while_committing_trial_attempt() {
        use crate::store::{workspace_len, STORE_BLOCK_SIZE as B, STORE_MIN_BLOCKS};
        struct Disk {
            data: std::vec::Vec<u8>,
            writes_left: Option<usize>,
        }
        impl BlockDevice for Disk {
            fn block_count(&self) -> u64 { (self.data.len() / B) as u64 }
            fn read_blocks(&mut self, start: u64, buf: &mut [u8]) -> Result<(), HalError> {
                buf.copy_from_slice(&self.data[start as usize * B..][..buf.len()]);
                Ok(())
            }
            fn write_blocks(&mut self, start: u64, buf: &[u8]) -> Result<(), HalError> {
                let dst = &mut self.data[start as usize * B..][..buf.len()];
                if let Some(left) = &mut self.writes_left {
                    if *left == 0 {
                        let torn = buf.len() / 2;
                        dst[..torn].copy_from_slice(&buf[..torn]);
                        return Err(HalError::Io);
                    }
                    *left -= 1;
                }
                dst.copy_from_slice(buf);
                Ok(())
            }
            fn flush(&mut self) -> Result<(), HalError> { Ok(()) }
        }
        let mut disk = Disk { data: std::vec![0; STORE_MIN_BLOCKS as usize * B], writes_left: None };
        let mut ws = std::vec![0; workspace_len(disk.block_count())];
        let mut s = Store::format(&mut disk, &mut ws).unwrap();
        assert_eq!(SelfUpdateRecord::read_from(&mut s), Err(HalError::NotFound));
        let mut armed = SelfUpdateRecord::default();
        armed.begin_stage(1, [1; 32], 128, 1).unwrap();
        armed.mark_verified([1; 32]).unwrap();
        armed.arm_trial(1).unwrap();
        let key = temporary_key();
        armed.stage_authenticated(&mut s, &key).unwrap();
        s.commit().unwrap();
        drop(s);
        let original = disk.data.clone();
        let mut trial = armed.clone();
        assert_eq!(trial.on_boot_start(), BootDecision::BootTrial(1));
        disk.writes_left = Some(usize::MAX);
        let mut s = Store::mount(&mut disk, &mut ws).unwrap();
        let receipt = UpdateHandoff { slot: trial.pending_slot(), generation: trial.generation() }.encode(&key, 8, 0x1000);
        let commit = |s: &mut Store<'_, &mut Disk>| {
            trial.stage_authenticated(s, &key)?;
            s.stage_put_kv(TICKET_KEY, &receipt)?;
            s.commit()
        };
        commit(&mut s).unwrap();
        drop(s);
        let writes = usize::MAX - disk.writes_left.unwrap();
        for cut in 0..=writes {
            disk.data.copy_from_slice(&original);
            disk.writes_left = Some(cut);
            let mut s = Store::mount(&mut disk, &mut ws).unwrap();
            let done = commit(&mut s).is_ok();
            drop(s);
            disk.writes_left = None;
            let mut s = Store::mount(&mut disk, &mut ws).unwrap();
            let found = SelfUpdateRecord::read_authenticated(&mut s, &key).unwrap();
            let mut proof = [0; UpdateHandoff::SIZE];
            let has_proof = s.get_kv(TICKET_KEY, &mut proof).is_ok();
            assert_eq!(found == trial, has_proof, "receipt and attempt at write {cut}");
            if has_proof { assert_eq!(proof, receipt); }
            assert_eq!(done, cut == writes, "commit at write {cut} of {writes}");
            if done {
                assert_eq!(found, trial);
            } else {
                assert!(found == armed || found == trial, "torn attempt at write {cut}");
            }
        }
    }

    fn temporary_key() -> [u8; 32] {
        let seed = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        crate::ota::Sha256::digest(&seed.to_ne_bytes())
    }

    #[test]
    fn receipt_binds_trial_to_epoch_destination_slot_and_generation() {
        let key = temporary_key();
        let mut r = SelfUpdateRecord::default();
        r.begin_stage(1, [1; 32], 32, 7).unwrap();
        r.mark_verified([1; 32]).unwrap();
        r.arm_trial(2).unwrap();
        assert_eq!(r.on_boot_start(), BootDecision::BootTrial(1));
        let trial = UpdateHandoff { slot: 1, generation: r.generation() };
        let tag = r.authentication_tag(&key);
        assert!(r.verify_tag(&key, &tag));
        let mut wire = trial.encode(&key, 6, 0x1000);
        assert_eq!(UpdateHandoff::decode(&wire, &key, 6, 0x1000), Some(trial));
        assert!(UpdateHandoff::decode(&wire, &key, 7, 0x1000).is_none());
        assert!(UpdateHandoff::decode(&wire, &key, 6, 0x2000).is_none());
        wire[32] ^= 1;
        assert!(UpdateHandoff::decode(&wire, &key, 6, 0x1000).is_none());
        assert!(UpdateHandoff { slot: 0, ..trial }.confirm(&mut r).is_err());
        assert!(UpdateHandoff { generation: r.generation() - 1, ..trial }.confirm(&mut r).is_err());
        let mut bad = r.clone();
        assert_eq!(bad.reject_trial(3), Ok(0));
        assert_eq!(restart(&bad).last_error(), 3);
        assert!(!bad.verify_tag(&key, &tag));
        assert!(trial.confirm(&mut bad).is_err());
        assert_eq!(trial.confirm(&mut r), Ok(1));
        assert_eq!(trial.confirm(&mut r), Ok(1));
    }

    /// A minimal kernel ELF the static verifier accepts: one R+X `PT_LOAD` at the link base.
    fn kernel_elf(text: &[u8]) -> std::vec::Vec<u8> {
        let base = kernel_verify::X86_64_KERNEL_LINK_BASE;
        let mut elf = std::vec![0u8; 4096 + text.len()];
        elf[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        elf[16..18].copy_from_slice(&2u16.to_le_bytes()); // ET_EXEC
        elf[18..20].copy_from_slice(&0x3Eu16.to_le_bytes()); // EM_X86_64
        elf[20..24].copy_from_slice(&1u32.to_le_bytes());
        elf[24..32].copy_from_slice(&base.to_le_bytes());
        elf[32..40].copy_from_slice(&64u64.to_le_bytes());
        elf[52..54].copy_from_slice(&64u16.to_le_bytes());
        elf[54..56].copy_from_slice(&56u16.to_le_bytes());
        elf[56..58].copy_from_slice(&1u16.to_le_bytes());
        let len = (text.len() as u64).to_le_bytes();
        let ph = [&1u32.to_le_bytes()[..], &5u32.to_le_bytes(), &4096u64.to_le_bytes(), &base.to_le_bytes(), &base.to_le_bytes(), &len, &len, &4096u64.to_le_bytes()].concat();
        elf[64..120].copy_from_slice(&ph);
        elf[4096..].copy_from_slice(text);
        elf
    }

    #[test]
    fn self_update_stage_rejects_corrupt_or_simd_elf() {
        use crate::ota::Sha256;
        let x86 = KernelImageKind::X86_64Elf;
        // mov eax, 1; fxsave64 [rax]; ret
        let good = kernel_elf(&[0xB8, 1, 0, 0, 0, 0x48, 0x0F, 0xAE, 0x00, 0xC3]);
        let digest = Sha256::digest(&good);
        assert_eq!(check_stage_image(x86, &good, &digest), Ok(digest), "a clean kernel with its digest stages");
        let mut wrong = digest;
        wrong[31] ^= 1;
        assert_eq!(check_stage_image(x86, &good, &wrong), Err(StageReject::DigestMismatch), "a digest that does not match");
        let mut corrupt = good.clone();
        corrupt[18] = 0xB7; // EM_AARCH64
        assert!(matches!(check_stage_image(x86, &corrupt, &Sha256::digest(&corrupt)), Err(StageReject::BadImage(_))), "a damaged header");
        // movups xmm0, [rax]; ret: SSE in kernel text, even with a matching digest.
        let simd = kernel_elf(&[0x0F, 0x10, 0x00, 0xC3]);
        assert!(matches!(check_stage_image(x86, &simd, &Sha256::digest(&simd)), Err(StageReject::BadImage(KernelVerifyError::ForbiddenX86SimdInsn { .. }))), "SSE");
        let x87 = kernel_elf(&[0xD9, 0xE8, 0xC3]); // fld1
        assert!(matches!(check_stage_image(x86, &x87, &Sha256::digest(&x87)), Err(StageReject::BadImage(KernelVerifyError::ForbiddenX86SimdInsn { .. }))), "x87");
        assert!(matches!(check_stage_image(KernelImageKind::Arm64Image, &good, &digest), Err(StageReject::BadImage(_))), "an ELF is no arm64 Image");
        assert_eq!(check_stage_image(x86, &[], &digest), Err(StageReject::Empty));
        let huge = std::vec![0u8; kernel_verify::KEXEC_MAX_BYTES + 1];
        assert_eq!(check_stage_image(x86, &huge, &digest), Err(StageReject::TooLarge));
        assert_eq!(StageReject::DigestMismatch.errno(), -74);

        // The stage target is never the committed slot nor the running one.
        let mut r = SelfUpdateRecord::new(1, [1; 32], 3).unwrap();
        assert_eq!(r.stage_target(None), Ok(0));
        assert!(r.stage_target(Some(0)).is_err(), "the running kernel's slot");
        r.begin_stage(0, digest, good.len() as u64, 4).unwrap();
        r.mark_verified(digest).unwrap();
        assert_eq!(r.status(false).state, crate::abi::SELF_UPDATE_STATE_STAGING);
        r.arm_trial(1).unwrap();
        assert_eq!(r.on_boot_start(), BootDecision::BootTrial(0));
        assert!(r.stage_target(None).is_err(), "a trial is outstanding");
        let s = r.status(true);
        assert_eq!((s.active_slot, s.trial_slot, s.state, s.watchdog_active, s.staged_digest), (1, 0, crate::abi::SELF_UPDATE_STATE_TRIAL_ARMED, 1, digest));

        // A boot that is not the trial (the watchdog reset it) rolls it back for good.
        let mut lost = restart(&r);
        assert!(lost.end_unconfirmed_trial());
        let s = restart(&lost).status(false);
        assert_eq!((s.active_slot, s.trial_slot, s.state, s.last_error, s.active_digest), (1, crate::abi::SELF_UPDATE_NO_SLOT, crate::abi::SELF_UPDATE_STATE_ROLLED_BACK, ERR_TRIAL_UNCONFIRMED, [1; 32]));
        assert!(!lost.end_unconfirmed_trial(), "nothing left to end");
        assert_eq!(lost.stage_target(None), Ok(0), "the next update may stage again");
        assert_eq!(r.confirm_healthy(), Ok(0), "the trial itself commits");
        assert_eq!(r.status(false).state, crate::abi::SELF_UPDATE_STATE_COMMITTED);
    }

    struct Ram(std::vec::Vec<u8>);
    impl BlockDevice for Ram {
        fn block_count(&self) -> u64 { (self.0.len() / crate::store::STORE_BLOCK_SIZE) as u64 }
        fn read_blocks(&mut self, start: u64, buf: &mut [u8]) -> Result<(), HalError> {
            buf.copy_from_slice(&self.0[start as usize * crate::store::STORE_BLOCK_SIZE..][..buf.len()]);
            Ok(())
        }
        fn write_blocks(&mut self, start: u64, buf: &[u8]) -> Result<(), HalError> {
            self.0[start as usize * crate::store::STORE_BLOCK_SIZE..][..buf.len()].copy_from_slice(buf);
            Ok(())
        }
        fn flush(&mut self) -> Result<(), HalError> { Ok(()) }
    }

    /// Stages, trials and confirms `sha` into `slot`, committing the journal with the kernel it
    /// replaced, as the kernel's commit does.
    fn confirm_update<D: BlockDevice>(s: &mut Store<'_, D>, key: &[u8; 32], r: &mut SelfUpdateRecord, slot: u8, sha: [u8; 32]) {
        r.begin_stage(slot, sha, 64, r.active_epoch() + 1).unwrap();
        r.mark_verified(sha).unwrap();
        r.arm_trial(1).unwrap();
        assert_eq!(r.on_boot_start(), BootDecision::BootTrial(slot));
        let replaced = PreviousKernel::replaced_by(r);
        assert_eq!(r.confirm_healthy(), Ok(slot));
        r.stage_authenticated(s, key).unwrap();
        replaced.stage_authenticated(s, key, r).unwrap();
        s.commit().unwrap();
    }

    fn raw<D: BlockDevice>(s: &mut Store<'_, D>, k: &[u8]) -> Option<std::vec::Vec<u8>> {
        let mut b = std::vec![0; 256];
        s.get_kv(k, &mut b).ok().map(|n| b[..n].to_vec())
    }

    #[test]
    fn user_rollback_returns_to_the_replaced_kernel_or_refuses_untouched() {
        use crate::store::{workspace_len, STORE_BLOCK_SIZE};
        let key = temporary_key();
        let mut disk = Ram(std::vec![0; 64 * STORE_BLOCK_SIZE]);
        let mut ws = std::vec![0; workspace_len(disk.block_count())];
        let mut s = Store::format(&mut disk, &mut ws).unwrap();
        assert_eq!(roll_back_journal(&mut s, &key, |_, _| true), Err(RollbackRefusal::NoAlternate), "no journal");
        let mut r = SelfUpdateRecord::default();
        confirm_update(&mut s, &key, &mut r, 1, [7; 32]);
        confirm_update(&mut s, &key, &mut r, 0, [8; 32]);
        let (_, target) = rollback_target(&mut s, &key).unwrap();
        assert_eq!((target.slot, target.sha256, target.generation, target.is_factory()), (1, [7; 32], r.generation(), false));

        // The record authenticates under the device key only, and only whole.
        let wire = target.encode(&key);
        assert_eq!(PreviousKernel::decode(&wire, &key), Some(target));
        assert_eq!(PreviousKernel::decode(&wire, &[0x55; 32]), None, "another device's key");
        assert_eq!(PreviousKernel::decode(&wire[..PreviousKernel::SIZE - 1], &key), None, "torn");
        for i in [0, 8, 16, 24, 40, 70] {
            let mut bad = wire;
            bad[i] ^= 1;
            assert_eq!(PreviousKernel::decode(&bad, &key), None, "tampered byte {i}");
        }

        // A slot that no longer reads back as the replaced image: refused, nothing written.
        let (journal, prev) = (raw(&mut s, SELF_UPDATE_KEY), raw(&mut s, PREVIOUS_KEY));
        let generation = s.superblock().generation;
        assert_eq!(roll_back_journal(&mut s, &key, |_, t| { assert_eq!((t.slot, t.sha256), (1, [7; 32])); false }), Err(RollbackRefusal::BadImage));
        assert_eq!((raw(&mut s, SELF_UPDATE_KEY), raw(&mut s, PREVIOUS_KEY), s.superblock().generation), (journal, prev, generation), "the store is untouched");

        // A verified slot: the replaced kernel is active again, once.
        assert_eq!(roll_back_journal(&mut s, &key, |_, _| true), Ok(1));
        let mut back = SelfUpdateRecord::read_authenticated(&mut s, &key).unwrap();
        assert_eq!((back.active_slot(), back.active_sha256(), back.phase(), back.last_error(), back.rollback_count()), (1, [7; 32], UpdatePhase::Idle, ERR_USER_ROLLBACK, 1));
        assert_eq!(raw(&mut s, PREVIOUS_KEY), None, "the replaced-kernel record goes with it");
        assert_eq!(roll_back_journal(&mut s, &key, |_, _| true), Err(RollbackRefusal::NoAlternate), "a rollback is one way");
        assert_eq!(back.on_boot_start(), BootDecision::BootActive(1), "the next boot runs the rolled-back slot");
        assert_eq!(back.stage_target(None), Ok(0), "the next update stages over the abandoned one");

        // Staging over the replaced kernel's slot moves the journal on: nothing to go back to.
        let mut moved = r.clone();
        moved.begin_stage(1, [9; 32], 64, 9).unwrap();
        assert_eq!(moved.rollback_target(Some(&target)), None);
        assert!(moved.roll_back_to(&target).is_err());
        assert_eq!(r.rollback_target(Some(&PreviousKernel { slot: 0, ..target })), None, "never the active slot");
    }

    #[test]
    fn user_rollback_to_the_factory_kernel_reads_no_slot() {
        use crate::store::{workspace_len, STORE_BLOCK_SIZE};
        let key = temporary_key();
        let mut disk = Ram(std::vec![0; 64 * STORE_BLOCK_SIZE]);
        let mut ws = std::vec![0; workspace_len(disk.block_count())];
        let mut s = Store::format(&mut disk, &mut ws).unwrap();
        let mut r = SelfUpdateRecord::default();
        confirm_update(&mut s, &key, &mut r, 1, [7; 32]);
        assert_eq!(roll_back_journal(&mut s, &key, |_, _| panic!("the factory kernel has no slot image")), Ok(0));
        let back = SelfUpdateRecord::read_authenticated(&mut s, &key).unwrap();
        assert_eq!((back.active_slot(), back.active_sha256(), back.status(false).state), (0, [0; 32], crate::abi::SELF_UPDATE_STATE_IDLE));
        assert_eq!(RollbackRefusal::NoAlternate.errno(), -2);
        assert_eq!(RollbackRefusal::BadImage.errno(), -74);
    }

    #[test]
    fn torn_or_inconsistent_record_is_rejected() {
        let mut b = SelfUpdateRecord::default().to_bytes();
        assert!(SelfUpdateRecord::from_bytes(&b[..b.len() - 1]).is_err());
        for i in 0..b.len() {
            b[i] ^= 1;
            assert!(SelfUpdateRecord::from_bytes(&b).is_err(), "corruption at byte {i}");
            b[i] ^= 1;
        }
        b[23] = UpdatePhase::Armed as u8;
        let crc = crc32_ieee(&b[..120]);
        b[120..].copy_from_slice(&crc.to_le_bytes());
        assert!(SelfUpdateRecord::from_bytes(&b).is_err(), "cannot arm the active slot");
    }
}
