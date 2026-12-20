//! Intel PCIe Ethernet NIC register offsets, bitfields, descriptor byte-packing helpers,
//! and shared safe MMIO/DMA helpers for `igc` (I225/I226) and `e1000e` (82574L / PCH).
//!
//! All descriptor encoding and decoding operates on fixed-size little-endian byte arrays
//! with zero `unsafe` casts.

use crate::{BUF_BYTES, RING_LEN};
use core::sync::atomic::{fence, Ordering};
use makepad_os_core::drv::{Clock, DmaAlloc, DmaMem, Mmio};
use makepad_os_core::hal::HalError;

/// Descriptor size in bytes for both `igc` advanced descriptors and `e1000e` legacy descriptors.
pub const DESC_LEN: usize = 16;
/// Byte size of one descriptor ring (`256 * 16 = 4096`, 128-byte and 4 KiB aligned).
pub const RING_BYTES: usize = RING_LEN * DESC_LEN;
/// Byte size of one contiguous DMA packet buffer pool (`256 * 2048 = 512 KiB`).
pub const BUFS_BYTES: usize = RING_LEN * BUF_BYTES;

const _: () = {
    assert!(RING_LEN == 256);
    assert!(RING_BYTES == 4096 && RING_BYTES % 128 == 0);
    assert!(BUF_BYTES == 2048 && crate::MAX_FRAME <= BUF_BYTES);
    assert!(65536 % RING_LEN == 0);
};

// -------------------------------------------------------------------------------------------------
// Shared core BAR0 register offsets & bitfields (Intel 1GbE e1000e and 2.5GbE igc)
// -------------------------------------------------------------------------------------------------

/// Device Control register.
pub const CTRL: u32 = 0x0000;
/// Full Duplex.
pub const CTRL_FD: u32 = 1 << 0;
/// Set Link Up.
pub const CTRL_SLU: u32 = 1 << 6;
/// Device Reset (self-clearing).
pub const CTRL_RST: u32 = 1 << 26;
/// PHY Reset.
pub const CTRL_PHY_RST: u32 = 1 << 31;

/// Device Status register (read-only).
pub const STATUS: u32 = 0x0008;
/// Full Duplex indication.
pub const STATUS_FD: u32 = 1 << 0;
/// Link Up indication.
pub const STATUS_LU: u32 = 1 << 1;
/// Link speed field shift (`[7:6]`: 0 = 10M, 1 = 100M, 2/3 = 1000M or 2500M on igc).
pub const STATUS_SPEED_SHIFT: u32 = 6;
pub const STATUS_SPEED_MASK: u32 = 0b11;
/// I225/I226 2.5 Gb/s speed indication bit (Intel I225/I226 §8.2.2).
pub const IGC_STATUS_SPEED_2500: u32 = 1 << 10;

/// EEPROM/Flash Control register (`e1000e`).
pub const EECD: u32 = 0x0010;
/// EEPROM Read register (`e1000e` 82574L).
pub const EERD_E1000E: u32 = 0x0014;
/// EEPROM Read register (`igc` I225/I226).
pub const EERD_IGC: u32 = 0x12014;
pub const EERD_START: u32 = 1 << 0;
pub const EERD_DONE: u32 = 1 << 1;
pub const EERD_ADDR_SHIFT: u32 = 2;
pub const EERD_DATA_SHIFT: u32 = 16;

/// Extended Device Control register.
pub const CTRL_EXT: u32 = 0x0018;
/// No Snoop Disable (keep clear for coherent DMA on x86_64).
pub const CTRL_EXT_NS_DIS: u32 = 1 << 1;
/// Interrupt Acknowledge Auto-Mask Enable (`e1000e` 82574L — must remain 0 under kernel IRQ shim).
pub const CTRL_EXT_IAME: u32 = 1 << 27;
/// Driver Loaded indication to firmware / ME.
pub const CTRL_EXT_DRV_LOAD: u32 = 1 << 28;

/// MDI Control register (PHY MDIO access).
pub const MDIC: u32 = 0x0020;

/// Receive Control register.
pub const RCTL: u32 = 0x0100;
pub const RCTL_EN: u32 = 1 << 1;
pub const RCTL_BAM: u32 = 1 << 15;
pub const RCTL_BSIZE_2048: u32 = 0;
pub const RCTL_SECRC: u32 = 1 << 26;

