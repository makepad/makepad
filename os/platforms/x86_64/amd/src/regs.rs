//! Clean-room AMD GPU BAR5 MMIO register offsets and PM4 context/SH register constants,
//! parameterized by IP Discovery segment bases (`RegBases`).
//!
//! Register offsets that can vary across ASIC sub-revisions carry explicit `HARDWARE VERIFY`
//! notes for live bring-up. Reference: `os/docs/hw/amd/`.

use crate::discovery::{hwid, IpDiscoveryMap};

/// Resolved BAR5 **byte** base offsets for each hardware IP segment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RegBases {
    pub gc_seg0: u32,
    pub gc_seg1: u32,
    pub mmhub_seg0: u32,
    pub sdma0_seg0: u32,
    pub nbif_seg0: u32,
    pub hdp_seg0: u32,
    pub mp0_seg0: u32,
    pub mp1_seg0: u32,
    pub dcn_seg0: u32,
    pub osssys_seg0: u32,
}

impl RegBases {
    /// Resolve BAR5 byte offsets from a parsed [`IpDiscoveryMap`].
    pub fn from_discovery(map: &IpDiscoveryMap) -> Self {
        Self {
            gc_seg0: map.segment_base_bytes(hwid::GC, 0, 0).unwrap_or(0x0000_8000),
            gc_seg1: map.segment_base_bytes(hwid::GC, 0, 1).unwrap_or(0x0002_8000),
            mmhub_seg0: map.segment_base_bytes(hwid::MMHUB, 0, 0).unwrap_or(0x0006_8000),
            sdma0_seg0: map.segment_base_bytes(hwid::SDMA0, 0, 0).unwrap_or(0x0000_4980),
            nbif_seg0: map.segment_base_bytes(hwid::NBIF, 0, 0).unwrap_or(0x0000_0000),
            hdp_seg0: map.segment_base_bytes(hwid::HDP, 0, 0).unwrap_or(0x0000_3C80),
            mp0_seg0: map.segment_base_bytes(hwid::MP0, 0, 0).unwrap_or(0x0005_8000),
            mp1_seg0: map.segment_base_bytes(hwid::MP1, 0, 0).unwrap_or(0x0005_A000),
            dcn_seg0: map.segment_base_bytes(hwid::DCE_DCN, 0, 0).unwrap_or(0x0000_0300),
            osssys_seg0: map.segment_base_bytes(hwid::OSSSYS, 0, 0).unwrap_or(0x0000_4280),
        }
    }

    /// Combine a segment byte base with a register's relative **DWORD** offset.
    #[inline]
    pub const fn reg(base_bytes: u32, dw_offset: u32) -> u32 {
        base_bytes.wrapping_add(dw_offset.wrapping_mul(4))
    }
}

// -------------------------------------------------------------------------------------------------
// Global / NBIF / HDP / Indirect access registers (BAR5 byte offsets or segment DWORD offsets)
// -------------------------------------------------------------------------------------------------

/// Indirect MMIO/VRAM index register (BAR5 byte offset `0x0000`). Bit 31 selects VRAM aperture.
pub const MM_INDEX: u32 = 0x0000;
/// Indirect MMIO/VRAM data register (BAR5 byte offset `0x0004`).
pub const MM_DATA: u32 = 0x0004;
/// Upper 32 bits of indirect address (BAR5 byte offset `0x0018`).
pub const MM_INDEX_HI: u32 = 0x0018;
/// VRAM / UMA framebuffer size in MiB (`RCC_CONFIG_MEMSIZE`, BAR5 byte offset `0x5428`).
pub const RCC_CONFIG_MEMSIZE_BYTES: u32 = 0x5428;

/// HDP coherency flush control (relative DWORD inside `HDP` seg0).
/// HARDWARE VERIFY: on some GFX10/11 revisions this lives at `NBIF` `BIF_BX_PF0_HDP_MEM_COHERENCY_FLUSH_CNTL`.
pub const HDP_MEM_COHERENCY_FLUSH_CNTL_DW: u32 = 0x0004;

