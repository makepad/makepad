//! The connection manager: it owns the routers and tunnels of one domain (CMG 3, 5 and 6).

use alloc::collections::{BTreeSet, VecDeque};
use alloc::vec::Vec;

use crate::control::{Control, ControlError, ControlStats, ControlTransport, RouterEvent, Target};
use crate::control::{TransportError, READY_US};
use crate::regs::{adapter, capability, dp, lane, operation, path, pcie, port, usb3, Field};
use crate::topology::{configure, enumerate, read_uuid, AdapterKind, Router, SkipReason, Skipped};
use crate::topology::{Uuid, Version};
use crate::tunnel::{display_mode, Bandwidth, Buffers, End, Fabric, Hop, Path, Traffic, Tunnel};
use crate::tunnel::{TunnelId, TunnelKind, TunnelState, MIN_BULK_MBPS};
use crate::wire::{event, Route};

/// USB3 adapters need this long between two tunnels (CMG 5.5.1).
const USB3_SETTLE_US: u64 = 500_000;
/// Wait for a closed path to drain. The specification sets no limit.
const DRAIN_US: u64 = 100_000;
/// A path entry may be reused this long after it drained (CMG 5.2.2).
const REUSE_US: u64 = 2;
/// The DP OUT adapter answers its handshake within 5 ms (CMG 5.4.3.1).
const DP_HANDSHAKE_US: u64 = 50_000;
/// Time a downstream port reset is held (USB4 6.9).
const PORT_RESET_US: u64 = 10_000;

/// A request that was turned down. No tunnel changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// No one approved PCIe for this router.
    PcieNotApproved(Uuid),
    /// The router was configured before its approval, and PCIe stays off until it is connected
    /// again: see [`Domain::reset_port`].
    PcieNeedsReconnect(Uuid),
    /// The router at the route is not the one that was discovered there.
    IdentityChanged,
    NoRouter(Route),
    NoAdapter(End),
    /// The router lacks an adapter or buffers for the protocol.
    NotSupported(Route),
    AdapterBusy(End),
    /// USB3 and PCIe go link by link, and the router above has no tunnel of its own.
    ParentNotTunnelled(Route),
    /// Below the least bandwidth of a path, or above what the adapters can do.
    InvalidBandwidth,
    /// The link that leaves the router by this lane adapter has too little left, in Mb/s.
    Bandwidth { link: End, needed: u32, available: u32 },
    Buffers(Route),
    HopIds,
    LinkDown(End),
    /// The second lane is neither bonded nor disabled.
    LanesNotBonded(End),
    /// A path entry is in use by something this domain did not set up.
    HopOccupied(End),
    NoDisplay,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Refused(Refusal),
    /// The host router did not join, so there is no domain.
    HostRouter(SkipReason),
    Control(ControlError),
}

impl From<Refusal> for Error {
    fn from(refusal: Refusal) -> Self {
        Error::Refused(refusal)
    }
}

impl From<ControlError> for Error {
    fn from(error: ControlError) -> Self {
        Error::Control(error)
    }
}

impl From<TransportError> for Error {
    fn from(error: TransportError) -> Self {
        Error::Control(error.into())
    }
}

/// What a removal took with it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Detached {
    pub routers: Vec<Route>,
    /// Tunnels that are gone.
    pub closed: Vec<TunnelId>,
    /// Tunnels a live router did not let go of. [`Domain::close`] tries again.
    pub wedged: Vec<TunnelId>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Change {
    Attached { routers: Vec<Route>, skipped: Vec<Skipped> },
    /// A router was swapped before its removal was handled.
    Replaced { gone: Detached, routers: Vec<Route>, skipped: Vec<Skipped> },
    Detached(Detached),
    DisplayPlugged(End),
    DisplayUnplugged(End, Detached),
    /// Any other report of a router: a [`event`] code and its detail.
    Notice { route: Route, code: u8, info: u8 },
    /// A repeated or meaningless event.
    Ignored,
}

/// A link's bandwidth, seen from the router above it, in Mb/s.
fn link_capacity(state: u32) -> Option<Bandwidth> {
    const LANES_1: u32 = 0b0001;
    const LANES_2: u32 = 0b0010;
    const THREE_OUT: u32 = 0b0100;
    const THREE_IN: u32 = 0b1000;
    let (down, up) = match (lane::SPEED.get(state), lane::WIDTH.get(state)) {
        (0b1000, LANES_1) => (10_000, 10_000),
        (0b1000, LANES_2) | (0b0100, LANES_1) => (20_000, 20_000),
        (0b0100, LANES_2) => (40_000, 40_000),
        (0b0010, LANES_2) => (80_000, 80_000),
        (0b0010, THREE_OUT) => (120_000, 40_000),
        (0b0010, THREE_IN) => (40_000, 120_000),
        _ => return None,
    };
    // A tenth stays free for link overhead and the DisplayPort AUX paths (CMG 6.1.2.3).
    Some(Bandwidth { down: down / 10 * 9, up: up / 10 * 9 })
}

