//! A mock BCM4388 Bluetooth PCIe function for the host tests of [`super::bcm_pcie`]: BAR0 and
//! BAR2 registers, a DART that hands out 16 KiB-aligned IOVAs over host memory, a boot ROM that
//! pulls the firmware image the host names, and firmware that serves the control ring and the
//! HCI rings exactly as the descriptors say, with a small HCI controller behind it (an Apple
//! Magic Trackpad 2 and a Magic Keyboard in range).
//!
//! The device side checks what the host must get right: every DMA access inside a live DART
//! mapping, packets within their slots, ring indices inside their rings, ACL within the
//! controller's credits; and it counts what it moved, so the tests can see ring wrap-around and
//! that nothing leaks.
#![forbid(unsafe_code)]

use super::bcm_pcie::*;
use super::bcm_pcie_regs::*;
use super::hci::*;
use super::l2cap::*;
use super::*;
use crate::firmware::FirmwareStore;
use makepad_os_core::abi::{EV_KEY, EV_REL, EV_SYN};
use makepad_os_core::apple_magic::KEY_FN;
use makepad_os_core::drv::{Clock, DmaAlloc, DmaMem, Mmio, MmioBar};
use makepad_os_core::hal::HalError;
use makepad_os_core::touchpad_gesture::{BTN_RIGHT, REL_WHEEL_HI_RES, REL_X, REL_Y};
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;
use std::string::String;
use std::vec;
use std::vec::Vec;

const KEY_DELETE: u16 = 111;
const TP: BdAddr = [0x11, 0x12, 0x13, 0x14, 0x15, 0x16];
const KB: BdAddr = [0x21, 0x22, 0x23, 0x24, 0x25, 0x26];
const TP_HANDLE: u16 = 0x0040;
const KB_HANDLE: u16 = 0x0041;
const BR_MTU: u16 = 320;
const BR_SLOTS: u16 = 8;
const LINK_KEY: [u8; 16] = [0x77; 16];
/// `bluetooth-mac-address` as the device tree stores it, most significant byte first.
const ADT_MAC: [u8; 6] = [0x3C, 0x22, 0xFB, 0x01, 0x02, 0x03];
const BOARD: &str = "apple,j773-bt";

type Shared<T> = Rc<RefCell<T>>;

/// Host memory behind the mock DART, by IOVA.
#[derive(Default)]
struct Mem {
    pages: BTreeMap<u64, Vec<u8>>,
    next: u64,
    /// Every allocation: (IOVA, bytes).
    allocs: Vec<(u64, usize)>,
    frees: usize,
    /// Hand out IOVAs 4 KiB off the 16 KiB grid.
    misalign: bool,
}

impl Mem {
    fn at(&mut self, iova: u64, len: usize) -> &mut [u8] {
        let (&base, page) = self.pages.range_mut(..=iova).next_back().unwrap_or_else(|| panic!("DMA to unmapped IOVA {iova:#x}"));
        let off = (iova - base) as usize;
        assert!(off + len <= page.len(), "DMA {iova:#x}+{len} runs past its mapping");
        &mut page[off..off + len]
    }
    fn read(&mut self, iova: u64, len: usize) -> Vec<u8> {
        self.at(iova, len).to_vec()
    }
    fn write(&mut self, iova: u64, data: &[u8]) {
        self.at(iova, data.len()).copy_from_slice(data)
    }
    fn r16(&mut self, iova: u64) -> u16 {
        le16(self.at(iova, 2), 0)
    }
    fn r64(&mut self, iova: u64) -> u64 {
        u64::from_le_bytes(self.at(iova, 8).try_into().unwrap())
    }
}

struct Buf {
    bus: u64,
    len: usize,
    mem: Shared<Mem>,
}

impl DmaMem for Buf {
    fn bus(&self) -> u64 {
        self.bus
    }
    fn len(&self) -> usize {
        self.len
    }
    fn read(&self, off: usize, dst: &mut [u8]) {
        dst.copy_from_slice(self.mem.borrow_mut().at(self.bus + off as u64, dst.len()))
    }
    fn write(&self, off: usize, src: &[u8]) {
        self.mem.borrow_mut().write(self.bus + off as u64, src)
    }
    fn r32(&self, off: usize) -> u32 {
        let mut b = [0; 4];
        DmaMem::read(self, off, &mut b);
        u32::from_le_bytes(b)
    }
    fn w32(&self, off: usize, v: u32) {
        DmaMem::write(self, off, &v.to_le_bytes())
    }
    fn r64(&self, off: usize) -> u64 {
        let mut b = [0; 8];
        DmaMem::read(self, off, &mut b);
        u64::from_le_bytes(b)
    }
    fn w64(&self, off: usize, v: u64) {
        DmaMem::write(self, off, &v.to_le_bytes())
    }
}

struct Dart(Shared<Mem>);

impl DmaAlloc for Dart {
    type Buf = Buf;
    fn alloc(&mut self, bytes: usize, _below_4g: bool) -> Result<Buf, HalError> {
        let mut m = self.0.borrow_mut();
        let len = bytes.next_multiple_of(DMA_PAGE);
        let bus = m.next + if m.misalign { 0x1000 } else { 0 };
        m.next += len as u64 + DMA_PAGE as u64; // an unmapped guard page between buffers
        m.pages.insert(bus, vec![0; len]);
        m.allocs.push((bus, len));
        Ok(Buf { bus, len, mem: self.0.clone() })
    }
    fn free(&mut self, buf: Buf) {
        let mut m = self.0.borrow_mut();
        assert!(m.pages.remove(&buf.bus).is_some(), "freed once");
        m.frees += 1;
    }
}

