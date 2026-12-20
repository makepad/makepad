//! Xilinx XDMA (DMA/Bridge Subsystem for PCI Express, PG195) on the DHO900 FPGA.
//!
//! BAR0 (64 KiB) holds the DMA engine's registers; the target block sits in address bits 15:12:
//!
//! | block | offset | contents |
//! |---|---|---|
//! | H2C channel n | `0x0000 + n*0x100` | identifier, control, status, completed descriptor count, IRQ mask |
//! | C2H channel n | `0x1000 + n*0x100` | same |
//! | IRQ | `0x2000` | user / channel interrupt enables and pending bits |
//! | config | `0x3000` | identifier, max payload / read request |
//! | H2C SGDMA n | `0x4000 + n*0x100` | first descriptor address (lo/hi), adjacent count |
//! | C2H SGDMA n | `0x5000 + n*0x100` | same |
//!
//! A transfer is a chain of 32-byte descriptors in DMA memory ([`XdmaDesc`], magic `0xad4b` in
//! the control word's upper half). On the C2H (card to host) stream side every descriptor's source
//! address points at a 32-byte write-back record ([`C2hWriteback`], magic `0x52b4`) where the engine
//! stores the byte count it actually wrote and whether the stream packet ended there (EOP).
//!
//! Transfers are split into descriptors of at most 4 MiB, and into several engine runs when they
//! need more descriptors than the ring holds. All buffers must be non-cacheable (see the crate
//! doc). BAR1 is the FPGA's own 32-bit register window ([`Bar1Bus`]).

use makepad_os_core::drv::{Clock, DmaMem, Mmio};

fn poll_backoff(
    clock: &impl Clock,
    timeout_ns: u64,
    spin_ns: u64,
    fast_step_ns: u64,
    slow_step_ns: u64,
    mut cond: impl FnMut() -> bool,
) -> bool {
    let start = clock.now_ns();
    loop {
        if cond() { return true; }
        let elapsed = clock.now_ns().wrapping_sub(start);
        if elapsed >= timeout_ns { return cond(); }
        let step = if elapsed < spin_ns { fast_step_ns } else { slow_step_ns };
        clock.wait(step.min(timeout_ns - elapsed));
    }
}

pub const BAR0_LEN: u32 = 0x1_0000;
pub const BAR1_LEN: u32 = 0x8000;
/// Largest piece one descriptor carries (keeps every piece inside one non-cacheable chunk).
pub const MAX_DESC_BYTES: usize = 4 << 20;
pub const DESC_LEN: usize = 32;
pub const WB_LEN: usize = 32;

pub mod regs {
    pub const H2C_CHANNEL: u32 = 0x0000;
    pub const C2H_CHANNEL: u32 = 0x1000;
    pub const IRQ: u32 = 0x2000;
    pub const CONFIG: u32 = 0x3000;
    pub const H2C_SGDMA: u32 = 0x4000;
    pub const C2H_SGDMA: u32 = 0x5000;
    pub const SGDMA_COMMON: u32 = 0x6000;
    pub const CH_STRIDE: u32 = 0x100;

    // Channel block.
    pub const CH_IDENTIFIER: u32 = 0x00;
    pub const CH_CONTROL: u32 = 0x04;
    pub const CH_CONTROL_W1S: u32 = 0x08;
    pub const CH_CONTROL_W1C: u32 = 0x0c;
    pub const CH_STATUS: u32 = 0x40;
    /// Reading clears the status bits.
    pub const CH_STATUS_RC: u32 = 0x44;
    pub const CH_COMPLETED_COUNT: u32 = 0x48;
    pub const CH_ALIGNMENTS: u32 = 0x4c;
    pub const CH_POLL_WB_LO: u32 = 0x88;
    pub const CH_POLL_WB_HI: u32 = 0x8c;
    pub const CH_INT_MASK: u32 = 0x90;

    // SGDMA block.
    pub const SG_DESC_LO: u32 = 0x80;
    pub const SG_DESC_HI: u32 = 0x84;
    pub const SG_DESC_ADJACENT: u32 = 0x88;

    // IRQ block.
    pub const IRQ_CHANNEL_EN: u32 = 0x10;
    pub const IRQ_CHANNEL_EN_W1S: u32 = 0x14;
    pub const IRQ_CHANNEL_EN_W1C: u32 = 0x18;
    pub const IRQ_CHANNEL_PENDING: u32 = 0x4c;

    // Control bits (CH_CONTROL) and the matching status bits (CH_STATUS).
    pub const CTRL_RUN: u32 = 1 << 0;
    pub const IE_DESC_STOPPED: u32 = 1 << 1;
    pub const IE_DESC_COMPLETED: u32 = 1 << 2;
    pub const IE_ALIGN_MISMATCH: u32 = 1 << 3;
    pub const IE_MAGIC_STOPPED: u32 = 1 << 4;
    pub const IE_INVALID_LENGTH: u32 = 1 << 5;
    pub const IE_IDLE_STOPPED: u32 = 1 << 6;
    pub const IE_READ_ERROR: u32 = 0x1f << 9;
    pub const IE_DESC_ERROR: u32 = 0x1f << 19;
    pub const CTRL_NON_INCR_ADDR: u32 = 1 << 25;
    pub const CTRL_POLL_MODE_WB: u32 = 1 << 26;

