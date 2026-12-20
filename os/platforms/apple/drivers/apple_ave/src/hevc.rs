//! Clean-room Apple Silicon `AVE` HEVC (`H.265`, `codec = 2`, 8-bit 4:2:0 Main Profile) protocol
//! (`docs/hw-specs/apple-m4-ave-avd.md` §9.16, verified word-for-word against live `t8132` hardware
//! DRAM captures).
//!
//! Zero-allocation `#![no_std]` `#![forbid(unsafe_code)]`:
//! - [`ave_hevc_level`]: ITU-T H.265 Annex A level selection (`L2.1..L6.2`, `L5.1` 4K60, `L5.2` 4K120);
//! - [`AveStartHevcLayout`]: all 11 resolution-scaled HEVC working-buffer calculators (`640×360`,
//!   `1920×1080`, `3840×2160`);
//! - [`write_ave_hevc_vps_sps_pps_annexb`]: standards-exact Annex-B `VPS (0x40 0x01) + SPS (0x42 0x01) +
//!   PPS (0x44 0x01)` serializer matching live `t8132` HEVC bitstreams byte-for-byte;
//! - [`write_ave_start_hevc`] (`0x1_3f28` B) & [`write_ave_process_hevc`] (`0xb1bc` B).
#![forbid(unsafe_code)]

use crate::encoder::{AveCodec, AveEncodeJob, AveRateControl, AveSessionConfig};
use crate::protocol::{
    write_ave_cmd_header, write_u64_le, AveStartAvcBuffers, AVE_CHIP_ID_T8132,
    AVE_CMD_PROCESS_AVC, AVE_CMD_START_AVC, AVE_CODED_HEADER_RC_OFF, AVE_HDR_SLOT_BYTES,
    AVE_RC_FEEDBACK_BYTES, AVE_TIMESCALE_HZ,
};
use crate::regs::AveError;
use core::cell::Cell;
use makepad_os_core::drv::DmaMem;

/// `Start_HEVC` (`cmd = 6`, `codec = 2`) payload size in bytes (`§9.16.1`).
pub const AVE_CMD_START_HEVC_BYTES: u32 = 0x1_3f28;
/// `Process_HEVC` (`cmd = 8`, `codec = 2`) payload size in bytes (zero-fill `0xb1c0`, `§9.16.1`).
pub const AVE_CMD_PROCESS_HEVC_BYTES: u32 = 0xb1bc;
pub const AVE_CMD_PROCESS_HEVC_ZERO_BYTES: usize = 0xb1c0;
/// `Process_HEVC` Block 2 starts at `+0x5d90 = +0x12c0 + 0x4ad0` (`§9.16.4`).
pub const AVE_HEVC_BLOCK2_SHIFT: usize = 0x4ad0;
/// Default `log2_max_pic_order_cnt_lsb_minus4` (`7` -> 11-bit POC `0..2047`, `§9.16.3`).
pub const AVE_HEVC_LOG2_MAX_POC_LSB_MINUS4: u32 = 7;

pub const AVE_HEVC_VPS_OFF: usize = 0x291c;
pub const AVE_HEVC_SPS_OFF: usize = 0x58e8;
pub const AVE_HEVC_PPS_OFF: usize = 0x95e0;
pub const AVE_HEVC_RPS_EXT_OFF: usize = 0xe120;
pub const AVE_HEVC_SLICE_HDR_OFF: usize = 0x09a0;
/// Live-verified `Process_HEVC` Block-1 output slice-header DVA table (`+0x0d88..+0x1587`, `§9.16.4`):
/// `256` entries spaced `0x400` B apart (`256 KiB` per frame slot) where firmware writes native
/// Annex-B HEVC slice headers (`00 00 00 01 28/02 01 ...`).
pub const AVE_HEVC_SLICE_HDR_TABLE_OFF: usize = 0x0d88;
pub const AVE_HEVC_SLICE_HDR_SLOTS: usize = 256;
pub const AVE_HEVC_SLICE_HDR_SLOT_STRIDE: usize = 0x400;
pub const AVE_HEVC_SLICE_HDR_BUF_BYTES: usize = AVE_HEVC_SLICE_HDR_SLOTS * AVE_HEVC_SLICE_HDR_SLOT_STRIDE;

fn zero_dma(mem: &impl DmaMem, off: usize, len: usize) {
    let zeros = [0u8; 64];
    let mut pos = 0usize;
    while pos < len {
        let n = (len - pos).min(zeros.len());
        mem.write(off + pos, &zeros[..n]);
        pos += n;
    }
}

/// One command assembled in cached RAM. The ring then takes it in a single write, so a
/// ring the device does not snoop is cleaned once per line instead of once per field.
struct CachedCmd<'a> {
    bus: u64,
    bytes: &'a [Cell<u8>],
}

impl CachedCmd<'_> {
    fn span(&self, off: usize, len: usize) -> Option<&[Cell<u8>]> {
        self.bytes.get(off..off.checked_add(len)?)
    }
}

impl DmaMem for CachedCmd<'_> {
    fn bus(&self) -> u64 { self.bus }
    fn len(&self) -> usize { self.bytes.len() }
    fn read(&self, off: usize, dst: &mut [u8]) {
        let Some(src) = self.span(off, dst.len()) else { return };
        for (d, s) in dst.iter_mut().zip(src) {
            *d = s.get();
        }
    }
    fn write(&self, off: usize, src: &[u8]) {
        let Some(dst) = self.span(off, src.len()) else { return };
        for (d, &s) in dst.iter().zip(src) {
            d.set(s);
        }
    }
    fn r32(&self, off: usize) -> u32 { let mut b = [0u8; 4]; self.read(off, &mut b); u32::from_le_bytes(b) }
    fn w32(&self, off: usize, v: u32) { self.write(off, &v.to_le_bytes()) }
    fn r64(&self, off: usize) -> u64 { let mut b = [0u8; 8]; self.read(off, &mut b); u64::from_le_bytes(b) }
    fn w64(&self, off: usize, v: u64) { self.write(off, &v.to_le_bytes()) }
}

/// Returns the `t8132` HEVC `ProfileTierLevel +0x50` `LevelEnum` (`3..=13`) and ITU-T H.265
/// `general_level_idc` (`level * 30`, e.g. `63` = L2.1 for 640×360@30, `153` = L5.1 for 4K60,
/// `156` = L5.2 for 4K120) (`§9.16.3`).
pub const fn ave_hevc_level(width: u32, height: u32, fps: u32) -> (u32, u8) {
    let w = width as u64;
    let h = height as u64;
    let pix = w * h;
    let rate = pix * (if fps == 0 { 30 } else { fps }) as u64;
    if pix <= 368_640 && rate <= 11_059_200 {
        (3, 63) // L2.1 (640x360@30)
    } else if pix <= 552_960 && rate <= 16_588_800 {
        (4, 90) // L3.0
    } else if pix <= 983_040 && rate <= 33_177_600 {
        (5, 93) // L3.1
    } else if pix <= 2_228_224 && rate <= 66_846_720 {
        (6, 120) // L4.0
    } else if pix <= 2_228_224 && rate <= 133_693_440 {
        (7, 123) // L4.1 (1080p60)
    } else if pix <= 8_912_896 && rate <= 267_386_880 {
        (8, 150) // L5.0 (4K30 / 1080p120)
    } else if pix <= 8_912_896 && rate <= 534_773_760 {
        (9, 153) // L5.1 (4K60)
    } else if pix <= 8_912_896 && rate <= 1_069_547_520 {
        (10, 156) // L5.2 (4K120)
    } else if pix <= 35_651_584 && rate <= 1_069_547_520 {
        (11, 180) // L6.0
    } else if pix <= 35_651_584 && rate <= 2_139_095_040 {
        (12, 183) // L6.1
    } else {
        (13, 186) // L6.2
    }
}

/// Resolution-scaled working-buffer sizes and sub-offsets for `Start_HEVC(6)` (`codec = 2`,
/// 8-bit 4:2:0 Main Profile) on `t8132`, verified word-for-word against live hardware DRAM
/// captures (`§9.16.2`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AveStartHevcLayout {
    pub aligned_w: u32,
    pub aligned_h: u32,
    pub ctu32_w: u32,
    pub ctu32_h: u32,
    pub state_bytes: u32,
    pub recon_y_data_bytes: u32,
    pub recon_y_hdr_bytes: u32,
    pub recon_c_hdr_bytes: u32,
    pub recon_c_data_bytes: u32,
    pub recon_y_data_off: u32,
    pub recon_slot_alloc: u32,
    pub lfs_ref_field_bytes: u32,
    pub lfs_ref_slot_alloc: u32,
    pub lfs_result_bytes: u32,
    pub coded_data_slot_bytes: u32,
    pub coded_hdr_slot_bytes: u32,
    pub colocated_slot_bytes: u32,
    pub src_neighbor_info_bytes: u32,
    pub src_neighbor_pixel_bytes: u32,
    pub src_neighbor_data_bytes: u32,
    pub src_neighbor_fw_data_bytes: u32,
    pub ec_data_bytes: u32,
    pub ec_hdr_bytes: u32,
    pub ec_slot_alloc: u32,
}

impl AveStartHevcLayout {
    const fn align_16k(n: u32) -> u32 {
        (n + 0x3fff) & !0x3fff
    }

