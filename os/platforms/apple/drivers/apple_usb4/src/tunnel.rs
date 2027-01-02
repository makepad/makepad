//! Tunnels and their paths: tracing, hop IDs, buffers, priorities and bandwidth
//! (USB4 5.2.2 and 8.2.3, CMG 5 and 6). Nothing here talks to a router.

use alloc::vec::Vec;

use crate::domain::Refusal;
use crate::topology::{AdapterKind, Router};
use crate::wire::Route;

/// First hop ID a tunnel may use on a link, and the one USB3, PCIe and DP AUX end at.
pub const FIRST_HOP: u8 = 8;
/// The hop ID of DisplayPort video at its adapters.
pub const VIDEO_HOP: u8 = 9;
/// Least bandwidth of a USB3 or PCIe path, in Mb/s (CMG 6.1.2.3).
pub const MIN_BULK_MBPS: u32 = 1_500;
/// Buffers that sustain [`MIN_BULK_MBPS`]: 2 us round trip (CMG 5.1.4), small 128-byte packets.
const MIN_BULK_BUFFERS: u16 = 3;
/// Largest value of the Path Credits Allocated field.
const MAX_CREDITS: u16 = 127;

/// Bandwidth in each direction, in Mb/s. Down is away from the host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bandwidth {
    pub down: u32,
    pub up: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TunnelId(pub u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TunnelKind {
    Usb3,
    Pcie,
    Display,
}

/// One adapter of one router.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct End {
    pub route: Route,
    pub adapter: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TunnelState {
    Open,
    /// Taken down as far as its routers answered. It carries no traffic for its owner, but what it
    /// reserved is not reused.
    Wedged,
}

/// Buffers a hop takes at its ingress adapter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Buffers {
    /// A protocol adapter manages its own.
    Protocol,
    Dedicated(u16),
    /// Shared by the paths without flow control.
    Unflowed(u16),
}

impl Buffers {
    fn count(self) -> u16 {
        match self {
            Buffers::Protocol => 0,
            Buffers::Dedicated(count) | Buffers::Unflowed(count) => count,
        }
    }
}

/// The part of a path inside one router: one entry in the ingress adapter's path space.
#[derive(Clone, Debug)]
pub(crate) struct Hop {
    pub route: Route,
    pub ingress: u8,
    pub input: u8,
    pub egress: u8,
    pub output: u8,
    pub buffers: Buffers,
    /// Flow control towards the next router.
    pub egress_flow: bool,
    pub pm_packets: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct Path {
    pub hops: Vec<Hop>,
    pub mbps: u32,
    pub priority: u8,
}

impl Path {
    /// Scheduler weight within the priority group: bandwidth in steps of the least one.
    pub fn weight(&self) -> u32 {
        self.mbps.div_ceil(MIN_BULK_MBPS).clamp(1, 15)
    }
}

#[derive(Clone, Debug)]
pub struct Tunnel {
    pub(crate) id: TunnelId,
    pub(crate) kind: TunnelKind,
    /// The host-side adapter, or the DP IN adapter. `None` once its router is gone.
    pub(crate) source: Option<End>,
    pub(crate) sink: Option<End>,
    pub(crate) paths: Vec<Path>,
    pub(crate) state: TunnelState,
}

impl Tunnel {
    pub fn id(&self) -> TunnelId {
        self.id
    }

    pub fn kind(&self) -> TunnelKind {
        self.kind
    }

    pub fn state(&self) -> TunnelState {
        self.state
    }

    /// The host-side adapter, or the DP IN adapter.
    pub fn source(&self) -> Option<End> {
        self.source
    }

    pub fn sink(&self) -> Option<End> {
        self.sink
    }

    /// Bandwidth reserved from source to sink and back, in Mb/s.
    pub fn reserved(&self) -> (u32, u32) {
        let mbps = |index: usize| self.paths.get(index).map_or(0, |path| path.mbps);
        match self.kind {
            TunnelKind::Display => (mbps(0), 0),
            _ => (mbps(0), mbps(1)),
        }
    }

    pub(crate) fn hops(&self) -> impl Iterator<Item = &Hop> {
        self.paths.iter().flat_map(|path| &path.hops)
    }

    pub(crate) fn touches(&self, top: Route) -> bool {
        self.hops().any(|hop| hop.route.is_within(top))
    }
}

/// How a path of one protocol is programmed (CMG tables 5-2 to 5-4 and 6-1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Traffic {
    Usb3,
    Pcie,
    Video,
    Aux,
}

