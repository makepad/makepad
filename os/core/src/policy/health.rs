//! Progress obligations and the supervisor that judges them.
//!
//! Each subsystem publishes a [`Heartbeat`] through its own [`HeartbeatCell`]: how much work it
//! accepted, how much it completed and what it waits on. The [`Supervisor`] is a pure function
//! of those snapshots and the time. It never takes a subsystem's lock and never trusts activity
//! as progress: a worker that wakes up and republishes while `completed` stays behind
//! `accepted` is stalled, whatever its timestamps say. Healthy idleness is owing nothing.
//!
//! A boot trial has an absolute ceiling fixed when the supervisor is created. No heartbeat can
//! move it, so traffic on a healthy network cannot keep a failed boot alive.
#![forbid(unsafe_code)]

use core::sync::atomic::{fence, AtomicU64, Ordering};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SubsystemId(pub u32);

/// What a subsystem waits on: the subsystem with the same number, or an external resource
/// with no heartbeat of its own (a device, a firmware endpoint).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DependencyId(pub u32);

impl From<SubsystemId> for DependencyId {
    fn from(id: SubsystemId) -> Self { Self(id.0) }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HealthState {
    Starting,
    Idle,
    Running,
    WaitingOn(DependencyId),
    Recovering,
    Quiesced,
    Failed,
}

const STATE_DUE: u64 = 1 << 8;

impl HealthState {
    fn encode(self) -> u64 {
        match self {
            Self::Starting => 0,
            Self::Idle => 1,
            Self::Running => 2,
            Self::WaitingOn(dep) => 3 | u64::from(dep.0) << 32,
            Self::Recovering => 4,
            Self::Quiesced => 5,
            Self::Failed => 6,
        }
    }

    fn decode(word: u64) -> Self {
        match word as u8 {
            0 => Self::Starting,
            1 => Self::Idle,
            2 => Self::Running,
            3 => Self::WaitingOn(DependencyId((word >> 32) as u32)),
            4 => Self::Recovering,
            5 => Self::Quiesced,
            _ => Self::Failed,
        }
    }

