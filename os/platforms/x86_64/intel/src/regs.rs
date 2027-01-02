//! Clean-room Intel Gen12 / Xe-HPG / Xe-LPG / Xe2 BAR0 (`GTTMMADR`) MMIO register offsets.
//!
//! All register offsets are **byte offsets** inside the lower half of BAR0 (`0x0000_0000 .. bar0_size / 2`).
//! Live-silicon assumptions are tagged `HARDWARE VERIFY`.
//!
//! References:
//! - `os/docs/hw/intel/pci-and-gtt-ppgtt.md`
//! - `os/docs/hw/intel/command-stream-and-guc.md`
//! - `os/docs/hw/intel/display-pipes-and-flips.md`

/// Graphics / Media / Display IP Discovery (`GMD_ID`) and fuse registers.
pub mod id {
    /// Graphics `GMD_ID` register (Xe-LPG 12.70+, Xe2 20.x, Xe3 30.x).
    /// HARDWARE VERIFY: returns 0/reserved on Gen12 Xe-LP & Xe-HPG DG2; fall back to PCI ID table.
    pub const GMD_ID_GRAPHICS: u32 = 0x0000_0D8C;
    /// Media tile `GMD_ID` register (Meteor Lake / Lunar Lake / Panther Lake).
    pub const GMD_ID_MEDIA: u32 = 0x001C_0D8C;
    /// Display `GMD_ID` register (Xe_LPD+ 14.0 / Xe2_LPD 20.0).
    pub const GMD_ID_DISPLAY: u32 = 0x0005_10A0;
    /// Mirror Fuse 3 (slice/subslice/EU geometry enable masks).
    pub const MIRROR_FUSE3: u32 = 0x0000_9118;
    /// Fuse 3 register.
    pub const FUSE3: u32 = 0x0000_9120;
}

/// Forcewake domain request & ACK registers (Gen12 / Xe-HPG / Xe-LPG / Xe2).
pub mod fw {
    /// Masked write helper: set bit `0` (`(1 << 16) | 1`).
    pub const FW_REQ_SET: u32 = 0x0001_0001;
    /// Masked write helper: clear bit `0` (`1 << 16`).
    pub const FW_REQ_CLR: u32 = 0x0001_0000;
    /// ACK bit mask in the Forcewake status register.
    pub const FW_ACK_BIT: u32 = 0x0000_0001;

    /// Render domain Forcewake request (`RCS0`, 3D pipeline, EU/XVE state).
    pub const FORCEWAKE_RENDER_REQ: u32 = 0x0000_A278;
    /// Render domain Forcewake ACK.
    /// HARDWARE VERIFY: confirm ACK offset `0x0D84` on Xe2-HPG (Battlemage) and Xe2-LPG (Lunar Lake).
    pub const FORCEWAKE_RENDER_ACK: u32 = 0x0000_0D84;

    /// GT / Blitter / Common Forcewake request (`BCS0`, `CCS0`, `GMD_ID`, TLB inv, GuC).
    pub const FORCEWAKE_GT_REQ: u32 = 0x0000_A188;
    /// GT / Blitter / Common Forcewake ACK.
    /// HARDWARE VERIFY: confirm GT0 ACK offset `0x130044` on Meteor Lake / Arrow Lake / Lunar Lake.
    pub const FORCEWAKE_GT_ACK: u32 = 0x0013_0044;

    /// Media VDBOX0 Forcewake request.
    pub const FORCEWAKE_MEDIA_REQ: u32 = 0x0000_A540;
    /// Media VDBOX0 Forcewake ACK.
    pub const FORCEWAKE_MEDIA_ACK: u32 = 0x0000_0D50;
}

/// GPU TLB invalidation and GGTT flush control registers.
pub mod tlb {
    /// Gen12 / Xe-HPG Render/3D PPGTT TLB invalidation request (write bit 0 = 1, poll until 0).
    pub const GEN12_GFX_TLB_INV_CR: u32 = 0x0000_CED8;
    /// Gen12 / Xe-HPG Blitter PPGTT TLB invalidation request.
    pub const GEN12_BLT_TLB_INV_CR: u32 = 0x0000_CEDC;
    /// Xe-LPG / Xe2 unified graphics/compute PPGTT TLB invalidation register.
    /// HARDWARE VERIFY: multicast (MCR) steering via `0x0FDC` may be required on multi-DSS Battlemage.
    pub const XEHP_GFX_TLB_INV_CR: u32 = 0x0000_CEF8;
    /// GGTT cache flush control register.
    pub const GFX_FLSH_CNTL_GEN6: u32 = 0x0010_1008;
    /// Multicast register steering selector (Xe-HPG / Xe-LPG / Xe2).
    pub const MCR_SELECTOR: u32 = 0x0000_0FDC;
}

