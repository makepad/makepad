//! Settings of the encoder's mode decision, in both register layers, that [`crate::Vepu::probe_h1`] compares, and the
//! first look at layer 2.

use crate::encoder::PicSize;
use crate::regs::*;
use crate::VepuMmio;

/// What a picture is coded with beyond the words that every picture has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Profile {
    /// Layer 2 is 0.
    Plain,
    /// Intra cost weights, rounding and a mode decision weight in layer 2, SAD for SATD, and the extra chroma
    /// candidates. All that follow are this with one change.
    SadMode,
    /// Slices may cross lines, which one slice over several rows needs.
    AcrossLines,
    /// The same for a picture that no other refers to, so that the encoder may leave out its reconstruction.
    AcrossLinesNoReference,
    /// A slice for each row of macroblocks, so that none is predicted from the row above it.
    RowSlices,
}

impl Profile {
    /// Its name in the log.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Plain => "plain",
            Self::SadMode => "sad_mode",
            Self::AcrossLines => "sad_05c",
            Self::AcrossLinesNoReference => "sad_05c_noref",
            Self::RowSlices => "row_slices",
        }
    }

    /// The slices of a picture.
    pub const fn slices(self, size: PicSize) -> u32 {
        match self {
            Self::RowSlices => size.coded_height() / 16,
            _ => 1,
        }
    }

    /// What it makes of the `value` of a layer 1 register for a picture of this size.
    pub(crate) fn layer1(self, offset: u32, value: u32, size: PicSize) -> u32 {
        match (self, offset) {
            (Self::Plain, _) => value,
            (_, MODES) => value | MODES_SAD_FOR_SATD | MODES_MORE_CHROMA,
            (Self::AcrossLines | Self::AcrossLinesNoReference, SLICE_LINES) => SLICE_ACROSS_LINES,
            (Self::AcrossLinesNoReference, PICTURE) => value & !PICTURE_REFERENCED,
            (Self::RowSlices, SLICE_SPLIT) => split_rows(size.width() / 16, self.slices(size)),
            _ => value,
        }
    }

    /// The value of a layer 2 word. `clock` is what the one for clock gating held after the reset.
    pub(crate) const fn layer2(self, address: u32, clock: u32) -> u32 {
        match (address, self) {
            (LAYER2_CLOCK, _) => clock,
            (_, Self::Plain) => 0,
            (0x024..=0x02c, _) => 0x0101_0101,
            (0x030, _) => 171,
            (LAYER2_WEIGHT_FIRST..=LAYER2_WEIGHT_LAST, _) => weight_at(0x100, (address - LAYER2_WEIGHT_FIRST) / 4),
            _ => 0,
        }
    }
}

/// The weight at `qp`, from the one at QP 26: it doubles every 3 steps, as the squared quantiser step does.
const fn weight_at(at_26: u32, qp: u32) -> u32 {
    // 2^0, 2^(1/3) and 2^(2/3) in 1/256. QP 26 is step 27, so 9 doublings.
    let step = qp + 1;
    let third = [256, 323, 406][step as usize % 3];
    let weight = ((at_26 as u64 * third) << (step / 3)) >> (8 + 9);
    if weight == 0 { 1 } else { weight as u32 }
}

const WORDS: usize = (LAYER2_LAST / 4 + 1) as usize;
const SCANNED: usize = 1 + ((LAYER2_LAST - LAYER2_UNNAMED) / 4 + 1) as usize;

/// Layer 2 as the first bring-up found it, before the driver wrote to it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layer2Scan {
    reset: [u32; WORDS],
    writable: [u32; SCANNED],
    /// How many of the scanned words did not take their old value again.
    pub unrestored: u32,
}

impl Layer2Scan {
    /// Reads all words, then looks for the bits that hold a 1 where the manuals name little or nothing. Each word gets
    /// its value back at once. The encoder must be idle.
    pub(crate) fn take(io: &mut impl VepuMmio) -> Self {
        let reset = core::array::from_fn(|i| read_layer2(io, i as u32 * 4));
        let mut scan = Self { reset, writable: [0; SCANNED], unrestored: 0 };
        for (writable, address) in scan.writable.iter_mut().zip(scanned()) {
            let before = reset[address as usize / 4];
            write_layer2(io, address, u32::MAX);
            *writable = read_layer2(io, address);
            write_layer2(io, address, before);
            scan.unrestored += u32::from(read_layer2(io, address) != before);
        }
        scan
    }

    /// The address and value of each word that is not 0, and always of 0x400.
    pub fn reset_values(&self) -> impl Iterator<Item = (u32, u32)> + '_ {
        self.reset.iter().zip(0..).map(|(value, i)| (i * 4, *value)).filter(|(address, value)| *value != 0 || *address == LAYER2_CLOCK)
    }

    /// The address, the value and the bits that hold a 1 of each scanned word that has any, and always of 0x400.
    pub fn writable(&self) -> impl Iterator<Item = (u32, u32, u32)> + '_ {
        scanned()
            .zip(&self.writable)
            .map(|(address, writable)| (address, self.reset[address as usize / 4], *writable))
            .filter(|(address, reset, writable)| reset | writable != 0 || *address == LAYER2_CLOCK)
    }

    /// The clock gating word.
    pub(crate) fn clock(&self) -> u32 {
        self.reset[LAYER2_CLOCK as usize / 4]
    }
}

fn scanned() -> impl Iterator<Item = u32> {
    words(&[(0, 0), (LAYER2_UNNAMED, LAYER2_LAST)])
}

pub(crate) fn write_layer2(io: &mut impl VepuMmio, address: u32, value: u32) {
    io.write32(ENCODER + LAYER2_ADDRESS, address);
    io.write32(ENCODER + LAYER2_WRITE, value);
}

pub(crate) fn read_layer2(io: &mut impl VepuMmio, address: u32) -> u32 {
    io.write32(ENCODER + LAYER2_ADDRESS, address);
    io.read32(ENCODER + LAYER2_READ)
}
