//! A/B kernel update journal. Persist each transition with a single store `put_kv`.
//! In particular, commit the consumed trial attempt before transferring control to it.
//! On a write error, keep running the known-good image and reload the journal before retrying.
//! The new superblock may have reached the device even if its final flush reported an error.

use crate::abi::{crc32_ieee, SelfUpdateStatus};
use crate::hal::HalError;
use crate::kernel_verify::{self, KernelVerifyError};
use crate::store::{BlockDevice, Store};
#[cfg(any(test, feature = "alloc"))]
use crate::store::KvSnapshot;
#[cfg(any(test, feature = "alloc"))]
use alloc::vec::Vec;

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

    /// The firmware's kernel runs, not the active slot's: it is the known-good one that the
    /// next update replaces.
    pub fn rebase_on_firmware(&mut self) {
        self.active_sha256 = [0; 32];
        self.pending_slot = self.active_slot;
        (self.pending_sha256, self.pending_size, self.tries_remaining) = ([0; 32], 0, 0);
        self.transition(UpdatePhase::Idle);
    }

    /// Whether a resident built from commit `oid` completes the kernel that is already staged
    /// (its commit is `staged`), rather than replacing the active kernel's resident alone.
    pub fn joins_staged_kernel(&self, staged: &[u8; 20], oid: &[u8; 20]) -> bool {
        self.phase() == UpdatePhase::Verified && *oid != [0; 20] && staged == oid
    }

    /// The SHA-256 of the kernel this journal has in `slot` for a boot from it: the trial's, or
    /// the committed one's.
    pub fn kernel_in(&self, slot: u8) -> Option<[u8; 32]> {
        if self.phase() == UpdatePhase::TrialBoot && slot == self.pending_slot {
            return Some(self.pending_sha256);
        }
        (slot == self.active_slot && self.active_sha256 != [0; 32]).then_some(self.active_sha256)
    }

    /// The record and its HMAC as one value, for a store whose older kernels must not find the
    /// journal under [`SELF_UPDATE_KEY`].
    pub fn seal(&self, key: &[u8; 32]) -> [u8; Self::SIZE + 32] {
        let mut b = [0; Self::SIZE + 32];
        b[..Self::SIZE].copy_from_slice(&self.to_bytes());
        b[Self::SIZE..].copy_from_slice(&self.authentication_tag(key));
        b
    }

    pub fn unseal(b: &[u8], key: &[u8; 32]) -> Option<Self> {
        let (record, tag) = b.split_at_checked(Self::SIZE)?;
        Self::from_bytes(record).ok().filter(|r| tag.try_into().is_ok_and(|tag| r.verify_tag(key, tag)))
    }

    /// The journal of a board that boots by its slot keys: `stored` brought up to what those
    /// keys, which older kernels and the recovery console change too, say of the `active` slot
    /// and of a `pending` trial.
    pub fn from_slot_keys(stored: Option<Self>, active: SlotKernel, pending: Option<SlotKernel>) -> Result<Self, &'static str> {
        let on_trial = |r: &Self| matches!(r.phase(), UpdatePhase::Armed | UpdatePhase::TrialBoot);
        let agrees = |r: &Self| r.active_slot == active.slot && r.active_sha256 == active.sha256;
        if let Some(p) = pending {
            if let Some(r) = stored.filter(|r| on_trial(r) && agrees(r) && r.pending_slot == p.slot && r.pending_sha256 == p.sha256) {
                return Ok(r);
            }
            let mut r = Self::new(active.slot, active.sha256, 0)?;
            r.begin_stage(p.slot, p.sha256, p.len, 1)?;
            r.mark_verified(p.sha256)?;
            r.arm_trial(1)?;
            r.on_boot_start();
            return Ok(r);
        }
        if let Some(mut r) = stored {
            if on_trial(&r) {
                if r.phase() == UpdatePhase::TrialBoot && active.slot == r.pending_slot && active.sha256 == r.pending_sha256 {
                    r.confirm_healthy()?;
                } else {
                    r.end_unconfirmed_trial();
                }
            }
            if agrees(&r) { return Ok(r); }
        }
        Self::new(active.slot, active.sha256, 0)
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

/// The kernel image a slot holds.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SlotKernel {
    pub slot: u8,
    pub sha256: [u8; 32],
    pub len: u64,
}

/// Which kernel the firmware starts, for a machine whose firmware knows no slots: a cold boot
/// goes on into the active slot only from the kernel that slot replaced. A kernel or a resident
/// the owner has installed since runs itself.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct FirmwareKernel {
    /// The firmware's kernel when the last update was staged; zero when it was not known.
    pub sha256: [u8; 32],
    /// Which resident the loader brought with it then; zero for none.
    pub initrd: [u8; 32],
    /// The length of the image in each slot: the journal has the pending one's only.
    pub slot_len: [u64; 2],
    /// Handoffs tried for the journal generation `generation` since a resident last started.
    pub attempts: u32,
    pub generation: u64,
}

pub const FIRMWARE_KERNEL_KEY: &[u8] = b"/sys/boot/self_update.firmware";
const FIRMWARE_MAGIC: [u8; 8] = *b"MKPFWK01";
/// Cold boots that try to hand over to one committed slot before the firmware's kernel stays.
pub const MAX_CHAIN_ATTEMPTS: u32 = 2;

/// What a boot outside a trial does about the active slot.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ChainDecision {
    /// The running kernel is the active slot's image.
    IsActive,
    /// Read the slot's image back, verify it and jump.
    Chainload(SlotKernel),
    Stay(ChainStay),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ChainStay {
    /// No update was ever committed: the firmware's kernel is the active one.
    Factory,
    /// A kernel jumped here. Going on would undo a pushed kernel, or loop.
    NotCold,
    TrialOpen,
    /// The firmware's kernel or the loader's resident is not the one the slot replaced.
    NewFirmware,
    /// The slot's resident did not start in [`MAX_CHAIN_ATTEMPTS`] boots.
    Exhausted,
}

impl FirmwareKernel {
    pub const SIZE: usize = 104;

    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut b = [0; Self::SIZE];
        b[..8].copy_from_slice(&FIRMWARE_MAGIC);
        b[8..40].copy_from_slice(&self.sha256);
        b[40..72].copy_from_slice(&self.initrd);
        b[72..80].copy_from_slice(&self.slot_len[0].to_le_bytes());
        b[80..88].copy_from_slice(&self.slot_len[1].to_le_bytes());
        b[88..96].copy_from_slice(&self.generation.to_le_bytes());
        b[96..100].copy_from_slice(&self.attempts.to_le_bytes());
        let crc = crc32_ieee(&b[..100]);
        b[100..].copy_from_slice(&crc.to_le_bytes());
        b
    }

    pub fn from_bytes(b: &[u8]) -> Option<Self> {
        let b: &[u8; Self::SIZE] = b.try_into().ok()?;
        let word = |at: usize| u64::from_le_bytes(b[at..at + 8].try_into().unwrap());
        (b[..8] == FIRMWARE_MAGIC && b[100..] == crc32_ieee(&b[..100]).to_le_bytes()).then(|| Self {
            sha256: b[8..40].try_into().unwrap(),
            initrd: b[40..72].try_into().unwrap(),
            slot_len: [word(72), word(80)],
            generation: word(88),
            attempts: u32::from_le_bytes(b[96..100].try_into().unwrap()),
        })
    }

    /// The default for a store that has none, or a damaged one: no handoff.
    pub fn read_from<D: BlockDevice>(s: &mut Store<'_, D>) -> Result<Self, HalError> {
        let mut b = [0; Self::SIZE];
        match s.get_kv(FIRMWARE_KERNEL_KEY, &mut b) {
            Ok(n) => Ok(Self::from_bytes(&b[..n]).unwrap_or_default()),
            Err(HalError::NotFound | HalError::InvalidArg | HalError::Corrupt) => Ok(Self::default()),
            Err(e) => Err(e),
        }
    }

    /// Whether the loader brings a resident (`initrd`, zero for none) that was installed after the
    /// last update was staged. It then comes before the slot's own.
    pub fn initrd_is_new(&self, initrd: &[u8; 32]) -> bool { *initrd != [0; 32] && *initrd != self.initrd }

    /// `own`: the running kernel's image. `initrd`: the loader's resident. `cold`: the firmware
    /// started this kernel, not another one.
    pub fn decide(&self, r: &SelfUpdateRecord, own: &[u8; 32], initrd: &[u8; 32], cold: bool) -> ChainDecision {
        use ChainDecision::*;
        if matches!(r.phase(), UpdatePhase::Armed | UpdatePhase::TrialBoot) { return Stay(ChainStay::TrialOpen); }
        if r.active_sha256() == [0; 32] { return Stay(ChainStay::Factory); }
        if r.active_sha256() == *own { return IsActive; }
        if !cold { return Stay(ChainStay::NotCold); }
        let len = self.slot_len[usize::from(r.active_slot())];
        if self.sha256 != *own || self.initrd_is_new(initrd) || len == 0 { return Stay(ChainStay::NewFirmware); }
        if self.attempts_for(r) >= MAX_CHAIN_ATTEMPTS { return Stay(ChainStay::Exhausted); }
        Chainload(SlotKernel { slot: r.active_slot(), sha256: r.active_sha256(), len })
    }

    /// Handoffs into the active slot of `r` that no resident start has answered yet.
    pub fn attempts_for(&self, r: &SelfUpdateRecord) -> u32 {
        if self.generation == r.generation() { self.attempts } else { 0 }
    }

    /// Persist the result before the jump it counts.
    #[must_use]
    pub fn attempt(self, r: &SelfUpdateRecord) -> Self {
        Self { attempts: self.attempts_for(r) + 1, generation: r.generation(), ..self }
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

/// Stages the journal, and the kernel it can roll back to, under the device key `new`. What `old`
/// does not authenticate could never be used again and is deleted. The caller stages `new`
/// itself in the same transaction, so a power cut leaves the key and the journal matching.
pub fn stage_reseal<D: BlockDevice>(s: &mut Store<'_, D>, old: Option<&[u8; 32]>, new: &[u8; 32]) -> Result<(), HalError> {
    let journal = match old.map(|key| SelfUpdateRecord::read_authenticated(s, key)) {
        Some(Ok(journal)) => Some(journal),
        None | Some(Err(HalError::NotFound | HalError::Corrupt)) => None,
        Some(Err(e)) => return Err(e),
    };
    let previous = match (old, &journal) {
        (Some(key), Some(_)) => PreviousKernel::read_authenticated(s, key)?,
        _ => None,
    };
    let stale: &[&[u8]] = match (&journal, &previous) {
        (Some(_), Some(_)) => &[],
        (Some(_), None) => &[PREVIOUS_KEY],
        (None, _) => &[SELF_UPDATE_KEY, JOURNAL_TAG, PREVIOUS_KEY],
    };
    // Deleting a missing key rolls the caller's whole transaction back.
    for key in stale {
        if s.stat_kv(key)?.is_some() { s.stage_delete_kv(key)?; }
    }
    if let Some(journal) = journal { journal.stage_authenticated(s, new)?; }
    if let Some(previous) = previous { s.stage_put_kv(PREVIOUS_KEY, &previous.encode(new))?; }
    for slot in 0..2 {
        let mut b = [0; SlotResident::SIZE];
        let record = match s.get_kv(slot_resident_record_key(b'A' + slot), &mut b) {
            Ok(n) => old.and_then(|old| SlotResident::decode(&b[..n], RecordSeal::DeviceKey(old))),
            Err(HalError::NotFound) => continue,
            Err(HalError::InvalidArg | HalError::Corrupt) => None,
            Err(e) => return Err(e),
        };
        match record {
            Some(r) => r.stage(s, RecordSeal::DeviceKey(new))?,
            None => SlotResident::stage_unpair(s, slot)?,
        }
    }
    Ok(())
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

/// The interface versions a resident was built against. Kept beside the v1 descriptor in a
/// section of its own, which older kernels ignore. Zero: the resident does not use that
/// interface; the PAL is never zero.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CompatTuple {
    pub pal_version: u32,
    /// The kernel's launch arguments and handoff records.
    pub handoff_version: u32,
    pub video_version: u32,
    pub hv_version: u32,
}

impl CompatTuple {
    pub const SIZE: usize = 16;

    pub const fn to_bytes(&self) -> [u8; Self::SIZE] {
        let words = [self.pal_version.to_le_bytes(), self.handoff_version.to_le_bytes(), self.video_version.to_le_bytes(), self.hv_version.to_le_bytes()];
        let mut out = [0; Self::SIZE];
        let mut i = 0;
        while i < out.len() {
            out[i] = words[i / 4][i % 4];
            i += 1;
        }
        out
    }

    pub fn from_bytes(b: &[u8; Self::SIZE]) -> Self {
        let word = |i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
        Self { pal_version: word(0), handoff_version: word(4), video_version: word(8), hv_version: word(12) }
    }
}

/// Which interface of a [`CompatTuple`] does not fit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Interface {
    Pal,
    Handoff,
    Video,
    Hypervisor,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Incompatible {
    pub interface: Interface,
    pub oldest: u32,
    pub newest: u32,
    pub needed: u32,
}

/// What a kernel serves: per interface, every version from `oldest` to `newest`. An interface
/// it does not have is zero in both.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KernelInterfaces {
    pub oldest: CompatTuple,
    pub newest: CompatTuple,
}

