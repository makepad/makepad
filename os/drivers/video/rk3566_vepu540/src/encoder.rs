//! Bring-up, one picture at a time, its checks, and recovery.

use crate::mmu::{self, MmuState};
use crate::profile::{read_layer2, write_layer2, Layer2Scan, Profile};
use crate::regs::*;
use crate::sps_pps::{start_code, IdrSliceHeader, ParameterSets, INIT_QP, PPS_WORD, SPS_WORD};
use crate::{wait_until, VepuClock, VepuDma, VepuError, VepuIrq, VepuMmio};
use core::ops::Range;

/// The end of the board's DRAM. Device registers lie above it, where no buffer may point.
pub const DRAM_END: u64 = 0x4000_0000;

const RESET_US: u32 = 10;
/// How long the encoder may take to report a picture.
const DEADLINE_NS: u64 = 100_000_000;
const PAGE: u32 = 0x1000;
const CACHE_LINE: u32 = 64;
/// The pattern of the guards, and of the buffers before H1.
const PATTERN: u8 = 0xa5;
/// The bytes of each guard that are checked after every picture. H1 checks all of them.
const GUARD_GLANCE: usize = 64;
/// The stream's pointers count in units of this.
const STREAM_UNIT: u32 = 128;
/// Level 3.1 allows this many macroblocks, a 1280x720 picture.
const MAX_MACROBLOCKS: u32 = 3600;
/// Below this QP the size of the stream buffer is not known to be enough.
const MIN_QP: u8 = 18;
const MAX_QP: u8 = 51;
const H1_SIZE: PicSize = PicSize { width: 192, height: 128 };
const H1_GREY: u8 = 0x80;
/// A flat picture takes a few hundred bytes. Above this, H1 looks for the part of the encoder that is at fault.
const H1_FLAT_BYTES: usize = 500;
/// The QP at which [`Vepu::probe_h1`] tries its choice at the size of live pictures, the first one of those.
const LIVE_QP: u8 = 30;
/// How long [`Vepu::probe_h1`] keeps the power off.
const POWER_OFF_US: u32 = 1000;

/// A picture size that the encoder and level 3.1 allow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PicSize {
    width: u32,
    height: u32,
}

impl PicSize {
    /// The width must be a multiple of 16. Another even height is filled up to one, and the SPS crops it.
    pub const fn new(width: u32, height: u32) -> Result<Self, VepuError> {
        if width == 0 || width % 16 != 0 {
            return Err(VepuError::BadPicture("the width is no multiple of 16"));
        }
        if height == 0 || height % 2 != 0 {
            return Err(VepuError::BadPicture("the height is not even"));
        }
        // The first test keeps the product from overflowing.
        if width > 1280 || height > 1280 || width / 16 * height.div_ceil(16) > MAX_MACROBLOCKS {
            return Err(VepuError::BadPicture("the picture is larger than level 3.1 allows"));
        }
        Ok(Self { width, height })
    }

    pub const fn width(self) -> u32 {
        self.width
    }

    pub const fn height(self) -> u32 {
        self.height
    }

    pub const fn coded_height(self) -> u32 {
        self.height.next_multiple_of(16)
    }

    /// The rows below the picture that fill up its last macroblocks.
    pub const fn fill(self) -> u32 {
        self.coded_height() - self.height
    }

    pub const fn macroblocks(self) -> u32 {
        self.width / 16 * (self.coded_height() / 16)
    }

    /// The width and height fields of [`SIZE`].
    const fn fields(self) -> (u32, u32) {
        (self.width / 8 - 1, self.coded_height() / 8 - 1)
    }

    pub(crate) const fn register(self) -> u32 {
        let (w, h) = self.fields();
        w | h << 16 | self.fill() << 26
    }
}

/// One of the two sets of pictures that the encoder keeps for itself, as offsets in the work memory.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PictureSet {
    pub header: u32,
    pub body: u32,
    pub small: u32,
}

/// Where the encoder's buffers lie in the work memory. All start on a page, and everything between, before
/// and after them is guard, at least a page each.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Layout {
    pub size: PicSize,
    pub stream: u32,
    pub stream_bytes: u32,
    pub sets: [PictureSet; 2],
    /// The bytes of a set's header, body and down-sampled picture.
    pub set_bytes: [u32; 3],
    /// Up to the end of the last guard.
    pub bytes: u32,
}

impl Layout {
    pub const fn new(size: PicSize) -> Self {
        let (w, h) = size.fields();
        // 4 times what the manual asks for, as slices across lines write more than that. How much is not known yet.
        let header = ((w + 2) / 2 * (h + 1) * 2).div_ceil(16) * 16 * 4;
        let header = if header < 2 * PAGE { 2 * PAGE } else { header.next_multiple_of(PAGE) };
        let body = (w + 2) / 2 * (h + 1) * 2 * 96;
        let small = (w + 8) / 8 * ((h + 2) / 2) * 64;
        let pixels = size.width * size.coded_height();
        let stream_bytes = if pixels <= H1_SIZE.width * H1_SIZE.height { 0x1_0000 } else { pixels * 3 / 2 + 0x1_0000 };

        const fn after(start: u32, bytes: u32) -> u32 {
            (start + bytes).next_multiple_of(PAGE) + PAGE
        }
        const fn set(start: u32, header: u32, body: u32) -> PictureSet {
            let body_start = after(start, header);
            PictureSet { header: start, body: body_start, small: after(body_start, body) }
        }
        let stream = PAGE;
        let first = set(after(stream, stream_bytes), header, body);
        let second = set(after(first.small, small), header, body);
        Self {
            size,
            stream,
            stream_bytes,
            sets: [first, second],
            set_bytes: [header, body, small],
            bytes: after(second.small, small),
        }
    }

    pub fn stream_range(&self) -> Range<usize> {
        self.stream as usize..(self.stream + self.stream_bytes) as usize
    }

    /// All that the encoder may reach, in order.
    pub fn buffers(&self) -> [Range<u32>; 7] {
        let [a, b] = self.sets;
        let [header, body, small] = self.set_bytes;
        [
            (self.stream, self.stream_bytes),
            (a.header, header), (a.body, body), (a.small, small),
            (b.header, header), (b.body, body), (b.small, small),
        ]
        .map(|(start, bytes)| start..start + bytes)
    }