    /// Computes exact `t8132` HEVC 8-bit 4:2:0 working-buffer sizes matching live hardware DRAM
    /// captures (`§9.16.2`).
    pub const fn for_resolution(width: u32, height: u32) -> Self {
        // Live `t8132` rounds visible dimensions to 16-pixel macroblock multiples (`640×368`,
        // `1920×1088`, `3840×2160`) and counts `32×32` CTUs (`ctu32_w`, `ctu32_h`).
        let w = (width + 15) & !15;
        let h = (height + 15) & !15;
        let ctu32_w = (w + 31) >> 5;
        let ctu32_h = (h + 31) >> 5;

        // Recon compressed Y + UV surfaces & metadata headers (`+0x0390/+0x03a0`, 2 pairs).
        let tx = ctu32_w;
        let ty = (h + 0x23) >> 5;
        let y_data = (((w + 31) << 5) & !0x3ff) * ty;
        let tx_clz = if tx > 1 { (tx - 1).leading_zeros() } else { 31 };
        let ty_clz = if ty > 1 { (ty - 1).leading_zeros() } else { 31 };
        let y_shift = 64u32.wrapping_sub(tx_clz + ty_clz) & 31;
        let y_hdr = ((32u32 << y_shift) + 0x7f) & !0x7f;

        let cw = w >> 1;
        let ch = h >> 1;
        let cx = (cw + 15) >> 4;
        let cy = (ch + 0x13) >> 4;
        let c_data = (((((cw << 5) + 0x1e0) & !0x1ff) * cy) + 0x7f) & !0x7f;
        let cx_clz = if cx > 1 { (cx - 1).leading_zeros() } else { 31 };
        let cy_clz = if cy > 1 { (cy - 1).leading_zeros() } else { 31 };
        let c_shift = 64u32.wrapping_sub(cx_clz + cy_clz) & 31;
        let c_hdr = ((8u32 << c_shift) + 0x7f) & !0x7f;

        let recon_y_data_off = y_hdr + c_hdr;
        let recon_slot_alloc = Self::align_16k(recon_y_data_off + y_data + c_data);

        // LFSRef (`+0x07d0/+0x07f0`, 2 slots): live `t8132` HEVC = `ctu32_w * ctu32_h * 0x80`
        // (`0x7800` @ 640×368, `0x3_fc00` @ 1080p, `0xf_f000` @ 4K).
        let lfs_ref_field_bytes = ctu32_w * ctu32_h * 0x80;
        let lfs_ref_slot_alloc = Self::align_16k(lfs_ref_field_bytes);

        // LFSResult (`+0x0c10`, 1 slot).
        let lfs_res_raw = ((((ctu32_w * 0xa0) + 0x3f) & !0x3f) * ((h + 63) >> 6) + 0x400) << 2;
        let lfs_result_bytes = Self::align_16k(lfs_res_raw);

        // CodedData (`+0x0d50[0..2]`, 3 slots) & CodedHeader (`+0x0f50[0..2]`, 3 slots).
        let w32 = (w + 31) & !31;
        let frame_yuv = w32 * h * 3 / 2;
        let min_yuv = 640 * 480 * 3 / 2;
        let coded_data_slot_bytes = Self::align_16k(if frame_yuv > min_yuv { frame_yuv } else { min_yuv });
        let coded_hdr_slot_bytes = AVE_HDR_SLOT_BYTES;

        // Colocated (`+0x1130[0..1]`, 2 slots): `align16k(ctu32_w * ((ctu32_h + 1) & ~1) * 64)`.
        let colocated_slot_bytes = Self::align_16k(ctu32_w * ((ctu32_h + 1) & !1) * 64);

        // Single-slice `SNI` (`+0x1350`), `SNP` (`+0x1390`), `SND` (`+0x13d0`) (1 slot each on live
        // `t8132`), plus 2-slot `saSrcNeighborFwData[0..1]` at `+0x2520/+0x2530` (`§9.16.2`).
        let sni_raw = ctu32_w * 0xc0;
        let snp_raw = ctu32_w * 0x200;
        let snd_raw = ((((w + 31) >> 3) & !3) + 0x3f) & !0x3f;
        let snfw_raw = (((w * 2 + 0x3e) & !0x3f) + 0x7f) & !0x7f;
        let src_neighbor_info_bytes = Self::align_16k(if sni_raw > 0x4000 { sni_raw } else { 0x4000 });
        let src_neighbor_pixel_bytes = Self::align_16k(if snp_raw > 0x4000 { snp_raw } else { 0x4000 });
        let src_neighbor_data_bytes = Self::align_16k(if snd_raw > 0x4000 { snd_raw } else { 0x4000 });
        let src_neighbor_fw_data_bytes = Self::align_16k(if snfw_raw > 0x4000 { snfw_raw } else { 0x4000 });

        // EntropyCoding (`+0x1410, +0x1430, +0x1490, +0x14b0`, `2×2 = 4` slots):
        // Live `t8132` HEVC = `0x900 * ctu32_w * ((ctu32_h + 1) >> 1)` (`0x4_3800` @ 640×368,
        // `0x23_d000` @ 1080p, `0x8f_4000` @ 4K) + `ec_hdr = align128(h)`.
        let ec_rows = (ctu32_h + 1) >> 1;
        let ec_data_bytes = 0x900 * ctu32_w * ec_rows;
        let ec_hdr_bytes = (h + 0x7f) & !0x7f;
        let ec_slot_alloc = Self::align_16k(ec_data_bytes + ec_hdr_bytes);

        Self {
            aligned_w: w,
            aligned_h: h,
            ctu32_w,
            ctu32_h,
            state_bytes: 0x13_c000,
            recon_y_data_bytes: y_data,
            recon_y_hdr_bytes: y_hdr,
            recon_c_hdr_bytes: c_hdr,
            recon_c_data_bytes: c_data,
            recon_y_data_off,
            recon_slot_alloc,
            lfs_ref_field_bytes,
            lfs_ref_slot_alloc,
            lfs_result_bytes,
            coded_data_slot_bytes,
            coded_hdr_slot_bytes,
            colocated_slot_bytes,
            src_neighbor_info_bytes,
            src_neighbor_pixel_bytes,
            src_neighbor_data_bytes,
            src_neighbor_fw_data_bytes,
            ec_data_bytes,
            ec_hdr_bytes,
            ec_slot_alloc,
        }
    }

    pub const fn internal_pool_bytes(&self) -> usize {
        (self.state_bytes as usize)
            + 2 * (self.recon_slot_alloc as usize)
            + 2 * (self.lfs_ref_slot_alloc as usize)
            + (self.lfs_result_bytes as usize)
            + 2 * (self.colocated_slot_bytes as usize)
            + (self.src_neighbor_info_bytes as usize)
            + (self.src_neighbor_pixel_bytes as usize)
            + (self.src_neighbor_data_bytes as usize)
            + 2 * (self.src_neighbor_fw_data_bytes as usize)
            + 4 * (self.ec_slot_alloc as usize)
    }

    pub const fn total_pool_bytes(&self) -> usize {
        self.internal_pool_bytes()
            + 3 * (self.coded_data_slot_bytes as usize)
            + 3 * (self.coded_hdr_slot_bytes as usize)
    }

    /// Carves every internal `Start_HEVC` working buffer out of `pool_base_iova` and binds the
    /// caller's 3 bitstream and 3 header slots into [`AveStartAvcBuffers`].
    pub fn carve_from_pool(
        &self,
        pool_base_iova: u64,
        coded_data_iovas: [u64; 3],
        coded_hdr_iovas: [u64; 3],
    ) -> (AveStartAvcBuffers, usize) {
        let mut cur = pool_base_iova;
        let mut take = |bytes: u32| -> u64 {
            let at = cur;
            cur += u64::from((bytes + 0x3fff) & !0x3fff);
            at
        };
        let state_iova = take(self.state_bytes);
        let mut recon_meta_iovas = [0u64; 2];
        let mut recon_y_iovas = [0u64; 2];
        for i in 0..2 {
            let base = take(self.recon_slot_alloc);
            recon_meta_iovas[i] = base;
            recon_y_iovas[i] = base + u64::from(self.recon_y_data_off);
        }
        let aux20800_iovas = [take(self.lfs_ref_slot_alloc), take(self.lfs_ref_slot_alloc)];
        let pool14000_iova = take(self.lfs_result_bytes);
        let pool20000_iovas = [take(self.colocated_slot_bytes), take(self.colocated_slot_bytes)];
        let qp_map_iova = take(self.src_neighbor_info_bytes);
        let thumb_iova = take(self.src_neighbor_pixel_bytes);
        let meta_iova = take(self.src_neighbor_data_bytes);
        let sn_fw_data_iovas = [
            take(self.src_neighbor_fw_data_bytes),
            take(self.src_neighbor_fw_data_bytes),
        ];
        // `t8132` HEVC binds `2 × 2 = 4` EntropyCoding slots (`g = 0..2`, `p = 0..2`).
        let mut out_ring_iovas = [0u64; 8];
        let mut out_hdr_iovas = [0u64; 8];
        for i in 0..4 {
            let base = take(self.ec_slot_alloc);
            out_ring_iovas[i] = base;
            out_hdr_iovas[i] = base + u64::from(self.ec_data_bytes);
        }
        let used = (cur - pool_base_iova) as usize;
        (
            AveStartAvcBuffers {
                state_iova,
                state_len: self.state_bytes,
                recon_y_iovas,
                recon_meta_iovas,
                aux20800_iovas,
                pool14000_iova,
                me_pool_iovas: coded_data_iovas,
                aux_pool_iovas: coded_hdr_iovas,
                pool20000_iovas,
                qp_map_iova,
                sni_aux_iova: 0,
                thumb_iova,
                snp_aux_iova: 0,
                meta_iova,
                snd_aux_iova: 0,
                sn_fw_data_iovas,
                out_ring_iovas,
                out_hdr_iovas,
            },
            used,
        )
    }
}

/// Zero-allocation MSB-first ITU-T H.265 Exp-Golomb bit writer (`#![no_std]`).
struct HevcBitWriter<'a> {
    dst: &'a mut [u8],
    bit_pos: usize,
}

impl<'a> HevcBitWriter<'a> {
    fn new(dst: &'a mut [u8]) -> Self {
        dst.fill(0);
        Self { dst, bit_pos: 0 }
    }

    fn write_bit(&mut self, bit: u32) {
        let byte = self.bit_pos >> 3;
        if byte < self.dst.len() {
            if (bit & 1) != 0 {
                self.dst[byte] |= 1u8 << (7 - (self.bit_pos & 7));
            }
            self.bit_pos += 1;
        }
    }

    fn write_bits(&mut self, val: u32, count: u32) {
        for i in (0..count).rev() {
            self.write_bit((val >> i) & 1);
        }
    }

    fn write_ue(&mut self, val: u32) {
        let code = u64::from(val) + 1;
        let bits = 64 - code.leading_zeros();
        for _ in 0..(bits - 1) {
            self.write_bit(0);
        }
        for i in (0..bits).rev() {
            self.write_bit(((code >> i) & 1) as u32);
        }
    }

    fn write_se(&mut self, val: i32) {
        let mapped = if val <= 0 {
            ((-val) as u32).saturating_mul(2)
        } else {
            (val as u32).saturating_mul(2).saturating_sub(1)
        };
        self.write_ue(mapped);
    }

    fn write_rbsp_trailing(&mut self) -> usize {
        self.write_bit(1);
        while (self.bit_pos & 7) != 0 {
            self.write_bit(0);
        }
        self.bit_pos >> 3
    }

