//! Bluetooth LE keyboards and mice: the Security Manager (SMP, Core spec Vol 3 Part H) and the
//! HID over GATT Profile client (HOGP, on the Attribute Protocol, Vol 3 Parts F and G).
//!
//! [`SmpClient`] pairs as central with LE legacy pairing, Just Works (TK = 0): it checks the
//! peer's confirm value in constant time, derives the short-term key with `s1`, has the link
//! encrypted with it, then keeps the long-term key the peer distributes (LTK, EDIV, Rand) as
//! the bond, which later reconnects encrypt with directly. Unasked pairing requests and LE
//! Secure Connections PDUs are refused (Pairing Not Supported); the protocol slots for the
//! latter (`0x0C` public key, `0x0D` DHKey check) are where it would go.
//!
//! [`HogpClient`] runs on encrypted links only: MTU exchange, primary services (HID `0x1812`,
//! Battery `0x180F`, Device Information `0x180A`), their characteristics, the descriptors of
//! each input report (CCCD `0x2902`, Report Reference `0x2908`), the PnP ID, then the protocol
//! mode and notifications. Notifications become HIDP-style input messages for [`BtHid`], so
//! the same decoders serve Classic and LE devices; none is decoded from an unencrypted link.
//!
//! Sans-IO: PDUs come in as byte slices; what to send goes out into a `Vec`. Every length is
//! checked. Cost per notification: one lookup over at most [`MAX_REPORTS`] reports, then the
//! HID decoder.
#![forbid(unsafe_code)]

use super::hci::*;
use super::hid::{BtHid, HIDP_DATA_INPUT, REPORT_ID_KEYBOARD, REPORT_ID_MOUSE};
use super::l2cap::{CID_ATT, CID_LE_SIG, CID_SMP};
use super::pairing::{BondTransport, DeviceIdentity};
use super::{BtController, BtError, BtUiEvent, HciTransport, LeLink};
use alloc::vec::Vec;
use makepad_os_core::abi::VirtioInputEvent;
use makepad_os_core::aead::{aes128_encrypt_block, constant_time_eq, wipe_bytes};
use makepad_os_apple_core::apple_magic::identify_apple_magic;

pub const SMP_PAIRING_REQUEST: u8 = 0x01;
pub const SMP_PAIRING_RESPONSE: u8 = 0x02;
pub const SMP_PAIRING_CONFIRM: u8 = 0x03;
pub const SMP_PAIRING_RANDOM: u8 = 0x04;
pub const SMP_PAIRING_FAILED: u8 = 0x05;
pub const SMP_ENCRYPTION_INFORMATION: u8 = 0x06;
pub const SMP_MASTER_IDENTIFICATION: u8 = 0x07;
pub const SMP_SECURITY_REQUEST: u8 = 0x0B;
/// LE Secure Connections (not offered yet: refused when a peer sends them).
pub const SMP_PAIRING_PUBLIC_KEY: u8 = 0x0C;
pub const SMP_PAIRING_DHKEY_CHECK: u8 = 0x0D;

pub const SMP_ERR_CONFIRM_VALUE_FAILED: u8 = 0x04;
pub const SMP_ERR_PAIRING_NOT_SUPPORTED: u8 = 0x05;
pub const SMP_ERR_ENCRYPTION_KEY_SIZE: u8 = 0x06;
pub const SMP_ERR_UNSPECIFIED: u8 = 0x08;

/// NoInputNoOutput, no OOB, bonding, 16-byte keys, we distribute nothing, the peer its LTK.
const PAIRING_REQUEST: [u8; 7] = [SMP_PAIRING_REQUEST, 0x03, 0x00, 0x01, 16, 0x00, 0x01];
const MIN_KEY_SIZE: u8 = 7;

/// Bluetooth's `e`: AES-128 on values least significant byte first, as SMP carries them.
pub fn smp_e(key: &[u8; 16], data: [u8; 16]) -> [u8; 16] {
    let (mut k, mut d) = (*key, data);
    k.reverse();
    d.reverse();
    let mut out = aes128_encrypt_block(&k, d);
    wipe_bytes(&mut k);
    out.reverse();
    out
}

fn xor(a: [u8; 16], b: &[u8; 16]) -> [u8; 16] {
    core::array::from_fn(|i| a[i] ^ b[i])
}