struct Tick(Cell<u64>);

impl Clock for Tick {
    fn now_ns(&self) -> u64 {
        self.0.get()
    }
    fn wait(&self, ns: u64) {
        self.0.set(self.0.get() + ns)
    }
}

#[derive(Default)]
struct Store(BTreeMap<String, Vec<u8>>);

impl FirmwareStore for Store {
    fn load_firmware(&self, path: &str) -> Option<Vec<u8>> {
        self.0.get(path).cloned()
    }
}

struct Peer {
    addr: BdAddr,
    handle: u16,
    cod: u32,
    eir: Vec<u8>,
}

struct Chan {
    handle: u16,
    psm: u16,
    peer_cid: u16,
    host_cid: u16,
}

/// The HCI controller behind the firmware, with the devices in range.
#[derive(Default)]
struct Controller {
    commands: Vec<(u16, Vec<u8>)>,
    ptb_chunks: Vec<Vec<u8>>,
    bd_addr: Option<BdAddr>,
    /// Events for the host, each with whether delivering it returns an ACL credit.
    events: VecDeque<(Vec<u8>, bool)>,
    acl_in: VecDeque<Vec<u8>>,
    peers: Vec<Peer>,
    chans: Vec<Chan>,
    next_cid: u16,
    rx: BTreeMap<u16, Vec<u8>>,
    hid_control: Vec<(u16, Vec<u8>)>,
    in_flight: u16,
    credit_violations: u32,
}

impl Controller {
    fn event(&mut self, code: u8, params: &[u8]) {
        self.events.push_back(([&[code, params.len() as u8][..], params].concat(), false));
    }
    fn complete(&mut self, opcode: u16, ret: &[u8]) {
        self.event(EVT_COMMAND_COMPLETE, &[&[1][..], &opcode.to_le_bytes(), ret].concat());
    }
    fn status(&mut self, opcode: u16) {
        self.event(EVT_COMMAND_STATUS, &[&[0, 1][..], &opcode.to_le_bytes()].concat());
    }
    fn peer(&self, f: impl Fn(&Peer) -> bool) -> (BdAddr, u16) {
        let p = self.peers.iter().find(|p| f(p)).expect("a device in range");
        (p.addr, p.handle)
    }

    fn on_command(&mut self, pkt: &[u8]) {
        assert_eq!(usize::from(pkt[2]), pkt.len() - 3, "parameter length");
        let (opcode, p) = (le16(pkt, 0), &pkt[3..]);
        self.commands.push((opcode, p.to_vec()));
        let addr = |p: &[u8]| -> BdAddr { p[..6].try_into().unwrap() };
        match opcode {
            HCI_BCM_WRITE_PTB => {
                self.ptb_chunks.push(p.to_vec());
                self.complete(opcode, &[0]);
            }
            HCI_BCM_WRITE_BD_ADDR => {
                self.bd_addr = Some(addr(p));
                self.complete(opcode, &[0]);
            }
            HCI_READ_BD_ADDR => self.complete(opcode, &[&[0][..], &self.bd_addr.unwrap_or([1, 2, 3, 4, 5, 6])].concat()),
            HCI_READ_BUFFER_SIZE => self.complete(opcode, &[&[0][..], &BR_MTU.to_le_bytes(), &[64], &BR_SLOTS.to_le_bytes(), &[8, 0]].concat()),
            HCI_INQUIRY => {
                self.status(opcode);
                let results: Vec<Vec<u8>> = self.peers.iter().map(|d| {
                    let mut r = [&[1][..], &d.addr, &[1, 0], &d.cod.to_le_bytes()[..3], &[0, 0], &[(-50i8) as u8]].concat();
                    r.extend_from_slice(&d.eir);
                    r.resize(255, 0);
                    r
                }).collect();
                results.iter().for_each(|r| self.event(EVT_EXTENDED_INQUIRY_RESULT, r));
                self.event(EVT_INQUIRY_COMPLETE, &[0]);
            }
            HCI_CREATE_CONNECTION => {
                self.status(opcode);
                let (a, h) = self.peer(|d| d.addr == addr(p));
                self.event(EVT_CONNECTION_COMPLETE, &[&[0][..], &h.to_le_bytes(), &a, &[1, 0]].concat());
            }
            HCI_AUTHENTICATION_REQUESTED => {
                self.status(opcode);
                let (a, _) = self.peer(|d| d.handle == le16(p, 0));
                self.event(EVT_LINK_KEY_REQUEST, &a);
            }
            HCI_LINK_KEY_REQUEST_NEGATIVE_REPLY => {
                self.complete(opcode, &[&[0][..], &p[..6]].concat());
                self.event(EVT_IO_CAPABILITY_REQUEST, &p[..6]);
            }
            HCI_IO_CAPABILITY_REQUEST_REPLY => {
                self.complete(opcode, &[&[0][..], &p[..6]].concat());
                self.event(EVT_USER_CONFIRMATION_REQUEST, &[&p[..6], &[0, 0, 0, 0]].concat());
            }
            HCI_USER_CONFIRMATION_REQUEST_REPLY => {
                self.complete(opcode, &[&[0][..], &p[..6]].concat());
                let (a, h) = self.peer(|d| d.addr == addr(p));
                self.event(EVT_SIMPLE_PAIRING_COMPLETE, &[&[0][..], &a].concat());
                self.event(EVT_LINK_KEY_NOTIFICATION, &[&a[..], &LINK_KEY, &[4]].concat());
                self.event(EVT_AUTHENTICATION_COMPLETE, &[&[0][..], &h.to_le_bytes()].concat());
            }
            HCI_SET_CONNECTION_ENCRYPTION => {
                self.status(opcode);
                self.event(EVT_ENCRYPTION_CHANGE, &[0, p[0], p[1], 1]);
            }
            _ => self.complete(opcode, &[0]),
        }
    }

