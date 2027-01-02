//! A mock HCI controller straight on [`HciTransport`] (no USB underneath), with Apple Magic
//! devices and an LE keyboard behind it, for the host end-to-end tests: inquiry with EIR, Secure
//! Simple Pairing (Just Works and passkey), the Vault store across a restart, reconnects, SDP
//! Device ID, HIDP setup and reports; and LE pairing (SMP), GATT discovery and notifications.
//!
//! The mock checks what the host must get right: every ACL packet within the credits and buffer
//! sizes of its pool, LE packets never flushable, no GATT request before the link is encrypted,
//! and the SMP confirm values computed the way a real peripheral computes them.
#![forbid(unsafe_code)]

use super::hogp::*;
use super::l2cap::*;
use super::pairing::*;
use super::sdp::{did_request, did_response};
use super::*;
use makepad_os_core::abi::{EV_KEY, EV_REL, EV_SYN};
use makepad_os_apple_core::apple_magic::{MagicBattery, KEY_FN, KEY_PLAYPAUSE, PID_MAGIC_KBD_USBC_TID};
use makepad_os_core::touchpad_gesture::REL_WHEEL_HI_RES;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::vec;
use std::vec::Vec;

const HOST: BdAddr = [0x01, 0x02, 0x03, 0x04, 0x05, 0x06];
const TP: BdAddr = [0x11, 0x12, 0x13, 0x14, 0x15, 0x16];
const KB: BdAddr = [0x21, 0x22, 0x23, 0x24, 0x25, 0x26];
/// A random static address (top bits set), as LE keyboards use.
const LEKB: BdAddr = [0x31, 0x32, 0x33, 0x34, 0x35, 0xC6];
const BR_HANDLE: u16 = 0x0040;
const LE_HANDLE: u16 = 0x0050;
const BR_MTU: u16 = 320;
const BR_SLOTS: u16 = 4;
const LE_MTU: u16 = 27;
const LE_SLOTS: u16 = 3;
const LINK_KEY: [u8; 16] = [0x77; 16];
const PASSKEY: u32 = 123_456;
const SRAND: [u8; 16] = [0x5C; 16];
const LTK: [u8; 16] = [0xA5; 16];
const EDIV: u16 = 0x1234;
const RAND: u64 = 0x0102_0304_0506_0708;

/// The Classic device in range.
struct Device {
    addr: BdAddr,
    cod: u32,
    eir: Vec<u8>,
    did: (u16, u16, u16),
    /// KeyboardOnly: with a DisplayYesNo host, the user types a passkey.
    keyboard: bool,
    link_key: Option<[u8; 16]>,
    /// Answers pages; a sleeping device does not.
    awake: bool,
}

struct PeerChan {
    psm: u16,
    peer_cid: u16,
    host_cid: u16,
}

#[derive(Default)]
struct Air {
    commands: Vec<(u16, Vec<u8>)>,
    /// Events, each with the pool whose credit it returns (`Some(le)`) when delivered.
    events: VecDeque<(Vec<u8>, Option<bool>)>,
    acl_in: VecDeque<Vec<u8>>,
    in_flight: [u16; 2],
    credit_violations: u32,
    device: Option<Device>,
    /// A controller without LE: it refuses the LE commands.
    classic_only: bool,
    rx: BTreeMap<u16, Vec<u8>>,
    chans: Vec<PeerChan>,
    next_cid: u16,
    ident: u8,
    hid_control: Vec<Vec<u8>>,
    sdp_requests: Vec<Vec<u8>>,
    rand: u8,
    // The LE keyboard: its SMP responder and GATT server.
    preq: [u8; 7],
    pres: [u8; 7],
    mconfirm: [u8; 16],
    stk: Option<[u8; 16]>,
    le_encrypted: bool,
    le_encryptions: Vec<([u8; 16], u16, u64)>,
    smp_failed: Vec<u8>,
    att_writes: Vec<(u8, u16, Vec<u8>)>,
}

/// GATT: GAP, HID (report map, input report 1 with CCCD and Report Reference, protocol mode,
/// boot keyboard input with CCCD), Battery, Device Information (PnP ID).
const SERVICES: [(u16, u16, u16); 4] = [(0x01, 0x05, 0x1800), (0x10, 0x1B, SVC_HID), (0x20, 0x23, SVC_BATTERY), (0x30, 0x32, SVC_DEVICE_INFO)];
const CHARS: [(u16, u8, u16, u16); 6] = [(0x11, 0x02, 0x12, CHR_REPORT_MAP), (0x13, 0x12, 0x14, CHR_REPORT), (0x17, 0x04, 0x18, CHR_PROTOCOL_MODE), (0x19, 0x12, 0x1A, CHR_BOOT_KBD_INPUT), (0x21, 0x12, 0x22, CHR_BATTERY_LEVEL), (0x31, 0x02, 0x32, CHR_PNP_ID)];
const DESCRIPTORS: [(u16, u16); 4] = [(0x15, UUID_CCCD), (0x16, UUID_REPORT_REFERENCE), (0x1B, UUID_CCCD), (0x23, UUID_CCCD)];

fn words(ws: &[u16]) -> Vec<u8> {
    ws.iter().flat_map(|w| w.to_le_bytes()).collect()
}

impl Air {
    fn event(&mut self, code: u8, params: &[u8]) {
        self.events.push_back(([&[code, params.len() as u8][..], params].concat(), None));
    }
    fn complete(&mut self, opcode: u16, ret: &[u8]) {
        self.event(hci::EVT_COMMAND_COMPLETE, &[&[1][..], &opcode.to_le_bytes(), ret].concat());
    }
    fn status(&mut self, opcode: u16) {
        self.event(hci::EVT_COMMAND_STATUS, &[&[0, 1][..], &opcode.to_le_bytes()].concat());
    }
    fn dev(&mut self) -> &mut Device {
        self.device.as_mut().expect("a Classic device in range")
    }
    fn conn_complete(&mut self, status: u8, addr: BdAddr) {
        self.event(hci::EVT_CONNECTION_COMPLETE, &[&[status][..], &BR_HANDLE.to_le_bytes(), &addr, &[1, 0]].concat());
    }
    fn finish_ssp(&mut self, key_type: u8) {
        let addr = self.dev().addr;
        self.dev().link_key = Some(LINK_KEY);
        self.event(hci::EVT_SIMPLE_PAIRING_COMPLETE, &[&[0][..], &addr].concat());
        self.event(hci::EVT_LINK_KEY_NOTIFICATION, &[&addr[..], &LINK_KEY, &[key_type]].concat());
        self.event(hci::EVT_AUTHENTICATION_COMPLETE, &[&[0][..], &BR_HANDLE.to_le_bytes()].concat());
    }

