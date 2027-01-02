//! A mock USB Bluetooth controller for the host tests, with the remote devices behind it: a
//! keyboard/mouse that opens HID channels and an A2DP sink that answers AVDTP.
//!
//! The mock delivers events in 16-byte interrupt transfers and ACL data split at odd transfer
//! and fragment boundaries, counts ACL packets the host sends beyond its credits, and checks
//! every class request's setup packet.
#![forbid(unsafe_code)]

use super::a2dp_sbc::*;
use super::l2cap::*;
use super::*;
use makepad_os_core::abi::{EV_KEY, EV_REL, EV_SYN};
use makepad_os_core::usb::{DeviceDesc, SetupPacket, UsbSpeed, BTN_LEFT, REL_X, REL_Y};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::vec;
use std::vec::Vec;

const HOST_ADDR: BdAddr = [0x01, 0x02, 0x03, 0x04, 0x05, 0x06];
const KBD: BdAddr = [0xA1, 0xA2, 0xA3, 0xA4, 0xA5, 0xA6];
const SPEAKER: BdAddr = [0xB1, 0xB2, 0xB3, 0xB4, 0xB5, 0xB6];
const KBD_HANDLE: u16 = 0x0041;
const SPEAKER_HANDLE: u16 = 0x0042;
const ACL_LEN: u16 = 100;
const ACL_NUM: u16 = 4;

struct PeerChan {
    handle: u16,
    psm: u16,
    peer_cid: u16,
    host_cid: u16,
}

#[derive(Default)]
struct State {
    commands: Vec<(u16, Vec<u8>)>,
    /// Interrupt transfers, each with the ACL credits it returns when delivered.
    events: VecDeque<(Vec<u8>, u16)>,
    acl_in: VecDeque<Vec<u8>>,
    uncredited: u16,
    credit_violations: u32,
    rx: BTreeMap<u16, Vec<u8>>,
    chans: Vec<PeerChan>,
    next_cid: u16,
    ident: u8,
    auth_ok: bool,
    hid_control: Vec<Vec<u8>>,
    avdtp: Vec<(u8, Vec<u8>)>,
    media: Vec<Vec<u8>>,
}

#[derive(Clone)]
struct MockBt {
    config: Vec<u8>,
    st: Rc<RefCell<State>>,
}

fn config_desc() -> Vec<u8> {
    let mut c = vec![9, 2, 0, 0, 2, 1, 0, 0x80, 50];
    c.extend_from_slice(&[9, 4, 0, 0, 3, 0xE0, 1, 1, 0]);
    c.extend_from_slice(&[7, 5, 0x81, 3, 16, 0, 1]);
    c.extend_from_slice(&[7, 5, 0x82, 2, 64, 0, 1]);
    c.extend_from_slice(&[7, 5, 0x02, 2, 64, 0, 1]);
    c.extend_from_slice(&[9, 4, 1, 0, 2, 0xE0, 1, 1, 0]); // SCO, isochronous
    c.extend_from_slice(&[7, 5, 0x83, 1, 0, 0, 1]);
    c.extend_from_slice(&[7, 5, 0x03, 1, 0, 0, 1]);
    let total = c.len() as u16;
    c[2..4].copy_from_slice(&total.to_le_bytes());
    c
}

fn words(ws: &[u16]) -> Vec<u8> {
    ws.iter().flat_map(|w| w.to_le_bytes()).collect()
}

impl State {
    fn event(&mut self, code: u8, params: &[u8]) {
        let mut e = vec![code, params.len() as u8];
        e.extend_from_slice(params);
        let credits = if code == hci::EVT_NUM_COMPLETED_PACKETS { le16(params, 3) } else { 0 };
        let chunks: Vec<Vec<u8>> = e.chunks(16).map(|c| c.to_vec()).collect();
        let last = chunks.len() - 1;
        for (i, c) in chunks.into_iter().enumerate() {
            self.events.push_back((c, if i == last { credits } else { 0 }));
        }
    }

