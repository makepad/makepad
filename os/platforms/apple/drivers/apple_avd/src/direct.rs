//! Clean-room Direct-AP `AVD v4` (`t8132`) hardware initialization, `CMDBUF[ch]` submission,
//! `SID 0` buffer layout sizing, and H.264 (`AVP0`, `ch = 4`) picture/slice command builder.
//!
//! Written strictly against `docs/hw-specs/apple-m4-avd-decode.md` (§1–§5):
//! - Holds Cortex-M3 permanently in reset (`+0x10a_8008 = 0xe`), requiring zero M3 firmware,
//!   zero Thumb-2 shim, zero `APIODMA 5.0`, and only `dart-avd` `SID 0`.
//! - Outputs uncompressed pitch-linear NV12 directly from `SWR` (`OUTPUT_FMT = 0x0030_003a`).
#![forbid(unsafe_code)]

use crate::regs::AvdError;
use alloc::vec::Vec;
use makepad_os_apple_core::apple_silicon::PAGE_SIZE_16K;
use makepad_os_core::drv::{Clock, Mmio};

/// Expected `AVD_VERSION` (`+0x110_0000`) and `AVD_CAPS` (`+0x110_0004`) on `t8132` (`§2.2`).
pub const AVD_VERSION_OFF: u32 = 0x0110_0000;
pub const AVD_CAPS_OFF: u32 = 0x0110_0004;
pub const AVD_VERSION_V4_T8132: u32 = 0x0004_0010;
pub const AVD_CAPS_T8132: u32 = 0x000f_3144;

/// Hardware parser channel / bank slot indices (`§4.1`, stride `0x38` = 14 slots; slot `12` is unused `OVP3`).
pub const AVD_CH_HVP0: u32 = 0;
pub const AVD_CH_AVP0: u32 = 4;
pub const AVD_CH_LVP0: u32 = 8;
pub const AVD_CH_OVP0: u32 = 9;
pub const AVD_CH_MCTL: u32 = 13;

/// Key Direct-AP fabric, wrapper, M3-halt, and `VDEC` register offsets (`§3–§4`).
pub const AVD_FAB_CG_ENA: u32 = 0x0000_0100;
pub const AVD_FAB_ACTIVE_GATE: u32 = 0x0000_0104;
pub const AVD_FAB_LINK_ACTIVE: u32 = 0x0000_0108;
pub const AVD_FAB_LLT_TLIMIT: u32 = 0x0000_0748;
pub const AVD_FAB_LLT_INFLIGHT: u32 = 0x0000_074c;
pub const AVD_FAB_BULK_TLIMIT: u32 = 0x0000_0848;
pub const AVD_FAB_BULK_INFLIGHT: u32 = 0x0000_084c;
pub const AVD_PIODMA_CTRL_OFF: u32 = 0x0107_0000;
pub const AVD_M3_CPU_CTRL_OFF: u32 = 0x010a_8008;
pub const AVD_M3_CTRL_10_OFF: u32 = 0x010a_8010;
pub const AVD_M3_IRQ_MASK_OFF: u32 = 0x010a_8048;
pub const AVD_M3_RST_CLR_OFF: u32 = 0x010a_8098;
pub const AVD_MCTL_CONFIG_MODE: u32 = 0x0110_0008;
pub const AVD_MCTL_IRQ_EN: u32 = 0x0110_0190;
pub const AVD_VDEC_MCC_DSID: u32 = 0x0110_01cc;
pub const AVD_MCTL_STATUS: u32 = 0x0110_03b8;
pub const AVD_CTULAST: u32 = 0x0110_03bc;
pub const AVD_MCTL_INIT_3CC: u32 = 0x0110_03cc;
pub const AVD_DMAVPTOP_CLKGATINGEN: u32 = 0x0110_c000;
pub const AVD_DMAVPTOP_CLKGATINGEN2: u32 = 0x0110_c02c;
pub const AVD_DMA_STATUS_CLR: u32 = 0x0110_c030;
pub const AVD_DMABE0_CLKGATINGEN: u32 = 0x0110_e000;
pub const AVD_DMABE1_CLKGATINGEN: u32 = 0x0110_e800;
pub const AVD_WRAP_CORE_EN: u32 = 0x0140_0000;
pub const AVD_WRAP_IDLE: u32 = 0x0140_0014;
pub const AVD_WRAP_CLKGATE: u32 = 0x0140_0018;
pub const AVD_WRAP_ADSKPS_CG: u32 = 0x0140_004c;

/// `MCTL_STATUS` (`+0x110_03b8`) of a freshly reset engine. It also reads `0x0` while a picture is in
/// the back-end, and `0x2f` once one has completed, so only a nonzero value tells anything here:
/// the engine was not reset (`§4.3`).
pub const AVD_MCTL_RESET: u32 = 0x0;
/// Longest wait for [`AVD_MCTL_RESET`] after Phase E before init reports an engine that was not reset.
pub const AVD_INIT_RESET_TIMEOUT_NS: u64 = 1_000_000;
/// `MCTL` (bank slot `13`, `+0x110_0040`) picture kick for FIFO slot `0` (`§4.3` step 3).
pub const AVD_MCTL_KICK: u32 = 0x2b00_020f;
/// `INT_STATUS[ch]` completion and error bits (`§4.3`).
pub const AVD_INT_ERR_MASK: u32 = 0x3;
pub const AVD_INT_DONE_BIT: u32 = 0x4;
/// Fixed VP->BE instruction FIFO ring size for single-pipe decode (`§4.2`).
pub const AVD_VP_FIFO_BYTES: usize = 0x0010_0000;
/// Maximum supported Direct-AP H.264 dimensions (`§5.1`).
pub const AVD_MAX_WIDTH: u32 = 4096;
pub const AVD_MAX_HEIGHT: u32 = 4096;
/// Static `VDEC` DMA cache/QoS hint constants (`§5.4`).
pub const DMA_HINT_READ_0: u32 = 0x0414_0014;
pub const DMA_HINT_READ_1: u32 = 0x0014_0014;
pub const DMA_HINT_QOS: u32 = 0x0007_0007;

/// Per-channel `VDEC` command FIFO and interrupt register offsets (`§4.1`).
#[inline]
pub const fn cmdbuf_data(ch: u32) -> u32 {
    0x0110_000c + ch * 4
}
#[inline]
pub const fn cmdbuf_cap(ch: u32) -> u32 {
    0x0110_0044 + ch * 4
}
#[inline]
pub const fn cmdbuf_used(ch: u32) -> u32 {
    0x0110_007c + ch * 4
}
#[inline]
pub const fn cmdbuf_ctrl(ch: u32) -> u32 {
    0x0110_00b4 + ch * 4
}
#[inline]
pub const fn int_enable(ch: u32) -> u32 {
    0x0110_015c + ch * 4
}
#[inline]
pub const fn int_status(ch: u32) -> u32 {
    0x0110_0194 + ch * 4
}

/// Per-slot VP->BE instruction FIFO register offsets (`slot = 0..15`, `§4.2`).
#[inline]
pub const fn fifo_base_lo(slot: u32) -> u32 {
    0x0110_01d0 + slot * 4
}
#[inline]
pub const fn fifo_base_hi(slot: u32) -> u32 {
    0x0110_020c + slot * 4
}
#[inline]
pub const fn fifo_size(slot: u32) -> u32 {
    0x0110_0248 + slot * 4
}
#[inline]
pub const fn fifo_wp(slot: u32) -> u32 {
    0x0110_0284 + slot * 4
}
#[inline]
pub const fn fifo_rp(slot: u32) -> u32 {
    0x0110_02c0 + slot * 4
}
#[inline]
pub const fn fifo_flag(slot: u32) -> u32 {
    0x0110_037c + slot * 4
}

/// Phase B `AVDAXI2AF` fabric flow-control credits (`§3.2`).
const FABRIC_CREDITS: [(u32, u32); 15] = [
    (0x000, 0x8000_001a),
    (0x004, 0x800b_000c),
    (0x008, 0x800b_000c),
    (0x00c, 0x800b_000c),
    (0x010, 0x8000_0003),
    (0x014, 0x8000_0003),
    (0x018, 0x8000_0011),
    (0x01c, 0x8000_001e),
    (0x020, 0x8010_000c),
    (0x024, 0x8016_0006),
    (0x028, 0x8008_0002),
    (0x02c, 0x8008_0002),
    (0x030, 0x8000_0013),
    (0x034, 0x8000_000f),
    (0x038, 0x8000_000f),
];

/// Individual Bank 0 VP DMA clients (`0x110_c680..=0x110_c8c0`, `§3.3`).
const VP_DMA_SINGLES: [(u32, u32, u32, u32); 10] = [
    (0x0110_c680, 0x8002_07ff, 0x0138_0018, 0x21),
    (0x0110_c6c0, 0x8002_07ff, 0x0010_000a, 0x22),
    (0x0110_c700, 0x8002_07ff, 0x0150_000e, 0x23),
    (0x0110_c740, 0x8002_07ff, 0x001a_000a, 0x24),
    (0x0110_c780, 0x8002_07ff, 0x015e_000a, 0x25),
    (0x0110_c7c0, 0x8002_07ff, 0x0024_000c, 0x26),
    (0x0110_c800, 0x8002_07ff, 0x0168_0012, 0x27),
    (0x0110_c840, 0x8002_07ff, 0x0030_000a, 0x28),
    (0x0110_c880, 0x8002_07ff, 0x017a_000a, 0x29),
    (0x0110_c8c0, 0x8001_07ff, 0x01de_0018, 0x5e),
];

/// Grouped Bank 0 VP DMA clients: `(base, count, cfg, sram_start, sram_step, ext_base)` (`§3.3`).
const VP_DMA_GROUPS: [(u32, u32, u32, u32, u32, u32); 19] = [
    (0x0110_c080, 4, 0x8002_07ff, 0x000, 0x28, 0x01),
    (0x0110_c180, 4, 0x8001_07ff, 0x0be, 0x28, 0x56),
    (0x0110_c280, 4, 0x8002_07ff, 0x0a0, 0x20, 0x0d),
    (0x0110_c380, 4, 0x8002_07ff, 0x000, 0x04, 0x11),
    (0x0110_c480, 4, 0x8002_07ff, 0x120, 0x06, 0x15),
    (0x0110_c580, 4, 0x8001_07ff, 0x15e, 0x20, 0x5a),
    (0x0110_c900, 3, 0x8002_07ff, 0x184, 0x16, 0x2a),
    (0x0110_ca00, 3, 0x8002_07ff, 0x03a, 0x0a, 0x2e),
    (0x0110_cb00, 3, 0x8002_07ff, 0x1c6, 0x14, 0x32),
    (0x0110_cc00, 3, 0x8002_07ff, 0x058, 0x04, 0x36),
    (0x0110_cd00, 3, 0x8002_07ff, 0x202, 0x08, 0x3a),
    (0x0110_ce00, 3, 0x8002_07ff, 0x064, 0x08, 0x3e),
    (0x0110_cf00, 3, 0x8002_07ff, 0x21a, 0x0e, 0x42),
    (0x0110_d000, 3, 0x8002_07ff, 0x244, 0x0e, 0x46),
    (0x0110_d100, 3, 0x8002_07ff, 0x26e, 0x0e, 0x4a),
    (0x0110_d200, 3, 0x8002_07ff, 0x07c, 0x16, 0x4e),
    (0x0110_d300, 3, 0x8002_07ff, 0x298, 0x66, 0x52),
    (0x0110_d400, 3, 0x8001_07ff, 0x1f6, 0x16, 0x5f),
    (0x0110_d500, 4, 0x8001_13ff, 0x3ca, 0xf2, 0x63),
];

