#![forbid(unsafe_code)]

//! Pure-Rust Rockchip RK3399 VPU (RKVDEC, VDPU/Hantro G1, VEPU/H1) and RGA2 2D CSC/scale
//! register shadow builders (`#![forbid(unsafe_code)]`, zero raw pointers).
//!
//! All physical buffer addresses are strictly validated to be non-zero, DMA32 (`< 4 GiB`),
//! and hardware-aligned before packing register words that the bare-metal RK3399 MMIO driver
//! writes through `makepad_os_core::drv::Mmio`.

use crate::h264::slice::{SliceHeader, SliceType};
use crate::h264::sps_pps::{Pps, Sps};
use crate::{CodecError, MAX_SW_HEIGHT, MAX_SW_WIDTH};

/// RK3399 RKVDEC stateless decoder MMIO base (H.264 / HEVC / VP9 up to 4K60).
pub const RKVDEC_BASE: usize = 0xFF66_0000;
/// RK3399 VDPU (Hantro G1) / VEPU (Hantro H1) MMIO base.
pub const VDPU_BASE: usize = 0xFF65_0000;
/// RK3399 RGA2 2D hardware CSC / scale / rotation engine MMIO base.
pub const RGA_BASE: usize = 0xFF68_0000;

/// Strict 32-bit DMA address ceiling for RK3399 VPU/RGA engines (`4 GiB`).
pub const RK3399_DMA32_LIMIT: u64 = 1u64 << 32;

/// RKVDEC register indices (word offsets `0..78`).
pub const RKVDEC_REG_INTERRUPT: usize = 1;
pub const RKVDEC_REG_SYSCTRL: usize = 2;
pub const RKVDEC_REG_PICPAR: usize = 3;
pub const RKVDEC_REG_STRM_RLC_BASE: usize = 4;
pub const RKVDEC_REG_STRM_LEN: usize = 5;
pub const RKVDEC_REG_CABACTBL_PROB_BASE: usize = 6;
pub const RKVDEC_REG_DECOUT_BASE: usize = 7;
pub const RKVDEC_REG_YSTRIDE: usize = 8;
pub const RKVDEC_REG_YUVSTRIDE: usize = 9;
pub const RKVDEC_REG_REFER0_BASE: usize = 10;
pub const RKVDEC_REG_H264_RPS_BASE: usize = 43;
pub const RKVDEC_REG_PPS_BASE: usize = 42;
pub const RKVDEC_REG_VP9_SEGID_BASE: usize = 44;
pub const RKVDEC_REG_VP9_COUNT_BASE: usize = 45;

/// RKVDEC codec mode bits in `SWREG_SYSCTRL`.
pub const RKVDEC_MODE_HEVC: u32 = 0 << 20;
pub const RKVDEC_MODE_H264: u32 = 1 << 20;
pub const RKVDEC_MODE_VP9: u32 = 2 << 20;
pub const RKVDEC_IRQ_DEC_E: u32 = 1 << 0;

/// Validate that `addr` is non-zero, fits within DMA32 (`< 4 GiB`), and satisfies `align` (power of 2).
pub fn validate_dma32_addr(addr: u64, align: u64) -> Result<u32, CodecError> {
    if addr == 0 || addr >= RK3399_DMA32_LIMIT {
        return Err(CodecError::HardwareError("RK3399 address outside DMA32 (< 4 GiB)"));
    }
    if align == 0 || (align & (align - 1)) != 0 || (addr & (align - 1)) != 0 {
        return Err(CodecError::HardwareError("RK3399 DMA32 address misaligned"));
    }
    Ok(addr as u32)
}

/// RKVDEC H.264 stateless decode job descriptors -> 78-word register shadow array.
#[derive(Clone, Debug)]
pub struct RkvdecH264Regs {
    pub regs: [u32; 78],
}

#[derive(Clone, Debug)]
pub struct RkvdecH264Params<'a> {
    pub sps: &'a Sps,
    pub pps: &'a Pps,
    pub slice: &'a SliceHeader,
    pub bitstream_dma: u64,
    pub bitstream_len: u32,
    pub cabac_table_dma: u64,
    pub pps_buf_dma: u64,
    pub rps_buf_dma: u64,
    pub out_y_dma: u64,
    pub out_uv_dma: u64,
    pub ref_dmas: [u64; 16],
}