/// Transmit Control register.
pub const TCTL: u32 = 0x0400;
pub const TCTL_EN: u32 = 1 << 1;
pub const TCTL_PSP: u32 = 1 << 3;
pub const TCTL_CT_DEFAULT: u32 = 0x0F << 4;
pub const TCTL_COLD_FD: u32 = 0x3F << 12;

/// Transmit Inter-Packet Gap register (`e1000e`).
pub const TIPG: u32 = 0x0410;
pub const TIPG_DEFAULT: u32 = 10 | (8 << 10) | (6 << 20);

/// Extended Configuration Control (PCH software/firmware semaphore `SWFLAG`).
pub const EXTCNF_CTRL: u32 = 0x0F00;
pub const EXTCNF_CTRL_SWFLAG: u32 = 1 << 5;

/// Multicast Table Array (128 x 32-bit entries).
pub const MTA: u32 = 0x5200;
pub const MTA_ENTRIES: u32 = 128;

/// Receive Address Low / High (slot 0 = primary station MAC address).
pub const RAL0: u32 = 0x5400;
pub const RAH0: u32 = 0x5404;
/// Address Valid bit in `RAH0`.
pub const RAH_AV: u32 = 1 << 31;

/// Software Semaphore register (82574L & I225/I226).
pub const SWSM: u32 = 0x5B50;
pub const SWSM_SMBI: u32 = 1 << 0;
pub const SWSM_SWESMBI: u32 = 1 << 1;

/// Firmware Semaphore register.
pub const FWSM: u32 = 0x5B54;

/// Software-Firmware Synchronization register (`igc`).
pub const SW_FW_SYNC: u32 = 0x5B5C;
pub const SW_PHY_SM: u32 = 1 << 1;
pub const SW_MAC_CSR_SM: u32 = 1 << 3;

// -------------------------------------------------------------------------------------------------
// Intel `igc` (I225 / I226) specific registers & bitfields
// -------------------------------------------------------------------------------------------------

pub mod igc_reg {
    pub const ICR: u32 = 0x1500;
    pub const IMS: u32 = 0x1508;
    pub const IMC: u32 = 0x150C;
    pub const IAM: u32 = 0x1510;
    pub const GPIE: u32 = 0x1514;
    pub const EIMS: u32 = 0x1524;
    pub const EIMC: u32 = 0x1528;
    pub const EIAC: u32 = 0x152C;
    pub const EICR: u32 = 0x1580;
    /// Vector 0, Intel Ethernet Controller I210 §8.8.14 register layout.
    pub const EITR0: u32 = 0x1680;
    /// Interval in microseconds in bits 14:2. Leave low-latency override off.
    pub const EITR_DEFAULT: u32 = 64 << 2;
    pub const IVAR0: u32 = 0x1700;
    pub const IVAR_MISC: u32 = 0x1740;

    pub const GPIE_MSIX_MODE: u32 = 1 << 4;
    pub const GPIE_EIAME: u32 = 1 << 30;
    pub const GPIE_PBA: u32 = 1 << 31;

    /// RX0 always uses vector 0. TX0 joins it only when the ring nears full.
    pub const IVAR0_RX0_VEC0: u32 = 1 << 7;
    pub const IVAR0_Q0_VEC0: u32 = IVAR0_RX0_VEC0 | (1 << 15);
    /// Byte 1 = Other/LSC valid + vec 0 (`0x80`).
    pub const IVAR_MISC_OTHER_VEC0: u32 = 0x0000_8000;

    /// Queue 0 cause bit in `EICR`/`EIMS`/`EIMC`.
    pub const EICR_Q0: u32 = 1 << 0;
    /// Other/LSC summary bit in `EICR`/`EIMS`/`EIMC`.
    pub const EICR_OTHER: u32 = 1 << 31;
    pub const EIMS_ENABLE: u32 = EICR_Q0 | EICR_OTHER;
    /// Link Status Change bit in `ICR`/`IMS`.
    pub const IMS_LSC: u32 = 1 << 2;

