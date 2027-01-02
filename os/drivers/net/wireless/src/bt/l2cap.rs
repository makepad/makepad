//! L2CAP over BR/EDR ACL links (Core spec Vol 3 Part A), basic mode only: reassembly of ACL
//! fragments into PDUs, the signaling channel (CID 1) and connection-oriented channels; and
//! the LE fixed channels (ATT, LE signaling, SMP), whose PDUs pass through as
//! [`L2capEvent::FixedData`] for the GATT and SMP clients.
//!
//! Sans-IO: ACL data goes in through [`L2cap::on_acl`]; PDUs to send collect in [`L2cap::tx`]
//! as `(handle, pdu)` with their basic header, for the controller to fragment; what happens to
//! channels comes out as [`L2capEvent`]s.
//!
//! A PDU longer than [`MAX_L2CAP_MTU`] is dropped while it arrives (its fragments are skipped,
//! never buffered), as is a fragment that does not continue a PDU; both are counted in
//! [`L2cap::dropped`]. Cost per ACL fragment: one append; per PDU: one pass over its bytes.
#![forbid(unsafe_code)]

use super::hci::{le16, PB_CONTINUING};
use alloc::collections::VecDeque;
use alloc::vec::Vec;

pub const CID_SIGNALING: u16 = 0x0001;
/// LE fixed channels: the Attribute Protocol, LE signaling and the Security Manager.
pub const CID_ATT: u16 = 0x0004;
pub const CID_LE_SIG: u16 = 0x0005;
pub const CID_SMP: u16 = 0x0006;
pub const CID_DYNAMIC_FIRST: u16 = 0x0040;
pub const PSM_SDP: u16 = 0x0001;
pub const PSM_HID_CONTROL: u16 = 0x0011;
pub const PSM_HID_INTERRUPT: u16 = 0x0013;
pub const PSM_AVDTP: u16 = 0x0019;
/// The longest PDU payload accepted from a peer.
pub const MAX_L2CAP_MTU: usize = 1024;
/// The MTU this side asks for: the BR/EDR default, what HID and A2DP peers expect.
pub const LOCAL_MTU: u16 = 672;
/// The smallest MTU a BR/EDR peer may ask for.
pub const MIN_MTU: u16 = 48;
/// Channels of one link, twice what a HID device or an audio sink uses.
pub const MAX_LINK_CHANNELS: usize = 8;

pub const SIG_COMMAND_REJECT: u8 = 0x01;
pub const SIG_CONNECTION_REQUEST: u8 = 0x02;
pub const SIG_CONNECTION_RESPONSE: u8 = 0x03;
pub const SIG_CONFIGURE_REQUEST: u8 = 0x04;
pub const SIG_CONFIGURE_RESPONSE: u8 = 0x05;
pub const SIG_DISCONNECTION_REQUEST: u8 = 0x06;
pub const SIG_DISCONNECTION_RESPONSE: u8 = 0x07;
pub const SIG_ECHO_REQUEST: u8 = 0x08;
pub const SIG_ECHO_RESPONSE: u8 = 0x09;
pub const SIG_INFORMATION_REQUEST: u8 = 0x0A;
pub const SIG_INFORMATION_RESPONSE: u8 = 0x0B;