    pub fn guards(&self) -> [Range<usize>; 8] {
        let buffers = self.buffers();
        core::array::from_fn(|i| {
            let start = if i == 0 { 0 } else { buffers[i - 1].end };
            let end = buffers.get(i).map_or(self.bytes, |next| next.start);
            start as usize..end as usize
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceFormat {
    /// Luma, then interleaved Cb and Cr for each 2x2 pixels.
    Nv12,
    /// Y0, Cb, Y1, Cr.
    Yuyv,
    /// Blue in the lowest byte. The encoder converts it to BT.601 in limited range, with weights whose scale
    /// no picture has confirmed yet.
    Bgra,
}

/// The range of luma and chroma values, which the SPS declares.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColourRange {
    Limited,
    Full,
}

/// How a picture lies in its buffer, from the buffer's first byte on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Source {
    pub size: PicSize,
    pub format: SourceFormat,
    /// Bytes from one line to the next, in both planes of NV12.
    pub stride: u32,
    /// Where the chroma plane of NV12 starts. 0 for the other formats.
    pub chroma_offset: u32,
    pub range: ColourRange,
}

impl Source {
    /// Without padding between lines or planes.
    pub const fn nv12(size: PicSize, range: ColourRange) -> Self {
        Self { size, format: SourceFormat::Nv12, stride: size.width, chroma_offset: size.width * size.height, range }
    }

    /// Without padding between lines.
    pub const fn yuyv(size: PicSize, range: ColourRange) -> Self {
        Self { size, format: SourceFormat::Yuyv, stride: size.width * 2, chroma_offset: 0, range }
    }

    /// Without padding between lines. The encoder's own conversion gives limited range.
    pub const fn bgra(size: PicSize) -> Self {
        Self { size, format: SourceFormat::Bgra, stride: size.width * 4, chroma_offset: 0, range: ColourRange::Limited }
    }

    const fn bytes_per_pixel(&self) -> u32 {
        match self.format {
            SourceFormat::Nv12 => 1,
            SourceFormat::Yuyv => 2,
            SourceFormat::Bgra => 4,
        }
    }

    pub(crate) fn check_strides(&self) -> Result<(), VepuError> {
        let pixel = self.bytes_per_pixel();
        if self.stride > 0xffff || self.stride < self.size.width * pixel || self.stride % pixel.max(2) != 0 {
            return Err(VepuError::BadPicture("stride"));
        }
        let chroma_fits = match self.format {
            SourceFormat::Nv12 => self.chroma_offset >= self.stride * self.size.height && self.chroma_offset % 2 == 0,
            _ => self.chroma_offset == 0,
        };
        if !chroma_fits || u64::from(self.chroma_offset) >= DRAM_END {
            return Err(VepuError::BadPicture("chroma offset"));
        }
        if self.format == SourceFormat::Bgra && self.range == ColourRange::Full {
            return Err(VepuError::BadPicture("BGRA is converted to limited range"));
        }
        Ok(())
    }

    /// The bytes that hold the picture itself.
    pub(crate) const fn visible_bytes(&self) -> usize {
        let lines = self.stride * self.size.height;
        match self.format {
            SourceFormat::Nv12 => (self.chroma_offset + lines / 2) as usize,
            _ => lines as usize,
        }
    }

    /// The bytes its buffer must have. They cover the fill rows, as it is not known yet whether the encoder
    /// reads those, and both readings of a packed stride until `packed` settles it.
    pub const fn buffer_bytes(&self, packed: PackedStride) -> usize {
        let lines = self.stride as usize * self.size.coded_height() as usize;
        match (self.format, packed) {
            (SourceFormat::Nv12, _) => self.chroma_offset as usize + lines / 2,
            (_, PackedStride::Unknown) => lines * self.bytes_per_pixel() as usize,
            (_, PackedStride::Bytes | PackedStride::Pixels) => lines,
        }
    }

    const fn format_register(&self) -> u32 {
        let format = match self.format {
            SourceFormat::Nv12 => 6,
            SourceFormat::Yuyv => 8,
            SourceFormat::Bgra => 0,
        };
        format << 2 | SOURCE_UNCLIPPED
    }

    const fn stride_register(&self, packed: PackedStride) -> u32 {
        match (self.format, packed) {
            (SourceFormat::Nv12, _) => self.stride | self.stride << 16,
            (_, PackedStride::Pixels) => self.stride / self.bytes_per_pixel(),
            (_, PackedStride::Unknown | PackedStride::Bytes) => self.stride,
        }
    }
}

/// The unit of the stream length register.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LengthUnit {
    Bytes,
    Bits,
}

/// Where the read pointer of an empty stream buffer must be.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadPointer {
    /// At the write pointer.
    Start,
    /// At the last 128 bytes of the buffer.
    LastUnit,
}

/// The unit of the stride register for YUYV and BGRA.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PackedStride {
    /// Written in bytes, with a source buffer that also holds the other reading.
    Unknown,
    Bytes,
    Pixels,
}

/// What the specification leaves to the hardware. It stays the same from boot to boot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Calibration {
    /// Swaps that give the stream in plain byte order: 2 the 32-bit halves of 64 bits, 1 the 16-bit halves of
    /// 32, 0 the bytes of 16.
    pub stream_swap: u8,
    /// The same for the source, and in bit 3 the 64-bit halves of 128 bits. Gate H2a shows it.
    pub source_swap: u8,
    pub length: Option<LengthUnit>,
    pub read_pointer: ReadPointer,
    /// A 1 in the interrupt mask register lets a cause through.
    pub mask_enables: bool,
    /// Gate H2b shows it.
    pub packed_stride: PackedStride,
}

impl Calibration {
    /// The specification's best reading, before H1.
    pub const UNPROVEN: Self = Self {
        stream_swap: 0,
        source_swap: 0,
        length: None,
        read_pointer: ReadPointer::Start,
        mask_enables: false,
        packed_stride: PackedStride::Unknown,
    };

    fn stream_length(&self, register: u32) -> Result<u32, VepuError> {
        match self.length {
            Some(LengthUnit::Bytes) => Ok(register),
            Some(LengthUnit::Bits) => Ok(register.div_ceil(8)),
            None => Err(VepuError::NotCalibrated),
        }
    }
}

/// What the power and clock controllers show for the encoder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProbeState {
    pub bus_idle_request: u32,
    pub bus_idle_ack: u32,
    pub bus_idle_state: u32,
    pub power_state: u32,
    pub power_gate: u32,
    pub select_bus: u32,
    pub select_core: u32,
    pub gates: u32,
    pub resets: u32,
    pub auto_switch: u32,
    pub gpll: [u32; 2],
}

impl ProbeState {
    fn read(io: &mut impl VepuMmio) -> Self {
        Self {
            bus_idle_request: io.read32(PMU_BUS_IDLE_REQUEST),
            bus_idle_ack: io.read32(PMU_BUS_IDLE_ACK),
            bus_idle_state: io.read32(PMU_BUS_IDLE_STATE),
            power_state: io.read32(PMU_POWER_STATE),
            power_gate: io.read32(PMU_POWER_GATE),
            select_bus: io.read32(CRU_SELECT_BUS),
            select_core: io.read32(CRU_SELECT_CORE),
            gates: io.read32(CRU_GATE),
            resets: io.read32(CRU_RESET),
            auto_switch: io.read32(CRU_AUTO_SWITCH),
            gpll: [io.read32(CRU_GPLL0), io.read32(CRU_GPLL1)],
        }
    }

    /// PD_RKVENC is on.
    pub fn powered(&self) -> bool {
        (self.power_state | self.power_gate) & PD_OFF == 0
    }

    /// An access to the encoder's registers gets an answer.
    fn reachable(&self) -> bool {
        self.powered() && self.bus_active() && self.gates & GATES == 0 && self.resets & (RESET_ENCODER | RESET_INTERCONNECT) == 0
    }

    /// The domain's bus is neither idle nor asked to be.
    pub fn bus_active(&self) -> bool {
        (self.bus_idle_request | self.bus_idle_ack | self.bus_idle_state) & PD_BUS_IDLE == 0
    }

    /// The bus and core clock rates. `None` is another parent than the GPLL, or a GPLL setting whose rate is
    /// not known.
    pub fn clock_hz(&self) -> [Option<u32>; 2] {
        let known = self.gpll == GPLL_1188_MHZ;
        let rate = |parent: u32, divider: u32| (known && parent == 0).then(|| 1_188_000_000 / (divider + 1));
        [rate(self.select_bus >> 6 & 0x3, self.select_bus & 0x1f), rate(self.select_core >> 14 & 0x3, self.select_core & 0x1f)]
    }

    /// The supply is only known to be enough for 297 MHz.
    fn check_clocks(&self) -> Result<(), VepuError> {
        let selects = [(CRU_SELECT_BUS, self.select_bus), (CRU_SELECT_CORE, self.select_core)];
        for ((address, found), hz) in selects.into_iter().zip(self.clock_hz()) {
            if hz.is_none_or(|hz| hz > 297_000_000) {
                return Err(VepuError::ClockRate { address, found });
            }
        }
        Ok(())
    }
}

/// What a successful bring-up found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BringUp {
    /// How the loader, or the last use, had left power and clocks.
    pub before: ProbeState,
    pub after: ProbeState,
    /// The MMUs before they were put in bypass.
    pub mmus: [MmuState; 2],
    pub version: u32,
    /// How many setup registers did not have their reset value after the reset.
    pub stale: u32,
    /// The offsets and values of the first of them. The rest is 0.
    pub stale_words: [(u32, u32); 8],
    /// Layer 2's word 0x400 after this reset, before the driver wrote to it.
    pub clock_word: u32,
}

