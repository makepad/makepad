//! The links of the network stack's two interfaces, the kernel's Ethernet card and an associated
//! Wi-Fi radio: each has its own address and services, whatever the other does.
#![forbid(unsafe_code)]

use makepad_os_core::abi::{NET_GUEST_IP, NET_HOST_IP, NET_HOST_MAC};
use makepad_os_net::dhcp::{DhcpClient, DhcpLease, DHCP_CLIENT_PORT};
use makepad_os_net::dns::{MDNS_ADDR, MDNS_PORT};
use makepad_os_net::tcp::{IfId, NetConfig, NetStack, OPT_ADD_MEMBERSHIP, OPT_BIND_IFACE, OPT_BROADCAST};

/// A renegotiating link comes back within this time.
const LINK_DROP_MS: u64 = 3_000;
/// How long a card that never reports a speed may be silent, before its first frame and after.
const NO_FIRST_FRAME_MS: u64 = 10_000;
const SILENT_MS: u64 = 60_000;
/// How long the worker stays away after a panic: longer each time, until it ran well for a while.
const FIRST_RESTART_MS: u64 = 100;
const LAST_RESTART_MS: u64 = 30_000;
const GOOD_RUN_MS: u64 = 60_000;

/// The link an interface has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Uplink {
    pub mac: [u8; 6],
    /// Counts the times the card's link came up, or tells one association of the radio from the
    /// next: each may lead to another network.
    pub generation: u64,
}

/// Whether the Ethernet card has a link.
pub struct CardLink {
    started_ms: u64,
    last_frame_ms: Option<u64>,
    reports_speed: bool,
    down_since_ms: Option<u64>,
    link_gen: u64,
}

impl CardLink {
    pub fn new(now_ms: u64) -> Self {
        Self { started_ms: now_ms, last_frame_ms: None, reports_speed: false, down_since_ms: None, link_gen: 0 }
    }

    /// An Ethernet frame arrived.
    pub fn heard(&mut self, now_ms: u64) {
        self.last_frame_ms = Some(now_ms);
    }

    /// Whether the card has a link, from the speed it reports (0: none, or it never says).
    pub fn is_up(&mut self, now_ms: u64, mbps: u32) -> bool {
        if mbps > 0 {
            if !self.reports_speed || self.down_since_ms.is_some() { self.link_gen += 1; }
            self.reports_speed = true;
            self.down_since_ms = None;
            return true;
        }
        if self.reports_speed {
            return now_ms - *self.down_since_ms.get_or_insert(now_ms) < LINK_DROP_MS;
        }
        match self.last_frame_ms {
            Some(at) => now_ms.saturating_sub(at) < SILENT_MS,
            None => now_ms.saturating_sub(self.started_ms) < NO_FIRST_FRAME_MS,
        }
    }

    /// How often the link came up.
    pub fn generation(&self) -> u64 {
        self.link_gen
    }

    /// Whether the card says when its link goes and comes.
    pub fn reports_link(&self) -> bool {
        self.reports_speed
    }
}

/// What a look at an interface's link found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    None,
    /// The same card has a link again. Its address holds until a server of this network says
    /// otherwise or none answers.
    Relinked,
    /// Another network, or none: the interface starts without an address.
    Moved,
}

/// One interface of the stack: its link, and the services that follow its address.
pub struct Attachment {
    iface: IfId,
    uplink: Option<Uplink>,
    /// The x86 kernel owns the Ethernet card's external address, answering maintenance traffic
    /// and translating forwarded frames to a fixed internal one. A second DHCP client there
    /// would replace the address and break incoming TCP. An ARM kernel answers only ARP, ping
    /// and UDP 9000 on its maintenance address and passes every other frame, so there this stack
    /// leases an address itself. It always does on Wi-Fi, whose frames no kernel sees.
    translated: bool,
    pub dhcp: Option<(u32, DhcpClient)>,
    pub mdns: Option<u32>,
}

