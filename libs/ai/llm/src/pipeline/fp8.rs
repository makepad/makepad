//! Block-scaled FP8 (`E4M3FN`), FP16, and FP32 hidden-state activation codec
//! for `MkpPipe v1` pipeline-parallel transfers over 2.5 GbE.
//!
//! Format (`E4M3FN`): 1 sign bit, 4 exponent bits (bias 7), 3 mantissa bits,
//! max finite magnitude `448.0`, no infinities. Byte codes `0x7f` and `0xff`
//! represent NaN and are never emitted by the encoder; on decode they clamp to
//! `0.0` so wire anomalies never inject NaNs into downstream transformer layers.
//!
//! Block-scaled FP8 layout for `N` elements with `group_size = G`:
//! - `num_groups = N.div_ceil(G)`
//! - `[0 .. num_groups * 2)`: IEEE 754 `f16` little-endian per-group scales
//! - `[num_groups * 2 .. num_groups * 2 + N)`: `N` signed `E4M3FN` bytes
//!
//! For `d = 6144` and `G = 128`: `48 * 2 + 6144 = 6,240` bytes per token.

use crate::pipeline::PipelineError;
use makepad_ai_loader::quant::{f16_to_f32, f32_to_f16_rn};

/// Maximum finite magnitude representable in signed FP8 `E4M3FN` (`0x7e`).
pub const FP8_E4M3_MAX_FINITE: f32 = 448.0;

/// Default group size for block-scaled `Fp8E4M3` activations (`6,240 B` at `d = 6144`).
pub const DEFAULT_FP8_GROUP_SIZE: usize = 128;

/// Wire activation precision negotiated per frame in `MkpPipe v1`.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ActivationDtype {
    /// Block-scaled signed FP8 `E4M3FN` with per-group `f16` scales.
    Fp8E4M3 = 1,
    /// Raw IEEE 754 `f16` little-endian activations.
    Fp16 = 2,
    /// Raw IEEE 754 `f32` little-endian activations (bit-exact parity mode).
    F32 = 3,
}

impl ActivationDtype {
    #[inline]
    pub fn from_u8(raw: u8) -> Result<Self, PipelineError> {
        match raw {
            1 => Ok(Self::Fp8E4M3),
            2 => Ok(Self::Fp16),
            3 => Ok(Self::F32),
            other => Err(PipelineError::FrameMalformed(format!(
                "unknown activation dtype code {}",
                other
            ))),
        }
    }
}

/// Returns true when a raw `E4M3FN` byte is one of the two NaN sentinel codes (`0x7f`, `0xff`).
#[inline]
pub const fn f8_e4m3_is_nan(code: u8) -> bool {
    (code & 0x7f) == 0x7f
}

/// Build the 256-entry `E4M3FN -> f32` decode lookup table at compile time.
/// Matches `makepad_ai_loader::quant::f8_e4m3_to_f32` for every finite code and
/// safely maps NaN sentinels (`0x7f`, `0xff`) to `0.0`.
const fn build_e4m3_lut() -> [f32; 256] {
    let mut table = [0.0f32; 256];
    let mut i = 0usize;
    while i < 256 {
        let sign = ((i as u32) & 0x80) << 24;
        let exp = ((i as u32) >> 3) & 0x0f;
        let man = (i as u32) & 0x07;
        let bits = if exp == 0x0f && man == 0x07 {
            // NaN sentinel -> fail-safe 0.0 (never propagate NaN).
            0u32
        } else if exp == 0 {
            if man == 0 {
                // +0.0 / -0.0
                sign
            } else {
                // Subnormal: man * 2^-9. Normalize leading 1 bit of 3-bit man.
                let mut m = man;
                let mut e: i32 = -9;
                while (m & 0x08) == 0 {
                    m <<= 1;
                    e -= 1;
                }
                // Now m has bit 3 set (value in 8..=15), representing (m/8) * 2^(e+3).
                let f_exp = ((e + 3) + 127) as u32;
                let f_man = (m & 0x07) << 20;
                sign | (f_exp << 23) | f_man
            }
        } else {
            let f_exp = (exp + (127 - 7)) << 23;
            let f_man = man << 20;
            sign | f_exp | f_man
        };
        table[i] = f32::from_bits(bits);
        i += 1;
    }
    table
}

const E4M3_DECODE_LUT: [f32; 256] = build_e4m3_lut();