pub struct Domain<T> {
    control: Control<T>,
    routers: Vec<Router>,
    skipped: Vec<Skipped>,
    tunnels: Vec<Tunnel>,
    next_id: u32,
    pcie_approved: BTreeSet<Uuid>,
    usb3_closed_at: Option<u64>,
}

impl<T: ControlTransport> Domain<T> {
    /// An empty domain. Approve PCIe devices known in advance, then [`Domain::discover`].
    pub fn new(transport: T) -> Self {
        Domain {
            control: Control::new(transport),
            routers: Vec::new(),
            skipped: Vec::new(),
            tunnels: Vec::new(),
            next_id: 1,
            pcie_approved: BTreeSet::new(),
            usb3_closed_at: None,
        }
    }

    pub fn transport(&mut self) -> &mut T {
        self.control.transport()
    }

    pub fn control_stats(&self) -> ControlStats {
        self.control.stats()
    }

    pub fn routers(&self) -> &[Router] {
        &self.routers
    }

    pub fn router(&self, route: Route) -> Option<&Router> {
        self.routers.iter().find(|router| router.route == route)
    }

    /// Connected routers that were left out, and why.
    pub fn skipped(&self) -> &[Skipped] {
        &self.skipped
    }

    pub fn tunnels(&self) -> &[Tunnel] {
        &self.tunnels
    }

    pub fn tunnel(&self, id: TunnelId) -> Option<&Tunnel> {
        self.tunnels.iter().find(|tunnel| tunnel.id == id)
    }

