// SPDX-License-Identifier: MIT OR Apache-2.0
//! GB202 CFB7 H.264, from os/docs/hw/nvidia/gb202-nvenc.md revision 7.
//! One dedicated CA6F channel, one or two picture slots. The channel owner supplies
//! isolated mappings, DMA visibility, submission and the completion readback.
//! Keep all mappings alive through completion, including after a timeout.
#![forbid(unsafe_code)]

pub use crate::gsp_rpc::gb202::rm::{work_submit_token, SCHEDULE_DISABLE, SCHEDULE_ENABLE};
use crate::nvenc::{nvenc_instance, NVENC_MAX_DIM, NVENC_MIN_DIM};
use crate::pushbuf::{gpfifo_entry, PushBuf, GP_ENTRY_FLAG, GP_ENTRY_VA_BITS};
use crate::regs::{BLACKWELL_CHANNEL_GPFIFO_B, NV_CFB7_VIDEO_ENCODER};
use crate::surface::{blocklinear_offset_bpp, GOB_WIDTH_BYTES};
use crate::{GpuPtr, NvError};
use std::sync::Arc;

pub const CHANNEL_CLASS: u32 = BLACKWELL_CHANNEL_GPFIFO_B;
pub const ENCODER_CLASS: u32 = NV_CFB7_VIDEO_ENCODER;
pub const CHANNEL_ENTRIES: u32 = 4096;
pub const CHANNEL_ALLOC_ENGINE_TYPE: u32 = 0;
pub const GET_ENGINES: u32 = 0x20800170;
pub const GET_ENGINE_CLASSES: u32 = 0x20800124;
pub const CHANNEL_BIND: u32 = 0xa06f0104;
pub const CHANNEL_SCHEDULE: u32 = 0xa06f0103;
/// CPU-RM only. Raw GSP clients compute the token with `work_submit_token`.
pub const GET_WORK_SUBMIT_TOKEN: u32 = 0xc36f0108;
pub const EXTENDED_BASE_ZERO: u64 = 4 << 32;
pub(crate) const SUBCHANNEL: u32 = 4;

fn read_word(bytes: &[u8], offset: usize) -> Result<u32, NvError> {
    let Some(&[a, b, c, d]) = bytes.get(offset..offset + 4) else {
        return Err(NvError::InvalidArg("truncated NVENC record"));
    };
    Ok(u32::from_le_bytes([a, b, c, d]))
}

/// A candidate from the subdevice engine list. Confirm its per-engine class
/// list separately. No host pointer from GET_ENGINE_CLASSES goes on the wire.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NvencEngine {
    engine_type: u32,
    instance: u32,
}

impl NvencEngine {
    pub fn from_engine_type(engine_type: u32) -> Option<Self> {
        Some(Self { engine_type, instance: nvenc_instance(engine_type)? })
    }

    /// The bind/group engine type. CA6F itself is allocated with engineType zero.
    pub fn engine_type(self) -> u32 {
        self.engine_type
    }

    pub fn instance(self) -> u32 {
        self.instance
    }

    /// NV_MSENC_ALLOCATION_PARAMETERS. None means a null pointer and size zero.
    pub fn allocation_params(self, classes: &[u32]) -> Result<Option<[u8; 12]>, NvError> {
        if !classes.contains(&ENCODER_CLASS) {
            return Err(NvError::InvalidArg("CFB7 absent from engine class list"));
        }
        if self.instance == 0 {
            return Ok(None);
        }
        let mut bytes = [0; 12];
        bytes[..4].copy_from_slice(&12u32.to_le_bytes());
        bytes[8..].copy_from_slice(&self.instance.to_le_bytes());
        Ok(Some(bytes))
    }
}

/// Parse the inline 340-byte GET_ENGINES reply, ignoring stale slots past count.
pub fn discover_engines(reply: &[u8]) -> Result<Vec<NvencEngine>, NvError> {
    let count = read_word(reply, 0)? as usize;
    if reply.len() < 340 || count > 84 {
        return Err(NvError::InvalidArg("invalid GET_ENGINES reply"));
    }
    let mut found = Vec::new();
    for index in 0..count {
        if let Some(engine) = NvencEngine::from_engine_type(read_word(reply, 4 + 4 * index)?) {
            if !found.contains(&engine) {
                found.push(engine);
            }
        }
    }
    Ok(found)
}

/// Submit once, before the first picture on this dedicated channel.
pub fn channel_init() -> PushBuf {
    let mut pb = PushBuf::new();
    pb.set_object(SUBCHANNEL, ENCODER_CLASS).inc(SUBCHANNEL, 0x204, &[1_600_000]);
    pb
}

/// The captured CA6F segments run at level zero with extended base zero.
pub fn channel_segment(va: GpuPtr, words: u32) -> Result<u64, NvError> {
    let entry = gpfifo_entry(va.0, words)?;
    if va.0 + u64::from(words) * 4 > 1 << GP_ENTRY_VA_BITS {
        return Err(NvError::InvalidArg("CA6F segment crosses the 40-bit address limit"));
    }
    Ok(entry & !GP_ENTRY_FLAG)
}

/// CFB7 records a count of stacked GOBs. COPY4 takes its logarithm.
pub const GOB_HEIGHT_LOG2: u8 = 1;
pub const SETUP_BYTES: usize = 0x9000;
pub const RC_BYTES: usize = 0x3000;
pub const STATUS_BYTES: usize = 0x1000;
pub const STATUS_RECORD_BYTES: usize = 128;
/// The largest picture a session takes: 4096x2304, or any other shape of as many macroblocks.
pub const MAX_MACROBLOCKS: u32 = 256 * 144;
pub const MIN_FPS: u32 = 24;
pub const MAX_FPS: u32 = 240;
pub const DEFAULT_BITRATE_KBPS: u32 = 20_000;

/// The picture keeps its exact size. CFB7 allocations round each coded plane
/// up to 32 rows, independently of the two-GOB block height (16 rows).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Nv12Layout {
    width: u32,
    height: u32,
    pitch: u32,
    luma: usize,
    chroma: usize,
}

