//! Register map of the Apple Silicon PCIe root complex: the per-port blocks (clocks, PERST#,
//! LTSSM, link status, MSI capture, the RID-to-SID mapper) and the root-complex core block.

pub const PCI_VENDOR_APPLE: u16 = 0x106B;
pub const PCI_DEV_APCIE_BRIDGE: u16 = 0x100C;
pub const PCI_DEV_PCIEC_BRIDGE: u16 = 0x1017;
pub const PCI_VENDOR_ASMEDIA: u16 = 0x1B21;
pub const PCI_DEV_ASM3142: u16 = 0x2142;

/// Class code of a USB xHCI controller: serial bus, USB, xHCI programming interface.
pub const PCI_CLASS_SERIAL: u8 = 0x0C;
pub const PCI_SUBCLASS_USB: u8 = 0x03;
pub const PCI_PROG_IF_XHCI: u8 = 0x30;

/// Reserved PCIe 32-bit bus address for Apple RC MSI termination (16 KiB-aligned guard band
/// `0xFFFF_C000..0x1_0000_0000` excluded from `IovaPool`).
pub const MSI_DOORBELL_BUS_ADDR: u64 = 0xFFFF_F000;
pub const MSI_GUARD_START: u64 = 0xFFFF_C000;
pub const MSI_GUARD_END: u64 = 0x1_0000_0000;
/// The first IOVA handed out: the 64 KiB below it stay unmapped so a null bus address faults.
pub const IOVA_NULL_GUARD_END: u64 = 0x1_0000;
pub const MAX_PORTS: usize = 8;
pub const MAX_MSI_VECTORS: usize = 32;

/// BARs get at least a 16 KiB page of their own; bridge windows are 1 MiB grained.
pub const BAR_MIN_ALIGN: u64 = 16 * 1024;
pub const BRIDGE_WINDOW_ALIGN: u64 = 1 << 20;

/// Per-port MMIO registers (`port0..portN` reg windows).
pub mod port {
    pub const LTSSMCTL: u32 = 0x0080;
    pub const LTSSMCTL_START: u32 = 1 << 0;

    pub const INTSTAT: u32 = 0x0100;
    pub const INTMSK: u32 = 0x0104;
    pub const INTMSKSET: u32 = 0x0108;
    pub const INTMSKCLR: u32 = 0x010C;
    pub const INT_CPL_ABORT: u32 = 1 << 2;
    pub const INT_MSI_ERR: u32 = 1 << 5;
    pub const INT_LINK_UP: u32 = 1 << 12;
    pub const INT_LINK_DOWN: u32 = 1 << 14;
    pub const INT_REQADDR_GT32: u32 = 1 << 27;

    pub const MSICFG: u32 = 0x0124;
    pub const MSICFG_EN: u32 = 1 << 0;
    pub const MSICFG_L2MSINUM_SHIFT: u32 = 4; // log2(vector_count), 5 => 32 vectors
    pub const MSIBASE: u32 = 0x0128;
    pub const MSIADDR: u32 = 0x0168; // 32-bit MSI doorbell bus address

    pub const LINKSTS: u32 = 0x0208;
    pub const LINKSTS_UP: u32 = 1 << 0;
    pub const LINKSTS_BUSY: u32 = 1 << 2;

    pub const APPCLK: u32 = 0x0800;
    pub const APPCLK_EN: u32 = 1 << 0;
    pub const APPCLK_CGDIS: u32 = 1 << 1;

    pub const STATUS: u32 = 0x0804;
    pub const STATUS_READY: u32 = 1 << 0;

    pub const REFCLK: u32 = 0x0810;
    pub const REFCLK_EN: u32 = 1 << 0;
    pub const REFCLK_CGDIS: u32 = 1 << 1;

    pub const PERST: u32 = 0x0814;
    pub const PERST_OFF: u32 = 1 << 0; // 0 = asserted (in reset), 1 = deasserted (running)

    /// RID-to-SID mapper table: 64 entries (`0x0828..0x0928`) on M1..M5.
    pub const RID2SID_BASE: u32 = 0x0828;
    pub const RID2SID_MAX_ENTRIES: usize = 64;
    pub const RID2SID_VALID: u32 = 1 << 31;
    pub const RID2SID_SID_SHIFT: u32 = 16;
    pub const RID2SID_RID_MASK: u32 = 0xFFFF;

    pub const fn rid2sid_reg(slot: usize) -> u32 {
        RID2SID_BASE + (slot as u32) * 4
    }
    pub const fn rid2sid_entry(rid: u16, sid: u16) -> u32 {
        RID2SID_VALID | ((sid as u32 & 0xFF) << RID2SID_SID_SHIFT) | (rid as u32)
    }
}

/// Root-complex core registers (`rc` reg window).
pub mod core_rc {
    pub const PHYIF_CTL: u32 = 0x0024;
    pub const PHYIF_STAT: u32 = 0x0028;
    pub const PHYIF_STAT_REFCLK: u32 = 1 << 4;
    pub const CTL: u32 = 0x0050;
    pub const CTL_RUN: u32 = 1 << 0;
    pub const STAT: u32 = 0x0058;
    pub const STAT_READY: u32 = 1 << 0;
    pub const FABRIC_STAT: u32 = 0x4000;
}

/// PCI Express capability: the Device/Port Type field of its capabilities register.
pub mod pcie_cap {
    pub const FLAGS: u16 = 0x02;
    pub const PORT_TYPE_SHIFT: u16 = 4;
    pub const PORT_TYPE_MASK: u16 = 0xF;
    pub const TYPE_ROOT_PORT: u16 = 0x4;
    pub const TYPE_UPSTREAM: u16 = 0x5;
    pub const TYPE_DOWNSTREAM: u16 = 0x6;
}
