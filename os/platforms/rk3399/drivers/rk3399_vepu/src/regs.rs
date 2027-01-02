//! The VEPU register map (§3.1) and the builder of one picture's register words.

use crate::VepuError;

/// Byte offset of `swreg N`.
pub const fn swreg(n: usize) -> u32 {
    n as u32 * 4
}

/// The highest register written is swreg183, the end of the motion vector penalty table.
pub const WORDS: usize = 184;

pub const INPUT_LUMA: usize = 48;
pub const INPUT_CB: usize = 49;
pub const INPUT_CR: usize = 50;
/// Capacity in bytes at the start, stream length in bits afterwards (§3.4).
pub const STREAM_LIMIT: usize = 53;
pub const AXI: usize = 54;
pub const REF_LUMA: usize = 56;
pub const REF_CHROMA: usize = 57;
/// `[31:11]`: the sum of macroblock QPs, halved.
pub const QP_SUM: usize = 58;
pub const SLICE_CTRL: usize = 59;
pub const SPILL: usize = 60;
pub const ROW_LENGTH: usize = 61;
pub const RLC_SUM: usize = 62;
pub const RECON_LUMA: usize = 63;
pub const RECON_CHROMA: usize = 64;
pub const FORMAT: usize = 74;
/// `[31:16]` intra 16x16 over 4x4, `[15:0]` inter over intra.
pub const FAVOURS: usize = 75;
pub const PPS_FIELDS: usize = 76;
pub const STREAM_BASE: usize = 77;
pub const NAL_TABLE: usize = 78;
/// Three outputs this driver has no use for: they go to one scratch page.
pub const SCRATCH_OUTPUTS: [usize; 3] = [79, 80, 81];
/// Rectangles that must lie outside the picture: forced intra and both ROIs.
pub const RECTANGLES: [usize; 3] = [46, 82, 83];
pub const CSC_C2_C1: usize = 95;
pub const CSC_C5_C3: usize = 96;
pub const CSC_C6: usize = 97;
pub const RGB_MSB: usize = 98;
/// Three weights of the vector cost table.
pub const VECTOR_WEIGHTS: usize = 99;
pub const SLICE_QP: usize = 100;
pub const CONFIG: usize = 101;
/// Written last: its bit 0 starts the engine.
pub const START: usize = 103;
/// `[31:16]`: macroblocks done.
pub const MB_COUNT: usize = 104;
pub const BYTE_SWAP: usize = 105;
pub const FRAME_NUM: usize = 106;
pub const STATUS: usize = 109;
pub const IDENTITY: usize = 110;
pub const PENALTY_TABLE: core::ops::Range<usize> = 120..184;

/// The registers one picture programs before the status and start registers (§3.7 step 4).
/// swreg84..93 and 101 are read only.
pub fn programmed() -> impl Iterator<Item = usize> {
    (44..=108).filter(|n| !matches!(*n, 84..=93 | CONFIG | START))
}

pub const START_ENABLE: u32 = 1;
/// `[5:4]` = 3: H.264.
pub const START_H264: u32 = 3 << 4;

pub const STATUS_IRQ: u32 = 1;
pub const STATUS_READY: u32 = 1 << 1;
pub const STATUS_FUSE: u32 = 1 << 3;
pub const STATUS_BUS: u32 = 1 << 4;
pub const STATUS_FULL: u32 = 1 << 5;
pub const STATUS_TIMEOUT: u32 = 1 << 6;
pub const STATUS_ERRORS: u32 = STATUS_FUSE | STATUS_BUS | STATUS_FULL | STATUS_TIMEOUT;
/// Every bit the engine sets (0..6).
pub const STATUS_RAISED: u32 = 0x7f;
/// Clock gating and the timeout interrupt.
pub const STATUS_AT_START: u32 = 0x1400;
/// Interrupt clear, clock gating kept.
pub const STATUS_CLEAR: u32 = 0x1200;
/// Clears the status bits by writing them as zero, clock gating kept.
pub const STATUS_ZERO: u32 = 0x1000;

