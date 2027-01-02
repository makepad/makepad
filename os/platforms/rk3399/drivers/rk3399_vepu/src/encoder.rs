//! Bring-up, one encode at a time, the reference pair and recovery (§1.4, §1.5, §3.7).

use crate::params::{start_code, write_parameter_sets};
use crate::rate::RateControl;
use crate::regs::{self, swreg, Input, Job, PicSize, Slice};
use crate::VepuError;
use alloc::{vec, vec::Vec};
use core::fmt;
use makepad_os_core::drv::{Clock, DmaAlloc, DmaMem, Mmio};

/// `VDPU` swreg58 bit 0: a self-clearing reset of decoder, post-processor and encoder.
const SOFT_RESET: u32 = 0x400 + 58 * 4;
/// The VPU MMU's registers (§1.5).
const MMU_STATUS: u32 = 0x804;
const MMU_COMMAND: u32 = 0x808;
const MMU_INT_MASK: u32 = 0x81c;
const MMU_PAGING: u32 = 1;
const MMU_STALLED: u32 = 1 << 2;
/// swreg101 of the RK3399. swreg110 is no check: silicon does not read as documented (§6, P0).
const CONFIG_RK3399: u32 = 0x1f52_2780;

const MS: u64 = 1_000_000;
const SETTLE_NS: u64 = 10_000;
/// A picture takes about 30 ms at 1080 rows.
const DEADLINE_NS: u64 = 100 * MS;
const STREAM_BYTES: usize = 4 << 20;
const PAGE: usize = 4096;
/// Written past each reconstructed picture, to see an overrun (§6, P7).
const GUARD: u8 = 0xa5;
/// The bitstream leaves its buffer in pieces of this size.
const CHUNK: usize = 16 << 10;
/// Stream bytes logged from the first picture of a stream.
const FIRST_BYTES: usize = 32;

/// What the encoder needs of the board: its power domain, clocks and resets, and a log.
pub trait Board {
    /// Clocks, power, bus idle and resets (§1.4 steps 1 to 5). True only when every one of them
    /// reads back as set: false means the encoder must not be touched.
    fn power_up(&mut self) -> bool;
    /// Pulses the block's CRU reset (§1.4 step 4), with the same read-back.
    fn reset(&mut self) -> bool;
    fn log(&self, line: fmt::Arguments<'_>);
}

/// A BGRA8888 picture in physically contiguous memory, and how to code it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Request {
    pub bus: u64,
    pub len: u64,
    pub stride_bytes: u32,
    pub width: u32,
    pub height: u32,
    /// 0 for the default rate.
    pub kbps: u32,
    pub force_key: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Encoded {
    /// An IDR, with its SPS and PPS before it.
    pub key: bool,
    pub bytes: usize,
}

/// Where a finished picture's length is read (§3.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LengthSource {
    /// swreg53, in bits.
    Bits,
    /// swreg53, in bytes.
    Bytes,
    /// The first entry of the NAL-size table.
    NalTable,
}

/// What the probes settled (§6); the card's best reading until they ran.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tuning {
    pub rgb_format: u8,
    /// swreg61 counts bytes, not pixels.
    pub row_in_bytes: bool,
    pub rgb_swap: u32,
    pub output_swap: u32,
    pub length: LengthSource,
    /// swreg104 counts macroblocks.
    pub counts_macroblocks: bool,
}

impl Default for Tuning {
    fn default() -> Self {
        Self {
            rgb_format: regs::FORMAT_RGB32,
            row_in_bytes: false,
            rgb_swap: regs::SWAP_IN_32,
            output_swap: regs::SWAP_OUT_ALL,
            length: LengthSource::Bits,
            counts_macroblocks: true,
        }
    }
}

/// The output registers of a completed picture, read before the status was cleared.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Outputs {
    pub status: u32,
    /// swreg53.
    pub length: u32,
    pub macroblocks: u32,
    pub average_qp: u32,
    pub rlc_sum: u32,
    pub ns: u64,
}

/// Buffers of any picture size.
pub(crate) struct Common<B> {
    pub stream: B,
    pub nal_table: B,
    pub scratch: B,
}

