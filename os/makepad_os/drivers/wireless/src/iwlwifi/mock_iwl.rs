//! A mock Intel NIC for the host tests: DMA memory, the CSR/PRPH registers, the context-info
//! boot of each family, and the TX/RX rings as the device side sees them.
//!
//! The device side reads only what the driver put in DMA memory (context info, rings, TFDs) at
//! the bus addresses the driver gave it, so a wrong offset or a missing doorbell fails a test.
#![forbid(unsafe_code)]

use super::regs::*;
use super::transport::*;
use super::ucode::*;
use super::*;
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;
use std::string::{String, ToString};
use std::vec;
use std::vec::Vec;

// --- DMA memory ----------------------------------------------------------------------------------

#[derive(Default)]
struct Mem {
    bufs: BTreeMap<u64, Vec<u8>>,
}

impl Mem {
    fn at(&mut self, bus: u64, len: usize) -> &mut [u8] {
        let (&base, v) = self.bufs.range_mut(..=bus).next_back().expect("bus address in no DMA buffer");
        let off = (bus - base) as usize;
        assert!(off + len <= v.len(), "device access past the end of a DMA buffer at {bus:#x}");
        &mut v[off..off + len]
    }
    fn read(&mut self, bus: u64, len: usize) -> Vec<u8> {
        self.at(bus, len).to_vec()
    }
    fn write(&mut self, bus: u64, data: &[u8]) {
        self.at(bus, data.len()).copy_from_slice(data)
    }
    fn r16(&mut self, bus: u64) -> u16 {
        u16::from_le_bytes(self.read(bus, 2).try_into().unwrap())
    }
    fn r32(&mut self, bus: u64) -> u32 {
        u32::from_le_bytes(self.read(bus, 4).try_into().unwrap())
    }
    fn r64(&mut self, bus: u64) -> u64 {
        u64::from_le_bytes(self.read(bus, 8).try_into().unwrap())
    }
}

#[derive(Clone)]
pub(crate) struct MockBuf {
    mem: Rc<RefCell<Mem>>,
    bus: u64,
    len: usize,
}

impl DmaMem for MockBuf {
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
        self.mem.borrow_mut().r32(self.bus + off as u64)
    }
    fn w32(&self, off: usize, v: u32) {
        self.write(off, &v.to_le_bytes())
    }
    fn r64(&self, off: usize) -> u64 {
        self.mem.borrow_mut().r64(self.bus + off as u64)
    }
    fn w64(&self, off: usize, v: u64) {
        self.write(off, &v.to_le_bytes())
    }
}

pub(crate) struct MockDma {
    mem: Rc<RefCell<Mem>>,
    next: u64,
    /// Added to every bus address: non-zero makes the allocator hand out misaligned memory.
    skew: u64,
    live: Rc<Cell<usize>>,
}

impl DmaAlloc for MockDma {
    type Buf = MockBuf;
    fn alloc(&mut self, bytes: usize, _below_4g: bool) -> Result<MockBuf, HalError> {
        let bus = self.next + self.skew;
        self.next += (bytes as u64).next_multiple_of(4096) + 4096;
        self.mem.borrow_mut().bufs.insert(bus, vec![0xA5; bytes]); // not zeroed: the driver must clear
        self.live.set(self.live.get() + 1);
        Ok(MockBuf { mem: self.mem.clone(), bus, len: bytes })
    }
    fn free(&mut self, buf: MockBuf) {
        assert!(self.mem.borrow_mut().bufs.remove(&buf.bus).is_some(), "double free at {:#x}", buf.bus);
        self.live.set(self.live.get() - 1);
    }
}

#[derive(Default)]
pub(crate) struct MockClock {
    now: Cell<u64>,
}

impl Clock for MockClock {
    fn now_ns(&self) -> u64 {
        self.now.get()
    }
    fn wait(&self, ns: u64) {
        self.now.set(self.now.get() + ns)
    }
}

// --- the device ----------------------------------------------------------------------------------