/// swreg105: full byte reversal of the output bitstream (8, 16 and 32-bit swaps).
pub const SWAP_OUT_ALL: u32 = 0x1c00_0000;
/// 32-bit pixels need only their 64-bit bus word's halves exchanged (§3.3).
pub const SWAP_IN_32: u32 = 0x2000_0000;
pub const SWAP_IN_ALL: u32 = 0xe000_0000;

pub const FORMAT_NV12: u8 = 1;
/// 32-bit RGB, if the feature table's RGB555 holds a slot of its own (§3.3).
pub const FORMAT_RGB32: u8 = 7;
/// 32-bit RGB, if the register description's format list is complete.
pub const FORMAT_RGB32_ALT: u8 = 6;

/// The PPS's initial QP. It stays put for the whole stream, only slice QPs vary (§3.8).
pub const INIT_QP: u8 = 26;

/// BT.709, computed from the standard's luma weights (§3.5).
const BT709_C1: u32 = 13933;
const BT709_C2: u32 = 46871;
const BT709_C3: u32 = 4732;
const BT709_C5: u32 = 35318;
const BT709_C6: u32 = 41615;
/// The top bit of B, G and R in a little-endian `0xAARRGGBB` word: 7, 15 and 23.
const BGRA_MSB: u32 = 7 << 16 | 15 << 8 | 23;

/// Mode decision compares prediction errors, and these say what the bits of a choice are worth
/// (§3.9). All are for QP 26 and grow with the quantiser step.
const INTER_FAVOUR: u32 = 256;
const INTRA_16X16_FAVOUR: u32 = 256;
/// For a 4x4 block's predicted intra mode, which takes one bit.
const SAME_MODE_FAVOUR: u32 = 16;
const VECTOR_WEIGHT: u32 = 64;
/// How hard a macroblock is to skip. At 0 the errors of a coarse picture stay for good, and even
/// here the last pixels of a small moving object (a pointer).
pub const SKIP_RELUCTANCE: u8 = 32;
/// Codes whatever differs. Only pictures that hardly change can pay for it.
pub const SKIP_RELUCTANCE_CALM: u8 = 255;

/// `cost * 2^((qp - 26) / 6)`, at most `max`.
fn at_qp(cost: u32, qp: u32, max: u32) -> u32 {
    // 64 * 2^(n / 6)
    const STEPS: [u32; 6] = [64, 72, 81, 91, 102, 114];
    let n = qp + 4;
    ((cost * STEPS[n as usize % 6] << n / 6) >> 11).min(max)
}

/// Twice the bits of a vector difference's Exp-Golomb code: 128 entries for whole pixels, then
/// 128 for quarters, the first of each word in its top byte.
const VECTOR_COSTS: [u32; 64] = {
    const fn cost(quarters: u32) -> u32 {
        2 * if quarters == 0 { 1 } else { 2 * (2 * quarters).ilog2() + 1 }
    }
    let mut table = [0; 64];
    let mut i = 0;
    while i < 256 {
        let quarters = if i < 128 { i * 4 } else { i - 128 };
        table[i as usize / 4] |= cost(quarters) << (24 - i % 4 * 8);
        i += 1;
    }
    table
};

/// A picture size the encoder takes, and its macroblock grid.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PicSize {
    width: u32,
    height: u32,
}