    fn cmd_complete(&mut self, opcode: u16, ret: &[u8]) {
        let mut p = vec![1, opcode as u8, (opcode >> 8) as u8];
        p.extend_from_slice(ret);
        self.event(hci::EVT_COMMAND_COMPLETE, &p);
    }

    fn conn_complete(&mut self, handle: u16, addr: &[u8]) {
        let mut p = vec![0, handle as u8, (handle >> 8) as u8];
        p.extend_from_slice(&addr[..6]);
        p.extend_from_slice(&[1, 0]);
        self.event(hci::EVT_CONNECTION_COMPLETE, &p);
    }

    /// One L2CAP PDU to the host as two ACL fragments (split after `split` bytes), each ACL
    /// packet delivered in two bulk transfers.
    fn l2cap_to_host(&mut self, handle: u16, cid: u16, payload: &[u8], split: usize) {
        let p = pdu(cid, payload);
        let split = split.min(p.len());
        for (i, part) in [&p[..split], &p[split..]].into_iter().enumerate().filter(|(_, part)| !part.is_empty()) {
            let acl = acl_packet(handle, if i == 0 { PB_FIRST_FLUSHABLE } else { PB_CONTINUING }, part);
            let half = acl.len() / 2;
            self.acl_in.push_back(acl[..half].to_vec());
            self.acl_in.push_back(acl[half..].to_vec());
        }
    }

    fn signal_to_host(&mut self, handle: u16, code: u8, data: &[u8]) {
        self.ident = self.ident.wrapping_add(1).max(1);
        let s = signal(code, self.ident, data);
        self.l2cap_to_host(handle, CID_SIGNALING, &s, 3);
    }

    fn conf_req_to_host(&mut self, handle: u16, host_cid: u16) {
        let mut d = words(&[host_cid, 0]);
        d.extend_from_slice(&[CONF_OPTION_MTU, 2, 0xA0, 0x02]); // 672
        self.signal_to_host(handle, SIG_CONFIGURE_REQUEST, &d);
    }

    /// The remote device opens a channel to `psm`; returns its CID.
    fn peer_connect(&mut self, handle: u16, psm: u16) -> u16 {
        self.next_cid += 1;
        let peer_cid = 0x0100 + self.next_cid;
        self.chans.push(PeerChan { handle, psm, peer_cid, host_cid: 0 });
        self.signal_to_host(handle, SIG_CONNECTION_REQUEST, &words(&[psm, peer_cid]));
        peer_cid
    }

    fn on_host_signal(&mut self, handle: u16, code: u8, ident: u8, d: &[u8]) {
        match code {
            SIG_CONNECTION_REQUEST => {
                let (psm, host_cid) = (le16(d, 0), le16(d, 2));
                self.next_cid += 1;
                let peer_cid = 0x0100 + self.next_cid;
                self.chans.push(PeerChan { handle, psm, peer_cid, host_cid });
                self.l2cap_to_host(handle, CID_SIGNALING, &signal(SIG_CONNECTION_RESPONSE, ident, &words(&[peer_cid, host_cid, 0, 0])), 64);
                self.conf_req_to_host(handle, host_cid);
            }
            SIG_CONNECTION_RESPONSE => {
                let (host_cid, peer_cid, result) = (le16(d, 0), le16(d, 2), le16(d, 4));
                if result == CONN_PENDING {
                    return;
                }
                assert_eq!(result, CONN_SUCCESS, "the host accepts HID channels");
                let c = self.chans.iter_mut().find(|c| c.peer_cid == peer_cid).expect("answer to our request");
                c.host_cid = host_cid;
                self.conf_req_to_host(handle, host_cid);
            }
            SIG_CONFIGURE_REQUEST => {
                let host_cid = self.chans.iter().find(|c| c.peer_cid == le16(d, 0)).expect("configures a channel of ours").host_cid;
                self.l2cap_to_host(handle, CID_SIGNALING, &signal(SIG_CONFIGURE_RESPONSE, ident, &words(&[host_cid, 0, 0])), 64);
            }
            _ => {}
        }
    }

