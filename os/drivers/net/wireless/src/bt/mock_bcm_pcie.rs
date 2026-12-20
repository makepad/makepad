//! A mock BCM4388C2 Bluetooth PCIe function for the host tests of [`super::bcm_pcie`]:
//! models the exact `docs/hw-specs/apple-m4-bcm4388-bt.md` hardware interface (BAR0 OTP at `0x415c`,
//! `+0x200000`-shifted BAR2 bootstage/RTI registers, `0x68`-byte Converged IPC Context, `0x3C`-byte
//! RingState, `0x34`-byte Control messages, shared Completion rings 1 & 2, inline HCI EVT footers,
//! mapped `d2h_buffers_only` ACL RX buffers, and `SLEEP_AWAKE` before H2D doorbells).
#![forbid(unsafe_code)]

use super::bcm_pcie::*;
use super::bcm_pcie_regs::*;
use super::hci::*;
use super::l2cap::*;
use super::*;
use crate::firmware::FirmwareStore;
use makepad_os_core::abi::{EV_KEY, EV_REL, EV_SYN};
use makepad_os_apple_core::apple_magic::KEY_FN;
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
/// ADT `/arm-io/bluetooth/local-mac-address` (big-endian network order).
const ADT_MAC: [u8; 6] = [0x3C, 0x22, 0xFB, 0x01, 0x02, 0x03];
const BOARD: &str = "sakhalin";
const MOCK_DART_VM_BASE: u64 = 0x100_0010_0000;
const MOCK_DART_VM_SIZE: u64 = 0x3FE0_0000;

type Shared<T> = Rc<RefCell<T>>;

/// Host memory behind the mock M4 `dart-apcie0` (64-bit `0x100_0010_0000` IOVA window).
#[derive(Default)]
struct Mem {
    pages: BTreeMap<u64, Vec<u8>>,
    next: u64,
    allocs: Vec<(u64, usize)>,
    frees: usize,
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
    fn r32(&mut self, iova: u64) -> u32 {
        u32::from_le_bytes(self.at(iova, 4).try_into().unwrap())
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
        m.next += len as u64 + DMA_PAGE as u64;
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

#[derive(Default)]
struct Controller {
    commands: Vec<(u16, Vec<u8>)>,
    ptb_chunks: Vec<Vec<u8>>,
    bd_addr: Option<BdAddr>,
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
            HCI_RESET => {
                // Broadcom placeholder after HCI_Reset; BD_ADDR must be programmed AFTER reset!
                self.bd_addr = Some([0x93, 0x76, 0x00, 0x00, 0x88, 0x43]);
                self.complete(opcode, &[0]);
            }
            HCI_BCM_WRITE_PTB => {
                assert_eq!(p.len(), PTB_CMD_PARAM_LEN, "0xFE0D payload is fixed 0xd1 bytes");
                self.ptb_chunks.push(p.to_vec());
                self.complete(opcode, &[0]);
            }
            HCI_BCM_WRITE_BD_ADDR => {
                self.bd_addr = Some(addr(p));
                self.complete(opcode, &[0]);
            }
            HCI_READ_BD_ADDR => self.complete(opcode, &[&[0][..], &self.bd_addr.unwrap_or([0x93, 0x76, 0x00, 0x00, 0x88, 0x43])].concat()),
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
                self.to_host(h.handle, c.host_cid, &[0x00]); // HANDSHAKE success
            }
        }
    }

    fn report(&mut self, handle: u16, report: &[u8]) {
        let cid = self.chans.iter().find(|c| c.handle == handle && c.psm == PSM_HID_INTERRUPT).expect("HID interrupt channel open").host_cid;
        self.to_host(handle, cid, report);
    }
}

#[derive(Clone, Copy, Debug)]
struct CompRingState {
    iova: u64,
    n: u16,
    footer_bytes: usize,
    head: u16,
}

#[derive(Clone, Copy, Debug)]
struct XferRingState {
    iova: u64,
    n: u16,
    footer_bytes: usize,
    tail: u16,
}