impl PicSize {
    /// 144x96 to 1920x1088, width a multiple of 4 and height a multiple of 2 (§3.1).
    pub fn new(width: u32, height: u32) -> Result<Self, VepuError> {
        if !(144..=1920).contains(&width) || !(96..=1088).contains(&height) {
            return Err(VepuError::BadPicture("size outside 144x96..1920x1088"));
        }
        if width % 4 != 0 || height % 2 != 0 {
            return Err(VepuError::BadPicture("width not a multiple of 4 or height of 2"));
        }
        Ok(Self { width, height })
    }
    pub const fn width(self) -> u32 {
        self.width
    }
    pub const fn height(self) -> u32 {
        self.height
    }
    pub const fn mb_w(self) -> u32 {
        self.width.div_ceil(16)
    }
    pub const fn mb_h(self) -> u32 {
        self.height.div_ceil(16)
    }
    pub const fn macroblocks(self) -> u32 {
        self.mb_w() * self.mb_h()
    }
    /// Columns and rows the macroblock grid reaches past the picture.
    pub const fn spare(self) -> (u32, u32) {
        (self.mb_w() * 16 - self.width, self.mb_h() * 16 - self.height)
    }
    pub const fn recon_luma_bytes(self) -> u32 {
        self.macroblocks() * 256
    }
    /// One reconstructed picture: luma, then chroma at half its size.
    pub const fn recon_bytes(self) -> u32 {
        self.recon_luma_bytes() / 2 * 3
    }
}

/// How the pre-processor reads the input picture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Input {
    pub luma: u32,
    /// The CbCr plane; for RGB the picture address again.
    pub chroma: u32,
    /// swreg61 `[13:0]`: pixels from one row to the next.
    pub row_length: u32,
    pub format: u8,
    /// The input bits of swreg105.
    pub swap: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Slice {
    Idr { idr_pic_id: u8 },
    P { frame_num: u16 },
}

/// Everything one picture's registers depend on. All addresses are 32-bit bus addresses.
#[derive(Clone, Copy, Debug)]
pub struct Job {
    pub size: PicSize,
    pub input: Input,
    pub slice: Slice,
    pub qp: u8,
    pub skip_reluctance: u8,
    /// Luma addresses; the chroma plane follows each luma plane.
    pub recon: u32,
    pub reference: u32,
    pub stream: u32,
    pub capacity: u32,
    pub nal_table: u32,
    pub scratch: u32,
    /// The output bits of swreg105.
    pub output_swap: u32,
}

