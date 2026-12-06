//! ANS2 registers beyond standard NVMe, and the NVMMU transfer control block.

/// Commands the controller may hold at once, per queue (ANS2's limit).
pub const QUEUE_DEPTH: u16 = 64;

/// The coprocessor writes this to `BOOT_STATUS` once its firmware is up.
pub const BOOT_STATUS: u32 = 0x1300;
pub const BOOT_STATUS_OK: u32 = 0xde71_ce55;
/// Pending-command limits: one queue depth in bits 15:0 and another in bits 31:16.
pub const MAX_PEND_CMDS_CTRL: u32 = 0x1210;
/// Bit 11: the controller rejects commands whose PRP2 is zero; cleared so one-page commands work.
pub const UNKNOWN_CTRL: u32 = 0x24008;
pub const UNKNOWN_CTRL_PRP_NULL_CHECK: u32 = 1 << 11;
pub const LINEAR_SQ_CTRL: u32 = 0x24908;
pub const LINEAR_SQ_CTRL_EN: u32 = 1 << 0;
/// Linear doorbells: write the tag of the command just placed in that slot.
pub const LINEAR_ASQ_DB: u32 = 0x2490c;
pub const LINEAR_IOSQ_DB: u32 = 0x24910;

/// NVMMU: number of TCBs (zero-based), the two TCB arrays, and per-tag invalidation.
pub const NVMMU_NUM: u32 = 0x28100;
pub const NVMMU_ASQ_TCB_BASE: u32 = 0x28108;
pub const NVMMU_IOSQ_TCB_BASE: u32 = 0x28110;
pub const NVMMU_TCB_INVAL: u32 = 0x28118;
pub const NVMMU_TCB_STAT: u32 = 0x28120;

/// One TCB: 128 bytes per tag.
pub const TCB_LEN: usize = 128;
pub const TCB_OPCODE: usize = 0x00;
pub const TCB_DMA_FLAGS: usize = 0x01;
pub const TCB_COMMAND_ID: usize = 0x02;
pub const TCB_LENGTH: usize = 0x04;
pub const TCB_PRP1: usize = 0x18;
pub const TCB_PRP2: usize = 0x20;
pub const TCB_DMA_TO_DEVICE: u8 = 1 << 0;
pub const TCB_DMA_FROM_DEVICE: u8 = 1 << 1;
