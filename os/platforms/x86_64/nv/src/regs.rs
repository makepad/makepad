//! BAR0 registers, GSP-RM function and event numbers, RM classes and controls.
//!
//! Register offsets and class ids are NVIDIA's public ones (`open-gpu-kernel-modules`,
//! `open-gpu-doc`). Where this driver needs a number the public headers did not settle for it
//! here, the constant says so ("Layer B confirms"): the Mock-Blackwell device and this driver
//! agree on it, and the VFIO/bare-metal gate (`tools/nv_vfio_bringup.sh`) is where it is
//! checked against real GB202 silicon.

// --- PMC: identity ---
pub const NV_PMC_BOOT_0: u32 = 0x0000_0000;
pub const NV_PMC_ENABLE: u32 = 0x0000_0200;
pub const NV_PMC_BOOT_42: u32 = 0x0000_0A00;
/// `NV_PMC_BOOT_42`: architecture in bits 29:24, implementation in 23:20.
pub const fn boot42_arch(boot42: u32) -> u32 {
    (boot42 >> 24) & 0x3F
}
pub const fn boot42_impl(boot42: u32) -> u32 {
    (boot42 >> 20) & 0xF
}
pub const NV_ARCH_AMPERE: u32 = 0x17;
pub const NV_ARCH_HOPPER: u32 = 0x18;
pub const NV_ARCH_ADA: u32 = 0x19;
pub const NV_ARCH_BLACKWELL_GB10X: u32 = 0x1A;
pub const NV_ARCH_BLACKWELL_GB20X: u32 = 0x1B;
/// What the Mock-Blackwell answers in `NV_PMC_BOOT_0` / `NV_PMC_BOOT_42`: GB202.
pub const MOCK_GB202_BOOT42: u32 = 0x1B20_00A1;

// GB202 passive admission and COT v2. See nvidia.gb202-reservations and nvidia.gb202-gsp.
pub const NV_EP_PCFGM: u32 = 0x0009_2000;
pub const NV_EP_PCFGM_SIZE: u32 = 0x1000;
pub const NV_USABLE_FB_SIZE_IN_MB: u32 = 0x0011_83A4;
pub const NV_PFB_PRI_MMU_LOCAL_MEMORY_RANGE_LEGACY: u32 = 0x0010_0CE0;
pub const NV_PFB_PRI_MMU_LOCAL_MEMORY_RANGE_GB: u32 = 0x001F_A3E0;
pub const NV_PFB_PRI_MMU_WPR1_ADDR_LO: u32 = 0x001F_A81C;
pub const NV_PFB_PRI_MMU_WPR1_ADDR_HI: u32 = 0x001F_A820;
pub const NV_PFB_PRI_MMU_WPR2_ADDR_LO: u32 = 0x001F_A824;
pub const NV_PFB_PRI_MMU_WPR2_ADDR_HI: u32 = 0x001F_A828;
pub const NV_PDISP_VGA_WORKSPACE_BASE: u32 = 0x0062_5F04;
pub const NV_FSP_BOOT_STATUS: u32 = 0x00AD_00BC;
pub const NV_FSP_VERSION: u32 = 0x008F_0334;
pub const NV_FSP_EMEMC0: u32 = 0x008F_2AC0;
pub const NV_FSP_EMEMD0: u32 = 0x008F_2AC4;
pub const NV_FSP_QUEUE_HEAD0: u32 = 0x008F_2C00;
pub const NV_FSP_QUEUE_TAIL0: u32 = 0x008F_2C04;
pub const NV_FSP_MSGQ_HEAD0: u32 = 0x008F_2C80;
pub const NV_FSP_MSGQ_TAIL0: u32 = 0x008F_2C84;

// --- PFB: GPU MMU TLB invalidation ---
pub const NV_PFB_PRI_MMU_INVALIDATE_PDB: u32 = 0x0010_0CB8;
pub const NV_PFB_PRI_MMU_INVALIDATE: u32 = 0x0010_0CBC;
/// `INVALIDATE`: all VAs, all PDBs, trigger.
pub const NV_PFB_PRI_MMU_INVALIDATE_ALL: u32 = (1 << 0) | (1 << 1) | (1 << 31);

// GB202 VER3 per-directory invalidation (nvidia.gb202-gsp r10).
pub const NV_MMU_INVALIDATE_PDB: u32 = 0x00B8_30A0;
pub const NV_MMU_INVALIDATE_UPPER_PDB: u32 = 0x00B8_30A4;
pub const NV_MMU_INVALIDATE: u32 = 0x00B8_30B0;

