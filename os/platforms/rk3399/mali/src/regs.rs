//! Complete ARM Mali-T860 MP4 (Midgard v5, r2p0) MMIO register map.
//!
//! On the Rockchip RK3399 SoC (Rigol DHO924S), the Mali-T860 MP4 register block is mapped at
//! physical base `0xff9a_0000` (16 KiB). All offsets are byte offsets from that base.
//!
//! Offsets, bits and codes: `docs/hw-specs/rk3399-mali-t860-midgard.md` sections 1 and 2.

/// RK3399 physical base address of the Mali-T860 MP4 register block.
pub const GPU_BASE: u64 = 0xff9a_0000;

/// Expected `GPU_ID` product field (bits 31:16) for Mali-T860.
pub const PRODUCT_T860: u16 = 0x0860;

/// Expected `GPU_ID` value for Mali-T860 r2p0 (`product = 0x0860, major = 2, minor = 0, status = 0`).
pub const GPU_ID_T860_R2P0: u32 = 0x0860_2000;

/// Number of hardware Address Spaces (AS0..AS7) on Mali-T860.
pub const NUM_AS: u32 = 8;

/// Number of hardware Job Slots (JS0..JS2) on Mali-T860.
pub const NUM_JS: u32 = 3;

/// Job Slot 0: Fragment jobs.
pub const JS_FRAGMENT: u32 = 0;
/// Job Slot 1: Vertex, Tiler, Compute, and Write-Value jobs.
pub const JS_VERTEX_TILER: u32 = 1;
/// Job Slot 2: Compute and Write-Value jobs.
pub const JS_COMPUTE: u32 = 2;

/// GPU Control registers (`0x0000..0x0268`, `0x0F00..0x0F0C`).
pub mod gpu {
    pub const GPU_ID: u32 = 0x0000;
    pub const L2_FEATURES: u32 = 0x0004;
    pub const CORE_FEATURES: u32 = 0x0008;
    pub const TILER_FEATURES: u32 = 0x000C;
    pub const MEM_FEATURES: u32 = 0x0010;
    pub const MMU_FEATURES: u32 = 0x0014;
    pub const AS_PRESENT: u32 = 0x0018;
    pub const JS_PRESENT: u32 = 0x001C;

    pub const GPU_IRQ_RAWSTAT: u32 = 0x0020;
    pub const GPU_IRQ_CLEAR: u32 = 0x0024;
    pub const GPU_IRQ_MASK: u32 = 0x0028;
    pub const GPU_IRQ_STATUS: u32 = 0x002C;

    pub const GPU_COMMAND: u32 = 0x0030;
    pub const GPU_STATUS: u32 = 0x0034;
    pub const GPU_FAULTSTATUS: u32 = 0x003C;
    pub const GPU_FAULTADDRESS_LO: u32 = 0x0040;
    pub const GPU_FAULTADDRESS_HI: u32 = 0x0044;

    pub const PWR_KEY: u32 = 0x0050;
    pub const PWR_OVERRIDE0: u32 = 0x0054;
    pub const PWR_OVERRIDE1: u32 = 0x0058;

    pub const CYCLE_COUNT_LO: u32 = 0x0090;
    pub const CYCLE_COUNT_HI: u32 = 0x0094;
    pub const TIMESTAMP_LO: u32 = 0x0098;
    pub const TIMESTAMP_HI: u32 = 0x009C;

    pub const TEXTURE_FEATURES_0: u32 = 0x00B0;
    pub const TEXTURE_FEATURES_1: u32 = 0x00B4;
    pub const TEXTURE_FEATURES_2: u32 = 0x00B8;

    pub const JS0_FEATURES: u32 = 0x00C0;
    pub const JS1_FEATURES: u32 = 0x00C4;
    pub const JS2_FEATURES: u32 = 0x00C8;