/// One size's reconstruction pair and stream position.
struct Stream<B> {
    size: PicSize,
    recon: [B; 2],
    /// The picture the last delivered one was reconstructed into.
    reference: usize,
    next_frame_num: u16,
    idr_pic_id: u8,
    need_idr: bool,
    logged: u8,
}

pub struct Vepu<M, A: DmaAlloc, C, P> {
    pub(crate) regs: M,
    pub(crate) alloc: A,
    pub(crate) clock: C,
    pub(crate) board: P,
    pub(crate) tuning: Tuning,
    pub(crate) common: Option<Common<A::Buf>>,
    stream: Option<Stream<A::Buf>>,
    rate: RateControl,
    chunk: Vec<u8>,
    /// swreg109's clearing value, once the first one is known not to work.
    clear: u32,
    touched: bool,
    dead: bool,
}

impl<M: Mmio, A: DmaAlloc, C: Clock, P: Board> Vepu<M, A, C, P> {
    /// `regs` spans the whole page at [`crate::VPU_BASE`]. Touches nothing.
    pub fn new(regs: M, alloc: A, clock: C, board: P) -> Self {
        Self {
            regs, alloc, clock, board, tuning: Tuning::default(), common: None, stream: None,
            rate: RateControl::default(), chunk: Vec::new(), clear: regs::STATUS_CLEAR, touched: false, dead: false,
        }
    }

    /// Powers the block up, checks its identity and puts its MMU in bypass. The identity word.
    pub fn power_up(&mut self) -> Result<u32, VepuError> {
        if !self.board.power_up() {
            return Err(VepuError::Unreachable);
        }
        self.touched = true;
        let id = self.identity()?;
        if !self.bypass_mmu() {
            if !self.board.reset() || !self.bypass_mmu() {
                return Err(VepuError::Mmu);
            }
        }
        Ok(id)
    }

    /// Whether the engine could not be stopped. Its buffers then stay allocated for good.
    pub fn is_dead(&self) -> bool {
        self.dead
    }

    pub fn tuning(&self) -> Tuning {
        self.tuning
    }

    /// Codes one picture and hands the stream to `emit` as (offset, bytes) pieces, at most `cap`
    /// bytes in all. On an error nothing is to be used of it, and the next picture is an IDR.
    /// The caller keeps the picture's memory from being drawn into until this returns.
    pub fn encode(&mut self, req: &Request, cap: usize, emit: &mut dyn FnMut(usize, &[u8]) -> bool) -> Result<Encoded, VepuError> {
        if self.dead {
            return Err(VepuError::Dead);
        }
        let size = PicSize::new(req.width, req.height)?;
        let input = self.rgb_input(size, req)?;
        self.set_size(size)?;
        let result = self.encode_input(size, input, req, cap, emit);
        if result.is_err() {
            if let Some(s) = &mut self.stream {
                s.need_idr = true;
            }
        }
        result
    }

    fn encode_input(&mut self, size: PicSize, input: Input, req: &Request, cap: usize, emit: &mut dyn FnMut(usize, &[u8]) -> bool) -> Result<Encoded, VepuError> {
        let s = self.stream.as_ref().ok_or(VepuError::NoMemory)?;
        let key = req.force_key || s.need_idr;
        let slice = if key { Slice::Idr { idr_pic_id: s.idr_pic_id } } else { Slice::P { frame_num: s.next_frame_num } };
        let target = 1 - s.reference;
        let planes = (s.recon[target].bus() as u32, s.recon[s.reference].bus() as u32);
        let out = match self.run_picture(size, input, slice, self.rate.qp(key), planes) {
            Ok(out) => out,
            Err(e) => {
                if e == VepuError::BufferFull {
                    self.rate.overflowed();
                }
                return Err(e);
            }
        };
        let length = self.stream_length(&out)?;

        let mut head = Vec::new();
        if key {
            write_parameter_sets(size, &mut head);
        }
        let bytes = head.len() + length;
        if bytes > cap || !(head.is_empty() || emit(0, &head)) {
            return Err(VepuError::Output);
        }
        self.copy_out(length, |at, piece| emit(head.len() + at, piece))?;

        self.rate.done(key, bytes as u32, req.kbps);
        let first = self.stream.as_ref().is_some_and(|s| s.logged & 1 << key as u8 == 0);
        if first {
            self.log_first(size, key, &out, length);
        }
        let s = self.stream.as_mut().ok_or(VepuError::NoMemory)?;
        s.logged |= 1 << key as u8;
        s.reference = target;
        s.need_idr = false;
        if key {
            s.idr_pic_id ^= 1;
            s.next_frame_num = 1;
        } else {
            s.next_frame_num = s.next_frame_num.wrapping_add(1);
        }
        Ok(Encoded { key, bytes })
    }