// --- GSP (falcon + RISC-V core at 0x110000) ---
pub const NV_PGSP_BASE: u32 = 0x0011_0000;
pub const NV_PGSP_FALCON_HWCFG2: u32 = NV_PGSP_BASE + 0x00F4;
pub const NV_PGSP_FALCON_OS: u32 = NV_PGSP_BASE + 0x0080;
pub const NV_PGSP_FALCON_MAILBOX0: u32 = NV_PGSP_BASE + 0x040;
pub const NV_PGSP_FALCON_MAILBOX1: u32 = NV_PGSP_BASE + 0x044;
/// The command queue's doorbell: the CPU writes queue 0's head after adding commands.
pub const NV_PGSP_QUEUE_HEAD0: u32 = NV_PGSP_BASE + 0xC00;
/// RISC-V boot configuration (BCR): where the BootROM finds the FMC. The FMC is GSP-owned;
/// the CPU hands it the `GspFwWprMeta` through MAILBOX0/1.
pub const NV_PGSP_RISCV_BCR_CTRL: u32 = NV_PGSP_BASE + 0x1668;
pub const NV_PGSP_RISCV_CPUCTL: u32 = NV_PGSP_BASE + 0x1388;
pub const NV_PGSP_RISCV_CPUCTL_STARTCPU: u32 = 1 << 0;
pub const NV_PGSP_RISCV_CPUCTL_HALTED: u32 = 1 << 4;
/// Mock-only stop request. GB202 must unload through RPC 47 and observe HALTED.
pub const NV_PGSP_RISCV_CPUCTL_HALT: u32 = 1 << 8;
/// `BCR_CTRL` value: boot from the FMC the BootROM verifies (core = RISC-V, valid).
pub const NV_PGSP_RISCV_BCR_CTRL_FMC: u32 = (1 << 0) | (1 << 4);

// --- SEC2 (the Ampere/Ada booter's falcon) ---
pub const NV_PSEC_BASE: u32 = 0x0084_0000;
pub const NV_PSEC_FALCON_MAILBOX0: u32 = NV_PSEC_BASE + 0x040;

// --- Scratch the GSP CPU sequencer of the Mock-Blackwell writes (a secure-scratch register of
// the always-on domain: the sequencer's own target on real silicon varies by script) ---
pub const NV_PGC6_BSI_SECURE_SCRATCH_14: u32 = 0x0011_80F8;
/// A status register the sequencer polls on the mock (bit 0 ready); on silicon its bits 7:0
/// are the boot firmware's progress, which RM checks before it trains an HDMI FRL link.
pub const NV_PGC6_AON_SECURE_SCRATCH_GROUP_05: u32 = 0x0011_8234;

// --- Usermode (Volta+): the work-submit doorbell ---
pub const NV_USERMODE_BASE: u32 = 0x0081_0000;
pub const NV_USERMODE_NOTIFY_CHANNEL_PENDING: u32 = 0x90;

// --- PF0 controller status (GA100 layout). Diagnostic reads only until the
// GB202 routing and acknowledgement semantics are established. ---
pub const NV_CTRL_CPU_INTR_TOP: u32 = 0x00B7_3400;
pub const NV_CTRL_CPU_INTR_LEAF: u32 = 0x00B7_4000;

/// MSI-X table and PBA inside BAR0 (the Mock-Blackwell's capability points here).
pub const MOCK_MSIX_TABLE_OFFSET: u32 = 0x00F0_0000;
pub const MOCK_MSIX_PBA_OFFSET: u32 = 0x00F0_1000;
pub const MOCK_MSIX_VECTORS: u16 = 4;
/// The driver's two interrupt entries: GSP messages, and channel work (non-stall).
pub const IRQ_ENTRY_GSP: u16 = 0;
pub const IRQ_ENTRY_FENCE: u16 = 1;

// --- RM classes ---
pub const NV01_ROOT: u32 = 0x0000;
pub const NV01_ROOT_CLIENT: u32 = 0x0041;
pub const NV01_MEMORY_LOCAL_USER: u32 = 0x0040;
pub const NV01_MEMORY_LIST_SYSTEM: u32 = 0x0081;
pub const NV01_MEMORY_LIST_FBMEM: u32 = 0x0082;
pub const NV01_DEVICE_0: u32 = 0x0080;
pub const NV20_SUBDEVICE_0: u32 = 0x2080;
pub const FERMI_VASPACE_A: u32 = 0x90F1;
pub const FERMI_CONTEXT_SHARE_A: u32 = 0x9067;
pub const KEPLER_CHANNEL_GROUP_A: u32 = 0xA06C;