/// A socket on `port` of one interface: the other has its own.
fn udp(stack: &NetStack, iface: IfId, port: u16, option: u32, value: i64) -> Option<u32> {
    let id = u32::try_from(stack.open(2, 2, 17)).ok()?;
    if stack.set_opt(id, OPT_BIND_IFACE, iface as i64) != 0 || stack.bind(id, 0, port) != 0 {
        stack.close(id);
        return None;
    }
    let _ = stack.set_opt(id, option, value);
    Some(id)
}

impl Attachment {
    pub fn new(iface: IfId, translated: bool) -> Self {
        Self { iface, uplink: None, translated, dhcp: None, mdns: None }
    }

    /// The machine's two interfaces, by `IfId`.
    pub fn both() -> [Self; 2] {
        IfId::ALL.map(|iface| Self::new(iface, iface == IfId::Ethernet && cfg!(target_arch = "x86_64")))
    }

    pub fn iface(&self) -> IfId {
        self.iface
    }

    pub fn is_translated(&self) -> bool {
        self.translated
    }

    /// The DHCP lease that gives the interface its address.
    pub fn lease(&self) -> Option<DhcpLease> {
        self.dhcp.as_ref()?.1.lease()
    }

    /// The configuration to start with. A lease completes it.
    fn config(&self) -> NetConfig {
        match self.uplink {
            Some(Uplink { mac, .. }) if self.translated => NetConfig::static_ipv4(mac, NET_GUEST_IP, NET_HOST_MAC, NET_HOST_IP),
            uplink => NetConfig::static_ipv4(uplink.map_or([0; 6], |u| u.mac), [0; 4], [0; 6], [0; 4]),
        }
    }

    /// Takes the address away once its lease has ended. Whether there was one.
    pub fn drop_ended_lease(&self, stack: &NetStack) -> bool {
        let config = stack.config_on(self.iface);
        let ended = self.dhcp.is_some() && self.lease().is_none() && config.local_ip != [0; 4];
        if ended {
            stack.change_link_on(self.iface, NetConfig { link_speed_mbps: config.link_speed_mbps, ..self.config() });
        }
        ended
    }

    /// Whether [`Self::follow`] has something to do.
    pub fn has_moved(&self, uplink: Option<Uplink>) -> bool {
        self.uplink != uplink
    }

    /// Puts the interface on `uplink`, `None` for no link at all.
    pub fn follow(&mut self, stack: &NetStack, uplink: Option<Uplink>, xid: u32, now_ms: u64) -> Change {
        if !self.has_moved(uplink) { return Change::None; }
        let old = std::mem::replace(&mut self.uplink, uplink);
        // An association may be with any network: only a cable's return is asked about.
        if self.iface == IfId::Ethernet && old.is_some() && old.map(|u| u.mac) == uplink.map(|u| u.mac) {
            stack.forget_neighbours_on(self.iface);
            if let Some((_, client)) = &mut self.dhcp { client.reboot(now_ms, xid); }
            return Change::Relinked;
        }
        stack.change_link_on(self.iface, self.config());
        // Advertising the translated internal address on the LAN would be incorrect.
        let Some(Uplink { mac, .. }) = uplink.filter(|_| !self.translated) else {
            for id in [self.dhcp.take().map(|(id, _)| id), self.mdns.take()].into_iter().flatten() {
                stack.close(id);
            }
            return Change::Moved;
        };
        let socket = self.dhcp.take().map(|(id, _)| id).or_else(|| udp(stack, self.iface, DHCP_CLIENT_PORT, OPT_BROADCAST, 1));
        self.dhcp = socket.map(|id| (id, DhcpClient::new(mac, xid)));
        if self.mdns.is_none() {
            self.mdns = udp(stack, self.iface, MDNS_PORT, OPT_ADD_MEMBERSHIP, i64::from(u32::from_ne_bytes(MDNS_ADDR)));
        }
        Change::Moved
    }
}