    /// The pre-processor's view of a BGRA picture, after checking that it holds every row.
    fn rgb_input(&self, size: PicSize, req: &Request) -> Result<Input, VepuError> {
        let stride = u64::from(req.stride_bytes);
        if stride % 4 != 0 || stride < u64::from(size.width()) * 4 {
            return Err(VepuError::BadPicture("stride"));
        }
        let needed = stride * u64::from(size.height() - 1) + u64::from(size.width()) * 4;
        if needed > req.len || req.bus.checked_add(req.len).is_none_or(|end| end > 1 << 32) {
            return Err(VepuError::BadPicture("picture memory"));
        }
        let row_length = if self.tuning.row_in_bytes { req.stride_bytes } else { req.stride_bytes / 4 };
        Ok(Input { luma: req.bus as u32, chroma: req.bus as u32, row_length, format: self.tuning.rgb_format, swap: self.tuning.rgb_swap })
    }

    pub(crate) fn buffer(&mut self, bytes: usize) -> Result<A::Buf, VepuError> {
        let buf = self.alloc.alloc(bytes, true).map_err(|_| VepuError::NoMemory)?;
        if buf.len() < bytes || buf.bus() == 0 || buf.bus() % PAGE as u64 != 0 || buf.bus() + buf.len() as u64 > 1 << 32 {
            self.alloc.free(buf);
            return Err(VepuError::NoMemory);
        }
        Ok(buf)
    }

    pub(crate) fn ensure_common(&mut self) -> Result<(), VepuError> {
        if self.common.is_some() {
            return Ok(());
        }
        let stream = self.buffer(STREAM_BYTES)?;
        let nal_table = match self.buffer(PAGE) {
            Ok(b) => b,
            Err(e) => {
                self.alloc.free(stream);
                return Err(e);
            }
        };
        let scratch = match self.buffer(PAGE) {
            Ok(b) => b,
            Err(e) => {
                self.alloc.free(stream);
                self.alloc.free(nal_table);
                return Err(e);
            }
        };
        self.common = Some(Common { stream, nal_table, scratch });
        Ok(())
    }

    /// Two reconstruction buffers for `size`, each with a patterned guard after it.
    pub(crate) fn recon_pair(&mut self, size: PicSize) -> Result<[A::Buf; 2], VepuError> {
        let bytes = size.recon_bytes() as usize;
        let a = self.buffer(bytes + PAGE)?;
        let b = match self.buffer(bytes + PAGE) {
            Ok(b) => b,
            Err(e) => {
                self.alloc.free(a);
                return Err(e);
            }
        };
        for buf in [&a, &b] {
            buf.write(bytes, &[GUARD; PAGE]);
        }
        Ok([a, b])
    }

    /// Whether both guards still hold their pattern.
    pub(crate) fn guards_intact(size: PicSize, recon: &[A::Buf; 2]) -> bool {
        recon.iter().all(|buf| {
            let mut page = [0; PAGE];
            buf.read(size.recon_bytes() as usize, &mut page);
            page.iter().all(|b| *b == GUARD)
        })
    }