/// Standard Bank 1 back-end pixel & MV DMA clients (`§3.3`).
const BE_DMA_STANDARD: [(u32, u32, u32, u32); 30] = [
    (0x0110_e080, 0x8002_07ff, 0x0000_001c, 0x69),
    (0x0110_e0c0, 0x8002_07ff, 0x0000_002e, 0x6a),
    (0x0110_e100, 0x8002_07ff, 0x001c_0054, 0x71),
    (0x0110_e140, 0x8002_07ff, 0x002e_009e, 0x72),
    (0x0110_e180, 0x8002_07ff, 0x0070_0016, 0x6f),
    (0x0110_e1c0, 0x8002_07ff, 0x00cc_0022, 0x70),
    (0x0110_e200, 0x8002_07ff, 0x0086_0032, 0x75),
    (0x0110_e240, 0x8002_07ff, 0x00ee_0032, 0x76),
    (0x0110_e280, 0x8002_07ff, 0x00b8_000c, 0x73),
    (0x0110_e2c0, 0x8002_07ff, 0x0120_000c, 0x74),
    (0x0110_e300, 0x8002_07ff, 0x00c4_0046, 0x77),
    (0x0110_e340, 0x8002_07ff, 0x012c_0046, 0x78),
    (0x0110_e380, 0x8002_07ff, 0x010a_001a, 0x79),
    (0x0110_e3c0, 0x8002_07ff, 0x0172_0032, 0x7a),
    (0x0110_e400, 0x8002_07ff, 0x0124_002a, 0x7d),
    (0x0110_e440, 0x8002_07ff, 0x01a4_002a, 0x7e),
    (0x0110_e480, 0x8002_07ff, 0x014e_000a, 0x7b),
    (0x0110_e4c0, 0x8002_07ff, 0x01ce_000a, 0x7c),
    (0x0110_e500, 0x8002_7fff, 0x0168_00d0, 0x85),
    (0x0110_e540, 0x8002_07ff, 0x015c_000c, 0x83),
    (0x0110_e580, 0x8002_07ff, 0x01d8_000c, 0x84),
    (0x0110_e5c0, 0x8002_07ff, 0x0238_0012, 0x7f),
    (0x0110_e600, 0x8002_07ff, 0x01e4_0020, 0x80),
    (0x0110_e640, 0x8002_07ff, 0x024a_006c, 0x81),
    (0x0110_e680, 0x8002_07ff, 0x0204_0060, 0x82),
    (0x0110_e740, 0x8002_07ff, 0x0158_0004, 0x67),
    (0x0110_e880, 0x8002_07ff, 0x0000_0016, 0x6b),
    (0x0110_e8c0, 0x8002_07ff, 0x0000_0022, 0x6c),
    (0x0110_e900, 0x8002_07ff, 0x0016_0022, 0x6d),
    (0x0110_e940, 0x8002_07ff, 0x0022_003a, 0x6e),
];

/// Phase D `AVDAXI2AF` link / arbiter / transaction-limit writes (`§3.4`).
const FABRIC_ARBITER_INIT: [(u32, u32); 25] = [
    (AVD_WRAP_CLKGATE, 0x0000_0001),
    (AVD_WRAP_ADSKPS_CG, 0x0000_0001),
    (AVD_FAB_CG_ENA, 0x0000_00ff),
    (AVD_FAB_ACTIVE_GATE, 0x0001_0001),
    (AVD_FAB_LINK_ACTIVE, 0x0004_1331),
    (0x0000_0304, 0x0202_0000),
    (0x0000_0314, 0xc000_0140),
    (0x0000_031c, 0xc000_05a0),
    (0x0000_0330, 0x0000_ffff),
    (0x0000_0334, 0x0000_ffff),
    (0x0000_0408, 0x0010_0031),
    (AVD_FAB_LLT_TLIMIT, 0x0030_0000),
    (AVD_FAB_BULK_TLIMIT, 0x0100_0040),
    (0x0000_0a00, 0x7fff_ffff),
    (0x0000_0a04, 0x0000_0101),
    (0x0000_0cf8, 1),
    (0x0000_0df8, 1),
    (0x0000_0ef8, 1),
    (0x0000_0ff8, 1),
    (0x0000_10f8, 1),
    (0x0000_0cfc, 1),
    (0x0000_0dfc, 1),
    (0x0000_0efc, 1),
    (0x0000_0ffc, 1),
    (0x0000_10fc, 1),
];

/// Executes the complete codec-independent Direct-AP `AVD v4` static initialization (Phases A–E,
/// `§3.1–§3.5`) with Cortex-M3 held permanently in reset, then waits for the back-end to report
/// its reset state (`§3.5` step 10). Returns `(avd_version, avd_caps, mctl_status)`.
pub fn direct_init_avd_v4(mmio: &impl Mmio, clock: &impl Clock) -> Result<(u32, u32, u32), AvdError> {
    // Phase A — Wake the fabric before any `+0x110_xxxx` / `+0x140_xxxx` access (earlier accesses
    // raise an SError), hold the wrapper idle through Phase D, keep Cortex-M3 in reset (`§3.1`).
    mmio.w32(AVD_FAB_ACTIVE_GATE, 0x0001_0001);
    mmio.w32(AVD_FAB_LINK_ACTIVE, 0x0004_1337);
    mmio.w32(AVD_WRAP_IDLE, 0x0000_0001);
    mmio.w32(AVD_WRAP_CLKGATE, 0x0000_0001);
    mmio.w32(AVD_PIODMA_CTRL_OFF, 0x0000_0000);
    mmio.w32(AVD_VDEC_MCC_DSID, 0x0000_0014);
    mmio.w32(AVD_M3_CPU_CTRL_OFF, 0x0000_000e);
    mmio.w32(AVD_M3_RST_CLR_OFF, 0x0000_0001);
    mmio.w32(AVD_M3_CTRL_10_OFF, 0x0000_0000);
    mmio.w32(AVD_M3_IRQ_MASK_OFF, 0x0000_0000);

    // Phase B — `AVDAXI2AF` fabric flow-control credits (`+0x000..+0x038`).
    for &(off, val) in &FABRIC_CREDITS {
        mmio.w32(off, val);
    }

    // Phase C — `VDEC` sub-block `CONFIG_MODE` init (21 blocks) & internal DMA SRAM partition table.
    mmio.w32(AVD_MCTL_CONFIG_MODE, 0x8000_0000);
    for i in 0..12u32 {
        mmio.w32(0x0110_1000 + i * 0x100, 0x8000_0000);
    }
    for i in 0..8u32 {
        mmio.w32(0x0110_4000 + i * 0x100, 0x8000_0000);
    }
    mmio.w32(AVD_DMAVPTOP_CLKGATINGEN, 0x1);
    mmio.w32(AVD_DMABE0_CLKGATINGEN, 0x1);
    mmio.w32(AVD_DMABE1_CLKGATINGEN, 0x1);

    // Bank 0 — Front-end VP DMA clients.
    for &(base, count, cfg, sram_start, sram_step, ext_base) in &VP_DMA_GROUPS {
        for i in 0..count {
            let b = base + i * 0x40;
            let bfr = ((sram_start + i * sram_step) << 16) | sram_step;
            mmio.w32(b, cfg);
            mmio.w32(b + 0x04, bfr);
            mmio.w32(b + 0x10, ext_base + i);
        }
    }
    for &(b, cfg, bfr, ext) in &VP_DMA_SINGLES {
        mmio.w32(b, cfg);
        mmio.w32(b + 0x04, bfr);
        mmio.w32(b + 0x10, ext);
    }

    // Bank 1 — Back-end pixel & MV DMA clients.
    for &(b, cfg, bfr, ext) in &BE_DMA_STANDARD {
        mmio.w32(b, cfg);
        mmio.w32(b + 0x04, bfr);
        mmio.w32(b + 0x10, ext);
    }
    // Special compressed pixel clients `0x110_e6c0` and `0x110_e700`.
    mmio.w32(0x0110_e6c0, 0x8023_4272);
    mmio.w32(0x0110_e6c8, 0x02ce_009e);
    mmio.w32(0x0110_e6cc, 0x02b6_000c);
    mmio.w32(0x0110_e6d0, 0xffff_ffff);
    mmio.w32(0x0110_e6d4, 0xffff_ffff);
    mmio.w32(0x0110_e6ec, 0x0000_8789);

    mmio.w32(0x0110_e700, 0x8023_4272);
    mmio.w32(0x0110_e708, 0x036c_009e);
    mmio.w32(0x0110_e70c, 0x02c2_000c);
    mmio.w32(0x0110_e710, 0xffff_ffff);
    mmio.w32(0x0110_e714, 0xffff_ffff);
    mmio.w32(0x0110_e72c, 0x0000_888a);

    // `RDDMAZIP` (`0x110_e980`).
    mmio.w32(0x0110_e980, 0x8055_0007);
    mmio.w32(0x0110_e9a8, 0x8d8f_8c8e);

    // Phase D — `AVDAXI2AF` link / arbiter / transaction limits (`+0x100..+0x10fc`).
    for &(off, val) in &FABRIC_ARBITER_INIT {
        mmio.w32(off, val);
    }

    // Phase E — Mandatory `VDEC` functional enable pass (replaces Cortex-M3 boot init, `§3.5`).
    // Step 0 un-idles the wrapper, ungating the `VDEC` core clocks that identity and status reads
    // need (they read `0` while gated).
    mmio.w32(AVD_WRAP_IDLE, 0x0000_0000);
    let version = mmio.r32(AVD_VERSION_OFF);
    let caps = mmio.r32(AVD_CAPS_OFF);
    if version == 0 || version == u32::MAX {
        return Err(AvdError::HardwareFault {
            int_status: 0,
            mctl_status: mmio.r32(AVD_MCTL_STATUS),
            ctulast: mmio.r32(AVD_CTULAST),
        });
    }
    mmio.w32(AVD_WRAP_CORE_EN, 0x0000_0003);
    mmio.w32(AVD_MCTL_CONFIG_MODE, 0x0000_0000);
    mmio.w32(AVD_MCTL_IRQ_EN, 0x0000_0000);
    mmio.w32(AVD_MCTL_INIT_3CC, 0x0000_0000);
    for slot in 0..15u32 {
        mmio.w32(fifo_flag(slot), 0x1);
    }
    for i in 0..12u32 {
        mmio.w32(0x0110_1000 + i * 0x100, 0xc000_0000);
    }
    mmio.w32(AVD_MCTL_CONFIG_MODE, 0xc000_0000);
    for i in 0..8u32 {
        mmio.w32(0x0110_4000 + i * 0x100, 0xc000_0000);
    }
    mmio.w32(AVD_DMAVPTOP_CLKGATINGEN, 0x1);
    mmio.w32(AVD_DMAVPTOP_CLKGATINGEN2, 0x1);
    mmio.w32(AVD_DMABE0_CLKGATINGEN, 0x1);
    mmio.w32(AVD_DMABE1_CLKGATINGEN, 0x1);

    // Release all internal DMA clients (`RMW |= 0xc000_0000`, except `0x110_e980` `RDDMAZIP`).
    for &(base, count, _, _, _, _) in &VP_DMA_GROUPS {
        for i in 0..count {
            let b = base + i * 0x40;
            mmio.w32(b, mmio.r32(b) | 0xc000_0000);
        }
    }
    for &(b, _, _, _) in &VP_DMA_SINGLES {
        mmio.w32(b, mmio.r32(b) | 0xc000_0000);
    }
    for &(b, _, _, _) in &BE_DMA_STANDARD {
        mmio.w32(b, mmio.r32(b) | 0xc000_0000);
    }
    mmio.w32(0x0110_e6c0, mmio.r32(0x0110_e6c0) | 0xc000_0000);
    mmio.w32(0x0110_e700, mmio.r32(0x0110_e700) | 0xc000_0000);
    mmio.w32(0x0110_e980, mmio.r32(0x0110_e980) | 0x8000_0003);

    mmio.w32(AVD_MCTL_IRQ_EN, mmio.r32(AVD_MCTL_IRQ_EN) | 0x5);

    // Step 10 — a back-end that still holds an earlier picture's status was not reset and would
    // stall the next one, so report it instead of claiming the engine ready.
    let start = clock.now_ns();
    let mut mctl_status = mmio.r32(AVD_MCTL_STATUS);
    while mctl_status != AVD_MCTL_RESET {
        if clock.now_ns().saturating_sub(start) >= AVD_INIT_RESET_TIMEOUT_NS {
            return Err(AvdError::HardwareFault {
                int_status: 0,
                mctl_status,
                ctulast: mmio.r32(AVD_CTULAST),
            });
        }
        clock.wait(10_000);
        mctl_status = mmio.r32(AVD_MCTL_STATUS);
    }
    Ok((version, caps, mctl_status))
}