impl Job {
    /// The words to write, indexed by register number. [`STATUS`] and [`START`] hold their start
    /// values; registers outside [`programmed`] and the penalty table stay 0 and unwritten.
    pub fn build(&self) -> Result<[u32; WORDS], VepuError> {
        let addresses = [self.input.luma, self.input.chroma, self.recon, self.reference, self.stream, self.nal_table, self.scratch];
        if addresses.iter().any(|a| *a == 0 || a % 8 != 0) {
            return Err(VepuError::BadPicture("buffer address missing or not 8-byte aligned"));
        }
        if self.capacity == 0 || self.capacity % 8 != 0 {
            return Err(VepuError::BadPicture("stream capacity not a multiple of 8"));
        }
        if self.input.row_length < self.size.width() || self.input.row_length > 0x3fff {
            return Err(VepuError::BadPicture("row length"));
        }
        if self.qp > 51 || self.input.format > 15 {
            return Err(VepuError::BadPicture("QP or format"));
        }
        let (mb_w, mb_h) = (self.size.mb_w(), self.size.mb_h());
        let (right, bottom) = self.size.spare();
        let luma = self.size.recon_luma_bytes();
        let qp = u32::from(self.qp);
        let (slice_type, frame_num, idr_pic_id) = match self.slice {
            Slice::Idr { idr_pic_id } => (1, 0, u32::from(idr_pic_id & 15)),
            Slice::P { frame_num } => (0, u32::from(frame_num), 0),
        };

        let mut r = [0u32; WORDS];
        // All four edges of an unused rectangle at one place past the picture: an all-zero one
        // could select macroblock (0, 0), whatever order the edges are in (§3.2).
        for n in RECTANGLES {
            r[n] = mb_w.max(mb_h) * 0x0101_0101;
        }
        r[INPUT_LUMA] = self.input.luma;
        r[INPUT_CB] = self.input.chroma;
        r[INPUT_CR] = self.input.chroma;
        r[STREAM_LIMIT] = self.capacity;
        r[AXI] = 0x0101_1000; // bursts of 16
        r[REF_LUMA] = self.reference;
        r[REF_CHROMA] = self.reference + luma;
        r[SLICE_CTRL] = 1 << 16; // no inter below 8x8; start codes (bit 15 clear), CAVLC, one slice
        r[SPILL] = u32::from(self.skip_reluctance) << 8 | (right / 4) << 4 | bottom;
        r[ROW_LENGTH] = self.input.row_length;
        r[RECON_LUMA] = self.recon;
        r[RECON_CHROMA] = self.recon + luma;
        r[FORMAT] = u32::from(self.input.format) << 4 | 1; // NAL sizes on
        r[FAVOURS] = at_qp(INTRA_16X16_FAVOUR, qp, 0xffff) << 16 | at_qp(INTER_FAVOUR, qp, 0xffff);
        r[PPS_FIELDS] = u32::from(INIT_QP) << 26 | idr_pic_id << 1;
        r[STREAM_BASE] = self.stream;
        r[NAL_TABLE] = self.nal_table;
        for n in SCRATCH_OUTPUTS {
            r[n] = self.scratch;
        }
        r[CSC_C2_C1] = BT709_C2 << 16 | BT709_C1;
        r[CSC_C5_C3] = BT709_C5 << 16 | BT709_C3;
        r[CSC_C6] = BT709_C6;
        r[RGB_MSB] = BGRA_MSB;
        let weight = at_qp(VECTOR_WEIGHT, qp, 0x3ff);
        r[VECTOR_WEIGHTS] = weight << 21 | weight << 11 | weight << 1;
        r[SLICE_QP] = qp << 26 | qp << 20 | qp << 14; // slice, maximum, minimum
        r[BYTE_SWAP] = self.input.swap | self.output_swap;
        r[FRAME_NUM] = at_qp(SAME_MODE_FAVOUR, qp, 0xff) << 16 | frame_num;
        r[PENALTY_TABLE].copy_from_slice(&VECTOR_COSTS);
        r[STATUS] = STATUS_AT_START;
        r[START] = mb_h << 20 | mb_w << 8 | slice_type << 6 | START_H264 | START_ENABLE;
        Ok(r)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(width: u32, height: u32, slice: Slice) -> Job {
        Job {
            size: PicSize::new(width, height).unwrap(),
            input: Input { luma: 0x1000_0000, chroma: 0x1000_0000, row_length: width, format: FORMAT_RGB32, swap: SWAP_IN_32 },
            slice, qp: 26, skip_reluctance: SKIP_RELUCTANCE, recon: 0x2000_0000, reference: 0x2100_0000, stream: 0x3000_0000, capacity: 4 << 20,
            nal_table: 0x3100_0000, scratch: 0x3200_0000, output_swap: SWAP_OUT_ALL,
        }
    }

    #[test]
    fn words_match_the_cards_worked_values() {
        for (w, park, idr, p) in [(1696, 0x6a6a_6a6a, 0x0440_6a71, 0x0440_6a31), (1920, 0x7878_7878, 0x0440_7871, 0x0440_7831)] {
            let r = job(w, 1080, Slice::Idr { idr_pic_id: 1 }).build().unwrap();
            assert_eq!((r[46], r[82], r[83]), (park, park, park));
            assert_eq!((r[60], r[61], r[103]), (0x2008, w, idr));
            assert_eq!((r[100], r[76], r[106]), (0x69a6_8000, 0x6800_0002, 0x0010_0000));
            assert_eq!((r[74], r[105], r[98], r[59], r[54]), (0x71, 0x3c00_0000, 0x0007_0f17, 0x0001_0000, 0x0101_1000));
            assert_eq!((r[95], r[96], r[97], r[109]), (0xb717_366d, 0x89f6_127c, 0xa28f, 0x1400));
            let r = job(w, 1080, Slice::P { frame_num: 0x5a5a }).build().unwrap();
            assert_eq!((r[103], r[106], r[76]), (p, 0x0010_5a5a, 0x6800_0000));
            assert_eq!((r[75], r[99], r[120], r[151], r[152], r[183]), (0x0100_0100, 0x0802_0080, 0x020e_1212, 0x2626_2626, 0x0206_0a0a, 0x1e1e_1e1e));
        }
        let r = job(1696, 1080, Slice::Idr { idr_pic_id: 0 }).build().unwrap();
        assert_eq!((r[48], r[49], r[50]), (0x1000_0000, 0x1000_0000, 0x1000_0000));
        assert_eq!((r[63], r[64]), (0x2000_0000, 0x2000_0000 + 1_845_248));
        assert_eq!((r[56], r[57]), (0x2100_0000, 0x2100_0000 + 1_845_248));
        assert_eq!((r[77], r[78], r[79], r[80], r[81], r[53]), (0x3000_0000, 0x3100_0000, 0x3200_0000, 0x3200_0000, 0x3200_0000, 4 << 20));
        assert!(r[..44].iter().all(|w| *w == 0), "the JPEG tables");
        let listed: Vec<usize> = programmed().collect();
        for n in (0..PENALTY_TABLE.start).filter(|n| r[*n] != 0) {
            assert!(listed.contains(&n) || n == START || n == STATUS, "swreg{n} is set but not programmed");
        }
        assert!(!listed.iter().any(|n| matches!(n, 0..=43 | 84..=93 | 101 | 103 | 109..)));
        // 1708 px: one partial macroblock at the right, padded rows.
        let mut padded = job(1708, 1080, Slice::Idr { idr_pic_id: 0 });
        padded.input.row_length = 6848 / 4;
        let r = padded.build().unwrap();
        assert_eq!((r[60], r[61]), (0x2000 | ((107 * 16 - 1708) / 4) << 4 | 8, 1712));
        assert_eq!(Job { skip_reluctance: SKIP_RELUCTANCE_CALM, ..padded }.build().unwrap()[60], 0xff18);
    }

    #[test]
    fn mode_costs_double_every_six_qp_within_their_fields() {
        assert_eq!([14, 20, 26, 32, 38].map(|qp| at_qp(256, qp, 0xffff)), [64, 128, 256, 512, 1024]);
        for qp in 0..=51 {
            let exact = 256.0 * 2f64.powf((f64::from(qp) - 26.0) / 6.0);
            assert!((f64::from(at_qp(256, qp, 0xffff)) - exact).abs() <= 1.0 + exact / 64.0, "{qp}");
        }
        let r = Job { qp: 51, ..job(1696, 1080, Slice::P { frame_num: 0xffff }) }.build().unwrap();
        assert_eq!((r[106], r[99]), (0x00ff_ffff, 0x7fff_fffe));
    }

    #[test]
    fn sizes_and_addresses_out_of_range_are_refused() {
        for (w, h) in [(140, 96), (144, 94), (1924, 1080), (1920, 1090), (1366, 768), (1364, 767), (0, 0)] {
            assert!(PicSize::new(w, h).is_err(), "{w}x{h}");
        }
        assert!(PicSize::new(144, 96).is_ok() && PicSize::new(1920, 1088).is_ok());
        let good = job(1696, 1080, Slice::P { frame_num: 1 });
        for bad in [
            Job { recon: 0, ..good }, Job { stream: 0x3000_0004, ..good }, Job { capacity: 4 << 20 | 4, ..good }, Job { qp: 52, ..good },
            Job { input: Input { row_length: 1692, ..good.input }, ..good }, Job { input: Input { row_length: 0x4000, ..good.input }, ..good },
        ] {
            assert!(bad.build().is_err(), "{bad:?}");
        }
    }
}