    fn on_avdtp(&mut self, handle: u16, peer_cid: u16, msg: &[u8]) {
        let (label, sig) = (msg[0] >> 4, msg[1]);
        assert_eq!(msg[0] & 0xF, MSG_COMMAND, "the source sends commands");
        self.avdtp.push((sig, msg[2..].to_vec()));
        let mut r = vec![label << 4 | MSG_ACCEPT, sig];
        match sig {
            // an audio source (skipped), a free audio sink, a sink in use (skipped)
            AVDTP_DISCOVER => r.extend_from_slice(&[1 << 2, 0x00, 2 << 2, 0x08, 3 << 2 | 0x02, 0x08]),
            AVDTP_GET_CAPABILITIES => r.extend_from_slice(&[CAT_MEDIA_TRANSPORT, 0, CAT_MEDIA_CODEC, 6, 0x00, CODEC_SBC, 0xFF, 0xFF, 2, 53]),
            _ => {}
        }
        let host_cid = self.chans.iter().find(|c| c.peer_cid == peer_cid).unwrap().host_cid;
        self.l2cap_to_host(handle, host_cid, &r, 64);
    }

    fn on_host_pdu(&mut self, handle: u16, cid: u16, payload: &[u8]) {
        if cid == CID_SIGNALING {
            let mut at = 0;
            while at + 4 <= payload.len() {
                let len = usize::from(le16(payload, at + 2));
                let d = payload[at + 4..at + 4 + len].to_vec();
                self.on_host_signal(handle, payload[at], payload[at + 1], &d);
                at += 4 + len;
            }
            return;
        }
        let (psm, first_avdtp) = {
            let c = self.chans.iter().find(|c| c.handle == handle && c.peer_cid == cid).expect("data on a channel the peer knows");
            (c.psm, self.chans.iter().find(|c| c.handle == handle && c.psm == PSM_AVDTP).map(|c| c.peer_cid))
        };
        match psm {
            PSM_HID_CONTROL => self.hid_control.push(payload.to_vec()),
            PSM_AVDTP if first_avdtp == Some(cid) => self.on_avdtp(handle, cid, payload),
            PSM_AVDTP => self.media.push(payload.to_vec()),
            _ => {}
        }
    }
}

