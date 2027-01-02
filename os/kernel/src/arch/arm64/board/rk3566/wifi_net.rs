//! From a station interface to a robot that answers over Wi-Fi: it looks for the saved networks, joins the
//! best of them, gets an address and then serves ARP, ping and `DuckLinkV2` until its time is up. With a
//! [`Service`] it also answers on [`OTA_PORT`], keeps its address, and looks for a network again whenever it
//! has lost the one it had.
//!
//! In order, with a line in the log for each:
//!
//! 1. the common channels, then the others if none of the saved networks is there;
//! 2. the association and the four messages of WPA2, network after network until one works;
//! 3. an address over DHCP;
//! 4. [`UdpLink`] and the caller's [`IoCore`], sound and pictures, as on the USB port. It stays the same one on every network, so
//!    what it knows of the motion core outlasts a lost link. Without a motion core at its other end, whatever
//!    would move the robot is answered with a refusal. Ahead of that the robot tells everyone three times
//!    which address it has, as their tables may still name another station for it.
//!
//! The lines have numbers, results and the robot's own IPv4 setup, never a network's name or address, a key
//! or what a frame holds. Nothing here is sent before the robot knows a saved network to be there, but for
//! the search for hidden ones, which says their names aloud and is the last resort.
#![forbid(unsafe_code)]

use super::{sdio::Rk3566SdioHost, wifi_ota::{self, Live, ANSWER_BYTES, OTA_PORT}, wifi_pmk::{Candidate, Candidates, WifiProfileList}};
use core::{fmt, ops::Range};
use makepad_os_core::net_proto::{build_arp, build_udp, parse_frame, Endpoint, Packet, ARP_OP_REPLY, ARP_OP_REQUEST, ETHERTYPE_ARP, ETHERTYPE_IPV4, ETH_MAX_FRAME, IP_PROTO_ICMP, IP_PROTO_UDP, MAC_BROADCAST};
use makepad_os_net::{crypto::Sha256, dhcp::{DhcpClient, DhcpLease, DhcpState, DHCP_CLIENT_PORT, DHCP_SERVER_PORT}, wifi_wpa::{FullMacWpa2Handshake, HandshakeStep, WifiError}};
use makepad_os_rk3399_soc::mmio::MmioSpace;
use microduck_runtime::{AudioStream, EthernetPort, H264Stream, IoCore, NetConfig, NoCamera, UdpLink, usb_net::DEFAULT_PORT};
use wireless::sdio::{wq9201s::{boot::{BootFault, WqScratch}, gate3::{Band, ChanDef, Gate3Error, Gate3Fault, ScanConfig, ScanEntry, CHANNELS, SCAN_SSIDS},
    gate4::{ConnectConfig, Gate4Error, Gate4Fault, RxEvent, GROUP_STATION, RSN_WPA2_PSK_CCMP}, wire::{EAPOL, ETH_HEADER}, Operational}, HostError, SdioHost};

/// The bytes of the one buffer between the chip and the driver, and of a [`FrameQueue`] that never overflows:
/// what a burst holds of frames is shorter than the burst.
pub const BURST: usize = 65_536;
/// Room for the access points of one step of the search.
pub const ENTRIES: usize = 64;

const MS: u64 = 1_000_000;
/// For each message of the access point. It repeats its own about every second.
const MESSAGE_NS: u64 = 5_000 * MS;
/// For the word that message 4 arrived.
const SENT_NS: u64 = 300 * MS;
/// For a repeated message 3, after word that message 4 did not arrive.
const REPEAT_NS: u64 = 1_500 * MS;
const LEASE_NS: u64 = 10_000 * MS;
/// No network is tried with less time than this left.
const JOIN_LEFT_NS: u64 = 4_000 * MS;
/// For what the last exchange of the window still does.
const LATE_US: u64 = 500_000;
/// Longer than any message of the handshake that is sent, or comes with an association.
const EAPOL_ROOM: usize = 256;
/// Bursts taken at once ahead of a request, which drops what comes with its answer.
const DRAINED: usize = 16;
/// Faults of the bus or the framing that the live window outlasts.
const MOST_FAULTS: u32 = 8;
/// Faults further apart than this do not add up.
const FAULTS_APART_NS: u64 = 60_000 * MS;
/// How many parts of a burst that did not parse are described in the log.
const ODD_TOLD: u32 = 3;
/// How often, and how far apart, the robot tells its address.
const ANNOUNCED: u32 = 3;
const ANNOUNCE_NS: u64 = 100 * MS;
/// When [`Service::online`] is asked again.
const ONLINE_NS: u64 = 10_000 * MS;
/// After this silence the gateway is asked for its address, and again this much later.
const QUIET_NS: u64 = 10_000 * MS;
const ASK_NS: u64 = 5_000 * MS;
/// The link is lost after this much silence. A gateway that never answered gets longer.
const LOST_NS: u64 = 30_000 * MS;
const LOST_UNPROVEN_NS: u64 = 120_000 * MS;
/// Between two looks for a network, doubled each time none is joined.
const PAUSE_NS: u64 = 1_000 * MS;
const MOST_PAUSE_NS: u64 = 32_000 * MS;
/// The end of a boot that stays. It still fits in nanoseconds.
pub const FOREVER_US: u64 = u64::MAX / 1000;

/// The parts of [`CHANNELS`] heard first, about 1.8 s in all: 36 to 48, which most networks at 5 GHz use, then
/// 1 to 11.
const COMMON: [Range<usize>; 3] = [14..18, 0..6, 6..11];
/// Then the rest, about 2.9 s: 12 to 14, and everything from 52 on.
const OTHERS: [Range<usize>; 4] = [11..14, 18..25, 25..32, 32..39];
/// The channels that are free to send on at once.
const FREE: Range<usize> = 0..11;
const _: () = {
    assert!(CHANNELS[14].freq == 5180 && CHANNELS[17].freq == 5240 && CHANNELS[10].freq == 2462 && CHANNELS[10].flags == 0 && CHANNELS[11].flags == ChanDef::NO_IR);
    assert!(CHANNELS.len() == 39);
};