/// Decode a signed FP8 `E4M3FN` byte to `f32` via a 256-entry LUT.
/// NaN sentinels (`0x7f`, `0xff`) decode to `0.0`.
#[inline]
pub fn f8_e4m3_to_f32(code: u8) -> f32 {
    E4M3_DECODE_LUT[code as usize]
}

/// Encode an `f32` value to signed FP8 `E4M3FN` with round-to-nearest-even.
///
/// - Finite values beyond `±448.0` and `±inf` saturate to `0x7e` / `0xfe`.
/// - `NaN` encodes to `0x00` (never emits `0x7f` / `0xff`).
#[inline]
pub fn f32_to_f8_e4m3(x: f32) -> u8 {
    if !x.is_finite() {
        if x.is_nan() {
            return 0x00;
        }
        return if x.is_sign_negative() { 0xfe } else { 0x7e };
    }

    let bits = x.to_bits();
    let sign = ((bits >> 24) & 0x80) as u8;
    let abs_bits = bits & 0x7fff_ffff;
    if abs_bits == 0 {
        return 0x00;
    }
    let abs_x = f32::from_bits(abs_bits);
    if abs_x >= FP8_E4M3_MAX_FINITE {
        return sign | 0x7e;
    }

    let f_exp = ((abs_bits >> 23) & 0xff) as i32 - 127;
    let f_mant = abs_bits & 0x007f_ffff;

    if f_exp < -6 {
        // Subnormal or underflow region: smallest subnormal is 2^-9, halfway is 2^-10.
        if f_exp < -10 {
            return 0x00;
        }
        let sig = 0x0080_0000u32 | f_mant;
        let shift = (14 - f_exp) as u32;
        let mut quot = sig >> shift;
        let rem = sig & ((1u32 << shift) - 1);
        let half = 1u32 << (shift - 1);
        if rem > half || (rem == half && (quot & 1) == 1) {
            quot += 1;
        }
        if quot == 0 {
            return 0x00;
        }
        // When quot == 8, 0x08 naturally encodes exp=1, man=0 (2^-6).
        return sign | (quot as u8);
    }

    // Normal region: f_exp in [-6, 8] -> biased E4M3 exponent in [1, 15].
    let e = (f_exp + 7) as u32;
    let mut code = (e << 3) | (f_mant >> 20);
    let rem = f_mant & 0x000f_ffff;
    const HALF: u32 = 0x0008_0000;
    if rem > HALF || (rem == HALF && (code & 1) == 1) {
        code += 1;
    }
    // Never emit 0x7f (NaN); saturate to max finite 0x7e (448.0).
    if code > 0x7e {
        code = 0x7e;
    }
    sign | (code as u8)
}

/// Exact encoded byte length for `elem_count` activations under `dtype` and `group_size`.
pub fn encoded_activation_bytes(
    dtype: ActivationDtype,
    elem_count: usize,
    group_size: usize,
) -> Result<usize, PipelineError> {
    match dtype {
        ActivationDtype::F32 => elem_count
            .checked_mul(4)
            .ok_or_else(|| PipelineError::InvalidPayload("f32 byte length overflow".into())),
        ActivationDtype::Fp16 => elem_count
            .checked_mul(2)
            .ok_or_else(|| PipelineError::InvalidPayload("f16 byte length overflow".into())),
        ActivationDtype::Fp8E4M3 => {
            if group_size == 0 {
                return Err(PipelineError::InvalidPayload(
                    "fp8 group_size must be >= 1".into(),
                ));
            }
            let num_groups = elem_count.div_ceil(group_size);
            let scale_bytes = num_groups
                .checked_mul(2)
                .ok_or_else(|| PipelineError::InvalidPayload("fp8 scale length overflow".into()))?;
            scale_bytes
                .checked_add(elem_count)
                .ok_or_else(|| PipelineError::InvalidPayload("fp8 byte length overflow".into()))
        }
    }
}

/// Choose an `f16` group scale that safely covers `absmax / 448.0` without
/// clipping outliers or underflowing to zero on tiny non-zero groups.
#[inline]
fn choose_group_scale_f16(absmax: f32) -> u16 {
    if absmax <= 0.0 || !absmax.is_finite() {
        return 0;
    }
    let raw_scale = absmax / FP8_E4M3_MAX_FINITE;
    let mut scale_f16 = f32_to_f16_rn(raw_scale);
    if scale_f16 == 0 {
        // Clamp to smallest positive f16 subnormal (2^-24) so tiny values retain precision.
        return 0x0001;
    }
    if scale_f16 >= 0x7c00 {
        // Clamp to max finite f16 (65504.0), never infinity/NaN.
        return 0x7bff;
    }
    // If rounding down left effective_scale * 448 < absmax, bump by 1 ULP to avoid clipping.
    if f16_to_f32(scale_f16) < raw_scale && scale_f16 < 0x7bff {
        scale_f16 += 1;
    }
    scale_f16
}