/// Command Streamer (`RCS0`, `BCS0`, `CCS0`) MMIO bases and per-engine register offsets.
pub mod eng {
    /// Render Command Streamer (`RCS0`) MMIO base.
    pub const RCS0_BASE: u32 = 0x0000_2000;
    /// Blitter Command Streamer (`BCS0`) MMIO base.
    pub const BCS0_BASE: u32 = 0x0002_2000;
    /// Compute Command Streamer (`CCS0`) MMIO base (Xe-HPG / Xe-LPG / Xe2).
    pub const CCS0_BASE: u32 = 0x0001_A000;

    /// Ring tail pointer byte offset (8-byte aligned).
    pub const RING_TAIL: u32 = 0x030;
    /// Ring head pointer byte offset.
    pub const RING_HEAD: u32 = 0x034;
    /// Ring buffer 4 KiB-aligned GGTT start address.
    pub const RING_START: u32 = 0x038;
    /// Ring control: `((pages - 1) << 12) | 1`.
    pub const RING_CTL: u32 = 0x03C;
    /// Active head pointer upper 32 bits.
    pub const RING_ACTHD_UDW: u32 = 0x05C;
    /// Reset handshake (masked): the engine is asked to stop at a point where it can be reset.
    /// HARDWARE VERIFY: offset and bits on Xe2.
    pub const RING_RESET_CTL: u32 = 0x0D0;
    /// `RING_RESET_CTL`: reset requested, and the engine's answer.
    pub const RESET_REQUEST: u32 = 1 << 0;
    pub const RESET_READY: u32 = 1 << 1;
    /// Active head pointer lower 32 bits.
    pub const RING_ACTHD: u32 = 0x074;
    /// Hardware Status Page (`HWSP`) 4 KiB-aligned GGTT address.
    pub const RING_HWS_PGA: u32 = 0x080;
    /// MI mode control register (masked).
    pub const RING_MI_MODE: u32 = 0x09C;
    /// Instruction parser mode register (masked).
    pub const RING_INSTPM: u32 = 0x0C0;
    /// Direct PPGTT directory valid mask (`0xFFFF_FFFF` for full 48-bit).
    pub const RING_PP_DIR_DCLV: u32 = 0x220;
    /// Direct PPGTT root (`PML4`) low 32 bits (used in direct/compat mode and mock walker).
    pub const RING_PP_DIR_BASE: u32 = 0x228;
    /// Direct PPGTT root (`PML4`) high 32 bits (extension offset for 48-bit root PA).
    pub const RING_PP_DIR_BASE_HI: u32 = 0x22C;
    /// Legacy Execlist Submit Port (`ELSP`).
    pub const RING_EXECLIST_SUBMITPORT: u32 = 0x230;
    /// Execlist status low / high.
    pub const RING_EXECLIST_STATUS_LO: u32 = 0x234;
    pub const RING_EXECLIST_STATUS_HI: u32 = 0x238;
    /// Ring mode register (masked; bit 15 = `GFX_RUN_LIST_ENABLE`).
    pub const RING_MODE_GEN7: u32 = 0x29C;
    /// Gen12+ Execlist Submit Queue Contents (64-bit Context Descriptor, low + high dwords).
    /// HARDWARE VERIFY: when GuC owns submission on Xe-HPG/Xe-LPG/Xe2, ELSP/ELSQ is disabled and GuC CTB is used.
    pub const RING_EXECLIST_SQ_CONTENTS_LO: u32 = 0x510;
    pub const RING_EXECLIST_SQ_CONTENTS_HI: u32 = 0x514;
    /// Gen12+ Execlist Control (write bit 0 = `EL_CTRL_LOAD` to submit queued descriptor).
    pub const RING_EXECLIST_CONTROL: u32 = 0x550;

    /// `RING_MODE_GEN7` masked bit enabling Execlists (`GFX_RUN_LIST_ENABLE`).
    pub const GFX_RUN_LIST_ENABLE_MASKED: u32 = (1 << 31) | (1 << 15);
    /// `RING_EXECLIST_CONTROL` load trigger bit.
    pub const EL_CTRL_LOAD: u32 = 1 << 0;
}

/// Graphics engine reset. A domain's bit is written 1 and reads 0 once the reset is done.
pub mod reset {
    /// HARDWARE VERIFY: offset and domain bits on Xe2.
    pub const GDRST: u32 = 0x0000_941C;
    /// The render engine and the compute engine, which is reset with it.
    pub const RENDER: u32 = 1 << 1;
    pub const BLITTER: u32 = 1 << 2;
}

