#![forbid(unsafe_code)]

//! H.264 Context-Adaptive Variable-Length Coding (CAVLC) residual decoder & canonical tables
//! (ITU-T H.264 9.2, Tables 9-4, 9-5, 9-7, 9-8, 9-9, 9-10).
//!
//! Tables are `pub(crate)` so `h264_enc::cavlc_write` reuses the exact same bit patterns.

use crate::bitstream::BitReader;
use crate::CodecError;

/// Standard 4x4 zig-zag scan order mapping scan index -> 4x4 raster index (y*4 + x).
pub const ZIGZAG_4X4: [usize; 16] = [
    0, 1, 4, 8, 5, 2, 3, 6, 9, 12, 13, 10, 7, 11, 14, 15,
];

/// Table 9-4: `coded_block_pattern` (`me(v)`) mapping for Intra_4x4 macroblocks (48 entries).
pub const CBP_INTRA_4X4: [u8; 48] = [
    47, 31, 15, 0, 23, 27, 29, 30, 7, 11, 13, 14, 39, 43, 45, 46,
    16, 3, 5, 10, 12, 19, 21, 26, 28, 35, 37, 42, 44, 1, 2, 4,
    8, 17, 18, 20, 24, 6, 9, 22, 25, 32, 33, 34, 36, 40, 38, 41,
];

/// Table 9-4: `coded_block_pattern` (`me(v)`) mapping for Inter macroblocks (48 entries).
pub const CBP_INTER: [u8; 48] = [
    0, 16, 1, 2, 4, 8, 32, 3, 5, 10, 12, 15, 47, 7, 11, 13,
    14, 6, 9, 31, 35, 37, 42, 44, 33, 34, 36, 40, 39, 43, 45, 46,
    17, 18, 20, 24, 19, 21, 26, 28, 23, 27, 29, 30, 22, 25, 38, 41,
];

pub fn decode_cbp_me(br: &mut BitReader<'_>, is_intra: bool) -> Result<u8, CodecError> {
    let code = br.read_ue()? as usize;
    let table = if is_intra { &CBP_INTRA_4X4 } else { &CBP_INTER };
    table
        .get(code)
        .copied()
        .ok_or(CodecError::InvalidSyntax("coded_block_pattern code_num >= 48"))
}

/// Entry `(code, bit_len)` for a VLC code word (`bit_len == 0` means invalid/unused combination).
pub(crate) type Vlc = (u16, u8);

/// Table 9-5: `coeff_token` for `0 <= nC < 2`, indexed `[total_coeff][trailing_ones]`.
pub(crate) const COEFF_TOKEN_0_2: [[Vlc; 4]; 17] = [
    [(1, 1), (0, 0), (0, 0), (0, 0)],       // tc = 0
    [(5, 6), (1, 2), (0, 0), (0, 0)],       // tc = 1
    [(7, 8), (4, 6), (1, 3), (0, 0)],       // tc = 2
    [(7, 9), (6, 8), (5, 7), (3, 5)],       // tc = 3
    [(7, 10), (6, 9), (5, 8), (3, 6)],      // tc = 4
    [(7, 11), (6, 10), (5, 9), (4, 7)],     // tc = 5
    [(15, 13), (6, 11), (5, 10), (4, 8)],   // tc = 6
    [(11, 13), (14, 13), (5, 11), (4, 9)],  // tc = 7
    [(8, 13), (10, 13), (13, 13), (4, 10)], // tc = 8
    [(15, 14), (14, 14), (9, 13), (4, 11)], // tc = 9
    [(11, 14), (10, 14), (13, 14), (12, 13)], // tc = 10
    [(15, 15), (14, 15), (9, 14), (12, 14)], // tc = 11
    [(11, 15), (10, 15), (13, 15), (8, 14)], // tc = 12
    [(15, 16), (1, 15), (9, 15), (12, 15)], // tc = 13
    [(11, 16), (14, 16), (13, 16), (8, 15)], // tc = 14
    [(7, 16), (10, 16), (9, 16), (12, 16)], // tc = 15
    [(4, 16), (6, 16), (5, 16), (8, 16)],   // tc = 16
];

/// Table 9-5: `coeff_token` for `2 <= nC < 4`, indexed `[total_coeff][trailing_ones]`.
pub(crate) const COEFF_TOKEN_2_4: [[Vlc; 4]; 17] = [
    [(3, 2), (0, 0), (0, 0), (0, 0)],         // tc = 0
    [(11, 6), (2, 2), (0, 0), (0, 0)],        // tc = 1
    [(7, 6), (7, 5), (3, 3), (0, 0)],         // tc = 2
    [(7, 7), (10, 6), (9, 6), (5, 4)],        // tc = 3
    [(7, 8), (6, 6), (5, 6), (4, 4)],         // tc = 4
    [(4, 8), (6, 7), (5, 7), (6, 5)],         // tc = 5
    [(7, 9), (6, 8), (5, 8), (8, 6)],         // tc = 6
    [(15, 11), (6, 9), (5, 9), (4, 6)],       // tc = 7
    [(11, 11), (14, 11), (13, 11), (4, 7)],   // tc = 8
    [(15, 12), (10, 11), (9, 11), (4, 9)],    // tc = 9
    [(11, 12), (14, 12), (13, 12), (12, 11)], // tc = 10
    [(8, 12), (10, 12), (9, 12), (8, 11)],    // tc = 11
    [(15, 13), (14, 13), (13, 13), (12, 12)], // tc = 12
    [(11, 13), (10, 13), (9, 13), (12, 13)],  // tc = 13
    [(15, 14), (14, 14), (13, 14), (8, 13)],  // tc = 14
    [(11, 14), (10, 14), (9, 14), (12, 14)],  // tc = 15
    [(7, 14), (6, 14), (5, 14), (8, 14)],     // tc = 16
];

