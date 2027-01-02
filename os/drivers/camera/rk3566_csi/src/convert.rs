//! RAW10 to small RGB8 or NV12 frames: box averages over Bayer quads, in one pass over the raw lines.
//!
//! At 480x270 a block of 2x2 quads gives one pixel, at 320x180 a block of 3x3 quads. At 640x360 a block of 3x3
//! quads gives 2x2 pixels of 1.5x1.5 quads each: along each axis the outer quad counts twice and the middle
//! one, which two pixels share, once. Its weights add up to 9 quads, as at 320x180.

use crate::frame::{FrameLayout, FrameSize, PixelFormat};

const WIDTH: usize = FrameSize::Full1080.width() as usize;
const LINES: usize = FrameSize::Full1080.lines() as usize;
const RAW_MAX: u16 = 1023;
/// The most raw lines that go into one line of output blocks.
pub const BLOCK_LINES: usize = 6;
/// The pixel pairs in a line of the widest output.
const MAX_PAIRS: usize = OutputSize::W640H360.width() / 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputSize {
    W320H180,
    W480H270,
    W640H360,
}

impl OutputSize {
    pub const fn width(self) -> usize {
        match self {
            Self::W320H180 => 320,
            Self::W480H270 => 480,
            Self::W640H360 => 640,
        }
    }

    pub const fn lines(self) -> usize {
        match self {
            Self::W320H180 => 180,
            Self::W480H270 => 270,
            Self::W640H360 => 360,
        }
    }

    /// The bytes of one RGB8 frame, without padding.
    pub const fn rgb8_bytes(self) -> usize {
        self.width() * self.lines() * 3
    }
}

/// The colours of the first two pixels of the first two lines, in reading order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BayerOrder {
    Rggb,
    Grbg,
    Gbrg,
    Bggr,
}

impl BayerOrder {
    /// Red's place in a quad, x + 2 * y. Blue is diagonal to it.
    pub(crate) const fn red(self) -> usize {
        match self {
            Self::Rggb => 0,
            Self::Grbg => 1,
            Self::Gbrg => 2,
            Self::Bggr => 3,
        }
    }
}

/// Candidates for the bit order of [`PixelFormat::Raw10Packed`], four pixels in five bytes. Which one the
/// VICAP writes, if any of them, is not known: compare one still scene in both formats.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PackedRaw10Order {
    /// The order on the wire (MIPI CSI-2): bits [9:2] of each pixel in a byte of its own, then a byte with all
    /// bits [1:0], the first pixel's lowest.
    MipiCsi2,
    /// One little-endian number of 40 bits with the first pixel in [9:0].
    LittleEndian,
}

/// Red, green and blue corrections.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Correction {
    /// The mean of each colour with the lens covered. Measure it, do not assume it.
    pub black: [u16; 3],
    /// Gains with 8 fraction bits: 256 is 1.0.
    pub gain: [u16; 3],
}

impl Correction {
    pub const NONE: Self = Self { black: [0; 3], gain: [256; 3] };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Conversion {
    pub size: OutputSize,
    pub bayer: BayerOrder,
    /// Needed for [`PixelFormat::Raw10Packed`] only.
    pub packed: Option<PackedRaw10Order>,
    pub correction: Correction,
}

/// Where an NV12 picture lies in its buffer, in bytes. Both planes have the same stride.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Nv12Layout {
    pub stride: u32,
    pub chroma_offset: u32,
}

impl Nv12Layout {
    pub const fn unpadded(size: OutputSize) -> Self {
        let stride = size.width() as u32;
        Self { stride, chroma_offset: stride * size.lines() as u32 }
    }