impl KernelInterfaces {
    /// What a kernel built from this source serves its resident through the PAL table.
    pub const OWN: Self = Self::exactly(CompatTuple {
        pal_version: crate::abi::KERNEL_PAL_VERSION, handoff_version: 0, video_version: 0, hv_version: crate::hv::HV_ABI_VERSION,
    });

    /// Serves exactly one version of each.
    pub const fn exactly(tuple: CompatTuple) -> Self {
        Self { oldest: tuple, newest: tuple }
    }

    /// A kernel whose image names its PAL version only: its own boot judges the rest.
    pub const fn of_pal(pal_version: u32) -> Self {
        let any = u32::MAX;
        Self {
            oldest: CompatTuple { pal_version, handoff_version: 0, video_version: 0, hv_version: 0 },
            newest: CompatTuple { pal_version, handoff_version: any, video_version: any, hv_version: any },
        }
    }

    /// Whether a resident built against `needs` runs on this kernel. Every interface is checked
    /// before anything is launched, not found out by the first call that uses it.
    pub fn admit(&self, needs: &CompatTuple) -> Result<(), Incompatible> {
        let (old, new) = (&self.oldest, &self.newest);
        for (interface, oldest, newest, needed) in [
            (Interface::Pal, old.pal_version, new.pal_version, needs.pal_version),
            (Interface::Handoff, old.handoff_version, new.handoff_version, needs.handoff_version),
            (Interface::Video, old.video_version, new.video_version, needs.video_version),
            (Interface::Hypervisor, old.hv_version, new.hv_version, needs.hv_version),
        ] {
            let unused = needed == 0 && interface != Interface::Pal;
            if !unused && (needed == 0 || !(oldest..=newest).contains(&needed)) {
                return Err(Incompatible { interface, oldest, newest, needed });
            }
        }
        Ok(())
    }

    /// Whether the resident image of `len` bytes that `read` copies from may start on this kernel.
    /// One built before images named their interfaces may: its own entry checks the PAL version.
    #[cfg(any(test, feature = "alloc"))]
    pub fn admit_image(&self, len: usize, read: &mut dyn FnMut(usize, &mut [u8]) -> bool) -> Result<(), StageReject> {
        match crate::resident_pal::resident_compat(len, read).map_err(StageReject::BadResident)? {
            Some(needs) => self.admit(&needs).map_err(StageReject::Incompatible),
            None => Ok(()),
        }
    }
}

/// The resident paired with each kernel slot, and its [`SlotResident`] record. A
/// slot without a record boots the shared resident, as every slot did before residents were
/// paired. The `makepad-jit.elf` names are what earlier updates wrote; new ones write
/// [`AB_RELAX_KEYS`].
pub const AB_RESIDENT_A_KEY: &[u8] = b"/boot/slot_a/makepad-jit.elf";
pub const AB_RESIDENT_B_KEY: &[u8] = b"/boot/slot_b/makepad-jit.elf";
pub const AB_RESIDENT_RECORD_A_KEY: &[u8] = b"/boot/slot_a/resident.bin";
pub const AB_RESIDENT_RECORD_B_KEY: &[u8] = b"/boot/slot_b/resident.bin";
pub const AB_RELAX_KEYS: [&[u8]; 2] = [b"/boot/slot_a/makepad-relax.elf", b"/boot/slot_b/makepad-relax.elf"];

/// The shared resident's name in a new store.
pub const RESIDENT_KEY: &[u8] = b"/sys/makepad-relax.elf";
/// Its name in a store an earlier release made, and the only one every kernel looks for.
pub const LEGACY_RESIDENT_KEY: &[u8] = b"/sys/makepad-jit.elf";
/// The resident of every slot that names none of its own, in the order they are looked for.
pub const SHARED_RESIDENT_KEYS: [&[u8]; 2] = [RESIDENT_KEY, LEGACY_RESIDENT_KEY];
/// Where a PC looks for it. The last is a packed copy that no update writes or removes: any
/// earlier, and it would hide the resident an update put beside it.
pub const PC_RESIDENT_KEYS: [&[u8]; 3] = [RESIDENT_KEY, LEGACY_RESIDENT_KEY, b"/sys/makepad-jit.elf.lz4"];
/// In the image of every kernel that updates and rolls back the resident under the name its store
/// uses. Kernels before it may start [`RESIDENT_KEY`], yet write [`LEGACY_RESIDENT_KEY`] only.
pub static RESIDENT_KEY_MARKER: [u8; 20] = *b"MKP_RESIDENT_KEY_V2\0";

/// The shared resident's key, `None` on a store that holds none.
pub fn shared_resident_key<D: BlockDevice>(s: &mut Store<'_, D>) -> Result<Option<&'static [u8]>, HalError> {
    for key in SHARED_RESIDENT_KEYS {
        if s.stat_kv(key)?.is_some_and(|rec| rec.byte_len != 0) { return Ok(Some(key)); }
    }
    Ok(None)
}

/// Where an update puts the shared resident: the name this store already uses. The kernel of the
/// other slot may be older, and looks for a resident, or puts one back, under that name alone. A
/// second name would hide the resident a rollback needs.
pub fn installed_resident_key<D: BlockDevice>(s: &mut Store<'_, D>) -> Result<&'static [u8], HalError> {
    // Whatever links this function carries the marker.
    core::hint::black_box(&RESIDENT_KEY_MARKER);
    Ok(shared_resident_key(s)?.unwrap_or(LEGACY_RESIDENT_KEY))
}

/// Where a raw write of `data` to `key` lands: the shared resident under the name this store uses,
/// anything else where it says. `InvalidArg` for an empty resident, which would leave none to boot.
pub fn raw_put_key<'k, D: BlockDevice>(s: &mut Store<'_, D>, key: &'k [u8], data: &[u8]) -> Result<&'k [u8], HalError> {
    if !SHARED_RESIDENT_KEYS.contains(&key) { return Ok(key); }
    if data.is_empty() { return Err(HalError::InvalidArg); }
    installed_resident_key(s)
}

/// The resident's name in a new store that boots `kernel`, an unpacked image: [`RESIDENT_KEY`] only
/// for one that holds the [`RESIDENT_KEY_MARKER`].
pub fn resident_key_for(kernel: &[u8]) -> &'static [u8] {
    if kernel.windows(RESIDENT_KEY_MARKER.len()).any(|w| w == RESIDENT_KEY_MARKER) { RESIDENT_KEY } else { LEGACY_RESIDENT_KEY }
}

/// A key only a staged update writes: a slot's resident or its record.
pub fn is_slot_resident_key(key: &[u8]) -> bool {
    AB_RELAX_KEYS.contains(&key) || [AB_RESIDENT_A_KEY, AB_RESIDENT_B_KEY, AB_RESIDENT_RECORD_A_KEY, AB_RESIDENT_RECORD_B_KEY].contains(&key)
}

/// Where an earlier update put the resident of slot `b'A'` or `b'B'`.
pub fn slot_resident_key(slot: u8) -> &'static [u8] {
    if slot == b'A' { AB_RESIDENT_A_KEY } else { AB_RESIDENT_B_KEY }
}

pub fn slot_resident_record_key(slot: u8) -> &'static [u8] {
    if slot == b'A' { AB_RESIDENT_RECORD_A_KEY } else { AB_RESIDENT_RECORD_B_KEY }
}

/// What vouches for a [`SlotResident`] record.
#[derive(Clone, Copy)]
pub enum RecordSeal<'a> {
    /// The device key, where the journal is authenticated too.
    DeviceKey(&'a [u8; 32]),
    /// A plain SHA-256, against damage only, where the store has no device key.
    Digest,
}

