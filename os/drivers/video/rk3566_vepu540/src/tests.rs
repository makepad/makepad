//! The driver on a mock of the encoder, its MMUs, and the power and clock controllers.

use crate::encoder::{choose, Job, Layout, Purpose, TONES};
use crate::regs::*;
use crate::*;
use makepad_os_video_codec::h264::sps_pps::{Pps, Sps};
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;
use std::vec::Vec;

const MEMORY_BUS: u32 = 0x1000_0000;
const SOURCE_BUS: u32 = 0x2000_0000;
const QVGA: PicSize = size(320, 180);
const VGA: PicSize = size(640, 480);

const fn size(width: u32, height: u32) -> PicSize {
    match PicSize::new(width, height) {
        Ok(size) => size,
        Err(_) => panic!("size"),
    }
}

/// How the mock's silicon answers what the specification leaves open, and what goes wrong in it.
#[derive(Clone, Copy, Default)]
struct Silicon {
    stream_swap: u8,
    length_in_bits: bool,
    /// The length register leaves out the start code.
    short_length: bool,
    equal_pointers_mean_full: bool,
    mask_enables: bool,
    /// Bytes of zeros written behind the stream.
    padding: usize,
    /// Bytes written to the header, the body and the down-sampled picture.
    touched: [u32; 3],
    /// Bytes more in the slices of the first pictures. They also count as errors.
    extra: [usize; 4],
    /// What a single slice needs for a right prediction from the row above.
    top_row: TopRow,
    /// Bytes written to the header for each macroblock with slices across lines.
    header_bytes: u32,
    /// Starts no slice but the first.
    no_split: bool,
    /// The bits that some layer 2 words keep. The others keep all.
    layer2_masks: &'static [(u32, u32)],
    /// Layer 2 words and their values after a reset.
    layer2_reset: &'static [(u32, u32)],
    /// Leaves out the part of the squared errors above 32 bits.
    no_high_errors: bool,
    /// From the first hang on, the encoder cannot be stopped.
    stuck_bus_late: bool,
    /// Encoder registers and their values after a reset.
    stale: &'static [(u32, u32)],
    /// A layer 2 word that ignores a 0, or none.
    stuck_layer2: u32,
    stuck_paging: bool,
    stuck_bus: bool,
    stuck_clear: bool,
    stuck_power: bool,
    wrong_version: bool,
    /// For one picture only, after `good_before_fault` others.
    fault: Fault,
    good_before_fault: usize,
}

/// The default, for constants.
const SILICON: Silicon = Silicon {
    stream_swap: 0, length_in_bits: false, short_length: false, equal_pointers_mean_full: false, mask_enables: false, padding: 0,
    touched: [0; 3], extra: [0; 4], top_row: TopRow::Kept, header_bytes: 0, no_split: false, layer2_masks: &[], layer2_reset: &[], no_high_errors: false,
    stuck_bus_late: false, stale: &[], stuck_layer2: 0, stuck_paging: false, stuck_bus: false, stuck_clear: false, stuck_power: false,
    wrong_version: false, fault: Fault::None, good_before_fault: 0,
};

/// When the encoder writes the memory that the row below is predicted from.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum TopRow {
    /// In every picture.
    #[default]
    Kept,
    /// Only with slices across lines.
    AcrossLines,
    /// And only for a picture that others may refer to.
    AcrossLinesReferenced,
    /// It holds the grey of an earlier picture for good.
    Frozen,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Fault {
    #[default]
    None,
    Hang,
    /// Finishes, but the interrupt controller sees nothing.
    LostInterrupt,
    /// These status bits, and this bus state.
    Status(u32, u32),
    StreamFull,
    MmuPageFault,
    WrongQp,
    MissingMacroblock,
    /// Writes one byte at this offset in the work memory.
    Overrun(u32),
    GarbageStream,
}

/// What a layer 2 word holds after a reset.
const LAYER2_GARBAGE: u32 = 0x00de_ad01;

struct Hw {
    silicon: Silicon,
    now: u64,
    regs: BTreeMap<u32, u32>,
    layer2: BTreeMap<u32, u32>,
    writes: Vec<(u32, u32)>,
    encoder_accesses: usize,
    line: bool,
    waits: usize,
    pictures: usize,
    /// Layer 2 at each start.
    layer2_at_start: Vec<BTreeMap<u32, u32>>,
    memory: Rc<RefCell<Vec<u8>>>,
    source: Rc<RefCell<Vec<u8>>>,
    /// The luma, Cb and Cr that the rows below the first are predicted from. No reset clears it.
    top_row: [u8; 3],
    /// The CPU has cleaned its caches since it last wrote to a buffer, and since the last picture.
    cleaned: Rc<Cell<bool>>,
}

impl Hw {
    fn get(&self, address: u32) -> u32 {
        self.regs.get(&address).copied().unwrap_or(0)
    }

    fn encoder(&self, offset: u32) -> u32 {
        self.get(ENCODER + offset)
    }

    fn set(&mut self, offset: u32, value: u32) {
        self.regs.insert(ENCODER + offset, value);
    }

    fn reset_encoder(&mut self) {
        self.regs.retain(|address, _| address & !0xfff != ENCODER);
        self.set(VERSION, if self.silicon.wrong_version { 0x1234 } else { VERSION_VEPU540 });
        self.set(MOTION_PREDICTORS, MOTION_PREDICTORS_RESET);
        self.regs.insert(MMU0 + MMU_STATUS, 0x18);
        self.regs.insert(MMU1 + MMU_STATUS, 0x18);
        for (offset, value) in self.silicon.stale {
            self.set(*offset, *value);
        }
        self.layer2 = words(&LAYER2_RANGES).map(|address| (address, LAYER2_GARBAGE)).collect();
        self.layer2.extend(self.silicon.layer2_reset.iter().copied());
    }

    fn check_reachable(&mut self, address: u32) {
        if address & !0xfff != ENCODER {
            return;
        }
        self.encoder_accesses += 1;
        assert_eq!(self.get(PMU_POWER_STATE) & PD_OFF, 0, "the encoder is off");
        assert_eq!(self.get(PMU_BUS_IDLE_STATE) & PD_BUS_IDLE, 0, "the encoder's bus is idle");
        assert_eq!(self.get(CRU_GATE) & GATES, 0, "the encoder has no clock");
        assert_eq!(self.get(CRU_RESET) & (RESET_ENCODER | RESET_INTERCONNECT), 0, "the encoder is in reset");
    }

    fn write(&mut self, address: u32, value: u32) {
        assert_eq!(address % 4, 0);
        self.check_reachable(address);
        self.writes.push((address, value));
        match address {
            PMU_BUS_IDLE_REQUEST | PMU_POWER_GATE | CRU_GATE | CRU_RESET => {
                let mask = value >> 16;
                let new = self.get(address) & !mask | value & mask;
                self.regs.insert(address, new);
                if address == PMU_POWER_GATE && !self.silicon.stuck_power {
                    self.regs.insert(PMU_POWER_STATE, new);
                }
                if address == PMU_BUS_IDLE_REQUEST && !self.silicon.stuck_bus {
                    for status in [PMU_BUS_IDLE_ACK, PMU_BUS_IDLE_STATE] {
                        let other = self.get(status) & !PD_BUS_IDLE;
                        self.regs.insert(status, other | new & PD_BUS_IDLE);
                    }
                }
                if address == CRU_RESET {
                    assert_eq!(new & RESET_INTERCONNECT, 0);
                    if new & RESET_ENCODER != 0 {
                        self.reset_encoder();
                    }
                }
            }
            _ if address == MMU0 + MMU_COMMAND || address == MMU1 + MMU_COMMAND => {
                let status = address - MMU_COMMAND + MMU_STATUS;
                let now = self.get(status);
                let new = match value {
                    _ if self.silicon.stuck_paging => now,
                    MMU_CMD_STALL if now & MMU_FAULT != 0 => now,
                    MMU_CMD_STALL => now | MMU_STALLED,
                    MMU_CMD_RESET => 0x18,
                    MMU_CMD_PAGING_OFF => {
                        assert_ne!(now & MMU_STALLED, 0, "paging must be stalled first");
                        now & !MMU_PAGING
                    }
                    MMU_CMD_END_STALL => now & !MMU_STALLED,
                    _ => panic!("MMU command {value}"),
                };
                self.regs.insert(status, new);
            }
            _ if address >= ENCODER => self.write_encoder(address - ENCODER, value),
            _ => panic!("write to {address:#x}"),
        }
    }

    fn write_encoder(&mut self, offset: u32, value: u32) {
        match offset {
            INT_CLEAR => self.set(INT_STATUS, self.encoder(INT_STATUS) & !value),
            CLEAR => {
                assert_eq!(value, CLEAR_SAFE);
                if !self.silicon.stuck_clear {
                    self.set(INT_STATUS, self.encoder(INT_STATUS) | INT_CLEAR_DONE);
                }
            }
            START => {
                assert_eq!(value, START_ONE_PICTURE);
                self.start();
            }
            LAYER2_WRITE => {
                let address = self.encoder(LAYER2_ADDRESS);
                assert_eq!(address % 4, 0, "every word has its own address");
                if value != 0 || address == 0 || address != self.silicon.stuck_layer2 {
                    let mask = self.silicon.layer2_masks.iter().find(|word| word.0 == address).map_or(u32::MAX, |word| word.1);
                    self.layer2.insert(address, value & mask);
                }
            }
            _ => self.set(offset, value),
        }
    }

    fn store(&self, bus: u32, bytes: &[u8]) {
        for (i, byte) in bytes.iter().enumerate() {
            self.memory.borrow_mut()[(bus - MEMORY_BUS) as usize + i] = *byte;
        }
    }

    /// The first luma, Cb and Cr of the source.
    fn source_tone(&self) -> [u8; 3] {
        let source = self.source.borrow();
        let [luma, chroma] = [SOURCE_LUMA, SOURCE_CHROMA].map(|register| self.encoder(register).checked_sub(SOURCE_BUS).map(|at| at as usize));
        let chroma = chroma.map_or([0x80; 2], |at| [source[at], source[at + 1]]);
        [source[luma.unwrap()], chroma[0], chroma[1]]
    }

