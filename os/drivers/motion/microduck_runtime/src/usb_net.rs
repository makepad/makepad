//! `DuckLinkV2` datagrams over Ethernet, ARP, IPv4 and UDP. It answers ARP and ping by itself.
//!
//! One datagram holds one or more whole messages, or none at all: an empty one only says that the
//! sender is still there. Pictures are longer than a datagram and go out in parts, see
//! [`crate::fragment`].
//!
//! [`DuckTransport`] is what the runtime needs of a link. A Wi-Fi driver that moves Ethernet frames
//! gives an [`EthernetPort`] and gets the rest from [`UdpLink`].

use makepad_os_core::drv::{Clock, Mmio};
use makepad_os_core::net_proto::{self, auto_reply, build_udp, parse_frame, Endpoint, NetError, Packet};
use makepad_os_core::net_proto::{ETHERTYPE_ARP, ETH_HDR_LEN, ETH_MAX_FRAME, MAC_BROADCAST, UDP_MAX_PAYLOAD};
use usb_dwc3_gadget::{Error, GadgetDma, UsbGadget};

/// The most that a datagram carries.
pub const DATAGRAM: usize = UDP_MAX_PAYLOAD;
pub const DEFAULT_PORT: u16 = 7788;
const _: () = assert!(duck_ctl::wire::STATE_FRAME <= DATAGRAM);

/// A link that moves whole datagrams, or loses them.
pub trait DuckTransport {
    fn is_up(&self) -> bool;
    /// Hands the next datagram and its sender to `take`. False once nothing waits; what is not for
    /// the duck counts as something.
    fn receive(&mut self, take: &mut dyn FnMut(&Endpoint, &[u8])) -> bool;
    /// False if there is no room now.
    fn send(&mut self, to: &Endpoint, datagram: &[u8]) -> bool;
}

/// A device that moves Ethernet frames without waiting, their check sequence left out.
pub trait EthernetPort {
    fn link_up(&self) -> bool;
    fn send_frame(&mut self, frame: &[u8]) -> bool;
    /// Hands the oldest frame to `take` and forgets it. False if there is none.
    fn receive_frame(&mut self, take: impl FnOnce(&[u8])) -> bool;
}

impl<M: Mmio, D: GadgetDma, C: Clock> EthernetPort for UsbGadget<'_, M, D, C> {
    fn link_up(&self) -> bool {
        UsbGadget::link_up(self)
    }
    fn send_frame(&mut self, frame: &[u8]) -> bool {
        UsbGadget::send_frame(self, frame)
    }
    fn receive_frame(&mut self, take: impl FnOnce(&[u8])) -> bool {
        UsbGadget::receive_frame(self, |frame| {
            take(frame);
            true
        })
    }
}

/// When a USB port that left the bus is to come back. It tells of its end only once and is silent from
/// then on, so every poll's answer belongs here.
pub struct Reconnect {
    due_ns: Option<u64>,
}

impl Reconnect {
    pub const PERIOD_NS: u64 = 1_000_000_000;

    /// Due at once: the port was never on the bus.
    pub const fn new() -> Self {
        Self { due_ns: Some(0) }
    }

    pub fn is_due(&self, now_ns: u64) -> bool {
        self.due_ns.is_some_and(|due_ns| now_ns >= due_ns)
    }

    /// When the port is to come back. `None` while it is on the bus: then its events are worth a wait.
    pub fn due_ns(&self) -> Option<u64> {
        self.due_ns
    }

    /// Takes the answer of a `connect`.
    pub fn tried(&mut self, now_ns: u64, connected: bool) {
        self.due_ns = (!connected).then(|| now_ns.saturating_add(Self::PERIOD_NS));
    }

    /// Takes the answer of a `poll`, and whether the controller still runs. True if that is news.
    pub fn polled(&mut self, now_ns: u64, answer: Result<(), Error>, running: bool) -> bool {
        // After a lost transfer the port goes on.
        let is_lost = !running || !matches!(answer, Ok(()) | Err(Error::Transfer { .. }));
        let is_news = is_lost && self.due_ns.is_none();
        if is_news {
            self.tried(now_ns, false);
        }
        is_news
    }
}

impl Default for Reconnect {
    fn default() -> Self {
        Self::new()
    }
}

/// The duck's own address and its network.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NetConfig {
    local: Endpoint,
    prefix: u8,
}