    pub const STAT_BUSY: u32 = 1 << 0;
    pub const STAT_ERRORS: u32 = IE_ALIGN_MISMATCH | IE_MAGIC_STOPPED | IE_INVALID_LENGTH | IE_READ_ERROR | IE_DESC_ERROR;

    /// Identifier: subsystem 0x1fc in bits 31:20, target block in 19:16.
    pub const ID_SUBSYSTEM: u32 = 0x1fc;
    pub const TARGET_H2C: u32 = 0;
    pub const TARGET_C2H: u32 = 1;
    pub const TARGET_IRQ: u32 = 2;
    pub const TARGET_CONFIG: u32 = 3;
}

/// One scatter-gather descriptor, exactly as the engine reads it (little-endian words).
#[repr(C, align(32))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct XdmaDesc {
    pub control: u32,
    pub bytes: u32,
    pub src_lo: u32,
    pub src_hi: u32,
    pub dst_lo: u32,
    pub dst_hi: u32,
    pub next_lo: u32,
    pub next_hi: u32,
}

impl XdmaDesc {
    pub const MAGIC: u32 = 0xad4b_0000;
    pub const MAGIC_MASK: u32 = 0xffff_0000;
    /// Stop fetching after this descriptor.
    pub const STOP: u32 = 1 << 0;
    /// Report completion (interrupt / completed count) for this descriptor.
    pub const COMPLETED: u32 = 1 << 1;
    /// End of packet (H2C stream).
    pub const EOP: u32 = 1 << 4;
    /// The engine's per-descriptor length field is 28 bits.
    pub const MAX_BYTES: u32 = (1 << 28) - 1;

    pub const fn new(src: u64, dst: u64, bytes: u32, next: u64, flags: u32) -> Self {
        Self {
            control: Self::MAGIC | (flags & 0x13),
            bytes,
            src_lo: src as u32,
            src_hi: (src >> 32) as u32,
            dst_lo: dst as u32,
            dst_hi: (dst >> 32) as u32,
            next_lo: next as u32,
            next_hi: (next >> 32) as u32,
        }
    }

    pub const fn src(&self) -> u64 {
        self.src_lo as u64 | (self.src_hi as u64) << 32
    }
    pub const fn dst(&self) -> u64 {
        self.dst_lo as u64 | (self.dst_hi as u64) << 32
    }
    pub const fn next(&self) -> u64 {
        self.next_lo as u64 | (self.next_hi as u64) << 32
    }
    pub const fn magic_ok(&self) -> bool {
        self.control & Self::MAGIC_MASK == Self::MAGIC
    }

    pub fn to_bytes(&self) -> [u8; DESC_LEN] {
        let w = [self.control, self.bytes, self.src_lo, self.src_hi, self.dst_lo, self.dst_hi, self.next_lo, self.next_hi];
        let mut b = [0u8; DESC_LEN];
        for (i, v) in w.iter().enumerate() {
            b[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
        }
        b
    }

    pub fn from_bytes(b: &[u8; DESC_LEN]) -> Self {
        let w = |i: usize| u32::from_le_bytes([b[i * 4], b[i * 4 + 1], b[i * 4 + 2], b[i * 4 + 3]]);
        Self { control: w(0), bytes: w(1), src_lo: w(2), src_hi: w(3), dst_lo: w(4), dst_hi: w(5), next_lo: w(6), next_hi: w(7) }
    }
}

/// C2H stream write-back record (first 8 of its 32 bytes): what one descriptor really received.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct C2hWriteback {
    pub status: u32,
    pub length: u32,
}

impl C2hWriteback {
    pub const MAGIC: u32 = 0x52b4_0000;
    pub const MAGIC_MASK: u32 = 0xffff_0000;
    pub const EOP: u32 = 1 << 0;

