//! Register addresses and fields, from `rk3566.rk3566-vepu540`.

pub const fn bit(n: u32) -> u32 {
    1 << n
}

// Power management unit: PD_RKVENC is bit 3 of the power state and gate, bit 7 of the bus idle
// request, acknowledge and state.
pub const PMU_BUS_IDLE_REQUEST: u32 = 0xfdd9_0050;
pub const PMU_BUS_IDLE_ACK: u32 = 0xfdd9_0060;
pub const PMU_BUS_IDLE_STATE: u32 = 0xfdd9_0068;
pub const PMU_POWER_STATE: u32 = 0xfdd9_0098;
pub const PMU_POWER_GATE: u32 = 0xfdd9_00a0;
pub const PD_OFF: u32 = bit(3);
pub const PD_BUS_IDLE: u32 = bit(7);
/// Write-masked words: the high half selects the bits that change.
pub const POWER_ON: u32 = PD_OFF << 16;
pub const POWER_OFF: u32 = PD_OFF << 16 | PD_OFF;
pub const BUS_IDLE_REQUEST: u32 = PD_BUS_IDLE << 16 | PD_BUS_IDLE;
pub const BUS_IDLE_RELEASE: u32 = PD_BUS_IDLE << 16;

// Clock and reset unit. A gate bit of 1 stops a clock, a reset bit of 1 holds the block.
pub const CRU_GPLL0: u32 = 0xfdd2_0040;
pub const CRU_GPLL1: u32 = 0xfdd2_0044;
pub const CRU_SELECT_BUS: u32 = 0xfdd2_01b0;
pub const CRU_SELECT_CORE: u32 = 0xfdd2_01b4;
pub const CRU_GATE: u32 = 0xfdd2_0360;
pub const CRU_RESET: u32 = 0xfdd2_044c;
pub const CRU_AUTO_SWITCH: u32 = 0xfdd2_052c;
/// Parent, interconnect and encoder clocks.
pub const GATES: u32 = 0x01db;
pub const GATES_OPEN: u32 = GATES << 16;
pub const RESET_ENCODER: u32 = 0x0038;
/// The resets of the interconnect, which are never asserted here.
pub const RESET_INTERCONNECT: u32 = bit(0) | bit(1);
pub const RESET_ASSERT: u32 = RESET_ENCODER << 16 | RESET_ENCODER;
pub const RESET_RELEASE: u32 = RESET_ENCODER << 16;
/// The GPLL's two words at 24 MHz x 99 / 2, the only setting whose rate is known.
pub const GPLL_1188_MHZ: [u32; 2] = [0x2063, 0x1441];

/// The encoder's page. Every offset below is from here.
pub const ENCODER: u32 = 0xfdf4_0000;
/// On bus AXI0, which carries everything but the source picture.
pub const MMU0: u32 = 0xfdf4_0f00;
/// On bus AXI1, which carries the source picture.
pub const MMU1: u32 = 0xfdf4_0f40;

pub const VERSION: u32 = 0x000;
pub const START: u32 = 0x004;
pub const CLEAR: u32 = 0x008;
pub const INT_ENABLE: u32 = 0x010;
pub const INT_MASK: u32 = 0x014;
pub const INT_CLEAR: u32 = 0x018;
pub const INT_STATUS: u32 = 0x01c;
pub const SIZE: u32 = 0x030;
pub const PICTURE: u32 = 0x034;
pub const BYTE_ORDER: u32 = 0x03c;
pub const BUS_CHECKS: u32 = 0x040;
pub const SOURCE_FORMAT: u32 = 0x044;
pub const RGB_TO_Y: u32 = 0x048;
pub const RGB_TO_U: u32 = 0x04c;
pub const RGB_TO_V: u32 = 0x050;
pub const RGB_OFFSETS: u32 = 0x054;
pub const SOURCE_PROCESSING: u32 = 0x058;
/// Slices across lines, for H.264 only.
pub const SLICE_LINES: u32 = 0x05c;
pub const QP_LIMITS: u32 = 0x0cc;
pub const SOURCE_STRIDES: u32 = 0x114;
pub const SOURCE_LUMA: u32 = 0x118;
pub const SOURCE_CHROMA: u32 = 0x11c;
pub const WRITE_HEADER: u32 = 0x128;
pub const WRITE_BODY: u32 = 0x12c;
pub const READ_HEADER: u32 = 0x130;
pub const READ_BODY: u32 = 0x134;
pub const WRITE_SMALL: u32 = 0x140;
pub const READ_SMALL: u32 = 0x144;
/// The stream buffer's end, which the manual calls its top.
pub const STREAM_END: u32 = 0x14c;
/// The stream buffer's start, which the manual calls its bottom.
pub const STREAM_START: u32 = 0x150;
pub const STREAM_READ: u32 = 0x154;
pub const STREAM_WRITE: u32 = 0x158;
pub const SLICE_SPLIT: u32 = 0x15c;
pub const MOTION_RANGE: u32 = 0x164;
pub const MOTION_PREDICTORS: u32 = 0x168;
pub const MOTION_CACHE: u32 = 0x16c;
/// Colour inversion of the overlay. No address, though all its bits can be written.
pub const OVERLAY_INVERSION: u32 = 0x178;
/// Variance thresholds that select the intra cost function.
pub const INTRA_THRESHOLDS: u32 = 0x194;
pub const MODES: u32 = 0x198;
pub const NAL: u32 = 0x19c;
pub const SPS_VALUES: u32 = 0x1a0;
pub const PPS_VALUES: u32 = 0x1a4;
pub const SLICE0: u32 = 0x1a8;
pub const SLICE1: u32 = 0x1ac;
pub const SLICE2: u32 = 0x1b0;
pub const STREAM_LENGTH: u32 = 0x210;
/// The low 32 bits of the picture's sum of squared errors.
pub const SSE_LOW: u32 = 0x214;
/// The QP sum, and above it the high 8 bits of the sum of squared errors.
pub const QP_SUM: u32 = 0x218;
pub const WORKING: u32 = 0x228;
pub const STREAM_POSITION: u32 = 0x234;
pub const BUS_STATE: u32 = 0x238;
pub const SLICES: u32 = 0x23c;
pub const INTRA_16X16: u32 = 0x258;
pub const INTRA_8X8: u32 = 0x25c;
pub const INTRA_4X4: u32 = 0x260;
pub const QP_BLOCKS: u32 = 0x264;
/// The source's own complexity, a mean absolute difference (MADI).
pub const SOURCE_COMPLEXITY: u32 = 0x33c;
pub const MACROBLOCKS: u32 = 0x340;
pub const LAYER2_ADDRESS: u32 = 0x3f0;
pub const LAYER2_WRITE: u32 = 0x3f4;
pub const LAYER2_READ: u32 = 0x3f8;
pub const TIMEOUT: u32 = 0x85c;
pub const WORKING_PARTS: u32 = 0x860;