/// PSP / MP0 status mailbox (`MP0_SMN_C2PMSG_35`, relative DWORD inside `MP0` seg0).
pub const MP0_C2PMSG_35_DW: u32 = 0x0063;
/// SMU / MP1 response mailbox (`MP1_SMN_C2PMSG_90`, relative DWORD inside `MP1` seg0).
pub const MP1_C2PMSG_90_DW: u32 = 0x009A;

// -------------------------------------------------------------------------------------------------
// GMC / GCVM / MMHUB 4-level VM registers (relative DWORD offsets inside `MMHUB` / `GC` VMHUB)
// -------------------------------------------------------------------------------------------------

pub mod vm {
    /// FB location base (in 16 MiB units).
    pub const MC_VM_FB_LOCATION_BASE_DW: u32 = 0x0040;
    /// FB location top (in 16 MiB units).
    pub const MC_VM_FB_LOCATION_TOP_DW: u32 = 0x0041;
    pub const MC_VM_AGP_BOT_DW: u32 = 0x0042;
    pub const MC_VM_AGP_TOP_DW: u32 = 0x0043;
    pub const VM_L2_CNTL_DW: u32 = 0x0080;

    /// Base DWORD offset for `VM_CONTEXT0_CNTL` (`VM_CONTEXT{n}_CNTL = BASE + n`).
    /// HARDWARE VERIFY: exact DWORD stride between GFX9, GFX10.3, and GFX11 VMHUB blocks.
    pub const VM_CONTEXT0_CNTL_DW: u32 = 0x0100;
    pub const VM_CONTEXT0_PAGE_TABLE_START_LO_DW: u32 = 0x0120;
    pub const VM_CONTEXT0_PAGE_TABLE_START_HI_DW: u32 = 0x0130;
    pub const VM_CONTEXT0_PAGE_TABLE_END_LO_DW: u32 = 0x0140;
    pub const VM_CONTEXT0_PAGE_TABLE_END_HI_DW: u32 = 0x0150;
    pub const VM_CONTEXT0_PAGE_TABLE_BASE_LO_DW: u32 = 0x0160;
    pub const VM_CONTEXT0_PAGE_TABLE_BASE_HI_DW: u32 = 0x0170;

    /// TLB invalidation engine 0 request and acknowledge registers.
    pub const VM_INVALIDATE_ENG0_REQ_DW: u32 = 0x01A0;
    pub const VM_INVALIDATE_ENG0_ACK_DW: u32 = 0x01A1;

    /// Protection fault status and faulting address registers.
    pub const VM_L2_PROTECTION_FAULT_STATUS_DW: u32 = 0x01B0;
    pub const VM_L2_PROTECTION_FAULT_ADDR_LO_DW: u32 = 0x01B1;
    pub const VM_L2_PROTECTION_FAULT_ADDR_HI_DW: u32 = 0x01B2;

    // `VM_CONTEXTx_CNTL` bitfields
    pub const CNTL_ENABLE_CONTEXT: u32 = 1 << 0;
    pub const CNTL_PAGE_TABLE_DEPTH_SHIFT: u32 = 1;
    pub const CNTL_RANGE_FAULT_EN: u32 = 1 << 3;
    pub const CNTL_DUMMY_FAULT_EN: u32 = 1 << 4;
    pub const CNTL_PDE0_FAULT_EN: u32 = 1 << 5;
    pub const CNTL_VALID_FAULT_EN: u32 = 1 << 6;
    pub const CNTL_READ_FAULT_EN: u32 = 1 << 7;
    pub const CNTL_WRITE_FAULT_EN: u32 = 1 << 8;
    pub const CNTL_EXEC_FAULT_EN: u32 = 1 << 9;

    /// Standard 4-level (`DEPTH = 3`) VM context control word with all fault checks enabled.
    pub const CNTL_4LEVEL_FULL_PROTECTION: u32 = CNTL_ENABLE_CONTEXT
        | (3 << CNTL_PAGE_TABLE_DEPTH_SHIFT)
        | CNTL_RANGE_FAULT_EN
        | CNTL_DUMMY_FAULT_EN
        | CNTL_PDE0_FAULT_EN
        | CNTL_VALID_FAULT_EN
        | CNTL_READ_FAULT_EN
        | CNTL_WRITE_FAULT_EN
        | CNTL_EXEC_FAULT_EN;

