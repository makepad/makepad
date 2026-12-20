//! Clean-room `APIODMA 5.0` command-list builder & `SCALER0` (`IOSA`) frame submission engine.
//!
//! Strictly implements the factual hardware register & command-packet specification documented in
//! `docs/hw-specs/apple-m4-ave-avd.md` §§7.3 & 8 (verified on `t8132` `hardware-version = 0x14`).
#![forbid(unsafe_code)]

use crate::regs::ScalerError;
use crate::scaler::{ColorRange, ColorSpace, CscMatrix3x4, ScalerJob, ScalerPixelFormat};
use makepad_os_apple_core::apple_adt::AdtScaler;
use makepad_os_core::drv::{Clock, DmaMem, Mmio};

/// `SCALER0` `reg[0]` (`IOSA`) hardware control offsets (`§7.3`, `§8.2`).
pub const SCALER_REG_VERSION: u32 = 0x0000;
pub const SCALER_REG_SOFT_RESET: u32 = 0x0004;
pub const SCALER_REG_IRQ_CFG: u32 = 0x0018;
pub const SCALER_REG_IRQ_ACK: u32 = 0x001c;
pub const SCALER_REG_DPG_SELECT: u32 = 0x007c;
pub const SCALER_REG_COMMIT_START: u32 = 0x0080;
pub const SCALER_REG_WAKE: u32 = 0x0178;

/// `APIODMA 5.0` (`reg[1]`) hardware register offsets (`§7.3`, `§8.2`).
pub const PIODMA_REG_CTRL: u32 = 0x0000;
pub const PIODMA_REG_IRQ_ARM: u32 = 0x0004;
pub const PIODMA_REG_IRQ_MASK: u32 = 0x0008;
pub const PIODMA_REG_FIFO_CFG0: u32 = 0x0010;
pub const PIODMA_REG_WIN0_LO: u32 = 0x0024;
pub const PIODMA_REG_CMD_DVA_LO: u32 = 0x004c;
pub const PIODMA_REG_CMD_DVA_HI: u32 = 0x0050;
pub const PIODMA_REG_CMD_GO: u32 = 0x0054;
pub const PIODMA_REG_VERSION: u32 = 0x00b4;
pub const PIODMA_REG_FRAME_SEQ: u32 = 0x00d8;
pub const PIODMA_REG_WIN0_HI: u32 = 0x00f0;

/// `SCALER0` `reg[3]` fabric clock / QoS offsets (`video_trace_run24.log`, `§7.3`).
pub const SCALER_FABRIC_CLK_EN: u32 = 0x0100;
pub const SCALER_FABRIC_CLK0: u32 = 0x0104;
pub const SCALER_FABRIC_CLK1: u32 = 0x0108;
pub const SCALER_FABRIC_IDLE_GATE: u32 = 0x400c;

/// Q10.22 fixed-point `1.0` scale factor (`§8.4`).
pub const SCALER_RATIO_ONE: u32 = 0x0040_0000;

/// Performs cold-boot `SCALER0` (`IOSA` + `APIODMA 5.0` + fabric) initialization per the live
/// M4 cold-attach trace (`core+0x0004` soft reset, version readback, `DPG_SELECT=1`, fabric
/// `+0x104/+0x108 |= 1` + QoS). Returns `(iosa_version, piodma_version)`.
pub fn init_scaler_hw(
    core_mmio: &impl Mmio,
    piodma_mmio: &impl Mmio,
    fabric_mmio: &impl Mmio,
    clock: &impl Clock,
) -> Result<(u32, u32), ScalerError> {
    core_mmio.w32(SCALER_REG_SOFT_RESET, 1);
    clock.wait(10_000);
    core_mmio.w32(SCALER_REG_SOFT_RESET, 0);
    let iosa_ver = core_mmio.r32(SCALER_REG_VERSION);
    if iosa_ver == 0 || iosa_ver == u32::MAX {
        return Err(ScalerError::MissingHardware);
    }
    let piodma_ver = piodma_mmio.r32(PIODMA_REG_VERSION);
    core_mmio.w32(SCALER_REG_DPG_SELECT, 1);
    fabric_mmio.w32(SCALER_FABRIC_CLK0, fabric_mmio.r32(SCALER_FABRIC_CLK0) | 1);
    fabric_mmio.w32(SCALER_FABRIC_CLK1, fabric_mmio.r32(SCALER_FABRIC_CLK1) | 1);
    fabric_mmio.w32(SCALER_FABRIC_CLK_EN, 0xff);
    fabric_mmio.w32(SCALER_FABRIC_IDLE_GATE, 0);
    Ok((iosa_ver, piodma_ver))
}