    pub const SHADER_PRESENT_LO: u32 = 0x0100;
    pub const SHADER_PRESENT_HI: u32 = 0x0104;
    pub const TILER_PRESENT_LO: u32 = 0x0110;
    pub const TILER_PRESENT_HI: u32 = 0x0114;
    pub const L2_PRESENT_LO: u32 = 0x0120;
    pub const L2_PRESENT_HI: u32 = 0x0124;

    pub const SHADER_READY_LO: u32 = 0x0140;
    pub const SHADER_READY_HI: u32 = 0x0144;
    pub const TILER_READY_LO: u32 = 0x0150;
    pub const TILER_READY_HI: u32 = 0x0154;
    pub const L2_READY_LO: u32 = 0x0160;
    pub const L2_READY_HI: u32 = 0x0164;

    pub const SHADER_PWRON_LO: u32 = 0x0180;
    pub const SHADER_PWRON_HI: u32 = 0x0184;
    pub const TILER_PWRON_LO: u32 = 0x0190;
    pub const TILER_PWRON_HI: u32 = 0x0194;
    pub const L2_PWRON_LO: u32 = 0x01A0;
    pub const L2_PWRON_HI: u32 = 0x01A4;

    pub const SHADER_PWROFF_LO: u32 = 0x01C0;
    pub const SHADER_PWROFF_HI: u32 = 0x01C4;
    pub const TILER_PWROFF_LO: u32 = 0x01D0;
    pub const TILER_PWROFF_HI: u32 = 0x01D4;
    pub const L2_PWROFF_LO: u32 = 0x01E0;
    pub const L2_PWROFF_HI: u32 = 0x01E4;

    pub const SHADER_PWRTRANS_LO: u32 = 0x0200;
    pub const SHADER_PWRTRANS_HI: u32 = 0x0204;
    pub const TILER_PWRTRANS_LO: u32 = 0x0210;
    pub const TILER_PWRTRANS_HI: u32 = 0x0214;
    pub const L2_PWRTRANS_LO: u32 = 0x0220;
    pub const L2_PWRTRANS_HI: u32 = 0x0224;

    pub const SHADER_PWRACTIVE_LO: u32 = 0x0240;
    pub const SHADER_PWRACTIVE_HI: u32 = 0x0244;
    pub const TILER_PWRACTIVE_LO: u32 = 0x0250;
    pub const TILER_PWRACTIVE_HI: u32 = 0x0254;
    pub const L2_PWRACTIVE_LO: u32 = 0x0260;
    pub const L2_PWRACTIVE_HI: u32 = 0x0264;

    pub const JM_CONFIG: u32 = 0x0F00;
    pub const SHADER_CONFIG: u32 = 0x0F04;
    /// `[PROVISIONAL]`: relaxes the type check between load/store instructions and attribute
    /// formats (`docs/hw-specs/rk3399-mali-t860-midgard.md` section 3).
    pub const SHADER_CONFIG_RELAX_TYPE_CHECK: u32 = 1 << 16;
    pub const TILER_CONFIG: u32 = 0x0F08;
    pub const L2_MMU_CONFIG: u32 = 0x0F0C;

    // `GPU_IRQ_*` bits
    pub const IRQ_GPU_FAULT: u32 = 1 << 0;
    pub const IRQ_MULTIPLE_GPU_FAULTS: u32 = 1 << 7;
    pub const IRQ_RESET_COMPLETED: u32 = 1 << 8;
    pub const IRQ_POWER_CHANGED_SINGLE: u32 = 1 << 9;
    pub const IRQ_POWER_CHANGED_ALL: u32 = 1 << 10;
    pub const IRQ_PRFCNT_SAMPLE_COMPLETED: u32 = 1 << 16;
    pub const IRQ_CLEAN_CACHES_COMPLETED: u32 = 1 << 17;
    pub const IRQ_DEFAULT: u32 = IRQ_GPU_FAULT
        | IRQ_MULTIPLE_GPU_FAULTS
        | IRQ_RESET_COMPLETED
        | IRQ_POWER_CHANGED_ALL
        | IRQ_CLEAN_CACHES_COMPLETED;