impl UsbDeviceCap for MockBt {
    fn device_desc(&self) -> DeviceDesc {
        DeviceDesc { usb_bcd: 0x0200, class: 0xE0, max_packet0: 64, vendor: 0x8087, product: 0x0032, configs: 1 }
    }
    fn speed(&self) -> UsbSpeed {
        UsbSpeed::Full
    }
    fn config_desc(&self) -> &[u8] {
        &self.config
    }
    fn control_transfer(&mut self, setup: SetupPacket, data: &mut [u8], _timeout_ms: u32) -> Result<usize, UsbError> {
        assert_eq!(setup, SetupPacket::new(0x20, 0, 0, 0, data.len() as u16), "HCI commands are class requests to the device");
        let mut st = self.st.borrow_mut();
        let opcode = le16(data, 0);
        assert_eq!(usize::from(data[2]), data.len() - 3, "parameter length");
        let p = data[3..].to_vec();
        st.commands.push((opcode, p.clone()));
        let status = |st: &mut State| st.event(hci::EVT_COMMAND_STATUS, &[0, 1, opcode as u8, (opcode >> 8) as u8]);
        match opcode {
            HCI_READ_BD_ADDR => st.cmd_complete(opcode, &[[0].as_slice(), &HOST_ADDR].concat()),
            HCI_READ_BUFFER_SIZE => st.cmd_complete(opcode, &[0, ACL_LEN as u8, (ACL_LEN >> 8) as u8, 64, ACL_NUM as u8, 0, 8, 0]),
            HCI_CREATE_CONNECTION => {
                status(&mut st);
                st.conn_complete(SPEAKER_HANDLE, &p);
            }
            HCI_ACCEPT_CONNECTION_REQUEST => {
                status(&mut st);
                st.conn_complete(KBD_HANDLE, &p);
            }
            HCI_AUTHENTICATION_REQUESTED => {
                status(&mut st);
                if st.auth_ok {
                    st.event(hci::EVT_AUTHENTICATION_COMPLETE, &[0, p[0], p[1]]);
                }
            }
            HCI_SET_CONNECTION_ENCRYPTION => {
                status(&mut st);
                st.event(hci::EVT_ENCRYPTION_CHANGE, &[0, p[0], p[1], 1]);
            }
            HCI_LINK_KEY_REQUEST_REPLY | HCI_LINK_KEY_REQUEST_NEGATIVE_REPLY | HCI_IO_CAPABILITY_REQUEST_REPLY | HCI_IO_CAPABILITY_REQUEST_NEGATIVE_REPLY => st.cmd_complete(opcode, &[0, 0, 0, 0, 0, 0, 0]),
            _ => st.cmd_complete(opcode, &[0]),
        }
        Ok(data.len())
    }
    fn bulk_in(&mut self, ep: u8, buf: &mut [u8], _timeout_ms: u32) -> Result<usize, UsbError> {
        assert_eq!(ep, 0x82);
        let chunk = self.st.borrow_mut().acl_in.pop_front().ok_or(UsbError::Timeout)?;
        buf[..chunk.len()].copy_from_slice(&chunk);
        Ok(chunk.len())
    }
    fn bulk_out(&mut self, ep: u8, data: &[u8], _timeout_ms: u32) -> Result<usize, UsbError> {
        assert_eq!(ep, 0x02);
        let mut st = self.st.borrow_mut();
        st.uncredited += 1;
        if st.uncredited > ACL_NUM {
            st.credit_violations += 1;
        }
        let (h, frag) = parse_acl(data).expect("a whole ACL packet per transfer");
        assert!(frag.len() <= usize::from(ACL_LEN), "fragments fit the controller's buffers");
        st.event(hci::EVT_NUM_COMPLETED_PACKETS, &[1, h.handle as u8, (h.handle >> 8) as u8, 1, 0]);
        let buf = st.rx.entry(h.handle).or_default();
        if h.pb != PB_CONTINUING {
            buf.clear();
        }
        buf.extend_from_slice(frag);
        if buf.len() >= 4 && buf.len() == 4 + usize::from(le16(buf, 0)) {
            let whole = core::mem::take(buf);
            st.on_host_pdu(h.handle, le16(&whole, 2), &whole[4..]);
        }
        Ok(data.len())
    }
    fn interrupt_in(&mut self, ep: u8, buf: &mut [u8], _timeout_ms: u32) -> Result<usize, UsbError> {
        assert_eq!(ep, 0x81);
        let mut st = self.st.borrow_mut();
        let (chunk, credits) = st.events.pop_front().ok_or(UsbError::Timeout)?;
        st.uncredited -= credits;
        buf[..chunk.len()].copy_from_slice(&chunk);
        Ok(chunk.len())
    }
    fn reset_endpoint(&mut self, _ep: u8) -> Result<(), UsbError> {
        Ok(())
    }
}

fn rig() -> (BtController<UsbHciTransport<MockBt>>, Rc<RefCell<State>>) {
    let st = Rc::new(RefCell::new(State { auth_ok: true, ..State::default() }));
    let bt = BtController::probe_and_init(MockBt { config: config_desc(), st: st.clone() }).unwrap();
    (bt, st)
}

/// Polls until the controller and the peer have nothing left to say; returns the input events.
fn settle(bt: &mut BtController<UsbHciTransport<MockBt>>, st: &Rc<RefCell<State>>) -> Vec<VirtioInputEvent> {
    let mut out = Vec::new();
    for _ in 0..64 {
        bt.poll(&mut |e| out.push(e)).unwrap();
        let s = st.borrow();
        if s.events.is_empty() && s.acl_in.is_empty() {
            return out;
        }
    }
    panic!("the exchange did not settle");
}