/// Gates `SCALER0` fabric clocks after work completes so the engine returns cleanly to idle.
pub fn idle_scaler_fabric(fabric_mmio: &impl Mmio) {
    fabric_mmio.w32(SCALER_FABRIC_CLK0, fabric_mmio.r32(SCALER_FABRIC_CLK0) & !1);
    fabric_mmio.w32(SCALER_FABRIC_CLK1, fabric_mmio.r32(SCALER_FABRIC_CLK1) & !1);
}

/// Encodes one `APIODMA 5.0` burst-write command header (`§8.3`):
/// `win[31:30] | ((nwords - 1) * 4)[29:16] | reg_off[15:2] | 1[1:0]`.
#[inline]
pub const fn encode_piodma_write_hdr(win: u8, reg_off: u32, nwords: usize) -> u32 {
    let extra_bytes = ((nwords - 1) as u32) * 4;
    (((win as u32) & 3) << 30) | ((extra_bytes & 0x3fff) << 16) | (reg_off & 0xfffc) | 1
}

/// Computes `APIODMA 5.0` doorbell value `((total_u32_words) << 8) | 0x11` (`§8.2`).
#[inline]
pub const fn encode_piodma_go(total_u32_words: usize) -> u32 {
    ((total_u32_words as u32) << 8) | 0x11
}

/// Computes a Q10.22 scale ratio `(src << 22) / dst`.
#[inline]
pub const fn q10_22_ratio(src: u32, dst: u32) -> u32 {
    (((src as u64) << 22) / (dst as u64)) as u32
}

/// Maximum word count of a 1:1 `BGRA/RGBX -> NV12` `APIODMA 5.0` command list (`300` words live).
pub const APIODMA_1X_MAX_WORDS: usize = 320;

/// Allocation-free `APIODMA 5.0` command-list encoder targeting the 4 × 64 KiB `IOSA` windows.
pub struct ApiOdmaCmdBuilder {
    words: [u32; APIODMA_1X_MAX_WORDS],
    len: usize,
}

impl ApiOdmaCmdBuilder {
    pub const fn new() -> Self {
        Self { words: [0u32; APIODMA_1X_MAX_WORDS], len: 0 }
    }

    #[inline]
    fn push_word(&mut self, w: u32) {
        if self.len < APIODMA_1X_MAX_WORDS {
            self.words[self.len] = w;
            self.len += 1;
        }
    }

    pub fn push_reg(&mut self, win: u8, reg_off: u32, val: u32) {
        self.push_word(encode_piodma_write_hdr(win, reg_off, 1));
        self.push_word(val);
    }

    pub fn push_burst(&mut self, win: u8, reg_off: u32, vals: &[u32]) {
        if vals.is_empty() {
            return;
        }
        self.push_word(encode_piodma_write_hdr(win, reg_off, vals.len()));
        for &v in vals {
            self.push_word(v);
        }
    }

    pub fn push_dva64(&mut self, win: u8, reg_off: u32, dva: u64) {
        self.push_burst(win, reg_off, &[dva as u32, (dva >> 32) as u32]);
    }

    pub fn words(&self) -> &[u32] {
        &self.words[..self.len]
    }

    /// Writes the encoded 32-bit command stream into a `DmaMem` ring buffer and returns the word count.
    pub fn write_to_dma(&self, dma: &impl DmaMem) -> Result<usize, ScalerError> {
        let nbytes = self.len * 4;
        if nbytes > dma.len() {
            return Err(ScalerError::InvalidSurface);
        }
        for (i, &w) in self.words[..self.len].iter().enumerate() {
            dma.w32(i * 4, w);
        }
        Ok(self.len)
    }
}