/// One picture's front-end `CMDBUF[ch]` words (`§5.6`), plus the index of each slice's first word to
/// name the slice a stalled word belongs to.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AvdCmdStream {
    pub words: Vec<u32>,
    /// `slice_starts[k]` indexes slice `k`'s first word in `words`; slice `0` starts at `0`.
    pub slice_starts: Vec<usize>,
}

/// `MCTL` kick word for the picture on `fifo_slot` (`§4.3` step 3).
#[inline]
pub const fn mctl_kick(fifo_slot: u32) -> u32 {
    AVD_MCTL_KICK | ((fifo_slot & 0xf) << 4)
}

/// Hardware completion status from one Direct-AP `CMDBUF[ch]` picture submission.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AvdDirectResult {
    pub elapsed_ns: u64,
    pub mctl_status: u32,
    pub ctulast: u32,
    pub int_status: u32,
}

/// Submits one picture's command words to `CMDBUF_DATA[ch]` using FIFO-space polling, kicks
/// `MCTL` once, and polls for front-end and back-end completion (`§4.2–§4.3`).
#[allow(clippy::too_many_arguments)]
pub fn direct_submit_words(
    mmio: &impl Mmio,
    ch: u32,
    fifo_slot: u32,
    fifo_dva: u64,
    fifo_bytes: u32,
    cmd: &AvdCmdStream,
    clock: &impl Clock,
    timeout_ns: u64,
) -> Result<AvdDirectResult, AvdError> {
    submit_words(mmio, ch, fifo_slot, fifo_dva, fifo_bytes, cmd, clock, timeout_ns, None)
}

/// [`direct_submit_words`] for a caller that sleeps until the decoder's interrupt. `sleep` runs
/// between two looks at the completion status. It may return at any time, and has to return
/// before `timeout_ns` is far gone. The half that finished first stops asking for the
/// interrupt, so the line is free to announce the other.
#[allow(clippy::too_many_arguments)]
pub fn direct_submit_words_with_wait(
    mmio: &impl Mmio,
    ch: u32,
    fifo_slot: u32,
    fifo_dva: u64,
    fifo_bytes: u32,
    cmd: &AvdCmdStream,
    clock: &impl Clock,
    timeout_ns: u64,
    mut sleep: impl FnMut(),
) -> Result<AvdDirectResult, AvdError> {
    submit_words(mmio, ch, fifo_slot, fifo_dva, fifo_bytes, cmd, clock, timeout_ns, Some(&mut sleep))
}

#[allow(clippy::too_many_arguments)]
fn submit_words(
    mmio: &impl Mmio,
    ch: u32,
    fifo_slot: u32,
    fifo_dva: u64,
    fifo_bytes: u32,
    cmd: &AvdCmdStream,
    clock: &impl Clock,
    timeout_ns: u64,
    mut sleep: Option<&mut dyn FnMut()>,
) -> Result<AvdDirectResult, AvdError> {
    if ch >= 12 || fifo_slot >= 15 || fifo_dva == 0 || fifo_bytes == 0 || cmd.words.is_empty() {
        return Err(AvdError::InvalidSurface);
    }
    let words = cmd.words.as_slice();

    // 1. Exit wrapper idle & clear DMA status latches.
    mmio.w32(AVD_WRAP_IDLE, 0x0);
    mmio.w32(AVD_DMA_STATUS_CLR, 0xffff_ffff);

    // 2. Program VP->BE instruction FIFO slot & arm front-end (`ch`) + back-end (`MCTL`, slot 13).
    let fl_reg = fifo_flag(fifo_slot);
    let fl_stale = mmio.r32(fl_reg);
    if (fl_stale & 0x2) != 0 {
        mmio.w32(fl_reg, 0x2);
    }
    mmio.w32(fifo_base_lo(fifo_slot), fifo_dva as u32);
    mmio.w32(fifo_base_hi(fifo_slot), (fifo_dva >> 32) as u32);
    mmio.w32(fifo_size(fifo_slot), fifo_bytes);
    mmio.w32(fifo_rp(fifo_slot), 0);
    mmio.w32(fifo_wp(fifo_slot), 0);

    mmio.w32(cmdbuf_ctrl(ch), 0x0);
    let stale = mmio.r32(int_status(ch));
    if stale != 0 {
        mmio.w32(int_status(ch), stale);
    }
    mmio.w32(int_enable(ch), (mmio.r32(int_enable(ch)) | 0x7) & !0x8);

    // Note: NEVER write `CMDBUF_CTRL[13]` (`+0x110_00e8`) — preserve its hardware reset value (§4.3).
    let mctl_st_reg = int_status(AVD_CH_MCTL);
    let mctl_stale = mmio.r32(mctl_st_reg);
    if mctl_stale != 0 {
        mmio.w32(mctl_st_reg, mctl_stale);
    }
    mmio.w32(int_enable(AVD_CH_MCTL), (mmio.r32(int_enable(AVD_CH_MCTL)) | 0x5) & !0x8);

    let start = clock.now_ns();

    // 3. Stream words into front-end `CMDBUF_DATA[ch]` and kick `MCTL` (slot 13) right after the
    //    first batch, so back-end reconstruction drains `FIFO[slot]` concurrently with entropy parsing.
    let data_reg = cmdbuf_data(ch);
    let cap_reg = cmdbuf_cap(ch);
    let used_reg = cmdbuf_used(ch);
    let mctl_data_reg = cmdbuf_data(AVD_CH_MCTL);
    let mctl_cap_reg = cmdbuf_cap(AVD_CH_MCTL);
    let mctl_used_reg = cmdbuf_used(AVD_CH_MCTL);
    let mut kicked = false;

    let mut idx = 0usize;
    while idx < words.len() {
        let free = loop {
            let cap = mmio.r32(cap_reg);
            let used = mmio.r32(used_reg);
            let avail = cap.wrapping_sub(used);
            if avail > 1 {
                break (avail - 1) as usize;
            }
            if clock.now_ns().saturating_sub(start) >= timeout_ns {
                return Err(AvdError::Timeout);
            }
            clock.wait(2_000);
        };
        let batch = free.min(words.len() - idx).min(32);
        for &w in &words[idx..idx + batch] {
            mmio.w32(data_reg, w);
        }
        idx += batch;
        // One kick drains every slice up to `END_OF_PIC`. A second one would outlive the picture,
        // take the start of the next and hang it (`§4.3` step 3).
        if !kicked {
            while mmio.r32(mctl_cap_reg) == mmio.r32(mctl_used_reg) {
                if clock.now_ns().saturating_sub(start) >= timeout_ns {
                    return Err(AvdError::Timeout);
                }
                clock.wait(2_000);
            }
            mmio.w32(mctl_data_reg, mctl_kick(fifo_slot));
            kicked = true;
        }
    }

    // 4. Wait until BOTH front-end `INT_STATUS[ch]` bit 2 AND back-end `INT_STATUS[13]` bit 2 fire.
    let st_reg = int_status(ch);
    let mut fe_status = 0u32;
    let mut be_status = 0u32;
    loop {
        if (fe_status & AVD_INT_DONE_BIT) == 0 {
            let st = mmio.r32(st_reg);
            if (st & AVD_INT_ERR_MASK) != 0 {
                mmio.w32(st_reg, st);
                return Err(AvdError::HardwareFault {
                    int_status: st,
                    mctl_status: mmio.r32(AVD_MCTL_STATUS),
                    ctulast: mmio.r32(AVD_CTULAST),
                });
            }
            if (st & AVD_INT_DONE_BIT) != 0 {
                fe_status = st;
            }
        }
        if (be_status & AVD_INT_DONE_BIT) == 0 {
            let mst = mmio.r32(mctl_st_reg);
            if (mst & AVD_INT_ERR_MASK) != 0 {
                mmio.w32(mctl_st_reg, mst);
                return Err(AvdError::HardwareFault {
                    int_status: mst | 0x8000_0000,
                    mctl_status: mmio.r32(AVD_MCTL_STATUS),
                    ctulast: mmio.r32(AVD_CTULAST),
                });
            }
            if (mst & AVD_INT_DONE_BIT) != 0 {
                be_status = mst;
            }
        }
        if (fe_status & AVD_INT_DONE_BIT) != 0 && (be_status & AVD_INT_DONE_BIT) != 0 {
            break;
        }
        if clock.now_ns().saturating_sub(start) >= timeout_ns {
            return Err(AvdError::HardwareFault {
                int_status: (mmio.r32(mctl_st_reg) << 16) | (mmio.r32(st_reg) & 0xffff),
                mctl_status: mmio.r32(AVD_MCTL_STATUS),
                ctulast: mmio.r32(AVD_CTULAST),
            });
        }
        let Some(sleep) = &mut sleep else {
            clock.wait(5_000);
            continue;
        };
        // A done bit stays up until both are acknowledged below, and would hold the line up.
        for (status, enable) in [(fe_status, int_enable(ch)), (be_status, int_enable(AVD_CH_MCTL))] {
            if (status & AVD_INT_DONE_BIT) != 0 {
                let asked = mmio.r32(enable);
                if (asked & AVD_INT_DONE_BIT) != 0 {
                    mmio.w32(enable, asked & !AVD_INT_DONE_BIT);
                }
            }
        }
        sleep();
    }

    let fl = mmio.r32(fl_reg);
    if (fl & 0x2) != 0 {
        mmio.w32(fl_reg, 0x2);
    }
    mmio.w32(st_reg, AVD_INT_DONE_BIT);
    mmio.w32(mctl_st_reg, AVD_INT_DONE_BIT);
    let ack_start = clock.now_ns();
    while ((mmio.r32(st_reg) | mmio.r32(mctl_st_reg)) & AVD_INT_DONE_BIT) != 0 {
        if clock.now_ns().saturating_sub(ack_start) >= 10_000_000 {
            break;
        }
        clock.wait(1_000);
    }

    let elapsed_ns = clock.now_ns().saturating_sub(start);
    let mctl_status = mmio.r32(AVD_MCTL_STATUS);
    let ctulast = mmio.r32(AVD_CTULAST);
    let done_status = fe_status | be_status;
    if (done_status & AVD_INT_ERR_MASK) != 0 {
        return Err(AvdError::HardwareFault {
            int_status: done_status,
            mctl_status,
            ctulast,
        });
    }
    Ok(AvdDirectResult {
        elapsed_ns,
        mctl_status,
        ctulast,
        int_status: done_status,
    })
}

/// Throttles the AXI masters to zero and waits for in-flight LLT/BULK transactions (`§4.3.5`
/// steps 1-4). The fabric stays awake, so `dart-avd` behind it can still be disabled.
pub fn direct_drain_axi(mmio: &impl Mmio, clock: &impl Clock) -> Result<(), AvdError> {
    mmio.w32(AVD_FAB_LLT_TLIMIT, mmio.r32(AVD_FAB_LLT_TLIMIT) & 0xf800_f800);
    mmio.w32(AVD_FAB_BULK_TLIMIT, mmio.r32(AVD_FAB_BULK_TLIMIT) & 0xf800_f800);

    let start = clock.now_ns();
    while (mmio.r32(AVD_FAB_LLT_INFLIGHT) & 0x07ff_07ff) != 0
        || (mmio.r32(AVD_FAB_BULK_INFLIGHT) & 0x07ff_07ff) != 0
    {
        if clock.now_ns().saturating_sub(start) >= 100_000_000 {
            return Err(AvdError::Timeout);
        }
        clock.wait(10_000);
    }
    Ok(())
}

/// Wrapper idle and fabric sleep on a drained engine, right before its power domain goes off
/// (`§4.3.5`). Nothing behind the fabric, `dart-avd` included, may be touched after this.
pub fn direct_idle(mmio: &impl Mmio) {
    mmio.w32(AVD_WRAP_IDLE, 0x1);
    mmio.w32(AVD_FAB_ACTIVE_GATE, 0x0001_0000);
    mmio.w32(AVD_FAB_LINK_ACTIVE, 0x0004_1330);
}