impl RecordSeal<'_> {
    fn tag(&self, body: &[u8]) -> [u8; 32] {
        match self {
            Self::DeviceKey(key) => crate::arm64::hmac_sha256(key, body),
            Self::Digest => crate::ota::Sha256::digest(body),
        }
    }
}

/// The resident one kernel slot boots with, and the interfaces it was built against. Commit it
/// in the transaction that stages the slot's kernel, so the two change and roll back together.
///
/// The journal keeps its layout: a kernel from before this record reads the same
/// [`SelfUpdateRecord`] after a rollback. Such a kernel can also stage a new image over the
/// slot and leave this record behind, so the record names the kernel it belongs to.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SlotResident {
    /// 0 or 1, as in the journal.
    pub slot: u8,
    pub kernel_sha256: [u8; 32],
    /// The stored resident, packed or not.
    pub sha256: [u8; 32],
    pub size: u64,
    pub compat: CompatTuple,
}

const RESIDENT_MAGIC: [u8; 8] = *b"MKPSRS01";

/// Why a slot's paired resident must not be launched.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ResidentReject {
    /// The record is damaged, foreign or fails its seal.
    BadRecord,
    /// The resident is not in the store, or not as the record names it.
    BadImage,
    Incompatible(Incompatible),
    Store(HalError),
}

