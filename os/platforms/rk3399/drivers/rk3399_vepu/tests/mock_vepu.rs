//! The encoder driver over a register-level model of the VPU page and its DMA memory.

use makepad_os_core::{
    drv::{Clock, DmaAlloc, DmaMem, Mmio},
    hal::HalError,
};
use rk3399_vepu::{encoder::{LengthSource, Tuning}, params::read_slice_start, quiesce, regs, Board, Encoded, Request, Vepu, VepuError};
use std::{cell::RefCell, collections::BTreeMap, rc::Rc};

/// What the modelled silicon does; [`Default`] is the RK3399 as measured.
#[derive(Clone)]
struct Silicon {
    config: u32,
    powers_up: bool,
    paging: bool,
    rgb_format: u32,
    row_in_bytes: bool,
    output_swap: u32,
    length: LengthSource,
    clears_with: u32,
    soft_reset_works: bool,
    cru_reset_works: bool,
    overruns: bool,
}

impl Default for Silicon {
    fn default() -> Self {
        Self {
            config: 0x1f52_2780, powers_up: true, paging: false, rgb_format: 7, row_in_bytes: false, output_swap: regs::SWAP_OUT_ALL,
            length: LengthSource::Bits, clears_with: regs::STATUS_CLEAR, soft_reset_works: true, cru_reset_works: true, overruns: false,
        }
    }
}

/// What swreg110 reads on the RK3399.
const IDENTITY: u32 = 0x3a12_2158;

/// How the next started picture ends.
#[derive(Clone, Copy, PartialEq)]
enum Fate {
    Done,
    Error(u32),
    Hangs,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Started {
    idr: bool,
    frame_num: u32,
    idr_pic_id: u32,
    qp: u32,
    recon: u32,
    reference: u32,
    input: u32,
    row_length: u32,
}

struct State {
    silicon: Silicon,
    powered: bool,
    regs: BTreeMap<u32, u32>,
    table_written: usize,
    ram: BTreeMap<u64, Vec<u8>>,
    next_ram: u64,
    now: u64,
    ready_at: Option<(u64, u32)>,
    fate: Fate,
    /// Bytes of a real picture's stream.
    picture_bytes: usize,
    started: Vec<Started>,
    log: Vec<String>,
}

#[derive(Clone)]
struct Machine(Rc<RefCell<State>>);

impl Machine {
    fn new(silicon: Silicon) -> Self {
        Self(Rc::new(RefCell::new(State {
            silicon, powered: false, regs: BTreeMap::new(), table_written: 0, ram: BTreeMap::new(), next_ram: 0x1000_0000, now: 0,
            ready_at: None, fate: Fate::Done, picture_bytes: 5000, started: Vec::new(), log: Vec::new(),
        })))
    }
    fn vepu(&self) -> Vepu<Machine, Machine, Machine, Machine> {
        Vepu::new(self.clone(), self.clone(), self.clone(), self.clone())
    }
    fn up(silicon: Silicon) -> (Self, Vepu<Machine, Machine, Machine, Machine>) {
        let m = Self::new(silicon);
        let mut v = m.vepu();
        assert_eq!(v.bring_up(), Ok(IDENTITY), "{}", m.log());
        m.0.borrow_mut().started.clear();
        (m, v)
    }
    fn log(&self) -> String {
        self.0.borrow().log.join("\n")
    }
    fn buffers(&self) -> usize {
        self.0.borrow().ram.len()
    }
}

impl State {
    fn reg(&self, n: usize) -> u32 {
        self.regs.get(&(n as u32 * 4)).copied().unwrap_or(0)
    }
    fn poke(&mut self, at: u32, bytes: &[u8]) {
        let (base, buf) = self.ram.range_mut(..=u64::from(at)).next_back().expect("a DMA buffer");
        let off = (u64::from(at) - base) as usize;
        buf[off..off + bytes.len()].copy_from_slice(bytes);
    }
    fn reset(&mut self) {
        self.regs.clear();
        self.table_written = 0;
        self.ready_at = None;
    }