    fn on_command(&mut self, opcode: u16, p: &[u8]) {
        self.commands.push((opcode, p.to_vec()));
        let addr = |p: &[u8]| -> BdAddr { p[..6].try_into().unwrap() };
        match opcode {
            HCI_WRITE_LE_HOST_SUPPORT if self.classic_only => self.complete(opcode, &[0x01]), // Unknown HCI Command
            HCI_READ_BD_ADDR => self.complete(opcode, &[&[0][..], &HOST].concat()),
            HCI_READ_BUFFER_SIZE => self.complete(opcode, &[&[0][..], &BR_MTU.to_le_bytes(), &[64], &BR_SLOTS.to_le_bytes(), &[8, 0]].concat()),
            HCI_LE_READ_BUFFER_SIZE => self.complete(opcode, &[&[0][..], &LE_MTU.to_le_bytes(), &[LE_SLOTS as u8]].concat()),
            HCI_LE_RAND => {
                self.rand += 1;
                self.complete(opcode, &[0, self.rand, 2, 3, 4, 5, 6, 7, 8]);
            }
            HCI_INQUIRY => {
                self.status(opcode);
                let d = self.dev();
                let mut r = [&[1][..], &d.addr, &[1, 0], &d.cod.to_le_bytes()[..3], &[0, 0], &[(-48i8) as u8]].concat();
                r.extend_from_slice(&d.eir);
                r.resize(255, 0);
                self.event(hci::EVT_EXTENDED_INQUIRY_RESULT, &r);
                self.event(hci::EVT_INQUIRY_COMPLETE, &[0]);
            }
            HCI_CREATE_CONNECTION => {
                self.status(opcode);
                let ok = self.dev().awake && self.dev().addr == addr(p);
                self.conn_complete(if ok { 0 } else { 0x04 }, addr(p)); // page timeout
            }
            HCI_ACCEPT_CONNECTION_REQUEST => {
                self.status(opcode);
                self.conn_complete(0, addr(p));
            }
            HCI_REJECT_CONNECTION_REQUEST => {
                self.status(opcode);
                self.conn_complete(p[6], addr(p));
            }
            HCI_AUTHENTICATION_REQUESTED => {
                self.status(opcode);
                let a = self.dev().addr;
                self.event(hci::EVT_LINK_KEY_REQUEST, &a);
            }
            HCI_LINK_KEY_REQUEST_REPLY => {
                self.complete(opcode, &[&[0][..], &p[..6]].concat());
                let ok = self.dev().link_key.is_some_and(|k| k[..] == p[6..22]);
                self.event(hci::EVT_AUTHENTICATION_COMPLETE, &[&[if ok { 0 } else { 0x05 }][..], &BR_HANDLE.to_le_bytes()].concat());
            }
            HCI_LINK_KEY_REQUEST_NEGATIVE_REPLY => {
                self.complete(opcode, &[&[0][..], &p[..6]].concat());
                self.event(hci::EVT_IO_CAPABILITY_REQUEST, &p[..6]);
            }
            HCI_IO_CAPABILITY_REQUEST_REPLY => {
                self.complete(opcode, &[&[0][..], &p[..6]].concat());
                if p[6] == 0x01 && self.dev().keyboard {
                    self.event(hci::EVT_USER_PASSKEY_NOTIFICATION, &[&p[..6], &PASSKEY.to_le_bytes()[..]].concat());
                    self.finish_ssp(0x05); // authenticated: the user typed it
                } else {
                    self.event(hci::EVT_USER_CONFIRMATION_REQUEST, &[&p[..6], &[0, 0, 0, 0]].concat());
                }
            }
            HCI_USER_CONFIRMATION_REQUEST_REPLY => {
                self.complete(opcode, &[&[0][..], &p[..6]].concat());
                self.finish_ssp(0x04);
            }
            HCI_SET_CONNECTION_ENCRYPTION => {
                self.status(opcode);
                self.event(hci::EVT_ENCRYPTION_CHANGE, &[0, p[0], p[1], 1]);
            }
            HCI_LE_SET_SCAN_ENABLE => {
                self.complete(opcode, &[0]);
                if p[0] == 1 {
                    let ad = [&[2, 0x01, 0x06, 3, 0x19, 0xC1, 0x03, 3, 0x03, 0x12, 0x18, 5, 0x09][..], b"Keys"].concat();
                    let r = [&[hci::LE_SUB_ADVERTISING_REPORT, 1, 0x00, 1][..], &LEKB, &[ad.len() as u8], &ad, &[(-60i8) as u8]].concat();
                    self.event(hci::EVT_LE_META, &r);
                }
            }
            HCI_LE_CREATE_CONNECTION => {
                self.status(opcode);
                assert_eq!((p[5], &p[6..12]), (1, &LEKB[..]), "the peer's address type and address");
                let c = [&[hci::LE_SUB_CONNECTION_COMPLETE, 0][..], &LE_HANDLE.to_le_bytes(), &[0, 1], &LEKB, &[0x18, 0, 0, 0, 0xC8, 0, 0]].concat();
                self.event(hci::EVT_LE_META, &c);
            }
            HCI_LE_START_ENCRYPTION => {
                self.status(opcode);
                let (rand, ediv, ltk) = (u64::from_le_bytes(p[2..10].try_into().unwrap()), le16(p, 10), <[u8; 16]>::try_from(&p[12..28]).unwrap());
                self.le_encryptions.push((ltk, ediv, rand));
                let first = self.stk == Some(ltk) && (ediv, rand) == (0, 0);
                let ok = first || (ltk, ediv, rand) == (LTK, EDIV, RAND);
                self.le_encrypted = ok;
                self.event(hci::EVT_ENCRYPTION_CHANGE, &[if ok { 0 } else { 0x06 }, p[0], p[1], u8::from(ok)]);
                if first {
                    self.stk = None;
                    self.to_host(LE_HANDLE, CID_SMP, &[&[SMP_ENCRYPTION_INFORMATION][..], &LTK].concat());
                    self.to_host(LE_HANDLE, CID_SMP, &[&[SMP_MASTER_IDENTIFICATION][..], &EDIV.to_le_bytes(), &RAND.to_le_bytes()].concat());
                }
            }
            _ => self.complete(opcode, &[0]),
        }
    }

    /// One PDU to the host as two ACL packets (a first and a continuing fragment).
    fn to_host(&mut self, handle: u16, cid: u16, payload: &[u8]) {
        let p = pdu(cid, payload);
        let first = if handle == LE_HANDLE { PB_FIRST_NON_FLUSHABLE } else { PB_FIRST_FLUSHABLE };
        let split = 5.min(p.len());
        self.acl_in.push_back(acl_packet(handle, first, &p[..split]));
        if split < p.len() {
            self.acl_in.push_back(acl_packet(handle, PB_CONTINUING, &p[split..]));
        }
    }

    fn signal_to_host(&mut self, code: u8, ident: Option<u8>, data: &[u8]) {
        let ident = ident.unwrap_or_else(|| {
            self.ident = self.ident.wrapping_add(1).max(1);
            self.ident
        });
        self.to_host(BR_HANDLE, CID_SIGNALING, &signal(code, ident, data));
    }

    fn conf_req_to_host(&mut self, host_cid: u16) {
        let d = [&words(&[host_cid, 0])[..], &[CONF_OPTION_MTU, 2, 0xA0, 0x02]].concat();
        self.signal_to_host(SIG_CONFIGURE_REQUEST, None, &d);
    }

    /// The device opens a channel to `psm` itself (a reconnecting HID device does).
    fn peer_connect(&mut self, psm: u16) -> u16 {
        self.next_cid += 1;
        let peer_cid = 0x0100 + self.next_cid;
        self.chans.push(PeerChan { psm, peer_cid, host_cid: 0 });
        self.signal_to_host(SIG_CONNECTION_REQUEST, None, &words(&[psm, peer_cid]));
        peer_cid
    }

    fn host_cid(&self, psm: u16) -> u16 {
        self.chans.iter().find(|c| c.psm == psm).expect("an open channel").host_cid
    }

    fn on_host_signal(&mut self, code: u8, ident: u8, d: &[u8]) {
        match code {
            SIG_CONNECTION_REQUEST => {
                let (psm, host_cid) = (le16(d, 0), le16(d, 2));
                self.next_cid += 1;
                let peer_cid = 0x0100 + self.next_cid;
                self.chans.push(PeerChan { psm, peer_cid, host_cid });
                self.signal_to_host(SIG_CONNECTION_RESPONSE, Some(ident), &words(&[peer_cid, host_cid, 0, 0]));
                self.conf_req_to_host(host_cid);
            }
            SIG_CONNECTION_RESPONSE => {
                let (host_cid, peer_cid) = (le16(d, 0), le16(d, 2));
                if le16(d, 4) == CONN_PENDING {
                    return;
                }
                self.chans.iter_mut().find(|c| c.peer_cid == peer_cid).expect("answer to our request").host_cid = host_cid;
                self.conf_req_to_host(host_cid);
            }
            SIG_CONFIGURE_REQUEST => {
                let host_cid = self.chans.iter().find(|c| c.peer_cid == le16(d, 0)).expect("configures a channel of ours").host_cid;
                self.signal_to_host(SIG_CONFIGURE_RESPONSE, Some(ident), &words(&[host_cid, 0, 0]));
            }
            SIG_DISCONNECTION_REQUEST => {
                let (peer_cid, host_cid) = (le16(d, 0), le16(d, 2));
                self.chans.retain(|c| c.peer_cid != peer_cid);
                self.signal_to_host(SIG_DISCONNECTION_RESPONSE, Some(ident), &words(&[peer_cid, host_cid]));
            }
            _ => {}
        }
    }

