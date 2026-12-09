#![forbid(unsafe_code)]

//! H.264 Context-Adaptive Binary Arithmetic Coding (CABAC) M-coder & syntax element decoders
//! (ITU-T H.264 Section 9.3), plus matching `CabacEncoder` for bit-exact vector verification.

use crate::h264::cabac_tables::{
    CABAC_INIT_M, CABAC_INIT_N, RANGE_TAB_LPS, TRANS_IDX_LPS, TRANS_IDX_MPS,
};
use crate::h264::slice::SliceType;
use crate::CodecError;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResidualBlockCat {
    Luma16x16Dc = 0,
    Luma16x16Ac = 1,
    Luma4x4 = 2,
    ChromaDc = 3,
    ChromaAc = 4,
}

impl ResidualBlockCat {
    fn sig_ctx_offset(self) -> usize {
        match self {
            Self::Luma16x16Dc => 105,
            Self::Luma16x16Ac => 120,
            Self::Luma4x4 => 134,
            Self::ChromaDc => 149,
            Self::ChromaAc => 152,
        }
    }

    fn last_ctx_offset(self) -> usize {
        match self {
            Self::Luma16x16Dc => 166,
            Self::Luma16x16Ac => 181,
            Self::Luma4x4 => 195,
            Self::ChromaDc => 210,
            Self::ChromaAc => 213,
        }
    }

    fn abs_ctx_offset(self) -> usize {
        match self {
            Self::Luma16x16Dc => 227,
            Self::Luma16x16Ac => 237,
            Self::Luma4x4 => 247,
            Self::ChromaDc => 257,
            Self::ChromaAc => 266,
        }
    }
}

/// Initialize the 460 CABAC context states `(pStateIdx, valMPS)` per H.264 9.3.1.1.
pub fn init_cabac_contexts(
    slice_qp: i8,
    slice_type: SliceType,
    cabac_init_idc: u8,
) -> ([u8; 460], [u8; 460]) {
    let table_idx = if slice_type == SliceType::I {
        0
    } else {
        (usize::from(cabac_init_idc.min(2))) + 1
    };
    let qp = i32::from(slice_qp).clamp(0, 51);
    let m_row = &CABAC_INIT_M[table_idx];
    let n_row = &CABAC_INIT_N[table_idx];
    let mut state = [0u8; 460];
    let mut mps = [0u8; 460];
    for i in 0..460 {
        let pre = (((i32::from(m_row[i]) * qp) >> 4) + i32::from(n_row[i])).clamp(1, 126);
        if pre <= 63 {
            state[i] = (63 - pre) as u8;
            mps[i] = 0;
        } else {
            state[i] = (pre - 64) as u8;
            mps[i] = 1;
        }
    }
    (state, mps)
}

/// Spec 9.3 Binary Arithmetic Decoder (M-coder) + 460 context models (H.264 Table 9-11..9-23).
pub struct CabacDecoder<'a> {
    data: &'a [u8],
    bit_pos: usize,
    cod_i_range: u16,     // 9-bit interval [256..=510]
    cod_i_offset: u16,
    ctx_state: [u8; 460], // 6-bit pStateIdx (0..=63)
    ctx_mps: [u8; 460],   // 1-bit valMPS (0 or 1)
}

impl<'a> CabacDecoder<'a> {
    pub fn new(
        slice_data: &'a [u8],
        slice_qp: i8,
        slice_type: SliceType,
        cabac_init_idc: u8,
    ) -> Result<Self, CodecError> {
        if slice_data.len() < 2 {
            return Err(CodecError::TruncatedBitstream);
        }
        let (ctx_state, ctx_mps) = init_cabac_contexts(slice_qp, slice_type, cabac_init_idc);
        let cod_i_offset = (u16::from(slice_data[0]) << 1) | u16::from(slice_data[1] >> 7);
        if cod_i_offset >= 510 {
            return Err(CodecError::InvalidSyntax("CABAC codIOffset >= 510"));
        }
        Ok(Self {
            data: slice_data,
            bit_pos: 9,
            cod_i_range: 510,
            cod_i_offset,
            ctx_state,
            ctx_mps,
        })
    }

