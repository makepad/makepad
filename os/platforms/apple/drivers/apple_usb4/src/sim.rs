//! A simulated USB4 fabric for the tests: routers with configuration spaces, routing, hot plug
//! and faults. It has its own register literals from the USB4 specification, so that a wrong
//! constant in [`crate::regs`] fails here, and it panics on writes the specification forbids.

use alloc::boxed::Box;
use alloc::collections::{BTreeMap, VecDeque};
use alloc::vec::Vec;

use crate::control::{ControlTransport, TransportError};
use crate::wire::{Access, Body, Frame, Notification, Packet, PlugAck, Route, Space};

pub const LANE: u32 = 0x00_0001;
pub const HOST_INTERFACE: u32 = 0x00_0002;
pub const PCIE_DOWN: u32 = 0x10_0101;
pub const PCIE_UP: u32 = 0x10_0102;
pub const DP_IN: u32 = 0x0e_0101;
pub const DP_OUT: u32 = 0x0e_0102;
pub const USB3_DOWN: u32 = 0x20_0101;
pub const USB3_UP: u32 = 0x20_0102;

const VALID: u32 = 1 << 31;
const LOCK: u32 = 1 << 31;
const PLUGGED: u32 = 1 << 30;
/// Where the simulated adapters keep their capabilities.
pub const CAP: usize = 0x10;
const PORT_CAP: usize = 0x30;
/// Gen 3, two lanes, CL0.
pub const GEN3_X2: u32 = 0b0100 << 16 | 0b10 << 20 | 2 << 26;

#[derive(Clone)]
pub struct SimAdapter {
    pub kind: u32,
    pub words: Vec<u32>,
    pub paths: Vec<[u32; 2]>,
    child: Option<usize>,
    /// Paths never drain.
    pub stuck: bool,
    /// The port leads to another downstream port: requests get this notification.
    pub peer: Option<u8>,
}

#[derive(Clone)]
pub struct SimRouter {
    pub words: Vec<u32>,
    pub adapters: BTreeMap<u8, SimAdapter>,
    pub buffers: Vec<u32>,
    /// DP IN adapters that hold a stream.
    pub streams: Vec<u8>,
    pub alive: bool,
    /// Drops every request.
    pub silent: bool,
    parent: Option<(usize, u8)>,
    events: VecDeque<(u8, bool)>,
    next_report: u64,
}

impl SimRouter {
    fn upstream(&self) -> u8 {
        (self.words[1] >> 8 & 0x3f) as u8
    }

    fn enumerated(&self) -> bool {
        self.words[3] & VALID != 0
    }

    fn route(&self) -> Route {
        Route::from_words(self.words[3] & 0xff_ffff, self.words[2]).unwrap()
    }

    /// Back to the state after a disconnect.
    fn reset(&mut self) {
        self.words[1] &= !(7 << 20);
        self.words[2] = 0;
        self.words[3] = 0;
        self.words[5] = 0;
        self.words[6] = 0;
        self.events.clear();
        self.streams.clear();
        for adapter in self.adapters.values_mut() {
            adapter.paths.iter_mut().skip(8).for_each(|entry| *entry = [0; 2]);
            adapter.words[4] &= !0x3ff;
        }
    }
}