struct Queue {
    tfd: u64,
    bc: u64,
    slots: usize,
    read: usize,
}

struct Dev {
    family: IwlFamily,
    mem: Rc<RefCell<Mem>>,
    regs: BTreeMap<u32, u32>,
    prph: BTreeMap<u32, u32>,
    prph_waddr: u32,
    prph_raddr: u32,
    /// Periphery accesses made while the MAC was not held awake.
    prph_asleep: u32,
    never_ready: bool,
    alive_status: Option<u16>,
    expect: Vec<(&'static str, Vec<Vec<u8>>)>,
    boot_errors: Vec<String>,
    booted: bool,
    resets: u32,
    rings: RingAddrs,
    rx_widx: usize,
    rx_dev_read: usize,
    rx_used: usize,
    rx_dropped: u32,
    queues: BTreeMap<u16, Queue>,
    cmds: Vec<(u8, u8, Vec<u8>)>,
    frames: Vec<Vec<u8>>,
    bc_mismatch: u32,
}

#[derive(Clone)]
pub(crate) struct MockIwl(Rc<RefCell<Dev>>);

impl Dev {
    fn awake(&self) -> bool {
        let gp = self.regs.get(&CSR_GP_CNTRL).copied().unwrap_or(0);
        gp & self.family.mac_access_req() != 0 && gp & self.family.init_done() != 0
    }

    fn reg64(&self, lo: u32) -> u64 {
        u64::from(self.regs.get(&lo).copied().unwrap_or(0)) | u64::from(self.regs.get(&(lo + 4)).copied().unwrap_or(0)) << 32
    }

    fn check_dram(&mut self, what: &'static str, table: u64) {
        let Some((_, secs)) = self.expect.iter().find(|(w, _)| *w == what) else { return };
        let mut m = self.mem.borrow_mut();
        for (i, data) in secs.clone().iter().enumerate() {
            let bus = m.r64(table + 8 * i as u64);
            if bus == 0 || m.read(bus, data.len()) != *data {
                self.boot_errors.push(std::format!("{what} section {i} not at the address the context info names"));
            }
        }
        if m.r64(table + 8 * secs.len() as u64) != 0 {
            self.boot_errors.push(std::format!("{what}: more sections listed than the image has"));
        }
    }