/// The longest wait for the chip on a working link. The motion core ends one after each of its steps, see
/// `irq_line::DeviceLine::wake`. This is for a boot without one, and for an interrupt that does not come.
const LOOK_NS: u64 = 15 * MS;
/// The chip is kept awake for this long after the last frame that went out.
const TX_AWAKE_NS: u64 = 50 * MS;
/// After so many interrupts in a row that brought nothing, the card is not listened to until it has something:
/// a line that is stuck would take all of a core.
const MOST_FALSE_ALARMS: u32 = 8;

/// A host with the clock that everything here goes by.
pub trait TimedHost: SdioHost {
    fn now_ns(&self) -> u64;
    /// Waits `ns` at most, or until somebody wakes this thread. The card does not, unlike in
    /// [`SdioHost::wait_irq`].
    fn sleep(&mut self, ns: u64) -> Result<(), HostError>;
    /// No command starts from `us` on.
    fn set_deadline_us(&mut self, us: u64);
}

impl<M: MmioSpace + Copy> TimedHost for Rk3566SdioHost<M> {
    fn now_ns(&self) -> u64 { self.io.now_us() * 1000 }
    fn sleep(&mut self, ns: u64) -> Result<(), HostError> {
        match self.line.filter(|line| line.can_park()) {
            Some(line) => {
                line.sleep(ns);
                Ok(())
            }
            None => self.delay_us(ns.div_ceil(1000).min(1000) as u32),
        }
    }
    fn set_deadline_us(&mut self, us: u64) { self.deadline_us = Some(us); }
}

/// The Ethernet frames of one burst, oldest first, each behind its length. It is filled only once it is
/// empty, so with [`BURST`] bytes it loses nothing.
pub struct FrameQueue<'a> {
    bytes: &'a mut [u8],
    next: usize,
    end: usize,
}

impl<'a> FrameQueue<'a> {
    pub fn new(bytes: &'a mut [u8]) -> Self { Self { bytes, next: 0, end: 0 } }

    pub fn is_empty(&self) -> bool { self.next == self.end }
    fn clear(&mut self) { (self.next, self.end) = (0, 0); }

    /// False if it has no room.
    fn push(&mut self, frame: &[u8]) -> bool {
        let Ok(len) = u16::try_from(frame.len()) else { return false };
        let Some(room) = self.bytes.get_mut(self.end..self.end + 2 + frame.len()) else { return false };
        room[..2].copy_from_slice(&len.to_le_bytes());
        room[2..].copy_from_slice(frame);
        self.end += room.len();
        true
    }

    /// The oldest one, which stays.
    fn peek(&self) -> Option<&[u8]> { self.at(self.next) }

    /// The one behind it.
    fn peek_second(&self) -> Option<&[u8]> { self.at(self.next + 2 + self.peek()?.len()) }

    fn at(&self, start: usize) -> Option<&[u8]> {
        let (len, rest) = self.bytes.get(start..self.end)?.split_first_chunk()?;
        rest.get(..usize::from(u16::from_le_bytes(*len)))
    }

    fn pop(&mut self) -> Option<&[u8]> {
        let (at, len) = (self.next + 2, self.peek()?.len());
        self.next = at + len;
        Some(&self.bytes[at..at + len])
    }
}

/// What the chip brought since the start, other than frames. All wrap.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counters {
    pub rx_frames: u32,
    pub tx_frames: u32,
    /// Frames the chip did not take.
    pub tx_failed: u32,
    /// Answers that went out.
    pub arp_replies: u32,
    pub icmp_replies: u32,
    pub udp_tx: u32,
    /// Frames the queue had no room for.
    pub lost: u32,
    pub malformed: u32,
    /// Management frames, such as beacons.
    pub managed: u32,
    /// Messages of the handshake that got no answer here, like a new group key.
    pub unanswered_eapol: u32,
    /// Messages of the firmware itself, and the ID of the last one. One of them must say that a connection
    /// has ended, and nobody knows yet which.
    pub messages: u32,
    pub last_message: u16,
    /// The least room the firmware had for frames, ahead of one.
    pub credits_min: Option<u8>,
    /// Waits that the chip's interrupt ended, and those of them after which it had nothing.
    pub irqs: u32,
    pub false_alarms: u32,
    pub faults: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    Scan(Gate3Error),
    Chip(Gate4Error),
    /// The clock that waits rely on.
    Host(HostError),
    /// This message of the handshake did not come, and what was wrong with the last one that did.
    NoMessage(u8, Option<WifiError>),
    /// The handshake gave something that cannot be sent.
    Handshake(WifiError),
    /// The client was in this state when the time was up.
    NoLease(DhcpState),
    /// No network of a robot and its neighbours has this mask, or this address in it.
    Subnet,
    /// The [`Service`] ends the boot.
    Ended,
}

impl From<Gate3Error> for Fault {
    fn from(e: Gate3Error) -> Self { Self::Scan(e) }
}
impl From<Gate4Error> for Fault {
    fn from(e: Gate4Error) -> Self { Self::Chip(e) }
}
impl From<HostError> for Fault {
    fn from(e: HostError) -> Self { Self::Host(e) }
}

impl Fault {
    /// What the bus or the firmware did wrong, if it was one of them.
    fn link(&self) -> Option<BootFault> {
        match *self {
            Self::Scan(Gate3Error { fault: Gate3Fault::Link(fault), .. }) | Self::Chip(Gate4Error { fault: Gate4Fault::Link(fault), .. }) => Some(fault),
            Self::Host(e) => Some(e.into()),
            _ => None,
        }
    }
}

/// How far a network was joined. The handshake's times count from the start of the association.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Progress {
    pub aid: Option<u16>,
    pub m2_ms: Option<u32>,
    pub m4_ms: Option<u32>,
    /// The chip's word on the last message sent, if it gave one. 1 is good.
    pub tx_status: Option<u8>,
    pub open: bool,
}

impl fmt::Display for Progress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Some(aid) = self.aid else { return f.write_str("assoc=failed") };
        write!(f, "assoc=ok aid={aid} eapol={}", if self.m4_ms.is_some() { "ok" } else { "failed" })?;
        if let Some(ms) = self.m2_ms { write!(f, " m2_ms={ms}")?; }
        if let Some(ms) = self.m4_ms { write!(f, " m4_ms={ms} tx_status={:?}", self.tx_status)?; }
        if self.open { f.write_str(" keys=ok port=open") } else { Ok(()) }
    }
}