    /// One PDU to the host as two ACL packets (a first and a continuing fragment).
    fn to_host(&mut self, handle: u16, cid: u16, payload: &[u8]) {
        let p = pdu(cid, payload);
        let split = 5.min(p.len());
        self.acl_in.push_back(acl_packet(handle, PB_FIRST_FLUSHABLE, &p[..split]));
        if split < p.len() {
            self.acl_in.push_back(acl_packet(handle, PB_CONTINUING, &p[split..]));
        }
    }

    fn signal_to_host(&mut self, handle: u16, code: u8, ident: u8, words: &[u16]) {
        let d: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        self.to_host(handle, CID_SIGNALING, &signal(code, ident, &d));
    }

    fn on_signal(&mut self, handle: u16, code: u8, ident: u8, d: &[u8]) {
        match code {
            SIG_CONNECTION_REQUEST => {
                let (psm, host_cid) = (le16(d, 0), le16(d, 2));
                self.next_cid += 1;
                let peer_cid = 0x0100 + self.next_cid;
                self.chans.push(Chan { handle, psm, peer_cid, host_cid });
                self.signal_to_host(handle, SIG_CONNECTION_RESPONSE, ident, &[peer_cid, host_cid, 0, 0]);
                let conf = [&host_cid.to_le_bytes()[..], &[0, 0, CONF_OPTION_MTU, 2, 0xA0, 0x02]].concat();
                self.to_host(handle, CID_SIGNALING, &signal(SIG_CONFIGURE_REQUEST, 0x40 + ident, &conf));
            }
            SIG_CONFIGURE_REQUEST => {
                let host_cid = self.chans.iter().find(|c| c.handle == handle && c.peer_cid == le16(d, 0)).expect("configures a channel of ours").host_cid;
                self.signal_to_host(handle, SIG_CONFIGURE_RESPONSE, ident, &[host_cid, 0, 0]);
            }
            _ => {}
        }
    }

    fn on_acl(&mut self, pkt: &[u8]) {
        let (h, frag) = parse_acl(pkt).expect("a whole ACL packet");
        assert!(frag.len() <= usize::from(BR_MTU), "fragments fit the controller's buffers");
        self.in_flight += 1;
        if self.in_flight > BR_SLOTS {
            self.credit_violations += 1;
        }
        self.events.push_back(([&[EVT_NUM_COMPLETED_PACKETS, 5, 1][..], &h.handle.to_le_bytes(), &[1, 0]].concat(), true));
        let buf = self.rx.entry(h.handle).or_default();
        if h.pb != PB_CONTINUING {
            buf.clear();
        }
        buf.extend_from_slice(frag);
        if buf.len() < 4 || buf.len() != 4 + usize::from(le16(buf, 0)) {
            return;
        }
        let whole = core::mem::take(buf);
        let (cid, payload) = (le16(&whole, 2), &whole[4..]);
        if cid == CID_SIGNALING {
            let mut at = 0;
            while at + 4 <= payload.len() {
                let len = usize::from(le16(payload, at + 2));
                self.on_signal(h.handle, payload[at], payload[at + 1], &payload[at + 4..at + 4 + len]);
                at += 4 + len;
            }
        } else if let Some(c) = self.chans.iter().find(|c| c.handle == h.handle && c.peer_cid == cid) {
            if c.psm == PSM_HID_CONTROL {
                self.hid_control.push((h.handle, payload.to_vec()));
            }
        }
    }