    fn boot(&mut self) {
        let (dram, rings) = match self.family {
            IwlFamily::Gen2 => {
                let ci = self.reg64(CSR_CTXT_INFO_BA);
                let mut m = self.mem.borrow_mut();
                if m.r16(ci + ctxt_gen2::SIZE as u64) != (ctxt_gen2::LEN / 4) as u16 || m.r32(ci + ctxt_gen2::CONTROL_FLAGS as u64) & ctxt_gen2::FLAG_TFD_FORMAT_LONG == 0 {
                    self.boot_errors.push("Gen2 context info header".to_string());
                }
                let r = |m: &mut Mem, off: usize| m.r64(ci + off as u64);
                let rings = RingAddrs { free_rbd: r(&mut m, ctxt_gen2::FREE_RBD_ADDR), used_rbd: r(&mut m, ctxt_gen2::USED_RBD_ADDR), rb_status: r(&mut m, ctxt_gen2::STATUS_WR_PTR), cmd_queue: r(&mut m, ctxt_gen2::CMD_QUEUE_ADDR) };
                ([ci + ctxt_gen2::DRAM_UMAC as u64, ci + ctxt_gen2::DRAM_LMAC as u64, ci + ctxt_gen2::DRAM_VIRTUAL as u64], rings)
            }
            IwlFamily::Gen3 | IwlFamily::Bz => {
                let ci = self.reg64(CSR_CTXT_INFO_ADDR);
                let iml = self.reg64(CSR_IML_DATA_ADDR);
                let iml_len = self.regs.get(&CSR_IML_SIZE_ADDR).copied().unwrap_or(0) as usize;
                let mut m = self.mem.borrow_mut();
                let scratch = m.r64(ci + ctxt_gen3::PRPH_SCRATCH_BASE as u64);
                if m.r16(ci + ctxt_gen3::SIZE as u64) != (ctxt_gen3::LEN / 4) as u16 || m.r32(ci + ctxt_gen3::PRPH_SCRATCH_SIZE as u64) as usize != ctxt_gen3::SCRATCH_LEN {
                    self.boot_errors.push("Gen3 context info header".to_string());
                }
                let want_iml = self.expect.iter().find(|(w, _)| *w == "iml").map(|(_, s)| s[0].clone()).unwrap_or_default();
                if iml_len != want_iml.len() || m.read(iml, iml_len) != want_iml {
                    self.boot_errors.push("IML not where CSR_IML_DATA_ADDR points".to_string());
                }
                let rings = RingAddrs {
                    free_rbd: m.r64(scratch + ctxt_gen3::SCRATCH_FREE_RBD_ADDR as u64),
                    used_rbd: m.r64(ci + ctxt_gen3::MCR_BASE as u64),
                    rb_status: m.r64(ci + ctxt_gen3::CR_HEAD_IDX_ARR as u64),
                    cmd_queue: m.r64(ci + ctxt_gen3::MTR_BASE as u64),
                };
                ([scratch + ctxt_gen3::DRAM_UMAC as u64, scratch + ctxt_gen3::DRAM_LMAC as u64, scratch + ctxt_gen3::DRAM_VIRTUAL as u64], rings)
            }
        };
        self.check_dram("umac", dram[0]);
        self.check_dram("lmac", dram[1]);
        self.check_dram("paging", dram[2]);
        self.rings = rings;
        self.queues.insert(CMD_QUEUE_ID, Queue { tfd: rings.cmd_queue, bc: 0, slots: CMD_QUEUE_SLOTS, read: 0 });
        self.booted = true;
        if let Some(status) = self.alive_status {
            let mut alive = status.to_le_bytes().to_vec();
            alive.extend_from_slice(&[0; 30]);
            self.post_rx(UCODE_ALIVE_NTFY, LEGACY_GROUP, SEQ_RX_FRAME, &alive);
        }
    }

    /// Writes one packet into the next buffer the driver stocked and closes it.
    fn post_rx(&mut self, cmd: u8, group: u8, seq: u16, payload: &[u8]) {
        if self.rx_dev_read == self.rx_widx {
            self.rx_dropped += 1;
            return;
        }
        let f = self.family;
        let RingAddrs { free_rbd, used_rbd, rb_status, .. } = self.rings;
        let mut m = self.mem.borrow_mut();
        let entry = free_rbd + (self.rx_dev_read * rx_free_entry_len(f)) as u64;
        let (vid, rb) = match f {
            IwlFamily::Gen2 => {
                let v = m.r64(entry);
                (v & 0xFFF, v & !0xFFF)
            }
            IwlFamily::Gen3 | IwlFamily::Bz => (u64::from(m.r16(entry)), m.r64(entry + 8)),
        };
        let mut pkt = ((4 + payload.len()) as u32).to_le_bytes().to_vec();
        pkt.extend_from_slice(&[cmd, group, seq as u8, (seq >> 8) as u8]);
        pkt.extend_from_slice(payload);
        let end = pkt.len().next_multiple_of(FH_RSCSR_FRAME_ALIGN);
        pkt.resize(end, 0);
        if end + 4 <= RB_BYTES {
            pkt.extend_from_slice(&FH_RSCSR_FRAME_INVALID.to_le_bytes());
        }
        m.write(rb, &pkt);
        let used = used_rbd + (self.rx_used * rx_used_entry_len(f) + rx_used_vid_offset(f)) as u64;
        m.write(used, &(vid as u32).to_le_bytes());
        self.rx_used = (self.rx_used + 1) % RX_RING;
        self.rx_dev_read = (self.rx_dev_read + 1) % RX_RING;
        m.write(rb_status, &(self.rx_used as u16).to_le_bytes());
    }