/// The encoder's registers after a picture, read before its interrupt status was cleared.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PictureStatus {
    /// The interrupt arrived.
    pub interrupt: bool,
    pub status: u32,
    pub working: u32,
    pub bus: u32,
    /// The stream's length, in the unit of [`Calibration::length`].
    pub length: u32,
    /// How far the encoder has written into the stream buffer, in steps of 16 bytes.
    pub written: u32,
    pub qp_sum: u32,
    pub macroblocks: u32,
    /// 8x8 blocks coded at the picture's QP.
    pub qp_blocks: u32,
    /// The sum of squared errors of the reconstruction, by the encoder's own count.
    pub sse: u64,
    /// The source's complexity, a mean absolute difference: 0 for a flat picture that was read right.
    pub madi: u32,
    /// Blocks coded as intra 16x16, 8x8 and 4x4.
    pub pnum_i16: u32,
    pub pnum_i8: u32,
    pub pnum_i4: u32,
    /// Slices coded, and not taken from the encoder's list of slice lengths.
    pub slices: u32,
    pub timeout: u32,
    /// The parts still at work, which tell where a hang sits.
    pub working_parts: u32,
    pub ns: u64,
}

/// A picture that failed in the hardware.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Failure {
    pub error: VepuError,
    pub status: PictureStatus,
    /// How the recovery went. After an error the encoder is not [`State::Ready`].
    pub recovery: Result<(), VepuError>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Encoded {
    /// The stream's bytes in the output, parameter sets included.
    pub bytes: usize,
    /// The bytes before the slice's start code: the SPS and the PPS.
    pub parameter_sets: usize,
    pub idr_pic_id: u32,
    pub status: PictureStatus,
}

/// What gate H1 found. Its stream must still be decoded to see that the picture is grey.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct H1Report {
    /// Also in use from now on.
    pub calibration: Calibration,
    /// Pictures it took: 1 if the specification's reading was right.
    pub runs: u32,
    /// Bytes of the slice's start code.
    pub start_code: usize,
    /// Bytes up to the last one that no longer holds the pattern.
    pub touched: u32,
    /// The same for the header, body and down-sampled picture that it wrote.
    pub write_touched: [u32; 3],
    pub slice: IdrSliceHeader,
    /// The slice's first bytes, from its start code on.
    pub first_slice: [u8; 24],
    pub encoded: Encoded,
    /// The same picture once more, counted like [`Encoded::bytes`]. Another result shows that the encoder uses
    /// something that the driver does not set.
    pub repeat_bytes: u32,
    pub repeat_sse: u64,
    /// The picture without the deblocking filter, and then without intra 4x4. Only coded if the first one took
    /// more than 500 bytes; 0 if not, or if it failed.
    pub no_deblock_bytes: u32,
    pub no_deblock_sse: u64,
    pub intra16_bytes: u32,
    pub intra16_sse: u64,
    /// The last failure among these two, which does not fail H1.
    pub variant_error: Option<VepuError>,
}

/// The size of a picture, its errors, and how its blocks were coded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Measured {
    /// Counted like [`Encoded::bytes`].
    pub bytes: u32,
    /// The sum of squared errors.
    pub sse: u64,
    pub i16: u32,
    pub i8: u32,
    pub i4: u32,
    /// Slices in the stream that start where the one before must have ended.
    pub slices: u32,
}

/// A flat picture of one luma, Cb and Cr. A right encoder codes each tone of [`TONES`] without any error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Tone {
    pub y: u8,
    pub cb: u8,
    pub cr: u8,
}

/// The two tones of each probe, one right after the other. They differ in all three planes, so a memory of the encoder
/// that keeps an old picture cannot pass for a right one. The first macroblock is predicted from 128, and it has to come
/// back exactly: 65 steps of luma and 34 of chroma do at the QPs of the probes, whatever the quantiser's rounding. Rounder
/// numbers do not: 32 steps of chroma come back as 31 at QP 30.
pub(crate) const TONES: [Tone; 2] = [Tone { y: 128 - 65, cb: 128 - 34, cr: 128 + 34 }, Tone { y: 128 + 65, cb: 128 + 34, cr: 128 - 34 }];

/// Two flat pictures of [`Vepu::probe_h1`] with one profile. Nothing is reset between them if the first one works.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Probe {
    pub profile: Profile,
    pub size: PicSize,
    /// The darker picture, then the brighter one.
    pub tones: [Result<Measured, VepuError>; 2],
    /// How far the encoder wrote into its header, its body and its down-sampled picture, the most of both pictures. Also
    /// counted after an overrun.
    pub touched: [u32; 3],
}

impl Probe {
    /// Whether a decoder gets both pictures right.
    ///
    /// The encoder counts its errors against its own reconstruction. With a wrong prediction it can code its way back to
    /// the source and count none, while a decoder, which predicts right, gets another picture. That takes coefficients, so
    /// a single slice must also be as small as a flat picture without any but the first macroblock's: 12 bits for a
    /// macroblock are plenty, and 16 bytes for the header.
    pub fn is_right(&self) -> bool {
        let sets = ParameterSets::new(self.size, ColourRange::Full).as_bytes().len() as u32;
        let flat_bytes = sets + self.size.macroblocks() * 12 / 8 + 16;
        self.tones.iter().all(|found| {
            found.is_ok_and(|found| {
                found.sse == 0
                    && found.slices == self.profile.slices(self.size)
                    && (self.profile == Profile::RowSlices || found.bytes <= flat_bytes)
            })
        })
    }
}

/// The profiles of [`Vepu::probe_h1`] in their order.
const PROBES: [Profile; 4] = [Profile::SadMode, Profile::AcrossLines, Profile::AcrossLinesNoReference, Profile::RowSlices];

/// What [`Vepu::probe_h1`] found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct H1Probes {
    /// At the size of H1, and its QP.
    pub pictures: [Probe; PROBES.len()],
    /// The choice at the size and the first QP of live pictures, and then [`Profile::RowSlices`] if that was not right.
    pub live_checks: [Option<Probe>; 2],
    /// What live pictures use from now on: the last of `live_checks` if it is right.
    pub live: Profile,
    pub ns: u64,
    /// Whether the encoder is ready for live pictures.
    pub end: Result<(), VepuError>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// Not brought up, turned off, or stopped after an error.
    Off,
    Ready,
    /// See [`VepuError::Dead`].
    Dead,
}

/// What a picture is coded for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Purpose {
    Live,
    /// Gate H1. All buffers get the pattern before, and the whole guards are checked after.
    H1,
    /// H1 without the deblocking filter.
    H1NoDeblock,
    /// H1 without intra 4x4.
    H1Intra16,
}

/// One picture for the registers, with all addresses resolved.
#[derive(Clone, Copy)]
pub(crate) struct Job {
    pub source: Source,
    pub source_bus: u32,
    pub memory_bus: u32,
    pub layout: Layout,
    /// The set to write. The other one is given to the read registers.
    pub write_set: usize,
    pub qp: u8,
    pub idr_pic_id: u32,
    pub calibration: Calibration,
    pub purpose: Purpose,
    pub profile: Profile,
}