pub const AMPERE_COMPUTE_B: u32 = 0xC7C0;
pub const ADA_COMPUTE_A: u32 = 0xC9C0;
pub const HOPPER_COMPUTE_A: u32 = 0xCBC0;
pub const BLACKWELL_COMPUTE_A: u32 = 0xCDC0;
pub const BLACKWELL_COMPUTE_B: u32 = 0xCEC0;
pub const AMPERE_DMA_COPY_B: u32 = 0xC7B5;
pub const HOPPER_DMA_COPY_A: u32 = 0xC8B5;
pub const BLACKWELL_DMA_COPY_A: u32 = 0xC9B5;
pub const BLACKWELL_DMA_COPY_B: u32 = 0xCAB5;
pub const AMPERE_CHANNEL_GPFIFO_A: u32 = 0xC56F;
pub const HOPPER_CHANNEL_GPFIFO_A: u32 = 0xC86F;
pub const BLACKWELL_CHANNEL_GPFIFO_A: u32 = 0xC96F;
pub const BLACKWELL_CHANNEL_GPFIFO_B: u32 = 0xCA6F;
pub const VOLTA_USERMODE_A: u32 = 0xC361;
pub const HOPPER_USERMODE_A: u32 = 0xC661;
pub const BLACKWELL_USERMODE_A: u32 = 0xC761;
/// The 3D (graphics) engine classes: rasterizer, ROPs, texture units (`eng3d`).
pub const ADA_A: u32 = 0xC997;
pub const BLACKWELL_A: u32 = 0xCD97;
pub const BLACKWELL_B: u32 = 0xCE97;

/// Encoder class IDs for discovery. The picture layout is class-specific.
pub const NV_C4B7_VIDEO_ENCODER: u32 = 0xC4B7;
pub const NV_C7B7_VIDEO_ENCODER: u32 = 0xC7B7;
pub const NV_C9B7_VIDEO_ENCODER: u32 = 0xC9B7;
pub const NV_CBB7_VIDEO_ENCODER: u32 = 0xCBB7;
pub const NV_CFB7_VIDEO_ENCODER: u32 = 0xCFB7;
/// RM engine types by instance. See nvidia.gb202-nvenc.
pub const NV_ENGINE_NVENC: u32 = 0x1b;
pub const NVENC_ENGINE_TYPES: [u32; 4] = [NV_ENGINE_NVENC, 0x1c, 0x1d, 0x3f];

/// Hardware NVDEC video decoder classes across Turing, Ampere, Ada, and Blackwell (`nvdec`).
pub const NV_C4B0_VIDEO_DECODER: u32 = 0xC4B0;
pub const NV_C7B0_VIDEO_DECODER: u32 = 0xC7B0;
pub const NV_C9B0_VIDEO_DECODER: u32 = 0xC9B0;
pub const NV_CBB0_VIDEO_DECODER: u32 = 0xCBB0;
pub const NV_CDB0_VIDEO_DECODER: u32 = 0xCDB0;
/// NVDEC0 engine selector for GSP-RM channel allocation (`NV2080_ENGINE_TYPE_NVDEC0`).
pub const NV_ENGINE_NVDEC0: u32 = 0x0010;
/// Subchannel used for NVDEC video decoder method submission on dedicated video channels.
pub const SUBCH_NVDEC: u32 = 5;
/// Preference-ordered NVDEC hardware video decoder classes (Blackwell GB20x first).
pub const NVDEC_CLASSES: &[u32] = &[
    NV_CDB0_VIDEO_DECODER,
    NV_CBB0_VIDEO_DECODER,
    NV_C9B0_VIDEO_DECODER,
    NV_C7B0_VIDEO_DECODER,
    NV_C4B0_VIDEO_DECODER,
];