/// Summary statistics of block-scaled FP8 (`E4M3FN`) activation quantization scales.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Fp8ScaleStats {
    pub packets_quantized: u64,
    pub total_groups: u64,
    pub zero_groups: u64,
    /// Minimum observed positive finite `f16` group scale bits (`0` when no non-zero groups).
    pub min_scale_f16: u16,
    /// Maximum observed positive finite `f16` group scale bits (`0` when no non-zero groups).
    pub max_scale_f16: u16,
    /// Sum of decoded `f32` scales across all non-zero groups.
    pub scale_sum: f64,
}

impl Fp8ScaleStats {
    #[inline]
    pub fn record_zero_group(&mut self) {
        self.total_groups += 1;
        self.zero_groups += 1;
    }

    #[inline]
    pub fn record_group_f16(&mut self, scale_f16: u16) {
        self.total_groups += 1;
        if scale_f16 == 0 {
            self.zero_groups += 1;
            return;
        }
        // Positive finite IEEE-754 f16 bit patterns preserve numerical order as u16.
        if self.min_scale_f16 == 0 || scale_f16 < self.min_scale_f16 {
            self.min_scale_f16 = scale_f16;
        }
        if scale_f16 > self.max_scale_f16 {
            self.max_scale_f16 = scale_f16;
        }
        self.scale_sum += f64::from(f16_to_f32(scale_f16));
    }

    pub fn merge(&mut self, other: &Self) {
        self.packets_quantized += other.packets_quantized;
        self.total_groups += other.total_groups;
        self.zero_groups += other.zero_groups;
        if other.min_scale_f16 != 0
            && (self.min_scale_f16 == 0 || other.min_scale_f16 < self.min_scale_f16)
        {
            self.min_scale_f16 = other.min_scale_f16;
        }
        if other.max_scale_f16 > self.max_scale_f16 {
            self.max_scale_f16 = other.max_scale_f16;
        }
        self.scale_sum += other.scale_sum;
    }

    #[inline]
    pub fn nonzero_groups(&self) -> u64 {
        self.total_groups.saturating_sub(self.zero_groups)
    }

    #[inline]
    pub fn min_scale(&self) -> f32 {
        if self.min_scale_f16 == 0 {
            0.0
        } else {
            f16_to_f32(self.min_scale_f16)
        }
    }

    #[inline]
    pub fn max_scale(&self) -> f32 {
        if self.max_scale_f16 == 0 {
            0.0
        } else {
            f16_to_f32(self.max_scale_f16)
        }
    }

    #[inline]
    pub fn mean_scale(&self) -> f64 {
        let nz = self.nonzero_groups();
        if nz == 0 {
            0.0
        } else {
            self.scale_sum / nz as f64
        }
    }
}

/// Pack `f32` activations into `dst` using the requested wire `dtype` with zero
/// heap allocations. Returns the exact number of bytes written.
pub fn pack_activations_into(
    dtype: ActivationDtype,
    group_size: usize,
    src: &[f32],
    dst: &mut [u8],
) -> Result<usize, PipelineError> {
    pack_activations_inner(dtype, group_size, src, dst, None)
}

/// Pack `f32` activations into `dst` with zero heap allocations while updating
/// [`Fp8ScaleStats`] whenever `dtype == ActivationDtype::Fp8E4M3`.
pub fn pack_activations_with_stats_into(
    dtype: ActivationDtype,
    group_size: usize,
    src: &[f32],
    dst: &mut [u8],
    stats: &mut Fp8ScaleStats,
) -> Result<usize, PipelineError> {
    pack_activations_inner(dtype, group_size, src, dst, Some(stats))
}