    /// Writes `profile_tier_level(1, 0)` (8-bit 4:2:0 Main Profile, Main Tier, progressive frame-only),
    /// matching live `t8132` HEVC bitstreams byte-for-byte.
    fn write_ptl_main(&mut self, level_idc: u8) {
        self.write_bits(0, 2); // general_profile_space = 0
        self.write_bit(0);     // general_tier_flag = 0 (Main tier)
        self.write_bits(1, 5); // general_profile_idc = 1 (Main)
        // general_profile_compatibility_flag[0..32]: bits 1 (Main) & 2 (Main10) -> 0x6000_0000.
        self.write_bits(0x6000_0000, 32);
        self.write_bit(1); // general_progressive_source_flag = 1
        self.write_bit(0); // general_interlaced_source_flag = 0
        self.write_bit(1); // general_non_packed_constraint_flag = 1
        self.write_bit(1); // general_frame_only_constraint_flag = 1
        // 44 reserved zero bits (44 = 22 + 22).
        self.write_bits(0, 22);
        self.write_bits(0, 22);
        self.write_bits(u32::from(level_idc), 8);
    }
}

fn append_hevc_annexb_nalu(nal_type: u8, rbsp: &[u8], out: &mut [u8], pos: &mut usize) -> Option<u32> {
    if *pos + 6 > out.len() {
        return None;
    }
    out[*pos..*pos + 4].copy_from_slice(&[0, 0, 0, 1]);
    out[*pos + 4] = (nal_type & 0x3f) << 1;
    out[*pos + 5] = 0x01; // nuh_layer_id = 0, nuh_temporal_id_plus1 = 1
    *pos += 6;
    let mut zeros = 0u32;
    let mut epb_count = 0u32;
    for &b in rbsp {
        if zeros >= 2 && b <= 3 {
            if *pos >= out.len() {
                return None;
            }
            out[*pos] = 0x03;
            *pos += 1;
            epb_count += 1;
            zeros = 0;
        }
        if *pos >= out.len() {
            return None;
        }
        out[*pos] = b;
        *pos += 1;
        zeros = if b == 0 { zeros + 1 } else { 0 };
    }
    Some(epb_count)
}

/// Encoded individual Annex-B HEVC `VPS`, `SPS`, and `PPS` NALUs (`00 00 00 01 40/42/44 01 ...`)
/// matching live `t8132` hardware HEVC bitstreams byte-for-byte (`§9.16.3`).
#[derive(Clone, Copy, Debug)]
pub struct AveHevcParamSets {
    pub vps: [u8; 64],
    pub vps_len: usize,
    pub vps_epb_count: u32,
    pub sps: [u8; 96],
    pub sps_len: usize,
    pub sps_epb_count: u32,
    pub pps: [u8; 64],
    pub pps_len: usize,
    pub pps_epb_count: u32,
}

impl AveHevcParamSets {
    /// Synthesizes standards-exact Annex-B `VPS + SPS + PPS` matching live `t8132` `Start_HEVC`
    /// (`32×32` CTU, `depth_inter=1`, `depth_intra=0`, `amp=0`, `diff_cu_qp_delta_depth=2`,
    /// 4 short-term RPS entries `nn=[4,1,2,3]`, `lists_modification_present=1`, `§9.16.3`).
    pub fn build(width: u32, height: u32, fps: u32, sao_enabled: bool) -> Self {
        Self::with_prediction_tools(width, height, fps, sao_enabled, true)
    }

    fn with_prediction_tools(width: u32, height: u32, fps: u32, sao_enabled: bool, prediction_tools: bool) -> Self {
        let (_, level_idc) = ave_hevc_level(width, height, fps);
        let aligned_w = (width + 15) & !15;
        let aligned_h = (height + 15) & !15;
        let crop_right = aligned_w.saturating_sub(width) / 2;
        let crop_bottom = aligned_h.saturating_sub(height) / 2;
        let has_crop = crop_right != 0 || crop_bottom != 0;

        // 1. VPS (nal_unit_type = 32 -> 0x40 0x01)
        let mut vps_rbsp = [0u8; 48];
        let vps_rbsp_len = {
            let mut bw = HevcBitWriter::new(&mut vps_rbsp);
            bw.write_bits(0, 4);       // vps_video_parameter_set_id = 0
            bw.write_bit(1);           // vps_base_layer_internal_flag = 1
            bw.write_bit(1);           // vps_base_layer_available_flag = 1
            bw.write_bits(0, 6);       // vps_max_layers_minus1 = 0
            bw.write_bits(0, 3);       // vps_max_sub_layers_minus1 = 0
            bw.write_bit(1);           // vps_temporal_id_nesting_flag = 1
            bw.write_bits(0xffff, 16); // vps_reserved_0xffff_16bits
            bw.write_ptl_main(level_idc);
            bw.write_bit(0);           // vps_sub_layer_ordering_info_present_flag = 0
            bw.write_ue(4);            // vps_max_dec_pic_buffering_minus1[0] = 4 (t8132 live match)
            bw.write_ue(0);            // vps_max_num_reorder_pics[0] = 0
            bw.write_ue(0);            // vps_max_latency_increase_plus1[0] = 0
            bw.write_bits(0, 6);       // vps_max_layer_id = 0
            bw.write_ue(0);            // vps_num_layer_sets_minus1 = 0
            bw.write_bit(0);           // vps_timing_info_present_flag = 0
            bw.write_bit(0);           // vps_extension_flag = 0
            bw.write_rbsp_trailing()
        };

        // 2. SPS (nal_unit_type = 33 -> 0x42 0x01)
        let mut sps_rbsp = [0u8; 64];
        let sps_rbsp_len = {
            let mut bw = HevcBitWriter::new(&mut sps_rbsp);
            bw.write_bits(0, 4); // sps_video_parameter_set_id = 0
            bw.write_bits(0, 3); // sps_max_sub_layers_minus1 = 0
            bw.write_bit(1);     // sps_temporal_id_nesting_flag = 1
            bw.write_ptl_main(level_idc);
            bw.write_ue(0); // sps_seq_parameter_set_id = 0
            bw.write_ue(1); // chroma_format_idc = 1 (4:2:0)
            bw.write_ue(aligned_w);
            bw.write_ue(aligned_h);
            bw.write_bit(u32::from(has_crop));
            if has_crop {
                bw.write_ue(0);
                bw.write_ue(crop_right);
                bw.write_ue(0);
                bw.write_ue(crop_bottom);
            }
            bw.write_ue(0); // bit_depth_luma_minus8 = 0
            bw.write_ue(0); // bit_depth_chroma_minus8 = 0
            bw.write_ue(AVE_HEVC_LOG2_MAX_POC_LSB_MINUS4); // 7 -> 11-bit POC
            bw.write_bit(0); // sps_sub_layer_ordering_info_present_flag = 0
            bw.write_ue(4);  // sps_max_dec_pic_buffering_minus1[0] = 4 (t8132 live match)
            bw.write_ue(0);  // sps_max_num_reorder_pics[0] = 0
            bw.write_ue(0);  // sps_max_latency_increase_plus1[0] = 0
            bw.write_ue(0);  // log2_min_luma_coding_block_size_minus3 = 0 (8x8)
            bw.write_ue(2);  // log2_diff_max_min_luma_coding_block_size = 2 (32x32 CTU on t8132!)
            bw.write_ue(0);  // log2_min_luma_transform_block_size_minus2 = 0 (4x4)
            bw.write_ue(3);  // log2_diff_max_min_luma_transform_block_size = 3 (32x32)
            bw.write_ue(1);  // max_transform_hierarchy_depth_inter = 1
            bw.write_ue(0);  // max_transform_hierarchy_depth_intra = 0
            bw.write_bit(1); // scaling_list_enabled_flag = 1
            bw.write_bit(0); // sps_scaling_list_data_present_flag = 0 (default matrices)
            bw.write_bit(0); // amp_enabled_flag = 0 (unsupported on t8132)
            bw.write_bit(u32::from(sao_enabled)); // sample_adaptive_offset_enabled_flag
            bw.write_bit(0); // pcm_enabled_flag = 0
            // 4 short-term RPS entries (`nn = [4, 1, 2, 3]`, all `delta_poc_s0_minus1 = 0, used = 1`)
            // matching live `t8132` `HEVC_RPS_Ext` and firmware-generated slice headers!
            bw.write_ue(4);
            for (idx, nn) in [4u32, 1, 2, 3].into_iter().enumerate() {
                if idx > 0 {
                    bw.write_bit(0); // inter_ref_pic_set_prediction_flag = 0
                }
                bw.write_ue(nn);
                bw.write_ue(0); // num_positive_pics = 0
                for _ in 0..nn {
                    bw.write_ue(0); // delta_poc_s0_minus1 = 0 (stride -1)
                    bw.write_bit(1); // used_by_curr_pic_s0_flag = 1
                }
            }
            bw.write_bit(0); // long_term_ref_pics_present_flag = 0
            bw.write_bit(1); // sps_temporal_mvp_enabled_flag = 1
            bw.write_bit(0); // strong_intra_smoothing_enabled_flag = 0
            bw.write_bit(0); // vui_parameters_present_flag = 0
            bw.write_bit(0); // sps_extension_present_flag = 0
            bw.write_rbsp_trailing()
        };

        // 3. PPS (nal_unit_type = 34 -> 0x44 0x01)
        let mut pps_rbsp = [0u8; 32];
        let pps_rbsp_len = {
            let mut bw = HevcBitWriter::new(&mut pps_rbsp);
            bw.write_ue(0);  // pps_pic_parameter_set_id = 0
            bw.write_ue(0);  // pps_seq_parameter_set_id = 0
            bw.write_bit(0); // dependent_slice_segments_enabled_flag = 0
            bw.write_bit(0); // output_flag_present_flag = 0
            bw.write_bits(0, 3); // num_extra_slice_header_bits = 0
            bw.write_bit(0); // sign_data_hiding_enabled_flag = 0
            bw.write_bit(0); // cabac_init_present_flag = 0
            bw.write_ue(0);  // num_ref_idx_l0_default_active_minus1 = 0
            bw.write_ue(0);  // num_ref_idx_l1_default_active_minus1 = 0
            bw.write_se(0);  // init_qp_minus26 = 0
            bw.write_bit(0); // constrained_intra_pred_flag = 0
            bw.write_bit(0); // transform_skip_enabled_flag = 0
            bw.write_bit(1); // cu_qp_delta_enabled_flag = 1
            bw.write_ue(2);  // diff_cu_qp_delta_depth = 2 (32x32 -> 8x8 on t8132)
            bw.write_se(0);  // pps_cb_qp_offset = 0
            bw.write_se(0);  // pps_cr_qp_offset = 0
            bw.write_bit(0); // pps_slice_chroma_qp_offsets_present_flag = 0
            bw.write_bit(u32::from(prediction_tools)); // weighted_pred_flag
            bw.write_bit(0); // weighted_bipred_flag = 0
            bw.write_bit(0); // transquant_bypass_enabled_flag = 0
            bw.write_bit(0); // tiles_enabled_flag = 0
            bw.write_bit(1); // entropy_coding_sync_enabled_flag = 1 (WPP)
            bw.write_bit(0); // pps_loop_filter_across_slices_enabled_flag = 0
            bw.write_bit(1); // deblocking_filter_control_present_flag = 1
            bw.write_bit(0); // deblocking_filter_override_enabled_flag = 0
            bw.write_bit(0); // pps_deblocking_filter_disabled_flag = 0
            bw.write_se(0);  // pps_beta_offset_div2 = 0
            bw.write_se(0);  // pps_tc_offset_div2 = 0
            bw.write_bit(0); // pps_scaling_list_data_present_flag = 0
            bw.write_bit(u32::from(prediction_tools)); // lists_modification_present_flag
            bw.write_ue(0);  // log2_parallel_merge_level_minus2 = 0
            bw.write_bit(0); // slice_segment_header_extension_present_flag = 0
            bw.write_bit(0); // pps_extension_present_flag = 0
            bw.write_rbsp_trailing()
        };

        let mut vps = [0u8; 64];
        let mut vps_len = 0usize;
        let vps_epb_count = append_hevc_annexb_nalu(32, &vps_rbsp[..vps_rbsp_len], &mut vps, &mut vps_len).unwrap_or(0);

        let mut sps = [0u8; 96];
        let mut sps_len = 0usize;
        let sps_epb_count = append_hevc_annexb_nalu(33, &sps_rbsp[..sps_rbsp_len], &mut sps, &mut sps_len).unwrap_or(0);

        let mut pps = [0u8; 64];
        let mut pps_len = 0usize;
        let pps_epb_count = append_hevc_annexb_nalu(34, &pps_rbsp[..pps_rbsp_len], &mut pps, &mut pps_len).unwrap_or(0);

        Self { vps, vps_len, vps_epb_count, sps, sps_len, sps_epb_count, pps, pps_len, pps_epb_count }
    }