/// The display engine (Slice 6D). `NV04_DISPLAY_COMMON` and `NV01_EVENT` are the same on every
/// GPU; the root, capabilities, core and window channel classes come as one generation's set
/// (`disp::DISP_CLASS_SETS`). The driver allocates a root and a window channel and never a
/// core channel.
pub const NV01_EVENT: u32 = 0x0005;
pub const NV04_DISPLAY_COMMON: u32 = 0x0073;
pub const NVC970_DISPLAY: u32 = 0xC970;
pub const NVC973_DISP_CAPABILITIES: u32 = 0xC973;
pub const NVC97D_CORE_CHANNEL_DMA: u32 = 0xC97D;
pub const NVC97E_WINDOW_CHANNEL_DMA: u32 = 0xC97E;
pub const NVCA70_DISPLAY: u32 = 0xCA70;
pub const NVC372_DISPLAY_SW: u32 = 0xC372;
pub const NVCA73_DISP_CAPABILITIES: u32 = 0xCA73;
pub const NVCA7D_CORE_CHANNEL_DMA: u32 = 0xCA7D;
pub const NVCA7E_WINDOW_CHANNEL_DMA: u32 = 0xCA7E;
pub const NVCB70_DISPLAY: u32 = 0xCB70;
pub const NVCB73_DISP_CAPABILITIES: u32 = 0xCB73;
pub const NVCB7D_CORE_CHANNEL_DMA: u32 = 0xCB7D;
pub const NVCB7E_WINDOW_CHANNEL_DMA: u32 = 0xCB7E;
pub const NVCC70_DISPLAY: u32 = 0xCC70;
pub const NVCC73_DISP_CAPABILITIES: u32 = 0xCC73;
pub const NVCC7B_WINDOW_IMM_CHANNEL_DMA: u32 = 0xCC7B;
pub const NVCC7D_CORE_CHANNEL_DMA: u32 = 0xCC7D;
pub const NVCC7E_WINDOW_CHANNEL_DMA: u32 = 0xCC7E;
/// The newest display root whose window channel binds its surface through a context DMA
/// object, not by address: this driver does not scan out on it.
pub const NVC770_DISPLAY: u32 = 0xC770;
/// The display root's notifier a window's semaphore release raises (`NV01_EVENT.notifyIndex`).
pub const NVC370_NOTIFIERS_WIN_SEM_NOTIFICATION: u32 = 2;

/// Preference lists, best first: the driver takes the first class the GPU lists.
pub const COMPUTE_CLASSES: [u32; 4] = [BLACKWELL_COMPUTE_B, BLACKWELL_COMPUTE_A, HOPPER_COMPUTE_A, ADA_COMPUTE_A];
pub const COPY_CLASSES: [u32; 4] = [BLACKWELL_DMA_COPY_B, BLACKWELL_DMA_COPY_A, HOPPER_DMA_COPY_A, AMPERE_DMA_COPY_B];
pub const GPFIFO_CLASSES: [u32; 4] = [BLACKWELL_CHANNEL_GPFIFO_B, BLACKWELL_CHANNEL_GPFIFO_A, HOPPER_CHANNEL_GPFIFO_A, AMPERE_CHANNEL_GPFIFO_A];
pub const USERMODE_CLASSES: [u32; 3] = [BLACKWELL_USERMODE_A, HOPPER_USERMODE_A, VOLTA_USERMODE_A];
/// The 3D classes, best first. A GPU that lists none still computes (`GpuInfo::threed_class`).
pub const THREED_CLASSES: [u32; 3] = [BLACKWELL_B, BLACKWELL_A, ADA_A];
/// The NVENC hardware video encoder classes, newest generation first (`GpuInfo::nvenc_class`).
pub const NVENC_CLASSES: [u32; 5] = [
    NV_CFB7_VIDEO_ENCODER,
    NV_CBB7_VIDEO_ENCODER,
    NV_C9B7_VIDEO_ENCODER,
    NV_C7B7_VIDEO_ENCODER,
    NV_C4B7_VIDEO_ENCODER,
];
/// The QMD generation a compute class takes.
pub const fn qmd_major_version(compute_class: u32) -> u32 {
    if compute_class >= BLACKWELL_COMPUTE_A {
        5
    } else if compute_class >= HOPPER_COMPUTE_A {
        4
    } else {
        3
    }
}

// --- RM controls ---
pub const NV2080_ENGINE_TYPE_GR0: u32 = 0x0000_0001;
pub const NV0080_CTRL_CMD_GPU_GET_CLASSLIST_V2: u32 = 0x0080_0292;
pub const NV0080_CTRL_GPU_CLASSLIST_MAX_SIZE: usize = 160;
pub const NV0080_CTRL_CMD_DMA_SET_PAGE_DIRECTORY: u32 = 0x0080_1813;
pub const NV0080_CTRL_CMD_DMA_UNSET_PAGE_DIRECTORY: u32 = 0x0080_1814;
pub const NV2080_CTRL_CMD_GPU_PROMOTE_CTX: u32 = 0x2080_012B;
pub const NV2080_CTRL_CMD_GPU_EVICT_CTX: u32 = 0x2080_012C;
pub const NV2080_CTRL_CMD_GPU_GET_FERMI_GPC_INFO: u32 = 0x2080_0137;
pub const NV2080_CTRL_CMD_GPU_GET_FERMI_TPC_INFO: u32 = 0x2080_0138;
pub const NV2080_CTRL_CMD_GPU_GET_ENGINES_V2: u32 = 0x2080_0170;
pub const NV2080_CTRL_CMD_GPU_GET_CONSTRUCTED_FALCON_INFO: u32 = 0x2080_01B0;
pub const NV2080_CTRL_CMD_INTERNAL_STATIC_KGR_GET_CONTEXT_BUFFERS_INFO: u32 = 0x2080_0A32;
pub const NV2080_CTRL_CMD_CE_GET_FAULT_METHOD_BUFFER_SIZE: u32 = 0x2080_2A08;
pub const NVA06C_CTRL_CMD_GPFIFO_SCHEDULE: u32 = 0xA06C_0101;
pub const NVA06F_CTRL_CMD_GPFIFO_SCHEDULE: u32 = 0xA06F_0103;
pub const NVA06F_CTRL_CMD_BIND: u32 = 0xA06F_0104;
pub const NVC36F_CTRL_CMD_GPFIFO_GET_WORK_SUBMIT_TOKEN: u32 = 0xC36F_0108;