    // `GPU_COMMAND` opcodes
    pub const CMD_NOP: u32 = 0x00;
    pub const CMD_SOFT_RESET: u32 = 0x01;
    pub const CMD_HARD_RESET: u32 = 0x02;
    pub const CMD_PRFCNT_CLEAR: u32 = 0x03;
    pub const CMD_PRFCNT_SAMPLE: u32 = 0x04;
    pub const CMD_CYCLE_COUNT_START: u32 = 0x05;
    pub const CMD_CYCLE_COUNT_STOP: u32 = 0x06;
    pub const CMD_CLEAN_CACHES: u32 = 0x07;
    pub const CMD_CLEAN_INV_CACHES: u32 = 0x08;

    // `GPU_STATUS` bits
    pub const STATUS_ACTIVE: u32 = 1 << 0;
    pub const STATUS_PWR_ACTIVE: u32 = 1 << 1;
    pub const STATUS_PAGE_FAULT: u32 = 1 << 2;
    pub const STATUS_PRFCNT_ACTIVE: u32 = 1 << 4;
    pub const STATUS_CYCLE_COUNT_ACTIVE: u32 = 1 << 8;
}

/// Job Manager registers (`0x1000..0x1980`).
pub mod job {
    pub const JOB_IRQ_RAWSTAT: u32 = 0x1000;
    pub const JOB_IRQ_CLEAR: u32 = 0x1004;
    pub const JOB_IRQ_MASK: u32 = 0x1008;
    pub const JOB_IRQ_STATUS: u32 = 0x100C;
    pub const JOB_IRQ_JS_STATE: u32 = 0x1010;
    pub const JOB_IRQ_THROTTLE: u32 = 0x1014;

    pub const JS_BASE: u32 = 0x1800;
    pub const JS_STRIDE: u32 = 0x0080;

    #[inline]
    pub const fn js_reg(slot: u32, off: u32) -> u32 {
        JS_BASE + slot * JS_STRIDE + off
    }

    pub const JS_HEAD_LO: u32 = 0x00;
    pub const JS_HEAD_HI: u32 = 0x04;
    pub const JS_TAIL_LO: u32 = 0x08;
    pub const JS_TAIL_HI: u32 = 0x0C;
    pub const JS_AFFINITY_LO: u32 = 0x10;
    pub const JS_AFFINITY_HI: u32 = 0x14;
    pub const JS_CONFIG: u32 = 0x18;
    pub const JS_XAFFINITY: u32 = 0x1C;
    pub const JS_COMMAND: u32 = 0x20;
    pub const JS_STATUS: u32 = 0x24;

    pub const JS_HEAD_NEXT_LO: u32 = 0x40;
    pub const JS_HEAD_NEXT_HI: u32 = 0x44;
    pub const JS_AFFINITY_NEXT_LO: u32 = 0x50;
    pub const JS_AFFINITY_NEXT_HI: u32 = 0x54;
    pub const JS_CONFIG_NEXT: u32 = 0x58;
    pub const JS_XAFFINITY_NEXT: u32 = 0x5C;
    pub const JS_COMMAND_NEXT: u32 = 0x60;
    pub const JS_FLUSH_ID_NEXT: u32 = 0x64;

    // `JOB_IRQ_*` bit masks for slot `n` (`0..=2`).
    #[inline]
    pub const fn irq_done(slot: u32) -> u32 {
        1u32 << slot
    }
    #[inline]
    pub const fn irq_failed(slot: u32) -> u32 {
        1u32 << (slot + 16)
    }