struct Dev {
    bar0: BTreeMap<u32, u32>,
    bar2: BTreeMap<u32, u32>,
    otp: [u8; BAR0_OTP_LEN],
    bar0_writes: Vec<(u32, u32)>,
    stall_boot: bool,
    fw: Option<(u64, Vec<u8>)>,
    win_base: u64,
    win_size: u64,
    comp_heads_addr: u64,
    comp_tails_addr: u64,
    xfer_heads_addr: u64,
    xfer_tails_addr: u64,
    comp_rings: BTreeMap<u16, CompRingState>,
    xfer_rings: BTreeMap<u16, XferRingState>,
    created_comp: Vec<u16>,
    created_xfer: Vec<u16>,
    destroyed_comp: Vec<u16>,
    destroyed_xfer: Vec<u16>,
    wraps: [u32; N_XFER_RINGS],
    delivered: [u32; 2],
    hci: Controller,
}

const REGS: BcmRegMap = REGS_4388;

impl Dev {
    fn new() -> Self {
        let mut otp = [0u8; BAR0_OTP_LEN];
        let payload = b"\x08\x00\x00\x00s=C2 p=1\0M=WLMT V=a m=4.9\0";
        otp[0] = 0x15;
        otp[1] = payload.len() as u8;
        otp[2..2 + payload.len()].copy_from_slice(payload);
        let mut bar2 = BTreeMap::new();
        bar2.insert(REGS.bar2_bootstage, BOOTSTAGE_IDLE);
        bar2.insert(REGS.bar2_rti_status, RTI_STATUS_IDLE);
        Self {
            bar0: BTreeMap::new(),
            bar2,
            otp,
            bar0_writes: Vec::new(),
            stall_boot: false,
            fw: None,
            win_base: 0,
            win_size: 0,
            comp_heads_addr: 0,
            comp_tails_addr: 0,
            xfer_heads_addr: 0,
            xfer_tails_addr: 0,
            comp_rings: BTreeMap::new(),
            xfer_rings: BTreeMap::new(),
            created_comp: Vec::new(),
            created_xfer: Vec::new(),
            destroyed_comp: Vec::new(),
            destroyed_xfer: Vec::new(),
            wraps: [0; N_XFER_RINGS],
            delivered: [0; 2],
            hci: Controller::default(),
        }
    }

    fn r0(&self, off: u32) -> u64 {
        u64::from(*self.bar0.get(&off).unwrap_or(&0))
    }
    fn r2(&self, off: u32) -> u64 {
        u64::from(*self.bar2.get(&off).unwrap_or(&0))
    }

    fn check_in_window(&self, iova: u64, len: usize) {
        assert!(
            iova >= self.win_base && iova + len as u64 <= self.win_base + self.win_size,
            "DMA {iova:#x}+{len:#x} outside configured window [{:#x}, {:#x})",
            self.win_base,
            self.win_base + self.win_size
        );
    }

    fn write(&mut self, bar2: bool, off: u32, v: u32, mem: &mut Mem) {
        if bar2 {
            self.bar2.insert(off, v);
            return;
        }
        self.bar0.insert(off, v);
        self.bar0_writes.push((off, v));
        if off == REGS.bar0_fw_doorbell {
            assert_eq!(v, FW_DOORBELL_KICK, "BAR0_FW_DOORBELL expects 0");
            self.on_fw_doorbell(mem);
        } else if off == REGS.bar0_rti_control {
            self.on_rti_control(v, mem);
        } else if off == REGS.bar0_doorbell {
            assert_ne!(v & (1 << 5), 0, "BAR0_DOORBELL must set BIT(5)");
            let db = ((v >> 8) & 0xFF) as u8;
            if matches!(db, DB_CTRL | DB_HCI_CMD | DB_ACL_TX) {
                assert_eq!(self.bar0.get(&REGS.bar0_sleep_control).copied(), Some(SLEEP_AWAKE), "SLEEP_AWAKE (2) required before H2D doorbell");
            }
            self.pump(mem);
        }
    }

    fn on_fw_doorbell(&mut self, mem: &mut Mem) {
        self.win_base = self.r0(REGS.bar0_host_window_lo) | (self.r0(REGS.bar0_host_window_hi) << 32);
        self.win_size = self.r0(REGS.bar0_host_window_size);
        let fw_iova = self.r2(REGS.bar2_fw_addr_lo) | (self.r2(REGS.bar2_fw_addr_hi) << 32);
        let fw_len = self.r2(REGS.bar2_fw_size) as usize;
        self.check_in_window(fw_iova, fw_len);
        self.fw = Some((fw_iova, mem.read(fw_iova, fw_len)));
        if !self.stall_boot {
            self.bar2.insert(REGS.bar2_bootstage, BOOTSTAGE_RUNNING);
        }
    }