fn key(code: u16, v: i32) -> VirtioInputEvent {
    VirtioInputEvent::new(EV_KEY, code, v)
}

fn syn() -> VirtioInputEvent {
    VirtioInputEvent::new(EV_SYN, 0, 0)
}

fn host_cid_of(st: &Rc<RefCell<State>>, peer_cid: u16) -> u16 {
    st.borrow().chans.iter().find(|c| c.peer_cid == peer_cid).unwrap().host_cid
}

fn open_hid(bt: &mut BtController<UsbHciTransport<MockBt>>, st: &Rc<RefCell<State>>) -> u16 {
    let mut cod = KBD.to_vec();
    cod.extend_from_slice(&[0x40, 0x25, 0x00, 1]);
    st.borrow_mut().event(hci::EVT_CONNECTION_REQUEST, &cod);
    settle(bt, st);
    st.borrow_mut().peer_connect(KBD_HANDLE, PSM_HID_CONTROL);
    settle(bt, st);
    let intr = st.borrow_mut().peer_connect(KBD_HANDLE, PSM_HID_INTERRUPT);
    settle(bt, st);
    intr
}

fn hid_report(bt: &mut BtController<UsbHciTransport<MockBt>>, st: &Rc<RefCell<State>>, intr: u16, report: &[u8]) -> Vec<VirtioInputEvent> {
    let host = host_cid_of(st, intr);
    st.borrow_mut().l2cap_to_host(KBD_HANDLE, host, report, 7);
    settle(bt, st)
}

/// Magic-circle oscillator: a stable integer sine, `e = 2 sin(pi f / fs)` in Q16.
fn tone(frames: usize, e: i64) -> Vec<i16> {
    let (mut x, mut y) = (16_000i64, 0i64);
    let mut pcm = Vec::with_capacity(frames * 2);
    for _ in 0..frames {
        x -= (e * y) >> 16;
        y += (e * x) >> 16;
        pcm.extend_from_slice(&[x as i16, (x / 2) as i16]);
    }
    pcm
}