    // Queue 0 RX registers
    pub const RDBAL0: u32 = 0xC000;
    pub const RDBAH0: u32 = 0xC004;
    pub const RDLEN0: u32 = 0xC008;
    pub const SRRCTL0: u32 = 0xC00C;
    pub const RDH0: u32 = 0xC010;
    pub const RDT0: u32 = 0xC018;
    pub const RXDCTL0: u32 = 0xC028;

    /// 2 KiB receive buffer size (`BSIZEPACKET` in 1 KiB units).
    pub const SRRCTL_BSIZE_2K: u32 = 2;
    /// Advanced descriptor, one buffer.
    pub const SRRCTL_DESCTYPE_ADV_ONEBUF: u32 = 1 << 25;
    pub const RXDCTL_ENABLE: u32 = 1 << 25;

    // Queue 0 TX registers
    pub const TDBAL0: u32 = 0xE000;
    pub const TDBAH0: u32 = 0xE004;
    pub const TDLEN0: u32 = 0xE008;
    pub const TDH0: u32 = 0xE010;
    pub const TDT0: u32 = 0xE018;
    pub const TXDCTL0: u32 = 0xE028;

    pub const TXDCTL_ENABLE: u32 = 1 << 25;
}

// -------------------------------------------------------------------------------------------------
// Intel `e1000e` (82574L + PCH I217/I218/I219) specific registers & bitfields
// -------------------------------------------------------------------------------------------------

pub mod e1000e_reg {
    pub const ICR: u32 = 0x00C0;
    pub const ITR: u32 = 0x00C4;
    pub const IMS: u32 = 0x00D0;
    pub const IMC: u32 = 0x00D8;
    // Discrete 82574L MSI-X registers — NEVER touch on PCH variants.
    pub const EIAC: u32 = 0x00DC;
    pub const IAM: u32 = 0x00E0;
    pub const IVAR: u32 = 0x00E4;
    pub const EITR0: u32 = 0x00E8;

    /// 64 µs moderation interval in 256 ns units.
    pub const ITR_DEFAULT: u32 = 250;

    /// 82574L `IVAR`: RXQ0 (vec 0, valid), TXQ0 (vec 0, valid), Other (vec 0, valid), INT_ON_ALL_WB.
    pub const IVAR_RXQ0_VAL: u32 = 1 << 3;
    pub const IVAR_TXQ0_VAL: u32 = 1 << 11;
    pub const IVAR_OTHER_VAL: u32 = 1 << 19;
    pub const IVAR_INT_ON_ALL_WB: u32 = 1 << 31;
    pub const IVAR_DISCRETE_VEC0: u32 =
        IVAR_RXQ0_VAL | IVAR_TXQ0_VAL | IVAR_OTHER_VAL | IVAR_INT_ON_ALL_WB;

    pub const ICR_TXDW: u32 = 1 << 0;
    pub const ICR_LSC: u32 = 1 << 2;
    pub const ICR_RXDMT0: u32 = 1 << 4;
    pub const ICR_RXO: u32 = 1 << 6;
    pub const ICR_RXT0: u32 = 1 << 7;
    pub const ICR_RXQ0: u32 = 1 << 20;
    pub const ICR_TXQ0: u32 = 1 << 22;
    pub const ICR_OTHER: u32 = 1 << 24;

    pub const IMS_PCH: u32 = ICR_LSC | ICR_RXDMT0 | ICR_RXO | ICR_RXT0;
    pub const IMS_DISCRETE: u32 = IMS_PCH | ICR_RXQ0 | ICR_OTHER;

    // RX queue 0
    pub const RDBAL: u32 = 0x2800;
    pub const RDBAH: u32 = 0x2804;
    pub const RDLEN: u32 = 0x2808;
    pub const RDH: u32 = 0x2810;
    pub const RDT: u32 = 0x2818;
    pub const RDTR: u32 = 0x2820;
    pub const RXDCTL: u32 = 0x2828;

    // TX queue 0
    pub const TDBAL: u32 = 0x3800;
    pub const TDBAH: u32 = 0x3804;
    pub const TDLEN: u32 = 0x3808;
    pub const TDH: u32 = 0x3810;
    pub const TDT: u32 = 0x3818;
    pub const TXDCTL: u32 = 0x3828;

    pub const XDCTL_GRAN: u32 = 1 << 24;
}

