//! Pure-Rust DHCPv4 client state machine (RFC 2131 / RFC 2132, `#![forbid(unsafe_code)]`, sans-IO).

use alloc::{vec, vec::Vec};

pub const DHCP_SERVER_PORT: u16 = 67;
pub const DHCP_CLIENT_PORT: u16 = 68;
pub const DHCP_MAGIC_COOKIE: [u8; 4] = [0x63, 0x82, 0x53, 0x63];

const DHCP_MSG_DISCOVER: u8 = 1;
const DHCP_MSG_OFFER: u8 = 2;
const DHCP_MSG_REQUEST: u8 = 3;
const DHCP_MSG_ACK: u8 = 5;
const DHCP_MSG_NAK: u8 = 6;

const OPT_PAD: u8 = 0;
const OPT_SUBNET_MASK: u8 = 1;
const OPT_ROUTER: u8 = 3;
const OPT_DNS: u8 = 6;
const OPT_NTP: u8 = 42;
const OPT_REQUESTED_IP: u8 = 50;
const OPT_LEASE_TIME: u8 = 51;
const OPT_MSG_TYPE: u8 = 53;
const OPT_SERVER_ID: u8 = 54;
const OPT_PARAM_REQ_LIST: u8 = 55;
const OPT_RENEWAL_T1: u8 = 58;
const OPT_REBIND_T2: u8 = 59;
const OPT_CLIENT_ID: u8 = 61;
const OPT_END: u8 = 255;