pub const VERSION_VEPU540: u32 = 0x5060_0311;
pub const START_ONE_PICTURE: u32 = 0x100;
pub const CLEAR_SAFE: u32 = bit(0);

pub const INT_PICTURE_DONE: u32 = bit(0);
pub const INT_CLEAR_DONE: u32 = bit(2);
pub const INT_STREAM_FULL: u32 = bit(4);
pub const INT_WRITE_RESPONSES: u32 = bit(5);
pub const INT_BUS_ERRORS: u32 = bit(6) | bit(7);
pub const INT_WATCHDOG: u32 = bit(8);
/// Every cause but a finished link table node and a finished slice.
pub const INT_CAUSES: u32 = 0x1f5;
pub const INT_ALL: u32 = 0x1ff;

/// The working state and a running safe clear in [`WORKING`].
pub const WORKING_MASK: u32 = 0x7;
/// Open overflow, write and read errors in [`BUS_STATE`].
pub const BUS_ERRORS: u32 = 0x7fff_ff00;
pub const STREAM_LENGTH_MASK: u32 = 0x07ff_ffff;
pub const QP_SUM_MASK: u32 = 0x003f_ffff;
pub const SSE_HIGH_SHIFT: u32 = 24;
pub const SLICES_MASK: u32 = 0x3f;
pub const INTRA_16X16_MASK: u32 = 0xffff;
pub const INTRA_8X8_MASK: u32 = 0x3_ffff;
pub const INTRA_4X4_MASK: u32 = 0xf_ffff;
pub const MACROBLOCKS_MASK: u32 = 0x0001_ffff;

/// H.264 with a start code.
pub const PICTURE_H264: u32 = bit(4);
/// In [`PICTURE`]: another picture will refer to this one.
pub const PICTURE_REFERENCED: u32 = bit(2);
/// The write response checks of the reconstruction, the down-sampled picture and the stream.
pub const CHECK_RESPONSES: u32 = bit(22) | bit(19) | bit(18);
/// In [`SLICE_LINES`].
pub const SLICE_ACROSS_LINES: u32 = bit(31);
/// No clipping of the source.
pub const SOURCE_UNCLIPPED: u32 = bit(6);
pub const SWAP_STREAM_SHIFT: u32 = 12;
pub const SWAP_SOURCE_SHIFT: u32 = 4;
/// BT.601 limited range in signed 1/256 steps. Provisional, as in the specification.
pub const RGB_WEIGHTS: [(u32, u32); 4] =
    [(RGB_TO_Y, 0x0109_0219), (RGB_TO_U, 0x076b_6c70), (RGB_TO_V, 0x01c3_45ee), (RGB_OFFSETS, 0x0010_8080)];