/// `a.b.c.d`.
struct Ip([u8; 4]);
impl fmt::Display for Ip {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self([a, b, c, d]) = self;
        write!(f, "{a}.{b}.{c}.{d}")
    }
}

/// The ones of a mask, if they are all in front.
fn prefix(mask: [u8; 4]) -> Option<u8> {
    let mask = u32::from_be_bytes(mask);
    (mask.leading_ones() + mask.trailing_zeros() == 32).then_some(mask.leading_ones() as u8)
}

/// A number nobody else has seen or can guess well: `what` it is for, the time to the nanosecond, the ticks so
/// far, both stations and which attempt it is, hashed.
fn fresh(what: &[u8], now_ns: u64, ticks: u64, mac: [u8; 6], bssid: [u8; 6], attempt: u32) -> [u8; 32] {
    let mut hash = Sha256::new();
    for part in [what, &now_ns.to_le_bytes(), &ticks.to_le_bytes(), &mac, &bssid, &attempt.to_le_bytes()] { hash.update(part); }
    hash.finish()
}

/// Puts a message of the DHCP client into a frame for everyone, from a station without an address.
pub fn put_dhcp(out: &mut [u8], mac: [u8; 6], ident: u16, payload: &[u8]) -> Option<usize> {
    build_udp(out, &Endpoint::new(mac, [0; 4], DHCP_CLIENT_PORT), &Endpoint::new(MAC_BROADCAST, [255; 4], DHCP_SERVER_PORT), ident, payload)
}

/// What a server says to the client at `mac`, or to everyone. `None` for any other frame, and for one whose
/// checksums are wrong.
pub fn dhcp_reply(frame: &[u8], mac: [u8; 6]) -> Option<&[u8]> {
    match parse_frame(frame) {
        Ok(Packet::Udp { src, dst, payload }) if (src.port, dst.port) == (DHCP_SERVER_PORT, DHCP_CLIENT_PORT) && (dst.mac == mac || dst.mac == MAC_BROADCAST) => Some(payload),
        _ => None,
    }
}

/// The port that an IPv4 frame with UDP is for, if it looks like one. Nothing of it is checked yet.
fn udp_port(frame: &[u8]) -> Option<u16> {
    let ip = frame.get(ETH_HEADER..).filter(|_| frame[12..ETH_HEADER] == ETHERTYPE_IPV4.to_be_bytes())?;
    if *ip.get(9)? != IP_PROTO_UDP { return None; }
    let port = ip.get(usize::from(ip[0] & 15) * 4 + 2..)?.first_chunk()?;
    Some(u16::from_be_bytes(*port))
}

fn is_eapol(frame: &[u8]) -> bool { frame.get(12..ETH_HEADER) == Some(&EAPOL[..]) }

/// What a boot that stays does with its network, besides the duck's link.
pub trait Service {
    /// The robot has an address and has told everyone. Asked now and then until it returns true: this boot has
    /// then shown that it works, and its time no longer ends.
    fn online(&mut self, live: &Live) -> bool;
    /// Answers a datagram to [`OTA_PORT`], and returns the length of the answer.
    fn datagram(&mut self, live: &Live, payload: &[u8], out: &mut [u8; ANSWER_BYTES]) -> Option<usize>;
    /// Whether this boot is to end now, and from then on for good. Asked after every wait.
    fn is_over(&mut self, now_ns: u64) -> bool;
    /// When it will be over, if that is known. Whatever ends it sooner has to wake this thread.
    fn end_ns(&self) -> Option<u64> { None }
}

/// What the caller has for [`Wifi`].
pub struct Setup<'a> {
    pub mac: [u8; 6],
    pub vif_idx: u8,
    /// The work ends here. The interface and the chip are then for the caller to end.
    pub end_us: u64,
    pub ticks: fn() -> u64,
    /// At least [`BURST`] bytes.
    pub scratch: &'a mut WqScratch<[u8]>,
    /// [`BURST`] bytes.
    pub frames: FrameQueue<'a>,
    /// Feeds the watchdog. Called at least every [`LOOK_NS`] on a link, but for the waits of the driver.
    pub feed: &'a mut dyn FnMut(),
    /// Stores each line at once.
    pub log: &'a mut dyn FnMut(fmt::Arguments<'_>),
    /// Of a boot that stays. Without one the work is over with the first network that was joined.
    pub service: Option<&'a mut (dyn Service + 'a)>,
}

/// An address, and what it takes to keep it.
struct Leased {
    lease: DhcpLease,
    client: DhcpClient,
    /// The station its server's answers come from.
    server_mac: [u8; 6],
}

/// The time on one network with one address.
struct Session {
    leased: Leased,
    ident: u16,
    announced: u32,
    announce_ns: u64,
    /// When the service is asked whether it is content, until it is.
    online_ns: Option<u64>,
    /// The last frame for this station alone.
    heard_ns: u64,
    /// The gateway's address was asked for, and it has ever answered.
    asked_ns: Option<u64>,
    has_gateway: bool,
    duck_msgs: u32,
    /// Why the network has to be joined again.
    lost: Option<&'static str>,
}

impl Session {
    /// Who must be there on any working link: the gateway, or the server that gave the address.
    fn gateway(&self) -> [u8; 4] {
        let DhcpLease { router, server_id, .. } = self.leased.lease;
        if router == [0; 4] { server_id } else { router }
    }

    fn next_ident(&mut self) -> u16 {
        self.ident = self.ident.wrapping_add(1);
        self.ident
    }
}

/// The radio of a chip with a station interface.
pub struct Wifi<'a, 'c, H: TimedHost> {
    chip: &'a mut Operational<'c, H>,
    with: Setup<'a>,
    handshake: Option<FullMacWpa2Handshake<'static>>,
    /// Messages of the handshake sent, and words on them. They come in order.
    eapol_sent: u32,
    told: u32,
    told_last: Option<u8>,
    /// What ended the link.
    fault: Option<Fault>,
    session: Option<Session>,
    /// The faults that no longer count, and when the last one was.
    forgiven: u32,
    fault_ns: u64,
    odd_told: u32,
    /// The chip brought or took something since the last wait.
    has_worked: bool,
    sent_ns: u64,
    /// Interrupts since it last brought something, and whether the last wait ended with one.
    alarms: u32,
    was_alarmed: bool,
    pub counters: Counters,
}

