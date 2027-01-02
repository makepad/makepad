//! BAR0 byte offsets and little-endian host DMA structures.
#![forbid(unsafe_code)]

use core::mem::size_of;
use makepad_os_core::drv::DmaMem;

pub const PCI_VID_DID: u32 = 0x00;
pub const EXPECTED_VID_DID: u32 = (crate::PCI_DEV_BCM57762 as u32) << 16 | crate::PCI_VENDOR_BROADCOM as u32;
pub const MISC_HOST_CTRL: u32 = 0x68;
pub const MEM_WIN_BASE_ADDR: u32 = 0x7c;
pub const MASK_PCI_INT: u32 = 1 << 1;
pub const HOST_CTRL: u32 = (1 << 9) | (1 << 7) | (1 << 5) | (1 << 4) | (1 << 3); // tagged status, indirect, clock, PCI state, word swap
/// `MISC_HOST_CTRL` with the chip's interrupt let through or masked. The register is also at the
/// same offset of the function's PCI configuration space.
pub const fn host_ctrl(interrupts: bool) -> u32 {
    if interrupts { HOST_CTRL } else { HOST_CTRL | MASK_PCI_INT }
}
pub const MAILBOX_INTERRUPT_0: u32 = 0x204;
pub const MAILBOX_RCV_STD_PROD_IDX: u32 = 0x26c;
pub const MAILBOX_RCVRET_CON_IDX_0: u32 = 0x284;
pub const MAILBOX_SNDHOST_PROD_IDX_0: u32 = 0x304;

pub const MAC_MODE: u32 = 0x400;
pub const MAC_HALF_DUPLEX: u32 = 1 << 1;
pub const MAC_PORT_MII: u32 = 1 << 2;
pub const MAC_PORT_GMII: u32 = 2 << 2;
pub const MAC_PORT_MASK: u32 = 3 << 2;
pub const MAC_DMA: u32 = (1 << 23) | (1 << 22) | (1 << 21);
pub const MAC_ADDR_0_HIGH: u32 = 0x410;
pub const MAC_ADDR_0_LOW: u32 = 0x414;
pub const MAC_TX_BACKOFF_SEED: u32 = 0x438;
pub const MAC_RX_MTU_SIZE: u32 = 0x43c;
pub const MAC_MI_COM: u32 = 0x44c;
pub const MAC_MI_MODE: u32 = 0x454;
pub const MI_BUSY: u32 = 1 << 29;
pub const MI_READ_FAILED: u32 = 1 << 28;
pub const MI_READ: u32 = 2 << 26;
pub const MI_WRITE: u32 = 1 << 26;
pub const MAC_TX_MODE: u32 = 0x45c;
pub const MAC_TX_MODE_MBUF_LOCKUP_FIX: u32 = 1 << 8;
pub const MAC_TX_LENGTHS: u32 = 0x464;
pub const MAC_RX_MODE: u32 = 0x468;
pub const MAC_HASH_REG_0: u32 = 0x470;
pub const MAC_RCV_RULE_0: u32 = 0x480;
pub const MAC_RCV_RULE_CFG: u32 = 0x500;
pub const RCV_RULE_CFG_DEFAULT_CLASS: u32 = 1 << 3;
pub const MAC_LOW_WMARK_MAX_RX_FRAME: u32 = 0x504;
pub const MAC_RSS_INDIR_0: u32 = 0x630;