/// Builds a router. `kinds` are its adapters from number 1.
pub fn router(uuid: u64, version: u32, upstream: u8, kinds: &[u32]) -> SimRouter {
    let mut words = alloc::vec![0u32; 32];
    words[0] = 0x4242_1209;
    words[1] = (upstream as u32) << 8 | (kinds.len() as u32) << 14 | 7 << 24;
    words[4] = 0x0a | version << 29;
    words[7] = (uuid >> 32) as u32;
    words[8] = uuid as u32;
    let mut adapters = BTreeMap::new();
    let mut previous_lane = false;
    for (index, &kind) in kinds.iter().enumerate() {
        let number = index as u8 + 1;
        let mut words = alloc::vec![0u32; 0x50];
        words[1] = CAP as u32;
        words[2] = kind | 1 << 24;
        words[3] = (number as u32) << 20;
        words[5] = 20 | 20 << 11;
        // A vendor capability first: the list is walked, not guessed.
        words[CAP] = (CAP as u32 + 2) | 5 << 8 | 2 << 24;
        let cap = CAP + 2;
        let mut paths = alloc::vec![[0u32; 2]; 21];
        if kind == LANE {
            let second = previous_lane;
            previous_lane = !second;
            words[4] = 120 << 20;
            words[cap] = PORT_CAP as u32 | 1 << 8;
            words[PORT_CAP] = 6 << 8;
            words[cap + 1] = 7 << 26;
            paths[0] = [2 << 17, 0];
        } else {
            words[cap] = 4 << 8;
            words[1 + cap] = 0;
        }
        match kind {
            USB3_DOWN | USB3_UP => words[cap + 4] = 1 << 12,
            // HBR3, four lanes, version 2.
            DP_IN | DP_OUT => words[cap + 4] = 5 | 3 << 4 | 3 << 8 | 2 << 12 | 1 << 26,
            _ => {}
        }
        // The credits of a protocol adapter are the vendor's, and must survive.
        if kind != LANE {
            paths.iter_mut().for_each(|entry| *entry = [5 << 17, 0]);
        }
        adapters.insert(number, SimAdapter { kind, words, paths, child: None, stuck: false, peer: None });
    }
    SimRouter {
        words,
        adapters,
        buffers: alloc::vec![1 | 32 << 16, 2 | 1 << 16, 3 | 18 << 16, 4 | 32 << 16],
        streams: Vec::new(),
        alive: true,
        silent: false,
        parent: None,
        events: VecDeque::new(),
        next_report: 0,
    }
}

/// Two ports (1, 3), host interface 5, DP IN 6 and 7, PCIe 8 and 9, USB3 10 and 11, unused 12.
pub fn host() -> SimRouter {
    router(0xa000_0000_0000_0001, 2, 5, &[
        LANE, LANE, LANE, LANE, HOST_INTERFACE, DP_IN, DP_IN, PCIE_DOWN, PCIE_DOWN, USB3_DOWN,
        USB3_DOWN, 0,
    ])
}

/// Upstream port 1, downstream ports 3 and 5, PCIe up 7, down 8 and 9, USB3 up 10, down 11 and 12,
/// DP OUT 13.
pub fn hub(uuid: u64) -> SimRouter {
    router(uuid, 2, 1, &[
        LANE, LANE, LANE, LANE, LANE, LANE, PCIE_UP, PCIE_DOWN, PCIE_DOWN, USB3_UP, USB3_DOWN,
        USB3_DOWN, DP_OUT,
    ])
}

/// Upstream port 1, PCIe up 3, USB3 up 4, DP OUT 5.
pub fn device(uuid: u64) -> SimRouter {
    router(uuid, 1, 1, &[LANE, LANE, PCIE_UP, USB3_UP, DP_OUT])
}

/// Called before each request with its number.
type Hook = Box<dyn FnMut(&mut Sim, u64)>;

pub struct Sim {
    pub routers: Vec<SimRouter>,
    pub now: u64,
    /// Packets on their way to the manager.
    pub inbox: VecDeque<Frame>,
    pub requests: u64,
    pub writes: u64,
    /// Replies to lose from now on.
    pub lose: usize,
    pub hook: Option<Hook>,
}

impl Sim {
    pub fn new(mut host: SimRouter) -> Sim {
        host.words[6] = 0;
        Sim {
            routers: alloc::vec![host],
            now: 0,
            inbox: VecDeque::new(),
            requests: 0,
            writes: 0,
            lose: 0,
            hook: None,
        }
    }

    /// Connects a router and returns its index. Its port reports it if the parent is enumerated.
    pub fn plug(&mut self, parent: usize, port: u8, mut router: SimRouter) -> usize {
        router.parent = Some((parent, port));
        router.adapters.get_mut(&1).unwrap().words[CAP + 3] = GEN3_X2;
        self.routers.push(router);
        let child = self.routers.len() - 1;
        self.connect(parent, port, child);
        child
    }