// --- GSP-RM RPC functions (the vGPU RPC table GSP-RM speaks; Layer B confirms each number
// against the firmware's own headers) ---
pub const NV_VGPU_MSG_FUNCTION_NOP: u32 = 1;
pub const NV_VGPU_MSG_FUNCTION_ALLOC_ROOT: u32 = 2;
pub const NV_VGPU_MSG_FUNCTION_ALLOC_MEMORY: u32 = 4;
pub const NV_VGPU_MSG_FUNCTION_FREE: u32 = 10;
pub const NV_VGPU_MSG_FUNCTION_UNLOADING_GUEST_DRIVER: u32 = 47;
pub const NV_VGPU_MSG_FUNCTION_GET_GSP_STATIC_INFO: u32 = 65;
pub const NV_VGPU_MSG_FUNCTION_GSP_RM_CONTROL: u32 = 76;
pub const NV_VGPU_MSG_FUNCTION_CONTINUATION_RECORD: u32 = 77;
pub const NV_VGPU_MSG_FUNCTION_GSP_RM_ALLOC: u32 = 103;
// R570 identifiers differ from the mock protocol even where their values overlap.
pub const NV_VGPU_MSG_FUNCTION_R570_CONTINUATION_RECORD: u32 = 71;
pub const NV_VGPU_MSG_FUNCTION_R570_GSP_SET_SYSTEM_INFO: u32 = 72;
pub const NV_VGPU_MSG_FUNCTION_R570_SET_REGISTRY: u32 = 73;
pub const NV_VGPU_MSG_EVENT_R570_GSP_INIT_DONE: u32 = 0x1001;
pub const NV_VGPU_MSG_EVENT_R570_GSP_RUN_CPU_SEQUENCER: u32 = 0x1002;
pub const NV_VGPU_MSG_EVENT_R570_POST_EVENT: u32 = 0x1003;
pub const NV_VGPU_MSG_EVENT_R570_RC_TRIGGERED: u32 = 0x1004;
pub const NV_VGPU_MSG_EVENT_R570_MMU_FAULT_QUEUED: u32 = 0x1005;
pub const NV_VGPU_MSG_EVENT_R570_OS_ERROR_LOG: u32 = 0x1006;
pub const NV_VGPU_MSG_EVENT_R570_UCODE_LIBOS_PRINT: u32 = 0x100C;
pub const NV_VGPU_MSG_EVENT_R570_GSP_LOCKDOWN_NOTICE: u32 = 0x101C;
pub const NV_VGPU_MSG_EVENT_R570_GSP_POST_NOCAT_RECORD: u32 = 0x1020;
pub const NV_VGPU_MSG_EVENT_R570_FECS_ERROR: u32 = 0x1021;
pub const NV_VGPU_MSG_EVENT_R570_RECOVERY_ACTION: u32 = 0x1022;

/// GSP-to-CPU events (Slice 3B plan §0.2 numbering).
pub const NV_VGPU_MSG_EVENT_GSP_INIT_DONE: u32 = 0x1004;
pub const NV_VGPU_MSG_EVENT_GSP_RUN_CPU_SEQUENCER: u32 = 0x1005;
/// A channel stopped on an MMU fault: `{ chid u32, pad u32, fault_va u64 }`.
pub const NV_VGPU_MSG_EVENT_RC_TRIGGERED: u32 = 0x1006;
/// A window channel's semaphore release, for a driver that asked for the wake
/// (`{ notify index u32, window u32, released value u64 }`). This driver's working number:
/// Layer B confirms it, and no signed profile has it until then.
pub const NV_VGPU_MSG_EVENT_DISP_WIN_SEM: u32 = 0x1007;
pub const fn is_event(function: u32) -> bool {
    function >= 0x1000
}