    fn start(&mut self, value: u32) {
        assert_eq!(self.reg(103), 0x30, "H.264 was selected with the encoder off");
        assert_eq!(self.table_written, 64, "the penalty table was written after that");
        assert_eq!(self.reg(109), 0x1400);
        let (mb_w, mb_h) = (value >> 8 & 0x1ff, value >> 20 & 0x1ff);
        let idr = value >> 6 & 3 == 1;
        let format = self.reg(74) >> 4 & 15;
        self.started.push(Started {
            idr, frame_num: self.reg(106) & 0xffff, idr_pic_id: self.reg(76) >> 1 & 15, qp: self.reg(100) >> 26,
            recon: self.reg(63), reference: self.reg(56), input: self.reg(48), row_length: self.reg(61),
        });
        self.table_written = 0;
        match self.fate {
            Fate::Hangs => return,
            Fate::Error(bits) => {
                self.ready_at = Some((self.now + 2_000_000, bits));
                return;
            }
            Fate::Done => {}
        }
        // A misread RGB picture costs more bytes; a P picture of unchanged pixels very few.
        let probe = mb_w == 12;
        let row = if self.silicon.row_in_bytes { 1024 } else { 256 };
        let right = format == 1 || (format == self.silicon.rgb_format && self.reg(61) == row && self.reg(105) >> 29 == 1);
        let len = match (probe, idr) {
            (true, true) => if right { 700 } else { 9000 },
            (true, false) => 40,
            (false, _) => self.picture_bytes,
        };
        // Bit 15 of swreg59 set: the bare NAL, without its start code.
        let mut nal = if self.reg(59) & 1 << 15 == 0 { vec![0u8, 0, 0, 1] } else { vec![] };
        nal.push(if idr { 0x25 } else { 0x21 });
        // first_mb ue 0, slice_type ue 2 or 0, pps ue 0, frame_num u16, idr_pic_id ue.
        let mut bits = if idr { String::from("10111") } else { String::from("111") };
        bits += &format!("{:016b}", self.reg(106) & 0xffff);
        if idr {
            let v = (self.reg(76) >> 1 & 15) + 1;
            let n = 32 - v.leading_zeros() as usize;
            bits += &format!("{}{v:b}", "0".repeat(n - 1));
        }
        bits += "1111111";
        nal.extend(bits.as_bytes().chunks_exact(8).map(|b| b.iter().fold(0, |v, c| v << 1 | (c - b'0'))));
        while nal.len() < len {
            nal.push(0x40 | nal.len() as u8 & 0x3f);
        }
        if self.reg(105) & 0x1c00_0000 != self.silicon.output_swap {
            nal.resize(nal.len().next_multiple_of(8), 0);
            nal.chunks_exact_mut(8).for_each(|w| w.reverse());
        }
        self.poke(self.reg(77), &nal);
        self.poke(self.reg(78), &(len as u32).to_le_bytes());
        if self.silicon.overruns {
            self.poke(self.reg(63) + mb_w * mb_h * 384, &[0]);
        }
        let length = match self.silicon.length {
            LengthSource::Bits => len as u32 * 8,
            LengthSource::Bytes => len as u32,
            LengthSource::NalTable => 0x1234_5678,
        };
        self.regs.insert(53 * 4, length);
        self.regs.insert(104 * 4, mb_w * mb_h << 16);
        self.regs.insert(58 * 4, (self.reg(100) >> 26) * mb_w * mb_h / 2 << 11);
        self.ready_at = Some((self.now + 29_400_000, regs::STATUS_READY | regs::STATUS_IRQ));
    }
}

impl Mmio for Machine {
    fn r32(&self, off: u32) -> u32 {
        let mut s = self.0.borrow_mut();
        assert!(s.powered, "a read of {off:#x} with the block off would stall the bus");
        assert!(off % 4 == 0 && off < 0x1000);
        if let Some((at, bits)) = s.ready_at.filter(|(at, _)| *at <= s.now) {
            let _ = at;
            s.ready_at = None;
            *s.regs.entry(109 * 4).or_default() |= bits;
            let start = s.reg(103);
            s.regs.insert(103 * 4, start & !1);
        }
        match off {
            0x1b8 => IDENTITY,
            0x194 => s.silicon.config,
            0x804 => 0x18 | u32::from(s.silicon.paging),
            _ => s.regs.get(&off).copied().unwrap_or(0),
        }
    }
    fn w32(&self, off: u32, v: u32) {
        let mut s = self.0.borrow_mut();
        assert!(s.powered, "a write of {off:#x} with the block off would stall the bus");
        match off {
            0..=0xaf => panic!("a write to the JPEG tables at {off:#x}"),
            0x150..=0x174 | 0x194 | 0x1b8 => panic!("a write to the read-only register {off:#x}"),
            0x19c => {
                if v & 1 != 0 {
                    s.start(v);
                } else {
                    s.table_written = 0;
                }
                s.regs.insert(off, v);
            }
            0x1b4 => {
                let old = s.reg(109);
                let clears = v == s.silicon.clears_with || v == regs::STATUS_ZERO || v == regs::STATUS_AT_START;
                s.regs.insert(off, if clears { v & !0x7f } else { old });
            }
            0x1e0..=0x2dc => {
                assert_ne!(v, 0, "every vector has a cost");
                s.table_written += 1;
            }
            0x4e8 => if s.silicon.soft_reset_works { s.reset() },
            0x808 => if v == 1 { s.silicon.paging = false },
            _ => { s.regs.insert(off, v); }
        }
    }
    fn r8(&self, _: u32) -> u8 { panic!("the block takes 32-bit accesses only") }
    fn r16(&self, _: u32) -> u16 { panic!("the block takes 32-bit accesses only") }
    fn w8(&self, _: u32, _: u8) { panic!("the block takes 32-bit accesses only") }
    fn w16(&self, _: u32, _: u16) { panic!("the block takes 32-bit accesses only") }
}

impl Clock for Machine {
    fn now_ns(&self) -> u64 {
        self.0.borrow().now
    }
    fn wait(&self, ns: u64) {
        self.0.borrow_mut().now += ns;
    }
}

impl Board for Machine {
    fn power_up(&mut self) -> bool {
        let mut s = self.0.borrow_mut();
        s.powered = s.silicon.powers_up;
        s.powered
    }
    fn reset(&mut self) -> bool {
        let mut s = self.0.borrow_mut();
        if s.silicon.cru_reset_works {
            s.reset();
        }
        true
    }
    fn log(&self, line: std::fmt::Arguments<'_>) {
        self.0.borrow_mut().log.push(line.to_string());
    }
}

struct Ram {
    machine: Machine,
    bus: u64,
    len: usize,
}

impl DmaAlloc for Machine {
    type Buf = Ram;
    fn alloc(&mut self, bytes: usize, below_4g: bool) -> Result<Ram, HalError> {
        assert!(below_4g);
        let mut s = self.0.borrow_mut();
        let len = bytes.next_multiple_of(4096);
        let bus = s.next_ram;
        s.next_ram += len as u64 + 4096;
        s.ram.insert(bus, vec![0; len]);
        Ok(Ram { machine: self.clone(), bus, len })
    }
    fn free(&mut self, buf: Ram) {
        assert!(self.0.borrow_mut().ram.remove(&buf.bus).is_some(), "freed once");
    }
}

impl DmaMem for Ram {
    fn bus(&self) -> u64 { self.bus }
    fn len(&self) -> usize { self.len }
    fn read(&self, off: usize, dst: &mut [u8]) {
        dst.copy_from_slice(&self.machine.0.borrow().ram[&self.bus][off..off + dst.len()]);
    }
    fn write(&self, off: usize, src: &[u8]) {
        self.machine.0.borrow_mut().ram.get_mut(&self.bus).unwrap()[off..off + src.len()].copy_from_slice(src);
    }
    fn r32(&self, off: usize) -> u32 {
        let mut b = [0; 4];
        self.read(off, &mut b);
        u32::from_le_bytes(b)
    }
    fn w32(&self, off: usize, v: u32) { self.write(off, &v.to_le_bytes()) }
    fn r64(&self, off: usize) -> u64 { u64::from(self.r32(off)) | u64::from(self.r32(off + 4)) << 32 }
    fn w64(&self, off: usize, v: u64) { self.write(off, &v.to_le_bytes()) }
}

const DESKTOP: Request = Request { bus: 0x8000_0000, len: 6848 * 1080, stride_bytes: 6848, width: 1708, height: 1080, kbps: 12_000, force_key: false };

fn encode(v: &mut Vepu<Machine, Machine, Machine, Machine>, req: &Request) -> Result<(Encoded, Vec<u8>), VepuError> {
    let mut out = vec![];
    let e = v.encode(req, 4 << 20, &mut |at, piece| {
        assert_eq!(at, out.len());
        out.extend_from_slice(piece);
        true
    })?;
    assert_eq!(e.bytes, out.len());
    Ok((e, out))
}

#[test]
fn probes_confirm_the_cards_reading_and_say_so() {
    let (m, v) = Machine::up(Silicon::default());
    assert_eq!(v.tuning(), Tuning::default());
    let log = m.log();
    for line in ["P0 PASS: identity=0x3a122158 config=0x1f522780 max_width=1920", "P1 PASS: NAL header 0x25, length from Bits, macroblock count agrees",
        "P2 PASS: format=7 row_length in pixels swap=0x20000000", "P4 PASS: IDR", "P4 PASS: P", "P7 PASS", "P3 bars 192x128", "00 00 00 01 67 42 c0 28", "[vepu] ready"] {
        assert!(log.contains(line), "{line} in\n{log}");
    }
    assert_eq!(m.buffers(), 3, "the probes' own buffers are given back");
    drop(v);
    assert_eq!(m.buffers(), 0);
}

#[test]
fn probes_find_what_differs_on_the_silicon() {
    let (m, v) = Machine::up(Silicon {
        rgb_format: 6, row_in_bytes: true, output_swap: 0x0400_0000, length: LengthSource::Bytes, paging: true,
        clears_with: regs::STATUS_ZERO, overruns: true, ..Silicon::default()
    });
    assert_eq!(v.tuning(), Tuning { rgb_format: 6, row_in_bytes: true, output_swap: 0x0400_0000, length: LengthSource::Bytes, ..Tuning::default() });
    assert!(m.log().contains("P7 FAIL") && m.log().contains("status clears with 0x1000"), "{}", m.log());
    let (_, v) = Machine::up(Silicon { length: LengthSource::NalTable, ..Silicon::default() });
    assert_eq!(v.tuning().length, LengthSource::NalTable);
}

#[test]
fn an_absent_or_foreign_block_fails_closed() {
    let m = Machine::new(Silicon { powers_up: false, ..Silicon::default() });
    assert_eq!(m.vepu().bring_up(), Err(VepuError::Unreachable), "and no register was touched");
    let m = Machine::new(Silicon { config: 0, ..Silicon::default() });
    assert_eq!(m.vepu().bring_up(), Err(VepuError::Unreachable));
    assert!(m.log().contains("P0 FAIL"));
    let m = Machine::new(Silicon { output_swap: 0x1234, ..Silicon::default() });
    assert_eq!(m.vepu().bring_up(), Err(VepuError::Probe));
    assert_eq!(m.buffers(), 0);
}

#[test]
fn pictures_ping_pong_their_references_and_number_themselves() {
    let (m, mut v) = Machine::up(Silicon::default());
    let mut keys = vec![];
    for i in 0..5 {
        let (e, out) = encode(&mut v, &Request { force_key: i == 3, ..DESKTOP }).unwrap();
        keys.push(e.key);
        let slice_at = if e.key { out.len() - 5000 } else { 0 };
        assert_eq!(e.key, out[4] == 0x67);
        assert_eq!(read_slice_start(&out[slice_at..]).unwrap().nal_type, if e.key { 5 } else { 1 });
    }
    assert_eq!(keys, [true, false, false, true, false]);
    let started = m.0.borrow().started.clone();
    assert_eq!(started.iter().map(|s| s.frame_num).collect::<Vec<_>>(), [0, 1, 2, 0, 1]);
    assert_eq!([started[0].idr_pic_id, started[3].idr_pic_id], [0, 1], "consecutive IDRs differ");
    for pair in started.windows(2) {
        assert_eq!(pair[1].reference, pair[0].recon, "each picture refers to the one before it");
        assert_ne!(pair[1].recon, pair[1].reference);
    }
    assert!(started.iter().all(|s| s.input == 0x8000_0000 && s.row_length == 1712), "the padded frame is read in place");
    assert!(m.log().contains("[vepu] first IDR 1708x1080") && m.log().contains("[vepu] first P NAL: 00 00 00 01 21"));
}

#[test]
fn a_new_size_starts_over_and_gives_the_old_buffers_back() {
    let (m, mut v) = Machine::up(Silicon::default());
    encode(&mut v, &DESKTOP).unwrap();
    assert!(!encode(&mut v, &DESKTOP).unwrap().0.key);
    let small = Request { width: 1280, height: 720, stride_bytes: 5120, len: 5120 * 720, ..DESKTOP };
    assert!(encode(&mut v, &small).unwrap().0.key);
    assert_eq!(m.buffers(), 5);
    for bad in [
        Request { width: 1366, ..DESKTOP }, Request { width: 128, height: 96, ..DESKTOP }, Request { stride_bytes: 6828, ..DESKTOP },
        Request { stride_bytes: 6834, ..DESKTOP }, Request { len: DESKTOP.len - 6848, ..DESKTOP }, Request { bus: 0xffff_0000, ..DESKTOP },
        Request { bus: u64::MAX, ..DESKTOP }, Request { bus: 0x8000_0004, ..DESKTOP },
    ] {
        assert!(matches!(encode(&mut v, &bad), Err(VepuError::BadPicture(_))), "{bad:?}");
    }
}

#[test]
fn a_failed_picture_resets_the_engine_and_the_next_is_an_idr() {
    let faults = [
        (Fate::Error(regs::STATUS_BUS), VepuError::Bus), (Fate::Error(regs::STATUS_FULL), VepuError::BufferFull),
        (Fate::Error(regs::STATUS_TIMEOUT), VepuError::HardwareTimeout), (Fate::Error(regs::STATUS_FUSE | regs::STATUS_READY), VepuError::Fuse),
        (Fate::Hangs, VepuError::Deadline),
    ];
    for soft_reset_works in [true, false] {
        let (m, mut v) = Machine::up(Silicon { soft_reset_works, ..Silicon::default() });
        encode(&mut v, &DESKTOP).unwrap();
        for (fate, error) in faults {
            assert!(!encode(&mut v, &DESKTOP).unwrap().0.key);
            m.0.borrow_mut().fate = fate;
            assert_eq!(encode(&mut v, &DESKTOP).map(|_| ()), Err(error));
            m.0.borrow_mut().fate = Fate::Done;
            assert!(encode(&mut v, &DESKTOP).unwrap().0.key, "after {error:?}");
        }
    }
    // Lost output is lost to the viewer's decoder too.
    let (_m, mut v) = Machine::up(Silicon::default());
    encode(&mut v, &DESKTOP).unwrap();
    assert_eq!(v.encode(&DESKTOP, 100, &mut |_, _| true), Err(VepuError::Output));
    assert_eq!(v.encode(&DESKTOP, 1 << 20, &mut |_, _| false), Err(VepuError::Output));
    assert!(encode(&mut v, &DESKTOP).unwrap().0.key);
}

#[test]
fn an_engine_that_cannot_be_stopped_keeps_its_buffers() {
    let (m, mut v) = Machine::up(Silicon { soft_reset_works: false, cru_reset_works: false, ..Silicon::default() });
    encode(&mut v, &DESKTOP).unwrap();
    m.0.borrow_mut().fate = Fate::Hangs;
    assert_eq!(encode(&mut v, &DESKTOP).map(|_| ()), Err(VepuError::Deadline));
    assert!(v.is_dead());
    let started = m.0.borrow().started.len();
    assert_eq!(encode(&mut v, &DESKTOP).map(|_| ()), Err(VepuError::Dead));
    assert_eq!(m.0.borrow().started.len(), started, "it is left alone");
    drop(v);
    assert_eq!(m.buffers(), 5, "memory it may still write is never reused");
}

#[test]
fn the_rate_follows_the_target() {
    let (m, mut v) = Machine::up(Silicon::default());
    m.0.borrow_mut().picture_bytes = 400_000;
    for _ in 0..8 {
        encode(&mut v, &DESKTOP).unwrap();
    }
    let qps: Vec<u32> = m.0.borrow().started.iter().map(|s| s.qp).collect();
    assert_eq!(qps, [26, 26, 29, 32, 35, 38, 41, 42]);
}

#[test]
fn quiesce_waits_for_a_picture_or_resets() {
    let (m, mut v) = Machine::up(Silicon::default());
    assert!(quiesce(&m, &m, 40_000_000), "an idle engine");
    m.0.borrow_mut().fate = Fate::Hangs;
    let words = [(103, 0x30), (109, 0x1400)];
    words.iter().for_each(|(n, w)| m.w32(regs::swreg(*n), *w));
    (120..184).for_each(|n| m.w32(regs::swreg(n), 1));
    m.w32(regs::swreg(103), 0x0440_6a71);
    let before = m.now_ns();
    assert!(quiesce(&m, &m, 40_000_000));
    assert!((40_000_000..42_000_000).contains(&(m.now_ns() - before)));
    assert_eq!(m.r32(regs::swreg(103)) & 1, 0);
    m.0.borrow_mut().silicon.soft_reset_works = false;
    words.iter().for_each(|(n, w)| m.w32(regs::swreg(*n), *w));
    (120..184).for_each(|n| m.w32(regs::swreg(n), 1));
    m.w32(regs::swreg(103), 0x0440_6a71);
    assert!(!quiesce(&m, &m, 1_000_000), "a stranded engine asks for a full reset");
    m.0.borrow_mut().silicon.soft_reset_works = true;
    m.0.borrow_mut().fate = Fate::Done;
    let _ = encode(&mut v, &DESKTOP);
}