/// Table 9-5: `coeff_token` for `4 <= nC < 8`, indexed `[total_coeff][trailing_ones]`.
pub(crate) const COEFF_TOKEN_4_8: [[Vlc; 4]; 17] = [
    [(15, 4), (0, 0), (0, 0), (0, 0)],        // tc = 0
    [(15, 6), (14, 4), (0, 0), (0, 0)],       // tc = 1
    [(11, 6), (15, 5), (13, 4), (0, 0)],      // tc = 2
    [(8, 6), (12, 5), (14, 5), (12, 4)],      // tc = 3
    [(15, 7), (10, 5), (11, 5), (11, 4)],     // tc = 4
    [(11, 7), (8, 5), (9, 5), (10, 4)],       // tc = 5
    [(9, 7), (14, 6), (13, 6), (9, 4)],       // tc = 6
    [(8, 7), (10, 6), (9, 6), (8, 4)],        // tc = 7
    [(15, 8), (14, 7), (13, 7), (13, 5)],     // tc = 8
    [(11, 8), (14, 8), (10, 7), (12, 6)],     // tc = 9
    [(15, 9), (10, 8), (13, 8), (12, 7)],     // tc = 10
    [(11, 9), (14, 9), (9, 8), (12, 8)],      // tc = 11
    [(8, 9), (10, 9), (13, 9), (8, 8)],       // tc = 12
    [(13, 10), (7, 9), (9, 9), (12, 9)],      // tc = 13
    [(9, 10), (12, 10), (11, 10), (10, 10)],  // tc = 14
    [(5, 10), (8, 10), (7, 10), (6, 10)],     // tc = 15
    [(1, 10), (4, 10), (3, 10), (2, 10)],     // tc = 16
];

/// Table 9-5: `coeff_token` for `nC == -1` (ChromaDC 2x2), indexed `[total_coeff][trailing_ones]`.
pub(crate) const COEFF_TOKEN_CHROMA_DC: [[Vlc; 4]; 5] = [
    [(1, 2), (0, 0), (0, 0), (0, 0)],
    [(7, 6), (1, 1), (0, 0), (0, 0)],
    [(4, 6), (6, 6), (1, 3), (0, 0)],
    [(3, 6), (3, 7), (2, 7), (5, 6)],
    [(2, 6), (3, 8), (2, 8), (0, 7)],
];

/// Table 9-9: `total_zeros` for ChromaDC (`max_num_coeff == 4`), indexed `[total_coeff - 1][total_zeros]`.
pub(crate) const TOTAL_ZEROS_CHROMA_DC: [[Vlc; 4]; 3] = [
    [(1, 1), (1, 2), (1, 3), (0, 3)], // tc = 1 (zeros 0..=3)
    [(1, 1), (1, 2), (0, 2), (0, 0)], // tc = 2 (zeros 0..=2)
    [(1, 1), (0, 1), (0, 0), (0, 0)], // tc = 3 (zeros 0..=1)
];

/// Tables 9-7 & 9-8: `total_zeros` for 4x4 blocks (`max_num_coeff == 15 or 16`),
/// indexed `[total_coeff - 1][total_zeros]`.
pub(crate) const TOTAL_ZEROS_4X4: [[Vlc; 16]; 15] = [
    // tc = 1 (zeros 0..=15)
    [(1,1),(3,3),(2,3),(3,4),(2,4),(3,5),(2,5),(3,6),(2,6),(3,7),(2,7),(3,8),(2,8),(3,9),(2,9),(1,9)],
    // tc = 2 (zeros 0..=14)
    [(7,3),(6,3),(5,3),(4,3),(3,3),(5,4),(4,4),(3,4),(2,4),(3,5),(2,5),(3,6),(2,6),(1,6),(0,6),(0,0)],
    // tc = 3 (zeros 0..=13)
    [(5,4),(7,3),(6,3),(5,3),(4,4),(3,4),(4,3),(3,3),(2,4),(3,5),(2,5),(1,6),(1,5),(0,6),(0,0),(0,0)],
    // tc = 4 (zeros 0..=12)
    [(3,5),(7,3),(5,4),(4,4),(6,3),(5,3),(4,3),(3,4),(3,3),(2,4),(2,5),(1,5),(0,5),(0,0),(0,0),(0,0)],
    // tc = 5 (zeros 0..=11)
    [(5,4),(4,4),(3,4),(7,3),(6,3),(5,3),(4,3),(3,3),(2,4),(1,5),(1,4),(0,5),(0,0),(0,0),(0,0),(0,0)],
    // tc = 6 (zeros 0..=10)
    [(1,6),(1,5),(7,3),(6,3),(5,3),(4,3),(3,3),(2,3),(1,4),(1,3),(0,6),(0,0),(0,0),(0,0),(0,0),(0,0)],
    // tc = 7 (zeros 0..=9)
    [(1,6),(1,5),(5,3),(4,3),(3,3),(3,2),(2,3),(1,4),(1,3),(0,6),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0)],
    // tc = 8 (zeros 0..=8)
    [(1,6),(1,4),(1,5),(3,3),(3,2),(2,2),(2,3),(1,3),(0,6),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0)],
    // tc = 9 (zeros 0..=7)
    [(1,6),(0,6),(1,4),(3,2),(2,2),(1,3),(1,2),(1,5),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0)],
    // tc = 10 (zeros 0..=6)
    [(1,5),(0,5),(1,3),(3,2),(2,2),(1,2),(1,4),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0)],
    // tc = 11 (zeros 0..=5)
    [(0,4),(1,4),(1,3),(2,3),(1,1),(3,3),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0)],
    // tc = 12 (zeros 0..=4)
    [(0,4),(1,4),(1,2),(1,1),(1,3),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0)],
    // tc = 13 (zeros 0..=3)
    [(0,3),(1,3),(1,1),(1,2),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0)],
    // tc = 14 (zeros 0..=2)
    [(0,2),(1,2),(1,1),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0)],
    // tc = 15 (zeros 0..=1)
    [(0,1),(1,1),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0)],
];