    fn connect(&mut self, parent: usize, port: u8, child: usize) {
        let above = &mut self.routers[parent];
        let lane = above.adapters.get_mut(&port).unwrap();
        assert!(lane.kind == LANE && lane.child.is_none());
        lane.child = Some(child);
        lane.words[4] |= PLUGGED | LOCK;
        lane.words[CAP + 3] = GEN3_X2;
        if above.enumerated() {
            above.events.push_back((port, false));
        }
    }

    /// Pulls the cable below a port. Everything behind it is gone.
    pub fn unplug(&mut self, parent: usize, port: u8) {
        let Some(child) = self.disconnect(parent, port) else { return };
        let mut gone = alloc::vec![child];
        while let Some(index) = gone.pop() {
            self.routers[index].alive = false;
            gone.extend(self.routers[index].adapters.values().filter_map(|adapter| adapter.child));
        }
    }

    fn disconnect(&mut self, parent: usize, port: u8) -> Option<usize> {
        let above = &mut self.routers[parent];
        let lane = above.adapters.get_mut(&port).unwrap();
        let child = lane.child.take()?;
        lane.words[4] = lane.words[4] & !PLUGGED | LOCK;
        lane.words[CAP + 3] = 7 << 26;
        if above.enumerated() {
            above.events.push_back((port, true));
        }
        Some(child)
    }

    /// Reports a hot-plug event of a DisplayPort adapter.
    pub fn plug_display(&mut self, index: usize, adapter: u8, plugged: bool) {
        let router = &mut self.routers[index];
        let words = &mut router.adapters.get_mut(&adapter).unwrap().words;
        words[4] = words[4] & !PLUGGED | if plugged { PLUGGED } else { 0 };
        router.events.push_back((adapter, !plugged));
    }

    pub fn deliver(&mut self, route: Route, body: Body) {
        self.inbox.push_back(Frame::encode(&Packet { route, to_manager: true, body }).unwrap());
    }

    /// Enabled path entries of live routers as (router, ingress, hop, egress, output hop).
    pub fn live_paths(&self) -> Vec<(usize, u8, u8, u8, u8)> {
        let mut found = Vec::new();
        for (index, router) in self.routers.iter().enumerate().filter(|(_, router)| router.alive) {
            for (&number, adapter) in &router.adapters {
                for (hop, entry) in adapter.paths.iter().enumerate().filter(|(_, e)| e[0] & VALID != 0) {
                    let egress = (entry[0] >> 11 & 0x3f) as u8;
                    found.push((index, number, hop as u8, egress, (entry[0] & 0x7f) as u8));
                }
            }
        }
        found
    }

    /// Every path and enable bit, to show that a refusal touched nothing.
    pub fn snapshot(&self) -> Vec<(Vec<u32>, Vec<[u32; 2]>)> {
        let adapters = self.routers.iter().flat_map(|router| router.adapters.values());
        adapters.map(|adapter| (adapter.words.clone(), adapter.paths.clone())).collect()
    }

    /// Follows a packet from a protocol adapter to where the path tables take it.
    pub fn follow(&self, mut index: usize, mut adapter: u8, mut hop: u8) -> Option<(usize, u8, u8)> {
        loop {
            let router = &self.routers[index];
            let entry = router.adapters[&adapter].paths[hop as usize];
            if !router.alive || entry[0] & VALID == 0 {
                return None;
            }
            let (egress, output) = ((entry[0] >> 11 & 0x3f) as u8, (entry[0] & 0x7f) as u8);
            if router.adapters[&egress].kind != LANE {
                return Some((index, egress, output));
            }
            (index, adapter) = match router.parent {
                Some(above) if egress == router.upstream() => above,
                _ => {
                    let child = router.adapters[&egress].child?;
                    (child, self.routers[child].upstream())
                }
            };
            hop = output;
        }
    }

