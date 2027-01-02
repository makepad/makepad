//! The Intel Wi-Fi register map the driver touches, the PCI ids it drives and the firmware file
//! each one loads.
//!
//! Names and values are Intel's, for the 22000 (Gen2), AX210 (Gen3) and Bz families, used under
//! the BSD-3-Clause option of Intel's driver (`THIRD_PARTY_NOTICES.md` at the repo root).
//!
//! CSR registers sit in BAR0 and are reached directly; periphery (PRPH) registers are reached
//! through the `HBUS_TARG_PRPH_*` window and only while the MAC is awake (`CSR_GP_CNTRL` access
//! request granted).
#![forbid(unsafe_code)]

// --- CSR block (BAR0) ----------------------------------------------------------------------------

pub const CSR_HW_IF_CONFIG_REG: u32 = 0x000;
/// Gen3: the same register, read as the context-info boot control.
pub const CSR_CTXT_INFO_BOOT_CTRL: u32 = 0x000;
pub const CSR_INT_COALESCING: u32 = 0x004;
pub const CSR_INT: u32 = 0x008;
pub const CSR_INT_MASK: u32 = 0x00C;
pub const CSR_FH_INT_STATUS: u32 = 0x010;
pub const CSR_RESET: u32 = 0x020;
pub const CSR_GP_CNTRL: u32 = 0x024;
pub const CSR_HW_REV: u32 = 0x028;
/// Gen2: the bus address of the context info (64 bits, low word first).
pub const CSR_CTXT_INFO_BA: u32 = 0x040;
pub const CSR_HW_RF_ID: u32 = 0x09C;
/// Gen3: the bus address of the context info, the image loader (IML) and its size.
pub const CSR_CTXT_INFO_ADDR: u32 = 0x118;
pub const CSR_IML_DATA_ADDR: u32 = 0x120;
pub const CSR_IML_SIZE_ADDR: u32 = 0x128;
pub const CSR_IML_RESP_ADDR: u32 = 0x12C;

pub const CSR_RESET_REG_FLAG_SW_RESET: u32 = 1 << 7;
pub const CSR_RESET_REG_FLAG_MASTER_DISABLED: u32 = 1 << 8;
pub const CSR_RESET_REG_FLAG_STOP_MASTER: u32 = 1 << 9;

pub const CSR_GP_CNTRL_REG_FLAG_MAC_CLOCK_READY: u32 = 1 << 0;
pub const CSR_GP_CNTRL_REG_FLAG_INIT_DONE: u32 = 1 << 2;
pub const CSR_GP_CNTRL_REG_FLAG_MAC_ACCESS_REQ: u32 = 1 << 3;
pub const CSR_GP_CNTRL_REG_FLAG_GOING_TO_SLEEP: u32 = 1 << 4;
/// Bz: "MAC init" replaces `INIT_DONE`, "ROM start" replaces the context-info boot bit.
pub const CSR_GP_CNTRL_REG_FLAG_MAC_INIT: u32 = 1 << 6;
pub const CSR_GP_CNTRL_REG_FLAG_ROM_START: u32 = 1 << 7;
/// Bz: the MAC access request moved here.
pub const CSR_GP_CNTRL_REG_FLAG_BZ_MAC_ACCESS_REQ: u32 = 1 << 21;
pub const CSR_GP_CNTRL_REG_FLAG_HW_RF_KILL_SW: u32 = 1 << 27;

/// Gen3 (`CSR_CTXT_INFO_BOOT_CTRL`): start the firmware self-load from the context info.
pub const CSR_AUTO_FUNC_BOOT_ENA: u32 = 1 << 1;

pub const CSR_INT_BIT_ALIVE: u32 = 1 << 0;
pub const CSR_INT_BIT_RF_KILL: u32 = 1 << 7;
pub const CSR_INT_BIT_SW_ERR: u32 = 1 << 25;
pub const CSR_INT_BIT_FH_TX: u32 = 1 << 27;
pub const CSR_INT_BIT_HW_ERR: u32 = 1 << 29;
pub const CSR_INT_BIT_FH_RX: u32 = 1 << 31;

// --- HBUS window: periphery registers and queue doorbells ----------------------------------------

pub const HBUS_TARG_PRPH_WADDR: u32 = 0x444;
pub const HBUS_TARG_PRPH_RADDR: u32 = 0x448;
pub const HBUS_TARG_PRPH_WDAT: u32 = 0x44C;
pub const HBUS_TARG_PRPH_RDAT: u32 = 0x450;
/// TX doorbell: `index | queue << 16`. From AX210 also the RX doorbell, queue `512 + q`.
pub const HBUS_TARG_WRPTR: u32 = 0x460;
/// The RX queue number field of `HBUS_TARG_WRPTR` (AX210 and later).
pub const fn hbus_targ_wrptr_rx_q(q: u32) -> u32 {
    (q + 512) << 16
}