/// Table 9-10: `run_before`, indexed `[zeros_left_idx (0..=6 for 1..=6, >=7)][run_before (0..=14)]`.
pub(crate) const RUN_BEFORE: [[Vlc; 15]; 7] = [
    // zerosLeft == 1
    [(1,1),(0,1),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0)],
    // zerosLeft == 2
    [(1,1),(1,2),(0,2),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0)],
    // zerosLeft == 3
    [(3,2),(2,2),(1,2),(0,2),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0)],
    // zerosLeft == 4
    [(3,2),(2,2),(1,2),(1,3),(0,3),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0)],
    // zerosLeft == 5
    [(3,2),(2,2),(3,3),(2,3),(1,3),(0,3),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0)],
    // zerosLeft == 6
    [(3,2),(0,3),(1,3),(3,3),(2,3),(5,3),(4,3),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0)],
    // zerosLeft >= 7
    [(7,3),(6,3),(5,3),(4,3),(3,3),(2,3),(1,3),(1,4),(1,5),(1,6),(1,7),(1,8),(1,9),(1,10),(1,11)],
];

fn match_vlc_2d<const R: usize, const C: usize>(
    br: &mut BitReader<'_>,
    table: &[[Vlc; C]; R],
) -> Result<(usize, usize), CodecError> {
    let mut code = 0u16;
    for len in 1..=16u8 {
        code = (code << 1) | u16::from(br.read_bit()?);
        for (r, row) in table.iter().enumerate() {
            for (c, &(vc, vl)) in row.iter().enumerate() {
                if vl == len && vc == code {
                    return Ok((r, c));
                }
            }
        }
    }
    Err(CodecError::InvalidSyntax("invalid CAVLC coeff_token VLC"))
}

fn match_vlc_1d(br: &mut BitReader<'_>, row: &[Vlc]) -> Result<usize, CodecError> {
    let mut code = 0u16;
    let max_len = row.iter().map(|&(_, l)| l).max().unwrap_or(0);
    for len in 1..=max_len {
        code = (code << 1) | u16::from(br.read_bit()?);
        for (idx, &(vc, vl)) in row.iter().enumerate() {
            if vl == len && vc == code {
                return Ok(idx);
            }
        }
    }
    Err(CodecError::InvalidSyntax("invalid CAVLC VLC symbol"))
}

fn decode_coeff_token(br: &mut BitReader<'_>, n_c: i8) -> Result<(usize, usize), CodecError> {
    if n_c == -1 {
        match_vlc_2d(br, &COEFF_TOKEN_CHROMA_DC)
    } else if n_c < 2 {
        match_vlc_2d(br, &COEFF_TOKEN_0_2)
    } else if n_c < 4 {
        match_vlc_2d(br, &COEFF_TOKEN_2_4)
    } else if n_c < 8 {
        match_vlc_2d(br, &COEFF_TOKEN_4_8)
    } else {
        // Fixed-length 6-bit code for nC >= 8 (Table 9-5).
        let bits = br.read_bits(6)? as usize;
        let t1 = bits & 3;
        let tc_m1 = bits >> 2;
        if tc_m1 == 0 && t1 == 3 {
            Ok((0, 0))
        } else {
            let tc = tc_m1 + 1;
            if t1 > tc.min(3) {
                return Err(CodecError::InvalidSyntax("FLC coeff_token trailing_ones > tc"));
            }
            Ok((tc, t1))
        }
    }
}