#[test]
fn bt_usb_hci_init_l2cap_reassembly_hid_and_a2dp_sbc() {
    let (mut bt, st) = rig();
    let ops: Vec<u16> = st.borrow().commands.iter().map(|c| c.0).collect();
    assert_eq!(ops[..3], [HCI_RESET, HCI_READ_BD_ADDR, HCI_READ_BUFFER_SIZE], "init order");
    assert!(ops.contains(&HCI_WRITE_SIMPLE_PAIRING_MODE) && ops.contains(&HCI_WRITE_SCAN_ENABLE));
    assert_eq!(bt.bd_addr(), HOST_ADDR);
    assert_eq!(bt.endpoints(), BtEndpoints { event_in: 0x81, acl_in: 0x82, acl_out: 0x02, event_mps: 16, acl_mps: 64 });
    assert_eq!(bt.acl_mtu(), ACL_LEN);

    // A keyboard with a pointing stick connects, authenticates, encrypts and opens HID.
    let intr = open_hid(&mut bt, &st);
    assert_eq!(bt.links(), [Link { handle: KBD_HANDLE, addr: KBD, encrypted: true }]);
    assert_eq!(st.borrow().hid_control, [vec![hid::HIDP_SET_PROTOCOL_BOOT]], "boot protocol asked on the control channel");
    let a_down = [0xA1, 1, 0, 0, 0x04, 0, 0, 0, 0, 0];
    assert_eq!(hid_report(&mut bt, &st, intr, &a_down), [key(30, 1), syn()], "KEY_A down, from a 2-fragment L2CAP PDU");
    assert_eq!(hid_report(&mut bt, &st, intr, &[0xA1, 1, 0, 0, 0, 0, 0, 0, 0, 0]), [key(30, 0), syn()], "KEY_A up");
    let mouse = hid_report(&mut bt, &st, intr, &[0xA1, 2, 0x01, 5, 0xFD]);
    assert_eq!(mouse, [key(BTN_LEFT, 1), VirtioInputEvent::new(EV_REL, REL_X, 5), VirtioInputEvent::new(EV_REL, REL_Y, -3), syn()]);
    assert_eq!(hid_report(&mut bt, &st, intr, &a_down), [key(30, 1), syn()]);
    st.borrow_mut().event(hci::EVT_DISCONNECTION_COMPLETE, &[0, KBD_HANDLE as u8, 0, 0x13]);
    assert_eq!(settle(&mut bt, &st), [key(30, 0), syn(), key(BTN_LEFT, 0), syn()], "a lost keyboard releases what it held");
    assert!(bt.links().is_empty());

    // A speaker: connection, AVDTP from DISCOVER to START, the media channel.
    bt.connect_a2dp(SPEAKER).unwrap();
    settle(&mut bt, &st);
    assert_eq!(bt.a2dp_state(), A2dpState::Streaming);
    {
        let s = st.borrow();
        let sigs: Vec<u8> = s.avdtp.iter().map(|a| a.0).collect();
        assert_eq!(sigs, [AVDTP_DISCOVER, AVDTP_GET_CAPABILITIES, AVDTP_SET_CONFIGURATION, AVDTP_OPEN, AVDTP_START]);
        assert_eq!(s.avdtp[1].1, [2 << 2], "the free sink, not the source or the busy one");
        assert_eq!(s.avdtp[2].1, [2 << 2, LOCAL_SEID << 2, CAT_MEDIA_TRANSPORT, 0, CAT_MEDIA_CODEC, 6, 0, CODEC_SBC, 0x11, 0x15, 2, 53], "48 kHz joint stereo, 16 blocks, 8 subbands, loudness, bitpool 53");
    }
    assert_eq!(bt.a2dp_config(), Some(SbcConfig::HIGH_QUALITY_48K));

    // 10 SBC frames of a 10.5 kHz tone (subband 3 of 8 at 48 kHz), plus a tail left for later.
    let pcm = tone(1280 + 5, 83_151);
    assert_eq!(bt.send_a2dp_pcm(&pcm), Ok(1280));
    settle(&mut bt, &st);
    let s = st.borrow();
    assert_eq!(s.credit_violations, 0, "never more ACL packets in flight than the controller has buffers");
    assert_eq!(s.media.len(), 2, "5 frames of 119 bytes per 672-byte packet");
    for (i, m) in s.media.iter().enumerate() {
        assert_eq!(m.len(), MEDIA_HEADER_LEN + 5 * 119);
        assert_eq!(&m[..2], &[0x80, RTP_PAYLOAD_TYPE], "RTP version 2, dynamic payload type");
        assert_eq!(u16::from_be_bytes([m[2], m[3]]), i as u16, "sequence number");
        assert_eq!(u32::from_be_bytes([m[4], m[5], m[6], m[7]]), 640 * i as u32, "timestamp in samples");
        assert_eq!((u32::from_be_bytes([m[8], m[9], m[10], m[11]]), m[12]), (RTP_SSRC, 5));
        for f in m[MEDIA_HEADER_LEN..].chunks(119) {
            assert_eq!(f[0], SBC_SYNCWORD);
            let frame = sbc_parse_frame(f).expect("each frame parses with a valid CRC-8");
            assert_eq!((frame.len, frame.config), (119, SbcConfig::HIGH_QUALITY_48K));
        }
    }
    // The tone's energy is in subband 3 once the filter history is full.
    let last = sbc_parse_frame(&s.media[1][MEDIA_HEADER_LEN + 4 * 119..]).unwrap();
    let energy: Vec<i64> = (0..8).map(|sb| last.samples.iter().map(|b| i64::from(b[0][sb] >> 6).pow(2)).sum()).collect();
    let peak = energy[3];
    assert!(energy.iter().enumerate().all(|(sb, &e)| sb == 3 || e * 20 < peak), "subband energies {energy:?}");
    assert_eq!(bt.l2cap_dropped(), 0);
}