impl Job {
    /// Every word of the setup that is not in [`UNUSED`]. The stream pointers come last, in the order they need.
    pub(crate) fn registers(&self) -> [(u32, u32); 33] {
        let Self { source, calibration, layout, .. } = self;
        let size = source.size;
        let qp = u32::from(self.qp);
        let write = layout.sets[self.write_set];
        let read = layout.sets[1 - self.write_set];
        let stream = self.memory_bus + layout.stream;
        let stream_end = stream + layout.stream_bytes;
        let read_pointer = match calibration.read_pointer {
            ReadPointer::Start => stream,
            ReadPointer::LastUnit => stream_end - STREAM_UNIT,
        };
        let weights = if source.format == SourceFormat::Bgra { RGB_WEIGHTS } else { RGB_WEIGHTS.map(|(offset, _)| (offset, 0)) };
        let chroma = if source.format == SourceFormat::Nv12 { self.source_bus + source.chroma_offset } else { 0 };
        let swaps = u32::from(calibration.stream_swap & 7) << SWAP_STREAM_SHIFT | u32::from(calibration.source_swap & 15) << SWAP_SOURCE_SHIFT;
        let modes = if self.purpose == Purpose::H1Intra16 { MODES_BASELINE | MODES_NO_INTRA_4X4 } else { MODES_BASELINE };
        let deblocking = if self.purpose == Purpose::H1NoDeblock { SLICE_NO_DEBLOCKING } else { 0 };
        [
            (SIZE, size.register()),
            (PICTURE, PICTURE_H264 | PICTURE_REFERENCED | qp << 8),
            (BYTE_ORDER, swaps),
            (BUS_CHECKS, CHECK_RESPONSES),
            (SOURCE_FORMAT, source.format_register()),
            weights[0], weights[1], weights[2], weights[3],
            (QP_LIMITS, qp << 26 | qp << 20),
            (SOURCE_STRIDES, source.stride_register(calibration.packed_stride)),
            (SOURCE_LUMA, self.source_bus),
            (SOURCE_CHROMA, chroma),
            (WRITE_HEADER, self.memory_bus + write.header),
            (WRITE_BODY, self.memory_bus + write.body),
            (READ_HEADER, self.memory_bus + read.header),
            (READ_BODY, self.memory_bus + read.body),
            (WRITE_SMALL, self.memory_bus + write.small),
            (READ_SMALL, self.memory_bus + read.small),
            (MOTION_RANGE, MOTION_RANGE_IDR),
            (MOTION_PREDICTORS, MOTION_PREDICTORS_RESET),
            (MOTION_CACHE, MOTION_CACHE_MAP | size.width.div_ceil(64) << 18),
            (MODES, modes),
            (NAL, NAL_IDR),
            (SPS_VALUES, SPS_WORD),
            (PPS_VALUES, PPS_WORD),
            (SLICE0, SLICE_I),
            (SLICE1, self.idr_pic_id),
            (SLICE2, deblocking),
            (STREAM_START, stream),
            (STREAM_END, stream_end),
            (STREAM_READ, read_pointer),
            (STREAM_WRITE, stream),
        ]
        .map(|(offset, value)| (offset, self.profile.layer1(offset, value, source.size)))
    }
}

pub struct Vepu<M, D, I, C> {
    mmio: M,
    memory: D,
    irq: I,
    clock: C,
    state: State,
    /// The domain is this driver's to turn off. Also true after a bring-up or a recovery that failed halfway.
    holds_power: bool,
    calibration: Calibration,
    /// The layout whose guards are in the work memory.
    layout: Option<Layout>,
    /// The picture set that the next picture writes.
    write_set: usize,
    idr_pic_id: u32,
    last_failure: Option<Failure>,
    /// What the pictures are coded with. Every reset writes it again.
    profile: Profile,
    /// From the first bring-up, as later ones may find what the driver wrote.
    layer2_scan: Option<Layer2Scan>,
}

impl<M: VepuMmio, D: VepuDma, I: VepuIrq, C: VepuClock> Vepu<M, D, I, C> {
    /// `memory` is the encoder's work memory, for nothing else, of at least [`Self::memory_bytes`] for the
    /// largest picture. Touches nothing yet.
    pub fn new(mmio: M, memory: D, irq: I, clock: C) -> Self {
        Self {
            mmio, memory, irq, clock, state: State::Off, holds_power: false, calibration: Calibration::UNPROVEN,
            layout: None, write_set: 0, idr_pic_id: 1, last_failure: None, profile: Profile::Plain, layer2_scan: None,
        }
    }

    /// The work memory for pictures of this size. Smaller pictures, also the one of H1, need less.
    pub const fn memory_bytes(size: PicSize) -> usize {
        Layout::new(size).bytes as usize
    }

    pub fn state(&self) -> State {
        self.state
    }

    pub fn calibration(&self) -> Calibration {
        self.calibration
    }

    /// Takes over what an earlier run of H1 and H2 found on this hardware.
    pub fn set_calibration(&mut self, calibration: Calibration) {
        self.calibration = calibration;
    }

    /// What live pictures are coded with.
    pub fn profile(&self) -> Profile {
        self.profile
    }

    /// Layer 2 as the first bring-up found it.
    pub fn layer2_scan(&self) -> Option<&Layer2Scan> {
        self.layer2_scan.as_ref()
    }

    /// The last picture that failed in the hardware, with all its registers.
    pub fn last_failure(&self) -> Option<Failure> {
        self.last_failure
    }

    /// Gate 0a: reads the power and clock controllers. Writes nothing, and never touches the encoder, whose
    /// registers could hang the bus while it is off.
    pub fn probe_state(&mut self) -> ProbeState {
        ProbeState::read(&mut self.mmio)
    }

    /// Gates 0b to 0e: power, clocks, resets, MMU bypass and identity. After an error the encoder is left alone
    /// until this is called again.
    pub fn power_up_and_init(&mut self) -> Result<BringUp, VepuError> {
        if self.state == State::Dead {
            return Err(VepuError::Dead);
        }
        self.state = State::Off;
        let (io, clock) = (&mut self.mmio, &mut self.clock);
        let before = ProbeState::read(io);
        before.check_clocks()?;
        io.write32(CRU_GATE, GATES_OPEN);
        expect(io, CRU_GATE, GATES, 0)?;
        self.holds_power = true;
        if !before.powered() {
            io.write32(PMU_POWER_GATE, POWER_ON);
            wait_power(io, clock, PMU_POWER_STATE, PD_OFF, 0)?;
        }
        if !before.bus_active() {
            release_bus(io, clock)?;
        }
        for (address, bits) in [
            (PMU_POWER_STATE, PD_OFF), (PMU_POWER_GATE, PD_OFF),
            (PMU_BUS_IDLE_REQUEST, PD_BUS_IDLE), (PMU_BUS_IDLE_ACK, PD_BUS_IDLE), (PMU_BUS_IDLE_STATE, PD_BUS_IDLE),
        ] {
            expect(io, address, bits, 0)?;
        }
        pulse_resets(io, clock)?;
        let after = ProbeState::read(io);
        let mmus = mmu::bypass(io, clock)?;
        let version = check_version(io)?;
        let (stale, stale_words) = find_stale(io);
        for (offset, expected) in
            [(INT_ENABLE, 0), (INT_MASK, 0), (INT_STATUS, 0), (WORKING, 0), (MOTION_PREDICTORS, MOTION_PREDICTORS_RESET)]
        {
            expect(io, ENCODER + offset, u32::MAX, expected)?;
        }
        let clock_word = read_layer2(io, LAYER2_CLOCK);
        let scan = self.layer2_scan.get_or_insert_with(|| Layer2Scan::take(io));
        write_layer2(io, LAYER2_PROBE, LAYER2_PROBE_VALUE);
        let probed = read_layer2(io, LAYER2_PROBE);
        if probed != LAYER2_PROBE_VALUE {
            return Err(VepuError::Readback { address: ENCODER + LAYER2_READ, expected: LAYER2_PROBE_VALUE, found: probed });
        }
        // Also shows that this reaches the word that the probe has just set.
        fill_layer2(io, self.profile, scan.clock())?;
        self.state = State::Ready;
        Ok(BringUp { before, after, mmus, version, stale, stale_words, clock_word })
    }

    /// Turns the encoder's power domain off between two uses. What [`Self::calibrate_h1`] found stays, and
    /// [`Self::power_up_and_init`] sets everything else up again. This also ends a bring-up or a recovery that
    /// failed halfway. A domain that this driver has not taken over is left alone. An encoder that does not go off
    /// is [`State::Dead`], and keeps its power unless its bus came to rest.
    pub fn power_down(&mut self) -> Result<(), VepuError> {
        if self.state == State::Dead {
            return Err(VepuError::Dead);
        }
        if !self.holds_power {
            return Ok(());
        }
        let result = self.cut_power();
        self.holds_power = result.is_err();
        self.state = if result.is_ok() { State::Off } else { State::Dead };
        result
    }