    pub fn decode(b: &[u8]) -> Self {
        Self { status: u32::from_le_bytes([b[0], b[1], b[2], b[3]]), length: u32::from_le_bytes([b[4], b[5], b[6], b[7]]) }
    }
    pub const fn valid(&self) -> bool {
        self.status & Self::MAGIC_MASK == Self::MAGIC
    }
    pub const fn eop(&self) -> bool {
        self.status & Self::EOP != 0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum XdmaError {
    /// BAR0 does not look like an XDMA config BAR.
    NotXdma { id: u32 },
    NoChannel,
    /// The engine did not finish in time; `completed` descriptors were done.
    Timeout { completed: u32 },
    /// The engine stopped with an error status (alignment, magic, length, read or descriptor error).
    Engine { status: u32 },
    /// A C2H write-back record had no magic: the engine did not write it.
    BadWriteback { index: usize },
    ZeroLength,
    /// Descriptor and write-back buffers must hold at least one 32-byte entry, 32-byte aligned.
    RingTooSmall,
    Misaligned,
}

/// How a transfer waits for the engine.
pub enum Completion<'a> {
    /// Read status and completed count until done (no interrupt needed).
    Poll,
    /// Wait on the channel interrupt, then read the status.
    Irq(&'a dyn IrqWait),
}

/// The kernel's interrupt wait for the XDMA's interrupt line.
pub trait IrqWait {
    /// Returns once the interrupt fired or `timeout_ns` passed; `true` if it fired.
    fn wait_irq(&self, timeout_ns: u64) -> bool;
}

/// Descriptor ring and write-back records of one channel, in non-cacheable DMA memory.
pub struct DmaRing<D: DmaMem> {
    pub desc: D,
    pub wb: D,
    capacity: usize,
}

impl<D: DmaMem> DmaRing<D> {
    pub fn new(desc: D, wb: D) -> Result<Self, XdmaError> {
        let capacity = (desc.len() / DESC_LEN).min(wb.len() / WB_LEN);
        if capacity == 0 {
            return Err(XdmaError::RingTooSmall);
        }
        if desc.bus() % 32 != 0 || wb.bus() % 32 != 0 {
            return Err(XdmaError::Misaligned);
        }
        Ok(Self { desc, wb, capacity })
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dir {
    H2c,
    C2h,
}

/// Splits `len` bytes into descriptor pieces of at most `max` bytes: `(offset, bytes)`.
pub fn plan_pieces(len: usize, max: usize) -> impl Iterator<Item = (usize, u32)> {
    let max = max.clamp(1, XdmaDesc::MAX_BYTES as usize);
    (0..len.div_ceil(max)).map(move |i| (i * max, (len - i * max).min(max) as u32))
}

/// The XDMA engine on BAR0.
pub struct Xdma<M: Mmio> {
    pub bar0: M,
    h2c: u8,
    c2h: u8,
    pub timeout_ns: u64,
    pub poll_ns: u64,
    /// Bytes per descriptor; [`MAX_DESC_BYTES`] unless a test or a smaller buffer needs less.
    pub max_desc_bytes: usize,
}

fn ident_ok(id: u32, target: u32) -> bool {
    id >> 20 == regs::ID_SUBSYSTEM && (id >> 16) & 0xf == target
}

impl<M: Mmio> Xdma<M> {
    /// Checks the config block's identifier and counts the H2C/C2H channels (up to 4 each).
    pub fn probe(bar0: M) -> Result<Self, XdmaError> {
        let id = bar0.r32(regs::CONFIG + regs::CH_IDENTIFIER);
        if !ident_ok(id, regs::TARGET_CONFIG) {
            return Err(XdmaError::NotXdma { id });
        }
        let count = |base: u32, target: u32| (0..4u32).take_while(|ch| ident_ok(bar0.r32(base + ch * regs::CH_STRIDE), target)).count() as u8;
        let h2c = count(regs::H2C_CHANNEL, regs::TARGET_H2C);
        let c2h = count(regs::C2H_CHANNEL, regs::TARGET_C2H);
        // Interrupts off until a transfer asks for them.
        bar0.w32(regs::IRQ + regs::IRQ_CHANNEL_EN_W1C, 0xffff_ffff);
        Ok(Self { bar0, h2c, c2h, timeout_ns: 2_000_000_000, poll_ns: 10_000, max_desc_bytes: MAX_DESC_BYTES })
    }

    pub fn channels(&self) -> (u8, u8) {
        (self.h2c, self.c2h)
    }

    fn ch_base(dir: Dir, ch: u8) -> u32 {
        (match dir {
            Dir::H2c => regs::H2C_CHANNEL,
            Dir::C2h => regs::C2H_CHANNEL,
        }) + u32::from(ch) * regs::CH_STRIDE
    }

    fn sg_base(dir: Dir, ch: u8) -> u32 {
        (match dir {
            Dir::H2c => regs::H2C_SGDMA,
            Dir::C2h => regs::C2H_SGDMA,
        }) + u32::from(ch) * regs::CH_STRIDE
    }

    fn irq_bit(&self, dir: Dir, ch: u8) -> u32 {
        match dir {
            Dir::H2c => 1 << ch,
            Dir::C2h => 1 << (self.h2c + ch),
        }
    }

    /// Card to host: up to `len` bytes of the C2H stream into `dst_bus`. Returns the bytes
    /// received, which is less than `len` if the stream packet ended (EOP) earlier.
    pub fn read_c2h<D: DmaMem>(&mut self, ch: u8, ring: &DmaRing<D>, dst_bus: u64, len: usize, clock: &impl Clock, completion: Completion) -> Result<usize, XdmaError> {
        self.transfer(Dir::C2h, ch, ring, dst_bus, len, clock, &completion)
    }

    /// Host to card: `len` bytes from `src_bus` into the H2C stream (EOP on the last piece).
    pub fn write_h2c<D: DmaMem>(&mut self, ch: u8, ring: &DmaRing<D>, src_bus: u64, len: usize, clock: &impl Clock, completion: Completion) -> Result<usize, XdmaError> {
        self.transfer(Dir::H2c, ch, ring, src_bus, len, clock, &completion)
    }

    #[allow(clippy::too_many_arguments)]
    fn transfer<D: DmaMem>(&mut self, dir: Dir, ch: u8, ring: &DmaRing<D>, bus: u64, len: usize, clock: &impl Clock, completion: &Completion) -> Result<usize, XdmaError> {
        if len == 0 {
            return Err(XdmaError::ZeroLength);
        }
        if ch >= if dir == Dir::H2c { self.h2c } else { self.c2h } {
            return Err(XdmaError::NoChannel);
        }
        let pieces: alloc::vec::Vec<(usize, u32)> = plan_pieces(len, self.max_desc_bytes).collect();
        let mut done = 0usize;
        for (pass, batch) in pieces.chunks(ring.capacity()).enumerate() {
            let last_pass = (pass + 1) * ring.capacity() >= pieces.len();
            let (got, ended) = self.run(dir, ch, ring, bus, batch, last_pass, clock, completion)?;
            done += got;
            if ended {
                break;
            }
        }
        Ok(done)
    }

    /// One engine run over `batch` (at most the ring's capacity). Returns (bytes, stream ended).
    #[allow(clippy::too_many_arguments)]
    fn run<D: DmaMem>(&mut self, dir: Dir, ch: u8, ring: &DmaRing<D>, bus: u64, batch: &[(usize, u32)], last_pass: bool, clock: &impl Clock, completion: &Completion) -> Result<(usize, bool), XdmaError> {
        let n = batch.len();
        for (i, &(off, bytes)) in batch.iter().enumerate() {
            let last = i + 1 == n;
            let next = if last { 0 } else { ring.desc.bus() + ((i + 1) * DESC_LEN) as u64 };
            let mut flags = if last { XdmaDesc::STOP | XdmaDesc::COMPLETED } else { 0 };
            let d = match dir {
                Dir::C2h => {
                    ring.wb.write(i * WB_LEN, &[0u8; WB_LEN]);
                    XdmaDesc::new(ring.wb.bus() + (i * WB_LEN) as u64, bus + off as u64, bytes, next, flags)
                }
                Dir::H2c => {
                    if last && last_pass {
                        flags |= XdmaDesc::EOP;
                    }
                    XdmaDesc::new(bus + off as u64, 0, bytes, next, flags)
                }
            };
            ring.desc.write(i * DESC_LEN, &d.to_bytes());
        }

        let cb = Self::ch_base(dir, ch);
        let sb = Self::sg_base(dir, ch);
        self.bar0.w32(cb + regs::CH_CONTROL, 0);
        let _ = self.bar0.r32(cb + regs::CH_STATUS_RC);
        self.bar0.w32(sb + regs::SG_DESC_LO, ring.desc.bus() as u32);
        self.bar0.w32(sb + regs::SG_DESC_HI, (ring.desc.bus() >> 32) as u32);
        self.bar0.w32(sb + regs::SG_DESC_ADJACENT, 0);

        let ie = regs::IE_DESC_STOPPED | regs::IE_DESC_COMPLETED | regs::IE_ALIGN_MISMATCH | regs::IE_MAGIC_STOPPED | regs::IE_INVALID_LENGTH | regs::IE_READ_ERROR | regs::IE_DESC_ERROR;
        let irq_bit = self.irq_bit(dir, ch);
        if let Completion::Irq(_) = completion {
            self.bar0.w32(cb + regs::CH_INT_MASK, ie);
            self.bar0.w32(regs::IRQ + regs::IRQ_CHANNEL_EN_W1S, irq_bit);
        }
        self.bar0.w32(cb + regs::CH_CONTROL, regs::CTRL_RUN | ie);

        let bar0 = &self.bar0;
        let finished = || {
            let s = bar0.r32(cb + regs::CH_STATUS);
            s & regs::STAT_ERRORS != 0 || (s & regs::STAT_BUSY == 0 && bar0.r32(cb + regs::CH_COMPLETED_COUNT) as usize >= n)
        };
        let ok = match completion {
            Completion::Poll => poll_backoff(clock, self.timeout_ns, 100_000, self.poll_ns,
                                             self.poll_ns.max(150_000), finished),
            Completion::Irq(irq) => irq.wait_irq(self.timeout_ns) && finished(),
        };
        let status = self.bar0.r32(cb + regs::CH_STATUS);
        let completed = self.bar0.r32(cb + regs::CH_COMPLETED_COUNT);
        self.bar0.w32(cb + regs::CH_CONTROL, 0);
        let _ = self.bar0.r32(cb + regs::CH_STATUS_RC);
        if let Completion::Irq(_) = completion {
            self.bar0.w32(regs::IRQ + regs::IRQ_CHANNEL_EN_W1C, irq_bit);
            self.bar0.w32(cb + regs::CH_INT_MASK, 0);
        }
        if status & regs::STAT_ERRORS != 0 {
            return Err(XdmaError::Engine { status });
        }
        if !ok || (completed as usize) < n {
            return Err(XdmaError::Timeout { completed });
        }

        match dir {
            Dir::H2c => Ok((batch.iter().map(|&(_, b)| b as usize).sum(), false)),
            Dir::C2h => {
                let mut total = 0usize;
                for i in 0..n {
                    let mut rec = [0u8; 8];
                    ring.wb.read(i * WB_LEN, &mut rec);
                    let wb = C2hWriteback::decode(&rec);
                    if !wb.valid() {
                        return Err(XdmaError::BadWriteback { index: i });
                    }
                    total += wb.length as usize;
                    if wb.eop() {
                        return Ok((total, true));
                    }
                }
                Ok((total, false))
            }
        }
    }
}

/// The FPGA's 32-bit register window on BAR1 (32 KiB). Offsets are the FPGA register numbers of
/// the protocol docs (e.g. `0x4000` = version).
pub struct Bar1Bus<M: Mmio> {
    pub regs: M,
}

impl<M: Mmio> Bar1Bus<M> {
    pub const fn new(regs: M) -> Self {
        Self { regs }
    }

    #[inline]
    pub fn rd(&self, off: u32) -> u32 {
        debug_assert!(off < BAR1_LEN && off % 4 == 0, "BAR1 register out of range");
        self.regs.r32(off)
    }

    #[inline]
    pub fn wr(&self, off: u32, v: u32) {
        debug_assert!(off < BAR1_LEN && off % 4 == 0, "BAR1 register out of range");
        self.regs.w32(off, v)
    }
}

/// BAR1 is itself a register block, so the FPGA driver can take it as any `Mmio`.
impl<M: Mmio> Mmio for Bar1Bus<M> {
    fn r8(&self, off: u32) -> u8 {
        self.regs.r8(off)
    }
    fn r16(&self, off: u32) -> u16 {
        self.regs.r16(off)
    }
    fn r32(&self, off: u32) -> u32 {
        self.rd(off)
    }
    fn w8(&self, off: u32, v: u8) {
        self.regs.w8(off, v)
    }
    fn w16(&self, off: u32, v: u16) {
        self.regs.w16(off, v)
    }
    fn w32(&self, off: u32, v: u32) {
        self.wr(off, v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mmio::testclock::FakeClock;
    use std::cell::{Cell, RefCell};
    use std::collections::BTreeMap;
    use std::rc::Rc;

    #[test]
    fn xdma_poll_backoff_sleeps_after_100us_spin() {
        #[derive(Default)]
        struct RecordingClock {
            now: std::cell::Cell<u64>,
            waits: std::cell::RefCell<Vec<u64>>,
        }
        impl Clock for RecordingClock {
            fn now_ns(&self) -> u64 { self.now.get() }
            fn wait(&self, ns: u64) {
                self.waits.borrow_mut().push(ns);
                self.now.set(self.now.get() + ns);
            }
        }
        let (_, mut x, ring) = setup(0x5000, vec![], 64, 1);
        x.bar0.hang = true;
        x.timeout_ns = 1_000_000;
        let clock = RecordingClock::default();
        assert_eq!(x.read_c2h(0, &ring, MEM_BUS + 0x4000, 64, &clock, Completion::Poll),
                   Err(XdmaError::Timeout { completed: 0 }));
        let waits = clock.waits.borrow();
        assert_eq!(waits[..10], [x.poll_ns; 10]);
        assert_eq!(waits[10..], [150_000; 6]);
    }

    const MEM_BUS: u64 = 0x1000_0000;

    /// Host RAM as the device sees it: one flat buffer at bus address `MEM_BUS`.
    type Ram = Rc<RefCell<Vec<u8>>>;

    struct Buf {
        ram: Ram,
        bus: u64,
        len: usize,
    }

    impl Buf {
        fn at(ram: &Ram, off: usize, len: usize) -> Self {
            Self { ram: ram.clone(), bus: MEM_BUS + off as u64, len }
        }
        fn idx(&self, off: usize) -> usize {
            (self.bus - MEM_BUS) as usize + off
        }
    }

    impl DmaMem for Buf {
        fn bus(&self) -> u64 {
            self.bus
        }
        fn len(&self) -> usize {
            self.len
        }
        fn read(&self, off: usize, dst: &mut [u8]) {
            let i = self.idx(off);
            dst.copy_from_slice(&self.ram.borrow()[i..i + dst.len()]);
        }
        fn write(&self, off: usize, src: &[u8]) {
            let i = self.idx(off);
            self.ram.borrow_mut()[i..i + src.len()].copy_from_slice(src);
        }
        fn r32(&self, off: usize) -> u32 {
            let mut b = [0; 4];
            self.read(off, &mut b);
            u32::from_le_bytes(b)
        }
        fn w32(&self, off: usize, v: u32) {
            self.write(off, &v.to_le_bytes())
        }
        fn r64(&self, off: usize) -> u64 {
            let mut b = [0; 8];
            self.read(off, &mut b);
            u64::from_le_bytes(b)
        }
        fn w64(&self, off: usize, v: u64) {
            self.write(off, &v.to_le_bytes())
        }
    }

    /// A model of the XDMA engine: walks the descriptor chain from host RAM on RUN.
    struct MockXdma {
        ram: Ram,
        regs: RefCell<BTreeMap<u32, u32>>,
        /// The C2H stream; one packet ends (EOP) at `packet` bytes.
        stream: Vec<u8>,
        pos: Cell<usize>,
        packet: usize,
        h2c_sink: RefCell<Vec<u8>>,
        h2c_eop: Cell<bool>,
        runs: Cell<usize>,
        hang: bool,
        fault_status: u32,
    }

    impl MockXdma {
        fn new(ram: &Ram, stream: Vec<u8>, packet: usize) -> Self {
            Self { ram: ram.clone(), regs: RefCell::new(BTreeMap::new()), stream, pos: Cell::new(0), packet, h2c_sink: RefCell::new(vec![]), h2c_eop: Cell::new(false), runs: Cell::new(0), hang: false, fault_status: 0 }
        }
        fn get(&self, off: u32) -> u32 {
            *self.regs.borrow().get(&off).unwrap_or(&0)
        }
        fn mem(&self, bus: u64, len: usize) -> Vec<u8> {
            let i = (bus - MEM_BUS) as usize;
            self.ram.borrow()[i..i + len].to_vec()
        }
        fn put(&self, bus: u64, data: &[u8]) {
            let i = (bus - MEM_BUS) as usize;
            self.ram.borrow_mut()[i..i + data.len()].copy_from_slice(data);
        }
        fn run(&self, dir: Dir, ch_base: u32, sg_base: u32) {
            self.runs.set(self.runs.get() + 1);
            if self.hang {
                self.regs.borrow_mut().insert(ch_base + regs::CH_STATUS, regs::STAT_BUSY);
                return;
            }
            if self.fault_status != 0 {
                self.regs.borrow_mut().insert(ch_base + regs::CH_STATUS, self.fault_status);
                return;
            }
            let mut addr = u64::from(self.get(sg_base + regs::SG_DESC_LO)) | u64::from(self.get(sg_base + regs::SG_DESC_HI)) << 32;
            let mut completed = 0u32;
            loop {
                let d = XdmaDesc::from_bytes(&self.mem(addr, DESC_LEN).try_into().unwrap());
                if !d.magic_ok() {
                    self.regs.borrow_mut().insert(ch_base + regs::CH_STATUS, regs::IE_MAGIC_STOPPED);
                    return;
                }
                match dir {
                    Dir::C2h => {
                        let pos = self.pos.get();
                        let left_in_packet = self.packet - (pos % self.packet);
                        let n = (d.bytes as usize).min(left_in_packet).min(self.stream.len() - pos);
                        self.put(d.dst(), &self.stream[pos..pos + n]);
                        self.pos.set(pos + n);
                        let eop = (pos + n) % self.packet == 0;
                        let mut wb = [0u8; 8];
                        wb[..4].copy_from_slice(&(C2hWriteback::MAGIC | eop as u32).to_le_bytes());
                        wb[4..].copy_from_slice(&(n as u32).to_le_bytes());
                        self.put(d.src(), &wb);
                    }
                    Dir::H2c => {
                        self.h2c_sink.borrow_mut().extend(self.mem(d.src(), d.bytes as usize));
                        self.h2c_eop.set(d.control & XdmaDesc::EOP != 0);
                    }
                }
                completed += 1;
                if d.control & XdmaDesc::STOP != 0 {
                    break;
                }
                addr = d.next();
            }
            let mut r = self.regs.borrow_mut();
            r.insert(ch_base + regs::CH_COMPLETED_COUNT, completed);
            r.insert(ch_base + regs::CH_STATUS, regs::IE_DESC_STOPPED | regs::IE_DESC_COMPLETED);
        }
    }

    impl Mmio for MockXdma {
        fn r8(&self, _: u32) -> u8 {
            unreachable!()
        }
        fn r16(&self, _: u32) -> u16 {
            unreachable!()
        }
        fn w8(&self, _: u32, _: u8) {
            unreachable!()
        }
        fn w16(&self, _: u32, _: u16) {
            unreachable!()
        }
        fn r32(&self, off: u32) -> u32 {
            let ident = |target: u32| 0x1fc0_0006 | target << 16 | 0x8000;
            match off {
                o if o == regs::CONFIG => ident(regs::TARGET_CONFIG),
                o if o == regs::H2C_CHANNEL => ident(regs::TARGET_H2C),
                o if o == regs::C2H_CHANNEL => ident(regs::TARGET_C2H),
                o if o & 0xff == regs::CH_STATUS_RC && o < 0x2000 => {
                    let base = o - regs::CH_STATUS_RC;
                    let v = self.get(base + regs::CH_STATUS);
                    self.regs.borrow_mut().insert(base + regs::CH_STATUS, v & regs::STAT_BUSY);
                    v
                }
                o => self.get(o),
            }
        }
        fn w32(&self, off: u32, v: u32) {
            if off < 0x2000 && off & 0xff == regs::CH_CONTROL && v & regs::CTRL_RUN != 0 {
                let dir = if off < 0x1000 { Dir::H2c } else { Dir::C2h };
                let ch_base = off - regs::CH_CONTROL;
                let sg = ch_base + 0x4000;
                self.regs.borrow_mut().insert(off, v);
                self.run(dir, ch_base, sg);
                return;
            }
            if off == regs::IRQ + regs::IRQ_CHANNEL_EN_W1S {
                let cur = self.get(regs::IRQ + regs::IRQ_CHANNEL_EN);
                self.regs.borrow_mut().insert(regs::IRQ + regs::IRQ_CHANNEL_EN, cur | v);
            }
            if off == regs::IRQ + regs::IRQ_CHANNEL_EN_W1C {
                let cur = self.get(regs::IRQ + regs::IRQ_CHANNEL_EN);
                self.regs.borrow_mut().insert(regs::IRQ + regs::IRQ_CHANNEL_EN, cur & !v);
            }
            self.regs.borrow_mut().insert(off, v);
        }
    }

    fn setup(ram_len: usize, stream: Vec<u8>, packet: usize, ring_entries: usize) -> (Ram, Xdma<MockXdma>, DmaRing<Buf>) {
        let ram: Ram = Rc::new(RefCell::new(vec![0u8; ram_len]));
        let xdma = Xdma::probe(MockXdma::new(&ram, stream, packet)).expect("probe");
        let ring = DmaRing::new(Buf::at(&ram, 0, ring_entries * DESC_LEN), Buf::at(&ram, 0x1000, ring_entries * WB_LEN)).unwrap();
        (ram, xdma, ring)
    }

    fn pattern(n: usize) -> Vec<u8> {
        (0..n).map(|i| (i * 7 + i / 251) as u8).collect()
    }

    #[test]
    fn descriptor_layout_is_32_bytes_and_exact() {
        assert_eq!(core::mem::size_of::<XdmaDesc>(), 32);
        assert_eq!(core::mem::align_of::<XdmaDesc>(), 32);
        let d = XdmaDesc::new(0x1_2345_6780, 0xfa00_0000, 0x40_0000, 0x1000_0020, XdmaDesc::STOP | XdmaDesc::COMPLETED | XdmaDesc::EOP);
        assert_eq!(d.control, 0xad4b_0013, "magic + STOP + COMPLETED + EOP");
        let b = d.to_bytes();
        assert_eq!(&b[0..8], &[0x13, 0x00, 0x4b, 0xad, 0x00, 0x00, 0x40, 0x00], "control then length, little-endian");
        assert_eq!(&b[8..16], &[0x80, 0x67, 0x45, 0x23, 0x01, 0, 0, 0], "64-bit source lo/hi");
        assert_eq!(XdmaDesc::from_bytes(&b), d, "round trip");
        assert_eq!((d.src(), d.dst(), d.next()), (0x1_2345_6780, 0xfa00_0000, 0x1000_0020));
        let wb = C2hWriteback::decode(&[0x01, 0x00, 0xb4, 0x52, 0x00, 0x10, 0x00, 0x00]);
        assert!(wb.valid() && wb.eop() && wb.length == 0x1000, "write-back decode");
        assert!(!C2hWriteback::decode(&[0; 8]).valid(), "an unwritten record has no magic");
    }

    #[test]
    fn transfers_above_4_mib_split_into_4_mib_descriptors() {
        let p: Vec<_> = plan_pieces(9 << 20, MAX_DESC_BYTES).collect();
        assert_eq!(p, vec![(0, 4 << 20), (4 << 20, 4 << 20), (8 << 20, 1 << 20)]);
        assert_eq!(plan_pieces(4 << 20, MAX_DESC_BYTES).count(), 1, "exactly 4 MiB is one descriptor");
        assert_eq!(plan_pieces(0, MAX_DESC_BYTES).count(), 0);
    }

    #[test]
    fn c2h_stream_read_chains_descriptors_and_sums_writebacks() {
        let data = pattern(10_000);
        let (ram, mut x, ring) = setup(0x20000, data.clone(), 10_000, 4);
        x.max_desc_bytes = 4096;
        let clock = FakeClock::default();
        let dst = MEM_BUS + 0x4000;
        let got = x.read_c2h(0, &ring, dst, 10_000, &clock, Completion::Poll).expect("read");
        assert_eq!(got, 10_000, "whole packet received");
        assert_eq!(&ram.borrow()[0x4000..0x4000 + 10_000], &data[..], "samples land in the destination");
        let d0 = XdmaDesc::from_bytes(&ram.borrow()[0..32].try_into().unwrap());
        let d2 = XdmaDesc::from_bytes(&ram.borrow()[64..96].try_into().unwrap());
        assert_eq!((d0.bytes, d0.dst(), d0.next(), d0.control), (4096, dst, MEM_BUS + 32, XdmaDesc::MAGIC), "first piece chains to the second");
        assert_eq!(d0.src(), MEM_BUS + 0x1000, "C2H source = its write-back record");
        assert_eq!((d2.bytes, d2.control), (10_000 - 8192, XdmaDesc::MAGIC | XdmaDesc::STOP | XdmaDesc::COMPLETED), "last piece stops the engine");
        assert_eq!(x.bar0.runs.get(), 1, "one engine run");
        assert_eq!(x.bar0.get(regs::C2H_CHANNEL + regs::CH_CONTROL), 0, "engine stopped afterwards");
    }

    #[test]
    fn c2h_splits_across_engine_runs_and_stops_at_eop() {
        let data = pattern(5 * 4096);
        let (ram, mut x, ring) = setup(0x20000, data.clone(), 5 * 4096, 2);
        x.max_desc_bytes = 4096;
        let clock = FakeClock::default();
        let got = x.read_c2h(0, &ring, MEM_BUS + 0x4000, 5 * 4096, &clock, Completion::Poll).unwrap();
        assert_eq!(got, 5 * 4096);
        assert_eq!(x.bar0.runs.get(), 3, "5 descriptors over a 2-entry ring = 3 runs");
        assert_eq!(&ram.borrow()[0x4000..0x4000 + 5 * 4096], &data[..]);

        // A packet shorter than the request: the engine reports EOP and the read stops there.
        let (_, mut x, ring) = setup(0x20000, pattern(3000), 3000, 4);
        x.max_desc_bytes = 1024;
        assert_eq!(x.read_c2h(0, &ring, MEM_BUS + 0x4000, 8192, &clock, Completion::Poll), Ok(3000), "short packet");
    }

    #[test]
    fn h2c_write_marks_eop_on_the_last_piece() {
        let (ram, mut x, ring) = setup(0x20000, vec![], 1, 2);
        x.max_desc_bytes = 1000;
        let src = pattern(2500);
        ram.borrow_mut()[0x8000..0x8000 + 2500].copy_from_slice(&src);
        let clock = FakeClock::default();
        assert_eq!(x.write_h2c(0, &ring, MEM_BUS + 0x8000, 2500, &clock, Completion::Poll), Ok(2500));
        assert_eq!(&x.bar0.h2c_sink.borrow()[..], &src[..]);
        assert!(x.bar0.h2c_eop.get(), "EOP on the final descriptor of the final run");
        assert_eq!(x.bar0.runs.get(), 2);
    }

    #[test]
    fn errors_timeouts_and_irq_mode() {
        let clock = FakeClock::default();
        let (_, mut x, ring) = setup(0x20000, pattern(64), 64, 2);
        assert_eq!(x.read_c2h(0, &ring, MEM_BUS + 0x4000, 0, &clock, Completion::Poll), Err(XdmaError::ZeroLength));
        assert_eq!(x.read_c2h(1, &ring, MEM_BUS + 0x4000, 64, &clock, Completion::Poll), Err(XdmaError::NoChannel), "only channel 0 exists");

        x.bar0.hang = true;
        x.timeout_ns = 1_000_000;
        assert_eq!(x.read_c2h(0, &ring, MEM_BUS + 0x4000, 64, &clock, Completion::Poll), Err(XdmaError::Timeout { completed: 0 }));
        assert_eq!(x.bar0.get(regs::C2H_CHANNEL + regs::CH_CONTROL), 0, "a timed-out engine is stopped");

        x.bar0.hang = false;
        x.bar0.fault_status = regs::IE_DESC_ERROR & (1 << 19);
        assert_eq!(x.read_c2h(0, &ring, MEM_BUS + 0x4000, 64, &clock, Completion::Poll), Err(XdmaError::Engine { status: 1 << 19 }));

        struct Fired(Cell<u32>);
        impl IrqWait for Fired {
            fn wait_irq(&self, _: u64) -> bool {
                self.0.set(self.0.get() + 1);
                true
            }
        }
        x.bar0.fault_status = 0;
        let irq = Fired(Cell::new(0));
        assert_eq!(x.read_c2h(0, &ring, MEM_BUS + 0x4000, 64, &clock, Completion::Irq(&irq)), Ok(64));
        assert_eq!(irq.0.get(), 1, "waited on the interrupt");
        assert_eq!(x.bar0.get(regs::C2H_CHANNEL + regs::CH_INT_MASK), 0, "channel IRQ mask cleared afterwards");
        assert_eq!(x.bar0.get(regs::IRQ + regs::IRQ_CHANNEL_EN), 0, "IRQ block enable cleared afterwards");
    }

    #[test]
    fn probe_rejects_a_foreign_bar_and_ring_checks() {
        struct Zero;
        impl Mmio for Zero {
            fn r8(&self, _: u32) -> u8 {
                0
            }
            fn r16(&self, _: u32) -> u16 {
                0
            }
            fn r32(&self, _: u32) -> u32 {
                0x1234_5678
            }
            fn w8(&self, _: u32, _: u8) {}
            fn w16(&self, _: u32, _: u16) {}
            fn w32(&self, _: u32, _: u32) {}
        }
        assert!(matches!(Xdma::probe(Zero), Err(XdmaError::NotXdma { id: 0x1234_5678 })));
        let ram: Ram = Rc::new(RefCell::new(vec![0u8; 0x100]));
        assert!(matches!(DmaRing::new(Buf::at(&ram, 0, 16), Buf::at(&ram, 64, 32)), Err(XdmaError::RingTooSmall)));
        assert!(matches!(DmaRing::new(Buf::at(&ram, 8, 64), Buf::at(&ram, 128, 64)), Err(XdmaError::Misaligned)));
    }

    #[test]
    fn bar1_bus_reads_and_writes_32_bit_registers() {
        let ram: Ram = Rc::new(RefCell::new(vec![]));
        let bar1 = Bar1Bus::new(MockXdma::new(&ram, vec![], 1));
        bar1.wr(0x4004, 0x8000_0000);
        assert_eq!(bar1.rd(0x4004), 0x8000_0000);
        assert_eq!(Mmio::r32(&bar1, 0x4004), 0x8000_0000, "the Mmio view is the same window");
    }
}