    fn on_rti_control(&mut self, cmd: u32, mem: &mut Mem) {
        match cmd {
            RTI_CTRL_STAGE1 => {
                assert_eq!(self.bar2[&REGS.bar2_bootstage], BOOTSTAGE_RUNNING);
                self.bar2.insert(REGS.bar2_rti_status, RTI_STATUS_WINDOW_READY);
            }
            RTI_CTRL_STAGE2 => {
                assert_eq!(self.bar2[&REGS.bar2_rti_status], RTI_STATUS_WINDOW_READY);
                self.win_base = self.r2(REGS.bar2_rti_window_lo) | (self.r2(REGS.bar2_rti_window_hi) << 32);
                self.win_size = self.r2(REGS.bar2_rti_window_size);
                let ctx = self.r2(REGS.bar2_context_addr_lo) | (self.r2(REGS.bar2_context_addr_hi) << 32);
                self.check_in_window(ctx, CTX_SIZE);
                assert_eq!((mem.r16(ctx), mem.r16(ctx + 2)), (CTX_VERSION, CTX_SIZE as u16));
                assert_eq!(mem.r32(ctx + 4), CTX_ENABLED_CAPS);
                let periph = mem.r64(ctx + 0x08);
                self.check_in_window(periph, PERIPH_INFO_SIZE);
                self.comp_heads_addr = mem.r64(ctx + 0x10);
                self.xfer_tails_addr = mem.r64(ctx + 0x18);
                self.comp_tails_addr = mem.r64(ctx + 0x20);
                self.xfer_heads_addr = mem.r64(ctx + 0x28);
                assert_eq!((mem.r16(ctx + 0x30), mem.r16(ctx + 0x32)), (N_COMPLETION_RINGS as u16, N_XFER_RINGS as u16));
                let comp0 = mem.r64(ctx + 0x34);
                let xfer0 = mem.r64(ctx + 0x3C);
                let xfer0_n = mem.r16(ctx + 0x44);
                let comp0_n = mem.r16(ctx + 0x46);
                assert_eq!((mem.r16(ctx + 0x48), mem.r16(ctx + 0x4A)), (0, 0xFFFF));
                assert_eq!(mem.read(ctx + 0x50, 4), [0, CTRL_FOOTER_WORDS, 0, 0]);
                self.comp_rings.insert(COMP_RING_CTRL, CompRingState { iova: comp0, n: comp0_n, footer_bytes: 0, head: 0 });
                self.xfer_rings.insert(XFER_RING_CTRL, XferRingState {
                    iova: xfer0,
                    n: xfer0_n,
                    footer_bytes: CTRL_MSG_SIZE,
                    tail: 0,
                });
                self.bar2.insert(REGS.bar2_rti_status, RTI_STATUS_ACTIVE);
            }
            _ => panic!("unexpected RTI_CONTROL {cmd}"),
        }
    }

    fn take_h2d(&mut self, ring_id: u16, mem: &mut Mem) -> Option<(u8, u16, u64, u16, Vec<u8>)> {
        let xr = *self.xfer_rings.get(&ring_id)?;
        let head = mem.r16(self.xfer_heads_addr + 2 * u64::from(ring_id));
        assert!(head < xr.n);
        if xr.tail == head {
            return None;
        }
        let at = xr.tail;
        let stride = DESC_SIZE + xr.footer_bytes;
        let entry_addr = xr.iova + u64::from(at) * stride as u64;
        let hdr_bytes: [u8; DESC_SIZE] = mem.read(entry_addr, DESC_SIZE).try_into().unwrap();
        let (flags, len, payload_iova, id) = decode_xfer_entry(&hdr_bytes);
        let data = if flags & ENTRY_FLAG_PAYLOAD_MAPPED != 0 {
            self.check_in_window(payload_iova, usize::from(len));
            mem.read(payload_iova, usize::from(len))
        } else {
            assert_ne!(flags & ENTRY_FLAG_PAYLOAD_IN_FOOTER, 0);
            mem.read(entry_addr + DESC_SIZE as u64, usize::from(len))
        };
        let next_tail = (at + 1) % xr.n;
        if next_tail == 0 {
            self.wraps[ring_id as usize] += 1;
        }
        self.xfer_rings.get_mut(&ring_id).unwrap().tail = next_tail;
        mem.write(self.xfer_tails_addr + 2 * u64::from(ring_id), &next_tail.to_le_bytes());
        Some((flags, len, payload_iova, id, data))
    }