    fn cut_power(&mut self) -> Result<(), VepuError> {
        let (io, clock) = (&mut self.mmio, &mut self.clock);
        // A failed bring-up can leave the encoder where a read of it would hang the bus.
        if ProbeState::read(io).reachable() {
            let working = io.read32(ENCODER + WORKING) & WORKING_MASK;
            if working != 0 {
                return Err(VepuError::Busy { working, status: io.read32(ENCODER + INT_STATUS) });
            }
        }
        io.write32(PMU_BUS_IDLE_REQUEST, BUS_IDLE_REQUEST);
        wait_power(io, clock, PMU_BUS_IDLE_ACK, PD_BUS_IDLE, PD_BUS_IDLE)?;
        wait_power(io, clock, PMU_BUS_IDLE_STATE, PD_BUS_IDLE, PD_BUS_IDLE)?;
        io.write32(PMU_POWER_GATE, POWER_OFF);
        wait_power(io, clock, PMU_POWER_STATE, PD_OFF, PD_OFF)
    }

    /// Gate H1: codes one grey 192x128 picture and finds the four things the specification leaves open. Each of
    /// them that turns out different costs one more picture. Then it codes the picture again, and in two variants
    /// if it came out too large, see [`H1Report`]. Overwrites `source`, which needs
    /// `192 * 128 * 3 / 2` bytes, and leaves the stream in `out`. On success the result is in use at once. After
    /// an error the calibration is as before; after [`VepuError::BadStream`] `out` may hold the stream.
    pub fn calibrate_h1(&mut self, source: &mut impl VepuDma, out: &mut [u8]) -> Result<H1Report, VepuError> {
        let before = self.calibration;
        self.calibration = Calibration { source_swap: before.source_swap, packed_stride: before.packed_stride, ..Calibration::UNPROVEN };
        let result = self.find_calibration(source, out);
        if result.is_err() {
            self.calibration = before;
        }
        result
    }

    fn find_calibration(&mut self, source: &mut impl VepuDma, out: &mut [u8]) -> Result<H1Report, VepuError> {
        let picture = Source::nv12(H1_SIZE, ColourRange::Full);
        if source.len() < picture.buffer_bytes(PackedStride::Unknown) {
            return Err(VepuError::BadBuffer("source length"));
        }
        source.fill(0, picture.visible_bytes(), H1_GREY);
        let mut runs = 0;
        // Each branch that goes round again changes a setting that it then no longer changes.
        loop {
            runs += 1;
            let (layout, status) = match self.run_h1(source, &picture, INIT_QP, Purpose::H1) {
                Ok(done) => done,
                Err(VepuError::InterruptMissing { .. }) if !self.calibration.mask_enables && self.state == State::Ready => {
                    self.calibration.mask_enables = true;
                    continue;
                }
                Err(VepuError::StreamFull { written: 0 })
                    if self.calibration.read_pointer == ReadPointer::Start && self.state == State::Ready =>
                {
                    self.calibration.read_pointer = ReadPointer::LastUnit;
                    continue;
                }
                Err(error) => return Err(error),
            };
            let stream = layout.stream_range();
            self.memory.invalidate(stream.start, stream.len());
            let mut first = [0; 16];
            self.memory.read(stream.start, &mut first);
            match stream_swap(&first) {
                Some(0) => {}
                Some(swap) if self.calibration.stream_swap == 0 => {
                    self.calibration.stream_swap = swap;
                    continue;
                }
                _ => return Err(VepuError::BadStream(first)),
            }
            let touched = touched_bytes(&self.memory, stream.clone());
            let unit = length_unit(status.length, touched)?;
            self.calibration.length = Some(unit);
            // Only padding may follow the stream. Anything else there means that the length leaves a part out.
            let length = self.calibration.stream_length(status.length)?;
            let mut rest = [0; 16];
            let rest = &mut rest[..touched.saturating_sub(length) as usize];
            self.memory.read(stream.start + length as usize, rest);
            if rest.iter().any(|byte| *byte != 0) {
                return Err(VepuError::BadLength { register: status.length, written: touched });
            }
            let write_touched = self.touched_in(&layout, self.write_set);
            let encoded = self.deliver(&picture, INIT_QP, &layout, status, out)?;
            let slice = &out[encoded.parameter_sets..encoded.bytes];
            let (Some(start_code), Some(header)) = (start_code(slice), IdrSliceHeader::read(slice)) else {
                return Err(VepuError::BadStream(first));
            };
            let mut first_slice = [0; 24];
            for (to, from) in first_slice.iter_mut().zip(slice) {
                *to = *from;
            }
            let mut report = H1Report {
                calibration: self.calibration, runs, start_code, touched, write_touched, slice: header, first_slice, encoded,
                repeat_bytes: 0, repeat_sse: 0, no_deblock_bytes: 0, no_deblock_sse: 0, intra16_bytes: 0, intra16_sse: 0,
                variant_error: None,
            };
            // The next live picture follows the delivered one, whatever runs in between.
            let next = (self.write_set, self.idr_pic_id);
            let more = self.repeat_h1(source, &picture, &mut report);
            (self.write_set, self.idr_pic_id) = next;
            return more.map(|()| report);
        }
    }

    /// Codes the picture of H1 from the same start each time: the same buffers, all with the pattern, and the same
    /// ID. The pattern shows what the encoder wrote.
    fn run_h1(&mut self, source: &mut impl VepuDma, picture: &Source, qp: u8, purpose: Purpose) -> Result<(Layout, PictureStatus), VepuError> {
        self.idr_pic_id = 1;
        self.write_set = 0;
        self.layout = None;
        self.run_picture(source, picture, qp, purpose)
    }

    /// The pictures of H1 after the first good one. Only their sizes and errors count.
    fn repeat_h1(&mut self, source: &mut impl VepuDma, picture: &Source, report: &mut H1Report) -> Result<(), VepuError> {
        let sets = report.encoded.parameter_sets as u32;
        (report.repeat_bytes, report.repeat_sse) = self.measure_h1(source, picture, Purpose::H1, sets)?;
        if report.encoded.bytes <= H1_FLAT_BYTES {
            return Ok(());
        }
        for purpose in [Purpose::H1NoDeblock, Purpose::H1Intra16] {
            let found = match self.measure_h1(source, picture, purpose, sets) {
                Ok(found) => found,
                // The encoder has recovered, and live pictures do not need this variant.
                Err(error) if self.state == State::Ready => {
                    report.variant_error = Some(error);
                    continue;
                }
                Err(error) => return Err(error),
            };
            if purpose == Purpose::H1NoDeblock {
                (report.no_deblock_bytes, report.no_deblock_sse) = found;
            } else {
                (report.intra16_bytes, report.intra16_sse) = found;
            }
        }
        Ok(())
    }

    /// The bytes of one picture of H1, with `sets` for its parameter sets, and its sum of squared errors.
    fn measure_h1(&mut self, source: &mut impl VepuDma, picture: &Source, purpose: Purpose, sets: u32) -> Result<(u32, u64), VepuError> {
        let (_, status) = self.run_h1(source, picture, INIT_QP, purpose)?;
        Ok((sets + self.calibration.stream_length(status.length)?, status.sse))
    }