/// Whether a reset reached `AVD` since [`direct_idle`]: its link register is back at the power-on
/// default `0x0004_1336`, whose bits `2:1` neither [`direct_idle`] nor Phase D leaves set (`§2.2`).
/// Meaningful only before [`direct_init_avd_v4`] wakes the fabric.
pub fn direct_was_reset(mmio: &impl Mmio) -> bool {
    mmio.r32(AVD_FAB_ACTIVE_GATE) & 1 == 0 && mmio.r32(AVD_FAB_LINK_ACTIVE) & 0x7 == 0x6
}

#[inline]
const fn align_16k(bytes: usize) -> usize {
    bytes.next_multiple_of(PAGE_SIZE_16K)
}

#[inline]
const fn ceil_log2_u32(v: u32) -> u32 {
    if v <= 1 {
        0
    } else {
        32 - (v - 1).leading_zeros()
    }
}

/// Exact `dart-avd` `SID 0` buffer layout for one H.264 decode resolution (`§5.1`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AvdH264BufferLayout {
    pub width: u32,
    pub height: u32,
    pub mb_w: u32,
    pub mb_h: u32,
    pub aligned_w: u32,
    pub aligned_h: u32,
    pub dpb_slots: usize,
    pub vp_fifo_bytes: usize,
    pub scratch_pipe0_bytes: usize,
    pub scratch_a_bytes: usize,
    pub scratch_b_bytes: usize,
    pub scratch_c_bytes: usize,
    pub scratch_d_bytes: usize,
    pub coloc_a_bytes: usize,
    pub coloc_b_bytes: usize,
    pub dpb_y_hdr_bytes: usize,
    pub dpb_y_data_bytes: usize,
    pub dpb_uv_hdr_bytes: usize,
    pub dpb_uv_data_bytes: usize,
    pub dpb_slot_total_bytes: usize,
    pub out_y_stride: u32,
    pub out_uv_stride: u32,
    pub out_y_bytes: usize,
    pub out_uv_bytes: usize,
    /// Initial bitstream span for this resolution; larger access units grow it
    /// ([`Self::bitstream_span_bytes`]).
    pub bitstream_bytes: usize,
}

impl AvdH264BufferLayout {
    /// Computes exact 16 KiB-aligned `SID 0` working, DPB, scratch, and pitch-linear NV12 buffer
    /// sizes for an arbitrary H.264 stream up to `4096x4096` (`§5.1`).
    pub fn compute(width: u32, height: u32, dpb_slots: usize) -> Result<Self, AvdError> {
        if width == 0
            || height == 0
            || width > AVD_MAX_WIDTH
            || height > AVD_MAX_HEIGHT
            || !(2..=17).contains(&dpb_slots)
        {
            return Err(AvdError::InvalidSurface);
        }
        let mb_w = width.div_ceil(16);
        let mb_h = height.div_ceil(16);
        let aligned_w = mb_w * 16;
        let aligned_h = mb_h * 16;

        let tx = aligned_w.div_ceil(32);
        let ty = aligned_h.div_ceil(32);
        let tile_shift = ceil_log2_u32(tx) + ceil_log2_u32(ty);
        let aw32 = aligned_w.next_multiple_of(32) as usize;
        let ah32 = aligned_h.next_multiple_of(32) as usize;

        let dpb_y_data_bytes = align_16k(aw32 * ah32);
        let dpb_y_hdr_bytes = align_16k((32usize << tile_shift).next_multiple_of(128));
        let dpb_uv_data_bytes = align_16k(aw32 * (ah32 / 2));
        let dpb_uv_hdr_bytes = align_16k((8usize << tile_shift).next_multiple_of(128));
        let dpb_slot_total_bytes =
            dpb_y_hdr_bytes + dpb_y_data_bytes + dpb_uv_hdr_bytes + dpb_uv_data_bytes;

        let out_y_stride = aligned_w.next_multiple_of(64);
        let out_uv_stride = out_y_stride;
        let out_y_bytes = align_16k((out_y_stride as usize) * (aligned_h as usize));
        let out_uv_bytes = align_16k((out_uv_stride as usize) * ((aligned_h / 2) as usize));

        let bitstream_bytes = if aligned_w >= 2560 || aligned_h >= 1440 {
            4 << 20
        } else if aligned_w >= 1280 || aligned_h >= 720 {
            1 << 20
        } else {
            256 << 10
        };

        Ok(Self {
            width,
            height,
            mb_w,
            mb_h,
            aligned_w,
            aligned_h,
            dpb_slots,
            vp_fifo_bytes: AVD_VP_FIFO_BYTES,
            scratch_pipe0_bytes: align_16k((mb_w as usize) * 20),
            scratch_a_bytes: PAGE_SIZE_16K,
            scratch_b_bytes: align_16k((mb_w as usize) * 36),
            scratch_c_bytes: align_16k((mb_w as usize) * 32),
            scratch_d_bytes: align_16k((mb_w as usize) * 128),
            coloc_a_bytes: align_16k((mb_w as usize) * 64),
            coloc_b_bytes: align_16k((mb_w as usize) * (mb_h as usize) * 76),
            dpb_y_hdr_bytes,
            dpb_y_data_bytes,
            dpb_uv_hdr_bytes,
            dpb_uv_data_bytes,
            dpb_slot_total_bytes,
            out_y_stride,
            out_uv_stride,
            out_y_bytes,
            out_uv_bytes,
            bitstream_bytes,
        })
    }

    /// Bitstream span size for packed slice payloads of `need` bytes: the resolution default, or
    /// the next power of two above it so a run of ever-larger IDR pictures regrows only a few times.
    /// Only the session's IOVA window bounds it.
    pub fn bitstream_span_bytes(&self, need: usize) -> usize {
        need.checked_next_power_of_two().unwrap_or(usize::MAX).max(self.bitstream_bytes)
    }

    /// One DPB slot's DMA span: the compressed recon planes, then the slot's colocated-MV store.
    pub const fn dpb_slot_span_bytes(&self) -> usize {
        self.dpb_slot_total_bytes + self.coloc_b_bytes
    }

    pub fn total_sid0_bytes(&self) -> usize {
        self.vp_fifo_bytes
            + self.scratch_pipe0_bytes
            + self.scratch_a_bytes
            + self.scratch_b_bytes
            + self.scratch_c_bytes
            + self.scratch_d_bytes
            + self.coloc_a_bytes
            + self.dpb_slot_span_bytes() * self.dpb_slots
            + self.out_y_bytes
            + self.out_uv_bytes
            + self.bitstream_bytes
    }
}

/// Compressed DPB recon slot sub-plane `SID 0` DVAs (`§5.1`, `§5.6`) and the slot's own
/// colocated-MV store (`coloc_B`, one per DPB slot).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AvdDpbSlotDvas {
    pub y_hdr: u64,
    pub y_data: u64,
    pub uv_hdr: u64,
    pub uv_data: u64,
    pub coloc: u64,
}

impl AvdDpbSlotDvas {
    /// Carves the four compressed sub-planes and the colocated-MV store from one contiguous
    /// [`AvdH264BufferLayout::dpb_slot_span_bytes`] span.
    pub const fn from_contiguous(base: u64, layout: &AvdH264BufferLayout) -> Self {
        let y_hdr = base;
        let y_data = y_hdr + layout.dpb_y_hdr_bytes as u64;
        let uv_hdr = y_data + layout.dpb_y_data_bytes as u64;
        let uv_data = uv_hdr + layout.dpb_uv_hdr_bytes as u64;
        let coloc = base + layout.dpb_slot_total_bytes as u64;
        Self { y_hdr, y_data, uv_hdr, uv_data, coloc }
    }
}

/// Reference DPB entry passed in Stage 6 (`§5.5`, `§5.6`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AvdH264RefEntry {
    pub dvas: AvdDpbSlotDvas,
    pub poc_diff: i32,
    pub is_long_term: bool,
}

/// Optional custom H.264 4x4 and 8x8 scaling matrices (`§5.5`, Stage 8).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AvdH264ScalingLists {
    /// Bitmask of present 4x4 lists (`bits [5:0]`).
    pub mask_4x4: u8,
    /// Bitmask of present 8x8 lists (`bits [5:0]`).
    pub mask_8x8: u8,
    pub lists_4x4: [[u8; 16]; 6],
    pub lists_8x8: [[u8; 64]; 6],
}

impl Default for AvdH264ScalingLists {
    fn default() -> Self {
        Self {
            mask_4x4: 0,
            mask_8x8: 0,
            lists_4x4: [[0; 16]; 6],
            lists_8x8: [[0; 64]; 6],
        }
    }
}

impl AvdH264ScalingLists {
    pub const fn scaling_flags_word(&self) -> u32 {
        let m4 = (self.mask_4x4 & 0x3f) as u32;
        let m8 = (self.mask_8x8 & 0x3f) as u32;
        if m4 == 0 && m8 == 0 {
            0
        } else {
            0x0100_0000 | m4 | (m8 << 6)
        }
    }
}

/// One explicit weighted-prediction entry (`§5.5` `WTPRED_PAIR`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AvdH264WeightEntry {
    /// `0` = L0, `1` = L1.
    pub list: u8,
    /// `0` = Y, `1` = Cb, `2` = Cr.
    pub comp: u8,
    /// Reference list index `0..16`.
    pub ref_idx: u8,
    pub weight: i16,
    pub offset: i16,
}

/// Hardware slice type encoding for `SLICE_CMD` (`§5.5`): `2 = I`, `1 = P`, `0 = B`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum AvdH264SliceType {
    B = 0,
    P = 1,
    I = 2,
}

/// One H.264 VCL slice submission (`§5.5–§5.6`, States 9–12).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AvdH264SliceParams {
    pub slice_type: AvdH264SliceType,
    /// Slice VCL payload `SID 0` IOVA (after NAL header + stripped slice header).
    pub bs_dva: u64,
    /// Remaining byte length of the raw NAL starting at `bs_dva`.
    pub bs_len: u32,
    /// 3-bit CAVLC bit offset (`0` for CABAC, `0..7` for CAVLC, `§5.3`).
    pub cavlc_bit_offset: u8,
    pub first_mb_in_slice: u32,
    /// Final slice QP (`26 + pic_init_qp_minus26 + slice_qp_delta`).
    pub slice_qp: i32,
    pub dbf_idc: u8,
    pub alpha_c0_div2: i8,
    pub beta_div2: i8,
    pub cabac_init_idc: u8,
    pub temporal_direct: bool,
    pub b_l1_0_lt: bool,
    /// Indices into `AvdH264PicParams::refs` (`0..refs.len()`) for L0.
    pub ref_list_l0: Vec<u8>,
    /// Indices into `AvdH264PicParams::refs` (`0..refs.len()`) for L1 (B-slices only).
    pub ref_list_l1: Vec<u8>,
    /// `0` = off, `1` = explicit weights, `2` = implicit B bipred (`§5.5`).
    pub wp_mode: u8,
    pub luma_log2_weight_denom: u8,
    pub chroma_log2_weight_denom: u8,
    pub weights: Vec<AvdH264WeightEntry>,
}

/// Complete H.264 picture descriptor for `build_h264_cmdbuf` (`§5.5–§5.7`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AvdH264PicParams {
    pub fifo_slot: u8,
    pub mb_w: u32,
    pub mb_h: u32,
    pub is_idr: bool,
    /// `nal_ref_idc != 0`.
    pub is_reference: bool,
    pub chroma_format_idc: u8,
    pub separate_colour_plane: bool,
    pub bit_depth_luma_m8: u8,
    pub bit_depth_chroma_m8: u8,
    pub transform_8x8_mode_flag: bool,
    pub direct_8x8_inference_flag: bool,
    pub entropy_coding_mode_flag: bool,
    pub constrained_intra_pred_flag: bool,
    pub qpprime_y_zero_transform_bypass: bool,
    pub chroma_qp_index_offset: i8,
    pub second_chroma_qp_index_offset: i8,
    pub scratch_pipe0: u64,
    pub scratch_a: u64,
    pub scratch_b: u64,
    pub scratch_c: u64,
    pub scratch_d: u64,
    pub coloc_a: u64,
    /// Its `coloc` store receives this picture's motion.
    pub cur_dpb: AvdDpbSlotDvas,
    pub out_y: u64,
    pub out_y_stride: u32,
    pub out_uv: u64,
    pub out_uv_stride: u32,
    /// Active reference DPB entries (empty for IDR/intra-only pictures -> Stage 4, 52 words).
    pub refs: Vec<AvdH264RefEntry>,
    pub scaling: AvdH264ScalingLists,
    pub slices: Vec<AvdH264SliceParams>,
}

