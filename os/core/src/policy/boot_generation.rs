//! One executable generation, validated whole before entry, and the redundant A/B selector
//! that chooses it.
//!
//! A generation is the kernel, the resident with its linked shim, and the PAL, page size,
//! architecture and store format they were built for. [`validate_generation`] checks what the
//! loader measured against the signed manifest and the running platform, so a kernel never
//! enters with another generation's resident.
//!
//! The selector is two independently valid 64-byte copies; record sequence S lives in copy
//! `S & 1`, so a torn write leaves the previous decision. A trial attempt is consumed by a
//! durable selector write before the candidate runs, and a candidate that never confirms is
//! rolled back once its attempts are spent.
#![forbid(unsafe_code)]

use crate::abi::crc32_ieee;
use crate::boot_identity::{Architecture, Digest, ExecutableIdentity, PageSize};

/// The signed release manifest's claim for one generation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GenerationManifest {
    pub generation: u64,
    pub identity: ExecutableIdentity,
}

/// The outcome of checking the manifest's signature under the installation's trust policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verification {
    Verified,
    Unsigned,
    BadSignature,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrustPolicy {
    RequireSignature,
    /// Developer boots: unsigned manifests pass, a bad signature never does.
    AllowUnsigned,
}

/// What the stage about to hand over runs on and offers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlatformFacts {
    pub arch: Architecture,
    pub page_size: PageSize,
    /// The PAL the kernel being entered implements.
    pub kernel_pal_version: u32,
    /// The oldest PAL any receiver accepts.
    pub minimum_pal_version: u32,
    /// The store format the mounted system store has.
    pub store_schema: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GenerationMismatch {
    Unsigned,
    BadSignature,
    KernelDigest,
    /// The resident is not the one this generation names.
    StaleResident { expected: Digest, found: Digest },
    ShimAbi { expected: u32, found: u32 },
    /// The resident implements another PAL than the manifest says.
    ResidentPal { expected: u32, found: u32 },
    /// The kernel being entered implements another PAL than the generation was built for.
    KernelPal { kernel: u32, generation: u32 },
    PalTooOld { found: u32, minimum: u32 },
    Arch { expected: Architecture, found: Architecture },
    PageSize { expected: PageSize, found: PageSize },
    StoreSchema { expected: u32, found: u32 },
}