    /// `VM_INVALIDATE_ENG0_REQ` flush-all flags for a VMID bitmask.
    pub const fn inv_req_for_vmid(vmid: u8) -> u32 {
        (1u32 << (vmid & 0xF)) | (1 << 16) | (2 << 17)
    }
}

// -------------------------------------------------------------------------------------------------
// SDMA0 Ring Buffer registers (relative DWORD offsets inside `SDMA0` seg0)
// -------------------------------------------------------------------------------------------------

pub mod sdma0 {
    pub const GFX_RB_CNTL_DW: u32 = 0x0080;
    pub const GFX_RB_BASE_DW: u32 = 0x0081;
    pub const GFX_RB_BASE_HI_DW: u32 = 0x0082;
    pub const GFX_RB_RPTR_DW: u32 = 0x0083;
    pub const GFX_RB_RPTR_HI_DW: u32 = 0x0084;
    pub const GFX_RB_WPTR_DW: u32 = 0x0085;
    pub const GFX_RB_WPTR_HI_DW: u32 = 0x0086;
    pub const GFX_RB_RPTR_ADDR_HI_DW: u32 = 0x0087;
    pub const GFX_RB_RPTR_ADDR_LO_DW: u32 = 0x0088;
    pub const GFX_DOORBELL_DW: u32 = 0x0092;
    pub const GFX_DOORBELL_OFFSET_DW: u32 = 0x00AB;
    pub const F32_CNTL_DW: u32 = 0x0020;

    /// `F32_CNTL`: stops the engine's microcontroller. HARDWARE VERIFY: bit position.
    pub const F32_HALT: u32 = 1 << 0;
    pub const RB_ENABLE: u32 = 1 << 0;
    pub const RB_SIZE_SHIFT: u32 = 1;
    pub const RPTR_WRITEBACK_ENABLE: u32 = 1 << 12;
    pub const DOORBELL_ENABLE: u32 = 1 << 28;
}

// -------------------------------------------------------------------------------------------------
// CP GFX Ring Buffer & GRBM registers (relative DWORD offsets inside `GC` seg0)
// -------------------------------------------------------------------------------------------------

pub mod cp {
    pub const GRBM_STATUS_DW: u32 = 0x0004;
    pub const GRBM_SOFT_RESET_DW: u32 = 0x0008;
    pub const CP_ME_CNTL_DW: u32 = 0x0020;
    pub const CP_RB0_BASE_DW: u32 = 0x0100;
    pub const CP_RB0_BASE_HI_DW: u32 = 0x0101;
    pub const CP_RB0_CNTL_DW: u32 = 0x0102;
    pub const CP_RB0_RPTR_ADDR_DW: u32 = 0x0103;
    pub const CP_RB0_RPTR_ADDR_HI_DW: u32 = 0x0104;
    pub const CP_RB0_RPTR_DW: u32 = 0x0105;
    pub const CP_RB0_WPTR_DW: u32 = 0x0106;
    pub const CP_RB0_WPTR_HI_DW: u32 = 0x0107;
    pub const CP_RB_DOORBELL_CONTROL_DW: u32 = 0x0108;
    pub const CP_RB_DOORBELL_RANGE_LOWER_DW: u32 = 0x0109;
    pub const CP_RB_DOORBELL_RANGE_UPPER_DW: u32 = 0x010A;
    pub const CP_RB_VMID_DW: u32 = 0x010B;

    /// `GRBM_STATUS`: the graphics pipe works on something. HARDWARE VERIFY: bit position.
    pub const GUI_ACTIVE: u32 = 1 << 31;
    /// `GRBM_SOFT_RESET`: the command processor (all of it, its fetcher and its compute half)
    /// and the graphics pipe. HARDWARE VERIFY: bit positions per GC version.
    pub const SOFT_RESET_GFX: u32 = (1 << 0) | (1 << 16) | (1 << 17) | (1 << 18);
    /// `CP_ME_CNTL`: halts the CE, PFP and ME microengines. HARDWARE VERIFY: bit positions.
    pub const ME_HALT_ALL: u32 = (1 << 24) | (1 << 26) | (1 << 28);
    pub const DOORBELL_EN: u32 = 1 << 0;
    pub const DOORBELL_OFFSET_SHIFT: u32 = 2;
}

