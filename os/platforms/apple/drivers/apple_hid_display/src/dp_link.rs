//! The life of one USB-C DisplayPort link, from the port controller's report to the port idle
//! again, as a host-tested state machine.
//!
//! [`DpPort`] takes the bring-up one [`Step`] at a time, so an unplug can arrive between any
//! two. A step counts as taken before its hardware call: one that fails half way is undone like
//! one that succeeded. Teardown runs in one fixed order (HPD low, DCP release, dpxbar,
//! crossbar, lanes, claim), and the port is [`PortState::Disconnected`] only once every undo has
//! succeeded; one that fails is tried again on the next [`DpPort::advance`].
//!
//! The hardware is behind [`DpPhyOps`], [`DpRouteOps`] and [`DcpPortOps`]. No ATC PHY or dpxbar
//! register is known yet, so this module names none.
//!
//! The order follows `docs/hw-specs/apple-m1-m6-hardware-paper.md` §8.3.
#![forbid(unsafe_code)]

use alloc::vec::Vec;

use crate::dp_route::DpRoute;
use crate::dptx::{ApPortCommand, PhyAction, PortModel, PortRequest, PortResponder};
use crate::epic::{IO_RETURN_BAD_ARGUMENT, IO_RETURN_SUCCESS, IO_RETURN_UNSUPPORTED};

/// Which way up the plug is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Orientation {
    Normal,
    Flipped,
}

/// The VESA DisplayPort alternate-mode pin assignments of a USB-C plug.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PinAssignment {
    C,
    D,
    E,
    F,
}

impl PinAssignment {
    /// DisplayPort main-link lanes; the two-lane assignments leave the other pairs to USB 3.
    pub const fn lanes(self) -> u8 {
        match self {
            Self::C | Self::E => 4,
            Self::D | Self::F => 2,
        }
    }
}

/// A port whose controller reports DisplayPort active.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AltMode {
    pub orientation: Orientation,
    pub pins: PinAssignment,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HwFault {
    Timeout,
    /// An access faulted.
    Bus,
    /// The block reads all ones: it is unpowered or gone.
    AllOnes,
    /// The block reads all zeros: it is held in reset or not there.
    AllZeros,
    /// The implementation has no evidence for this chip or PHY.
    UnknownChip,
}

/// The ATC PHY of one port.
///
/// `power_down` and `release_lanes` undo `configure` and `claim_lanes` from any point those
/// stopped at, and may run again after a failure.
pub trait DpPhyOps {
    /// Reads a status word that is neither all ones nor all zeros on a live PHY. Writes nothing,
    /// and fails with [`HwFault::UnknownChip`] on a PHY the implementation does not know.
    fn probe(&mut self) -> Result<u32, HwFault>;
    /// The fastest link-rate code the PHY offers.
    fn max_link_rate(&self) -> u8;
    /// Holds the port's power domain and stops USB 3 traffic on lanes `mode` takes over.
    fn claim_lanes(&mut self, mode: AltMode) -> Result<(), HwFault>;
    /// Applies the device tree's tunables, then the lane mode and orientation.
    fn configure(&mut self, mode: AltMode) -> Result<(), HwFault>;
    /// Does what the DCP asks for while it trains or drops the link.
    fn apply(&mut self, action: PhyAction) -> Result<(), HwFault>;
    fn power_down(&mut self) -> Result<(), HwFault>;
    /// Gives the lanes back to USB and drops the power domain.
    fn release_lanes(&mut self) -> Result<(), HwFault>;
}

/// The display crossbar and the port's dpxbar. A disconnect also clears a connect that failed
/// half way, and may run again after a failure.
pub trait DpRouteOps {
    fn connect_crossbar(&mut self, route: &DpRoute) -> Result<(), HwFault>;
    fn connect_dpxbar(&mut self, route: &DpRoute) -> Result<(), HwFault>;
    fn disconnect_dpxbar(&mut self, route: &DpRoute) -> Result<(), HwFault>;
    fn disconnect_crossbar(&mut self, route: &DpRoute) -> Result<(), HwFault>;
}

/// Identifies a posted command; its reply carries the same value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Correlation(pub u8);

/// The DCP's port service.
pub trait DcpPortOps {
    /// Queues `cmd` without waiting. The reply comes back through [`DpPort::dcp_reply`]; an
    /// error is the `IOReturn` of a queue that took nothing.
    fn post(&mut self, cmd: ApPortCommand) -> Result<Correlation, u32>;
}

pub trait DpHardware: DpPhyOps + DpRouteOps + DcpPortOps {}
impl<T: DpPhyOps + DpRouteOps + DcpPortOps> DpHardware for T {}