    fn push_comp(&mut self, comp_id: u16, entry: CompletionEntry, inline: Option<&[u8]>, mem: &mut Mem) -> bool {
        let Some(cr) = self.comp_rings.get_mut(&comp_id) else { return false };
        let host_tail = mem.r16(self.comp_tails_addr + 2 * u64::from(comp_id));
        let next_head = (cr.head + 1) % cr.n;
        if next_head == host_tail {
            return false;
        }
        let stride = DESC_SIZE + cr.footer_bytes;
        let off = cr.iova + u64::from(cr.head) * stride as u64;
        mem.write(off, &entry.encode());
        if let Some(bytes) = inline {
            assert!(bytes.len() <= cr.footer_bytes);
            mem.write(off + DESC_SIZE as u64, bytes);
        }
        cr.head = next_head;
        mem.write(self.comp_heads_addr + 2 * u64::from(comp_id), &next_head.to_le_bytes());
        true
    }

    fn pump(&mut self, mem: &mut Mem) {
        // 1. Control ring 0
        while let Some((_, _, _, id, msg)) = self.take_h2d(XFER_RING_CTRL, mem) {
            assert_eq!(msg.len(), CTRL_MSG_SIZE);
            match msg[0] {
                CTRL_OP_CREATE_COMPLETION_RING => {
                    let ring_id = le16(&msg, 4);
                    assert_eq!(ring_id, le16(&msg, 6));
                    let iova = u64::from_le_bytes(msg[8..16].try_into().unwrap());
                    let n = le16(&msg, 16);
                    let footer = usize::from(msg[2]) * 4;
                    self.check_in_window(iova, usize::from(n) * (DESC_SIZE + footer));
                    self.comp_rings.insert(ring_id, CompRingState { iova, n, footer_bytes: footer, head: 0 });
                    self.created_comp.push(ring_id);
                }
                CTRL_OP_CREATE_XFER_RING => {
                    let ring_id = le16(&msg, 4);
                    assert_eq!(ring_id, le16(&msg, 6));
                    let iova = u64::from_le_bytes(msg[8..16].try_into().unwrap());
                    let n = le16(&msg, 24);
                    let comp_id = le16(&msg, 26);
                    let _doorbell = le16(&msg, 28) as u8;
                    let flags = le16(&msg, 30);
                    let footer = usize::from(msg[2]) * 4;
                    assert!(self.comp_rings.contains_key(&comp_id), "comp ring {comp_id} must exist first");
                    if flags & XFER_FLAG_VIRTUAL == 0 {
                        self.check_in_window(iova, usize::from(n) * (DESC_SIZE + footer));
                    } else {
                        assert_eq!(iova, 0);
                    }
                    self.xfer_rings.insert(ring_id, XferRingState { iova, n, footer_bytes: footer, tail: 0 });
                    self.created_xfer.push(ring_id);
                }
                CTRL_OP_DESTROY_XFER_RING => {
                    let ring_id = le16(&msg, 2);
                    assert!(self.xfer_rings.remove(&ring_id).is_some());
                    self.destroyed_xfer.push(ring_id);
                }
                CTRL_OP_DESTROY_COMPLETION_RING => {
                    let ring_id = le16(&msg, 2);
                    assert!(self.comp_rings.remove(&ring_id).is_some());
                    self.destroyed_comp.push(ring_id);
                }
                op => panic!("unknown control op {op}"),
            }
            let ok = self.push_comp(COMP_RING_CTRL, CompletionEntry { flags: 0, reserved0: 0, ring_id: XFER_RING_CTRL, msg_id: id, len: 0 }, None, mem);
            assert!(ok, "control completion ring full");
        }

        // 2. H2D HCI CMD (ring 1) and ACL TX (ring 5) -> both ACK on Completion ring 1
        while let Some((_, _, _, id, pkt)) = self.take_h2d(XFER_RING_HCI_CMD, mem) {
            self.hci.on_command(&pkt);
            let ok = self.push_comp(COMP_RING_TX_ACK, CompletionEntry { flags: 0, reserved0: 0, ring_id: XFER_RING_HCI_CMD, msg_id: id, len: pkt.len() as u32 }, None, mem);
            assert!(ok);
        }
        while let Some((_, _, _, id, pkt)) = self.take_h2d(XFER_RING_ACL_TX, mem) {
            self.hci.on_acl(&pkt);
            let ok = self.push_comp(COMP_RING_TX_ACK, CompletionEntry { flags: 0, reserved0: 0, ring_id: XFER_RING_ACL_TX, msg_id: id, len: pkt.len() as u32 }, None, mem);
            assert!(ok);
        }

        // 3. D2H HCI EVT (ring 2, VIRTUAL -> inline footer in Completion ring 2)
        while !self.hci.events.is_empty() {
            let Some(xr) = self.xfer_rings.get(&XFER_RING_HCI_EVT).copied() else { break };
            let head = mem.r16(self.xfer_heads_addr + 2 * u64::from(XFER_RING_HCI_EVT));
            if xr.tail == head {
                break;
            }
            let (evt, credit) = self.hci.events.front().unwrap().clone();
            let comp = CompletionEntry {
                flags: ENTRY_FLAG_PAYLOAD_IN_FOOTER,
                reserved0: 0,
                ring_id: XFER_RING_HCI_EVT,
                msg_id: (1u16 << 8) | xr.tail,
                len: evt.len() as u32,
            };
            if !self.push_comp(COMP_RING_RX_EVT, comp, Some(&evt), mem) {
                break;
            }
            self.hci.events.pop_front();
            self.hci.in_flight -= u16::from(credit);
            let next_tail = (xr.tail + 1) % xr.n;
            if next_tail == 0 {
                self.wraps[XFER_RING_HCI_EVT as usize] += 1;
            }
            self.xfer_rings.get_mut(&XFER_RING_HCI_EVT).unwrap().tail = next_tail;
            mem.write(self.xfer_tails_addr + 2 * u64::from(XFER_RING_HCI_EVT), &next_tail.to_le_bytes());
            self.delivered[0] += 1;
        }

        // 4. D2H ACL RX (ring 6, d2h_buffers_only -> mapped payload + Completion ring 2)
        while !self.hci.acl_in.is_empty() {
            let Some(xr) = self.xfer_rings.get(&XFER_RING_ACL_RX).copied() else { break };
            let head = mem.r16(self.xfer_heads_addr + 2 * u64::from(XFER_RING_ACL_RX));
            if xr.tail == head {
                break;
            }
            let entry_addr = xr.iova + u64::from(xr.tail) * DESC_SIZE as u64;
            let hdr_bytes: [u8; DESC_SIZE] = mem.read(entry_addr, DESC_SIZE).try_into().unwrap();
            let (flags, cap, payload_iova, id) = decode_xfer_entry(&hdr_bytes);
            assert_eq!(flags, ENTRY_FLAG_PAYLOAD_MAPPED);
            let pkt = self.hci.acl_in.front().unwrap().clone();
            assert!(pkt.len() <= usize::from(cap));
            self.check_in_window(payload_iova, pkt.len());
            let comp = CompletionEntry {
                flags: ENTRY_FLAG_PAYLOAD_MAPPED,
                reserved0: 0,
                ring_id: XFER_RING_ACL_RX,
                msg_id: id,
                len: pkt.len() as u32,
            };
            if !self.push_comp(COMP_RING_RX_EVT, comp, None, mem) {
                break;
            }
            mem.write(payload_iova, &pkt);
            self.hci.acl_in.pop_front();
            let next_tail = (xr.tail + 1) % xr.n;
            if next_tail == 0 {
                self.wraps[XFER_RING_ACL_RX as usize] += 1;
            }
            self.xfer_rings.get_mut(&XFER_RING_ACL_RX).unwrap().tail = next_tail;
            mem.write(self.xfer_tails_addr + 2 * u64::from(XFER_RING_ACL_RX), &next_tail.to_le_bytes());
            self.delivered[1] += 1;
        }
    }