/// 22000 multi-queue RX: the free-buffer ring's write index of queue `q`.
pub const fn rfh_q_frbdcb_widx_trg(q: u32) -> u32 {
    0x1C80 + q * 4
}

/// A PRPH address as the window takes it: the low address bits and the 4-byte access size.
pub const fn prph_window_addr(addr: u32, family: IwlFamily) -> u32 {
    let mask = match family {
        IwlFamily::Gen2 | IwlFamily::Gen3 => 0x000F_FFFF,
        IwlFamily::Bz => 0x00FF_FFFF,
    };
    (addr & mask) | 3 << 24
}

// --- periphery registers -------------------------------------------------------------------------

/// Gen2: writing 1 starts the firmware self-load from the context info.
pub const UREG_CPU_INIT_RUN: u32 = 0x00A0_5C44;
/// The factory MAC address, as two byte-swapped words (see [`mac_from_wfmp`]).
pub const WFMP_MAC_ADDR_0: u32 = 0x00A0_3080;
pub const WFMP_MAC_ADDR_1: u32 = 0x00A0_3084;

/// The MAC address out of `WFMP_MAC_ADDR_0/1`: bytes 3..0 of the first word, then bytes 1..0 of
/// the second.
pub const fn mac_from_wfmp(addr0: u32, addr1: u32) -> [u8; 6] {
    let a = addr0.to_le_bytes();
    let b = addr1.to_le_bytes();
    [a[3], a[2], a[1], a[0], b[1], b[0]]
}

// --- firmware commands and notifications ---------------------------------------------------------

pub const LEGACY_GROUP: u8 = 0x0;
pub const UCODE_ALIVE_NTFY: u8 = 0x01;
pub const TX_CMD: u8 = 0x1C;
/// Allocates a TX queue in the scheduler (`iwl_tx_queue_cfg_cmd`).
pub const SCD_QUEUE_CFG: u8 = 0x1D;
pub const REPLY_RX_MPDU_CMD: u8 = 0xC1;
/// The ALIVE notification's `status` when the firmware came up.
pub const IWL_ALIVE_STATUS_OK: u16 = 0xCAFE;

/// `iwl_cmd_header.sequence`: queue and ring index of the command a packet answers.
pub const fn queue_to_seq(q: u16) -> u16 {
    (q & 0x1F) << 8
}
pub const fn seq_to_queue(seq: u16) -> u16 {
    (seq >> 8) & 0x1F
}
pub const fn seq_to_index(seq: u16) -> u16 {
    seq & 0xFF
}
/// Set in a packet the firmware sent on its own (not an answer to a command).
pub const SEQ_RX_FRAME: u16 = 0x8000;

/// RX buffers: one packet's `len_n_flags` low bits, the alignment between packets of one buffer
/// and the marker after the last one.
pub const FH_RSCSR_FRAME_SIZE_MSK: u32 = 0x3FFF;
pub const FH_RSCSR_FRAME_ALIGN: usize = 0x40;
pub const FH_RSCSR_FRAME_INVALID: u32 = 0x5555_0000;

// --- devices -------------------------------------------------------------------------------------

/// Transport generation: the boot handshake, the RX descriptor format and the PRPH window width.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IwlFamily {
    /// 22000: AX200, AX201. Context info v1 kicked through `UREG_CPU_INIT_RUN`.
    Gen2,
    /// AX210, AX211. Context info gen3 + PRPH scratch, booted with `CSR_AUTO_FUNC_BOOT_ENA`.
    Gen3,
    /// BE200 (Wi-Fi 7). As Gen3, with the Bz `CSR_GP_CNTRL` bits and compact RX completions.
    Bz,
}

/// One Intel Wi-Fi part this driver binds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IwlPciId {
    pub device: u16,
    pub name: &'static str,
    pub family: IwlFamily,
    /// The firmware file's stem in makepad-store's `/firmware/`, without `-<api>.ucode`.
    pub fw_stem: &'static str,
    /// Firmware API versions this driver speaks, newest first when loading.
    pub api_max: u16,
    pub api_min: u16,
}

pub const PCI_VENDOR_INTEL: u16 = 0x8086;
pub const PCI_CLASS_NETWORK: u8 = 0x02;
pub const PCI_SUBCLASS_NETWORK_OTHER: u8 = 0x80;

const fn id(device: u16, name: &'static str, family: IwlFamily, fw_stem: &'static str, api_max: u16, api_min: u16) -> IwlPciId {
    IwlPciId { device, name, family, fw_stem, api_max, api_min }
}