fn pack_activations_inner(
    dtype: ActivationDtype,
    group_size: usize,
    src: &[f32],
    dst: &mut [u8],
    mut stats: Option<&mut Fp8ScaleStats>,
) -> Result<usize, PipelineError> {
    let needed = encoded_activation_bytes(dtype, src.len(), group_size)?;
    if dst.len() < needed {
        return Err(PipelineError::BufferTooSmall {
            needed,
            available: dst.len(),
        });
    }

    match dtype {
        ActivationDtype::F32 => {
            for (i, &val) in src.iter().enumerate() {
                let off = i * 4;
                dst[off..off + 4].copy_from_slice(&val.to_le_bytes());
            }
        }
        ActivationDtype::Fp16 => {
            for (i, &val) in src.iter().enumerate() {
                let off = i * 2;
                let clamped = if val.is_nan() { 0.0 } else { val };
                dst[off..off + 2].copy_from_slice(&f32_to_f16_rn(clamped).to_le_bytes());
            }
        }
        ActivationDtype::Fp8E4M3 => {
            let num_groups = src.len().div_ceil(group_size);
            let scale_bytes = num_groups * 2;
            let (scales_dst, data_dst) = dst[..needed].split_at_mut(scale_bytes);
            if let Some(s) = stats.as_deref_mut() {
                s.packets_quantized += 1;
            }

            for (g, chunk) in src.chunks(group_size).enumerate() {
                let mut absmax = 0.0f32;
                for &v in chunk {
                    if v.is_finite() {
                        let a = v.abs();
                        if a > absmax {
                            absmax = a;
                        }
                    }
                }
                let out_chunk = &mut data_dst[g * group_size..g * group_size + chunk.len()];
                if absmax == 0.0 {
                    scales_dst[g * 2..g * 2 + 2].copy_from_slice(&0u16.to_le_bytes());
                    out_chunk.fill(0x00);
                    if let Some(s) = stats.as_deref_mut() {
                        s.record_zero_group();
                    }
                    continue;
                }
                let scale_f16 = choose_group_scale_f16(absmax);
                scales_dst[g * 2..g * 2 + 2].copy_from_slice(&scale_f16.to_le_bytes());
                if let Some(s) = stats.as_deref_mut() {
                    s.record_group_f16(scale_f16);
                }
                let inv_scale = 1.0f32 / f16_to_f32(scale_f16);
                for (dst_byte, &v) in out_chunk.iter_mut().zip(chunk.iter()) {
                    *dst_byte = f32_to_f8_e4m3(v * inv_scale);
                }
            }
        }
    }

    Ok(needed)
}

/// Unpack wire-encoded activations into `dst` (`f32`) with zero heap allocations.
pub fn unpack_activations_into(
    dtype: ActivationDtype,
    group_size: usize,
    elem_count: usize,
    src: &[u8],
    dst: &mut [f32],
) -> Result<(), PipelineError> {
    let expected = encoded_activation_bytes(dtype, elem_count, group_size)?;
    if src.len() != expected {
        return Err(PipelineError::InvalidPayload(format!(
            "activation payload length mismatch: expected {} bytes for {:?} ({} elems), got {}",
            expected,
            dtype,
            elem_count,
            src.len()
        )));
    }
    if dst.len() < elem_count {
        return Err(PipelineError::BufferTooSmall {
            needed: elem_count,
            available: dst.len(),
        });
    }

    let out = &mut dst[..elem_count];
    match dtype {
        ActivationDtype::F32 => {
            for (slot, bytes) in out.iter_mut().zip(src.chunks_exact(4)) {
                *slot = f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
            }
        }
        ActivationDtype::Fp16 => {
            for (slot, bytes) in out.iter_mut().zip(src.chunks_exact(2)) {
                let v = f16_to_f32(u16::from_le_bytes([bytes[0], bytes[1]]));
                *slot = if v.is_nan() { 0.0 } else { v };
            }
        }
        ActivationDtype::Fp8E4M3 => {
            let num_groups = elem_count.div_ceil(group_size);
            let scale_bytes = num_groups * 2;
            let (scales_src, data_src) = src.split_at(scale_bytes);

            for (g, (dst_chunk, byte_chunk)) in out
                .chunks_mut(group_size)
                .zip(data_src.chunks(group_size))
                .enumerate()
            {
                let scale_bits = u16::from_le_bytes([scales_src[g * 2], scales_src[g * 2 + 1]]);
                let scale = f16_to_f32(scale_bits);
                if scale == 0.0 || !scale.is_finite() {
                    dst_chunk.fill(0.0);
                    continue;
                }
                for (slot, &code) in dst_chunk.iter_mut().zip(byte_chunk.iter()) {
                    *slot = f8_e4m3_to_f32(code) * scale;
                }
            }
        }
    }

    Ok(())
}