#[test]
fn bt_pairing_policy_link_keys_and_unencrypted_hid_ignored() {
    let (mut bt, st) = rig();
    st.borrow_mut().auth_ok = false;
    let intr = open_hid(&mut bt, &st);
    assert_eq!(bt.links(), [Link { handle: KBD_HANDLE, addr: KBD, encrypted: false }]);
    assert_eq!(host_cid_of(&st, intr), 0, "no channel opens on an unencrypted link");
    assert!(bt.l2cap.channels().iter().all(|c| matches!(c.state, ChannelState::Held { .. })));

    let last_cmd = |st: &Rc<RefCell<State>>| st.borrow().commands.last().cloned().unwrap();
    let ask = |bt: &mut BtController<UsbHciTransport<MockBt>>, code: u8, params: &[u8]| {
        st.borrow_mut().event(code, params);
        settle(bt, &st);
        last_cmd(&st)
    };
    let conf = [&KBD[..], &[0x40, 0xE2, 0x01, 0x00]].concat();
    assert_eq!(ask(&mut bt, hci::EVT_IO_CAPABILITY_REQUEST, &KBD), (HCI_IO_CAPABILITY_REQUEST_NEGATIVE_REPLY, [&KBD[..], &[ERR_PAIRING_NOT_ALLOWED]].concat()));
    assert_eq!(ask(&mut bt, hci::EVT_USER_CONFIRMATION_REQUEST, &conf), (HCI_USER_CONFIRMATION_REQUEST_NEGATIVE_REPLY, KBD.to_vec()));
    assert_eq!(ask(&mut bt, hci::EVT_PIN_CODE_REQUEST, &KBD), (HCI_PIN_CODE_REQUEST_NEGATIVE_REPLY, KBD.to_vec()), "legacy PIN pairing is refused");
    assert_eq!(ask(&mut bt, hci::EVT_LINK_KEY_REQUEST, &KBD), (HCI_LINK_KEY_REQUEST_NEGATIVE_REPLY, KBD.to_vec()));

    bt.allow_pairing(true).unwrap();
    assert_eq!(last_cmd(&st), (HCI_WRITE_SCAN_ENABLE, vec![0x03]), "discoverable while pairing");
    assert_eq!(ask(&mut bt, hci::EVT_IO_CAPABILITY_REQUEST, &KBD), (HCI_IO_CAPABILITY_REQUEST_REPLY, [&KBD[..], &[0x03, 0x00, 0x04]].concat()));
    assert_eq!(ask(&mut bt, hci::EVT_USER_CONFIRMATION_REQUEST, &conf).0, HCI_USER_CONFIRMATION_REQUEST_REPLY);
    let lk = [0x5Au8; 16];
    st.borrow_mut().event(hci::EVT_LINK_KEY_NOTIFICATION, &[&KBD[..], &lk, &[0x04]].concat());
    settle(&mut bt, &st);
    assert_eq!(bt.link_keys(), [(KBD, lk)], "the new link key, for the OS to keep");
    assert_eq!(ask(&mut bt, hci::EVT_LINK_KEY_REQUEST, &KBD), (HCI_LINK_KEY_REQUEST_REPLY, [&KBD[..], &lk].concat()), "a known device reconnects");
    st.borrow_mut().event(hci::EVT_ENCRYPTION_CHANGE, &[0, KBD_HANDLE as u8, 0, 1]);
    settle(&mut bt, &st);
    assert_eq!(hid_report(&mut bt, &st, intr, &[0xA1, 1, 0, 0, 0x04, 0, 0, 0, 0, 0]), [key(30, 1), syn()], "typing once encrypted");

    // A link that fails to authenticate or encrypt is closed; the controller goes on.
    let closed = (HCI_DISCONNECT, vec![KBD_HANDLE as u8, 0, ERR_AUTHENTICATION_FAILURE]);
    assert_eq!(ask(&mut bt, hci::EVT_AUTHENTICATION_COMPLETE, &[0x05, KBD_HANDLE as u8, 0]), closed);
    st.borrow_mut().commands.clear();
    assert_eq!(ask(&mut bt, hci::EVT_ENCRYPTION_CHANGE, &[0x06, KBD_HANDLE as u8, 0, 0]), closed);
    let mut released = Vec::new();
    bt.release_input(&mut |e| released.push(e));
    assert_eq!(released, [key(30, 0), syn()], "a controller that is given up holds no key");
}