impl<'a, 'c, H: TimedHost> Wifi<'a, 'c, H> {
    pub fn new(chip: &'a mut Operational<'c, H>, with: Setup<'a>) -> Self {
        chip.host_mut().set_deadline_us(with.end_us.saturating_add(LATE_US));
        Self { chip, with, handshake: None, eapol_sent: 0, told: 0, told_last: None, fault: None, session: None, forgiven: 0, fault_ns: 0, odd_told: 0, has_worked: false, sent_ns: 0, alarms: 0, was_alarmed: false,
            counters: Counters::default() }
    }

    /// All of it. Returns the interface that is left, or what silenced the chip. With a service, one that is
    /// not over yet has to be given a chip that starts anew.
    pub fn run(&mut self, entries: &mut [ScanEntry], list: &WifiProfileList, io: &mut IoCore, audio: &mut impl AudioStream, h264: &mut impl H264Stream) -> Result<u8, BootFault> {
        let mut pause_ns = PAUSE_NS;
        loop {
            let was_joined = self.join_any(entries, list, io, audio, h264)?;
            if self.with.service.is_none() || self.is_over() { return Ok(self.with.vif_idx); }
            if let Err(e) = self.restart() {
                (self.with.log)(format_args!("gate4: no new start: {e:?}"));
                return e.link().map_or(Ok(self.with.vif_idx), Err);
            }
            if was_joined { pause_ns = PAUSE_NS; }
            (self.with.log)(format_args!("link: none, the next search in {} ms", pause_ns / MS));
            let until = self.now_ns() + pause_ns;
            while self.now_ns() < until && !self.is_over() {
                // Nobody looks at what the chip may have, so it is not listened to.
                let left = self.look_after().and_then(|now_ns| self.sleep(until.saturating_sub(now_ns)));
                if let Err(e) = left { self.fault = Some(e); }
            }
            if self.is_over() { return Ok(self.with.vif_idx); }
            pause_ns = (pause_ns * 2).min(MOST_PAUSE_NS);
        }
    }

    /// The time is up, or the service has ended the boot.
    fn is_over(&mut self) -> bool { self.left_ns() == 0 || self.fault == Some(Fault::Ended) }

    /// Joins the best network that lets the robot in, and serves there. False if none did.
    fn join_any(&mut self, entries: &mut [ScanEntry], list: &WifiProfileList, io: &mut IoCore, audio: &mut impl AudioStream, h264: &mut impl H264Stream) -> Result<bool, BootFault> {
        self.fault = None;
        let found = match self.search(entries, list) {
            Ok(found) => found,
            Err(e) => {
                (self.with.log)(format_args!("scan: err={e:?}"));
                return e.link().map_or(Ok(false), Err);
            }
        };
        for (n, candidate) in (1..).zip(found.as_slice()) {
            if self.left_ns() < JOIN_LEFT_NS {
                (self.with.log)(format_args!("gate4: try={n} skipped: the time is up"));
                break;
            }
            let Some(leased) = self.connect(n, candidate, list) else {
                if let Err(e) = self.restart() {
                    (self.with.log)(format_args!("gate4: no new start: {e:?}"));
                    return e.link().map_or(Ok(false), Err);
                }
                if self.is_over() { break; }
                continue;
            };
            self.serve(leased, io, audio, h264);
            return self.fault.and_then(|fault| fault.link()).map_or(Ok(true), Err);
        }
        Ok(false)
    }

    fn now_ns(&mut self) -> u64 { self.chip.host_mut().now_ns() }
    fn left_ns(&mut self) -> u64 { (self.with.end_us * 1000).saturating_sub(self.now_ns()) }
    fn ms_since(&mut self, start_ns: u64) -> u32 { (self.now_ns().saturating_sub(start_ns) / MS) as u32 }

    /// What must not wait for a quiet moment: the watchdog and the end of the boot. Returns the time.
    fn look_after(&mut self) -> Result<u64, Fault> {
        (self.with.feed)();
        let now_ns = self.now_ns();
        if self.with.service.as_mut().is_some_and(|service| service.is_over(now_ns)) {
            self.fault = Some(Fault::Ended);
            return Err(Fault::Ended);
        }
        Ok(now_ns)
    }

    /// Goes between two looks at the chip. Waits only if the last one found nothing and nothing was sent since:
    /// until the chip asks, somebody wakes this thread or it is `until_ns`, [`LOOK_NS`] at most.
    fn idle(&mut self, until_ns: u64) -> Result<(), Fault> {
        let now_ns = self.look_after()?;
        if core::mem::take(&mut self.has_worked) || !self.with.frames.is_empty() { return Ok(()); }
        let mut wait_ns = LOOK_NS.min(until_ns.saturating_sub(now_ns));
        if self.chip.is_tx_awake() {
            let awake_ns = TX_AWAKE_NS.saturating_sub(now_ns.saturating_sub(self.sent_ns));
            if awake_ns == 0 { self.chip.release_tx(self.with.scratch)?; } else { wait_ns = wait_ns.min(awake_ns); }
        }
        if self.alarms >= MOST_FALSE_ALARMS { return self.sleep(wait_ns); }
        let wait_ns = self.until_end(wait_ns, now_ns);
        if self.chip.host_mut().wait_irq(wait_ns.div_ceil(1000) as u32)? {
            (self.alarms, self.was_alarmed) = (self.alarms + 1, true);
            self.counters.irqs = self.counters.irqs.wrapping_add(1);
        }
        Ok(())
    }

    fn sleep(&mut self, ns: u64) -> Result<(), Fault> {
        let now_ns = self.now_ns();
        let ns = self.until_end(ns, now_ns);
        Ok(self.chip.host_mut().sleep(ns)?)
    }

    /// `ns`, or what is left until the service ends the boot.
    fn until_end(&self, ns: u64, now_ns: u64) -> u64 {
        let end_ns = self.with.service.as_ref().and_then(|service| service.end_ns());
        end_ns.map_or(ns, |end_ns| ns.min(end_ns.saturating_sub(now_ns)))
    }