    // `JS_COMMAND` / `JS_COMMAND_NEXT` values.
    pub const CMD_NOP: u32 = 0;
    pub const CMD_START: u32 = 1;
    pub const CMD_SOFT_STOP: u32 = 2;
    pub const CMD_HARD_STOP: u32 = 3;
    pub const CMD_SOFT_STOP_0: u32 = 4;
    pub const CMD_HARD_STOP_0: u32 = 5;
    pub const CMD_SOFT_STOP_1: u32 = 6;
    pub const CMD_HARD_STOP_1: u32 = 7;

    // `JS_CONFIG` / `JS_CONFIG_NEXT` bitfields.
    pub const CFG_AS_MASK: u32 = 0x0F;
    pub const CFG_START_FLUSH_NONE: u32 = 0 << 8;
    pub const CFG_START_FLUSH_CLEAN: u32 = 1 << 8;
    pub const CFG_START_FLUSH_INVALIDATE: u32 = 2 << 8;
    pub const CFG_START_FLUSH_CLEAN_INVALIDATE: u32 = 3 << 8;
    pub const CFG_JOB_CHAIN_FLAG: u32 = 1 << 10;
    pub const CFG_END_FLUSH_NONE: u32 = 0 << 12;
    pub const CFG_END_FLUSH_CLEAN: u32 = 1 << 12;
    pub const CFG_END_FLUSH_INVALIDATE: u32 = 2 << 12;
    pub const CFG_END_FLUSH_CLEAN_INVALIDATE: u32 = 3 << 12;
    pub const CFG_DISABLE_DESCRIPTOR_WR_BK: u32 = 1 << 24;

    #[inline]
    pub const fn cfg_thread_pri(pri: u32) -> u32 {
        (pri & 0x0F) << 16
    }

    /// Standard `JS_CONFIG_NEXT` for address space `as_nr`: clean+invalidate on start and end,
    /// medium hardware thread priority 8.
    #[inline]
    pub const fn cfg_default(as_nr: u32) -> u32 {
        (as_nr & CFG_AS_MASK)
            | CFG_START_FLUSH_CLEAN_INVALIDATE
            | CFG_END_FLUSH_CLEAN_INVALIDATE
            | cfg_thread_pri(8)
    }
}

/// Status codes shared by `JS_STATUS` and the first word of a job header
/// (`docs/hw-specs/rk3399-mali-t860-midgard.md` section 2.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JsStatus {
    NotStarted,
    Done,
    Interrupted,
    Stopped,
    Terminated,
    Active,
    JobConfigFault,
    JobPowerFault,
    JobReadFault,
    JobWriteFault,
    JobAffinityFault,
    JobBusFault,
    InstrInvalidPc,
    InstrInvalidEnc,
    InstrTypeMismatch,
    InstrOperandFault,
    InstrTlsFault,
    InstrBarrierFault,
    InstrAlignFault,
    DataInvalidFault,
    TileRangeFault,
    AddrRangeFault,
    OutOfMemory,
    MmuTranslationFault(u8),
    MmuPermissionFault(u8),
    MmuBusFault(u8),
    MmuAccessFlagFault(u8),
    MmuAddressSizeFault(u8),
    Unknown(u32),
}

impl JsStatus {
    pub const RAW_NOT_STARTED: u32 = 0x00;
    pub const RAW_DONE: u32 = 0x01;
    pub const RAW_INTERRUPTED: u32 = 0x02;
    pub const RAW_STOPPED: u32 = 0x03;
    pub const RAW_TERMINATED: u32 = 0x04;
    pub const RAW_ACTIVE: u32 = 0x08;
    pub const RAW_JOB_CONFIG_FAULT: u32 = 0x40;
    pub const RAW_JOB_POWER_FAULT: u32 = 0x41;
    pub const RAW_JOB_READ_FAULT: u32 = 0x42;
    pub const RAW_JOB_WRITE_FAULT: u32 = 0x43;
    pub const RAW_JOB_AFFINITY_FAULT: u32 = 0x44;
    pub const RAW_JOB_BUS_FAULT: u32 = 0x48;
    pub const RAW_INSTR_INVALID_PC: u32 = 0x50;
    pub const RAW_INSTR_INVALID_ENC: u32 = 0x51;
    pub const RAW_INSTR_TYPE_MISMATCH: u32 = 0x52;
    pub const RAW_INSTR_OPERAND_FAULT: u32 = 0x53;
    pub const RAW_INSTR_TLS_FAULT: u32 = 0x54;
    pub const RAW_INSTR_BARRIER_FAULT: u32 = 0x55;
    pub const RAW_INSTR_ALIGN_FAULT: u32 = 0x56;
    pub const RAW_DATA_INVALID_FAULT: u32 = 0x58;
    pub const RAW_TILE_RANGE_FAULT: u32 = 0x59;
    pub const RAW_ADDR_RANGE_FAULT: u32 = 0x5A;
    pub const RAW_OUT_OF_MEMORY: u32 = 0x60;