/// Pack `f16` (raw IEEE 754 `u16` bits) hidden-state activations directly into `dst`
/// with zero heap allocations.
pub fn pack_f16_activations_into(
    dtype: ActivationDtype,
    group_size: usize,
    src_f16: &[u16],
    dst: &mut [u8],
) -> Result<usize, PipelineError> {
    let needed = encoded_activation_bytes(dtype, src_f16.len(), group_size)?;
    if dst.len() < needed {
        return Err(PipelineError::BufferTooSmall {
            needed,
            available: dst.len(),
        });
    }

    match dtype {
        ActivationDtype::Fp16 => {
            for (i, &bits) in src_f16.iter().enumerate() {
                let off = i * 2;
                let safe = if (bits & 0x7fff) > 0x7c00 { 0u16 } else { bits };
                dst[off..off + 2].copy_from_slice(&safe.to_le_bytes());
            }
        }
        ActivationDtype::F32 => {
            for (i, &bits) in src_f16.iter().enumerate() {
                let off = i * 4;
                dst[off..off + 4].copy_from_slice(&f16_to_f32(bits).to_le_bytes());
            }
        }
        ActivationDtype::Fp8E4M3 => {
            let num_groups = src_f16.len().div_ceil(group_size);
            let scale_bytes = num_groups * 2;
            let (scales_dst, data_dst) = dst[..needed].split_at_mut(scale_bytes);

            for (g, chunk) in src_f16.chunks(group_size).enumerate() {
                let mut absmax = 0.0f32;
                for &bits in chunk {
                    let v = f16_to_f32(bits);
                    if v.is_finite() {
                        let a = v.abs();
                        if a > absmax {
                            absmax = a;
                        }
                    }
                }
                let out_chunk = &mut data_dst[g * group_size..g * group_size + chunk.len()];
                if absmax == 0.0 {
                    scales_dst[g * 2..g * 2 + 2].copy_from_slice(&0u16.to_le_bytes());
                    out_chunk.fill(0x00);
                    continue;
                }
                let scale_f16 = choose_group_scale_f16(absmax);
                scales_dst[g * 2..g * 2 + 2].copy_from_slice(&scale_f16.to_le_bytes());
                let inv_scale = 1.0f32 / f16_to_f32(scale_f16);
                for (dst_byte, &bits) in out_chunk.iter_mut().zip(chunk.iter()) {
                    *dst_byte = f32_to_f8_e4m3(f16_to_f32(bits) * inv_scale);
                }
            }
        }
    }

    Ok(needed)
}

/// Unpack wire-encoded activations directly into IEEE 754 `f16` (`u16` bits) with
/// zero heap allocations.
pub fn unpack_activations_to_f16_into(
    dtype: ActivationDtype,
    group_size: usize,
    elem_count: usize,
    src: &[u8],
    dst_f16: &mut [u16],
) -> Result<(), PipelineError> {
    let expected = encoded_activation_bytes(dtype, elem_count, group_size)?;
    if src.len() != expected {
        return Err(PipelineError::InvalidPayload(format!(
            "activation payload length mismatch: expected {} bytes for {:?} ({} elems), got {}",
            expected,
            dtype,
            elem_count,
            src.len()
        )));
    }
    if dst_f16.len() < elem_count {
        return Err(PipelineError::BufferTooSmall {
            needed: elem_count,
            available: dst_f16.len(),
        });
    }

    let out = &mut dst_f16[..elem_count];
    match dtype {
        ActivationDtype::Fp16 => {
            for (slot, bytes) in out.iter_mut().zip(src.chunks_exact(2)) {
                let bits = u16::from_le_bytes([bytes[0], bytes[1]]);
                *slot = if (bits & 0x7fff) > 0x7c00 { 0u16 } else { bits };
            }
        }
        ActivationDtype::F32 => {
            for (slot, bytes) in out.iter_mut().zip(src.chunks_exact(4)) {
                let v = f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
                *slot = f32_to_f16_rn(if v.is_nan() { 0.0 } else { v });
            }
        }
        ActivationDtype::Fp8E4M3 => {
            let num_groups = elem_count.div_ceil(group_size);
            let scale_bytes = num_groups * 2;
            let (scales_src, data_src) = src.split_at(scale_bytes);

            for (g, (dst_chunk, byte_chunk)) in out
                .chunks_mut(group_size)
                .zip(data_src.chunks(group_size))
                .enumerate()
            {
                let scale_bits = u16::from_le_bytes([scales_src[g * 2], scales_src[g * 2 + 1]]);
                let scale = f16_to_f32(scale_bits);
                if scale == 0.0 || !scale.is_finite() {
                    dst_chunk.fill(0);
                    continue;
                }
                for (slot, &code) in dst_chunk.iter_mut().zip(byte_chunk.iter()) {
                    *slot = f32_to_f16_rn(f8_e4m3_to_f32(code) * scale);
                }
            }
        }
    }

    Ok(())
}