    pub fn context_state(&self, ctx_idx: usize) -> (u8, u8) {
        (self.ctx_state[ctx_idx], self.ctx_mps[ctx_idx])
    }

    fn read_bit_raw(&mut self) -> Result<u16, CodecError> {
        let byte_idx = self.bit_pos >> 3;
        if byte_idx >= self.data.len() {
            return Err(CodecError::TruncatedBitstream);
        }
        let shift = 7 - (self.bit_pos & 7);
        let bit = u16::from((self.data[byte_idx] >> shift) & 1);
        self.bit_pos += 1;
        Ok(bit)
    }

    fn renorm_d(&mut self) -> Result<(), CodecError> {
        while self.cod_i_range < 256 {
            self.cod_i_range <<= 1;
            self.cod_i_offset = (self.cod_i_offset << 1) | self.read_bit_raw()?;
        }
        Ok(())
    }

    pub fn decode_decision(&mut self, ctx_idx: usize) -> Result<u8, CodecError> {
        if ctx_idx >= 460 {
            return Err(CodecError::InvalidSyntax("CABAC ctx_idx >= 460"));
        }
        let q_idx = ((self.cod_i_range >> 6) & 3) as usize;
        let p_state = self.ctx_state[ctx_idx] as usize;
        let range_lps = u16::from(RANGE_TAB_LPS[p_state][q_idx]);
        self.cod_i_range = self
            .cod_i_range
            .checked_sub(range_lps)
            .ok_or(CodecError::InvalidSyntax("CABAC codIRange underflow"))?;

        let bin_val;
        if self.cod_i_offset >= self.cod_i_range {
            bin_val = 1 - self.ctx_mps[ctx_idx];
            self.cod_i_offset -= self.cod_i_range;
            self.cod_i_range = range_lps;
            if p_state == 0 {
                self.ctx_mps[ctx_idx] = 1 - self.ctx_mps[ctx_idx];
            }
            self.ctx_state[ctx_idx] = TRANS_IDX_LPS[p_state];
        } else {
            bin_val = self.ctx_mps[ctx_idx];
            self.ctx_state[ctx_idx] = TRANS_IDX_MPS[p_state];
        }
        self.renorm_d()?;
        Ok(bin_val)
    }

    pub fn decode_bypass(&mut self) -> Result<u8, CodecError> {
        self.cod_i_offset = (self.cod_i_offset << 1) | self.read_bit_raw()?;
        if self.cod_i_offset >= self.cod_i_range {
            self.cod_i_offset -= self.cod_i_range;
            Ok(1)
        } else {
            Ok(0)
        }
    }

    pub fn decode_terminate(&mut self) -> Result<u8, CodecError> {
        self.cod_i_range = self
            .cod_i_range
            .checked_sub(2)
            .ok_or(CodecError::InvalidSyntax("CABAC terminate range underflow"))?;
        if self.cod_i_offset >= self.cod_i_range {
            Ok(1)
        } else {
            self.renorm_d()?;
            Ok(0)
        }
    }

    pub fn decode_mb_skip_flag(&mut self, ctx_inc: usize, is_b: bool) -> Result<bool, CodecError> {
        let base = if is_b { 24 } else { 11 };
        Ok(self.decode_decision(base + ctx_inc.min(2))? != 0)
    }