    pub const fn from_raw(raw: u32) -> Self {
        match raw & 0xFF {
            Self::RAW_NOT_STARTED => Self::NotStarted,
            Self::RAW_DONE => Self::Done,
            Self::RAW_INTERRUPTED => Self::Interrupted,
            Self::RAW_STOPPED => Self::Stopped,
            Self::RAW_TERMINATED => Self::Terminated,
            Self::RAW_ACTIVE => Self::Active,
            Self::RAW_JOB_CONFIG_FAULT => Self::JobConfigFault,
            Self::RAW_JOB_POWER_FAULT => Self::JobPowerFault,
            Self::RAW_JOB_READ_FAULT => Self::JobReadFault,
            Self::RAW_JOB_WRITE_FAULT => Self::JobWriteFault,
            Self::RAW_JOB_AFFINITY_FAULT => Self::JobAffinityFault,
            Self::RAW_JOB_BUS_FAULT => Self::JobBusFault,
            Self::RAW_INSTR_INVALID_PC => Self::InstrInvalidPc,
            Self::RAW_INSTR_INVALID_ENC => Self::InstrInvalidEnc,
            Self::RAW_INSTR_TYPE_MISMATCH => Self::InstrTypeMismatch,
            Self::RAW_INSTR_OPERAND_FAULT => Self::InstrOperandFault,
            Self::RAW_INSTR_TLS_FAULT => Self::InstrTlsFault,
            Self::RAW_INSTR_BARRIER_FAULT => Self::InstrBarrierFault,
            Self::RAW_INSTR_ALIGN_FAULT => Self::InstrAlignFault,
            Self::RAW_DATA_INVALID_FAULT => Self::DataInvalidFault,
            Self::RAW_TILE_RANGE_FAULT => Self::TileRangeFault,
            Self::RAW_ADDR_RANGE_FAULT => Self::AddrRangeFault,
            Self::RAW_OUT_OF_MEMORY => Self::OutOfMemory,
            c @ 0xC0..=0xC3 => Self::MmuTranslationFault((c - 0xC0) as u8),
            c @ 0xC8..=0xCB => Self::MmuPermissionFault((c - 0xC8) as u8),
            c @ 0xD0..=0xD3 => Self::MmuBusFault((c - 0xD0) as u8),
            c @ 0xD8..=0xDB => Self::MmuAccessFlagFault((c - 0xD8) as u8),
            c @ 0xE0..=0xE3 => Self::MmuAddressSizeFault((c - 0xE0) as u8),
            _ => Self::Unknown(raw),
        }
    }

    pub const fn is_fault(self) -> bool {
        !matches!(self, Self::NotStarted | Self::Done | Self::Active)
    }
}

/// GPU MMU registers (`0x2000..0x2600`).
pub mod mmu {
    pub const MMU_IRQ_RAWSTAT: u32 = 0x2000;
    pub const MMU_IRQ_CLEAR: u32 = 0x2004;
    pub const MMU_IRQ_MASK: u32 = 0x2008;
    pub const MMU_IRQ_STATUS: u32 = 0x200C;