impl RkvdecH264Regs {
    pub fn build(p: &RkvdecH264Params<'_>) -> Result<Self, CodecError> {
        let (cw, ch) = p.sps.coded_dims();
        if cw == 0 || ch == 0 || cw > MAX_SW_WIDTH || ch > MAX_SW_HEIGHT {
            return Err(CodecError::DimensionOutOfBounds { width: cw, height: ch });
        }
        if p.bitstream_len == 0 {
            return Err(CodecError::InvalidInputSize { expected: 1, actual: 0 });
        }
        let bs = validate_dma32_addr(p.bitstream_dma, 16)?;
        let cabac = validate_dma32_addr(p.cabac_table_dma, 16)?;
        let pps_a = validate_dma32_addr(p.pps_buf_dma, 16)?;
        let rps_a = validate_dma32_addr(p.rps_buf_dma, 16)?;
        let out_y = validate_dma32_addr(p.out_y_dma, 256)?;
        let out_uv = validate_dma32_addr(p.out_uv_dma, 256)?;

        let mut regs = [0u32; 78];
        let mb_w = u32::from(p.sps.pic_width_in_mbs);
        let mb_h = u32::from(p.sps.pic_height_in_map_units);
        let y_stride_words = cw.next_multiple_of(16);
        let yuv_stride_words = (y_stride_words * ch) + (y_stride_words * ch / 2);

        regs[RKVDEC_REG_INTERRUPT] = RKVDEC_IRQ_DEC_E;
        regs[RKVDEC_REG_SYSCTRL] = RKVDEC_MODE_H264
            | (1 << 0) // dec_timeout_en
            | (1 << 4) // rlc_mode = 0 (stream mode)
            | (u32::from(p.pps.entropy_coding_cabac) << 12);
        regs[RKVDEC_REG_PICPAR] = (mb_w & 0x1FF)
            | ((mb_h & 0x1FF) << 11)
            | ((u32::from(p.slice.slice_qp.clamp(0, 51) as u8) & 0x3F) << 20)
            | (match p.slice.slice_type {
                SliceType::I => 0u32,
                SliceType::P => 1u32,
                SliceType::B => 2u32,
            } << 26);
        regs[RKVDEC_REG_STRM_RLC_BASE] = bs;
        regs[RKVDEC_REG_STRM_LEN] = p.bitstream_len.next_multiple_of(16);
        regs[RKVDEC_REG_CABACTBL_PROB_BASE] = cabac;
        regs[RKVDEC_REG_DECOUT_BASE] = out_y;
        regs[RKVDEC_REG_YSTRIDE] = y_stride_words;
        regs[RKVDEC_REG_YUVSTRIDE] = yuv_stride_words;
        regs[RKVDEC_REG_PPS_BASE] = pps_a;
        regs[RKVDEC_REG_H264_RPS_BASE] = rps_a;
        // Store UV base in auxiliary slot register 46 for split NV12 programming.
        regs[46] = out_uv;

        for (i, &ref_addr) in p.ref_dmas.iter().enumerate() {
            if ref_addr != 0 {
                regs[RKVDEC_REG_REFER0_BASE + i] = validate_dma32_addr(ref_addr, 256)?;
            } else {
                regs[RKVDEC_REG_REFER0_BASE + i] = out_y;
            }
        }
        Ok(Self { regs })
    }
}

/// RKVDEC VP9 stateless decode register shadow array (78 words).
#[derive(Clone, Debug)]
pub struct RkvdecVp9Regs {
    pub regs: [u32; 78],
}

#[derive(Clone, Copy, Debug)]
pub struct RkvdecVp9Params {
    pub width: u32,
    pub height: u32,
    pub profile: u8,
    pub is_keyframe: bool,
    pub base_q_idx: u8,
    pub tile_cols_log2: u8,
    pub tile_rows_log2: u8,
    pub bitstream_dma: u64,
    pub bitstream_len: u32,
    pub prob_dma: u64,
    pub segid_dma: u64,
    pub count_dma: u64,
    pub out_y_dma: u64,
    pub out_uv_dma: u64,
    pub ref_dmas: [u64; 3],
}