    /// Decode `mb_type` for I, P, or B slices (ITU-T H.264 9.3.2.5).
    pub fn decode_mb_type(
        &mut self,
        slice_type: SliceType,
        ctx_a: u8,
        ctx_b: u8,
    ) -> Result<u8, CodecError> {
        match slice_type {
            SliceType::I => self.decode_mb_type_i(3, ctx_a, ctx_b),
            SliceType::P => {
                if self.decode_decision(14)? == 0 {
                    // Inter P macroblock (0..=3)
                    if self.decode_decision(15)? == 0 {
                        let b2 = self.decode_decision(16)?;
                        Ok(if b2 == 0 { 0 } else { 3 })
                    } else {
                        let b2 = self.decode_decision(17)?;
                        Ok(if b2 == 0 { 2 } else { 1 })
                    }
                } else {
                    // Intra macroblock in P slice (+5)
                    Ok(5 + self.decode_mb_type_i_suffix(17)?)
                }
            }
            SliceType::B => {
                let inc = usize::from(ctx_a != 0) + usize::from(ctx_b != 0);
                if self.decode_decision(27 + inc)? == 0 {
                    return Ok(0); // B_Direct_16x16
                }
                if self.decode_decision(30)? == 0 {
                    let b = self.decode_decision(32)?;
                    return Ok(if b == 0 { 1 } else { 2 });
                }
                let b2 = self.decode_decision(31)?;
                let b3 = self.decode_decision(32)?;
                let b4 = self.decode_decision(32)?;
                if b2 == 0 {
                    let b5 = self.decode_decision(32)?;
                    return Ok(3 + (b3 << 2) + (b4 << 1) + b5);
                }
                if b3 == 0 {
                    let b5 = self.decode_decision(32)?;
                    let b6 = self.decode_decision(32)?;
                    let v = (b4 << 2) + (b5 << 1) + b6;
                    return match v {
                        0..=5 => Ok(12 + v),
                        6 => Ok(11),
                        _ => Ok(22),
                    };
                }
                if b4 == 0 {
                    let b5 = self.decode_decision(32)?;
                    Ok(if b5 == 0 { 20 } else { 21 })
                } else {
                    // Intra in B slice (+23)
                    Ok(23 + self.decode_mb_type_i_suffix(32)?)
                }
            }
        }
    }

    fn decode_mb_type_i(&mut self, base: usize, ctx_a: u8, ctx_b: u8) -> Result<u8, CodecError> {
        let inc = usize::from(ctx_a != 0) + usize::from(ctx_b != 0);
        if self.decode_decision(base + inc)? == 0 {
            return Ok(0); // I_4x4
        }
        if self.decode_terminate()? == 1 {
            return Ok(25); // I_PCM
        }
        let mut val = 1u8;
        if self.decode_decision(base + 3)? == 1 {
            val += 12;
        }
        if self.decode_decision(base + 4)? == 1 {
            val += 4;
            if self.decode_decision(base + 5)? == 1 {
                val += 4;
            }
        }
        if self.decode_decision(base + 6)? == 1 {
            val += 2;
        }
        if self.decode_decision(base + 7)? == 1 {
            val += 1;
        }
        Ok(val)
    }

    fn decode_mb_type_i_suffix(&mut self, base: usize) -> Result<u8, CodecError> {
        if self.decode_decision(base)? == 0 {
            return Ok(0);
        }
        if self.decode_terminate()? == 1 {
            return Ok(25);
        }
        let mut val = 1u8;
        if self.decode_decision(base + 1)? == 1 {
            val += 12;
        }
        if self.decode_decision(base + 2)? == 1 {
            val += 4;
            if self.decode_decision(base + 2)? == 1 {
                val += 4;
            }
        }
        if self.decode_decision(base + 3)? == 1 {
            val += 2;
        }
        if self.decode_decision(base + 3)? == 1 {
            val += 1;
        }
        Ok(val)
    }

    pub fn decode_sub_mb_type_p(&mut self) -> Result<u8, CodecError> {
        if self.decode_decision(21)? == 1 {
            return Ok(0);
        }
        if self.decode_decision(22)? == 0 {
            return Ok(1);
        }
        let b = self.decode_decision(23)?;
        Ok(if b == 1 { 2 } else { 3 })
    }