    /// Replaces the stream when the size changes. The engine is idle between encodes, or dead.
    fn set_size(&mut self, size: PicSize) -> Result<(), VepuError> {
        self.ensure_common()?;
        if self.stream.as_ref().is_some_and(|s| s.size == size) {
            return Ok(());
        }
        let idr_pic_id = self.stream.as_ref().map_or(0, |s| s.idr_pic_id);
        if let Some(old) = self.stream.take() {
            old.recon.into_iter().for_each(|b| self.alloc.free(b));
        }
        let recon = self.recon_pair(size)?;
        self.stream = Some(Stream { size, recon, reference: 0, next_frame_num: 0, idr_pic_id, need_idr: true, logged: 0 });
        Ok(())
    }

    /// Runs one picture and recovers the engine if it fails.
    pub(crate) fn run_picture(&mut self, size: PicSize, input: Input, slice: Slice, qp: u8, (recon, reference): (u32, u32)) -> Result<Outputs, VepuError> {
        let common = self.common.as_ref().ok_or(VepuError::NoMemory)?;
        common.nal_table.write(0, &[0; PAGE]);
        let job = Job {
            size, input, slice, qp, skip_reluctance: self.rate.skip_reluctance(), recon, reference,
            stream: common.stream.bus() as u32,
            capacity: (common.stream.len().min(STREAM_BYTES) & !7) as u32,
            nal_table: common.nal_table.bus() as u32,
            scratch: common.scratch.bus() as u32,
            output_swap: self.tuning.output_swap,
        };
        let words = job.build()?;
        let result = self.start(&words).and_then(|()| self.finish(size));
        if let Err(e) = result {
            self.board.log(format_args!(
                "[vepu] picture {}x{} failed: {e:?} swreg109={:#x} swreg103={:#x} swreg53={:#x} swreg104={:#x}",
                size.width(), size.height(), self.r(regs::STATUS), self.r(regs::START), self.r(regs::STREAM_LIMIT), self.r(regs::MB_COUNT),
            ));
            self.recover();
        }
        result
    }

    fn r(&self, n: usize) -> u32 {
        self.regs.r32(swreg(n))
    }

    fn w(&self, n: usize, v: u32) {
        self.regs.w32(swreg(n), v);
    }

    fn start(&mut self, words: &[u32; regs::WORDS]) -> Result<(), VepuError> {
        if self.r(regs::START) & regs::START_ENABLE != 0 || self.r(regs::STATUS) & regs::STATUS_RAISED != 0 {
            return Err(VepuError::Busy);
        }
        // Tables are taken only while the encoder is off with its format selected (§3.7).
        self.w(regs::START, regs::START_H264);
        for n in regs::PENALTY_TABLE.chain(regs::programmed()) {
            self.w(n, words[n]);
        }
        self.w(regs::STATUS, words[regs::STATUS]);
        // Every buffer the CPU wrote is visible to the engine before it starts: `DmaMem::write`
        // ends with a barrier, and so does the frame's last draw.
        self.w(regs::START, words[regs::START]);
        Ok(())
    }

    fn finish(&mut self, size: PicSize) -> Result<Outputs, VepuError> {
        let started = self.clock.now_ns();
        let status = loop {
            let status = self.r(regs::STATUS);
            if status & (regs::STATUS_READY | regs::STATUS_ERRORS) != 0 {
                break status;
            }
            if self.clock.now_ns().saturating_sub(started) >= DEADLINE_NS {
                return Err(VepuError::Deadline);
            }
            self.clock.wait(MS);
        };
        let macroblocks = self.r(regs::MB_COUNT) >> 16;
        let out = Outputs {
            status,
            length: self.r(regs::STREAM_LIMIT),
            macroblocks,
            average_qp: (self.r(regs::QP_SUM) >> 11) * 2 / size.macroblocks(),
            rlc_sum: self.r(regs::RLC_SUM) & 0x3f_ffff,
            ns: self.clock.now_ns().saturating_sub(started),
        };
        let error = [
            (regs::STATUS_FUSE, VepuError::Fuse),
            (regs::STATUS_BUS, VepuError::Bus),
            (regs::STATUS_FULL, VepuError::BufferFull),
            (regs::STATUS_TIMEOUT, VepuError::HardwareTimeout),
        ].into_iter().find(|(bit, _)| status & bit != 0);
        if let Some((_, e)) = error {
            return Err(e);
        }
        self.acknowledge()?;
        if self.tuning.counts_macroblocks && macroblocks != size.macroblocks() {
            return Err(VepuError::Incomplete);
        }
        Ok(out)
    }

