//! Routers and their adapters, as read from configuration space (USB4 5.2.1, 6.7, CMG 3.2).

use alloc::vec::Vec;

use crate::control::{Control, ControlError, ControlTransport, Target, READY_US};
use crate::regs::{adapter, capability, operation, path, router};
use crate::wire::{event, Route};

/// Adapter types (USB4 table 8-10).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdapterKind {
    Unused,
    Lane,
    HostInterface,
    PcieDownstream,
    PcieUpstream,
    DisplayIn,
    DisplayOut,
    DisplayOutAux,
    Usb3Downstream,
    Usb3Upstream,
    /// Vendor-specific, or not known to this driver. Never used.
    Other(u32),
}

impl AdapterKind {
    fn from_type(value: u32) -> AdapterKind {
        match value {
            0x00_0000 => AdapterKind::Unused,
            0x00_0001 => AdapterKind::Lane,
            0x00_0002 => AdapterKind::HostInterface,
            0x10_0101 => AdapterKind::PcieDownstream,
            0x10_0102 => AdapterKind::PcieUpstream,
            0x0e_0101 => AdapterKind::DisplayIn,
            0x0e_0102 => AdapterKind::DisplayOut,
            0x0e_0103 => AdapterKind::DisplayOutAux,
            0x20_0101 => AdapterKind::Usb3Downstream,
            0x20_0102 => AdapterKind::Usb3Upstream,
            other => AdapterKind::Other(other),
        }
    }

    fn carries_tunnels(self) -> bool {
        !matches!(self, AdapterKind::Unused | AdapterKind::HostInterface | AdapterKind::Other(_))
    }
}

#[derive(Clone, Debug)]
pub struct Adapter {
    pub number: u8,
    pub kind: AdapterKind,
    pub max_input_hop: u8,
    pub max_output_hop: u8,
    /// Its lane or protocol capability; 0 for an adapter without one.
    pub capability: u16,
}

/// A USB4 port: two consecutive lane adapters. Paths and control packets use lane 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Port {
    pub lane0: u8,
    pub lane1: u8,
    /// Leads to the host.
    pub upstream: bool,
    /// Ingress buffers paths may use: the total less those of the control path.
    pub path_buffers: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Uuid(pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Version {
    V1,
    V2,
}

/// Buffers a router asks for per path at a lane adapter (USB4 table 5-14).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BufferNeeds {
    pub usb3: Option<u16>,
    pub display_aux: Option<u16>,
    pub display_main: Option<u16>,
    pub pcie: Option<u16>,
}

#[derive(Clone, Debug)]
pub struct Router {
    pub route: Route,
    pub uuid: Uuid,
    pub vendor: u16,
    pub product: u16,
    pub version: Version,
    pub upstream_adapter: u8,
    pub adapters: Vec<Adapter>,
    pub ports: Vec<Port>,
    pub buffers: BufferNeeds,
    /// Protocols the router was configured to tunnel. Fixed until it is plugged in again.
    pub usb3_on: bool,
    pub pcie_on: bool,
}

impl Router {
    pub fn adapter(&self, number: u8) -> Option<&Adapter> {
        self.adapters.iter().find(|adapter| adapter.number == number)
    }

    pub fn port(&self, lane0: u8) -> Option<&Port> {
        self.ports.iter().find(|port| port.lane0 == lane0)
    }

    pub fn downstream_ports(&self) -> impl Iterator<Item = &Port> {
        self.ports.iter().filter(|port| !port.upstream)
    }

    pub fn first(&self, kind: AdapterKind) -> Option<&Adapter> {
        self.adapters.iter().find(|adapter| adapter.kind == kind)
    }

    /// The downstream protocol adapter wired to a port: both are paired in order of increasing
    /// adapter number.
    pub fn paired(&self, kind: AdapterKind, lane0: u8) -> Option<&Adapter> {
        let index = self.downstream_ports().position(|port| port.lane0 == lane0)?;
        self.adapters.iter().filter(|adapter| adapter.kind == kind).nth(index)
    }
}