    fn start(&mut self) {
        assert!(self.cleaned.replace(false), "the buffers were not cleaned");
        assert_eq!(self.encoder(INT_ENABLE), INT_CAUSES);
        let fault = match self.silicon.good_before_fault.checked_sub(1) {
            Some(left) => {
                self.silicon.good_before_fault = left;
                Fault::None
            }
            None => std::mem::take(&mut self.silicon.fault),
        };
        let extra = self.silicon.extra.get(self.pictures).copied().unwrap_or(0);
        self.pictures += 1;
        self.layer2_at_start.push(self.layer2.clone());
        let stream = self.encoder(STREAM_START);
        self.set(STREAM_POSITION, stream);
        if fault == Fault::Hang {
            self.set(WORKING, 1);
            if self.silicon.stuck_bus_late {
                (self.silicon.stuck_bus, self.silicon.stuck_clear) = (true, true);
            }
            return;
        }
        let size = self.encoder(SIZE);
        let macroblocks = ((size & 0x1ff) + 1) / 2 * (((size >> 16 & 0x1ff) + 1) / 2);
        let qp = self.encoder(PICTURE) >> 8 & 0x3f;
        let split = self.encoder(SLICE_SPLIT);
        let wide = (size & 0x1ff) + 1 >> 1;
        let in_rows = split != 0;
        let across = self.encoder(SLICE_LINES) == SLICE_ACROSS_LINES;
        let tone = self.source_tone();
        if match self.silicon.top_row {
            TopRow::Kept => true,
            TopRow::AcrossLines => across,
            TopRow::AcrossLinesReferenced => across && self.encoder(PICTURE) & PICTURE_REFERENCED != 0,
            TopRow::Frozen => false,
        } {
            self.top_row = tone;
        }
        // The errors of a wrong prediction, and the coefficients against them.
        let (errors, extra) = if in_rows || self.top_row == tone { (0, extra) } else { (1792, extra + 221) };
        let mut slice = if in_rows && !self.silicon.no_split {
            assert_eq!((split >> 16, split & 0x7), (wide - 1, 3), "a row for each slice");
            assert!(split >> 3 & 0x3ff > macroblocks / wide && split & 0xe000 == 0);
            row_slices(self.encoder(SLICE1), qp, wide, macroblocks / wide)
        } else {
            idr_slice(self.encoder(SLICE1), qp, macroblocks as usize)
        };
        slice.resize(slice.len() + extra, 0x77);
        let length = slice.len();
        match fault {
            Fault::GarbageStream => slice.fill(0x55),
            Fault::Overrun(offset) => self.store(MEMORY_BUS + offset, &[0]),
            _ => {}
        }
        for (register, bytes) in [WRITE_HEADER, WRITE_BODY, WRITE_SMALL].into_iter().zip(self.silicon.touched) {
            self.store(self.encoder(register), &std::vec![0; bytes as usize]);
        }
        if across {
            self.store(self.encoder(WRITE_HEADER), &std::vec![0; (self.silicon.header_bytes * macroblocks) as usize]);
        }
        slice.resize(length + self.silicon.padding, 0);
        let swap = (self.silicon.stream_swap ^ (self.encoder(BYTE_ORDER) >> SWAP_STREAM_SHIFT) as u8) as usize;
        for (i, byte) in slice.iter().enumerate() {
            self.store(stream + (i ^ swap) as u32, &[*byte]);
        }
        let counted = (length - if self.silicon.short_length { 4 } else { 0 }) as u32;
        self.set(STREAM_LENGTH, if self.silicon.length_in_bits { counted * 8 } else { counted });
        self.set(STREAM_POSITION, stream + length as u32);
        self.set(QP_SUM, if self.silicon.no_high_errors { 0 } else { 0x12 << 24 } | macroblocks * if fault == Fault::WrongQp { qp + 1 } else { qp });
        for (offset, value) in [
            (SSE_LOW, extra as u32 + errors), (SOURCE_COMPLEXITY, 7), (SLICES, 0x41),
            (INTRA_16X16, 0x1_0000 | 90), (INTRA_8X8, 0x4_0000 | 2), (INTRA_4X4, 0x10_0000 | 64),
        ] {
            self.set(offset, value);
        }
        self.set(QP_BLOCKS + 4 * qp, macroblocks * 4);
        self.set(MACROBLOCKS, macroblocks - u32::from(fault == Fault::MissingMacroblock));
        let pointers_full = self.silicon.equal_pointers_mean_full && self.encoder(STREAM_READ) == self.encoder(STREAM_WRITE);
        let (status, bus) = match fault {
            Fault::Status(status, bus) => (status, bus),
            Fault::StreamFull => (INT_STREAM_FULL, 0),
            Fault::MmuPageFault => {
                self.regs.insert(MMU0 + MMU_STATUS, 0x18 | MMU_FAULT);
                self.regs.insert(MMU0 + MMU_FAULT_ADDRESS, 0xdead_0000);
                (bit(6), 1 << 16)
            }
            _ if pointers_full => {
                self.set(STREAM_POSITION, stream);
                (INT_STREAM_FULL, 0)
            }
            _ => (INT_PICTURE_DONE, 0),
        };
        self.set(INT_STATUS, status);
        self.set(BUS_STATE, bus);
        let mask = self.encoder(INT_MASK);
        let passes = if self.silicon.mask_enables { mask } else { !mask };
        self.line = status & self.encoder(INT_ENABLE) & passes != 0 && fault != Fault::LostInterrupt;
    }
}

/// The only slice of an IDR.
fn idr_slice(idr_pic_id: u32, qp: u32, macroblocks: usize) -> Vec<u8> {
    slice_from(0, idr_pic_id, qp, macroblocks)
}

/// The slices of an IDR, one for each row.
fn row_slices(idr_pic_id: u32, qp: u32, wide: u32, rows: u32) -> Vec<u8> {
    (0..rows).flat_map(|row| slice_from(row * wide, idr_pic_id, qp, wide as usize)).collect()
}

/// A slice NAL of an IDR with its start code, and a stand-in for the coded macroblocks.
fn slice_from(first: u32, idr_pic_id: u32, qp: u32, macroblocks: usize) -> Vec<u8> {
    fn code(bits: &mut Vec<bool>, count: u32, value: u32) {
        bits.extend((0..count).rev().map(|shift| value >> shift & 1 == 1));
    }
    fn ue(bits: &mut Vec<bool>, value: u32) {
        let width = (value + 1).ilog2();
        code(bits, 2 * width + 1, value + 1);
    }
    let mut bits = Vec::new();
    for value in [first, 2, 0] {
        ue(&mut bits, value);
    }
    code(&mut bits, 8, 0);
    ue(&mut bits, idr_pic_id);
    code(&mut bits, 8 + 2, 0);
    ue(&mut bits, if qp > 26 { (qp - 26) * 2 - 1 } else { (26 - qp) * 2 });
    for _ in 0..3 {
        ue(&mut bits, 0);
    }
    while bits.len() % 8 != 0 {
        bits.push(true);
    }
    let mut nal = std::vec![0, 0, 0, 1, 0x65];
    let mut zeros = 0;
    for byte in bits.chunks(8).map(|bits| bits.iter().fold(0u8, |byte, bit| byte << 1 | u8::from(*bit))) {
        if zeros == 2 && byte <= 3 {
            nal.push(3);
            zeros = 0;
        }
        zeros = if byte == 0 { zeros + 1 } else { 0 };
        nal.push(byte);
    }
    nal.extend((0..macroblocks).map(|i| 0x10 | i as u8 & 7));
    nal
}

struct Mmio(Rc<RefCell<Hw>>);
struct Line(Rc<RefCell<Hw>>);
struct Time(Rc<RefCell<Hw>>);

impl VepuMmio for Mmio {
    fn read32(&mut self, address: u32) -> u32 {
        let mut hw = self.0.borrow_mut();
        hw.check_reachable(address);
        if address == ENCODER + LAYER2_READ {
            let at = hw.encoder(LAYER2_ADDRESS);
            return hw.layer2.get(&at).copied().unwrap_or(0);
        }
        hw.get(address)
    }

    fn write32(&mut self, address: u32, value: u32) {
        self.0.borrow_mut().write(address, value);
    }

    fn dma_barrier(&mut self) {}
}

impl VepuIrq for Line {
    fn wait_frame_done(&mut self, timeout_ns: u64, mut ready: impl FnMut() -> bool) -> bool {
        self.0.borrow_mut().waits += 1;
        let ready = ready();
        let mut hw = self.0.borrow_mut();
        let fired = std::mem::take(&mut hw.line) && ready;
        hw.now += if fired { 8_000_000 } else { timeout_ns };
        fired
    }
}

impl VepuClock for Time {
    fn now_ns(&mut self) -> u64 {
        self.0.borrow().now
    }

    fn delay_us(&mut self, us: u32) {
        assert!(us <= 1000, "only short waits");
        self.0.borrow_mut().now += u64::from(us) * 1000;
    }
}

struct Dma {
    bus: u64,
    bytes: Rc<RefCell<Vec<u8>>>,
    cleaned: Rc<Cell<bool>>,
}

impl VepuDma for Dma {
    fn bus(&self) -> u64 {
        self.bus
    }
    fn len(&self) -> usize {
        self.bytes.borrow().len()
    }
    fn read(&self, offset: usize, to: &mut [u8]) {
        to.copy_from_slice(&self.bytes.borrow()[offset..][..to.len()]);
    }
    fn fill(&mut self, offset: usize, len: usize, byte: u8) {
        self.cleaned.set(false);
        self.bytes.borrow_mut()[offset..][..len].fill(byte);
    }
    fn write(&mut self, offset: usize, from: &[u8]) {
        self.cleaned.set(false);
        self.bytes.borrow_mut()[offset..][..from.len()].copy_from_slice(from);
    }
    fn clean(&mut self, offset: usize, len: usize) {
        assert!(offset + len <= self.len());
        self.cleaned.set(true);
    }
    fn invalidate(&mut self, offset: usize, len: usize) {
        assert!(offset + len <= self.len());
    }
}

struct Rig {
    hw: Rc<RefCell<Hw>>,
    vepu: Vepu<Mmio, Dma, Line, Time>,
    source: Dma,
    out: Vec<u8>,
}