    /// Clears the status, and the enable bit should the engine have left it set.
    fn acknowledge(&mut self) -> Result<(), VepuError> {
        self.w(regs::STATUS, self.clear);
        if self.r(regs::STATUS) & regs::STATUS_RAISED != 0 && self.clear != regs::STATUS_ZERO {
            self.w(regs::STATUS, regs::STATUS_ZERO);
            self.clear = regs::STATUS_ZERO;
            self.board.log(format_args!("[vepu] status clears with {:#x}, not {:#x}", regs::STATUS_ZERO, regs::STATUS_CLEAR));
        }
        if self.r(regs::START) & regs::START_ENABLE != 0 {
            self.w(regs::START, regs::START_H264);
        }
        if self.r(regs::STATUS) & regs::STATUS_RAISED != 0 || self.r(regs::START) & regs::START_ENABLE != 0 {
            return Err(VepuError::Busy);
        }
        Ok(())
    }

    /// The bytes of the picture just coded.
    pub(crate) fn stream_length(&self, out: &Outputs) -> Result<usize, VepuError> {
        let common = self.common.as_ref().ok_or(VepuError::NoMemory)?;
        let bytes = match self.tuning.length {
            LengthSource::Bits => out.length.div_ceil(8),
            LengthSource::Bytes => out.length,
            LengthSource::NalTable => common.nal_table.r32(0),
        } as usize;
        let mut head = [0; 5];
        common.stream.read(0, &mut head);
        if bytes <= head.len() || bytes > common.stream.len().min(STREAM_BYTES) || start_code(&head).is_none() {
            return Err(VepuError::Incomplete);
        }
        Ok(bytes)
    }

    fn copy_out(&mut self, length: usize, mut emit: impl FnMut(usize, &[u8]) -> bool) -> Result<(), VepuError> {
        let common = self.common.as_ref().ok_or(VepuError::NoMemory)?;
        if self.chunk.is_empty() {
            self.chunk = vec![0; CHUNK];
        }
        for at in (0..length).step_by(CHUNK) {
            let piece = &mut self.chunk[..CHUNK.min(length - at)];
            common.stream.read(at, piece);
            if !emit(at, piece) {
                return Err(VepuError::Output);
            }
        }
        Ok(())
    }

    fn log_first(&self, size: PicSize, key: bool, out: &Outputs, length: usize) {
        let Some(common) = &self.common else { return };
        let mut head = [0; FIRST_BYTES];
        let shown = length.min(FIRST_BYTES);
        common.stream.read(0, &mut head[..shown]);
        let guards = self.stream.as_ref().is_none_or(|s| Self::guards_intact(size, &s.recon));
        self.board.log(format_args!(
            "[vepu] first {} {}x{}: {length} bytes in {} us, swreg53={:#x} swreg109={:#x} macroblocks={}/{} qp={} rlc={} guards={}",
            if key { "IDR" } else { "P" }, size.width(), size.height(), out.ns / 1000, out.length, out.status,
            out.macroblocks, size.macroblocks(), out.average_qp, out.rlc_sum, if guards { "intact" } else { "OVERRUN" },
        ));
        self.board.log(format_args!("[vepu] first {} NAL: {}", if key { "IDR" } else { "P" }, Hex(&head[..shown])));
    }

    /// The identity word, once the configuration word says that this is the encoder.
    fn identity(&self) -> Result<u32, VepuError> {
        let id = self.r(regs::IDENTITY);
        let config = self.r(regs::CONFIG);
        if config == CONFIG_RK3399 && id != 0 {
            return Ok(id);
        }
        self.board.log(format_args!(
            "[vepu] not the RK3399's encoder: identity={id:#x} config={config:#x} (expected {CONFIG_RK3399:#x}) mmu_status={:#x}",
            self.regs.r32(MMU_STATUS),
        ));
        Err(VepuError::Unreachable)
    }