    /// Concatenates `VPS + SPS + PPS` into `dst` for prepending before HEVC IDR keyframes.
    pub fn write_combined(&self, dst: &mut [u8]) -> usize {
        let total = self.vps_len + self.sps_len + self.pps_len;
        if total > dst.len() {
            return 0;
        }
        dst[..self.vps_len].copy_from_slice(&self.vps[..self.vps_len]);
        let s_off = self.vps_len;
        dst[s_off..s_off + self.sps_len].copy_from_slice(&self.sps[..self.sps_len]);
        let p_off = s_off + self.sps_len;
        dst[p_off..p_off + self.pps_len].copy_from_slice(&self.pps[..self.pps_len]);
        total
    }
}

/// The autonomous AVE P slice has no weight table or list modification syntax.
/// Advertising either tool shifts the decoder's read of the WPP entry points.
pub fn write_ave_hevc_vps_sps_pps_annexb(
    width: u32,
    height: u32,
    fps: u32,
    sao_enabled: bool,
    dst: &mut [u8],
) -> usize {
    AveHevcParamSets::with_prediction_tools(width, height, fps, sao_enabled, false).write_combined(dst)
}

/// The autonomous header numbers P pictures independently of IDRs. An IDR
/// starts HEVC picture order at zero, so the first P follows it at one.
/// Track only emitted pictures. The four SPS RPS entries refer to the
/// previous 4, 1, 2 and 3 pictures, respectively.
#[derive(Default)]
pub struct HevcPictureOrder {
    since_idr: u32,
}

impl HevcPictureOrder {
    /// One first-slice header from the low-latency, single-slice session.
    pub fn finish(&mut self, header: &mut [u8], key: bool) -> bool {
        let Some(nal) = header.strip_prefix(&[0, 0, 0, 1]) else { return false };
        if key {
            if !matches!(nal, [0x28 | 0x26, 1, ..]) { return false; }
            self.since_idr = 0;
            return true;
        }
        // TRAIL_R, temporal_id 0, first_slice=1, pps_id=0, type=P, then
        // 11-bit POC and a two-bit SPS index. No start-code escape can
        // occur here because the bytes on both sides of POC are nonzero.
        if !matches!(nal, [2, 1, a, _, b, ..] if a & 0xf8 == 0xd0 && b & 0x80 != 0) {
            return false;
        }
        self.since_idr = self.since_idr.saturating_add(1);
        let poc = (self.since_idr & 0x7ff) as u16;
        let rps = if self.since_idr < 4 { self.since_idr as u8 } else { 0 };
        header[6..8].copy_from_slice(&(0xd000 | poc).to_be_bytes());
        header[8] = (header[8] & !0x60) | (rps << 5);
        true
    }
}

/// Writes live-verified `t8132` `ProfileTierLevel` at `struct_base + 0x18..+0x53` (`VPS`/`SPS`
/// share identical PTL field offsets, with `LevelEnum` at `+0x50`).
fn write_hevc_ptl(ring: &impl DmaMem, struct_base: usize, level_enum: u32, is_vps: bool) {
    ring.w32(struct_base + 0x18, 1);           // TierEnum = Main (1)
    ring.w32(struct_base + 0x1c, 1);           // ProfileEnum = Main (1)
    ring.w32(struct_base + 0x20, 0x0001_0100); // compat[1]=1, compat[2]=1 (0x6000_0000)
    ring.w32(struct_base + 0x40, 0x0101_0001); // progressive=1, !interlaced, non_packed=1, frame_only=1
    ring.w32(struct_base + 0x44, if is_vps { 0x0101_0101 } else { 0x0101_0000 });
    ring.w32(struct_base + 0x48, 1);
    ring.w32(struct_base + 0x50, level_enum);
}

