//! Mode ladder, demotions and hot-plug reconciliation, with the rules of the Linux direct
//! backend: a failed mode steps down and never comes back up, a new monitor starts again
//! from its own modes, and a working output is left as it is.

use super::{DisplayTopology, OutputDescriptor, OutputId, OutputMode, VirtualPanels, MAX_OUTPUTS, MAX_OUTPUT_MODES};

/// What to try next on an output; there is always something, so no monitor is left black.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModeStep {
    Set(OutputMode),
    /// Leave the firmware's raster as it is.
    KeepGop,
}

const MAX_RUNGS: usize = MAX_OUTPUT_MODES + 1;

/// Whether `mode` is at or above `failed` on the way down: a larger area, or the same
/// resolution at the same or a faster refresh.
fn at_or_above(mode: OutputMode, failed: OutputMode) -> bool {
    mode.area() > failed.area() || ((mode.width, mode.height) == (failed.width, failed.height) && mode.refresh_mhz >= failed.refresh_mhz)
}

/// The modes to try, in order.
#[derive(Clone, Debug)]
pub struct ModeLadder {
    rungs: [OutputMode; MAX_RUNGS],
    len: usize,
    gop: bool,
}

impl ModeLadder {
    /// The requested mode (else the monitor's preferred one), then each lower refresh at
    /// its resolution, then each smaller resolution from its fastest refresh, then the last
    /// mode that worked, the preferred one and [`OutputMode::SAFE`]. Everything at or above
    /// `failed` is left out.
    pub fn new(output: &OutputDescriptor, requested: Option<OutputMode>, working: Option<OutputMode>, failed: Option<OutputMode>) -> Self {
        let mut ladder = Self { rungs: [OutputMode::default(); MAX_RUNGS], len: 0, gop: output.owns_gop_fb };
        let auto = output.preferred_mode();
        if let Some(first) = requested.and_then(|r| output.find_mode(r)).or(auto) {
            ladder.push(first, failed);
            let mut lower = [OutputMode::default(); MAX_OUTPUT_MODES];
            let mut n = 0;
            let same = |m: &OutputMode| (m.width, m.height) == (first.width, first.height);
            for &m in output.modes().iter().filter(|m| if same(m) { m.refresh_mhz < first.refresh_mhz } else { m.area() < first.area() }) {
                lower[n] = m;
                n += 1;
            }
            lower[..n].sort_unstable_by_key(|m| core::cmp::Reverse((same(m), m.area(), m.refresh_mhz, m.width)));
            for &m in &lower[..n] {
                ladder.push(m, failed);
            }
        }
        for m in working.and_then(|w| output.find_mode(w)).into_iter().chain(auto) {
            ladder.push(m, failed);
        }
        ladder.push(OutputMode::SAFE, failed);
        ladder
    }

    fn push(&mut self, mode: OutputMode, failed: Option<OutputMode>) {
        if self.len < MAX_RUNGS && !self.rungs().contains(&mode) && !failed.is_some_and(|f| at_or_above(mode, f)) {
            self.rungs[self.len] = mode;
            self.len += 1;
        }
    }

    pub fn rungs(&self) -> &[OutputMode] {
        &self.rungs[..self.len]
    }

    /// Every mode has failed: `step` is the last resort and no further step follows it.
    pub fn is_exhausted(&self) -> bool {
        self.len == 0
    }

    pub fn step(&self) -> ModeStep {
        match self.rungs().first() {
            Some(&m) => ModeStep::Set(m),
            None if self.gop => ModeStep::KeepGop,
            None => ModeStep::Set(OutputMode::SAFE),
        }
    }
}

/// A value per connector, forgotten when another monitor is on it.
#[derive(Clone, Debug)]
struct PerMonitor<T: Copy> {
    slots: [Option<((u16, u32), u64, T)>; MAX_OUTPUTS],
}

impl<T: Copy> PerMonitor<T> {
    const fn new() -> Self {
        Self { slots: [None; MAX_OUTPUTS] }
    }

    fn get(&self, id: OutputId, fingerprint: u64) -> Option<T> {
        self.slots.iter().flatten().find(|s| s.0 == id.connector() && s.1 == fingerprint).map(|s| s.2)
    }

    fn set(&mut self, id: OutputId, fingerprint: u64, value: T) {
        // `keep` leaves only connected connectors, so a full table holds stale ones.
        let i = self
            .slots
            .iter()
            .position(|s| s.is_some_and(|s| s.0 == id.connector()))
            .or_else(|| self.slots.iter().position(Option::is_none))
            .unwrap_or(0);
        self.slots[i] = Some((id.connector(), fingerprint, value));
    }

    fn forget(&mut self, id: OutputId) {
        for s in self.slots.iter_mut().filter(|s| s.is_some_and(|s| s.0 == id.connector())) {
            *s = None;
        }
    }