impl Default for ApiOdmaCmdBuilder {
    fn default() -> Self {
        Self::new()
    }
}

/// Builds a complete verified 1:1 `APIODMA 5.0` `SCALER0` (`IOSA` `0x010e0037`) command list for
/// `BGRA8888 / RGBX8888 -> NV12` color-space conversion (`§8.4`) with zero heap allocations.
pub fn build_bgra_to_nv12_cmdlist(job: &ScalerJob) -> Result<ApiOdmaCmdBuilder, ScalerError> {
    job.validate()?;
    if !matches!(job.src.format, ScalerPixelFormat::Bgra8888 | ScalerPixelFormat::Rgbx8888)
        || job.dst.format != ScalerPixelFormat::Nv12
    {
        return Err(ScalerError::InvalidSurface);
    }

    let sw = job.src_rect.w;
    let sh = job.src_rect.h;
    let dw = job.dst_rect.w;
    let dh = job.dst_rect.h;
    if sw != dw || sh != dh {
        // Scaled passes require programming the polyphase tap banks (`w0 +0x1400/+0x1c00/+0x2400/+0x2c00`).
        return Err(ScalerError::ProtocolUnbound);
    }
    let uv_w = dw / 2;
    let uv_h = dh / 2;

    let h_ratio = q10_22_ratio(sw, dw);
    let v_ratio = q10_22_ratio(sh, dh);
    let h_inv = q10_22_ratio(dw, sw);
    let v_inv = q10_22_ratio(dh, sh);

    let csc = CscMatrix3x4::rgb_to_ycbcr(job.dst.color_space, job.dst.color_range);
    let mut csc_words = [0u32; 9];
    for r in 0..3 {
        for c in 0..3 {
            csc_words[r * 3 + c] = (csc.coeffs[r][c] as i16 as u16) as u32;
        }
    }
    let y_off: u32 = match job.dst.color_range {
        ColorRange::Limited => 0x0010_1000,
        ColorRange::Full => 0x0000_0000,
    };
    let in_swizzle: u32 = match job.src.format {
        ScalerPixelFormat::Bgra8888 => 0x0302_0100,
        ScalerPixelFormat::Rgbx8888 => 0x0300_0102,
        _ => 0x0302_0100,
    };

    let mut b = ApiOdmaCmdBuilder::new();

    // 1. CSC pre-init, plane DMA routing, and source/destination memory descriptors (`§8.4`).
    b.push_reg(0, 0x3800, 0x000e_0000);
    b.push_burst(0, 0x0180, &[1, 0x1e, 0, 0, 0]);
    b.push_reg(0, 0x0380, 0);
    b.push_burst(0, 0x0204, &[0x0007_d311; 4]);
    b.push_burst(0, 0x02e4, &[0x000b_d311; 4]);
    b.push_burst(0, 0x0214, &[0x0000_0707; 4]);
    b.push_burst(0, 0x02f0, &[0x0c0b_d307; 4]);
    b.push_burst(0, 0x0224, &[0x0000_0020; 4]);
    b.push_burst(0, 0x02fc, &[0x0400_0620; 4]);
    b.push_reg(0, 0x0254, 1);
    b.push_burst(
        0,
        0x0204,
        &[
            0x0007_d311, 0x0007_d311, 0x0007_d311, 0x0007_d311,
            0x0000_0707, 0x0000_0707, 0x0000_0707, 0x0000_0707,
        ],
    );
    b.push_burst(
        0,
        0x02e4,
        &[0x000a_c211, 0x000a_c211, 0x000a_c211, 0x0c0a_c207, 0x0c0a_c207, 0x0c0a_c207],
    );
    b.push_reg(1, 0x6004, 0x2440_24c0);

    // 2. Surface DVAs & byte strides (destination NV12 planes + source BGRA plane).
    b.push_dva64(0, 0x0298, job.dst.plane1_iova);
    b.push_dva64(0, 0x0290, job.dst.plane0_iova);
    b.push_dva64(0, 0x01a0, 0);
    b.push_dva64(0, 0x0198, job.src.plane0_iova);
    b.push_dva64(0, 0x01a8, 0);

    b.push_reg(0, 0x02c4, job.dst.plane1_stride);
    b.push_reg(0, 0x02c0, job.dst.plane0_stride);
    b.push_reg(0, 0x01dc, 0);
    b.push_reg(0, 0x01d8, job.src.plane0_stride);
    b.push_reg(0, 0x01e0, 0);
    b.push_reg(0, 0x02d0, 0);
    b.push_reg(0, 0x02cc, 0);
    b.push_reg(0, 0x02d4, 0);
    b.push_reg(0, 0x01ec, 0);
    b.push_reg(0, 0x01e8, 0);
    b.push_reg(0, 0x01f0, 0);

    // 3. Destination & source dimensions + channel swizzles.
    b.push_burst(0, 0x02dc, &[dw, dh]);
    b.push_reg(0, 0x030c, uv_w);
    b.push_reg(0, 0x0318, uv_h);
    b.push_reg(0, 0x0308, dw);
    b.push_reg(0, 0x0314, dh);
    b.push_reg(0, 0x0310, dw);
    b.push_reg(0, 0x031c, dh);

    b.push_burst(0, 0x01fc, &[sw, sh]);
    b.push_reg(0, 0x0238, sw);
    b.push_reg(0, 0x0248, sh);
    b.push_reg(0, 0x0234, sw);
    b.push_reg(0, 0x0244, sh);
    b.push_reg(0, 0x023c, sw);
    b.push_reg(0, 0x024c, sh);

    b.push_reg(0, 0x01f8, in_swizzle);
    b.push_reg(0, 0x02d8, 0x0300_0102);
    b.push_burst(0, 0x0280, &[0x0c, 0x8001, 0x8006, 0x8000]);
    b.push_reg(0, 0x00e4, 0);

    // 4. Filter / pipeline timing defaults (`win1` + `win0` 0x0800..0x2024).
    b.push_reg(1, 0x6800, 0);
    b.push_burst(1, 0x6080, &[0, 0x0b71_0367, 0x0128]);
    b.push_reg(1, 0x6600, 0x15);
    b.push_burst(1, 0x6504, &[0x0200_0500, 0x0000_3200]);
    b.push_reg(1, 0x6534, 8);
    b.push_reg(1, 0x651c, 0x0085_1400);
    b.push_reg(1, 0x6568, 0x0025_0500);
    b.push_reg(1, 0x6588, 0x0049_6513);
    b.push_reg(1, 0x6000, 0);

    b.push_reg(0, 0x0800, 0x0c);
    b.push_reg(0, 0x0900, 0x0001_0103);

    // Horizontal & vertical scaler ratios (`Q10.22`).
    b.push_reg(0, 0x1004, 0);
    b.push_reg(0, 0x101c, 0);
    b.push_burst(0, 0x1008, &[0, h_ratio]);
    b.push_reg(0, 0x1020, h_ratio);
    b.push_burst(0, 0x1010, &[h_ratio, h_inv, h_inv]);
    b.push_reg(0, 0x1024, h_inv);
    b.push_reg(0, 0x1000, 0);

    b.push_reg(0, 0x2004, 0);
    b.push_reg(0, 0x201c, 0);
    b.push_burst(0, 0x2008, &[0, v_ratio]);
    b.push_reg(0, 0x2020, v_ratio);
    b.push_burst(0, 0x2010, &[v_ratio, v_inv]);
    b.push_reg(0, 0x2024, v_inv);
    b.push_reg(0, 0x2018, v_inv);
    b.push_reg(0, 0x2000, 0);

    // 5. Chroma subsampling & CSC matrix + clamp limits (`§8.4`).
    b.push_burst(
        2,
        0xe300,
        &[0x0380_4038, 0xa0a0_a0a0, 0x0255_0000, 0x0255_0255, 0, 0x0010_0008, 0x0255_0000],
    );
    b.push_reg(2, 0x5080, 0);
    b.push_reg(0, 0x0480, 0);
    b.push_reg(0, 0x00e8, 0x38);
    b.push_reg(0, 0x3800, 0x000e_0000);
    b.push_burst(0, 0x3800, &[0x000e_0000, 0x0c, 0, 0, 0]);
    b.push_burst(0, 0x3838, &[y_off, 0x0080_2000, 0x0080_2000]);
    b.push_burst(0, 0x3814, &csc_words);

    for off in [0xa98cu32, 0xa9a4, 0xa990, 0xa9a8, 0xa994, 0xa9ac] {
        b.push_reg(0, off, 0x8000_0001);
        b.push_reg(0, off + 0x0c, 0x7fff_ffff);
    }

    // 6. Enable CSC, finalize pipe config, and trigger frame commit (`reg 0x0080 = 1`).
    b.push_reg(0, 0x3800, 0x000e_0003);
    b.push_reg(0, 0x0824, 0x0c);
    b.push_reg(0, 0x7418, 0xffff_ffff);
    b.push_reg(0, 0x008c, 0x0000_ffff);
    b.push_reg(0, 0x0a00, 0);
    b.push_burst(1, 0x3808, &[0, 0]);
    b.push_burst(1, 0x3800, &[0, 0]);
    b.push_burst(1, 0x3810, &[8, 8, 8, 8]);
    b.push_reg(1, 0x3804, 0);
    b.push_reg(1, 0x3c04, 0);
    b.push_burst(1, 0x3c10, &[8, 0x28, 0x28, 0x20]);
    b.push_reg(1, 0x3c00, 1);
    b.push_reg(0, 0x3000, 0);
    b.push_reg(0, 0x0124, 0);
    b.push_reg(0, 0x0110, 2);
    b.push_reg(0, 0x0098, 0xffff_fffe);
    b.push_reg(0, SCALER_REG_COMMIT_START, 1);

    let _ = ColorSpace::Bt709;
    Ok(b)
}