#[inline]
fn push_dva(out: &mut Vec<u32>, dva: u64) {
    out.push(dva as u32);
    out.push((dva >> 32) as u32);
}

#[inline]
fn push_dpb_dvas(out: &mut Vec<u32>, d: AvdDpbSlotDvas) {
    push_dva(out, d.y_hdr);
    push_dva(out, d.y_data);
    push_dva(out, d.uv_hdr);
    push_dva(out, d.uv_data);
}

/// Serializes one complete H.264 picture (all slices) into `CMDBUF[4]` hardware words (`§5.5–§5.7`).
pub fn build_h264_cmdbuf(pic: &AvdH264PicParams, out: &mut AvdCmdStream) -> Result<(), AvdError> {
    let AvdCmdStream { words, slice_starts } = out;
    words.clear();
    slice_starts.clear();
    if pic.mb_w == 0 || pic.mb_h == 0 || pic.slices.is_empty() || pic.refs.len() > 16 {
        return Err(AvdError::InvalidSurface);
    }
    let aligned_w = pic.mb_w * 16;
    let aligned_h = pic.mb_h * 16;
    let is_intra_only = pic.is_idr || pic.refs.is_empty();
    let slot_bits = u32::from(pic.fifo_slot & 0xf) << 4;

    // Stage 1 — Frame Start (`START_PIC`, `first_slice = 1`).
    words.push(0x2b00_0200 | slot_bits);

    // Stage 2 — Picture Header (13 words).
    // `PIC_CFG`: bit 19 = SWR pitch-linear NV12 output, bit 13 = intra-only (Stage 4 instead of
    // Stages 5/6), bit 12 = write the recon into its DPB slot (`§5.5`). Every picture owns a slot,
    // so bit 12 is always set, as in every picture seen to decode on hardware (`§5.7`); a
    // non-reference picture's slot is free again right after.
    let pic_cfg = 0x2db0_0000
        | (1 << 19)
        | (u32::from(is_intra_only) << 13)
        | (1 << 12)
        | 0x2e0;
    let pic_dim_px = ((aligned_h - 1) << 16) | (aligned_w - 1);
    let pic_dim_8x8 = ((pic.mb_h * 2 - 1) << 16) | (pic.mb_w * 2 - 1);
    let sps_cfg = (u32::from(pic.chroma_format_idc & 3) << 24)
        | (u32::from(pic.separate_colour_plane) << 23)
        | (u32::from(pic.bit_depth_luma_m8 & 0xf) << 19)
        | (u32::from(pic.bit_depth_chroma_m8 & 0xf) << 15)
        | 0x2800
        | (u32::from(pic.transform_8x8_mode_flag) << 7)
        | u32::from(pic.direct_8x8_inference_flag);
    let sps_pps_flags = (u32::from(!pic.is_idr) << 21)
        | (u32::from(pic.entropy_coding_mode_flag) << 20)
        | (u32::from(pic.constrained_intra_pred_flag) << 19)
        | (u32::from(pic.qpprime_y_zero_transform_bypass) << 18);
    let chroma_qp_off = (((pic.chroma_qp_index_offset as i32) as u32 & 0x1f) << 5)
        | ((pic.second_chroma_qp_index_offset as i32) as u32 & 0x1f);

    words.push(pic_cfg);
    words.push(0x0100_0000); // PIC_CFG2
    words.push(pic_dim_px);
    words.push(0x0000_0000); // PIC_CROP_OFF
    words.push(pic_dim_8x8);
    words.push(sps_cfg);
    words.push(sps_pps_flags);
    words.push(chroma_qp_off);
    words.push(0x0030_003a); // OUTPUT_FMT (pitch-linear 8-bit NV12 via SWR)
    words.push(DMA_HINT_READ_0);
    words.push(DMA_HINT_READ_1);
    push_dva(words, pic.scratch_pipe0);

    // Stage 4 (IDR / Intra-Only) or Stage 5 + Stage 6 (P/B).
    words.push(DMA_HINT_READ_0);
    words.push(DMA_HINT_READ_0);
    push_dva(words, pic.scratch_a);
    push_dva(words, pic.scratch_b);
    push_dva(words, pic.scratch_c);
    push_dva(words, pic.scratch_d);
    words.push(DMA_HINT_QOS);
    push_dpb_dvas(words, pic.cur_dpb);
    push_dva(words, pic.out_y);
    words.push(pic.out_y_stride);
    push_dva(words, pic.out_uv);
    words.push(pic.out_uv_stride);
    words.push(0x0000_0000); // TILE_OFFSET
    words.push(pic_dim_px);  // OUTPUT_DIM_PX

    let scaling_word = pic.scaling.scaling_flags_word();
    if is_intra_only {
        words.push(scaling_word);
    } else {
        words.push(DMA_HINT_READ_0); // DMA_HINT[4]
        push_dva(words, pic.coloc_a);
        push_dva(words, pic.cur_dpb.coloc);
        for _ in 0..4 {
            words.push(DMA_HINT_QOS); // DMA_HINT[6..9]
        }
        // Stage 6 — Reference DPB slots. `REF_DPB_META` bits [16:0] hold `cur_poc - ref_poc`
        // clamped to 16 bits as a 17-bit two's complement value, so a future (L1) reference sets
        // bit 16 as its sign (`§5.5`).
        let num_refs_m1 = ((pic.refs.len() - 1) as u32) & 0xf;
        for r in &pic.refs {
            let clamped = r.poc_diff.clamp(-32768, 32767) as u32;
            let meta = (num_refs_m1 << 28)
                | (1 << 24)
                | (u32::from(r.is_long_term) << 17)
                | (clamped & 0x1_ffff);
            words.push(meta);
            push_dpb_dvas(words, r.dvas);
        }
        words.push(scaling_word);
    }

    // Stage 8 — Optional custom scaling lists (`SCALING_FLAGS[11:0] != 0`).
    if (scaling_word & 0xfff) != 0 {
        for i in 0..6 {
            if (pic.scaling.mask_4x4 & (1 << i)) != 0 {
                for chunk in pic.scaling.lists_4x4[i].chunks_exact(4) {
                    words.push(u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
                }
            }
        }
        for i in 0..6 {
            if (pic.scaling.mask_8x8 & (1 << i)) != 0 {
                for chunk in pic.scaling.lists_8x8[i].chunks_exact(4) {
                    words.push(u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
                }
            }
        }
    }

    // Stage 9 + Stage 10/11/12 — Per-slice bitstream, QP/DBF, ref lists, weighted pred, commit.
    let slice_count = pic.slices.len();
    for (slice_idx, s) in pic.slices.iter().enumerate() {
        if slice_idx == 0 {
            slice_starts.push(0);
        } else {
            slice_starts.push(words.len());
            words.push(0x2b00_0000 | slot_bits);
        }
        let bit_off = if pic.entropy_coding_mode_flag {
            0u32
        } else {
            u32::from(s.cavlc_bit_offset & 7)
        };
        let bs_hi = 0x2d80_0000 | (bit_off << 15) | (((s.bs_dva >> 32) as u32) & 0x3ff);
        let mb_y = (s.first_mb_in_slice / pic.mb_w) & 0xfff;
        let mb_x = (s.first_mb_in_slice % pic.mb_w) & 0xfff;
        let mb_pos = 0x2c00_0000 | (mb_y << 12) | mb_x;
        let slice_qp = 0x2d90_0000 | (((s.slice_qp.clamp(0, 51) as u32) & 0x7f) << 10);
        let slice_dbf = 0x2da0_0000
            | (u32::from(s.dbf_idc == 0) << 17)
            | (u32::from(s.dbf_idc != 1) << 16)
            | (((s.beta_div2 as i32 as u32) & 0xf) << 12)
            | (((s.alpha_c0_div2 as i32 as u32) & 0xf) << 8);

        words.push(bs_hi);
        words.push(s.bs_dva as u32);
        words.push(s.bs_len);
        words.push(mb_pos);
        words.push(slice_qp);
        words.push(slice_dbf);

        let mut num_l0_m1 = 0u32;
        let mut num_l1_m1 = 0u32;
        if !is_intra_only && s.slice_type != AvdH264SliceType::I {
            if s.ref_list_l0.is_empty() || s.ref_list_l0.len() > 16 {
                return Err(AvdError::InvalidDpbSlot);
            }
            num_l0_m1 = (s.ref_list_l0.len() - 1) as u32;
            for (i, &dpb_ref) in s.ref_list_l0.iter().enumerate() {
                words.push(0x2dc0_0000 | (((i as u32) & 0xf) << 4) | u32::from(dpb_ref & 0xf));
            }
            if s.slice_type == AvdH264SliceType::B {
                if s.ref_list_l1.is_empty() || s.ref_list_l1.len() > 16 {
                    return Err(AvdError::InvalidDpbSlot);
                }
                num_l1_m1 = (s.ref_list_l1.len() - 1) as u32;
                for (j, &dpb_ref) in s.ref_list_l1.iter().enumerate() {
                    words.push(0x2dc0_0100 | (((j as u32) & 0xf) << 4) | u32::from(dpb_ref & 0xf));
                }
            }
            let wp_low = if s.slice_type == AvdH264SliceType::B && s.wp_mode == 2 {
                0x2d
            } else {
                (u32::from(s.luma_log2_weight_denom & 7) << 3)
                    | u32::from(s.chroma_log2_weight_denom & 7)
            };
            words.push(0x2dd0_0000 | (u32::from(s.wp_mode & 3) << 6) | wp_low);
            if s.wp_mode == 1 {
                for w in &s.weights {
                    let comp_base: u32 = match (w.list, w.comp) {
                        (0, 0) => 0x4000,
                        (0, 1) => 0x8000,
                        (0, 2) => 0xc000,
                        (1, 0) => 0x6000,
                        (1, 1) => 0xa000,
                        (1, 2) => 0xe000,
                        _ => continue,
                    };
                    let w0 = 0x2de0_0000
                        | comp_base
                        | (u32::from(w.ref_idx & 0xf) << 9)
                        | ((w.weight as i32 as u32) & 0x1ff);
                    let w1 = 0x2df0_0000 | ((w.offset as i32 as u32) & 0xffff);
                    words.push(w0);
                    words.push(w1);
                }
            }
        }

        if slice_idx == 0 {
            words.push(0x2a00_0000);
            words.push(((pic.mb_h - 1) << 12) | (pic.mb_w - 1));
        }

        // Bit 18 announces the motion store of the colocated picture `RefPicList1[0]` in the next two
        // words. A B slice hangs without it, a P slice with it (`§5.5`).
        let coloc = match (is_intra_only, s.slice_type, s.ref_list_l1.first()) {
            (false, AvdH264SliceType::B, Some(&k)) => {
                Some(pic.refs.get(usize::from(k)).ok_or(AvdError::InvalidDpbSlot)?.dvas.coloc)
            }
            _ => None,
        };
        let slice_cmd = 0x2d00_0000
            | (u32::from(coloc.is_some()) << 18)
            | (u32::from(s.slice_type as u8 & 3) << 16)
            | (u32::from(s.temporal_direct) << 15)
            | ((num_l0_m1 & 0xf) << 11)
            | ((num_l1_m1 & 0xf) << 7)
            | (u32::from(s.cabac_init_idc & 3) << 5)
            | (u32::from(s.b_l1_0_lt) << 4);
        words.push(slice_cmd);
        if let Some(dva) = coloc {
            push_dva(words, dva);
        }

        if slice_idx + 1 == slice_count {
            words.push(0x2b00_0400); // END_OF_PIC
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::collections::BTreeMap;
    use crate::regs::{power_down_avd, power_up_and_reset_avd};
    use alloc::vec;
    use core::cell::{Cell, RefCell};
    use makepad_os_apple_core::apple_adt::AdtAvd;
    use makepad_os_apple_core::apple_pmgr::PmgrBus;
    use makepad_os_core::hal::HalError;

    struct SimClock(Cell<u64>);
    impl Clock for SimClock {
        fn now_ns(&self) -> u64 {
            self.0.get()
        }
        fn wait(&self, ns: u64) {
            self.0.set(self.0.get() + ns);
        }
    }

    /// Simulated `VDEC` + wrapper: `VDEC` reads return `0` while the wrapper is idle (clock-gated,
    /// `§3.5` step 0), `END_OF_PIC` completes the front-end, and one `MCTL` kick plus the
    /// picture's end completes the back-end. A kick without a picture waits, which `FIFO_FLAG` bit 0
    /// shows (`§4.2`).
    struct SimVdecMmio {
        regs: RefCell<BTreeMap<u32, u32>>,
        writes: RefCell<Vec<(u32, u32)>>,
        fifo_words: RefCell<Vec<u32>>,
        /// `(front-end words pushed so far, kick word)` for every `MCTL` kick.
        kicks: RefCell<Vec<(usize, u32)>>,
        waiting_kicks: Cell<u32>,
        pictures: Cell<u32>,
        mctl_stuck: bool,
    }

    impl SimVdecMmio {
        fn new() -> Self {
            let mut m = BTreeMap::new();
            m.insert(AVD_VERSION_OFF, AVD_VERSION_V4_T8132);
            m.insert(AVD_CAPS_OFF, AVD_CAPS_T8132);
            m.insert(AVD_MCTL_STATUS, AVD_MCTL_RESET);
            m.insert(cmdbuf_cap(AVD_CH_AVP0), 128);
            m.insert(cmdbuf_used(AVD_CH_AVP0), 0);
            m.insert(cmdbuf_cap(AVD_CH_MCTL), 128);
            m.insert(cmdbuf_used(AVD_CH_MCTL), 0);
            Self {
                regs: RefCell::new(m),
                writes: RefCell::new(Vec::new()),
                fifo_words: RefCell::new(Vec::new()),
                kicks: RefCell::new(Vec::new()),
                waiting_kicks: Cell::new(0),
                pictures: Cell::new(0),
                mctl_stuck: false,
            }
        }

        fn first_write(&self, pred: impl Fn(u32, u32) -> bool) -> usize {
            self.writes.borrow().iter().position(|&(o, v)| pred(o, v)).unwrap()
        }

        fn last_write(&self, pred: impl Fn(u32, u32) -> bool) -> usize {
            self.writes.borrow().iter().rposition(|&(o, v)| pred(o, v)).unwrap()
        }
    }

    impl Mmio for SimVdecMmio {
        fn r8(&self, off: u32) -> u8 { self.r32(off) as u8 }
        fn r16(&self, off: u32) -> u16 { self.r32(off) as u16 }
        fn r32(&self, off: u32) -> u32 {
            let r = self.regs.borrow();
            let vdec = (0x0110_0000..0x0111_0000).contains(&off);
            if vdec && r.get(&AVD_WRAP_IDLE) == Some(&1) {
                return 0;
            }
            if off == AVD_MCTL_STATUS && self.mctl_stuck {
                return 0x2f;
            }
            let waiting = off == fifo_flag(0) && self.waiting_kicks.get() != 0;
            *r.get(&off).unwrap_or(&0) | u32::from(waiting)
        }
        fn r64(&self, _off: u32) -> u64 { 0 }
        fn w8(&self, _off: u32, _v: u8) {}
        fn w16(&self, _off: u32, _v: u16) {}
        fn w32(&self, off: u32, v: u32) {
            self.writes.borrow_mut().push((off, v));
            let mut r = self.regs.borrow_mut();
            if off == cmdbuf_data(AVD_CH_AVP0) {
                self.fifo_words.borrow_mut().push(v);
                if v == 0x2b00_0400 {
                    r.insert(int_status(AVD_CH_AVP0), AVD_INT_DONE_BIT);
                    self.pictures.set(self.pictures.get() + 1);
                }
            } else if off == cmdbuf_data(AVD_CH_MCTL) {
                self.kicks.borrow_mut().push((self.fifo_words.borrow().len(), v));
                self.waiting_kicks.set(self.waiting_kicks.get() + 1);
            } else if off == int_status(AVD_CH_AVP0)
                || off == int_status(AVD_CH_MCTL)
                || off == fifo_flag(0)
            {
                let cur = *r.get(&off).unwrap_or(&0);
                r.insert(off, cur & !v);
            } else {
                r.insert(off, v);
            }
            if self.waiting_kicks.get() != 0 && self.pictures.get() != 0 {
                self.waiting_kicks.set(self.waiting_kicks.get() - 1);
                self.pictures.set(self.pictures.get() - 1);
                r.insert(int_status(AVD_CH_MCTL), AVD_INT_DONE_BIT);
                r.insert(fifo_flag(0), 0x2);
            }
        }
        fn w64(&self, _off: u32, _v: u64) {}
    }

    /// The simulated decoder, whose back-end shows nothing before it is let go.
    struct LateBackEnd(SimVdecMmio, Cell<bool>);
    impl Mmio for LateBackEnd {
        fn r8(&self, off: u32) -> u8 { self.r32(off) as u8 }
        fn r16(&self, off: u32) -> u16 { self.r32(off) as u16 }
        fn r32(&self, off: u32) -> u32 { if off == int_status(AVD_CH_MCTL) && !self.1.get() { 0 } else { self.0.r32(off) } }
        fn r64(&self, off: u32) -> u64 { self.0.r64(off) }
        fn w8(&self, off: u32, v: u8) { self.0.w8(off, v) }
        fn w16(&self, off: u32, v: u16) { self.0.w16(off, v) }
        fn w32(&self, off: u32, v: u32) { self.0.w32(off, v) }
        fn w64(&self, off: u32, v: u64) { self.0.w64(off, v) }
    }

    fn dpb(base: u64) -> AvdDpbSlotDvas {
        AvdDpbSlotDvas {
            y_hdr: base,
            y_data: base + 0x4000,
            uv_hdr: base + 0x4_0000,
            uv_data: base + 0x4_4000,
            coloc: base + 0x6_4000,
        }
    }

    fn p_slice(first_mb_in_slice: u32, bs_dva: u64, bs_len: u32) -> AvdH264SliceParams {
        AvdH264SliceParams {
            slice_type: AvdH264SliceType::P,
            bs_dva,
            bs_len,
            cavlc_bit_offset: 0,
            first_mb_in_slice,
            slice_qp: 26,
            dbf_idc: 0,
            alpha_c0_div2: 0,
            beta_div2: 0,
            cabac_init_idc: 0,
            temporal_direct: false,
            b_l1_0_lt: false,
            ref_list_l0: vec![0],
            ref_list_l1: Vec::new(),
            wp_mode: 0,
            luma_log2_weight_denom: 0,
            chroma_log2_weight_denom: 0,
            weights: Vec::new(),
        }
    }

    /// The live `640x360` P-frame of `§5.7`.
    fn golden_p_pic() -> AvdH264PicParams {
        AvdH264PicParams {
            fifo_slot: 0,
            mb_w: 40,
            mb_h: 23,
            is_idr: false,
            is_reference: true,
            chroma_format_idc: 1,
            separate_colour_plane: false,
            bit_depth_luma_m8: 0,
            bit_depth_chroma_m8: 0,
            transform_8x8_mode_flag: true,
            direct_8x8_inference_flag: true,
            entropy_coding_mode_flag: true,
            constrained_intra_pred_flag: false,
            qpprime_y_zero_transform_bypass: false,
            chroma_qp_index_offset: 0,
            second_chroma_qp_index_offset: 0,
            scratch_pipe0: 0x100_0129_0000,
            scratch_a: 0x100_012a_0000,
            scratch_b: 0x100_012b_0000,
            scratch_c: 0x100_012c_0000,
            scratch_d: 0x100_012d_0000,
            coloc_a: 0x100_012e_0000,
            cur_dpb: AvdDpbSlotDvas { coloc: 0x100_012f_0000, ..dpb(0x100_0200_0000) },
            out_y: 0x100_0108_c200,
            out_y_stride: 640,
            out_uv: 0x100_010c_5a00,
            out_uv_stride: 640,
            refs: vec![AvdH264RefEntry {
                dvas: dpb(0x100_0300_0000),
                poc_diff: 1,
                is_long_term: false,
            }],
            scaling: AvdH264ScalingLists::default(),
            slices: vec![p_slice(0, 0x100_010e_8008, 0x1b)],
        }
    }

    #[test]
    fn direct_init_holds_m3_in_reset_and_enables_all_vdec_blocks_and_dma_clients() {
        // Verify exact bank-slot-13 MCTL register offsets (`§4.1`, avoiding slot-12 unused OVP3).
        assert_eq!(cmdbuf_data(AVD_CH_MCTL), 0x0110_0040);
        assert_eq!(cmdbuf_cap(AVD_CH_MCTL), 0x0110_0078);
        assert_eq!(cmdbuf_used(AVD_CH_MCTL), 0x0110_00b0);
        assert_eq!(int_enable(AVD_CH_MCTL), 0x0110_0190);
        assert_eq!(int_status(AVD_CH_MCTL), 0x0110_01c8);
        assert_eq!(fifo_wp(0), 0x0110_0284);
        assert_eq!(fifo_rp(0), 0x0110_02c0);

        let mmio = SimVdecMmio::new();
        let clk = SimClock(Cell::new(0));
        // The sim reads `VDEC` as `0` while the wrapper is idle, so the right identity proves it
        // is read only after Phase E un-idles the wrapper.
        let (ver, caps, st) = direct_init_avd_v4(&mmio, &clk).unwrap();
        assert_eq!(ver, AVD_VERSION_V4_T8132);
        assert_eq!(caps, AVD_CAPS_T8132);
        assert_eq!(st, AVD_MCTL_RESET);

        // Cortex-M3 MUST stay permanently held in reset (`0xe`) and wrapper un-idled (`0`).
        assert_eq!(mmio.r32(AVD_M3_CPU_CTRL_OFF), 0xe);
        assert_eq!(mmio.r32(AVD_WRAP_IDLE), 0x0);
        assert_eq!(mmio.r32(AVD_WRAP_CORE_EN), 0x3);
        assert_eq!(mmio.r32(AVD_MCTL_CONFIG_MODE), 0xc000_0000);
        for i in 0..12u32 {
            assert_eq!(mmio.r32(0x0110_1000 + i * 0x100), 0xc000_0000);
        }
        for i in 0..8u32 {
            assert_eq!(mmio.r32(0x0110_4000 + i * 0x100), 0xc000_0000);
        }
        // Back-end pixel DMA channels (`e6c0`, `e700`) get bit 30; `e980` (`RDDMAZIP`) gets `0x8000_0003`.
        assert_eq!(mmio.r32(0x0110_e6c0), 0xc023_4272);
        assert_eq!(mmio.r32(0x0110_e700), 0xc023_4272);
        assert_eq!(mmio.r32(0x0110_e980), 0x8055_0007);
        assert_eq!(mmio.r32(0x0110_c080), 0xc002_07ff);
        assert_eq!(mmio.r32(0x0110_d5c0), 0xc001_13ff);
        assert_eq!(mmio.r32(0x0110_e940), 0xc002_07ff);
        assert_eq!(mmio.r32(AVD_MCTL_IRQ_EN), 0x5);
    }

    #[test]
    fn direct_init_holds_wrapper_idle_through_phase_d_and_reports_an_engine_that_was_not_reset() {
        let mmio = SimVdecMmio::new();
        let clk = SimClock(Cell::new(0));
        direct_init_avd_v4(&mmio, &clk).unwrap();

        // Phase A (`§3.1`): fabric wake first, then wrapper idle before any `VDEC` access.
        let writes = mmio.writes.borrow().clone();
        assert_eq!(writes[0], (AVD_FAB_ACTIVE_GATE, 0x0001_0001));
        assert_eq!(writes[1], (AVD_FAB_LINK_ACTIVE, 0x0004_1337));
        assert_eq!(writes[2], (AVD_WRAP_IDLE, 1));
        let idle: Vec<u32> = writes.iter().filter(|w| w.0 == AVD_WRAP_IDLE).map(|w| w.1).collect();
        assert_eq!(idle, [1, 0]);
        let idle_on = mmio.first_write(|o, v| o == AVD_WRAP_IDLE && v == 1);
        let idle_off = mmio.first_write(|o, v| o == AVD_WRAP_IDLE && v == 0);
        let first_vdec = mmio.first_write(|o, _| (0x0110_0000..0x0111_0000).contains(&o));
        let last_phase_d = mmio.last_write(|o, _| o == 0x0000_10fc);
        let core_en = mmio.first_write(|o, _| o == AVD_WRAP_CORE_EN);
        let first_enable = mmio.first_write(|o, v| o == 0x0110_1000 && v == 0xc000_0000);
        assert!(idle_on < first_vdec);
        // Phase E step 0 (`§3.5`): un-idle only after Phase D, before enabling anything.
        assert!(last_phase_d < idle_off && idle_off < core_en && core_en < first_enable);

        // An engine still showing an earlier picture's status fails init after a bounded wait.
        let stuck = SimVdecMmio { mctl_stuck: true, ..SimVdecMmio::new() };
        let clk = SimClock(Cell::new(0));
        match direct_init_avd_v4(&stuck, &clk) {
            Err(AvdError::HardwareFault { mctl_status, .. }) => assert_eq!(mctl_status, 0x2f),
            other => panic!("stuck MCTL must fail init, got {other:?}"),
        }
        assert!(clk.0.get() >= AVD_INIT_RESET_TIMEOUT_NS && clk.0.get() < 2 * AVD_INIT_RESET_TIMEOUT_NS);
    }

    #[test]
    fn h264_buffer_layout_matches_spec_table_from_640x360_to_4k() {
        let l360 = AvdH264BufferLayout::compute(640, 360, 4).unwrap();
        assert_eq!((l360.mb_w, l360.mb_h, l360.aligned_w, l360.aligned_h), (40, 23, 640, 368));
        assert_eq!(l360.dpb_y_data_bytes, 0x3_c000);
        assert_eq!(l360.dpb_y_hdr_bytes, 0x4000);
        assert_eq!(l360.dpb_uv_data_bytes, 0x2_0000);
        assert_eq!(l360.dpb_uv_hdr_bytes, 0x4000);
        assert_eq!(l360.coloc_b_bytes, 80 << 10);
        assert_eq!(l360.out_y_stride, 640);

        let l1080 = AvdH264BufferLayout::compute(1920, 1080, 4).unwrap();
        assert_eq!((l1080.mb_w, l1080.mb_h, l1080.aligned_w, l1080.aligned_h), (120, 68, 1920, 1088));
        assert_eq!(l1080.dpb_y_data_bytes, 0x20_0000);
        assert_eq!(l1080.dpb_y_hdr_bytes, 0x2_0000);
        assert_eq!(l1080.dpb_uv_data_bytes, 0x10_0000);
        assert_eq!(l1080.dpb_uv_hdr_bytes, 0x8000);
        assert_eq!(l1080.dpb_slot_total_bytes, 0x32_8000);
        assert_eq!(l1080.coloc_b_bytes, 608 << 10);
        assert_eq!(l1080.out_y_stride, 1920);

        let l4k = AvdH264BufferLayout::compute(3840, 2160, 4).unwrap();
        assert_eq!((l4k.mb_w, l4k.mb_h, l4k.aligned_w, l4k.aligned_h), (240, 135, 3840, 2160));
        assert_eq!(l4k.dpb_y_data_bytes, 0x7f_8000);
        assert_eq!(l4k.dpb_y_hdr_bytes, 0x8_0000);
        assert_eq!(l4k.dpb_uv_data_bytes, 0x3f_c000);
        assert_eq!(l4k.dpb_uv_hdr_bytes, 0x2_0000);
        assert_eq!(l4k.dpb_slot_total_bytes, 0xc9_4000);
        assert_eq!(l4k.coloc_b_bytes, 0x25_c000);
        assert_eq!(l4k.out_y_stride, 3840);
    }

    #[test]
    fn h264_bitstream_span_grows_past_the_resolution_default() {
        let l4k = AvdH264BufferLayout::compute(3840, 2160, 5).unwrap();
        assert_eq!(l4k.bitstream_bytes, 4 << 20);
        assert_eq!(l4k.bitstream_span_bytes(3 << 20), 4 << 20);
        assert_eq!(l4k.bitstream_span_bytes(4 << 20), 4 << 20);
        // A 4K IDR whose slice payloads outgrow 4 MiB gets a strictly larger span, never the same one.
        assert_eq!(l4k.bitstream_span_bytes((5 << 20) + 16), 8 << 20);
        assert_eq!(l4k.bitstream_span_bytes((9 << 20) + 16), 16 << 20);
        let l360 = AvdH264BufferLayout::compute(640, 360, 4).unwrap();
        assert_eq!(l360.bitstream_span_bytes((300 << 10) + 16), 512 << 10);
        for need in [1usize, 4 << 20, (4 << 20) + 1, 37 << 20] {
            let span = l4k.bitstream_span_bytes(need);
            assert!(span >= need && span % PAGE_SIZE_16K == 0);
        }
    }

    #[test]
    fn h264_cmdbuf_matches_live_640x360_72_word_p_frame_and_52_word_idr_golden_vectors() {
        // 1. Live-verified 72-word 640x360 P-frame golden vector (§5.7).
        let p_pic = golden_p_pic();
        let mut cmd = AvdCmdStream::default();
        build_h264_cmdbuf(&p_pic, &mut cmd).unwrap();
        let expected_p: [u32; 72] = [
            0x2b00_0200,
            0x2db8_12e0, 0x0100_0000, 0x016f_027f, 0x0000_0000,
            0x002d_004f, 0x0100_2881, 0x0030_0000, 0x0000_0000,
            0x0030_003a, 0x0414_0014, 0x0014_0014,
            0x0129_0000, 0x0000_0100,
            0x0414_0014, 0x0414_0014,
            0x012a_0000, 0x0000_0100, 0x012b_0000, 0x0000_0100,
            0x012c_0000, 0x0000_0100, 0x012d_0000, 0x0000_0100,
            0x0007_0007,
            0x0200_0000, 0x0000_0100, 0x0200_4000, 0x0000_0100,
            0x0204_0000, 0x0000_0100, 0x0204_4000, 0x0000_0100,
            0x0108_c200, 0x0000_0100, 0x0000_0280,
            0x010c_5a00, 0x0000_0100, 0x0000_0280,
            0x0000_0000, 0x016f_027f,
            0x0414_0014,
            0x012e_0000, 0x0000_0100, 0x012f_0000, 0x0000_0100,
            0x0007_0007, 0x0007_0007, 0x0007_0007, 0x0007_0007,
            0x0100_0001,
            0x0300_0000, 0x0000_0100, 0x0300_4000, 0x0000_0100,
            0x0304_0000, 0x0000_0100, 0x0304_4000, 0x0000_0100,
            0x0000_0000,
            0x2d80_0100, 0x010e_8008, 0x0000_001b, 0x2c00_0000,
            0x2d90_6800, 0x2da3_0000, 0x2dc0_0000, 0x2dd0_0000,
            0x2a00_0000, 0x0001_6027, 0x2d01_0000, 0x2b00_0400,
        ];
        assert_eq!(cmd.words.as_slice(), &expected_p);
        assert_eq!(cmd.slice_starts, [0]);

        // 2. Live-verified 52-word 640x360 IDR golden vector (§5.7).
        let mut idr_pic = p_pic;
        idr_pic.is_idr = true;
        idr_pic.refs.clear();
        idr_pic.slices[0].slice_type = AvdH264SliceType::I;
        idr_pic.slices[0].ref_list_l0.clear();
        build_h264_cmdbuf(&idr_pic, &mut cmd).unwrap();
        let words = &cmd.words;
        assert_eq!(words.len(), 52);
        assert_eq!(words[0], 0x2b00_0200);
        assert_eq!(words[1], 0x2db8_32e0);
        assert_eq!(words[7], 0x0010_0000);
        assert_eq!(words[41], 0x0000_0000); // SCALING_FLAGS
        assert_eq!(words[42], 0x2d80_0100);
        assert_eq!(words[46], 0x2d90_6800);
        assert_eq!(words[47], 0x2da3_0000);
        assert_eq!(words[48], 0x2a00_0000);
        assert_eq!(words[49], 0x0001_6027);
        assert_eq!(words[50], 0x2d02_0000);
        assert_eq!(words[51], 0x2b00_0400);

        // A non-reference picture writes its recon like any other (`PIC_CFG` bit 12, `§5.5`).
        idr_pic.is_reference = false;
        build_h264_cmdbuf(&idr_pic, &mut cmd).unwrap();
        assert_eq!(cmd.words[1], 0x2db8_32e0);
        idr_pic.is_reference = true;
        build_h264_cmdbuf(&idr_pic, &mut cmd).unwrap();

        // 3. Submit through Direct-AP FIFO poll & clean AXI drain.
        let mmio = SimVdecMmio::new();
        let clk = SimClock(Cell::new(0));
        let res = direct_submit_words(
            &mmio,
            AVD_CH_AVP0,
            0,
            0x100_0010_0000,
            AVD_VP_FIFO_BYTES as u32,
            &cmd,
            &clk,
            500_000_000,
        )
        .unwrap();
        assert_eq!(res.int_status, AVD_INT_DONE_BIT);
        assert_eq!(mmio.fifo_words.borrow().as_slice(), cmd.words.as_slice());
        assert_eq!(mmio.kicks.borrow().iter().map(|k| k.1).collect::<Vec<_>>(), [AVD_MCTL_KICK]);
        assert_eq!(mmio.r32(int_status(AVD_CH_AVP0)), 0);
        assert_eq!(mmio.r32(int_status(AVD_CH_MCTL)), 0);
        assert_eq!(mmio.r32(fifo_flag(0)), 0);
        direct_drain_axi(&mmio, &clk).unwrap();
        direct_idle(&mmio);
        assert_eq!(mmio.r32(AVD_WRAP_IDLE), 1);
    }

    #[test]
    fn h264_ref_dpb_meta_encodes_multi_ref_b_pictures_with_signed_poc_diffs() {
        // A non-reference B picture between a past and a future short-term reference, plus a
        // long-term one; poc diffs past the 16-bit range clamp before the 17-bit field mask.
        let mut b_pic = golden_p_pic();
        b_pic.is_reference = false;
        b_pic.refs = vec![
            AvdH264RefEntry { dvas: dpb(0x100_0300_0000), poc_diff: 2, is_long_term: false },
            AvdH264RefEntry { dvas: dpb(0x100_0400_0000), poc_diff: -2, is_long_term: false },
            AvdH264RefEntry { dvas: dpb(0x100_0500_0000), poc_diff: 4, is_long_term: true },
            AvdH264RefEntry { dvas: dpb(0x100_0600_0000), poc_diff: -40_000, is_long_term: false },
            AvdH264RefEntry { dvas: dpb(0x100_0700_0000), poc_diff: 40_000, is_long_term: false },
        ];
        let s = &mut b_pic.slices[0];
        s.slice_type = AvdH264SliceType::B;
        s.ref_list_l0 = vec![0, 2];
        s.ref_list_l1 = vec![1];
        s.wp_mode = 2;

        let mut cmd = AvdCmdStream::default();
        build_h264_cmdbuf(&b_pic, &mut cmd).unwrap();
        let w = &cmd.words;
        assert_eq!(w[1], 0x2db8_12e0); // inter, recon written
        let meta: Vec<u32> = (0..5).map(|k| w[50 + 9 * k]).collect();
        assert_eq!(meta, [0x4100_0002, 0x4101_fffe, 0x4102_0004, 0x4101_8000, 0x4100_7fff]);
        assert_eq!(&w[51..55], &[0x0300_0000, 0x100, 0x0300_4000, 0x100]);
        assert_eq!(&w[60..64], &[0x0400_0000, 0x100, 0x0400_4000, 0x100]);
        assert_eq!(w[95], 0); // SCALING_FLAGS after the last reference
        // Slice: L0 = refs {0, 2}, L1 = ref {1}, implicit bipred, then the B `SLICE_CMD`.
        assert_eq!(&w[102..106], &[0x2dc0_0000, 0x2dc0_0012, 0x2dc0_0101, 0x2dd0_00ad]);
        // The picture's own motion store sits in its header, the colocated one after `SLICE_CMD`.
        assert_eq!((w[44], w[45]), (0x012f_0000, 0x100));
        assert_eq!(&w[108..], &[0x2d04_0800, 0x0406_4000, 0x100, 0x2b00_0400]);

        // Each B slice names its own `RefPicList1[0]`; I and P slices of the picture name none.
        let b = b_pic.slices[0].clone();
        b_pic.slices.push(AvdH264SliceParams { first_mb_in_slice: 300, ref_list_l1: vec![3], ..b.clone() });
        b_pic.slices.push(p_slice(600, 0x100_010f_0000, 0x4000));
        b_pic.slices.push(AvdH264SliceParams { slice_type: AvdH264SliceType::I, first_mb_in_slice: 800, ..b });
        build_h264_cmdbuf(&b_pic, &mut cmd).unwrap();
        let w = &cmd.words;
        let next = [&cmd.slice_starts[1..], &[w.len() - 1][..]].concat();
        assert_eq!(w[next[0] - 3..next[0]], [0x2d04_0800, 0x0406_4000, 0x100]);
        assert_eq!(w[next[1] - 3..next[1]], [0x2d04_0800, 0x0606_4000, 0x100]);
        assert_eq!((w[next[2] - 1], w[next[3] - 1]), (0x2d01_0000, 0x2d02_0000));

        // A colocated index outside the reference table is refused.
        b_pic.slices[1].ref_list_l1 = vec![5];
        assert_eq!(build_h264_cmdbuf(&b_pic, &mut cmd), Err(AvdError::InvalidDpbSlot));
    }

    #[test]
    fn h264_multi_slice_picture_kicks_mctl_once_and_leaves_no_kick_waiting() {
        let mut pic = golden_p_pic();
        pic.slices = vec![
            p_slice(0, 0x100_010e_8000, 0x4000),
            p_slice(300, 0x100_010e_c000, 0x4000),
            p_slice(600, 0x100_010f_0000, 0x4000),
        ];
        let mut cmd = AvdCmdStream::default();
        build_h264_cmdbuf(&pic, &mut cmd).unwrap();
        let w = &cmd.words;
        assert_eq!(cmd.slice_starts.len(), 3);
        assert_eq!(cmd.slice_starts[0], 0);
        for &s in &cmd.slice_starts[1..] {
            assert_eq!(w[s], 0x2b00_0000); // `START_PIC` with `first_slice = 0`
        }
        // `SLICE_MB_POS` of slices 1 and 2 (`mb_w = 40`): 300 -> (7, 20), 600 -> (15, 0).
        assert_eq!(w[cmd.slice_starts[1] + 4], 0x2c00_7014);
        assert_eq!(w[cmd.slice_starts[2] + 4], 0x2c00_f000);
        assert_eq!(w.iter().filter(|&&x| x == 0x2a00_0000).count(), 1); // `PIC_MB_DIM` on slice 0 only
        assert_eq!(w.iter().filter(|&&x| x == 0x2b00_0400).count(), 1);
        assert_eq!(*w.last().unwrap(), 0x2b00_0400);

        // Sleeping instead of polling: the front-end is done first and stops asking, so its done
        // bit does not hold up the line that has to announce the back-end.
        {
            let mmio = LateBackEnd(SimVdecMmio::new(), Cell::new(false));
            let clk = SimClock(Cell::new(0));
            build_h264_cmdbuf(&pic, &mut cmd).unwrap();
            let asks = |ch| mmio.r32(int_enable(ch)) & AVD_INT_DONE_BIT != 0;
            let sleeps = Cell::new(0);
            let got = direct_submit_words_with_wait(&mmio, AVD_CH_AVP0, 0, 0x100_0010_0000, AVD_VP_FIFO_BYTES as u32, &cmd, &clk, 500_000_000, || {
                sleeps.set(sleeps.get() + 1);
                assert!(!asks(AVD_CH_AVP0) && asks(AVD_CH_MCTL));
                mmio.1.set(sleeps.get() == 2);
            });
            assert!(got.is_ok_and(|r| r.int_status & AVD_INT_DONE_BIT != 0));
            assert_eq!(sleeps.get(), 2, "one look for each return");
            // A back-end that never finishes ends in the picture's timeout.
            let mmio = LateBackEnd(SimVdecMmio::new(), Cell::new(false));
            let got = direct_submit_words_with_wait(&mmio, AVD_CH_AVP0, 0, 0x100_0010_0000, AVD_VP_FIFO_BYTES as u32, &cmd, &clk, 500_000_000,
                || clk.wait(50_000_000));
            assert!(matches!(got, Err(AvdError::HardwareFault { .. })));
        }

        // I, P and B pictures of one to three slices, back to back on one engine.
        let mmio = SimVdecMmio::new();
        let clk = SimClock(Cell::new(0));
        let submit = |cmd: &AvdCmdStream| {
            direct_submit_words(&mmio, AVD_CH_AVP0, 0, 0x100_0010_0000, AVD_VP_FIFO_BYTES as u32, cmd, &clk, 500_000_000)
        };
        for ty in [AvdH264SliceType::I, AvdH264SliceType::P, AvdH264SliceType::B] {
            for count in 1..=3 {
                let mut pic = pic.clone();
                pic.slices.truncate(count);
                pic.slices.iter_mut().for_each(|s| (s.slice_type, s.ref_list_l1) = (ty, vec![0]));
                if ty == AvdH264SliceType::I {
                    pic.is_idr = true;
                    pic.refs.clear();
                }
                build_h264_cmdbuf(&pic, &mut cmd).unwrap();
                assert_eq!(cmd.slice_starts.len(), count);
                mmio.fifo_words.borrow_mut().clear();
                mmio.kicks.borrow_mut().clear();
                submit(&cmd).unwrap();
                assert_eq!(mmio.fifo_words.borrow().as_slice(), cmd.words.as_slice());
                let kicks = mmio.kicks.borrow();
                assert!(matches!(kicks[..], [(1.., AVD_MCTL_KICK)]), "{ty:?} x{count}: {kicks:x?}");
                assert_eq!(mmio.r32(fifo_flag(0)), 0, "{ty:?} x{count} left a kick waiting");
            }
        }
        assert_eq!(mctl_kick(3), 0x2b00_023f);

        // An empty stream is refused before touching hardware.
        let writes = mmio.writes.borrow().len();
        assert_eq!(submit(&AvdCmdStream::default()), Err(AvdError::InvalidSurface));
        assert_eq!(mmio.writes.borrow().len(), writes);
    }

    const AVD_SYS_PS: u64 = 0x3_8070_0580;

    /// A wedged `AVD v4` and its `AVD_SYS` PMGR register. As on hardware, an `ARST` pulse on the
    /// powered domain changes nothing; only taking its power away resets it.
    struct HungAvd {
        regs: RefCell<BTreeMap<u32, u32>>,
        ps: Cell<u32>,
        ps_writes: RefCell<Vec<u32>>,
        /// `MCTL_STATUS` of the wedge: `0x2f` before the back-end took the picture, `0` within it.
        mctl: Cell<u32>,
        wedged: Cell<bool>,
    }

    impl HungAvd {
        fn new(mctl: u32) -> Self {
            let regs = [
                (AVD_VERSION_OFF, AVD_VERSION_V4_T8132),
                (AVD_CAPS_OFF, AVD_CAPS_T8132),
                (AVD_FAB_ACTIVE_GATE, 0x0001_0001),
                (AVD_FAB_LINK_ACTIVE, 0x0004_1331),
                (AVD_FAB_LLT_TLIMIT, 0x0030_0000),
                (AVD_FAB_BULK_TLIMIT, 0x0100_0040),
            ];
            Self {
                regs: RefCell::new(regs.into_iter().collect()),
                ps: Cell::new(0xff),
                ps_writes: RefCell::new(Vec::new()),
                mctl: Cell::new(mctl),
                wedged: Cell::new(true),
            }
        }
    }

    impl Mmio for HungAvd {
        fn r8(&self, off: u32) -> u8 { self.r32(off) as u8 }
        fn r16(&self, off: u32) -> u16 { self.r32(off) as u16 }
        fn r32(&self, off: u32) -> u32 {
            match off {
                AVD_MCTL_STATUS => self.mctl.get(),
                _ => *self.regs.borrow().get(&off).unwrap_or(&0),
            }
        }
        fn r64(&self, _off: u32) -> u64 { 0 }
        fn w8(&self, _off: u32, _v: u8) {}
        fn w16(&self, _off: u32, _v: u16) {}
        fn w32(&self, off: u32, v: u32) {
            self.regs.borrow_mut().insert(off, v);
        }
        fn w64(&self, _off: u32, _v: u64) {}
    }

    impl PmgrBus for HungAvd {
        fn read_u32(&self, pa: u64) -> Result<u32, HalError> {
            assert_eq!(pa, AVD_SYS_PS);
            Ok(self.ps.get())
        }
        fn write_u32(&self, pa: u64, v: u32) -> Result<(), HalError> {
            assert_eq!(pa, AVD_SYS_PS);
            self.ps_writes.borrow_mut().push(v);
            if v & 0xf == 0 {
                self.wedged.set(false);
                self.mctl.set(AVD_MCTL_RESET);
                let mut regs = self.regs.borrow_mut();
                regs.insert(AVD_FAB_ACTIVE_GATE, 0x0001_0000);
                regs.insert(AVD_FAB_LINK_ACTIVE, 0x0004_1336);
            }
            self.ps.set((v & !0xf0) | ((v & 0xf) << 4));
            Ok(())
        }
    }

    #[test]
    fn hang_recovery_needs_a_power_cycle_and_the_fabric_link_proves_it_happened() {
        let mut desc = AdtAvd { pmgr_chain_len: 1, reset_ps_reg: Some(AVD_SYS_PS), ..AdtAvd::default() };
        desc.pmgr_chain[0] = AVD_SYS_PS;
        let clk = SimClock(Cell::new(0));

        for mctl in [0x2f, 0x0] {
            // `ARST` alone leaves the wedge. Init notices only when the back-end was between
            // pictures; a back-end stuck inside one reads like a fresh engine, the link does not.
            let avd = HungAvd::new(mctl);
            direct_drain_axi(&avd, &clk).unwrap();
            assert_eq!((avd.r32(AVD_FAB_LLT_TLIMIT), avd.r32(AVD_FAB_BULK_TLIMIT)), (0, 0));
            assert_eq!(avd.r32(AVD_FAB_ACTIVE_GATE) & avd.r32(AVD_FAB_LINK_ACTIVE) & 1, 1);
            direct_idle(&avd);
            power_up_and_reset_avd(&desc, &avd, &clk).unwrap();
            assert!(avd.wedged.get() && !direct_was_reset(&avd));
            assert_eq!(direct_init_avd_v4(&avd, &clk).is_ok(), mctl == 0);
            assert!(!direct_was_reset(&avd));

            direct_drain_axi(&avd, &clk).unwrap();
            direct_idle(&avd);
            avd.ps_writes.borrow_mut().clear();
            power_down_avd(&desc, &avd, &clk).unwrap();
            power_up_and_reset_avd(&desc, &avd, &clk).unwrap();
            assert_eq!(avd.ps_writes.borrow().as_slice(), [0xf0, 0x0f, 0x8000_00ff, 0xff]);
            assert!(!avd.wedged.get() && direct_was_reset(&avd));
            assert_eq!(direct_init_avd_v4(&avd, &clk).unwrap().2, AVD_MCTL_RESET);
            assert_eq!(avd.r32(AVD_FAB_BULK_TLIMIT), 0x0100_0040);
        }
    }
}