    fn idle(&self, mem: &mut Mem) -> bool {
        let taken = |cid: u16, mem: &mut Mem| {
            self.comp_rings.get(&cid).is_none_or(|c| mem.r16(self.comp_tails_addr + 2 * u64::from(cid)) == c.head)
        };
        self.hci.events.is_empty() && self.hci.acl_in.is_empty() && taken(COMP_RING_TX_ACK, mem) && taken(COMP_RING_RX_EVT, mem)
    }
}

struct Bar {
    dev: Shared<Dev>,
    mem: Shared<Mem>,
    two: bool,
}

impl Mmio for Bar {
    fn r8(&self, off: u32) -> u8 {
        assert!(!self.two, "OTP 8-bit reads are on BAR0 only");
        let d = self.dev.borrow();
        let idx = (off - REGS.bar0_otp) as usize;
        d.otp[idx]
    }
    fn r16(&self, _: u32) -> u16 {
        unreachable!("no 16-bit MMIO")
    }
    fn r32(&self, off: u32) -> u32 {
        let d = self.dev.borrow();
        *if self.two { &d.bar2 } else { &d.bar0 }.get(&off).unwrap_or(&0)
    }
    fn w8(&self, _: u32, _: u8) {
        unreachable!("no 8-bit MMIO writes")
    }
    fn w16(&self, _: u32, _: u16) {
        unreachable!("no 16-bit MMIO writes")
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
        let mem = Rc::new(RefCell::new(Mem { next: MOCK_DART_VM_BASE, ..Mem::default() }));
        Self { dev: Rc::new(RefCell::new(Dev::new())), mem }
    }

