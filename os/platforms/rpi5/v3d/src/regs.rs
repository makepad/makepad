//! BCM2712 physical register addresses, GPU card §§1–3.
pub const HUB: u64 = 0x10_0200_0000;
pub const CORE: u64 = 0x10_0200_8000;
pub const SMS: u64 = 0x10_0203_0800;
pub const PM: u64 = 0x10_7d20_0000;
pub const APERTURES: [(u64, u64); 4] = [
    (HUB, 0x4000), (CORE, 0x6000), (SMS, 0x700), (PM, 0x308),
];
pub const HUB_SPI: u32 = 250;
pub const CORE_SPI: u32 = 249;
pub const PM_GRAFX: u64 = PM + 0x10c;
pub const PM_PASSWORD: u32 = 0x5a00_0000;
pub const POWUP: u32 = 1;
pub const POWOK: u32 = 2;
pub const ISPOW: u32 = 4;
pub const V3DRSTN: u32 = 1 << 6;
pub const SMS_REE_CS: u64 = SMS;

pub const HUB_IDENT0: u64 = HUB + 8;
pub const HUB_IDENT1: u64 = HUB + 12;
pub const HUB_IDENT2: u64 = HUB + 16;
pub const HUB_IDENT3: u64 = HUB + 20;
pub const HUB_UIFCFG: u64 = HUB + 4;
pub const CTL_IDENT0: u64 = CORE;
pub const CTL_IDENT1: u64 = CORE + 4;
pub const CTL_IDENT2: u64 = CORE + 8;
pub const SLCACTL: u64 = CORE + 0x24;
pub const L2TCACTL: u64 = CORE + 0x30;
pub const L2TFLSTA: u64 = CORE + 0x34;
pub const L2TFLEND: u64 = CORE + 0x38;
pub const TMUWCF: u32 = 1 << 8;
pub const L2TFLS: u32 = 1;
pub const FLM_CLEAN: u32 = 2;

pub const MMUC_CONTROL: u64 = HUB + 0x1000;
pub const MMUC_ENABLE: u32 = 1;
pub const MMUC_FLUSH: u32 = 2;
pub const MMUC_FLUSHING: u32 = 4;
pub const MMUC_CLEAR: u32 = 1 << 11;
pub const MMU_CTL: u64 = HUB + 0x1200;
pub const MMU_PT_PA_BASE: u64 = HUB + 0x1204;
pub const MMU_VIO_ID: u64 = HUB + 0x122c;
pub const MMU_VIO_ADDR: u64 = HUB + 0x1234;
pub const MMU_DEBUG_INFO: u64 = HUB + 0x1238;
pub const TLB_CLEAR: u32 = 1 << 2;
pub const TLB_CLEARING: u32 = 1 << 7;
pub const MMU_ENABLE: u32 = 1 | (3 << 10) | (1 << 16) | (3 << 18) | (3 << 25);
pub const GMP_STATUS: u64 = CORE + 0x600;
pub const GMP_CFG: u64 = CORE + 0x604;
pub const GMP_VIO_ADDR: u64 = CORE + 0x608;
pub const STOP_REQ: u32 = 2;
pub const GMP_BUSY: u32 = 0x7f7f_0008;

pub const CT0CA: u64 = CORE + 0x110;
pub const CT1CA: u64 = CORE + 0x114;
pub const CT0QTS: u64 = CORE + 0x15c;
pub const CT0QBA: u64 = CORE + 0x160;
pub const CT1QBA: u64 = CORE + 0x164;
pub const CT0QEA: u64 = CORE + 0x168;
pub const CT1QEA: u64 = CORE + 0x16c;
pub const CT0QMA: u64 = CORE + 0x170;
pub const CT0QMS: u64 = CORE + 0x174;
pub const BPOA: u64 = CORE + 0x308;
pub const BPOS: u64 = CORE + 0x30c;

// Interrupt offsets are shared by hub and core.
pub const INT_STS: u64 = 0x50;
pub const INT_CLR: u64 = 0x58;
pub const INT_MSK_SET: u64 = 0x60;
pub const INT_MSK_CLR: u64 = 0x64;
pub const TFUC: u32 = 1 << 1;
pub const MMU_CAP: u32 = 1 << 3;
pub const MMU_PTI: u32 = 1 << 4;
pub const MMU_WRV: u32 = 1 << 5;
pub const GMPV: u32 = 1 << 6;
pub const HUB_FAULTS: u32 = MMU_CAP | MMU_PTI | MMU_WRV | GMPV;
pub const FRDONE: u32 = 1;
pub const FLDONE: u32 = 2;
pub const OUTOMEM: u32 = 4;
pub const PCTR: u32 = 1 << 5;
pub const CSDDONE: u32 = 1 << 6;