/// The bring-up, in order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Step {
    Probe,
    ClaimLanes,
    ConfigurePhy,
    ConnectCrossbar,
    ConnectDpxbar,
    /// Tells the DCP the route.
    ConnectDcp,
    RaiseHpd,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PortState {
    Disconnected,
    PortAttached,
    PhyConfigured,
    DcpHpdAsserted,
    LinkActive,
    Detaching,
}

/// Why a link came down other than by an unplug, or why its teardown was not clean.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DpFault {
    BringUp(Step, HwFault),
    /// PHY work the DCP asked for failed.
    Link(PhyAction, HwFault),
    /// The undo of this step failed; it is tried again.
    Teardown(Step, HwFault),
    /// The DCP refused a command, with this `IOReturn`.
    DcpRefused(u32),
    DcpTimeout,
    /// The DCP did not release the port in time, and the route was taken down regardless.
    ReleaseTimeout,
}

/// How long the DCP may take, in the clock [`DpPort::advance`] is given.
#[derive(Clone, Copy, Debug)]
pub struct DcpTimeouts {
    pub reply_us: u64,
    pub release_us: u64,
}

/// Whether to call [`DpPort::advance`] again at once.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Advance {
    Stepped,
    /// Nothing to do before the DCP answers, a deadline passes, or a failed undo is tried again.
    Waiting,
    /// Nothing to do before the next event.
    Idle,
}

#[derive(Clone, Copy, Debug)]
struct Pending {
    reply: Correlation,
    deadline: u64,
}

#[derive(Clone, Copy, Debug)]
enum Phase {
    Disconnected,
    Attaching { mode: AltMode, next: Step },
    /// `ConnectTo` is posted; HPD waits for its reply.
    Connecting(Pending),
    /// HPD is high, `hpd` until the DCP acknowledged it.
    Up { hpd: Option<Pending>, trained: bool },
    LowerHpd { deadline: Option<u64> },
    AwaitRelease { deadline: u64 },
    Undo,
}

/// One Type-C port and its route.
#[derive(Debug)]
pub struct DpPort {
    route: DpRoute,
    timeouts: DcpTimeouts,
    phase: Phase,
    /// The last step begun and not undone.
    taken: Option<Step>,
    seen: Option<AltMode>,
    /// `seen` has not been tried yet. A failed attach waits for a new report.
    fresh: bool,
    responder: PortResponder,
    fault: Option<DpFault>,
}

/// What the DCP is told while no lane is up.
fn idle_responder() -> PortResponder {
    PortResponder::new(PortModel { max_link_rate: 0, max_lanes: 0, ..PortModel::default() })
}

impl DpPort {
    pub fn new(route: DpRoute, timeouts: DcpTimeouts) -> Self {
        Self { route, timeouts, phase: Phase::Disconnected, taken: None, seen: None, fresh: false, responder: idle_responder(), fault: None }
    }

    pub fn state(&self) -> PortState {
        match self.phase {
            Phase::Disconnected => PortState::Disconnected,
            Phase::Attaching { next, .. } if next <= Step::ConfigurePhy => PortState::PortAttached,
            Phase::Attaching { .. } | Phase::Connecting(_) => PortState::PhyConfigured,
            Phase::Up { trained: false, .. } => PortState::DcpHpdAsserted,
            Phase::Up { trained: true, .. } => PortState::LinkActive,
            Phase::LowerHpd { .. } | Phase::AwaitRelease { .. } | Phase::Undo => PortState::Detaching,
        }
    }

    /// The first fault since the last attach began.
    pub fn fault(&self) -> Option<DpFault> {
        self.fault
    }

    /// The link as the DCP configured it.
    pub fn link(&self) -> &PortModel {
        &self.responder.model
    }

    /// The port controller's latest reading: None when DisplayPort is not active or the read
    /// failed. A changed plug takes the link down before the new one is brought up.
    pub fn port_report(&mut self, report: Option<AltMode>) {
        if report == self.seen {
            return;
        }
        self.seen = report;
        self.fresh = report.is_some();
        match self.phase {
            Phase::Disconnected => self.try_attach(),
            _ => self.detach(None),
        }
    }