impl RkvdecVp9Regs {
    pub fn build(p: &RkvdecVp9Params) -> Result<Self, CodecError> {
        if p.width < 16 || p.height < 16 || p.width > MAX_SW_WIDTH || p.height > MAX_SW_HEIGHT {
            return Err(CodecError::DimensionOutOfBounds {
                width: p.width,
                height: p.height,
            });
        }
        if p.profile != 0 && p.profile != 2 {
            return Err(CodecError::UnsupportedFeature("RKVDEC VP9 only supports profiles 0 and 2"));
        }
        if p.bitstream_len == 0 {
            return Err(CodecError::InvalidInputSize { expected: 1, actual: 0 });
        }
        let bs = validate_dma32_addr(p.bitstream_dma, 16)?;
        let prob = validate_dma32_addr(p.prob_dma, 16)?;
        let segid = validate_dma32_addr(p.segid_dma, 16)?;
        let count = validate_dma32_addr(p.count_dma, 16)?;
        let out_y = validate_dma32_addr(p.out_y_dma, 256)?;
        let out_uv = validate_dma32_addr(p.out_uv_dma, 256)?;

        let mut regs = [0u32; 78];
        let stride = p.width.next_multiple_of(64);
        let y_bytes = stride * p.height.next_multiple_of(64);
        regs[RKVDEC_REG_INTERRUPT] = RKVDEC_IRQ_DEC_E;
        regs[RKVDEC_REG_SYSCTRL] = RKVDEC_MODE_VP9
            | (1 << 0)
            | (u32::from(p.profile == 2) << 14);
        regs[RKVDEC_REG_PICPAR] = ((p.width & 0x1FFF) << 0)
            | ((p.height & 0x1FFF) << 13)
            | (u32::from(p.is_keyframe) << 26);
        regs[RKVDEC_REG_STRM_RLC_BASE] = bs;
        regs[RKVDEC_REG_STRM_LEN] = p.bitstream_len.next_multiple_of(16);
        regs[RKVDEC_REG_CABACTBL_PROB_BASE] = prob;
        regs[RKVDEC_REG_DECOUT_BASE] = out_y;
        regs[RKVDEC_REG_YSTRIDE] = stride;
        regs[RKVDEC_REG_YUVSTRIDE] = y_bytes + (y_bytes / 2);
        regs[RKVDEC_REG_VP9_SEGID_BASE] = segid;
        regs[RKVDEC_REG_VP9_COUNT_BASE] = count;
        regs[46] = out_uv;
        regs[47] = u32::from(p.base_q_idx)
            | (u32::from(p.tile_cols_log2 & 7) << 8)
            | (u32::from(p.tile_rows_log2 & 7) << 12);

        for (i, &r) in p.ref_dmas.iter().enumerate() {
            regs[RKVDEC_REG_REFER0_BASE + i] = if r != 0 {
                validate_dma32_addr(r, 256)?
            } else {
                out_y
            };
        }
        Ok(Self { regs })
    }
}

/// Hantro G1 VDPU H.264 decode register pack (101 words).
#[derive(Clone, Debug)]
pub struct VdpuH264Regs {
    pub regs: [u32; 101],
}

impl VdpuH264Regs {
    pub fn build(
        width: u32,
        height: u32,
        bitstream_dma: u64,
        bitstream_len: u32,
        out_nv12_dma: u64,
    ) -> Result<Self, CodecError> {
        if width < 16 || height < 16 || width > 1920 || height > 1080 {
            return Err(CodecError::DimensionOutOfBounds { width, height });
        }
        let bs = validate_dma32_addr(bitstream_dma, 16)?;
        let out = validate_dma32_addr(out_nv12_dma, 256)?;
        let mut regs = [0u32; 101];
        let mb_w = width.div_ceil(16);
        let mb_h = height.div_ceil(16);
        regs[51] = bitstream_len;
        regs[53] = (mb_w & 0x1FF) | ((mb_h & 0xFF) << 11);
        regs[63] = out;
        regs[64] = bs;
        regs[57] = 1; // H264 decode enable
        Ok(Self { regs })
    }
}

/// Hantro H1 VEPU H.264 encode register pack (64 words).
#[derive(Clone, Debug)]
pub struct VepuH264EncRegs {
    pub regs: [u32; 64],
}