// -------------------------------------------------------------------------------------------------
// MEC hardware queue descriptor (HQD) registers (relative DWORD offsets inside `GC` seg0).
// HQD registers are banked: `GRBM_GFX_CNTL` selects the (ME, pipe, queue) they address.
// -------------------------------------------------------------------------------------------------

pub mod mec {
    /// HARDWARE VERIFY: offset and field layout of the bank select per GC version.
    pub const GRBM_GFX_CNTL_DW: u32 = 0x000C;
    /// HARDWARE VERIFY: MEC doorbell aperture range, in BAR2 byte offsets.
    pub const CP_MEC_DOORBELL_RANGE_LOWER_DW: u32 = 0x010C;
    /// HARDWARE VERIFY: see [`CP_MEC_DOORBELL_RANGE_LOWER_DW`].
    pub const CP_MEC_DOORBELL_RANGE_UPPER_DW: u32 = 0x010D;

    /// HARDWARE VERIFY: first banked HQD register. All offsets below are per GC version.
    pub const CP_HQD_ACTIVE_DW: u32 = 0x0200;
    /// HARDWARE VERIFY
    pub const CP_HQD_VMID_DW: u32 = 0x0201;
    /// HARDWARE VERIFY
    pub const CP_HQD_PIPE_PRIORITY_DW: u32 = 0x0202;
    /// HARDWARE VERIFY
    pub const CP_HQD_QUEUE_PRIORITY_DW: u32 = 0x0203;
    /// HARDWARE VERIFY: ring base address `>> 8`.
    pub const CP_HQD_PQ_BASE_DW: u32 = 0x0204;
    /// HARDWARE VERIFY
    pub const CP_HQD_PQ_BASE_HI_DW: u32 = 0x0205;
    /// HARDWARE VERIFY
    pub const CP_HQD_PQ_RPTR_DW: u32 = 0x0206;
    /// HARDWARE VERIFY
    pub const CP_HQD_PQ_RPTR_REPORT_ADDR_DW: u32 = 0x0207;
    /// HARDWARE VERIFY
    pub const CP_HQD_PQ_RPTR_REPORT_ADDR_HI_DW: u32 = 0x0208;
    /// HARDWARE VERIFY
    pub const CP_HQD_PQ_DOORBELL_CONTROL_DW: u32 = 0x0209;
    /// HARDWARE VERIFY: ring size as `log2(dwords) - 1`.
    pub const CP_HQD_PQ_CONTROL_DW: u32 = 0x020A;
    /// HARDWARE VERIFY
    pub const CP_HQD_PQ_WPTR_LO_DW: u32 = 0x020B;
    /// HARDWARE VERIFY: last banked HQD register.
    pub const CP_HQD_PQ_WPTR_HI_DW: u32 = 0x020C;

    /// HARDWARE VERIFY: doorbell enable bit of `CP_HQD_PQ_DOORBELL_CONTROL`.
    pub const DOORBELL_EN: u32 = 1 << 30;

    /// `GRBM_GFX_CNTL` value addressing one queue. HARDWARE VERIFY: field positions.
    pub const fn select(me: u8, pipe: u8, queue: u8) -> u32 {
        (pipe as u32 & 3) | ((me as u32 & 3) << 2) | ((queue as u32 & 7) << 8)
    }
}

// -------------------------------------------------------------------------------------------------
// DCN Display Engine (`HUBP` + `OTG`) registers (relative DWORD offsets inside `DCN` seg0)
// -------------------------------------------------------------------------------------------------

pub mod dcn {
    /// Maximum DCN display pipes probed during UEFI GOP handoff.
    pub const MAX_PIPES: usize = 4;
    /// Per-pipe DWORD stride (`HARDWARE VERIFY` across DCN 2.1 / 3.1.2 / 3.1.4 / 3.5).
    pub const PIPE_STRIDE_DW: u32 = 0x0400;