/// Spec 9.2 CAVLC residual decoder for one 4x4 (or 2x2 chroma DC) block.
/// Writes coefficients in scan order into `out_coeffs[0..max_num_coeff]` and returns `total_coeffs`.
pub fn decode_cavlc_block(
    br: &mut BitReader<'_>,
    max_num_coeff: usize,
    n_c: i8, // -1 for 2x2 chroma DC, 0..=16 neighbor non-zero average
    out_coeffs: &mut [i32; 16],
) -> Result<u8, CodecError> {
    out_coeffs.fill(0);
    if max_num_coeff == 0 || max_num_coeff > 16 {
        return Err(CodecError::InvalidSyntax("invalid max_num_coeff"));
    }

    let (total_coeff, trailing_ones) = decode_coeff_token(br, n_c)?;
    if total_coeff > max_num_coeff || trailing_ones > 3 || trailing_ones > total_coeff {
        return Err(CodecError::InvalidSyntax("CAVLC total_coeff out of range"));
    }
    if total_coeff == 0 {
        return Ok(0);
    }

    let mut levels = [0i32; 16];
    for lvl in levels.iter_mut().take(trailing_ones) {
        let sign = br.read_bit()?;
        *lvl = if sign == 0 { 1 } else { -1 };
    }

    let mut suffix_length: u32 = if total_coeff > 10 && trailing_ones < 3 {
        1
    } else {
        0
    };

    for i in trailing_ones..total_coeff {
        let mut level_prefix = 0u32;
        while br.read_bit()? == 0 {
            level_prefix += 1;
            if level_prefix > 31 {
                return Err(CodecError::InvalidSyntax("CAVLC level_prefix overflow"));
            }
        }
        let level_suffix_size = if level_prefix == 14 && suffix_length == 0 {
            4u32
        } else if level_prefix >= 15 {
            level_prefix - 3
        } else {
            suffix_length
        };
        if level_suffix_size > 28 {
            return Err(CodecError::InvalidSyntax("CAVLC level_suffix_size overflow"));
        }
        let level_suffix = if level_suffix_size > 0 {
            br.read_bits(level_suffix_size as u8)?
        } else {
            0
        };
        let mut level_code: u32 =
            (level_prefix.min(15) << suffix_length).saturating_add(level_suffix);
        if level_prefix >= 15 && suffix_length == 0 {
            level_code = level_code.saturating_add(15);
        }
        if level_prefix >= 16 {
            level_code = level_code.saturating_add((1u32 << (level_prefix - 3)).saturating_sub(4096));
        }
        if i == trailing_ones && trailing_ones < 3 {
            level_code = level_code.saturating_add(2);
        }
        let val: i32 = if (level_code & 1) == 0 {
            ((level_code + 2) >> 1) as i32
        } else {
            -(((level_code + 1) >> 1) as i32)
        };
        levels[i] = val;

        if suffix_length == 0 {
            suffix_length = 1;
        }
        let thresh = 3i32 << (suffix_length - 1);
        if val.abs() > thresh && suffix_length < 6 {
            suffix_length += 1;
        }
    }

    let mut zeros_left = if total_coeff < max_num_coeff {
        if max_num_coeff == 4 {
            match_vlc_1d(br, &TOTAL_ZEROS_CHROMA_DC[total_coeff - 1])?
        } else {
            match_vlc_1d(br, &TOTAL_ZEROS_4X4[total_coeff - 1])?
        }
    } else {
        0
    };
    if total_coeff + zeros_left > max_num_coeff {
        return Err(CodecError::InvalidSyntax("CAVLC total_zeros exceeds block size"));
    }

    let mut runs = [0usize; 16];
    for run in runs.iter_mut().take(total_coeff - 1) {
        if zeros_left == 0 {
            break;
        }
        let row = &RUN_BEFORE[(zeros_left - 1).min(6)];
        let rb = match_vlc_1d(br, row)?;
        if rb > zeros_left {
            return Err(CodecError::InvalidSyntax("CAVLC run_before > zeros_left"));
        }
        *run = rb;
        zeros_left -= rb;
    }
    runs[total_coeff - 1] = zeros_left;

    // Place coefficients from highest scan index downward.
    let mut coeff_num = total_coeff + runs.iter().take(total_coeff).sum::<usize>();
    if coeff_num > max_num_coeff {
        return Err(CodecError::InvalidSyntax("CAVLC scan index out of bounds"));
    }
    for i in 0..total_coeff {
        coeff_num -= 1;
        out_coeffs[coeff_num] = levels[i];
        if i + 1 < total_coeff {
            coeff_num = coeff_num
                .checked_sub(runs[i])
                .ok_or(CodecError::InvalidSyntax("CAVLC run underflow"))?;
        }
    }
    Ok(total_coeff as u8)
}

use crate::h264::dpb::Dpb;
use crate::h264::inter::MotionVec;
use crate::h264::intra::{
    chroma_qp, dequant_idct_4x4_add, predict_intra_16x16, predict_intra_4x4,
    predict_intra_chroma_8x8,
};
use crate::h264::slice::{SliceHeader, SliceType};
use crate::h264::sps_pps::Pps;
use crate::h264::{
    apply_chroma_residual, apply_i16x16_residual, decode_skip_mb, scan_to_raster, FrameDecodeState,
    BLK4X4_XY, CHROMA4X4_XY,
};

#[allow(clippy::too_many_arguments)]
pub(crate) fn decode_slice_cavlc(
    st: &mut FrameDecodeState,
    br: &mut BitReader<'_>,
    header: &SliceHeader,
    pps: &Pps,
    dpb: &Dpb,
    ref_l0: &[usize],
    ref_l1: &[usize],
) -> Result<(), CodecError> {
    let total_mbs = st.mb_w * st.mb_h;
    let mut mb_addr = header.first_mb_in_slice as usize;
    let mut qp_y = header.slice_qp;

    while mb_addr < total_mbs {
        if header.slice_type != SliceType::I {
            let skip_run = br.read_ue()? as usize;
            if mb_addr + skip_run > total_mbs {
                return Err(CodecError::InvalidSyntax("mb_skip_run exceeds frame MBs"));
            }
            for _ in 0..skip_run {
                let mb_x = mb_addr % st.mb_w;
                let mb_y = mb_addr / st.mb_w;
                decode_skip_mb(st, header, pps, dpb, ref_l0, ref_l1, mb_x, mb_y, qp_y);
                mb_addr += 1;
            }
            if mb_addr >= total_mbs || !br.more_rbsp_data() {
                break;
            }
        }

        let mb_x = mb_addr % st.mb_w;
        let mb_y = mb_addr / st.mb_w;
        let mb_idx = mb_addr;
        st.mb_info[mb_idx].slice_id = st.slice_counter;
        let raw_mb_type = br.read_ue()?;
        if raw_mb_type > 64 {
            return Err(CodecError::InvalidSyntax("mb_type > 64"));
        }
        let raw_u8 = raw_mb_type as u8;
        st.mb_type_raw[mb_idx] = raw_u8;

        match header.slice_type {
            SliceType::I => {
                qp_y = decode_intra_mb_cavlc(st, br, pps, mb_x, mb_y, raw_u8, qp_y)?;
            }
            SliceType::P => {
                if raw_u8 >= 5 {
                    qp_y = decode_intra_mb_cavlc(st, br, pps, mb_x, mb_y, raw_u8 - 5, qp_y)?;
                } else {
                    qp_y = decode_inter_p_mb_cavlc(st, br, header, pps, dpb, ref_l0, mb_x, mb_y, raw_u8, qp_y)?;
                }
            }
            SliceType::B => {
                if raw_u8 >= 23 {
                    qp_y = decode_intra_mb_cavlc(st, br, pps, mb_x, mb_y, raw_u8 - 23, qp_y)?;
                } else {
                    qp_y = decode_inter_b_mb_cavlc(st, br, header, pps, dpb, ref_l0, ref_l1, mb_x, mb_y, raw_u8, qp_y)?;
                }
            }
        }
        mb_addr += 1;
        if !br.more_rbsp_data() {
            break;
        }
    }
    Ok(())
}