    /// Rules that hold at any moment: no two paths share an egress hop, and no adapter promises more
    /// buffers than it has.
    pub fn check(&self) {
        let mut seen = Vec::new();
        for (index, _, _, egress, output) in self.live_paths() {
            assert!(!seen.contains(&(index, egress, output)), "two paths share a hop");
            seen.push((index, egress, output));
        }
        for adapter in self.routers.iter().flat_map(|router| router.adapters.values()) {
            if adapter.kind == LANE {
                let valid = adapter.paths.iter().skip(8).filter(|entry| entry[0] & VALID != 0);
                let credits: u32 = valid.map(|entry| entry[0] >> 17 & 0x7f).sum();
                let total = adapter.words[4] >> 20 & 0x3ff;
                assert!(credits + (adapter.words[4] & 0x3ff) + 2 <= total, "buffers oversubscribed");
            }
        }
    }

    fn notify(&mut self, route: Route, code: u8, info: u8) {
        self.reply(route, Body::Notification(Notification {
            code,
            info,
            sequence: false,
            ack: PlugAck::None,
        }));
    }

    fn reply(&mut self, route: Route, body: Body) {
        if self.lose > 0 {
            self.lose -= 1;
        } else {
            self.deliver(route, body);
        }
    }

    /// Routes a downstream packet as USB4 6.4.3.2 does, to a router or an error notification.
    fn locate(&mut self, route: Route, space: Option<Space>) -> Option<usize> {
        let mut index = 0;
        loop {
            let router = &self.routers[index];
            if !router.alive || router.silent {
                return None;
            }
            if !router.enumerated() {
                return (space == Some(Space::Router)).then_some(index);
            }
            let own = router.route();
            let egress = route.adapter_at(own.depth());
            if egress == 0 {
                return Some(index);
            }
            let Some(adapter) = router.adapters.get(&egress).filter(|a| a.kind == LANE) else {
                self.notify(own, 4, egress);
                return None;
            };
            match (adapter.child, adapter.peer) {
                _ if adapter.words[4] & PLUGGED == 0 => {
                    self.notify(own, 0, egress);
                    return None;
                }
                _ if adapter.words[4] & LOCK != 0 => {
                    self.notify(own, 15, egress);
                    return None;
                }
                (_, Some(code)) => {
                    self.notify(route, code, 0);
                    return None;
                }
                (Some(child), _) => index = child,
                (None, None) => return None,
            }
        }
    }

    fn read(&mut self, index: usize, access: Access) -> Result<Vec<u32>, u8> {
        let router = &self.routers[index];
        let range = access.address as usize..access.address as usize + access.count as usize;
        if access.space == Space::Router {
            return router.words.get(range).map(|words| words.to_vec()).ok_or(2);
        }
        // An adapter of type 0 answers as one that does not exist.
        let adapter = router.adapters.get(&access.adapter).filter(|a| a.kind != 0).ok_or(2)?;
        if access.space == Space::Adapter {
            return adapter.words.get(range).map(|words| words.to_vec()).ok_or(2);
        }
        let mut words: Vec<u32> = adapter.paths.iter().flatten().copied().collect();
        if adapter.stuck {
            words.iter_mut().skip(1).step_by(2).for_each(|word| *word |= 1 << 28);
        }
        words.get(range).map(|words| words.to_vec()).ok_or(2)
    }

