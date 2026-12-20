//! ANS2/ANS3 registers beyond standard NVMe, and the NVMMU transfer control block.

/// Commands the controller may hold at once, per queue (ANS2/ANS3 hardware tag limit).
pub const QUEUE_DEPTH: u16 = 64;

/// The coprocessor writes this to `BOOT_STATUS` once its firmware is up.
pub const BOOT_STATUS: u32 = 0x1300;
pub const BOOT_STATUS_OK: u32 = 0xde71_ce55;
/// ANS2 pending-command limits (`main_bar + 0x1210`); on ANS3 (`queue_bar`), `+0x1200/+0x1208/+0x1210`
/// program the I/O SQ base, I/O CQ base, and I/O queue attributes (`IOSQ/IOCQ/IOQA`).
pub const MAX_PEND_CMDS_CTRL: u32 = 0x1210;
pub const ANS3_IOSQ_BASE: u32 = 0x1200;
pub const ANS3_IOCQ_BASE: u32 = 0x1208;
pub const ANS3_IOQA: u32 = 0x1210;
/// Bit 11: the controller rejects commands whose PRP2 is zero; cleared so one-page commands work.
pub const UNKNOWN_CTRL: u32 = 0x24008;
pub const UNKNOWN_CTRL_PRP_NULL_CHECK: u32 = 1 << 11;
pub const LINEAR_SQ_CTRL: u32 = 0x24908;
pub const LINEAR_SQ_CTRL_EN: u32 = 1 << 0;
/// Linear doorbells (`main_bar`): write the tag (`cid`) of the command placed in that slot.
pub const LINEAR_ASQ_DB: u32 = 0x2490c;
pub const LINEAR_IOSQ_DB: u32 = 0x24910;

/// NVMMU (`main_bar + 0x28000`): number of TCBs (zero-based), the two TCB arrays, and per-tag
/// invalidation.
pub const NVMMU_NUM: u32 = 0x28100;
pub const NVMMU_ASQ_TCB_BASE: u32 = 0x28108;
pub const NVMMU_IOSQ_TCB_BASE: u32 = 0x28110;
pub const NVMMU_TCB_INVAL: u32 = 0x28118;
/// ANS2 single-word NVMMU TCB status (`main_bar + 0x28120`).
pub const NVMMU_TCB_STAT: u32 = 0x28120;
/// ANS3 4x5-bit packed NVMMU TCB status base (`NVMMU + 0x1120 = main_bar + 0x29120`).
/// Slot `cid` occupies bits `((cid % 4) * 5)..+4` of word `ANS3_NVMMU_TCB_STAT_BASE + (cid / 4) * 4`.
pub const ANS3_NVMMU_TCB_STAT_BASE: u32 = 0x29120;

/// One TCB: 128 bytes per tag.
pub const TCB_LEN: usize = 128;
pub const TCB_OPCODE: usize = 0x00;
pub const TCB_DMA_FLAGS: usize = 0x01;
pub const TCB_COMMAND_ID: usize = 0x02;
/// Zero-extended `u16 LE` mirroring `SQE CDW12[15:0]` (`nlb - 1` for I/O Read/Write, `0` for Admin).
pub const TCB_LENGTH: usize = 0x04;
pub const TCB_PRP1: usize = 0x18;
pub const TCB_PRP2: usize = 0x20;
/// TCB DMA direction flags (identical polarity on ANS2 and ANS3; spec §9.8.9).
pub const TCB_DMA_FROM_DEVICE: u8 = 1 << 0;
pub const TCB_DMA_TO_DEVICE: u8 = 1 << 1;