fn decode_intra_mb_cavlc(
    st: &mut FrameDecodeState,
    br: &mut BitReader<'_>,
    pps: &Pps,
    mb_x: usize,
    mb_y: usize,
    i_type: u8,
    mut qp_y: i8,
) -> Result<i8, CodecError> {
    let mb_idx = mb_y * st.mb_w + mb_x;
    st.mb_info[mb_idx].is_intra = true;
    let avail_l = st.avail_left(mb_x, mb_y);
    let avail_t = st.avail_top(mb_x, mb_y);

    if i_type == 25 {
        br.align_to_byte();
        let bytes = br.byte_slice_from_aligned()?;
        if bytes.len() < 384 {
            return Err(CodecError::TruncatedBitstream);
        }
        for r in 0..16 {
            let dst = (mb_y * 16 + r) * st.coded_w + mb_x * 16;
            st.y[dst..dst + 16].copy_from_slice(&bytes[r * 16..r * 16 + 16]);
        }
        let cw = st.coded_w / 2;
        for r in 0..8 {
            let dst = (mb_y * 8 + r) * cw + mb_x * 8;
            st.u[dst..dst + 8].copy_from_slice(&bytes[256 + r * 8..256 + r * 8 + 8]);
            st.v[dst..dst + 8].copy_from_slice(&bytes[320 + r * 8..320 + r * 8 + 8]);
        }
        br.skip_bits(384 * 8)?;
        st.mb_info[mb_idx].qp_y = 0;
        st.mb_info[mb_idx].qp_c = 0;
        for by4 in 0..4 {
            for bx4 in 0..4 {
                st.nz_y[(mb_y * 4 + by4) * (st.mb_w * 4) + mb_x * 4 + bx4] = 16;
            }
        }
        return Ok(qp_y);
    }

    if i_type == 0 {
        let stride4 = st.mb_w * 4;
        let mut modes = [2u8; 16];
        for (idx, &(bx4, by4)) in BLK4X4_XY.iter().enumerate() {
            let gx = mb_x * 4 + bx4;
            let gy = mb_y * 4 + by4;
            let has_l = bx4 > 0 || avail_l;
            let has_t = by4 > 0 || avail_t;
            let pred = if has_l && has_t {
                st.i4_modes[gy * stride4 + gx - 1].min(st.i4_modes[(gy - 1) * stride4 + gx])
            } else {
                2
            };
            let mode = if br.read_bool()? {
                pred
            } else {
                let rem = br.read_bits(3)? as u8;
                if rem < pred { rem } else { rem + 1 }
            };
            modes[idx] = mode;
            st.i4_modes[gy * stride4 + gx] = mode;
        }
        let chroma_mode = br.read_ue()?;
        if chroma_mode > 3 {
            return Err(CodecError::InvalidSyntax("intra_chroma_pred_mode > 3"));
        }
        let cbp = decode_cbp_me(br, true)?;
        let cbp_luma = cbp & 0x0F;
        let cbp_chroma = cbp >> 4;
        if cbp != 0 {
            qp_y = ((i32::from(qp_y) + br.read_se()? + 52) % 52) as i8;
        }
        let qp_c = chroma_qp(qp_y, pps.chroma_qp_index_offset);
        st.mb_info[mb_idx].qp_y = qp_y;
        st.mb_info[mb_idx].qp_c = qp_c as i8;

        for (idx, &(bx4, by4)) in BLK4X4_XY.iter().enumerate() {
            let has_l = bx4 > 0 || avail_l;
            let has_t = by4 > 0 || avail_t;
            let has_tl = (bx4 > 0 && by4 > 0) || (bx4 == 0 && by4 > 0 && avail_l) || (by4 == 0 && bx4 > 0 && avail_t) || (bx4 == 0 && by4 == 0 && avail_l && avail_t);
            let has_tr = has_t && !(bx4 == 3 && by4 > 0) && !(bx4 == 1 && (by4 == 1 || by4 == 3)) && (mb_x * 4 + bx4 + 1 < st.mb_w * 4);
            predict_intra_4x4(&mut st.y, st.coded_w, mb_x * 16 + bx4 * 4, mb_y * 16 + by4 * 4, modes[idx], has_l, has_t, has_tr, has_tl);
            if (cbp_luma & (1 << (idx / 4))) != 0 {
                let nc = st.nc_luma(mb_x, mb_y, bx4, by4);
                let mut scan = [0i32; 16];
                let tc = decode_cavlc_block(br, 16, nc, &mut scan)?;
                st.nz_y[(mb_y * 4 + by4) * stride4 + mb_x * 4 + bx4] = tc;
                if tc > 0 {
                    st.mb_info[mb_idx].cbp_luma_4x4_mask |= 1u16 << (by4 * 4 + bx4);
                    let raster = scan_to_raster(&scan, 0);
                    dequant_idct_4x4_add(&raster, qp_y as u8, false, &mut st.y, st.coded_w, mb_x * 16 + bx4 * 4, mb_y * 16 + by4 * 4);
                }
            }
        }
        decode_intra_chroma_cavlc(st, br, mb_x, mb_y, chroma_mode as u8, cbp_chroma, qp_c, avail_l, avail_t)?;
        return Ok(qp_y);
    }

    if i_type > 24 {
        return Err(CodecError::InvalidSyntax("invalid Intra mb_type > 25"));
    }
    let mode = (i_type - 1) & 3;
    let cbp_chroma = ((i_type - 1) >> 2) % 3;
    let cbp_luma = if i_type >= 13 { 15u8 } else { 0u8 };
    let chroma_mode = br.read_ue()?;
    if chroma_mode > 3 {
        return Err(CodecError::InvalidSyntax("intra_chroma_pred_mode > 3"));
    }
    qp_y = ((i32::from(qp_y) + br.read_se()? + 52) % 52) as i8;
    let qp_c = chroma_qp(qp_y, pps.chroma_qp_index_offset);
    st.mb_info[mb_idx].qp_y = qp_y;
    st.mb_info[mb_idx].qp_c = qp_c as i8;

    predict_intra_16x16(&mut st.y, st.coded_w, mb_x, mb_y, mode, avail_l, avail_t);
    let nc_dc = st.nc_luma(mb_x, mb_y, 0, 0);
    let mut dc_scan = [0i32; 16];
    let _ = decode_cavlc_block(br, 16, nc_dc, &mut dc_scan)?;
    let mut ac_blocks = [[0i32; 16]; 16];
    let stride4 = st.mb_w * 4;
    if cbp_luma != 0 {
        for (idx, &(bx4, by4)) in BLK4X4_XY.iter().enumerate() {
            let nc = st.nc_luma(mb_x, mb_y, bx4, by4);
            let tc = decode_cavlc_block(br, 15, nc, &mut ac_blocks[idx])?;
            st.nz_y[(mb_y * 4 + by4) * stride4 + mb_x * 4 + bx4] = tc;
        }
    }
    apply_i16x16_residual(st, mb_x, mb_y, qp_y as u8, &dc_scan, &ac_blocks, cbp_luma);
    decode_intra_chroma_cavlc(st, br, mb_x, mb_y, chroma_mode as u8, cbp_chroma, qp_c, avail_l, avail_t)?;
    Ok(qp_y)
}