    pub const OTG0_CONTROL_DW: u32 = 0x0000;
    pub const OTG0_H_TOTAL_DW: u32 = 0x0001;
    pub const OTG0_H_BLANK_START_END_DW: u32 = 0x0002;
    pub const OTG0_V_TOTAL_DW: u32 = 0x0003;
    pub const OTG0_V_BLANK_START_END_DW: u32 = 0x0004;
    pub const OTG0_STATUS_DW: u32 = 0x0008;
    pub const OTG0_STATUS_FRAME_COUNT_DW: u32 = 0x0009;

    pub const HUBP0_DCSURF_SURFACE_CONFIG_DW: u32 = 0x0100;
    pub const HUBP0_DCSURF_SURFACE_PITCH_DW: u32 = 0x0101;
    pub const HUBP0_DCSURF_PRIMARY_SURFACE_ADDRESS_DW: u32 = 0x0102;
    pub const HUBP0_DCSURF_PRIMARY_SURFACE_ADDRESS_HIGH_DW: u32 = 0x0103;
    pub const HUBP0_DCSURF_SURFACE_UPDATE_LOCK_DW: u32 = 0x0104;
    pub const HUBP0_DCSURF_SURFACE_FLIP_PENDING_DW: u32 = 0x0105;

    pub const OTG_MASTER_EN: u32 = 1 << 0;
    pub const SURFACE_UPDATE_LOCK: u32 = 1 << 0;
    pub const SURFACE_FLIP_PENDING: u32 = 1 << 0;

    /// Hot-plug detect pins probed by the status poll.
    pub const MAX_HPD_PINS: u8 = 6;
    /// `HPD0` interrupt status. HARDWARE VERIFY: segment and offset per DCN version.
    pub const HPD0_INT_STATUS_DW: u32 = 0x1F14;
    pub const HPD_STRIDE_DW: u32 = 8;
    /// Live pin level: a sink is connected.
    pub const HPD_SENSE: u32 = 1 << 4;

    #[inline]
    pub const fn pipe_dw(pipe: u8, reg0_dw: u32) -> u32 {
        reg0_dw + (pipe as u32) * PIPE_STRIDE_DW
    }
}

// -------------------------------------------------------------------------------------------------
// PM4 Context / SH / UConfig register DWORD addresses (absolute DWORD addresses passed to PM4)
// -------------------------------------------------------------------------------------------------

pub mod pm4_reg {
    pub const CONFIG_REG_BASE: u32 = 0x2000;
    pub const SH_REG_BASE: u32 = 0x2C00;
    pub const CONTEXT_REG_BASE: u32 = 0xA000;
    pub const UCONFIG_REG_BASE: u32 = 0xC000;

    // --- SH registers (`SET_SH_REG`) ---
    pub const SPI_SHADER_PGM_LO_PS: u32 = 0x2C08;
    pub const SPI_SHADER_PGM_HI_PS: u32 = 0x2C09;
    pub const SPI_SHADER_PGM_RSRC1_PS: u32 = 0x2C0A;
    pub const SPI_SHADER_PGM_RSRC2_PS: u32 = 0x2C0B;
    pub const SPI_SHADER_USER_DATA_PS_0: u32 = 0x2C0C;

    pub const SPI_SHADER_PGM_LO_VS: u32 = 0x2C48;
    pub const SPI_SHADER_PGM_HI_VS: u32 = 0x2C49;
    pub const SPI_SHADER_PGM_RSRC1_VS: u32 = 0x2C4A;
    pub const SPI_SHADER_PGM_RSRC2_VS: u32 = 0x2C4B;
    pub const SPI_SHADER_USER_DATA_VS_0: u32 = 0x2C4C;