    /// After [`Self::calibrate_h1`]: codes two flat pictures of different tones with each [`Profile`], and keeps one for
    /// live pictures of `size` that is right at that size too. H1's own grey picture cannot tell, as grey is also what the
    /// encoder's memory may hold from before. Overwrites `source`, which needs the buffer of an NV12 picture of `size`. A
    /// probe that fails is reported, and the others go on if the encoder can. Live pictures keep their picture ID and
    /// buffer set.
    pub fn probe_h1(&mut self, source: &mut impl VepuDma, size: PicSize) -> H1Probes {
        let start = self.clock.now_ns();
        let next = (self.write_set, self.idr_pic_id);
        // Live pictures follow a time without power too. If this fails, so does the first probe, or it turns the power on.
        let _ = self.power_cycle();
        let pictures = PROBES.map(|profile| self.probe(source, profile, H1_SIZE, INIT_QP));
        let mut live_checks = [None; 2];
        let mut live = None;
        let choice = choose(&pictures);
        let rows = pictures.iter().find(|probe| probe.profile == Profile::RowSlices && probe.is_right()).map(|probe| probe.profile);
        for (slot, profile) in live_checks.iter_mut().zip([choice, rows.filter(|_| choice != rows)].into_iter().flatten()) {
            let check = self.probe(source, profile, size, LIVE_QP);
            *slot = Some(check);
            if check.is_right() {
                live = Some(profile);
                break;
            }
        }
        // A profile that has just been right is in use, and the encoder is ready.
        let (live, end) = match live {
            Some(live) => (live, Ok(())),
            None => {
                let live = fall_back(&pictures);
                (live, self.adopt(live))
            }
        };
        (self.write_set, self.idr_pic_id) = next;
        H1Probes { pictures, live_checks, live, ns: self.clock.now_ns().saturating_sub(start), end }
    }

    /// Both tones with `profile`, from a reset on.
    fn probe(&mut self, source: &mut impl VepuDma, profile: Profile, size: PicSize, qp: u8) -> Probe {
        let (picture, layout) = (Source::nv12(size, ColourRange::Full), Layout::new(size));
        let fits = self.memory.len() >= layout.bytes as usize && source.len() >= picture.buffer_bytes(PackedStride::Unknown);
        let ready = if fits { self.adopt(profile) } else { Err(VepuError::BadBuffer("length")) };
        if let Err(error) = ready {
            return Probe { profile, size, tones: [Err(error); 2], touched: [0; 3] };
        }
        let mut touched = [0; 3];
        let tones = TONES.map(|tone| {
            paint(source, &picture, tone);
            let found = self.probe_picture(source, &picture, qp);
            for (most, bytes) in touched.iter_mut().zip(self.touched_in(&layout, self.write_set)) {
                *most = bytes.max(*most);
            }
            found
        });
        Probe { profile, size, tones, touched }
    }

    /// How far the encoder has written into each buffer of a picture set that held the pattern.
    fn touched_in(&mut self, layout: &Layout, set: usize) -> [u32; 3] {
        let set = layout.sets[set];
        let starts = [set.header, set.body, set.small];
        core::array::from_fn(|i| {
            let buffer = starts[i] as usize..(starts[i] + layout.set_bytes[i]) as usize;
            self.memory.invalidate(buffer.start, buffer.len());
            touched_bytes(&self.memory, buffer)
        })
    }

    /// Uses `profile` from now on, and starts it from a reset.
    fn adopt(&mut self, profile: Profile) -> Result<(), VepuError> {
        self.profile = profile;
        if self.state == State::Ready {
            self.recover()
        } else {
            self.revive()
        }
    }

    /// Sets the encoder up again if a recovery failed.
    fn revive(&mut self) -> Result<(), VepuError> {
        match self.state {
            State::Ready => Ok(()),
            State::Off => self.power_up_and_init().map(drop),
            State::Dead => Err(VepuError::Dead),
        }
    }

    /// A picture in the buffers of H1 with the profile in use. A stream that no live picture could have is an error.
    fn probe_picture(&mut self, source: &mut impl VepuDma, picture: &Source, qp: u8) -> Result<Measured, VepuError> {
        let (layout, status) = self.run_h1(source, picture, qp, Purpose::H1)?;
        let stream = layout.stream_range();
        self.memory.invalidate(stream.start, stream.len());
        let mut first = [0; 24];
        self.memory.read(stream.start, &mut first);
        if !IdrSliceHeader::read(&first).is_some_and(|header| header.matches(self.idr_pic_id, qp)) {
            return Err(VepuError::BadStream(core::array::from_fn(|i| first[i])));
        }
        let length = self.calibration.stream_length(status.length)?;
        if length > layout.stream_bytes {
            return Err(VepuError::BadLength { register: status.length, written: status.written });
        }
        let sets = ParameterSets::new(picture.size, picture.range).as_bytes().len() as u32;
        let slices = self.count_slices(stream.start..stream.start + length as usize, picture.size.width() / 16, qp);
        Ok(Measured { bytes: sets + length, sse: status.sse, i16: status.pnum_i16, i8: status.pnum_i8, i4: status.pnum_i4, slices })
    }

    /// The slices in `stream`, which starts with one. All but the first count only if they begin at the next row of
    /// macroblocks.
    fn count_slices(&self, stream: Range<usize>, macroblocks_wide: u32, qp: u8) -> u32 {
        let (mut count, mut at) = (0, stream.start);
        while at < stream.end {
            let mut bytes = [0; 64];
            let bytes = &mut bytes[..64.min(stream.end - at)];
            self.memory.read(at, bytes);
            for i in bytes.windows(3).enumerate().filter(|(_, bytes)| *bytes == [0, 0, 1]).map(|(i, _)| i) {
                let mut head = [0; 24];
                let head = &mut head[..24.min(stream.end - at - i)];
                self.memory.read(at + i, head);
                let follows = |header: IdrSliceHeader| {
                    header.first_macroblock == count * macroblocks_wide
                        && IdrSliceHeader { first_macroblock: 0, ..header }.matches(self.idr_pic_id, qp)
                };
                count += u32::from(IdrSliceHeader::read(head).is_some_and(follows));
            }
            if bytes.len() < 64 {
                break;
            }
            // A start code may lie across the end.
            at += 62;
        }
        count
    }

    fn power_cycle(&mut self) -> Result<(), VepuError> {
        self.power_down()?;
        self.clock.delay_us(POWER_OFF_US);
        self.power_up_and_init().map(drop)
    }

    /// Codes one picture as an IDR and writes it to `out` as Annex B, with its SPS and PPS before it. The CPU
    /// must not change the source until this returns. After an error nothing in `out` is to be used. If the
    /// hardware failed, it was reset: [`Self::last_failure`] has the details, and if [`Self::state`] is
    /// [`State::Ready`] the next picture can follow at once. Does not allocate.
    pub fn encode_idr(&mut self, source: &mut impl VepuDma, picture: &Source, qp: u8, out: &mut [u8]) -> Result<Encoded, VepuError> {
        if self.calibration.length.is_none() {
            return Err(VepuError::NotCalibrated);
        }
        let (layout, status) = self.run_picture(source, picture, qp, Purpose::Live)?;
        self.deliver(picture, qp, &layout, status, out)
    }

    /// Checks the arguments, runs the hardware, and recovers it after a failure.
    fn run_picture(&mut self, source: &mut impl VepuDma, picture: &Source, qp: u8, purpose: Purpose) -> Result<(Layout, PictureStatus), VepuError> {
        let first = purpose != Purpose::Live;
        match self.state {
            State::Ready => {}
            State::Off => return Err(VepuError::NotReady),
            State::Dead => return Err(VepuError::Dead),
        }
        if !(MIN_QP..=MAX_QP).contains(&qp) {
            return Err(VepuError::BadPicture("QP"));
        }
        picture.check_strides()?;
        let source_bytes = picture.buffer_bytes(self.calibration.packed_stride);
        let source_bus = buffer_bus(source, source_bytes, CACHE_LINE)?;
        let layout = Layout::new(picture.size);
        let memory_bus = buffer_bus(&self.memory, layout.bytes as usize, PAGE)?;
        if u64::from(source_bus) < u64::from(memory_bus) + self.memory.len() as u64
            && u64::from(memory_bus) < u64::from(source_bus) + source.len() as u64
        {
            return Err(VepuError::BadBuffer("the source lies in the work memory"));
        }
        self.prepare(&layout, first);
        source.clean(0, source_bytes);
        let stream = layout.stream_range();
        self.memory.clean(stream.start, stream.len());

        let job = Job {
            source: *picture, source_bus, memory_bus, layout, write_set: self.write_set, qp,
            idr_pic_id: self.idr_pic_id, calibration: self.calibration, purpose, profile: self.profile,
        };
        let mut status = PictureStatus::default();
        let result = self.run_hardware(&job, &mut status).and_then(|()| self.check_guards(&layout, first));
        if let Err(error) = result {
            // The guards may be damaged, so the next picture writes them again.
            self.layout = None;
            let recovery = self.recover();
            self.last_failure = Some(Failure { error, status, recovery });
            return Err(error);
        }
        Ok((layout, status))
    }