#[allow(clippy::too_many_arguments)]
fn decode_intra_chroma_cavlc(
    st: &mut FrameDecodeState,
    br: &mut BitReader<'_>,
    mb_x: usize,
    mb_y: usize,
    chroma_mode: u8,
    cbp_chroma: u8,
    qp_c: u8,
    avail_l: bool,
    avail_t: bool,
) -> Result<(), CodecError> {
    let cw = st.coded_w / 2;
    predict_intra_chroma_8x8(&mut st.u, cw, mb_x, mb_y, chroma_mode, avail_l, avail_t);
    predict_intra_chroma_8x8(&mut st.v, cw, mb_x, mb_y, chroma_mode, avail_l, avail_t);
    decode_chroma_residual_cavlc(st, br, mb_x, mb_y, cbp_chroma, qp_c)
}

fn decode_chroma_residual_cavlc(
    st: &mut FrameDecodeState,
    br: &mut BitReader<'_>,
    mb_x: usize,
    mb_y: usize,
    cbp_chroma: u8,
    qp_c: u8,
) -> Result<(), CodecError> {
    if cbp_chroma == 0 {
        return Ok(());
    }
    let mut u_dc_tmp = [0i32; 16];
    let mut v_dc_tmp = [0i32; 16];
    let _ = decode_cavlc_block(br, 4, -1, &mut u_dc_tmp)?;
    let _ = decode_cavlc_block(br, 4, -1, &mut v_dc_tmp)?;
    let u_dc = [u_dc_tmp[0], u_dc_tmp[1], u_dc_tmp[2], u_dc_tmp[3]];
    let v_dc = [v_dc_tmp[0], v_dc_tmp[1], v_dc_tmp[2], v_dc_tmp[3]];
    let mut u_ac = [[0i32; 16]; 4];
    let mut v_ac = [[0i32; 16]; 4];
    let c_stride4 = st.mb_w * 2;
    if cbp_chroma >= 2 {
        for (i, &(bx4, by4)) in CHROMA4X4_XY.iter().enumerate() {
            let nc = st.nc_chroma(&st.nz_u, mb_x, mb_y, bx4, by4);
            let tc = decode_cavlc_block(br, 15, nc, &mut u_ac[i])?;
            st.nz_u[(mb_y * 2 + by4) * c_stride4 + mb_x * 2 + bx4] = tc;
        }
        for (i, &(bx4, by4)) in CHROMA4X4_XY.iter().enumerate() {
            let nc = st.nc_chroma(&st.nz_v, mb_x, mb_y, bx4, by4);
            let tc = decode_cavlc_block(br, 15, nc, &mut v_ac[i])?;
            st.nz_v[(mb_y * 2 + by4) * c_stride4 + mb_x * 2 + bx4] = tc;
        }
    }
    let cw = st.coded_w / 2;
    apply_chroma_residual(&mut st.u, cw, mb_x, mb_y, qp_c, &u_dc, &u_ac, cbp_chroma >= 2);
    apply_chroma_residual(&mut st.v, cw, mb_x, mb_y, qp_c, &v_dc, &v_ac, cbp_chroma >= 2);
    Ok(())
}