/// GuC (Graphics microController) status, scratch, and H2G interrupt doorbell registers.
pub mod guc {
    /// GuC firmware boot & uKernel status register.
    /// HARDWARE VERIFY: bits `[15:8] == 0xF0` indicates UKERNEL ready for CTB H2G/G2H traffic.
    pub const GUC_STATUS: u32 = 0x0000_C000;
    /// WOPCM size configured for GuC/HuC.
    pub const GUC_WOPCM_SIZE: u32 = 0x0000_C050;
    /// GuC software scratch registers (`0..15`, stride 4).
    pub const SOFT_SCRATCH_BASE: u32 = 0x0000_C180;
    /// Host-to-GuC interrupt trigger (write `1 << 31` after updating H2G CTB tail).
    pub const GUC_SEND_INTERRUPT: u32 = 0x0000_C4C8;

    pub const GUC_UKERNEL_READY_MASK: u32 = 0xFF << 8;
    pub const GUC_UKERNEL_READY_VAL: u32 = 0xF0 << 8;
    pub const GUC_SEND_TRIGGER: u32 = 1 << 31;
}

/// Intel Display Engine (Gen12 / Xe_LPD / Xe_LPD+ / Xe2_LPD / Xe2_HPD) Pipes A..D registers.
pub mod disp {
    /// Maximum display pipes (Pipe A = 0, Pipe B = 1, Pipe C = 2, Pipe D = 3).
    pub const MAX_PIPES: u8 = 4;
    /// Byte stride between adjacent pipes.
    pub const PIPE_STRIDE: u32 = 0x1000;

    /// Transcoder / Pipe horizontal total (`[12:0]` active-1, `[28:16]` total-1).
    pub const PIPE_HTOTAL_A: u32 = 0x0006_0000;
    /// Transcoder / Pipe vertical total (`[12:0]` active-1, `[28:16]` total-1).
    pub const PIPE_VTOTAL_A: u32 = 0x0006_000C;
    /// Pipe source size (`[28:16]` width-1, `[12:0]` height-1).
    pub const PIPE_SRCSZ_A: u32 = 0x0006_001C;
    /// Pipe configuration (`[31]` enable, `[30]` state enable).
    pub const PIPE_CONF_A: u32 = 0x0007_0008;
    /// Pipe monotonic VBlank frame counter.
    pub const PIPE_FRMCOUNT_A: u32 = 0x0007_0040;

    /// Primary plane 1 control (`[31]` enable, `[27:24]` format, `[20]` RGBX order, `[12:10]` tiling).
    pub const PLANE_CTL_1_A: u32 = 0x0007_0180;
    /// Primary plane 1 stride in 64-byte blocks (linear).
    pub const PLANE_STRIDE_1_A: u32 = 0x0007_0188;
    /// Primary plane 1 window position (`[28:16]` Y, `[12:0]` X).
    pub const PLANE_POS_1_A: u32 = 0x0007_018C;
    /// Primary plane 1 size (`[28:16]` height-1, `[12:0]` width-1).
    pub const PLANE_SIZE_1_A: u32 = 0x0007_0190;
    /// Primary plane 1 surface GGTT offset (`[31:12]`, writing arms atomic VBlank flip).
    /// HARDWARE VERIFY: UEFI GOP sets `PLANE_SURF_1` to a 4 KiB-aligned GGTT offset; verify against GGTT PTEs.
    pub const PLANE_SURF_1_A: u32 = 0x0007_019C;
    /// Primary plane 1 live currently scanning-out GGTT offset (`[31:12]`).
    pub const PLANE_SURFLIVE_1_A: u32 = 0x0007_01AC;

    /// South display engine interrupt status (live hot-plug levels). HARDWARE VERIFY per PCH.
    pub const SDEISR: u32 = 0x000C_4000;
    /// DDI A..D (bits 16..19) and Type-C 1..6 (bits 24..29) in [`SDEISR`].
    pub const SDE_HOTPLUG_MASK: u32 = 0x3F0F_0000;

    pub const PIPECONF_ENABLE: u32 = 1 << 31;
    pub const PIPECONF_STATE_ENABLE: u32 = 1 << 30;
    pub const PLANE_CTL_ENABLE: u32 = 1 << 31;
    pub const PLANE_CTL_FORMAT_XRGB_8888: u32 = 0x4 << 24;
    pub const PLANE_CTL_ORDER_RGBX: u32 = 1 << 20;
    pub const PLANE_SURF_ADDR_MASK: u32 = 0xFFFF_F000;

    /// Compute pipe-indexed display register offset for pipe `0..=3`.
    #[inline]
    pub const fn pipe_reg(base_a: u32, pipe: u8) -> u32 {
        base_a + (pipe as u32) * PIPE_STRIDE
    }
}