// -------------------------------------------------------------------------------------------------
// Descriptor bitfields & pure little-endian 16-byte packing helpers
// -------------------------------------------------------------------------------------------------

/// `igc` Advanced RX Write-Back status & error bits (offset 8).
pub const IGC_RXD_STAT_DD: u32 = 1 << 0;
pub const IGC_RXD_STAT_EOP: u32 = 1 << 1;
pub const IGC_RXD_ERR_MASK: u32 = 0xFFE0_0000;

/// `igc` Advanced TX Data Descriptor command/type bits (offset 8) & status (offset 12).
pub const IGC_ADVTXD_DTYP_DATA: u32 = 3 << 20;
pub const IGC_ADVTXD_DCMD_EOP: u32 = 1 << 24;
pub const IGC_ADVTXD_DCMD_IFCS: u32 = 1 << 25;
pub const IGC_ADVTXD_DCMD_RS: u32 = 1 << 27;
pub const IGC_ADVTXD_DCMD_DEXT: u32 = 1 << 29;
pub const IGC_ADVTXD_OLINFO_PAYLEN_SHIFT: u32 = 14;
pub const IGC_TXD_STAT_DD: u32 = 1 << 0;

/// `e1000e` Legacy RX Descriptor status & error bits.
pub const E1000_RXD_STAT_DD: u8 = 1 << 0;
pub const E1000_RXD_STAT_EOP: u8 = 1 << 1;
pub const E1000_RXD_ERR_MASK: u8 = 0x97;

/// `e1000e` Legacy TX Descriptor command & status bits.
pub const E1000_TXD_CMD_EOP: u8 = 1 << 0;
pub const E1000_TXD_CMD_IFCS: u8 = 1 << 1;
pub const E1000_TXD_CMD_RS: u8 = 1 << 3;
pub const E1000_TXD_STAT_DD: u8 = 1 << 0;

/// Packed `igc` Advanced TX Data Descriptor (16 bytes, little-endian).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IgcTxDesc {
    pub buf_addr: u64,
    pub cmd_type_len: u32,
    pub olinfo_status: u32,
}

impl IgcTxDesc {
    pub const fn new_data(buf_addr: u64, wire_len: usize) -> Self {
        let len = wire_len as u32;
        Self {
            buf_addr,
            cmd_type_len: len
                | IGC_ADVTXD_DTYP_DATA
                | IGC_ADVTXD_DCMD_EOP
                | IGC_ADVTXD_DCMD_IFCS
                | IGC_ADVTXD_DCMD_RS
                | IGC_ADVTXD_DCMD_DEXT,
            olinfo_status: len << IGC_ADVTXD_OLINFO_PAYLEN_SHIFT,
        }
    }

    pub fn to_le_bytes(self) -> [u8; DESC_LEN] {
        let mut out = [0u8; DESC_LEN];
        out[0..8].copy_from_slice(&self.buf_addr.to_le_bytes());
        out[8..12].copy_from_slice(&self.cmd_type_len.to_le_bytes());
        out[12..16].copy_from_slice(&self.olinfo_status.to_le_bytes());
        out
    }

    pub fn from_le_bytes(b: [u8; DESC_LEN]) -> Self {
        Self {
            buf_addr: u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]),
            cmd_type_len: u32::from_le_bytes([b[8], b[9], b[10], b[11]]),
            olinfo_status: u32::from_le_bytes([b[12], b[13], b[14], b[15]]),
        }
    }
}

/// Packed `igc` Advanced RX Write-Back view (16 bytes, little-endian).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IgcRxWbDesc {
    pub status_err: u32,
    pub pkt_len: u16,
}

impl IgcRxWbDesc {
    pub fn from_le_bytes(b: [u8; DESC_LEN]) -> Self {
        Self {
            status_err: u32::from_le_bytes([b[8], b[9], b[10], b[11]]),
            pkt_len: u16::from_le_bytes([b[12], b[13]]),
        }
    }
}

/// Packed `e1000e` Legacy TX Descriptor (16 bytes, little-endian).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct E1000eTxDesc {
    pub addr: u64,
    pub len: u16,
    pub cso: u8,
    pub cmd: u8,
    pub status: u8,
    pub css: u8,
    pub special: u16,
}