/// The devices bound. The integrated (CNVi) AX201 and AX211 pair with a companion RF; the table
/// names the RF they ship with.
pub const IWL_PCI_IDS: [IwlPciId; 13] = [
    id(0x2723, "Wi-Fi 6 AX200", IwlFamily::Gen2, "iwlwifi-cc-a0", 77, 50),
    id(0x02F0, "Wi-Fi 6 AX201", IwlFamily::Gen2, "iwlwifi-QuZ-a0-hr-b0", 77, 50),
    id(0x06F0, "Wi-Fi 6 AX201", IwlFamily::Gen2, "iwlwifi-QuZ-a0-hr-b0", 77, 50),
    id(0x34F0, "Wi-Fi 6 AX201", IwlFamily::Gen2, "iwlwifi-Qu-b0-hr-b0", 77, 50),
    id(0x43F0, "Wi-Fi 6 AX201", IwlFamily::Gen2, "iwlwifi-QuZ-a0-hr-b0", 77, 50),
    id(0xA0F0, "Wi-Fi 6 AX201", IwlFamily::Gen2, "iwlwifi-QuZ-a0-hr-b0", 77, 50),
    id(0x2725, "Wi-Fi 6E AX210", IwlFamily::Gen3, "iwlwifi-ty-a0-gf-a0", 89, 59),
    id(0x51F0, "Wi-Fi 6E AX211", IwlFamily::Gen3, "iwlwifi-so-a0-gf-a0", 89, 64),
    id(0x51F1, "Wi-Fi 6E AX211", IwlFamily::Gen3, "iwlwifi-so-a0-gf-a0", 89, 64),
    id(0x54F0, "Wi-Fi 6E AX211", IwlFamily::Gen3, "iwlwifi-so-a0-gf-a0", 89, 64),
    id(0x7A70, "Wi-Fi 6E AX211", IwlFamily::Gen3, "iwlwifi-so-a0-gf-a0", 89, 64),
    id(0x7AF0, "Wi-Fi 6E AX211", IwlFamily::Gen3, "iwlwifi-so-a0-gf-a0", 89, 64),
    id(0x272B, "Wi-Fi 7 BE200", IwlFamily::Bz, "iwlwifi-gl-c0-fm-c0", 92, 83),
];

/// The table entry of an Intel device, `None` for any other.
pub fn match_pci(vendor: u16, device: u16) -> Option<&'static IwlPciId> {
    if vendor != PCI_VENDOR_INTEL {
        return None;
    }
    IWL_PCI_IDS.iter().find(|d| d.device == device)
}

impl IwlFamily {
    /// The `CSR_GP_CNTRL` bit that asks the MAC to stay awake for register access.
    pub const fn mac_access_req(self) -> u32 {
        match self {
            IwlFamily::Bz => CSR_GP_CNTRL_REG_FLAG_BZ_MAC_ACCESS_REQ,
            _ => CSR_GP_CNTRL_REG_FLAG_MAC_ACCESS_REQ,
        }
    }

    /// The `CSR_GP_CNTRL` bit that ends the power-on init (APM).
    pub const fn init_done(self) -> u32 {
        match self {
            IwlFamily::Bz => CSR_GP_CNTRL_REG_FLAG_MAC_INIT,
            _ => CSR_GP_CNTRL_REG_FLAG_INIT_DONE,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iwl_pci_table_mac_flip_and_prph_window() {
        let ax210 = match_pci(0x8086, 0x2725).expect("AX210 is bound");
        assert_eq!((ax210.family, ax210.fw_stem), (IwlFamily::Gen3, "iwlwifi-ty-a0-gf-a0"));
        assert_eq!(match_pci(0x8086, 0x272B).map(|d| d.family), Some(IwlFamily::Bz), "BE200 is a Bz part");
        assert_eq!(match_pci(0x8086, 0x2723).map(|d| d.family), Some(IwlFamily::Gen2), "AX200 is a 22000 part");
        assert!(match_pci(0x10EC, 0x2725).is_none(), "another vendor's device id is not ours");
        assert!(match_pci(0x8086, 0x1234).is_none(), "an unknown Intel device is left alone");
        for d in IWL_PCI_IDS {
            assert!(d.api_max >= d.api_min, "{}: API range", d.name);
            assert!(d.fw_stem.starts_with("iwlwifi-"), "{}: firmware stem", d.name);
        }
        // 00:11:22:33:44:55 as the OTP words hold it
        assert_eq!(mac_from_wfmp(0x0011_2233, 0x0000_4455), [0x00, 0x11, 0x22, 0x33, 0x44, 0x55]);
        assert_eq!(prph_window_addr(UREG_CPU_INIT_RUN, IwlFamily::Gen2), 0x0300_5C44, "22000 and AX210: 20 address bits");
        assert_eq!(prph_window_addr(UREG_CPU_INIT_RUN, IwlFamily::Bz), 0x03A0_5C44, "Bz: 24 address bits");
        assert_eq!((hbus_targ_wrptr_rx_q(0), rfh_q_frbdcb_widx_trg(1)), (512 << 16, 0x1C84));
        assert_eq!((queue_to_seq(10) | 7, seq_to_queue(0x0A07), seq_to_index(0x0A07)), (0x0A07, 10, 7));
    }
}