    pub const COMPUTE_PGM_LO: u32 = 0x2E0C;
    pub const COMPUTE_PGM_HI: u32 = 0x2E0D;
    pub const COMPUTE_PGM_RSRC1: u32 = 0x2E12;
    pub const COMPUTE_PGM_RSRC2: u32 = 0x2E13;
    pub const COMPUTE_NUM_THREAD_X: u32 = 0x2E07;
    pub const COMPUTE_NUM_THREAD_Y: u32 = 0x2E08;
    pub const COMPUTE_NUM_THREAD_Z: u32 = 0x2E09;
    pub const COMPUTE_RESOURCE_LIMITS: u32 = 0x2E15;
    /// Per shader engine CU enable masks (SH0 low half, SH1 high half).
    /// HARDWARE VERIFY: SE0/SE1 offsets per GC version.
    pub const COMPUTE_STATIC_THREAD_MGMT_SE0: u32 = 0x2E16;
    /// HARDWARE VERIFY: SE2/SE3 offsets per GC version (not contiguous with SE0/SE1).
    pub const COMPUTE_STATIC_THREAD_MGMT_SE2: u32 = 0x2E19;
    pub const COMPUTE_USER_DATA_0: u32 = 0x2E40;

    // --- Context registers (`SET_CONTEXT_REG`) ---
    pub const DB_RENDER_CONTROL: u32 = 0xA000;
    pub const PA_SC_GENERIC_SCISSOR_TL: u32 = 0xA090;
    pub const PA_SC_GENERIC_SCISSOR_BR: u32 = 0xA091;
    pub const PA_SC_VPORT_SCISSOR_0_TL: u32 = 0xA094;
    pub const PA_SC_VPORT_SCISSOR_0_BR: u32 = 0xA095;
    pub const CB_TARGET_MASK: u32 = 0xA08E;
    pub const CB_SHADER_MASK: u32 = 0xA08F;

    pub const PA_CL_VPORT_XSCALE: u32 = 0xA10F;
    pub const PA_CL_VPORT_XOFFSET: u32 = 0xA110;
    pub const PA_CL_VPORT_YSCALE: u32 = 0xA111;
    pub const PA_CL_VPORT_YOFFSET: u32 = 0xA112;
    pub const PA_CL_VPORT_ZSCALE: u32 = 0xA113;
    pub const PA_CL_VPORT_ZOFFSET: u32 = 0xA114;

    pub const SPI_PS_INPUT_CNTL_0: u32 = 0xA191;
    pub const SPI_VS_OUT_CONFIG: u32 = 0xA1B1;
    pub const SPI_PS_INPUT_ENA: u32 = 0xA1B3;
    pub const SPI_PS_INPUT_ADDR: u32 = 0xA1B4;
    pub const SPI_BARYC_CNTL: u32 = 0xA1B8;
    pub const SPI_SHADER_Z_FORMAT: u32 = 0xA1C4;
    pub const SPI_SHADER_COL_FORMAT: u32 = 0xA1C5;

    pub const CB_BLEND0_CONTROL: u32 = 0xA1E0;
    pub const DB_DEPTH_CONTROL: u32 = 0xA200;
    pub const CB_COLOR_CONTROL: u32 = 0xA202;
    pub const DB_SHADER_CONTROL: u32 = 0xA203;
    pub const PA_CL_CLIP_CNTL: u32 = 0xA204;
    pub const PA_SU_SC_MODE_CNTL: u32 = 0xA205;
    pub const PA_SC_MODE_CNTL_0: u32 = 0xA292;
    pub const PA_SC_MODE_CNTL_1: u32 = 0xA293;
    pub const VGT_SHADER_STAGES_EN: u32 = 0xA2D5;

    // Color buffer 0 (`HARDWARE VERIFY`: GFX10.3/11 uses `CB_COLOR0_BASE_EXT` + updated ATTRIB layout).
    pub const CB_COLOR0_BASE: u32 = 0xA318;
    pub const CB_COLOR0_PITCH: u32 = 0xA319;
    pub const CB_COLOR0_SLICE: u32 = 0xA31A;
    pub const CB_COLOR0_VIEW: u32 = 0xA31B;
    pub const CB_COLOR0_INFO: u32 = 0xA31C;
    pub const CB_COLOR0_ATTRIB: u32 = 0xA31D;
    pub const CB_COLOR0_BASE_EXT: u32 = 0xA390;
    pub const CB_COLOR0_CLEAR_WORD0: u32 = 0xA323;
    pub const CB_COLOR0_CLEAR_WORD1: u32 = 0xA324;

    // --- UConfig registers (`SET_UCONFIG_REG`) ---
    pub const VGT_PRIMITIVE_TYPE: u32 = 0xC242;
}