    fn on_smp(&mut self, p: &[u8]) {
        let confirm = |s: &Air, r: &[u8; 16]| smp_c1(&[0; 16], r, &s.preq, &s.pres, 0, &HOST, 1, &LEKB);
        match p[0] {
            SMP_PAIRING_REQUEST => {
                self.preq.copy_from_slice(p);
                self.pres = [SMP_PAIRING_RESPONSE, 0x02, 0x00, 0x01, 16, 0x00, 0x01]; // KeyboardOnly, bonding, LTK
                self.to_host(LE_HANDLE, CID_SMP, &self.pres.clone());
            }
            SMP_PAIRING_CONFIRM => {
                self.mconfirm.copy_from_slice(&p[1..]);
                let c = confirm(self, &SRAND);
                self.to_host(LE_HANDLE, CID_SMP, &[&[SMP_PAIRING_CONFIRM][..], &c].concat());
            }
            SMP_PAIRING_RANDOM => {
                let mrand: [u8; 16] = p[1..].try_into().unwrap();
                assert_eq!(confirm(self, &mrand), self.mconfirm, "the host's confirm value is c1 of its random");
                self.stk = Some(smp_s1(&[0; 16], &SRAND, &mrand));
                self.to_host(LE_HANDLE, CID_SMP, &[&[SMP_PAIRING_RANDOM][..], &SRAND].concat());
            }
            SMP_PAIRING_FAILED => self.smp_failed.push(p[1]),
            _ => {}
        }
    }

    fn on_att(&mut self, p: &[u8]) {
        assert!(self.le_encrypted, "no GATT request before the link is encrypted: {p:02x?}");
        let range = |p: &[u8]| (le16(p, 1), le16(p, 3));
        let err = |op: u8, h: u16| [&[ATT_ERROR_RSP, op][..], &h.to_le_bytes(), &[ATT_ERR_ATTRIBUTE_NOT_FOUND]].concat();
        let rsp = match p[0] {
            ATT_MTU_REQ => [&[ATT_MTU_RSP][..], &185u16.to_le_bytes()].concat(),
            ATT_READ_BY_GROUP_REQ => {
                let (from, to) = range(p);
                let found: Vec<u8> = SERVICES.iter().filter(|s| s.0 >= from && s.0 <= to).take(2).flat_map(|s| words(&[s.0, s.1, s.2])).collect();
                if found.is_empty() { err(p[0], from) } else { [&[ATT_READ_BY_GROUP_RSP, 6][..], &found].concat() }
            }
            ATT_READ_BY_TYPE_REQ => {
                let (from, to) = range(p);
                let found: Vec<u8> = CHARS.iter().filter(|c| c.0 >= from && c.0 <= to).take(2).flat_map(|c| [&c.0.to_le_bytes()[..], &[c.1], &words(&[c.2, c.3])].concat()).collect();
                if found.is_empty() { err(p[0], from) } else { [&[ATT_READ_BY_TYPE_RSP, 7][..], &found].concat() }
            }
            ATT_FIND_INFO_REQ => {
                let (from, to) = range(p);
                let found: Vec<u8> = DESCRIPTORS.iter().filter(|d| d.0 >= from && d.0 <= to).flat_map(|d| words(&[d.0, d.1])).collect();
                if found.is_empty() { err(p[0], from) } else { [&[ATT_FIND_INFO_RSP, 1][..], &found].concat() }
            }
            ATT_READ_REQ => match le16(p, 1) {
                0x16 => vec![ATT_READ_RSP, 1, 1], // report 1, input
                0x32 => vec![ATT_READ_RSP, 0x02, 0x09, 0x12, 0x01, 0x00, 0x10, 0x01], // USB vendor 0x1209, product 1
                h => err(p[0], h),
            },
            ATT_WRITE_REQ | ATT_WRITE_CMD => {
                self.att_writes.push((p[0], le16(p, 1), p[3..].to_vec()));
                if p[0] == ATT_WRITE_CMD {
                    return;
                }
                vec![ATT_WRITE_RSP]
            }
            _ => return,
        };
        self.to_host(LE_HANDLE, CID_ATT, &rsp);
    }

    fn on_host_pdu(&mut self, handle: u16, cid: u16, payload: &[u8]) {
        match (handle, cid) {
            (LE_HANDLE, CID_SMP) => self.on_smp(payload),
            (LE_HANDLE, CID_ATT) => self.on_att(payload),
            (_, CID_SIGNALING) => {
                let mut at = 0;
                while at + 4 <= payload.len() {
                    let len = usize::from(le16(payload, at + 2));
                    let d = payload[at + 4..at + 4 + len].to_vec();
                    self.on_host_signal(payload[at], payload[at + 1], &d);
                    at += 4 + len;
                }
            }
            _ => {
                let psm = self.chans.iter().find(|c| c.peer_cid == cid).expect("data on a channel the peer knows").psm;
                match psm {
                    PSM_HID_CONTROL => self.hid_control.push(payload.to_vec()),
                    PSM_SDP => {
                        self.sdp_requests.push(payload.to_vec());
                        let (src, vendor, product) = self.dev().did;
                        let answer = did_response(u16::from_be_bytes([payload[1], payload[2]]), src, vendor, product);
                        let host = self.host_cid(PSM_SDP);
                        self.to_host(BR_HANDLE, host, &answer);
                    }
                    _ => {}
                }
            }
        }
    }

    fn on_acl(&mut self, pkt: &[u8]) {
        let (h, frag) = parse_acl(pkt).expect("a whole ACL packet");
        let le = h.handle == LE_HANDLE;
        let (slots, mtu) = if le { (LE_SLOTS, LE_MTU) } else { (BR_SLOTS, BR_MTU) };
        assert!(frag.len() <= usize::from(mtu), "fragments fit their pool's buffers");
        assert!(!(le && h.pb == PB_FIRST_FLUSHABLE), "LE data is never flushable");
        self.in_flight[usize::from(le)] += 1;
        if self.in_flight[usize::from(le)] > slots {
            self.credit_violations += 1;
        }
        self.events.push_back(([&[hci::EVT_NUM_COMPLETED_PACKETS, 5, 1][..], &h.handle.to_le_bytes(), &[1, 0]].concat(), Some(le)));
        let buf = self.rx.entry(h.handle).or_default();
        if h.pb != PB_CONTINUING {
            buf.clear();
        }
        buf.extend_from_slice(frag);
        if buf.len() >= 4 && buf.len() == 4 + usize::from(le16(buf, 0)) {
            let whole = core::mem::take(buf);
            self.on_host_pdu(h.handle, le16(&whole, 2), &whole[4..]);
        }
    }
}

struct MockHci(Rc<RefCell<Air>>);

impl HciTransport for MockHci {
    fn send_cmd(&mut self, pkt: &[u8]) -> Result<(), TransportError> {
        assert_eq!(usize::from(pkt[2]), pkt.len() - 3, "parameter length");
        self.0.borrow_mut().on_command(le16(pkt, 0), &pkt[3..]);
        Ok(())
    }
    fn send_acl(&mut self, pkt: &[u8]) -> Result<bool, TransportError> {
        self.0.borrow_mut().on_acl(pkt);
        Ok(true)
    }
    fn poll_events(&mut self, _timeout_ms: u32, max: usize, on_event: &mut dyn FnMut(&[u8])) -> Result<usize, TransportError> {
        let mut n = 0;
        while n < max {
            let Some((e, credit)) = self.0.borrow_mut().events.pop_front() else { break };
            if let Some(le) = credit {
                self.0.borrow_mut().in_flight[usize::from(le)] -= 1;
            }
            on_event(&e);
            n += 1;
        }
        Ok(n)
    }
    fn poll_acl(&mut self, _timeout_ms: u32, max: usize, on_acl: &mut dyn FnMut(&[u8])) -> Result<usize, TransportError> {
        let mut n = 0;
        while n < max {
            let Some(p) = self.0.borrow_mut().acl_in.pop_front() else { break };
            on_acl(&p);
            n += 1;
        }
        Ok(n)
    }
}

/// The OS's Vault file, shared across controller restarts.
#[derive(Clone, Default)]
struct MemStore(Rc<RefCell<Option<Vec<u8>>>>);