    // ---- 1: the search ----

    /// Listens on the common channels, all of them: a better network may be on the last. On the others only if
    /// no saved one is there, and last asks for the hidden ones.
    pub fn search(&mut self, entries: &mut [ScanEntry], list: &WifiProfileList) -> Result<Candidates, Fault> {
        let (start, mut found) = (self.now_ns(), Candidates::default());
        let (mut aps, mut dropped, mut malformed, mut pass) = (0, 0, 0, 1);
        let mut take = |wifi: &mut Self, channels: Range<usize>, ssids: &[&[u8]], found: &mut Candidates| -> Result<(), Fault> {
            (wifi.with.feed)();
            let config = ScanConfig { ssids, ..ScanConfig::passive(wifi.with.vif_idx, &CHANNELS[channels]) };
            let heard = wifi.chip.scan(&config, entries, wifi.with.scratch)?;
            (aps, dropped, malformed) = (aps + heard.stored, dropped + heard.dropped, malformed + heard.malformed);
            found.add(&entries[..heard.stored], list);
            Ok(())
        };
        for channels in COMMON { take(self, channels, &[], &mut found)?; }
        if found.as_slice().is_empty() {
            pass = 2;
            for channels in OTHERS { take(self, channels, &[], &mut found)?; }
        }
        if found.as_slice().is_empty() {
            let mut hidden = list.profiles().iter().filter(|profile| profile.is_hidden()).peekable();
            while hidden.peek().is_some() {
                pass = 3;
                let mut names = [&[][..]; SCAN_SSIDS];
                let mut count = 0;
                for (name, profile) in names.iter_mut().zip(hidden.by_ref().take(SCAN_SSIDS)) { (*name, count) = (profile.ssid(), count + 1); }
                take(self, FREE, &names[..count], &mut found)?;
            }
        }
        let ms = self.ms_since(start);
        (self.with.log)(format_args!("scan: ok pass={pass} aps={aps} dropped={dropped} malformed={malformed} networks_loaded={} matched={} ms={ms}", list.len(), found.as_slice().len()));
        Ok(found)
    }

    // ---- 2: the network ----

    /// Joins a network and gets an address in it. What fails is in the log.
    fn connect(&mut self, n: u32, candidate: &Candidate, list: &WifiProfileList) -> Option<Leased> {
        let pmk = list.profiles().get(usize::from(candidate.profile))?.pmk();
        let (start, mut progress) = (self.now_ns(), Progress::default());
        let band = match candidate.ap.band { Band::Ghz2 => 2, Band::Ghz5 => 5 };
        (self.with.log)(format_args!("gate4: try={n} matched_idx={} priority={} band={band} freq={} rssi={} joining", candidate.profile, candidate.priority, candidate.freq(), candidate.ap.rssi));
        let joined = self.join(n, candidate, pmk, &mut progress);
        let ms = self.ms_since(start);
        if let Err(e) = joined {
            (self.with.log)(format_args!("gate4: try={n} {progress} err={e:?} ms={ms}"));
            return None;
        }
        (self.with.log)(format_args!("gate4: try={n} {progress} ms={ms}"));
        let start = self.now_ns();
        let leased = self.lease(n, candidate.ap.bssid);
        let ms = self.ms_since(start);
        match leased {
            Ok(leased) => {
                let lease = &leased.lease;
                (self.with.log)(format_args!("dhcp: ok ip={} mask={} gw={} lease_s={} ms={ms}", Ip(lease.ip), Ip(lease.subnet_mask), Ip(lease.router), lease.lease_secs));
                Some(leased)
            }
            Err(e) => {
                (self.with.log)(format_args!("dhcp: err={e:?} ms={ms}"));
                None
            }
        }
    }

    /// Ends whatever the firmware still tries, and gives it a new interface.
    fn restart(&mut self) -> Result<(), Fault> {
        self.chip.reset_mac(self.with.scratch)?;
        self.with.vif_idx = self.chip.start_sta(self.with.mac, self.with.scratch)?.vif_idx;
        Ok(())
    }

    /// The association, the handshake, the keys and the port.
    fn join(&mut self, attempt: u32, candidate: &Candidate, pmk: &[u8; 32], progress: &mut Progress) -> Result<(), Fault> {
        let start = self.now_ns();
        self.with.frames.clear();
        (self.handshake, self.eapol_sent, self.told, self.told_last) = (None, 0, 0, None);
        let (mut first, mut answer) = ([0; EAPOL_ROOM], [0; EAPOL_ROOM]);
        let config = ConnectConfig::new(self.with.vif_idx, candidate.ap.ssid(), candidate.ap.bssid, candidate.freq(), candidate.ap.band);
        let report = self.chip.connect_wpa2(&config, &mut first, self.with.scratch)?;
        progress.aid = Some(report.aid);
        let nonce = fresh(b"SNonce", self.now_ns(), (self.with.ticks)(), self.with.mac, report.bssid, attempt);
        let mut handshake = FullMacWpa2Handshake::new(*pmk, self.with.mac, report.bssid, nonce, &RSN_WPA2_PSK_CCMP);

        let mut early = Some(&first[..report.pending_eapol_len]).filter(|first| !first.is_empty());
        let (mut until, mut awaited, mut wrong) = (self.now_ns() + MESSAGE_NS, 1, None);
        let (ptk, gtk_key_id, gtk) = loop {
            let step = match early.take() {
                Some(first) => Some(handshake.handle_eapol_eth(first, &mut answer)),
                None => self.next_step(&mut handshake, &mut answer)?,
            };
            match step {
                Some(Ok(HandshakeStep::SendM2(len))) => {
                    self.send_eapol(&answer[..len])?;
                    progress.m2_ms = Some(self.ms_since(start));
                    (until, awaited) = (self.now_ns() + MESSAGE_NS, 3);
                }
                Some(Ok(HandshakeStep::Complete { m4_len, ptk, gtk_key_id, gtk })) => {
                    self.send_eapol(&answer[..m4_len])?;
                    progress.m4_ms = Some(self.ms_since(start));
                    break (ptk, gtk_key_id, gtk);
                }
                Some(Ok(HandshakeStep::RepeatM4(len))) => self.send_eapol(&answer[..len])?,
                // Anyone can send a wrong one. The right one may still come.
                Some(Err(WifiError::BufferTooSmall)) => return Err(Fault::Handshake(WifiError::BufferTooSmall)),
                Some(Err(e)) => wrong = Some(e),
                None if self.now_ns() >= until => return Err(Fault::NoMessage(awaited, wrong)),
                None => self.idle(until)?,
            }
        };
        // The keys would encrypt a message 4 that still waits, and the access point could not read it.
        let sent = self.now_ns();
        loop {
            if let Some(Ok(HandshakeStep::RepeatM4(len))) = self.next_step(&mut handshake, &mut answer)? { self.send_eapol(&answer[..len])?; }
            let is_told = self.told >= self.eapol_sent;
            if is_told && self.told_last == Some(1) { break; }
            let wait = if is_told { REPEAT_NS } else { SENT_NS };
            if self.now_ns().saturating_sub(sent) >= wait { break; }
            self.idle(sent + wait)?;
        }
        progress.tx_status = self.told_last;
        self.handshake = Some(handshake);
        self.drain()?;
        self.chip.add_key_ccmp(self.with.vif_idx, GROUP_STATION, gtk_key_id, false, &gtk, self.with.scratch)?;
        self.chip.add_key_ccmp(self.with.vif_idx, report.ap_idx, 0, true, &ptk, self.with.scratch)?;
        self.chip.set_control_port(report.ap_idx, true, self.with.scratch)?;
        progress.open = true;
        Ok(())
    }