/// Runs `work` again whenever it panics, after a rest that doubles until it held for a while.
/// `work` hears whether it starts over, and `supervise` ends only when it returns.
pub fn supervise<T>(now_ms: impl Fn() -> u64, rest: impl Fn(u64), mut work: impl FnMut(bool) -> T) -> T {
    let (mut restart, mut rest_ms) = (false, FIRST_RESTART_MS);
    loop {
        let start = now_ms();
        // The caller puts what the panic left in order before it uses it again.
        if let Ok(done) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(restart))) { return done; }
        if now_ms().saturating_sub(start) >= GOOD_RUN_MS { rest_ms = FIRST_RESTART_MS; }
        eprintln!("[host-net] the network worker panicked: again in {rest_ms} ms");
        rest(rest_ms);
        rest_ms = (rest_ms * 2).min(LAST_RESTART_MS);
        restart = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_os_net::dhcp::DhcpState;
    use makepad_os_net::tcp::{RawTx, EINPROGRESS, OPT_TAKE_ERROR};

    const CARD: [u8; 6] = [2, 0, 0, 0, 0, 1];
    const RADIO: [u8; 6] = [2, 0, 0, 0, 0, 2];

    fn link(mac: [u8; 6], generation: u64) -> Option<Uplink> {
        Some(Uplink { mac, generation })
    }

    #[test]
    fn a_card_keeps_its_link_through_a_renegotiation() {
        let mut c = CardLink::new(0);
        let mut at = |ms, mbps| (c.is_up(ms, mbps), c.generation());
        assert_eq!(at(0, 1000), (true, 1));
        assert_eq!(at(1_000, 0), (true, 1), "renegotiation");
        assert_eq!(at(4_000, 0), (false, 1));
        assert_eq!(at(5_000, 100), (true, 2), "a new link");
        assert_eq!(at(6_000, 1000), (true, 2));
        assert_eq!(at(7_000, 0), (true, 2));
        assert_eq!(at(8_000, 1000), (true, 3), "however short the break");
    }

    #[test]
    fn a_card_without_a_speed_counts_by_its_frames() {
        let mut c = CardLink::new(0);
        assert_eq!([9_000, 10_000].map(|ms| c.is_up(ms, 0)), [true, false]);
        c.heard(20_000);
        assert_eq!([79_000, 80_000].map(|ms| c.is_up(ms, 0)), [true, false]);
        assert_eq!((c.generation(), c.reports_link()), (0, false));
    }

    fn stack_of(links: &[Attachment; 2]) -> NetStack {
        NetStack::new(links[0].config(), [7; 32])
    }

    /// The frames that wait on `iface`.
    fn sent(stack: &NetStack, iface: IfId) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        stack.flush_tx_on(iface, &mut RawTx::default(), 1 << 20, |frame| {
            out.push(frame.to_vec());
            0
        });
        out
    }

    /// A DHCP server's answer in its frame.
    fn answer(xid: u32, kind: u8, mac: [u8; 6], ip: [u8; 4]) -> Vec<u8> {
        let mut p = vec![0; 42 + 236];
        p[..6].fill(0xff);
        p[12] = 8;
        p[14..24].copy_from_slice(&[0x45, 0, 0, 0, 0, 0, 0, 0, 64, 17]);
        p[26..30].copy_from_slice(&[ip[0], ip[1], ip[2], 1]);
        p[30..34].fill(0xff);
        p[34..38].copy_from_slice(&[0, 67, 0, 68]);
        p[42..46].copy_from_slice(&[2, 1, 6, 0]);
        p[46..50].copy_from_slice(&xid.to_be_bytes());
        p[58..62].copy_from_slice(&ip);
        p[70..76].copy_from_slice(&mac);
        p.extend([0x63, 0x82, 0x53, 0x63, 53, 1, kind, 1, 4, 255, 255, 255, 0, 54, 4, ip[0], ip[1], ip[2], 1, 255]);
        let len = p.len() as u16;
        p[16..18].copy_from_slice(&(len - 14).to_be_bytes());
        p[38..40].copy_from_slice(&(len - 34).to_be_bytes());
        let mut sum: u32 = p[14..34].chunks(2).map(|w| u32::from(u16::from_be_bytes([w[0], w[1]]))).sum();
        while sum > 0xffff { sum = (sum & 0xffff) + (sum >> 16); }
        p[24..26].copy_from_slice(&(!(sum as u16)).to_be_bytes());
        p
    }

    /// One turn of the interface's DHCP client: what came for it, and its next message.
    fn turn(stack: &NetStack, a: &mut Attachment) {
        let (id, client) = a.dhcp.as_mut().unwrap();
        let mut buf = [0; 1500];
        loop {
            let n = stack.recv(*id, &mut buf, 0, &mut (0, 0));
            if n <= 0 { break; }
            if let Some(lease) = client.on_packet(&buf[..n as usize], 1) {
                stack.reconfigure_on(a.iface, NetConfig { local_ip: lease.ip, subnet_mask: lease.subnet_mask, ..stack.config_on(a.iface) });
            }
        }
        if let Some((to, packet)) = client.poll(1) {
            assert!(stack.send(*id, &packet, Some((u32::from_ne_bytes(to), 67))) > 0);
        }
    }

    /// Leases `ip` on one interface. Every message leaves by it, with its own address.
    fn lease(stack: &NetStack, a: &mut Attachment, mac: [u8; 6], ip: [u8; 4]) {
        let xid = a.dhcp.as_ref().unwrap().1.xid();
        for kind in [2, 5] {
            turn(stack, a);
            let asked = sent(stack, a.iface);
            assert_eq!(asked.iter().map(|f| (&f[6..12], &f[70..76])).collect::<Vec<_>>(), [(&mac[..], &mac[..])]);
            stack.receive_frame_on(a.iface, &answer(xid, kind, mac, ip), 1);
        }
        turn(stack, a);
        assert_eq!(stack.config_on(a.iface).local_ip, ip);
    }

    const HOME: [u8; 4] = [192, 0, 2, 9];
    const AIR: [u8; 4] = [198, 51, 100, 9];

    #[test]
    fn both_links_lease_at_once_and_wifi_comes_and_goes_alone() {
        let mut links = [Attachment::new(IfId::Ethernet, false), Attachment::new(IfId::Wifi, false)];
        let stack = stack_of(&links);
        let [ethernet, wifi] = &mut links;
        assert_eq!(ethernet.follow(&stack, link(CARD, 1), 1, 0), Change::Moved);
        assert_eq!(wifi.follow(&stack, link(RADIO, 7), 2, 0), Change::Moved);
        stack.set_link_up(IfId::Wifi, true);
        // The servers' answers cross.
        lease(&stack, wifi, RADIO, AIR);
        lease(&stack, ethernet, CARD, HOME);
        assert!(IfId::ALL.map(|i| stack.config_on(i).local_ip) == [HOME, AIR] && ethernet.mdns.is_some() && wifi.mdns.is_some());
        assert_eq!(stack.default_iface(), IfId::Ethernet);

        let dial = |to: [u8; 4]| {
            let id = stack.open(2, 1, 0) as u32;
            assert_eq!(stack.connect(id, u32::from_ne_bytes(to), 80), -EINPROGRESS);
            id
        };
        let connections = [dial([192, 0, 2, 1]), dial([198, 51, 100, 1])];
        assert_eq!(wifi.follow(&stack, None, 3, 0), Change::Moved);
        stack.set_link_up(IfId::Wifi, false);
        assert!(wifi.dhcp.is_none() && wifi.mdns.is_none() && stack.config_on(IfId::Wifi).local_ip == [0; 4]);
        assert_eq!((stack.config().local_ip, ethernet.lease().map(|l| l.ip)), (HOME, Some(HOME)));
        assert_eq!(connections.map(|id| stack.set_opt(id, OPT_TAKE_ERROR, 0) != 0), [false, true]);
        // The ports are free again.
        assert_eq!(wifi.follow(&stack, link(RADIO, 8), 4, 0), Change::Moved);
        stack.set_link_up(IfId::Wifi, true);
        lease(&stack, wifi, RADIO, AIR);

        // The cable goes: what is new leaves by the address Wi-Fi has already.
        stack.set_link_up(IfId::Ethernet, false);
        assert_eq!((stack.default_iface(), stack.config_on(IfId::Wifi).local_ip), (IfId::Wifi, AIR));
        // Another association is another network.
        assert_eq!(wifi.follow(&stack, link(RADIO, 9), 5, 0), Change::Moved);
        assert_eq!((stack.config_on(IfId::Wifi).local_ip, stack.config().local_ip), ([0; 4], HOME));
    }

    #[test]
    fn a_translated_card_leases_nothing_and_wifi_does_beside_it() {
        let mut links = [Attachment::new(IfId::Ethernet, true), Attachment::new(IfId::Wifi, false)];
        let stack = stack_of(&links);
        let [ethernet, wifi] = &mut links;
        assert_eq!(ethernet.follow(&stack, link(CARD, 1), 1, 0), Change::Moved);
        assert!(ethernet.dhcp.is_none() && ethernet.mdns.is_none() && !ethernet.drop_ended_lease(&stack));
        wifi.follow(&stack, link(RADIO, 7), 2, 0);
        lease(&stack, wifi, RADIO, AIR);
        assert_eq!(IfId::ALL.map(|i| stack.config_on(i).local_ip), [NET_GUEST_IP, AIR]);
        assert_eq!(ethernet.follow(&stack, link(CARD, 2), 3, 0), Change::Relinked);
        assert_eq!(IfId::ALL.map(|i| stack.config_on(i).local_ip), [NET_GUEST_IP, AIR]);
    }

    #[test]
    fn a_link_that_returns_keeps_the_address_until_the_network_refuses_it() {
        let mut a = Attachment::new(IfId::Ethernet, false);
        let stack = NetStack::new(a.config(), [7; 32]);
        a.follow(&stack, link(CARD, 1), 1, 0);
        lease(&stack, &mut a, CARD, HOME);
        assert!(!a.drop_ended_lease(&stack));
        assert_eq!(a.follow(&stack, link(CARD, 1), 4, 0), Change::None);

        assert_eq!(a.follow(&stack, link(CARD, 2), 5, 1_000), Change::Relinked);
        assert_eq!(stack.config().local_ip, HOME);
        let dhcp = &a.dhcp.as_ref().unwrap().1;
        assert_eq!((dhcp.state(), dhcp.xid()), (DhcpState::Rebooting, 5));
        a.dhcp.as_mut().unwrap().1.poll(1_000);
        stack.receive_frame(&answer(5, 6, CARD, HOME), 1);
        turn(&stack, &mut a);
        assert!(a.drop_ended_lease(&stack) && !a.drop_ended_lease(&stack));
        assert_eq!((stack.config().local_ip, stack.config().local_mac), ([0; 4], CARD));
        // Another card is no new link of this one.
        assert_eq!(a.follow(&stack, link(RADIO, 2), 6, 0), Change::Moved);
    }

    #[test]
    fn a_panic_restarts_the_worker_with_growing_rests() {
        let (now, rests, runs) = (std::cell::Cell::new(0), std::cell::RefCell::new(Vec::new()), std::cell::Cell::new(0));
        let done = supervise(|| now.get(), |ms| rests.borrow_mut().push(ms), |restart| {
            assert_eq!(restart, runs.replace(runs.get() + 1) > 0);
            if runs.get() == 11 { now.set(now.get() + GOOD_RUN_MS); }
            if runs.get() < 13 { std::panic::resume_unwind(Box::new(())); }
            7
        });
        assert_eq!(done, 7);
        assert_eq!(*rests.borrow(), [100, 200, 400, 800, 1600, 3200, 6400, 12_800, 25_600, 30_000, 100, 200]);
    }
}