    fn tx_doorbell(&mut self, qid: u16, widx: usize) {
        let Some(q) = self.queues.get_mut(&qid) else { return };
        let mut done = Vec::new();
        {
            let mut m = self.mem.borrow_mut();
            while q.read != widx {
                let tfd = q.tfd + (q.read * TFD_LEN) as u64;
                let num_tbs = usize::from(m.r16(tfd));
                let mut bytes = Vec::new();
                for i in 0..num_tbs {
                    let len = usize::from(m.r16(tfd + 2 + 10 * i as u64));
                    let addr = m.r64(tfd + 4 + 10 * i as u64);
                    bytes.extend(m.read(addr, len));
                }
                let bc = if q.bc != 0 { Some(m.r16(q.bc + 2 * q.read as u64)) } else { None };
                done.push((bytes, bc, num_tbs));
                q.read = (q.read + 1) % q.slots;
            }
        }
        for (b, bc, num_tbs) in done {
            let seq = u16::from_le_bytes([b[2], b[3]]);
            if qid == CMD_QUEUE_ID {
                let len = usize::from(u16::from_le_bytes([b[4], b[5]]));
                let payload = b[8..8 + len].to_vec();
                let answer = if b[0] == SCD_QUEUE_CFG {
                    let cb_size = u32::from_le_bytes(payload[4..8].try_into().unwrap());
                    let bc = u64::from_le_bytes(payload[8..16].try_into().unwrap());
                    let tfd = u64::from_le_bytes(payload[16..24].try_into().unwrap());
                    self.queues.insert(10, Queue { tfd, bc, slots: 1 << (cb_size + 3), read: 0 });
                    vec![10, 0, 0, 0, 0, 0, 0, 0]
                } else {
                    vec![0; 4]
                };
                self.cmds.push((b[0], b[1], payload));
                self.post_rx(b[0], b[1], seq, &answer);
            } else {
                let tx_len = if self.family == IwlFamily::Gen2 { 20 } else { 28 };
                let frame_len = u16::from_le_bytes([b[4], b[5]]);
                let frame = b[4 + tx_len..].to_vec();
                if frame.len() != usize::from(frame_len) || bc != Some(bc_entry(self.family, frame_len, num_tbs)) {
                    self.bc_mismatch += 1;
                }
                self.frames.push(frame);
                self.post_rx(TX_CMD, LEGACY_GROUP, seq, &[0; 16]);
            }
        }
    }
}

impl MockIwl {
    fn new(family: IwlFamily, mem: Rc<RefCell<Mem>>) -> Self {
        let mut prph = BTreeMap::new();
        prph.insert(prph_window_addr(WFMP_MAC_ADDR_0, family), 0x0013_E8AB);
        prph.insert(prph_window_addr(WFMP_MAC_ADDR_1, family), 0x0000_CDEF);
        let mut regs = BTreeMap::new();
        regs.insert(CSR_HW_REV, 0x0000_0420);
        MockIwl(Rc::new(RefCell::new(Dev {
            family, mem, regs, prph, prph_waddr: 0, prph_raddr: 0, prph_asleep: 0, never_ready: false, alive_status: Some(IWL_ALIVE_STATUS_OK), expect: Vec::new(),
            boot_errors: Vec::new(), booted: false, resets: 0, rings: RingAddrs::default(), rx_widx: 0, rx_dev_read: 0, rx_used: 0, rx_dropped: 0,
            queues: BTreeMap::new(), cmds: Vec::new(), frames: Vec::new(), bc_mismatch: 0,
        })))
    }