/// Cosine similarity between two equal-length `f32` vectors (returns `1.0` when both are zero).
pub fn cosine_similarity(a: &[f32], b: &[f32]) -> f64 {
    assert_eq!(a.len(), b.len());
    let mut dot = 0.0f64;
    let mut norm_a = 0.0f64;
    let mut norm_b = 0.0f64;
    for (&x, &y) in a.iter().zip(b.iter()) {
        let xd = x as f64;
        let yd = y as f64;
        dot += xd * yd;
        norm_a += xd * xd;
        norm_b += yd * yd;
    }
    if norm_a == 0.0 && norm_b == 0.0 {
        return 1.0;
    }
    if norm_a == 0.0 || norm_b == 0.0 {
        return 0.0;
    }
    dot / (norm_a.sqrt() * norm_b.sqrt())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_gaussian_vec(len: usize, seed: u64) -> Vec<f32> {
        // Deterministic LCG + Box-Muller transform (zero external crates).
        let mut state = seed;
        let mut next_u01 = || -> f64 {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let bits = (state >> 11) as f64;
            (bits + 1.0) / ((1u64 << 53) as f64 + 1.0)
        };
        let mut out = Vec::with_capacity(len);
        while out.len() < len {
            let u1 = next_u01();
            let u2 = next_u01();
            let r = (-2.0 * u1.ln()).sqrt();
            let theta = 2.0 * std::f64::consts::PI * u2;
            out.push((r * theta.cos()) as f32);
            if out.len() < len {
                out.push((r * theta.sin()) as f32);
            }
        }
        out
    }

    #[test]
    fn e4m3_lut_matches_loader_and_roundtrips_all_254_finite_codes() {
        for raw in 0u8..=255u8 {
            if f8_e4m3_is_nan(raw) {
                // NaN sentinels decode fail-safely to 0.0 (zero NaN propagation).
                assert_eq!(f8_e4m3_to_f32(raw), 0.0);
                continue;
            }
            let expected = makepad_ai_loader::quant::f8_e4m3_to_f32(raw);
            let got = f8_e4m3_to_f32(raw);
            assert_eq!(
                got.to_bits(),
                expected.to_bits(),
                "LUT mismatch for E4M3 byte {:#04x}",
                raw
            );
            let reencoded = f32_to_f8_e4m3(got);
            if raw == 0x80 {
                // -0.0 canonicalizes to +0.0.
                assert_eq!(reencoded, 0x00);
            } else {
                assert_eq!(
                    reencoded, raw,
                    "roundtrip mismatch for byte {:#04x} (val {})",
                    raw, got
                );
            }
        }
        // Key anchors
        assert_eq!(f32_to_f8_e4m3(1.0), 0x38);
        assert_eq!(f32_to_f8_e4m3(-1.0), 0xb8);
        assert_eq!(f32_to_f8_e4m3(448.0), 0x7e);
        assert_eq!(f32_to_f8_e4m3(-448.0), 0xfe);
        assert_eq!(f32_to_f8_e4m3(1e12), 0x7e);
        assert_eq!(f32_to_f8_e4m3(-1e12), 0xfe);
        assert_eq!(f32_to_f8_e4m3(f32::INFINITY), 0x7e);
        assert_eq!(f32_to_f8_e4m3(f32::NEG_INFINITY), 0xfe);
        assert_eq!(f32_to_f8_e4m3(f32::NAN), 0x00);
        assert!(!f8_e4m3_is_nan(f32_to_f8_e4m3(447.99)));
        assert!(!f8_e4m3_is_nan(f32_to_f8_e4m3(500.0)));
    }

    #[test]
    fn fp8_d6144_payload_size_and_gaussian_accuracy() {
        let dim = 6144usize;
        let payload_len =
            encoded_activation_bytes(ActivationDtype::Fp8E4M3, dim, DEFAULT_FP8_GROUP_SIZE)
                .unwrap();
        // 48 * 2 B scales + 6144 B FP8 = 6,240 bytes (fits in 5x 1400 B MTU or 1 jumbo frame).
        assert_eq!(payload_len, 6_240);
        assert!(payload_len <= 6_400);

        let src = synthetic_gaussian_vec(dim, 0x5150_2026_1213);
        let mut wire = vec![0u8; payload_len];
        let written = pack_activations_into(
            ActivationDtype::Fp8E4M3,
            DEFAULT_FP8_GROUP_SIZE,
            &src,
            &mut wire,
        )
        .unwrap();
        assert_eq!(written, payload_len);

        // Verify zero NaN sentinel bytes emitted in the FP8 payload section.
        let data_bytes = &wire[(dim / DEFAULT_FP8_GROUP_SIZE) * 2..];
        assert!(data_bytes.iter().all(|&b| !f8_e4m3_is_nan(b)));

        let mut dst = vec![0.0f32; dim];
        unpack_activations_into(
            ActivationDtype::Fp8E4M3,
            DEFAULT_FP8_GROUP_SIZE,
            dim,
            &wire,
            &mut dst,
        )
        .unwrap();

        let cos = cosine_similarity(&src, &dst);
        assert!(
            cos > 0.9995,
            "expected FP8 cosine similarity > 0.9995, got {:.6}",
            cos
        );

        // Relative L2 error should stay tightly bounded (~2-3% for 3-bit mantissa FP8).
        let mut err_sq = 0.0f64;
        let mut ref_sq = 0.0f64;
        for (&a, &b) in src.iter().zip(dst.iter()) {
            assert!(b.is_finite());
            let d = (a - b) as f64;
            err_sq += d * d;
            ref_sq += (a as f64) * (a as f64);
        }
        let rel_l2 = (err_sq / ref_sq).sqrt();
        assert!(
            rel_l2 < 0.035,
            "expected FP8 relative L2 error < 0.035, got {:.6}",
            rel_l2
        );

        // Chained 6-hop FP8 pack/unpack with distinct orthogonal rotations at each hop
        // must remain well above 0.998 cosine similarity.
        let mut chained = src.clone();
        let mut ref_rot = src.clone();
        for hop in 0..6usize {
            let angle = 0.37f32 * (hop as f32 + 1.0);
            let (s, c) = angle.sin_cos();
            for p in 0..(dim / 2) {
                let (a, b) = (chained[2 * p], chained[2 * p + 1]);
                chained[2 * p] = c * a - s * b;
                chained[2 * p + 1] = s * a + c * b;
                let (ra, rb) = (ref_rot[2 * p], ref_rot[2 * p + 1]);
                ref_rot[2 * p] = c * ra - s * rb;
                ref_rot[2 * p + 1] = s * ra + c * rb;
            }
            pack_activations_into(
                ActivationDtype::Fp8E4M3,
                DEFAULT_FP8_GROUP_SIZE,
                &chained,
                &mut wire,
            )
            .unwrap();
            unpack_activations_into(
                ActivationDtype::Fp8E4M3,
                DEFAULT_FP8_GROUP_SIZE,
                dim,
                &wire,
                &mut chained,
            )
            .unwrap();
        }
        let cos6 = cosine_similarity(&ref_rot, &chained);
        assert!(
            cos6 > 0.998,
            "expected 6-hop chained FP8 cosine similarity > 0.998, got {:.6}",
            cos6
        );
    }

    #[test]
    fn fp8_handles_zeros_outliers_subnormals_and_nan_inputs() {
        let mut src = synthetic_gaussian_vec(512, 0x9988_7766);
        // Group 0: all zeros
        for v in &mut src[0..128] {
            *v = 0.0;
        }
        // Group 1: huge positive & negative channel outliers alongside normal values
        src[128] = 185.0;
        src[200] = -240.0;
        // Group 2: tiny subnormal magnitudes (~1e-6)
        for (i, v) in src[256..384].iter_mut().enumerate() {
            *v = ((i as f32) - 64.0) * 2.5e-7;
        }
        // Group 3: includes NaN input to prove zero NaN corruption on wire/decode
        let mut with_nan = src.clone();
        with_nan[400] = f32::NAN;

        let sz = encoded_activation_bytes(ActivationDtype::Fp8E4M3, 512, 128).unwrap();
        let mut wire = vec![0u8; sz];
        let mut dst = vec![0.0f32; 512];

        pack_activations_into(ActivationDtype::Fp8E4M3, 128, &src, &mut wire).unwrap();
        unpack_activations_into(ActivationDtype::Fp8E4M3, 128, 512, &wire, &mut dst).unwrap();

        // Group 0 stays exact zero.
        assert!(dst[0..128].iter().all(|&v| v == 0.0));
        // Group 1 outliers preserved within FP8 mantissa step (~6.25% max single-element binade).
        assert!((dst[128] - 185.0).abs() / 185.0 < 0.07);
        assert!((dst[200] - (-240.0)).abs() / 240.0 < 0.07);
        // Group 2 tiny subnormals stay well correlated (not collapsed to 0).
        let cos_sub = cosine_similarity(&src[256..384], &dst[256..384]);
        assert!(
            cos_sub > 0.999,
            "subnormal group cosine similarity too low: {:.6}",
            cos_sub
        );
        // Overall cosine similarity across all groups remains high.
        assert!(cosine_similarity(&src, &dst) > 0.9995);

        // NaN input produces strictly finite output and zero NaN wire codes.
        pack_activations_into(ActivationDtype::Fp8E4M3, 128, &with_nan, &mut wire).unwrap();
        unpack_activations_into(ActivationDtype::Fp8E4M3, 128, 512, &wire, &mut dst).unwrap();
        assert!(dst.iter().all(|v| v.is_finite()));
        assert_eq!(dst[400], 0.0);
    }

    #[test]
    fn f32_and_f16_activation_roundtrip_and_buffer_checks() {
        let src = synthetic_gaussian_vec(256, 0x1234_abcd);

        // F32 is bit-identical.
        let f32_len = encoded_activation_bytes(ActivationDtype::F32, 256, 128).unwrap();
        let mut wire = vec![0u8; f32_len];
        let mut dst = vec![0.0f32; 256];
        pack_activations_into(ActivationDtype::F32, 128, &src, &mut wire).unwrap();
        unpack_activations_into(ActivationDtype::F32, 128, 256, &wire, &mut dst).unwrap();
        for (a, b) in src.iter().zip(dst.iter()) {
            assert_eq!(a.to_bits(), b.to_bits());
        }

        // F16 pack/unpack and direct f16->fp8->f16 roundtrip.
        let src_f16: Vec<u16> = src.iter().map(|&v| f32_to_f16_rn(v)).collect();
        let fp8_len = encoded_activation_bytes(ActivationDtype::Fp8E4M3, 256, 64).unwrap();
        let mut fp8_wire = vec![0u8; fp8_len];
        let mut dst_f16 = vec![0u16; 256];
        pack_f16_activations_into(ActivationDtype::Fp8E4M3, 64, &src_f16, &mut fp8_wire).unwrap();
        unpack_activations_to_f16_into(ActivationDtype::Fp8E4M3, 64, 256, &fp8_wire, &mut dst_f16)
            .unwrap();
        let ref_f32: Vec<f32> = src_f16.iter().map(|&h| f16_to_f32(h)).collect();
        let got_f32: Vec<f32> = dst_f16.iter().map(|&h| f16_to_f32(h)).collect();
        assert!(cosine_similarity(&ref_f32, &got_f32) > 0.9995);

        // BufferTooSmall error check.
        let mut tiny = [0u8; 8];
        assert!(matches!(
            pack_activations_into(ActivationDtype::Fp8E4M3, 128, &src, &mut tiny),
            Err(PipelineError::BufferTooSmall { .. })
        ));
    }

    #[test]
    fn fp8_scale_stats_track_min_max_mean_and_zeros() {
        let mut src = vec![0.0f32; 384];
        // Group 0: all zeros
        // Group 1: peak 4.48 -> scale ~0.01
        src[128] = 4.48;
        // Group 2: peak 448.0 -> scale ~1.0
        src[256] = -448.0;

        let sz = encoded_activation_bytes(ActivationDtype::Fp8E4M3, 384, 128).unwrap();
        let mut wire = vec![0u8; sz];
        let mut stats = Fp8ScaleStats::default();
        pack_activations_with_stats_into(
            ActivationDtype::Fp8E4M3,
            128,
            &src,
            &mut wire,
            &mut stats,
        )
        .unwrap();

        assert_eq!(stats.packets_quantized, 1);
        assert_eq!(stats.total_groups, 3);
        assert_eq!(stats.zero_groups, 1);
        assert_eq!(stats.nonzero_groups(), 2);
        assert!(stats.min_scale() > 0.009 && stats.min_scale() < 0.012);
        assert!((stats.max_scale() - 1.0).abs() < 0.02);
        assert!(stats.mean_scale() > 0.45 && stats.mean_scale() < 0.55);

        let mut merged = Fp8ScaleStats::default();
        merged.merge(&stats);
        assert_eq!(merged, stats);
    }
}