    fn write(&mut self, index: usize, access: Access, data: &[u32]) -> Result<(), u8> {
        self.writes += 1;
        let address = access.address as usize;
        let router = &mut self.routers[index];
        match access.space {
            Space::Router if address == 1 => {
                assert_eq!(data.len(), 4, "one write enumerates a router");
                assert!(!router.enumerated(), "DW1 to DW3 are fixed once the address is valid");
                assert_eq!((data[0] ^ router.words[1]) & !(7 << 20), 0, "read-only fields changed");
                assert_eq!(data[3] >> 24, router.words[4] >> 24, "USB4 version must be kept");
                assert_eq!(data[3] >> 12 & 0xf, router.words[4] >> 29, "wrong manager version");
                assert_ne!(data[3] & 0xff, 0, "notification timeout of 0");
                router.words[1..5].copy_from_slice(data);
                assert!(router.enumerated());
                assert_eq!(router.words[1] >> 20 & 7, router.route().depth() as u32);
                router.words[6] |= 1 << 24;
                let upstream = router.upstream();
                for (&number, adapter) in &mut router.adapters {
                    if adapter.kind == LANE && number != upstream {
                        adapter.words[4] |= LOCK;
                    }
                }
            }
            Space::Router => {
                assert!(router.enumerated(), "only enumeration may write to a fresh router");
                let old = router.words[5];
                router.words[address..address + data.len()].copy_from_slice(data);
                if address == 5 {
                    assert!(index != 0, "the host router has no tunnel configuration");
                    assert!(old >> 31 == 0, "the configuration is fixed once valid");
                    if data[0] >> 31 != 0 {
                        assert_eq!(old, data[0] & !(1 << 31), "set the fields before the valid bit");
                        router.words[6] |= 1 << 25;
                    }
                }
                if address == 26 && data[0] >> 31 != 0 {
                    self.operate(index);
                }
            }
            Space::Adapter => self.write_adapter(index, access.adapter, address, data),
            Space::Path => {
                assert_eq!((address % 2, data.len()), (0, 2), "a path entry is written whole");
                assert!(address >= 16, "path {} is not the manager's", address / 2);
                let routes: Vec<u8> = router.adapters.keys().copied().collect();
                let configured = index == 0 || router.words[6] & 1 << 25 != 0;
                let adapter = router.adapters.get_mut(&access.adapter).ok_or(2u8)?;
                let entry = adapter.paths.get_mut(address / 2).ok_or(2u8)?;
                if data[0] & VALID != 0 {
                    assert!(configured, "path through an unconfigured router");
                    // A retry repeats the write.
                    let same = entry[..] == *data;
                    assert!(same || entry[0] & VALID == 0, "an enabled path entry changed");
                    assert_ne!(data[1] & 0xf, 0, "weight 0");
                    assert_ne!(data[1] >> 8 & 7, 0, "priority 0");
                    assert!(data[0] & 0x7f >= 8, "reserved hop ID");
                    assert!(routes.contains(&((data[0] >> 11 & 0x3f) as u8)));
                } else {
                    assert_eq!(data[0], entry[0] & !VALID, "closing a path changes only its valid bit");
                }
                if adapter.kind != LANE {
                    assert_eq!((data[0] ^ entry[0]) & 0x7f << 17, 0, "vendor credits changed");
                    assert_eq!((data[1] ^ entry[1]) & 5 << 24, 0, "vendor flow control changed");
                }
                // Pending Packets is read-only.
                *entry = [data[0], data[1] & !(1 << 28)];
            }
            Space::Counters => return Err(2),
        }
        Ok(())
    }

    fn write_adapter(&mut self, index: usize, number: u8, address: usize, data: &[u32]) {
        let adapter = self.routers[index].adapters.get_mut(&number).unwrap();
        assert_eq!(data.len(), 1);
        let (old, new) = (adapter.words[address], data[0]);
        let cap = CAP + 2;
        if address == 4 {
            assert_eq!((old ^ new) & 0x7ff0_0000, 0, "read-only fields changed");
            assert_eq!(adapter.kind, LANE);
        }
        adapter.words[address] = new;
        let is_enable = address == cap && new >> 31 != 0;
        match adapter.kind {
            PCIE_DOWN | PCIE_UP if is_enable => {
                let configured = index == 0 || self.routers[index].words[5] >> 24 & 1 != 0;
                assert!(configured, "PCIe enabled on a router that was told it stays off");
                let path = self.routers[index].adapters[&number].paths[8];
                assert_ne!(path[0] & VALID, 0, "PCIe enabled before its path");
            }
            USB3_DOWN | USB3_UP if address == cap => {
                assert_ne!(new & 1 << 30, 0, "the enable bit needs the valid bit");
            }
            DP_OUT if address == cap + 6 && new & 1 << 25 != 0 => {
                assert_ne!(new & 1 << 26, 0, "handshake before the USB4 flag");
                adapter.words[address] &= !(1 << 25);
            }
            LANE if address == PORT_CAP + 19 && (old ^ new) & 1 != 0 => {
                if new & 1 != 0 {
                    // The router stays on the cable: remember it while the port is down.
                    let child = self.disconnect(index, number);
                    self.routers[index].adapters.get_mut(&number).unwrap().words[0] =
                        child.unwrap() as u32;
                } else {
                    let child = self.routers[index].adapters[&number].words[0] as usize;
                    self.routers[child].reset();
                    self.connect(index, number, child);
                }
            }
            _ => {}
        }
    }