/// Writes one `Start_HEVC` (`cmd = 6`, `codec = 2`, `0x1_3f28` B) command at `ring + base`,
/// matching live `t8132` hardware DRAM captures word-for-word (`§9.16.3`).
pub fn write_ave_start_hevc(
    ring: &impl DmaMem,
    base: usize,
    cfg: &AveSessionConfig,
    bufs: &AveStartAvcBuffers,
    cookie: u64,
    session_handle: u64,
) -> Result<(), AveError> {
    cfg.validate()?;
    if cfg.codec != AveCodec::Hevc || base + AVE_CMD_START_HEVC_BYTES as usize > ring.len() {
        return Err(AveError::InvalidSurface);
    }
    zero_dma(ring, base, AVE_CMD_START_HEVC_BYTES as usize);
    write_ave_cmd_header(ring, base, AVE_CMD_START_AVC, u32::from(AVE_CMD_START_AVC), cookie, session_handle, AveCodec::Hevc, 0x36)?;
    ring.w32(base + 0x0024, 0xc8);
    ring.w32(base + 0x002c, 0x01e0);

    let layout = AveStartHevcLayout::for_resolution(cfg.width, cfg.height);
    let aligned_w = layout.aligned_w;
    let aligned_h = layout.aligned_h;
    let (bitrate_bps, qp) = match cfg.rate_control {
        AveRateControl::Cbr { kbps } => (kbps.saturating_mul(1000), 26u32),
        AveRateControl::Vbr { target_kbps, .. } => (target_kbps.saturating_mul(1000), 26u32),
        AveRateControl::ConstantQp { qp } => (0u32, u32::from(qp)),
    };
    let fps = (cfg.fps_num / cfg.fps_den.max(1)).max(1);
    let (level_enum, _) = ave_hevc_level(cfg.width, cfg.height, fps);
    let crop_right = aligned_w.saturating_sub(cfg.width) / 2;
    let crop_bottom = aligned_h.saturating_sub(cfg.height) / 2;
    let has_crop = u32::from(crop_right != 0 || crop_bottom != 0);

    // Common `FwClient` + `VideoParams` (`+0x0048..+0x0367`, live-verified `t8132` HEVC values).
    write_u64_le(ring, base + 0x0048, bufs.state_iova);
    ring.w32(base + 0x0050, bufs.state_len);
    ring.w32(base + 0x0078, 0x100);
    ring.w32(base + 0x007c, 1);
    ring.w32(base + 0x0094, 0x36);
    ring.w32(base + 0x00c0, 2); // HEVC = 2 (H.264 = 1)
    for off in [0x00c4usize, 0x00c8, 0x00cc, 0x00d0] {
        ring.w32(base + off, 1);
    }

    ring.w32(base + 0x0208, 1);
    ring.w32(base + 0x0214, 0x39d);
    ring.w32(base + 0x0218, AVE_CHIP_ID_T8132);
    ring.w32(base + 0x0220, fps);
    ring.w32(base + 0x0234, 1);
    ring.w32(base + 0x0238, bitrate_bps);
    ring.w32(base + 0x0240, qp);
    ring.w32(base + 0x0244, qp);
    ring.w32(base + 0x0248, qp);
    ring.w32(base + 0x028c, 0x3ff0_0000);
    ring.w32(base + 0x0294, 0x3fe0_0000);
    ring.w32(base + 0x029c, 0x30);
    ring.w32(base + 0x02a0, 0x200);
    ring.w32(base + 0x02ac, 1);
    ring.w32(base + 0x02b4, 1);
    ring.w32(base + 0x02b8, fps);
    ring.w32(base + 0x02c4, 0xbff0_0000);
    ring.w32(base + 0x02cc, 0xbff0_0000);
    ring.w32(base + 0x02d0, 1);
    ring.w32(base + 0x02e4, 1);
    ring.w32(base + 0x02f4, 1);
    ring.w32(base + 0x02f8, 1);
    ring.w32(base + 0x02fc, cfg.max_lookahead);
    // T8132's static-area bitmap fails on the first frame at 120 × 75 CTUs.
    // Keep the other tools and the full picture. Use that analysis only within
    // the verified 3840 × 2160 CTU budget (120 × 68, including padding).
    let tools = if layout.ctu32_w * layout.ctu32_h > 120 * 68 { 0x776 & !0x40 } else { 0x776 };
    ring.w32(base + 0x0300, tools);
    ring.w32(base + 0x030c, 0x30);
    ring.w32(base + 0x0310, fps);
    ring.w32(base + 0x0320, 1);
    ring.w32(base + 0x0338, 0xffff_ffff);
    ring.w32(base + 0x033c, 0xffff_ffff);

    // 11-buffer DVA table (`+0x0368..+0x253f`, live-verified `t8132` HEVC offsets).
    ring.w32(base + 0x0368, aligned_w);
    ring.w32(base + 0x036c, aligned_h);
    ring.w32(base + 0x0370, 0x0200_0002); // HEVC codec tag in byte +0x373 (`H.264 = 0x2`)

    for i in 0..2 {
        let off = base + 0x0390 + i * 0x20;
        write_u64_le(ring, off, bufs.recon_y_iovas[i]);
        ring.w32(off + 0x08, layout.recon_y_data_bytes);
        write_u64_le(ring, off + 0x10, bufs.recon_meta_iovas[i]);
        ring.w32(off + 0x18, layout.recon_y_hdr_bytes);
    }
    for i in 0..2 {
        let off = base + 0x07d0 + i * 0x20;
        write_u64_le(ring, off, bufs.aux20800_iovas[i]);
        ring.w32(off + 0x08, layout.lfs_ref_field_bytes);
        write_u64_le(ring, off + 0x10, bufs.aux20800_iovas[i]);
    }
    write_u64_le(ring, base + 0x0c10, bufs.pool14000_iova);
    ring.w32(base + 0x0c18, layout.lfs_result_bytes);
    for i in 0..3 {
        write_u64_le(ring, base + 0x0d50 + i * 0x10, bufs.me_pool_iovas[i]);
        ring.w32(base + 0x0d58 + i * 0x10, layout.coded_data_slot_bytes);
        write_u64_le(ring, base + 0x0f50 + i * 0x10, bufs.aux_pool_iovas[i]);
        ring.w32(base + 0x0f58 + i * 0x10, layout.coded_hdr_slot_bytes);
    }
    for i in 0..2 {
        write_u64_le(ring, base + 0x1130 + i * 0x10, bufs.pool20000_iovas[i]);
        ring.w32(base + 0x1138 + i * 0x10, layout.colocated_slot_bytes);
    }
    write_u64_le(ring, base + 0x1350, bufs.qp_map_iova);
    ring.w32(base + 0x1358, layout.src_neighbor_info_bytes);
    write_u64_le(ring, base + 0x1390, bufs.thumb_iova);
    ring.w32(base + 0x1398, layout.src_neighbor_pixel_bytes);
    write_u64_le(ring, base + 0x13d0, bufs.meta_iova);
    ring.w32(base + 0x13d8, layout.src_neighbor_data_bytes);

    // `2 × 2 = 4` EntropyCoding slots (`+0x1410, +0x1430, +0x1490, +0x14b0`, live-verified `t8132`).
    for g in 0..2 {
        let gbase = base + 0x1410 + g * 0x80;
        for p in 0..2 {
            let idx = g * 2 + p;
            let poff = gbase + p * 0x20;
            write_u64_le(ring, poff, bufs.out_ring_iovas[idx]);
            ring.w32(poff + 0x08, layout.ec_data_bytes);
            write_u64_le(ring, poff + 0x10, bufs.out_hdr_iovas[idx]);
            ring.w32(poff + 0x18, layout.ec_hdr_bytes);
        }
    }

    // `saSrcNeighborFwData[0..1]` at live-verified `+0x2520/+0x2530` (NOT `+0x2540/+0x2550`!).
    for i in 0..2 {
        if bufs.sn_fw_data_iovas[i] != 0 {
            write_u64_le(ring, base + 0x2520 + i * 0x10, bufs.sn_fw_data_iovas[i]);
            ring.w32(base + 0x2528 + i * 0x10, layout.src_neighbor_fw_data_bytes);
        }
    }

    // `sSliceMap` & HEVC encoder control block (`+0x2580..+0x27c7`, live-verified `t8132`).
    ring.w32(base + 0x2580, 0x0100_0004);
    ring.w32(base + 0x2584, 0x0000_0100);
    ring.w32(base + 0x2588, 2);
    ring.w32(base + 0x2594, 1);
    ring.w32(base + 0x2598, 8);
    ring.w32(base + 0x259c, 1);
    ring.w32(base + 0x25a4, 0x100);
    ring.w32(base + 0x25cc, 1);
    ring.w32(base + 0x25d4, 1);
    ring.w32(base + 0x25dc, aligned_h);
    ring.w32(base + 0x26dc, 4);
    ring.w32(base + 0x26e0, 0x000a_0000);
    ring.w32(base + 0x26f8, 0x15);
    ring.w32(base + 0x26fc, 0x15);
    ring.w32(base + 0x2700, 2);
    ring.w32(base + 0x2704, 1);
    ring.w32(base + 0x2708, 1);
    ring.w32(base + 0x270c, 2);
    ring.w32(base + 0x2710, 1);
    ring.w32(base + 0x2734, 1);
    ring.w32(base + 0x2738, 0x10);
    ring.w32(base + 0x27c0, 8);

    // 1. `HEVC_VPS` (`+0x291c`, live-verified `t8132` struct fields; raw Annex-B slots stay 0).
    let vps = base + AVE_HEVC_VPS_OFF;
    ring.w32(vps + 0x0004, 0x0000_0101); // base_layer_internal=1, base_layer_available=1
    ring.w32(vps + 0x0010, 1);           // temporal_id_nesting_flag=1
    write_hevc_ptl(ring, vps, level_enum, true);
    for off in (0x0170usize..=0x0188).step_by(4) {
        ring.w32(vps + off, 0x0101_0101);
    }
    ring.w32(vps + 0x018c, 0x0000_0101);
    ring.w32(vps + 0x01a0, 0x0101_0101);
    ring.w32(vps + 0x01a4, 0x0000_0101);
    for i in 0..7usize {
        ring.w32(vps + 0x051c + i * 4, 4); // max_dec_pic_buffering_minus1[0..7] = 4
    }
    ring.w32(vps + 0x097c, 0x03e9);
    ring.w32(vps + 0x0980, 0x5dc0);

    // 2. `HEVC_SPS[0]` (`+0x58e8`, live-verified `t8132` struct fields including `ctu32_w/h`).
    let sps = base + AVE_HEVC_SPS_OFF;
    ring.w32(sps + 0x0010, 1);
    write_hevc_ptl(ring, sps, level_enum, false);
    ring.w32(sps + 0x01c4, 1); // chroma_format_idc = 4:2:0
    ring.w32(sps + 0x01cc, aligned_w);
    ring.w32(sps + 0x01d0, aligned_h);
    ring.w32(sps + 0x01d4, layout.ctu32_w); // CRITICAL: `ctu32_w` (`20` / `60` / `120`)!
    ring.w32(sps + 0x01d8, layout.ctu32_h); // CRITICAL: `ctu32_h` (`12` / `34` / `68`)!
    ring.w32(sps + 0x01dc, has_crop);
    if has_crop != 0 {
        ring.w32(sps + 0x01e4, crop_right);
        ring.w32(sps + 0x01ec, crop_bottom);
    }
    ring.w32(sps + 0x01f8, AVE_HEVC_LOG2_MAX_POC_LSB_MINUS4);
    for i in 0..7usize {
        ring.w32(sps + 0x0200 + i * 4, 4);
    }
    ring.w32(sps + 0x0258, 2); // 32x32 CTU
    ring.w32(sps + 0x0260, 3); // 32x32 max TB
    ring.w32(sps + 0x0264, 1); // depth_inter = 1
    ring.w32(sps + 0x026c, 1); // scaling_list_enabled = 1
    ring.w32(sps + 0x1b18, 0x0000_0100); // amp=0, sao=1, pcm=0
    ring.w32(sps + 0x1b1c, 7);
    ring.w32(sps + 0x1b20, 7);
    ring.w32(sps + 0x1b24, 1);
    ring.w32(sps + 0x1b2c, 1);
    ring.w32(sps + 0x1bb4, 1); // sps_temporal_mvp_enabled = 1
    // Live-verified VUI/HRD internal defaults (`vui_parameters_present = 0`).
    ring.w32(sps + 0x1bc8, 0x0000_0100);
    ring.w32(sps + 0x1bcc, 5);
    ring.w32(sps + 0x1bd4, 1);
    ring.w32(sps + 0x1bd8, 2);
    ring.w32(sps + 0x1bdc, 2);
    ring.w32(sps + 0x1be0, 2);
    ring.w32(sps + 0x1c08, 0x03e9);
    ring.w32(sps + 0x1c0c, 0x5dc0);
    ring.w32(sps + 0x1c18, 0x0000_0101);
    ring.w32(sps + 0x1c1c, 1);
    ring.w32(sps + 0x1c20, 3);
    ring.w32(sps + 0x1c24, 5);
    ring.w32(sps + 0x1c28, 0x17);
    ring.w32(sps + 0x1c2c, 0x17);
    ring.w32(sps + 0x1c30, 0x17);
    let hrd_rate_m1 = (bitrate_bps.max(3_125_000) / 64).saturating_sub(1);
    ring.w32(sps + 0x1c3c, hrd_rate_m1);
    ring.w32(sps + 0x1c40, hrd_rate_m1);
    ring.w32(sps + 0x1c70, 0x0000_0100);

    // 3. `HEVC_PPS[0]` (`+0x95e0`, live-verified `t8132` struct fields).
    let pps = base + AVE_HEVC_PPS_OFF;
    ring.w32(pps + 0x0028, 0x0001_0000); // cu_qp_delta_enabled (+0x2a) = 1
    ring.w32(pps + 0x002c, 2);           // diff_cu_qp_delta_depth = 2
    for off in (0x0034usize..=0x004c).step_by(4) {
        ring.w32(pps + off, 0xffff_fff3); // -13
    }
    for off in (0x0054usize..=0x006c).step_by(4) {
        ring.w32(pps + off, 0xffff_fff3); // -13
    }
    ring.w32(pps + 0x0074, 0x0000_0100); // entropy_coding_sync/WPP (+0x75) = 1
    ring.w32(pps + 0x0884, 0x0001_0000); // lists_modification/deblock control (+0x886) = 1
    ring.w32(pps + 0x2154, 2);
    ring.w32(pps + 0x2194, 1);

    // 4. `HEVC_RPS_Ext` (`+0xe120`, 4 short-term RPS entries `nn = [4, 1, 2, 3]` with `DeltaPocS0`
    //    AND `AbsDeltaPocS0` at `+0x120`, plus live-verified encoder-pipe tail enables at `+0x13ef4..+0x13f00`).
    let ext = base + AVE_HEVC_RPS_EXT_OFF;
    ring.w32(ext, 4); // num_short_term_ref_pic_sets = 4
    for (idx, nn) in [4u32, 1, 2, 3].into_iter().enumerate() {
        let s = ext + 0x0004 + idx * 0x0164;
        ring.w32(s + 0x0030, nn);
        ring.w32(s + 0x00b8, nn);
        ring.w32(s + 0x0160, nn);
        for j in 0..(nn as usize) {
            ring.write(s + 0x0058 + j, &[1u8]);
            ring.write(s + 0x00c0 + j, &[1u8]);
            ring.w32(s + 0x00e0 + j * 4, (-(j as i32 + 1)) as u32);
            ring.w32(s + 0x0120 + j * 4, (j as u32) + 1);
        }
    }
    ring.w32(base + 0x13ef4, 1);
    ring.w32(base + 0x13ef8, 1); // CRITICAL: HEVC encoder-pipe tail enable #1
    ring.w32(base + 0x13f00, 1); // CRITICAL: HEVC encoder-pipe tail enable #2
    Ok(())
}

