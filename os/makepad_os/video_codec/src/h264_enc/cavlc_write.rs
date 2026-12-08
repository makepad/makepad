#![forbid(unsafe_code)]

//! H.264 CAVLC residual encoder (exact inverse of `h264::cavlc`, reusing its canonical tables).

use crate::bitstream::BitWriter;
use crate::h264::cavlc::{
    CBP_INTER, CBP_INTRA_4X4, COEFF_TOKEN_0_2, COEFF_TOKEN_2_4, COEFF_TOKEN_4_8,
    COEFF_TOKEN_CHROMA_DC, RUN_BEFORE, TOTAL_ZEROS_4X4, TOTAL_ZEROS_CHROMA_DC,
};

/// Map `coded_block_pattern` (`0..=47`) -> Exp-Golomb `code_num` for `me(v)` (Table 9-4).
pub fn encode_cbp_me(bw: &mut BitWriter, cbp: u8, is_intra: bool) {
    let table = if is_intra { &CBP_INTRA_4X4 } else { &CBP_INTER };
    let code = table.iter().position(|&v| v == cbp).unwrap_or(0) as u32;
    bw.write_ue(code);
}

fn write_coeff_token(bw: &mut BitWriter, n_c: i8, total_coeff: usize, trailing_ones: usize) {
    if n_c == -1 {
        let (code, len) = COEFF_TOKEN_CHROMA_DC[total_coeff][trailing_ones];
        bw.write_bits(u32::from(code), len);
    } else if n_c < 2 {
        let (code, len) = COEFF_TOKEN_0_2[total_coeff][trailing_ones];
        bw.write_bits(u32::from(code), len);
    } else if n_c < 4 {
        let (code, len) = COEFF_TOKEN_2_4[total_coeff][trailing_ones];
        bw.write_bits(u32::from(code), len);
    } else if n_c < 8 {
        let (code, len) = COEFF_TOKEN_4_8[total_coeff][trailing_ones];
        bw.write_bits(u32::from(code), len);
    } else {
        // Fixed-length 6-bit code for nC >= 8 (Table 9-5).
        let bits = if total_coeff == 0 {
            3u32
        } else {
            (((total_coeff - 1) << 2) | (trailing_ones & 3)) as u32
        };
        bw.write_bits(bits, 6);
    }
}

/// Spec 9.2 CAVLC residual encoder for one 4x4 (or 2x2 chroma DC) block.
/// `coeffs` is in scan order (`0..max_num_coeff`). Returns `total_coeffs`.
pub fn encode_cavlc_block(
    bw: &mut BitWriter,
    coeffs: &[i32; 16],
    max_num_coeff: usize,
    n_c: i8,
) -> u8 {
    let mut nz_levels = [0i32; 16];
    let mut nz_pos = [0usize; 16];
    let mut total_coeff = 0usize;

    // Collect non-zero coefficients in reverse scan order (highest frequency first).
    for pos in (0..max_num_coeff).rev() {
        let v = coeffs[pos];
        if v != 0 {
            nz_levels[total_coeff] = v;
            nz_pos[total_coeff] = pos;
            total_coeff += 1;
        }
    }

    if total_coeff == 0 {
        write_coeff_token(bw, n_c, 0, 0);
        return 0;
    }

    let mut trailing_ones = 0usize;
    while trailing_ones < 3 && trailing_ones < total_coeff && nz_levels[trailing_ones].abs() == 1 {
        trailing_ones += 1;
    }

    write_coeff_token(bw, n_c, total_coeff, trailing_ones);

    // Trailing ones signs (0 = +1, 1 = -1).
    for &lvl in nz_levels.iter().take(trailing_ones) {
        bw.write_bit(u8::from(lvl < 0));
    }

    // Remaining levels.
    let mut suffix_length: u32 = if total_coeff > 10 && trailing_ones < 3 {
        1
    } else {
        0
    };

    for i in trailing_ones..total_coeff {
        let val = nz_levels[i];
        let mut level_code: u32 = if val > 0 {
            ((val as u32) << 1) - 2
        } else {
            ((-val as u32) << 1) - 1
        };
        if i == trailing_ones && trailing_ones < 3 {
            level_code -= 2;
        }

        let prefix_base = level_code >> suffix_length;
        if prefix_base < 14 || (prefix_base < 15 && suffix_length > 0) {
            // Normal prefix + suffix_length suffix bits
            for _ in 0..prefix_base {
                bw.write_bit(0);
            }
            bw.write_bit(1);
            if suffix_length > 0 {
                let mask = (1u32 << suffix_length) - 1;
                bw.write_bits(level_code & mask, suffix_length as u8);
            }
        } else if suffix_length == 0 && level_code < 30 {
            // Escape 1: prefix = 14, 4-bit suffix (`level_code - 14`)
            for _ in 0..14 {
                bw.write_bit(0);
            }
            bw.write_bit(1);
            bw.write_bits(level_code - 14, 4);
        } else {
            // Escape 2: prefix >= 15, suffix_size = prefix - 3
            let mut rem = if suffix_length == 0 {
                level_code - 30
            } else {
                level_code - (15 << suffix_length)
            };
            let mut prefix = 15u32;
            while rem >= (1u32 << (prefix - 3)) {
                rem -= 1u32 << (prefix - 3);
                prefix += 1;
            }
            for _ in 0..prefix {
                bw.write_bit(0);
            }
            bw.write_bit(1);
            bw.write_bits(rem, (prefix - 3) as u8);
        }

        if suffix_length == 0 {
            suffix_length = 1;
        }
        let thresh = 3i32 << (suffix_length - 1);
        if val.abs() > thresh && suffix_length < 6 {
            suffix_length += 1;
        }
    }

    // total_zeros = highest non-zero position + 1 - total_coeff.
    let total_zeros = (nz_pos[0] + 1) - total_coeff;
    if total_coeff < max_num_coeff {
        let (code, len) = if max_num_coeff == 4 {
            TOTAL_ZEROS_CHROMA_DC[total_coeff - 1][total_zeros]
        } else {
            TOTAL_ZEROS_4X4[total_coeff - 1][total_zeros]
        };
        bw.write_bits(u32::from(code), len);
    }

    // run_before for each non-zero coefficient except the last.
    let mut zeros_left = total_zeros;
    for i in 0..total_coeff - 1 {
        if zeros_left == 0 {
            break;
        }
        let run = nz_pos[i] - nz_pos[i + 1] - 1;
        let (code, len) = RUN_BEFORE[(zeros_left - 1).min(6)][run];
        bw.write_bits(u32::from(code), len);
        zeros_left -= run;
    }

    total_coeff as u8
}