impl PairingStore for MemStore {
    fn load_paired_blob(&self) -> Result<Option<Vec<u8>>, PairingDbError> {
        Ok(self.0.borrow().clone())
    }
    fn save_paired_blob(&mut self, bytes: &[u8]) -> Result<(), TransportError> {
        *self.0.borrow_mut() = Some(bytes.to_vec());
        Ok(())
    }
}

struct Rig {
    bt: BtController<MockHci>,
    air: Rc<RefCell<Air>>,
    now: u32,
}

impl Rig {
    fn new(device: Option<Device>, store: &MemStore) -> (Self, Result<usize, PairingDbError>) {
        let classic_only = device.as_ref().is_some_and(|d| d.keyboard);
        let air = Rc::new(RefCell::new(Air { device, classic_only, ..Air::default() }));
        let mut bt = BtController::init(MockHci(air.clone())).unwrap();
        let loaded = bt.load_paired(Box::new(store.clone()));
        (Self { bt, air, now: 0 }, loaded)
    }

    /// Polls every 8 ms until the controller and the devices have nothing left to say.
    fn settle(&mut self) -> Vec<VirtioInputEvent> {
        let mut out = Vec::new();
        for _ in 0..64 {
            self.now += 8;
            self.bt.poll_at(self.now, &mut |e| out.push(e)).unwrap();
            let a = self.air.borrow();
            if a.events.is_empty() && a.acl_in.is_empty() {
                return out;
            }
        }
        panic!("the exchange did not settle");
    }

    fn ui(&mut self) -> Vec<BtUiEvent> {
        let mut ui = Vec::new();
        self.bt.drain_ui_events(&mut |e| ui.push(e));
        ui
    }

    fn sent(&self, opcode: u16) -> Vec<Vec<u8>> {
        self.air.borrow().commands.iter().filter(|c| c.0 == opcode).map(|c| c.1.clone()).collect()
    }

    fn pages(&self) -> Vec<BdAddr> {
        self.sent(HCI_CREATE_CONNECTION).iter().map(|p| p[..6].try_into().unwrap()).collect()
    }

    fn event(&mut self, code: u8, params: &[u8]) -> Vec<VirtioInputEvent> {
        self.air.borrow_mut().event(code, params);
        self.settle()
    }

    /// An HID report on the device's interrupt channel.
    fn report(&mut self, report: &[u8]) -> Vec<VirtioInputEvent> {
        let mut a = self.air.borrow_mut();
        let host = a.host_cid(PSM_HID_INTERRUPT);
        a.to_host(BR_HANDLE, host, report);
        drop(a);
        self.settle()
    }

    fn control_reply(&mut self, reply: &[u8]) {
        let cid = self.air.borrow().host_cid(PSM_HID_CONTROL);
        self.air.borrow_mut().to_host(BR_HANDLE, cid, reply);
        self.settle();
    }

    fn notify(&mut self, value: &[u8]) -> Vec<VirtioInputEvent> {
        self.air.borrow_mut().to_host(LE_HANDLE, CID_ATT, &[&[ATT_NOTIFY, 0x14, 0x00][..], value].concat());
        self.settle()
    }
}

fn key(code: u16, v: i32) -> VirtioInputEvent {
    VirtioInputEvent::new(EV_KEY, code, v)
}

fn syn() -> VirtioInputEvent {
    VirtioInputEvent::new(EV_SYN, 0, 0)
}

/// A touching 9-byte Magic Trackpad contact (the inverse of `MagicContact::decode`).
fn contact(id: u8, x: i16, y: i16) -> [u8; 9] {
    let (rx, ry) = ((x as u16) & 0x1fff, (y.wrapping_neg() as u16) & 0x1fff);
    let b1 = ((rx >> 8) as u8 & 0x1f) | ((ry as u8 & 7) << 5);
    [rx as u8, b1, (ry >> 3) as u8, ((ry >> 11) as u8 & 3) | 0x80, 30, 15, 20, 60, id | 0x80]
}

/// A Magic Trackpad `0x31` report with two fingers at height `y`.
fn two_fingers(y: i16) -> Vec<u8> {
    [&[hid::HIDP_DATA_INPUT, 0x31, 0, 0, 0][..], &contact(1, 0, y), &contact(2, 500, y)].concat()
}

fn trackpad() -> Device {
    let eir = [&[15, sdp::EIR_NAME_COMPLETE][..], b"Magic Trackpad", &[9, sdp::EIR_DEVICE_ID, 1, 0, 0x4C, 0, 0x65, 0x02, 0x60, 0x01]].concat();
    Device { addr: TP, cod: 0x002594, eir, did: (1, 0x004C, 0x0265), keyboard: false, link_key: None, awake: true }
}

/// Every source file the driver ships (tests cut off) passes the driver manager's safe-Rust gate.
fn check_shipped_sources() {
    use makepad_os_core::driver::{parse_driver_manifest, verify_driver_safety, DriverExecutionMode, SandboxPolicy};
    let manifest = parse_driver_manifest(include_str!("../../driver.toml"), "/drivers/wireless").unwrap();
    let files = [
        ("src/lib.rs", include_str!("../lib.rs")),
        ("src/bt/mod.rs", include_str!("mod.rs")),
        ("src/bt/a2dp_sbc.rs", include_str!("a2dp_sbc.rs")),
        ("src/bt/hci.rs", include_str!("hci.rs")),
        ("src/bt/hid.rs", include_str!("hid.rs")),
        ("src/bt/hogp.rs", include_str!("hogp.rs")),
        ("src/bt/l2cap.rs", include_str!("l2cap.rs")),
        ("src/bt/pairing.rs", include_str!("pairing.rs")),
        ("src/bt/sdp.rs", include_str!("sdp.rs")),
        ("src/bt/transport.rs", include_str!("transport.rs")),
        ("src/iwlwifi/mod.rs", include_str!("../iwlwifi/mod.rs")),
        ("src/iwlwifi/regs.rs", include_str!("../iwlwifi/regs.rs")),
        ("src/iwlwifi/transport.rs", include_str!("../iwlwifi/transport.rs")),
        ("src/iwlwifi/ucode.rs", include_str!("../iwlwifi/ucode.rs")),
    ];
    let shipped: Vec<(&str, &[u8])> = files.iter().map(|(path, src)| (*path, src.split("\n#[cfg(test)]\nmod tests").next().unwrap().as_bytes())).collect();
    assert_eq!(verify_driver_safety(SandboxPolicy::EnforceSafe, &manifest, &shipped), Ok(DriverExecutionMode::SandboxedSafe));
}