impl Rig {
    /// The state in which the loader left the robot, with work memory for pictures up to `largest`.
    fn new(silicon: Silicon, largest: PicSize) -> Self {
        let memory = Rc::new(RefCell::new(std::vec![0; Vepu::<Mmio, Dma, Line, Time>::memory_bytes(largest)]));
        let cleaned = Rc::new(Cell::new(false));
        let regs = [
            (PMU_BUS_IDLE_ACK, 0x6), (PMU_BUS_IDLE_STATE, 0x6), (PMU_POWER_STATE, 0x3), (PMU_POWER_GATE, 0x3),
            (CRU_SELECT_BUS, 0x0203), (CRU_SELECT_CORE, 0x0003), (CRU_GPLL0, 0x2063), (CRU_GPLL1, 0x1441),
        ];
        let pixels = Rc::new(RefCell::new(std::vec![0x80; 640 * 480 * 4]));
        let mut hw = Hw {
            silicon, now: 0, regs: regs.into(), layer2: BTreeMap::new(), writes: Vec::new(), encoder_accesses: 0,
            line: false, waits: 0, pictures: 0, layer2_at_start: Vec::new(), memory: memory.clone(),
            source: pixels.clone(), top_row: [0x80; 3], cleaned: cleaned.clone(),
        };
        hw.reset_encoder();
        let hw = Rc::new(RefCell::new(hw));
        let dma = Dma { bus: MEMORY_BUS.into(), bytes: memory, cleaned: cleaned.clone() };
        let vepu = Vepu::new(Mmio(hw.clone()), dma, Line(hw.clone()), Time(hw.clone()));
        let source = Dma { bus: SOURCE_BUS.into(), bytes: pixels, cleaned };
        Self { hw, vepu, source, out: std::vec![0; 1 << 16] }
    }

    fn ready(largest: PicSize) -> Self {
        let mut rig = Self::new(Silicon::default(), largest);
        rig.vepu.power_up_and_init().unwrap();
        rig.h1().unwrap();
        rig.hw.borrow_mut().writes.clear();
        rig
    }

    fn h1(&mut self) -> Result<H1Report, VepuError> {
        self.vepu.calibrate_h1(&mut self.source, &mut self.out)
    }

    fn encode(&mut self, picture: Source) -> Result<Encoded, VepuError> {
        self.vepu.encode_idr(&mut self.source, &picture, 26, &mut self.out)
    }

    fn set(&self, address: u32, value: u32) {
        self.hw.borrow_mut().regs.insert(address, value);
    }

    fn writes(&self) -> Vec<(u32, u32)> {
        self.hw.borrow().writes.clone()
    }
}

#[test]
fn the_probe_reads_only_the_power_and_clock_controllers() {
    let mut rig = Rig::new(Silicon::default(), QVGA);
    rig.set(PMU_POWER_STATE, 0xb);
    rig.set(PMU_POWER_GATE, 0xb);
    let state = rig.vepu.probe_state();
    assert!(!state.powered() && state.bus_active());
    assert_eq!(state.clock_hz(), [Some(297_000_000); 2]);
    assert_eq!((state.power_state, state.gpll), (0xb, GPLL_1188_MHZ));
    assert!(rig.writes().is_empty());
    assert_eq!(rig.hw.borrow().encoder_accesses, 0);
    assert_eq!(rig.vepu.state(), State::Off);
}

#[test]
fn power_comes_up_by_masked_writes_in_order() {
    let mut rig = Rig::new(Silicon::default(), QVGA);
    for (address, value) in [
        (PMU_POWER_STATE, 0xb), (PMU_POWER_GATE, 0xb), (PMU_BUS_IDLE_REQUEST, 0x80),
        (PMU_BUS_IDLE_ACK, 0x86), (PMU_BUS_IDLE_STATE, 0x86), (CRU_GATE, 0x1db),
    ] {
        rig.set(address, value);
    }
    let found = rig.vepu.power_up_and_init().unwrap();
    assert_eq!(found.version, 0x5060_0311);
    assert!(!found.before.powered() && found.after.powered() && found.after.bus_active());
    assert_eq!((found.after.power_gate, found.after.bus_idle_state), (0x3, 0x6), "other domains are left alone");
    let writes = rig.writes();
    assert_eq!(writes[..7], [
        (0xfdd2_0360, 0x01db_0000), (0xfdd9_00a0, 0x0008_0000), (0xfdd9_0050, 0x0080_0000),
        (0xfdd2_044c, 0x0038_0038), (0xfdd2_044c, 0x0038_0000), (0xfdf4_0f1c, 0), (0xfdf4_0f5c, 0),
    ]);
    // Nothing of the probe or of what the reset left stays in layer 2 but the clock gating, and no word shares an
    // address write.
    let hw = rig.hw.borrow();
    assert!(hw.layer2.iter().all(|(address, value)| *value == if *address == 0x400 { LAYER2_GARBAGE } else { 0 }));
    let probe = writes.iter().position(|write| *write == (0xfdf4_03f4, LAYER2_PROBE_VALUE)).unwrap();
    let filled: Vec<_> = writes[probe + 1..].windows(2).filter(|pair| pair[1].0 == 0xfdf4_03f4).map(|pair| pair[0]).collect();
    assert_eq!(filled, (0x004..=0x30c).step_by(4).chain([0x400]).map(|address| (0xfdf4_03f0, address)).collect::<Vec<_>>());
    assert_eq!(rig.vepu.state(), State::Ready);
}

#[test]
fn a_running_domain_gets_no_power_writes() {
    let mut rig = Rig::new(Silicon::default(), QVGA);
    rig.vepu.power_up_and_init().unwrap();
    assert!(!rig.writes().iter().any(|(address, _)| matches!(*address, PMU_POWER_GATE | PMU_BUS_IDLE_REQUEST)));
}

#[test]
fn power_goes_off_by_masked_writes_in_order_and_the_calibration_stays() {
    let picture = Source::nv12(QVGA, ColourRange::Full);
    let mut rig = Rig::ready(QVGA);
    let calibration = rig.vepu.calibration();
    assert_eq!(rig.vepu.power_down(), Ok(()));
    assert_eq!(rig.writes(), [(0xfdd9_0050, 0x0080_0080), (0xfdd9_00a0, 0x0008_0008)]);
    assert!(rig.vepu.state() == State::Off && !rig.vepu.probe_state().powered());
    assert_eq!(rig.encode(picture), Err(VepuError::NotReady));
    assert_eq!((rig.vepu.power_down(), rig.writes().len()), (Ok(()), 2), "off is off");
    rig.vepu.power_up_and_init().unwrap();
    assert_eq!(rig.vepu.calibration(), calibration);
    rig.encode(picture).unwrap();
}

#[test]
fn an_encoder_that_does_not_go_off_is_dead() {
    // A working encoder keeps its power, as does one whose bus does not come to rest.
    let ok = Silicon::default();
    for (silicon, working, error, writes) in [
        (ok, 1, VepuError::Busy { working: 1, status: 0 }, 0),
        (Silicon { stuck_bus: true, ..ok }, 0, VepuError::Power { address: PMU_BUS_IDLE_ACK, found: 0x6 }, 1),
        (Silicon { stuck_power: true, ..ok }, 0, VepuError::Power { address: PMU_POWER_STATE, found: 0x3 }, 2),
    ] {
        let mut rig = Rig::ready(QVGA);
        rig.hw.borrow_mut().silicon = silicon;
        rig.set(ENCODER + WORKING, working);
        assert_eq!(rig.vepu.power_down(), Err(error));
        let cut = rig.writes().iter().any(|(address, _)| *address == PMU_POWER_GATE);
        assert_eq!((rig.vepu.state(), rig.vepu.probe_state().powered(), cut), (State::Dead, writes < 2, writes == 2));
        let accesses = rig.hw.borrow().encoder_accesses;
        assert_eq!((rig.vepu.power_down(), rig.vepu.power_up_and_init()), (Err(VepuError::Dead), Err(VepuError::Dead)));
        assert_eq!((rig.writes().len(), rig.hw.borrow().encoder_accesses), (writes, accesses), "left alone");
    }
}

#[test]
fn what_failed_halfway_goes_off_too() {
    let ok = Silicon::default();
    let off = [(PMU_POWER_STATE, 0xb), (PMU_POWER_GATE, 0xb)];
    let idle = [(PMU_BUS_IDLE_ACK, 0x86), (PMU_BUS_IDLE_STATE, 0x86)];
    for (silicon, changes) in [(Silicon { wrong_version: true, ..ok }, off), (Silicon { stuck_bus: true, ..ok }, idle)] {
        let mut rig = Rig::new(silicon, QVGA);
        rig.hw.borrow_mut().reset_encoder();
        for (address, value) in changes {
            rig.set(address, value);
        }
        rig.vepu.power_up_and_init().unwrap_err();
        assert!(rig.vepu.state() == State::Off && rig.vepu.probe_state().powered());
        // The mock panics at an access to the encoder behind an idle bus.
        assert_eq!(rig.vepu.power_down(), Ok(()));
        assert!(rig.vepu.state() == State::Off && !rig.vepu.probe_state().powered());
        rig.hw.borrow_mut().silicon = ok;
        rig.vepu.power_up_and_init().unwrap();
    }

    // A recovery that fails.
    let mut rig = Rig::ready(QVGA);
    rig.hw.borrow_mut().silicon = Silicon { wrong_version: true, fault: Fault::Hang, ..ok };
    assert_eq!(rig.encode(Source::nv12(QVGA, ColourRange::Full)), Err(VepuError::Deadline));
    assert!(rig.vepu.state() == State::Off && rig.vepu.probe_state().powered());
    assert_eq!(rig.vepu.power_down(), Ok(()));
    assert!(!rig.vepu.probe_state().powered());

    // Nothing was taken over yet.
    let mut rig = Rig::new(ok, QVGA);
    rig.set(CRU_GPLL0, 0x2064);
    rig.vepu.power_up_and_init().unwrap_err();
    assert!(rig.vepu.power_down() == Ok(()) && rig.writes().is_empty() && rig.vepu.probe_state().powered());
}