/// Accepts the generation only if the signature satisfies `policy`, every measured artifact is
/// the manifest's, and the manifest fits the platform.
pub fn validate_generation(manifest: &GenerationManifest, verification: Verification, policy: TrustPolicy,
    measured: &ExecutableIdentity, platform: &PlatformFacts) -> Result<(), GenerationMismatch> {
    use GenerationMismatch as E;
    match (verification, policy) {
        (Verification::Verified, _) | (Verification::Unsigned, TrustPolicy::AllowUnsigned) => {}
        (Verification::Unsigned, TrustPolicy::RequireSignature) => return Err(E::Unsigned),
        (Verification::BadSignature, _) => return Err(E::BadSignature),
    }
    let want = &manifest.identity;
    if measured.kernel_digest != want.kernel_digest {
        return Err(E::KernelDigest);
    }
    if measured.resident_digest != want.resident_digest {
        return Err(E::StaleResident { expected: want.resident_digest, found: measured.resident_digest });
    }
    if measured.shim_abi_version != want.shim_abi_version {
        return Err(E::ShimAbi { expected: want.shim_abi_version, found: measured.shim_abi_version });
    }
    if measured.pal_version != want.pal_version {
        return Err(E::ResidentPal { expected: want.pal_version, found: measured.pal_version });
    }
    if platform.kernel_pal_version != want.pal_version {
        return Err(E::KernelPal { kernel: platform.kernel_pal_version, generation: want.pal_version });
    }
    if want.pal_version < platform.minimum_pal_version {
        return Err(E::PalTooOld { found: want.pal_version, minimum: platform.minimum_pal_version });
    }
    for found in [measured.arch, platform.arch] {
        if found != want.arch {
            return Err(E::Arch { expected: want.arch, found });
        }
    }
    for found in [measured.page_size, platform.page_size] {
        if found != want.page_size {
            return Err(E::PageSize { expected: want.page_size, found });
        }
    }
    for found in [measured.store_schema, platform.store_schema] {
        if found != want.store_schema {
            return Err(E::StoreSchema { expected: want.store_schema, found });
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// The durable selector
// ---------------------------------------------------------------------------------------------

pub const SELECTOR_MAGIC: [u8; 8] = *b"MKPSEL01";
pub const SELECTOR_VERSION: u16 = 1;
pub const SELECTOR_LEN: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BootPhase {
    Confirmed,
    /// Candidate artifacts are being written; it is not bootable yet.
    Staging,
    /// The candidate is verified and has attempts to try.
    Armed,
    /// An attempt was consumed; the candidate is running or never reported back.
    Trial,
    Reverting,
    /// No generation can be trusted: the independent rescue system.
    Recovery,
}

impl BootPhase {
    const fn code(self) -> u8 {
        match self {
            Self::Confirmed => 0,
            Self::Staging => 1,
            Self::Armed => 2,
            Self::Trial => 3,
            Self::Reverting => 4,
            Self::Recovery => 5,
        }
    }

    const fn from_code(code: u8) -> Option<Self> {
        Some(match code {
            0 => Self::Confirmed,
            1 => Self::Staging,
            2 => Self::Armed,
            3 => Self::Trial,
            4 => Self::Reverting,
            5 => Self::Recovery,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BootFailure {
    /// A trial attempt booted and never confirmed: a reset, hang or failed health gate.
    TrialUnconfirmed,
    /// The last attempt went unconfirmed: the candidate was rolled back.
    TrialExhausted,
    /// The candidate failed [`validate_generation`].
    Incompatible,
    Other(u32),
}

impl BootFailure {
    pub const fn code(self) -> u32 {
        match self {
            Self::TrialUnconfirmed => 1,
            Self::TrialExhausted => 2,
            Self::Incompatible => 3,
            Self::Other(code) => code,
        }
    }

    pub const fn from_code(code: u32) -> Self {
        match code {
            1 => Self::TrialUnconfirmed,
            2 => Self::TrialExhausted,
            3 => Self::Incompatible,
            code => Self::Other(code),
        }
    }
}

/// One installation's boot decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BootSelection {
    pub sequence: u64,
    pub confirmed: u64,
    pub candidate: Option<u64>,
    pub phase: BootPhase,
    pub attempts_remaining: u32,
    /// The attempt the candidate runs under: the sequence of the record that consumed it.
    pub current_attempt: Option<u64>,
    pub last_failure: Option<BootFailure>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectorCopy {
    A,
    B,
}

impl SelectorCopy {
    pub const fn for_sequence(sequence: u64) -> Self {
        if sequence & 1 == 0 { Self::A } else { Self::B }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectorError {
    Short,
    Magic,
    UnsupportedVersion(u16),
    Crc,
    Invalid(&'static str),
    /// A transition the current phase does not allow.
    Phase(BootPhase),
    /// Confirmation for an attempt other than the current one.
    StaleAttempt,
}

const FLAG_CANDIDATE: u8 = 1;
const FLAG_ATTEMPT: u8 = 2;
const FLAG_FAILURE: u8 = 4;

fn rd32(b: &[u8], at: usize) -> u32 { u32::from_le_bytes(b[at..at + 4].try_into().unwrap()) }
fn rd64(b: &[u8], at: usize) -> u64 { u64::from_le_bytes(b[at..at + 8].try_into().unwrap()) }

impl BootSelection {
    /// A fresh installation running `generation`.
    pub const fn confirmed(generation: u64) -> Self {
        Self { sequence: 0, confirmed: generation, candidate: None, phase: BootPhase::Confirmed,
            attempts_remaining: 0, current_attempt: None, last_failure: None }
    }

    pub const fn copy(&self) -> SelectorCopy { SelectorCopy::for_sequence(self.sequence) }

    pub fn encode(&self) -> [u8; SELECTOR_LEN] {
        let mut b = [0; SELECTOR_LEN];
        b[..8].copy_from_slice(&SELECTOR_MAGIC);
        b[8..10].copy_from_slice(&SELECTOR_VERSION.to_le_bytes());
        b[10..12].copy_from_slice(&(SELECTOR_LEN as u16).to_le_bytes());
        b[12] = self.phase.code();
        b[13] = if self.candidate.is_some() { FLAG_CANDIDATE } else { 0 }
            | if self.current_attempt.is_some() { FLAG_ATTEMPT } else { 0 }
            | if self.last_failure.is_some() { FLAG_FAILURE } else { 0 };
        for (at, value) in [(16, self.sequence), (24, self.confirmed), (32, self.candidate.unwrap_or(0)),
            (40, self.current_attempt.unwrap_or(0))] {
            b[at..at + 8].copy_from_slice(&value.to_le_bytes());
        }
        b[48..52].copy_from_slice(&self.attempts_remaining.to_le_bytes());
        b[52..56].copy_from_slice(&self.last_failure.map_or(0, BootFailure::code).to_le_bytes());
        let crc = crc32_ieee(&b[..60]);
        b[60..].copy_from_slice(&crc.to_le_bytes());
        b
    }

    pub fn decode(b: &[u8]) -> Result<Self, SelectorError> {
        let b = b.get(..SELECTOR_LEN).ok_or(SelectorError::Short)?;
        if b[..8] != SELECTOR_MAGIC {
            return Err(SelectorError::Magic);
        }
        let version = u16::from_le_bytes([b[8], b[9]]);
        if version != SELECTOR_VERSION {
            return Err(SelectorError::UnsupportedVersion(version));
        }
        if rd32(b, 60) != crc32_ieee(&b[..60]) {
            return Err(SelectorError::Crc);
        }
        let flags = b[13];
        let phase = BootPhase::from_code(b[12]).ok_or(SelectorError::Invalid("phase"))?;
        let selection = Self {
            sequence: rd64(b, 16),
            confirmed: rd64(b, 24),
            candidate: (flags & FLAG_CANDIDATE != 0).then(|| rd64(b, 32)),
            phase,
            current_attempt: (flags & FLAG_ATTEMPT != 0).then(|| rd64(b, 40)),
            attempts_remaining: rd32(b, 48),
            last_failure: (flags & FLAG_FAILURE != 0).then(|| BootFailure::from_code(rd32(b, 52))),
        };
        let wants_candidate = matches!(phase, BootPhase::Staging | BootPhase::Armed | BootPhase::Trial);
        if flags & !(FLAG_CANDIDATE | FLAG_ATTEMPT | FLAG_FAILURE) != 0
            || selection.candidate.is_some() != wants_candidate
            || selection.current_attempt.is_some() != (phase == BootPhase::Trial)
        {
            return Err(SelectorError::Invalid("phase fields"));
        }
        Ok(selection)
    }

    fn next(&self) -> Self {
        Self { sequence: self.sequence.wrapping_add(1), ..*self }
    }

    fn settled(&self, phase: BootPhase, failure: Option<BootFailure>) -> Self {
        Self { candidate: None, phase, attempts_remaining: 0, current_attempt: None, last_failure: failure, ..self.next() }
    }

    /// Begins writing `candidate`'s artifacts beside the confirmed generation.
    pub fn stage(&self, candidate: u64) -> Result<Self, SelectorError> {
        match self.phase {
            BootPhase::Confirmed | BootPhase::Staging => Ok(Self { candidate: Some(candidate), phase: BootPhase::Staging, ..self.next() }),
            phase => Err(SelectorError::Phase(phase)),
        }
    }

    /// The staged candidate's closure verified: give it `attempts` trial boots.
    pub fn arm(&self, attempts: u32) -> Result<Self, SelectorError> {
        match self.phase {
            BootPhase::Staging if attempts > 0 => Ok(Self { phase: BootPhase::Armed, attempts_remaining: attempts, ..self.next() }),
            phase => Err(SelectorError::Phase(phase)),
        }
    }

    /// The candidate passed its health gate under `attempt`. Clear in-memory pending state only
    /// after this record is durable and reads back.
    pub fn confirm(&self, attempt: u64) -> Result<Self, SelectorError> {
        if self.phase != BootPhase::Trial {
            return Err(SelectorError::Phase(self.phase));
        }
        if self.current_attempt != Some(attempt) {
            return Err(SelectorError::StaleAttempt);
        }
        Ok(Self { confirmed: self.candidate.unwrap(), ..self.settled(BootPhase::Confirmed, None) })
    }

    /// Drops the candidate and returns to the confirmed generation.
    pub fn reject_candidate(&self, failure: BootFailure) -> Self {
        self.settled(BootPhase::Confirmed, Some(failure))
    }

    /// The confirmed generation itself cannot run.
    pub fn enter_recovery(&self, failure: BootFailure) -> Self {
        self.settled(BootPhase::Recovery, Some(failure))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectorRead {
    Selected { selection: BootSelection, copy: SelectorCopy, rejected: Option<(SelectorCopy, SelectorError)> },
    /// Neither copy holds a valid decision.
    Rescue { errors: [SelectorError; 2] },
}

fn decode_copy(bytes: &[u8], copy: SelectorCopy) -> Result<BootSelection, SelectorError> {
    let selection = BootSelection::decode(bytes)?;
    if selection.copy() != copy {
        return Err(SelectorError::Invalid("selector copy"));
    }
    Ok(selection)
}

/// The newest internally consistent copy.
pub fn read_selector(a: &[u8], b: &[u8]) -> SelectorRead {
    use SelectorRead::{Rescue, Selected};
    match (decode_copy(a, SelectorCopy::A), decode_copy(b, SelectorCopy::B)) {
        (Ok(sa), Ok(sb)) if sb.sequence > sa.sequence => Selected { selection: sb, copy: SelectorCopy::B, rejected: None },
        (Ok(sa), Ok(_)) => Selected { selection: sa, copy: SelectorCopy::A, rejected: None },
        (Ok(selection), Err(e)) => Selected { selection, copy: SelectorCopy::A, rejected: Some((SelectorCopy::B, e)) },
        (Err(e), Ok(selection)) => Selected { selection, copy: SelectorCopy::B, rejected: Some((SelectorCopy::A, e)) },
        (Err(ea), Err(eb)) => Rescue { errors: [ea, eb] },
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BootChoice {
    Confirmed { generation: u64 },
    /// Enter the candidate under `attempt`.
    Trial { generation: u64, attempt: u64 },
    Rescue,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BootPlan {
    pub choice: BootChoice,
    /// The record to make durable before entering the choice, when the decision changed.
    pub persist: Option<BootSelection>,
}

/// The boot stage's decision from what it read. A `Trial` record read at boot means its attempt
/// never confirmed: the next attempt is consumed, or the candidate is rolled back.
pub fn plan_boot(read: &SelectorRead) -> BootPlan {
    let SelectorRead::Selected { selection: s, .. } = *read else {
        return BootPlan { choice: BootChoice::Rescue, persist: None };
    };
    let confirmed = BootChoice::Confirmed { generation: s.confirmed };
    match s.phase {
        BootPhase::Recovery => BootPlan { choice: BootChoice::Rescue, persist: None },
        BootPhase::Confirmed | BootPhase::Staging => BootPlan { choice: confirmed, persist: None },
        BootPhase::Reverting => BootPlan { choice: confirmed, persist: Some(s.settled(BootPhase::Confirmed, s.last_failure)) },
        BootPhase::Armed | BootPhase::Trial if s.attempts_remaining > 0 => {
            let next = s.next();
            let failure = if s.phase == BootPhase::Trial { Some(BootFailure::TrialUnconfirmed) } else { s.last_failure };
            let attempt = next.sequence;
            let next = BootSelection {
                phase: BootPhase::Trial, attempts_remaining: s.attempts_remaining - 1,
                current_attempt: Some(attempt), last_failure: failure, ..next
            };
            BootPlan { choice: BootChoice::Trial { generation: s.candidate.unwrap(), attempt }, persist: Some(next) }
        }
        BootPhase::Armed | BootPhase::Trial => {
            BootPlan { choice: confirmed, persist: Some(s.reject_candidate(BootFailure::TrialExhausted)) }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity() -> ExecutableIdentity {
        ExecutableIdentity {
            kernel_digest: Digest([1; 32]), resident_digest: Digest([2; 32]), shim_abi_version: 7, pal_version: 22,
            arch: Architecture::Aarch64, page_size: PageSize::K16, store_schema: 1,
        }
    }

    fn platform() -> PlatformFacts {
        PlatformFacts { arch: Architecture::Aarch64, page_size: PageSize::K16, kernel_pal_version: 22, minimum_pal_version: 22, store_schema: 1 }
    }

    fn check(measured: ExecutableIdentity, platform: PlatformFacts) -> Result<(), GenerationMismatch> {
        let manifest = GenerationManifest { generation: 84, identity: identity() };
        validate_generation(&manifest, Verification::Verified, TrustPolicy::RequireSignature, &measured, &platform)
    }

    #[test]
    fn only_one_whole_compatible_generation_validates() {
        use GenerationMismatch as E;
        assert_eq!(check(identity(), platform()), Ok(()));
        let manifest = GenerationManifest { generation: 84, identity: identity() };
        let verify = |v, p| validate_generation(&manifest, v, p, &identity(), &platform());
        assert_eq!(verify(Verification::Unsigned, TrustPolicy::RequireSignature), Err(E::Unsigned));
        assert_eq!(verify(Verification::Unsigned, TrustPolicy::AllowUnsigned), Ok(()));
        assert_eq!(verify(Verification::BadSignature, TrustPolicy::AllowUnsigned), Err(E::BadSignature));

        let stale = ExecutableIdentity { resident_digest: Digest([9; 32]), ..identity() };
        assert_eq!(check(stale, platform()), Err(E::StaleResident { expected: Digest([2; 32]), found: Digest([9; 32]) }));
        assert_eq!(check(ExecutableIdentity { kernel_digest: Digest([0; 32]), ..identity() }, platform()), Err(E::KernelDigest));
        assert_eq!(check(ExecutableIdentity { shim_abi_version: 6, ..identity() }, platform()), Err(E::ShimAbi { expected: 7, found: 6 }));
        // A v21 resident under a v22 kernel, and a v22 generation entered by a v21 kernel.
        assert_eq!(check(ExecutableIdentity { pal_version: 21, ..identity() }, platform()), Err(E::ResidentPal { expected: 22, found: 21 }));
        assert_eq!(check(identity(), PlatformFacts { kernel_pal_version: 21, ..platform() }), Err(E::KernelPal { kernel: 21, generation: 22 }));
        assert_eq!(check(identity(), PlatformFacts { minimum_pal_version: 23, ..platform() }), Err(E::PalTooOld { found: 22, minimum: 23 }));
        assert_eq!(check(ExecutableIdentity { page_size: PageSize::K4, ..identity() }, platform()),
            Err(E::PageSize { expected: PageSize::K16, found: PageSize::K4 }));
        assert_eq!(check(identity(), PlatformFacts { page_size: PageSize::K4, ..platform() }),
            Err(E::PageSize { expected: PageSize::K16, found: PageSize::K4 }));
        // BootInfo's code 1 is x86-64 while the resident's code 1 is AArch64: translated, they disagree.
        let boot_arch = Architecture::from_boot_code(1).unwrap();
        assert_eq!(Architecture::from_resident_code(1), Some(Architecture::Aarch64));
        assert_eq!(check(identity(), PlatformFacts { arch: boot_arch, ..platform() }),
            Err(E::Arch { expected: Architecture::Aarch64, found: Architecture::X86_64 }));
        assert_eq!(check(ExecutableIdentity { store_schema: 2, ..identity() }, platform()), Err(E::StoreSchema { expected: 1, found: 2 }));
    }

    /// Two selector copies on a disk; a write lands whole unless torn.
    struct Selector {
        copies: [[u8; SELECTOR_LEN]; 2],
    }

    impl Selector {
        fn new(first: &BootSelection) -> Self {
            let mut disk = Self { copies: [[0; SELECTOR_LEN]; 2] };
            disk.write(first);
            disk
        }
        fn write(&mut self, s: &BootSelection) {
            self.copies[s.copy() as usize] = s.encode();
        }
        fn tear(&mut self, s: &BootSelection) {
            self.copies[s.copy() as usize][SELECTOR_LEN / 2..].copy_from_slice(&s.encode()[SELECTOR_LEN / 2..]);
        }
        fn read(&self) -> SelectorRead {
            read_selector(&self.copies[0], &self.copies[1])
        }
        /// One boot: read, plan, make the plan durable before entering it.
        fn boot(&mut self) -> BootChoice {
            let plan = plan_boot(&self.read());
            if let Some(next) = plan.persist {
                self.write(&next);
            }
            plan.choice
        }
        fn current(&self) -> BootSelection {
            let SelectorRead::Selected { selection, .. } = self.read() else { panic!("no selection") };
            selection
        }
    }

    #[test]
    fn torn_selector_falls_back_and_double_corruption_rescues() {
        let base = BootSelection::confirmed(83);
        let staged = base.stage(84).unwrap();
        let mut disk = Selector::new(&base);
        disk.write(&staged);
        let armed = staged.arm(3).unwrap();
        assert_eq!(armed.copy(), SelectorCopy::A);
        // Power fails while arming overwrites copy A: copy B still says staged.
        disk.tear(&armed);
        let SelectorRead::Selected { selection, copy, rejected } = disk.read() else { panic!() };
        assert_eq!((selection, copy, rejected), (staged, SelectorCopy::B, Some((SelectorCopy::A, SelectorError::Crc))));
        assert_eq!(disk.boot(), BootChoice::Confirmed { generation: 83 }, "a staged candidate never boots");
        disk.write(&armed);
        assert_eq!(disk.current(), armed);

        // Both copies corrupt: the independent rescue system, never a guess.
        disk.copies[0][20] ^= 1;
        disk.copies[1] = [0xff; SELECTOR_LEN];
        assert_eq!(disk.read(), SelectorRead::Rescue { errors: [SelectorError::Crc, SelectorError::Magic] });
        assert_eq!(plan_boot(&disk.read()), BootPlan { choice: BootChoice::Rescue, persist: None });

        // A whole record in the wrong copy, or with fields its phase forbids, is not a decision.
        assert_eq!(decode_copy(&armed.encode(), SelectorCopy::B), Err(SelectorError::Invalid("selector copy")));
        let mut lying = armed;
        lying.current_attempt = Some(1);
        assert_eq!(BootSelection::decode(&lying.encode()), Err(SelectorError::Invalid("phase fields")));
        let mut future = armed.encode();
        future[8] = 2;
        assert_eq!(BootSelection::decode(&future), Err(SelectorError::UnsupportedVersion(2)));
    }

    #[test]
    fn unconfirmed_trials_spend_attempts_then_roll_back() {
        let armed = BootSelection::confirmed(83).stage(84).unwrap().arm(2).unwrap();
        let mut disk = Selector::new(&armed);
        // Attempt 1 is consumed durably before the candidate runs; then the machine resets.
        let BootChoice::Trial { generation: 84, attempt: first } = disk.boot() else { panic!() };
        assert_eq!(disk.current().attempts_remaining, 1);
        let BootChoice::Trial { generation: 84, attempt: second } = disk.boot() else { panic!() };
        assert_ne!(first, second);
        assert_eq!(disk.current().last_failure, Some(BootFailure::TrialUnconfirmed));
        // Attempts spent: the confirmed generation boots and the candidate is dropped.
        assert_eq!(disk.boot(), BootChoice::Confirmed { generation: 83 });
        let rolled_back = disk.current();
        assert_eq!((rolled_back.phase, rolled_back.candidate, rolled_back.last_failure),
            (BootPhase::Confirmed, None, Some(BootFailure::TrialExhausted)));
        assert_eq!(disk.boot(), BootChoice::Confirmed { generation: 83 });

        // A trial confirms only under its own attempt.
        let mut disk = Selector::new(&armed);
        let BootChoice::Trial { attempt, .. } = disk.boot() else { panic!() };
        let trial = disk.current();
        assert_eq!(trial.confirm(attempt + 1), Err(SelectorError::StaleAttempt));
        let confirmed = trial.confirm(attempt).unwrap();
        disk.write(&confirmed);
        assert_eq!(disk.boot(), BootChoice::Confirmed { generation: 84 });
        assert_eq!(confirmed.confirm(attempt), Err(SelectorError::Phase(BootPhase::Confirmed)));

        // A candidate that fails validation goes back; a confirmed one that fails means rescue.
        let rejected = trial.reject_candidate(BootFailure::Incompatible);
        assert_eq!((rejected.phase, rejected.confirmed, rejected.candidate), (BootPhase::Confirmed, 83, None));
        let mut disk = Selector::new(&rejected.enter_recovery(BootFailure::Incompatible));
        assert_eq!(disk.boot(), BootChoice::Rescue);
        assert_eq!(BootSelection::confirmed(1).arm(1), Err(SelectorError::Phase(BootPhase::Confirmed)));
        assert_eq!(armed.stage(9), Err(SelectorError::Phase(BootPhase::Armed)));
    }
}