const BROADCAST_IP: [u8; 4] = [255, 255, 255, 255];
/// The soonest renewal: a server that names less would have the client ask without a pause.
const MIN_T1_SECS: u32 = 30;
/// How often a known address is asked for again before the client starts over.
const REBOOT_TRIES: u32 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DhcpState {
    Init,
    Selecting,
    Requesting,
    Bound,
    Renewing,
    Rebinding,
    /// Asks whether the address of an earlier lease still holds on this link (INIT-REBOOT).
    Rebooting,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DhcpLease {
    pub ip: [u8; 4],
    pub subnet_mask: [u8; 4],
    pub router: [u8; 4],
    pub server_id: [u8; 4],
    pub dns: [[u8; 4]; 2],
    pub dns_count: usize,
    pub ntp: [[u8; 4]; 2],
    pub ntp_count: usize,
    pub lease_secs: u32,
    pub t1_secs: u32,
    pub t2_secs: u32,
    pub bound_at_ms: u64,
}

/// Sans-IO DHCPv4 client supporting full DORA, T1 unicast renewal, T2 broadcast rebinding,
/// exponential backoff, and NAK recovery.
pub struct DhcpClient {
    mac: [u8; 6],
    xid: u32,
    state: DhcpState,
    offered: Option<DhcpLease>,
    lease: Option<DhcpLease>,
    retry_at_ms: u64,
    retries: u32,
}

impl DhcpClient {
    pub fn new(mac: [u8; 6], xid: u32) -> Self {
        Self {
            mac,
            xid,
            state: DhcpState::Init,
            offered: None,
            lease: None,
            retry_at_ms: 0,
            retries: 0,
        }
    }

    pub fn state(&self) -> DhcpState {
        self.state
    }

    pub fn lease(&self) -> Option<DhcpLease> {
        self.lease
    }

    pub fn xid(&self) -> u32 {
        self.xid
    }

    fn backoff_ms(retries: u32) -> u64 {
        let shift = retries.min(4);
        1000u64 << shift // 1s, 2s, 4s, 8s, 16s
    }

    fn reset_to_init(&mut self, now_ms: u64) {
        self.state = DhcpState::Init;
        self.offered = None;
        self.lease = None;
        self.retries = 0;
        self.retry_at_ms = now_ms;
        self.xid = self.xid.wrapping_add(1);
    }

    /// The link came back, perhaps on another network: asks for the leased address again. The
    /// lease holds until a server refuses it or none answers.
    pub fn reboot(&mut self, now_ms: u64, xid: u32) {
        if self.lease.is_none() {
            self.reset_to_init(now_ms);
        } else {
            self.state = DhcpState::Rebooting;
            self.offered = None;
            self.retries = 0;
            self.retry_at_ms = now_ms;
        }
        self.xid = xid;
    }

    /// Advances DHCP timers (`DISCOVER` backoff 1..16s, `T1` unicast RENEW, `T2` broadcast REBIND).
    /// Returns optional `(dst_ip, udp_payload)` to send from UDP port 68 -> port 67.
    pub fn poll(&mut self, now_ms: u64) -> Option<([u8; 4], Vec<u8>)> {
        match self.state {
            DhcpState::Init => {
                self.state = DhcpState::Selecting;
                self.retries = 1;
                self.retry_at_ms = now_ms.saturating_add(Self::backoff_ms(0));
                Some((BROADCAST_IP, self.build_discover()))
            }
            DhcpState::Selecting => {
                if now_ms < self.retry_at_ms {
                    return None;
                }
                let wait = Self::backoff_ms(self.retries);
                self.retries = self.retries.saturating_add(1);
                self.retry_at_ms = now_ms.saturating_add(wait);
                Some((BROADCAST_IP, self.build_discover()))
            }
            DhcpState::Requesting => {
                if now_ms < self.retry_at_ms {
                    return None;
                }
                let Some(offer) = self.offered else {
                    self.reset_to_init(now_ms);
                    return self.poll(now_ms);
                };
                if self.retries >= 5 {
                    self.reset_to_init(now_ms);
                    return self.poll(now_ms);
                }
                let wait = Self::backoff_ms(self.retries);
                self.retries = self.retries.saturating_add(1);
                self.retry_at_ms = now_ms.saturating_add(wait);
                Some((BROADCAST_IP, self.build_request_selecting(&offer)))
            }
            DhcpState::Bound => {
                let lease = self.lease?;
                let t1_ms = lease.bound_at_ms.saturating_add(u64::from(lease.t1_secs) * 1000);
                if now_ms < t1_ms {
                    return None;
                }
                self.state = DhcpState::Renewing;
                self.retries = 1;
                self.retry_at_ms = now_ms.saturating_add(Self::backoff_ms(0));
                let dst = if lease.server_id != [0; 4] { lease.server_id } else { BROADCAST_IP };
                Some((dst, self.build_request_renew(&lease, false)))
            }
            DhcpState::Renewing => {
                let lease = self.lease?;
                let t2_ms = lease.bound_at_ms.saturating_add(u64::from(lease.t2_secs) * 1000);
                if now_ms >= t2_ms {
                    self.state = DhcpState::Rebinding;
                    self.retries = 1;
                    self.retry_at_ms = now_ms.saturating_add(Self::backoff_ms(0));
                    return Some((BROADCAST_IP, self.build_request_renew(&lease, true)));
                }
                if now_ms < self.retry_at_ms {
                    return None;
                }
                let wait = Self::backoff_ms(self.retries);
                self.retries = self.retries.saturating_add(1);
                self.retry_at_ms = now_ms.saturating_add(wait);
                let dst = if lease.server_id != [0; 4] { lease.server_id } else { BROADCAST_IP };
                Some((dst, self.build_request_renew(&lease, false)))
            }
            DhcpState::Rebinding => {
                let lease = self.lease?;
                let exp_ms = lease.bound_at_ms.saturating_add(u64::from(lease.lease_secs) * 1000);
                if now_ms >= exp_ms {
                    self.reset_to_init(now_ms);
                    return self.poll(now_ms);
                }
                if now_ms < self.retry_at_ms {
                    return None;
                }
                let wait = Self::backoff_ms(self.retries);
                self.retries = self.retries.saturating_add(1);
                self.retry_at_ms = now_ms.saturating_add(wait);
                Some((BROADCAST_IP, self.build_request_renew(&lease, true)))
            }
            DhcpState::Rebooting => {
                if now_ms < self.retry_at_ms {
                    return None;
                }
                let held = self.lease.filter(|l| now_ms < l.bound_at_ms.saturating_add(u64::from(l.lease_secs) * 1000));
                let Some(lease) = held.filter(|_| self.retries < REBOOT_TRIES) else {
                    self.reset_to_init(now_ms);
                    return self.poll(now_ms);
                };
                self.retry_at_ms = now_ms.saturating_add(Self::backoff_ms(self.retries));
                self.retries += 1;
                Some((BROADCAST_IP, self.build_request_reboot(&lease)))
            }
        }
    }

    /// Processes an incoming UDP port 68 payload. Validates magic cookie `0x63825363`,
    /// `op == 2`, `xid`, and `chaddr == mac`. Parses options 1, 3, 6, 42, 51, 53, 54, 58, 59.
    /// Returns `Some(lease)` when transitioning into `Bound` or renewing.
    pub fn on_packet(&mut self, payload: &[u8], now_ms: u64) -> Option<DhcpLease> {
        let parsed = parse_dhcp_reply(payload, self.xid, &self.mac)?;
        match (self.state, parsed.msg_type) {
            (DhcpState::Selecting, DHCP_MSG_OFFER) => {
                if !is_host_address(parsed.yiaddr) || parsed.server_id == [0; 4] {
                    return None;
                }
                self.offered = Some(parsed.into_lease(now_ms));
                self.state = DhcpState::Requesting;
                self.retries = 0;
                self.retry_at_ms = now_ms;
                None
            }
            (DhcpState::Requesting | DhcpState::Renewing | DhcpState::Rebinding | DhcpState::Rebooting, DHCP_MSG_ACK) => {
                if !is_host_address(parsed.yiaddr) {
                    return None;
                }
                let mut lease = parsed.into_lease(now_ms);
                // Preserve server_id/router/subnet from prior offer/lease if server omitted them on renew ACK.
                if let Some(prev) = self.lease.or(self.offered) {
                    if lease.server_id == [0; 4] { lease.server_id = prev.server_id; }
                    if lease.subnet_mask == [0; 4] { lease.subnet_mask = prev.subnet_mask; }
                    if lease.router == [0; 4] { lease.router = prev.router; }
                }
                self.lease = Some(lease);
                self.offered = None;
                self.state = DhcpState::Bound;
                self.retries = 0;
                Some(lease)
            }
            (DhcpState::Requesting | DhcpState::Renewing | DhcpState::Rebinding | DhcpState::Rebooting, DHCP_MSG_NAK) => {
                self.reset_to_init(now_ms);
                None
            }
            _ => None,
        }
    }

    fn build_base(&self, ciaddr: [u8; 4], broadcast: bool) -> Vec<u8> {
        let mut p = vec![0u8; 240];
        p[0] = 1; // BOOTREQUEST
        p[1] = 1; // Ethernet
        p[2] = 6; // MAC len
        p[4..8].copy_from_slice(&self.xid.to_be_bytes());
        if broadcast {
            p[10..12].copy_from_slice(&0x8000u16.to_be_bytes());
        }
        p[12..16].copy_from_slice(&ciaddr);
        p[28..34].copy_from_slice(&self.mac);
        p[236..240].copy_from_slice(&DHCP_MAGIC_COOKIE);
        p
    }

    fn push_common_options(&self, p: &mut Vec<u8>, msg_type: u8) {
        p.extend_from_slice(&[OPT_MSG_TYPE, 1, msg_type]);
        // Client Identifier (type 1 = Ethernet + MAC)
        p.extend_from_slice(&[OPT_CLIENT_ID, 7, 1]);
        p.extend_from_slice(&self.mac);
        // Parameter Request List: Subnet, Router, DNS, NTP, Lease, T1, T2
        let params = [OPT_SUBNET_MASK, OPT_ROUTER, OPT_DNS, OPT_NTP, OPT_LEASE_TIME, OPT_RENEWAL_T1, OPT_REBIND_T2];
        p.push(OPT_PARAM_REQ_LIST);
        p.push(params.len() as u8);
        p.extend_from_slice(&params);
    }

    fn finish_packet(mut p: Vec<u8>) -> Vec<u8> {
        p.push(OPT_END);
        // RFC 2131 / BOOTP compatibility: pad to at least 300 bytes.
        if p.len() < 300 {
            p.resize(300, 0);
        }
        p
    }

    fn build_discover(&self) -> Vec<u8> {
        let mut p = self.build_base([0; 4], true);
        self.push_common_options(&mut p, DHCP_MSG_DISCOVER);
        Self::finish_packet(p)
    }

    fn build_request_selecting(&self, offer: &DhcpLease) -> Vec<u8> {
        let mut p = self.build_base([0; 4], true);
        self.push_common_options(&mut p, DHCP_MSG_REQUEST);
        p.extend_from_slice(&[OPT_REQUESTED_IP, 4]);
        p.extend_from_slice(&offer.ip);
        p.extend_from_slice(&[OPT_SERVER_ID, 4]);
        p.extend_from_slice(&offer.server_id);
        Self::finish_packet(p)
    }

    /// No server identifier: every server may answer (RFC 2131 4.3.2).
    fn build_request_reboot(&self, lease: &DhcpLease) -> Vec<u8> {
        let mut p = self.build_base([0; 4], true);
        self.push_common_options(&mut p, DHCP_MSG_REQUEST);
        p.extend_from_slice(&[OPT_REQUESTED_IP, 4]);
        p.extend_from_slice(&lease.ip);
        Self::finish_packet(p)
    }

    fn build_request_renew(&self, lease: &DhcpLease, broadcast: bool) -> Vec<u8> {
        let mut p = self.build_base(lease.ip, broadcast);
        self.push_common_options(&mut p, DHCP_MSG_REQUEST);
        Self::finish_packet(p)
    }
}

struct ParsedReply {
    msg_type: u8,
    yiaddr: [u8; 4],
    subnet_mask: [u8; 4],
    router: [u8; 4],
    server_id: [u8; 4],
    dns: [[u8; 4]; 2],
    dns_count: usize,
    ntp: [[u8; 4]; 2],
    ntp_count: usize,
    lease_secs: u32,
    t1_secs: Option<u32>,
    t2_secs: Option<u32>,
}

impl ParsedReply {
    fn into_lease(self, now_ms: u64) -> DhcpLease {
        let lease_secs = self.lease_secs.max(60);
        let t1_secs = self.t1_secs.unwrap_or(lease_secs / 2).clamp(MIN_T1_SECS, lease_secs);
        let t2_secs = self.t2_secs.unwrap_or(lease_secs.saturating_mul(7) / 8).clamp(t1_secs, lease_secs);
        let subnet_mask = if self.subnet_mask == [0; 4] { [255, 255, 255, 0] } else { self.subnet_mask };
        DhcpLease {
            ip: self.yiaddr,
            subnet_mask,
            router: self.router,
            server_id: self.server_id,
            dns: self.dns,
            dns_count: self.dns_count,
            ntp: self.ntp,
            ntp_count: self.ntp_count,
            lease_secs,
            t1_secs,
            t2_secs,
            bound_at_ms: now_ms,
        }
    }
}

/// Whether a machine can have `ip`: not this network, loopback, multicast, reserved or broadcast.
fn is_host_address(ip: [u8; 4]) -> bool {
    !matches!(ip[0], 0 | 127 | 224..)
}

/// Adds the addresses of one option to those of earlier ones, as many as there is room for.
fn add_addresses(list: &mut [[u8; 4]; 2], count: &mut usize, val: &[u8]) {
    let (addresses, _) = val.as_chunks::<4>();
    for (slot, address) in list.iter_mut().skip(*count).zip(addresses) {
        *slot = *address;
        *count += 1;
    }
}

fn parse_dhcp_reply(pkt: &[u8], expected_xid: u32, expected_mac: &[u8; 6]) -> Option<ParsedReply> {
    if pkt.len() < 240 || pkt[0] != 2 || pkt[1] != 1 || pkt[2] != 6 {
        return None;
    }
    let xid = u32::from_be_bytes(pkt[4..8].try_into().unwrap());
    if xid != expected_xid || &pkt[28..34] != expected_mac || pkt[236..240] != DHCP_MAGIC_COOKIE {
        return None;
    }
    let yiaddr: [u8; 4] = pkt[16..20].try_into().unwrap();
    let mut reply = ParsedReply {
        msg_type: 0,
        yiaddr,
        subnet_mask: [0; 4],
        router: [0; 4],
        server_id: [0; 4],
        dns: [[0; 4]; 2],
        dns_count: 0,
        ntp: [[0; 4]; 2],
        ntp_count: 0,
        lease_secs: 3600,
        t1_secs: None,
        t2_secs: None,
    };
    let mut i = 240;
    while i < pkt.len() {
        let code = pkt[i];
        i += 1;
        if code == OPT_PAD {
            continue;
        }
        if code == OPT_END {
            break;
        }
        if i >= pkt.len() {
            return None;
        }
        let len = pkt[i] as usize;
        i += 1;
        if i + len > pkt.len() {
            return None;
        }
        let val = &pkt[i..i + len];
        i += len;
        match code {
            OPT_MSG_TYPE if len == 1 => reply.msg_type = val[0],
            OPT_SUBNET_MASK if len == 4 => reply.subnet_mask.copy_from_slice(val),
            OPT_ROUTER if len >= 4 => reply.router.copy_from_slice(&val[..4]),
            OPT_SERVER_ID if len == 4 => reply.server_id.copy_from_slice(val),
            OPT_LEASE_TIME if len == 4 => reply.lease_secs = u32::from_be_bytes(val.try_into().unwrap()),
            OPT_RENEWAL_T1 if len == 4 => reply.t1_secs = Some(u32::from_be_bytes(val.try_into().unwrap())),
            OPT_REBIND_T2 if len == 4 => reply.t2_secs = Some(u32::from_be_bytes(val.try_into().unwrap())),
            OPT_DNS if len % 4 == 0 => add_addresses(&mut reply.dns, &mut reply.dns_count, val),
            OPT_NTP if len % 4 == 0 => add_addresses(&mut reply.ntp, &mut reply.ntp_count, val),
            _ => {}
        }
    }
    (reply.msg_type != 0).then_some(reply)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_server_pkt(
        xid: u32,
        mac: [u8; 6],
        yiaddr: [u8; 4],
        msg_type: u8,
        server_id: [u8; 4],
        lease_secs: u32,
        t1: Option<u32>,
        t2: Option<u32>,
    ) -> Vec<u8> {
        let mut p = vec![0u8; 240];
        p[0] = 2;
        p[1] = 1;
        p[2] = 6;
        p[4..8].copy_from_slice(&xid.to_be_bytes());
        p[16..20].copy_from_slice(&yiaddr);
        p[28..34].copy_from_slice(&mac);
        p[236..240].copy_from_slice(&DHCP_MAGIC_COOKIE);
        p.extend_from_slice(&[OPT_MSG_TYPE, 1, msg_type]);
        p.extend_from_slice(&[OPT_SERVER_ID, 4]);
        p.extend_from_slice(&server_id);
        if msg_type != DHCP_MSG_NAK {
            p.extend_from_slice(&[OPT_SUBNET_MASK, 4, 255, 255, 255, 0]);
            p.extend_from_slice(&[OPT_ROUTER, 4]);
            p.extend_from_slice(&server_id);
            p.extend_from_slice(&[OPT_DNS, 8, 1, 1, 1, 1, 9, 9, 9, 9]);
            p.extend_from_slice(&[OPT_NTP, 8, 162, 159, 200, 1, 162, 159, 200, 123]);
            p.extend_from_slice(&[OPT_LEASE_TIME, 4]);
            p.extend_from_slice(&lease_secs.to_be_bytes());
            if let Some(v) = t1 {
                p.extend_from_slice(&[OPT_RENEWAL_T1, 4]);
                p.extend_from_slice(&v.to_be_bytes());
            }
            if let Some(v) = t2 {
                p.extend_from_slice(&[OPT_REBIND_T2, 4]);
                p.extend_from_slice(&v.to_be_bytes());
            }
        }
        p.push(OPT_END);
        p
    }

    #[test]
    fn dhcp_full_dora_and_renewal_state_machine() {
        let mac = [0x02, 0x11, 0x22, 0x33, 0x44, 0x55];
        let mut client = DhcpClient::new(mac, 0x1234_5678);
        assert_eq!(client.state(), DhcpState::Init);

        // 1. DISCOVER
        let (dst, disc) = client.poll(1000).expect("DISCOVER emitted");
        assert_eq!(dst, BROADCAST_IP);
        assert_eq!(disc[0], 1);
        assert_eq!(&disc[236..240], &DHCP_MAGIC_COOKIE);
        assert_eq!(client.state(), DhcpState::Selecting);

        // Bad XID offer is ignored.
        let bad_xid = build_server_pkt(0xdead_beef, mac, [192, 0, 2, 50], DHCP_MSG_OFFER, [192, 0, 2, 1], 120, Some(60), Some(105));
        assert!(client.on_packet(&bad_xid, 1100).is_none());
        assert_eq!(client.state(), DhcpState::Selecting);

        // 2. Valid OFFER -> Requesting -> REQUEST emitted.
        let offer = build_server_pkt(client.xid(), mac, [192, 0, 2, 50], DHCP_MSG_OFFER, [192, 0, 2, 1], 120, Some(60), Some(105));
        assert!(client.on_packet(&offer, 1200).is_none());
        assert_eq!(client.state(), DhcpState::Requesting);
        let (req_dst, req_pkt) = client.poll(1200).expect("REQUEST emitted");
        assert_eq!(req_dst, BROADCAST_IP);
        assert_eq!(req_pkt[242], DHCP_MSG_REQUEST);

        // 3. ACK -> Bound with all options 1/3/6/42/51/54/58/59 parsed.
        let ack = build_server_pkt(client.xid(), mac, [192, 0, 2, 50], DHCP_MSG_ACK, [192, 0, 2, 1], 120, Some(60), Some(105));
        let lease = client.on_packet(&ack, 1300).expect("ACK yields lease");
        assert_eq!(client.state(), DhcpState::Bound);
        assert_eq!(lease.ip, [192, 0, 2, 50]);
        assert_eq!(lease.subnet_mask, [255, 255, 255, 0]);
        assert_eq!(lease.router, [192, 0, 2, 1]);
        assert_eq!(lease.server_id, [192, 0, 2, 1]);
        assert_eq!((lease.dns_count, lease.dns), (2, [[1, 1, 1, 1], [9, 9, 9, 9]]));
        assert_eq!((lease.ntp_count, lease.ntp), (2, [[162, 159, 200, 1], [162, 159, 200, 123]]));
        assert_eq!((lease.lease_secs, lease.t1_secs, lease.t2_secs), (120, 60, 105));

        // 4. Before T1: no packet. At T1 (1300 + 60_000): unicast RENEW to server_id.
        assert!(client.poll(60_000).is_none());
        let (renew_dst, renew_pkt) = client.poll(61_300).expect("T1 RENEW emitted");
        assert_eq!(client.state(), DhcpState::Renewing);
        assert_eq!(renew_dst, [192, 0, 2, 1]);
        assert_eq!(&renew_pkt[12..16], &[192, 0, 2, 50]); // ciaddr populated

        // 5. NAK during renewal -> drops lease, resets to Init, emits fresh DISCOVER.
        let nak = build_server_pkt(client.xid(), mac, [0; 4], DHCP_MSG_NAK, [192, 0, 2, 1], 0, None, None);
        assert!(client.on_packet(&nak, 61_500).is_none());
        assert_eq!(client.state(), DhcpState::Init);
        assert!(client.lease().is_none());
        let (redisc_dst, redisc) = client.poll(61_500).expect("re-DISCOVER emitted");
        assert_eq!(redisc_dst, BROADCAST_IP);
        assert_eq!(redisc[242], DHCP_MSG_DISCOVER);
        assert_eq!(client.state(), DhcpState::Selecting);
    }

    const MAC: [u8; 6] = [2, 0, 0, 0, 0, 9];
    const SERVER: [u8; 4] = [192, 0, 2, 1];

    fn reply(client: &DhcpClient, ip: [u8; 4], kind: u8, t1: Option<u32>) -> Vec<u8> {
        build_server_pkt(client.xid(), MAC, ip, kind, SERVER, 120, t1, None)
    }

    fn bound(ip: [u8; 4]) -> DhcpClient {
        let mut client = DhcpClient::new(MAC, 5);
        client.poll(0);
        client.on_packet(&reply(&client, ip, DHCP_MSG_OFFER, None), 0);
        client.on_packet(&reply(&client, ip, DHCP_MSG_ACK, None), 0).unwrap();
        client
    }

    #[test]
    fn repeated_address_options_fill_two_slots_and_no_more() {
        let client = DhcpClient::new(MAC, 5);
        let mut p = reply(&client, [192, 0, 2, 50], DHCP_MSG_ACK, None);
        p.pop();
        for i in 0..3 {
            p.extend_from_slice(&[OPT_DNS, 8, 8, 8, 8, i, 8, 8, 4, i, OPT_NTP, 4, 10, 0, 0, i, OPT_DNS, 0]);
        }
        p.push(OPT_END);
        let parsed = parse_dhcp_reply(&p, 5, &MAC).unwrap();
        assert_eq!((parsed.dns_count, parsed.dns), (2, [[1, 1, 1, 1], [9, 9, 9, 9]]));
        assert_eq!((parsed.ntp_count, parsed.ntp), (2, [[162, 159, 200, 1], [162, 159, 200, 123]]));
        // One address each, over two options.
        let (mut list, mut count) = ([[0; 4]; 2], 0);
        add_addresses(&mut list, &mut count, &[1, 2, 3, 4]);
        add_addresses(&mut list, &mut count, &[5, 6, 7, 8, 9, 9, 9, 9]);
        assert_eq!((count, list), (2, [[1, 2, 3, 4], [5, 6, 7, 8]]));
    }

    #[test]
    fn leases_need_a_host_address_and_a_pause_before_renewal() {
        for ip in [[0; 4], [127, 0, 0, 1], [224, 0, 0, 1], [255; 4]] {
            let mut client = DhcpClient::new(MAC, 5);
            client.poll(0);
            client.on_packet(&reply(&client, ip, DHCP_MSG_OFFER, None), 0);
            assert_eq!(client.state(), DhcpState::Selecting, "{ip:?}");
        }
        let mut client = DhcpClient::new(MAC, 5);
        client.poll(0);
        client.on_packet(&reply(&client, [192, 0, 2, 50], DHCP_MSG_OFFER, Some(0)), 0);
        let lease = client.on_packet(&reply(&client, [192, 0, 2, 50], DHCP_MSG_ACK, Some(0)), 0).unwrap();
        assert_eq!(lease.t1_secs, MIN_T1_SECS);
        // Nobody renews it: at its end the client has no address any more.
        while client.lease().is_some() { client.poll(lease.bound_at_ms + 120_000); }
        assert_eq!(client.state(), DhcpState::Selecting);
    }

    #[test]
    fn a_link_that_returns_asks_for_the_same_address() {
        let ip = [192, 0, 2, 50];
        let mut client = bound(ip);
        client.reboot(1000, 77);
        let (dst, request) = client.poll(1000).unwrap();
        assert_eq!((dst, &request[4..8], &request[12..16]), (BROADCAST_IP, &77u32.to_be_bytes()[..], &[0; 4][..]));
        assert!(request.windows(6).any(|w| w == [OPT_REQUESTED_IP, 4, 192, 0, 2, 50]));
        assert!(!request.windows(6).any(|w| w == [OPT_SERVER_ID, 4, 192, 0, 2, 1]));
        assert!(client.lease().is_some(), "connections live on while the server is asked");
        assert_eq!(client.on_packet(&reply(&client, ip, DHCP_MSG_ACK, None), 1100).unwrap().ip, ip);
        assert_eq!(client.state(), DhcpState::Bound);

        // Another network: its server refuses, or nobody answers.
        client.reboot(2000, 78);
        client.poll(2000);
        client.on_packet(&reply(&client, [0; 4], DHCP_MSG_NAK, None), 2001);
        assert_eq!((client.state(), client.lease()), (DhcpState::Init, None));
        let mut client = bound(ip);
        client.reboot(0, 79);
        assert_eq!([0, 1000, 3000].map(|at| client.poll(at).unwrap().1[242]), [DHCP_MSG_REQUEST; 3]);
        assert_eq!(client.poll(7000).unwrap().1[242], DHCP_MSG_DISCOVER);
        assert!(client.lease().is_none());
    }
}