    /// Takes at most one step. `now` is a monotonic clock in microseconds.
    pub fn advance(&mut self, hw: &mut impl DpHardware, now: u64) -> Advance {
        match self.phase {
            Phase::Disconnected => Advance::Idle,
            Phase::Attaching { mode, next } => {
                self.taken = Some(next);
                if let Err(fault) = self.take(hw, mode, next, now) {
                    self.detach(Some(fault));
                }
                Advance::Stepped
            }
            Phase::Connecting(p) | Phase::Up { hpd: Some(p), .. } => {
                if now < p.deadline {
                    return Advance::Waiting;
                }
                self.detach(Some(DpFault::DcpTimeout));
                Advance::Stepped
            }
            Phase::Up { hpd: None, .. } => Advance::Idle,
            Phase::LowerHpd { deadline } => self.lower_hpd(hw, deadline.unwrap_or(now.saturating_add(self.timeouts.release_us)), now),
            Phase::AwaitRelease { deadline } => {
                if now < deadline {
                    return Advance::Waiting;
                }
                self.fault.get_or_insert(DpFault::ReleaseTimeout);
                self.phase = Phase::Undo;
                Advance::Stepped
            }
            Phase::Undo => self.undo(hw),
        }
    }

    /// The DCP's reply to a posted command. A reply nothing waits for is ignored.
    pub fn dcp_reply(&mut self, reply: Correlation, status: u32) {
        let mode = self.seen;
        match &mut self.phase {
            Phase::Connecting(p) if p.reply == reply => {
                // Connecting lasts only while `seen` is the plug being attached.
                if let (IO_RETURN_SUCCESS, Some(mode)) = (status, mode) {
                    self.phase = Phase::Attaching { mode, next: Step::RaiseHpd };
                    return;
                }
            }
            Phase::Up { hpd, .. } if hpd.is_some_and(|p| p.reply == reply) => {
                if status == IO_RETURN_SUCCESS {
                    *hpd = None;
                    return;
                }
            }
            _ => return,
        }
        self.detach(Some(DpFault::DcpRefused(status)));
    }

    /// The DCP let go of the port. Counts only after HPD went low; returns whether it did.
    pub fn dcp_released(&mut self) -> bool {
        let waiting = matches!(self.phase, Phase::AwaitRelease { .. });
        if waiting {
            self.phase = Phase::Undo;
        }
        waiting
    }

    /// Answers a request of the DCP: the response payload, or the `IOReturn` to fail it with.
    /// PHY work is done before it is acknowledged, and a failure takes the link down.
    pub fn dcp_request(&mut self, hw: &mut impl DpHardware, group: u16, cmd: u32, input: &[u8]) -> Result<Vec<u8>, u32> {
        let answer = self.responder.answer(group, cmd, input)?;
        if let Some(action) = answer.action {
            self.phy_action(hw, action)?;
        }
        let m = self.responder.model;
        let link_up = m.active && m.link_rate != 0 && m.lanes != 0;
        if let Phase::Up { trained, .. } = &mut self.phase {
            match answer.request {
                PortRequest::WillChangeLinkConfiguration => *trained = false,
                PortRequest::DidChangeLinkConfiguration => *trained = link_up,
                _ => *trained &= link_up,
            }
        }
        Ok(answer.payload)
    }

    fn phy_action(&mut self, hw: &mut impl DpHardware, action: PhyAction) -> Result<(), u32> {
        let raises = !matches!(action, PhyAction::Deactivate | PhyAction::SetLinkRate(0) | PhyAction::SetLanes(0) | PhyAction::SetDownspread(false));
        let routed = self.taken >= Some(Step::ConnectDcp) && self.state() != PortState::Detaching;
        if raises && !routed {
            return Err(IO_RETURN_UNSUPPORTED);
        }
        if matches!(action, PhyAction::SetLinkRate(rate) if rate > self.responder.model.max_link_rate) {
            return Err(IO_RETURN_BAD_ARGUMENT);
        }
        // Before the PHY is configured and after it is powered down, everything is off already.
        if self.taken >= Some(Step::ConfigurePhy) {
            if let Err(fault) = hw.apply(action) {
                self.detach(Some(DpFault::Link(action, fault)));
                return Err(IO_RETURN_UNSUPPORTED);
            }
        }
        self.responder.commit(action);
        Ok(())
    }

    fn try_attach(&mut self) {
        let Some(mode) = self.seen.filter(|_| self.fresh) else { return };
        self.fresh = false;
        self.fault = None;
        self.phase = Phase::Attaching { mode, next: Step::Probe };
    }