    /// The bytes from the first to the last one of the picture. `None` if its lines or planes overlap.
    pub fn bytes(&self, size: OutputSize) -> Option<usize> {
        let (stride, chroma) = (self.stride as usize, self.chroma_offset as usize);
        let plane = |lines: usize| stride * (lines - 1) + size.width();
        (stride >= size.width() && chroma >= plane(size.lines())).then(|| chroma + plane(size.lines() / 2))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConvertError {
    /// Only 1920x1080 with a valid stride is converted.
    Layout,
    /// The frame is packed, and [`Conversion::packed`] does not say how.
    PackedOrderUnknown,
    /// The raw frame is shorter than its layout's extent.
    RawLength,
    /// There is no room for [`BLOCK_LINES`] raw lines.
    BlockLength,
    /// The RGB8 output is not exactly [`OutputSize::rgb8_bytes`] long, or the NV12 output does not hold its layout.
    OutputLength,
    /// The lines or planes of the NV12 layout overlap.
    Nv12Layout,
    /// A raw value is above 1023, so this is no RAW10 in [9:0]. The output was written but is not valid.
    SampleRange,
}

/// Converts one frame to packed RGB8. The CPU must own `raw`, which holds the frame as the VICAP wrote it.
pub fn raw10_to_rgb8(raw: &[u8], layout: &FrameLayout, conversion: &Conversion, rgb: &mut [u8]) -> Result<(), ConvertError> {
    let (unpack, mut raw) = (check_layout(layout, conversion)?, Borrowed::new(raw, layout)?);
    if rgb.len() != conversion.size.rgb8_bytes() {
        return Err(ConvertError::OutputLength);
    }
    let mut sink = Rgb8 { pixels: rgb.as_chunks_mut().0, width: conversion.size.width() };
    run(&mut raw, layout, unpack, conversion, &mut sink)
}

/// Converts one frame to full-range BT.601 NV12, without an RGB frame between. Chroma is the mean of 2x2
/// pixels. The result equals that of [`raw10_to_rgb8`] converted afterwards. Padding is not written.
pub fn raw10_to_nv12(
    raw: &[u8],
    layout: &FrameLayout,
    conversion: &Conversion,
    target: &Nv12Layout,
    nv12: &mut [u8],
) -> Result<(), ConvertError> {
    let (unpack, mut raw) = (check_layout(layout, conversion)?, Borrowed::new(raw, layout)?);
    run(&mut raw, layout, unpack, conversion, &mut Nv12::new(conversion.size, target, nv12)?)
}

/// [`raw10_to_nv12`] for a frame that nobody may borrow, as a device can still write to it. `read` copies the bytes
/// of the frame from an offset on, each once and in order, to the start of `block`, which has room for
/// [`BLOCK_LINES`] lines of the layout's stride. Keep it in cached memory.
pub fn raw10_to_nv12_copied(
    read: impl FnMut(usize, &mut [u8]),
    block: &mut [u8],
    layout: &FrameLayout,
    conversion: &Conversion,
    target: &Nv12Layout,
    nv12: &mut [u8],
) -> Result<(), ConvertError> {
    let unpack = check_layout(layout, conversion)?;
    if block.len() < BLOCK_LINES * layout.stride as usize {
        return Err(ConvertError::BlockLength);
    }
    run(&mut Copied { read, block }, layout, unpack, conversion, &mut Nv12::new(conversion.size, target, nv12)?)
}

/// Where the raw lines come from.
trait Source {
    /// The `len` bytes of the frame from `start` on.
    fn block(&mut self, start: usize, len: usize) -> &[u8];
}

struct Borrowed<'a>(&'a [u8]);

impl<'a> Borrowed<'a> {
    fn new(raw: &'a [u8], layout: &FrameLayout) -> Result<Self, ConvertError> {
        let extent = layout.extent().map_err(|_| ConvertError::Layout)?;
        if raw.len() < extent as usize { Err(ConvertError::RawLength) } else { Ok(Self(raw)) }
    }
}

impl Source for Borrowed<'_> {
    fn block(&mut self, start: usize, len: usize) -> &[u8] {
        &self.0[start..][..len]
    }
}

struct Copied<'a, R> {
    read: R,
    block: &'a mut [u8],
}

impl<R: FnMut(usize, &mut [u8])> Source for Copied<'_, R> {
    fn block(&mut self, start: usize, len: usize) -> &[u8] {
        let block = &mut self.block[..len];
        (self.read)(start, block);
        block
    }
}

#[derive(Clone, Copy)]
enum Unpacking {
    Halfwords,
    Packed(PackedRaw10Order),
}

fn check_layout(layout: &FrameLayout, conversion: &Conversion) -> Result<Unpacking, ConvertError> {
    if layout.size != FrameSize::Full1080 || layout.extent().is_err() {
        return Err(ConvertError::Layout);
    }
    match layout.format {
        PixelFormat::Raw10In16 => Ok(Unpacking::Halfwords),
        PixelFormat::Raw10Packed => Ok(Unpacking::Packed(conversion.packed.ok_or(ConvertError::PackedOrderUnknown)?)),
    }
}