pub const CONN_SUCCESS: u16 = 0x0000;
pub const CONN_PENDING: u16 = 0x0001;
pub const CONN_PSM_NOT_SUPPORTED: u16 = 0x0002;
pub const CONN_NO_RESOURCES: u16 = 0x0004;
/// The status of a `CONN_PENDING` answer: authentication pending.
pub const PENDING_AUTHENTICATION: u16 = 0x0001;
pub const CONF_UNACCEPTABLE: u16 = 0x0001;
pub const CONF_OPTION_MTU: u8 = 0x01;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChannelState {
    /// The peer asked before the link was encrypted: told to wait.
    Held { ident: u8 },
    /// We asked; waiting for the peer's connection response.
    WaitConnect,
    /// Both sides configure; open once our request was accepted and theirs answered.
    Config { ours_accepted: bool, theirs_answered: bool },
    Open,
    /// We asked to disconnect.
    Closing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Channel {
    pub handle: u16,
    pub psm: u16,
    pub local_cid: u16,
    pub remote_cid: u16,
    /// The peer's receive MTU: the longest payload we may send it.
    pub remote_mtu: u16,
    pub state: ChannelState,
}

impl Channel {
    pub(super) fn open_for(&self, handle: u16, psm: u16) -> bool {
        self.handle == handle && self.psm == psm && self.state == ChannelState::Open
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum L2capEvent {
    Opened { handle: u16, psm: u16, local_cid: u16 },
    Data { handle: u16, psm: u16, local_cid: u16, payload: Vec<u8> },
    Closed { handle: u16, psm: u16, local_cid: u16 },
    /// A connection we asked for was refused.
    Refused { handle: u16, psm: u16, result: u16 },
    /// A PDU on an LE fixed channel ([`CID_ATT`], [`CID_LE_SIG`], [`CID_SMP`]).
    FixedData { handle: u16, cid: u16, payload: Vec<u8> },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum L2capError {
    NoChannel,
    NotOpen,
    TooLong { len: usize, mtu: u16 },
}

struct Rx {
    handle: u16,
    buf: Vec<u8>,
    /// Skipping the fragments of a PDU that was dropped.
    skipping: bool,
}

pub struct L2cap {
    channels: Vec<Channel>,
    rx: Vec<Rx>,
    accept: Vec<u16>,
    /// The encrypted links: channels open on no other one.
    secure: Vec<u16>,
    next_cid: u16,
    next_ident: u8,
    /// PDUs to send, basic header included, by ACL handle.
    pub tx: VecDeque<(u16, Vec<u8>)>,
    /// Fragments and PDUs dropped: oversized, orphaned, malformed or for no channel.
    pub dropped: u32,
}

pub fn pdu(cid: u16, payload: &[u8]) -> Vec<u8> {
    let mut p = Vec::with_capacity(4 + payload.len());
    p.extend_from_slice(&(payload.len() as u16).to_le_bytes());
    p.extend_from_slice(&cid.to_le_bytes());
    p.extend_from_slice(payload);
    p
}

/// One signaling command: code, identifier, length, data.
pub fn signal(code: u8, ident: u8, data: &[u8]) -> Vec<u8> {
    let mut s = Vec::with_capacity(4 + data.len());
    s.extend_from_slice(&[code, ident]);
    s.extend_from_slice(&(data.len() as u16).to_le_bytes());
    s.extend_from_slice(data);
    s
}

fn words(ws: &[u16]) -> Vec<u8> {
    ws.iter().flat_map(|w| w.to_le_bytes()).collect()
}

impl L2cap {
    /// Accepts incoming connections on `accept` PSMs once their link is encrypted; others are
    /// refused.
    pub fn new(accept: &[u16]) -> Self {
        Self { channels: Vec::new(), rx: Vec::new(), accept: accept.to_vec(), secure: Vec::new(), next_cid: CID_DYNAMIC_FIRST, next_ident: 1, tx: VecDeque::new(), dropped: 0 }
    }

    pub fn channel(&self, local_cid: u16) -> Option<&Channel> {
        self.channels.iter().find(|c| c.local_cid == local_cid)
    }

    pub fn channels(&self) -> &[Channel] {
        &self.channels
    }

    fn ident(&mut self) -> u8 {
        let i = self.next_ident;
        self.next_ident = self.next_ident.wrapping_add(1).max(1);
        i
    }

    /// The link of `handle` is encrypted, or no longer. Opens what its peer asked for before.
    pub fn set_secure(&mut self, handle: u16, secure: bool) {
        self.secure.retain(|&h| h != handle);
        if !secure {
            return;
        }
        self.secure.push(handle);
        for at in 0..self.channels.len() {
            let c = self.channels[at];
            if let (true, ChannelState::Held { ident }) = (c.handle == handle, c.state) {
                self.accept_channel(at, ident);
            }
        }
    }

    fn accept_channel(&mut self, at: usize, ident: u8) {
        let c = &mut self.channels[at];
        c.state = ChannelState::Config { ours_accepted: false, theirs_answered: false };
        let (handle, local, remote) = (c.handle, c.local_cid, c.remote_cid);
        self.send_signal(handle, SIG_CONNECTION_RESPONSE, ident, &words(&[local, remote, CONN_SUCCESS, 0]));
        self.send_config_request(handle, remote);
    }

    fn alloc_cid(&mut self) -> u16 {
        while self.channels.iter().any(|c| c.local_cid == self.next_cid) {
            self.next_cid = self.next_cid.wrapping_add(1).max(CID_DYNAMIC_FIRST);
        }
        let cid = self.next_cid;
        self.next_cid = self.next_cid.wrapping_add(1).max(CID_DYNAMIC_FIRST);
        cid
    }

    fn send_signal(&mut self, handle: u16, code: u8, ident: u8, data: &[u8]) {
        self.tx.push_back((handle, pdu(CID_SIGNALING, &signal(code, ident, data))));
    }

    fn send_config_request(&mut self, handle: u16, remote_cid: u16) {
        let ident = self.ident();
        let mut d = words(&[remote_cid, 0]);
        d.extend_from_slice(&[CONF_OPTION_MTU, 2]);
        d.extend_from_slice(&LOCAL_MTU.to_le_bytes());
        self.send_signal(handle, SIG_CONFIGURE_REQUEST, ident, &d);
    }

    /// Asks the peer on `handle` for a channel to `psm`; returns its local CID. The channel
    /// comes out as `Opened` or `Refused`.
    pub fn connect(&mut self, handle: u16, psm: u16) -> u16 {
        let local_cid = self.alloc_cid();
        self.channels.push(Channel { handle, psm, local_cid, remote_cid: 0, remote_mtu: LOCAL_MTU, state: ChannelState::WaitConnect });
        let ident = self.ident();
        self.send_signal(handle, SIG_CONNECTION_REQUEST, ident, &words(&[psm, local_cid]));
        local_cid
    }

    /// Queues `payload` on an open channel.
    pub fn send(&mut self, local_cid: u16, payload: &[u8]) -> Result<(), L2capError> {
        let c = *self.channel(local_cid).ok_or(L2capError::NoChannel)?;
        if c.state != ChannelState::Open {
            return Err(L2capError::NotOpen);
        }
        if payload.len() > usize::from(c.remote_mtu) {
            return Err(L2capError::TooLong { len: payload.len(), mtu: c.remote_mtu });
        }
        self.tx.push_back((c.handle, pdu(c.remote_cid, payload)));
        Ok(())
    }

    /// Queues `payload` on a fixed channel of `handle` (no channel setup: ATT, SMP, LE signaling).
    pub fn send_fixed(&mut self, handle: u16, cid: u16, payload: &[u8]) {
        self.tx.push_back((handle, pdu(cid, payload)));
    }

    pub fn disconnect(&mut self, local_cid: u16) {
        let Some(c) = self.channels.iter_mut().find(|c| c.local_cid == local_cid) else { return };
        c.state = ChannelState::Closing;
        let (handle, d) = (c.handle, words(&[c.remote_cid, c.local_cid]));
        let ident = self.ident();
        self.send_signal(handle, SIG_DISCONNECTION_REQUEST, ident, &d);
    }

    /// The ACL link went away: every channel on it is closed.
    pub fn on_link_down(&mut self, handle: u16, events: &mut Vec<L2capEvent>) {
        self.rx.retain(|r| r.handle != handle);
        self.tx.retain(|(h, _)| *h != handle);
        self.secure.retain(|&h| h != handle);
        self.channels.retain(|c| {
            if c.handle == handle {
                events.push(L2capEvent::Closed { handle, psm: c.psm, local_cid: c.local_cid });
            }
            c.handle != handle
        });
    }

    /// One ACL fragment from `handle` with boundary flag `pb`.
    pub fn on_acl(&mut self, handle: u16, pb: u8, data: &[u8], events: &mut Vec<L2capEvent>) {
        let at = match self.rx.iter().position(|r| r.handle == handle) {
            Some(at) => at,
            None => {
                self.rx.push(Rx { handle, buf: Vec::new(), skipping: false });
                self.rx.len() - 1
            }
        };
        let rx = &mut self.rx[at];
        if pb == PB_CONTINUING {
            if rx.skipping {
                return;
            }
            if rx.buf.is_empty() {
                self.dropped += 1; // a continuation of nothing
                return;
            }
        } else {
            if !rx.buf.is_empty() {
                self.dropped += 1; // the previous PDU never completed
            }
            rx.buf.clear();
            rx.skipping = false;
        }
        rx.buf.extend_from_slice(data);
        if rx.buf.len() < 4 {
            return;
        }
        let len = usize::from(le16(&rx.buf, 0));
        if len > MAX_L2CAP_MTU || rx.buf.len() > 4 + len {
            rx.buf.clear();
            rx.skipping = len > MAX_L2CAP_MTU;
            self.dropped += 1;
            return;
        }
        if rx.buf.len() < 4 + len {
            return;
        }
        let whole = core::mem::take(&mut rx.buf);
        self.on_pdu(handle, le16(&whole, 2), &whole[4..], events);
    }

    fn on_pdu(&mut self, handle: u16, cid: u16, payload: &[u8], events: &mut Vec<L2capEvent>) {
        if cid == CID_SIGNALING {
            let mut at = 0;
            while at + 4 <= payload.len() {
                let len = usize::from(le16(payload, at + 2));
                let Some(data) = payload.get(at + 4..at + 4 + len) else {
                    self.dropped += 1;
                    return;
                };
                self.on_signal(handle, payload[at], payload[at + 1], data, events);
                at += 4 + len;
            }
            return;
        }
        if matches!(cid, CID_ATT | CID_LE_SIG | CID_SMP) {
            events.push(L2capEvent::FixedData { handle, cid, payload: payload.to_vec() });
            return;
        }
        match self.channels.iter().find(|c| c.handle == handle && c.local_cid == cid && c.state == ChannelState::Open) {
            Some(c) => events.push(L2capEvent::Data { handle, psm: c.psm, local_cid: cid, payload: payload.to_vec() }),
            None => self.dropped += 1,
        }
    }

    fn opened_if_configured(&mut self, at: usize, events: &mut Vec<L2capEvent>) {
        let c = &mut self.channels[at];
        if c.state == (ChannelState::Config { ours_accepted: true, theirs_answered: true }) {
            c.state = ChannelState::Open;
            events.push(L2capEvent::Opened { handle: c.handle, psm: c.psm, local_cid: c.local_cid });
        }
    }

    fn find(&self, handle: u16, local_cid: u16) -> Option<usize> {
        self.channels.iter().position(|c| c.handle == handle && c.local_cid == local_cid)
    }

    fn on_signal(&mut self, handle: u16, code: u8, ident: u8, d: &[u8], events: &mut Vec<L2capEvent>) {
        let need = |n: usize| d.len() >= n;
        match code {
            SIG_CONNECTION_REQUEST if need(4) => {
                let (psm, scid) = (le16(d, 0), le16(d, 2));
                if !self.accept.contains(&psm) {
                    self.send_signal(handle, SIG_CONNECTION_RESPONSE, ident, &words(&[0, scid, CONN_PSM_NOT_SUPPORTED, 0]));
                    return;
                }
                if self.channels.iter().filter(|c| c.handle == handle).count() >= MAX_LINK_CHANNELS {
                    self.send_signal(handle, SIG_CONNECTION_RESPONSE, ident, &words(&[0, scid, CONN_NO_RESOURCES, 0]));
                    return;
                }
                let local_cid = self.alloc_cid();
                self.channels.push(Channel { handle, psm, local_cid, remote_cid: scid, remote_mtu: LOCAL_MTU, state: ChannelState::Held { ident } });
                if self.secure.contains(&handle) {
                    self.accept_channel(self.channels.len() - 1, ident);
                } else {
                    self.send_signal(handle, SIG_CONNECTION_RESPONSE, ident, &words(&[local_cid, scid, CONN_PENDING, PENDING_AUTHENTICATION]));
                }
            }
            SIG_CONNECTION_RESPONSE if need(8) => {
                let (dcid, scid, result) = (le16(d, 0), le16(d, 2), le16(d, 4));
                let Some(at) = self.find(handle, scid).filter(|&at| self.channels[at].state == ChannelState::WaitConnect) else { return };
                match result {
                    CONN_SUCCESS => {
                        self.channels[at].remote_cid = dcid;
                        self.channels[at].state = ChannelState::Config { ours_accepted: false, theirs_answered: false };
                        self.send_config_request(handle, dcid);
                    }
                    CONN_PENDING => {}
                    _ => {
                        let c = self.channels.remove(at);
                        events.push(L2capEvent::Refused { handle, psm: c.psm, result });
                    }
                }
            }
            SIG_CONFIGURE_REQUEST if need(4) => {
                let (dcid, flags) = (le16(d, 0), le16(d, 2));
                let configurable = |s| !matches!(s, ChannelState::Held { .. } | ChannelState::WaitConnect);
                let Some(at) = self.find(handle, dcid).filter(|&at| configurable(self.channels[at].state)) else {
                    // Invalid CID in request.
                    self.send_signal(handle, SIG_COMMAND_REJECT, ident, &words(&[0x0002, dcid, 0]));
                    return;
                };
                let remote = self.channels[at].remote_cid;
                let mut opts = &d[4..];
                while opts.len() >= 2 && opts.len() >= 2 + usize::from(opts[1]) {
                    if opts[0] & 0x7F == CONF_OPTION_MTU && opts[1] == 2 {
                        let mtu = le16(opts, 2);
                        if mtu < MIN_MTU {
                            let mut refusal = words(&[remote, 0, CONF_UNACCEPTABLE]);
                            refusal.extend_from_slice(&[CONF_OPTION_MTU, 2]);
                            refusal.extend_from_slice(&MIN_MTU.to_le_bytes());
                            self.send_signal(handle, SIG_CONFIGURE_RESPONSE, ident, &refusal);
                            return;
                        }
                        self.channels[at].remote_mtu = mtu;
                    }
                    opts = &opts[2 + usize::from(opts[1])..];
                }
                self.send_signal(handle, SIG_CONFIGURE_RESPONSE, ident, &words(&[remote, flags & 1, 0]));
                if flags & 1 == 0 {
                    if let ChannelState::Config { theirs_answered, .. } = &mut self.channels[at].state {
                        *theirs_answered = true;
                    }
                    self.opened_if_configured(at, events);
                }
            }
            SIG_CONFIGURE_RESPONSE if need(6) => {
                let (scid, result) = (le16(d, 0), le16(d, 4));
                let Some(at) = self.find(handle, scid) else { return };
                if result != 0 {
                    self.disconnect(scid);
                    return;
                }
                if let ChannelState::Config { ours_accepted, .. } = &mut self.channels[at].state {
                    *ours_accepted = true;
                }
                self.opened_if_configured(at, events);
            }
            SIG_DISCONNECTION_REQUEST if need(4) => {
                let (dcid, scid) = (le16(d, 0), le16(d, 2));
                self.send_signal(handle, SIG_DISCONNECTION_RESPONSE, ident, &words(&[dcid, scid]));
                if let Some(at) = self.find(handle, dcid) {
                    let c = self.channels.remove(at);
                    events.push(L2capEvent::Closed { handle, psm: c.psm, local_cid: c.local_cid });
                }
            }
            SIG_DISCONNECTION_RESPONSE if need(4) => {
                if let Some(at) = self.find(handle, le16(d, 2)) {
                    let c = self.channels.remove(at);
                    events.push(L2capEvent::Closed { handle, psm: c.psm, local_cid: c.local_cid });
                }
            }
            SIG_ECHO_REQUEST => self.send_signal(handle, SIG_ECHO_RESPONSE, ident, d),
            SIG_INFORMATION_REQUEST if need(2) => {
                let kind = le16(d, 0);
                let answer = match kind {
                    // Extended features: none (basic mode only).
                    0x0002 => [&words(&[kind, 0])[..], &[0, 0, 0, 0]].concat(),
                    // Fixed channels: signaling only.
                    0x0003 => [&words(&[kind, 0])[..], &[0x02, 0, 0, 0, 0, 0, 0, 0]].concat(),
                    _ => words(&[kind, 1]),
                };
                self.send_signal(handle, SIG_INFORMATION_RESPONSE, ident, &answer);
            }
            SIG_COMMAND_REJECT | SIG_ECHO_RESPONSE | SIG_INFORMATION_RESPONSE => {}
            // A known command too short for its fields, or an unknown one: not understood.
            _ => self.send_signal(handle, SIG_COMMAND_REJECT, ident, &words(&[0x0000])),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bt::hci::PB_FIRST_FLUSHABLE;
    use std::vec;

    fn sig_pdu(code: u8, ident: u8, d: &[u16]) -> Vec<u8> {
        pdu(CID_SIGNALING, &signal(code, ident, &words(d)))
    }

    fn sent_signal(l: &mut L2cap) -> (u8, Vec<u16>) {
        let (_, p) = l.tx.pop_front().expect("a PDU was queued");
        assert_eq!(le16(&p, 2), CID_SIGNALING);
        (p[4], p[8..].chunks(2).map(|c| u16::from_le_bytes([c[0], c.get(1).copied().unwrap_or(0)])).collect())
    }

    #[test]
    fn bt_l2cap_refuses_unknown_psm_drops_oversized_and_orphan_fragments_answers_info_and_echo() {
        let mut l = L2cap::new(&[PSM_HID_CONTROL]);
        let mut ev = Vec::new();
        l.on_acl(1, PB_FIRST_FLUSHABLE, &sig_pdu(SIG_CONNECTION_REQUEST, 7, &[PSM_SDP, 0x0070]), &mut ev);
        assert_eq!(sent_signal(&mut l), (SIG_CONNECTION_RESPONSE, vec![0, 0x0070, CONN_PSM_NOT_SUPPORTED, 0]), "SDP is not served");

        // A PDU naming 2000 bytes: dropped as it starts, its continuation skipped, the next PDU fine.
        let mut big = 2000u16.to_le_bytes().to_vec();
        big.extend_from_slice(&[0x40, 0, 1, 2, 3]);
        l.on_acl(1, PB_FIRST_FLUSHABLE, &big, &mut ev);
        l.on_acl(1, PB_CONTINUING, &[0; 100], &mut ev);
        assert_eq!(l.dropped, 1, "one oversized PDU, its continuation skipped silently");
        l.on_acl(2, PB_CONTINUING, &[1, 2, 3], &mut ev);
        assert_eq!(l.dropped, 2, "a continuation without a start");
        // An inconsistent signaling length and a short connection request: no panic, rejected.
        l.on_acl(1, PB_FIRST_FLUSHABLE, &pdu(CID_SIGNALING, &[SIG_CONNECTION_REQUEST, 9, 2, 0, 0x11]), &mut ev);
        assert_eq!(l.dropped, 3, "a command running past its PDU");
        l.on_acl(1, PB_FIRST_FLUSHABLE, &pdu(CID_SIGNALING, &[SIG_CONNECTION_REQUEST, 9, 1, 0, 0x11]), &mut ev);
        assert_eq!(sent_signal(&mut l), (SIG_COMMAND_REJECT, vec![0]), "too short for its fields: not understood");

        let mut two = sig_pdu(SIG_INFORMATION_REQUEST, 3, &[0x0002]);
        two.extend_from_slice(&signal(SIG_ECHO_REQUEST, 4, &[0xAB]));
        two[0] += 5; // both commands in one PDU
        l.on_acl(1, PB_FIRST_FLUSHABLE, &two[..6], &mut ev);
        l.on_acl(1, PB_CONTINUING, &two[6..], &mut ev);
        assert_eq!(sent_signal(&mut l), (SIG_INFORMATION_RESPONSE, vec![2, 0, 0, 0]), "no extended features");
        let (_, echo) = l.tx.pop_front().unwrap();
        assert_eq!(&echo[4..], &signal(SIG_ECHO_RESPONSE, 4, &[0xAB])[..], "echo returns the data");
        assert!(ev.is_empty() && l.channels().is_empty());

        // Data for a channel that is not open is dropped, not delivered.
        l.on_acl(1, PB_FIRST_FLUSHABLE, &pdu(0x0041, &[1]), &mut ev);
        assert_eq!((ev.len(), l.dropped), (0, 4));
    }

    #[test]
    fn bt_l2cap_outgoing_channel_configures_both_ways_and_respects_peer_mtu() {
        let mut l = L2cap::new(&[]);
        let mut ev = Vec::new();
        let cid = l.connect(5, PSM_AVDTP);
        assert_eq!(sent_signal(&mut l), (SIG_CONNECTION_REQUEST, vec![PSM_AVDTP, cid]));
        l.on_acl(5, PB_FIRST_FLUSHABLE, &sig_pdu(SIG_CONNECTION_RESPONSE, 1, &[0x0099, cid, CONN_SUCCESS, 0]), &mut ev);
        assert_eq!(sent_signal(&mut l), (SIG_CONFIGURE_REQUEST, vec![0x0099, 0, u16::from_le_bytes([CONF_OPTION_MTU, 2]), LOCAL_MTU]));
        assert_eq!(l.send(cid, &[1]), Err(L2capError::NotOpen));
        l.on_acl(5, PB_FIRST_FLUSHABLE, &sig_pdu(SIG_CONFIGURE_RESPONSE, 2, &[cid, 0, 0]), &mut ev);
        assert!(ev.is_empty(), "open only when the peer's request was answered too");
        let mut req = signal(SIG_CONFIGURE_REQUEST, 3, &words(&[cid, 0]));
        req.extend_from_slice(&[CONF_OPTION_MTU, 2, 0x00, 0x02]); // MTU 512
        req[2] += 4;
        l.on_acl(5, PB_FIRST_FLUSHABLE, &pdu(CID_SIGNALING, &req), &mut ev);
        assert_eq!(sent_signal(&mut l), (SIG_CONFIGURE_RESPONSE, vec![0x0099, 0, 0]));
        assert_eq!(ev, [L2capEvent::Opened { handle: 5, psm: PSM_AVDTP, local_cid: cid }]);
        assert_eq!(l.send(cid, &[0; 513]), Err(L2capError::TooLong { len: 513, mtu: 512 }), "the peer's MTU bounds what we send");
        l.send(cid, &[7; 3]).unwrap();
        assert_eq!(l.tx.pop_front().unwrap(), (5, pdu(0x0099, &[7; 3])));
        ev.clear();
        l.on_link_down(5, &mut ev);
        assert_eq!(ev, [L2capEvent::Closed { handle: 5, psm: PSM_AVDTP, local_cid: cid }]);
        // LE fixed channels: PDUs pass through by CID, sends need no channel.
        ev.clear();
        l.on_acl(7, PB_FIRST_FLUSHABLE, &pdu(CID_ATT, &[0x1B, 0x12, 0x00, 4])[..5], &mut ev);
        l.on_acl(7, PB_CONTINUING, &pdu(CID_ATT, &[0x1B, 0x12, 0x00, 4])[5..], &mut ev);
        assert_eq!(ev, [L2capEvent::FixedData { handle: 7, cid: CID_ATT, payload: vec![0x1B, 0x12, 0x00, 4] }], "an ATT notification in two fragments");
        l.send_fixed(7, CID_SMP, &[0x01, 3]);
        assert_eq!(l.tx.pop_front().unwrap(), (7, pdu(CID_SMP, &[0x01, 3])));
        ev.clear();
        let cid2 = l.connect(6, PSM_AVDTP);
        l.tx.clear();
        l.on_acl(6, PB_FIRST_FLUSHABLE, &sig_pdu(SIG_CONNECTION_RESPONSE, 1, &[0, cid2, 0x0003, 0]), &mut ev);
        assert_eq!(ev.last(), Some(&L2capEvent::Refused { handle: 6, psm: PSM_AVDTP, result: 3 }));
    }

    #[test]
    fn bt_l2cap_opens_nothing_before_encryption_and_bounds_a_link() {
        let mut l = L2cap::new(&[PSM_HID_CONTROL]);
        let mut ev = Vec::new();
        let ask = |l: &mut L2cap, ev: &mut Vec<L2capEvent>, code, d: &[u16]| l.on_acl(1, PB_FIRST_FLUSHABLE, &sig_pdu(code, 9, d), ev);
        ask(&mut l, &mut ev, SIG_CONNECTION_REQUEST, &[PSM_HID_CONTROL, 0x70]);
        let (code, d) = sent_signal(&mut l);
        let cid = d[0];
        assert_eq!((code, &d[1..]), (SIG_CONNECTION_RESPONSE, &[0x70, CONN_PENDING, PENDING_AUTHENTICATION][..]));
        ask(&mut l, &mut ev, SIG_CONFIGURE_REQUEST, &[cid, 0]);
        assert_eq!(sent_signal(&mut l).0, SIG_COMMAND_REJECT);
        l.on_acl(1, PB_FIRST_FLUSHABLE, &pdu(cid, &[1]), &mut ev);
        assert!(l.tx.is_empty() && ev.is_empty());
        l.set_secure(2, true);
        assert!(l.tx.is_empty(), "another link's encryption");
        l.set_secure(1, true);
        assert_eq!(sent_signal(&mut l), (SIG_CONNECTION_RESPONSE, vec![cid, 0x70, CONN_SUCCESS, 0]));
        assert_eq!(sent_signal(&mut l).0, SIG_CONFIGURE_REQUEST);

        // An MTU no message fits is refused, and the next one is taken.
        let mtu = |mtu| [cid, 0, u16::from_le_bytes([CONF_OPTION_MTU, 2]), mtu];
        ask(&mut l, &mut ev, SIG_CONFIGURE_RESPONSE, &[cid, 0, 0]);
        ask(&mut l, &mut ev, SIG_CONFIGURE_REQUEST, &mtu(0));
        assert_eq!(sent_signal(&mut l), (SIG_CONFIGURE_RESPONSE, vec![0x70, 0, CONF_UNACCEPTABLE, u16::from_le_bytes([CONF_OPTION_MTU, 2]), MIN_MTU]));
        assert!(ev.is_empty());
        ask(&mut l, &mut ev, SIG_CONFIGURE_REQUEST, &mtu(MIN_MTU));
        assert_eq!(sent_signal(&mut l), (SIG_CONFIGURE_RESPONSE, vec![0x70, 0, 0]));
        assert_eq!(ev, [L2capEvent::Opened { handle: 1, psm: PSM_HID_CONTROL, local_cid: cid }]);

        for n in 0..=u16::MAX {
            ask(&mut l, &mut ev, SIG_CONNECTION_REQUEST, &[PSM_HID_CONTROL, n]);
            l.tx.clear();
        }
        assert_eq!(l.channels().len(), MAX_LINK_CHANNELS);
        ask(&mut l, &mut ev, SIG_CONNECTION_REQUEST, &[PSM_HID_CONTROL, 0x71]);
        assert_eq!(sent_signal(&mut l), (SIG_CONNECTION_RESPONSE, vec![0, 0x71, CONN_NO_RESOURCES, 0]));
        l.on_acl(3, PB_FIRST_FLUSHABLE, &sig_pdu(SIG_CONNECTION_REQUEST, 9, &[PSM_HID_CONTROL, 0x72]), &mut ev);
        assert_eq!(l.channels().len(), MAX_LINK_CHANNELS + 1, "another link has its own room");
    }
}