#[test]
fn bring_up_stops_at_the_first_mismatch() {
    let bring_up = |silicon, changes: &[(u32, u32)]| {
        let mut rig = Rig::new(silicon, QVGA);
        for (address, value) in changes {
            rig.set(*address, *value);
        }
        let error = rig.vepu.power_up_and_init().unwrap_err();
        assert_eq!(rig.vepu.state(), State::Off);
        assert_eq!(rig.h1(), Err(VepuError::NotReady));
        let touched = rig.hw.borrow().encoder_accesses != 0;
        (error, touched)
    };
    let ok = Silicon::default();
    let off = [(PMU_POWER_STATE, 0xb), (PMU_POWER_GATE, 0xb)];
    assert_eq!(bring_up(Silicon { stuck_power: true, ..ok }, &off), (VepuError::Power { address: PMU_POWER_STATE, found: 0xb }, false));
    let idle = [(PMU_BUS_IDLE_ACK, 0x80)];
    assert_eq!(bring_up(Silicon { stuck_bus: true, ..ok }, &idle), (VepuError::Power { address: PMU_BUS_IDLE_ACK, found: 0x80 }, false));
    // 396 MHz, another PLL, and a GPLL at an unknown rate.
    for (address, value, select) in
        [(CRU_SELECT_CORE, 0x2, CRU_SELECT_CORE), (CRU_SELECT_BUS, 0x243, CRU_SELECT_BUS), (CRU_GPLL0, 0x2064, CRU_SELECT_BUS)]
    {
        let (error, touched) = bring_up(ok, &[(address, value)]);
        assert!(matches!(error, VepuError::ClockRate { address, .. } if address == select) && !touched, "{error:?}");
    }
    assert_eq!(bring_up(Silicon { wrong_version: true, ..ok }, &[]), (VepuError::WrongVersion(0x1234), true));
}

#[test]
fn both_mmus_are_taken_out_of_paging_or_refused() {
    use crate::mmu::bypass;
    for base in [MMU0, MMU1] {
        let rig = Rig::new(Silicon::default(), QVGA);
        rig.set(base + MMU_STATUS, 0x19);
        rig.set(base + MMU_TABLE, 0x5000);
        let found = bypass(&mut Mmio(rig.hw.clone()), &mut Time(rig.hw.clone())).unwrap();
        assert_eq!(found[(base == MMU1) as usize], MmuState { status: 0x19, table: 0x5000, fault_address: 0 });
        let commands: Vec<_> = rig.writes().into_iter().filter(|(address, _)| *address == base + MMU_COMMAND).map(|write| write.1).collect();
        assert_eq!(commands, [2, 1, 3]);

        let rig = Rig::new(Silicon { stuck_paging: true, ..Silicon::default() }, QVGA);
        rig.set(base + MMU_STATUS, 0x19);
        let error = bypass(&mut Mmio(rig.hw.clone()), &mut Time(rig.hw.clone())).unwrap_err();
        assert!(matches!(error, VepuError::Mmu { index, state } if index == (base == MMU1) as usize && state.status == 0x19));
        assert!((1_000_000..1_100_000).contains(&rig.hw.borrow().now));
    }
}

#[test]
fn h1_writes_the_words_of_the_card() {
    let mut rig = Rig::new(Silicon::default(), VGA);
    rig.vepu.power_up_and_init().unwrap();
    rig.hw.borrow_mut().writes.clear();
    let report = rig.h1().unwrap();
    assert_eq!((report.runs, report.start_code), (1, 4));
    assert_eq!(report.calibration, Calibration { length: Some(LengthUnit::Bytes), ..Calibration::UNPROVEN });
    assert_eq!((report.slice.frame_num, report.slice.idr_pic_id, report.slice.qp), (0, 1, 26));
    let status = report.encoded.status;
    assert_eq!((status.interrupt, status.status, status.macroblocks, status.qp_sum, status.qp_blocks), (true, 1, 96, 2496, 384));
    // The picture, and its repeat with the same words.
    assert_eq!(rig.hw.borrow().waits, 2);
    assert_eq!((report.repeat_bytes as usize, report.repeat_sse), (report.encoded.bytes, status.sse));

    let layout = Layout::new(size(192, 128));
    let [a, b] = layout.sets.map(|set| [set.header, set.body, set.small].map(|offset| MEMORY_BUS + offset));
    let stream = MEMORY_BUS + layout.stream;
    let listed = BTreeMap::from([
        (0x030, 0x000f_0017), (0x034, 0x1a14), (0x040, 0x004c_0000), (0x044, 0x58), (0x0cc, 0x69a0_0000),
        (0x114, 0x00c0_00c0), (0x118, SOURCE_BUS), (0x11c, SOURCE_BUS + 192 * 128),
        (0x128, a[0]), (0x12c, a[1]), (0x140, a[2]), (0x130, b[0]), (0x134, b[1]), (0x144, b[2]),
        (0x150, stream), (0x14c, stream + 0x1_0000), (0x154, stream), (0x158, stream),
        (0x164, 0x2300), (0x168, 0x0009_0505), (0x16c, 0x000d_0000), (0x198, 0x948), (0x19c, 0x17),
        (0x1a0, 0x94), (0x1a4, 0x0100_0d00), (0x1a8, 2), (0x1ac, 1),
    ]);
    let writes: Vec<_> = rig.writes().into_iter().map(|(address, value)| (address - ENCODER, value)).collect();
    let (writes, repeat) = writes.split_at(writes.len() / 2);
    assert_eq!(writes, repeat);
    let (setup, control) = writes.split_at(writes.len() - 5);
    // Every setup register that the manuals name is written once, and nothing else is.
    let gaps = [0x17c, 0x180, 0x184, 0x188, 0x18c, 0x190, 0x1bc];
    let mut offsets: Vec<_> = setup.iter().map(|write| write.0).collect();
    offsets.sort_unstable();
    assert_eq!(offsets, (0x030..=0x20c).step_by(4).filter(|offset| !gaps.contains(offset)).collect::<Vec<_>>());
    for (offset, value) in setup {
        assert_eq!(*value, listed.get(offset).copied().unwrap_or(0), "{offset:#x}");
    }
    assert_eq!(setup[setup.len() - 4..].iter().map(|write| write.0).collect::<Vec<_>>(), [0x150, 0x14c, 0x154, 0x158]);
    assert_eq!(control, [(0x018, 0x1ff), (0x014, 0), (0x010, 0x1f5), (0x004, 0x100), (0x018, 1)]);

    let expected = [ParameterSets::new(size(192, 128), ColourRange::Full).as_bytes(), &idr_slice(1, 26, 96)].concat();
    assert_eq!(rig.out[..report.encoded.bytes], expected);
}

#[test]
fn h1_reports_what_the_encoder_counted_and_wrote() {
    // The second run, for the byte order, starts from a fresh pattern.
    for (touched, stream_swap) in [([0, 0, 0], 0), ([1, 30_000, 64], 0), ([384, 36_864, 1536], 7)] {
        let mut rig = Rig::new(Silicon { touched, stream_swap, ..Silicon::default() }, QVGA);
        rig.vepu.power_up_and_init().unwrap();
        let report = rig.h1().unwrap();
        assert_eq!(report.write_touched, touched);
        assert_eq!(report.first_slice, idr_slice(1, 26, 96)[..24]);
        let status = report.encoded.status;
        // The bits above each count are not part of it. The QP sum shares its word with the top of the error sum.
        assert_eq!((status.sse, status.qp_sum), (0x12_0000_0000, 2496));
        assert_eq!((status.madi, status.pnum_i16, status.pnum_i8, status.pnum_i4, status.slices), (7, 90, 2, 64, 1));
    }
}

#[test]
fn h1_codes_its_picture_again_and_looks_into_a_large_one() {
    let plain = (ParameterSets::new(size(192, 128), ColourRange::Full).as_bytes().len() + idr_slice(1, 26, 96).len()) as u32;
    let run = |silicon| {
        let mut rig = Rig::new(silicon, QVGA);
        rig.vepu.power_up_and_init().unwrap();
        let report = rig.h1().unwrap();
        // The delivered stream stays in the output, and the next picture follows it.
        assert_eq!(rig.out[report.encoded.parameter_sets..][..24], report.first_slice);
        assert_eq!(rig.encode(Source::nv12(QVGA, ColourRange::Full)).unwrap().idr_pic_id, 0);
        let writes = rig.writes();
        let of = |offset| writes.iter().filter(|write| write.0 == ENCODER + offset).map(|write| write.1).collect::<Vec<_>>();
        (report, of(MODES), of(SLICE2))
    };
    let sse = |extra: u32| 0x12_0000_0000 + u64::from(extra);

    // At 500 bytes the picture is flat enough.
    let flat = 500 - plain;
    let (report, modes, slice2) = run(Silicon { extra: [flat as usize, 5, 0, 0], ..Silicon::default() });
    assert_eq!((report.encoded.bytes, report.repeat_bytes, report.repeat_sse), (500, plain + 5, sse(5)));
    assert_eq!((report.no_deblock_bytes, report.intra16_bytes, report.variant_error), (0, 0, None));
    assert_eq!((modes, slice2), (std::vec![0x948; 3], std::vec![0; 3]));

    let large = Silicon { extra: [flat as usize + 1, 2000, 300, 400], ..Silicon::default() };
    let (report, modes, slice2) = run(large);
    assert_eq!((report.encoded.bytes, report.repeat_bytes, report.repeat_sse), (501, plain + 2000, sse(2000)));
    assert_eq!((report.no_deblock_bytes, report.no_deblock_sse), (plain + 300, sse(300)));
    assert_eq!((report.intra16_bytes, report.intra16_sse, report.variant_error), (plain + 400, sse(400), None));
    assert_eq!((modes, slice2), (std::vec![0x948, 0x948, 0x948, 0x1948, 0x948], std::vec![0, 0, 0x800, 0, 0]));

    // A variant that fails is reported, and the rest goes on.
    let (report, ..) = run(Silicon { fault: Fault::Hang, good_before_fault: 2, ..large });
    assert_eq!((report.no_deblock_bytes, report.intra16_bytes, report.variant_error), (0, plain + 400, Some(VepuError::Deadline)));

    // The repeat must work, and so must the recovery after a variant.
    for (good_before_fault, stuck) in [(1, false), (2, true)] {
        let mut rig = Rig::new(Silicon { fault: Fault::Hang, good_before_fault, stuck_bus: stuck, stuck_clear: stuck, ..large }, QVGA);
        rig.vepu.power_up_and_init().unwrap();
        assert_eq!(rig.h1(), Err(VepuError::Deadline));
        assert_eq!(rig.vepu.calibration(), Calibration::UNPROVEN);
        assert_eq!(rig.vepu.state(), if stuck { State::Dead } else { State::Ready });
    }
}