impl NetConfig {
    /// `None` for an address that no station can have in a network of that size.
    pub fn new(mac: [u8; 6], ip: [u8; 4], prefix: u8, port: u16) -> Option<Self> {
        let config = Self { local: Endpoint::new(mac, ip, port), prefix };
        let fits = (8..=30).contains(&prefix) && port != 0 && mac[0] & 1 == 0 && mac != [0; 6];
        (fits && config.is_station(ip)).then_some(config)
    }

    /// 192.0.2.2/24 on [`DEFAULT_PORT`], unless `args` say otherwise with `duck.ip=a.b.c.d/n` or
    /// `duck.port=n`. `None` if they say something that cannot be.
    pub fn from_args(mac: [u8; 6], args: &str) -> Option<Self> {
        let (mut ip, mut prefix, mut port) = ([192, 0, 2, 2], 24, DEFAULT_PORT);
        for arg in args.split_ascii_whitespace() {
            if let Some(value) = arg.strip_prefix("duck.ip=") {
                let (address, bits) = value.split_once('/')?;
                ip = address.parse::<core::net::Ipv4Addr>().ok()?.octets();
                prefix = bits.parse().ok()?;
            } else if let Some(value) = arg.strip_prefix("duck.port=") {
                port = value.parse().ok()?;
            }
        }
        Self::new(mac, ip, prefix, port)
    }

    pub fn local(&self) -> &Endpoint {
        &self.local
    }

    /// An address that one station in this network can have.
    fn is_station(&self, ip: [u8; 4]) -> bool {
        let hosts = u32::MAX >> self.prefix;
        let (ip, own) = (u32::from_be_bytes(ip), u32::from_be_bytes(self.local.ip));
        let first = ip >> 24;
        ip & !hosts == own & !hosts && ip & hosts != 0 && ip & hosts != hosts && first != 0 && first != 127 && first < 224
    }

    fn is_neighbour(&self, from: &Endpoint) -> bool {
        self.is_station(from.ip) && from.ip != self.local.ip && self.is_other(from.mac)
    }

    /// The address of one other station.
    fn is_other(&self, mac: [u8; 6]) -> bool {
        mac[0] & 1 == 0 && mac != [0; 6] && mac != self.local.mac
    }
}

/// What came and went. All wrap.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NetCounters {
    pub received: u32,
    /// Datagrams for the duck.
    pub datagrams: u32,
    /// ARP and ping answered.
    pub answered: u32,
    pub truncated: u32,
    pub oversize: u32,
    /// A wrong checksum, or a datagram without one: nothing unchecked may move a robot.
    pub bad_checksum: u32,
    /// From an address that no neighbour can have.
    pub bad_source: u32,
    /// Well formed, for another station, port or protocol.
    pub not_ours: u32,
    pub sent: u32,
    /// Refused by the port: no link, or no room.
    pub unsent: u32,
}

/// What a frame turned out to be.
enum Taken<'f> {
    Datagram(Endpoint, &'f [u8]),
    /// An answer of this length lies in the frame buffer.
    Answer(usize),
    Nothing,
}

/// One UDP port on one Ethernet interface.
pub struct UdpLink {
    config: NetConfig,
    pub counters: NetCounters,
    ident: u16,
    /// The frame that is being built.
    frame: [u8; ETH_MAX_FRAME],
}

impl UdpLink {
    pub const fn new(config: NetConfig) -> Self {
        let counters = NetCounters {
            received: 0, datagrams: 0, answered: 0, truncated: 0, oversize: 0, bad_checksum: 0, bad_source: 0, not_ours: 0, sent: 0, unsent: 0,
        };
        Self { config, counters, ident: 0, frame: [0; ETH_MAX_FRAME] }
    }

    pub fn config(&self) -> &NetConfig {
        &self.config
    }

    /// Together with the port that carries it, a transport.
    pub fn on<'a, P: EthernetPort>(&'a mut self, port: &'a mut P) -> UdpPort<'a, P> {
        UdpPort { link: self, port }
    }

    fn next_ident(&mut self) -> u16 {
        self.ident = self.ident.wrapping_add(1);
        self.ident
    }