    /// Leaves addresses untranslated (§1.5).
    fn bypass_mmu(&self) -> bool {
        let until = |bit: u32, set: bool| {
            let deadline = self.clock.now_ns() + MS;
            loop {
                if (self.regs.r32(MMU_STATUS) & bit != 0) == set {
                    return true;
                }
                if self.clock.now_ns() >= deadline {
                    return false;
                }
                self.clock.wait(SETTLE_NS);
            }
        };
        if self.regs.r32(MMU_STATUS) & MMU_PAGING != 0 {
            let mut done = true;
            for (command, bit, set) in [(2, MMU_STALLED, true), (1, MMU_PAGING, false), (3, MMU_STALLED, false)] {
                self.regs.w32(MMU_COMMAND, command);
                done = done && until(bit, set);
            }
            if !done {
                self.regs.w32(MMU_COMMAND, 6);
                self.clock.wait(SETTLE_NS);
                return false;
            }
        }
        self.regs.w32(MMU_INT_MASK, 0);
        self.regs.r32(MMU_STATUS) & MMU_PAGING == 0
    }

    /// Stops a failed job: the block's own reset, else the CRU's. The reconstruction is lost.
    fn recover(&mut self) {
        if soft_reset(&self.regs, &self.clock) && self.identity().is_ok() && self.bypass_mmu() {
            return;
        }
        self.board.log(format_args!("[vepu] soft reset did not stop the engine; resetting the block"));
        let back = self.board.reset() && self.identity().is_ok() && self.bypass_mmu() && is_idle(&self.regs);
        if !back {
            self.dead = true;
            self.board.log(format_args!("[vepu] the engine does not come back; hardware encoding is off until a reboot"));
        }
    }
}

impl<M, A: DmaAlloc, C, P> Drop for Vepu<M, A, C, P> {
    /// A stuck engine may still write to its buffers: those are never given back.
    fn drop(&mut self) {
        let buffers = self.stream.take().map(|s| s.recon).into_iter().flatten()
            .chain(self.common.take().map(|c| [c.stream, c.nal_table, c.scratch]).into_iter().flatten());
        for buf in buffers {
            if self.dead {
                core::mem::forget(buf);
            } else {
                self.alloc.free(buf);
            }
        }
    }
}

fn is_idle<M: Mmio>(regs: &M) -> bool {
    regs.r32(swreg(regs::START)) & regs::START_ENABLE == 0 && regs.r32(swreg(regs::STATUS)) & regs::STATUS_RAISED == 0
}

fn soft_reset<M: Mmio, C: Clock>(regs: &M, clock: &C) -> bool {
    regs.w32(SOFT_RESET, 1);
    clock.wait(SETTLE_NS);
    if regs.r32(swreg(regs::STATUS)) & regs::STATUS_RAISED != 0 {
        regs.w32(swreg(regs::STATUS), regs::STATUS_CLEAR);
        if regs.r32(swreg(regs::STATUS)) & regs::STATUS_RAISED != 0 {
            regs.w32(swreg(regs::STATUS), regs::STATUS_ZERO);
        }
    }
    regs.r32(SOFT_RESET) & 1 == 0 && is_idle(regs)
}

/// Stops the engine before another kernel takes over its memory: a running picture may finish
/// for `budget_ns`, then the block is reset. Takes no lock and no state. The caller has checked
/// that the block is powered, clocked and out of reset.
pub fn quiesce<M: Mmio, C: Clock>(regs: &M, clock: &C, budget_ns: u64) -> bool {
    let started = clock.now_ns();
    while regs.r32(swreg(regs::START)) & regs::START_ENABLE != 0
        && regs.r32(swreg(regs::STATUS)) & (regs::STATUS_READY | regs::STATUS_ERRORS) == 0
        && clock.now_ns().saturating_sub(started) < budget_ns
    {
        clock.wait(100_000);
    }
    soft_reset(regs, clock)
}

/// Bytes as two-digit hex, space separated.
pub(crate) struct Hex<'a>(pub &'a [u8]);

impl fmt::Display for Hex<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, b) in self.0.iter().enumerate() {
            write!(f, "{}{b:02x}", if i == 0 { "" } else { " " })?;
        }
        Ok(())
    }
}