impl VepuH264EncRegs {
    pub fn build(
        width: u32,
        height: u32,
        qp: u8,
        is_idr: bool,
        in_y_dma: u64,
        in_uv_dma: u64,
        out_bs_dma: u64,
        out_bs_cap: u32,
    ) -> Result<Self, CodecError> {
        if width < 16 || height < 16 || width > 1920 || height > 1080 {
            return Err(CodecError::DimensionOutOfBounds { width, height });
        }
        let iy = validate_dma32_addr(in_y_dma, 16)?;
        let iuv = validate_dma32_addr(in_uv_dma, 16)?;
        let bs = validate_dma32_addr(out_bs_dma, 16)?;
        let mut regs = [0u32; 64];
        regs[5] = bs;
        regs[11] = iy;
        regs[12] = iuv;
        regs[14] = (3u32 << 1) | (u32::from(is_idr) << 3) | (1u32 << 0);
        regs[15] = (width.div_ceil(16) << 19) | (height.div_ceil(16) << 10);
        regs[24] = out_bs_cap;
        regs[27] = u32::from(qp.min(51));
        Ok(Self { regs })
    }
}

/// RGA2 hardware rotation angle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RgaRotation {
    Deg0 = 0,
    Deg90 = 1,
    Deg180 = 2,
    Deg270 = 3,
}

/// RGA2 target RGB output format.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RgaDstFormat {
    Rgbx8888 = 0,
    Bgra8888 = 1,
}

/// Rockchip RGA2 2D hardware NV12 -> RGBX/BGRA CSC + bilinear scale + rotation descriptor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RgaBlitDesc {
    pub src_width: u32,
    pub src_height: u32,
    pub src_y_dma: u64,
    pub src_uv_dma: u64,
    pub dst_width: u32,
    pub dst_height: u32,
    pub dst_rgb_dma: u64,
    pub dst_format: RgaDstFormat,
    pub rotation: RgaRotation,
    pub bt709: bool,
    pub full_range: bool,
}

impl RgaBlitDesc {
    /// Pack a 32-word RGA2 command descriptor, validating DMA32 addresses and alignments.
    pub fn pack_regs(&self) -> Result<[u32; 32], CodecError> {
        if self.src_width < 16
            || self.src_height < 16
            || self.src_width > MAX_SW_WIDTH
            || self.src_height > MAX_SW_HEIGHT
            || (self.src_width & 1) != 0
            || (self.src_height & 1) != 0
        {
            return Err(CodecError::DimensionOutOfBounds {
                width: self.src_width,
                height: self.src_height,
            });
        }
        if self.dst_width < 16
            || self.dst_height < 16
            || self.dst_width > MAX_SW_WIDTH
            || self.dst_height > MAX_SW_HEIGHT
        {
            return Err(CodecError::DimensionOutOfBounds {
                width: self.dst_width,
                height: self.dst_height,
            });
        }
        let sy = validate_dma32_addr(self.src_y_dma, 16)?;
        let suv = validate_dma32_addr(self.src_uv_dma, 16)?;
        let drgb = validate_dma32_addr(self.dst_rgb_dma, 16)?;

        let mut cmd = [0u32; 32];
        let csc_mode = match (self.bt709, self.full_range) {
            (false, false) => 1u32, // BT.601 limited
            (false, true) => 2u32,  // BT.601 full
            (true, false) => 3u32,  // BT.709 limited
            (true, true) => 4u32,   // BT.709 full
        };
        let scale_x = (u64::from(self.src_width) << 16) / u64::from(self.dst_width);
        let scale_y = (u64::from(self.src_height) << 16) / u64::from(self.dst_height);

        cmd[0] = 0x0000_0001 | ((self.rotation as u32) << 4) | (csc_mode << 8); // mode_ctrl
        cmd[1] = 0x0000_000A; // src_info: NV12 YCbCr 4:2:0 semi-planar
        cmd[2] = sy;
        cmd[3] = suv;
        cmd[4] = suv; // V plane interleaved with U
        cmd[5] = (self.src_width - 1) | ((self.src_height - 1) << 16);
        cmd[6] = self.src_width; // src_vir_stride
        cmd[7] = scale_x as u32;
        cmd[8] = scale_y as u32;
        cmd[9] = match self.dst_format {
            RgaDstFormat::Rgbx8888 => 0x0000_0001,
            RgaDstFormat::Bgra8888 => 0x0000_0007,
        };
        cmd[10] = drgb;
        cmd[11] = (self.dst_width - 1) | ((self.dst_height - 1) << 16);
        cmd[12] = self.dst_width * 4; // dst_vir_stride (bytes)
        Ok(cmd)
    }
}