pub const ENABLE: u32 = 2;
pub const SNDDATAI: u32 = 0x0c00;
pub const SNDDATAC: u32 = 0x1000;
pub const SNDBDS: u32 = 0x1400;
pub const SNDBDI: u32 = 0x1800;
pub const SNDBDC: u32 = 0x1c00;
pub const RCVLPC: u32 = 0x2000;
pub const RCVLPC_CONFIG: u32 = 0x2010;
pub const RCVLPC_CONFIG_1LIST: u32 = 0x0181;
pub const RCVDATAI: u32 = 0x2400;
// BCM57765+ producer RCBs. The standard length word holds the entry count in
// bits 31:16 and the maximum wire frame size (including FCS) in bits 15:2.
pub const JUMBO_RCB: u32 = 0x2440;
pub const STD_RCB: u32 = 0x2450;
pub const STD_RCB_LENGTH: u32 = ((crate::RING_LEN as u32) << 16) | (crate::RX_MAX_FRAME << 2);
pub const RCVDATAC: u32 = 0x2800;
pub const RCVBDI: u32 = 0x2c00;
pub const RCVBDI_STD_THRESH: u32 = 0x2c18;
pub const RCVBDI_JUMBO_THRESH: u32 = 0x2c1c;
pub const RCVBDI_STD_REPLENISH_LWM: u32 = 0x2d00;
pub const RCVBDI_JUMBO_REPLENISH_LWM: u32 = 0x2d04;
pub const RCVBDC: u32 = 0x3000;
pub const BD_ENGINES: [u32; 10] = [RCVBDC, RCVLPC, RCVDATAC, SNDBDC, SNDBDS, SNDDATAC, SNDDATAI, SNDBDI, RCVBDI, RCVDATAI];

pub const HOSTCC_MODE: u32 = 0x3c00;
pub const HOSTCC_MODE_32BYTE: u32 = 1 << 8;
pub const HOSTCC_RX_TICKS: u32 = 0x3c08;
pub const HOSTCC_TX_TICKS: u32 = 0x3c0c;
pub const HOSTCC_RX_MAX: u32 = 0x3c10;
pub const HOSTCC_TX_MAX: u32 = 0x3c14;
pub const HOSTCC_RX_MAX_INT: u32 = 0x3c20;
pub const HOSTCC_TX_MAX_INT: u32 = 0x3c24;
pub const HOSTCC_STATUS_ADDR: u32 = 0x3c38;
pub const MEMARB_MODE: u32 = 0x4000;
pub const BUFMGR_MODE: u32 = 0x4400;
pub const BUFMGR_MBUF_LOW_WATER: u32 = 0x4410;
pub const BUFMGR_DMA_LOW_WATER: u32 = 0x4414;
pub const BUFMGR_HIGH_WATER: u32 = 0x4418;
pub const RDMAC_MODE: u32 = 0x4800;
pub const RDMAC_MODE_FIFO_SIZE_128: u32 = 1 << 17;
pub const RDMAC_MODE_VALUE: u32 = 0x03fe;
pub const RDMAC_LSO_CRPTEN_CTRL: u32 = 0x4900;
pub const RDMAC_LSO_CRPTEN_CTRL_FIFO_FIX: u32 = 1 << 2;
pub const WDMAC_MODE: u32 = 0x4c00;
pub const FTQ_RESET: u32 = 0x5c00;
pub const MSGINT_MODE: u32 = 0x6000;
pub const GRC_MODE: u32 = 0x6800;
pub const GRC_MODE_VALUE: u32 = (1 << 2) | (1 << 4) | (1 << 5) | (1 << 16) | (1 << 17) | (1 << 20) | (1 << 23);
pub const GRC_MISC_CFG: u32 = 0x6804;
pub const CORECLK_RESET: u32 = 1;
pub const GRC_TIMER_PRESCALER_MASK: u32 = 0xfe;
pub const GRC_TIMER_PRESCALER_66MHZ: u32 = 65 << 1;
pub const GPHY_KEEP_POWER_DURING_RESET: u32 = 1 << 26;
pub const DISABLE_GRC_RESET_ON_PCIE: u32 = 1 << 29;
pub const GRC_FASTBOOT_PC: u32 = 0x6894;
pub const NVRAM_CMD: u32 = 0x7000;
pub const NVRAM_ADDR: u32 = 0x700c;
pub const NVRAM_READ_DATA: u32 = 0x7010;
pub const NVRAM_SWARB: u32 = 0x7020;
pub const NVRAM_ACCESS: u32 = 0x7024;
pub const REQ_SET1: u32 = 1 << 1;
pub const REQ_CLR1: u32 = 1 << 5;
pub const GNT1: u32 = 1 << 9;
pub const NVRAM_DONE: u32 = 1 << 3;
pub const NVRAM_READ_WORD: u32 = (1 << 4) | (1 << 7) | (1 << 8); // DOIT | FIRST | LAST
pub const SRAM_TX_RCB: u32 = 0x8100;
pub const SRAM_RX_RET_RCB: u32 = 0x8200;
pub const SRAM_BOOTCODE: u32 = 0x8b50;
pub const T3_MAGIC_NUMBER: u32 = 0x4b65_7654;
pub const RCB_DISABLED: u32 = 1 << 1;
pub const TXD_FLAG_END: u32 = 1 << 2;
pub const RXD_FLAG_END: u32 = 1 << 2;
pub const RXD_FLAG_ERROR: u32 = 1 << 10;
pub const RXD_ERR_MASK: u32 = 0x01ef_0000;
pub const STATUS_UPDATED: u32 = 1;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TxBd {
    pub addr_hi: u32,
    pub addr_lo: u32,
    pub len_flags: u32,
    pub vlan_tag: u32,
}