/// Writes one `Process_HEVC` (`cmd = 8`, `codec = 2`, `0xb1bc` B) frame job at `ring + base`,
/// matching live `t8132` hardware telemetry word-for-word (`§9.16.4`).
///
/// The frame is assembled in `staging` (cached RAM of at least
/// [`AVE_CMD_PROCESS_HEVC_ZERO_BYTES`], reused across frames) and published with one ring
/// write. The previous frame's rate-control feedback is read with one read.
#[allow(clippy::too_many_arguments)]
pub fn write_ave_process_hevc(
    ring: &impl DmaMem,
    base: usize,
    staging: &mut [u8],
    cfg: &AveSessionConfig,
    job: &AveEncodeJob,
    coded_hdr_iova: u64,
    slice_hdr_iova: u64,
    frame_num: u32,
    frame_slot_idx: u32,
    prev_coded_hdr: Option<&impl DmaMem>,
    cookie: u64,
    session_handle: u64,
) -> Result<(), AveError> {
    cfg.validate()?;
    job.input.validate()?;
    if cfg.codec != AveCodec::Hevc
        || frame_slot_idx > 29
        || (job.input.y_stride & 0x3f) != 0
        || (job.input.uv_stride & 0x3f) != 0
        || job.bitstream_iova == 0
        || job.bitstream_capacity == 0
        || coded_hdr_iova == 0
        || slice_hdr_iova == 0
        || base + AVE_CMD_PROCESS_HEVC_ZERO_BYTES > ring.len()
        || staging.len() < AVE_CMD_PROCESS_HEVC_ZERO_BYTES
    {
        return Err(AveError::InvalidSurface);
    }
    let cmd = &mut staging[..AVE_CMD_PROCESS_HEVC_ZERO_BYTES];
    let staged = CachedCmd { bus: ring.bus().wrapping_add(base as u64), bytes: Cell::from_mut(cmd).as_slice_of_cells() };
    fill_ave_process_hevc(&staged, 0, cfg, job, coded_hdr_iova, slice_hdr_iova, frame_num, frame_slot_idx,
        prev_coded_hdr, cookie, session_handle)?;
    ring.write(base, cmd);
    Ok(())
}