/// H1, the probes for live pictures of this size, and the registers that they wrote.
fn probed(silicon: Silicon, size: PicSize) -> (Rig, H1Probes, Vec<(u32, u32)>) {
    let mut rig = Rig::new(Silicon { no_high_errors: true, ..silicon }, size);
    rig.vepu.power_up_and_init().unwrap();
    rig.h1().unwrap();
    rig.hw.borrow_mut().writes.clear();
    let probes = rig.vepu.probe_h1(&mut rig.source, size);
    let writes = rig.writes();
    (rig, probes, writes)
}

/// Live pictures after the probes, as if they had not run but for the profile.
fn goes_on(rig: &mut Rig) {
    for idr_pic_id in [0, 1] {
        assert_eq!(rig.encode(Source::nv12(QVGA, ColourRange::Full)).unwrap().idr_pic_id, idr_pic_id);
        in_use(rig);
    }
}

/// Layer 2 holds the words of the profile, and live pictures have the slices and the modes of it.
fn in_use(rig: &Rig) {
    let (profile, clock) = (rig.vepu.profile(), rig.vepu.layer2_scan().unwrap().clock());
    let hw = rig.hw.borrow();
    for address in words(&LAYER2_RANGES) {
        assert_eq!(hw.layer2[&address], profile.layer2(address, clock), "{address:#x}");
    }
    assert_eq!(hw.encoder(MODES) & MODES_SAD_FOR_SATD != 0, profile != Profile::Plain);
    // 20 macroblocks in each of 12 rows.
    assert_eq!(hw.encoder(SLICE_SPLIT), if profile == Profile::RowSlices { 0x0013_006b } else { 0 });
    let across = matches!(profile, Profile::AcrossLines | Profile::AcrossLinesNoReference);
    assert_eq!(hw.encoder(SLICE_LINES), if across { 0x8000_0000 } else { 0 });
    if hw.encoder(PICTURE) != 0 {
        assert_eq!(hw.encoder(PICTURE) & bit(2) == 0, profile == Profile::AcrossLinesNoReference);
    }
}

/// The clock gating word of these tests: its reset value, and the bits that it holds.
const CLOCK: Silicon = Silicon { layer2_reset: &[(0, 7), (0x310, 0x30), (0x400, 0x15)], layer2_masks: &[(0, 0), (0x310, 0xf0), (0x314, 1), (0x400, 0x3f)], ..SILICON };

/// The sets, the slices and the extra bytes of a picture, its errors and its slice count.
fn measured(size: PicSize, slices: &[u8], extra: u32, sse: u64, count: u32) -> Result<Measured, VepuError> {
    let sets = ParameterSets::new(size, ColourRange::Full).as_bytes().len();
    Ok(Measured { bytes: (sets + slices.len()) as u32 + extra, sse, i16: 90, i8: 2, i4: 64, slices: count })
}

#[test]
fn a_memory_that_keeps_the_grey_of_h1_does_not_pass() {
    // The grey picture is flat and without errors, and only the tones show what is wrong.
    let (rig, probes, _) = probed(Silicon { top_row: TopRow::Frozen, ..CLOCK }, QVGA);
    let h1 = size(192, 128);
    for probe in &probes.pictures[..3] {
        assert_eq!(probe.tones, [measured(h1, &idr_slice(1, 26, 96), 221, 1792 + 221, 1); 2]);
    }
    assert_eq!(probes.pictures[3].tones, [measured(h1, &row_slices(1, 26, 12, 8), 0, 0, 8); 2]);
    assert_eq!(probes.live_checks.map(|check| check.map(|check| (check.profile, check.size, check.tones))), [
        Some((Profile::RowSlices, QVGA, [measured(QVGA, &row_slices(1, 30, 20, 12), 0, 0, 12); 2])), None,
    ]);
    assert_eq!((probes.live, rig.vepu.profile(), probes.end), (Profile::RowSlices, Profile::RowSlices, Ok(())));
}

#[test]
fn the_probes_change_only_the_words_of_their_profile() {
    let (mut rig, probes, writes) = probed(Silicon { top_row: TopRow::AcrossLines, header_bytes: 4, touched: [100, 200, 300], ..CLOCK }, QVGA);
    assert_eq!(probes.pictures.map(|probe| (probe.profile, probe.is_right(), probe.touched)), [
        (Profile::SadMode, false, [100, 200, 300]), (Profile::AcrossLines, true, [384, 200, 300]),
        (Profile::AcrossLinesNoReference, true, [384, 200, 300]), (Profile::RowSlices, true, [100, 200, 300]),
    ]);
    assert_eq!(probes.live_checks[0].unwrap().touched, [960, 200, 300]);

    let usual = BTreeMap::from([(0x24, 0x0101_0101), (0x28, 0x0101_0101), (0x2c, 0x0101_0101), (0x30, 171), (0x1a8, 0x100), (0x400, 0x15)]);
    for at_start in &rig.hw.borrow().layer2_at_start[2..] {
        let weight = |address: u32| (LAYER2_WEIGHT_FIRST..=LAYER2_WEIGHT_LAST).contains(&address) && address != 0x1a8;
        let found: BTreeMap<_, _> = at_start.iter().filter(|word| *word.1 != 0 && !weight(*word.0) && words(&LAYER2_RANGES).any(|address| address == *word.0)).map(|word| (*word.0, *word.1)).collect();
        assert_eq!(found, usual);
    }

    // The setup words of each picture, up to its start.
    let setup: Vec<u32> = words(&[(0x030, 0x20c)]).collect();
    let starts: Vec<_> = writes.split_inclusive(|write| write.0 == ENCODER + START).collect();
    let pictures: Vec<BTreeMap<u32, u32>> = starts
        .iter()
        .map(|writes| writes.iter().map(|write| (write.0.wrapping_sub(ENCODER), write.1)).filter(|write| setup.contains(&write.0)).collect())
        .collect();
    assert_eq!((pictures[0][&0x034], pictures[0][&0x198], pictures[0][&0x05c], pictures[0][&0x15c]), (0x1a14, 0x8000_0958, 0, 0));
    let changed: [&[(u32, u32)]; 4] = [&[], &[(0x05c, 0x8000_0000)], &[(0x034, 0x1a10), (0x05c, 0x8000_0000)], &[(0x15c, 0x000b_004b)]];
    for (i, picture) in pictures[..8].iter().enumerate() {
        let found: Vec<_> = picture.iter().filter(|(offset, value)| pictures[0][offset] != **value).map(|word| (*word.0, *word.1)).collect();
        assert_eq!(found, changed[i / 2], "{i}");
    }
    assert_eq!((pictures[8][&SIZE], pictures[8][&PICTURE], pictures[8][&SLICE_LINES]), (QVGA.register(), 0x1e10, 0x8000_0000), "at QP 30");
    // Each probe starts from a reset, and its second picture follows the first one without any.
    for (i, writes) in starts[..10].iter().enumerate() {
        assert_eq!(writes.iter().any(|write| matches!(write.0, CRU_RESET | PMU_POWER_GATE | PMU_BUS_IDLE_REQUEST)), i % 2 == 0, "{i}");
    }
    assert_eq!(writes.iter().filter(|write| write.0 == PMU_POWER_GATE).map(|write| write.1).collect::<Vec<_>>(), [0x0008_0008, 0x0008_0000]);
    // The last tone fills the picture, and nothing more.
    {
        let source = rig.source.bytes.borrow();
        let (luma, chroma) = source[..320 * 270].split_at(320 * 180);
        assert!(luma.iter().all(|y| *y == 0xc1) && chroma.chunks(2).all(|pair| pair == [0xa2, 0x5e]));
        assert_eq!(source[320 * 270], 0x80);
    }
    goes_on(&mut rig);
}

#[test]
fn live_pictures_keep_a_profile_that_is_right_at_their_size() {
    use Profile::*;
    let ok = CLOCK;
    for (silicon, live, checks) in [
        (ok, AcrossLinesNoReference, [Some(AcrossLinesNoReference), None]),
        (Silicon { top_row: TopRow::AcrossLines, ..ok }, AcrossLinesNoReference, [Some(AcrossLinesNoReference), None]),
        (Silicon { top_row: TopRow::AcrossLinesReferenced, ..ok }, AcrossLines, [Some(AcrossLines), None]),
        (Silicon { top_row: TopRow::Frozen, ..ok }, RowSlices, [Some(RowSlices), None]),
        // The header's 8192 bytes are enough for 96 macroblocks, but not for 240.
        (Silicon { header_bytes: 40, ..ok }, RowSlices, [Some(AcrossLinesNoReference), Some(RowSlices)]),
        // Nor for any.
        (Silicon { header_bytes: 90, ..ok }, RowSlices, [Some(RowSlices), None]),
        (Silicon { header_bytes: 40, no_split: true, ..ok }, SadMode, [Some(AcrossLinesNoReference), None]),
        (Silicon { header_bytes: 90, no_split: true, ..ok }, SadMode, [None; 2]),
        // The rows hang in their check, after 2 pictures of H1, 8 of the probes, and 2 that overran.
        (Silicon { header_bytes: 40, fault: Fault::Hang, good_before_fault: 12, ..ok }, SadMode, [Some(AcrossLinesNoReference), Some(RowSlices)]),
    ] {
        let (mut rig, probes, _) = probed(silicon, QVGA);
        assert_eq!((probes.live, rig.vepu.profile(), probes.end), (live, live, Ok(())));
        assert_eq!(probes.live_checks.map(|check| check.map(|check| check.profile)), checks);
        if silicon.header_bytes == 40 {
            let layout = Layout::new(QVGA);
            let (check, end) = (probes.live_checks[0].unwrap(), layout.sets[0].header + layout.set_bytes[0]);
            assert_eq!((check.tones, check.touched[0]), ([Err(VepuError::Overrun { offset: end as usize }); 2], 8192));
        }
        goes_on(&mut rig);
        // It holds after a failure and after a time without power.
        rig.hw.borrow_mut().silicon.fault = Fault::Hang;
        rig.encode(Source::nv12(QVGA, ColourRange::Full)).unwrap_err();
        goes_on(&mut rig);
        rig.vepu.power_down().unwrap();
        rig.vepu.power_up_and_init().unwrap();
        goes_on(&mut rig);
    }
}