fn run(raw: &mut impl Source, layout: &FrameLayout, unpacking: Unpacking, conversion: &Conversion, sink: &mut impl Sink) -> Result<(), ConvertError> {
    let stride = layout.stride as usize;
    let seen = match unpacking {
        Unpacking::Halfwords => reduce::<Halfwords>(raw, stride, conversion, sink),
        Unpacking::Packed(PackedRaw10Order::MipiCsi2) => reduce::<MipiCsi2>(raw, stride, conversion, sink),
        Unpacking::Packed(PackedRaw10Order::LittleEndian) => reduce::<LittleEndian>(raw, stride, conversion, sink),
    };
    if seen > RAW_MAX { Err(ConvertError::SampleRange) } else { Ok(()) }
}

fn reduce<U: Unpack>(raw: &mut impl Source, stride: usize, conversion: &Conversion, sink: &mut impl Sink) -> u16 {
    match conversion.size {
        OutputSize::W320H180 => convert::<U, 3, 1, 9>(raw, stride, conversion, &[[1, 1, 1]], sink),
        OutputSize::W480H270 => convert::<U, 2, 1, 4>(raw, stride, conversion, &[[1, 1]], sink),
        OutputSize::W640H360 => convert::<U, 3, 2, 9>(raw, stride, conversion, &[[2, 1, 0], [0, 1, 2]], sink),
    }
}

/// Turns each block of `QUADS`x`QUADS` quads into `N`x`N` pixels. `weights` holds, for each of them along one
/// axis, the weights of the block's quads. `SAMPLES` is the sum of a pixel's weights: its red and its blue
/// samples, and half its green ones. Returns all raw values ORed together.
fn convert<U: Unpack, const QUADS: usize, const N: usize, const SAMPLES: u32>(
    raw: &mut impl Source,
    stride: usize,
    conversion: &Conversion,
    weights: &[[u32; QUADS]; N],
    sink: &mut impl Sink,
) -> u16 {
    let block = QUADS * 2;
    let red = conversion.bayer.red();
    let Correction { black, gain } = conversion.correction;
    let mut seen = 0;
    for block_line in 0..LINES / block {
        // The last line has no padding.
        let bytes = raw.block(block_line * block * stride, (block - 1) * stride + U::LINE_BYTES);
        let lines: [[&[u8]; 2]; QUADS] =
            core::array::from_fn(|quad| core::array::from_fn(|line| &bytes[(quad * 2 + line) * stride..][..U::LINE_BYTES]));
        for column in 0..WIDTH / block {
            // For each line of quads, the sums along x of each place in a quad, for each of the N pixels.
            let mut across = [[[0u32; 4]; N]; QUADS];
            for (lines, sums) in lines.iter().zip(&mut across) {
                let [upper, lower] = lines.map(|line| U::quads::<QUADS>(line, column * block));
                for (quad, (upper, lower)) in upper.iter().zip(&lower).enumerate() {
                    let samples = [upper[0], upper[1], lower[0], lower[1]];
                    for sample in samples {
                        seen |= sample;
                    }
                    for (sums, weights) in sums.iter_mut().zip(weights) {
                        for (sum, sample) in sums.iter_mut().zip(samples) {
                            *sum += weights[quad] * u32::from(sample);
                        }
                    }
                }
            }
            for (line, weights) in weights.iter().enumerate() {
                for x in 0..N {
                    let sum = |place: usize| weights.iter().zip(&across).map(|(weight, sums)| weight * sums[x][place]).sum::<u32>();
                    let level = |sum, samples, colour: usize| (level(sum, samples, black[colour], gain[colour]) >> 2) as u8;
                    let pixel = [
                        level(sum(red), SAMPLES, 0),
                        level(sum(red ^ 1) + sum(red ^ 2), const { 2 * SAMPLES }, 1),
                        level(sum(red ^ 3), SAMPLES, 2),
                    ];
                    sink.put(column * N + x, block_line * N + line, pixel);
                }
            }
        }
    }
    seen
}

/// The corrected 10-bit level of one colour from the sum of its samples. Each caller's `samples` is a
/// constant, so inlining turns the division into an exact multiplication and shift.
#[inline(always)]
pub(crate) fn level(sum: u32, samples: u32, black: u16, gain: u16) -> u32 {
    // The black level counts once per sample, so it may as well come off the rounded mean.
    let mean = (sum / samples).saturating_sub(black.into());
    (mean * u32::from(gain) >> 8).min(RAW_MAX.into())
}

/// How one raw line of 1920 pixels is stored.
trait Unpack {
    const LINE_BYTES: usize;
    /// The next `N` pairs of pixels from pixel `x` on.
    fn quads<const N: usize>(line: &[u8], x: usize) -> [[u16; 2]; N];
}