impl Nv12Layout {
    pub fn new(width: u32, height: u32) -> Result<Self, NvError> {
        let valid = |n: u32| (NVENC_MIN_DIM..=NVENC_MAX_DIM).contains(&n) && n % 2 == 0;
        if !valid(width) || !valid(height) {
            return Err(NvError::InvalidArg("NV12 requires even dimensions in 16..=4096"));
        }
        let pitch = width.next_multiple_of(GOB_WIDTH_BYTES);
        let coded = height.next_multiple_of(16);
        let plane = |rows: u32| pitch as usize * rows.next_multiple_of(32) as usize;
        Ok(Self { width, height, pitch, luma: plane(coded), chroma: plane(coded / 2) })
    }

    pub(crate) fn dimensions(self) -> [u32; 2] {
        [self.width, self.height]
    }

    pub fn pitch(self) -> u32 {
        self.pitch
    }

    pub fn uv_offset(self) -> usize {
        self.luma
    }

    pub fn bytes(self) -> usize {
        self.luma + self.chroma
    }

    fn mb_size(self) -> [u32; 2] {
        [self.width.div_ceil(16), self.height.div_ceil(16)]
    }

    fn macroblocks(self) -> u32 {
        let [w, h] = self.mb_size();
        w * h
    }

    /// Synthetic input only. Y is followed by interleaved UV with the same
    /// source stride. Match COPY4's BL_8 and BL_16 sectors, respectively.
    pub fn pack(self, src: &[u8], stride: usize, dst: &mut [u8]) -> Result<(), NvError> {
        let rows = self.height as usize;
        let needed = stride.checked_mul(rows + rows / 2)
            .ok_or(NvError::InvalidArg("NV12 stride overflow"))?;
        if stride < self.width as usize || src.len() < needed || dst.len() < self.bytes() {
            return Err(NvError::InvalidArg("short NV12 plane or pitch"));
        }
        dst[..self.bytes()].fill(0);
        for (start, count, base, bpp) in [(0, rows, 0, 1), (rows, rows / 2, self.luma, 2)] {
            let strip = 8 * bpp;
            for y in 0..count {
                let row = (start + y) * stride;
                for (i, run) in src[row..row + self.width as usize].chunks(strip as usize).enumerate() {
                    let offset = blocklinear_offset_bpp(i as u32 * strip, y as u32, self.pitch, GOB_HEIGHT_LOG2, bpp);
                    let at = base + offset as usize;
                    dst[at..at + run.len()].copy_from_slice(run);
                }
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Memory {
    Vram,
    CpuVisible,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BufferSpec {
    pub bytes: usize,
    pub alignment: usize,
    pub memory: Memory,
}

/// One allocation per field, including each member of each pair.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NvencBuffers<T> {
    pub input: T,
    pub dpb: [T; 2],
    pub scratch: T,
    pub coloc: T,
    pub me_aux: [T; 2],
    pub setup: T,
    pub status: T,
    pub rc: T,
    pub zero_aux: T,
    pub bitstream: T,
    pub semaphore: T,
}

impl<T: Copy> NvencBuffers<T> {
    fn all(self) -> [T; 13] {
        [self.input, self.dpb[0], self.dpb[1], self.scratch, self.coloc, self.me_aux[0],
            self.me_aux[1], self.setup, self.status, self.rc, self.zero_aux, self.bitstream, self.semaphore]
    }

    fn from_all([input, d0, d1, scratch, coloc, m0, m1, setup, status, rc, zero_aux, bitstream, semaphore]: [T; 13]) -> Self {
        Self { input, dpb: [d0, d1], scratch, coloc, me_aux: [m0, m1], setup, status, rc, zero_aux, bitstream, semaphore }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Mapping {
    pub va: GpuPtr,
    pub bytes: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Gb202NvencMemoryPlan {
    pub surface: Nv12Layout,
    pub buffers: NvencBuffers<BufferSpec>,
    pub coloc_stride: usize,
    pub scratch_used: usize,
}

impl Gb202NvencMemoryPlan {
    /// The working buffers grow with the macroblock grid (gb202-nvenc, "Buffer sizes by
    /// resolution"). Sizes the hardware is not known to stay inside are refused, never guessed.
    pub fn new(width: u32, height: u32) -> Result<Self, NvError> {
        let surface = Nv12Layout::new(width, height)?;
        let [w, h] = surface.mb_size().map(|n| n as usize);
        if surface.macroblocks() > MAX_MACROBLOCKS {
            return Err(NvError::InvalidArg("CFB7 picture exceeds 36864 macroblocks"));
        }
        let scratch_used = (w * 6144).next_multiple_of(4096);
        let coloc_stride = (64 * w * (h.next_multiple_of(4) + 2)).next_multiple_of(512);
        let me = coloc_stride.next_multiple_of(0x1_0000);
        let aux = (256 * h).next_multiple_of(4096) + 4096;
        let output = (391 * w * h).next_multiple_of(4096) + 4096;
        let vram = |bytes| BufferSpec { bytes, alignment: 256, memory: Memory::Vram };
        let host = |bytes| BufferSpec { bytes, alignment: 256, memory: Memory::CpuVisible };
        let buffers = NvencBuffers {
            input: vram(surface.bytes()),
            dpb: [vram(surface.bytes()); 2],
            scratch: vram(scratch_used.next_multiple_of(0x1_0000)),
            // Two pictures are live. Two spare strides keep a stray read inside the pool.
            coloc: vram((4 * coloc_stride).next_multiple_of(4096)),
            me_aux: [vram(me); 2],
            setup: host(SETUP_BYTES),
            status: host(STATUS_BYTES),
            rc: host(RC_BYTES),
            zero_aux: host(aux),
            bitstream: host(output),
            semaphore: BufferSpec { bytes: 4, alignment: 4, memory: Memory::CpuVisible },
        };
        Ok(Self { surface, buffers, coloc_stride, scratch_used })
    }

    /// Enough of every buffer for any picture `new` takes, so a session changes size without
    /// a new mapping. Every size grows with the height: the tallest grid of each width bounds it.
    pub fn largest() -> NvencBuffers<BufferSpec> {
        let side = NVENC_MAX_DIM / 16;
        let mut specs = [BufferSpec { bytes: 0, alignment: 1, memory: Memory::Vram }; 13];
        for w in 1..=side {
            let h = side.min(MAX_MACROBLOCKS / w);
            let plan = Self::new(w * 16, h * 16).expect("a grid inside both limits");
            for (largest, spec) in specs.iter_mut().zip(plan.buffers.all()) {
                *largest = BufferSpec { bytes: spec.bytes.max(largest.bytes), ..spec };
            }
        }
        NvencBuffers::from_all(specs)
    }

    fn validate(&self, mappings: NvencBuffers<Mapping>) -> Result<(), NvError> {
        let mut ranges = [(0, 0); 13];
        for (i, (spec, map)) in self.buffers.all().into_iter().zip(mappings.all()).enumerate() {
            let start = map.va.0;
            let end = start.checked_add(map.bytes as u64)
                .ok_or(NvError::InvalidArg("CFB7 mapping wraps GPU VA"))?;
            if start == 0 || start % spec.alignment as u64 != 0 || map.bytes < spec.bytes {
                return Err(NvError::InvalidArg("missing, misaligned or undersized CFB7 mapping"));
            }
            if ranges[..i].iter().any(|&(lo, hi)| start < hi && lo < end) {
                return Err(NvError::InvalidArg("overlapping CFB7 mappings"));
            }
            ranges[i] = (start, end);
        }
        if mappings.semaphore.va.0 >> 40 != 0 {
            return Err(NvError::InvalidArg("CFB7 semaphore requires a 40-bit byte address"));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FrameKind {
    Idr,
    P,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Picture {
    pub kind: FrameKind,
    pub index: u32,
    pub frame_num: u8,
    pub poc: u16,
    pub idr_pic_id: u16,
    pub slot: usize,
}

impl Picture {
    // [PROVISIONAL] Beyond the captured pair, alternate physical outputs and
    // rebind the last completed one as logical L0[0]. POC type 2, no B frames.
    fn next(kind: FrameKind, previous: Option<Self>) -> Result<Self, NvError> {
        let Some(last) = previous else {
            if kind != FrameKind::Idr {
                return Err(NvError::InvalidArg("P picture needs a completed reference"));
            }
            return Ok(Self { kind, index: 0, frame_num: 0, poc: 0, idr_pic_id: 0, slot: 0 });
        };
        let idr = kind == FrameKind::Idr;
        Ok(Self {
            kind,
            index: last.index.wrapping_add(1),
            frame_num: if idr { 0 } else { last.frame_num.wrapping_add(1) },
            poc: if idr { 0 } else { last.poc.wrapping_add(2) },
            idr_pic_id: last.idr_pic_id ^ u16::from(idr),
            slot: 1 - last.slot,
        })
    }
}

/// Write little-endian words into a size-checked setup or RC image. All
/// offsets and array lengths are fixed by the CFB7 revision 6 layout.
fn write_words(dst: &mut [u8], offset: usize, words: &[u32]) {
    for (out, word) in dst[offset..].chunks_exact_mut(4).zip(words) {
        out.copy_from_slice(&word.to_le_bytes());
    }
}

/// Initialize 0724 once per session. The hardware owns its contents thereafter.
pub fn initialize_rc(dst: &mut [u8]) -> Result<(), NvError> {
    let dst = dst.get_mut(..RC_BYTES).ok_or(NvError::InvalidArg("short CFB7 RC buffer"))?;
    dst.fill(0);
    for base in [0, 0x100] {
        write_words(dst, base, &[
            0x0061a800, 0, 24, 12, 48, 24, 24, 24,
            12, 12, 12, 48, 48, 48, 0xf90, 0,
        ]);
        write_words(dst, base + 0x50, &[0x100, 26]);
    }
    write_words(dst, 0x4c, &[0xfff70007]);
    Ok(())
}

const ME: usize = 0x3000;
const MD: usize = 0x3c00;
const QUANT: usize = 0x4400;
const SLICE: usize = 0x5000;
const EXTENDED: usize = 0x7000;

fn write_controls(dst: &mut [u8], idr: bool) {
    write_words(dst, ME, &[0x00074002, 0x0f004001, 0x00fc1ffc]);
    if idr {
        write_words(dst, SLICE, &[0x00900100, 0, 0x00330000, 0]);
        write_words(dst, ME + 0x0c, &[0x28000000]);
        write_words(dst, ME + 0x14, &[0xa0000000]);
        write_words(dst, ME + 0x2c, &[0x1c1c0000, 0x1c]);
    } else {
        write_words(dst, SLICE, &[0x00b80100, 0, 0x00330000, 1]);
        write_words(dst, ME + 0x0c, &[0x29aa26ac]);
        write_words(dst, ME + 0x14, &[0xa2000000, 0x1b6]);
        write_words(dst, ME + 0x2c, &[0xff1e0c0c, 0x000c0c1e, 1]);
        for i in 0..6 {
            write_words(dst, ME + 0x38 + 12 * i, &[0xff0c0c00, 0x0c0c, 1]);
        }
        write_words(dst, ME + 0x90, &[0x008c0000, 0x062d565b, 0x46880000]);
    }
    write_words(dst, MD, &[
        0, 0x03ffffff, 0x0800000f, 0xffff0000,
        0xffffffff, 0x0002ffff, 0xfffcfffe, 0xfffffffe,
        0, 0x00030020, 2, 0x00130009,
        0xffff0000, 0x3ce2ffff, 0x99080000, if idr { 0x121 } else { 0x1a1 },
    ]);
    write_words(dst, QUANT, &[
        0xaaff056b, 0x000fffaa, 0x000f0f0f, 0,
        0x036e03ff, 0x02aa0334, 0x0334036e, 0x020002aa,
        0x02aa0334, 0x019a0200, 0x020002aa, 0x019a019a,
        0x024a02aa, 0x01c80222, 0x0222024a, 0x015601c8,
        0x01c80222, 0x01240156, 0x015601c8, 0x01120124,
        0x015602aa,
    ]);
    write_words(dst, QUANT + 0x54, &[0x02aa02aa; 8]);
    write_words(dst, QUANT + 0x74, &[0x01560156; 8]);
}

fn qp_word(qp: u8) -> Result<u32, NvError> {
    // [PROVISIONAL] Only the measured presets have known I/B adjustments.
    // Otherwise use uniform constant QP (0 does not imply lossless).
    let (b, i) = match qp {
        23 => (30, 18),
        30 => (39, 24),
        0..=51 => (qp, qp),
        _ => return Err(NvError::InvalidArg("H.264 QP exceeds 51")),
    };
    Ok(u32::from_le_bytes([0x22, qp, b, i]))
}

/// The surface API supplies a CBR target in kb/s. Without one, use the
/// advertised nominal rate and let VBR pictures borrow up to twice that rate.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Rate {
    average: u32,
    peak: u32,
}

impl Rate {
    fn for_stream(kbps: u32) -> Result<Self, NvError> {
        if kbps == 0 {
            let average = DEFAULT_BITRATE_KBPS * 1000;
            return Ok(Self { average, peak: 2 * average });
        }
        let bps = kbps.checked_mul(1000).ok_or(NvError::InvalidArg("CFB7 bitrate overflow"))?;
        Ok(Self { average: bps, peak: bps })
    }
}

/// CFB7 owns the shared 0724 buffer after initialization. Its per-picture
/// fullness echo in 0718 is safe to consume even with a second encode pending.
struct RateFeedback {
    rate: Rate,
    qp_q8: i64,
    debt: i64,
}

impl RateFeedback {
    fn new(rate: Rate, fps: u32, mbs: u32) -> Self {
        // The 60 Hz synthetic capture used about 48 bits/MB at QP 23.
        // Approximate six QP per doubling around that starting point.
        let reference = 48 * i64::from(fps) * i64::from(mbs);
        let target = i64::from(rate.average);
        let qp_q8 = 256 * 23 + 256 * 18 * (reference - target) / (reference + target);
        Self { rate, qp_q8, debt: 0 }
    }

    fn qp(&self) -> u8 {
        ((self.qp_q8 + 128) >> 8) as u8
    }

    fn observe(&mut self, rate: Rate, fps: u32, status: CompletionStatus, prefix_bytes: usize) {
        // Accumulate in bits * fps to avoid rounding the target every picture.
        // Bound the integral by the reported reservoir and eight frames of debt.
        let actual = (i64::from(status.total_bits) + prefix_bytes as i64 * 8) * i64::from(fps);
        let target = i64::from(rate.average);
        let limit = (i64::from(status.rc_echo) * i64::from(fps)).min(8 * target);
        if self.rate != rate {
            self.rate = rate;
            self.debt = 0;
        }
        let error = actual - target;
        self.debt = (self.debt + error).clamp(-limit, limit);
        // VBR absorbs short bursts. Correct a peak violation at full gain.
        let pressure = if rate.peak > rate.average && actual <= i64::from(rate.peak) { error / 4 } else { error };
        let step = (pressure + self.debt / 8) * 512 / target;
        self.qp_q8 = (self.qp_q8 + step.clamp(-512, 512)).clamp(0, 51 * 256);
    }
}

fn write_setup(dst: &mut [u8], plan: &Gb202NvencMemoryPlan, level: u8, fps: u32, pic: Picture, qp: u8, rate: Option<Rate>) -> Result<(), NvError> {
    let dst = dst.get_mut(..SETUP_BYTES).ok_or(NvError::InvalidArg("short CFB7 setup buffer"))?;
    // Keep the controlled QP continuous through the measured fixed presets.
    let qp = if rate.is_some() { u32::from_le_bytes([0x22, qp, qp, qp]) } else { qp_word(qp)? };
    let idr = pic.kind == FrameKind::Idr;
    let s = plan.surface;
    let mbs = s.macroblocks();
    dst.fill(0);
    write_words(dst, 0, &[0xcfb70006]);
    let [coded_w, coded_h] = s.mb_size().map(|n| n * 16);
    // The input has the picture's own size. The reference and the reconstruction are whole macroblocks.
    for (base, w, h) in [(0x04, coded_w, coded_h), (0x24, s.width, s.height), (0x44, coded_w, coded_h)] {
        write_words(dst, base, &[(h - 1) << 16 | (w - 1), s.pitch << 16 | s.pitch]);
        write_words(dst, base + 28, &[1 << GOB_HEIGHT_LOG2]);
    }
    write_words(dst, 0x34, &[(s.luma >> 9) as u32, 0, (s.chroma >> 9) as u32]);
    // High profile with CABAC and 8x8 transform. Revision 4 has no CAVLC
    // setup capture from which to isolate the individual bits of 0x500.
    write_words(dst, 0x64, &[0x14490064 | u32::from(level) << 8, 0x500, 0xc0, qp]);
    write_words(dst, 0x74, &[0x33000000, 0x03063333, 0x100, 0x100, 0x100, fps << 8]);
    let bps = rate.map_or(2_000_000, |r| r.average);
    let bits_per_mb = bps / fps / mbs;
    write_words(dst, 0x8c, &[
        4_000_000, 4_000_000, if idr { 0x001e8480 } else { 0x001e4880 }, 4_000_000,
        bps, 250, 249, bps / 5 / mbs, bits_per_mb.max(1), bits_per_mb,
    ]);
    write_words(dst, 0xb8, &[0x00010040, 0x00010100]);
    dst[0xc8..0xd8].fill(0xfe);
    if !idr {
        dst[0xc8] = 0;
        dst[0xd8..0x168].fill(0xff);
        dst[0xd8] = 1;
        for i in 0..8 {
            write_words(dst, 0xe8 + i * 16, &[0xffff0100]);
        }
        dst[0x168..0x170].fill(0xfe);
    }
    write_words(dst, 0x17c, &[u32::from(pic.poc) << 16 | u32::from(pic.frame_num), u32::from(pic.idr_pic_id)]);
    // One entry per control, zero count-minus-one bytes and output offset.
    write_words(dst, 0x18c, &[SLICE as u32, ME as u32, MD as u32, QUANT as u32]);
    write_words(dst, 0x19c, &[
        (plan.scratch_used >> 4) as u32, plan.buffers.bitstream.bytes as u32, 0,
        if idr { 0x9c } else { 0x90 },
    ]);
    write_words(dst, 0x1b4, &[0x100, 0x100, EXTENDED as u32]);
    write_words(dst, 0x1c8, &[0x07000000, 0x00c80008]);
    write_words(dst, 0x1d4, &[(plan.buffers.zero_aux.bytes >> 4) as u32, 0x100]);
    // [PROVISIONAL] 0x80031704 occurred at both sizes. One wide capture
    // had 0x80109b45 instead. The meaning of this extension is unknown.
    write_words(dst, 0x200, &[0x80031704, 0, 0x999]);
    write_controls(dst, idr);
    Ok(())
}

fn frame_commands(
    plan: &Gb202NvencMemoryPlan,
    maps: &NvencBuffers<Mapping>,
    pic: Picture,
    payload: u32,
) -> Result<PushBuf, NvError> {
    // Nine scalar methods and either twelve or seventeen 64-bit addresses.
    let pairs = if pic.kind == FrameKind::Idr { 12 } else { 17 };
    let mut pb = PushBuf::new();
    pb.words.try_reserve_exact(9 * 2 + pairs * 3).map_err(|_| NvError::DmaOutOfMemory)?;
    pb.inc(SUBCHANNEL, 0x200, &[1])
        .inc(SUBCHANNEL, 0x700, &[0x1303])
        .inc(SUBCHANNEL, 0x704, &[pic.index]);

    // Mapping extents and alignment were checked on binding the session.
    // Send both halves to the SAME method, even when bits 63:40 are zero.
    let mut address = |method, va: u64| {
        pb.non_inc(SUBCHANNEL, method, &[(va >> 8) as u32, (va >> 40) as u32]);
    };
    let uv = plan.surface.uv_offset() as u64;
    let coloc = |slot: usize| maps.coloc.va.0 + (slot * plan.coloc_stride) as u64;
    let previous = 1 - pic.slot;
    let recon = maps.dpb[pic.slot].va.0;
    address(0x710, maps.setup.va.0);
    address(0x720, maps.scratch.va.0);
    if pic.kind == FrameKind::P {
        address(0x728, coloc(previous));
    }
    address(0x72c, coloc(pic.slot));
    if pic.kind == FrameKind::P {
        address(0x738, maps.me_aux[0].va.0);
        address(0x73c, maps.me_aux[1].va.0);
    }
    address(0x724, maps.rc.va.0);
    address(0x730, recon);
    address(0x74c, recon + uv);
    address(0x718, maps.status.va.0);
    address(0x71c, maps.bitstream.va.0);
    address(0x734, maps.input.va.0);
    address(0x740, maps.input.va.0 + uv);
    address(0x744, maps.input.va.0 + uv);
    address(0x70c, maps.zero_aux.va.0);
    if pic.kind == FrameKind::P {
        let reference = maps.dpb[previous].va.0;
        address(0x400, reference);
        address(0x440, reference + uv);
    }

    // Engine completion uses the unshifted byte address, high word first.
    // EXECUTE, 32-bit release, then the trailing engine flush/barrier.
    let sem = maps.semaphore.va.0;
    pb.inc(SUBCHANNEL, 0x300, &[0])
        .inc(SUBCHANNEL, 0x240, &[(sem >> 32) as u32])
        .inc(SUBCHANNEL, 0x244, &[sem as u32])
        .inc(SUBCHANNEL, 0x248, &[payload])
        .inc(SUBCHANNEL, 0x304, &[0])
        .inc(SUBCHANNEL, 0x304, &[0x30000]);
    Ok(pb)
}

#[derive(Default)]
struct Rbsp {
    bytes: Vec<u8>,
    partial: u8,
    used: u8,
}

impl Rbsp {
    fn bit(&mut self, value: bool) {
        self.partial = self.partial << 1 | u8::from(value);
        self.used += 1;
        if self.used == 8 {
            self.bytes.push(self.partial);
            self.partial = 0;
            self.used = 0;
        }
    }

    fn bits(&mut self, value: u64, width: u32) {
        for shift in (0..width).rev() {
            self.bit(value >> shift & 1 != 0);
        }
    }

    // One extra bit accommodates the entire u32 and signed i32 domains.
    fn golomb(&mut self, code_num: u64) {
        let n = code_num + 1;
        let zeros = 63 - n.leading_zeros();
        self.bits(0, zeros);
        self.bits(n, zeros + 1);
    }

    fn ue(&mut self, value: u32) {
        self.golomb(u64::from(value));
    }

    fn se(&mut self, value: i32) {
        self.golomb(u64::from(value.unsigned_abs()) * 2 - u64::from(value > 0));
    }

    fn annex_b(mut self, header: u8) -> Vec<u8> {
        self.bit(true);
        while self.used != 0 {
            self.bit(false);
        }
        let mut out = vec![0, 0, 0, 1, header];
        let mut zeros = 0;
        for byte in self.bytes {
            if zeros == 2 && byte <= 3 {
                out.push(3);
                zeros = 0;
            }
            out.push(byte);
            zeros = if byte == 0 { zeros + 1 } else { 0 };
        }
        out
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Entropy {
    Cavlc,
    Cabac,
}

/// Standalone parameter sets also support cropped, even-sized NV12 pictures.
/// The two-frame captures use 30 Hz. The wide 60 Hz stream requires level 5.2.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct H264Headers {
    pub sps: Vec<u8>,
    pub pps: Vec<u8>,
    pub level_idc: u8,
}

impl H264Headers {
    pub fn new(width: u32, height: u32, fps: u32, entropy: Entropy) -> Result<Self, NvError> {
        Self::build(width, height, fps, entropy, true)
    }

    fn build(width: u32, height: u32, fps: u32, entropy: Entropy, fixed_hrd: bool) -> Result<Self, NvError> {
        let surface = Nv12Layout::new(width, height)?;
        let [w, h] = surface.mb_size();
        let count = surface.macroblocks();
        // H.264 Annex A picture/rate and per-axis bounds, starting at the
        // smallest captured level.
        let levels = [
            (21, 792, 7_920), (30, 1_620, 40_500), (31, 3_600, 108_000),
            (32, 5_120, 216_000), (40, 8_192, 245_760), (42, 8_704, 522_240),
            (50, 22_080, 589_824), (51, 36_864, 983_040), (52, 36_864, 2_073_600),
            (60, 139_264, 4_177_920), (61, 139_264, 8_355_840), (62, 139_264, 16_711_680),
        ];
        let Some((level_idc, _, _)) = levels.into_iter().find(|&(_, max_fs, max_rate)| {
            count <= max_fs && w.max(h).pow(2) <= 8 * max_fs && fps > 0 && fps <= max_rate / count
        }) else {
            return Err(NvError::InvalidArg("unsupported H.264 frame rate"));
        };
        let time_scale = fps.checked_mul(2000).ok_or(NvError::InvalidArg("H.264 time scale overflow"))?;

        let mut s = Rbsp::default();
        s.bits(100, 8); // High
        s.bits(0, 8); // constraint and reserved bits
        s.bits(u64::from(level_idc), 8);
        s.ue(0); // SPS id
        s.ue(1); // 4:2:0
        s.ue(0); // 8-bit Y
        s.ue(0); // 8-bit UV
        s.bit(false); // transform bypass
        s.bit(false); // scaling matrix
        s.ue(4); // 8-bit frame_num
        s.ue(2); // pic_order_cnt_type
        s.ue(3); // max_num_ref_frames
        s.bit(false); // frame_num gaps
        s.ue(w - 1);
        s.ue(h - 1);
        s.bit(true); // progressive
        s.bit(true); // direct_8x8_inference
        let crop = w * 16 != width || h * 16 != height;
        s.bit(crop);
        if crop {
            s.ue(0);
            s.ue((w * 16 - width) / 2);
            s.ue(0);
            s.ue((h * 16 - height) / 2);
        }
        s.bit(true); // VUI
        s.bit(true); // aspect ratio
        s.bits(1, 8); // square pixels
        s.bits(0, 3); // no overscan, video signal or chroma location
        s.bit(true); // timing
        s.bits(1000, 32);
        s.bits(u64::from(time_scale), 32);
        s.bit(true); // fixed frame rate

        // Keep the captured 2 Mb/s NAL HRD entry for fixed-QP streams.
        // Adaptive streams can change target without replacing parameter sets.
        s.bit(fixed_hrd);
        if fixed_hrd {
            s.ue(0);
            s.bits(0, 8); // bit rate and CPB size scales
            s.ue(31_249);
            s.ue(249_999);
            s.bit(false);
            for length in [23, 15, 5, 2] {
                s.bits(length, 5);
            }
        }
        s.bit(false); // VCL HRD
        if fixed_hrd {
            s.bit(false); // low_delay_hrd
        }
        s.bit(true); // pic_struct_present
        s.bit(true); // bitstream restrictions
        s.bit(true); // vectors over picture boundaries
        s.ue(0);
        s.ue(0);
        s.ue(13);
        s.ue(9);
        s.ue(0); // no reordered pictures
        s.ue(3); // max_dec_frame_buffering

        let mut p = Rbsp::default();
        p.ue(0); // PPS id
        p.ue(0); // SPS id
        p.bit(entropy == Entropy::Cabac);
        p.bit(false); // bottom field order
        p.ue(0); // one slice group
        p.ue(2); // default L0 ref count minus one
        p.ue(0); // default L1 ref count minus one
        p.bits(0, 3); // no weighted prediction
        p.se(0); // initial QP minus 26
        p.se(0); // initial QS minus 26
        p.se(0); // chroma QP offset
        p.bit(true); // deblocking filter control
        p.bit(false); // constrained intra
        p.bit(false); // redundant picture count
        p.bit(true); // 8x8 transform
        p.bit(false); // scaling matrix
        p.se(0); // second chroma QP offset
        Ok(Self { sps: s.annex_b(0x67), pps: p.annex_b(0x68), level_idc })
    }
}

pub(crate) fn validate_slice(idr: bool, slice: &[u8]) -> Result<(), NvError> {
    if slice.len() <= 5 || !slice.starts_with(&[0, 0, 0, 1, if idr { 0x65 } else { 0x61 }]) {
        return Err(NvError::InvalidArg("unexpected CFB7 Annex-B slice"));
    }
    Ok(())
}

/// A single slice already contains its start code and emulation prevention.
/// Preserve it byte for byte. Parameter sets are repeated only at IDRs.
pub fn assemble_annex_b_frame(idr: bool, sps: &[u8], pps: &[u8], hw_slice_bytes: &[u8]) -> Result<Vec<u8>, NvError> {
    let nal = |bytes: &[u8], header| bytes.len() > 5 && bytes.starts_with(&[0, 0, 0, 1, header]);
    validate_slice(idr, hw_slice_bytes)?;
    if idr && (!nal(sps, 0x67) || !nal(pps, 0x68)) {
        return Err(NvError::InvalidArg("invalid Annex-B parameter sets"));
    }
    let parts = if idr { [sps, pps, hw_slice_bytes] } else { [&[][..], &[][..], hw_slice_bytes] };
    let bytes = parts.iter().try_fold(0usize, |n, part| n.checked_add(part.len()))
        .ok_or(NvError::InvalidArg("Annex-B packet size overflow"))?;
    let mut packet = Vec::new();
    packet.try_reserve_exact(bytes).map_err(|_| NvError::DmaOutOfMemory)?;
    for part in parts {
        packet.extend_from_slice(part);
    }
    Ok(packet)
}

/// Decoded 0718 record for a successful, single-slice picture.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CompletionStatus {
    pub index: u32,
    /// Low 2 bits of `nvenc_pic_stat_s` word 1 (`error_status`, diagnostic telemetry;
    /// `0` on Linux 610.57.04, `2` across healthy bare-metal 570.144.00 frames).
    pub error_status: u8,
    pub kind: FrameKind,
    pub total_bits: u32,
    pub payload_bits: u32,
    pub slice_count: u16,
    pub avg_qp: u16,
    pub rc_echo: u32,
    pub slice_offset: u32,
    pub bytes: usize,
    pub macroblocks: u32,
    pub cost: [u32; 2],
    pub qp_echo: u32,
}

impl CompletionStatus {
    pub fn parse(status: &[u8], capacity: usize) -> Result<Self, NvError> {
        if status.len() < STATUS_RECORD_BYTES {
            return Err(NvError::InvalidArg("truncated CFB7 status"));
        }
        let word = |offset| read_word(status, offset);
        // Word 1 splits into [1:0] error_status and [31:2] ucode_error_status (gb202-nvenc r6).
        let status_word = word(4)?;
        if (status_word >> 2) != 0 {
            return Err(NvError::InvalidArg("CFB7 encoder reported a microcode error"));
        }
        let error_status = (status_word & 3) as u8;
        let total_bits = word(8)?;
        let payload_bits = word(0xc)?;
        let picture = word(0x10)?;
        let slice_count = (picture >> 16) as u16;
        let kind = match picture & 0xffff {
            3 => FrameKind::Idr,
            0 => FrameKind::P,
            _ => return Err(NvError::InvalidArg("unexpected CFB7 picture type")),
        };
        let slice_offset = word(0x20)?;
        let count = word(0x24)?; // exact byte count, including start codes and CABAC zero stuffing
        if slice_offset != 0 || slice_count == 0 || count <= 5 || count as usize > capacity {
            return Err(NvError::InvalidArg("invalid or overflowing CFB7 slice extent"));
        }
        // First Annex-B start code is 4 bytes (32 bits); each additional 00 00 03
        // CABAC-zero / 00 00 01 unit adds 24 bits (or 32 bits for 4-byte start codes).
        let overhead_3b = 32u32.checked_add(u32::from(slice_count - 1).saturating_mul(24));
        let overhead_4b = u32::from(slice_count).checked_mul(32);
        let overhead = total_bits.checked_sub(payload_bits);
        if count.checked_mul(8) != Some(total_bits)
            || payload_bits == 0
            || overhead.is_none_or(|o| Some(o) != overhead_3b && Some(o) != overhead_4b)
        {
            return Err(NvError::InvalidArg("inconsistent CFB7 slice bit counts"));
        }
        let avg_qp = (word(0x14)? >> 16) as u16;
        // Hardware packs intra macroblocks in [15:0] and inter macroblocks in [31:16].
        let mb_word = word(0x28)?;
        let macroblocks = (mb_word & 0xffff) + (mb_word >> 16);
        if avg_qp > 51 || macroblocks == 0 {
            return Err(NvError::InvalidArg("invalid CFB7 QP or macroblock count"));
        }
        Ok(Self {
            index: word(0)?, error_status, kind, total_bits, payload_bits, slice_count, avg_qp,
            rc_echo: word(0x1c)?, slice_offset, bytes: count as usize, macroblocks,
            cost: [word(0x2c)?, word(0x34)?], qp_echo: word(0x78)?,
        })
    }
}

#[derive(Debug)]
pub struct PreparedFrame {
    pub picture: Picture,
    pub pushbuffer: PushBuf,
    pub release_payload: u32,
}

struct Pending {
    picture: Picture,
    payload: u32,
    released: bool,
    rate: Option<Rate>,
}

/// A single-engine, zero-reorder High/CABAC session. Create the channel with
/// `channel_init`, initialize 0724 with `initialize_rc`, zero 070c and the
/// semaphore, and retain every allocation until the last release. No GSP
/// activation or DMA ownership is implied by construction.
pub struct Gb202NvencSession {
    plan: Gb202NvencMemoryPlan,
    fps: u32,
    maps: Vec<NvencBuffers<Mapping>>,
    pub(crate) headers: Arc<H264Headers>,
    previous: Option<Picture>,
    pending: std::collections::VecDeque<Pending>,
    feedback: Option<RateFeedback>,
}

impl Gb202NvencSession {
    pub fn new(width: u32, height: u32, fps: u32, maps: NvencBuffers<Mapping>) -> Result<Self, NvError> {
        let plan = Gb202NvencMemoryPlan::new(width, height)?;
        plan.validate(maps)?;
        if !(MIN_FPS..=MAX_FPS).contains(&fps) {
            return Err(NvError::InvalidArg("CFB7 session requires 24 to 240 pictures a second"));
        }
        let headers = Arc::new(H264Headers::new(width, height, fps, Entropy::Cabac)?);
        Ok(Self { plan, fps, maps: vec![maps], headers, previous: None, pending: std::collections::VecDeque::new(), feedback: None })
    }

    /// The Falcon consumes the same DPB, motion and rate-control state in FIFO
    /// order. Only picture-local input and host DMA may differ between slots.
    pub(crate) fn with_second_slot(mut self, second: NvencBuffers<Mapping>) -> Result<Self, NvError> {
        self.plan.validate(second)?;
        let first = self.maps[0];
        let shared = NvencBuffers {
            input: first.input, setup: first.setup, status: first.status,
            bitstream: first.bitstream, semaphore: first.semaphore, ..second
        };
        if first != shared || self.maps.len() != 1 || !self.pending.is_empty() {
            return Err(NvError::InvalidArg("invalid second CFB7 slot"));
        }
        for m in [second.input, second.setup, second.status, second.bitstream, second.semaphore] {
            if first.all().iter().any(|old| m.va.0 < old.va.0 + old.bytes as u64 && old.va.0 < m.va.0 + m.bytes as u64) {
                return Err(NvError::InvalidArg("overlapping CFB7 picture slots"));
            }
        }
        self.maps.push(second);
        Ok(self)
    }

    /// Starts another stream in the same buffers: a picture format of its own, and an IDR first.
    /// Only once every release was seen, so that no picture is left in the hardware.
    pub(crate) fn restart(&mut self, [width, height, fps]: [u32; 3]) -> Result<(), NvError> {
        let mut next = Self::new(width, height, fps, self.maps[0])?;
        if let Some(&second) = self.maps.get(1) {
            next = next.with_second_slot(second)?;
        }
        *self = next;
        Ok(())
    }

    pub(crate) fn next_slot(&self) -> Option<usize> {
        (self.pending.len() < self.maps.len()).then(|| {
            self.last_picture().map_or(0, |p| (p.slot + 1) % self.maps.len())
        })
    }

    pub(crate) fn input(&self, slot: usize) -> GpuPtr {
        self.maps[slot].input.va
    }

    pub(crate) fn last_picture(&self) -> Option<Picture> {
        self.pending.back().map(|p| p.picture).or(self.previous)
    }

    pub fn plan(&self) -> &Gb202NvencMemoryPlan {
        &self.plan
    }

    /// The picture's width, height and nominal rate.
    pub fn format(&self) -> [u32; 3] {
        [self.plan.surface.width, self.plan.surface.height, self.fps]
    }

    /// Fill the CPU image of 0710. Clear the status record and make all CPU
    /// writes visible before submitting these words. Never resubmit or recycle
    /// buffers on timeout. A fresh channel must have a cleared semaphore.
    pub fn prepare_frame(&mut self, kind: FrameKind, qp: u8, setup: &mut [u8]) -> Result<PreparedFrame, NvError> {
        self.prepare(kind, qp, None, setup)
    }

    pub(crate) fn prepare_at_rate(&mut self, kind: FrameKind, kbps: u32, setup: &mut [u8]) -> Result<PreparedFrame, NvError> {
        let rate = Rate::for_stream(kbps)?;
        if let Some(feedback) = &self.feedback {
            return self.prepare(kind, feedback.qp(), Some(rate), setup);
        }
        let [w, h, fps] = self.format();
        let headers = H264Headers::build(w, h, fps, Entropy::Cabac, false)?;
        let feedback = RateFeedback::new(rate, fps, self.plan.surface.macroblocks());
        let prepared = self.prepare(kind, feedback.qp(), Some(rate), setup)?;
        self.headers = Arc::new(headers);
        self.feedback = Some(feedback);
        Ok(prepared)
    }

    fn prepare(&mut self, kind: FrameKind, qp: u8, rate: Option<Rate>, setup: &mut [u8]) -> Result<PreparedFrame, NvError> {
        let slot = self.next_slot().ok_or(NvError::InvalidArg("CFB7 frame still pending"))?;
        let picture = Picture::next(kind, self.last_picture())?;
        write_setup(setup, &self.plan, self.headers.level_idc, self.fps, picture, qp, rate)?;
        let release_payload = picture.index.wrapping_add(1);
        let pushbuffer = frame_commands(&self.plan, &self.maps[slot], picture, release_payload)?;
        self.pending.push_back(Pending { picture, payload: release_payload, released: false, rate });
        Ok(PreparedFrame { picture, pushbuffer, release_payload })
    }

    /// Pass the actual CPU-visible semaphore word from the channel owner.
    /// Only after true may the caller synchronize and read status and output.
    pub fn observe_release(&mut self, value: u32) -> Result<bool, NvError> {
        let pending = self.pending.front_mut().ok_or(NvError::InvalidArg("no pending CFB7 release"))?;
        pending.released |= pending.payload == value;
        Ok(pending.released)
    }

    /// A failed check keeps the picture pending. Never promote a damaged
    /// reconstruction or reuse its storage ahead of confirmed completion.
    pub fn finish_frame(&mut self, status_bytes: &[u8], bitstream_bytes: &[u8]) -> Result<Vec<u8>, NvError> {
        let capacity = self.plan.buffers.bitstream.bytes.min(bitstream_bytes.len());
        let status = CompletionStatus::parse(status_bytes, capacity)?;
        let packet = assemble_annex_b_frame(
            status.kind == FrameKind::Idr, &self.headers.sps, &self.headers.pps, &bitstream_bytes[..status.bytes],
        )?;
        self.retire_frame(status)?;
        Ok(packet)
    }

    /// The ticket has already read and validated the complete Annex-B slice.
    pub(crate) fn retire_frame(&mut self, status: CompletionStatus) -> Result<bool, NvError> {
        let Some(Pending { picture, released: true, rate, .. }) = self.pending.front() else {
            return Err(NvError::InvalidArg("missing CFB7 completion release"));
        };
        if status.index != picture.index || status.kind != picture.kind || status.macroblocks != self.plan.surface.macroblocks() {
            return Err(NvError::InvalidArg("CFB7 status does not match pending picture"));
        }
        if let (Some(feedback), Some(rate)) = (&mut self.feedback, rate) {
            let prefix = if status.kind == FrameKind::Idr { self.headers.sps.len() + self.headers.pps.len() } else { 0 };
            feedback.observe(*rate, self.fps, status, prefix);
        }
        self.previous = Some(*picture);
        self.pending.pop_front();
        Ok(status.kind == FrameKind::Idr)
    }
}

#[cfg(test)]
#[path = "nvenc_gb202_tests.rs"]
mod tests;