#[test]
fn a_live_picture_has_a_slice_for_each_row() {
    let size = size(320, 240);
    let (mut rig, probes, _) = probed(Silicon { top_row: TopRow::Frozen, ..CLOCK }, size);
    assert_eq!(probes.live_checks[0].unwrap().tones, [measured(size, &row_slices(1, 30, 20, 15), 0, 0, 15); 2]);
    let encoded = rig.encode(Source::nv12(size, ColourRange::Full)).unwrap();
    assert_eq!(rig.out[encoded.parameter_sets..encoded.bytes], row_slices(0, 26, 20, 15));
    assert_eq!(rig.hw.borrow().encoder(SLICE_SPLIT), 0x0013_0083);
}

#[test]
fn the_choice_trusts_only_two_pictures_that_a_decoder_gets_right() {
    use Profile::*;
    let found = |sse, bytes, slices| Ok(Measured { bytes, sse, i16: 96, i8: 0, i4: 0, slices });
    let (failed, good, rows) = (Err(VepuError::Overrun { offset: 0x12180 }), found(0, 110, 1), found(0, 183, 8));
    let probe = |profile, tones| Probe { profile, size: size(192, 128), tones, touched: [0; 3] };
    for (no_reference, lines, in_rows, choice) in [
        ([good; 2], [good; 2], [rows; 2], Some(AcrossLinesNoReference)),
        ([good, failed], [good; 2], [rows; 2], Some(AcrossLines)),
        // One tone alone is no proof.
        ([failed, good], [good, found(1, 110, 1)], [rows; 2], Some(RowSlices)),
        // No errors by the encoder's own count, but coefficients that a flat picture does not have.
        ([good, found(0, 257, 1)], [found(0, 257, 1), good], [rows; 2], Some(RowSlices)),
        ([good, found(0, 110, 2)], [failed; 2], [rows, found(1, 183, 8)], None),
        ([failed; 2], [failed; 2], [found(0, 183, 7), rows], None),
    ] {
        // One slice without the settings is never the choice.
        let pictures = [probe(SadMode, [good; 2]), probe(AcrossLines, lines), probe(AcrossLinesNoReference, no_reference), probe(RowSlices, in_rows)];
        assert_eq!(choose(&pictures), choice);
    }
}

/// The DC path of H.264 for a flat residual, as the standard has it, at the QPs of the probes and with any rounding.
#[test]
fn the_tones_come_back_from_the_quantiser_as_they_are() {
    for (qp, chroma_qp) in [(26, 26), (30, 29)] {
        let step = |qp: usize| ([13107, 11916, 10082, 9362, 8192, 7282][qp % 6], [10, 11, 13, 14, 16, 18][qp % 6], qp / 6);
        for tone in TONES {
            for rounding in 100..=500 {
                let level = |sum: i64, (scale, _, octave): (i64, i64, usize)| {
                    let shift = 16 + octave;
                    sum.signum() * ((sum.abs() * scale + (rounding << shift) / 1000) >> shift)
                };
                let luma = |value: i64| {
                    let step = step(qp);
                    let level = level(value * 128, step);
                    (((level * step.1 * 16 + (1 << (5 - step.2))) >> (6 - step.2)) + 32) >> 6
                };
                let chroma = |value: i64| {
                    let step = step(chroma_qp);
                    ((((level(value * 64, step) * step.1 * 16) << step.2) >> 5) + 32) >> 6
                };
                let [y, cb, cr] = [tone.y, tone.cb, tone.cr].map(|value| i64::from(value) - 128);
                assert_eq!((luma(y), chroma(cb), chroma(cr)), (y, cb, cr), "QP {qp}, rounding {rounding}");
            }
        }
    }
}

#[test]
fn a_probe_that_fails_leaves_the_others() {
    // After the 2 pictures of H1 come 8 of the probes, and then 2 for the check of the choice.
    for failing in 0..10 {
        for fault in [Fault::Hang, Fault::GarbageStream] {
            let (mut rig, probes, _) = probed(Silicon { fault, good_before_fault: 2 + failing, ..CLOCK }, QVGA);
            for (i, found) in probes.pictures.iter().flat_map(|probe| probe.tones).enumerate() {
                assert_eq!(found.is_err(), i == failing, "{i} {fault:?}");
            }
            let live = match failing {
                4 | 5 => Profile::AcrossLines,
                8 | 9 => Profile::RowSlices,
                _ => Profile::AcrossLinesNoReference,
            };
            assert_eq!((probes.live, rig.vepu.profile(), probes.end), (live, live, Ok(())));
            goes_on(&mut rig);
        }
    }
}

#[test]
fn an_encoder_that_stops_for_good_ends_the_probes() {
    let (mut rig, probes, _) = probed(Silicon { fault: Fault::Hang, good_before_fault: 4, stuck_bus_late: true, ..CLOCK }, QVGA);
    assert!(probes.pictures[0].tones[1].is_ok() && probes.pictures[2..].iter().all(|probe| probe.tones == [Err(VepuError::Dead); 2]));
    assert_eq!((probes.live_checks, probes.end, rig.vepu.state()), ([None; 2], Err(VepuError::Dead), State::Dead));
    assert_eq!(rig.encode(Source::nv12(QVGA, ColourRange::Full)), Err(VepuError::Dead));
}

#[test]
fn buffers_that_are_too_small_for_live_pictures_are_not_written() {
    let mut rig = Rig::new(Silicon { no_high_errors: true, ..CLOCK }, QVGA);
    rig.vepu.power_up_and_init().unwrap();
    rig.h1().unwrap();
    let probes = rig.vepu.probe_h1(&mut rig.source, VGA);
    assert_eq!(probes.live_checks.map(|check| check.unwrap().tones), [[Err(VepuError::BadBuffer("length")); 2]; 2]);
    assert_eq!((probes.live, probes.end), (Profile::SadMode, Ok(())));
}

#[test]
fn the_first_bring_up_looks_at_layer_2_and_puts_it_back() {
    let mut rig = Rig::new(CLOCK, QVGA);
    assert!(rig.vepu.layer2_scan().is_none());
    assert_eq!(rig.vepu.power_up_and_init().unwrap().clock_word, 0x15);
    let scan = *rig.vepu.layer2_scan().unwrap();
    let reset: Vec<_> = scan.reset_values().collect();
    assert_eq!((reset.len(), reset[0], reset[1]), (1 + 195 + 2, (0, 7), (0x004, LAYER2_GARBAGE)));
    assert_eq!(reset[196..], [(0x310, 0x30), (0x400, 0x15)]);
    let writable: Vec<_> = scan.writable().collect();
    assert_eq!(writable[..3], [(0, 7, 0), (0x310, 0x30, 0xf0), (0x314, 0, 1)]);
    assert!(writable.contains(&(0x400, 0x15, 0x3f)) && writable.last() == Some(&(0x4fc, 0, u32::MAX)));
    // The mock's word 0 takes nothing, so it lost its value.
    assert_eq!((scan.unrestored, scan.clock()), (1, 0x15));
    {
        let hw = rig.hw.borrow();
        assert!(hw.layer2.iter().all(|(address, value)| *value == match address { 0x310 => 0x30, 0x400 => 0x15, _ => 0 }));
        let ones = hw.writes.iter().filter(|write| **write == (ENCODER + LAYER2_WRITE, u32::MAX)).count();
        assert_eq!(ones, 125);
    }
    // Later ones keep what the first one saw, and do not scan again.
    rig.hw.borrow_mut().silicon.layer2_reset = &[(0x400, 0x2a)];
    rig.hw.borrow_mut().writes.clear();
    assert_eq!(rig.vepu.power_up_and_init().unwrap().clock_word, 0x2a);
    assert_eq!(rig.vepu.layer2_scan(), Some(&scan));
    assert!(!rig.writes().contains(&(ENCODER + LAYER2_WRITE, u32::MAX)));
    in_use(&rig);
    // A clock gating word of 0 is listed too.
    let mut rig = Rig::new(Silicon { layer2_reset: &[(0x400, 0)], layer2_masks: &[(0x400, 0)], ..SILICON }, QVGA);
    rig.vepu.power_up_and_init().unwrap();
    let scan = rig.vepu.layer2_scan().unwrap();
    assert!(scan.reset_values().any(|word| word == (0x400, 0)) && scan.writable().any(|word| word == (0x400, 0, 0)));
}

#[test]
fn live_pictures_have_a_weight_for_every_qp() {
    let weights = |profile: Profile| std::array::from_fn::<_, 52, _>(|qp| profile.layer2(0x140 + 4 * qp as u32, 0));
    let usual = weights(Profile::SadMode);
    // Double every 3 steps.
    assert_eq!([usual[20], usual[23], usual[26], usual[29], usual[32], usual[50]], [64, 128, 256, 512, 1024, 65_536]);
    assert!(usual.is_sorted() && usual[0] == 1);
    assert_eq!(weights(Profile::Plain), [0; 52]);
    // Group B, right behind, stays 0.
    assert_eq!(Profile::SadMode.layer2(0x210, 0), 0);
}

#[test]
fn an_mmu_that_keeps_its_fault_through_the_reset_is_reset_itself() {
    let rig = Rig::new(Silicon::default(), QVGA);
    rig.set(MMU0 + MMU_STATUS, 0x1b);
    crate::mmu::bypass(&mut Mmio(rig.hw.clone()), &mut Time(rig.hw.clone())).unwrap();
    assert_eq!(rig.writes(), [(MMU0 + MMU_INT_MASK, 0), (MMU0 + MMU_COMMAND, 6), (MMU1 + MMU_INT_MASK, 0)]);
}

#[test]
fn h1_checks_the_whole_guards() {
    let layout = Layout::new(size(192, 128));
    let body = layout.sets[0].body;
    for offset in [body - 1, body + layout.set_bytes[1]] {
        let mut rig = Rig::new(Silicon { fault: Fault::Overrun(offset), ..Silicon::default() }, QVGA);
        rig.vepu.power_up_and_init().unwrap();
        assert_eq!(rig.h1(), Err(VepuError::Overrun { offset: offset as usize }));
    }
}