    fn take(&mut self, hw: &mut impl DpHardware, mode: AltMode, step: Step, now: u64) -> Result<(), DpFault> {
        let failed = |fault| DpFault::BringUp(step, fault);
        let deadline = now.saturating_add(self.timeouts.reply_us);
        let next = match step {
            Step::Probe => {
                match hw.probe().map_err(failed)? {
                    0 => return Err(failed(HwFault::AllZeros)),
                    u32::MAX => return Err(failed(HwFault::AllOnes)),
                    _ => Step::ClaimLanes,
                }
            }
            Step::ClaimLanes => {
                hw.claim_lanes(mode).map_err(failed)?;
                Step::ConfigurePhy
            }
            Step::ConfigurePhy => {
                hw.configure(mode).map_err(failed)?;
                self.responder.model.max_lanes = mode.pins.lanes();
                self.responder.model.max_link_rate = hw.max_link_rate();
                Step::ConnectCrossbar
            }
            Step::ConnectCrossbar => {
                hw.connect_crossbar(&self.route).map_err(failed)?;
                Step::ConnectDpxbar
            }
            Step::ConnectDpxbar => {
                hw.connect_dpxbar(&self.route).map_err(failed)?;
                Step::ConnectDcp
            }
            Step::ConnectDcp => {
                let reply = hw.post(ApPortCommand::ConnectTo(self.route.attributes())).map_err(DpFault::DcpRefused)?;
                self.phase = Phase::Connecting(Pending { reply, deadline });
                return Ok(());
            }
            Step::RaiseHpd => {
                let reply = hw.post(ApPortCommand::HotPlugDetectChange(true)).map_err(DpFault::DcpRefused)?;
                self.phase = Phase::Up { hpd: Some(Pending { reply, deadline }), trained: false };
                return Ok(());
            }
        };
        self.phase = Phase::Attaching { mode, next };
        Ok(())
    }

    /// Starts the teardown, or adds `fault` to one that is running.
    fn detach(&mut self, fault: Option<DpFault>) {
        self.fault = self.fault.or(fault);
        if self.state() != PortState::Detaching {
            self.phase = Phase::LowerHpd { deadline: None };
        }
    }

    /// Tells the DCP the sink is gone, whatever step the bring-up had reached.
    fn lower_hpd(&mut self, hw: &mut impl DpHardware, deadline: u64, now: u64) -> Advance {
        let posted = hw.post(ApPortCommand::HotPlugDetectChange(false));
        if let Err(status) = posted {
            self.fault.get_or_insert(DpFault::DcpRefused(status));
            if now < deadline {
                self.phase = Phase::LowerHpd { deadline: Some(deadline) };
                return Advance::Waiting;
            }
        }
        // The DCP holds the port once it saw HPD or activated the PHY.
        let held = self.taken == Some(Step::RaiseHpd) || self.responder.model.active;
        self.phase = if held { Phase::AwaitRelease { deadline } } else { Phase::Undo };
        Advance::Stepped
    }