fn read_ref_idx_cavlc(br: &mut BitReader<'_>, num_ref: u8) -> Result<i8, CodecError> {
    if num_ref <= 1 {
        Ok(0)
    } else if num_ref == 2 {
        Ok(i8::from(br.read_bit()? == 0))
    } else {
        let v = br.read_ue()?;
        if v >= u32::from(num_ref) {
            return Err(CodecError::InvalidSyntax("ref_idx >= num_ref_idx_active"));
        }
        Ok(v as i8)
    }
}

fn decode_inter_residual_cavlc(
    st: &mut FrameDecodeState,
    br: &mut BitReader<'_>,
    pps: &Pps,
    mb_x: usize,
    mb_y: usize,
    mut qp_y: i8,
) -> Result<i8, CodecError> {
    let mb_idx = mb_y * st.mb_w + mb_x;
    let cbp = decode_cbp_me(br, false)?;
    let cbp_luma = cbp & 0x0F;
    let cbp_chroma = cbp >> 4;
    if cbp != 0 {
        qp_y = ((i32::from(qp_y) + br.read_se()? + 52) % 52) as i8;
    }
    let qp_c = chroma_qp(qp_y, pps.chroma_qp_index_offset);
    st.mb_info[mb_idx].qp_y = qp_y;
    st.mb_info[mb_idx].qp_c = qp_c as i8;

    let stride4 = st.mb_w * 4;
    for (idx, &(bx4, by4)) in BLK4X4_XY.iter().enumerate() {
        if (cbp_luma & (1 << (idx / 4))) != 0 {
            let nc = st.nc_luma(mb_x, mb_y, bx4, by4);
            let mut scan = [0i32; 16];
            let tc = decode_cavlc_block(br, 16, nc, &mut scan)?;
            st.nz_y[(mb_y * 4 + by4) * stride4 + mb_x * 4 + bx4] = tc;
            if tc > 0 {
                st.mb_info[mb_idx].cbp_luma_4x4_mask |= 1u16 << (by4 * 4 + bx4);
                let raster = scan_to_raster(&scan, 0);
                dequant_idct_4x4_add(&raster, qp_y as u8, false, &mut st.y, st.coded_w, mb_x * 16 + bx4 * 4, mb_y * 16 + by4 * 4);
            }
        }
    }
    decode_chroma_residual_cavlc(st, br, mb_x, mb_y, cbp_chroma, qp_c)?;
    Ok(qp_y)
}

#[allow(clippy::too_many_arguments)]
fn decode_inter_p_mb_cavlc(
    st: &mut FrameDecodeState,
    br: &mut BitReader<'_>,
    header: &SliceHeader,
    pps: &Pps,
    dpb: &Dpb,
    ref_l0: &[usize],
    mb_x: usize,
    mb_y: usize,
    p_type: u8,
    qp_y: i8,
) -> Result<i8, CodecError> {
    let mb_idx = mb_y * st.mb_w + mb_x;
    st.mb_info[mb_idx].is_intra = false;
    match p_type {
        0 => {
            let r0 = read_ref_idx_cavlc(br, header.num_ref_idx_l0)?;
            let dx = br.read_se()? as i16;
            let dy = br.read_se()? as i16;
            let mvp = st.predict_mv(mb_x, mb_y, 0, 0, 4, 0, r0);
            let mv = MotionVec { x: mvp.x.wrapping_add(dx), y: mvp.y.wrapping_add(dy) };
            st.set_part_mv(mb_idx, 0, 0, 4, 4, 0, r0, mv);
            st.render_inter_part(dpb, ref_l0, &[], header, mb_x, mb_y, 0, 0, 4, 4, r0, mv, -1, MotionVec::default());
        }
        1 => {
            let r0 = read_ref_idx_cavlc(br, header.num_ref_idx_l0)?;
            let r1 = read_ref_idx_cavlc(br, header.num_ref_idx_l0)?;
            for (part, r) in [(0usize, r0), (2usize, r1)] {
                let dx = br.read_se()? as i16;
                let dy = br.read_se()? as i16;
                let mvp = st.predict_mv(mb_x, mb_y, 0, part, 4, 0, r);
                let mv = MotionVec { x: mvp.x.wrapping_add(dx), y: mvp.y.wrapping_add(dy) };
                st.set_part_mv(mb_idx, 0, part, 4, 2, 0, r, mv);
                st.render_inter_part(dpb, ref_l0, &[], header, mb_x, mb_y, 0, part, 4, 2, r, mv, -1, MotionVec::default());
            }
        }
        2 => {
            let r0 = read_ref_idx_cavlc(br, header.num_ref_idx_l0)?;
            let r1 = read_ref_idx_cavlc(br, header.num_ref_idx_l0)?;
            for (part, r) in [(0usize, r0), (2usize, r1)] {
                let dx = br.read_se()? as i16;
                let dy = br.read_se()? as i16;
                let mvp = st.predict_mv(mb_x, mb_y, part, 0, 2, 0, r);
                let mv = MotionVec { x: mvp.x.wrapping_add(dx), y: mvp.y.wrapping_add(dy) };
                st.set_part_mv(mb_idx, part, 0, 2, 4, 0, r, mv);
                st.render_inter_part(dpb, ref_l0, &[], header, mb_x, mb_y, part, 0, 2, 4, r, mv, -1, MotionVec::default());
            }
        }
        3 | 4 => {
            let mut sub_types = [0u32; 4];
            for s in &mut sub_types {
                *s = br.read_ue()?;
                if *s > 3 {
                    return Err(CodecError::InvalidSyntax("sub_mb_type_p > 3"));
                }
            }
            let mut refs = [0i8; 4];
            if p_type == 3 {
                for r in &mut refs {
                    *r = read_ref_idx_cavlc(br, header.num_ref_idx_l0)?;
                }
            }
            for (i, (&st_p, &r)) in sub_types.iter().zip(&refs).enumerate() {
                let ox = (i & 1) * 2;
                let oy = (i >> 1) * 2;
                let subs: &[(usize, usize, usize, usize)] = match st_p {
                    0 => &[(0, 0, 2, 2)],
                    1 => &[(0, 0, 2, 1), (0, 1, 2, 1)],
                    2 => &[(0, 0, 1, 2), (1, 0, 1, 2)],
                    _ => &[(0, 0, 1, 1), (1, 0, 1, 1), (0, 1, 1, 1), (1, 1, 1, 1)],
                };
                for &(sx, sy, sw, sh) in subs {
                    let dx = br.read_se()? as i16;
                    let dy = br.read_se()? as i16;
                    let mvp = st.predict_mv(mb_x, mb_y, ox + sx, oy + sy, sw, 0, r);
                    let mv = MotionVec { x: mvp.x.wrapping_add(dx), y: mvp.y.wrapping_add(dy) };
                    st.set_part_mv(mb_idx, ox + sx, oy + sy, sw, sh, 0, r, mv);
                    st.render_inter_part(dpb, ref_l0, &[], header, mb_x, mb_y, ox + sx, oy + sy, sw, sh, r, mv, -1, MotionVec::default());
                }
            }
        }
        _ => return Err(CodecError::InvalidSyntax("invalid P mb_type")),
    }
    decode_inter_residual_cavlc(st, br, pps, mb_x, mb_y, qp_y)
}