    fn take<'f>(&mut self, frame: &'f [u8]) -> Taken<'f> {
        let mut count = |counter: fn(&mut NetCounters) -> &mut u32| {
            let counter = counter(&mut self.counters);
            *counter = counter.wrapping_add(1);
            Taken::Nothing
        };
        count(|c| &mut c.received);
        if frame.len() > ETH_MAX_FRAME {
            return count(|c| &mut c.oversize);
        }
        let Some((to, rest)) = frame.split_first_chunk::<6>().filter(|(_, rest)| rest.len() >= ETH_HDR_LEN - 6) else {
            return count(|c| &mut c.truncated);
        };
        let is_arp = rest[6..8] == ETHERTYPE_ARP.to_be_bytes();
        if *to != self.config.local.mac && !(is_arp && *to == MAC_BROADCAST) {
            return count(|c| &mut c.not_ours);
        }
        let packet = match parse_frame(frame) {
            Ok(packet) => packet,
            Err(NetError::Truncated) => return count(|c| &mut c.truncated),
            Err(NetError::BadChecksum) => return count(|c| &mut c.bad_checksum),
        };
        let local = self.config.local;
        let (from, dst_ip) = match packet {
            // Who looks for a free address has none yet, and asks from 0.0.0.0.
            Packet::Arp { sender_mac, sender_ip: [0, 0, 0, 0], target_ip, .. } if self.config.is_other(sender_mac) && rest[..6] == sender_mac => {
                (None, target_ip)
            }
            Packet::Arp { sender_mac, sender_ip, target_ip, .. } => (Some(Endpoint::new(sender_mac, sender_ip, 0)), target_ip),
            Packet::Icmp { src, dst, .. } | Packet::Udp { src, dst, .. } => (Some(src), dst.ip),
            Packet::Tcp { .. } | Packet::Other => return count(|c| &mut c.not_ours),
        };
        if dst_ip != local.ip {
            return count(|c| &mut c.not_ours);
        }
        // An ARP body that names another station than its frame would redirect the answers.
        if from.is_some_and(|from| !self.config.is_neighbour(&from) || rest[..6] != from.mac) {
            return count(|c| &mut c.bad_source);
        }
        if let Packet::Udp { src, dst, payload } = packet {
            if dst.port != local.port {
                return count(|c| &mut c.not_ours);
            }
            if src.port == 0 {
                return count(|c| &mut c.bad_source);
            }
            let header = ETH_HDR_LEN + usize::from(frame[ETH_HDR_LEN] & 15) * 4;
            if frame[header + 6..header + 8] == [0, 0] {
                return count(|c| &mut c.bad_checksum);
            }
            count(|c| &mut c.datagrams);
            return Taken::Datagram(src, payload);
        }
        let ident = self.next_ident();
        match auto_reply(&local, &packet, ident, &mut self.frame) {
            Some(len) => Taken::Answer(len),
            None => {
                self.counters.not_ours = self.counters.not_ours.wrapping_add(1);
                Taken::Nothing
            }
        }
    }

    fn note_sent(&mut self, sent: bool) -> bool {
        let counter = if sent { &mut self.counters.sent } else { &mut self.counters.unsent };
        *counter = counter.wrapping_add(1);
        sent
    }
}

pub struct UdpPort<'a, P> {
    link: &'a mut UdpLink,
    port: &'a mut P,
}

impl<P: EthernetPort> DuckTransport for UdpPort<'_, P> {
    fn is_up(&self) -> bool {
        self.port.link_up()
    }

    fn receive(&mut self, take: &mut dyn FnMut(&Endpoint, &[u8])) -> bool {
        let Self { link, port } = self;
        let mut answer = None;
        let received = port.receive_frame(|frame| match link.take(frame) {
            Taken::Datagram(from, payload) => take(&from, payload),
            Taken::Answer(len) => answer = Some(len),
            Taken::Nothing => {}
        });
        if let Some(len) = answer {
            let sent = port.send_frame(&link.frame[..len]);
            if link.note_sent(sent) {
                link.counters.answered = link.counters.answered.wrapping_add(1);
            }
        }
        received
    }

    fn send(&mut self, to: &Endpoint, datagram: &[u8]) -> bool {
        let Self { link, port } = self;
        let ident = link.next_ident();
        let local = link.config.local;
        let sent = port.link_up()
            && build_udp(&mut link.frame, &local, to, ident, datagram).is_some_and(|len| port.send_frame(&link.frame[..len]));
        link.note_sent(sent)
    }
}

const _: () = assert!(net_proto::UDP_MAX_PAYLOAD == 1472);