#[test]
fn bring_up_reports_registers_that_survive_the_reset() {
    let found = |stale| Rig::new(Silicon { stale, ..Silicon::default() }, QVGA).vepu.power_up_and_init().unwrap();
    let clean = found(&[]);
    assert_eq!((clean.stale, clean.stale_words), (0, [(0, 0); 8]));
    // Also at an offset without a name. 0x210 is no setup.
    let one = found(&[(0x17c, 5), (0x210, 9)]);
    assert_eq!((one.stale, one.stale_words[..2].to_vec()), (1, std::vec![(0x17c, 5), (0, 0)]));
    let many = found(&[(0x64, 1), (0x68, 2), (0x6c, 3), (0x70, 4), (0x74, 5), (0x78, 6), (0x7c, 7), (0x80, 8), (0x20c, 9)]);
    assert_eq!((many.stale, many.stale_words[0], many.stale_words[7]), (9, (0x64, 1), (0x80, 8)));
}

#[test]
fn a_layer_2_word_that_keeps_its_value_stops_the_bring_up() {
    for stuck in LAYER2_CHECKED {
        let mut rig = Rig::new(Silicon { stuck_layer2: stuck, ..Silicon::default() }, QVGA);
        // The probe finds its own value, which the clear then leaves in place.
        let found = if stuck == LAYER2_PROBE { LAYER2_PROBE_VALUE } else { LAYER2_GARBAGE };
        assert_eq!(rig.vepu.power_up_and_init(), Err(VepuError::Readback { address: ENCODER + LAYER2_READ, expected: 0, found }));
    }
}

#[test]
fn h1_finds_every_open_answer() {
    for stream_swap in 0..8 {
        for bits in 0..8 {
            let [length_in_bits, equal_pointers_mean_full, mask_enables] = [1, 2, 4].map(|bit| bits & bit != 0);
            let silicon = Silicon { stream_swap, length_in_bits, equal_pointers_mean_full, mask_enables, padding: 7, ..Silicon::default() };
            let mut rig = Rig::new(silicon, QVGA);
            rig.vepu.power_up_and_init().unwrap();
            let report = rig.h1().unwrap();
            assert_eq!(report.calibration, Calibration {
                stream_swap,
                length: Some(if length_in_bits { LengthUnit::Bits } else { LengthUnit::Bytes }),
                read_pointer: if equal_pointers_mean_full { ReadPointer::LastUnit } else { ReadPointer::Start },
                mask_enables,
                ..Calibration::UNPROVEN
            });
            let changed = [stream_swap != 0, equal_pointers_mean_full, mask_enables].map(u32::from);
            assert_eq!(report.runs, 1 + changed.iter().sum::<u32>());
            // What H1 found holds for the pictures that follow.
            let encoded = rig.encode(Source::nv12(QVGA, ColourRange::Full)).unwrap();
            assert_eq!(rig.out[encoded.parameter_sets..encoded.bytes], idr_slice(0, 26, 240));
        }
    }
}

#[test]
fn h1_refuses_what_it_cannot_explain() {
    let h1 = |silicon| {
        let mut rig = Rig::new(Silicon::default(), QVGA);
        rig.vepu.power_up_and_init().unwrap();
        rig.hw.borrow_mut().silicon = silicon;
        let error = rig.h1().unwrap_err();
        assert_eq!(rig.vepu.calibration(), Calibration::UNPROVEN);
        assert_eq!(rig.encode(Source::nv12(QVGA, ColourRange::Full)), Err(VepuError::NotCalibrated));
        error
    };
    let length = idr_slice(1, 26, 96).len() as u32;
    assert_eq!(h1(Silicon { short_length: true, ..Silicon::default() }), VepuError::BadLength { register: length - 4, written: length });
    assert!(matches!(h1(Silicon { fault: Fault::GarbageStream, ..Silicon::default() }), VepuError::BadStream(_)));
    assert_eq!(h1(Silicon { fault: Fault::Hang, ..Silicon::default() }), VepuError::Deadline);
}

#[test]
fn a_live_stream_alternates_its_picture_id_and_buffers() {
    let mut rig = Rig::ready(size(1280, 720));
    for (width, height, register) in
        [(320, 180, 0x3017_0027), (640, 360, 0x202d_004f), (640, 480, 0x003b_004f), (1280, 720, 0x0059_009f)]
    {
        let size = size(width, height);
        if size.macroblocks() == 3600 {
            rig.source.bytes.borrow_mut().resize(1280 * 720 * 2, 0);
        }
        let mut headers = Vec::new();
        for _ in 0..3 {
            let encoded = rig.encode(Source::nv12(size, ColourRange::Full)).unwrap();
            let slice = IdrSliceHeader::read(&rig.out[encoded.parameter_sets..encoded.bytes]).unwrap();
            assert_eq!(slice.idr_pic_id, encoded.idr_pic_id);
            let hw = rig.hw.borrow();
            assert_eq!(hw.encoder(SIZE), register);
            headers.push((encoded.idr_pic_id, hw.encoder(WRITE_HEADER), hw.encoder(READ_HEADER)));
        }
        assert_eq!(headers[0], headers[2]);
        assert_eq!((headers[0].0 ^ 1, headers[0].2, headers[0].1), headers[1]);
    }
}

#[test]
fn every_hardware_failure_is_reported_and_recovered() {
    let picture = Source::nv12(QVGA, ColourRange::Full);
    let body_end = {
        let layout = Layout::new(QVGA);
        // H1 wrote set 0 and the picture before the failing one set 1.
        layout.sets[0].body + layout.set_bytes[1]
    };
    let cases = [
        (Fault::Hang, VepuError::Deadline),
        (Fault::LostInterrupt, VepuError::InterruptMissing { status: 1 }),
        (Fault::Status(bit(7), 0x0100_0000), VepuError::Bus { state: 0x0100_0000 }),
        (Fault::Status(bit(5) | 1, 0x0100), VepuError::Bus { state: 0x0100 }),
        (Fault::Status(1, 0x0001_0000), VepuError::Bus { state: 0x0001_0000 }),
        (Fault::Status(bit(8), 0), VepuError::Watchdog),
        // A finished slice is not a finished picture, nor is a safe clear.
        (Fault::Status(bit(3), 0), VepuError::UnexpectedStatus(8)),
        (Fault::Status(bit(2), 0), VepuError::UnexpectedStatus(4)),
        (Fault::StreamFull, VepuError::StreamFull { written: 240 }),
        (Fault::MmuPageFault, VepuError::Mmu { index: 0, state: MmuState { status: 0x1a, table: 0, fault_address: 0xdead_0000 } }),
        (Fault::WrongQp, VepuError::QpSum { expected: 6240, found: 6480 }),
        (Fault::MissingMacroblock, VepuError::Incomplete { macroblocks: 239 }),
        (Fault::Overrun(body_end), VepuError::Overrun { offset: body_end as usize }),
    ];
    for (fault, expected) in cases {
        let mut rig = Rig::ready(QVGA);
        let before = rig.encode(picture).unwrap();
        rig.hw.borrow_mut().silicon.fault = fault;
        rig.hw.borrow_mut().writes.clear();
        let error = rig.encode(picture).unwrap_err();
        assert_eq!(error, expected);
        let failure = rig.vepu.last_failure().unwrap();
        assert_eq!((failure.error, failure.recovery), (error, Ok(())));
        let writes = rig.writes();
        let clear = writes.iter().position(|write| *write == (ENCODER + CLEAR, 1)).unwrap();
        assert_eq!(writes[clear + 1..][..4], [
            (PMU_BUS_IDLE_REQUEST, 0x0080_0080), (CRU_RESET, 0x0038_0038), (CRU_RESET, 0x0038_0000), (PMU_BUS_IDLE_REQUEST, 0x0080_0000),
        ]);
        // The lost picture does not use up its ID, and the next one works.
        assert_eq!(rig.vepu.state(), State::Ready);
        assert_ne!(rig.encode(picture).unwrap().idr_pic_id, before.idr_pic_id);
    }
}

#[test]
fn an_encoder_that_cannot_be_stopped_is_left_alone() {
    let picture = Source::nv12(QVGA, ColourRange::Full);
    for (stuck_bus, stuck_clear, state) in [(false, true, State::Ready), (true, false, State::Ready), (true, true, State::Dead)] {
        let mut rig = Rig::ready(QVGA);
        {
            let silicon = &mut rig.hw.borrow_mut().silicon;
            (silicon.stuck_bus, silicon.stuck_clear, silicon.fault) = (stuck_bus, stuck_clear, Fault::Hang);
        }
        assert_eq!(rig.encode(picture), Err(VepuError::Deadline));
        assert_eq!(rig.vepu.state(), state);
        if state == State::Dead {
            assert!(!rig.writes().iter().any(|(address, _)| *address == CRU_RESET));
            let accesses = rig.hw.borrow().encoder_accesses;
            assert_eq!(rig.encode(picture), Err(VepuError::Dead));
            assert_eq!(rig.vepu.power_up_and_init(), Err(VepuError::Dead));
            assert_eq!(rig.hw.borrow().encoder_accesses, accesses);
        }
    }
}

#[test]
fn a_busy_encoder_is_not_started() {
    let mut rig = Rig::ready(QVGA);
    rig.set(ENCODER + WORKING, 1);
    assert_eq!(rig.encode(Source::nv12(QVGA, ColourRange::Full)), Err(VepuError::Busy { working: 1, status: 0 }));
    assert!(!rig.writes().iter().any(|(address, _)| *address == ENCODER + START));
    assert_eq!(rig.vepu.state(), State::Ready);
}