    pub fn decode_intra4x4_pred_mode(&mut self) -> Result<Option<u8>, CodecError> {
        if self.decode_decision(68)? == 1 {
            Ok(None)
        } else {
            let b0 = self.decode_decision(69)?;
            let b1 = self.decode_decision(69)?;
            let b2 = self.decode_decision(69)?;
            Ok(Some(b0 | (b1 << 1) | (b2 << 2)))
        }
    }

    pub fn decode_intra_chroma_pred_mode(&mut self, ctx_a: bool, ctx_b: bool) -> Result<u8, CodecError> {
        let inc = usize::from(ctx_a) + usize::from(ctx_b);
        if self.decode_decision(64 + inc)? == 0 {
            return Ok(0);
        }
        if self.decode_decision(67)? == 0 {
            return Ok(1);
        }
        if self.decode_decision(67)? == 0 {
            Ok(2)
        } else {
            Ok(3)
        }
    }

    pub fn decode_mvd(&mut self, ctx_base: usize, abs_mvd_sum: u16) -> Result<i16, CodecError> {
        let inc0 = if abs_mvd_sum < 3 {
            0
        } else if abs_mvd_sum <= 32 {
            1
        } else {
            2
        };
        if self.decode_decision(ctx_base + inc0)? == 0 {
            return Ok(0);
        }
        let mut mag = 1u32;
        while mag < 9 {
            let ctx = ctx_base + match mag {
                1 => 3,
                2 => 4,
                3 => 5,
                _ => 6,
            };
            if self.decode_decision(ctx)? == 0 {
                break;
            }
            mag += 1;
        }
        if mag == 9 {
            // EG3 suffix via bypass bins (k = 3)
            let mut k = 3u32;
            let mut prefix = 0u32;
            while self.decode_bypass()? == 1 {
                prefix += 1 << k;
                k += 1;
                if k > 15 {
                    return Err(CodecError::InvalidSyntax("CABAC MVD EG3 overflow"));
                }
            }
            let mut suffix = 0u32;
            for _ in 0..k {
                suffix = (suffix << 1) | u32::from(self.decode_bypass()?);
            }
            mag = 9 + prefix + suffix;
        }
        let sign = self.decode_bypass()?;
        let val = i16::try_from(mag).map_err(|_| CodecError::InvalidSyntax("CABAC MVD i16 overflow"))?;
        Ok(if sign != 0 { -val } else { val })
    }

    pub fn decode_ref_idx(
        &mut self,
        _list: usize,
        cond_a: bool,
        cond_b: bool,
    ) -> Result<u8, CodecError> {
        let inc0 = usize::from(cond_a) + 2 * usize::from(cond_b);
        if self.decode_decision(54 + inc0)? == 0 {
            return Ok(0);
        }
        if self.decode_decision(58)? == 0 {
            return Ok(1);
        }
        let mut idx = 2u8;
        while self.decode_decision(59)? == 1 {
            idx += 1;
            if idx >= 32 {
                return Err(CodecError::InvalidSyntax("CABAC ref_idx >= 32"));
            }
        }
        Ok(idx)
    }

    pub fn decode_cbp(&mut self, ctx_luma: [u8; 4], ctx_chroma: [u8; 2]) -> Result<u8, CodecError> {
        let mut cbp = 0u8;
        for (i, &inc) in ctx_luma.iter().enumerate() {
            if self.decode_decision(73 + usize::from(inc.min(3)))? == 1 {
                cbp |= 1 << i;
            }
        }
        if self.decode_decision(77 + usize::from(ctx_chroma[0].min(3)))? == 1 {
            if self.decode_decision(81 + usize::from(ctx_chroma[1].min(3)))? == 1 {
                cbp |= 2 << 4;
            } else {
                cbp |= 1 << 4;
            }
        }
        Ok(cbp)
    }