    pub const AS_BASE: u32 = 0x2400;
    pub const AS_STRIDE: u32 = 0x0040;

    #[inline]
    pub const fn as_reg(as_nr: u32, off: u32) -> u32 {
        AS_BASE + as_nr * AS_STRIDE + off
    }

    pub const AS_TRANSTAB_LO: u32 = 0x00;
    pub const AS_TRANSTAB_HI: u32 = 0x04;
    pub const AS_MEMATTR_LO: u32 = 0x08;
    pub const AS_MEMATTR_HI: u32 = 0x0C;
    pub const AS_LOCKADDR_LO: u32 = 0x10;
    pub const AS_LOCKADDR_HI: u32 = 0x14;
    pub const AS_COMMAND: u32 = 0x18;
    pub const AS_FAULTSTATUS: u32 = 0x1C;
    pub const AS_FAULTADDRESS_LO: u32 = 0x20;
    pub const AS_FAULTADDRESS_HI: u32 = 0x24;
    pub const AS_STATUS: u32 = 0x28;
    pub const AS_TRANSCFG_LO: u32 = 0x30;
    pub const AS_TRANSCFG_HI: u32 = 0x34;
    pub const AS_FAULTEXTRA_LO: u32 = 0x38;
    pub const AS_FAULTEXTRA_HI: u32 = 0x3C;

    // `AS_COMMAND` opcodes.
    pub const CMD_NOP: u32 = 0;
    pub const CMD_UPDATE: u32 = 1;
    pub const CMD_LOCK: u32 = 2;
    pub const CMD_UNLOCK: u32 = 3;
    pub const CMD_FLUSH_PT: u32 = 4;
    pub const CMD_FLUSH_MEM: u32 = 5;

    // `AS_STATUS` bits.
    pub const AS_STATUS_ACTIVE: u32 = 1 << 0;

    // `AS_TRANSTAB` LPAE flags (Midgard AArch64 48-bit LPAE).
    pub const TRANSTAB_ADRMODE_UNMAPPED: u64 = 0x0;
    pub const TRANSTAB_ADRMODE_IDENTITY: u64 = 0x2;
    pub const TRANSTAB_ADRMODE_TABLE: u64 = 0x3;
    pub const TRANSTAB_READ_INNER: u64 = 1 << 2;
    pub const TRANSTAB_SHARE_OUTER: u64 = 1 << 4;
    pub const TRANSTAB_BASE_MASK: u64 = !0xFFF_u64;

    // `AS_MEMATTR` 8-bit attribute definitions (Mali LPAE).
    /// Outer NC, Inner NC / implementation-defined: coherent with CPU Normal-NC DMA32 buffers.
    pub const MEMATTR_NC: u8 = 0x48;
    /// Outer WB-RW-Alloc, Inner WB-RW-Alloc: GPU-cached local buffers (tiler heap, varyings).
    pub const MEMATTR_WB: u8 = 0x88;
    /// Strict non-cacheable (Outer NC, Inner NC).
    pub const MEMATTR_STRICT_NC: u8 = 0x44;

    /// Default 64-bit `AS_MEMATTR` value:
    /// - index 0: `0x44` (strict Non-Cacheable Inner+Outer for CPU-shared DMA/descriptors/varyings/FB)
    /// - index 1: `0x88` (Normal WB-RW-Alloc / GPU-cached)
    /// - index 2: `0x44` (strict Non-Cacheable)
    /// - index 3: `0x44` (strict Non-Cacheable)
    pub const MEMATTR_DEFAULT: u64 = 0x0000_0000_4444_8844;

    #[inline]
    pub const fn irq_page_fault(as_nr: u32) -> u32 {
        1u32 << as_nr
    }
    #[inline]
    pub const fn irq_bus_error(as_nr: u32) -> u32 {
        1u32 << (as_nr + 16)
    }
}