    /// An 802.11 frame arriving from the air.
    fn inject_mpdu(&self, frame: &[u8]) {
        let mut d = self.0.borrow_mut();
        let mut payload = vec![0; rx_mpdu_desc_len(d.family)];
        payload[..2].copy_from_slice(&(frame.len() as u16).to_le_bytes());
        payload.extend_from_slice(frame);
        d.post_rx(REPLY_RX_MPDU_CMD, LEGACY_GROUP, SEQ_RX_FRAME, &payload);
    }
}

impl Mmio for MockIwl {
    fn r8(&self, off: u32) -> u8 {
        self.r32(off & !3) as u8
    }
    fn r16(&self, off: u32) -> u16 {
        self.r32(off & !3) as u16
    }
    fn r32(&self, off: u32) -> u32 {
        let mut d = self.0.borrow_mut();
        match off {
            CSR_GP_CNTRL => {
                let gp = d.regs.get(&CSR_GP_CNTRL).copied().unwrap_or(0);
                let ready = !d.never_ready && gp & d.family.init_done() != 0;
                gp | u32::from(ready) * CSR_GP_CNTRL_REG_FLAG_MAC_CLOCK_READY
            }
            HBUS_TARG_PRPH_RDAT => {
                if !d.awake() {
                    d.prph_asleep += 1;
                }
                let a = d.prph_raddr;
                d.prph.get(&a).copied().unwrap_or(0)
            }
            _ => d.regs.get(&off).copied().unwrap_or(0),
        }
    }
    fn w8(&self, off: u32, v: u8) {
        self.w32(off, u32::from(v))
    }
    fn w16(&self, off: u32, v: u16) {
        self.w32(off, u32::from(v))
    }
    fn w32(&self, off: u32, v: u32) {
        let mut d = self.0.borrow_mut();
        let gen2 = d.family == IwlFamily::Gen2;
        match off {
            CSR_RESET if v & CSR_RESET_REG_FLAG_SW_RESET != 0 => {
                d.regs.insert(CSR_GP_CNTRL, 0);
                d.booted = false;
                d.queues.clear();
                d.resets += 1;
            }
            HBUS_TARG_PRPH_WADDR => d.prph_waddr = v,
            HBUS_TARG_PRPH_RADDR => d.prph_raddr = v,
            HBUS_TARG_PRPH_WDAT => {
                if !d.awake() {
                    d.prph_asleep += 1;
                }
                let a = d.prph_waddr;
                d.prph.insert(a, v);
                if gen2 && a == prph_window_addr(UREG_CPU_INIT_RUN, IwlFamily::Gen2) && v == 1 {
                    d.boot();
                }
            }
            HBUS_TARG_WRPTR if v >> 16 >= 512 => d.rx_widx = (v & 0xFFFF) as usize,
            HBUS_TARG_WRPTR => d.tx_doorbell((v >> 16) as u16, (v & 0xFFFF) as usize),
            _ if gen2 && off == rfh_q_frbdcb_widx_trg(0) => d.rx_widx = v as usize,
            _ => {
                d.regs.insert(off, v);
                let boot = match d.family {
                    IwlFamily::Gen2 => false,
                    IwlFamily::Gen3 => off == CSR_CTXT_INFO_BOOT_CTRL && v & CSR_AUTO_FUNC_BOOT_ENA != 0,
                    IwlFamily::Bz => off == CSR_GP_CNTRL && v & CSR_GP_CNTRL_REG_FLAG_ROM_START != 0,
                };
                if boot && !d.booted {
                    d.boot();
                }
            }
        }
    }
}

// --- tests ---------------------------------------------------------------------------------------

fn tlv(out: &mut Vec<u8>, ty: u32, body: &[u8]) {
    out.extend_from_slice(&ty.to_le_bytes());
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(body);
    out.resize(out.len().next_multiple_of(4), 0);
}

fn section(addr: u32, data: &[u8]) -> Vec<u8> {
    let mut s = addr.to_le_bytes().to_vec();
    s.extend_from_slice(data);
    s
}

struct TestFw {
    bytes: Vec<u8>,
    lmac: Vec<Vec<u8>>,
    umac: Vec<Vec<u8>>,
    paging: Vec<Vec<u8>>,
    iml: Vec<u8>,
}

/// A small but complete image: IML, two LMAC sections, the CPU1/CPU2 separator, one UMAC
/// section, the paging separator, one paging section, an API flag word and an unknown TLV.
fn test_fw() -> TestFw {
    let mut b = Vec::new();
    b.extend_from_slice(&0u32.to_le_bytes());
    b.extend_from_slice(&IWL_TLV_UCODE_MAGIC.to_le_bytes());
    let mut name = [0u8; 64];
    name[..15].copy_from_slice(b"89.0 makepad-t1");
    b.extend_from_slice(&name);
    b.extend_from_slice(&0x5900_0000u32.to_le_bytes());
    b.extend_from_slice(&0x1234u32.to_le_bytes());
    b.extend_from_slice(&[0; 8]);
    let lmac = vec![vec![0x11; 300], vec![0x22; 5]];
    let umac = vec![vec![0x33; 64]];
    let paging = vec![vec![0x44; 4096]];
    let iml = vec![0x55; 13];
    tlv(&mut b, IWL_UCODE_TLV_IML, &iml);
    tlv(&mut b, IWL_UCODE_TLV_SEC_RT, &section(0x0040_0000, &lmac[0]));
    tlv(&mut b, IWL_UCODE_TLV_SEC_RT, &section(0x0040_8000, &lmac[1]));
    tlv(&mut b, 0x7777, &[1, 2, 3]);
    tlv(&mut b, IWL_UCODE_TLV_SEC_RT, &section(CPU1_CPU2_SEPARATOR_SECTION, &[]));
    tlv(&mut b, IWL_UCODE_TLV_SEC_RT, &section(0x0080_0000, &umac[0]));
    tlv(&mut b, IWL_UCODE_TLV_API_CHANGES_SET, &[1, 0, 0, 0, 0x08, 0, 0, 0x80]);
    tlv(&mut b, IWL_UCODE_TLV_SEC_RT, &section(PAGING_SEPARATOR_SECTION, &[]));
    tlv(&mut b, IWL_UCODE_TLV_SEC_RT, &section(0x0100_0000, &paging[0]));
    TestFw { bytes: b, lmac, umac, paging, iml }
}

fn rig(device: u16, skew: u64) -> (IwlNic<MockIwl, MockDma, MockClock>, MockIwl, Rc<Cell<usize>>) {
    let id = match_pci(0x8086, device).unwrap();
    let mem = Rc::new(RefCell::new(Mem::default()));
    let live = Rc::new(Cell::new(0));
    let dev = MockIwl::new(id.family, mem.clone());
    let dma = MockDma { mem, next: 0x1_0000_0000, skew, live: live.clone() };
    (IwlNic::new(dev.clone(), dma, MockClock::default(), id), dev, live)
}

#[test]
fn iwlwifi_tlv_ucode_parser_and_mock_nic_alive_tx_rx() {
    let fw = test_fw();
    let p = parse_iwl_tlv_ucode(&fw.bytes).unwrap();
    assert_eq!((p.human_readable, p.build), ("89.0 makepad-t1", 0x1234), "version string ends at its NUL");
    assert_eq!(p.iml, Some(&fw.iml[..]));
    assert!(p.has_api(32 + 3) && p.has_api(32 + 31) && !p.has_api(3), "API flag word 1 lands at bits 32..64");
    let img = p.rt_image();
    let data = |v: &Vec<&UcodeSection<'_>>| v.iter().map(|s| s.data.to_vec()).collect::<Vec<_>>();
    assert_eq!((data(&img.lmac), data(&img.umac), data(&img.paging)), (fw.lmac.clone(), fw.umac.clone(), fw.paging.clone()), "split at the separators");
    assert_eq!(img.lmac[1].target_addr, 0x0040_8000);

    let mut bad = fw.bytes.clone();
    bad[4] ^= 1;
    assert_eq!(parse_iwl_tlv_ucode(&bad), Err(IwlError::BadMagic));
    assert_eq!(parse_iwl_tlv_ucode(&fw.bytes[..60]), Err(IwlError::Truncated), "a short header");
    assert_eq!(parse_iwl_tlv_ucode(&fw.bytes[..fw.bytes.len() - 1]), Err(IwlError::Truncated), "the last section cut short");
    let mut huge = fw.bytes[..IWL_TLV_HEADER_LEN].to_vec();
    tlv(&mut huge, IWL_UCODE_TLV_SEC_RT, &[0; 8]);
    huge[IWL_TLV_HEADER_LEN + 4..IWL_TLV_HEADER_LEN + 8].copy_from_slice(&u32::MAX.to_le_bytes());
    assert_eq!(parse_iwl_tlv_ucode(&huge), Err(IwlError::Truncated), "a length past the end is never followed");
    let mut short = fw.bytes[..IWL_TLV_HEADER_LEN].to_vec();
    tlv(&mut short, IWL_UCODE_TLV_SEC_RT, &[1, 2]);
    assert_eq!(parse_iwl_tlv_ucode(&short), Err(IwlError::BadTlv { tlv_type: IWL_UCODE_TLV_SEC_RT }), "a section without its address");
    let mut no_rt = fw.bytes[..IWL_TLV_HEADER_LEN].to_vec();
    tlv(&mut no_rt, IWL_UCODE_TLV_IML, &[1]);
    assert_eq!(parse_iwl_tlv_ucode(&no_rt), Err(IwlError::NoRuntimeImage));

    // AX200 (Gen2), AX210 (Gen3) and BE200 (Bz): boot, a data queue, frames both ways.
    for device in [0x2723, 0x2725, 0x272B] {
        let (mut nic, dev, live) = rig(device, 0);
        let name = nic.id().name;
        dev.0.borrow_mut().expect = vec![("lmac", fw.lmac.clone()), ("umac", fw.umac.clone()), ("paging", fw.paging.clone()), ("iml", vec![fw.iml.clone()])];
        nic.power_up().unwrap();
        assert_eq!(nic.mac_addr(), [0x00, 0x13, 0xE8, 0xAB, 0xCD, 0xEF], "{name}: MAC from WFMP_MAC_ADDR");
        assert_eq!(nic.hw_rev(), 0x420);
        nic.boot(&p).unwrap();
        assert_eq!(nic.state(), NicState::Alive, "{name}");
        let q = nic.alloc_data_queue(0, 0).unwrap();
        assert_eq!(q, 10, "{name}: the queue number the scheduler answered");
        let probe_req = [0x40, 0, 0, 0, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00, 0x13, 0xE8, 0xAB, 0xCD, 0xEF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x10, 0, 0, 0];
        for i in 0..2 * DATA_QUEUE_SLOTS {
            nic.tx_80211(&probe_req).unwrap_or_else(|e| panic!("{name}: frame {i}: {e:?} (completions must free slots)"));
        }
        let beacon = [0x80u8, 0, 0, 0, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 2, 0, 0, 0, 0, 1, 2, 0, 0, 0, 0, 1, 0x20, 0, 9, 9];
        dev.inject_mpdu(&beacon);
        let mut got = Vec::new();
        assert_eq!(nic.poll_rx_80211(&mut |f| got.push(f.to_vec())).unwrap(), 1);
        assert_eq!(got, [beacon.to_vec()], "{name}: the received MPDU without its descriptor");
        {
            let d = dev.0.borrow();
            assert!(d.boot_errors.is_empty(), "{name}: {:?}", d.boot_errors);
            assert_eq!(d.prph_asleep, 0, "{name}: periphery registers only while the MAC is held awake");
            assert_eq!(d.frames.len(), 2 * DATA_QUEUE_SLOTS, "{name}");
            assert!(d.frames.iter().all(|f| f == &probe_req), "{name}: frames reach the air unchanged");
            assert_eq!(d.bc_mismatch, 0, "{name}: byte-count table entries");
            assert_eq!((d.cmds.len(), d.cmds[0].0), (1, SCD_QUEUE_CFG));
            assert_eq!(d.rx_dropped, 0, "{name}: buffers are restocked");
        }
        nic.quiesce();
        assert_eq!((live.get(), nic.dma_buffers_held()), (0, 0), "{name}: every DMA buffer given back");
        assert!(dev.0.borrow().resets >= 2, "{name}: reset before the buffers were freed");
        assert_eq!(nic.tx_80211(&probe_req), Err(IwlError::NotRunning));
    }
}

struct Store {
    files: Vec<(String, Vec<u8>)>,
    asked: RefCell<Vec<String>>,
}

impl FirmwareStore for Store {
    fn load_firmware(&self, path: &str) -> Option<Vec<u8>> {
        self.asked.borrow_mut().push(path.to_string());
        self.files.iter().find(|(p, _)| p == path).map(|(_, b)| b.clone())
    }
}

#[test]
fn iwlwifi_missing_firmware_failed_boots_and_misaligned_dma_leave_nothing_behind() {
    let fw = test_fw();
    let (mut nic, _dev, live) = rig(0x2725, 0);
    let empty = Store { files: Vec::new(), asked: RefCell::new(Vec::new()) };
    let err = nic.start(&empty).unwrap_err();
    let text = std::format!("{err}");
    assert!(text.contains("/firmware/iwlwifi-ty-a0-gf-a0-89.ucode") && text.contains("-59"), "names the file to add: {text}");
    assert_eq!(empty.asked.borrow().len(), 89 - 59 + 1, "every API version in range was looked for");
    assert_eq!((nic.state(), live.get()), (NicState::Off, 0), "quiescent, nothing allocated");

    let store = Store { files: vec![("/firmware/iwlwifi-ty-a0-gf-a0-72.ucode".to_string(), fw.bytes.clone())], asked: RefCell::new(Vec::new()) };
    assert_eq!(nic.start(&store), Ok(72), "the newest file present");
    assert_eq!(store.asked.borrow()[0], "/firmware/iwlwifi-ty-a0-gf-a0-89.ucode", "newest API first");
    drop(nic);
    assert_eq!(live.get(), 0, "dropping a running NIC frees its DMA");

    let p = parse_iwl_tlv_ucode(&fw.bytes).unwrap();
    let (mut nic, dev, live) = rig(0x2725, 0);
    dev.0.borrow_mut().alive_status = None;
    nic.power_up().unwrap();
    assert_eq!(nic.boot(&p), Err(IwlError::Timeout("ALIVE")));
    assert_eq!((nic.state(), live.get()), (NicState::Off, 0), "a silent firmware: quiesced");

    let (mut nic, dev, live) = rig(0x2723, 0);
    dev.0.borrow_mut().alive_status = Some(0x0BAD);
    nic.power_up().unwrap();
    assert_eq!(nic.boot(&p), Err(IwlError::AliveFailed(0x0BAD)));
    assert_eq!(live.get(), 0);

    let (mut nic, _dev, live) = rig(0x2725, 0x80);
    nic.power_up().unwrap();
    assert_eq!(nic.boot(&p), Err(IwlError::Misaligned { what: "RX free ring", bus: 0x1_0000_0080 }));
    assert_eq!(live.get(), 0, "misaligned memory is given back");

    let (mut nic, dev, _live) = rig(0x272B, 0);
    dev.0.borrow_mut().never_ready = true;
    assert_eq!(nic.power_up(), Err(IwlError::Timeout("MAC clock ready")), "a MAC that never wakes is a bounded wait");
    let mut no_iml = fw.bytes[..IWL_TLV_HEADER_LEN].to_vec();
    tlv(&mut no_iml, IWL_UCODE_TLV_SEC_RT, &section(0x0040_0000, &[1; 4]));
    let p = parse_iwl_tlv_ucode(&no_iml).unwrap();
    let (mut nic, _dev, live) = rig(0x2725, 0);
    nic.power_up().unwrap();
    assert_eq!((nic.boot(&p), live.get()), (Err(IwlError::NoIml), 0), "Gen3 boots through the IML");
}