    pub fn decode_mb_qp_delta(&mut self, prev_non_zero: bool) -> Result<i8, CodecError> {
        let inc0 = usize::from(prev_non_zero);
        if self.decode_decision(60 + inc0)? == 0 {
            return Ok(0);
        }
        let mut mapped = 1u32;
        if self.decode_decision(62)? == 1 {
            mapped += 1;
            while self.decode_decision(63)? == 1 {
                mapped += 1;
                if mapped > 52 {
                    return Err(CodecError::InvalidSyntax("CABAC mb_qp_delta overflow"));
                }
            }
        }
        let delta = if (mapped & 1) == 1 {
            ((mapped + 1) >> 1) as i8
        } else {
            -((mapped >> 1) as i8)
        };
        Ok(delta)
    }

    pub fn decode_residual_block_4x4(
        &mut self,
        cat: ResidualBlockCat,
        ctx_coded_flag: usize,
        max_coeff: usize,
        out: &mut [i32; 16],
    ) -> Result<bool, CodecError> {
        out.fill(0);
        if max_coeff == 0 || max_coeff > 16 {
            return Err(CodecError::InvalidSyntax("CABAC max_coeff out of range"));
        }
        let cbf_base = 85 + (cat as usize) * 4;
        if self.decode_decision(cbf_base + ctx_coded_flag.min(3))? == 0 {
            return Ok(false);
        }
        self.decode_residual_sig_and_levels(cat, max_coeff, out)
    }

    fn decode_residual_sig_and_levels(
        &mut self,
        cat: ResidualBlockCat,
        max_coeff: usize,
        out: &mut [i32; 16],
    ) -> Result<bool, CodecError> {
        let sig_base = cat.sig_ctx_offset();
        let last_base = cat.last_ctx_offset();
        let mut sig_positions = [0usize; 16];
        let mut sig_count = 0usize;
        let mut found_last = false;
        for i in 0..max_coeff - 1 {
            if self.decode_decision(sig_base + i)? == 1 {
                sig_positions[sig_count] = i;
                sig_count += 1;
                if self.decode_decision(last_base + i)? == 1 {
                    found_last = true;
                    break;
                }
            }
        }
        if !found_last {
            sig_positions[sig_count] = max_coeff - 1;
            sig_count += 1;
        }

        let abs_base = cat.abs_ctx_offset();
        let max_gt1_ctx = if cat == ResidualBlockCat::ChromaDc { 3 } else { 4 };
        let mut num_decod_abs_gt1 = 0usize;
        let mut num_decod_abs_eq1 = 0usize;

        for idx in (0..sig_count).rev() {
            let pos = sig_positions[idx];
            let ctx1 = if num_decod_abs_gt1 != 0 {
                0
            } else {
                (1 + num_decod_abs_eq1).min(4)
            };
            let abs_level = if self.decode_decision(abs_base + ctx1)? == 0 {
                num_decod_abs_eq1 += 1;
                1i32
            } else {
                let ctx2 = 5 + num_decod_abs_gt1.min(max_gt1_ctx);
                let mut level = 2u32;
                while level < 15 {
                    if self.decode_decision(abs_base + ctx2)? == 0 {
                        break;
                    }
                    level += 1;
                }
                if level == 15 {
                    // EG0 suffix via bypass bins
                    let mut k = 0u32;
                    while self.decode_bypass()? == 1 {
                        k += 1;
                        if k > 20 {
                            return Err(CodecError::InvalidSyntax("CABAC coeff EG0 overflow"));
                        }
                    }
                    let mut suffix = 0u32;
                    for _ in 0..k {
                        suffix = (suffix << 1) | u32::from(self.decode_bypass()?);
                    }
                    level = 15 + ((1u32 << k) - 1) + suffix;
                }
                num_decod_abs_gt1 += 1;
                level as i32
            };
            let sign = self.decode_bypass()?;
            out[pos] = if sign != 0 { -abs_level } else { abs_level };
        }
        Ok(true)
    }
}