impl Traffic {
    fn priority(self) -> u8 {
        match self {
            Traffic::Video => 1,
            Traffic::Aux => 2,
            Traffic::Usb3 | Traffic::Pcie => 3,
        }
    }

    /// The hop ID at both protocol adapters.
    fn end_hop(self) -> u8 {
        if self == Traffic::Video { VIDEO_HOP } else { FIRST_HOP }
    }

    fn flow_controlled(self) -> bool {
        self != Traffic::Video
    }

    /// Buffers to take at an ingress lane adapter of `router` that has `free` left.
    fn buffers(self, router: &Router, free: u16) -> Result<Buffers, Refusal> {
        let needs = router.buffers;
        let (wanted, least) = match self {
            Traffic::Usb3 => (needs.usb3, MIN_BULK_BUFFERS),
            Traffic::Pcie => (needs.pcie, MIN_BULK_BUFFERS),
            Traffic::Video => (needs.display_main, u16::MAX),
            Traffic::Aux => (needs.display_aux, u16::MAX),
        };
        let wanted = wanted.ok_or(Refusal::NotSupported(router.route))?;
        let limit = if self == Traffic::Video { free } else { free.min(MAX_CREDITS) };
        let count = wanted.min(limit);
        // DisplayPort needs all it asks for; the others run slower on fewer.
        if count == 0 || count < least.min(wanted) {
            return Err(Refusal::Buffers(router.route));
        }
        Ok(match self {
            Traffic::Video => Buffers::Unflowed(count),
            _ => Buffers::Dedicated(count),
        })
    }
}

/// The routers in a domain and the tunnels through them: all that planning needs.
#[derive(Clone, Copy)]
pub(crate) struct Fabric<'a> {
    pub routers: &'a [Router],
    pub tunnels: &'a [Tunnel],
}