    /// Writes the guards, and with `all` the pattern into every buffer too, unless this layout has them already.
    fn prepare(&mut self, layout: &Layout, all: bool) {
        if self.layout == Some(*layout) {
            return;
        }
        if all {
            self.memory.fill(0, layout.bytes as usize, PATTERN);
        } else {
            for guard in layout.guards() {
                self.memory.fill(guard.start, guard.len(), PATTERN);
            }
        }
        self.memory.clean(0, layout.bytes as usize);
        self.layout = Some(*layout);
    }

    fn check_guards(&mut self, layout: &Layout, whole: bool) -> Result<(), VepuError> {
        for guard in layout.guards() {
            let end = if whole { guard.end } else { guard.start + GUARD_GLANCE };
            self.memory.invalidate(guard.start, end - guard.start);
            let mut offset = guard.start;
            while offset < end {
                let mut bytes = [0; GUARD_GLANCE];
                let bytes = &mut bytes[..GUARD_GLANCE.min(end - offset)];
                self.memory.read(offset, bytes);
                if let Some(at) = bytes.iter().position(|byte| *byte != PATTERN) {
                    return Err(VepuError::Overrun { offset: offset + at });
                }
                offset += bytes.len();
            }
        }
        Ok(())
    }

    /// One picture from an idle encoder to a cleared interrupt status.
    fn run_hardware(&mut self, job: &Job, status: &mut PictureStatus) -> Result<(), VepuError> {
        let io = &mut self.mmio;
        let working = io.read32(ENCODER + WORKING) & WORKING_MASK;
        let pending = io.read32(ENCODER + INT_STATUS);
        if working | pending != 0 {
            *status = PictureStatus { status: pending, working, ..PictureStatus::default() };
            return Err(VepuError::Busy { working, status: pending });
        }
        for offset in words(&UNUSED) {
            io.write32(ENCODER + offset, job.profile.layer1(offset, 0, job.source.size));
        }
        for (offset, value) in job.registers() {
            io.write32(ENCODER + offset, value);
        }
        io.write32(ENCODER + INT_CLEAR, INT_ALL);
        io.write32(ENCODER + INT_MASK, if job.calibration.mask_enables { INT_CAUSES } else { 0 });
        io.write32(ENCODER + INT_ENABLE, INT_CAUSES);
        io.dma_barrier();
        let start = self.clock.now_ns();
        io.write32(ENCODER + START, START_ONE_PICTURE);

        let interrupt = self.irq.wait_frame_done(DEADLINE_NS, || io.read32(ENCODER + INT_STATUS) != 0);
        let ns = self.clock.now_ns().saturating_sub(start);
        let mut read = |offset| io.read32(ENCODER + offset);
        let qp_sum = read(QP_SUM);
        *status = PictureStatus {
            interrupt,
            status: read(INT_STATUS),
            working: read(WORKING) & WORKING_MASK,
            bus: read(BUS_STATE),
            length: read(STREAM_LENGTH) & STREAM_LENGTH_MASK,
            written: (read(STREAM_POSITION) & !0xf).wrapping_sub(job.memory_bus + job.layout.stream),
            qp_sum: qp_sum & QP_SUM_MASK,
            macroblocks: read(MACROBLOCKS) & MACROBLOCKS_MASK,
            qp_blocks: read(QP_BLOCKS + 4 * u32::from(job.qp)),
            sse: u64::from(read(SSE_LOW)) | u64::from(qp_sum >> SSE_HIGH_SHIFT) << 32,
            madi: read(SOURCE_COMPLEXITY),
            pnum_i16: read(INTRA_16X16) & INTRA_16X16_MASK,
            pnum_i8: read(INTRA_8X8) & INTRA_8X8_MASK,
            pnum_i4: read(INTRA_4X4) & INTRA_4X4_MASK,
            slices: read(SLICES) & SLICES_MASK,
            timeout: read(TIMEOUT),
            working_parts: read(WORKING_PARTS),
            ns,
        };
        mmu::check(io)?;
        status.check(job.source.size, job.qp)?;
        io.write32(ENCODER + INT_CLEAR, status.status);
        let left = io.read32(ENCODER + INT_STATUS);
        if left != 0 {
            return Err(VepuError::StatusStuck(left));
        }
        Ok(())
    }

    /// Copies a finished picture out behind its parameter sets and moves on to the next one.
    fn deliver(&mut self, picture: &Source, qp: u8, layout: &Layout, status: PictureStatus, out: &mut [u8]) -> Result<Encoded, VepuError> {
        let length = self.calibration.stream_length(status.length)?;
        if length == 0 || length > layout.stream_bytes || length.abs_diff(status.written) > STREAM_UNIT {
            return Err(VepuError::BadLength { register: status.length, written: status.written });
        }
        let sets = ParameterSets::new(picture.size, picture.range);
        let sets = sets.as_bytes();
        let bytes = sets.len() + length as usize;
        let Some(out) = out.get_mut(..bytes) else {
            return Err(VepuError::OutputTooSmall { needed: bytes });
        };
        let (head, slice) = out.split_at_mut(sets.len());
        head.copy_from_slice(sets);
        self.memory.invalidate(layout.stream as usize, slice.len());
        self.memory.read(layout.stream as usize, slice);
        let idr_pic_id = self.idr_pic_id;
        if !IdrSliceHeader::read(slice).is_some_and(|header| header.matches(idr_pic_id, qp)) {
            return Err(VepuError::BadStream(core::array::from_fn(|i| slice.get(i).copied().unwrap_or(0))));
        }
        self.write_set ^= 1;
        self.idr_pic_id ^= 1;
        Ok(Encoded { bytes, parameter_sets: sets.len(), idr_pic_id, status })
    }

    /// Stops the encoder, resets it and sets it up again. The interrupt line is masked by now.
    fn recover(&mut self) -> Result<(), VepuError> {
        let clock_word = self.layer2_scan.as_ref().map_or(0, Layer2Scan::clock);
        let (io, clock) = (&mut self.mmio, &mut self.clock);
        self.state = State::Off;
        // Finishes the open bus transactions and drops the rest.
        io.write32(ENCODER + CLEAR, CLEAR_SAFE);
        let cleared = wait_until(clock, || io.read32(ENCODER + INT_STATUS) & INT_CLEAR_DONE != 0);
        io.write32(PMU_BUS_IDLE_REQUEST, BUS_IDLE_REQUEST);
        let idle = wait_until(clock, || (io.read32(PMU_BUS_IDLE_ACK) & io.read32(PMU_BUS_IDLE_STATE)) & PD_BUS_IDLE != 0);
        if !cleared && !idle {
            self.state = State::Dead;
            return Err(VepuError::Dead);
        }
        // From here to the release only the PMU and the CRU are touched.
        pulse_resets(io, clock)?;
        release_bus(io, clock)?;
        mmu::bypass(io, clock)?;
        check_version(io)?;
        io.write32(ENCODER + INT_ENABLE, 0);
        io.write32(ENCODER + INT_CLEAR, INT_ALL);
        expect(io, ENCODER + INT_STATUS, u32::MAX, 0)?;
        fill_layer2(io, self.profile, clock_word)?;
        self.state = State::Ready;
        Ok(())
    }
}