impl E1000eTxDesc {
    pub const fn new_frame(addr: u64, wire_len: u16) -> Self {
        Self {
            addr,
            len: wire_len,
            cso: 0,
            cmd: E1000_TXD_CMD_EOP | E1000_TXD_CMD_IFCS | E1000_TXD_CMD_RS,
            status: 0,
            css: 0,
            special: 0,
        }
    }

    pub fn to_le_bytes(self) -> [u8; DESC_LEN] {
        let mut out = [0u8; DESC_LEN];
        out[0..8].copy_from_slice(&self.addr.to_le_bytes());
        out[8..10].copy_from_slice(&self.len.to_le_bytes());
        out[10] = self.cso;
        out[11] = self.cmd;
        out[12] = self.status;
        out[13] = self.css;
        out[14..16].copy_from_slice(&self.special.to_le_bytes());
        out
    }

    pub fn from_le_bytes(b: [u8; DESC_LEN]) -> Self {
        Self {
            addr: u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]),
            len: u16::from_le_bytes([b[8], b[9]]),
            cso: b[10],
            cmd: b[11],
            status: b[12],
            css: b[13],
            special: u16::from_le_bytes([b[14], b[15]]),
        }
    }
}

/// Packed `e1000e` Legacy RX Descriptor (16 bytes, little-endian).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct E1000eRxDesc {
    pub addr: u64,
    pub len: u16,
    pub csum: u16,
    pub status: u8,
    pub errors: u8,
    pub special: u16,
}

impl E1000eRxDesc {
    pub fn from_le_bytes(b: [u8; DESC_LEN]) -> Self {
        Self {
            addr: u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]),
            len: u16::from_le_bytes([b[8], b[9]]),
            csum: u16::from_le_bytes([b[10], b[11]]),
            status: b[12],
            errors: b[13],
            special: u16::from_le_bytes([b[14], b[15]]),
        }
    }
}

// -------------------------------------------------------------------------------------------------
// Shared safe polling, MAC, and DMA helpers
// -------------------------------------------------------------------------------------------------

/// Event bitmask packed inside each driver's `AtomicU8` latch.
pub(crate) const EVT_RX: u8 = 1 << 0;
pub(crate) const EVT_TX: u8 = 1 << 1;
pub(crate) const EVT_LINK: u8 = 1 << 2;

/// Both descriptor formats write DD at bit 0 of the final word. Return a
/// mask change only on crossing a watermark, keeping MMIO off the fast path.
pub(crate) fn reclaim_tx(ring: &impl DmaMem, cur: u16, dirty: &mut u16, irq: &mut bool) -> Option<bool> {
    const _: () = assert!(IGC_TXD_STAT_DD == E1000_TXD_STAT_DD as u32);
    let start = *dirty;
    while *dirty != cur {
        let slot = *dirty as usize % RING_LEN;
        if ring.r32(slot * DESC_LEN + 12) & IGC_TXD_STAT_DD == 0 {
            break;
        }
        *dirty = dirty.wrapping_add(1);
    }
    if start != *dirty {
        fence(Ordering::Acquire);
    }
    let used = cur.wrapping_sub(*dirty) as usize;
    if !*irq && used >= RING_LEN * 7 / 8 {
        *irq = true;
    } else if *irq && used <= RING_LEN * 3 / 4 {
        *irq = false;
    } else {
        return None;
    }
    Some(*irq)
}

/// Polls `cond` until true or `timeout_ns` has elapsed, stepping by `step_ns`.
pub(crate) fn poll_until(
    clock: &dyn Clock,
    timeout_ns: u64,
    step_ns: u64,
    mut cond: impl FnMut() -> bool,
) -> bool {
    let deadline = clock.now_ns().saturating_add(timeout_ns);
    loop {
        if cond() {
            return true;
        }
        if clock.now_ns() >= deadline {
            return false;
        }
        if step_ns == 0 {
            core::hint::spin_loop();
        } else {
            clock.wait(step_ns);
        }
    }
}

/// True for a non-zero, unicast Ethernet MAC address.
pub(crate) fn mac_is_valid(mac: [u8; 6]) -> bool {
    mac != [0; 6] && (mac[0] & 1) == 0
}