    /// Takes the next message of the handshake that is there. Everything else is dropped: the port is closed.
    fn next_step(&mut self, handshake: &mut FullMacWpa2Handshake<'_>, answer: &mut [u8]) -> Result<Option<Result<HandshakeStep, WifiError>>, Fault> {
        if self.with.frames.is_empty() { self.poll_chip()?; }
        while let Some(frame) = self.with.frames.pop() {
            if is_eapol(frame) { return Ok(Some(handshake.handle_eapol_eth(frame, answer))); }
        }
        Ok(None)
    }

    fn send_eapol(&mut self, frame: &[u8]) -> Result<(), Fault> {
        self.chip.send_eapol(self.with.vif_idx, frame, self.with.scratch)?;
        self.eapol_sent += 1;
        (self.has_worked, self.sent_ns) = (true, self.now_ns());
        Ok(())
    }

    /// Answers a message 3 that comes again, with the keys already in use.
    fn repeat_m4(&mut self) -> Result<(), Fault> {
        let mut answer = [0; EAPOL_ROOM];
        let step = match (&mut self.handshake, self.with.frames.pop()) {
            (Some(handshake), Some(frame)) => handshake.handle_eapol_eth(frame, &mut answer),
            _ => return Ok(()),
        };
        match step {
            Ok(HandshakeStep::RepeatM4(len)) => self.send_eapol(&answer[..len]),
            _ => {
                self.counters.unanswered_eapol = self.counters.unanswered_eapol.wrapping_add(1);
                Ok(())
            }
        }
    }

    // ---- Frames ----

    /// Looks once for a burst of the chip, and keeps its frames. Only once the queue is empty. False if
    /// nothing waited.
    fn poll_chip(&mut self) -> Result<bool, Fault> {
        let (frames, counters) = (&mut self.with.frames, &mut self.counters);
        frames.clear();
        let (told, told_last) = (&mut self.told, &mut self.told_last);
        let add = |counter: &mut u32| *counter = counter.wrapping_add(1);
        let batch = self.chip.poll_rx(self.with.scratch, &mut |event| match event {
            RxEvent::Ethernet(frame) => {
                add(&mut counters.rx_frames);
                if !frames.push(frame) { add(&mut counters.lost); }
            }
            RxEvent::TxStatus(status) => {
                add(told);
                *told_last = Some(status);
            }
            RxEvent::Mgmt(_) => add(&mut counters.managed),
            RxEvent::Message { id, .. } => {
                add(&mut counters.messages);
                counters.last_message = id;
            }
            RxEvent::TxCredits { .. } => {}
        })?;
        if batch.frames != 0 {
            (self.has_worked, self.alarms) = (true, 0);
        } else if self.was_alarmed {
            counters.false_alarms = counters.false_alarms.wrapping_add(1);
        }
        self.was_alarmed = false;
        counters.malformed = counters.malformed.wrapping_add(batch.malformed);
        if let Some(odd) = batch.odd.filter(|_| self.odd_told < ODD_TOLD) {
            self.odd_told += 1;
            (self.with.log)(format_args!("rx: unexpected flags={:#x?} raw_len={:#x?} band={:?} mt={:#x} stream={:#x} control={} len={}", odd.flags, odd.raw_len, odd.band, odd.kind, odd.stream, odd.is_control, odd.len));
        }
        Ok(batch.frames != 0)
    }

    /// Whether the next frame is a message of the handshake.
    fn eapol_waits(&self) -> bool { self.with.frames.peek().is_some_and(is_eapol) }

    /// Empties the chip, for a request.
    fn drain(&mut self) -> Result<(), Fault> {
        for _ in 0..DRAINED {
            while !self.with.frames.is_empty() {
                if self.eapol_waits() { self.repeat_m4()?; } else { self.with.frames.pop(); }
            }
            if !self.poll_chip()? { break; }
        }
        Ok(())
    }

    fn send(&mut self, frame: &[u8]) -> Result<(), Fault> {
        self.chip.send_ethernet(self.with.vif_idx, frame, self.with.scratch)?;
        (self.has_worked, self.sent_ns) = (true, self.now_ns());
        let (counters, free) = (&mut self.counters, self.chip.tx_free());
        counters.tx_frames = counters.tx_frames.wrapping_add(1);
        counters.credits_min = Some(counters.credits_min.map_or(free, |least| least.min(free)));
        Ok(())
    }

    // ---- 3: the address ----