impl PictureStatus {
    /// Whether the picture was coded in full, at its QP, with its interrupt.
    fn check(&self, size: PicSize, qp: u8) -> Result<(), VepuError> {
        let status = self.status;
        if status == 0 {
            return Err(VepuError::Deadline);
        }
        if status & (INT_BUS_ERRORS | INT_WRITE_RESPONSES) != 0 {
            return Err(VepuError::Bus { state: self.bus });
        }
        if status & INT_STREAM_FULL != 0 {
            return Err(VepuError::StreamFull { written: self.written });
        }
        if status & INT_WATCHDOG != 0 || self.timeout & bit(8) != 0 {
            return Err(VepuError::Watchdog);
        }
        if status & INT_PICTURE_DONE == 0 {
            return Err(VepuError::UnexpectedStatus(status));
        }
        if !self.interrupt {
            return Err(VepuError::InterruptMissing { status });
        }
        if self.bus & BUS_ERRORS != 0 {
            return Err(VepuError::Bus { state: self.bus });
        }
        if self.macroblocks != size.macroblocks() || self.working != 0 {
            return Err(VepuError::Incomplete { macroblocks: self.macroblocks });
        }
        let expected = size.macroblocks() * u32::from(qp);
        if self.qp_sum != expected {
            return Err(VepuError::QpSum { expected, found: self.qp_sum });
        }
        Ok(())
    }
}

/// The buffer's address, if `bytes` of it can be given to the encoder.
fn buffer_bus(buffer: &impl VepuDma, bytes: usize, align: u32) -> Result<u32, VepuError> {
    let bus = buffer.bus();
    if buffer.len() < bytes {
        return Err(VepuError::BadBuffer("length"));
    }
    if bus == 0 || bus % u64::from(align) != 0 {
        return Err(VepuError::BadBuffer("alignment"));
    }
    if bus.checked_add(buffer.len() as u64).is_none_or(|end| end > DRAM_END) {
        return Err(VepuError::BadBuffer("outside DRAM"));
    }
    Ok(bus as u32)
}

fn expect(io: &mut impl VepuMmio, address: u32, bits: u32, expected: u32) -> Result<(), VepuError> {
    let found = io.read32(address) & bits;
    if found == expected { Ok(()) } else { Err(VepuError::Readback { address, expected, found }) }
}

fn wait_power(io: &mut impl VepuMmio, clock: &mut impl VepuClock, address: u32, bits: u32, expected: u32) -> Result<(), VepuError> {
    if wait_until(clock, || io.read32(address) & bits == expected) {
        Ok(())
    } else {
        Err(VepuError::Power { address, found: io.read32(address) })
    }
}

/// Ends the idle request on the domain's bus.
fn release_bus(io: &mut impl VepuMmio, clock: &mut impl VepuClock) -> Result<(), VepuError> {
    io.write32(PMU_BUS_IDLE_REQUEST, BUS_IDLE_RELEASE);
    wait_power(io, clock, PMU_BUS_IDLE_ACK, PD_BUS_IDLE, 0)?;
    wait_power(io, clock, PMU_BUS_IDLE_STATE, PD_BUS_IDLE, 0)
}

/// Resets the encoder's bus, register and core parts, and checks that its clocks run.
fn pulse_resets(io: &mut impl VepuMmio, clock: &mut impl VepuClock) -> Result<(), VepuError> {
    io.write32(CRU_RESET, RESET_ASSERT);
    io.dma_barrier();
    clock.delay_us(RESET_US);
    io.write32(CRU_RESET, RESET_RELEASE);
    io.dma_barrier();
    clock.delay_us(RESET_US);
    expect(io, CRU_RESET, RESET_ENCODER | RESET_INTERCONNECT, 0)?;
    expect(io, CRU_GATE, GATES, 0)
}

fn check_version(io: &mut impl VepuMmio) -> Result<u32, VepuError> {
    let version = io.read32(ENCODER + VERSION);
    if version == VERSION_VEPU540 { Ok(version) } else { Err(VepuError::WrongVersion(version)) }
}

/// The setup registers that do not have their reset value: how many, and the first of them.
fn find_stale(io: &mut impl VepuMmio) -> (u32, [(u32, u32); 8]) {
    let (mut count, mut found) = (0, [(0, 0); 8]);
    for offset in words(&[SETUP]) {
        let value = io.read32(ENCODER + offset);
        if value != if offset == MOTION_PREDICTORS { MOTION_PREDICTORS_RESET } else { 0 } {
            if let Some(slot) = found.get_mut(count as usize) {
                *slot = (offset, value);
            }
            count += 1;
        }
    }
    (count, found)
}

/// Writes all tuning values of a profile, each with its own address: the manual names two places for the bit that would
/// make the address count up by itself. Then reads [`LAYER2_CHECKED`] back.
fn fill_layer2(io: &mut impl VepuMmio, profile: Profile, clock: u32) -> Result<(), VepuError> {
    for address in words(&LAYER2_RANGES) {
        write_layer2(io, address, profile.layer2(address, clock));
    }
    for address in LAYER2_CHECKED {
        let (expected, found) = (profile.layer2(address, clock), read_layer2(io, address));
        if found != expected {
            return Err(VepuError::Readback { address: ENCODER + LAYER2_READ, expected, found });
        }
    }
    Ok(())
}

/// The profile to try at the size of live pictures: one slice before one for each row, and without the reference buffers
/// before with them.
pub(crate) fn choose(pictures: &[Probe]) -> Option<Profile> {
    [Profile::AcrossLinesNoReference, Profile::AcrossLines, Profile::RowSlices]
        .into_iter()
        .find(|profile| pictures.iter().any(|probe| probe.profile == *profile && probe.is_right()))
}

/// What to use if nothing is right.
fn fall_back(pictures: &[Probe]) -> Profile {
    let works = pictures.iter().any(|probe| probe.profile == Profile::SadMode && probe.tones.iter().all(Result::is_ok));
    if works { Profile::SadMode } else { Profile::Plain }
}

/// Fills an NV12 picture with one tone.
fn paint(source: &mut impl VepuDma, picture: &Source, tone: Tone) {
    let chroma = picture.chroma_offset as usize;
    source.fill(0, chroma, tone.y);
    let pairs: [u8; 64] = core::array::from_fn(|i| if i % 2 == 0 { tone.cb } else { tone.cr });
    for offset in (chroma..picture.visible_bytes()).step_by(pairs.len()) {
        source.write(offset, &pairs[..pairs.len().min(picture.visible_bytes() - offset)]);
    }
}

/// The swaps that turn the start of a stream into the start code and header of an IDR slice. Each swap is its
/// own inverse, so the same bits in the encoder's byte order give the plain order.
fn stream_swap(first: &[u8; 16]) -> Option<u8> {
    (0..8).find(|swap| {
        let plain: [u8; 8] = core::array::from_fn(|i| first[i ^ *swap as usize]);
        start_code(&plain).is_some_and(|len| plain[len] == 0x65)
    })
}

/// The bytes of `buffer` up to the last one that is not the pattern.
fn touched_bytes(memory: &impl VepuDma, buffer: Range<usize>) -> u32 {
    let mut end = buffer.end;
    while end > buffer.start {
        let mut bytes = [0; 64];
        let bytes = &mut bytes[..64.min(end - buffer.start)];
        let start = end - bytes.len();
        memory.read(start, bytes);
        if let Some(last) = bytes.iter().rposition(|byte| *byte != PATTERN) {
            return (start + last + 1 - buffer.start) as u32;
        }
        end = start;
    }
    0
}

/// The unit in which `register` counts the `touched` bytes. The encoder writes whole 16-byte words, so up to 15
/// more bytes than the stream may be touched, and a last byte that equals the pattern is not seen.
fn length_unit(register: u32, touched: u32) -> Result<LengthUnit, VepuError> {
    let fits = |length: u32| length <= touched + 1 && touched < length + 16;
    match (fits(register), fits(register.div_ceil(8))) {
        (true, false) => Ok(LengthUnit::Bytes),
        (false, true) => Ok(LengthUnit::Bits),
        _ => Err(VepuError::BadLength { register, written: touched }),
    }
}