/// The confirm value `c1` of LE legacy pairing (Vol 3 Part H 2.2.3).
#[allow(clippy::too_many_arguments)]
pub fn smp_c1(k: &[u8; 16], r: &[u8; 16], preq: &[u8; 7], pres: &[u8; 7], iat: u8, ia: &BdAddr, rat: u8, ra: &BdAddr) -> [u8; 16] {
    let mut p1 = [0u8; 16];
    (p1[0], p1[1]) = (iat, rat);
    p1[2..9].copy_from_slice(preq);
    p1[9..].copy_from_slice(pres);
    let mut p2 = [0u8; 16];
    p2[..6].copy_from_slice(ra);
    p2[6..12].copy_from_slice(ia);
    smp_e(k, xor(smp_e(k, xor(*r, &p1)), &p2))
}

/// The key generation function `s1`: the short-term key from both randoms (Vol 3 Part H 2.2.4).
pub fn smp_s1(k: &[u8; 16], r1: &[u8; 16], r2: &[u8; 16]) -> [u8; 16] {
    let mut r = [0u8; 16];
    r[..8].copy_from_slice(&r2[..8]);
    r[8..].copy_from_slice(&r1[..8]);
    smp_e(k, r)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SmpState {
    Idle,
    WaitResponse,
    WaitConfirm,
    WaitRandom,
    /// The short-term key went to the controller; waiting for the link to encrypt.
    WaitEncryption,
    /// Encrypted; waiting for the peer's LTK and its identification.
    WaitKeys,
    /// Encrypted, and the peer distributed no key to bond with.
    Done,
    Bonded,
    Failed(u8),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SmpAction {
    Send(Vec<u8>),
    /// HCI LE Start Encryption with this key.
    StartEncryption { ltk: [u8; 16], ediv: u16, rand: u64 },
    Bonded(BondTransport),
    Failed(u8),
    /// The peripheral asks for security: encrypt with its bond, or pair if allowed.
    SecurityRequested,
}

/// LE legacy pairing as central on one link.
pub struct SmpClient {
    state: SmpState,
    ia: BdAddr,
    iat: u8,
    ra: BdAddr,
    rat: u8,
    preq: [u8; 7],
    pres: [u8; 7],
    mrand: [u8; 16],
    sconfirm: [u8; 16],
    ltk: Option<[u8; 16]>,
}

impl SmpClient {
    /// Our address and type (initiator), the peer's (responder).
    pub fn new(ia: BdAddr, iat: u8, ra: BdAddr, rat: u8) -> Self {
        Self { state: SmpState::Idle, ia, iat, ra, rat, preq: PAIRING_REQUEST, pres: [0; 7], mrand: [0; 16], sconfirm: [0; 16], ltk: None }
    }

    pub fn state(&self) -> SmpState {
        self.state
    }

    /// Starts pairing with our random `mrand` (from the controller's LE Rand); returns the
    /// Pairing Request to send.
    pub fn start(&mut self, mrand: [u8; 16]) -> Vec<u8> {
        self.mrand = mrand;
        self.state = SmpState::WaitResponse;
        self.preq.to_vec()
    }

    fn fail(&mut self, reason: u8, out: &mut Vec<SmpAction>) {
        self.state = SmpState::Failed(reason);
        wipe_bytes(&mut self.mrand);
        out.push(SmpAction::Send(alloc::vec![SMP_PAIRING_FAILED, reason]));
        out.push(SmpAction::Failed(reason));
    }

    fn confirm(&self, r: &[u8; 16]) -> [u8; 16] {
        smp_c1(&[0; 16], r, &self.preq, &self.pres, self.iat, &self.ia, self.rat, &self.ra)
    }

    /// One SMP PDU from the peer.
    pub fn on_pdu(&mut self, pdu: &[u8], out: &mut Vec<SmpAction>) {
        use SmpState::*;
        let pairing = matches!(self.state, WaitResponse | WaitConfirm | WaitRandom | WaitEncryption | WaitKeys);
        match (self.state, pdu) {
            (_, [SMP_PAIRING_FAILED, reason, ..]) if pairing => {
                self.state = Failed(*reason);
                out.push(SmpAction::Failed(*reason));
            }
            (WaitResponse, [SMP_PAIRING_RESPONSE, ..]) if pdu.len() == 7 => {
                self.pres.copy_from_slice(pdu);
                if self.pres[4] < MIN_KEY_SIZE || self.pres[4] > 16 {
                    return self.fail(SMP_ERR_ENCRYPTION_KEY_SIZE, out);
                }
                let c = self.confirm(&self.mrand);
                out.push(SmpAction::Send([&[SMP_PAIRING_CONFIRM][..], &c].concat()));
                self.state = WaitConfirm;
            }
            (WaitConfirm, [SMP_PAIRING_CONFIRM, c @ ..]) if c.len() == 16 => {
                self.sconfirm.copy_from_slice(c);
                out.push(SmpAction::Send([&[SMP_PAIRING_RANDOM][..], &self.mrand].concat()));
                self.state = WaitRandom;
            }
            (WaitRandom, [SMP_PAIRING_RANDOM, r @ ..]) if r.len() == 16 => {
                let srand: [u8; 16] = r.try_into().unwrap();
                if !constant_time_eq(&self.confirm(&srand), &self.sconfirm) {
                    return self.fail(SMP_ERR_CONFIRM_VALUE_FAILED, out);
                }
                let mut stk = smp_s1(&[0; 16], &srand, &self.mrand);
                stk[usize::from(self.pres[4].min(16))..].fill(0); // the negotiated key size
                wipe_bytes(&mut self.mrand);
                out.push(SmpAction::StartEncryption { ltk: stk, ediv: 0, rand: 0 });
                self.state = WaitEncryption;
            }
            (WaitKeys, [SMP_ENCRYPTION_INFORMATION, k @ ..]) if k.len() == 16 => self.ltk = Some(k.try_into().unwrap()),
            (WaitKeys, [SMP_MASTER_IDENTIFICATION, id @ ..]) if id.len() == 10 && self.ltk.is_some() => {
                let ediv = u16::from_le_bytes([id[0], id[1]]);
                let rand = u64::from_le_bytes(id[2..10].try_into().unwrap());
                let ltk = self.ltk.take().unwrap_or_default();
                out.push(SmpAction::Bonded(BondTransport::Ble { addr_type: self.rat, ltk, ediv, rand }));
                self.state = Bonded;
            }
            (Idle | Done | Bonded | Failed(_), [SMP_SECURITY_REQUEST, ..]) => out.push(SmpAction::SecurityRequested),
            // A central is never asked to pair; LE Secure Connections is not offered.
            (_, [SMP_PAIRING_REQUEST | SMP_PAIRING_PUBLIC_KEY | SMP_PAIRING_DHKEY_CHECK, ..]) if pairing => self.fail(SMP_ERR_PAIRING_NOT_SUPPORTED, out),
            (_, [SMP_PAIRING_REQUEST, ..]) => out.push(SmpAction::Send(alloc::vec![SMP_PAIRING_FAILED, SMP_ERR_PAIRING_NOT_SUPPORTED])),
            (_, _) if pairing => self.fail(SMP_ERR_UNSPECIFIED, out),
            _ => {}
        }
    }

    /// The link is encrypted: with the short-term key, the peer now distributes its keys.
    pub fn on_encrypted(&mut self) {
        if self.state == SmpState::WaitEncryption {
            self.state = if self.pres[6] & 0x01 != 0 { SmpState::WaitKeys } else { SmpState::Done };
        }
    }
}

pub const ATT_ERROR_RSP: u8 = 0x01;
pub const ATT_MTU_REQ: u8 = 0x02;
pub const ATT_MTU_RSP: u8 = 0x03;
pub const ATT_FIND_INFO_REQ: u8 = 0x04;
pub const ATT_FIND_INFO_RSP: u8 = 0x05;
pub const ATT_READ_BY_TYPE_REQ: u8 = 0x08;
pub const ATT_READ_BY_TYPE_RSP: u8 = 0x09;
pub const ATT_READ_REQ: u8 = 0x0A;
pub const ATT_READ_RSP: u8 = 0x0B;
pub const ATT_READ_BY_GROUP_REQ: u8 = 0x10;
pub const ATT_READ_BY_GROUP_RSP: u8 = 0x11;
pub const ATT_WRITE_REQ: u8 = 0x12;
pub const ATT_WRITE_RSP: u8 = 0x13;
pub const ATT_NOTIFY: u8 = 0x1B;
pub const ATT_INDICATE: u8 = 0x1D;
pub const ATT_CONFIRM: u8 = 0x1E;
pub const ATT_WRITE_CMD: u8 = 0x52;
pub const ATT_ERR_REQUEST_NOT_SUPPORTED: u8 = 0x06;
pub const ATT_ERR_ATTRIBUTE_NOT_FOUND: u8 = 0x0A;

pub const UUID_PRIMARY_SERVICE: u16 = 0x2800;
pub const UUID_CHARACTERISTIC: u16 = 0x2803;
pub const UUID_CCCD: u16 = 0x2902;
pub const UUID_REPORT_REFERENCE: u16 = 0x2908;
pub const SVC_HID: u16 = 0x1812;
pub const SVC_BATTERY: u16 = 0x180F;
pub const SVC_DEVICE_INFO: u16 = 0x180A;
pub const CHR_BOOT_KBD_INPUT: u16 = 0x2A22;
pub const CHR_BOOT_MOUSE_INPUT: u16 = 0x2A33;
pub const CHR_BATTERY_LEVEL: u16 = 0x2A19;
pub const CHR_REPORT_MAP: u16 = 0x2A4B;
pub const CHR_HID_CONTROL_POINT: u16 = 0x2A4C;
pub const CHR_REPORT: u16 = 0x2A4D;
pub const CHR_PROTOCOL_MODE: u16 = 0x2A4E;
pub const CHR_PNP_ID: u16 = 0x2A50;
/// The ATT MTU asked for.
pub const ATT_MTU: u16 = 247;
/// Input reports followed per device.
pub const MAX_REPORTS: usize = 8;
const PROP_NOTIFY: u8 = 0x10;
const REPORT_TYPE_INPUT: u8 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Service {
    pub start: u16,
    pub end: u16,
    pub uuid: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Characteristic {
    pub decl: u16,
    pub props: u8,
    pub value: u16,
    /// 0 for a 128-bit UUID.
    pub uuid: u16,
    /// The last handle of its descriptors.
    pub end: u16,
}

/// An input report characteristic (or a boot input, as report 1 or 2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InputReport {
    pub value: u16,
    pub end: u16,
    pub cccd: u16,
    pub reference: u16,
    pub report_id: u8,
    pub report_type: u8,
    pub boot: bool,
    pub subscribed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    Mtu,
    Services { from: u16 },
    Chars { svc: usize, from: u16 },
    Descriptors { at: usize },
    ReadReference { at: usize },
    ReadPnp,
    Subscribe { at: usize },
    Ready,
}

/// The GATT client of one encrypted LE HID device.
pub struct HogpClient {
    step: Step,
    mtu: u16,
    services: Vec<Service>,
    chars: Vec<Characteristic>,
    reports: Vec<InputReport>,
    identity: Option<DeviceIdentity>,
    boot_mode: bool,
    started: bool,
    hid: BtHid,
    /// Notifications dropped: unencrypted link, or a handle that is no subscribed report.
    pub dropped: u32,
}

fn le16(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

fn att(op: u8, words: &[u16]) -> Vec<u8> {
    let mut p = alloc::vec![op];
    p.extend(words.iter().flat_map(|w| w.to_le_bytes()));
    p
}

impl HogpClient {
    /// A client for a device whose identity may already be known (from its bond).
    pub fn new(identity: Option<DeviceIdentity>) -> Self {
        Self { step: Step::Mtu, mtu: 23, services: Vec::new(), chars: Vec::new(), reports: Vec::new(), identity, boot_mode: false, started: false, hid: BtHid::new(), dropped: 0 }
    }

    pub fn is_ready(&self) -> bool {
        self.step == Step::Ready
    }
    pub fn mtu(&self) -> u16 {
        self.mtu
    }
    pub fn identity(&self) -> Option<DeviceIdentity> {
        self.identity
    }
    pub fn services(&self) -> &[Service] {
        &self.services
    }
    pub fn characteristics(&self) -> &[Characteristic] {
        &self.chars
    }
    pub fn reports(&self) -> &[InputReport] {
        &self.reports
    }
    pub fn boot_mode(&self) -> bool {
        self.boot_mode
    }
    pub fn hid_mut(&mut self) -> &mut BtHid {
        &mut self.hid
    }

    fn char_of(&self, uuid: u16) -> Option<Characteristic> {
        self.chars.iter().copied().find(|c| c.uuid == uuid)
    }

    /// Starts discovery (the link is encrypted): the first request goes into `tx`. Once per
    /// link: a later encryption (a key refresh) keeps what was found and subscribed.
    pub fn start(&mut self, tx: &mut Vec<Vec<u8>>) {
        if !self.started {
            self.started = true;
            self.request(tx);
        }
    }

    /// The request of the current step, skipping steps with nothing to ask.
    fn request(&mut self, tx: &mut Vec<Vec<u8>>) {
        loop {
            match self.step {
                Step::Mtu => return tx.push(att(ATT_MTU_REQ, &[ATT_MTU])),
                Step::Services { from } => return tx.push(att(ATT_READ_BY_GROUP_REQ, &[from, 0xFFFF, UUID_PRIMARY_SERVICE])),
                Step::Chars { svc, from } => match self.services.get(svc) {
                    Some(s) if from <= s.end => return tx.push(att(ATT_READ_BY_TYPE_REQ, &[from, s.end, UUID_CHARACTERISTIC])),
                    Some(_) => self.step = Step::Chars { svc: svc + 1, from: self.services.get(svc + 1).map_or(0, |s| s.start) },
                    None => {
                        self.collect_reports();
                        self.step = Step::Descriptors { at: 0 };
                    }
                },
                Step::Descriptors { at } => match self.reports.get(at) {
                    Some(r) if r.value < r.end => return tx.push(att(ATT_FIND_INFO_REQ, &[r.value + 1, r.end])),
                    Some(_) => self.step = Step::Descriptors { at: at + 1 },
                    None => self.step = Step::ReadReference { at: 0 },
                },
                Step::ReadReference { at } => match self.reports.get(at) {
                    Some(r) if r.reference != 0 && !r.boot => return tx.push(att(ATT_READ_REQ, &[r.reference])),
                    Some(_) => self.step = Step::ReadReference { at: at + 1 },
                    None => self.step = Step::ReadPnp,
                },
                Step::ReadPnp => match self.char_of(CHR_PNP_ID) {
                    Some(c) => return tx.push(att(ATT_READ_REQ, &[c.value])),
                    None => self.choose_mode(tx),
                },
                Step::Subscribe { at } => match self.reports.get(at) {
                    Some(r) if r.cccd != 0 && r.boot == self.boot_mode && (r.boot || r.report_type == REPORT_TYPE_INPUT) => {
                        let mut w = att(ATT_WRITE_REQ, &[r.cccd]);
                        w.extend_from_slice(&[0x01, 0x00]); // notifications on
                        return tx.push(w);
                    }
                    Some(_) => self.step = Step::Subscribe { at: at + 1 },
                    None => return self.step = Step::Ready,
                },
                Step::Ready => return,
            }
        }
    }

    /// Notifying input reports of the HID service, boot inputs after them.
    fn collect_reports(&mut self) {
        let Some(hid) = self.services.iter().copied().find(|s| s.uuid == SVC_HID) else { return };
        let inside = |c: &&Characteristic| c.decl >= hid.start && c.decl <= hid.end && c.props & PROP_NOTIFY != 0;
        let report = |c: &Characteristic, id: u8, boot: bool| InputReport { value: c.value, end: c.end, cccd: 0, reference: 0, report_id: id, report_type: REPORT_TYPE_INPUT, boot, subscribed: false };
        let mut reports: Vec<InputReport> = self.chars.iter().filter(inside).filter(|c| c.uuid == CHR_REPORT).map(|c| InputReport { report_type: 0, ..report(c, 0, false) }).collect();
        for (uuid, id) in [(CHR_BOOT_KBD_INPUT, REPORT_ID_KEYBOARD), (CHR_BOOT_MOUSE_INPUT, REPORT_ID_MOUSE)] {
            reports.extend(self.chars.iter().filter(inside).filter(|c| c.uuid == uuid).map(|c| report(c, id, true)));
        }
        reports.truncate(MAX_REPORTS);
        self.reports = reports;
    }

    /// Report protocol when the device has input reports, else its boot inputs; the decoder
    /// follows the PnP ID (Apple Magic or the boot layouts).
    fn choose_mode(&mut self, tx: &mut Vec<Vec<u8>>) {
        self.boot_mode = !self.reports.iter().any(|r| !r.boot && r.report_type == REPORT_TYPE_INPUT);
        let model = self.identity.and_then(|id| identify_apple_magic(id.vendor_id, id.product_id));
        self.hid = BtHid::new_for_device(if self.boot_mode { None } else { model });
        if let Some(c) = self.char_of(CHR_PROTOCOL_MODE) {
            let mut w = att(ATT_WRITE_CMD, &[c.value]);
            w.push(u8::from(!self.boot_mode)); // 0 boot, 1 report
            tx.push(w);
        }
        self.step = Step::Subscribe { at: 0 };
    }

    /// The answer to our request: record it and move on. A short or inconsistent answer ends
    /// that step as if the server had no more.
    fn on_response(&mut self, pdu: &[u8], tx: &mut Vec<Vec<u8>>) {
        match (self.step, pdu) {
            (Step::Mtu, [ATT_MTU_RSP, a, b]) => self.mtu = u16::from_le_bytes([*a, *b]).clamp(23, ATT_MTU),
            (Step::Mtu, _) => {}
            (Step::Services { from }, [ATT_READ_BY_GROUP_RSP, len, data @ ..]) if (*len == 6 || *len == 20) && !data.is_empty() => {
                let mut last = None;
                for e in data.chunks_exact(usize::from(*len)) {
                    let s = Service { start: le16(e, 0), end: le16(e, 2), uuid: if *len == 6 { le16(e, 4) } else { 0 } };
                    if s.start < last.map_or(from, |l: u16| l.saturating_add(1)) || s.end < s.start {
                        break;
                    }
                    last = Some(s.end);
                    if matches!(s.uuid, SVC_HID | SVC_BATTERY | SVC_DEVICE_INFO) {
                        self.services.push(s);
                    }
                }
                if let Some(last) = last.filter(|&l| l < 0xFFFF) {
                    self.step = Step::Services { from: last + 1 };
                    return self.request(tx);
                }
            }
            (Step::Chars { svc, from }, [ATT_READ_BY_TYPE_RSP, len, data @ ..]) if (*len == 7 || *len == 21) && !data.is_empty() => {
                let end = self.services[svc].end;
                let mut last = None;
                for e in data.chunks_exact(usize::from(*len)) {
                    let c = Characteristic { decl: le16(e, 0), props: e[2], value: le16(e, 3), uuid: if *len == 7 { le16(e, 5) } else { 0 }, end };
                    if c.decl < from || c.decl > end || c.value <= c.decl || c.value > end {
                        break;
                    }
                    if let Some(prev) = self.chars.last_mut().filter(|p| p.decl >= self.services[svc].start && p.decl < c.decl) {
                        prev.end = c.decl - 1;
                    }
                    self.chars.push(c);
                    last = Some(c.decl);
                }
                if let Some(l) = last.filter(|&l| l < end) {
                    self.step = Step::Chars { svc, from: l + 1 };
                    return self.request(tx);
                }
            }
            (Step::Descriptors { at }, [ATT_FIND_INFO_RSP, 1, pairs @ ..]) => {
                let r = &mut self.reports[at];
                for p in pairs.chunks_exact(4) {
                    let h = le16(p, 0);
                    if h > r.value && h <= r.end {
                        match le16(p, 2) {
                            UUID_CCCD => r.cccd = h,
                            UUID_REPORT_REFERENCE => r.reference = h,
                            _ => {}
                        }
                    }
                }
            }
            (Step::ReadReference { at }, [ATT_READ_RSP, id, kind, ..]) => (self.reports[at].report_id, self.reports[at].report_type) = (*id, *kind),
            (Step::ReadPnp, [ATT_READ_RSP, src, v @ ..]) if v.len() >= 6 => {
                self.identity = Some(DeviceIdentity { vendor_source: u16::from(*src), vendor_id: le16(v, 0), product_id: le16(v, 2), version: le16(v, 4) });
            }
            (Step::Subscribe { at }, [ATT_WRITE_RSP]) => self.reports[at].subscribed = true,
            // An error, or an answer too short or inconsistent to use: the step has no more.
            _ => {}
        }
        self.step = match self.step {
            Step::Mtu => Step::Services { from: 1 },
            Step::Services { .. } => Step::Chars { svc: 0, from: self.services.first().map_or(0, |s| s.start) },
            Step::Chars { svc, .. } => Step::Chars { svc: svc + 1, from: self.services.get(svc + 1).map_or(0, |s| s.start) },
            Step::Descriptors { at } => Step::Descriptors { at: at + 1 },
            Step::ReadReference { at } => Step::ReadReference { at: at + 1 },
            Step::ReadPnp => {
                self.choose_mode(tx);
                return self.request(tx);
            }
            Step::Subscribe { at } => Step::Subscribe { at: at + 1 },
            Step::Ready => return,
        };
        self.request(tx);
    }

    /// One ATT PDU from the peer. Our requests' answers drive discovery; the peer's own
    /// requests are answered (this host serves no attributes); notifications of subscribed
    /// input reports on an `encrypted` link become input events.
    pub fn on_att(&mut self, pdu: &[u8], encrypted: bool, now_ms: u32, tx: &mut Vec<Vec<u8>>, out: &mut impl FnMut(VirtioInputEvent)) {
        let Some(&op) = pdu.first() else { return };
        match op {
            ATT_NOTIFY | ATT_INDICATE if pdu.len() >= 3 => {
                if op == ATT_INDICATE {
                    tx.push(alloc::vec![ATT_CONFIRM]);
                }
                let handle = le16(pdu, 1);
                match self.reports.iter().find(|r| r.subscribed && r.value == handle) {
                    Some(r) if encrypted => {
                        let msg = [&[HIDP_DATA_INPUT, r.report_id][..], &pdu[3..]].concat();
                        self.hid.on_interrupt_at(&msg, now_ms, out);
                    }
                    _ => self.dropped += 1,
                }
            }
            ATT_MTU_REQ if pdu.len() >= 3 => tx.push(att(ATT_MTU_RSP, &[ATT_MTU])),
            // The peer's other requests (even opcodes, not commands): no attributes here.
            _ if op & 1 == 0 && op & 0x40 == 0 && op != ATT_CONFIRM => {
                let handle = if pdu.len() >= 3 { le16(pdu, 1) } else { 0 };
                let code = if matches!(op, ATT_FIND_INFO_REQ | 0x06 | ATT_READ_BY_TYPE_REQ | ATT_READ_BY_GROUP_REQ) { ATT_ERR_ATTRIBUTE_NOT_FOUND } else { ATT_ERR_REQUEST_NOT_SUPPORTED };
                let mut e = alloc::vec![ATT_ERROR_RSP, op];
                e.extend_from_slice(&handle.to_le_bytes());
                e.push(code);
                tx.push(e);
            }
            _ if encrypted => self.on_response(pdu, tx),
            _ => {}
        }
    }
}

/// The controller's LE side: scanning, connections, SMP and the GATT client of each link.
fn le_create_conn_params(addr: BdAddr, addr_type: u8) -> Vec<u8> {
    let mut p = alloc::vec![0x60, 0x00, 0x30, 0x00, 0x00, addr_type];
    p.extend_from_slice(&addr);
    // Public own address; 30-50 ms interval, no latency, 2 s supervision timeout.
    p.extend_from_slice(&[0x00, 0x18, 0x00, 0x28, 0x00, 0x00, 0x00, 0xC8, 0x00, 0x00, 0x00, 0x00, 0x00]);
    p
}

impl<T: HciTransport> BtController<T> {
    /// Active LE scan: advertising data and scan responses come as [`BtUiEvent::Discovered`].
    pub fn start_le_scan(&mut self) -> Result<(), BtError> {
        self.command(HCI_LE_SET_SCAN_PARAMETERS, &[0x01, 0x60, 0x00, 0x30, 0x00, 0x00, 0x00])?;
        self.command(HCI_LE_SET_SCAN_ENABLE, &[0x01, 0x01]).map(|_| ())
    }

    pub fn stop_le_scan(&mut self) -> Result<(), BtError> {
        self.command(HCI_LE_SET_SCAN_ENABLE, &[0x00, 0x00]).map(|_| ())
    }

    /// Pairs the LE device the user picked (LE legacy Just Works) and follows its HID service.
    pub fn pair_le(&mut self, addr: BdAddr, addr_type: u8) -> Result<(), BtError> {
        self.connect_le(addr, addr_type)?;
        self.le_connecting = Some(addr);
        self.pairing_target = Some(addr);
        Ok(())
    }

    /// Connects an LE device; a bonded one is encrypted with its stored key at once.
    pub fn connect_le(&mut self, addr: BdAddr, addr_type: u8) -> Result<(), BtError> {
        let p = le_create_conn_params(addr, addr_type);
        self.command(HCI_LE_CREATE_CONNECTION, &p).map(|_| ())
    }

    /// Non-blocking LE connection initiation from inside event dispatch.
    pub(super) fn le_start_connect_async(&mut self, addr: BdAddr, addr_type: u8) -> Result<(), BtError> {
        let p = le_create_conn_params(addr, addr_type);
        self.le_connecting = Some(addr);
        let r = self.send_command(HCI_LE_CREATE_CONNECTION, &p);
        if r.is_err() {
            self.le_connecting = None;
        }
        r
    }

    /// Starts passive background LE scanning to catch waking bonded BLE HID peripherals.
    pub fn start_ble_auto_reconnect_scan(&mut self) -> Result<(), BtError> {
        if !self.le_enabled || self.le_auto_scan || self.le_connecting.is_some() {
            return Ok(());
        }
        self.command(HCI_LE_SET_SCAN_PARAMETERS, &[0x00, 0x60, 0x00, 0x30, 0x00, 0x00, 0x00])?;
        self.command(HCI_LE_SET_SCAN_ENABLE, &[0x01, 0x00])?;
        self.le_auto_scan = true;
        Ok(())
    }

    fn le_rand(&mut self) -> Result<[u8; 8], BtError> {
        let r = self.command(HCI_LE_RAND, &[])?;
        r.get(1..9).and_then(|r| r.try_into().ok()).ok_or(BtError::BadFrame)
    }

    fn le_bond(&self, addr: BdAddr) -> Option<([u8; 16], u16, u64)> {
        self.paired.iter().find(|p| p.addr == addr).and_then(|p| match p.bond {
            BondTransport::Ble { ltk, ediv, rand, .. } => Some((ltk, ediv, rand)),
            _ => None,
        })
    }

    fn le_start_encryption(&mut self, handle: u16, ltk: [u8; 16], ediv: u16, rand: u64) -> Result<(), BtError> {
        let p = [&handle.to_le_bytes()[..], &rand.to_le_bytes(), &ediv.to_le_bytes(), &ltk].concat();
        self.command(HCI_LE_START_ENCRYPTION, &p).map(|_| ())
    }

    pub(super) fn on_le_connected(&mut self, status: u8, handle: u16, addr: BdAddr, addr_type: u8) -> Result<(), BtError> {
        if self.le_connecting == Some(addr) {
            self.le_connecting = None;
        }
        if status != 0 {
            self.le_reconnect.on_result(addr, false, self.now_ms);
            if self.pairing_target == Some(addr) {
                self.pairing_target = None;
                self.ui.push_back(BtUiEvent::PairingFailed { addr, status });
            }
            return Ok(());
        }
        self.le_reconnect.connected(addr);
        let identity = self.paired.iter().find(|p| p.addr == addr).map(|p| p.identity);
        let smp = SmpClient::new(self.bd_addr, 0, addr, addr_type);
        self.le.retain(|l| l.handle != handle);
        self.le.push(LeLink { handle, addr, encrypted: false, smp, hogp: HogpClient::new(identity), ready: false });
        self.le_secure(handle, addr)
    }

    /// Encrypts an LE link with its bond, or starts pairing when that is allowed.
    pub(super) fn le_secure(&mut self, handle: u16, addr: BdAddr) -> Result<(), BtError> {
        if self.le.iter().any(|l| l.handle == handle && l.encrypted) {
            return Ok(()); // secure already
        }
        if let Some((ltk, ediv, rand)) = self.le_bond(addr) {
            return self.le_start_encryption(handle, ltk, ediv, rand);
        }
        if !self.may_pair(addr) || self.le.iter().any(|l| l.handle == handle && l.smp.state() != SmpState::Idle) {
            return Ok(());
        }
        let mrand: [u8; 16] = [self.le_rand()?, self.le_rand()?].concat().try_into().unwrap();
        let Some(l) = self.le.iter_mut().find(|l| l.handle == handle) else { return Ok(()) };
        let req = l.smp.start(mrand);
        self.l2cap.send_fixed(handle, CID_SMP, &req);
        Ok(())
    }

    /// A PDU on an LE fixed channel: SMP, ATT (HOGP) or LE signaling.
    pub(super) fn on_fixed(&mut self, handle: u16, cid: u16, payload: &[u8], on_input: &mut impl FnMut(VirtioInputEvent)) -> Result<(), BtError> {
        let now = self.now_ms;
        let Some(at) = self.le.iter().position(|l| l.handle == handle) else {
            self.l2cap.dropped += 1;
            return Ok(());
        };
        match cid {
            CID_SMP => {
                let mut actions = Vec::new();
                self.le[at].smp.on_pdu(payload, &mut actions);
                let addr = self.le[at].addr;
                for a in actions {
                    match a {
                        SmpAction::Send(pdu) => self.l2cap.send_fixed(handle, CID_SMP, &pdu),
                        SmpAction::StartEncryption { ltk, ediv, rand } => self.le_start_encryption(handle, ltk, ediv, rand)?,
                        SmpAction::Bonded(bond) => {
                            if !self.preserve_bonds || self.may_pair(addr) {
                                self.upsert_paired(addr, bond);
                                self.ui.push_back(BtUiEvent::Paired { addr });
                            }
                            if self.pairing_target == Some(addr) {
                                self.pairing_target = None;
                            }
                        }
                        SmpAction::Failed(status) => {
                            if self.pairing_target == Some(addr) { self.pairing_target = None; }
                            self.ui.push_back(BtUiEvent::PairingFailed { addr, status });
                        }
                        SmpAction::SecurityRequested => self.le_secure(handle, addr)?,
                    }
                }
            }
            CID_ATT => {
                let mut tx = Vec::new();
                let l = &mut self.le[at];
                l.hogp.on_att(payload, l.encrypted, now, &mut tx, on_input);
                if l.hogp.is_ready() && !l.ready {
                    l.ready = true;
                    self.ui.push_back(BtUiEvent::HidReady { addr: l.addr, identity: l.hogp.identity() });
                }
                for pdu in tx {
                    self.l2cap.send_fixed(handle, CID_ATT, &pdu);
                }
            }
            CID_LE_SIG if payload.len() >= 4 => {
                let (code, ident) = (payload[0], payload[1]);
                match code {
                    // Connection Parameter Update Request: accept and apply it.
                    0x12 if payload.len() >= 12 => {
                        self.l2cap.send_fixed(handle, CID_LE_SIG, &[0x13, ident, 2, 0, 0, 0]);
                        let p = [&handle.to_le_bytes()[..], &payload[4..12], &[0, 0, 0, 0]].concat();
                        self.send_command(HCI_LE_CONNECTION_UPDATE, &p)?;
                    }
                    0x01 | 0x13 | 0x16 => {} // rejects, responses and credits need no answer
                    _ => self.l2cap.send_fixed(handle, CID_LE_SIG, &[0x01, ident, 2, 0, 0, 0]),
                }
            }
            _ => self.l2cap.dropped += 1,
        }
        Ok(())
    }

}