#[test]
fn bt_magic_trackpad_full_lifecycle_inquiry_ssp_vault_reconnect_and_gestures() {
    check_shipped_sources();
    let store = MemStore::default();
    let (mut r, loaded) = Rig::new(Some(trackpad()), &store);
    assert_eq!(loaded, Ok(0), "an empty Vault");
    assert!(r.sent(HCI_WRITE_INQUIRY_MODE) == [vec![0x02]] && r.sent(HCI_WRITE_SCAN_ENABLE) == [vec![0x02]], "EIR results; page scan only");

    // Inquiry: the EIR names the device and its Device ID.
    r.bt.start_inquiry(8).unwrap();
    r.settle();
    assert_eq!(r.sent(HCI_INQUIRY), [vec![0x33, 0x8B, 0x9E, 8, 0]], "the general inquiry access code");
    let ui = r.ui();
    let BtUiEvent::Discovered(found) = ui[0] else { panic!("{ui:?}") };
    assert_eq!((found.addr, found.name(), found.rssi, found.hid, found.le_addr_type), (TP, "Magic Trackpad", -48, true, None));
    let identity = DeviceIdentity { vendor_source: 1, vendor_id: 0x004C, product_id: 0x0265, version: 0x0160 };
    assert_eq!((found.identity, ui[1]), (Some(identity), BtUiEvent::InquiryComplete));

    // The user picks it: page, SSP Just Works, the link key to the Vault, encryption, HID.
    r.bt.set_preserve_bonds(true);
    r.bt.pair_hid(TP).unwrap();
    r.settle();
    assert_eq!(r.sent(HCI_LINK_KEY_REQUEST_NEGATIVE_REPLY), [TP.to_vec()], "no key yet");
    assert_eq!(r.sent(HCI_IO_CAPABILITY_REQUEST_REPLY), [[&TP[..], &[0x03, 0x00, 0x04]].concat()], "NoInputNoOutput, general bonding");
    assert_eq!(r.ui(), [BtUiEvent::Paired { addr: TP }, BtUiEvent::HidReady { addr: TP, identity: Some(identity) }]);
    let saved = decode_paired_db(&store.0.borrow().clone().expect("saved to the Vault")).unwrap();
    assert_eq!(saved.len(), 1);
    assert_eq!((saved[0].addr, saved[0].identity, saved[0].name(), saved[0].cod, saved[0].auto_connect), (TP, identity, "Magic Trackpad", 0x002594, true));
    assert_eq!(saved[0].bond, BondTransport::BrEdr { link_key: LINK_KEY, key_type: 4 });
    assert!(r.air.borrow().sdp_requests.is_empty(), "the EIR's Device ID needs no SDP");
    assert_eq!(r.air.borrow().hid_control, [vec![0x71]]);
    r.control_reply(&[0x00]);
    assert_eq!(r.air.borrow().hid_control, [vec![0x71], vec![0x53, 0xF1, 0x02, 0x01]], "report protocol, then multitouch on");

    // Reboot: a new controller with the same Vault. The trackpad sleeps through the first page.
    drop(r);
    let mut dev = trackpad();
    (dev.link_key, dev.awake) = (Some(LINK_KEY), false);
    let (mut r, loaded) = Rig::new(Some(dev), &store);
    r.bt.set_preserve_bonds(true);
    assert_eq!((loaded, r.bt.link_keys()), (Ok(1), &[(TP, LINK_KEY)][..]));
    r.settle();
    assert_eq!(r.sent(HCI_CREATE_CONNECTION).len(), 1, "boot reconnect pages it once, then waits");
    // It wakes and pages us: accepted, the stored key answers, encryption, then it opens HID.
    r.air.borrow_mut().dev().awake = true;
    r.event(hci::EVT_CONNECTION_REQUEST, &[&TP[..], &[0x94, 0x25, 0x00, 1]].concat());
    assert_eq!(r.sent(HCI_LINK_KEY_REQUEST_REPLY), [[&TP[..], &LINK_KEY].concat()], "the Vault's key");
    assert_eq!(r.bt.links(), [Link { handle: BR_HANDLE, addr: TP, encrypted: true }]);
    r.air.borrow_mut().peer_connect(PSM_HID_CONTROL);
    r.settle();
    r.control_reply(&[0x00]);
    assert_eq!(r.air.borrow().hid_control, [vec![0x71]], "wait for the interrupt channel after an early handshake");
    r.air.borrow_mut().peer_connect(PSM_HID_INTERRUPT);
    r.settle();
    assert_eq!(r.air.borrow().hid_control, [vec![0x71], vec![0x53, 0xF1, 0x02, 0x01]], "the stored identity picks the trackpad setup");
    for _ in 0..200 {
        r.settle(); // 1.6 s: the retry would have come by now
    }
    assert_eq!(r.sent(HCI_CREATE_CONNECTION).len(), 1, "a device that came back by itself is not paged again");

    // Two fingers move down: hi-res wheel events.
    let mut scroll = Vec::new();
    for y in [0, 30, 60, 90, 120] {
        scroll.extend(r.report(&two_fingers(y)));
    }
    let wheel: i32 = scroll.iter().filter(|e| e.event_type == EV_REL && e.code == REL_WHEEL_HI_RES).map(|e| e.value).sum();
    assert!(wheel > 0, "two-finger scroll: {scroll:?}");
    // Encryption drops: the same report is not decoded.
    r.event(hci::EVT_ENCRYPTION_CHANGE, &[0, BR_HANDLE as u8, (BR_HANDLE >> 8) as u8, 0]);
    assert!(r.report(&two_fingers(150)).is_empty(), "no input from an unencrypted link");
}

fn pending_trackpad() -> Rig {
    let (mut r, _) = Rig::new(Some(trackpad()), &MemStore::default());
    r.bt.pair_hid(TP).unwrap();
    r.settle();
    assert_eq!(r.air.borrow().hid_control, [vec![0x71]]);
    r
}

#[test]
fn bt_trackpad_control_waits_for_success_without_holding_input() {
    let mut r = pending_trackpad();
    for msg in [&[][..], &[0xA1], &[0x00, 0x00], &[0x01]] {
        r.control_reply(msg);
    }
    let mut click = two_fingers(0);
    click[2] = 1;
    assert_eq!(r.report(&click), [key(0x111, 1), syn()]);
    assert_eq!(r.air.borrow().hid_control, [vec![0x71]]);
    r.control_reply(&[0x00]);
    r.control_reply(&[0x00]);
    r.control_reply(&[0x01]);
    assert_eq!(r.air.borrow().hid_control, [vec![0x71], vec![0x53, 0xF1, 2, 1]]);
}

#[test]
fn bt_trackpad_control_times_out_once_and_ignores_late_replies() {
    let mut r = pending_trackpad();
    r.now += hid::PROTOCOL_TIMEOUT_MS;
    r.settle();
    assert_eq!(r.air.borrow().hid_control, [vec![0x71], vec![0x53, 0xF1, 2, 1]]);
    r.control_reply(&[0x00]);
    r.now += hid::PROTOCOL_TIMEOUT_MS;
    r.settle();
    assert_eq!(r.air.borrow().hid_control.len(), 2);
}

#[test]
fn bt_trackpad_control_needs_an_encrypted_link_for_reply_and_timeout() {
    let mut r = pending_trackpad();
    r.event(hci::EVT_ENCRYPTION_CHANGE, &[0, BR_HANDLE as u8, 0, 0]);
    r.control_reply(&[0x00]);
    r.event(hci::EVT_ENCRYPTION_CHANGE, &[0, BR_HANDLE as u8, 0, 1]);
    assert_eq!(r.air.borrow().hid_control, [vec![0x71]]);
    r.event(hci::EVT_ENCRYPTION_CHANGE, &[0, BR_HANDLE as u8, 0, 0]);
    r.now += hid::PROTOCOL_TIMEOUT_MS;
    r.settle();
    assert_eq!(r.air.borrow().hid_control, [vec![0x71]]);
    r.event(hci::EVT_ENCRYPTION_CHANGE, &[0, BR_HANDLE as u8, 0, 1]);
    assert_eq!(r.air.borrow().hid_control, [vec![0x71], vec![0x53, 0xF1, 2, 1]]);
}

#[test]
fn bt_trackpad_control_close_and_handle_reuse_cancel_the_old_enable() {
    let mut r = pending_trackpad();
    let old = r.air.borrow().host_cid(PSM_HID_CONTROL);
    r.bt.l2cap.disconnect(old);
    // The timer expires while the disconnect response is still in flight.
    r.now += hid::PROTOCOL_TIMEOUT_MS;
    r.settle();
    assert_eq!(r.air.borrow().hid_control, [vec![0x71]]);
    r.air.borrow_mut().peer_connect(PSM_HID_CONTROL);
    r.settle();
    let cid = r.air.borrow().host_cid(PSM_HID_CONTROL);
    assert_ne!(cid, old);
    r.air.borrow_mut().chans.clear();
    r.event(hci::EVT_DISCONNECTION_COMPLETE, &[0, BR_HANDLE as u8, 0, 0x13]);
    assert!(r.bt.hid(BR_HANDLE).is_none());
    r.bt.connect_hid(TP).unwrap();
    r.settle();
    assert_ne!(r.air.borrow().host_cid(PSM_HID_CONTROL), cid);
    r.air.borrow_mut().to_host(BR_HANDLE, cid, &[0x00]);
    r.settle();
    assert_eq!(r.air.borrow().hid_control, [vec![0x71], vec![0x71], vec![0x71]]);
    r.control_reply(&[0x00]);
    assert_eq!(r.air.borrow().hid_control.last().unwrap(), &[0x53, 0xF1, 2, 1]);
}