#[test]
fn bad_arguments_never_reach_the_encoder() {
    for (width, height) in [(0, 128), (200, 128), (192, 0), (192, 127), (1296, 16), (1280, 736), (16, 1296), (u32::MAX & !15, 16)] {
        assert!(PicSize::new(width, height).is_err(), "{width}x{height}");
    }
    let mut rig = Rig::ready(QVGA);
    let good = Source::nv12(QVGA, ColourRange::Full);
    let accesses = rig.hw.borrow().encoder_accesses;
    for bad in [
        Source { stride: 318, ..good },
        Source { stride: 321, chroma_offset: 321 * 180, ..good },
        Source { stride: 0x1_0000, chroma_offset: 0x1_0000 * 180, ..good },
        Source { chroma_offset: 320 * 180 - 2, ..good },
        Source { chroma_offset: 0x4000_0000, ..good },
        Source { chroma_offset: 2, ..Source::yuyv(QVGA, ColourRange::Full) },
        Source { range: ColourRange::Full, ..Source::bgra(QVGA) },
    ] {
        assert!(matches!(rig.encode(bad), Err(VepuError::BadPicture(_))), "{bad:?}");
    }
    for qp in [17, 52] {
        assert_eq!(rig.vepu.encode_idr(&mut rig.source, &good, qp, &mut rig.out), Err(VepuError::BadPicture("QP")));
    }
    // The work memory was made for a smaller picture.
    assert_eq!(rig.encode(Source::nv12(VGA, ColourRange::Full)), Err(VepuError::BadBuffer("length")));
    for bus in [0, u64::from(SOURCE_BUS) + 2, DRAM_END - 64, u64::from(MEMORY_BUS) + 0x1000] {
        rig.source.bus = bus;
        assert!(matches!(rig.encode(good), Err(VepuError::BadBuffer(_))), "{bus:#x}");
    }
    rig.source.bus = SOURCE_BUS.into();
    // Without the fill rows.
    rig.source.bytes.borrow_mut().truncate(320 * 180 * 3 / 2);
    assert_eq!(rig.encode(good), Err(VepuError::BadBuffer("length")));
    assert_eq!(rig.hw.borrow().encoder_accesses, accesses);

    let mut rig = Rig::ready(QVGA);
    rig.out.truncate(100);
    let needed = ParameterSets::new(QVGA, ColourRange::Full).as_bytes().len() + idr_slice(0, 26, 240).len();
    assert_eq!(rig.encode(good), Err(VepuError::OutputTooSmall { needed }));
}

#[test]
fn packed_sources_hold_both_readings_of_the_stride() {
    let yuyv = Source::yuyv(VGA, ColourRange::Limited);
    assert_eq!(yuyv.buffer_bytes(PackedStride::Unknown), 640 * 480 * 4);
    assert_eq!(yuyv.buffer_bytes(PackedStride::Pixels), 640 * 480 * 2);
    let job = |source, packed_stride| {
        let calibration = Calibration { packed_stride, source_swap: 0xf, stream_swap: 5, ..Calibration::UNPROVEN };
        let layout = Layout::new(VGA);
        Job { source, source_bus: 0x100, memory_bus: 0x1000, layout, write_set: 1, qp: 20, idr_pic_id: 0, calibration, purpose: Purpose::Live, profile: Profile::Plain }
            .registers()
            .into_iter()
            .collect::<BTreeMap<_, _>>()
    };
    let words = job(yuyv, PackedStride::Unknown);
    assert_eq!((words[&SOURCE_FORMAT], words[&SOURCE_STRIDES], words[&SOURCE_CHROMA], words[&RGB_TO_Y]), (0x60, 1280, 0, 0));
    assert_eq!((words[&BYTE_ORDER], words[&PICTURE]), (0x50f0, 0x1414));
    assert_eq!(job(yuyv, PackedStride::Pixels)[&SOURCE_STRIDES], 640);
    let words = job(Source::bgra(VGA), PackedStride::Bytes);
    assert_eq!((words[&SOURCE_FORMAT], words[&SOURCE_STRIDES], words[&RGB_TO_Y], words[&RGB_OFFSETS]), (0x40, 2560, 0x0109_0219, 0x0010_8080));
}

#[test]
fn buffer_sizes_match_the_card_and_never_touch() {
    for (width, height, macroblocks, set_bytes) in [
        (16, 16, 1, [8192, 384, 64]),
        (192, 128, 96, [8192, 36864, 1536]),
        (320, 240, 300, [8192, 115200, 4800]),
        (640, 360, 920, [16384, 353280, 14720]),
        (640, 480, 1200, [20480, 460800, 19200]),
        (1280, 720, 3600, [61440, 1382400, 57600]),
    ] {
        let size = size(width, height);
        let layout = Layout::new(size);
        assert_eq!((size.macroblocks(), layout.set_bytes), (macroblocks, set_bytes));
        assert_eq!(layout.stream_bytes % 128, 0);
        let guards = layout.guards();
        assert_eq!((guards[0].start, guards[7].end), (0, layout.bytes as usize));
        assert!(guards.iter().all(|guard| guard.len() >= 4096 && guard.end % 4096 == 0));
        let buffers: u32 = set_bytes.iter().sum::<u32>() * 2 + layout.stream_bytes;
        assert_eq!(guards.iter().map(|guard| guard.len()).sum::<usize>() + buffers as usize, layout.bytes as usize);
    }
}

#[test]
fn parameter_sets_match_the_card_and_parse() {
    let head = [0, 0, 0, 1, 0x67, 0x42, 0xc0, 0x1f, 0x96, 0x54];
    let pps = [0, 0, 0, 1, 0x68, 0xce, 0x3c, 0x80];
    for (width, height, tail) in [
        (192, 128, &[0x18, 0x23, 0x4d, 0x81, 0xe3, 0x86, 0x54][..]),
        (640, 360, &[0x05, 0x01, 0x7f, 0xcb, 0x36, 0x07, 0x8e, 0x19, 0x50]),
        (640, 480, &[0x05, 0x01, 0xed, 0x36, 0x07, 0x8e, 0x19, 0x50]),
        (1280, 720, &[0x02, 0x80, 0x2d, 0xd3, 0x60, 0x78, 0xe1, 0x95]),
    ] {
        let sets = ParameterSets::new(size(width, height), ColourRange::Full);
        assert_eq!(sets.as_bytes(), [&head[..], tail, &pps].concat(), "{width}x{height}");
    }
    for range in [ColourRange::Limited, ColourRange::Full] {
        for height in (2..=720).step_by(2) {
            let sets = ParameterSets::new(size(1280, height), range);
            let (sps, pps) = sets.as_bytes().split_at(sets.as_bytes().len() - 8);
            let mut rbsp: Vec<u8> = Vec::new();
            for &byte in &sps[5..] {
                if !(byte == 3 && rbsp.ends_with(&[0, 0])) {
                    rbsp.push(byte);
                }
            }
            let sps = Sps::parse(&rbsp).unwrap();
            assert_eq!(sps.display_dims().unwrap(), (1280, height));
            assert_eq!((sps.log2_max_frame_num, sps.pic_order_cnt_type, sps.log2_max_poc_lsb), (8, 0, 8));
            assert_eq!((sps.max_num_ref_frames, sps.max_num_reorder_frames), (1, 0));
            let pps = Pps::parse(&pps[5..]).unwrap();
            assert!(pps.deblocking_filter_control_present && !pps.entropy_coding_cabac && pps.pic_init_qp == 26);
        }
    }
}

#[test]
fn slice_headers_read_back() {
    for (idr_pic_id, qp) in [(0, 18), (1, 26), (1, 51)] {
        let slice = idr_slice(idr_pic_id, qp.into(), 4);
        for stream in [&slice[..], &slice[1..]] {
            let header = IdrSliceHeader::read(stream).unwrap();
            assert!(header.matches(idr_pic_id, qp), "{header:?}");
            assert!(!header.matches(idr_pic_id ^ 1, qp) && !header.matches(idr_pic_id, qp - 1));
        }
        assert_eq!(IdrSliceHeader::read(&slice[2..]), None);
        assert_eq!(IdrSliceHeader::read(&slice[..8]), None);
    }
    // pic_order_cnt_type 2: no order count after the picture ID.
    let without_order_count = [0, 0, 0, 1, 0x65, 0b1011_1000, 0b0000_0010, 0b0011_1110, 0x55, 0x55, 0x55];
    assert!(!IdrSliceHeader::read(&without_order_count).is_some_and(|header| header.matches(1, 26)));
}

#[test]
fn rgb_becomes_full_range_nv12() {
    let size = size(16, 2);
    let mut rgb = Vec::new();
    for _ in 0..2 {
        for colour in [[255, 255, 255], [0, 0, 0], [255, 0, 0], [0, 0, 255], [0, 255, 0], [128, 128, 128], [255, 255, 0], [0, 255, 255]] {
            rgb.extend([colour, colour].concat());
        }
    }
    let mut nv12 = [0; 48];
    rgb8_to_nv12(&rgb, size, &mut nv12).unwrap();
    assert_eq!(nv12[..16], [255, 255, 0, 0, 77, 77, 29, 29, 149, 149, 128, 128, 226, 226, 178, 178]);
    assert_eq!(nv12[16..32], nv12[..16]);
    assert_eq!(nv12[32..], [128, 128, 128, 128, 85, 255, 255, 107, 43, 21, 128, 128, 1, 149, 171, 1]);
    // Chroma is the mean of its four pixels.
    let mut mixed = std::vec![0; 96];
    mixed[2] = 255;
    rgb8_to_nv12(&mixed, size, &mut nv12).unwrap();
    assert_eq!((nv12[0], nv12[1], nv12[32], nv12[33]), (29, 0, 160, 123));
    assert!(rgb8_to_nv12(&rgb[1..], size, &mut nv12).is_err() && rgb8_to_nv12(&rgb, size, &mut nv12[1..]).is_err());
}

#[test]
fn the_test_picture_is_the_same_in_both_formats() {
    let nv12 = Source::nv12(VGA, ColourRange::Full);
    let yuyv = Source { stride: 640 * 2 + 64, ..Source::yuyv(VGA, ColourRange::Full) };
    let mut planes = std::vec![0; 640 * 480 * 3 / 2];
    let mut packed = std::vec![0; yuyv.stride as usize * 480];
    write_test_picture(&nv12, 16, &mut planes).unwrap();
    write_test_picture(&yuyv, 16, &mut packed).unwrap();
    for y in 0..480 {
        for x in 0..640 {
            let pair = &packed[y * 1344 + x / 2 * 4..][..4];
            assert_eq!(planes[y * 640 + x], pair[x % 2 * 2]);
            assert_eq!(planes[640 * 480 + y / 2 * 640 + x], pair[x % 2 * 2 + 1]);
        }
    }
    assert_eq!((planes[0], planes[63], planes[64], planes[639]), (255, 255, 226, 255));
    assert_eq!(planes[240 * 640..][..17], std::array::from_fn::<u8, 17, _>(|x| (x % 16) as u8 * 17));
    assert!(write_test_picture(&nv12, 0, &mut planes[1..]).is_err());
    assert!(write_test_picture(&Source::bgra(VGA), 0, &mut packed).is_err());
}