    /// Serving, or able to serve: what a boot trial waits for.
    pub fn is_serving(self) -> bool {
        matches!(self, Self::Idle | Self::Running | Self::WaitingOn(_))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Heartbeat {
    pub owner: SubsystemId,
    /// Changes when the subsystem restarts; its counters start again.
    pub generation: u64,
    pub state: HealthState,
    pub accepted: u64,
    pub completed: u64,
    /// The subsystem's own claim of its last completion. Only a first sighting uses it.
    pub last_progress_ns: u64,
    /// When the oldest outstanding obligation falls due.
    pub oldest_due_ns: Option<u64>,
}

impl Heartbeat {
    pub fn outstanding(&self) -> u64 {
        self.accepted.saturating_sub(self.completed)
    }
}

const HEARTBEAT_WORDS: usize = 5;
const READ_ATTEMPTS: usize = 4;

/// One subsystem's published heartbeat: one writer, the subsystem itself, and any number of
/// readers. Neither waits for the other.
pub struct HeartbeatCell {
    owner: SubsystemId,
    // Even when stable, odd while the writer changes the words.
    seq: AtomicU64,
    // generation, state | STATE_DUE, accepted, completed, last_progress_ns, then oldest_due_ns.
    words: [AtomicU64; HEARTBEAT_WORDS + 1],
}

impl HeartbeatCell {
    pub const fn new(owner: SubsystemId) -> Self {
        Self { owner, seq: AtomicU64::new(0), words: [const { AtomicU64::new(0) }; HEARTBEAT_WORDS + 1] }
    }

    pub fn owner(&self) -> SubsystemId { self.owner }

    /// Publishes a snapshot. Only the owning subsystem calls this, from one context at a time.
    pub fn publish(&self, heartbeat: &Heartbeat) {
        assert_eq!(heartbeat.owner, self.owner, "a heartbeat is published through its owner's cell");
        let seq = self.seq.load(Ordering::Relaxed);
        self.seq.store(seq.wrapping_add(1) | 1, Ordering::Relaxed);
        fence(Ordering::Release);
        let state = heartbeat.state.encode() | if heartbeat.oldest_due_ns.is_some() { STATE_DUE } else { 0 };
        let words = [heartbeat.generation, state, heartbeat.accepted, heartbeat.completed,
            heartbeat.last_progress_ns, heartbeat.oldest_due_ns.unwrap_or(0)];
        for (word, value) in self.words.iter().zip(words) {
            word.store(value, Ordering::Relaxed);
        }
        self.seq.store((seq | 1).wrapping_add(1), Ordering::Release);
    }

    /// The last whole snapshot. `None` before the first publication, or when a few reads all
    /// collided with the writer: the caller keeps its previous view rather than wait.
    pub fn read(&self) -> Option<Heartbeat> {
        for _ in 0..READ_ATTEMPTS {
            let seq = self.seq.load(Ordering::Acquire);
            if seq == 0 {
                return None;
            }
            if seq & 1 != 0 {
                core::hint::spin_loop();
                continue;
            }
            let [generation, state, accepted, completed, last_progress_ns, due] =
                self.words.each_ref().map(|word| word.load(Ordering::Relaxed));
            fence(Ordering::Acquire);
            if self.seq.load(Ordering::Relaxed) == seq {
                return Some(Heartbeat {
                    owner: self.owner, generation, state: HealthState::decode(state), accepted, completed,
                    last_progress_ns, oldest_due_ns: (state & STATE_DUE != 0).then_some(due),
                });
            }
        }
        None
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HealthContract {
    /// Absolute monotonic time by which the subsystem must leave `Starting`.
    pub startup_deadline_ns: u64,
    /// Longest outstanding work may go without a completion. `None` judges outstanding work
    /// only by its `oldest_due_ns`.
    pub maximum_service_gap_ns: Option<u64>,
    /// How long `Recovering`, or one recovery tier, may take before the next tier.
    pub recovery_budget_ns: u64,
    pub required_for_boot: bool,
    pub required_for_runtime: bool,
}

/// How a subsystem missed its obligation, most severe last.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Symptom {
    /// Outstanding work and no completion for longer than the service gap.
    Stalled { outstanding: u64, since_ns: u64 },
    /// The oldest outstanding obligation is past due.
    DeadlineMissed { due_ns: u64 },
    /// `Recovering` for longer than the recovery budget.
    RecoveryOverrun { since_ns: u64 },
    /// Still `Starting` at its startup deadline.
    StartupMissed,
    /// No heartbeat at all by its startup deadline.
    Silent,
    Failed,
}

/// Where a missed obligation's wait chain ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RootCause {
    /// A subsystem that waits on nothing.
    Subsystem(SubsystemId),
    /// A resource with no heartbeat, waited on by the chain's last subsystem.
    External(DependencyId),
    /// The chain returns to itself; this subsystem closes the loop.
    Cycle(SubsystemId),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Diagnosis {
    /// The subsystem whose obligation was missed.
    pub subsystem: SubsystemId,
    pub symptom: Symptom,
    pub root: RootCause,
    /// The subsystem recovery acts on: the last one in the wait chain.
    pub owner: SubsystemId,
    /// Whether the current phase requires the missed obligation.
    pub required: bool,
}

/// Escalating recovery, each tier given the owner's recovery budget before the next.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum RecoveryTier {
    /// Restart the owning subsystem.
    Targeted,
    /// Reset its device or domain.
    Reset,
    /// Reduced service, or the previous system generation.
    Fallback,
    /// Stop renewing the machine watchdog.
    MachineReset,
}

impl RecoveryTier {
    pub fn next(self) -> Self {
        match self {
            Self::Targeted => Self::Reset,
            Self::Reset => Self::Fallback,
            Self::Fallback | Self::MachineReset => Self::MachineReset,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Healthy,
    /// An obligation is missed and recovery is under way.
    Degraded,
    /// Boot trial: boot obligations not all met yet, the ceiling not reached.
    TrialPending,
    /// Every boot obligation is met: confirm the generation. Steady-state rules apply from now.
    TrialPassed,
    /// The trial failed (its ceiling, a required startup, or a fallback): roll back. Latched.
    TrialFailed,
    /// Recovery escalated past fallback.
    Reset,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Recovery {
    pub owner: SubsystemId,
    pub tier: RecoveryTier,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SupervisorDecision {
    pub verdict: Verdict,
    /// The most severe missed obligation.
    pub diagnosis: Option<Diagnosis>,
    /// Recovery to start now. `None` while an earlier tier still has budget.
    pub recovery: Option<Recovery>,
    /// Renew the independent machine watchdog.
    pub feed_watchdog: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegisterError {
    Full,
    Duplicate,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Trial { ceiling_ns: u64 },
    TrialFailed,
    Steady,
}

#[derive(Clone, Copy, Debug)]
struct Track {
    owner: SubsystemId,
    contract: HealthContract,
    /// The generation and completion count last seen, and when completion last moved (or
    /// nothing was owed), by the supervisor's own observation.
    seen: Option<(u64, u64)>,
    progress_ns: u64,
    recovering_since: Option<u64>,
    tier: Option<(RecoveryTier, u64)>,
}

/// Judges registered subsystems' heartbeats. `N` is the platform's subsystem count.
pub struct Supervisor<const N: usize> {
    tracks: [Option<Track>; N],
    phase: Phase,
}

impl<const N: usize> Supervisor<N> {
    /// A boot trial that fails at `ceiling_ns` unless every boot obligation is met first.
    pub const fn trial(ceiling_ns: u64) -> Self {
        Self { tracks: [None; N], phase: Phase::Trial { ceiling_ns } }
    }

    /// Steady-state supervision, with no trial.
    pub const fn steady() -> Self {
        Self { tracks: [None; N], phase: Phase::Steady }
    }

    pub fn register(&mut self, owner: SubsystemId, contract: HealthContract) -> Result<(), RegisterError> {
        if self.tracks.iter().flatten().any(|t| t.owner == owner) {
            return Err(RegisterError::Duplicate);
        }
        let slot = self.tracks.iter_mut().find(|t| t.is_none()).ok_or(RegisterError::Full)?;
        *slot = Some(Track { owner, contract, seen: None, progress_ns: 0, recovering_since: None, tier: None });
        Ok(())
    }

    pub fn in_trial(&self) -> bool {
        matches!(self.phase, Phase::Trial { .. })
    }

    /// One evaluation at `now_ns` over the latest snapshots. Heartbeats of unregistered owners
    /// are still followed as dependencies.
    pub fn evaluate(&mut self, now_ns: u64, heartbeats: &[Heartbeat]) -> SupervisorDecision {
        let in_trial = self.in_trial();
        let mut worst: Option<Diagnosis> = None;
        let mut targeted = [false; N];
        let mut boot_ready = true;
        for index in 0..N {
            let Some(track) = &mut self.tracks[index] else { continue };
            let (subsystem, contract) = (track.owner, track.contract);
            let heartbeat = heartbeats.iter().find(|h| h.owner == subsystem);
            let symptom = observe(track, heartbeat, now_ns);
            if contract.required_for_boot && (symptom.is_some() || !heartbeat.is_some_and(|h| h.state.is_serving())) {
                boot_ready = false;
            }
            let Some(symptom) = symptom else { continue };
            let (root, owner) = root_cause(subsystem, heartbeats);
            if let Some(target) = self.tracks.iter().position(|t| t.is_some_and(|t| t.owner == owner)) {
                targeted[target] = true;
            }
            let required = if in_trial { contract.required_for_boot } else { contract.required_for_runtime };
            let diagnosis = Diagnosis { subsystem, symptom, root, owner, required };
            if worst.is_none_or(|w| (diagnosis.required, diagnosis.symptom) > (w.required, w.symptom)) {
                worst = Some(diagnosis);
            }
        }
        for (track, targeted) in self.tracks.iter_mut().zip(targeted) {
            if let Some(track) = track.as_mut().filter(|_| !targeted) {
                track.tier = None;
            }
        }
        // A failed trial is rolled back as a whole: no subsystem recovery inside it.
        let failed = SupervisorDecision { verdict: Verdict::TrialFailed, diagnosis: worst, recovery: None, feed_watchdog: false };
        if self.phase == Phase::TrialFailed {
            return failed;
        }
        let recovery = worst.and_then(|d| self.escalate(d, now_ns));
        let tier = worst.and_then(|d| self.track(d.owner)).and_then(|t| t.tier).map(|(tier, _)| tier);
        let decision = |verdict, feed_watchdog| SupervisorDecision { verdict, diagnosis: worst, recovery, feed_watchdog };
        match self.phase {
            Phase::TrialFailed => failed,
            Phase::Trial { ceiling_ns } => {
                let fatal = worst.is_some_and(|d| d.required
                    && (matches!(d.symptom, Symptom::Silent | Symptom::StartupMissed | Symptom::Failed)
                        || tier.is_some_and(|t| t >= RecoveryTier::Fallback)));
                if now_ns >= ceiling_ns || fatal {
                    self.phase = Phase::TrialFailed;
                    failed
                } else if boot_ready && worst.is_none_or(|d| !d.required) {
                    self.phase = Phase::Steady;
                    decision(Verdict::TrialPassed, true)
                } else {
                    decision(Verdict::TrialPending, true)
                }
            }
            Phase::Steady => match (worst, tier) {
                (None, _) => decision(Verdict::Healthy, true),
                (Some(_), Some(RecoveryTier::MachineReset)) => decision(Verdict::Reset, false),
                (Some(_), _) => decision(Verdict::Degraded, true),
            },
        }
    }

    fn track(&self, owner: SubsystemId) -> Option<&Track> {
        self.tracks.iter().flatten().find(|t| t.owner == owner)
    }

    /// The tier to start now for the diagnosis's owner, or `None` while the current tier has
    /// budget left. Only a required obligation escalates past fallback.
    fn escalate(&mut self, diagnosis: Diagnosis, now_ns: u64) -> Option<Recovery> {
        let track = self.tracks.iter_mut().flatten().find(|t| t.owner == diagnosis.owner)?;
        let tier = match track.tier {
            None => RecoveryTier::Targeted,
            Some((tier, since)) if now_ns.saturating_sub(since) >= track.contract.recovery_budget_ns => {
                let next = tier.next();
                if next == RecoveryTier::MachineReset && !diagnosis.required {
                    return None;
                }
                next
            }
            Some(_) => return None,
        };
        track.tier = Some((tier, now_ns));
        Some(Recovery { owner: track.owner, tier })
    }
}

/// Updates the supervisor's own progress view of one subsystem and judges it.
fn observe(track: &mut Track, heartbeat: Option<&Heartbeat>, now_ns: u64) -> Option<Symptom> {
    let contract = track.contract;
    let Some(h) = heartbeat else {
        return (now_ns >= contract.startup_deadline_ns).then_some(Symptom::Silent);
    };
    match track.seen {
        Some((generation, completed)) if generation == h.generation => {
            if completed != h.completed {
                track.progress_ns = now_ns;
            }
        }
        // A first sighting, or a restart: its own claim, never later than now.
        _ => {
            track.progress_ns = h.last_progress_ns.min(now_ns);
            track.recovering_since = None;
        }
    }
    track.seen = Some((h.generation, h.completed));
    let outstanding = h.outstanding();
    if outstanding == 0 {
        track.progress_ns = now_ns;
    }
    if h.state == HealthState::Recovering {
        track.recovering_since.get_or_insert(now_ns);
    } else {
        track.recovering_since = None;
    }
    match h.state {
        HealthState::Failed => return Some(Symptom::Failed),
        HealthState::Starting if now_ns >= contract.startup_deadline_ns => return Some(Symptom::StartupMissed),
        HealthState::Starting => return None,
        HealthState::Recovering => {
            let since_ns = track.recovering_since.unwrap_or(now_ns);
            if now_ns.saturating_sub(since_ns) > contract.recovery_budget_ns {
                return Some(Symptom::RecoveryOverrun { since_ns });
            }
        }
        _ => {}
    }
    if outstanding == 0 {
        return None;
    }
    if let Some(due_ns) = h.oldest_due_ns.filter(|&due| now_ns > due) {
        return Some(Symptom::DeadlineMissed { due_ns });
    }
    let gap = contract.maximum_service_gap_ns?;
    (now_ns.saturating_sub(track.progress_ns) > gap).then_some(Symptom::Stalled { outstanding, since_ns: track.progress_ns })
}

/// Follows `WaitingOn` from `start` to the end of its chain, at most once around every
/// heartbeat: `(root, last subsystem in the chain)`.
fn root_cause(start: SubsystemId, heartbeats: &[Heartbeat]) -> (RootCause, SubsystemId) {
    let mut current = start;
    for _ in 0..=heartbeats.len() {
        let state = heartbeats.iter().find(|h| h.owner == current).map(|h| h.state);
        let Some(HealthState::WaitingOn(dep)) = state else {
            return (RootCause::Subsystem(current), current);
        };
        let next = SubsystemId(dep.0);
        if next == start || !heartbeats.iter().any(|h| h.owner == next) {
            return (if next == start { RootCause::Cycle(current) } else { RootCause::External(dep) }, current);
        }
        current = next;
    }
    (RootCause::Cycle(current), current)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: u64 = 1_000_000;
    const WM: SubsystemId = SubsystemId(1);
    const GPU: SubsystemId = SubsystemId(2);
    const NET: SubsystemId = SubsystemId(3);
    const APP: SubsystemId = SubsystemId(4);
    const FIRMWARE: DependencyId = DependencyId(900);

    fn contract(gap_ms: u64) -> HealthContract {
        HealthContract {
            startup_deadline_ns: 100 * MS, maximum_service_gap_ns: Some(gap_ms * MS), recovery_budget_ns: 50 * MS,
            required_for_boot: true, required_for_runtime: true,
        }
    }

    fn beat(owner: SubsystemId, state: HealthState, accepted: u64, completed: u64, last_progress_ns: u64) -> Heartbeat {
        Heartbeat { owner, generation: 1, state, accepted, completed, last_progress_ns, oldest_due_ns: None }
    }

    fn supervisor(subsystems: &[SubsystemId], gap_ms: u64) -> Supervisor<4> {
        let mut s = Supervisor::steady();
        for &owner in subsystems {
            s.register(owner, contract(gap_ms)).unwrap();
        }
        s
    }

    #[test]
    fn healthy_idle_and_active_progress_never_alarm() {
        let mut s = supervisor(&[WM, NET], 10);
        for step in 0..100u64 {
            let now = step * 7 * MS;
            // Idle: owes nothing, publishes nothing new, for far longer than its service gap.
            let idle = beat(WM, HealthState::Idle, 5, 5, 0);
            // Busy: always owes work, and completes some between every two looks.
            let busy = beat(NET, HealthState::Running, 3 * step + 10, 3 * step + 2, now);
            let d = s.evaluate(now, &[idle, busy]);
            assert_eq!((d.verdict, d.diagnosis, d.recovery, d.feed_watchdog), (Verdict::Healthy, None, None, true), "step {step}");
        }
    }

    #[test]
    fn dead_worker_and_false_activity_both_stall() {
        let mut s = supervisor(&[WM, GPU], 10);
        // Accepted work, then the worker died: its last heartbeat simply stays.
        let dead = beat(WM, HealthState::Running, 3, 1, 0);
        let mut falsely_active = beat(GPU, HealthState::Running, 2, 1, 0);
        assert_eq!(s.evaluate(0, &[dead, falsely_active]).verdict, Verdict::Healthy);
        for step in 1..=10u64 {
            // A periodic wakeup republishes with a fresh timestamp but completes nothing.
            falsely_active.last_progress_ns = step * MS;
            assert_eq!(s.evaluate(step * MS, &[dead, falsely_active]).verdict, Verdict::Healthy);
        }
        let d = s.evaluate(11 * MS, &[dead, falsely_active]);
        assert_eq!(d.verdict, Verdict::Degraded);
        let diagnosis = d.diagnosis.unwrap();
        assert!(matches!(diagnosis.symptom, Symptom::Stalled { since_ns: 0, .. }), "{diagnosis:?}");
        assert_eq!(diagnosis.root, RootCause::Subsystem(diagnosis.subsystem));
        assert_eq!(d.recovery, Some(Recovery { owner: diagnosis.subsystem, tier: RecoveryTier::Targeted }));
        // A real completion clears the false-activity subsystem; the dead worker stays stalled.
        falsely_active.completed = 2;
        let d = s.evaluate(12 * MS, &[dead, falsely_active]);
        assert_eq!(d.diagnosis.map(|d| (d.subsystem, d.symptom)), Some((WM, Symptom::Stalled { outstanding: 2, since_ns: 0 })));
    }

    #[test]
    fn overdue_obligation_is_missed_even_while_completing() {
        let mut s = supervisor(&[NET], 1_000);
        let mut audio = beat(NET, HealthState::Running, 10, 4, 0);
        audio.oldest_due_ns = Some(5 * MS);
        assert_eq!(s.evaluate(5 * MS, &[audio]).verdict, Verdict::Healthy);
        audio.completed = 5;
        let d = s.evaluate(6 * MS, &[audio]);
        assert_eq!(d.diagnosis.map(|d| d.symptom), Some(Symptom::DeadlineMissed { due_ns: 5 * MS }));
    }

    #[test]
    fn wait_chains_attribute_the_root_cause() {
        let mut s = supervisor(&[WM, GPU, APP], 10);
        let wm = beat(WM, HealthState::WaitingOn(GPU.into()), 4, 3, 0);
        let gpu = beat(GPU, HealthState::WaitingOn(FIRMWARE), 9, 8, 0);
        let app = beat(APP, HealthState::Idle, 0, 0, 0);
        s.evaluate(0, &[wm, gpu, app]);
        let d = s.evaluate(20 * MS, &[wm, gpu, app]);
        let diagnosis = d.diagnosis.unwrap();
        assert_eq!((diagnosis.root, diagnosis.owner), (RootCause::External(FIRMWARE), GPU), "the firmware the GPU waits on");
        assert_eq!(d.recovery, Some(Recovery { owner: GPU, tier: RecoveryTier::Targeted }));

        // WM -> APP -> GPU, and the GPU itself stalled without waiting on anything.
        let wm = beat(WM, HealthState::WaitingOn(APP.into()), 4, 3, 0);
        let app = beat(APP, HealthState::WaitingOn(GPU.into()), 1, 1, 0);
        let gpu = beat(GPU, HealthState::Running, 9, 8, 0);
        assert_eq!(root_cause(WM, &[wm, app, gpu]), (RootCause::Subsystem(GPU), GPU));
        // A cycle names the subsystem that closes it, without looping.
        let gpu = beat(GPU, HealthState::WaitingOn(WM.into()), 9, 8, 0);
        assert_eq!(root_cause(WM, &[wm, app, gpu]), (RootCause::Cycle(GPU), GPU));
        let app = beat(APP, HealthState::WaitingOn(APP.into()), 1, 0, 0);
        assert_eq!(root_cause(APP, &[app]), (RootCause::Cycle(APP), APP));
    }

    #[test]
    fn trial_ceiling_is_absolute_whatever_the_traffic() {
        let mut s = Supervisor::<4>::trial(500 * MS);
        let mut late_start = contract(10);
        late_start.startup_deadline_ns = 10_000 * MS;
        s.register(NET, contract(10)).unwrap();
        s.register(APP, late_start).unwrap();
        let app = beat(APP, HealthState::Starting, 0, 0, 0);
        for step in 0..50u64 {
            let now = step * 10 * MS;
            // The network completes a flood of work every look: healthy, and irrelevant.
            let net = beat(NET, HealthState::Running, 100 * step + 100, 100 * step, now);
            let d = s.evaluate(now, &[net, app]);
            assert_eq!((d.verdict, d.feed_watchdog, d.diagnosis), (Verdict::TrialPending, true, None), "step {step}");
        }
        let net = beat(NET, HealthState::Running, 6000, 5900, 500 * MS);
        let d = s.evaluate(500 * MS, &[net, app]);
        assert_eq!((d.verdict, d.feed_watchdog), (Verdict::TrialFailed, false));
        // Latched: the application reaching service afterwards does not revive the trial.
        let app = beat(APP, HealthState::Idle, 0, 0, 0);
        assert_eq!(s.evaluate(501 * MS, &[net, app]).verdict, Verdict::TrialFailed);
    }

    #[test]
    fn trial_passes_once_every_boot_obligation_serves() {
        let mut s = Supervisor::<4>::trial(500 * MS);
        let mut optional = contract(10);
        optional.required_for_boot = false;
        s.register(NET, contract(10)).unwrap();
        s.register(APP, contract(10)).unwrap();
        s.register(GPU, optional).unwrap();
        let net = beat(NET, HealthState::Running, 1, 1, 0);
        assert_eq!(s.evaluate(MS, &[net]).verdict, Verdict::TrialPending);
        let app = beat(APP, HealthState::Starting, 0, 0, 0);
        assert_eq!(s.evaluate(2 * MS, &[net, app]).verdict, Verdict::TrialPending);
        // The GPU is past its startup deadline and silent, but the boot does not need it.
        let app = beat(APP, HealthState::Idle, 0, 0, 0);
        let d = s.evaluate(150 * MS, &[net, app]);
        assert_eq!((d.verdict, d.diagnosis.map(|d| (d.subsystem, d.symptom, d.required))),
            (Verdict::TrialPassed, Some((GPU, Symptom::Silent, false))));
        assert!(!s.in_trial());
        // The ceiling no longer applies; at runtime the GPU's own obligation counts.
        let gpu = beat(GPU, HealthState::Idle, 0, 0, 0);
        assert_eq!(s.evaluate(9_000 * MS, &[net, app, gpu]).verdict, Verdict::Healthy);
        assert_eq!(s.evaluate(9_001 * MS, &[net, app]).diagnosis.map(|d| (d.symptom, d.required)), Some((Symptom::Silent, true)));

        // A required subsystem that misses its startup deadline fails the trial before its ceiling.
        let mut s = Supervisor::<4>::trial(500 * MS);
        s.register(APP, contract(10)).unwrap();
        let d = s.evaluate(100 * MS, &[beat(APP, HealthState::Starting, 0, 0, 0)]);
        assert_eq!((d.verdict, d.diagnosis.map(|d| d.symptom), d.recovery), (Verdict::TrialFailed, Some(Symptom::StartupMissed), None));
        let mut s = Supervisor::<4>::trial(500 * MS);
        s.register(APP, contract(10)).unwrap();
        assert_eq!(s.evaluate(100 * MS, &[]).diagnosis.map(|d| d.symptom), Some(Symptom::Silent));
    }

    #[test]
    fn recovery_escalates_by_tier_and_resets_on_health() {
        let mut s = supervisor(&[GPU], 10);
        let stuck = beat(GPU, HealthState::Running, 2, 1, 0);
        s.evaluate(0, &[stuck]);
        let step = |s: &mut Supervisor<4>, at_ms: u64, hb: Heartbeat| {
            let d = s.evaluate(at_ms * MS, &[hb]);
            (d.verdict, d.recovery.map(|r| r.tier), d.feed_watchdog)
        };
        assert_eq!(step(&mut s, 11, stuck), (Verdict::Degraded, Some(RecoveryTier::Targeted), true));
        assert_eq!(step(&mut s, 40, stuck), (Verdict::Degraded, None, true), "the first tier still has budget");
        assert_eq!(step(&mut s, 61, stuck), (Verdict::Degraded, Some(RecoveryTier::Reset), true));
        assert_eq!(step(&mut s, 111, stuck), (Verdict::Degraded, Some(RecoveryTier::Fallback), true));
        assert_eq!(step(&mut s, 161, stuck), (Verdict::Reset, Some(RecoveryTier::MachineReset), false));
        assert_eq!(step(&mut s, 162, stuck), (Verdict::Reset, None, false), "stays out of the watchdog's way");

        // Recovered: a completion clears the escalation; the next stall starts over.
        let mut s = supervisor(&[GPU], 10);
        s.evaluate(0, &[stuck]);
        assert_eq!(step(&mut s, 11, stuck).1, Some(RecoveryTier::Targeted));
        let restarted = Heartbeat { generation: 2, ..beat(GPU, HealthState::Running, 1, 1, 12 * MS) };
        assert_eq!(step(&mut s, 12, restarted), (Verdict::Healthy, None, true));
        let stuck_again = Heartbeat { generation: 2, ..beat(GPU, HealthState::Running, 2, 1, 12 * MS) };
        assert_eq!(step(&mut s, 30, stuck_again).1, Some(RecoveryTier::Targeted));

        // An optional subsystem degrades service but never stops the machine watchdog.
        let mut s = Supervisor::<4>::steady();
        s.register(GPU, HealthContract { required_for_runtime: false, ..contract(10) }).unwrap();
        s.evaluate(0, &[stuck]);
        for at_ms in [11, 61, 111, 161, 211, 261] {
            assert!(step(&mut s, at_ms, stuck).2, "{at_ms} ms");
        }
        // Recovering past its budget is its own symptom.
        let mut s = supervisor(&[GPU], 10);
        let recovering = beat(GPU, HealthState::Recovering, 0, 0, 0);
        assert_eq!(s.evaluate(0, &[recovering]).verdict, Verdict::Healthy);
        let d = s.evaluate(51 * MS, &[recovering]);
        assert_eq!(d.diagnosis.map(|d| d.symptom), Some(Symptom::RecoveryOverrun { since_ns: 0 }));
    }

    #[test]
    fn heartbeat_cell_never_publishes_a_mixed_snapshot() {
        let cell = HeartbeatCell::new(NET);
        assert_eq!(cell.read(), None);
        let mut hb = beat(NET, HealthState::WaitingOn(FIRMWARE), 7, 3, 99);
        hb.oldest_due_ns = Some(1234);
        cell.publish(&hb);
        assert_eq!(cell.read(), Some(hb));
        hb.oldest_due_ns = None;
        cell.publish(&hb);
        assert_eq!(cell.read(), Some(hb));
        let hb = Heartbeat { generation: 0, accepted: 0, completed: 0, last_progress_ns: 0, ..hb };
        cell.publish(&hb);
        std::thread::scope(|s| {
            s.spawn(|| {
                for n in 0..20_000u64 {
                    cell.publish(&Heartbeat { generation: n, accepted: 2 * n, completed: n, last_progress_ns: 3 * n, ..hb });
                }
            });
            let mut seen = 0;
            for _ in 0..20_000 {
                if let Some(h) = cell.read() {
                    assert_eq!((h.accepted, h.completed, h.last_progress_ns), (2 * h.generation, h.generation, 3 * h.generation));
                    seen += 1;
                }
            }
            assert!(seen > 0);
        });
        let mut s = Supervisor::<1>::steady();
        s.register(NET, contract(10)).unwrap();
        assert_eq!(s.register(NET, contract(10)), Err(RegisterError::Duplicate));
        assert_eq!(s.register(GPU, contract(10)), Err(RegisterError::Full));
    }
}