#[test]
fn bt_magic_reconnect_needs_a_complete_device_id() {
    let full = DeviceIdentity { vendor_source: 1, vendor_id: 0x004C, product_id: 0x0265, version: 0x0160 };
    let vendor_only = DeviceIdentity { product_id: 0, ..full };
    let product_only = DeviceIdentity { vendor_id: 0, ..full };
    for (saved, discovered) in [(vendor_only, None), (product_only, Some(vendor_only)), (vendor_only, Some(full))] {
        let mut tp = PairedDevice::new(TP, BondTransport::BrEdr { link_key: LINK_KEY, key_type: 4 });
        tp.identity = saved;
        let store = MemStore::default();
        *store.0.borrow_mut() = Some(encode_paired_db(&[tp]));
        let mut dev = trackpad();
        dev.link_key = Some(LINK_KEY);
        let (mut r, loaded) = Rig::new(Some(dev), &store);
        assert_eq!(loaded, Ok(1));
        r.bt.set_preserve_bonds(true);
        if let Some(id) = discovered {
            r.bt.remember(TP, |d| d.identity = Some(id));
        }
        r.settle();
        assert_eq!(r.ui(), [BtUiEvent::HidReady { addr: TP, identity: Some(full) }]);
        assert_eq!(r.air.borrow().hid_control, [vec![0x71]]);
        r.control_reply(&[0x00]);
        assert_eq!(r.air.borrow().hid_control, [vec![0x71], vec![0x53, 0xF1, 0x02, 0x01]]);
        assert_eq!(r.air.borrow().sdp_requests.len(), usize::from(discovered != Some(full)));
        if discovered != Some(full) {
            tp.identity = full;
            assert_eq!(decode_paired_db(store.0.borrow().as_ref().unwrap()).unwrap(), [tp]);
        }
    }
}

#[test]
fn bt_magic_keyboard_ssp_passkey_sdp_did_and_fn_media() {
    let store = MemStore::default();
    let dev = Device { addr: KB, cod: 0x002540, eir: Vec::new(), did: (1, 0x004C, PID_MAGIC_KBD_USBC_TID), keyboard: true, link_key: None, awake: true };
    let (mut r, _) = Rig::new(Some(dev), &store);
    assert!(r.sent(HCI_LE_READ_BUFFER_SIZE).is_empty() && r.sent(HCI_WRITE_SCAN_ENABLE) == [vec![0x02]], "a Classic-only controller still comes up");

    // Closed by default: a device that asks to pair on its own is refused.
    r.event(hci::EVT_IO_CAPABILITY_REQUEST, &KB);
    assert_eq!(r.sent(HCI_IO_CAPABILITY_REQUEST_NEGATIVE_REPLY), [[&KB[..], &[ERR_PAIRING_NOT_ALLOWED]].concat()]);

    // Passkey pairing: this host displays, the user types the digits on the keyboard.
    r.bt.set_preserve_bonds(true);
    r.bt.set_pairing_mode(PairingMode::DisplayPasskey);
    r.bt.pair_hid(KB).unwrap();
    r.settle();
    assert_eq!(r.sent(HCI_IO_CAPABILITY_REQUEST_REPLY), [[&KB[..], &[0x01, 0x00, 0x05]].concat()], "DisplayYesNo, MITM + bonding");
    let ui = r.ui();
    assert_eq!(ui[..2], [BtUiEvent::PasskeyNotify { addr: KB, passkey: PASSKEY }, BtUiEvent::Paired { addr: KB }]);

    // No identity yet: one SDP Device ID query, its channel closed after, then HID.
    let identity = DeviceIdentity { vendor_source: 1, vendor_id: 0x004C, product_id: PID_MAGIC_KBD_USBC_TID, version: 0x0160 };
    assert_eq!(ui[2], BtUiEvent::HidReady { addr: KB, identity: Some(identity) });
    {
        let a = r.air.borrow();
        assert_eq!(a.sdp_requests.len(), 1);
        assert_eq!(a.sdp_requests[0][5..], did_request(1)[5..], "PnP Information, attributes 0x0200..=0x0205");
        assert!(a.chans.iter().all(|c| c.psm != PSM_SDP), "SDP closed once answered");
        assert_eq!(a.hid_control, [vec![0x71]], "a Magic Keyboard keeps the report protocol");
    }
    let model = r.bt.hid(BR_HANDLE).and_then(|h| h.model()).expect("an Apple Magic decoder");
    assert_eq!((model.product_id, model.name), (PID_MAGIC_KBD_USBC_TID, "Magic Keyboard with Touch ID (USB-C)"));
    let saved = decode_paired_db(&store.0.borrow().clone().unwrap()).unwrap();
    assert_eq!((saved[0].identity, saved[0].bond), (identity, BondTransport::BrEdr { link_key: LINK_KEY, key_type: 5 }), "the SDP identity reaches the Vault");

    // Fn + Up is Page Up; report 0x02 media keys; 0x47 battery.
    assert_eq!(r.report(&[0xA1, 0x01, 0, 0, 0x52, 0, 0, 0, 0, 0, 0x02]), [key(104, 1), key(KEY_FN, 1), syn()]);
    assert_eq!(r.report(&[0xA1, 0x02, 0x08, 0x00]), [key(KEY_PLAYPAUSE, 1), syn()]);
    assert!(r.report(&[0xA1, 0x47, 0x02, 77]).is_empty());
    assert_eq!(r.bt.hid(BR_HANDLE).unwrap().battery(), Some(MagicBattery { percent: 77, charging: true, valid: true }));
    let released = r.event(hci::EVT_DISCONNECTION_COMPLETE, &[0, BR_HANDLE as u8, 0, 0x13]);
    assert!([key(104, 0), key(KEY_PLAYPAUSE, 0), key(KEY_FN, 0)].iter().all(|k| released.contains(k)), "a lost keyboard lets go: {released:?}");
    assert_eq!(r.ui(), [BtUiEvent::Disconnected { addr: KB }]);
}