#[allow(clippy::too_many_arguments)]
fn decode_inter_b_mb_cavlc(
    st: &mut FrameDecodeState,
    br: &mut BitReader<'_>,
    header: &SliceHeader,
    pps: &Pps,
    dpb: &Dpb,
    ref_l0: &[usize],
    ref_l1: &[usize],
    mb_x: usize,
    mb_y: usize,
    b_type: u8,
    qp_y: i8,
) -> Result<i8, CodecError> {
    let mb_idx = mb_y * st.mb_w + mb_x;
    st.mb_info[mb_idx].is_intra = false;
    match b_type {
        0 => {
            let r0 = if ref_l0.is_empty() { -1 } else { 0 };
            let r1 = if ref_l1.is_empty() { -1 } else { 0 };
            let mv0 = if r0 >= 0 { st.predict_mv(mb_x, mb_y, 0, 0, 4, 0, r0) } else { MotionVec::default() };
            let mv1 = if r1 >= 0 { st.predict_mv(mb_x, mb_y, 0, 0, 4, 1, r1) } else { MotionVec::default() };
            st.set_part_mv(mb_idx, 0, 0, 4, 4, 0, r0, mv0);
            st.set_part_mv(mb_idx, 0, 0, 4, 4, 1, r1, mv1);
            st.render_inter_part(dpb, ref_l0, ref_l1, header, mb_x, mb_y, 0, 0, 4, 4, r0, mv0, r1, mv1);
        }
        1..=3 => {
            let use_l0 = b_type == 1 || b_type == 3;
            let use_l1 = b_type == 2 || b_type == 3;
            let r0 = if use_l0 { read_ref_idx_cavlc(br, header.num_ref_idx_l0)? } else { -1 };
            let r1 = if use_l1 { read_ref_idx_cavlc(br, header.num_ref_idx_l1)? } else { -1 };
            let mv0 = if use_l0 {
                let dx = br.read_se()? as i16;
                let dy = br.read_se()? as i16;
                let p = st.predict_mv(mb_x, mb_y, 0, 0, 4, 0, r0);
                MotionVec { x: p.x.wrapping_add(dx), y: p.y.wrapping_add(dy) }
            } else {
                MotionVec::default()
            };
            let mv1 = if use_l1 {
                let dx = br.read_se()? as i16;
                let dy = br.read_se()? as i16;
                let p = st.predict_mv(mb_x, mb_y, 0, 0, 4, 1, r1);
                MotionVec { x: p.x.wrapping_add(dx), y: p.y.wrapping_add(dy) }
            } else {
                MotionVec::default()
            };
            st.set_part_mv(mb_idx, 0, 0, 4, 4, 0, r0, mv0);
            st.set_part_mv(mb_idx, 0, 0, 4, 4, 1, r1, mv1);
            st.render_inter_part(dpb, ref_l0, ref_l1, header, mb_x, mb_y, 0, 0, 4, 4, r0, mv0, r1, mv1);
        }
        _ => return Err(CodecError::UnsupportedFeature("B sub-partition mb_type > 3")),
    }
    decode_inter_residual_cavlc(st, br, pps, mb_x, mb_y, qp_y)
}