impl TxBd {
    pub(crate) fn put(&self, ring: &impl DmaMem, index: u16) {
        let off = usize::from(index) * size_of::<Self>();
        let words = [self.addr_hi, self.addr_lo, self.len_flags, self.vlan_tag];
        ring.write(off, words.map(u32::to_le_bytes).as_flattened());
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RxBd {
    pub addr_hi: u32,
    pub addr_lo: u32,
    pub idx_len: u32,
    pub type_flags: u32,
    pub ip_tcp_csum: u32,
    pub err_vlan: u32,
    pub reserved: u32,
    pub opaque: u32,
}

impl RxBd {
    pub(crate) fn put(&self, ring: &impl DmaMem, index: u16) {
        let off = usize::from(index) * size_of::<Self>();
        let words = [
            self.addr_hi,
            self.addr_lo,
            self.idx_len,
            self.type_flags,
            self.ip_tcp_csum,
            self.err_vlan,
            self.reserved,
            self.opaque,
        ];
        ring.write(off, words.map(u32::to_le_bytes).as_flattened());
    }

    pub(crate) fn get(ring: &impl DmaMem, index: u16) -> Self {
        let off = usize::from(index) * size_of::<Self>();
        // The device has published this return. Synchronize its cache line only once.
        let mut words = [[0; 4]; 8];
        ring.read(off, words.as_flattened_mut());
        let [addr_hi, addr_lo, idx_len, type_flags, ip_tcp_csum, err_vlan, reserved, opaque] =
            words.map(u32::from_le_bytes);
        Self { addr_hi, addr_lo, idx_len, type_flags, ip_tcp_csum, err_vlan, reserved, opaque }
    }
}

/// DMA layout of the host coalescer's 32-byte status block.
#[repr(C)]
pub struct StatusBlock {
    words: [u32; 8],
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StatusSnapshot {
    pub status: u32,
    pub tag: u8,
    pub rx_std_cons: u16,
    pub tx_cons: u16,
    pub rx_ret_prod: u16,
}

impl StatusBlock {
    pub fn snapshot(mem: &impl DmaMem) -> StatusSnapshot {
        // Sample the generation before the indices, so a newer DMA update can
        // still raise an interrupt when the caller acknowledges the sampled tag.
        let tag = mem.r32(4) as u8;
        core::sync::atomic::fence(core::sync::atomic::Ordering::Acquire);
        let status = mem.r32(0);
        let rx_std_cons = (mem.r32(8) >> 16) as u16;
        let queues = mem.r32(0x10);
        StatusSnapshot { status, tag, rx_std_cons, tx_cons: (queues >> 16) as u16, rx_ret_prod: queues as u16 }
    }
}

const _: () = assert!(size_of::<TxBd>() == 16 && size_of::<RxBd>() == 32 && size_of::<StatusBlock>() == 32);