/// Reads the station address from `RAL0`/`RAH0`. Requires `RAH_AV` when `require_av` is true.
pub(crate) fn read_ral_rah(mmio: &impl Mmio, require_av: bool) -> Option<[u8; 6]> {
    let ral = mmio.r32(RAL0);
    let rah = mmio.r32(RAH0);
    if require_av && (rah & RAH_AV) == 0 {
        return None;
    }
    let lo = ral.to_le_bytes();
    let hi = (rah as u16).to_le_bytes();
    let mac = [lo[0], lo[1], lo[2], lo[3], hi[0], hi[1]];
    mac_is_valid(mac).then_some(mac)
}

/// Programs `RAL0` and `RAH0 | RAH_AV` with `mac`.
pub(crate) fn write_ral_rah(mmio: &impl Mmio, mac: [u8; 6]) {
    let ral = u32::from_le_bytes([mac[0], mac[1], mac[2], mac[3]]);
    let rah = u32::from(u16::from_le_bytes([mac[4], mac[5]])) | RAH_AV;
    mmio.w32(RAL0, ral);
    mmio.w32(RAH0, rah);
}

/// Reads a single 16-bit word from the NVM via `EERD` at `eerd_off`.
pub(crate) fn read_eerd_word(
    mmio: &impl Mmio,
    clock: &dyn Clock,
    eerd_off: u32,
    word_addr: u16,
) -> Result<u16, HalError> {
    const EERD_TIMEOUT_NS: u64 = 50_000_000;
    const EERD_STEP_NS: u64 = 10_000;
    mmio.w32(eerd_off, EERD_START | (u32::from(word_addr) << EERD_ADDR_SHIFT));
    let mut val = 0u32;
    let ok = poll_until(clock, EERD_TIMEOUT_NS, EERD_STEP_NS, || {
        val = mmio.r32(eerd_off);
        (val & EERD_DONE) != 0
    });
    if !ok {
        return Err(HalError::Io);
    }
    Ok((val >> EERD_DATA_SHIFT) as u16)
}

/// Reads the 6-byte MAC address from NVM words `0..3` via `EERD`.
pub(crate) fn read_mac_eerd(
    mmio: &impl Mmio,
    clock: &dyn Clock,
    eerd_off: u32,
) -> Result<[u8; 6], HalError> {
    let w0 = read_eerd_word(mmio, clock, eerd_off, 0)?.to_le_bytes();
    let w1 = read_eerd_word(mmio, clock, eerd_off, 1)?.to_le_bytes();
    let w2 = read_eerd_word(mmio, clock, eerd_off, 2)?.to_le_bytes();
    let mac = [w0[0], w0[1], w1[0], w1[1], w2[0], w2[1]];
    if !mac_is_valid(mac) {
        return Err(HalError::Corrupt);
    }
    Ok(mac)
}

/// Allocates `[tx_ring, rx_ring, tx_bufs, rx_bufs]` with clean rollback on any error or short buf.
pub(crate) fn alloc_rings_and_bufs<A: DmaAlloc>(dma: &mut A) -> Result<[A::Buf; 4], HalError> {
    let mut taken: [Option<A::Buf>; 4] = [None, None, None, None];
    for (i, bytes) in [RING_BYTES, RING_BYTES, BUFS_BYTES, BUFS_BYTES].into_iter().enumerate() {
        match dma.alloc(bytes, false) {
            Ok(buf) if buf.len() >= bytes => taken[i] = Some(buf),
            other => {
                let err = match other {
                    Ok(short) => {
                        dma.free(short);
                        HalError::OutOfMemory
                    }
                    Err(e) => e,
                };
                for buf in taken.into_iter().flatten() {
                    dma.free(buf);
                }
                return Err(err);
            }
        }
    }
    match taken {
        [Some(tx_ring), Some(rx_ring), Some(tx_bufs), Some(rx_bufs)] => {
            Ok([tx_ring, rx_ring, tx_bufs, rx_bufs])
        }
        _ => Err(HalError::OutOfMemory),
    }
}

/// Frees all four DMA buffers when initialization fails after allocation.
pub(crate) fn free_rings_and_bufs<A: DmaAlloc>(dma: &mut A, bufs: [A::Buf; 4]) {
    for buf in bufs {
        dma.free(buf);
    }
}