#[test]
fn ble_hogp_smp_just_works_att_discovery_and_encrypted_keyboard_notify() {
    // The specification's c1 and s1 examples (Vol 3 Part H 2.2.3, 2.2.4), least significant byte first.
    let rev = |mut b: [u8; 16]| {
        b.reverse();
        b
    };
    let r_c1 = rev(0x5783D52156AD6F0E6388274EC6702EE0u128.to_be_bytes());
    let (preq, pres) = ([0x01, 0x01, 0x00, 0x00, 0x10, 0x07, 0x07], [0x02, 0x03, 0x00, 0x00, 0x08, 0x00, 0x05]);
    let (ia, ra) = ([0xA6, 0xA5, 0xA4, 0xA3, 0xA2, 0xA1], [0xB6, 0xB5, 0xB4, 0xB3, 0xB2, 0xB1]);
    assert_eq!(smp_c1(&[0; 16], &r_c1, &preq, &pres, 1, &ia, 0, &ra), rev(0x1E1E3FEF878988EAD2A74DC5BEF13B86u128.to_be_bytes()));
    let (r1, r2) = (rev(0x000F0E0D0C0B0A091122334455667788u128.to_be_bytes()), rev(0x010203040506070899AABBCCDDEEFF00u128.to_be_bytes()));
    assert_eq!(smp_s1(&[0; 16], &r1, &r2), rev(0x9A1FE1F0E8B0F49B5B4216AE796DA062u128.to_be_bytes()));

    let store = MemStore::default();
    let (mut r, _) = Rig::new(None, &store);
    r.bt.start_le_scan().unwrap();
    r.settle();
    let ui = r.ui();
    let BtUiEvent::Discovered(found) = ui[0] else { panic!("{ui:?}") };
    assert_eq!((found.addr, found.le_addr_type, found.name(), found.hid, found.rssi), (LEKB, Some(1), "Keys", true, -60));
    r.bt.stop_le_scan().unwrap();

    // Pair: LE connection, SMP Just Works with c1/s1, the STK encrypts, the LTK is kept.
    r.bt.set_preserve_bonds(true);
    r.bt.pair_le(LEKB, 1).unwrap();
    r.settle();
    assert_eq!(r.air.borrow().preq, [SMP_PAIRING_REQUEST, 0x03, 0x00, 0x01, 16, 0x00, 0x01], "NoInputNoOutput, bonding, the peer's LTK");
    assert_eq!(r.sent(HCI_LE_RAND).len(), 2, "a 16-byte random from the controller");
    assert_eq!(r.bt.smp_state(LE_HANDLE), Some(SmpState::Bonded));
    let saved = decode_paired_db(&store.0.borrow().clone().unwrap()).unwrap();
    assert_eq!((saved[0].addr, saved[0].bond), (LEKB, BondTransport::Ble { addr_type: 1, ltk: LTK, ediv: EDIV, rand: RAND }));

    // GATT: HID, Battery and Device Information found across continued responses; the input
    // report's CCCD written; report protocol (the device has a report-mode input report).
    let h = r.bt.hogp(LE_HANDLE).unwrap();
    assert!(h.is_ready());
    assert_eq!(h.services().iter().map(|s| s.uuid).collect::<Vec<_>>(), [SVC_HID, SVC_BATTERY, SVC_DEVICE_INFO]);
    assert_eq!(h.characteristics().len(), 6);
    assert_eq!(h.mtu(), 185);
    let report = h.reports()[0];
    assert_eq!((report.value, report.cccd, report.reference, report.report_id, report.subscribed, h.boot_mode()), (0x14, 0x15, 0x16, 1, true, false));
    assert!(!h.reports()[1].subscribed && h.reports()[1].boot, "the boot input stays off in report mode");
    let identity = DeviceIdentity { vendor_source: 2, vendor_id: 0x1209, product_id: 1, version: 0x0110 };
    assert_eq!(h.identity(), Some(identity));
    assert_eq!(r.air.borrow().att_writes, [(ATT_WRITE_CMD, 0x18, vec![1]), (ATT_WRITE_REQ, 0x15, vec![1, 0])]);
    assert_eq!(r.ui(), [BtUiEvent::Paired { addr: LEKB }, BtUiEvent::HidReady { addr: LEKB, identity: Some(identity) }]);

    // An encrypted notification types; once encryption is off the same one does not.
    assert_eq!(r.notify(&[0, 0, 4, 0, 0, 0, 0, 0]), [key(30, 1), syn()]);
    let att_before = r.air.borrow().att_writes.len();
    r.event(hci::EVT_ENCRYPTION_KEY_REFRESH_COMPLETE, &[0, LE_HANDLE as u8, 0]);
    let h = r.bt.hogp(LE_HANDLE).unwrap();
    assert!(h.is_ready() && h.services().len() == 3 && r.air.borrow().att_writes.len() == att_before, "a key refresh keeps the discovery");
    r.event(hci::EVT_ENCRYPTION_CHANGE, &[0, LE_HANDLE as u8, 0, 0]);
    assert!(r.notify(&[0, 0, 0, 0, 0, 0, 0, 0]).is_empty());
    assert_eq!(r.bt.hogp(LE_HANDLE).unwrap().dropped, 1);
    // A pairing request from the peripheral is refused; the bond stays.
    r.air.borrow_mut().to_host(LE_HANDLE, CID_SMP, &[SMP_PAIRING_REQUEST, 0x03, 0, 0x01, 16, 0, 1]);
    r.settle();
    assert_eq!((r.air.borrow().smp_failed.clone(), r.bt.smp_state(LE_HANDLE)), (vec![SMP_ERR_PAIRING_NOT_SUPPORTED], Some(SmpState::Bonded)));

    // Reconnect: the stored LTK encrypts at once, discovery runs again, typing works.
    r.event(hci::EVT_DISCONNECTION_COMPLETE, &[0, LE_HANDLE as u8, 0, 0x13]);
    r.bt.connect_le(LEKB, 1).unwrap();
    r.settle();
    assert_eq!(r.air.borrow().le_encryptions.last(), Some(&(LTK, EDIV, RAND)));
    assert!(r.bt.hogp(LE_HANDLE).unwrap().is_ready());
    assert_eq!(r.notify(&[0, 0, 4, 0, 0, 0, 0, 0]), [key(30, 1), syn()]);
    assert_eq!(r.air.borrow().credit_violations, 0, "LE and ACL credits kept apart and respected");
}

#[test]
fn bt_classic_reconnect_defers_another_pointer_until_the_active_one_disconnects() {
    let spare = [0x40; 6];
    let mut tp = PairedDevice::new(TP, BondTransport::BrEdr { link_key: LINK_KEY, key_type: 4 });
    tp.identity = DeviceIdentity { vendor_id: 0x004C, product_id: 0x0265, ..DeviceIdentity::default() };
    let mut other = PairedDevice::new(spare, tp.bond);
    other.cod = 0x002594;
    let mut kb = PairedDevice::new(KB, tp.bond);
    kb.cod = 0x002540;
    let store = MemStore::default();
    let blob = encode_paired_db(&[tp, other, kb]);
    *store.0.borrow_mut() = Some(blob.clone());
    let mut dev = trackpad();
    dev.link_key = Some(LINK_KEY);
    let (mut r, loaded) = Rig::new(Some(dev), &store);
    assert_eq!(loaded, Ok(3));
    r.bt.set_preserve_bonds(true);
    r.settle();
    assert_eq!(r.bt.links(), [Link { handle: BR_HANDLE, addr: TP, encrypted: true }]);
    assert_eq!(r.pages(), [TP, KB], "no second pointer page during authentication; the keyboard gets a turn");
    for delay in RECONNECT_RETRY_MS {
        r.now += delay;
        r.settle();
    }
    assert_eq!(r.pages(), [TP, KB, KB, KB, KB]);
    r.bt.connect_hid(spare).unwrap();
    r.settle();
    assert_eq!(r.pages(), [TP, KB, KB, KB, KB, spare], "an explicit page is always allowed");
    r.event(hci::EVT_DISCONNECTION_COMPLETE, &[0, BR_HANDLE as u8, 0, 0x13]);
    assert_eq!(r.pages(), [TP, KB, KB, KB, KB, spare, spare], "the deferred page is immediately due");
    assert_eq!(store.0.borrow().as_ref(), Some(&blob));
}

#[test]
fn bt_classic_reconnect_retries_a_spare_keyboard_only_while_needed() {
    let spare = [0x41; 6];
    let mut kb = PairedDevice::new(KB, BondTransport::BrEdr { link_key: LINK_KEY, key_type: 4 });
    kb.cod = 0x002540;
    let mut other = PairedDevice::new(spare, kb.bond);
    other.identity = DeviceIdentity { vendor_id: 0x004C, product_id: PID_MAGIC_KBD_USBC_TID, ..DeviceIdentity::default() };
    for authenticated in [false, true] {
        let store = MemStore::default();
        *store.0.borrow_mut() = Some(encode_paired_db(&[other, kb]));
        let dev = Device {
            addr: KB, cod: kb.cod, eir: Vec::new(), did: (1, 0x004C, PID_MAGIC_KBD_USBC_TID),
            keyboard: true, link_key: authenticated.then_some(LINK_KEY), awake: true,
        };
        let (mut r, loaded) = Rig::new(Some(dev), &store);
        assert_eq!(loaded, Ok(2));
        r.bt.set_preserve_bonds(true);
        r.settle();
        assert_eq!(r.pages(), [spare, KB]);
        assert_eq!(r.bt.links(), [Link { handle: BR_HANDLE, addr: KB, encrypted: authenticated }]);
        r.now += RECONNECT_RETRY_MS[0];
        r.settle();
        if authenticated {
            assert_eq!(r.pages(), [spare, KB], "a retry is deferred too");
            r.event(hci::EVT_ENCRYPTION_CHANGE, &[0, BR_HANDLE as u8, 0, 0]);
        }
        assert_eq!(r.pages(), [spare, KB, spare], "an unencrypted keyboard cannot block a spare");
    }
}