/// Every `Process_HEVC` field of one validated frame, written at `cmd + base`.
#[allow(clippy::too_many_arguments)]
fn fill_ave_process_hevc(
    ring: &impl DmaMem,
    base: usize,
    cfg: &AveSessionConfig,
    job: &AveEncodeJob,
    coded_hdr_iova: u64,
    slice_hdr_iova: u64,
    frame_num: u32,
    frame_slot_idx: u32,
    prev_coded_hdr: Option<&impl DmaMem>,
    cookie: u64,
    session_handle: u64,
) -> Result<(), AveError> {
    zero_dma(ring, base, AVE_CMD_PROCESS_HEVC_ZERO_BYTES);
    write_ave_cmd_header(
        ring,
        base,
        AVE_CMD_PROCESS_AVC,
        0x15 + frame_slot_idx,
        cookie,
        session_handle,
        AveCodec::Hevc,
        0x36,
    )?;
    // Live-verified `t8132` `Process_HEVC` header (`§9.16.4`): `+0x24 = 0`, `+0x2c = 0x0020`, `+0x30 = 0x02c4_0200`.
    ring.w32(base + 0x0024, 0);
    ring.w32(base + 0x002c, 0x0020);
    write_u64_le(ring, base + 0x0030, 0x02c4_0200);

    // Block 0 (`+0x0048`, `0x954` B): copy previous frame's RC feedback if provided.
    if let Some(prev) = prev_coded_hdr {
        if prev.len() >= AVE_CODED_HEADER_RC_OFF + AVE_RC_FEEDBACK_BYTES {
            let mut feedback = [0u8; AVE_RC_FEEDBACK_BYTES];
            prev.read(AVE_CODED_HEADER_RC_OFF, &mut feedback);
            ring.write(base + 0x0048, &feedback);
        }
    }

    let fps = (cfg.fps_num / cfg.fps_den.max(1)).max(1);
    let bitrate_bps = match cfg.rate_control {
        AveRateControl::Cbr { kbps } => kbps.saturating_mul(1000),
        AveRateControl::Vbr { target_kbps, .. } => target_kbps.saturating_mul(1000),
        AveRateControl::ConstantQp { .. } => 1_500_000,
    };

    // Block 1 (`+0x09a8..+0x1587`, live-verified `t8132` `Process_HEVC`, `§9.16.4`):
    // Firmware-autonomous HEVC slice-header generation + 256-slot output slice-header DVA table.
    ring.w32(base + 0x09a8, 1);
    ring.w32(base + 0x09b8, 2);
    ring.w32(base + 0x0ab8, 0x0001_0100);
    ring.w32(base + 0x0b44, 0x0001_0000);
    ring.w32(base + 0x0b4c, 5);
    ring.w32(base + 0x0b50, 5);
    ring.w32(base + 0x0cf8, 3);
    ring.w32(base + 0x0d70, 0xffff_ffff);
    ring.w32(base + 0x0d74, 0xffff_ffff);
    ring.w32(base + 0x0d7c, 1);
    for i in 0..AVE_HEVC_SLICE_HDR_SLOTS {
        write_u64_le(
            ring,
            base + AVE_HEVC_SLICE_HDR_TABLE_OFF + i * 8,
            slice_hdr_iova + (i * AVE_HEVC_SLICE_HDR_SLOT_STRIDE) as u64,
        );
    }

    // Block 2 (`+0x5d90 = +0x12c0 + 0x4ad0`): `Process_AVC` Block 2 shifted by `+0x4ad0` plus
    // the 4 live-verified `t8132` HEVC control words (`+0x74d0`, `+0x74dc`, `+0x74e0`, `+0xad68`).
    let b2 = base + AVE_HEVC_BLOCK2_SHIFT;
    ring.w32(b2 + 0x1610, fps);
    ring.w32(b2 + 0x1620, bitrate_bps);
    ring.w32(b2 + 0x1680, cfg.throughput_mode as u32);
    ring.w32(b2 + 0x29fc, 0xffff_ffff);
    ring.w32(b2 + 0x2a00, 0x0000_0100);
    ring.w32(b2 + 0x2a0c, 1);
    ring.w32(b2 + 0x2a10, 1);

    let y_bytes = job.input.y_stride.saturating_mul(cfg.height);
    let uv_bytes = job.input.uv_stride.saturating_mul(cfg.height / 2);
    write_u64_le(ring, b2 + 0x5830, job.input.y_iova);
    ring.w32(b2 + 0x5838, y_bytes);
    ring.w32(b2 + 0x583c, job.input.y_stride);
    write_u64_le(ring, b2 + 0x5850, job.input.uv_iova);
    ring.w32(b2 + 0x5858, uv_bytes);
    ring.w32(b2 + 0x585c, job.input.uv_stride);
    ring.w32(b2 + 0x58e8, cfg.width);
    ring.w32(b2 + 0x58ec, cfg.height);

    ring.write(b2 + 0x61b0, &[0]);
    ring.w32(b2 + 0x61b4, frame_slot_idx);
    write_u64_le(ring, b2 + 0x61b8, job.bitstream_iova);
    write_u64_le(ring, b2 + 0x61c0, coded_hdr_iova);
    ring.w32(b2 + 0x61c8, job.bitstream_capacity);

    // 0-based frame_num (`0` on Frame 0 IDR -> `28 01` IDR_N_LP, `1..` on P-frames -> `02 01` TRAIL_R).
    write_u64_le(ring, b2 + 0x6228, u64::from(frame_num));
    ring.w32(b2 + 0x6238, if job.force_idr || frame_num == 0 { 3 } else { 5 });
    write_u64_le(ring, b2 + 0x6268, (fps as f64).to_bits());
    let pts_ticks = if job.pts_100ns > 0 {
        ((job.pts_100ns as u128) * u128::from(AVE_TIMESCALE_HZ) / 10_000_000u128) as u64
    } else {
        u64::from(frame_num).saturating_mul(u64::from(AVE_TIMESCALE_HZ / fps))
    };
    write_u64_le(ring, b2 + 0x6270, pts_ticks);
    ring.w32(b2 + 0x6278, AVE_TIMESCALE_HZ);
    ring.w32(b2 + 0x6298, 0xffff_ffff);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encoder::{AvePixelFormat, AveSurface, AveThroughputMode};
    use crate::protocol::read_u64_le;
    use alloc::vec;
    use alloc::vec::Vec;
    use core::cell::RefCell;

    struct SimMem(RefCell<Vec<u8>>);
    impl DmaMem for SimMem {
        fn bus(&self) -> u64 { 0x100_0000_0000 }
        fn len(&self) -> usize { self.0.borrow().len() }
        fn read(&self, off: usize, dst: &mut [u8]) { dst.copy_from_slice(&self.0.borrow()[off..off + dst.len()]); }
        fn write(&self, off: usize, src: &[u8]) { self.0.borrow_mut()[off..off + src.len()].copy_from_slice(src); }
        fn r32(&self, off: usize) -> u32 { let mut b = [0u8; 4]; self.read(off, &mut b); u32::from_le_bytes(b) }
        fn w32(&self, off: usize, v: u32) { self.write(off, &v.to_le_bytes()); }
        fn r64(&self, off: usize) -> u64 { let mut b = [0u8; 8]; self.read(off, &mut b); u64::from_le_bytes(b) }
        fn w64(&self, off: usize, v: u64) { self.write(off, &v.to_le_bytes()); }
    }

    #[test]
    fn ave_t8132_hevc_layouts_640_1080_4k_match_live_hw_exact() {
        let l640 = AveStartHevcLayout::for_resolution(640, 360);
        assert_eq!((l640.aligned_w, l640.aligned_h, l640.ctu32_w, l640.ctu32_h), (640, 368, 20, 12));
        assert_eq!(l640.recon_slot_alloc, 0x6_0000);
        assert_eq!(l640.recon_y_data_off, 0x5000);
        assert_eq!(l640.lfs_ref_field_bytes, 0x7800);
        assert_eq!(l640.lfs_ref_slot_alloc, 0x8000);
        assert_eq!(l640.lfs_result_bytes, 0x1_4000);
        assert_eq!(l640.coded_data_slot_bytes, 0x7_4000);
        assert_eq!(l640.colocated_slot_bytes, 0x4000);
        assert_eq!(l640.src_neighbor_info_bytes, 0x4000);
        assert_eq!(l640.src_neighbor_pixel_bytes, 0x4000);
        assert_eq!(l640.src_neighbor_data_bytes, 0x4000);
        assert_eq!(l640.src_neighbor_fw_data_bytes, 0x4000);
        assert_eq!(l640.ec_data_bytes, 0x4_3800);
        assert_eq!(l640.ec_hdr_bytes, 0x180);
        assert_eq!(l640.ec_slot_alloc, 0x4_4000);

        let l1080 = AveStartHevcLayout::for_resolution(1920, 1080);
        assert_eq!((l1080.aligned_w, l1080.aligned_h, l1080.ctu32_w, l1080.ctu32_h), (1920, 1088, 60, 34));
        assert_eq!(l1080.recon_slot_alloc, 0x33_c000);
        assert_eq!(l1080.lfs_ref_field_bytes, 0x3_fc00);
        assert_eq!(l1080.ec_data_bytes, 0x23_dc00);
        assert_eq!(l1080.ec_slot_alloc, 0x24_0000);

        let l4k = AveStartHevcLayout::for_resolution(3840, 2160);
        assert_eq!((l4k.aligned_w, l4k.aligned_h, l4k.ctu32_w, l4k.ctu32_h), (3840, 2160, 120, 68));
        assert_eq!(l4k.recon_slot_alloc, 0xc9_4000);
        assert_eq!(l4k.recon_y_data_off, 0xa_0000);
        assert_eq!(l4k.lfs_ref_field_bytes, 0xf_f000);
        assert_eq!(l4k.lfs_ref_slot_alloc, 0x10_0000);
        assert_eq!(l4k.lfs_result_bytes, 0x28_0000);
        assert_eq!(l4k.coded_data_slot_bytes, 0xbe_0000);
        assert_eq!(l4k.colocated_slot_bytes, 0x8_0000);
        assert_eq!(l4k.ec_data_bytes, 0x8f_7000);
        assert_eq!(l4k.ec_slot_alloc, 0x8f_8000);

        assert_eq!(ave_hevc_level(640, 360, 30), (3, 63));
        assert_eq!(ave_hevc_level(1920, 1080, 60), (7, 123));
        assert_eq!(ave_hevc_level(3840, 2160, 30), (8, 150));
        assert_eq!(ave_hevc_level(3840, 2160, 60), (9, 153));
        assert_eq!(ave_hevc_level(3840, 2160, 120), (10, 156));
    }

    #[test]
    fn ave_t8132_hevc_annexb_param_sets_match_live_hw_bit_exact() {
        // Exact live `t8132` 640×360@30fps HEVC VPS (24 B), SPS (36 B), PPS (7 B) NALUs.
        const REF_VPS: [u8; 24] = [
            0x40, 0x01, 0x0c, 0x01, 0xff, 0xff, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00,
            0xb0, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x3f, 0x17, 0x02, 0x40,
        ];
        const REF_SPS: [u8; 36] = [
            0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0xb0, 0x00, 0x00,
            0x03, 0x00, 0x00, 0x03, 0x00, 0x3f, 0xa0, 0x05, 0x02, 0x01, 0x71, 0xf2,
            0xe2, 0x05, 0xee, 0x45, 0x91, 0x4b, 0xff, 0x2e, 0x7f, 0x13, 0xfa, 0x20,
        ];
        const REF_PPS: [u8; 7] = [0x44, 0x01, 0xc0, 0x72, 0xf4, 0x53, 0x64];

        let ps = AveHevcParamSets::build(640, 360, 30, true);
        assert_eq!(&ps.vps[..4], &[0, 0, 0, 1]);
        assert_eq!(&ps.vps[4..ps.vps_len], &REF_VPS, "VPS bit-exact to live t8132");
        assert_eq!(&ps.sps[..4], &[0, 0, 0, 1]);
        assert_eq!(&ps.sps[4..ps.sps_len], &REF_SPS, "SPS bit-exact to live t8132");
        assert_eq!(&ps.pps[..4], &[0, 0, 0, 1]);
        assert_eq!(&ps.pps[4..ps.pps_len], &REF_PPS, "PPS bit-exact to live t8132");
    }

    #[test]
    fn autonomous_prediction_matches_pps_and_restarts_at_each_idr() {
        let mut sets = [0; 256];
        let len = write_ave_hevc_vps_sps_pps_annexb(3840, 2400, 120, true, &mut sets);
        assert!(sets[..len].ends_with(&[0x44, 1, 0xc0, 0x72, 0xf0, 0x53, 0x24]));
        let mut order = HevcPictureOrder::default();
        for _ in 0..2 {
            assert!(order.finish(&mut [0, 0, 0, 1, 0x28, 1, 0xaf], true));
            assert!(!order.finish(&mut [0; 9], false));
            for i in 1..=2049u16 {
                let mut p = [0, 0, 0, 1, 2, 1, 0xd4, 0xee, 0x8c, 0x41];
                assert!(order.finish(&mut p, false));
                assert_eq!(u16::from_be_bytes([p[6], p[7]]), 0xd000 | (i & 2047));
                assert_eq!(p[8], 0x8c | if i < 4 { (i as u8) << 5 } else { 0 });
                assert_eq!(p[9], 0x41);
            }
        }
    }

    #[test]
    fn resident_hevc_process_at_3840x2400_keeps_session_geometry_across_rate_and_idr_requests() {
        let (w, h) = (3840, 2400);
        let cfg = AveSessionConfig::desklink_hevc(w, h, 120, 35_000);
        let layout = AveStartHevcLayout::for_resolution(w, h);
        let ring = SimMem(RefCell::new(vec![0u8; 0x3_0000]));
        let base = 0x1_8000;
        let y = 0x100_0000;
        let uv = y + u64::from(w * h);
        let mut job = AveEncodeJob {
            input: AveSurface { format: AvePixelFormat::Nv12, width: w, height: h,
                y_iova: y, y_stride: w, uv_iova: uv, uv_stride: w },
            bitstream_iova: 0x300_0000, bitstream_capacity: layout.coded_data_slot_bytes,
            pts_100ns: 0, force_idr: false,
        };
        let (bufs, used) = layout.carve_from_pool(0x800_0000, [0x300_0000, 0x400_0000, 0x500_0000],
            [0x600_0000, 0x601_0000, 0x602_0000]);
        let mut staging = vec![0u8; AVE_CMD_PROCESS_HEVC_ZERO_BYTES];
        assert_eq!(used, layout.internal_pool_bytes());
        write_ave_start_hevc(&ring, 0, &cfg, &bufs, 500, 10).unwrap();
        assert_eq!((ring.r32(0x368), ring.r32(0x36c)), (w, h));
        assert_eq!(ring.r32(0x0300), 0x736);
        for (frame, kbps, force, expected_type, tier) in [(0, 0, false, 3, 3), (1, 24_000, false, 5, 7),
            (2, 35_000, true, 3, 7), (3, 0, false, 5, 7)] {
            let frame_cfg = cfg.for_frame(frame, kbps);
            job.force_idr = force;
            let slot = (frame % 3) as usize;
            job.bitstream_iova = bufs.me_pool_iovas[slot];
            write_ave_process_hevc(&ring, base, &mut staging, &frame_cfg, &job, bufs.aux_pool_iovas[slot],
                0x610_0000 + slot as u64 * 0x4_0000, frame, slot as u32, Option::<&SimMem>::None, 700, 10).unwrap();
            assert_eq!(ring.r32(base + 0x6150), tier);
            assert_eq!(ring.r32(base + 0x60f0), if kbps == 0 { 35_000_000 } else { kbps * 1000 });
            assert_eq!(ring.r32(base + 0xad08), expected_type);
            assert_eq!(read_u64_le(&ring, base + 0xa300), y);
            assert_eq!(read_u64_le(&ring, base + 0xa320), uv);
            assert_eq!(ring.r32(base + 0xa308), w * h);
            assert_eq!(ring.r32(base + 0xa328), w * h / 2);
        }
    }

    #[test]
    fn ave_t8132_hevc_start_and_process_match_live_hw_exact() {
        let l4k = AveStartHevcLayout::for_resolution(3840, 2160);
        let (bufs, used) = l4k.carve_from_pool(
            0x100_0200_0000,
            [0x100_0600_0000, 0x100_06be_0000, 0x100_077c_0000],
            [0x100_0840_0000, 0x100_0841_0000, 0x100_0842_0000],
        );
        assert_eq!(used, l4k.internal_pool_bytes());

        let ring = SimMem(RefCell::new(vec![0u8; 0x3_0000]));
        let cfg = AveSessionConfig::desklink_hevc(3840, 2160, 120, 40_000)
            .with_tuning(AveThroughputMode::Ultra1, true, 1);
        write_ave_start_hevc(&ring, 0x1000, &cfg, &bufs, 500, 0x0a).unwrap();

        assert_eq!(ring.r32(0x1000 + 0x001c), 2, "codec_id = HEVC (2)");
        assert_eq!(ring.r32(0x1000 + 0x0024), 0xc8);
        assert_eq!(ring.r32(0x1000 + 0x002c), 0x01e0);
        assert_eq!(ring.r32(0x1000 + 0x0078), 0x100);
        assert_eq!(ring.r32(0x1000 + 0x00c0), 2);
        assert_eq!(ring.r32(0x1000 + 0x0208), 1);
        assert_eq!(ring.r32(0x1000 + 0x0300), 0x776);
        assert_eq!(ring.r32(0x1000 + 0x0368), 3840);
        assert_eq!(ring.r32(0x1000 + 0x036c), 2160);
        assert_eq!(ring.r32(0x1000 + 0x0370), 0x0200_0002);
        assert_eq!(read_u64_le(&ring, 0x1000 + 0x1490), bufs.out_ring_iovas[2], "EC[2]");
        assert_eq!(read_u64_le(&ring, 0x1000 + 0x14b0), bufs.out_ring_iovas[3], "EC[3]");
        assert_eq!(read_u64_le(&ring, 0x1000 + 0x1510), 0, "only 4 EC slots");
        assert_eq!(read_u64_le(&ring, 0x1000 + 0x2520), bufs.sn_fw_data_iovas[0], "SNFwData[0]");
        assert_eq!(read_u64_le(&ring, 0x1000 + 0x2530), bufs.sn_fw_data_iovas[1], "SNFwData[1]");
        assert_eq!(ring.r32(0x1000 + 0x2580), 0x0100_0004);
        assert_eq!(ring.r32(0x1000 + 0x2584), 0x0000_0100);
        assert_eq!(ring.r32(0x1000 + 0x259c), 1);
        assert_eq!(ring.r32(0x1000 + 0x27c8), 0, "PS descriptor table stays 0");
        assert_eq!(ring.r32(0x1000 + AVE_HEVC_VPS_OFF + 0x50), 10, "VPS LevelEnum 10 = L5.2");
        assert_eq!(ring.r32(0x1000 + AVE_HEVC_SPS_OFF + 0x50), 10, "SPS LevelEnum 10 = L5.2");
        assert_eq!(ring.r32(0x1000 + AVE_HEVC_SPS_OFF + 0x1cc), 3840);
        assert_eq!(ring.r32(0x1000 + AVE_HEVC_SPS_OFF + 0x1d0), 2160);
        assert_eq!(ring.r32(0x1000 + AVE_HEVC_SPS_OFF + 0x1d4), 120, "SPS ctu32_w");
        assert_eq!(ring.r32(0x1000 + AVE_HEVC_SPS_OFF + 0x1d8), 68, "SPS ctu32_h");
        assert_eq!(ring.r32(0x1000 + AVE_HEVC_PPS_OFF + 0x2c), 2);
        assert_eq!(ring.r32(0x1000 + AVE_HEVC_PPS_OFF + 0x34), 0xffff_fff3);
        assert_eq!(ring.r32(0x1000 + AVE_HEVC_PPS_OFF + 0x2154), 2);
        assert_eq!(ring.r32(0x1000 + AVE_HEVC_PPS_OFF + 0x2194), 1);
        assert_eq!(ring.r32(0x1000 + AVE_HEVC_RPS_EXT_OFF), 4, "4 short-term RPS");
        let strps0 = 0x1000 + AVE_HEVC_RPS_EXT_OFF + 0x0004;
        assert_eq!(ring.r32(strps0 + 0x0030), 4);
        assert_eq!(ring.r32(strps0 + 0x00e0), 0xffff_ffff);
        assert_eq!(ring.r32(strps0 + 0x0120), 1, "AbsDeltaPocS0[0]");
        assert_eq!(ring.r32(strps0 + 0x012c), 4, "AbsDeltaPocS0[3]");
        assert_eq!(ring.r32(0x1000 + 0x13ef4), 1);
        assert_eq!(ring.r32(0x1000 + 0x13ef8), 1, "tail enable #1");
        assert_eq!(ring.r32(0x1000 + 0x13f00), 1, "tail enable #2");

        let mut combined = [0u8; 256];
        let total_ps = write_ave_hevc_vps_sps_pps_annexb(3840, 2160, 120, true, &mut combined);
        assert!(total_ps >= 70 && total_ps <= 128);

        let job = AveEncodeJob {
            input: AveSurface {
                format: AvePixelFormat::Nv12,
                width: 3840,
                height: 2160,
                y_iova: 0x100_0900_0000,
                y_stride: 3840,
                uv_iova: 0x100_097e_9000,
                uv_stride: 3840,
            },
            bitstream_iova: 0x100_0600_0000,
            bitstream_capacity: l4k.coded_data_slot_bytes,
            pts_100ns: 0,
            force_idr: true,
        };
        write_ave_process_hevc(
            &ring,
            0x1_8000,
            &mut vec![0u8; AVE_CMD_PROCESS_HEVC_ZERO_BYTES],
            &cfg,
            &job,
            0x100_0840_0000,
            0x100_0850_0000,
            0,
            0,
            Option::<&SimMem>::None,
            700,
            0x0a,
        )
        .unwrap();
        assert_eq!(ring.r32(0x1_8000 + 0x001c), 2);
        assert_eq!(ring.r32(0x1_8000 + 0x002c), 0x0020);
        assert_eq!(read_u64_le(&ring, 0x1_8000 + 0x0d88), 0x100_0850_0000, "slice_hdr[0]");
        assert_eq!(read_u64_le(&ring, 0x1_8000 + 0x0d88 + 255 * 8), 0x100_0853_fc00, "slice_hdr[255]");
        assert_eq!(ring.r32(0x1_8000 + 0x6150), 7, "eThroughputMode = Ultra1");
        assert_eq!(ring.r32(0x1_8000 + 0xacf8), 0, "0-based frame_num on F0");
        assert_eq!(ring.r32(0x1_8000 + 0xad08), 3, "force IDR (3) on F0");
        assert_eq!(ring.r32(0x1_8000 + 0xad68), 0xffff_ffff);
    }

    /// A ring the device does not snoop, as the kernel's DMA buffers implement it: every
    /// write cleans its lines and every read invalidates them.
    struct Counted {
        mem: SimMem,
        cleans: Cell<usize>,
        invalidates: Cell<usize>,
    }

    impl Counted {
        fn new(len: usize, fill: u8) -> Self {
            Self { mem: SimMem(RefCell::new(vec![fill; len])), cleans: Cell::new(0), invalidates: Cell::new(0) }
        }
        fn clean(&self) { self.cleans.set(self.cleans.get() + 1) }
        fn invalidate(&self) { self.invalidates.set(self.invalidates.get() + 1) }
    }

    impl DmaMem for Counted {
        fn bus(&self) -> u64 { self.mem.bus() }
        fn len(&self) -> usize { self.mem.len() }
        fn read(&self, off: usize, dst: &mut [u8]) { self.invalidate(); self.mem.read(off, dst) }
        fn write(&self, off: usize, src: &[u8]) { self.clean(); self.mem.write(off, src) }
        fn r32(&self, off: usize) -> u32 { self.invalidate(); self.mem.r32(off) }
        fn w32(&self, off: usize, v: u32) { self.clean(); self.mem.w32(off, v) }
        fn r64(&self, off: usize) -> u64 { self.invalidate(); self.mem.r64(off) }
        fn w64(&self, off: usize, v: u64) { self.clean(); self.mem.w64(off, v) }
    }

    #[test]
    fn process_hevc_publishes_each_frame_with_one_clean_and_the_per_field_bytes() {
        let (w, h) = (3840, 2160);
        let cfg = AveSessionConfig::desklink_hevc(w, h, 120, 35_000);
        let layout = AveStartHevcLayout::for_resolution(w, h);
        let base = 0x2_0000;
        let job = AveEncodeJob {
            input: AveSurface { format: AvePixelFormat::Nv12, width: w, height: h,
                y_iova: 0x100_0900_0000, y_stride: w, uv_iova: 0x100_097e_9000, uv_stride: w },
            bitstream_iova: 0x100_0600_0000, bitstream_capacity: layout.coded_data_slot_bytes,
            pts_100ns: 0, force_idr: false,
        };
        let prev = Counted::new(AVE_HDR_SLOT_BYTES as usize, 0);
        for (i, b) in prev.mem.0.borrow_mut()[AVE_CODED_HEADER_RC_OFF..][..AVE_RC_FEEDBACK_BYTES].iter_mut().enumerate() {
            *b = i as u8 | 1;
        }
        // Stale bytes inside and around the slot, and staging left over from another frame.
        let ring = Counted::new(base + 0x1_0000, 0xa5);
        let fields = Counted::new(base + 0x1_0000, 0xa5);
        let mut staging = vec![0x5a; AVE_CMD_PROCESS_HEVC_ZERO_BYTES + 64];
        for frame in 0..3u32 {
            let frame_cfg = cfg.for_frame(frame, 24_000);
            for counter in [&ring.cleans, &ring.invalidates, &prev.invalidates] {
                counter.set(0);
            }
            write_ave_process_hevc(&ring, base, &mut staging, &frame_cfg, &job, 0x100_0840_0000, 0x100_0850_0000,
                frame, frame % 3, Some(&prev), 700 + u64::from(frame), 0x0a).unwrap();
            assert_eq!((ring.cleans.get(), ring.invalidates.get(), prev.invalidates.get()), (1, 0, 1), "frame {frame}");

            fields.cleans.set(0);
            fill_ave_process_hevc(&fields, base, &frame_cfg, &job, 0x100_0840_0000, 0x100_0850_0000,
                frame, frame % 3, Some(&prev), 700 + u64::from(frame), 0x0a).unwrap();
            assert!(fields.cleans.get() > 1000, "per-field path cleaned {} times", fields.cleans.get());
            assert!(*ring.mem.0.borrow() == *fields.mem.0.borrow(), "frame {frame} differs from the per-field path");
        }
        let bytes = ring.mem.0.borrow();
        assert!(bytes[..base].iter().chain(&bytes[base + AVE_CMD_PROCESS_HEVC_ZERO_BYTES..]).all(|&b| b == 0xa5));
        assert_eq!(&bytes[base + 0x48..][..AVE_RC_FEEDBACK_BYTES],
            &prev.mem.0.borrow()[AVE_CODED_HEADER_RC_OFF..][..AVE_RC_FEEDBACK_BYTES]);
        assert_eq!(read_u64_le(&ring.mem, base + 0x0d88 + 255 * 8), 0x100_0853_fc00, "slice_hdr[255]");
        assert_eq!(ring.mem.r32(base + 0x60f0), 24_000_000);
        assert_eq!(ring.mem.r32(base + 0xad08), 5, "P frame type on frame 2");
        drop(bytes);

        let mut short = vec![0u8; AVE_CMD_PROCESS_HEVC_ZERO_BYTES - 1];
        assert_eq!(write_ave_process_hevc(&ring, base, &mut short, &cfg, &job, 0x100_0840_0000, 0x100_0850_0000,
            0, 0, Option::<&SimMem>::None, 700, 0x0a), Err(AveError::InvalidSurface));
    }
}