/// Kicks one `SCALER0` hardware job through `APIODMA 5.0` (`reg[0]` core + `reg[1]` PIODMA)
/// without blocking, allowing the caller to overlap `SCALER0` execution with `AVE` encoding (`§8.2`).
pub fn kick_piodma_frame(
    desc: &AdtScaler,
    core_mmio: &impl Mmio,
    piodma_mmio: &impl Mmio,
    cmd_dva: u64,
    word_count: usize,
    frame_seq: u32,
) -> Result<(), ScalerError> {
    let core_pa = desc.regs[0].ok_or(ScalerError::MissingHardware)?.base;

    core_mmio.w32(SCALER_REG_WAKE, 1);
    core_mmio.w32(SCALER_REG_IRQ_CFG, 0x3e1b);
    piodma_mmio.w32(PIODMA_REG_IRQ_MASK, 0x3df);
    piodma_mmio.w32(PIODMA_REG_CTRL, 0);
    for (i, v) in [0xfff2u32, 0xfff2, 0xfff3, 0xfff0, 0xfff0].into_iter().enumerate() {
        piodma_mmio.w32(PIODMA_REG_FIFO_CFG0 + (i as u32) * 4, v);
    }

    for win in 0u64..4 {
        let target = core_pa + win * 0x1_0000;
        piodma_mmio.w32(PIODMA_REG_WIN0_LO + (win as u32) * 4, (target >> 4) as u32);
        piodma_mmio.w32(PIODMA_REG_WIN0_HI + (win as u32) * 4, (target >> 36) as u32);
    }

    core_mmio.w32(SCALER_REG_WAKE, 1);
    core_mmio.w32(SCALER_REG_IRQ_CFG, 0x3e1b);
    piodma_mmio.w32(PIODMA_REG_IRQ_MASK, 0x3df);
    piodma_mmio.w32(PIODMA_REG_CMD_DVA_HI, (cmd_dva >> 32) as u32);
    piodma_mmio.w32(PIODMA_REG_CMD_DVA_LO, cmd_dva as u32);
    piodma_mmio.w32(PIODMA_REG_FRAME_SEQ, frame_seq);
    piodma_mmio.w32(PIODMA_REG_CMD_GO, encode_piodma_go(word_count));
    piodma_mmio.w32(PIODMA_REG_IRQ_MASK, 0);
    piodma_mmio.w32(PIODMA_REG_IRQ_ARM, 0x41);
    Ok(())
}