impl<'a> Fabric<'a> {
    pub fn router(&self, route: Route) -> Result<&'a Router, Refusal> {
        self.routers.iter().find(|router| router.route == route).ok_or(Refusal::NoRouter(route))
    }

    /// Whether a tunnel already ends at a protocol adapter.
    pub fn is_busy(&self, end: End) -> bool {
        self.tunnels.iter().flat_map(Tunnel::hops).any(|hop| {
            hop.route == end.route && (hop.ingress == end.adapter || hop.egress == end.adapter)
        })
    }

    /// Bandwidth reserved on the link that leaves a router by lane adapter `egress`.
    pub fn reserved(&self, route: Route, egress: u8) -> u32 {
        let paths = self.tunnels.iter().flat_map(|tunnel| &tunnel.paths);
        paths
            .filter(|path| path.hops.iter().any(|hop| hop.route == route && hop.egress == egress))
            .map(|path| path.mbps)
            .sum()
    }

    /// The routers from `source` to `sink` through their nearest common one, each with the adapters
    /// a packet enters and leaves by.
    pub fn trace(&self, source: End, sink: End) -> Result<Vec<(Route, u8, u8)>, Refusal> {
        let mut steps = Vec::new();
        let (mut route, mut ingress) = (source.route, source.adapter);
        while !sink.route.is_within(route) {
            let egress = self.router(route)?.upstream_adapter;
            steps.push((route, ingress, egress));
            (route, ingress) = route.parent().ok_or(Refusal::NoRouter(sink.route))?;
        }
        while route != sink.route {
            let egress = sink.route.adapter_at(route.depth());
            steps.push((route, ingress, egress));
            route = sink.route.truncated(route.depth() + 1);
            ingress = self.router(route)?.upstream_adapter;
        }
        self.router(route)?;
        steps.push((route, ingress, sink.adapter));
        Ok(steps)
    }

    /// Chooses hop IDs and buffers for one path. `draft` holds the earlier paths of the same tunnel.
    pub fn plan(
        &self,
        draft: &[Path],
        traffic: Traffic,
        (source, sink): (End, End),
        mbps: u32,
    ) -> Result<Path, Refusal> {
        let steps = self.trace(source, sink)?;
        let ends = [self.router(source.route)?, self.router(sink.route)?];
        let taken = || {
            self.tunnels.iter().flat_map(Tunnel::hops).chain(draft.iter().flat_map(|path| &path.hops))
        };
        let limits = |route: Route, number: u8| {
            let adapter = self.router(route)?.adapter(number);
            adapter.map(|a| (a.max_input_hop, a.max_output_hop)).ok_or(Refusal::NoAdapter(End { route, adapter: number }))
        };
        if limits(source.route, source.adapter)?.0 < traffic.end_hop()
            || limits(sink.route, sink.adapter)?.1 < traffic.end_hop()
        {
            return Err(Refusal::HopIds);
        }
        let mut hops: Vec<Hop> = Vec::with_capacity(steps.len());
        let mut input = traffic.end_hop();
        for (index, &(route, ingress, egress)) in steps.iter().enumerate() {
            let router = self.router(route)?;
            let output = match steps.get(index + 1) {
                None => traffic.end_hop(),
                Some(&(next, next_ingress, _)) => {
                    let last = limits(route, egress)?.1.min(limits(next, next_ingress)?.0);
                    let used = |id: u8| {
                        taken().any(|h| h.route == route && h.egress == egress && h.output == id)
                    };
                    (FIRST_HOP..=last).find(|&id| !used(id)).ok_or(Refusal::HopIds)?
                }
            };
            let buffers = if index == 0 {
                Buffers::Protocol
            } else {
                let total = router.port(ingress).map_or(0, |port| port.path_buffers);
                let used: u16 = taken()
                    .filter(|h| h.route == route && h.ingress == ingress)
                    .map(|h| h.buffers.count())
                    .sum();
                traffic.buffers(router, total.saturating_sub(used))?
            };
            let between_links = index > 0 && index + 1 < steps.len();
            let display = matches!(traffic, Traffic::Video | Traffic::Aux);
            hops.push(Hop {
                route,
                ingress,
                input,
                egress,
                output,
                buffers,
                egress_flow: traffic.flow_controlled() && index + 1 < steps.len(),
                pm_packets: display
                    && between_links
                    && ends.iter().chain([&router]).all(|r| r.version >= crate::Version::V2),
            });
            input = output;
        }
        Ok(Path { hops, mbps, priority: traffic.priority() })
    }

    /// The two adapters of a USB3 or PCIe tunnel to `device`: the one above it wired to its port, and
    /// its own upstream one. These protocols go link by link, so the router above needs a tunnel too.
    pub fn bulk_ends(&self, kind: TunnelKind, device: Route) -> Result<(End, End), Refusal> {
        let (down, up) = match kind {
            TunnelKind::Usb3 => (AdapterKind::Usb3Downstream, AdapterKind::Usb3Upstream),
            _ => (AdapterKind::PcieDownstream, AdapterKind::PcieUpstream),
        };
        let router = self.router(device)?;
        let (parent, port) = device.parent().ok_or(Refusal::NotSupported(device))?;
        let above = self.router(parent)?.paired(down, port).ok_or(Refusal::NotSupported(parent))?;
        let own = router.first(up).ok_or(Refusal::NotSupported(device))?;
        let is_fed = self.tunnels.iter().any(|tunnel| {
            tunnel.kind == kind
                && tunnel.state == TunnelState::Open
                && tunnel.sink.is_some_and(|sink| sink.route == parent)
        });
        if parent != Route::HOST && !is_fed {
            return Err(Refusal::ParentNotTunnelled(parent));
        }
        let ends = (
            End { route: parent, adapter: above.number },
            End { route: device, adapter: own.number },
        );
        for end in [ends.0, ends.1] {
            if self.is_busy(end) {
                return Err(Refusal::AdapterBusy(end));
            }
        }
        Ok(ends)
    }
}

/// DisplayPort lane rates by their register code, in Mb/s.
const DISPLAY_RATES: [u32; 4] = [1_620, 2_700, 5_400, 8_100];

/// The fastest 8b/10b DisplayPort link within both register codes and `limit` Mb/s, as (rate code,
/// lane code, Mb/s). The adapter strips the 8b/10b coding, so 80 % crosses the fabric (CMG 6.2.1.1).
pub(crate) fn display_mode(max_rate: u32, max_lanes: u32, limit: u32) -> Option<(u32, u32, u32)> {
    (0..=max_rate.min(3))
        .flat_map(|rate| (0..=max_lanes.min(2)).map(move |lanes| (rate, lanes)))
        .map(|(rate, lanes)| (rate, lanes, (DISPLAY_RATES[rate as usize] << lanes) * 8 / 10))
        .filter(|mode| mode.2 <= limit)
        .max_by_key(|mode| mode.2)
}