/// RM status codes this driver names.
pub const NV_OK: u32 = 0;
pub const NV_ERR_INVALID_ARGUMENT: u32 = 0x1F;
pub const NV_ERR_INVALID_CLASS: u32 = 0x22;
pub const NV_ERR_INVALID_OBJECT_HANDLE: u32 = 0x33;
pub const NV_ERR_INVALID_STATE: u32 = 0x40;
pub const NV_ERR_NO_MEMORY: u32 = 0x51;
pub const NV_ERR_NOT_SUPPORTED: u32 = 0x56;
pub const NV_ERR_INVALID_DATA: u32 = 0x25;

// --- Display, this driver's working layout (the public headers hold the classes and their
// methods, not these): the display mock and the driver agree on them through
// `GspAbiProfile`, and Layer B locks each against the firmware's own headers. ---
/// The `NV04_DISPLAY_COMMON` control that reports what the firmware scans out on a head.
pub const MOCK_DISP_CTRL_FW_SCANOUT: u32 = 0x0073_0101;
/// The `NV04_DISPLAY_COMMON` controls of the multi-head display (Slice 2B-NV): connector state,
/// hot-plug latches, the sink's EDID and I2C-over-AUX. Their parameter layouts are the ones
/// `disp_aux` documents. [W] Layer B confirms command ID + param layout against
/// ctrl0073{system,specific,dp}.h.
pub const NV0073_CTRL_CMD_SYSTEM_GET_HOTPLUG_UNPLUG_STATE: u32 = 0x0073_0102; // [W]
pub const NV0073_CTRL_CMD_SYSTEM_GET_CONNECT_STATE: u32 = 0x0073_0104; // [W]
pub const NV0073_CTRL_CMD_SPECIFIC_GET_EDID_V2: u32 = 0x0073_0245; // [W]
pub const NV0073_CTRL_CMD_DP_AUXCH_CTRL: u32 = 0x0073_1341; // [W]
/// The revision of the window channel's allocation parameters (`disp::window_alloc_params`).
pub const MOCK_DISP_WINDOW_ALLOC_REV: u32 = 1;
/// BAR0 offset of the display channels' user areas (`PUT` at 0, `GET` at 4 of each) and the
/// size of one: area 0 is the core channel's, area `1 + i` window `i`'s.
pub const MOCK_DISP_USER_BASE: u32 = 0x0068_0000;
pub const MOCK_DISP_USER_STRIDE: u32 = 0x1000;
/// What the simulated display counted and scanned, read-only at this BAR0 offset. Real
/// silicon has no such registers: only the mock gate reads them.
pub const MOCK_DISP_DIAG_OFFSET: u32 = 0x00F0_2000;
pub const MOCK_DISP_DIAG_MAGIC: u32 = 0x4D4B_4444; // "MKDD"
pub const MOCK_DISP_DIAG_FLIPS_SUBMITTED: u32 = 0x04;
pub const MOCK_DISP_DIAG_FLIPS_LATCHED: u32 = 0x08;
pub const MOCK_DISP_DIAG_VBLANKS: u32 = 0x0C;
pub const MOCK_DISP_DIAG_MAX_LATCHES_PER_VBLANK: u32 = 0x10;
pub const MOCK_DISP_DIAG_SCANOUT_FROM_VRAM: u32 = 0x14;
pub const MOCK_DISP_DIAG_WIN_EXCEPTIONS: u32 = 0x18;
/// The pictures the display scanned, one entry each time the picture changed: the count, the
/// entry to read (writable), then that entry's FNV-1a hash (two words), whether it came from
/// VRAM, and the vblank it was first scanned at.
pub const MOCK_DISP_DIAG_SCAN_COUNT: u32 = 0x1C;
pub const MOCK_DISP_DIAG_SCAN_INDEX: u32 = 0x20;
pub const MOCK_DISP_DIAG_SCAN_HASH_LO: u32 = 0x24;
pub const MOCK_DISP_DIAG_SCAN_HASH_HI: u32 = 0x28;
pub const MOCK_DISP_DIAG_SCAN_FROM_VRAM: u32 = 0x2C;
pub const MOCK_DISP_DIAG_SCAN_VBLANK: u32 = 0x30;
/// Display objects RM holds now, and how often a core channel was asked for (refused: the
/// mock has none).
pub const MOCK_DISP_DIAG_OBJECTS: u32 = 0x34;
pub const MOCK_DISP_DIAG_CORE_ALLOCS: u32 = 0x38;
pub const MOCK_DISP_DIAG_CE_LAUNCHES: u32 = 0x3C;
pub const MOCK_DISP_DIAG_RPCS: u32 = 0x40;
pub const MOCK_DISP_DIAG_LEN: u32 = 0x44;