/// Why a router behind a port did not join the domain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SkipReason {
    /// More than five links from the host router.
    TooDeep,
    /// Not USB4 version 1 or 2 (0 is Thunderbolt 3).
    UnsupportedVersion(u8),
    /// It already has a TopologyID, from this domain (a loop) or another one.
    AlreadyEnumerated,
    /// The port leads to another downstream port: a loop or another domain.
    NotUpstreamFacing,
    /// Its vendor or UUID is blank.
    BadIdentity,
    /// Its UUID is that of a router already in the domain.
    DuplicateUuid,
    /// Its adapter tables contradict each other.
    BadLayout,
    Control(ControlError),
}

impl From<ControlError> for SkipReason {
    fn from(error: ControlError) -> Self {
        match error {
            ControlError::Rejected { code: event::ERR_ENUM | event::ERR_NUA, .. } => {
                SkipReason::NotUpstreamFacing
            }
            other => SkipReason::Control(other),
        }
    }
}

/// A connected port whose router is not in the domain. The port stays locked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Skipped {
    pub parent: Route,
    pub port: u8,
    pub reason: SkipReason,
}

pub(crate) fn read_uuid<T: ControlTransport>(
    control: &mut Control<T>,
    route: Route,
) -> Result<Uuid, ControlError> {
    let mut words = [0; 2];
    control.read(Target::router(route), router::UUID_HIGH, &mut words)?;
    Ok(Uuid((words[0] as u64) << 32 | words[1] as u64))
}

/// Gives the router at `route` its address, then reads what it is made of. `known` tells the
/// UUIDs already in the domain.
pub(crate) fn enumerate<T: ControlTransport>(
    control: &mut Control<T>,
    route: Route,
    known: impl Fn(Uuid) -> bool,
) -> Result<Router, SkipReason> {
    let target = Target::router(route);
    let mut words = [0u32; 5];
    control.read(target, 0, &mut words)?;
    if router::TOPOLOGY_VALID.get(words[3]) != 0 {
        return Err(SkipReason::AlreadyEnumerated);
    }
    let (version, manager_version) = match router::VERSION_MAJOR.get(words[4]) as u8 {
        1 => (Version::V1, 0x10),
        2 => (Version::V2, 0x20),
        other => return Err(SkipReason::UnsupportedVersion(other)),
    };
    let vendor = router::VENDOR.get(words[0]) as u16;
    let uuid = read_uuid(control, route)?;
    if matches!(vendor, 0 | u16::MAX) || matches!(uuid.0, 0 | u64::MAX) {
        return Err(SkipReason::BadIdentity);
    }
    if known(uuid) {
        return Err(SkipReason::DuplicateUuid);
    }

    // One write carries depth, address, manager version and the valid bit (USB4 8.2.1.1).
    router::DEPTH.set(&mut words[1], route.depth() as u32);
    words[2] = route.low();
    router::TOPOLOGY_HIGH.set(&mut words[3], route.high());
    router::TOPOLOGY_VALID.set(&mut words[3], 1);
    router::MANAGER_VERSION.set(&mut words[4], manager_version);
    if router::NOTIFICATION_TIMEOUT.get(words[4]) == 0 {
        router::NOTIFICATION_TIMEOUT.set(&mut words[4], 10);
    }
    control.write(target, 1, &words[1..])?;
    control.wait_for(target, 0, router::ROUTER_READY, 1, READY_US)?;

    let upstream_adapter = router::UPSTREAM_ADAPTER.get(words[1]) as u8;
    let max_adapter = router::MAX_ADAPTER.get(words[1]) as u8;
    let (adapters, ports) = read_adapters(control, route, upstream_adapter, max_adapter)?;
    let upstream_ok = match route {
        Route::HOST => adapters
            .iter()
            .any(|a| a.number == upstream_adapter && a.kind == AdapterKind::HostInterface),
        _ => ports.iter().any(|port| port.upstream),
    };
    if !upstream_ok {
        return Err(SkipReason::BadLayout);
    }
    let buffers = read_buffer_needs(control, route)?;
    Ok(Router {
        route,
        uuid,
        vendor,
        product: router::PRODUCT.get(words[0]) as u16,
        version,
        upstream_adapter,
        adapters,
        ports,
        buffers,
        usb3_on: route == Route::HOST,
        pcie_on: route == Route::HOST,
    })
}