    fn boot(&self, store: &Store) -> Result<Transport, TransportError> {
        let id = match_bcm_bt_pci(0x14E4, 0x5F72).unwrap();
        let bar = |two| Bar { dev: self.dev.clone(), mem: self.mem.clone(), two };
        let (bar0, bar2) = (MmioBar::new(bar(false), id.regs.bar0_len()), MmioBar::new(bar(true), id.regs.bar2_len()));
        let mut addr = ADT_MAC;
        addr.reverse();
        let cfg = BcmBootConfig {
            board_type: Some(BOARD),
            bd_addr: Some(addr),
            dma_window: Some((MOCK_DART_VM_BASE, MOCK_DART_VM_SIZE)),
        };
        BcmPcieTransport::boot(id, bar0, bar2, Dart(self.mem.clone()), Tick(Cell::new(0)), store, cfg)
    }

    fn live_dma(&self) -> usize {
        self.mem.borrow().pages.len()
    }
}

fn store(bin: bool, ptb: bool) -> Store {
    let mut s = Store::default();
    if bin {
        s.0.insert("/firmware/brcm/brcmbt4388c2.bin".into(), vec![0x47; 1000]);
        s.0.insert(std::format!("/firmware/brcm/brcmbt4388c2-{BOARD}-usi.bin"), vec![0x55; 12_000]);
        s.0.insert(std::format!("/firmware/brcm/brcmbt4388c2-{BOARD}-amkor.bin"), (0..20_000u32).map(|i| (i * 7) as u8).collect());
    }
    if ptb {
        // Real Sakhalin PTB size: 3728 bytes (19 chunks of 207 bytes).
        let ptb_bytes: Vec<u8> = (0..3728usize).map(|i| ((i * 13) & 0xFF) as u8).collect();
        s.0.insert(std::format!("/firmware/brcm/brcmbt4388c2-{BOARD}.ptb"), ptb_bytes);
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

    // Missing firmware or calibration fails before any MMIO write or DMA allocation.
    for (s, want) in [
        (store(false, true), TransportError::FirmwareMissing("/firmware/brcm/brcmbt4388c2.bin")),
        (store(true, false), TransportError::CalibrationMissing("/firmware/brcm/brcmbt4388c2.ptb")),
    ] {
        let rig = Rig::new();
        assert_eq!(rig.boot(&s).err(), Some(want));
        assert!(rig.mem.borrow().allocs.is_empty() && rig.dev.borrow().bar0_writes.is_empty(), "nothing touched");
    }

    // Misaligned DART and stalled firmware boot both unwind with 0 DMA leaks.
    for (misalign, stall, want) in [
        (true, false, TransportError::HardwareFault(FAULT_DMA)),
        (false, true, TransportError::Timeout),
    ] {
        let rig = Rig::new();
        (rig.mem.borrow_mut().misalign, rig.dev.borrow_mut().stall_boot) = (misalign, stall);
        assert_eq!(rig.boot(&store(true, true)).err(), Some(want));
        let m = rig.mem.borrow();
        assert!(!m.allocs.is_empty() && m.pages.is_empty() && m.frees == m.allocs.len(), "{want:?}: 0 leaks");
    }

    let (rig, s) = (Rig::new(), store(true, true));
    let mut t = rig.boot(&s).unwrap();
    assert_eq!(t.otp(), &OtpInfo { stepping: Some("c2".into()), vendor: Some("amkor".into()), module: Some("WLMT".into()) });
    assert_eq!(t.fw_path(), "/firmware/brcm/brcmbt4388c2-sakhalin-amkor.bin", "OTP V=a selects AMKOR .bin");
    assert_eq!(t.confirmed_bd_addr(), Some([0x03, 0x02, 0x01, 0xFB, 0x22, 0x3C]));
    assert!(!t.needs_hci_reset());
    {
        let (m, d) = (rig.mem.borrow(), rig.dev.borrow());
        assert!(m.allocs.iter().all(|&(iova, len)| iova % DMA_PAGE as u64 == 0 && len % DMA_PAGE == 0));
        // 1 firmware buffer (freed after BOOTSTAGE == 2) + 13 live IPC buffers.
        assert_eq!((m.allocs.len(), m.frees, m.pages.len()), (14, 1, 13));
        let (fw_iova, image) = d.fw.clone().expect("ROM pulled firmware");
        assert_eq!((fw_iova, image), (m.allocs[0].0, s.0["/firmware/brcm/brcmbt4388c2-sakhalin-amkor.bin"].clone()));
        assert_eq!((d.bar2[&REGS.bar2_bootstage], d.bar2[&REGS.bar2_rti_status]), (BOOTSTAGE_RUNNING, RTI_STATUS_ACTIVE));
        assert_eq!(d.created_comp, CREATE_COMP_RINGS);
        assert_eq!(d.created_xfer, CREATE_XFER_RINGS);

        // Exact post-boot HCI order (§2.6): 19x 0xFE0D PTB chunks -> HCI_Reset -> Write_BD_ADDR -> Read_BD_ADDR.
        let ops: Vec<u16> = d.hci.commands.iter().map(|c| c.0).collect();
        let want_ops = [&[HCI_BCM_WRITE_PTB; 19][..], &[HCI_RESET, HCI_BCM_WRITE_BD_ADDR, HCI_READ_BD_ADDR]].concat();
        assert_eq!(ops, want_ops);
        assert_eq!(t.stats.ptb_chunks_sent, 19);
        assert_eq!(d.hci.ptb_chunks.len(), 19);
        assert_eq!(le16(&d.hci.ptb_chunks[0], 0), 18);
        assert_eq!(le16(&d.hci.ptb_chunks[18], 0), 0);
        let mut rebuilt = Vec::new();
        for c in &d.hci.ptb_chunks {
            rebuilt.extend_from_slice(&c[2..]);
        }
        let orig_ptb = &s.0["/firmware/brcm/brcmbt4388c2-sakhalin.ptb"];
        assert_eq!(&rebuilt[..orig_ptb.len()], orig_ptb.as_slice());
        assert_eq!(d.hci.bd_addr, Some([0x03, 0x02, 0x01, 0xFB, 0x22, 0x3C]));
    }

    // Quiesce: destroy xfer 6..=1, then comp 4..=1, write SLEEP_QUIESCE, free all 13 IPC buffers.
    t.quiesce();
    {
        let (m, d) = (rig.mem.borrow(), rig.dev.borrow());
        let mut dx = d.destroyed_xfer.clone();
        dx.reverse();
        assert_eq!(dx, CREATE_XFER_RINGS);
        let mut dc = d.destroyed_comp.clone();
        dc.reverse();
        assert_eq!(dc, CREATE_COMP_RINGS);
        assert_eq!(d.bar0[&REGS.bar0_sleep_control], SLEEP_QUIESCE);
        assert_eq!((m.pages.len(), m.frees), (0, 14), "100% of DMA buffers returned");
    }
    assert_eq!(t.send_cmd(&[0x03, 0x0C, 0x00]), Err(TransportError::NotReady));
    drop(t);
    assert_eq!(rig.mem.borrow().frees, 14);
}

fn key(code: u16, v: i32) -> VirtioInputEvent {
    VirtioInputEvent::new(EV_KEY, code, v)
}

fn contact(id: u8, x: i16, y: i16) -> [u8; 9] {
    let (rx, ry) = ((x as u16) & 0x1fff, (y.wrapping_neg() as u16) & 0x1fff);
    let b1 = ((rx >> 8) as u8 & 0x1f) | ((ry as u8 & 7) << 5);
    [rx as u8, b1, (ry >> 3) as u8, ((ry >> 11) as u8 & 3) | 0x80, 30, 15, 20, 60, id | 0x80]
}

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
    assert_eq!(bt.bd_addr(), [0x03, 0x02, 0x01, 0xFB, 0x22, 0x3C], "controller keeps ADT BD_ADDR (no redundant reset)");
    let mut now = 0u32;
    let mut settle = |bt: &mut BtController<Transport>| {
        let mut out = Vec::new();
        for _ in 0..64 {
            now += 8;
            bt.poll_at(now, &mut |e| out.push(e)).unwrap();
            if rig.dev.borrow().idle(&mut rig.mem.borrow_mut()) && !bt.transport().has_pending_rx() {
                return out;
            }
        }
        panic!("the exchange did not settle");
    };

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
    assert_eq!(rig.dev.borrow().hci.hid_control, [(TP_HANDLE, vec![0x71]), (TP_HANDLE, vec![0x53, 0xF1, 0x02, 0x01]), (KB_HANDLE, vec![0x71])]);

    let mut input = Vec::new();
    let mut send = |bt: &mut BtController<Transport>, handle, report: &[u8]| {
        let mut d = rig.dev.borrow_mut();
        d.hci.report(handle, report);
        d.pump(&mut rig.mem.borrow_mut());
        drop(d);
        settle(bt)
    };
    for i in 0..70 {
        input.extend(send(&mut bt, TP_HANDLE, &touch(false, &[(i * 30, i * 20)])));
    }
    input.extend(send(&mut bt, TP_HANDLE, &touch(false, &[])));
    for i in 0..30 {
        input.extend(send(&mut bt, TP_HANDLE, &touch(false, &[(0, i * 30), (500, i * 30)])));
    }
    for report in [touch(true, &[(0, 900), (500, 900)]), touch(false, &[(0, 900), (500, 900)]), touch(false, &[])] {
        input.extend(send(&mut bt, TP_HANDLE, &report));
    }
    let sum = |code| input.iter().filter(|e| e.event_type == EV_REL && e.code == code).map(|e| e.value).sum::<i32>();
    assert!(sum(REL_X) > 0 && sum(REL_Y) != 0, "pointer moved");
    assert!(sum(REL_WHEEL_HI_RES) != 0, "two fingers scrolled");
    let right: Vec<i32> = input.iter().filter(|e| e.event_type == EV_KEY && e.code == BTN_RIGHT).map(|e| e.value).collect();
    assert_eq!(right, [1, 0], "two-finger right click");

    let typed = send(&mut bt, KB_HANDLE, &[hid::HIDP_DATA_INPUT, 0x01, 0, 0, 0x2A, 0, 0, 0, 0, 0, 0x02]);
    assert_eq!(typed, [key(KEY_DELETE, 1), key(KEY_FN, 1), VirtioInputEvent::new(EV_SYN, 0, 0)]);

    // Well over 128 ACL packets through the 128-entry ring -> wrap-around verified with zero errors.
    let t = bt.transport();
    {
        let d = rig.dev.borrow();
        assert!(d.delivered[1] > 128 && d.wraps[XFER_RING_ACL_RX as usize] >= 1, "{} ACL packets, {} wraps", d.delivered[1], d.wraps[XFER_RING_ACL_RX as usize]);
        assert_eq!((t.stats.acl_received, t.stats.events_received), (d.delivered[1], d.delivered[0]));
        assert_eq!((d.hci.credit_violations, d.hci.in_flight), (0, 0));
    }
    assert_eq!((t.stats.bad_completions, t.stats.rx_errors), (0, 0));
    drop(bt);
    assert_eq!(rig.live_dma(), 0, "drop quiesces and frees 100% of DMA");
}