// --- Compute memory windows: where the SM's shared and local memory appear in the GPU VA.
// Outside the driver's VAS (`GPU_VA_BASE..GPU_VA_END`, 4 GiB..1 TiB), inside 49 bits; nothing
// is mapped there (an LD/ST in the window goes to on-chip memory, not through the GMMU). ---
pub const GPU_VA_SHARED_WINDOW: u64 = 0x0000_0200_0000_0000; // 2 TiB
pub const GPU_VA_LOCAL_WINDOW: u64 = 0x0000_0300_0000_0000; // 3 TiB

// --- The firmware ABI: which RPC numbers and layouts a GSP firmware release speaks ---

/// What a firmware image says it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FirmwareAbiKind {
    /// The synthetic image only the Mock-Blackwell boots (no `.fwversion`, CRC-32 signature).
    MockBlackwell,
    /// A signed `gsp_*.bin` whose `.fwversion` reads `major.minor[.patch]`.
    SignedRelease { major: u16, minor: u16, patch: u16 },
    /// A signed image without a version this driver can read.
    SignedUnknown,
}

/// Byte layout of a firmware revision's window-channel allocation request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowAllocLayout {
    pub bytes: usize,
    pub window: usize,
    pub version: usize,
    pub push_address: usize,
    pub push_bytes: usize,
}

/// The startup and RPC ABI for one release. Display has independent admission checks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GspAbiProfile {
    pub kind: FirmwareAbiKind,
    pub wpr_meta_revision: u64,
    pub rpc_fn_alloc_root: u32,
    pub rpc_fn_free: u32,
    pub rpc_fn_unloading_guest: u32,
    pub rpc_fn_get_static_info: u32,
    pub rpc_fn_rm_control: u32,
    pub rpc_fn_continuation: u32,
    pub rpc_fn_rm_alloc: u32,
    pub rpc_ev_gsp_init_done: u32,
    pub rpc_ev_run_cpu_sequencer: u32,
    pub rpc_ev_rc_triggered: u32,
    pub rm_alloc_header_bytes: usize,
    pub uses_r570_queues: bool,
    /// Display (Slice 6D), this driver's working layout until Layer B locks it: the control
    /// that reports the firmware's scanout, the revision of the window channel's allocation
    /// parameters, where the display channels' user areas are in BAR0, and the event a window's
    /// semaphore release raises (0: the firmware raises none, and no event object is made).
    pub disp_layout_locked: bool,
    /// Window user-area register that reads nonzero when the channel has stopped. None
    /// leaves an overdue channel degraded on profiles without a confirmed fault indication.
    pub disp_window_stopped: Option<u32>,
    pub disp_ctrl_fw_scanout: u32,
    pub disp_window_alloc_rev: u32,
    pub disp_window_layout: WindowAllocLayout,
    pub disp_pitch_unit: u32,
    /// Bytes per unit of the channel's PUT register.
    pub disp_put_unit: u32,
    pub disp_opaque_composition: [u32; 3],
    pub disp_user_base: u32,
    pub disp_user_stride: u32,
    pub disp_ev_win_sem: u32,
    /// The `0x0073` connector, EDID and DP AUX controls (Slice 2B-NV) and the core channel's
    /// modeset each need their own lock: until Layer B sets them no silicon gets those RPCs.
    pub disp_aux_locked: bool,
    pub disp_core_locked: bool,
    pub disp_ctrl_hotplug_state: u32,
    pub disp_ctrl_connect_state: u32,
    pub disp_ctrl_get_edid_v2: u32,
    pub disp_ctrl_dp_auxch: u32,
    pub silicon_headers_locked: bool,
}

impl GspAbiProfile {
    pub fn display_confirmed(&self) -> bool {
        self.kind == FirmwareAbiKind::MockBlackwell || self.disp_layout_locked
    }
    pub fn display_aux_confirmed(&self) -> bool {
        self.kind == FirmwareAbiKind::MockBlackwell || self.disp_aux_locked
    }
}