fn read_adapters<T: ControlTransport>(
    control: &mut Control<T>,
    route: Route,
    upstream_adapter: u8,
    max_adapter: u8,
) -> Result<(Vec<Adapter>, Vec<Port>), SkipReason> {
    let mut adapters: Vec<Adapter> = Vec::new();
    let mut ports: Vec<Port> = Vec::new();
    // The lane adapter waiting for its lane 1, which has the next number.
    let mut lane0: Option<(u8, u16)> = None;
    for number in 1..=max_adapter {
        let target = Target::adapter(route, number);
        let mut words = [0u32; 6];
        match control.read(target, 0, &mut words) {
            Ok(()) => {}
            Err(ControlError::Rejected { code: event::ERR_ADDR, .. }) => continue,
            Err(error) => return Err(error.into()),
        }
        let kind = AdapterKind::from_type(adapter::TYPE.get(words[2]));
        if kind == AdapterKind::Unused {
            continue;
        }
        if adapter::NUMBER.get(words[3]) != number as u32 {
            return Err(SkipReason::BadLayout);
        }
        let mut found = Adapter {
            number,
            kind,
            max_input_hop: adapter::MAX_INPUT_HOP.get(words[5]) as u8,
            max_output_hop: adapter::MAX_OUTPUT_HOP.get(words[5]) as u8,
            capability: 0,
        };
        if kind == AdapterKind::Lane {
            if let Some((first, path_buffers)) = lane0.take() {
                // The capabilities of lane 1 are off limits while the lanes are bonded.
                if number != first + 1 {
                    return Err(SkipReason::BadLayout);
                }
                let upstream = first == upstream_adapter;
                ports.push(Port { lane0: first, lane1: number, upstream, path_buffers });
                adapters.push(found);
                continue;
            }
            let control_path = control.read_word(Target::path(route, number), 0)?;
            let total = adapter::TOTAL_BUFFERS.get(words[4]) as u16;
            let reserved = path::CREDITS.get(control_path) as u16;
            lane0 = Some((number, total.saturating_sub(reserved)));
        }
        if kind.carries_tunnels() {
            let id = if kind == AdapterKind::Lane { capability::LANE } else { capability::PROTOCOL };
            found.capability = control.find_capability(target, id)?.ok_or(SkipReason::BadLayout)?;
        }
        adapters.push(found);
    }
    if lane0.is_some() {
        return Err(SkipReason::BadLayout);
    }
    Ok((adapters, ports))
}

fn read_buffer_needs<T: ControlTransport>(
    control: &mut Control<T>,
    route: Route,
) -> Result<BufferNeeds, ControlError> {
    let count = control.operate(route, operation::BUFFER_ALLOCATION, 0)? as usize & 0xff;
    let mut words = [0u32; 16];
    let words = &mut words[..count.min(16)];
    let mut needs = BufferNeeds::default();
    if !words.is_empty() {
        control.read(Target::router(route), router::OPERATION_DATA, words)?;
    }
    for word in words {
        let buffers = Some((*word >> 16) as u16);
        match *word & 0xffff {
            1 => needs.usb3 = buffers,
            2 => needs.display_aux = buffers,
            3 => needs.display_main = buffers,
            4 => needs.pcie = buffers,
            _ => {}
        }
    }
    Ok(needs)
}

/// Turns on the protocols a device router may tunnel (CMG 3.2.3). They cannot change afterwards.
pub(crate) fn configure<T: ControlTransport>(
    control: &mut Control<T>,
    router: &mut Router,
    usb3: bool,
    pcie: bool,
) -> Result<(), ControlError> {
    let target = Target::router(router.route);
    control.update(target, 0, &[
        (router::NOT_TBT3, 1),
        (router::USB3_ON, usb3 as u32),
        (router::PCIE_ON, pcie as u32),
        (router::INTERNAL_HOST_ON, 0),
        (router::HOST_GEN_T, 0),
    ])?;
    control.update(target, 0, &[(router::CONFIGURATION_VALID, 1)])?;
    control.wait_for(target, 0, router::CONFIGURATION_READY, 1, READY_US)?;
    (router.usb3_on, router.pcie_on) = (usb3, pcie);
    Ok(())
}