    fn lease(&mut self, attempt: u32, bssid: [u8; 6]) -> Result<Leased, Fault> {
        let (start, mac) = (self.now_ns(), self.with.mac);
        let [a, b, c, d, ..] = fresh(b"DHCP", start, (self.with.ticks)(), mac, bssid, attempt);
        let mut client = DhcpClient::new(mac, u32::from_le_bytes([a, b, c, d]));
        let (mut ident, mut frame) = (0, [0; ETH_MAX_FRAME]);
        let (lease, server_mac) = 'bound: loop {
            let now = self.now_ns();
            if let Some((_, message)) = client.poll(now / MS) {
                ident += 1;
                if let Some(len) = put_dhcp(&mut frame, mac, ident, &message) { self.send(&frame[..len])?; }
            }
            if self.with.frames.is_empty() { self.poll_chip()?; }
            while !self.with.frames.is_empty() {
                if self.eapol_waits() {
                    self.repeat_m4()?;
                    continue;
                }
                let bound = self.with.frames.pop().and_then(|frame| Some((client.on_packet(dhcp_reply(frame, mac)?, now / MS)?, source(frame)?)));
                if let Some(bound) = bound { break 'bound bound; }
            }
            if now.saturating_sub(start) >= LEASE_NS { return Err(Fault::NoLease(client.state())); }
            self.idle(start + LEASE_NS)?;
        };
        net_config(mac, &lease).ok_or(Fault::Subnet)?;
        self.drain()?;
        self.chip.set_ip(self.with.vif_idx, lease.ip, self.with.scratch)?;
        Ok(Leased { lease, client, server_mac })
    }

    // ---- 4: the live window ----

    /// Answers until the time is up, the chip fails for good or, with a service, the network is lost.
    fn serve(&mut self, leased: Leased, io: &mut IoCore, audio: &mut impl AudioStream, h264: &mut impl H264Stream) {
        let Some(config) = net_config(self.with.mac, &leased.lease) else { return };
        let start = self.now_ns();
        (self.fault, self.forgiven) = (None, self.counters.faults);
        self.session = Some(Session { leased, ident: 0, announced: 0, announce_ns: start, online_ns: Some(start), heard_ns: start, asked_ns: None, has_gateway: false, duck_msgs: 0, lost: None });
        let (before, mut link) = (self.counters, UdpLink::new(config));
        while self.fault.is_none() && self.left_ns() != 0 {
            let now_ns = self.now_ns();
            if let Some(mut session) = self.session.take() {
                session.duck_msgs = link.counters.datagrams;
                let tended = self.tend(&mut session, now_ns);
                let lost = session.lost;
                self.session = Some(session);
                if let Err(e) = tended { self.outlast(e); }
                if let Some(why) = lost {
                    (self.with.log)(format_args!("link: lost: {why}"));
                    break;
                }
            }
            // As much at once as it takes, and then the above again. Nobody waits while there is more.
            io.poll_with_h264(now_ns / 1000, &mut [&mut link.on(self)], audio, &mut NoCamera, h264);
            match self.idle(self.with.end_us.saturating_mul(1000)) {
                // A chip that does not go to sleep is one more fault of the bus.
                Err(e @ Fault::Chip(_)) => self.outlast(e),
                Err(e) => self.fault = Some(e),
                Ok(()) => {}
            }
        }
        self.session = None;
        let (ms, c) = (self.ms_since(start), self.counters);
        (self.with.log)(format_args!("live: window_ms={ms} rx={} tx={} arp={} icmp={} udp={}/{} credits_min={:?} tx_failed={} lost={} malformed={} mgmt={} eapol={} irqs={}/{} fw_msgs={} last={:#06x} faults={}",
            c.rx_frames.wrapping_sub(before.rx_frames), c.tx_frames.wrapping_sub(before.tx_frames), c.arp_replies, c.icmp_replies, link.counters.datagrams, c.udp_tx,
            c.credits_min, c.tx_failed, c.lost, c.malformed, c.managed, c.unanswered_eapol, c.irqs, c.false_alarms, c.messages, c.last_message, c.faults));
        (self.with.log)(format_args!("live: duck {:?} net {:?}", io.counters, link.counters));
        if let Some(fault) = &self.fault { (self.with.log)(format_args!("live: ended early: {fault:?}")); }
    }

    /// What the time on a network needs besides answers: the announcements and, with a service, the lease, the
    /// signs of life and the service itself.
    fn tend(&mut self, session: &mut Session, now_ns: u64) -> Result<(), Fault> {
        let (mac, mut frame) = (self.with.mac, [0; ETH_MAX_FRAME]);
        let ip = session.leased.lease.ip;
        if session.announced < ANNOUNCED && now_ns >= session.announce_ns {
            (session.announced, session.announce_ns) = (session.announced + 1, now_ns + ANNOUNCE_NS);
            if let Some(len) = build_arp(&mut frame, ARP_OP_REPLY, &Endpoint::new(mac, ip, 0), &Endpoint::new(MAC_BROADCAST, ip, 0)) { self.send(&frame[..len])?; }
        }
        let live = self.live(session);
        let Some(service) = &mut self.with.service else { return Ok(()) };
        if session.announced == ANNOUNCED && session.online_ns.is_some_and(|at| now_ns >= at) {
            if service.online(&live) {
                session.online_ns = None;
                self.with.end_us = FOREVER_US;
                self.chip.host_mut().set_deadline_us(FOREVER_US);
            } else {
                session.online_ns = Some(now_ns + ONLINE_NS);
            }
        }
        // Another state comes from a refusal, or at the lease's end.
        let Leased { client, server_mac, .. } = &mut session.leased;
        let message = client.poll(now_ns / MS);
        if !matches!(client.state(), DhcpState::Bound | DhcpState::Renewing | DhcpState::Rebinding) {
            session.lost = Some("the address is no longer ours");
            return Ok(());
        }
        if let Some((to, message)) = message {
            let to = Endpoint::new(if to == [255; 4] { MAC_BROADCAST } else { *server_mac }, to, DHCP_SERVER_PORT);
            if let Some(len) = build_udp(&mut frame, &Endpoint::new(mac, ip, DHCP_CLIENT_PORT), &to, session.next_ident(), &message) { self.send(&frame[..len])?; }
        }
        let quiet_ns = now_ns.saturating_sub(session.heard_ns);
        if quiet_ns >= if session.has_gateway { LOST_NS } else { LOST_UNPROVEN_NS } {
            session.lost = Some("nobody answers");
            return Ok(());
        }
        if (quiet_ns >= QUIET_NS || !session.has_gateway) && session.asked_ns.is_none_or(|at| now_ns >= at + ASK_NS) {
            session.asked_ns = Some(now_ns);
            if let Some(len) = build_arp(&mut frame, ARP_OP_REQUEST, &Endpoint::new(mac, ip, 0), &Endpoint::new([0; 6], session.gateway(), 0)) { self.send(&frame[..len])?; }
        }
        Ok(())
    }