/// Clean-room H.264 CABAC M-coder encoder (spec 9.3.4) used to construct bit-exact CABAC test vectors.
pub struct CabacEncoder {
    out: Vec<u8>,
    cur_byte: u8,
    bit_count: u8,
    cod_i_low: u32,
    cod_i_range: u16,
    bits_outstanding: u32,
    first_bit_flag: bool,
    ctx_state: [u8; 460],
    ctx_mps: [u8; 460],
}

impl CabacEncoder {
    pub fn new(slice_qp: i8, slice_type: SliceType, cabac_init_idc: u8) -> Self {
        let (ctx_state, ctx_mps) = init_cabac_contexts(slice_qp, slice_type, cabac_init_idc);
        Self {
            out: Vec::new(),
            cur_byte: 0,
            bit_count: 0,
            cod_i_low: 0,
            cod_i_range: 510,
            bits_outstanding: 0,
            first_bit_flag: true,
            ctx_state,
            ctx_mps,
        }
    }

    fn emit_bit(&mut self, bit: u8) {
        self.cur_byte = (self.cur_byte << 1) | (bit & 1);
        self.bit_count += 1;
        if self.bit_count == 8 {
            self.out.push(self.cur_byte);
            self.cur_byte = 0;
            self.bit_count = 0;
        }
    }

    fn put_bit(&mut self, bit: u8) {
        if self.first_bit_flag {
            self.first_bit_flag = false;
        } else {
            self.emit_bit(bit);
        }
        while self.bits_outstanding > 0 {
            self.emit_bit(1 - bit);
            self.bits_outstanding -= 1;
        }
    }

    fn renorm_e(&mut self) {
        while self.cod_i_range < 256 {
            if self.cod_i_low < 256 {
                self.put_bit(0);
            } else if self.cod_i_low >= 512 {
                self.cod_i_low -= 512;
                self.put_bit(1);
            } else {
                self.cod_i_low -= 256;
                self.bits_outstanding += 1;
            }
            self.cod_i_range <<= 1;
            self.cod_i_low <<= 1;
        }
    }

    pub fn encode_decision(&mut self, ctx_idx: usize, bin_val: u8) {
        let q_idx = ((self.cod_i_range >> 6) & 3) as usize;
        let p_state = self.ctx_state[ctx_idx] as usize;
        let range_lps = u16::from(RANGE_TAB_LPS[p_state][q_idx]);
        self.cod_i_range -= range_lps;
        if bin_val != self.ctx_mps[ctx_idx] {
            self.cod_i_low += u32::from(self.cod_i_range);
            self.cod_i_range = range_lps;
            if p_state == 0 {
                self.ctx_mps[ctx_idx] = 1 - self.ctx_mps[ctx_idx];
            }
            self.ctx_state[ctx_idx] = TRANS_IDX_LPS[p_state];
        } else {
            self.ctx_state[ctx_idx] = TRANS_IDX_MPS[p_state];
        }
        self.renorm_e();
    }

    pub fn encode_bypass(&mut self, bin_val: u8) {
        self.cod_i_low <<= 1;
        if bin_val != 0 {
            self.cod_i_low += u32::from(self.cod_i_range);
        }
        if self.cod_i_low >= 1024 {
            self.put_bit(1);
            self.cod_i_low -= 1024;
        } else if self.cod_i_low < 512 {
            self.put_bit(0);
        } else {
            self.cod_i_low -= 512;
            self.bits_outstanding += 1;
        }
    }

    pub fn encode_terminate(&mut self, bin_val: u8) {
        self.cod_i_range -= 2;
        if bin_val != 0 {
            self.cod_i_low += u32::from(self.cod_i_range);
            self.cod_i_range = 2;
            self.renorm_e();
            self.put_bit(((self.cod_i_low >> 9) & 1) as u8);
            self.emit_bit(((self.cod_i_low >> 8) & 1) as u8);
            self.emit_bit(1);
        } else {
            self.renorm_e();
        }
    }

    pub fn finish(mut self) -> Vec<u8> {
        while self.bit_count != 0 {
            self.emit_bit(0);
        }
        self.out
    }
}