    /// An HID report on a device's interrupt channel.
    fn report(&mut self, handle: u16, report: &[u8]) {
        let cid = self.chans.iter().find(|c| c.handle == handle && c.psm == PSM_HID_INTERRUPT).expect("HID interrupt channel open").host_cid;
        self.to_host(handle, cid, report);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RingCfg {
    iova: u64,
    n: u16,
    entry: usize,
}

/// The chip: its registers, its firmware's view of the rings, and the controller.
#[derive(Default)]
struct Dev {
    bar0: BTreeMap<u32, u32>,
    bar2: BTreeMap<u32, u32>,
    bar0_writes: Vec<(u32, u32)>,
    /// The firmware never reports running.
    stall_boot: bool,
    /// (IOVA, image) the boot ROM pulled.
    fw: Option<(u64, Vec<u8>)>,
    states: u64,
    rings: BTreeMap<u16, RingCfg>,
    ctrl_msgs: Vec<CtrlMsg>,
    created: Vec<u16>,
    destroyed: Vec<u16>,
    /// The device's consumer index of each host-produced ring, its producer index of each
    /// completion ring.
    head: [u16; MAX_RINGS],
    cmpl_tail: [u16; MAX_RINGS],
    wraps: [u32; MAX_RINGS],
    pending: BTreeMap<u16, VecDeque<CompletionEntry>>,
    /// Packets placed in (event, ACL) receive slots.
    delivered: [u32; 2],
    hci: Controller,
}

const REGS: BcmRegMap = REGS_4378;

impl Dev {
    fn new() -> Self {
        let mut d = Self::default();
        d.bar2.insert(REGS.bar2_bootstage, BOOTSTAGE_WAIT_FW);
        d
    }

    fn write(&mut self, bar2: bool, off: u32, v: u32, mem: &mut Mem) {
        if bar2 {
            self.bar2.insert(off, v);
            return;
        }
        self.bar0.insert(off, v);
        self.bar0_writes.push((off, v));
        if off == REGS.bar0_fw_doorbell && v & FW_DOORBELL_KICK != 0 && self.bar2[&REGS.bar2_bootstage] == BOOTSTAGE_FW_DOWNLOAD {
            self.boot(mem);
        } else if off == REGS.bar0_doorbell {
            let ring = (v >> 16 & 0x7FFF) as u16;
            assert!(self.rings.contains_key(&ring), "doorbell for ring {ring}, which does not exist");
            self.pump(mem);
        }
    }

    fn r2(&self, off: u32) -> u64 {
        u64::from(*self.bar2.get(&off).unwrap_or(&0))
    }

    /// The boot ROM: pull the image the host named, read the IPC context, start the firmware.
    fn boot(&mut self, mem: &mut Mem) {
        let iova = self.r2(REGS.bar2_fw_addr_lo) | self.r2(REGS.bar2_fw_addr_hi) << 32;
        let len = self.r2(REGS.bar2_fw_size) as usize;
        assert_eq!(self.r2(REGS.bar0_rti_window_lo), 0, "BAR2 offsets are not BAR0's");
        assert_eq!((self.bar0[&REGS.bar0_rti_window_lo], self.bar0[&REGS.bar0_rti_control]), (iova as u32, RTI_ENABLE));
        self.fw = Some((iova, mem.read(iova, len)));
        let ctx = self.r2(REGS.bar2_context_addr_lo) | self.r2(REGS.bar2_context_addr_hi) << 32;
        assert_eq!((mem.r16(ctx), mem.r16(ctx + 2)), (2, CTX_SIZE as u16), "IPC context version 2, 64 bytes");
        self.states = mem.r64(ctx + 8);
        assert_eq!(self.states, self.r2(REGS.bar2_ring_state_lo) | self.r2(REGS.bar2_ring_state_hi) << 32);
        let (ctrl, cmpl) = (mem.r64(ctx + 0x10), mem.r64(ctx + 0x18));
        assert_eq!((mem.r16(ctx + 0x20), mem.r16(ctx + 0x22)), (CTRL_ENTRIES, CTRL_ENTRIES));
        assert_ne!(mem.r64(ctx + 0x28), 0, "a scratch buffer");
        self.rings.insert(RING_CTRL_TX, RingCfg { iova: ctrl, n: CTRL_ENTRIES, entry: CTRL_MSG_SIZE });
        self.rings.insert(RING_CTRL_CMPL, RingCfg { iova: cmpl, n: CTRL_ENTRIES, entry: DESC_SIZE });
        if !self.stall_boot {
            self.bar2.insert(REGS.bar2_bootstage, BOOTSTAGE_FW_RUNNING);
        }
    }

    fn state(&self, ring: u16, tail: bool) -> u64 {
        self.states + 4 * u64::from(ring) + if tail { 2 } else { 0 }
    }

    /// The next descriptor of host-produced `ring`, if the host has posted one.
    fn take(&mut self, ring: u16, mem: &mut Mem) -> Option<Vec<u8>> {
        let cfg = *self.rings.get(&ring)?;
        let tail = mem.r16(self.state(ring, true));
        assert!(tail < cfg.n, "ring {ring} tail inside the ring");
        if self.head[ring as usize] == tail {
            return None;
        }
        let at = self.head[ring as usize];
        let desc = mem.read(cfg.iova + u64::from(at) * cfg.entry as u64, cfg.entry);
        self.head[ring as usize] = (at + 1) % cfg.n;
        if self.head[ring as usize] == 0 {
            self.wraps[ring as usize] += 1;
        }
        mem.write(self.state(ring, false), &self.head[ring as usize].to_le_bytes());
        Some(desc)
    }

    /// Writes completions of `ring` while the host has left room.
    fn flush(&mut self, ring: u16, mem: &mut Mem) {
        let Some(cfg) = self.rings.get(&ring).copied() else { return };
        let q = self.pending.entry(ring).or_default();
        while let Some(e) = q.front() {
            let tail = self.cmpl_tail[ring as usize];
            if (tail + 1) % cfg.n == mem.r16(self.states + 4 * u64::from(ring)) {
                return;
            }
            mem.write(cfg.iova + u64::from(tail) * DESC_SIZE as u64, &e.encode());
            self.cmpl_tail[ring as usize] = (tail + 1) % cfg.n;
            mem.write(self.states + 4 * u64::from(ring) + 2, &self.cmpl_tail[ring as usize].to_le_bytes());
            q.pop_front();
        }
    }

    fn complete(&mut self, cmpl: u16, e: CompletionEntry) {
        self.pending.entry(cmpl).or_default().push_back(e);
    }

    /// Runs the firmware until it has nothing left to do.
    fn pump(&mut self, mem: &mut Mem) {
        while let Some(d) = self.take(RING_CTRL_TX, mem) {
            let m = CtrlMsg::decode(&d.try_into().unwrap());
            self.ctrl_msgs.push(m);
            if m.op == CTRL_OP_DESTROY_RING {
                assert!(self.rings.remove(&m.ring_id).is_some(), "destroys a live ring");
                self.destroyed.push(m.ring_id);
            } else {
                assert_eq!(m.ring_iova % DMA_PAGE as u64, 0, "ring {} on a 16 KiB page", m.ring_id);
                self.rings.insert(m.ring_id, RingCfg { iova: m.ring_iova, n: m.n_entries, entry: usize::from(m.entry_size) });
                self.created.push(m.ring_id);
            }
            self.complete(RING_CTRL_CMPL, CompletionEntry { msg_id: m.tag, ring_id: RING_CTRL_TX, len: 0, status: 0, flags: 0 });
        }
        for (tx, cmpl) in [(RING_HCI_CMD_TX, RING_HCI_CMD_CMPL), (RING_ACL_TX, RING_ACL_TX_CMPL)] {
            while let Some(d) = self.take(tx, mem) {
                let (msg_id, len, iova) = (le16(&d, 0), u32::from_le_bytes(d[4..8].try_into().unwrap()), u64::from_le_bytes(d[8..16].try_into().unwrap()));
                let pkt = mem.read(iova, len as usize);
                if tx == RING_ACL_TX { self.hci.on_acl(&pkt) } else { self.hci.on_command(&pkt) }
                self.complete(cmpl, CompletionEntry { msg_id, ring_id: tx, len, status: 0, flags: 0 });
            }
        }
        for ring in [RING_CTRL_CMPL, RING_HCI_CMD_CMPL, RING_ACL_TX_CMPL] {
            self.flush(ring, mem);
        }
        for (rx, cmpl, acl) in [(RING_HCI_EVT_RX, RING_HCI_EVT_CMPL, false), (RING_ACL_RX, RING_ACL_RX_CMPL, true)] {
            while !(if acl { self.hci.acl_in.is_empty() } else { self.hci.events.is_empty() }) {
                let (Some(c), true) = (self.rings.get(&cmpl).copied(), self.rings.contains_key(&rx)) else { break };
                let full = (self.cmpl_tail[cmpl as usize] + 1) % c.n == mem.r16(self.state(cmpl, false));
                if full || !self.pending.get(&cmpl).is_none_or(|q| q.is_empty()) {
                    break;
                }
                let Some(d) = self.take(rx, mem) else { break };
                let (msg_id, cap, iova) = (le16(&d, 0), u32::from_le_bytes(d[4..8].try_into().unwrap()) as usize, u64::from_le_bytes(d[8..16].try_into().unwrap()));
                let pkt = if acl {
                    self.hci.acl_in.pop_front().unwrap()
                } else {
                    let (e, credit) = self.hci.events.pop_front().unwrap();
                    self.hci.in_flight -= u16::from(credit);
                    e
                };
                assert!(pkt.len() <= cap, "a {}-byte packet in a {cap}-byte slot", pkt.len());
                mem.write(iova, &pkt);
                self.complete(cmpl, CompletionEntry { msg_id, ring_id: rx, len: pkt.len() as u32, status: 0, flags: 0 });
                self.flush(cmpl, mem);
                self.delivered[usize::from(acl)] += 1;
            }
        }
    }

    /// Nothing waits on the device side, and the host has taken every completion.
    fn idle(&self, mem: &mut Mem) -> bool {
        let taken = |ring: u16, mem: &mut Mem| !self.rings.contains_key(&ring) || mem.r16(self.state(ring, false)) == self.cmpl_tail[ring as usize];
        self.hci.events.is_empty() && self.hci.acl_in.is_empty() && taken(RING_HCI_EVT_CMPL, mem) && taken(RING_ACL_RX_CMPL, mem)
    }
}

struct Bar {
    dev: Shared<Dev>,
    mem: Shared<Mem>,
    two: bool,
}

impl Mmio for Bar {
    fn r8(&self, _: u32) -> u8 {
        unreachable!("32-bit registers only")
    }
    fn r16(&self, _: u32) -> u16 {
        unreachable!("32-bit registers only")
    }
    fn r32(&self, off: u32) -> u32 {
        let d = self.dev.borrow();
        *if self.two { &d.bar2 } else { &d.bar0 }.get(&off).unwrap_or(&0)
    }
    fn w8(&self, _: u32, _: u8) {
        unreachable!("32-bit registers only")
    }
    fn w16(&self, _: u32, _: u16) {
        unreachable!("32-bit registers only")
    }
    fn w32(&self, off: u32, v: u32) {
        self.dev.borrow_mut().write(self.two, off, v, &mut self.mem.borrow_mut())
    }
}

type Transport = BcmPcieTransport<Bar, Bar, Dart, Tick>;

struct Rig {
    dev: Shared<Dev>,
    mem: Shared<Mem>,
}

impl Rig {
    fn new() -> Self {
        let mem = Rc::new(RefCell::new(Mem { next: 0x1_0000_0000, ..Mem::default() }));
        Self { dev: Rc::new(RefCell::new(Dev::new())), mem }
    }

    fn boot(&self, store: &Store) -> Result<Transport, TransportError> {
        let id = match_bcm_bt_pci(0x14E4, 0x5F72).unwrap();
        let bar = |two| Bar { dev: self.dev.clone(), mem: self.mem.clone(), two };
        let (bar0, bar2) = (MmioBar::new(bar(false), id.regs.bar0_len()), MmioBar::new(bar(true), id.regs.bar2_len()));
        let mut addr = ADT_MAC;
        addr.reverse();
        let cfg = BcmBootConfig { board_type: Some(BOARD), bd_addr: Some(addr) };
        BcmPcieTransport::boot(id, bar0, bar2, Dart(self.mem.clone()), Tick(Cell::new(0)), store, cfg)
    }

    fn live_dma(&self) -> usize {
        self.mem.borrow().pages.len()
    }

    fn bar0(&self, off: u32) -> u32 {
        self.dev.borrow().bar0.get(&off).copied().unwrap_or(0)
    }
}

/// Firmware files: a generic and a board image (distinct bytes), and the board's calibration.
fn store(bin: bool, ptb: bool) -> Store {
    let mut s = Store::default();
    if bin {
        s.0.insert("/firmware/brcm/brcmbt4388c1.bin".into(), vec![0x47; 1000]);
        s.0.insert(std::format!("/firmware/brcm/brcmbt4388c1-{BOARD}.bin"), (0..20_000u32).map(|i| (i * 7) as u8).collect());
    }
    if ptb {
        let mut f = Vec::new();
        for tag in 0..6u16 {
            f.extend_from_slice(&tag.to_le_bytes());
            f.extend_from_slice(&96u16.to_le_bytes());
            f.extend((0..96).map(|i| (i as u16 + tag) as u8));
        }
        s.0.insert(std::format!("/firmware/brcm/brcmbt4388c1-{BOARD}.ptb"), f);
    }
    s
}

/// Every source file the driver ships (tests cut off) passes the driver manager's safe-Rust gate.
fn check_shipped_sources() {
    use makepad_os_core::driver::{parse_driver_manifest, verify_driver_safety, DriverExecutionMode, SandboxPolicy};
    let manifest = parse_driver_manifest(include_str!("../../driver.toml"), "/drivers/wireless").unwrap();
    let files = [
        ("src/lib.rs", include_str!("../lib.rs")),
        ("src/firmware.rs", include_str!("../firmware.rs")),
        ("src/bt/mod.rs", include_str!("mod.rs")),
        ("src/bt/a2dp_sbc.rs", include_str!("a2dp_sbc.rs")),
        ("src/bt/bcm_pcie.rs", include_str!("bcm_pcie.rs")),
        ("src/bt/bcm_pcie_regs.rs", include_str!("bcm_pcie_regs.rs")),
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
    assert!(shipped.iter().all(|(_, src)| core::str::from_utf8(src).unwrap().contains("#![forbid(unsafe_code)]")), "every file forbids unsafe");
    assert_eq!(verify_driver_safety(SandboxPolicy::EnforceSafe, &manifest, &shipped), Ok(DriverExecutionMode::SandboxedSafe));
}

#[test]
fn bcm_pcie_fw_boot_control_rings_ptb_bdaddr_and_quiesce_zero_dma_leak() {
    check_shipped_sources();

    // No firmware, or no calibration: refused before any register or DMA buffer is touched.
    for (s, want) in [(store(false, true), TransportError::FirmwareMissing("/firmware/brcm/brcmbt4388c1.bin")), (store(true, false), TransportError::CalibrationMissing("/firmware/brcm/brcmbt4388c1.ptb"))] {
        let rig = Rig::new();
        assert_eq!(rig.boot(&s).err(), Some(want));
        assert!(rig.mem.borrow().allocs.is_empty() && rig.dev.borrow().bar0_writes.is_empty(), "nothing touched");
    }
    // A DART off the 16 KiB grid, and firmware that never starts: every buffer goes back.
    for (misalign, stall, want) in [(true, false, TransportError::HardwareFault(FAULT_DMA)), (false, true, TransportError::Timeout)] {
        let rig = Rig::new();
        (rig.mem.borrow_mut().misalign, rig.dev.borrow_mut().stall_boot) = (misalign, stall);
        assert_eq!(rig.boot(&store(true, true)).err(), Some(want));
        let m = rig.mem.borrow();
        assert!(!m.allocs.is_empty() && m.pages.is_empty() && m.frees == m.allocs.len(), "{want:?}: 0 of {} buffers leaked", m.allocs.len());
        assert_eq!((rig.bar0(REGS.bar0_sleep_control), rig.dev.borrow().bar2[&REGS.bar2_bootstage]), (SLEEP_ASLEEP, BOOTSTAGE_IDLE), "{want:?}: asleep");
    }

    let (rig, s) = (Rig::new(), store(true, true));
    let mut t = rig.boot(&s).unwrap();
    {
        let (m, d) = (rig.mem.borrow(), rig.dev.borrow());
        assert!(m.allocs.iter().all(|&(iova, len)| iova % DMA_PAGE as u64 == 0 && len % DMA_PAGE == 0), "16 KiB DART pages: {:x?}", m.allocs);
        assert_eq!(m.allocs.len(), 17, "the firmware image and the 16 IPC buffers");
        assert_eq!(m.allocs.iter().map(|a| a.1).sum::<usize>(), 2 * DMA_PAGE + 25 * DMA_PAGE, "a 20 kB image, 400 KiB of IPC");
        let (fw_iova, image) = d.fw.clone().expect("the boot ROM pulled the firmware");
        assert_eq!((fw_iova, image), (m.allocs[0].0, s.0[&std::format!("/firmware/brcm/brcmbt4388c1-{BOARD}.bin")].clone()), "the board's image, at the IOVA BAR2 names");
        assert_eq!(d.bar2[&REGS.bar2_bootstage], BOOTSTAGE_FW_RUNNING);
        assert_eq!(d.bar0[&REGS.bar0_int_mask], INT_MASK_RINGS);
        assert_eq!(d.created, HCI_RINGS, "the eight HCI rings, completion rings first");
        let ops: Vec<(u8, u16, u16, u16)> = d.ctrl_msgs.iter().map(|m| (m.op, m.ring_id, m.cmpl_ring_id, m.n_entries)).collect();
        assert_eq!(ops[..4], [(CTRL_OP_CREATE_CMPL_RING, 3, 3, 32), (CTRL_OP_CREATE_CMPL_RING, 5, 5, 64), (CTRL_OP_CREATE_CMPL_RING, 7, 7, 64), (CTRL_OP_CREATE_CMPL_RING, 9, 9, 64)]);
        assert_eq!(ops[4..], [(CTRL_OP_CREATE_TX_RING, 2, 3, 32), (CTRL_OP_CREATE_RX_RING, 4, 5, 64), (CTRL_OP_CREATE_TX_RING, 6, 7, 64), (CTRL_OP_CREATE_RX_RING, 8, 9, 64)]);
        assert_eq!(d.ctrl_msgs.iter().map(|m| m.payload_mtu).collect::<Vec<_>>(), [0, 0, 0, 0, 288, 288, 1088, 1088]);

        // HCI_Reset, every calibration chunk, then the device tree's address.
        let ptb = &s.0[&std::format!("/firmware/brcm/brcmbt4388c1-{BOARD}.ptb")];
        let ops: Vec<u16> = d.hci.commands.iter().map(|c| c.0).collect();
        assert_eq!(ops, [&[HCI_RESET][..], &[HCI_BCM_WRITE_PTB; 3], &[HCI_BCM_WRITE_BD_ADDR]].concat(), "600 bytes in 240-byte chunks");
        assert!(d.hci.ptb_chunks.iter().all(|c| c.len() <= PTB_CHUNK_MAX) && d.hci.ptb_chunks.concat() == *ptb);
        assert_eq!(d.hci.bd_addr, Some([0x03, 0x02, 0x01, 0xFB, 0x22, 0x3C]), "the ADT address, least significant byte first");
    }
    assert_eq!(t.preferred_bd_addr(), rig.dev.borrow().hci.bd_addr);
    assert_eq!(t.in_flight(), [0, 0, 63, 63], "commands completed; every receive slot posted");
    assert_eq!(t.created_rings(), HCI_RINGS.iter().fold(0, |m, &r| m | 1 << r));
    assert_eq!((t.stats.cmds_sent, t.stats.events_received, t.stats.bad_completions), (5, 5, 0));

    // Quiesce: interrupts off, rings destroyed, asleep, and only then every buffer freed.
    t.quiesce();
    {
        let (m, d) = (rig.mem.borrow(), rig.dev.borrow());
        let mut destroyed = d.destroyed.clone();
        destroyed.reverse();
        assert_eq!(destroyed, HCI_RINGS, "every HCI ring destroyed, transfer rings first");
        assert_eq!(d.rings.keys().copied().collect::<Vec<_>>(), [RING_CTRL_TX, RING_CTRL_CMPL]);
        assert_eq!((d.bar0[&REGS.bar0_int_mask], d.bar0[&REGS.bar0_sleep_control], d.bar0[&REGS.bar0_rti_control]), (0, SLEEP_ASLEEP, 0));
        assert_eq!((d.bar2[&REGS.bar2_bootstage], d.bar2[&REGS.bar2_context_addr_lo], d.bar2[&REGS.bar2_fw_addr_lo]), (BOOTSTAGE_IDLE, 0, 0));
        let mask_off = d.bar0_writes.iter().position(|&w| w == (REGS.bar0_int_mask, 0)).unwrap();
        assert!(d.bar0_writes[mask_off..].iter().all(|w| w.0 != REGS.bar0_int_mask || w.1 == 0), "masked before the rings go");
        assert_eq!((m.pages.len(), m.frees), (0, 17), "100% of the DMA buffers returned");
    }
    assert_eq!(t.send_cmd(&[0x03, 0x0C, 0x00]), Err(TransportError::NotReady), "a quiesced transport sends nothing");
    drop(t);
    assert_eq!(rig.mem.borrow().frees, 17, "Drop after quiesce frees nothing twice");
}

fn key(code: u16, v: i32) -> VirtioInputEvent {
    VirtioInputEvent::new(EV_KEY, code, v)
}

/// A touching 9-byte Magic Trackpad contact (the inverse of `MagicContact::decode`).
fn contact(id: u8, x: i16, y: i16) -> [u8; 9] {
    let (rx, ry) = ((x as u16) & 0x1fff, (y.wrapping_neg() as u16) & 0x1fff);
    let b1 = ((rx >> 8) as u8 & 0x1f) | ((ry as u8 & 7) << 5);
    [rx as u8, b1, (ry >> 3) as u8, ((ry >> 11) as u8 & 3) | 0x80, 30, 15, 20, 60, id | 0x80]
}

/// A Magic Trackpad `0x31` report over HIDP: the click bit and the fingers down.
fn touch(clicked: bool, fingers: &[(i16, i16)]) -> Vec<u8> {
    let mut r = vec![hid::HIDP_DATA_INPUT, 0x31, u8::from(clicked), 0, 0];
    for (i, &(x, y)) in fingers.iter().enumerate() {
        r.extend_from_slice(&contact(i as u8 + 1, x, y));
    }
    r
}

#[test]
fn bcm_pcie_full_bt_controller_magic_trackpad_and_keyboard_end_to_end() {
    let rig = Rig::new();
    let eir = |name: &[u8], pid: u16| [&[name.len() as u8 + 1, sdp::EIR_NAME_COMPLETE][..], name, &[9, sdp::EIR_DEVICE_ID, 1, 0, 0x4C, 0], &pid.to_le_bytes(), &[0x60, 0x01]].concat();
    rig.dev.borrow_mut().hci.peers = vec![
        Peer { addr: TP, handle: TP_HANDLE, cod: 0x002594, eir: eir(b"Magic Trackpad", 0x0265) },
        Peer { addr: KB, handle: KB_HANDLE, cod: 0x002540, eir: eir(b"Magic Keyboard", 0x0321) },
    ];
    let mut bt = BtController::init(rig.boot(&store(true, true)).unwrap()).unwrap();
    assert_eq!(bt.bd_addr(), [0x03, 0x02, 0x01, 0xFB, 0x22, 0x3C], "the controller answers with the ADT address");
    let mut now = 0u32;
    let mut settle = |bt: &mut BtController<Transport>| {
        let mut out = Vec::new();
        for _ in 0..64 {
            now += 8;
            bt.poll_at(now, &mut |e| out.push(e)).unwrap();
            if rig.dev.borrow().idle(&mut rig.mem.borrow_mut()) {
                return out;
            }
        }
        panic!("the exchange did not settle");
    };

    // Find both, pair and connect both: two encrypted Classic links up at once.
    bt.start_inquiry(8).unwrap();
    settle(&mut bt);
    bt.pair_hid(TP).unwrap();
    settle(&mut bt);
    bt.pair_hid(KB).unwrap();
    settle(&mut bt);
    assert_eq!(bt.links(), [Link { handle: TP_HANDLE, addr: TP, encrypted: true }, Link { handle: KB_HANDLE, addr: KB, encrypted: true }]);
    let mut ready = Vec::new();
    bt.drain_ui_events(&mut |e| if let BtUiEvent::HidReady { addr, identity } = e { ready.push((addr, identity.map(|i| i.product_id))) });
    assert_eq!(ready, [(TP, Some(0x0265)), (KB, Some(0x0321))]);
    assert_eq!(rig.dev.borrow().hci.hid_control, [(TP_HANDLE, vec![0x71]), (TP_HANDLE, vec![0x53, 0xF1, 0x02, 0x01]), (KB_HANDLE, vec![0x71])], "report protocol; multitouch on for the trackpad");

    // The trackpad: one finger moves, two fingers scroll, a two-finger click is a right click.
    let mut input = Vec::new();
    let mut send = |bt: &mut BtController<Transport>, handle, report: &[u8]| {
        // The device sends on its own: its firmware fills receive slots without a doorbell.
        let mut d = rig.dev.borrow_mut();
        d.hci.report(handle, report);
        d.pump(&mut rig.mem.borrow_mut());
        drop(d);
        settle(bt)
    };
    for i in 0..40 {
        input.extend(send(&mut bt, TP_HANDLE, &touch(false, &[(i * 60, i * 40)])));
    }
    input.extend(send(&mut bt, TP_HANDLE, &touch(false, &[])));
    for i in 0..30 {
        input.extend(send(&mut bt, TP_HANDLE, &touch(false, &[(0, i * 30), (500, i * 30)])));
    }
    for report in [touch(true, &[(0, 900), (500, 900)]), touch(false, &[(0, 900), (500, 900)]), touch(false, &[])] {
        input.extend(send(&mut bt, TP_HANDLE, &report));
    }
    let sum = |code| input.iter().filter(|e| e.event_type == EV_REL && e.code == code).map(|e| e.value).sum::<i32>();
    assert!(sum(REL_X) > 0 && sum(REL_Y) != 0, "the pointer moved: {input:?}");
    assert!(sum(REL_WHEEL_HI_RES) != 0, "two fingers scrolled");
    let right: Vec<i32> = input.iter().filter(|e| e.event_type == EV_KEY && e.code == BTN_RIGHT).map(|e| e.value).collect();
    assert_eq!(right, [1, 0], "a two-finger click, pressed and released");

    // The keyboard on its own link: Fn + Backspace is Forward Delete.
    let typed = send(&mut bt, KB_HANDLE, &[hid::HIDP_DATA_INPUT, 0x01, 0, 0, 0x2A, 0, 0, 0, 0, 0, 0x02]);
    assert_eq!(typed, [key(KEY_DELETE, 1), key(KEY_FN, 1), VirtioInputEvent::new(EV_SYN, 0, 0)]);

    // Well over 128 ACL packets through the 64-slot rings: slots reused, none lost, no credit
    // overrun, every slot back where it started.
    let t = bt.transport();
    {
        let d = rig.dev.borrow();
        assert!(d.delivered[1] > 128 && d.wraps[RING_ACL_RX as usize] >= 2, "{} ACL packets, {} wraps", d.delivered[1], d.wraps[RING_ACL_RX as usize]);
        assert_eq!((t.stats.acl_received, t.stats.events_received), (d.delivered[1], d.delivered[0]));
        assert_eq!((d.hci.credit_violations, d.hci.in_flight), (0, 0), "ACL within the controller's credits, all returned");
    }
    assert_eq!((t.in_flight(), t.stats.bad_completions, t.stats.rx_errors), ([0, 0, 63, 63], 0, 0));
    drop(bt);
    assert_eq!(rig.live_dma(), 0, "dropping the controller quiesces the transport and frees its DMA");
}