    fn keep(&mut self, connected: &DisplayTopology) {
        for s in self.slots.iter_mut() {
            if s.is_some_and(|((gpu_id, display_id), print, _)| connected.get(OutputId { gpu_id, head: 0, display_id }).is_none_or(|d| d.fingerprint != print)) {
                *s = None;
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct Demotion {
    struck: Option<OutputMode>,
    failed: Option<OutputMode>,
}

/// Per connector and monitor, the mode that failed to present. A mode that never showed a
/// frame steps down at its first failure; one that showed frames is tried once more.
#[derive(Clone, Debug)]
pub struct Demotions(PerMonitor<Demotion>);

impl Default for Demotions {
    fn default() -> Self {
        Self(PerMonitor::new())
    }
}

impl Demotions {
    /// `mode` failed on `output` (`presented`: after showing frames). Returns whether the
    /// ladder now starts below it.
    pub fn failed(&mut self, output: &OutputDescriptor, mode: OutputMode, presented: bool) -> bool {
        let mut d = self.0.get(output.id, output.fingerprint).unwrap_or_default();
        let step = !presented || d.struck == Some(mode);
        if step {
            d = Demotion { struck: None, failed: Some(mode) };
        } else {
            d.struck = Some(mode);
        }
        self.0.set(output.id, output.fingerprint, d);
        step
    }

    /// The mode the output's ladder starts below.
    pub fn below(&self, output: &OutputDescriptor) -> Option<OutputMode> {
        self.0.get(output.id, output.fingerprint).and_then(|d| d.failed)
    }

    /// A mode was picked by hand: everything may be tried again.
    pub fn forget(&mut self, id: OutputId) {
        self.0.forget(id);
    }

    /// Only connectors still connected, with the same monitor, keep theirs.
    pub fn keep(&mut self, connected: &DisplayTopology) {
        self.0.keep(connected);
    }
}

/// Per connector and monitor, the last mode that showed a frame.
#[derive(Clone, Debug)]
pub struct Working(PerMonitor<OutputMode>);

impl Default for Working {
    fn default() -> Self {
        Self(PerMonitor::new())
    }
}

impl Working {
    pub fn showed(&mut self, output: &OutputDescriptor, mode: OutputMode) {
        self.0.set(output.id, output.fingerprint, mode);
    }

    pub fn get(&self, output: &OutputDescriptor) -> Option<OutputMode> {
        self.0.get(output.id, output.fingerprint)
    }

    /// Only connectors still connected, with the same monitor, keep theirs.
    pub fn keep(&mut self, connected: &DisplayTopology) {
        self.0.keep(connected);
    }
}

/// An output the display engine holds now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LiveOutput {
    pub id: OutputId,
    /// The monitor it was started for.
    pub fingerprint: u64,
    pub mode: OutputMode,
    /// The mode that was asked for when it was started.
    pub requested: Option<OutputMode>,
    /// Turned off, its pipe held.
    pub parked: bool,
    /// Its presentation failed (record it in [`Demotions`] first).
    pub failed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReconcileAction {
    /// Unplugged: release its pipe.
    Release(OutputId),
    /// Turned off: blank it and hold its pipe.
    Park(OutputId),
    /// Do not touch it.
    Keep(OutputId),
    Start { id: OutputId, step: ModeStep },
    Rebuild { id: OutputId, step: ModeStep },
}

/// The actions in the order to apply them: releases, then parks, then the rest, so freed
/// pipes are free when they are needed.
#[derive(Clone, Debug)]
pub struct ReconcilePlan {
    actions: [Option<ReconcileAction>; 2 * MAX_OUTPUTS],
    len: usize,
}

impl ReconcilePlan {
    pub fn actions(&self) -> impl Iterator<Item = ReconcileAction> + '_ {
        self.actions[..self.len].iter().flatten().copied()
    }

    fn push(&mut self, action: ReconcileAction) {
        if let Some(slot) = self.actions.get_mut(self.len) {
            *slot = Some(action);
            self.len += 1;
        }
    }
}

/// What to do after a hot-plug, a settings change or a failure. `live` (at most one per
/// connector, up to [`MAX_OUTPUTS`]) is what is driven now. An output whose monitor,
/// request and presentation are unchanged is kept, whatever happens to its neighbours.
pub fn reconcile_outputs(topology: &DisplayTopology, live: &[LiveOutput], demotions: &Demotions, working: &Working) -> ReconcilePlan {
    let mut plan = ReconcilePlan { actions: [None; 2 * MAX_OUTPUTS], len: 0 };
    let dark = topology.virtual_display().is_some_and(|v| v.panels == VirtualPanels::Off);
    for l in live.iter().filter(|l| dark || topology.get(l.id).is_none()) {
        plan.push(ReconcileAction::Release(l.id));
    }
    if dark {
        return plan;
    }
    for l in live.iter().filter(|l| !l.parked && topology.get(l.id).is_some() && !topology.setting(l.id).enabled) {
        plan.push(ReconcileAction::Park(l.id));
    }
    for d in topology.outputs() {
        let setting = topology.setting(d.id);
        if !setting.enabled {
            continue;
        }
        let step = || ModeLadder::new(d, setting.mode, working.get(d), demotions.below(d)).step();
        plan.push(match live.iter().find(|l| l.id.same_connector(&d.id)) {
            None => ReconcileAction::Start { id: d.id, step: step() },
            Some(l) if l.parked => ReconcileAction::Start { id: l.id, step: step() },
            Some(l) if l.fingerprint != d.fingerprint || l.failed => ReconcileAction::Rebuild { id: l.id, step: step() },
            Some(l) if l.requested == setting.mode => ReconcileAction::Keep(l.id),
            // A new request that names the mode already shown changes nothing.
            Some(l) => match step() {
                ModeStep::Set(m) if m == l.mode => ReconcileAction::Keep(l.id),
                step => ReconcileAction::Rebuild { id: l.id, step },
            },
        });
    }
    plan
}