/// Where the running kernel's resident lies.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ResidentSource {
    /// The slot's own at this key, with its interfaces checked. Check the bytes against
    /// [`SlotResident::check_image`] once they are read.
    Paired(SlotResident, &'static [u8]),
    /// The slot names none: the shared resident at this key, whose descriptor has the PAL
    /// version only.
    Shared(&'static [u8]),
    /// The store holds no resident at all, as on a fresh install.
    Missing,
}

impl SlotResident {
    const BODY: usize = 104;
    pub const SIZE: usize = Self::BODY + 32;

    const fn letter(slot: u8) -> u8 {
        b'A' + slot
    }

    /// The stored value this record names: `makepad-relax.elf`, else an earlier update's
    /// `makepad-jit.elf`.
    pub(crate) fn find_image<D: BlockDevice>(&self, s: &mut Store<'_, D>) -> Result<&'static [u8], ResidentReject> {
        for key in [AB_RELAX_KEYS[usize::from(self.slot)], slot_resident_key(Self::letter(self.slot))] {
            if s.stat_kv(key).map_err(ResidentReject::Store)?.is_some_and(|rec| u64::from(rec.byte_len) == self.size) {
                return Ok(key);
            }
        }
        Err(ResidentReject::BadImage)
    }

    pub fn encode(&self, seal: RecordSeal<'_>) -> [u8; Self::SIZE] {
        let mut b = [0; Self::SIZE];
        b[..8].copy_from_slice(&RESIDENT_MAGIC);
        b[8] = self.slot;
        b[16..24].copy_from_slice(&self.size.to_le_bytes());
        b[24..56].copy_from_slice(&self.kernel_sha256);
        b[56..88].copy_from_slice(&self.sha256);
        b[88..Self::BODY].copy_from_slice(&self.compat.to_bytes());
        let tag = seal.tag(&b[..Self::BODY]);
        b[Self::BODY..].copy_from_slice(&tag);
        b
    }

    fn unsealed(b: &[u8; Self::SIZE]) -> Self {
        Self {
            slot: b[8],
            size: u64::from_le_bytes(b[16..24].try_into().unwrap()),
            kernel_sha256: b[24..56].try_into().unwrap(),
            sha256: b[56..88].try_into().unwrap(),
            compat: CompatTuple::from_bytes(b[88..Self::BODY].try_into().unwrap()),
        }
    }

    pub fn decode(b: &[u8], seal: RecordSeal<'_>) -> Option<Self> {
        let b: &[u8; Self::SIZE] = b.try_into().ok()?;
        let r = Self::unsealed(b);
        let diff = r.encode(seal).iter().zip(b).fold(0u8, |d, (x, y)| d | (x ^ y));
        (core::hint::black_box(diff) == 0 && r.slot <= 1 && r.size != 0 && r.compat.pal_version != 0).then_some(r)
    }

    /// Stages the record. The caller stages the image, the kernel and the journal with it.
    pub fn stage<D: BlockDevice>(&self, s: &mut Store<'_, D>, seal: RecordSeal<'_>) -> Result<(), HalError> {
        if self.slot > 1 || self.size == 0 || self.compat.pal_version == 0 {
            return Err(HalError::InvalidArg);
        }
        s.stage_put_kv(slot_resident_record_key(Self::letter(self.slot)), &self.encode(seal))
    }

    /// Stages the removal of the slot's resident and record: the slot boots the shared one.
    pub fn stage_unpair<D: BlockDevice>(s: &mut Store<'_, D>, slot: u8) -> Result<(), HalError> {
        for key in [slot_resident_record_key(Self::letter(slot)), slot_resident_key(Self::letter(slot)), AB_RELAX_KEYS[usize::from(slot)]] {
            // Deleting a missing key rolls the caller's whole transaction back.
            if s.stat_kv(key)?.is_some() {
                s.stage_delete_kv(key)?;
            }
        }
        Ok(())
    }

    /// What the slot's record says, whoever sealed it: enough to unpair the slot, never to boot it.
    #[cfg(any(test, feature = "alloc"))]
    pub(crate) fn recorded<D: BlockDevice>(s: &mut Store<'_, D>, slot: u8) -> Result<Option<Self>, HalError> {
        let mut b = [0; Self::SIZE];
        match s.get_kv(slot_resident_record_key(Self::letter(slot)), &mut b) {
            Ok(n) => Ok((n == b.len()).then(|| Self::unsealed(&b)).filter(|r| r.slot == slot)),
            Err(HalError::NotFound | HalError::InvalidArg | HalError::Corrupt) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// The slot's record, `None` when it has none or one left behind by another kernel.
    fn of_slot<D: BlockDevice>(s: &mut Store<'_, D>, slot: u8, kernel_sha256: &[u8; 32], seal: RecordSeal<'_>) -> Result<Option<Self>, ResidentReject> {
        if slot > 1 {
            return Err(ResidentReject::BadRecord);
        }
        let mut b = [0; Self::SIZE];
        match s.get_kv(slot_resident_record_key(Self::letter(slot)), &mut b) {
            Ok(n) => {
                let r = Self::decode(&b[..n], seal).filter(|r| r.slot == slot).ok_or(ResidentReject::BadRecord)?;
                Ok((r.kernel_sha256 == *kernel_sha256).then_some(r))
            }
            Err(HalError::NotFound) => Ok(None),
            // InvalidArg: longer than a record.
            Err(HalError::InvalidArg | HalError::Corrupt) => Err(ResidentReject::BadRecord),
            Err(e) => Err(ResidentReject::Store(e)),
        }
    }

    /// The resident to launch on the kernel `kernel_sha256` booted from `slot`. A record that
    /// exists and names this kernel is binding: its refusal is never answered with the shared
    /// resident, which may be built for another kernel.
    pub fn select<D: BlockDevice>(s: &mut Store<'_, D>, slot: u8, kernel_sha256: &[u8; 32], seal: RecordSeal<'_>, kernel: &KernelInterfaces) -> Result<ResidentSource, ResidentReject> {
        let Some(r) = Self::of_slot(s, slot, kernel_sha256, seal)? else { return Self::shared(s) };
        kernel.admit(&r.compat).map_err(ResidentReject::Incompatible)?;
        r.find_image(s).map(|key| ResidentSource::Paired(r, key))
    }

    /// The resident of a boot from no slot.
    pub fn shared<D: BlockDevice>(s: &mut Store<'_, D>) -> Result<ResidentSource, ResidentReject> {
        let key = shared_resident_key(s).map_err(ResidentReject::Store)?;
        Ok(key.map_or(ResidentSource::Missing, ResidentSource::Shared))
    }

    /// Writes the resident this record names, `size` bytes that `fill` gives a buffer at a time,
    /// and reads it back. The slot must be inactive and unpaired: until [`Self::stage`] commits
    /// the record, nothing boots from it. Returns the value that was checked, `Corrupt` when it is
    /// not what the record says.
    #[cfg(any(test, feature = "alloc"))]
    fn write_image<S: UpdateStore>(&self, store: &S, buf: &mut [u8], fill: &mut dyn FnMut(usize, &mut [u8]) -> Result<(), HalError>) -> Result<KvSnapshot, HalError> {
        let key = AB_RELAX_KEYS[usize::from(self.slot)];
        let len = usize::try_from(self.size).map_err(|_| HalError::InvalidArg)?;
        let step = buf.len();
        let mut stream = store.with(|s| s.begin_kv_stream(key, self.size))?;
        for off in (0..len).step_by(step) {
            let chunk = &mut buf[..(len - off).min(step)];
            if let Err(e) = fill(off, chunk).and_then(|()| store.with(|s| s.write_kv_stream_chunk(&mut stream, chunk))) {
                store.with(|s| { s.abort_kv_stream(stream); Ok(()) })?;
                return Err(e);
            }
        }
        store.with(|s| { s.finish_kv_stream(stream)?; store.settle(s) })?;
        let snap = store.with(|s| s.snapshot_kv(key))?;
        let mut sha = crate::ota::Sha256::new();
        for off in (0..len).step_by(step) {
            let chunk = &mut buf[..(len - off).min(step)];
            if store.with(|s| s.read_snapshot(&snap, off as u64, chunk))? != chunk.len() { return Err(HalError::Corrupt); }
            sha.update(chunk);
        }
        if sha.finalize() == self.sha256 { Ok(snap) } else { Err(HalError::Corrupt) }
    }

    /// Copies the resident `from` boots with into the unpaired slot of `to`, whose kernel comes
    /// without one. `None` when `from` has no intact one of its own, or one the new kernel, of PAL
    /// version `pal`, cannot run or does not say it can: that slot boots the shared resident.
    #[cfg(any(test, feature = "alloc"))]
    fn carry_over<S: UpdateStore>(store: &S, from: (u8, [u8; 32]), to: (u8, [u8; 32]), pal: Option<u32>, buf: &mut [u8]) -> Result<Option<Self>, HalError> {
        let found = store.with(|s| Ok(Self::of_slot(s, from.0, &from.1, store.seal()).and_then(|r| {
            let Some(r) = r.filter(|r| pal == Some(r.compat.pal_version)) else { return Ok(None) };
            let key = r.find_image(s)?;
            s.snapshot_kv(key).map(|snap| Some((r, snap))).map_err(ResidentReject::Store)
        })))?;
        let (old, snap) = match found {
            Ok(Some(found)) => found,
            Err(ResidentReject::Store(e)) => return Err(e),
            _ => return Ok(None),
        };
        let new = Self { slot: to.0, kernel_sha256: to.1, ..old };
        let written = new.write_image(store, buf, &mut |off, chunk| {
            if store.with(|s| s.read_snapshot(&snap, off as u64, chunk))? == chunk.len() { Ok(()) } else { Err(HalError::Corrupt) }
        });
        match written {
            Ok(_) => Ok(Some(new)),
            Err(HalError::Corrupt) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Whether `stored` is the value the record names.
    pub fn check_image(&self, stored: &[u8]) -> Result<(), ResidentReject> {
        if stored.len() as u64 == self.size && crate::ota::Sha256::digest(stored) == self.sha256 { Ok(()) } else { Err(ResidentReject::BadImage) }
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

impl KernelImageKind {
    /// The PAL version the image provides, where its kind says so.
    #[cfg(any(test, feature = "alloc"))]
    pub fn pal(self, image: &[u8]) -> Option<u32> {
        match self {
            Self::X86_64Elf => x86_64_kernel_pal(image),
            Self::Arm64Image => crate::arm64::image_pal(image),
        }
    }

    /// The ELF machine of the residents this kind of kernel runs.
    #[cfg(any(test, feature = "alloc"))]
    fn resident_machine(self) -> u16 {
        match self {
            Self::X86_64Elf => crate::elf::EM_X86_64,
            Self::Arm64Image => crate::elf::EM_AARCH64,
        }
    }
}

/// The version of the PAL table an x86-64 kernel holds: the one place in its data that starts
/// with the table's magic. `None` when there is none, or more than one.
#[cfg(any(test, feature = "alloc"))]
fn x86_64_kernel_pal(image: &[u8]) -> Option<u32> {
    let elf = crate::elf::ParsedElf64::parse(image, crate::elf::EM_X86_64).ok()?;
    let mut found = None;
    for seg in elf.segments().iter().filter(|seg| seg.flags & crate::elf::PF_X == 0) {
        let data = image.get(seg.offset as usize..)?.get(..seg.filesz as usize)?;
        let aligned = data.get((seg.vaddr.wrapping_neg() % 8) as usize..).unwrap_or(&[]);
        for head in aligned.chunks_exact(8).zip(aligned.chunks_exact(8).skip(1)) {
            if u64::from_le_bytes(head.0.try_into().unwrap()) == crate::abi::KERNEL_PAL_MAGIC
                && found.replace(u32::from_le_bytes(head.1[..4].try_into().unwrap())).is_some()
            {
                return None;
            }
        }
    }
    found.filter(|&version| version != 0)
}

/// Whether an image given to the kernel to stage is a resident rather than a kernel, from its
/// first 64 bytes: a packed one, or an ELF whose entry lies in the resident's address window.
pub fn is_resident_image(head: &[u8]) -> bool {
    use crate::abi::{VA_JIT_HOST_BASE, VA_JIT_HOST_END};
    crate::lz4_boot::is_mkplz4(head) || (head.starts_with(b"\x7fELF\x02\x01") && head.get(24..32)
        .is_some_and(|e| (VA_JIT_HOST_BASE..VA_JIT_HOST_END).contains(&u64::from_le_bytes(e.try_into().unwrap()))))
}

/// The interfaces a resident of `len` stored bytes was built against, before it is staged for a
/// kernel of `kind` that serves `kernel`, when that is known. One without a `mkp_jit_compat` section
/// names the PAL version only, in its `MKPJID01` descriptor.
#[cfg(any(test, feature = "alloc"))]
pub fn check_stage_resident(kind: KernelImageKind, len: usize, read: &mut dyn FnMut(usize, &mut [u8]) -> bool, kernel: Option<&KernelInterfaces>) -> Result<CompatTuple, StageReject> {
    if crate::resident_pal::resident_machine(len, read).map_err(StageReject::BadResident)? != kind.resident_machine() {
        return Err(StageReject::BadResident("built for another processor"));
    }
    let needed = crate::resident_pal::resident_pal(len, read).map_err(StageReject::BadResident)?;
    let pal_version = needed.filter(|&v| v != 0).ok_or(StageReject::BadResident("no MKPJID01 descriptor"))?;
    let compat = crate::resident_pal::resident_compat(len, read).map_err(StageReject::BadResident)?
        .unwrap_or(CompatTuple { pal_version, ..CompatTuple::default() });
    if compat.pal_version != pal_version { return Err(StageReject::BadResident("it names two PAL versions")); }
    if let Some(kernel) = kernel { kernel.admit(&compat).map_err(StageReject::Incompatible)?; }
    Ok(compat)
}

/// Where a board keeps its two kernel slots and its journal.
#[cfg(any(test, feature = "alloc"))]
pub trait UpdateStore {
    type Dev: BlockDevice;
    const KIND: KernelImageKind;
    /// Takes the store's lock for `f` alone.
    fn with<T>(&self, f: impl FnOnce(&mut Store<'_, Self::Dev>) -> Result<T, HalError>) -> Result<T, HalError>;
    fn seal(&self) -> RecordSeal<'_>;
    /// Adds the journal to the open transaction.
    fn stage_journal(&self, s: &mut Store<'_, Self::Dev>, r: &SelfUpdateRecord) -> Result<(), HalError>;
    fn commit(&self, s: &mut Store<'_, Self::Dev>) -> Result<(), HalError> { s.commit() }
    /// What was written is on the device, and the next read comes from there.
    fn settle(&self, s: &mut Store<'_, Self::Dev>) -> Result<(), HalError> { s.flush() }
    fn write_kernel(&self, slot: u8, image: &[u8]) -> Result<(), HalError>;
    /// The image in one of the slots of `r`.
    fn read_kernel(&self, r: &SelfUpdateRecord, slot: u8) -> Result<Vec<u8>, HalError>;
    /// The image a journal without an active digest stands for: the one the board shipped with.
    fn factory_kernel(&self) -> Result<Vec<u8>, HalError>;
}

/// Why an update was not staged.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StageError {
    Reject(StageReject),
    Busy(&'static str),
    Store(HalError),
}
impl From<HalError> for StageError { fn from(e: HalError) -> Self { Self::Store(e) } }
impl From<StageReject> for StageError { fn from(e: StageReject) -> Self { Self::Reject(e) } }

/// Fills the inactive slot. Either way the slot ends up as one pair, the journal `Verified` over
/// it, so the trial and its rollback are the same for a kernel, a resident or both.
#[cfg(any(test, feature = "alloc"))]
pub struct Stager<'s, S> {
    pub store: &'s S,
    /// The slot this kernel was booted from.
    pub running: Option<u8>,
    pub epoch: u64,
}

#[cfg(any(test, feature = "alloc"))]
impl<S: UpdateStore> Stager<'_, S> {
    /// Whole blocks, past what the block caches keep.
    const CHUNK: usize = 256 << 10;

    fn buffer(len: usize) -> Result<Vec<u8>, HalError> {
        let mut buf = Vec::new();
        buf.try_reserve_exact(len).map_err(|_| HalError::OutOfMemory)?;
        buf.resize(len, 0);
        Ok(buf)
    }

    /// Journals `Staging`, with the slot's old pair gone.
    fn open(&self, r: &mut SelfUpdateRecord, slot: u8, sha256: [u8; 32], len: usize) -> Result<(), StageError> {
        let epoch = self.epoch.max(r.active_epoch()).saturating_add(1);
        r.begin_stage(slot, sha256, len as u64, epoch).map_err(StageError::Busy)?;
        Ok(self.store.with(|s| {
            SlotResident::stage_unpair(s, slot)?;
            self.store.stage_journal(s, r)?;
            self.store.commit(s)
        })?)
    }

    /// One commit: the pair and the journal, `Verified` with the digest the store reads back.
    fn close(&self, r: &mut SelfUpdateRecord, pair: Option<SlotResident>, oid: Option<&[u8; 20]>) -> Result<(), StageError> {
        let stored = self.store.read_kernel(r, r.pending_slot())?;
        r.mark_verified(crate::ota::Sha256::digest(&stored)).map_err(|_| HalError::Corrupt)?;
        Ok(self.store.with(|s| {
            if let Some(pair) = pair { pair.stage(s, self.store.seal())?; }
            if let Some(oid) = oid { s.stage_put_kv(COMMIT_OID_KEY, oid)?; }
            self.store.stage_journal(s, r)?;
            self.store.commit(s)?;
            self.store.settle(s)
        })?)
    }

    /// Stages `image`, checked by [`check_stage_image`]. With `carry`, the resident of the active
    /// slot comes along if it fits; else the slot boots the shared one, which is what a sender that
    /// stores the shared resident first asks for.
    pub fn kernel(&self, r: &mut SelfUpdateRecord, slot: u8, image: &[u8], sha256: [u8; 32], oid: Option<&[u8; 20]>, carry: bool) -> Result<(), StageError> {
        let active = (r.active_slot(), r.active_sha256());
        let mut buf = Self::buffer(Self::CHUNK)?;
        self.open(r, slot, sha256, image.len())?;
        self.store.write_kernel(slot, image)?;
        let pair = match S::KIND.pal(image) {
            pal @ Some(_) if carry => SlotResident::carry_over(self.store, active, (slot, sha256), pal, &mut buf)?,
            _ => None,
        };
        self.close(r, pair, oid)
    }

    /// Stages the resident of `len` bytes that `read` copies out. A kernel staged before it from
    /// the same commit `oid` gets it; otherwise the active kernel does, copied into the slot.
    /// `own` is what the running kernel serves.
    pub fn resident(&self, r: &mut SelfUpdateRecord, len: usize, read: &mut dyn FnMut(usize, &mut [u8]) -> bool, sha256: [u8; 32], oid: &[u8; 20], own: &KernelInterfaces) -> Result<u8, StageError> {
        use crate::ota::{Sha256, MAX_JIT_IMAGE_BYTES};
        if len == 0 { return Err(StageReject::Empty.into()); }
        if len as u64 > MAX_JIT_IMAGE_BYTES { return Err(StageReject::TooLarge.into()); }
        let slot = r.stage_target(self.running).map_err(StageError::Busy)?;
        let mut staged = [0; 20];
        let joins = match self.store.with(|s| s.get_kv(COMMIT_OID_KEY, &mut staged)) {
            Ok(n) => n == staged.len() && r.joins_staged_kernel(&staged, oid),
            Err(HalError::NotFound | HalError::InvalidArg | HalError::Corrupt) => false,
            Err(e) => return Err(e.into()),
        };
        let (image, known) = if joins {
            (self.store.read_kernel(r, slot)?, r.pending_sha256())
        } else if r.active_sha256() == [0; 32] {
            (self.store.factory_kernel()?, [0; 32])
        } else {
            (self.store.read_kernel(r, r.active_slot())?, r.active_sha256())
        };
        let kernel_sha256 = if known == [0; 32] { Sha256::digest(&image) } else { known };
        check_stage_image(S::KIND, &image, &kernel_sha256)?;
        // The resident joins a new kernel, or a copy of the active one. That one is judged by this
        // kernel's interfaces, at the PAL version its image names.
        let pal = S::KIND.pal(&image);
        let kernel = if joins { pal.map(KernelInterfaces::of_pal) } else {
            let mut active = *own;
            if let Some(pal) = pal { (active.oldest.pal_version, active.newest.pal_version) = (pal, pal); }
            Some(active)
        };
        let compat = check_stage_resident(S::KIND, len, read, kernel.as_ref())?;
        let mut buf = Self::buffer(Self::CHUNK)?;
        self.open(r, slot, kernel_sha256, image.len())?;
        if !joins { self.store.write_kernel(slot, &image)?; }
        drop(image);
        let pair = SlotResident { slot, kernel_sha256, sha256, size: len as u64, compat };
        let snap = pair.write_image(self.store, &mut buf, &mut |off, out| if read(off, out) { Ok(()) } else { Err(HalError::InvalidArg) })
            .map_err(|e| if e == HalError::Corrupt { StageReject::DigestMismatch.into() } else { StageError::Store(e) })?;
        // The caller's memory may have changed since the first look: the record says what the store holds.
        let mut stored = |off: usize, out: &mut [u8]| self.store.with(|s| s.read_snapshot(&snap, off as u64, out)).is_ok_and(|n| n == out.len());
        let compat = check_stage_resident(S::KIND, len, &mut stored, kernel.as_ref())?;
        self.close(r, Some(SlotResident { compat, ..pair }), Some(oid))?;
        Ok(slot)
    }
}

/// Why `check_stage_image`, `check_stage_resident` or [`KernelInterfaces::admit_image`] refused an
/// image.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StageReject {
    Empty,
    TooLarge,
    BadImage(KernelVerifyError),
    BadResident(&'static str),
    Incompatible(Incompatible),
    DigestMismatch,
}

impl StageReject {
    /// The PAL's negative errno.
    pub fn errno(self) -> i32 {
        match self {
            Self::Empty => -22,          // EINVAL
            Self::TooLarge => -27,       // EFBIG
            Self::BadImage(_) | Self::BadResident(_) | Self::Incompatible(_) => -8, // ENOEXEC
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
    use crate::store::{workspace_len, STORE_BLOCK_SIZE as B, STORE_MIN_BLOCKS};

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

    #[test]
    fn a_new_device_key_takes_the_journal_along() {
        let mut disk = Disk { data: std::vec![0; STORE_MIN_BLOCKS as usize * B], writes_left: None };
        let mut ws = std::vec![0; workspace_len(disk.block_count())];
        let mut s = Store::format(&mut disk, &mut ws).unwrap();
        let (old, new) = (temporary_key(), [7; 32]);
        stage_reseal(&mut s, Some(&old), &new).unwrap();
        assert_eq!(SelfUpdateRecord::read_from(&mut s), Err(HalError::NotFound), "no journal, nothing to seal");
        let mut journal = SelfUpdateRecord::default();
        let replaced = PreviousKernel::replaced_by(&journal);
        journal.begin_stage(1, [1; 32], 128, 1).unwrap();
        journal.stage_authenticated(&mut s, &old).unwrap();
        s.commit().unwrap();
        stage_reseal(&mut s, Some(&old), &new).unwrap();
        s.commit().unwrap();
        assert_eq!(SelfUpdateRecord::read_authenticated(&mut s, &new).as_ref(), Ok(&journal));
        assert_eq!(SelfUpdateRecord::read_authenticated(&mut s, &old), Err(HalError::Corrupt));
        replaced.stage_authenticated(&mut s, &new, &journal).unwrap();
        s.commit().unwrap();
        stage_reseal(&mut s, Some(&new), &old).unwrap();
        s.commit().unwrap();
        assert_eq!(SelfUpdateRecord::read_authenticated(&mut s, &old).as_ref(), Ok(&journal));
        assert!(PreviousKernel::read_authenticated(&mut s, &old).unwrap().is_some_and(|p| p.generation == journal.generation()));
        for unknown in [Some(&new), None] {
            journal.stage_authenticated(&mut s, &old).unwrap();
            s.commit().unwrap();
            stage_reseal(&mut s, unknown, &new).unwrap();
            s.commit().unwrap();
            for key in [SELF_UPDATE_KEY, JOURNAL_TAG, PREVIOUS_KEY] { assert_eq!(s.stat_kv(key), Ok(None)); }
        }
    }

    #[test]
    fn power_cut_while_committing_trial_attempt() {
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
    fn kernel_elf(text: &[u8]) -> std::vec::Vec<u8> { kernel_elf_with(text, &[]) }

    /// The same with a second, read+write `PT_LOAD` that holds `data`.
    fn kernel_elf_with(text: &[u8], data: &[u8]) -> std::vec::Vec<u8> {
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
        if !data.is_empty() {
            elf.resize(8192, 0);
            elf.extend_from_slice(data);
            elf[56..58].copy_from_slice(&2u16.to_le_bytes());
            let (va, len) = ((base + 4096).to_le_bytes(), (data.len() as u64).to_le_bytes());
            let ph = [&1u32.to_le_bytes()[..], &6u32.to_le_bytes(), &8192u64.to_le_bytes(), &va, &va, &len, &len, &4096u64.to_le_bytes()].concat();
            elf[120..176].copy_from_slice(&ph);
        }
        elf
    }

    fn pal_table(version: u32) -> std::vec::Vec<u8> { [&crate::abi::KERNEL_PAL_MAGIC.to_le_bytes()[..], &version.to_le_bytes(), &[0; 4]].concat() }

    #[test]
    fn an_x86_kernel_names_its_pal_by_its_only_table() {
        let pal = |data: &[u8]| KernelImageKind::X86_64Elf.pal(&kernel_elf_with(&[0xC3], data));
        let table = pal_table(27);
        assert_eq!(pal(&table), Some(27));
        assert_eq!(pal(&[&[0; 16][..], &table].concat()), Some(27));
        assert_eq!(pal(&[&[0; 4][..], &table].concat()), None, "not aligned: no table");
        assert_eq!(pal(&[&table[..], &table].concat()), None, "which one is it");
        assert_eq!((pal(&table[..8]), pal(&pal_table(0)), pal(&[1; 16])), (None, None, None));
        assert_eq!(KernelImageKind::X86_64Elf.pal(&kernel_elf(&table)), None, "text is no table");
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

    const V26: CompatTuple = CompatTuple { pal_version: 26, handoff_version: 3, video_version: 2, hv_version: 2 };

    fn paired(slot: u8, kernel: u8, image: &[u8]) -> SlotResident {
        SlotResident { slot, kernel_sha256: [kernel; 32], sha256: crate::ota::Sha256::digest(image), size: image.len() as u64, compat: V26 }
    }

    #[test]
    fn every_interface_is_checked_before_a_launch() {
        use super::Interface::*;
        let kernel = KernelInterfaces { oldest: CompatTuple { video_version: 1, ..V26 }, newest: V26 };
        assert_eq!(kernel.admit(&V26), Ok(()));
        assert_eq!(kernel.admit(&CompatTuple { video_version: 1, ..V26 }), Ok(()), "both video handoffs are published");
        assert_eq!(kernel.admit(&CompatTuple { video_version: 0, hv_version: 0, ..V26 }), Ok(()), "unused interfaces");
        let refused = |needs: CompatTuple| kernel.admit(&needs).map_err(|e| (e.interface, e.oldest, e.newest, e.needed)).unwrap_err();
        assert_eq!(refused(CompatTuple { pal_version: 25, ..V26 }), (Pal, 26, 26, 25));
        assert_eq!(refused(CompatTuple { pal_version: 0, ..V26 }), (Pal, 26, 26, 0));
        assert_eq!(refused(CompatTuple { handoff_version: 4, ..V26 }), (Handoff, 3, 3, 4));
        assert_eq!(refused(CompatTuple { video_version: 3, ..V26 }), (Video, 1, 2, 3));
        assert_eq!(refused(CompatTuple { hv_version: 1, ..V26 }), (Hypervisor, 2, 2, 1));
        let no_vmm = KernelInterfaces::exactly(CompatTuple { hv_version: 0, ..V26 });
        assert_eq!(no_vmm.admit(&V26).map_err(|e| e.interface), Err(Hypervisor));
        assert_eq!(CompatTuple::from_bytes(&V26.to_bytes()), V26);
        assert_eq!(V26.to_section()[..12], *b"MKPJCT01\x1a\0\0\0");
    }

    #[test]
    fn a_slot_boots_its_own_resident_or_the_shared_one() {
        let mut disk = std::vec![0; STORE_MIN_BLOCKS as usize * B];
        let mut ws = std::vec![0; workspace_len(STORE_MIN_BLOCKS)];
        let mut s = Store::format(&mut disk[..], &mut ws).unwrap();
        let key = temporary_key();
        let seal = RecordSeal::DeviceKey(&key);
        let kernel = KernelInterfaces::exactly(V26);
        // A store written before residents were paired: nothing changes for it.
        let mut journal = SelfUpdateRecord::new(0, [1; 32], 1).unwrap();
        journal.stage_authenticated(&mut s, &key).unwrap();
        s.commit().unwrap();
        assert_eq!(SlotResident::select(&mut s, 0, &[1; 32], seal, &kernel), Ok(ResidentSource::Missing));

        // Kernel, resident, record and journal land in one commit.
        let image = [7u8; 5000];
        let pair = paired(1, 2, &image);
        journal.begin_stage(1, [2; 32], 128, 2).unwrap();
        journal.mark_verified([2; 32]).unwrap();
        s.stage_put_kv(slot_resident_key(b'B'), &image).unwrap();
        pair.stage(&mut s, seal).unwrap();
        journal.stage_authenticated(&mut s, &key).unwrap();
        s.commit().unwrap();
        assert_eq!(SlotResident::select(&mut s, 1, &[2; 32], seal, &kernel), Ok(ResidentSource::Paired(pair, slot_resident_key(b'B'))));
        assert_eq!((pair.check_image(&image), pair.check_image(&image[1..])), (Ok(()), Err(ResidentReject::BadImage)));
        // The other slot is untouched, and an older kernel still reads the journal.
        assert_eq!(SlotResident::select(&mut s, 0, &[1; 32], seal, &kernel), Ok(ResidentSource::Missing));
        assert_eq!(SelfUpdateRecord::read_authenticated(&mut s, &key).unwrap().to_bytes().len(), 124);
        // An older kernel restaged the slot and knew nothing of the record.
        assert_eq!(SlotResident::select(&mut s, 1, &[3; 32], seal, &kernel), Ok(ResidentSource::Missing));

        // A binding record that does not fit is refused, never replaced by the shared resident.
        let older = KernelInterfaces::exactly(CompatTuple { pal_version: 25, ..V26 });
        assert!(matches!(SlotResident::select(&mut s, 1, &[2; 32], seal, &older), Err(ResidentReject::Incompatible(e)) if e.needed == 26));
        assert_eq!(SlotResident::select(&mut s, 1, &[2; 32], RecordSeal::Digest, &kernel), Err(ResidentReject::BadRecord), "sealed by the device key");
        s.put_kv(slot_resident_key(b'B'), b"short").unwrap();
        assert_eq!(SlotResident::select(&mut s, 1, &[2; 32], seal, &kernel), Err(ResidentReject::BadImage));
        s.delete_kv(slot_resident_key(b'B')).unwrap();
        assert_eq!(SlotResident::select(&mut s, 1, &[2; 32], seal, &kernel), Err(ResidentReject::BadImage));
        // One slot's record under the other slot's key.
        s.put_kv(slot_resident_record_key(b'A'), &pair.encode(seal)).unwrap();
        assert_eq!(SlotResident::select(&mut s, 0, &[2; 32], seal, &kernel), Err(ResidentReject::BadRecord));
        // What else the transaction holds survives unpairing a slot that lacks a key.
        s.stage_put_kv(b"/staged", b"kernel").unwrap();
        for slot in 0..2 { SlotResident::stage_unpair(&mut s, slot).unwrap(); }
        s.commit().unwrap();
        assert!(s.stat_kv(b"/staged").unwrap().is_some());
        assert_eq!(SlotResident::select(&mut s, 1, &[2; 32], seal, &kernel), Ok(ResidentSource::Missing));
    }

    #[test]
    fn any_changed_byte_of_a_resident_record_is_refused() {
        let key = temporary_key();
        let pair = paired(1, 2, b"resident");
        for seal in [RecordSeal::DeviceKey(&key), RecordSeal::Digest] {
            let good = pair.encode(seal);
            assert_eq!(SlotResident::decode(&good, seal), Some(pair));
            for at in 0..good.len() {
                let mut bad = good;
                bad[at] ^= 1;
                assert_eq!(SlotResident::decode(&bad, seal), None, "byte {at}");
                assert_eq!(SlotResident::decode(&good[..at], seal), None, "cut at {at}");
            }
        }
        for bad in [SlotResident { slot: 2, ..pair }, SlotResident { size: 0, ..pair }, SlotResident { compat: CompatTuple::default(), ..pair }] {
            assert_eq!(SlotResident::decode(&bad.encode(RecordSeal::Digest), RecordSeal::Digest), None);
        }
    }

    /// A resident of `len` bytes whose descriptor names PAL version `pal`.
    fn resident_elf(pal: u32, fill: u8, len: usize) -> std::vec::Vec<u8> {
        let mut elf = std::vec![fill; len];
        elf[..512].fill(0);
        elf[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        elf[18..20].copy_from_slice(&crate::elf::EM_X86_64.to_le_bytes());
        elf[24..32].copy_from_slice(&crate::abi::VA_JIT_HOST_BASE.to_le_bytes());
        elf[40..48].copy_from_slice(&128u64.to_le_bytes());
        for (at, v) in [(58, 64u16), (60, 2), (62, 0)] { elf[at..at + 2].copy_from_slice(&v.to_le_bytes()); }
        elf[64..76].copy_from_slice(b"\0mkp_jit_id\0");
        elf[80..88].copy_from_slice(&crate::jit_identity::MKP_JIT_ID_MAGIC);
        elf[88..92].copy_from_slice(&crate::jit_identity::MKP_JIT_ID_VERSION.to_le_bytes());
        elf[92..96].copy_from_slice(&pal.to_le_bytes());
        for (at, name, off, size) in [(128, 0u32, 64u64, 12u64), (192, 1, 80, 16)] {
            elf[at..at + 4].copy_from_slice(&name.to_le_bytes());
            elf[at + 24..at + 32].copy_from_slice(&off.to_le_bytes());
            elf[at + 32..at + 40].copy_from_slice(&size.to_le_bytes());
        }
        elf
    }

    /// `resident_elf` with `section` as its `mkp_jit_compat`.
    fn resident_with(pal: u32, section: &[u8]) -> std::vec::Vec<u8> {
        let mut elf = resident_elf(pal, 2, 9000);
        let names = b"\0mkp_jit_id\0mkp_jit_compat\0";
        elf[320..][..names.len()].copy_from_slice(names);
        elf[384..][..section.len()].copy_from_slice(section);
        elf[60] = 3;
        elf[256..260].copy_from_slice(&12u32.to_le_bytes());
        for (at, off, size) in [(128, 320u64, names.len()), (256, 384, section.len())] {
            elf[at + 24..at + 32].copy_from_slice(&off.to_le_bytes());
            elf[at + 32..at + 40].copy_from_slice(&(size as u64).to_le_bytes());
        }
        elf
    }

    /// A machine: its store, its device key and the kernel it shipped with.
    struct Machine<'a> {
        store: core::cell::RefCell<Store<'a, Ram>>,
        key: [u8; 32],
        factory: std::vec::Vec<u8>,
    }

    const SLOT_KEYS: [&[u8]; 2] = [b"/slot-a", b"/slot-b"];

    impl UpdateStore for Machine<'_> {
        type Dev = Ram;
        const KIND: KernelImageKind = KernelImageKind::X86_64Elf;
        fn with<T>(&self, f: impl FnOnce(&mut Store<'_, Ram>) -> Result<T, HalError>) -> Result<T, HalError> { f(&mut self.store.borrow_mut()) }
        fn seal(&self) -> RecordSeal<'_> { RecordSeal::DeviceKey(&self.key) }
        fn stage_journal(&self, s: &mut Store<'_, Ram>, r: &SelfUpdateRecord) -> Result<(), HalError> { r.stage_authenticated(s, &self.key) }
        fn write_kernel(&self, slot: u8, image: &[u8]) -> Result<(), HalError> { self.with(|s| s.put_kv(SLOT_KEYS[usize::from(slot)], image)) }
        fn read_kernel(&self, _: &SelfUpdateRecord, slot: u8) -> Result<Vec<u8>, HalError> { self.value(SLOT_KEYS[usize::from(slot)]).ok_or(HalError::NotFound) }
        fn factory_kernel(&self) -> Result<Vec<u8>, HalError> { Ok(self.factory.clone()) }
    }

    impl<'a> Machine<'a> {
        fn new(ws: &'a mut std::vec::Vec<u8>) -> Self {
            let disk = Ram(std::vec![0; 512 * B]);
            ws.resize(workspace_len(disk.block_count()), 0);
            Self { store: Store::format(disk, ws).unwrap().into(), key: temporary_key(), factory: kernel_elf(&[0x90, 0x90, 0xC3]) }
        }

        fn value(&self, key: &[u8]) -> Option<std::vec::Vec<u8>> {
            self.with(|s| {
                let mut b = std::vec![0; s.stat_kv(key)?.ok_or(HalError::NotFound)?.byte_len as usize];
                s.get_kv(key, &mut b)?;
                Ok(b)
            }).ok()
        }

        fn journal(&self) -> SelfUpdateRecord {
            self.with(|s| SelfUpdateRecord::read_authenticated(s, &self.key)).unwrap_or_default()
        }

        fn save(&self, r: &SelfUpdateRecord) { self.with(|s| { r.stage_authenticated(s, &self.key)?; s.commit() }).unwrap() }

        fn stage_kernel(&self, image: &[u8], oid: u8) -> u8 { self.push_kernel(image, oid, true) }

        fn push_kernel(&self, image: &[u8], oid: u8, carry: bool) -> u8 {
            let mut r = self.journal();
            let slot = r.stage_target(None).unwrap();
            Stager { store: self, running: None, epoch: 0 }.kernel(&mut r, slot, image, sha(image), Some(&[oid; 20]), carry).unwrap();
            slot
        }

        fn stage_resident(&self, image: &[u8], sha256: [u8; 32], oid: u8) -> Result<u8, StageError> {
            let mut read = |off: usize, out: &mut [u8]| { out.copy_from_slice(&image[off..][..out.len()]); true };
            Stager { store: self, running: None, epoch: 0 }.resident(&mut self.journal(), image.len(), &mut read, sha256, &[oid; 20], &KernelInterfaces::exactly(V26))
        }

        /// The jump into the staged slot, which is what spends the trial.
        fn trial(&self) -> (std::vec::Vec<u8>, std::vec::Vec<u8>) {
            let mut r = self.journal();
            r.arm_trial(1).unwrap();
            assert_eq!(r.on_boot_start(), BootDecision::BootTrial(r.pending_slot()));
            self.save(&r);
            self.running(r.pending_slot())
        }

        fn commit_trial(&self) { let mut r = self.journal(); r.confirm_healthy().unwrap(); self.save(&r); }

        /// The next boot after the watchdog reset an uncommitted trial.
        fn boot(&self) -> (std::vec::Vec<u8>, std::vec::Vec<u8>) {
            let mut r = self.journal();
            if r.end_unconfirmed_trial() { self.save(&r); }
            self.running(r.active_slot())
        }

        /// The kernel and the resident a boot from `slot` runs.
        fn running(&self, slot: u8) -> (std::vec::Vec<u8>, std::vec::Vec<u8>) {
            let Some(sha256) = self.journal().kernel_in(slot) else { return (self.factory.clone(), self.launch(SlotResident::shared)) };
            let kernel = self.read_kernel(&self.journal(), slot).unwrap();
            assert_eq!(sha(&kernel), sha256);
            (kernel, self.launch(|s| SlotResident::select(s, slot, &sha256, self.seal(), &KernelInterfaces::exactly(V26))))
        }

        fn launch(&self, select: impl FnOnce(&mut Store<'_, Ram>) -> Result<ResidentSource, ResidentReject>) -> std::vec::Vec<u8> {
            match self.with(|s| Ok(select(s))).unwrap().unwrap() {
                ResidentSource::Paired(pair, key) => {
                    let image = self.value(key).unwrap();
                    assert_eq!(pair.check_image(&image), Ok(()));
                    image
                }
                ResidentSource::Shared(key) => self.value(key).unwrap(),
                ResidentSource::Missing => std::vec::Vec::new(),
            }
        }
    }

    fn sha(b: &[u8]) -> [u8; 32] { crate::ota::Sha256::digest(b) }

    #[test]
    fn a_failed_trial_returns_to_the_old_pair_whatever_it_updated() {
        let mut ws = std::vec::Vec::new();
        let m = Machine::new(&mut ws);
        let shared = resident_elf(26, 1, 3000);
        m.with(|s| s.put_kv(SHARED_RESIDENT_KEYS[1], &shared)).unwrap();
        assert_eq!(m.boot(), (m.factory.clone(), shared.clone()), "nothing staged yet: factory kernel, shared resident");

        // The first update is a resident alone: the shipped kernel is copied next to it.
        let first = resident_elf(26, 2, 300_000);
        let slot = m.stage_resident(&first, sha(&first), 0).unwrap();
        assert_eq!((slot, m.journal().phase(), m.journal().pending_sha256()), (1, UpdatePhase::Verified, sha(&m.factory)));
        assert_eq!(m.boot(), (m.factory.clone(), shared.clone()), "staging alone changes no boot");
        assert_eq!(m.trial(), (m.factory.clone(), first.clone()));
        assert_eq!(m.boot(), (m.factory.clone(), shared.clone()), "never committed");
        assert_eq!(m.journal().last_error(), ERR_TRIAL_UNCONFIRMED);
        assert_eq!(m.stage_resident(&first, sha(&first), 0), Ok(1));
        m.trial();
        m.commit_trial();
        let good = (m.factory.clone(), first.clone());
        assert_eq!(m.boot(), good);

        // Resident only, over a committed pair.
        let second = resident_elf(26, 3, 5000);
        assert_eq!(m.stage_resident(&second, sha(&second), 0), Ok(0));
        assert_eq!(m.trial(), (m.factory.clone(), second.clone()));
        assert_eq!(m.boot(), good);

        // Kernel only: the committed resident comes along.
        let kernel = kernel_elf_with(&[0x90, 0xC3], &pal_table(26));
        m.stage_kernel(&kernel, 7);
        assert_eq!(m.trial(), (kernel.clone(), first.clone()));
        assert_eq!(m.boot(), good);

        // Not to a kernel of another PAL, one that names none, or one pushed with the shared resident.
        for (image, carry) in [(kernel_elf_with(&[0xC3], &pal_table(27)), true), (kernel_elf(&[0x90, 0xC3]), true), (kernel.clone(), false)] {
            m.push_kernel(&image, 7, carry);
            assert_eq!(m.trial(), (image, shared.clone()));
            assert_eq!(m.boot(), good);
        }

        // Kernel and resident of one commit.
        m.stage_kernel(&kernel, 7);
        assert_eq!(m.stage_resident(&second, sha(&second), 7), Ok(0));
        assert_eq!(m.trial(), (kernel.clone(), second.clone()));
        assert_eq!(m.boot(), good);

        // A resident of another commit is no part of the staged kernel's update.
        m.stage_kernel(&kernel, 7);
        m.stage_resident(&second, sha(&second), 8).unwrap();
        assert_eq!(m.trial(), (m.factory.clone(), second.clone()));
        m.commit_trial();
        assert_eq!(m.boot(), (m.factory.clone(), second));
    }

    #[test]
    fn a_resident_is_refused_before_it_can_boot() {
        let mut ws = std::vec::Vec::new();
        let m = Machine::new(&mut ws);
        let good = resident_elf(26, 2, 9000);
        let reject = |image: &[u8], sha256| match m.stage_resident(image, sha256, 0) { Err(StageError::Reject(why)) => why, other => panic!("{other:?}") };
        assert_eq!(reject(&[], [0; 32]), StageReject::Empty);
        let old = resident_elf(25, 2, 9000);
        assert!(matches!(reject(&old, sha(&old)), StageReject::Incompatible(e) if (e.needed, e.newest) == (25, 26)));
        assert!(matches!(reject(&std::vec![1; 600], [0; 32]), StageReject::BadResident(_)));
        let mut foreign = good.clone();
        foreign[18..20].copy_from_slice(&crate::elf::EM_AARCH64.to_le_bytes());
        let why = reject(&foreign, sha(&foreign));
        assert_eq!((why, why.errno()), (StageReject::BadResident("built for another processor"), -8));
        assert_eq!(m.journal(), SelfUpdateRecord::default(), "none of these touched the store");
        assert_eq!(reject(&good, [9; 32]), StageReject::DigestMismatch);
        assert_eq!((m.journal().phase(), m.journal().clone().arm_trial(1).is_err()), (UpdatePhase::Staging, true), "no trial of a torn slot");
        assert!(is_resident_image(&good[..64]) && is_resident_image(b"MKPLZ401"));
        assert!(!is_resident_image(&m.factory[..64]) && !is_resident_image(&good[..20]));

        // Memory that changes after the first look: the stored bytes are judged, not what was seen.
        let mut looks = 0;
        let mut swapped = |off: usize, out: &mut [u8]| {
            // The check reads less than a whole chunk at a time.
            let image = if off == 0 && out.len() == good.len() { looks += 1; &old } else { &good };
            out.copy_from_slice(&image[off..][..out.len()]);
            true
        };
        let staged = Stager { store: &m, running: None, epoch: 0 }.resident(&mut m.journal(), good.len(), &mut swapped, sha(&old), &[0; 20], &KernelInterfaces::exactly(V26));
        assert!(matches!(staged, Err(StageError::Reject(StageReject::Incompatible(e))) if e.needed == 25), "{staged:?}");
        assert_eq!((looks, m.journal().phase()), (1, UpdatePhase::Staging));

        // An outstanding trial is never written over.
        m.stage_resident(&good, sha(&good), 0).unwrap();
        m.trial();
        assert!(matches!(m.stage_resident(&good, sha(&good), 0), Err(StageError::Busy(_))));
    }

    #[test]
    fn staging_judges_a_resident_as_its_boot_does() {
        let mut ws = std::vec::Vec::new();
        let m = Machine::new(&mut ws);
        let stage = |image: &[u8], oid| m.stage_resident(image, sha(image), oid);
        let recorded = |slot| m.with(|s| SlotResident::recorded(s, slot)).unwrap().unwrap().compat;
        let mut magic = V26.to_section();
        magic[0] ^= 1;
        for corrupt in [&magic[..], &V26.to_section()[..20], &CompatTuple::default().to_section()] {
            assert!(matches!(stage(&resident_with(26, corrupt), 0), Err(StageError::Reject(StageReject::BadResident(_)))), "{corrupt:?}");
        }
        let two_pals = resident_with(26, &CompatTuple { pal_version: 25, ..V26 }.to_section());
        assert_eq!(stage(&two_pals, 0), Err(StageReject::BadResident("it names two PAL versions").into()));
        let other_hv = resident_with(26, &CompatTuple { hv_version: 3, ..V26 }.to_section());
        assert!(matches!(stage(&other_hv, 0), Err(StageError::Reject(StageReject::Incompatible(e)))
            if (e.interface, e.newest, e.needed) == (Interface::Hypervisor, 2, 3)));
        assert_eq!(m.journal(), SelfUpdateRecord::default(), "none of these touched the store");

        // What the section says is what the record keeps, and what the boot admits.
        for tuple in [V26, CompatTuple { hv_version: 0, ..V26 }] {
            let image = resident_with(26, &tuple.to_section());
            let slot = stage(&image, 0).unwrap();
            assert_eq!(recorded(slot), tuple);
            assert_eq!(m.trial(), (m.factory.clone(), image));
            m.boot();
        }
        // A kernel staged with it names only its PAL version: the trial's boot judges the rest.
        let slot = m.stage_kernel(&kernel_elf_with(&[0x90, 0xC3], &pal_table(26)), 7);
        assert_eq!(stage(&other_hv, 7), Ok(slot));
        assert_eq!(recorded(slot).hv_version, 3);
    }

    #[test]
    fn makepad_relax_comes_before_the_older_name() {
        let mut ws = std::vec::Vec::new();
        let m = Machine::new(&mut ws);
        let [relax, jit] = SHARED_RESIDENT_KEYS;
        assert_eq!(m.with(|s| Ok(SlotResident::shared(s))), Ok(Ok(ResidentSource::Missing)));
        for key in [jit, relax] {
            m.with(|s| s.put_kv(key, b"shared")).unwrap();
            assert_eq!(m.with(|s| Ok(SlotResident::shared(s))), Ok(Ok(ResidentSource::Shared(key))));
        }
        // An emptied value is no resident.
        m.with(|s| s.put_kv(relax, b"")).unwrap();
        assert_eq!(m.with(|s| Ok(SlotResident::shared(s))), Ok(Ok(ResidentSource::Shared(jit))));
        m.with(|s| s.put_kv(relax, b"shared")).unwrap();
        let (old, new) = (AB_RESIDENT_B_KEY, AB_RELAX_KEYS[1]);
        let pair = paired(1, 2, b"resident");
        let select = || m.with(|s| Ok(SlotResident::select(s, 1, &[2; 32], m.seal(), &KernelInterfaces::exactly(V26)))).unwrap();
        m.with(|s| { pair.stage(s, m.seal())?; s.stage_put_kv(old, b"resident")?; s.commit() }).unwrap();
        assert_eq!(select(), Ok(ResidentSource::Paired(pair, old)));
        m.with(|s| s.put_kv(new, b"resident")).unwrap();
        assert_eq!(select(), Ok(ResidentSource::Paired(pair, new)));
        m.with(|s| { SlotResident::stage_unpair(s, 1)?; s.commit() }).unwrap();
        assert_eq!((select(), m.value(old), m.value(new)), (Ok(ResidentSource::Shared(relax)), None, None));
    }

    #[test]
    fn a_resident_keeps_the_name_its_store_and_kernel_know() {
        let mut ws = std::vec::Vec::new();
        let m = Machine::new(&mut ws);
        assert_eq!(m.with(|s| installed_resident_key(s)), Ok(LEGACY_RESIDENT_KEY), "the name every kernel reads");
        m.with(|s| s.put_kv(LEGACY_RESIDENT_KEY, b"old")).unwrap();
        assert_eq!(m.with(|s| installed_resident_key(s)), Ok(LEGACY_RESIDENT_KEY));
        m.with(|s| { s.delete_kv(LEGACY_RESIDENT_KEY)?; s.put_kv(RESIDENT_KEY, b"new") }).unwrap();
        assert_eq!(m.with(|s| installed_resident_key(s)), Ok(RESIDENT_KEY));
        // A kernel may start the newer name and still update the older one alone.
        let old = [&b"kernel"[..], LEGACY_RESIDENT_KEY, RESIDENT_KEY].concat();
        assert_eq!(resident_key_for(&old), LEGACY_RESIDENT_KEY);
        assert_eq!(resident_key_for(&[&old[..], &RESIDENT_KEY_MARKER, b"end"].concat()), RESIDENT_KEY);
    }

    #[test]
    fn a_raw_write_never_empties_the_resident() {
        for installed in SHARED_RESIDENT_KEYS {
            let mut ws = std::vec::Vec::new();
            let m = Machine::new(&mut ws);
            m.with(|s| s.put_kv(installed, b"resident")).unwrap();
            for key in SHARED_RESIDENT_KEYS {
                assert_eq!(m.with(|s| raw_put_key(s, key, b"").map(|_| ())), Err(HalError::InvalidArg));
                assert_eq!(m.with(|s| raw_put_key(s, key, b"new")), Ok(installed));
            }
            assert_eq!(m.value(installed).as_deref(), Some(&b"resident"[..]));
            assert_eq!(m.with(|s| raw_put_key(s, b"/mali/verify", b"")), Ok(&b"/mali/verify"[..]), "other keys may be empty");
        }
    }

    #[test]
    fn a_carried_resident_fits_the_new_kernel_or_stays_behind() {
        let mut ws = std::vec::Vec::new();
        let m = Machine::new(&mut ws);
        let image = resident_elf(26, 2, 9000);
        let pair = SlotResident { sha256: sha(&image), size: image.len() as u64, ..paired(0, 1, b"") };
        m.with(|s| { pair.stage(s, m.seal())?; s.stage_put_kv(AB_RELAX_KEYS[0], &image)?; s.commit() }).unwrap();
        let carry = |pal| SlotResident::carry_over(&m, (0, [1; 32]), (1, [2; 32]), pal, &mut [0; B]);
        assert_eq!(carry(Some(27)), Ok(None));
        assert_eq!(carry(Some(26)), Ok(Some(SlotResident { slot: 1, kernel_sha256: [2; 32], ..pair })));
        assert_eq!(m.value(AB_RELAX_KEYS[1]).as_ref(), Some(&image));
        // A new device key takes the pair along; an unknown one ends it.
        m.with(|s| { stage_reseal(s, Some(&m.key), &[7; 32])?; s.commit() }).unwrap();
        let of = |key: &[u8; 32]| m.with(|s| Ok(SlotResident::of_slot(s, 0, &[1; 32], RecordSeal::DeviceKey(key)))).unwrap();
        assert_eq!((of(&[7; 32]), of(&m.key)), (Ok(Some(pair)), Err(ResidentReject::BadRecord)));
        assert_eq!(carry(None), Ok(None), "an unreadable record holds up no update");
        m.with(|s| { stage_reseal(s, None, &m.key)?; s.commit() }).unwrap();
        assert_eq!((of(&m.key), m.value(AB_RELAX_KEYS[0])), (Ok(None), None));
    }

    #[test]
    fn a_cold_boot_goes_on_into_the_active_slot_but_never_in_circles() {
        use super::ChainDecision::*;
        let (firmware, slot_kernel, initrd) = ([1; 32], [2; 32], [5; 32]);
        let mut r = SelfUpdateRecord::default();
        let fw = FirmwareKernel { sha256: firmware, initrd, slot_len: [0, 64], ..FirmwareKernel::default() };
        assert_eq!(fw.decide(&r, &firmware, &initrd, true), Stay(ChainStay::Factory));
        r.begin_stage(1, slot_kernel, 64, 1).unwrap();
        r.mark_verified(slot_kernel).unwrap();
        assert_eq!(fw.decide(&r, &firmware, &initrd, true), Stay(ChainStay::Factory), "staged is not active");
        r.arm_trial(1).unwrap();
        r.on_boot_start();
        assert_eq!(fw.decide(&r, &firmware, &initrd, true), Stay(ChainStay::TrialOpen));
        r.confirm_healthy().unwrap();

        let go = Chainload(SlotKernel { slot: 1, sha256: slot_kernel, len: 64 });
        assert_eq!(fw.decide(&r, &firmware, &initrd, true), go);
        assert_eq!(fw.decide(&r, &slot_kernel, &initrd, false), IsActive, "it arrived");
        assert_eq!(fw.decide(&r, &slot_kernel, &initrd, true), IsActive, "the firmware holds the same image");
        assert_eq!(fw.decide(&r, &firmware, &initrd, false), Stay(ChainStay::NotCold), "jumped to: never jumps on");
        assert_eq!(fw.decide(&r, &[3; 32], &initrd, true), Stay(ChainStay::NewFirmware), "the owner installed another kernel");
        assert_eq!(FirmwareKernel::default().decide(&r, &firmware, &initrd, true), Stay(ChainStay::NewFirmware), "no record");

        // The loader's resident: a new one beats the slot, the one from before the update does not.
        assert_eq!(fw.decide(&r, &firmware, &[6; 32], true), Stay(ChainStay::NewFirmware), "the owner installed another resident");
        assert_eq!(fw.decide(&r, &firmware, &[0; 32], true), go, "none is no new one");
        assert_eq!([initrd, [6; 32], [0; 32]].map(|i| fw.initrd_is_new(&i)), [false, true, false]);

        // A slot whose kernel never arrives, corrupted or hung: tried twice, then left alone.
        let mut tried = fw;
        for _ in 0..MAX_CHAIN_ATTEMPTS {
            assert_eq!(tried.decide(&r, &firmware, &initrd, true), go);
            tried = FirmwareKernel::from_bytes(&tried.attempt(&r).to_bytes()).unwrap();
        }
        assert_eq!(tried.decide(&r, &firmware, &initrd, true), Stay(ChainStay::Exhausted));
        // The next update starts from the kernel that did boot, and counts afresh.
        r.rebase_on_firmware();
        assert_eq!((r.phase(), tried.decide(&r, &firmware, &initrd, true), r.stage_target(None)), (UpdatePhase::Idle, Stay(ChainStay::Factory), Ok(0)));
        r = restart(&r);
        r.begin_stage(0, [4; 32], 64, 2).unwrap();
        r.mark_verified([4; 32]).unwrap();
        r.arm_trial(1).unwrap();
        r.on_boot_start();
        r.confirm_healthy().unwrap();
        tried.slot_len[0] = 9;
        assert_eq!(tried.decide(&r, &firmware, &initrd, true), Chainload(SlotKernel { slot: 0, sha256: [4; 32], len: 9 }));

        let wire = fw.to_bytes();
        for at in 0..wire.len() {
            let mut bad = wire;
            bad[at] ^= 1;
            assert_eq!(FirmwareKernel::from_bytes(&bad), None, "byte {at}");
        }
    }

    #[test]
    fn slot_keys_decide_what_the_journal_says() {
        let (a, b) = (SlotKernel { slot: 0, sha256: [1; 32], len: 64 }, SlotKernel { slot: 1, sha256: [2; 32], len: 64 });
        let key = temporary_key();
        let mut r = SelfUpdateRecord::from_slot_keys(None, a, None).unwrap();
        assert_eq!((r.active_slot(), r.active_sha256(), r.phase()), (0, [1; 32], UpdatePhase::Idle));
        r.begin_stage(1, b.sha256, b.len, 5).unwrap();
        r.mark_verified(b.sha256).unwrap();
        assert_eq!(SelfUpdateRecord::from_slot_keys(Some(r.clone()), a, None), Ok(r.clone()), "staged");
        r.arm_trial(1).unwrap();
        r.on_boot_start();
        let trial = SelfUpdateRecord::unseal(&r.seal(&key), &key).unwrap();
        assert_eq!(SelfUpdateRecord::from_slot_keys(Some(trial.clone()), a, Some(b)), Ok(trial.clone()));
        let confirmed = SelfUpdateRecord::from_slot_keys(Some(trial.clone()), b, None).unwrap();
        assert_eq!((confirmed.phase(), confirmed.active_slot(), confirmed.active_epoch()), (UpdatePhase::Confirmed, 1, 5));
        let back = SelfUpdateRecord::from_slot_keys(Some(trial.clone()), a, None).unwrap();
        assert_eq!((back.phase(), back.active_slot(), back.last_error()), (UpdatePhase::RolledBack, 0, ERR_TRIAL_UNCONFIRMED));
        // Slots something else wrote: the journal follows them.
        let other = SlotKernel { sha256: [3; 32], ..b };
        let pushed = SelfUpdateRecord::from_slot_keys(Some(trial.clone()), a, Some(other)).unwrap();
        assert_eq!((pushed.phase(), pushed.pending_sha256(), pushed.stage_target(None).is_err()), (UpdatePhase::TrialBoot, [3; 32], true));
        assert_eq!(SelfUpdateRecord::from_slot_keys(Some(trial), other, None).unwrap().active_sha256(), [3; 32]);
        // The same kernel in both slots, as a resident's update leaves them.
        let twin = SlotKernel { slot: 1, ..a };
        let same = SelfUpdateRecord::from_slot_keys(None, a, Some(twin)).unwrap();
        assert_eq!(SelfUpdateRecord::from_slot_keys(Some(same.clone()), a, None).unwrap().phase(), UpdatePhase::RolledBack);
        assert_eq!(SelfUpdateRecord::from_slot_keys(Some(same), twin, None).unwrap().active_slot(), 1);
        let mut torn = pushed.seal(&key);
        torn[50] ^= 1;
        assert!(SelfUpdateRecord::unseal(&torn, &key).is_none() && SelfUpdateRecord::unseal(&torn[..40], &key).is_none());
    }
}