#[test]
fn sbc_encoder_configs_lengths_extremes_and_corruption() {
    for bad in [SbcConfig { subbands: 4, ..SbcConfig::HIGH_QUALITY_48K }, SbcConfig { blocks: 8, ..SbcConfig::HIGH_QUALITY_48K }, SbcConfig { bitpool: 1, ..SbcConfig::HIGH_QUALITY_48K }, SbcConfig { bitpool: 251, ..SbcConfig::HIGH_QUALITY_48K }, SbcConfig { sample_rate_hz: 22_050, ..SbcConfig::HIGH_QUALITY_48K }] {
        assert_eq!(SbcEncoder::new(bad).err(), Some(BtError::Unsupported), "{bad:?}");
    }
    let lens = |cfg: SbcConfig| SbcEncoder::new(cfg).unwrap().frame_bytes();
    assert_eq!(lens(SbcConfig::HIGH_QUALITY_48K), 119);
    assert_eq!(lens(SbcConfig { joint_stereo: false, ..SbcConfig::HIGH_QUALITY_48K }), 118);
    assert_eq!(lens(SbcConfig { sample_rate_hz: 44_100, bitpool: 35, ..SbcConfig::HIGH_QUALITY_48K }), 83);
    assert_eq!(choose_sbc([0x2F, 0xFF, 2, 40]).map(|c| (c.0.sample_rate_hz, c.0.bitpool, c.1)), Some((44_100, 40, [0x21, 0x15, 2, 40])), "44.1 kHz sink, bitpool capped by its maximum");
    assert_eq!(choose_sbc([0x1F, 0xEF, 2, 53]), None, "a sink without 16 blocks cannot take this encoder");

    for joint in [true, false] {
        let mut enc = SbcEncoder::new(SbcConfig { joint_stereo: joint, ..SbcConfig::HIGH_QUALITY_48K }).unwrap();
        let mut out = vec![0u8; enc.frame_bytes()];
        assert_eq!(enc.encode_frame(&[0; 256], &mut out[..10]), Err(BtError::BufferTooSmall));
        enc.encode_frame(&[0; 256], &mut out).unwrap();
        let silent = sbc_parse_frame(&out).unwrap();
        assert!(silent.scale_factors.iter().flatten().all(|&s| s == 0), "silence has zero scale factors");
        assert!(silent.samples.iter().flatten().flatten().all(|s| s.abs() < 1 << 12), "and decodes to below one PCM step");
        // Full-scale square waves and the most negative sample: no overflow, still valid frames.
        let square: [i16; 256] = core::array::from_fn(|i| if i / 8 % 2 == 0 { i16::MAX } else { i16::MIN });
        for _ in 0..8 {
            enc.encode_frame(&square, &mut out).unwrap();
            let f = sbc_parse_frame(&out).unwrap();
            assert!(f.scale_factors.iter().flatten().any(|&s| s >= 13), "full scale reaches the top scale factors");
        }
        let mut bad = out.clone();
        bad[5] ^= 0x10;
        assert_eq!(sbc_parse_frame(&bad), Err(BtError::BadFrame), "a flipped scale-factor bit fails the CRC");
        bad = out.clone();
        bad[0] = 0x9D;
        assert_eq!(sbc_parse_frame(&bad), Err(BtError::BadFrame), "syncword");
        assert_eq!(sbc_parse_frame(&out[..out.len() - 1]), Err(BtError::BadFrame), "truncated");
    }
}