    fn undo(&mut self, hw: &mut impl DpHardware) -> Advance {
        let Some(step) = self.taken else {
            self.phase = Phase::Disconnected;
            self.responder = idle_responder();
            self.try_attach();
            return if self.state() == PortState::Disconnected { Advance::Idle } else { Advance::Stepped };
        };
        let (undone, before) = match step {
            Step::RaiseHpd => (Ok(()), Some(Step::ConnectDcp)),
            Step::ConnectDcp => (Ok(()), Some(Step::ConnectDpxbar)),
            Step::ConnectDpxbar => (hw.disconnect_dpxbar(&self.route), Some(Step::ConnectCrossbar)),
            Step::ConnectCrossbar => (hw.disconnect_crossbar(&self.route), Some(Step::ConfigurePhy)),
            Step::ConfigurePhy => (hw.power_down(), Some(Step::ClaimLanes)),
            Step::ClaimLanes => (hw.release_lanes(), Some(Step::Probe)),
            Step::Probe => (Ok(()), None),
        };
        if let Err(fault) = undone {
            self.fault.get_or_insert(DpFault::Teardown(step, fault));
            return Advance::Waiting;
        }
        self.taken = before;
        Advance::Stepped
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dp_route::NodeId;
    use crate::dptx::{GROUP_PORT, LINK_RATE_HBR2, LINK_RATE_HBR3};

    const ROUTE: DpRoute = DpRoute { dcp: NodeId(1), dpxbar: NodeId(2), phy: NodeId(3), source: 1, output: 3 };
    const MODE: AltMode = AltMode { orientation: Orientation::Normal, pins: PinAssignment::C };
    const TIMEOUTS: DcpTimeouts = DcpTimeouts { reply_us: 100, release_us: 1000 };
    const DEAD: u32 = 0xe000_0001;
    /// Hardware calls of a complete bring-up and of a complete teardown.
    const UP: [&str; 7] = ["probe", "claim", "configure", "+crossbar", "+dpxbar", "connect", "hpd=1"];
    const DOWN: [&str; 5] = ["hpd=0", "-dpxbar", "-crossbar", "power_down", "release"];

    /// Hardware that logs its calls and fails the ones named in `fail`.
    struct Rig {
        log: Vec<&'static str>,
        fail: Option<(&'static str, HwFault)>,
        status: u32,
        max_rate: u8,
        posted: u8,
    }

    impl Rig {
        fn new() -> Self {
            Self { log: Vec::new(), fail: None, status: 0x400, max_rate: LINK_RATE_HBR3, posted: 0 }
        }

        fn failing(call: &'static str, fault: HwFault) -> Self {
            Self { fail: Some((call, fault)), ..Self::new() }
        }

        fn call(&mut self, name: &'static str) -> Result<(), HwFault> {
            self.log.push(name);
            match self.fail {
                Some((n, fault)) if n == name => Err(fault),
                _ => Ok(()),
            }
        }

        fn last(&self) -> Correlation {
            Correlation(self.posted)
        }
    }

    impl DpPhyOps for Rig {
        fn probe(&mut self) -> Result<u32, HwFault> {
            self.call("probe").map(|()| self.status)
        }
        fn max_link_rate(&self) -> u8 {
            self.max_rate
        }
        fn claim_lanes(&mut self, _: AltMode) -> Result<(), HwFault> {
            self.call("claim")
        }
        fn configure(&mut self, _: AltMode) -> Result<(), HwFault> {
            self.call("configure")
        }
        fn apply(&mut self, _: PhyAction) -> Result<(), HwFault> {
            self.call("apply")
        }
        fn power_down(&mut self) -> Result<(), HwFault> {
            self.call("power_down")
        }
        fn release_lanes(&mut self) -> Result<(), HwFault> {
            self.call("release")
        }
    }

    impl DpRouteOps for Rig {
        fn connect_crossbar(&mut self, _: &DpRoute) -> Result<(), HwFault> {
            self.call("+crossbar")
        }
        fn connect_dpxbar(&mut self, _: &DpRoute) -> Result<(), HwFault> {
            self.call("+dpxbar")
        }
        fn disconnect_dpxbar(&mut self, _: &DpRoute) -> Result<(), HwFault> {
            self.call("-dpxbar")
        }
        fn disconnect_crossbar(&mut self, _: &DpRoute) -> Result<(), HwFault> {
            self.call("-crossbar")
        }
    }

    impl DcpPortOps for Rig {
        fn post(&mut self, cmd: ApPortCommand) -> Result<Correlation, u32> {
            let name = match cmd {
                ApPortCommand::ConnectTo(a) => {
                    assert_eq!(a, ROUTE.attributes());
                    "connect"
                }
                ApPortCommand::HotPlugDetectChange(true) => "hpd=1",
                ApPortCommand::HotPlugDetectChange(false) => "hpd=0",
                other => panic!("unexpected {}", other.name()),
            };
            self.call(name).map_err(|_| DEAD)?;
            self.posted += 1;
            Ok(self.last())
        }
    }

    fn attached() -> DpPort {
        let mut p = DpPort::new(ROUTE, TIMEOUTS);
        p.port_report(Some(MODE));
        p
    }

    /// Acknowledges the posted command the port waits for, if any.
    fn ack(p: &mut DpPort, hw: &Rig) {
        if matches!(p.phase, Phase::Connecting(_) | Phase::Up { hpd: Some(_), .. }) {
            p.dcp_reply(hw.last(), IO_RETURN_SUCCESS);
        }
    }

    /// Takes `steps` bring-up steps with a DCP that answers at once.
    fn step(p: &mut DpPort, hw: &mut Rig, steps: usize) {
        for _ in 0..steps {
            assert_eq!(p.advance(hw, 0), Advance::Stepped);
            ack(p, hw);
        }
    }

    /// Runs the teardown with a DCP that releases as soon as it is waited for.
    fn tear_down(p: &mut DpPort, hw: &mut Rig) {
        assert_eq!(p.state(), PortState::Detaching);
        for _ in 0..20 {
            p.dcp_released();
            if p.advance(hw, 0) == Advance::Idle {
                return;
            }
        }
        panic!("stuck in {:?} after {:?}", p.phase, hw.log);
    }

    fn request(p: &mut DpPort, hw: &mut Rig, r: PortRequest, arg: u8) -> Result<Vec<u8>, u32> {
        let mut input = alloc::vec![0u8; r.payload_len()];
        if input.len() > 0x10 {
            input[0x10] = arg;
        }
        p.dcp_request(hw, GROUP_PORT, r as u32, &input)
    }

    fn train(p: &mut DpPort, hw: &mut Rig) {
        for (r, arg) in [
            (PortRequest::Activate, 0),
            (PortRequest::WillChangeLinkConfiguration, 0),
            (PortRequest::SetLinkRate, LINK_RATE_HBR2),
            (PortRequest::SetActiveLaneCount, 4),
        ] {
            request(p, hw, r, arg).unwrap();
            assert_eq!(p.state(), PortState::DcpHpdAsserted, "{}", r.name());
        }
        request(p, hw, PortRequest::DidChangeLinkConfiguration, 0).unwrap();
    }

    fn active() -> (DpPort, Rig) {
        let (mut p, mut hw) = (attached(), Rig::new());
        step(&mut p, &mut hw, UP.len());
        train(&mut p, &mut hw);
        assert_eq!(p.state(), PortState::LinkActive);
        hw.log.clear();
        (p, hw)
    }

    /// The undo calls due after the first `done` bring-up calls were made.
    fn undo_of(done: usize) -> Vec<&'static str> {
        let due = [true, done >= 5, done >= 4, done >= 3, done >= 2];
        DOWN.iter().zip(due).filter(|(_, due)| *due).map(|(c, _)| *c).collect()
    }

    #[test]
    fn attach_and_detach_run_in_order() {
        let (mut p, mut hw) = (attached(), Rig::new());
        use PortState::*;
        let states = [PortAttached, PortAttached, PhyConfigured, PhyConfigured, PhyConfigured, PhyConfigured, DcpHpdAsserted];
        assert_eq!(p.state(), PortAttached);
        for (i, state) in states.into_iter().enumerate() {
            step(&mut p, &mut hw, 1);
            assert_eq!((p.state(), &hw.log[..]), (state, &UP[..=i]));
        }
        assert_eq!(p.advance(&mut hw, 0), Advance::Idle);
        train(&mut p, &mut hw);
        assert_eq!((p.state(), p.link().link_rate, p.link().lanes), (LinkActive, LINK_RATE_HBR2, 4));

        hw.log.clear();
        p.port_report(None);
        assert!(!p.dcp_released(), "a release before HPD is low does not count");
        assert_eq!(p.advance(&mut hw, 0), Advance::Stepped);
        assert_eq!(p.advance(&mut hw, 999), Advance::Waiting);
        assert_eq!(hw.log, ["hpd=0"], "the route stays until the DCP releases it");
        assert!(p.dcp_released());
        tear_down(&mut p, &mut hw);
        assert_eq!((p.state(), p.fault(), &hw.log[..]), (Disconnected, None, &DOWN[..]));
        assert_eq!((p.link().active, p.link().max_lanes), (false, 0));
    }

    #[test]
    fn hpd_waits_for_the_route_to_be_accepted() {
        let (mut p, mut hw) = (attached(), Rig::new());
        step(&mut p, &mut hw, 5);
        p.advance(&mut hw, 0);
        assert_eq!(p.advance(&mut hw, 99), Advance::Waiting);
        p.dcp_reply(Correlation(77), IO_RETURN_SUCCESS);
        assert_eq!(p.advance(&mut hw, 99), Advance::Waiting, "a stale reply is ignored");
        assert_eq!(hw.log, UP[..6]);
        p.advance(&mut hw, 100);
        tear_down(&mut p, &mut hw);
        assert_eq!((p.fault(), &hw.log[6..]), (Some(DpFault::DcpTimeout), &DOWN[..]));
    }

    #[test]
    fn unplug_after_every_step_undoes_exactly_what_was_done() {
        for done in 0..=UP.len() {
            let (mut p, mut hw) = (attached(), Rig::new());
            step(&mut p, &mut hw, done);
            hw.log.clear();
            p.port_report(None);
            tear_down(&mut p, &mut hw);
            assert_eq!((p.state(), p.fault()), (PortState::Disconnected, None), "after {done}");
            assert_eq!(hw.log, undo_of(done), "after {done}");
        }
        // With a command still unanswered, whose reply then comes late.
        for done in [6, 7] {
            let (mut p, mut hw) = (attached(), Rig::new());
            step(&mut p, &mut hw, done - 1);
            p.advance(&mut hw, 0);
            let late = hw.last();
            hw.log.clear();
            p.port_report(None);
            p.dcp_reply(late, IO_RETURN_SUCCESS);
            tear_down(&mut p, &mut hw);
            assert_eq!((p.state(), &hw.log[..]), (PortState::Disconnected, &DOWN[..]), "unanswered {done}");
        }
    }

    #[test]
    fn every_failing_bring_up_step_is_undone_and_told_to_the_dcp() {
        for (i, call) in UP.into_iter().enumerate() {
            for fault in [HwFault::Timeout, HwFault::Bus, HwFault::AllOnes, HwFault::AllZeros, HwFault::UnknownChip] {
                let (mut p, mut hw) = (attached(), Rig::failing(call, fault));
                step(&mut p, &mut hw, i + 1);
                tear_down(&mut p, &mut hw);
                let steps = [Step::Probe, Step::ClaimLanes, Step::ConfigurePhy, Step::ConnectCrossbar, Step::ConnectDpxbar];
                let want = steps.get(i).map_or(DpFault::DcpRefused(DEAD), |&s| DpFault::BringUp(s, fault));
                assert_eq!((p.state(), p.fault()), (PortState::Disconnected, Some(want)), "{call}");
                assert_eq!(hw.log[i + 1..], undo_of(i + 1), "{call}: the failed step is undone too");

                // The same plug is not tried again; a new one is.
                p.port_report(Some(MODE));
                assert_eq!((p.state(), p.advance(&mut hw, 0)), (PortState::Disconnected, Advance::Idle));
                p.port_report(None);
                p.port_report(Some(MODE));
                assert_eq!((p.state(), p.fault()), (PortState::PortAttached, None));
            }
        }
    }

    #[test]
    fn a_phy_that_reads_blank_is_never_written() {
        for (status, fault) in [(0, HwFault::AllZeros), (u32::MAX, HwFault::AllOnes)] {
            let (mut p, mut hw) = (attached(), Rig { status, ..Rig::new() });
            step(&mut p, &mut hw, 1);
            tear_down(&mut p, &mut hw);
            assert_eq!((p.fault(), &hw.log[..]), (Some(DpFault::BringUp(Step::Probe, fault)), &["probe", "hpd=0"][..]));
        }
    }

    #[test]
    fn a_refused_dcp_command_takes_the_link_down() {
        for posted in [6, 7] {
            let (mut p, mut hw) = (attached(), Rig::new());
            step(&mut p, &mut hw, posted - 1);
            p.advance(&mut hw, 0);
            p.dcp_reply(hw.last(), IO_RETURN_BAD_ARGUMENT);
            tear_down(&mut p, &mut hw);
            assert_eq!(p.fault(), Some(DpFault::DcpRefused(IO_RETURN_BAD_ARGUMENT)));
            assert_eq!(hw.log[posted..], DOWN);
        }
    }

    #[test]
    fn failed_link_work_fails_the_request_and_takes_the_link_down() {
        let (mut p, mut hw) = active();
        hw.fail = Some(("apply", HwFault::Timeout));
        assert_eq!(request(&mut p, &mut hw, PortRequest::SetLinkRate, LINK_RATE_HBR3), Err(IO_RETURN_UNSUPPORTED));
        assert_eq!(p.link().link_rate, LINK_RATE_HBR2, "a failed change is not recorded");
        assert_eq!(p.fault(), Some(DpFault::Link(PhyAction::SetLinkRate(LINK_RATE_HBR3), HwFault::Timeout)));
        hw.fail = None;
        hw.log.clear();
        assert_eq!(request(&mut p, &mut hw, PortRequest::Activate, 0), Err(IO_RETURN_UNSUPPORTED), "nothing starts while detaching");
        assert!(hw.log.is_empty());
        assert!(request(&mut p, &mut hw, PortRequest::SetActiveLaneCount, 0).is_ok(), "the DCP may still turn lanes off");
        assert_eq!(hw.log, ["apply"]);
        hw.log.clear();
        tear_down(&mut p, &mut hw);
        assert_eq!(hw.log, DOWN);
    }

    #[test]
    fn requests_are_limited_to_what_is_connected() {
        let (mut p, mut hw) = (DpPort::new(ROUTE, TIMEOUTS), Rig::new());
        assert_eq!(request(&mut p, &mut hw, PortRequest::Activate, 0), Err(IO_RETURN_UNSUPPORTED));
        assert!(request(&mut p, &mut hw, PortRequest::Deactivate, 0).is_ok());
        assert!(hw.log.is_empty(), "an idle port touches no hardware");

        hw.max_rate = LINK_RATE_HBR2;
        p.port_report(Some(AltMode { pins: PinAssignment::D, ..MODE }));
        step(&mut p, &mut hw, 5);
        assert_eq!(request(&mut p, &mut hw, PortRequest::Activate, 0), Err(IO_RETURN_UNSUPPORTED), "the DCP has no route yet");
        step(&mut p, &mut hw, 2);
        assert_eq!(request(&mut p, &mut hw, PortRequest::GetMaxLaneCount, 0).unwrap()[0x10], 2);
        assert_eq!(request(&mut p, &mut hw, PortRequest::SetActiveLaneCount, 4), Err(IO_RETURN_BAD_ARGUMENT));
        assert_eq!(request(&mut p, &mut hw, PortRequest::SetLinkRate, LINK_RATE_HBR3), Err(IO_RETURN_BAD_ARGUMENT));
        assert_eq!((p.state(), p.fault()), (PortState::DcpHpdAsserted, None));
    }

    #[test]
    fn link_active_follows_the_dcp() {
        let (mut p, mut hw) = active();
        request(&mut p, &mut hw, PortRequest::WillChangeLinkConfiguration, 0).unwrap();
        assert_eq!(p.state(), PortState::DcpHpdAsserted);
        request(&mut p, &mut hw, PortRequest::DidChangeLinkConfiguration, 0).unwrap();
        assert_eq!(p.state(), PortState::LinkActive);
        request(&mut p, &mut hw, PortRequest::Deactivate, 0).unwrap();
        assert_eq!(p.state(), PortState::DcpHpdAsserted);
        request(&mut p, &mut hw, PortRequest::DidChangeLinkConfiguration, 0).unwrap();
        assert_eq!(p.state(), PortState::DcpHpdAsserted, "no link on an inactive PHY");
    }

    #[test]
    fn a_dcp_that_never_releases_is_given_up_on() {
        let (mut p, mut hw) = active();
        p.port_report(None);
        assert_eq!(p.advance(&mut hw, 5), Advance::Stepped);
        assert_eq!(p.advance(&mut hw, 1004), Advance::Waiting);
        assert_eq!(p.advance(&mut hw, 1005), Advance::Stepped);
        tear_down(&mut p, &mut hw);
        assert_eq!((p.fault(), &hw.log[..]), (Some(DpFault::ReleaseTimeout), &DOWN[..]));

        // Nor can a full mailbox hold the port for ever.
        let (mut p, mut hw) = active();
        hw.fail = Some(("hpd=0", HwFault::Bus));
        p.port_report(None);
        assert_eq!(p.advance(&mut hw, 0), Advance::Waiting);
        assert_eq!(p.advance(&mut hw, 999), Advance::Waiting);
        assert_eq!(p.advance(&mut hw, 1000), Advance::Stepped);
        tear_down(&mut p, &mut hw);
        assert_eq!((p.state(), p.fault()), (PortState::Disconnected, Some(DpFault::DcpRefused(DEAD))));
        assert_eq!(hw.log[3..], DOWN[1..]);
    }

    #[test]
    fn a_failed_undo_keeps_the_port_busy_until_it_succeeds() {
        for (call, step) in [
            ("-dpxbar", Step::ConnectDpxbar),
            ("-crossbar", Step::ConnectCrossbar),
            ("power_down", Step::ConfigurePhy),
            ("release", Step::ClaimLanes),
        ] {
            let (mut p, mut hw) = active();
            hw.fail = Some((call, HwFault::Timeout));
            p.port_report(None);
            p.advance(&mut hw, 0);
            p.dcp_released();
            while p.advance(&mut hw, 0) == Advance::Stepped {}
            p.port_report(Some(MODE));
            assert_eq!(p.advance(&mut hw, 0), Advance::Waiting);
            assert_eq!((p.state(), p.fault()), (PortState::Detaching, Some(DpFault::Teardown(step, HwFault::Timeout))));
            assert_eq!(hw.log.last(), Some(&call), "later undos wait for this one");

            // Once it works, the plug that came back meanwhile is attached.
            hw.fail = None;
            while p.state() == PortState::Detaching {
                assert_eq!(p.advance(&mut hw, 0), Advance::Stepped);
            }
            assert_eq!((p.state(), p.fault(), hw.log.last()), (PortState::PortAttached, None, Some(&"release")));
        }
    }

    #[test]
    fn a_flipped_plug_is_a_detach_and_a_new_attach() {
        let (mut p, mut hw) = active();
        p.port_report(Some(MODE));
        assert_eq!(p.state(), PortState::LinkActive, "the same report changes nothing");
        p.port_report(Some(AltMode { orientation: Orientation::Flipped, ..MODE }));
        assert_eq!(p.state(), PortState::Detaching);
        p.advance(&mut hw, 0);
        assert!(p.dcp_released());
        while p.state() == PortState::Detaching {
            p.advance(&mut hw, 0);
        }
        assert_eq!((p.state(), &hw.log[..]), (PortState::PortAttached, &DOWN[..]));
        step(&mut p, &mut hw, UP.len());
        assert_eq!((p.state(), &hw.log[5..]), (PortState::DcpHpdAsserted, &UP[..]));
    }
}