    fn fabric(&self) -> Fabric<'_> {
        Fabric { routers: &self.routers, tunnels: &self.tunnels }
    }

    /// Enumerates the host router and everything behind it. A device that fails is skipped and its
    /// port stays locked. The host router must come fresh from a reset: paths left by firmware
    /// would be unaccounted for.
    pub fn discover(&mut self) -> Result<(), Error> {
        if !self.routers.is_empty() {
            return Ok(());
        }
        let host = enumerate(&mut self.control, Route::HOST, |_| false).map_err(Error::HostRouter)?;
        let ports: Vec<u8> = host.downstream_ports().map(|port| port.lane0).collect();
        self.routers.push(host);
        for port in ports {
            self.attach(Route::HOST, port);
        }
        Ok(())
    }

    /// Joins the routers behind one port, nearest first.
    fn attach(&mut self, parent: Route, port: u8) -> (Vec<Route>, Vec<Skipped>) {
        let (mut routers, mut skipped) = (Vec::new(), Vec::new());
        let mut waiting = VecDeque::from([(parent, port)]);
        while let Some((parent, port)) = waiting.pop_front() {
            self.skipped.retain(|skip| (skip.parent, skip.port) != (parent, port));
            match self.attach_one(parent, port) {
                Ok(None) => {}
                Ok(Some(router)) => {
                    waiting.extend(router.downstream_ports().map(|port| (router.route, port.lane0)));
                    routers.push(router.route);
                    self.routers.push(router);
                }
                Err(reason) => skipped.push(Skipped { parent, port, reason }),
            }
        }
        self.skipped.extend(&skipped);
        (routers, skipped)
    }

    fn attach_one(&mut self, parent: Route, port: u8) -> Result<Option<Router>, SkipReason> {
        let target = Target::adapter(parent, port);
        let state = self.control.read_word(target, adapter::PLUGGED.word)?;
        if adapter::PLUGGED.get(state) == 0 {
            return Ok(None);
        }
        let route = parent.child(port).ok_or(SkipReason::TooDeep)?;
        self.control.update(target, 0, &[(adapter::LOCK, 0)])?;
        let joined = self.join(parent, route);
        if joined.is_err() {
            // Best effort: an unreachable port needs no lock.
            let _ = self.control.update(target, 0, &[(adapter::LOCK, 1)]);
        }
        joined.map(Some)
    }

    fn join(&mut self, parent: Route, route: Route) -> Result<Router, SkipReason> {
        let routers = &self.routers;
        let known = |uuid| routers.iter().any(|router| router.uuid == uuid);
        let mut router = enumerate(&mut self.control, route, known)?;
        let (usb3_above, pcie_above) =
            self.router(parent).map_or((false, false), |above| (above.usb3_on, above.pcie_on));
        let usb3 = usb3_above && router.first(AdapterKind::Usb3Upstream).is_some();
        let pcie = pcie_above
            && router.first(AdapterKind::PcieUpstream).is_some()
            && self.pcie_approved.contains(&router.uuid);
        configure(&mut self.control, &mut router, usb3, pcie)?;
        Ok(router)
    }

    /// Lets the router with this UUID have PCIe tunnels, now and after it is plugged in again. A
    /// router that is already connected must reconnect first: see [`Domain::reset_port`].
    pub fn approve_pcie(&mut self, uuid: Uuid) {
        self.pcie_approved.insert(uuid);
    }

    /// Withdraws an approval and closes the PCIe tunnel it allowed, with every one behind it.
    pub fn revoke_pcie(&mut self, uuid: Uuid) -> Detached {
        self.pcie_approved.remove(&uuid);
        let route = self.routers.iter().find(|router| router.uuid == uuid).map(|router| router.route);
        let ids = self.tunnels.iter().filter(|tunnel| {
            tunnel.kind == TunnelKind::Pcie && route.is_some_and(|route| {
                tunnel.sink.is_some_and(|sink| sink.route == route)
            })
        });
        let ids: Vec<TunnelId> = ids.map(|tunnel| tunnel.id).collect();
        let mut gone = Detached::default();
        for id in ids {
            self.close_with_dependents(id, &mut gone);
        }
        gone
    }

    /// Opens the USB3 tunnel between a device and the router above it.
    ///
    /// When any `open_` call fails halfway, what it wrote is taken back. If a router does not let
    /// go, the tunnel stays listed as [`TunnelState::Wedged`].
    pub fn open_usb3(&mut self, device: Route, bandwidth: Bandwidth) -> Result<TunnelId, Error> {
        let (source, sink) = self.fabric().bulk_ends(TunnelKind::Usb3, device)?;
        if !self.router(device).is_some_and(|router| router.usb3_on) {
            return Err(Refusal::NotSupported(device).into());
        }
        let mut limit = u32::MAX;
        for end in [source, sink] {
            let rate = self.read_capability(end, usb3::MAX_RATE)?;
            limit = limit.min(match rate {
                0 => 10_000,
                1 => 20_000,
                _ => return Err(Refusal::NotSupported(end.route).into()),
            });
        }
        if bandwidth.down.max(bandwidth.up) > limit {
            return Err(Refusal::InvalidBandwidth.into());
        }
        self.open_bulk(TunnelKind::Usb3, Traffic::Usb3, source, sink, bandwidth)
    }

    /// Opens the PCIe tunnel between a device and the router above it, if its UUID was approved.
    /// The device can master the bus as soon as this returns: its DART domain must exist already.
    pub fn open_pcie(&mut self, device: Route, bandwidth: Bandwidth) -> Result<TunnelId, Error> {
        let router = self.router(device).ok_or(Refusal::NoRouter(device))?;
        let (uuid, pcie_on) = (router.uuid, router.pcie_on);
        if !self.pcie_approved.contains(&uuid) {
            return Err(Refusal::PcieNotApproved(uuid).into());
        }
        // The approval is for a device, not for a place in the tree.
        if read_uuid(&mut self.control, device)? != uuid {
            return Err(Refusal::IdentityChanged.into());
        }
        let (source, sink) = self.fabric().bulk_ends(TunnelKind::Pcie, device)?;
        if !pcie_on {
            return Err(Refusal::PcieNeedsReconnect(uuid).into());
        }
        self.open_bulk(TunnelKind::Pcie, Traffic::Pcie, source, sink, bandwidth)
    }

    fn open_bulk(
        &mut self,
        kind: TunnelKind,
        traffic: Traffic,
        source: End,
        sink: End,
        bandwidth: Bandwidth,
    ) -> Result<TunnelId, Error> {
        if bandwidth.down.min(bandwidth.up) < MIN_BULK_MBPS {
            return Err(Refusal::InvalidBandwidth.into());
        }
        let fabric = self.fabric();
        let down = fabric.plan(&[], traffic, (source, sink), bandwidth.down)?;
        let up = fabric.plan(core::slice::from_ref(&down), traffic, (sink, source), bandwidth.up)?;
        for path in [&down, &up] {
            self.available(path, path.mbps)?;
        }
        self.commit(kind, source, sink, [down, up].into())
    }

    /// Opens a DisplayPort tunnel from a DP IN to a DP OUT adapter. It takes the fastest link both
    /// ends and the fabric allow, and refuses one below `least_mbps`.
    pub fn open_display(&mut self, source: End, sink: End, least_mbps: u32) -> Result<TunnelId, Error> {
        let fabric = self.fabric();
        for (end, kind) in [(source, AdapterKind::DisplayIn), (sink, AdapterKind::DisplayOut)] {
            let found = fabric.router(end.route)?.adapter(end.adapter);
            if found.is_none_or(|adapter| adapter.kind != kind) {
                return Err(Refusal::NoAdapter(end).into());
            }
            if fabric.is_busy(end) {
                return Err(Refusal::AdapterBusy(end).into());
            }
        }
        // Routers forward DisplayPort between an adapter and a link, not between two adapters.
        if source.route == sink.route {
            return Err(Refusal::NotSupported(source.route).into());
        }
        let video = fabric.plan(&[], Traffic::Video, (source, sink), 0)?;
        let mut paths = Vec::from([video]);
        for ends in [(source, sink), (sink, source)] {
            let aux = self.fabric().plan(&paths, Traffic::Aux, ends, 0)?;
            paths.push(aux);
        }
        let available = self.available(&paths[0], least_mbps.max(1))?;
        let plugged = self.control.read_word(
            Target::adapter(sink.route, sink.adapter),
            adapter::PLUGGED.word,
        )?;
        if adapter::PLUGGED.get(plugged) == 0 && self.read_capability(sink, dp::HPD)? == 0 {
            return Err(Refusal::NoDisplay.into());
        }
        self.check_vacant(&paths)?;
        match self.negotiate_display(source, sink, available, least_mbps) {
            Ok(mbps) => paths[0].mbps = mbps,
            Err(error) => {
                // The stream may be allocated even when the reply to that was lost. Best effort: a
                // repeated allocation for the same adapter succeeds.
                let _ = self.control.operate(
                    source.route,
                    operation::DEALLOCATE_DP,
                    source.adapter as u32,
                );
                return Err(error);
            }
        }
        self.commit(TunnelKind::Display, source, sink, paths)
    }

    /// Allocates a stream to the DP IN adapter, exchanges capabilities between the two adapters
    /// (CMG 5.4.3.1) and returns the bandwidth of the fastest link they may train.
    fn negotiate_display(
        &mut self,
        source: End,
        sink: End,
        available: u32,
        least: u32,
    ) -> Result<u32, Error> {
        let (into, into_base) = self.capability_of(source)?;
        let (out, out_base) = self.capability_of(sink)?;
        self.control.operate(source.route, operation::ALLOCATE_DP, source.adapter as u32)?;
        self.control.update(out, out_base, &[(dp::USB4_SOURCE, 1)])?;
        self.control.update(out, out_base, &[(dp::HANDSHAKE, 1)])?;
        self.control.wait_for(out, out_base, dp::HANDSHAKE, 0, DP_HANDSHAKE_US)?;
        let source_cap = self.control.read_word(into, into_base + dp::LOCAL_CAP)?;
        let sink_cap = self.control.read_word(out, out_base + dp::LOCAL_CAP)?;
        for (cap, end) in [(source_cap, source), (sink_cap, sink)] {
            if !(4..=5).contains(&dp::VERSION.get(cap)) {
                return Err(Refusal::NotSupported(end.route).into());
            }
        }
        let least_of = |field: Field| field.get(source_cap).min(field.get(sink_cap));
        let (rate, lanes, mbps) =
            display_mode(least_of(dp::RATE), least_of(dp::LANES), available)
                .filter(|mode| mode.2 >= least)
                .ok_or(Refusal::InvalidBandwidth)?;
        // The link is held to its reservation through what the source is told of the sink.
        let mut limited = sink_cap;
        dp::RATE.set(&mut limited, rate);
        dp::LANES.set(&mut limited, lanes);
        for (target, base, cap) in [(out, out_base, source_cap), (into, into_base, limited)] {
            let old = self.control.read_word(target, base + dp::REMOTE_CAP)?;
            let new = old & !dp::CAP_FIELDS | cap & dp::CAP_FIELDS;
            self.control.write(target, base + dp::REMOTE_CAP, &[new])?;
        }
        Ok(mbps)
    }

    fn capability_of(&self, end: End) -> Result<(Target, u16), Refusal> {
        let router = self.router(end.route).ok_or(Refusal::NoRouter(end.route))?;
        let adapter = router.adapter(end.adapter).ok_or(Refusal::NoAdapter(end))?;
        Ok((Target::adapter(end.route, end.adapter), adapter.capability))
    }

    fn read_capability(&mut self, end: End, field: Field) -> Result<u32, Error> {
        let (target, base) = self.capability_of(end)?;
        Ok(field.get(self.control.read_word(target, base + field.word)?))
    }

    /// The least bandwidth left on any link of a path, refused when below `needed`. Link states are
    /// read each time, since a link can retrain slower.
    fn available(&mut self, path: &Path, needed: u32) -> Result<u32, Error> {
        let mut least = u32::MAX;
        for hop in &path.hops[..path.hops.len() - 1] {
            let link = End { route: hop.route, adapter: hop.egress };
            let router = self.router(hop.route).ok_or(Refusal::NoRouter(hop.route))?;
            // A link's state is read at its upper end.
            let upwards = router.upstream_adapter == hop.egress;
            let upper = match (upwards, hop.route.parent()) {
                (true, Some((route, adapter))) => End { route, adapter },
                _ => link,
            };
            let capacity = self.link_state(upper)?;
            let capacity = if upwards { capacity.up } else { capacity.down };
            let available = capacity.saturating_sub(self.fabric().reserved(hop.route, hop.egress));
            if available < needed {
                return Err(Refusal::Bandwidth { link, needed, available }.into());
            }
            least = least.min(available);
        }
        Ok(least)
    }

    /// Bandwidth of the link below a downstream port, if tunnels may use it (CMG 3.2.2).
    fn link_state(&mut self, upper: End) -> Result<Bandwidth, Error> {
        let (target, base) = self.capability_of(upper)?;
        let state = self.control.read_word(target, base + lane::STATE.word)?;
        // CL0 and its low-power states.
        if !(2..=6).contains(&lane::STATE.get(state)) {
            return Err(Refusal::LinkDown(upper).into());
        }
        let capacity = link_capacity(state).ok_or(Refusal::LinkDown(upper))?;
        if lane::WIDTH.get(state) == 1 {
            let router = self.router(upper.route).ok_or(Refusal::NoRouter(upper.route))?;
            let port = router.port(upper.adapter).ok_or(Refusal::NoAdapter(upper))?;
            let lane1 = Target::adapter(upper.route, port.lane1);
            let base = self.control.find_capability(lane1, capability::LANE)?;
            let base = base.ok_or(Refusal::LanesNotBonded(upper))?;
            let state = self.control.read_word(lane1, base + lane::DISABLE.word)?;
            if lane::DISABLE.get(state) == 0 {
                return Err(Refusal::LanesNotBonded(upper).into());
            }
        }
        Ok(capacity)
    }

    /// Refuses path entries that are enabled or still draining.
    fn check_vacant(&mut self, paths: &[Path]) -> Result<(), Error> {
        for hop in paths.iter().flat_map(|path| &path.hops) {
            let mut entry = [0; 2];
            let target = Target::path(hop.route, hop.ingress);
            self.control.read(target, hop.input as u16 * 2, &mut entry)?;
            if path::VALID.get(entry[0]) != 0 || path::PENDING.get(entry[1]) != 0 {
                let end = End { route: hop.route, adapter: hop.ingress };
                return Err(Refusal::HopOccupied(end).into());
            }
        }
        Ok(())
    }

    /// Programs a planned tunnel. On failure everything written is taken back.
    fn commit(
        &mut self,
        kind: TunnelKind,
        source: End,
        sink: End,
        paths: Vec<Path>,
    ) -> Result<TunnelId, Error> {
        if kind != TunnelKind::Display {
            self.check_vacant(&paths)?;
        }
        let id = TunnelId(self.next_id);
        self.next_id = self.next_id.wrapping_add(1);
        self.tunnels.push(Tunnel {
            id,
            kind,
            source: Some(source),
            sink: Some(sink),
            paths,
            state: TunnelState::Wedged,
        });
        let index = self.tunnels.len() - 1;
        let tunnel = self.tunnels[index].clone();
        if let Err(error) = self.program(&tunnel, source, sink) {
            self.close_one(id, None, &mut Detached::default());
            return Err(error);
        }
        self.tunnels[index].state = TunnelState::Open;
        Ok(id)
    }

    fn program(&mut self, tunnel: &Tunnel, source: End, sink: End) -> Result<(), Error> {
        let ends = [self.capability_of(source)?, self.capability_of(sink)?];
        let version = |end: End| self.router(end.route).map(|router| router.version);
        let both_v2 = version(source).min(version(sink)) == Some(Version::V2);
        match tunnel.kind {
            TunnelKind::Pcie => {
                for (target, base) in ends {
                    self.control.wait_for(target, base, pcie::LTSSM, 0, READY_US)?;
                }
            }
            TunnelKind::Usb3 => {
                if let Some(closed) = self.usb3_closed_at {
                    let ready = closed.saturating_add(USB3_SETTLE_US);
                    let now = self.control.transport().now_us();
                    self.control.transport().sleep_us(ready.saturating_sub(now));
                }
            }
            TunnelKind::Display => {}
        }
        for path in &tunnel.paths {
            for hop in &path.hops {
                if matches!(hop.buffers, Buffers::Unflowed(_)) {
                    self.write_unflowed(hop.route, hop.ingress)?;
                }
                self.write_hop(path, hop)?;
            }
        }
        match tunnel.kind {
            TunnelKind::Usb3 => {
                for (target, base) in ends {
                    self.control.update(target, base, &[(usb3::ENABLE, 1), (usb3::VALID, 1)])?;
                }
            }
            TunnelKind::Pcie => {
                for (target, base) in ends {
                    self.control.update(target, base, &[(pcie::EXTENDED, both_v2 as u32)])?;
                }
                for (target, base) in [ends[1], ends[0]] {
                    self.control.update(target, base, &[(pcie::ENABLE, 1)])?;
                }
            }
            TunnelKind::Display => {
                // DP IN first, so that it hears the hot-plug report of DP OUT.
                for (target, base) in ends {
                    self.control.update(target, base, &[(dp::AUX_ENABLE, 1), (dp::VIDEO_ENABLE, 1)])?;
                }
            }
        }
        Ok(())
    }

    fn write_hop(&mut self, owner: &Path, hop: &Hop) -> Result<(), ControlError> {
        let target = Target::path(hop.route, hop.ingress);
        let address = hop.input as u16 * 2;
        let mut entry = [0; 2];
        self.control.read(target, address, &mut entry)?;
        let [first, second] = &mut entry;
        path::OUTPUT_HOP.set(first, hop.output as u32);
        path::OUTPUT_ADAPTER.set(first, hop.egress as u32);
        path::VALID.set(first, 1);
        path::WEIGHT.set(second, owner.weight());
        path::PRIORITY.set(second, owner.priority as u32);
        path::COUNTER_ENABLE.set(second, 0);
        path::EGRESS_FLOW.set(second, hop.egress_flow as u32);
        path::EGRESS_SHARED.set(second, 0);
        // At a protocol adapter these fields are the vendor's.
        let credits = match hop.buffers {
            Buffers::Protocol => None,
            Buffers::Dedicated(credits) => Some((credits as u32, 1)),
            Buffers::Unflowed(_) => Some((0, 0)),
        };
        if let Some((credits, flow)) = credits {
            path::CREDITS.set(first, credits);
            path::PM_PACKETS.set(first, hop.pm_packets as u32);
            path::INGRESS_FLOW.set(second, flow);
            path::INGRESS_SHARED.set(second, 0);
        }
        self.control.write(target, address, &entry)
    }

    /// Gives a lane adapter the buffers its paths without flow control hold together.
    fn write_unflowed(&mut self, route: Route, ingress: u8) -> Result<(), ControlError> {
        let total: u32 = self
            .tunnels
            .iter()
            .flat_map(Tunnel::hops)
            .filter(|hop| hop.route == route && hop.ingress == ingress)
            .map(|hop| match hop.buffers {
                Buffers::Unflowed(count) => count as u32,
                _ => 0,
            })
            .sum();
        self.control.update(Target::adapter(route, ingress), 0, &[(adapter::UNFLOWED_BUFFERS, total)])
    }

    /// Closes a tunnel, after the USB3 or PCIe tunnels that hang below it.
    pub fn close(&mut self, id: TunnelId) -> Detached {
        let mut gone = Detached::default();
        self.close_with_dependents(id, &mut gone);
        gone
    }

    fn close_with_dependents(&mut self, id: TunnelId, gone: &mut Detached) {
        let Some(tunnel) = self.tunnel(id) else { return };
        let mut below: Vec<(usize, TunnelId)> = Vec::new();
        if let (TunnelKind::Usb3 | TunnelKind::Pcie, Some(sink)) = (tunnel.kind, tunnel.sink) {
            let same_kind = self.tunnels.iter().filter(|other| other.kind == tunnel.kind);
            below.extend(same_kind.filter_map(|other| {
                let source = other.source?.route;
                source.is_within(sink.route).then_some((source.depth(), other.id))
            }));
        }
        below.sort_by(|a, b| b.cmp(a));
        for (_, dependent) in below {
            self.close_one(dependent, None, gone);
        }
        self.close_one(id, None, gone);
    }

    /// Takes one tunnel down on every router that is still there. `removed` names a subtree that is
    /// not, whose reservations end with it.
    fn close_one(&mut self, id: TunnelId, removed: Option<Route>, gone: &mut Detached) {
        let Some(index) = self.tunnels.iter().position(|tunnel| tunnel.id == id) else { return };
        let mut tunnel = self.tunnels.remove(index);
        if let Some(top) = removed {
            let lost = |route: Route| route.is_within(top);
            tunnel.source = tunnel.source.filter(|end| !lost(end.route));
            tunnel.sink = tunnel.sink.filter(|end| !lost(end.route));
            for path in &mut tunnel.paths {
                path.hops.retain(|hop| !lost(hop.route));
            }
        }
        if self.dismantle(&tunnel) {
            gone.closed.push(id);
        } else {
            tunnel.state = TunnelState::Wedged;
            gone.wedged.push(id);
            self.tunnels.insert(index, tunnel);
        }
    }

    /// Disables both ends, then every hop (CMG 5.2.2, 5.3.2, 5.4.3.4, 5.5.2). Each step is tried even
    /// when another failed; a router that stopped answering is asked only once.
    fn dismantle(&mut self, tunnel: &Tunnel) -> bool {
        let mut silent: Vec<Route> = Vec::new();
        let mut clean = true;
        let ends = match tunnel.kind {
            TunnelKind::Pcie => [tunnel.source, tunnel.sink],
            TunnelKind::Usb3 | TunnelKind::Display => [tunnel.sink, tunnel.source],
        };
        for end in ends.into_iter().flatten() {
            clean &= self.attempt(&mut silent, end.route, |domain| {
                let Ok((target, base)) = domain.capability_of(end) else { return Ok(()) };
                match tunnel.kind {
                    TunnelKind::Usb3 => {
                        domain.control.update(target, base, &[(usb3::ENABLE, 0), (usb3::VALID, 1)])
                    }
                    TunnelKind::Pcie => {
                        domain.control.update(target, base, &[(pcie::ENABLE, 0)])?;
                        domain.control.update(target, base, &[(pcie::EXTENDED, 0)])
                    }
                    TunnelKind::Display => domain.control.update(
                        target,
                        base,
                        &[(dp::AUX_ENABLE, 0), (dp::VIDEO_ENABLE, 0)],
                    ),
                }
            });
        }
        for hop in tunnel.hops() {
            clean &= self.attempt(&mut silent, hop.route, |domain| domain.clear_hop(hop));
        }
        if let (TunnelKind::Display, Some(source)) = (tunnel.kind, tunnel.source) {
            clean &= self.attempt(&mut silent, source.route, |domain| {
                let number = source.adapter as u32;
                domain.control.operate(source.route, operation::DEALLOCATE_DP, number).map(|_| ())
            });
        }
        if tunnel.kind == TunnelKind::Usb3 {
            self.usb3_closed_at = Some(self.control.transport().now_us());
        }
        clean
    }

    fn attempt(
        &mut self,
        silent: &mut Vec<Route>,
        route: Route,
        step: impl FnOnce(&mut Self) -> Result<(), ControlError>,
    ) -> bool {
        if silent.iter().any(|&top| route.is_within(top)) {
            return false;
        }
        let result = step(self);
        if let Err(ControlError::Timeout | ControlError::Rejected { .. }) = result {
            silent.push(route);
        }
        result.is_ok()
    }

    fn clear_hop(&mut self, hop: &Hop) -> Result<(), ControlError> {
        let target = Target::path(hop.route, hop.ingress);
        let address = hop.input as u16 * 2;
        let mut entry = [0; 2];
        self.control.read(target, address, &mut entry)?;
        path::VALID.set(&mut entry[0], 0);
        self.control.write(target, address, &entry)?;
        self.control.wait_for(target, address, path::PENDING, 0, DRAIN_US)?;
        self.control.transport().sleep_us(REUSE_US);
        match hop.buffers {
            // The tunnel is off the list by now, so this gives its share back.
            Buffers::Unflowed(_) => self.write_unflowed(hop.route, hop.ingress),
            _ => Ok(()),
        }
    }

    /// Disconnects the router behind a downstream port and lets it connect again, for a device that
    /// was approved after it joined. It returns through [`Domain::poll`] as a new arrival.
    pub fn reset_port(&mut self, parent: Route, port: u8) -> Result<Detached, Error> {
        let end = End { route: parent, adapter: port };
        let router = self.router(parent).ok_or(Refusal::NoRouter(parent))?;
        if router.port(port).is_none_or(|port| port.upstream) {
            return Err(Refusal::NoAdapter(end).into());
        }
        let target = Target::adapter(parent, port);
        let base = self.control.find_capability(target, capability::PORT)?;
        let base = base.ok_or(Refusal::NotSupported(parent))?;
        let below = |route: Route| parent.child(port).is_some_and(|child| route.is_within(child));
        let mut ids: Vec<(usize, TunnelId)> = Vec::new();
        for tunnel in &self.tunnels {
            if tunnel.hops().any(|hop| below(hop.route)) {
                let deepest = tunnel.hops().map(|hop| hop.route.depth()).max();
                ids.push((deepest.unwrap_or(0), tunnel.id));
            }
        }
        // Close them while their routers still answer, deepest first.
        ids.sort_by(|a, b| b.cmp(a));
        let mut gone = Detached::default();
        for (_, id) in ids {
            self.close_one(id, None, &mut gone);
        }
        self.control.update(target, base, &[(port::DOWNSTREAM_RESET, 1)])?;
        self.control.transport().sleep_us(PORT_RESET_US);
        self.control.update(target, base, &[(port::DOWNSTREAM_RESET, 0)])?;
        let rest = self.remove_below(parent, port);
        gone.wedged.retain(|id| !rest.closed.contains(id) && !rest.wedged.contains(id));
        gone.routers = rest.routers;
        gone.closed.extend(rest.closed);
        gone.wedged.extend(rest.wedged);
        Ok(gone)
    }

    /// Forgets the routers behind a port and closes every tunnel that touched one of them.
    fn remove_below(&mut self, parent: Route, port: u8) -> Detached {
        let mut gone = Detached::default();
        self.skipped.retain(|skip| (skip.parent, skip.port) != (parent, port));
        let Some(top) = parent.child(port) else { return gone };
        self.skipped.retain(|skip| !skip.parent.is_within(top));
        self.routers.retain(|router| {
            let lost = router.route.is_within(top);
            if lost {
                gone.routers.push(router.route);
            }
            !lost
        });
        let touched = self.tunnels.iter().filter(|tunnel| tunnel.touches(top));
        let ids: Vec<TunnelId> = touched.map(|tunnel| tunnel.id).collect();
        for id in ids {
            self.close_one(id, Some(top), &mut gone);
        }
        gone
    }

    /// Handles the next report from the fabric, waiting for one until `deadline_us`.
    pub fn poll(&mut self, deadline_us: u64) -> Result<Option<Change>, Error> {
        let Some(event) = self.control.next_event(deadline_us)? else { return Ok(None) };
        Ok(Some(match event {
            RouterEvent::HotPlug { route, adapter, unplug } => {
                self.control.acknowledge_plug(route, adapter, unplug)?;
                match unplug {
                    true => self.unplugged(End { route, adapter }),
                    false => self.plugged(End { route, adapter })?,
                }
            }
            RouterEvent::Notice { route, code: event::ERR_CONN, info } => {
                self.unplugged(End { route, adapter: info })
            }
            // The port locked itself: its router left and one is connected again.
            RouterEvent::Notice { route, code: event::ERR_LOCK, info } => {
                self.plugged(End { route, adapter: info })?
            }
            RouterEvent::Notice { route, code, info } => Change::Notice { route, code, info },
        }))
    }

    fn adapter_kind(&self, end: End) -> Option<AdapterKind> {
        let router = self.router(end.route)?;
        let kind = router.adapter(end.adapter)?.kind;
        // Lane 1 reports an unplug when its port bonds; only lane 0 of a downstream port counts.
        match kind {
            AdapterKind::Lane => {
                router.port(end.adapter).filter(|port| !port.upstream).map(|_| kind)
            }
            _ => Some(kind),
        }
    }

    fn unplugged(&mut self, end: End) -> Change {
        match self.adapter_kind(end) {
            Some(AdapterKind::Lane) => match self.remove_below(end.route, end.adapter) {
                gone if gone == Detached::default() => Change::Ignored,
                gone => Change::Detached(gone),
            },
            Some(AdapterKind::DisplayIn | AdapterKind::DisplayOut) => {
                let at_end = |tunnel: &&Tunnel| {
                    tunnel.source == Some(end) || tunnel.sink == Some(end)
                };
                let ids: Vec<TunnelId> =
                    self.tunnels.iter().filter(at_end).map(|tunnel| tunnel.id).collect();
                let mut gone = Detached::default();
                for id in ids {
                    self.close_one(id, None, &mut gone);
                }
                Change::DisplayUnplugged(end, gone)
            }
            _ => Change::Ignored,
        }
    }

    fn plugged(&mut self, end: End) -> Result<Change, Error> {
        match self.adapter_kind(end) {
            Some(AdapterKind::Lane) => {}
            Some(AdapterKind::DisplayIn | AdapterKind::DisplayOut) => {
                return Ok(Change::DisplayPlugged(end))
            }
            _ => return Ok(Change::Ignored),
        }
        let known = end.route.child(end.adapter).is_some_and(|child| self.router(child).is_some());
        let mut gone = None;
        if known {
            let target = Target::adapter(end.route, end.adapter);
            let state = self.control.read_word(target, adapter::LOCK.word)?;
            // A port locks when it disconnects, so an open one still has the router we know.
            if adapter::LOCK.get(state) == 0 {
                return Ok(Change::Ignored);
            }
            gone = Some(self.remove_below(end.route, end.adapter));
        }
        let (routers, skipped) = self.attach(end.route, end.adapter);
        Ok(match gone {
            Some(gone) => Change::Replaced { gone, routers, skipped },
            None => Change::Attached { routers, skipped },
        })
    }
}