    fn operate(&mut self, index: usize) {
        let router = &mut self.routers[index];
        let adapter = router.words[25] as u8;
        let status = match router.words[26] & 0xffff {
            0x11 if router.streams.contains(&adapter) || router.streams.len() < 2 => {
                router.streams.retain(|&number| number != adapter);
                router.streams.push(adapter);
                0
            }
            0x11 => 1 << 24,
            0x12 => {
                router.streams.retain(|&number| number != adapter);
                0
            }
            0x33 => {
                let count = router.buffers.len();
                router.words[9..9 + count].copy_from_slice(&router.buffers.clone());
                router.words[25] = count as u32;
                0
            }
            _ => 1 << 30,
        };
        router.words[26] = router.words[26] & 0xffff | status;
    }
}

impl ControlTransport for Sim {
    fn send(&mut self, frame: &Frame) -> Result<(), TransportError> {
        self.now += 20;
        let packet = frame.decode().expect("the manager sends valid packets");
        assert!(!packet.to_manager);
        let route = packet.route;
        let (access, data) = match packet.body {
            Body::ReadRequest(access) => (access, None),
            Body::WriteRequest(access, data) => (access, Some(data)),
            Body::Notification(note) => {
                assert_eq!(note.code, 7);
                if let Some(index) = self.locate(route, None) {
                    let events = &mut self.routers[index].events;
                    if events.front() == Some(&(note.info, note.ack == PlugAck::Unplug)) {
                        events.pop_front();
                        self.routers[index].next_report = 0;
                    }
                }
                return Ok(());
            }
            Body::NotificationAck => return Ok(()),
            other => panic!("unexpected {other:?}"),
        };
        self.requests += 1;
        if let Some(mut hook) = self.hook.take() {
            hook(self, self.requests);
            self.hook = Some(hook);
        }
        let Some(index) = self.locate(route, Some(access.space)) else { return Ok(()) };
        let mut reply = access;
        match data {
            None => match self.read(index, access) {
                Ok(words) => {
                    if access.space == Space::Router {
                        reply.adapter = self.routers[index].upstream();
                    }
                    self.reply(route, Body::ReadResponse(reply, &words));
                }
                Err(code) => self.notify(route, code, access.adapter),
            },
            Some(data) => match self.write(index, access, data) {
                Ok(()) => self.reply(route, Body::WriteResponse(reply)),
                Err(code) => self.notify(route, code, access.adapter),
            },
        }
        Ok(())
    }

    fn receive(&mut self, deadline_us: u64) -> Result<Option<Frame>, TransportError> {
        if self.inbox.is_empty() {
            // Routers repeat their first event every 10 ms until it is acknowledged.
            let ready = self.routers.iter().enumerate().filter(|(_, router)| {
                router.alive && !router.silent && router.enumerated() && !router.events.is_empty()
            });
            let next = ready.map(|(index, router)| (router.next_report.max(self.now), index)).min();
            if let Some((at, index)) = next.filter(|&(at, _)| at <= deadline_us.max(self.now)) {
                self.now = at;
                let router = &mut self.routers[index];
                router.next_report = at + 10_000;
                let (adapter, unplug) = router.events[0];
                let route = router.route();
                self.deliver(route, Body::HotPlug { adapter, unplug });
            }
        }
        if self.inbox.is_empty() {
            self.now = self.now.max(deadline_us);
        } else {
            self.now += 5;
        }
        Ok(self.inbox.pop_front())
    }

    fn now_us(&self) -> u64 {
        self.now
    }

    fn sleep_us(&mut self, us: u64) {
        self.now += us;
    }
}