#[test]
fn bt_classic_reconnect_accepts_a_deferred_peer_and_pages_an_ambiguous_device() {
    let spare = [0x42; 6];
    let mut tp = PairedDevice::new(TP, BondTransport::BrEdr { link_key: LINK_KEY, key_type: 4 });
    tp.cod = 0x002580;
    let other = PairedDevice { addr: spare, ..tp };
    let combo = PairedDevice { addr: KB, cod: 0x0025C0, ..tp };
    let store = MemStore::default();
    *store.0.borrow_mut() = Some(encode_paired_db(&[tp, other, combo]));
    let mut dev = trackpad();
    dev.link_key = Some(LINK_KEY);
    let (mut r, loaded) = Rig::new(Some(dev), &store);
    assert_eq!(loaded, Ok(3));
    r.bt.set_preserve_bonds(true);
    r.settle();
    assert_eq!(r.pages(), [TP, KB]);
    r.air.borrow_mut().event(hci::EVT_CONNECTION_REQUEST, &[&spare[..], &[0x80, 0x25, 0x00, LINK_ACL]].concat());
    r.bt.poll_at(r.now, &mut |_| {}).unwrap();
    assert_eq!(r.sent(HCI_ACCEPT_CONNECTION_REQUEST), [[&spare[..], &[0]].concat()]);
    assert_eq!(r.pages(), [TP, KB]);
}

#[test]
fn bt_dual_boot_declines_unknown_classic_peers_before_authentication() {
    let store = MemStore::default();
    let mut dev = trackpad();
    dev.link_key = Some(LINK_KEY);
    let (mut r, loaded) = Rig::new(Some(dev), &store);
    assert_eq!(loaded, Ok(0));
    r.bt.set_preserve_bonds(true);
    let page = [&TP[..], &[0x94, 0x25, 0x00, LINK_ACL]].concat();
    r.event(hci::EVT_CONNECTION_REQUEST, &page);
    assert_eq!(r.sent(HCI_REJECT_CONNECTION_REQUEST), [[&TP[..], &[0x0E]].concat()]);
    assert!(r.sent(HCI_ACCEPT_CONNECTION_REQUEST).is_empty());
    assert!(r.sent(HCI_AUTHENTICATION_REQUESTED).is_empty());
    assert!(r.sent(HCI_LINK_KEY_REQUEST_NEGATIVE_REPLY).is_empty());
    assert!(r.bt.links().is_empty() && r.bt.paired().is_empty() && store.0.borrow().is_none());
    assert_eq!(r.air.borrow_mut().dev().link_key, Some(LINK_KEY));

    // An imported Classic key is sufficient even before the Vault has a device record.
    r.bt.add_link_key(TP, LINK_KEY);
    r.event(hci::EVT_CONNECTION_REQUEST, &page);
    assert_eq!(r.bt.links(), [Link { handle: BR_HANDLE, addr: TP, encrypted: true }]);
    assert_eq!(r.sent(HCI_LINK_KEY_REQUEST_REPLY), [[&TP[..], &LINK_KEY].concat()]);
    assert!(store.0.borrow().is_none());
}

#[test]
fn bt_dual_boot_accepts_incoming_classic_pairing_when_authorized() {
    for selected in [true, false] {
        let (mut r, _) = Rig::new(Some(trackpad()), &MemStore::default());
        r.bt.set_preserve_bonds(true);
        if selected {
            r.bt.pairing_target = Some(TP);
            r.event(hci::EVT_CONNECTION_REQUEST, &[&KB[..], &[0x40, 0x25, 0x00, LINK_ACL]].concat());
            assert_eq!(r.sent(HCI_REJECT_CONNECTION_REQUEST), [[&KB[..], &[ERR_REJECTED_SECURITY]].concat()]);
        } else {
            r.bt.allow_pairing(true).unwrap();
        }
        r.event(hci::EVT_CONNECTION_REQUEST, &[&TP[..], &[0x94, 0x25, 0x00, LINK_ACL]].concat());
        assert_eq!(r.sent(HCI_ACCEPT_CONNECTION_REQUEST), [[&TP[..], &[0]].concat()]);
        assert_eq!(r.bt.links(), [Link { handle: BR_HANDLE, addr: TP, encrypted: true }]);
        assert_eq!(r.bt.link_keys(), &[(TP, LINK_KEY)]);
    }
}

#[test]
fn bt_dual_boot_preserves_bonds_and_auto_reconnects_classic_and_ble() {
    #[derive(Clone)]
    struct CountingStore {
        blob: Vec<u8>,
        saves: Rc<RefCell<u32>>,
    }
    impl PairingStore for CountingStore {
        fn load_paired_blob(&self) -> Result<Option<Vec<u8>>, PairingDbError> {
            Ok(Some(self.blob.clone()))
        }
        fn save_paired_blob(&mut self, bytes: &[u8]) -> Result<(), TransportError> {
            *self.saves.borrow_mut() += 1;
            self.blob = bytes.to_vec();
            Ok(())
        }
    }

    let mut tp = PairedDevice::new(TP, BondTransport::BrEdr { link_key: LINK_KEY, key_type: 4 });
    tp.identity = DeviceIdentity { vendor_source: 1, vendor_id: 0x004C, product_id: 0x0265, version: 0x0160 };
    tp.cod = 0x002580;
    tp.set_name("Magic Trackpad");
    let mut ble_kb = PairedDevice::new(LEKB, BondTransport::Ble { addr_type: 1, ltk: LTK, ediv: EDIV, rand: RAND });
    ble_kb.set_name("BLE Keyboard");

    let saves = Rc::new(RefCell::new(0u32));
    let store = CountingStore { blob: encode_paired_db(&[tp, ble_kb]), saves: saves.clone() };
    let air = Rc::new(RefCell::new(Air {
        device: Some(Device { addr: TP, cod: 0x002580, eir: Vec::new(), did: (0x004C, 0x0265, 0x0160), keyboard: false, link_key: Some(LINK_KEY), awake: true }),
        ..Air::default()
    }));
    let mut bt = BtController::init(MockHci(air.clone())).unwrap();
    bt.set_preserve_bonds(true);
    assert_eq!(bt.load_paired(Box::new(store)), Ok(2));

    let mut r = Rig { bt, air, now: 0 };
    r.settle();
    assert_eq!(r.bt.links().len(), 1);
    assert!(r.bt.links()[0].encrypted, "Classic Magic Trackpad reconnected & encrypted with stored link key");
    assert!(r.bt.hogp(LE_HANDLE).is_some_and(HogpClient::is_ready), "BLE keyboard auto-reconnected & encrypted with stored LTK");
    assert_eq!(r.air.borrow().le_encryptions.last(), Some(&(LTK, EDIV, RAND)));
    assert_eq!(*saves.borrow(), 0, "dual-boot reconnect never writes or rotates existing bonds");
    assert_eq!(r.notify(&[0, 0, 4, 0, 0, 0, 0, 0]), [key(30, 1), syn()]);

    r.event(hci::EVT_LINK_KEY_NOTIFICATION, &[&KB[..], &LINK_KEY, &[4]].concat());
    assert_eq!(r.bt.paired().len(), 2, "unsolicited keys cannot enroll a third peer");
    assert_eq!(*saves.borrow(), 0);

    // Even with pairing opened for another device, an unsolicited IO capability request for an
    // existing dual-boot bond is refused so its link key is never rotated.
    r.bt.allow_pairing(true).unwrap();
    r.event(hci::EVT_IO_CAPABILITY_REQUEST, &TP);
    assert_eq!(r.sent(HCI_IO_CAPABILITY_REQUEST_NEGATIVE_REPLY).len(), 1);
    // A stored LE key cannot authenticate a Classic connection to the same address.
    r.event(hci::EVT_CONNECTION_REQUEST, &[&LEKB[..], &[0x40, 0x25, 0x00, LINK_ACL]].concat());
    assert_eq!(r.sent(HCI_REJECT_CONNECTION_REQUEST), [[&LEKB[..], &[ERR_REJECTED_SECURITY]].concat()]);
    assert_eq!(*saves.borrow(), 0);
}

#[test]
fn an_unreadable_store_cannot_be_overwritten_by_pairing() {
    let store = MemStore::default();
    *store.0.borrow_mut() = Some(vec![1, 2, 3]);
    let (mut r, loaded) = Rig::new(Some(trackpad()), &store);
    assert_eq!(loaded, Err(PairingDbError::Truncated));
    r.bt.pair_hid(TP).unwrap();
    r.settle();
    assert_eq!(store.0.borrow().as_deref(), Some(&[1, 2, 3][..]));
}