/// What the Mock-Blackwell and this driver agree on. Never real silicon's.
pub const ABI_PROFILE_MOCK: GspAbiProfile = GspAbiProfile {
    kind: FirmwareAbiKind::MockBlackwell,
    wpr_meta_revision: 1,
    rpc_fn_alloc_root: NV_VGPU_MSG_FUNCTION_ALLOC_ROOT,
    rpc_fn_free: NV_VGPU_MSG_FUNCTION_FREE,
    rpc_fn_unloading_guest: NV_VGPU_MSG_FUNCTION_UNLOADING_GUEST_DRIVER,
    rpc_fn_get_static_info: NV_VGPU_MSG_FUNCTION_GET_GSP_STATIC_INFO,
    rpc_fn_rm_control: NV_VGPU_MSG_FUNCTION_GSP_RM_CONTROL,
    rpc_fn_continuation: NV_VGPU_MSG_FUNCTION_CONTINUATION_RECORD,
    rpc_fn_rm_alloc: NV_VGPU_MSG_FUNCTION_GSP_RM_ALLOC,
    rpc_ev_gsp_init_done: NV_VGPU_MSG_EVENT_GSP_INIT_DONE,
    rpc_ev_run_cpu_sequencer: NV_VGPU_MSG_EVENT_GSP_RUN_CPU_SEQUENCER,
    rpc_ev_rc_triggered: NV_VGPU_MSG_EVENT_RC_TRIGGERED,
    rm_alloc_header_bytes: 44,
    uses_r570_queues: false,
    disp_layout_locked: false,
    disp_window_stopped: Some(8),
    disp_ctrl_fw_scanout: MOCK_DISP_CTRL_FW_SCANOUT,
    disp_window_alloc_rev: MOCK_DISP_WINDOW_ALLOC_REV,
    disp_window_layout: WindowAllocLayout { bytes: 24, window: 0, version: 4, push_address: 8, push_bytes: 16 },
    disp_pitch_unit: 64,
    disp_put_unit: 4,
    disp_opaque_composition: [0xFF << 4, 0x00FF, 0x0022_0011],
    disp_user_base: MOCK_DISP_USER_BASE,
    disp_user_stride: MOCK_DISP_USER_STRIDE,
    disp_ev_win_sem: NV_VGPU_MSG_EVENT_DISP_WIN_SEM,
    disp_aux_locked: false,
    disp_core_locked: false,
    disp_ctrl_hotplug_state: NV0073_CTRL_CMD_SYSTEM_GET_HOTPLUG_UNPLUG_STATE,
    disp_ctrl_connect_state: NV0073_CTRL_CMD_SYSTEM_GET_CONNECT_STATE,
    disp_ctrl_get_edid_v2: NV0073_CTRL_CMD_SPECIFIC_GET_EDID_V2,
    disp_ctrl_dp_auxch: NV0073_CTRL_CMD_DP_AUXCH_CTRL,
    silicon_headers_locked: false,
};

/// GB202 cold boot + NvDisplay 5.0 scanout (`nvidia.gb202-gsp` r22, `nvidia.gb202-display` r5).
pub const ABI_PROFILE_R570_144: GspAbiProfile = GspAbiProfile {
    kind: FirmwareAbiKind::SignedRelease { major: 570, minor: 144, patch: 0 },
    wpr_meta_revision: 1,
    rpc_fn_alloc_root: NV_VGPU_MSG_FUNCTION_ALLOC_ROOT,
    rpc_fn_free: NV_VGPU_MSG_FUNCTION_FREE,
    rpc_fn_unloading_guest: NV_VGPU_MSG_FUNCTION_UNLOADING_GUEST_DRIVER,
    rpc_fn_get_static_info: NV_VGPU_MSG_FUNCTION_GET_GSP_STATIC_INFO,
    rpc_fn_rm_control: NV_VGPU_MSG_FUNCTION_GSP_RM_CONTROL,
    rpc_fn_continuation: NV_VGPU_MSG_FUNCTION_R570_CONTINUATION_RECORD,
    rpc_fn_rm_alloc: NV_VGPU_MSG_FUNCTION_GSP_RM_ALLOC,
    rpc_ev_gsp_init_done: NV_VGPU_MSG_EVENT_R570_GSP_INIT_DONE,
    rpc_ev_run_cpu_sequencer: NV_VGPU_MSG_EVENT_R570_GSP_RUN_CPU_SEQUENCER,
    rpc_ev_rc_triggered: NV_VGPU_MSG_EVENT_R570_RC_TRIGGERED,
    rm_alloc_header_bytes: 32,
    uses_r570_queues: true,
    disp_layout_locked: true,
    disp_window_stopped: None,
    disp_ctrl_fw_scanout: 0x2080_0A58,
    disp_window_alloc_rev: 0,
    disp_window_layout: WindowAllocLayout { bytes: 0, window: 0, version: 0, push_address: 0, push_bytes: 0 },
    disp_pitch_unit: 64,
    disp_put_unit: 4,
    disp_opaque_composition: [0x0001_0000, 0, 0],
    disp_user_base: 0x0068_0000,
    disp_user_stride: 0x1000,
    disp_ev_win_sem: 0,
    disp_aux_locked: false,
    disp_core_locked: false,
    disp_ctrl_hotplug_state: 0,
    disp_ctrl_connect_state: 0,
    disp_ctrl_get_edid_v2: 0,
    disp_ctrl_dp_auxch: 0,
    silicon_headers_locked: true,
};

pub const SUPPORTED_SILICON_PROFILES: &[GspAbiProfile] = &[ABI_PROFILE_R570_144];