/// Waits for and acknowledges completion of an in-flight `SCALER0` `APIODMA 5.0` frame (`§8.2`).
pub fn wait_piodma_frame(
    core_mmio: &impl Mmio,
    clock: &impl Clock,
    timeout_ns: u64,
) -> Result<(), ScalerError> {
    let start = clock.now_ns();
    while (core_mmio.r32(SCALER_REG_IRQ_ACK) & 1) == 0 {
        if clock.now_ns().saturating_sub(start) >= timeout_ns {
            return Err(ScalerError::Timeout);
        }
        clock.wait(1_000);
    }
    core_mmio.w32(SCALER_REG_IRQ_ACK, 1);
    Ok(())
}

/// Executes one `SCALER0` hardware job through `APIODMA 5.0` (`reg[0]` core + `reg[1]` PIODMA)
/// per the live-verified `§8.2` submission sequence.
pub fn submit_piodma_frame(
    desc: &AdtScaler,
    core_mmio: &impl Mmio,
    piodma_mmio: &impl Mmio,
    cmd_dva: u64,
    word_count: usize,
    frame_seq: u32,
    clock: &impl Clock,
    timeout_ns: u64,
) -> Result<(), ScalerError> {
    kick_piodma_frame(desc, core_mmio, piodma_mmio, cmd_dva, word_count, frame_seq)?;
    wait_piodma_frame(core_mmio, clock, timeout_ns)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scaler::{ScalerRect, ScalerSurface};

    #[test]
    fn apiodma_header_and_go_encoding_match_live_t8132_capture() {
        assert_eq!(encode_piodma_write_hdr(0, 0x3800, 1), 0x0000_3801);
        assert_eq!(encode_piodma_write_hdr(0, 0x0180, 5), 0x0010_0181);
        assert_eq!(encode_piodma_write_hdr(1, 0x6004, 1), 0x4000_6005);
        assert_eq!(encode_piodma_write_hdr(2, 0xe300, 7), 0x8018_e301);
        assert_eq!(encode_piodma_go(300), 0x0001_2c11);
        assert_eq!(q10_22_ratio(640, 640), 0x0040_0000);
        assert_eq!(q10_22_ratio(640, 320), 0x0080_0000);
        assert_eq!(q10_22_ratio(320, 640), 0x0020_0000);
    }

    #[test]
    fn bgra_to_nv12_cmdlist_emits_exact_300_words_and_verified_registers() {
        let job = ScalerJob {
            src: ScalerSurface {
                format: ScalerPixelFormat::Bgra8888,
                width: 640,
                height: 360,
                plane0_iova: 0x100_0005_c000,
                plane0_stride: 2560,
                plane1_iova: 0,
                plane1_stride: 0,
                color_space: ColorSpace::Bt709,
                color_range: ColorRange::Full,
            },
            src_rect: ScalerRect { x: 0, y: 0, w: 640, h: 360 },
            dst: ScalerSurface {
                format: ScalerPixelFormat::Nv12,
                width: 640,
                height: 360,
                plane0_iova: 0x100_0000_0200,
                plane0_stride: 640,
                plane1_iova: 0x100_0003_8600,
                plane1_stride: 640,
                color_space: ColorSpace::Bt709,
                color_range: ColorRange::Limited,
            },
            dst_rect: ScalerRect { x: 0, y: 0, w: 640, h: 360 },
        };
        let cmd = build_bgra_to_nv12_cmdlist(&job).unwrap();
        assert_eq!(cmd.words().len(), 300, "matches live 0x12c11 (300-word) APIODMA 5.0 1:1 CSC packet");
        assert_eq!(cmd.words()[0], 0x0000_3801);
        assert_eq!(cmd.words()[1], 0x000e_0000);
        assert_eq!(cmd.words()[cmd.words().len() - 2], 0x0000_0081);
        assert_eq!(cmd.words()[cmd.words().len() - 1], 1);
    }
}