    fn live(&self, session: &Session) -> Live {
        Live { ip: session.leased.lease.ip, rx: self.counters.rx_frames, tx: self.counters.tx_frames, duck_msgs: session.duck_msgs }
    }

    /// Takes the next frame if it is for the service or the lease, and notes what it says about the link.
    /// False leaves it to the duck's link.
    #[inline(never)]
    fn take_own(&mut self) -> bool {
        let now_ns = self.now_ns();
        let Some(mut session) = self.session.take() else { return false };
        let live = self.live(&session);
        let Setup { frames, service, mac, log, .. } = &mut self.with;
        let (mac, mut out, mut answer) = (*mac, [0; ETH_MAX_FRAME], [0; ANSWER_BYTES]);
        let (mut is_own, mut len) = (false, None);
        if let Some((service, frame)) = service.as_mut().zip(frames.peek()) {
            if frame.get(..6) == Some(&mac[..]) { session.heard_ns = now_ns; }
            match udp_port(frame) {
                Some(DHCP_CLIENT_PORT) => {
                    is_own = true;
                    let old = session.leased.lease;
                    let renewed = dhcp_reply(frame, mac).and_then(|message| Some((session.leased.client.on_packet(message, now_ns / MS)?, source(frame)?)));
                    if let Some((lease, server_mac)) = renewed {
                        if (lease.ip, lease.subnet_mask) != (old.ip, old.subnet_mask) { session.lost = Some("the server gave another address"); }
                        (session.leased.lease, session.leased.server_mac) = (DhcpLease { ip: old.ip, ..lease }, server_mac);
                        log(format_args!("dhcp: renewed lease_s={}", lease.lease_secs));
                    }
                }
                Some(OTA_PORT) => {
                    is_own = true;
                    if let Ok(Packet::Udp { src, dst, payload }) = parse_frame(frame) {
                        if (dst.mac, dst.ip) == (mac, live.ip) && src.port != 0 && src.mac[0] & 1 == 0 {
                            // Every chunk of a burst is answered with how many there are, so the last answer is enough.
                            len = service.datagram(&live, payload, &mut answer)
                                .filter(|&len| !wifi_ota::is_superseded(payload, answer.get(..len).unwrap_or(&[]), || ota_request(frames.peek_second()?, &src, &dst)))
                                .and_then(|len| build_udp(&mut out, &Endpoint::new(mac, live.ip, OTA_PORT), &src, session.next_ident(), answer.get(..len)?));
                        }
                    }
                }
                _ => if let Ok(Packet::Arp { op: ARP_OP_REPLY, sender_ip, .. }) = parse_frame(frame) { session.has_gateway |= sender_ip == session.gateway(); }
            }
        }
        if is_own {
            frames.pop();
            // A new image took its time, in which nobody listened.
            if len.is_some() { session.heard_ns = self.now_ns(); }
        }
        self.session = Some(session);
        if let Some(len) = len { self.send_frame(&out[..len]); }
        is_own
    }

    /// Counts a fault in the live window. It goes on after a few, but not without the bus.
    fn outlast(&mut self, fault: Fault) {
        let now_ns = self.now_ns();
        if now_ns.saturating_sub(self.fault_ns) >= FAULTS_APART_NS { self.forgiven = self.counters.faults; }
        self.fault_ns = now_ns;
        self.counters.faults = self.counters.faults.wrapping_add(1);
        if self.counters.faults.wrapping_sub(self.forgiven) > MOST_FAULTS || matches!(fault, Fault::Host(_)) { self.fault = Some(fault); }
    }
}

/// What `from` asks `to` in a frame, if it does.
fn ota_request<'f>(frame: &'f [u8], from: &Endpoint, to: &Endpoint) -> Option<&'f [u8]> {
    match parse_frame(frame) {
        Ok(Packet::Udp { src, dst, payload }) if src == *from && dst == *to => Some(payload),
        _ => None,
    }
}

/// The station a frame comes from.
fn source(frame: &[u8]) -> Option<[u8; 6]> { frame.get(6..12)?.try_into().ok() }

fn net_config(mac: [u8; 6], lease: &DhcpLease) -> Option<NetConfig> { NetConfig::new(mac, lease.ip, prefix(lease.subnet_mask)?, DEFAULT_PORT) }

impl<H: TimedHost> EthernetPort for Wifi<'_, '_, H> {
    fn link_up(&self) -> bool { self.fault.is_none() }

    fn send_frame(&mut self, frame: &[u8]) -> bool {
        if let Err(e) = self.send(frame) {
            self.counters.tx_failed = self.counters.tx_failed.wrapping_add(1);
            self.outlast(e);
            return false;
        }
        let kind = frame.get(12..14).map(|kind| u16::from_be_bytes([kind[0], kind[1]]));
        let counter = match (kind, frame.get(23)) {
            (Some(ETHERTYPE_ARP), _) => &mut self.counters.arp_replies,
            (Some(ETHERTYPE_IPV4), Some(&IP_PROTO_ICMP)) => &mut self.counters.icmp_replies,
            (Some(ETHERTYPE_IPV4), Some(&IP_PROTO_UDP)) => &mut self.counters.udp_tx,
            _ => return true,
        };
        *counter = counter.wrapping_add(1);
        true
    }

    fn receive_frame(&mut self, take: impl FnOnce(&[u8])) -> bool {
        if self.with.frames.is_empty() {
            if let Err(e) = self.poll_chip() { self.outlast(e); }
        }
        if self.eapol_waits() {
            if let Err(e) = self.repeat_m4() { self.outlast(e); }
            return true;
        }
        if self.with.service.is_some() && self.take_own() { return true; }
        let frame = self.with.frames.pop();
        frame.map(take).is_some()
    }
}