struct Halfwords;

impl Unpack for Halfwords {
    const LINE_BYTES: usize = WIDTH * 2;

    #[inline(always)]
    fn quads<const N: usize>(line: &[u8], x: usize) -> [[u16; 2]; N] {
        let pairs = &line[x * 2..][..N * 4];
        core::array::from_fn(|pair| {
            let at = pair * 4;
            [u16::from_le_bytes([pairs[at], pairs[at + 1]]), u16::from_le_bytes([pairs[at + 2], pairs[at + 3]])]
        })
    }
}

/// The five bytes that hold pixel `x`.
#[inline(always)]
fn group(line: &[u8], x: usize) -> &[u8] {
    &line[x / 4 * 5..][..5]
}

struct MipiCsi2;

impl Unpack for MipiCsi2 {
    const LINE_BYTES: usize = WIDTH / 4 * 5;

    #[inline(always)]
    fn quads<const N: usize>(line: &[u8], x: usize) -> [[u16; 2]; N] {
        let pixel = |x: usize| {
            let group = group(line, x);
            u16::from(group[x % 4]) << 2 | u16::from(group[4] >> (x % 4 * 2) & 3)
        };
        core::array::from_fn(|pair| [pixel(x + pair * 2), pixel(x + pair * 2 + 1)])
    }
}

struct LittleEndian;

impl Unpack for LittleEndian {
    const LINE_BYTES: usize = WIDTH / 4 * 5;

    #[inline(always)]
    fn quads<const N: usize>(line: &[u8], x: usize) -> [[u16; 2]; N] {
        let pixel = |x: usize| {
            // Pixel n of a group starts at bit 10 * n, which is bit 2 * n of byte n.
            let (group, n) = (group(line, x), x % 4);
            u16::from_le_bytes([group[n], group[n + 1]]) >> (n * 2) & RAW_MAX
        };
        core::array::from_fn(|pair| [pixel(x + pair * 2), pixel(x + pair * 2 + 1)])
    }
}

/// Takes each output pixel once. In each 2x2 pixels the lower right one comes last.
trait Sink {
    fn put(&mut self, x: usize, y: usize, rgb: [u8; 3]);
}

struct Rgb8<'a> {
    pixels: &'a mut [[u8; 3]],
    width: usize,
}

impl Sink for Rgb8<'_> {
    #[inline(always)]
    fn put(&mut self, x: usize, y: usize, rgb: [u8; 3]) {
        self.pixels[y * self.width + x] = rgb;
    }
}

struct Nv12<'a> {
    luma: &'a mut [u8],
    chroma: &'a mut [u8],
    stride: usize,
    /// The colour sums of each 2x2 pixels in the current pair of lines.
    pairs: [[u16; 3]; MAX_PAIRS],
}

impl<'a> Nv12<'a> {
    fn new(size: OutputSize, target: &Nv12Layout, nv12: &'a mut [u8]) -> Result<Self, ConvertError> {
        if nv12.len() < target.bytes(size).ok_or(ConvertError::Nv12Layout)? {
            return Err(ConvertError::OutputLength);
        }
        let (luma, chroma) = nv12.split_at_mut(target.chroma_offset as usize);
        Ok(Self { luma, chroma, stride: target.stride as usize, pairs: [[0; 3]; MAX_PAIRS] })
    }
}

impl Sink for Nv12<'_> {
    #[inline(always)]
    fn put(&mut self, x: usize, y: usize, rgb: [u8; 3]) {
        let [r, g, b] = rgb.map(u32::from);
        self.luma[y * self.stride + x] = (77 * r + 150 * g + 29 * b + 128 >> 8) as u8;
        let pair = &mut self.pairs[x / 2];
        for (sum, value) in pair.iter_mut().zip(rgb) {
            *sum += u16::from(value);
        }
        if x & y & 1 == 1 {
            let uv = chroma(core::mem::take(pair));
            self.chroma[y / 2 * self.stride + x - 1..][..2].copy_from_slice(&uv);
        }
    }
}

/// Full-range BT.601 Cb and Cr from the sum of four pixels: 8 fraction bits, and 2 for the mean.
fn chroma(sum: [u16; 3]) -> [u8; 2] {
    let [r, g, b] = sum.map(i32::from);
    [-43 * r - 85 * g + 128 * b, 128 * r - 107 * g - 21 * b].map(|sum| ((sum + 512 >> 10) + 128).clamp(0, 255) as u8)
}