/// The smallest legal refined range. An IDR searches nothing.
pub const MOTION_RANGE_IDR: u32 = 0x2300;
/// Also the register's value after a reset.
pub const MOTION_PREDICTORS_RESET: u32 = 0x0009_0505;
/// Cache map 1, for pictures up to 3072 pixels wide.
pub const MOTION_CACHE_MAP: u32 = 1 << 16;
/// The CAVLC limit, and off: inter 16x16 and 8x8 with the 8x8 transform, and intra 8x8.
pub const MODES_BASELINE: u32 = 0x948;
/// In [`MODES`], switches intra 4x4 off.
pub const MODES_NO_INTRA_4X4: u32 = bit(12);
pub const MODES_MORE_CHROMA: u32 = bit(4);
pub const MODES_SAD_FOR_SATD: u32 = bit(31);
/// In [`SLICE2`], disable_deblocking_filter_idc 1.
pub const SLICE_NO_DEBLOCKING: u32 = 1 << 11;
/// An IDR slice of the highest reference priority.
pub const NAL_IDR: u32 = 5 << 2 | 3;
pub const SLICE_I: u32 = 2;

/// A [`SLICE_SPLIT`] that starts a slice at every row of macroblocks. The manual wants the limit on the slices, which
/// has 10 bits, to be larger than the number of rows.
pub const fn split_rows(macroblocks_wide: u32, rows: u32) -> u32 {
    const SPLIT: u32 = bit(0);
    const BY_MACROBLOCKS: u32 = bit(1);
    (macroblocks_wide - 1) << 16 | (rows + 1) << 3 | BY_MACROBLOCKS | SPLIT
}

/// The documented registers of a picture's setup that an IDR leaves at 0, first and last word of each range. The
/// gaps between them are the words of `Job::registers`, and offsets that no manual names.
pub const UNUSED: [(u32, u32); 12] = [
    // Timeouts.
    (0x038, 0x038),
    // Source processing, slices across lines, the tile position, chroma weights of the mode decision.
    (SOURCE_PROCESSING, 0x0c4),
    // Rate control, ROI limits and the offset into the source.
    (0x0c8, 0x0c8), (0x0d0, 0x110),
    // Addresses: the third source plane and ROI, co-located motion, motion information.
    (0x120, 0x124), (0x138, 0x13c), (0x148, 0x148),
    // Slice splitting, HEVC's long-term references, and the overlay's inversion.
    (SLICE_SPLIT, 0x160), (0x170, OVERLAY_INVERSION),
    // Thresholds of the intra cost function.
    (INTRA_THRESHOLDS, INTRA_THRESHOLDS),
    // Reference marking.
    (0x1b4, 0x1b8),
    // The overlay, and more reference marking in between.
    (0x1c0, 0x20c),
];
/// The setup registers, first and last word, which a reset leaves at 0 but for [`MOTION_PREDICTORS`].
pub const SETUP: (u32, u32) = (0x004, 0x20c);

/// Layer 2, first and last word of each range that the driver writes: the values come from `Profile::layer2`.
pub const LAYER2_RANGES: [(u32, u32); 2] = [(0x004, 0x30c), (LAYER2_CLOCK, LAYER2_CLOCK)];
/// The words that are read back after that: the ends, costs, the quantiser's rounding, and words in between. Not
/// [`LAYER2_CLOCK`], as its reset value may hold bits that are not for writing.
pub const LAYER2_CHECKED: [u32; 7] = [0x004, 0x024, 0x030, 0x06c, 0x140, LAYER2_PROBE, 0x30c];
/// The clock gating of the H.264 mode decision. It keeps its reset value.
pub const LAYER2_CLOCK: u32 = 0x400;
/// From here on the manuals name only [`LAYER2_CLOCK`].
pub const LAYER2_UNNAMED: u32 = 0x310;
/// The last word that [`crate::Layer2Scan`] reads.
pub const LAYER2_LAST: u32 = 0x4fc;
/// The mode decision weights of QP 0 to 51.
pub const LAYER2_WEIGHT_FIRST: u32 = 0x140;
pub const LAYER2_WEIGHT_LAST: u32 = LAYER2_WEIGHT_FIRST + 4 * 51;
/// The mode decision weight at QP 26, which the identity gate writes and reads back.
pub const LAYER2_PROBE: u32 = 0x1a8;
pub const LAYER2_PROBE_VALUE: u32 = 0x00a5_5a3c;

/// Every word of some ranges, each given by its first and last word.
pub fn words(ranges: &[(u32, u32)]) -> impl Iterator<Item = u32> + '_ {
    ranges.iter().flat_map(|&(first, last)| (first..=last).step_by(4))
}

// One MMU, from its base.
pub const MMU_TABLE: u32 = 0x00;
pub const MMU_STATUS: u32 = 0x04;
pub const MMU_COMMAND: u32 = 0x08;
pub const MMU_FAULT_ADDRESS: u32 = 0x0c;
pub const MMU_INT_MASK: u32 = 0x1c;
pub const MMU_PAGING: u32 = bit(0);
pub const MMU_FAULT: u32 = bit(1);
pub const MMU_STALLED: u32 = bit(2);
pub const MMU_CMD_PAGING_OFF: u32 = 1;
pub const MMU_CMD_STALL: u32 = 2;
pub const MMU_CMD_END_STALL: u32 = 3;
pub const MMU_CMD_RESET: u32 = 6;
