//! HCI over the Broadcom PCIe Bluetooth function of Apple's combo chips (BCM4377/4378/4387/4388,
//! [`super::bcm_pcie_regs`]): a clean-room Converged IPC transport in safe Rust following
//! `docs/hw-specs/apple-m4-bcm4388-bt.md`.
//!
//! The kernel's `apple,pcie` + DART layer hands over four seams: BAR0 and BAR2 as bounded
//! [`MmioBar`]s, a [`DmaAlloc`] whose buffers are DART-mapped 16 KiB pages (their IOVA is
//! [`DmaMem::bus`]), and a [`Clock`]. [`BcmPcieTransport::boot`] then:
//!
//! 1. reads BAR0 OTP (`0xe0` bytes) to discover silicon stepping (`s=c2`) and module vendor
//!    (`V=a` -> `amkor`, `V=u` -> `usi`), then loads `<stem>[-<board>[-<vendor>]].bin` (and `.ptb`
//!    where required) from [`FirmwareStore`]; a missing file fails before any MMIO write or DMA;
//! 2. verifies `BAR2_BOOTSTAGE == 0` and `BAR2_RTI_STATUS == 0`, programs the boot DMA window
//!    (`BAR0_HOST_WINDOW_*`) and firmware descriptor (`BAR2_FW_*`), kicks `BAR0_FW_DOORBELL = 0`,
//!    and polls `BAR2_BOOTSTAGE` until `2` (`BOOTSTAGE_RUNNING`), then frees the firmware buffer;
//! 3. executes RTI Stage 1 (`RTI_CONTROL = 1` -> `RTI_STATUS == 1`) and RTI Stage 2 (runtime
//!    `BAR2_RTI_WINDOW_*` + `0x68`-byte Converged IPC Context -> `RTI_CONTROL = 2` -> `RTI_STATUS == 2`);
//! 4. creates Completion rings `1..=4` then Transfer rings `1..=6` over Control ring `0`,
//!    pre-populates `128` mapped ACL RX buffers and pre-posts `head = 15` on D2H rings `2, 4, 6`;
//! 5. uploads `.ptb` in `0xCF`-byte (`207` B) chunks via `HCI_BCM_WRITE_PTB` (`0xFE0D`), issues
//!    `HCI_Reset` (`0x0C03`), programs the ADT `BD_ADDR` via `HCI_BCM_WRITE_BD_ADDR` (`0xFC01`)
//!    AFTER `HCI_Reset`, and confirms with `HCI_Read_BD_ADDR` (`0x1009`).
//!
//! [`BcmPcieTransport::quiesce`] (and `Drop`) destroys transfer rings `6..=1` then completion
//! rings `4..=1` over Control ring `0`, writes `SLEEP_QUIESCE` (`3`) to `BAR0_SLEEP_CONTROL`, and
//! returns every DMA buffer.
#![forbid(unsafe_code)]

use super::bcm_pcie_regs::*;
use super::hci::{
    command_packet, le16, parse_event, HciEvent, HCI_BCM_WRITE_BD_ADDR, HCI_BCM_WRITE_PTB,
    HCI_BCM_WRITE_PTB_4377, HCI_READ_BD_ADDR, HCI_RESET,
};
use super::transport::{HciTransport, TransportError};
use crate::firmware::FirmwareStore;
use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{fence, Ordering};
use makepad_os_apple_core::apple_pcie_adt::AdtPcieBluetooth;
use makepad_os_core::drv::{Clock, DmaAlloc, DmaFault, DmaMem, DmaSlice, Mmio, MmioBar, MmioFault};

/// The DART page: every DMA buffer is a whole number of these, aligned to one.
pub const DMA_PAGE: usize = 16384;

/// Firmware-hardcoded ring array capacities in Context and RingState (`docs/hw-specs/apple-m4-bcm4388-bt.md` §2.4).
pub const N_COMPLETION_RINGS: usize = 6;
pub const N_XFER_RINGS: usize = 9;

/// Completion ring IDs.
pub const COMP_RING_CTRL: u16 = 0;
pub const COMP_RING_TX_ACK: u16 = 1;
pub const COMP_RING_RX_EVT: u16 = 2;
pub const COMP_RING_SCO_ACK: u16 = 3;
pub const COMP_RING_SCO_RX: u16 = 4;

/// Transfer ring IDs.
pub const XFER_RING_CTRL: u16 = 0;
pub const XFER_RING_HCI_CMD: u16 = 1;
pub const XFER_RING_HCI_EVT: u16 = 2;
pub const XFER_RING_SCO_TX: u16 = 3;
pub const XFER_RING_SCO_RX: u16 = 4;
pub const XFER_RING_ACL_TX: u16 = 5;
pub const XFER_RING_ACL_RX: u16 = 6;

/// Doorbell indices hardcoded by firmware (`docs/hw-specs/apple-m4-bcm4388-bt.md` §2.4.F).
pub const DB_CTRL: u8 = 0;
pub const DB_HCI_CMD: u8 = 1;
pub const DB_HCI_EVT: u8 = 2;
pub const DB_ACL_TX: u8 = 3;
pub const DB_ACL_RX: u8 = 4;
pub const DB_SCO: u8 = 6;

/// Entry counts and payload sizes (`docs/hw-specs/apple-m4-bcm4388-bt.md` §2.4.F).
pub const CTRL_COMP_ENTRIES: u16 = 32;
pub const CTRL_XFER_ENTRIES: u16 = 128;
pub const TX_ACK_COMP_ENTRIES: u16 = 256;
pub const RX_EVT_COMP_ENTRIES: u16 = 256;
pub const SCO_COMP_ENTRIES: u16 = 128;
pub const XFER_ENTRIES: u16 = 128;
pub const D2H_PREPOST_HEAD: u16 = 15;

pub const DESC_SIZE: usize = 0x10;
pub const CTRL_MSG_SIZE: usize = 0x34;
pub const CTRL_FOOTER_WORDS: u8 = (CTRL_MSG_SIZE / 4) as u8;
pub const MAX_EVENT_PAYLOAD: usize = 264; // 262 rounded up to 4 bytes (66 u32 words)
pub const MAX_SCO_PAYLOAD: usize = 260;   // 258 rounded up to 4 bytes (65 u32 words)
pub const MAX_ACL_PAYLOAD: usize = 1032;  // (1024 + 4) + 4, mapped via PAYLOAD_MAPPED

/// Shared DMA page layout (64-byte cache-line aligned subregions inside one 16 KiB page):
/// - `0x000..0x068`: Converged IPC Context (`0x68` = 104 bytes)
/// - `0x080..0x0A0`: Peripheral info writable scratch (`0x20` = 32 bytes)
/// - `0x100..0x200`: Shared RingState arrays on separate 64-byte cache lines (avoids false sharing
///   between device-written heads/tails and host-written tails/heads under non-coherent `dc civac`)
pub const CTX_VERSION: u16 = 1;
pub const CTX_SIZE: usize = 0x68;
pub const CTX_ENABLED_CAPS: u32 = 0x0000_0002;
pub const PERIPH_INFO_OFF: usize = 0x80;
pub const PERIPH_INFO_SIZE: usize = 0x20;
pub const RING_STATE_OFF: usize = 0x100;
pub const RING_STATE_SIZE: usize = 0x100;

/// RingState sub-array byte offsets relative to `RING_STATE_OFF` (64-byte cache-line separated).
pub const RS_COMP_HEADS_OFF: usize = 0x00; // u16[6], 12 B (FW writes, Host reads)
pub const RS_XFER_TAILS_OFF: usize = 0x40; // u16[9], 18 B (FW writes, Host reads)
pub const RS_COMP_TAILS_OFF: usize = 0x80; // u16[6], 12 B (Host writes, FW reads)
pub const RS_XFER_HEADS_OFF: usize = 0xC0; // u16[9], 18 B (Host writes, FW reads)

/// Transfer / Completion entry flags (`+0x00 u8`).
pub const ENTRY_FLAG_PAYLOAD_MAPPED: u8 = 1 << 0;
pub const ENTRY_FLAG_PAYLOAD_IN_FOOTER: u8 = 1 << 1;

/// `CREATE_XFER_RING` flags (`+0x1E u16`).
pub const XFER_FLAG_VIRTUAL: u16 = 1 << 7;
pub const XFER_FLAG_SYNC: u16 = 1 << 8;

/// Control message opcodes (`+0x00 u8`).
pub const CTRL_OP_CREATE_XFER_RING: u8 = 1;
pub const CTRL_OP_CREATE_COMPLETION_RING: u8 = 2;
pub const CTRL_OP_DESTROY_XFER_RING: u8 = 3;
pub const CTRL_OP_DESTROY_COMPLETION_RING: u8 = 4;

/// Creation order: completion rings `1..=4`, then transfer rings `1..=6`.
pub const CREATE_COMP_RINGS: [u16; 4] = [COMP_RING_TX_ACK, COMP_RING_RX_EVT, COMP_RING_SCO_ACK, COMP_RING_SCO_RX];
pub const CREATE_XFER_RINGS: [u16; 6] = [
    XFER_RING_HCI_CMD,
    XFER_RING_HCI_EVT,
    XFER_RING_SCO_TX,
    XFER_RING_SCO_RX,
    XFER_RING_ACL_TX,
    XFER_RING_ACL_RX,
];

/// [`TransportError::HardwareFault`] codes.
pub const FAULT_DMA: u32 = 0xD3A0_0001;
pub const FAULT_MMIO: u32 = 0xD3A0_0002;
/// The device wrote a ring index outside its ring.
pub const FAULT_RING: u32 = 0xD3A0_0003;
/// Device entered unexpected `BOOTSTAGE` or `RTI_STATUS > 2`.
pub const FAULT_RTI: u32 = 0xD3A0_0004;
/// Firmware boot or ring create rejected.
pub const FAULT_CTRL: u32 = 0xC7A1_0000;

const MS: u64 = 1_000_000;
const POLL_STEP_NS: u64 = 100_000;
const BOOTROM_TIMEOUT_MS: u64 = 200;
const BOOT_TIMEOUT_MS: u64 = 5_000;
const RTI_TIMEOUT_MS: u64 = 1_000;
const CTRL_TIMEOUT_MS: u64 = 500;
const DESTROY_TIMEOUT_MS: u64 = 100;
const CMD_TIMEOUT_MS: u32 = 500;
const BOOT_CMD_MAX_EVENTS: usize = 64;

impl From<DmaFault> for TransportError {
    fn from(_: DmaFault) -> Self {
        TransportError::HardwareFault(FAULT_DMA)
    }
}

impl From<MmioFault> for TransportError {
    fn from(_: MmioFault) -> Self {
        TransportError::HardwareFault(FAULT_MMIO)
    }
}

/// What the device tree / PCIe layer tells this controller.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BcmBootConfig<'a> {
    /// `apple,bt-board` / `module-instance` (e.g. `"sakhalin"`).
    pub board_type: Option<&'a str>,
    /// Controller BD_ADDR in Bluetooth LSB-first wire order (`HCI_BCM_WRITE_BD_ADDR`).
    pub bd_addr: Option<[u8; 6]>,
    /// Optional explicit DART DMA window `(base_iova, size_bytes)` (e.g. M4 `0x100_0010_0000`, `0x3fe0_0000`).
    /// When `None`, derived automatically from the allocated DMA buffers.
    pub dma_window: Option<(u64, u64)>,
}

impl<'a> BcmBootConfig<'a> {
    /// Converts an `apple_pcie_adt` Bluetooth node (whose MAC is big-endian network order)
    /// into a `BcmBootConfig` with LSB-first HCI `bd_addr`.
    pub fn from_adt(bt: &'a AdtPcieBluetooth) -> Self {
        Self {
            board_type: bt.board_type(),
            bd_addr: bt.bd_addr.map(|mut a| {
                a.reverse();
                a
            }),
            dma_window: None,
        }
    }
}

/// A usable controller address (HCI LSB-first order): not all zero, not all ones, not multicast.
pub fn bd_addr_valid(a: &[u8; 6]) -> bool {
    *a != [0; 6] && *a != [0xFF; 6] && a[5] & 1 == 0
}

/// One Converged IPC Completion Ring entry header (`0x10` = 16 bytes, `docs/hw-specs/apple-m4-bcm4388-bt.md` §2.4.D).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CompletionEntry {
    pub flags: u8,
    pub reserved0: u8,
    pub ring_id: u16,
    pub msg_id: u16,
    pub len: u32,
}

impl CompletionEntry {
    pub fn decode(b: &[u8; DESC_SIZE]) -> Self {
        Self {
            flags: b[0],
            reserved0: b[1],
            ring_id: le16(b, 2),
            msg_id: le16(b, 4),
            len: u32::from_le_bytes([b[6], b[7], b[8], b[9]]),
        }
    }

    pub fn encode(&self) -> [u8; DESC_SIZE] {
        let mut b = [0u8; DESC_SIZE];
        b[0] = self.flags;
        b[1] = self.reserved0;
        b[2..4].copy_from_slice(&self.ring_id.to_le_bytes());
        b[4..6].copy_from_slice(&self.msg_id.to_le_bytes());
        b[6..10].copy_from_slice(&self.len.to_le_bytes());
        b
    }
}

/// Encodes one Converged IPC Transfer Ring entry header (`0x10` = 16 bytes, §2.4.C).
pub fn encode_xfer_entry(flags: u8, len: u16, payload_iova: u64, id: u16) -> [u8; DESC_SIZE] {
    let mut b = [0u8; DESC_SIZE];
    b[0] = flags;
    b[1..3].copy_from_slice(&len.to_le_bytes());
    b[3] = 0;
    b[4..12].copy_from_slice(&payload_iova.to_le_bytes());
    b[12..14].copy_from_slice(&id.to_le_bytes());
    b
}

/// Decodes one Converged IPC Transfer Ring entry header (`0x10` = 16 bytes, §2.4.C).
pub fn decode_xfer_entry(b: &[u8; DESC_SIZE]) -> (u8, u16, u64, u16) {
    (
        b[0],
        le16(b, 1),
        u64::from_le_bytes([b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11]]),
        le16(b, 12),
    )
}

/// Encodes `CREATE_COMPLETION_RING` (`msg_type = 2`, `0x34` bytes, §2.4.E).
pub fn encode_create_comp_ring(id: u16, ring_iova: u64, n_elements: u16, payload_size: usize, intmod_delay: u16) -> [u8; CTRL_MSG_SIZE] {
    let mut b = [0u8; CTRL_MSG_SIZE];
    b[0] = CTRL_OP_CREATE_COMPLETION_RING;
    b[1] = 0; // header_size
    b[2] = (payload_size / 4) as u8; // footer_size in u32 words
    b[3] = 0;
    b[4..6].copy_from_slice(&id.to_le_bytes());
    b[6..8].copy_from_slice(&id.to_le_bytes());
    b[8..16].copy_from_slice(&ring_iova.to_le_bytes());
    b[16..18].copy_from_slice(&n_elements.to_le_bytes());
    b[18..22].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes()); // unk
    b[28..30].copy_from_slice(&0u16.to_le_bytes()); // msi = 0
    b[30..32].copy_from_slice(&intmod_delay.to_le_bytes());
    b[32..36].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes()); // intmod_bytes
    b
}

/// Encodes `CREATE_XFER_RING` (`msg_type = 1`, `0x34` bytes, §2.4.E).
pub fn encode_create_xfer_ring(
    ring_id: u16,
    ring_iova: u64,
    n_elements: u16,
    comp_ring_id: u16,
    doorbell: u8,
    payload_size: usize,
    flags: u16,
) -> [u8; CTRL_MSG_SIZE] {
    let mut b = [0u8; CTRL_MSG_SIZE];
    b[0] = CTRL_OP_CREATE_XFER_RING;
    b[1] = 0; // header_size
    b[2] = (payload_size / 4) as u8; // footer_size in u32 words
    b[3] = 0;
    b[4..6].copy_from_slice(&ring_id.to_le_bytes());
    b[6..8].copy_from_slice(&ring_id.to_le_bytes());
    b[8..16].copy_from_slice(&ring_iova.to_le_bytes());
    b[24..26].copy_from_slice(&n_elements.to_le_bytes());
    b[26..28].copy_from_slice(&comp_ring_id.to_le_bytes());
    b[28..30].copy_from_slice(&u16::from(doorbell).to_le_bytes());
    b[30..32].copy_from_slice(&flags.to_le_bytes());
    b
}

/// Encodes `DESTROY_XFER_RING` (`3`) or `DESTROY_COMPLETION_RING` (`4`, `0x34` bytes, §2.4.E).
pub fn encode_destroy_ring(is_comp: bool, ring_id: u16) -> [u8; CTRL_MSG_SIZE] {
    let mut b = [0u8; CTRL_MSG_SIZE];
    b[0] = if is_comp { CTRL_OP_DESTROY_COMPLETION_RING } else { CTRL_OP_DESTROY_XFER_RING };
    b[2..4].copy_from_slice(&ring_id.to_le_bytes());
    b
}

/// Transfer ring (H2D or D2H). Supports inline footers, mapped payloads, and virtual D2H rings.
struct XferRing<B: DmaMem> {
    ring_id: u16,
    comp_ring_id: u16,
    doorbell: u8,
    n_entries: u16,
    footer_bytes: usize,
    mapped_payload_size: usize,
    flags: u16,
    generation: u8,
    ring_buf: Option<B>,
    payload_buf: Option<B>,
    head: u16,
    in_flight: u128,
}

impl<B: DmaMem> XferRing<B> {
    #[allow(clippy::too_many_arguments)]
    fn new(
        ring_id: u16,
        comp_ring_id: u16,
        doorbell: u8,
        n_entries: u16,
        footer_bytes: usize,
        mapped_payload_size: usize,
        flags: u16,
        ring_buf: Option<B>,
        payload_buf: Option<B>,
    ) -> Self {
        debug_assert!(n_entries <= 128 && n_entries >= 16);
        Self {
            ring_id,
            comp_ring_id,
            doorbell,
            n_entries,
            footer_bytes,
            mapped_payload_size,
            flags,
            generation: 1,
            ring_buf,
            payload_buf,
            head: 0,
            in_flight: 0,
        }
    }

    fn entry_stride(&self) -> usize {
        DESC_SIZE + self.footer_bytes
    }

    fn ring_iova(&self) -> u64 {
        self.ring_buf.as_ref().map_or(0, DmaMem::bus)
    }

    fn in_flight_count(&self) -> u32 {
        self.in_flight.count_ones()
    }

    fn mask(&self) -> u128 {
        if self.n_entries >= 128 { u128::MAX } else { (1u128 << self.n_entries) - 1 }
    }

    fn free_msgid(&self) -> Option<u8> {
        if self.in_flight_count() >= u32::from(self.n_entries - 1) {
            return None;
        }
        let free = !self.in_flight & self.mask();
        (free != 0).then(|| free.trailing_zeros() as u8)
    }

    fn packed_id(&self, msgid: u8) -> u16 {
        (u16::from(self.generation) << 8) | u16::from(msgid)
    }

    fn release(&mut self, id: u16) -> Option<u8> {
        let gen = (id >> 8) as u8;
        let msgid = (id & 0xFF) as u8;
        if gen != self.generation || u16::from(msgid) >= self.n_entries || (self.in_flight & (1u128 << msgid)) == 0 {
            return None;
        }
        self.in_flight &= !(1u128 << msgid);
        Some(msgid)
    }

    /// Writes one H2D transfer entry (inline footer or mapped payload) at `self.head`, advancing `head`.
    fn push_h2d(&mut self, tail: u16, payload: &[u8]) -> Result<Option<(u8, u16)>, TransportError> {
        let next_head = (self.head + 1) % self.n_entries;
        if next_head == tail {
            return Ok(None);
        }
        let Some(msgid) = self.free_msgid() else {
            return Ok(None);
        };
        let ring = self.ring_buf.as_ref().ok_or(TransportError::NotReady)?;
        let entry_off = usize::from(self.head) * self.entry_stride();
        let id = self.packed_id(msgid);
        if self.mapped_payload_size > 0 {
            if payload.len() > self.mapped_payload_size {
                return Err(TransportError::BadFrame);
            }
            let pbuf = self.payload_buf.as_ref().ok_or(TransportError::NotReady)?;
            let slot_off = usize::from(msgid) * self.mapped_payload_size;
            DmaSlice::new(pbuf).write_checked(slot_off, payload)?;
            let iova = pbuf.bus() + slot_off as u64;
            let hdr = encode_xfer_entry(ENTRY_FLAG_PAYLOAD_MAPPED, payload.len() as u16, iova, id);
            DmaSlice::new(ring).write_checked(entry_off, &hdr)?;
        } else {
            if payload.len() > self.footer_bytes {
                return Err(TransportError::BadFrame);
            }
            let hdr = encode_xfer_entry(ENTRY_FLAG_PAYLOAD_IN_FOOTER, payload.len() as u16, 0, id);
            let slice = DmaSlice::new(ring);
            slice.write_checked(entry_off, &hdr)?;
            slice.write_checked(entry_off + DESC_SIZE, payload)?;
        }
        self.in_flight |= 1u128 << msgid;
        self.head = next_head;
        Ok(Some((msgid, self.head)))
    }

    /// Pre-populates all `n_entries` slots for a `d2h_buffers_only` mapped RX ring (`RING_ACL_RX`).
    fn prepopulate_d2h_buffers(&mut self) -> Result<(), TransportError> {
        let ring = self.ring_buf.as_ref().ok_or(TransportError::NotReady)?;
        let pbuf = self.payload_buf.as_ref().ok_or(TransportError::NotReady)?;
        let slice = DmaSlice::new(ring);
        for i in 0..self.n_entries {
            let slot_off = usize::from(i) * self.mapped_payload_size;
            let iova = pbuf.bus() + slot_off as u64;
            let hdr = encode_xfer_entry(
                ENTRY_FLAG_PAYLOAD_MAPPED,
                self.mapped_payload_size as u16,
                iova,
                self.packed_id(i as u8),
            );
            slice.write_checked(usize::from(i) * self.entry_stride(), &hdr)?;
        }
        Ok(())
    }

    fn read_mapped_payload(&self, msgid: u8, dst: &mut [u8]) -> Result<(), TransportError> {
        let pbuf = self.payload_buf.as_ref().ok_or(TransportError::NotReady)?;
        let off = usize::from(msgid) * self.mapped_payload_size;
        Ok(DmaSlice::new(pbuf).read_checked(off, dst)?)
    }

    fn into_bufs(self, out: &mut Vec<B>) {
        if let Some(b) = self.ring_buf {
            out.push(b);
        }
        if let Some(b) = self.payload_buf {
            out.push(b);
        }
    }
}

/// Completion ring (D2H: FW advances `completion_ring_head[id]`, Host advances `completion_ring_tail[id]`).
struct CompRing<B: DmaMem> {
    ring_id: u16,
    n_entries: u16,
    payload_bytes: usize,
    intmod_delay: u16,
    ring_buf: B,
    tail: u16,
}

impl<B: DmaMem> CompRing<B> {
    fn new(ring_id: u16, n_entries: u16, payload_bytes: usize, intmod_delay: u16, ring_buf: B) -> Self {
        Self { ring_id, n_entries, payload_bytes, intmod_delay, ring_buf, tail: 0 }
    }

    fn entry_stride(&self) -> usize {
        DESC_SIZE + self.payload_bytes
    }

    fn ring_iova(&self) -> u64 {
        self.ring_buf.bus()
    }

    fn read_entry(&self, at: u16) -> Result<CompletionEntry, TransportError> {
        let mut b = [0u8; DESC_SIZE];
        DmaSlice::new(&self.ring_buf).read_checked(usize::from(at) * self.entry_stride(), &mut b)?;
        Ok(CompletionEntry::decode(&b))
    }

    fn read_footer(&self, at: u16, dst: &mut [u8]) -> Result<(), TransportError> {
        let off = usize::from(at) * self.entry_stride() + DESC_SIZE;
        Ok(DmaSlice::new(&self.ring_buf).read_checked(off, dst)?)
    }
}

fn read_rs_u16<B: DmaMem>(shared: &B, off: usize) -> Result<u16, TransportError> {
    let mut b = [0u8; 2];
    DmaSlice::new(shared).read_checked(RING_STATE_OFF + off, &mut b)?;
    Ok(le16(&b, 0))
}

fn write_rs_u16<B: DmaMem>(shared: &B, off: usize, v: u16) -> Result<(), TransportError> {
    Ok(DmaSlice::new(shared).write_checked(RING_STATE_OFF + off, &v.to_le_bytes())?)
}

fn comp_head<B: DmaMem>(shared: &B, ring: u16) -> Result<u16, TransportError> {
    read_rs_u16(shared, RS_COMP_HEADS_OFF + 2 * usize::from(ring))
}

fn set_comp_tail<B: DmaMem>(shared: &B, ring: u16, v: u16) -> Result<(), TransportError> {
    write_rs_u16(shared, RS_COMP_TAILS_OFF + 2 * usize::from(ring), v)
}

fn set_xfer_head<B: DmaMem>(shared: &B, ring: u16, v: u16) -> Result<(), TransportError> {
    write_rs_u16(shared, RS_XFER_HEADS_OFF + 2 * usize::from(ring), v)
}

fn xfer_tail<B: DmaMem>(shared: &B, ring: u16) -> Result<u16, TransportError> {
    read_rs_u16(shared, RS_XFER_TAILS_OFF + 2 * usize::from(ring))
}

/// Every DMA buffer and ring state of a live Converged IPC session.
struct Ipc<B: DmaMem> {
    shared: B,
    comp0_ctrl: CompRing<B>,
    comp1_tx_ack: CompRing<B>,
    comp2_rx_evt: CompRing<B>,
    comp3_sco_ack: CompRing<B>,
    comp4_sco_rx: CompRing<B>,
    xfer0_ctrl: XferRing<B>,
    xfer1_hci_cmd: XferRing<B>,
    xfer2_hci_evt: XferRing<B>,
    xfer3_sco_tx: XferRing<B>,
    xfer4_sco_rx: XferRing<B>,
    xfer5_acl_tx: XferRing<B>,
    xfer6_acl_rx: XferRing<B>,
    /// Created completion rings bitmask (bits 1..=4).
    created_comp: u16,
    /// Created transfer rings bitmask (bits 1..=6).
    created_xfer: u16,
    /// Pending control op per `msgid` (`(op, ring_id)`).
    ctrl_ops: [(u8, u16); CTRL_XFER_ENTRIES as usize],
}

impl<B: DmaMem> Ipc<B> {
    /// Buffer sizes allocated in order for [`Ipc::from_bufs`].
    const SIZES: [usize; 12] = [
        // 0: shared page (Context + PeriphInfo + RingState)
        RING_STATE_OFF + RING_STATE_SIZE,
        // 1..=5: completion rings 0..=4
        CTRL_COMP_ENTRIES as usize * DESC_SIZE,
        TX_ACK_COMP_ENTRIES as usize * DESC_SIZE,
        RX_EVT_COMP_ENTRIES as usize * (DESC_SIZE + MAX_EVENT_PAYLOAD),
        SCO_COMP_ENTRIES as usize * DESC_SIZE,
        SCO_COMP_ENTRIES as usize * (DESC_SIZE + MAX_SCO_PAYLOAD),
        // 6..=11: transfer rings 0, 1, 3, 5(+payloads), 6(+payloads) (2 & 4 are VIRTUAL)
        CTRL_XFER_ENTRIES as usize * (DESC_SIZE + CTRL_MSG_SIZE),
        XFER_ENTRIES as usize * (DESC_SIZE + MAX_EVENT_PAYLOAD),
        XFER_ENTRIES as usize * (DESC_SIZE + MAX_SCO_PAYLOAD),
        XFER_ENTRIES as usize * DESC_SIZE,
        XFER_ENTRIES as usize * MAX_ACL_PAYLOAD,
        XFER_ENTRIES as usize * DESC_SIZE,
    ];
    /// Extra 12th buffer: ACL RX mapped payloads (`128 * 1032`).
    const ACL_RX_PAYLOADS_SIZE: usize = XFER_ENTRIES as usize * MAX_ACL_PAYLOAD;

    fn all_sizes() -> [usize; 13] {
        [
            Self::SIZES[0], Self::SIZES[1], Self::SIZES[2], Self::SIZES[3], Self::SIZES[4], Self::SIZES[5],
            Self::SIZES[6], Self::SIZES[7], Self::SIZES[8], Self::SIZES[9], Self::SIZES[10], Self::SIZES[11],
            Self::ACL_RX_PAYLOADS_SIZE,
        ]
    }

    fn from_bufs(mut bufs: Vec<B>) -> Self {
        let mut next = || bufs.remove(0);
        let shared = next();
        let comp0_ctrl = CompRing::new(COMP_RING_CTRL, CTRL_COMP_ENTRIES, 0, 0, next());
        let comp1_tx_ack = CompRing::new(COMP_RING_TX_ACK, TX_ACK_COMP_ENTRIES, 0, 1000, next());
        let comp2_rx_evt = CompRing::new(COMP_RING_RX_EVT, RX_EVT_COMP_ENTRIES, MAX_EVENT_PAYLOAD, 1000, next());
        let comp3_sco_ack = CompRing::new(COMP_RING_SCO_ACK, SCO_COMP_ENTRIES, 0, 0, next());
        let comp4_sco_rx = CompRing::new(COMP_RING_SCO_RX, SCO_COMP_ENTRIES, MAX_SCO_PAYLOAD, 0, next());

        let xfer0_ctrl = XferRing::new(XFER_RING_CTRL, COMP_RING_CTRL, DB_CTRL, CTRL_XFER_ENTRIES, CTRL_MSG_SIZE, 0, 0, Some(next()), None);
        let xfer1_hci_cmd = XferRing::new(XFER_RING_HCI_CMD, COMP_RING_TX_ACK, DB_HCI_CMD, XFER_ENTRIES, MAX_EVENT_PAYLOAD, 0, 0, Some(next()), None);
        let xfer2_hci_evt = XferRing::new(XFER_RING_HCI_EVT, COMP_RING_RX_EVT, DB_HCI_EVT, XFER_ENTRIES, 0, 0, XFER_FLAG_VIRTUAL, None, None);
        let xfer3_sco_tx = XferRing::new(XFER_RING_SCO_TX, COMP_RING_SCO_ACK, DB_SCO, XFER_ENTRIES, MAX_SCO_PAYLOAD, 0, XFER_FLAG_SYNC, Some(next()), None);
        let xfer4_sco_rx = XferRing::new(XFER_RING_SCO_RX, COMP_RING_SCO_RX, DB_SCO, XFER_ENTRIES, 0, 0, XFER_FLAG_VIRTUAL | XFER_FLAG_SYNC, None, None);
        let xfer5_acl_tx = XferRing::new(XFER_RING_ACL_TX, COMP_RING_TX_ACK, DB_ACL_TX, XFER_ENTRIES, 0, MAX_ACL_PAYLOAD, 0, Some(next()), Some(next()));
        let xfer6_acl_rx = XferRing::new(XFER_RING_ACL_RX, COMP_RING_RX_EVT, DB_ACL_RX, XFER_ENTRIES, 0, MAX_ACL_PAYLOAD, 0, Some(next()), Some(next()));

        Self {
            shared,
            comp0_ctrl,
            comp1_tx_ack,
            comp2_rx_evt,
            comp3_sco_ack,
            comp4_sco_rx,
            xfer0_ctrl,
            xfer1_hci_cmd,
            xfer2_hci_evt,
            xfer3_sco_tx,
            xfer4_sco_rx,
            xfer5_acl_tx,
            xfer6_acl_rx,
            created_comp: 0,
            created_xfer: 0,
            ctrl_ops: [(0, 0); CTRL_XFER_ENTRIES as usize],
        }
    }

    fn into_bufs(self) -> Vec<B> {
        let mut out = Vec::with_capacity(13);
        out.push(self.shared);
        for cr in [self.comp0_ctrl, self.comp1_tx_ack, self.comp2_rx_evt, self.comp3_sco_ack, self.comp4_sco_rx] {
            out.push(cr.ring_buf);
        }
        for xr in [
            self.xfer0_ctrl,
            self.xfer1_hci_cmd,
            self.xfer2_hci_evt,
            self.xfer3_sco_tx,
            self.xfer4_sco_rx,
            self.xfer5_acl_tx,
            self.xfer6_acl_rx,
        ] {
            xr.into_bufs(&mut out);
        }
        out
    }

    /// Writes the exact `0x68`-byte Converged IPC Context (`docs/hw-specs/apple-m4-bcm4388-bt.md` §2.4.A).
    fn write_context(&self) -> Result<(), TransportError> {
        let shared_iova = self.shared.bus();
        let periph_iova = shared_iova + PERIPH_INFO_OFF as u64;
        let rs_iova = shared_iova + RING_STATE_OFF as u64;

        let mut c = [0u8; CTX_SIZE];
        c[0x00..0x02].copy_from_slice(&CTX_VERSION.to_le_bytes());
        c[0x02..0x04].copy_from_slice(&(CTX_SIZE as u16).to_le_bytes());
        c[0x04..0x08].copy_from_slice(&CTX_ENABLED_CAPS.to_le_bytes());
        c[0x08..0x10].copy_from_slice(&periph_iova.to_le_bytes());
        c[0x10..0x18].copy_from_slice(&(rs_iova + RS_COMP_HEADS_OFF as u64).to_le_bytes());
        c[0x18..0x20].copy_from_slice(&(rs_iova + RS_XFER_TAILS_OFF as u64).to_le_bytes());
        c[0x20..0x28].copy_from_slice(&(rs_iova + RS_COMP_TAILS_OFF as u64).to_le_bytes());
        c[0x28..0x30].copy_from_slice(&(rs_iova + RS_XFER_HEADS_OFF as u64).to_le_bytes());
        c[0x30..0x32].copy_from_slice(&(N_COMPLETION_RINGS as u16).to_le_bytes());
        c[0x32..0x34].copy_from_slice(&(N_XFER_RINGS as u16).to_le_bytes());
        c[0x34..0x3C].copy_from_slice(&self.comp0_ctrl.ring_iova().to_le_bytes());
        c[0x3C..0x44].copy_from_slice(&self.xfer0_ctrl.ring_iova().to_le_bytes());
        c[0x44..0x46].copy_from_slice(&CTRL_XFER_ENTRIES.to_le_bytes());
        c[0x46..0x48].copy_from_slice(&CTRL_COMP_ENTRIES.to_le_bytes());
        c[0x48..0x4A].copy_from_slice(&u16::from(DB_CTRL).to_le_bytes());
        c[0x4A..0x4C].copy_from_slice(&0xFFFFu16.to_le_bytes());
        c[0x4C..0x4E].copy_from_slice(&0u16.to_le_bytes());
        c[0x4E..0x50].copy_from_slice(&0u16.to_le_bytes());
        c[0x50] = 0; // control_xfer_ring_header_size
        c[0x51] = CTRL_FOOTER_WORDS; // 13 words (0x34 B)
        c[0x52] = 0; // control_completion_ring_header_size
        c[0x53] = 0; // control_completion_ring_footer_size

        let slice = DmaSlice::new(&self.shared);
        slice.write_checked(0, &c)?;
        slice.write_checked(PERIPH_INFO_OFF, &[0u8; PERIPH_INFO_SIZE])?;
        slice.write_checked(RING_STATE_OFF, &[0u8; RING_STATE_SIZE])?;
        Ok(())
    }

    fn create_comp_msg(&self, id: u16) -> [u8; CTRL_MSG_SIZE] {
        let cr = match id {
            COMP_RING_TX_ACK => &self.comp1_tx_ack,
            COMP_RING_RX_EVT => &self.comp2_rx_evt,
            COMP_RING_SCO_ACK => &self.comp3_sco_ack,
            _ => &self.comp4_sco_rx,
        };
        encode_create_comp_ring(cr.ring_id, cr.ring_iova(), cr.n_entries, cr.payload_bytes, cr.intmod_delay)
    }

    fn create_xfer_msg(&self, id: u16) -> [u8; CTRL_MSG_SIZE] {
        let xr = match id {
            XFER_RING_HCI_CMD => &self.xfer1_hci_cmd,
            XFER_RING_HCI_EVT => &self.xfer2_hci_evt,
            XFER_RING_SCO_TX => &self.xfer3_sco_tx,
            XFER_RING_SCO_RX => &self.xfer4_sco_rx,
            XFER_RING_ACL_TX => &self.xfer5_acl_tx,
            _ => &self.xfer6_acl_rx,
        };
        encode_create_xfer_ring(xr.ring_id, xr.ring_iova(), xr.n_entries, xr.comp_ring_id, xr.doorbell, xr.footer_bytes, xr.flags)
    }
}

/// Boot progress stage for live hardware diagnostics.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BcmBootStage {
    #[default]
    Otp,
    LoadFirmware,
    PreBootIdle,
    BootstageWait,
    RtiStage1,
    RtiStage2,
    CreateCompRing(u16),
    CreateXferRing(u16),
    PrepostD2h,
    PtbChunk(u32),
    HciReset,
    WriteBdAddr,
    ReadBdAddr,
    Online,
}

/// Snapshot of the last boot handshake state (populated on both success and failure).
#[derive(Clone, Debug, Default)]
pub struct BcmBootDiag {
    pub stage: BcmBootStage,
    pub fw_path: String,
    pub ptb_path: String,
    pub fw_len: u32,
    pub fw_iova: u64,
    pub boot_win_base: u64,
    pub boot_win_size: u32,
    pub rti_win_base: u64,
    pub rti_win_size: u32,
    pub ctx_iova: u64,
    pub last_bootstage: u32,
    pub last_rti_status: u32,
    pub comp_heads: [u16; N_COMPLETION_RINGS],
    pub xfer_tails: [u16; N_XFER_RINGS],
    pub ptb_chunks_sent: u32,
}

/// Counters for the OS's diagnostics.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BcmStats {
    pub cmds_sent: u32,
    pub acl_sent: u32,
    pub events_received: u32,
    pub acl_received: u32,
    /// Completions naming an unknown ring or unexpected generation/msgid.
    pub bad_completions: u32,
    /// Receive completions with invalid/zero length.
    pub rx_errors: u32,
    /// Events dropped while a boot-time command waited for its answer.
    pub boot_events_dropped: u32,
    /// Number of `.ptb` chunks uploaded.
    pub ptb_chunks_sent: u32,
}

pub struct BcmPcieTransport<M0: Mmio, M2: Mmio, A: DmaAlloc, C: Clock> {
    bar0: MmioBar<M0>,
    bar2: MmioBar<M2>,
    dma: A,
    clock: C,
    id: &'static BcmBtPciId,
    otp: OtpInfo,
    fw_path: String,
    ptb_path: String,
    bd_addr: Option<[u8; 6]>,
    confirmed_bd_addr: Option<[u8; 6]>,
    ipc: Option<Box<Ipc<A::Buf>>>,
    fw: Option<A::Buf>,
    rx_events: VecDeque<Vec<u8>>,
    rx_acl: VecDeque<Vec<u8>>,
    started: bool,
    pub stats: BcmStats,
}

/// Reads the first present non-empty firmware file matching `(id, otp, board, ext)`.
fn load_first(store: &dyn FirmwareStore, id: &BcmBtPciId, otp: &OtpInfo, board: Option<&str>, ext: &str) -> Option<(String, Vec<u8>)> {
    for path in firmware_paths_for(id, otp, board, ext) {
        if let Some(bytes) = store.load_firmware(&path) {
            if !bytes.is_empty() {
                return Some((path, bytes));
            }
        }
    }
    None
}

fn validate_dma_window(explicit: Option<(u64, u64)>, ranges: &[(u64, usize)]) -> Result<(u64, u32), TransportError> {
    if let Some((base, size)) = explicit {
        let aligned = size.min(DMA_WINDOW_MAX_SIZE) & !(DMA_WINDOW_ALIGN - 1);
        if aligned == 0 {
            return Err(TransportError::HardwareFault(FAULT_DMA));
        }
        let win_end = base.checked_add(aligned).ok_or(TransportError::HardwareFault(FAULT_DMA))?;
        for &(iova, len) in ranges {
            let end = iova.checked_add(len as u64).ok_or(TransportError::HardwareFault(FAULT_DMA))?;
            if iova < base || end > win_end {
                return Err(TransportError::HardwareFault(FAULT_DMA));
            }
        }
        return Ok((base, aligned as u32));
    }
    let mut min_iova = u64::MAX;
    let mut max_end = 0u64;
    for &(iova, len) in ranges {
        let end = iova.checked_add(len as u64).ok_or(TransportError::HardwareFault(FAULT_DMA))?;
        if iova < min_iova {
            min_iova = iova;
        }
        if end > max_end {
            max_end = end;
        }
    }
    if max_end <= DMA_WINDOW_MAX_SIZE {
        return Ok((0, DMA_WINDOW_MAX_SIZE as u32));
    }
    let base = min_iova & !(DMA_WINDOW_ALIGN - 1);
    let span = max_end.saturating_sub(base).next_multiple_of(DMA_WINDOW_ALIGN).max(DMA_WINDOW_ALIGN);
    if span > DMA_WINDOW_MAX_SIZE {
        return Err(TransportError::HardwareFault(FAULT_DMA));
    }
    Ok((base, span as u32))
}

impl<M0: Mmio, M2: Mmio, A: DmaAlloc, C: Clock> BcmPcieTransport<M0, M2, A, C> {
    /// Boots the controller (see module documentation). On failure everything allocated is freed
    /// and the chip is quiesced.
    pub fn boot(
        id: &'static BcmBtPciId,
        bar0: MmioBar<M0>,
        bar2: MmioBar<M2>,
        dma: A,
        clock: C,
        store: &dyn FirmwareStore,
        cfg: BcmBootConfig,
    ) -> Result<Self, TransportError> {
        let mut diag = BcmBootDiag::default();
        Self::boot_with_diag(id, bar0, bar2, dma, clock, store, cfg, &mut diag)
    }

    /// Like [`Self::boot`], recording detailed stage/register/IOVA telemetry in `diag` even on error.
    #[allow(clippy::too_many_arguments)]
    pub fn boot_with_diag(
        id: &'static BcmBtPciId,
        bar0: MmioBar<M0>,
        bar2: MmioBar<M2>,
        dma: A,
        clock: C,
        store: &dyn FirmwareStore,
        cfg: BcmBootConfig,
        diag: &mut BcmBootDiag,
    ) -> Result<Self, TransportError> {
        let mut t = Self {
            bar0,
            bar2,
            dma,
            clock,
            id,
            otp: OtpInfo::default(),
            fw_path: String::new(),
            ptb_path: String::new(),
            bd_addr: cfg.bd_addr.filter(bd_addr_valid),
            confirmed_bd_addr: None,
            ipc: None,
            fw: None,
            rx_events: VecDeque::new(),
            rx_acl: VecDeque::new(),
            started: false,
            stats: BcmStats::default(),
        };
        if let Err(e) = t.start(store, cfg.board_type, cfg.dma_window, diag) {
            t.snapshot_diag(diag);
            t.quiesce();
            return Err(e);
        }
        t.snapshot_diag(diag);
        Ok(t)
    }

    fn snapshot_diag(&self, diag: &mut BcmBootDiag) {
        if let Ok(bs) = self.bootstage() {
            diag.last_bootstage = bs;
        }
        if let Ok(rti) = self.rti_status() {
            diag.last_rti_status = rti;
        }
        if let Some(ipc) = self.ipc.as_ref() {
            for i in 0..N_COMPLETION_RINGS {
                if let Ok(h) = comp_head(&ipc.shared, i as u16) {
                    diag.comp_heads[i] = h;
                }
            }
            for i in 0..N_XFER_RINGS {
                if let Ok(t) = xfer_tail(&ipc.shared, i as u16) {
                    diag.xfer_tails[i] = t;
                }
            }
        }
        diag.ptb_chunks_sent = self.stats.ptb_chunks_sent;
    }

    pub fn id(&self) -> &'static BcmBtPciId {
        self.id
    }
    pub fn otp(&self) -> &OtpInfo {
        &self.otp
    }
    pub fn fw_path(&self) -> &str {
        &self.fw_path
    }
    pub fn ptb_path(&self) -> &str {
        &self.ptb_path
    }
    pub fn confirmed_bd_addr(&self) -> Option<[u8; 6]> {
        self.confirmed_bd_addr
    }
    pub fn bar0(&self) -> &MmioBar<M0> {
        &self.bar0
    }
    pub fn dma(&self) -> &A {
        &self.dma
    }
    pub fn dma_mut(&mut self) -> &mut A {
        &mut self.dma
    }
    /// Descriptors in flight on (HCI CMD TX, ACL TX, HCI EVT RX head, ACL RX head).
    pub fn in_flight(&self) -> [u32; 4] {
        self.ipc.as_ref().map_or([0; 4], |i| [
            i.xfer1_hci_cmd.in_flight_count(),
            i.xfer5_acl_tx.in_flight_count(),
            u32::from(D2H_PREPOST_HEAD),
            u32::from(D2H_PREPOST_HEAD),
        ])
    }
    /// Bitmasks of created `(completion_rings, xfer_rings)`.
    pub fn created_rings(&self) -> (u16, u16) {
        self.ipc.as_ref().map_or((0, 0), |i| (i.created_comp, i.created_xfer))
    }
    /// True when packets drained from shared Completion ring 2 await `poll_events`/`poll_acl`.
    pub fn has_pending_rx(&self) -> bool {
        !self.rx_events.is_empty() || !self.rx_acl.is_empty()
    }

    fn deadline(&self, ms: u64) -> u64 {
        self.clock.now_ns().saturating_add(ms * MS)
    }
    fn expired(&self, deadline: u64) -> bool {
        if self.clock.now_ns() >= deadline {
            return true;
        }
        self.clock.wait(POLL_STEP_NS);
        false
    }
    fn regs(&self) -> &BcmRegMap {
        &self.id.regs
    }
    fn bootstage(&self) -> Result<u32, TransportError> {
        Ok(self.bar2.r32(self.regs().bar2_bootstage)?)
    }
    fn rti_status(&self) -> Result<u32, TransportError> {
        Ok(self.bar2.r32(self.regs().bar2_rti_status)?)
    }

    fn read_otp(&self) -> Result<OtpInfo, TransportError> {
        let mut raw = [0u8; BAR0_OTP_LEN];
        let base = self.regs().bar0_otp;
        for (i, dst) in raw.iter_mut().enumerate() {
            *dst = self.bar0.r8(base + i as u32)?;
        }
        Ok(parse_otp(&raw))
    }

    fn wake_and_doorbell(&self, db_idx: u8, head: u16) -> Result<(), TransportError> {
        let r = *self.regs();
        fence(Ordering::Release);
        self.bar0.w32(r.bar0_sleep_control, SLEEP_AWAKE)?;
        self.bar0.w32(r.bar0_doorbell, doorbell_val(db_idx, head))?;
        Ok(())
    }

    fn ring_doorbell_only(&self, db_idx: u8, head: u16) -> Result<(), TransportError> {
        fence(Ordering::Release);
        self.bar0.w32(self.regs().bar0_doorbell, doorbell_val(db_idx, head))?;
        Ok(())
    }

    fn alloc(&mut self, bytes: usize) -> Result<A::Buf, TransportError> {
        let size = bytes.max(1).next_multiple_of(DMA_PAGE);
        let below_4g = !self.id.dma_64bit;
        let buf = self.dma.alloc(size, below_4g).map_err(|_| TransportError::HardwareFault(FAULT_DMA))?;
        let end = buf.bus().checked_add(size as u64);
        let ok = buf.bus() % DMA_PAGE as u64 == 0 && buf.len() >= size && end.is_some_and(|e| !below_4g || e <= 1 << 32);
        if !ok {
            self.dma.free(buf);
            return Err(TransportError::HardwareFault(FAULT_DMA));
        }
        Ok(buf)
    }

    fn start(&mut self, store: &dyn FirmwareStore, board: Option<&str>, dma_window: Option<(u64, u64)>, diag: &mut BcmBootDiag) -> Result<(), TransportError> {
        let id = self.id;
        diag.stage = BcmBootStage::Otp;
        // 1. Read BAR0 OTP to detect exact stepping (C2) and module vendor (AMKOR vs USI).
        self.otp = self.read_otp()?;

        diag.stage = BcmBootStage::LoadFirmware;
        // 2. Load and validate firmware + calibration before allocating DMA or writing registers.
        let (fw_path, bin) = load_first(store, id, &self.otp, board, "bin")
            .ok_or(TransportError::FirmwareMissing(id.generic_bin_path()))?;
        if bin.len() > FW_MAX_BYTES {
            return Err(TransportError::BadFrame);
        }
        let ptb = if id.send_ptb {
            let (ptb_path, ptb) = load_first(store, id, &self.otp, board, "ptb")
                .ok_or(TransportError::CalibrationMissing(id.generic_ptb_path()))?;
            PtbChunkIter::new(&ptb).map_err(|_| TransportError::BadFrame)?;
            diag.ptb_path = ptb_path.clone();
            self.ptb_path = ptb_path;
            Some(ptb)
        } else {
            None
        };
        diag.fw_path = fw_path.clone();
        diag.fw_len = bin.len() as u32;
        self.fw_path = fw_path;

        diag.stage = BcmBootStage::PreBootIdle;
        // 3. Pre-boot check: BOOTSTAGE == 0 and RTI_STATUS == 0 (§2.3 step 2).
        let until = self.deadline(BOOTROM_TIMEOUT_MS);
        loop {
            let bs = self.bootstage()?;
            let rti = self.rti_status()?;
            diag.last_bootstage = bs;
            diag.last_rti_status = rti;
            if bs == BOOTSTAGE_IDLE && rti == RTI_STATUS_IDLE {
                break;
            }
            if self.expired(until) {
                return Err(TransportError::HardwareFault((bs << 16) | (rti & 0xFFFF)));
            }
        }
        self.started = true;
        let r = *self.regs();

        // 4. Allocate and copy verbatim `.bin` into DMA RAM; program boot DMA window & kick ROM.
        let fw = self.alloc(bin.len())?;
        DmaSlice::new(&fw).write_checked(0, &bin)?;
        let (fw_iova, fw_len) = (fw.bus(), bin.len() as u32);
        let (boot_win_base, boot_win_size) = validate_dma_window(dma_window, &[(fw_iova, fw.len())])?;
        diag.fw_iova = fw_iova;
        diag.boot_win_base = boot_win_base;
        diag.boot_win_size = boot_win_size;
        self.fw = Some(fw);

        self.bar0.w32(r.bar0_host_window_lo, boot_win_base as u32)?;
        self.bar0.w32(r.bar0_host_window_hi, (boot_win_base >> 32) as u32)?;
        self.bar0.w32(r.bar0_host_window_size, boot_win_size)?;
        self.bar2.w32(r.bar2_fw_addr_lo, fw_iova as u32)?;
        self.bar2.w32(r.bar2_fw_addr_hi, (fw_iova >> 32) as u32)?;
        self.bar2.w32(r.bar2_fw_size, fw_len)?;
        fence(Ordering::Release);
        self.bar0.w32(r.bar0_fw_doorbell, FW_DOORBELL_KICK)?;

        diag.stage = BcmBootStage::BootstageWait;
        // 5. Wait for BOOTSTAGE 0 -> 2 (5000 ms timeout), then free firmware DMA buffer (§2.3 step 4).
        let until = self.deadline(BOOT_TIMEOUT_MS);
        loop {
            let s = self.bootstage()?;
            diag.last_bootstage = s;
            match s {
                BOOTSTAGE_RUNNING => break,
                s if s != BOOTSTAGE_IDLE && s != 1 => return Err(TransportError::HardwareFault(FAULT_RTI | (s << 8))),
                _ if self.expired(until) => return Err(TransportError::Timeout),
                _ => {}
            }
        }
        if let Some(fw) = self.fw.take() {
            self.dma.free(fw);
        }

        // 6. Allocate all IPC DMA buffers and validate runtime RTI window (§2.3 step 6).
        let sizes = Ipc::<A::Buf>::all_sizes();
        let mut bufs = Vec::with_capacity(sizes.len());
        let mut ranges = Vec::with_capacity(sizes.len());
        for size in sizes {
            match self.alloc(size) {
                Ok(b) => {
                    ranges.push((b.bus(), b.len()));
                    bufs.push(b);
                }
                Err(e) => {
                    bufs.into_iter().for_each(|b| self.dma.free(b));
                    return Err(e);
                }
            }
        }
        let (rti_win_base, rti_win_size) = match validate_dma_window(dma_window, &ranges) {
            Ok(w) => w,
            Err(e) => {
                bufs.into_iter().for_each(|b| self.dma.free(b));
                return Err(e);
            }
        };
        let ipc = Box::new(Ipc::from_bufs(bufs));
        ipc.write_context()?;
        let ctx_iova = ipc.shared.bus();
        diag.rti_win_base = rti_win_base;
        diag.rti_win_size = rti_win_size;
        diag.ctx_iova = ctx_iova;
        self.ipc = Some(ipc);

        diag.stage = BcmBootStage::RtiStage1;
        // 7. RTI Stage 1: RTI_CONTROL = 1 -> wait RTI_STATUS == 1 (§2.3 step 5).
        self.bar0.w32(r.bar0_rti_control, RTI_CTRL_STAGE1)?;
        let until = self.deadline(RTI_TIMEOUT_MS);
        loop {
            let s = self.rti_status()?;
            diag.last_rti_status = s;
            match s {
                RTI_STATUS_WINDOW_READY => break,
                s if s > RTI_STATUS_ACTIVE => return Err(TransportError::HardwareFault(FAULT_RTI | (s << 8))),
                _ if self.expired(until) => return Err(TransportError::Timeout),
                _ => {}
            }
        }

        diag.stage = BcmBootStage::RtiStage2;
        // 8. RTI Stage 2: write RTI window + Context IOVA -> RTI_CONTROL = 2 -> wait RTI_STATUS == 2 (§2.3 step 6).
        self.bar2.w32(r.bar2_rti_window_lo, rti_win_base as u32)?;
        self.bar2.w32(r.bar2_rti_window_hi, (rti_win_base >> 32) as u32)?;
        self.bar2.w32(r.bar2_rti_window_size, rti_win_size)?;
        self.bar2.w32(r.bar2_context_addr_lo, ctx_iova as u32)?;
        self.bar2.w32(r.bar2_context_addr_hi, (ctx_iova >> 32) as u32)?;
        fence(Ordering::Release);
        self.bar0.w32(r.bar0_rti_control, RTI_CTRL_STAGE2)?;
        let until = self.deadline(RTI_TIMEOUT_MS);
        loop {
            let s = self.rti_status()?;
            diag.last_rti_status = s;
            match s {
                RTI_STATUS_ACTIVE => break,
                s if s > RTI_STATUS_ACTIVE => return Err(TransportError::HardwareFault(FAULT_RTI | (s << 8))),
                _ if self.expired(until) => return Err(TransportError::Timeout),
                _ => {}
            }
        }

        // 9. Create Completion rings 1..=4, then Transfer rings 1..=6 over Control ring 0 (§2.4.F).
        for ring_id in CREATE_COMP_RINGS {
            diag.stage = BcmBootStage::CreateCompRing(ring_id);
            let msg = self.ipc.as_ref().ok_or(TransportError::NotReady)?.create_comp_msg(ring_id);
            self.ctrl_send(CTRL_OP_CREATE_COMPLETION_RING, ring_id, &msg)?;
            self.ctrl_wait(CTRL_TIMEOUT_MS)?;
        }
        for ring_id in CREATE_XFER_RINGS {
            diag.stage = BcmBootStage::CreateXferRing(ring_id);
            {
                let ipc = self.ipc.as_ref().ok_or(TransportError::NotReady)?;
                set_xfer_head(&ipc.shared, ring_id, 0)?;
                write_rs_u16(&ipc.shared, RS_XFER_TAILS_OFF + 2 * usize::from(ring_id), 0)?;
            }
            let msg = self.ipc.as_ref().ok_or(TransportError::NotReady)?.create_xfer_msg(ring_id);
            self.ctrl_send(CTRL_OP_CREATE_XFER_RING, ring_id, &msg)?;
            self.ctrl_wait(CTRL_TIMEOUT_MS)?;
        }

        diag.stage = BcmBootStage::PrepostD2h;
        // 10. Pre-populate all 128 mapped ACL RX buffers and pre-post D2H rings 2, 4, 6 (§2.4.G step 1).
        {
            let ipc = self.ipc.as_mut().ok_or(TransportError::NotReady)?;
            ipc.xfer6_acl_rx.prepopulate_d2h_buffers()?;
            for (ring_id, head_field) in [
                (XFER_RING_HCI_EVT, &mut ipc.xfer2_hci_evt.head),
                (XFER_RING_SCO_RX, &mut ipc.xfer4_sco_rx.head),
                (XFER_RING_ACL_RX, &mut ipc.xfer6_acl_rx.head),
            ] {
                *head_field = D2H_PREPOST_HEAD;
                set_xfer_head(&ipc.shared, ring_id, D2H_PREPOST_HEAD)?;
            }
        }
        for db in [DB_HCI_EVT, DB_ACL_RX] {
            self.wake_and_doorbell(db, D2H_PREPOST_HEAD)?;
        }

        // 11. Post-boot HCI sequence (§2.6): .ptb -> HCI_Reset -> Write_BD_ADDR -> Read_BD_ADDR.
        if let Some(ptb) = ptb {
            if id.ptb_chunked {
                for chunk in PtbChunkIter::new(&ptb).map_err(|_| TransportError::BadFrame)? {
                    diag.stage = BcmBootStage::PtbChunk(self.stats.ptb_chunks_sent);
                    self.boot_command(HCI_BCM_WRITE_PTB, &chunk)?;
                    self.stats.ptb_chunks_sent += 1;
                }
            } else {
                diag.stage = BcmBootStage::PtbChunk(0);
                self.boot_command(HCI_BCM_WRITE_PTB_4377, &ptb)?;
                self.stats.ptb_chunks_sent += 1;
            }
        }
        diag.stage = BcmBootStage::HciReset;
        self.boot_command(HCI_RESET, &[])?;
        if let Some(addr) = self.bd_addr {
            diag.stage = BcmBootStage::WriteBdAddr;
            self.boot_command(HCI_BCM_WRITE_BD_ADDR, &addr)?;
        }
        diag.stage = BcmBootStage::ReadBdAddr;
        if let Ok(ret) = self.boot_command_ret(HCI_READ_BD_ADDR, &[]) {
            if ret.len() >= 7 && ret[0] == 0 {
                let mut a = [0u8; 6];
                a.copy_from_slice(&ret[1..7]);
                self.confirmed_bd_addr = Some(a);
            }
        }
        diag.stage = BcmBootStage::Online;
        Ok(())
    }

    fn ctrl_send(&mut self, op: u8, ring_id: u16, payload: &[u8; CTRL_MSG_SIZE]) -> Result<(), TransportError> {
        let new_head = {
            let ipc = self.ipc.as_mut().ok_or(TransportError::NotReady)?;
            let tail = xfer_tail(&ipc.shared, XFER_RING_CTRL)?;
            let Some((msgid, head)) = ipc.xfer0_ctrl.push_h2d(tail, payload)? else {
                return Err(TransportError::QueueFull);
            };
            ipc.ctrl_ops[usize::from(msgid)] = (op, ring_id);
            set_xfer_head(&ipc.shared, XFER_RING_CTRL, head)?;
            head
        };
        self.wake_and_doorbell(DB_CTRL, new_head)
    }

    fn ctrl_wait(&mut self, ms: u64) -> Result<(), TransportError> {
        let until = self.deadline(ms);
        loop {
            let idle = {
                let ipc = self.ipc.as_mut().ok_or(TransportError::NotReady)?;
                let head = comp_head(&ipc.shared, COMP_RING_CTRL)?;
                if head >= ipc.comp0_ctrl.n_entries {
                    return Err(TransportError::HardwareFault(FAULT_RING));
                }
                fence(Ordering::Acquire);
                let mut consumed = 0usize;
                while ipc.comp0_ctrl.tail != head {
                    let e = ipc.comp0_ctrl.read_entry(ipc.comp0_ctrl.tail)?;
                    if e.ring_id != XFER_RING_CTRL {
                        self.stats.bad_completions += 1;
                    } else if let Some(msgid) = ipc.xfer0_ctrl.release(e.msg_id) {
                        match ipc.ctrl_ops[usize::from(msgid)] {
                            (CTRL_OP_CREATE_COMPLETION_RING, r) => ipc.created_comp |= 1 << r,
                            (CTRL_OP_CREATE_XFER_RING, r) => ipc.created_xfer |= 1 << r,
                            (CTRL_OP_DESTROY_COMPLETION_RING, r) => ipc.created_comp &= !(1 << r),
                            (CTRL_OP_DESTROY_XFER_RING, r) => ipc.created_xfer &= !(1 << r),
                            _ => {}
                        }
                    } else {
                        self.stats.bad_completions += 1;
                    }
                    ipc.comp0_ctrl.tail = (ipc.comp0_ctrl.tail + 1) % ipc.comp0_ctrl.n_entries;
                    consumed += 1;
                }
                if consumed > 0 {
                    set_comp_tail(&ipc.shared, COMP_RING_CTRL, ipc.comp0_ctrl.tail)?;
                }
                ipc.xfer0_ctrl.in_flight == 0
            };
            if idle {
                return Ok(());
            }
            if self.expired(until) {
                return Err(TransportError::Timeout);
            }
        }
    }

    /// Reaps TX completions from shared Completion ring `1` (serves both HCI CMD `1` and ACL TX `5`).
    fn reap_tx_completions(&mut self) -> Result<(), TransportError> {
        let ipc = self.ipc.as_mut().ok_or(TransportError::NotReady)?;
        let head = comp_head(&ipc.shared, COMP_RING_TX_ACK)?;
        if head >= ipc.comp1_tx_ack.n_entries {
            return Err(TransportError::HardwareFault(FAULT_RING));
        }
        fence(Ordering::Acquire);
        let mut consumed = 0usize;
        while ipc.comp1_tx_ack.tail != head {
            let e = ipc.comp1_tx_ack.read_entry(ipc.comp1_tx_ack.tail)?;
            let ok = match e.ring_id {
                XFER_RING_HCI_CMD => ipc.xfer1_hci_cmd.release(e.msg_id).is_some(),
                XFER_RING_ACL_TX => ipc.xfer5_acl_tx.release(e.msg_id).is_some(),
                _ => false,
            };
            if !ok {
                self.stats.bad_completions += 1;
            }
            ipc.comp1_tx_ack.tail = (ipc.comp1_tx_ack.tail + 1) % ipc.comp1_tx_ack.n_entries;
            consumed += 1;
        }
        if consumed > 0 {
            set_comp_tail(&ipc.shared, COMP_RING_TX_ACK, ipc.comp1_tx_ack.tail)?;
        }
        Ok(())
    }

    /// Drains shared Completion ring `2` (serves both HCI EVT `2` inline and ACL RX `6` mapped),
    /// buffering into `rx_events` / `rx_acl` and replenishing the D2H transfer ring heads.
    fn drain_rx_completions(&mut self) -> Result<(), TransportError> {
        let mut replenish_evt: Option<u16> = None;
        let mut replenish_acl: Option<u16> = None;
        {
            let ipc = self.ipc.as_mut().ok_or(TransportError::NotReady)?;
            let head = comp_head(&ipc.shared, COMP_RING_RX_EVT)?;
            if head >= ipc.comp2_rx_evt.n_entries {
                return Err(TransportError::HardwareFault(FAULT_RING));
            }
            fence(Ordering::Acquire);
            let mut consumed = 0usize;
            while ipc.comp2_rx_evt.tail != head {
                let at = ipc.comp2_rx_evt.tail;
                let e = ipc.comp2_rx_evt.read_entry(at)?;
                match e.ring_id {
                    XFER_RING_HCI_EVT => {
                        let len = e.len as usize;
                        if len == 0 || len > MAX_EVENT_PAYLOAD {
                            self.stats.rx_errors += 1;
                        } else {
                            let mut pkt = alloc::vec![0u8; len];
                            ipc.comp2_rx_evt.read_footer(at, &mut pkt)?;
                            self.rx_events.push_back(pkt);
                            self.stats.events_received += 1;
                        }
                        ipc.xfer2_hci_evt.head = (ipc.xfer2_hci_evt.head + 1) % ipc.xfer2_hci_evt.n_entries;
                        replenish_evt = Some(ipc.xfer2_hci_evt.head);
                    }
                    XFER_RING_ACL_RX => {
                        let len = e.len as usize;
                        let gen = (e.msg_id >> 8) as u8;
                        let msgid = (e.msg_id & 0xFF) as u8;
                        if e.flags & ENTRY_FLAG_PAYLOAD_MAPPED != 0 {
                            if gen != ipc.xfer6_acl_rx.generation || u16::from(msgid) >= ipc.xfer6_acl_rx.n_entries {
                                self.stats.bad_completions += 1;
                            } else if len == 0 || len > MAX_ACL_PAYLOAD {
                                self.stats.rx_errors += 1;
                            } else {
                                let mut pkt = alloc::vec![0u8; len];
                                ipc.xfer6_acl_rx.read_mapped_payload(msgid, &mut pkt)?;
                                self.rx_acl.push_back(pkt);
                                self.stats.acl_received += 1;
                            }
                        } else if len == 0 || len > MAX_EVENT_PAYLOAD {
                            self.stats.rx_errors += 1;
                        } else {
                            let mut pkt = alloc::vec![0u8; len];
                            ipc.comp2_rx_evt.read_footer(at, &mut pkt)?;
                            self.rx_acl.push_back(pkt);
                            self.stats.acl_received += 1;
                        }
                        ipc.xfer6_acl_rx.head = (ipc.xfer6_acl_rx.head + 1) % ipc.xfer6_acl_rx.n_entries;
                        replenish_acl = Some(ipc.xfer6_acl_rx.head);
                    }
                    _ => {
                        self.stats.bad_completions += 1;
                    }
                }
                ipc.comp2_rx_evt.tail = (at + 1) % ipc.comp2_rx_evt.n_entries;
                consumed += 1;
            }
            if consumed > 0 {
                set_comp_tail(&ipc.shared, COMP_RING_RX_EVT, ipc.comp2_rx_evt.tail)?;
            }
            if let Some(h) = replenish_evt {
                set_xfer_head(&ipc.shared, XFER_RING_HCI_EVT, h)?;
            }
            if let Some(h) = replenish_acl {
                set_xfer_head(&ipc.shared, XFER_RING_ACL_RX, h)?;
            }
        }
        if let Some(h) = replenish_evt {
            self.ring_doorbell_only(DB_HCI_EVT, h)?;
        }
        if let Some(h) = replenish_acl {
            self.ring_doorbell_only(DB_ACL_RX, h)?;
        }
        Ok(())
    }

    fn send(&mut self, acl: bool, pkt: &[u8]) -> Result<bool, TransportError> {
        let max_len = if acl { MAX_ACL_PAYLOAD } else { MAX_EVENT_PAYLOAD };
        if pkt.is_empty() || pkt.len() > max_len {
            return Err(TransportError::BadFrame);
        }
        self.reap_tx_completions()?;
        let pushed = {
            let ipc = self.ipc.as_mut().ok_or(TransportError::NotReady)?;
            let ring_id = if acl { XFER_RING_ACL_TX } else { XFER_RING_HCI_CMD };
            let tail = xfer_tail(&ipc.shared, ring_id)?;
            let ring = if acl { &mut ipc.xfer5_acl_tx } else { &mut ipc.xfer1_hci_cmd };
            match ring.push_h2d(tail, pkt)? {
                Some((_, head)) => {
                    set_xfer_head(&ipc.shared, ring_id, head)?;
                    Some((ring.doorbell, head))
                }
                None => None,
            }
        };
        let Some((db, head)) = pushed else {
            return Ok(false);
        };
        self.wake_and_doorbell(db, head)?;
        if acl {
            self.stats.acl_sent += 1;
        } else {
            self.stats.cmds_sent += 1;
        }
        Ok(true)
    }

    fn boot_command(&mut self, opcode: u16, params: &[u8]) -> Result<(), TransportError> {
        let ret = self.boot_command_ret(opcode, params)?;
        match ret.first().copied().unwrap_or(0) {
            0 => Ok(()),
            status => Err(TransportError::HardwareFault((u32::from(opcode) << 16) | u32::from(status))),
        }
    }

    fn boot_command_ret(&mut self, opcode: u16, params: &[u8]) -> Result<Vec<u8>, TransportError> {
        self.send_cmd(&command_packet(opcode, params))?;
        let mut answer: Option<Vec<u8>> = None;
        for _ in 0..BOOT_CMD_MAX_EVENTS {
            let mut dropped = 0u32;
            let got = self.poll_events(CMD_TIMEOUT_MS, 1, &mut |e| match parse_event(e) {
                Some(HciEvent::CommandComplete { opcode: op, ret }) if op == opcode => answer = Some(ret.to_vec()),
                _ => dropped += 1,
            })?;
            self.stats.boot_events_dropped += dropped;
            if let Some(ret) = answer {
                return Ok(ret);
            }
            if got == 0 {
                return Err(TransportError::Timeout);
            }
        }
        Err(TransportError::Timeout)
    }

    fn poll_queue(&mut self, acl: bool, timeout_ms: u32, max: usize, out: &mut dyn FnMut(&[u8])) -> Result<usize, TransportError> {
        let until = self.deadline(u64::from(timeout_ms));
        loop {
            self.reap_tx_completions()?;
            self.drain_rx_completions()?;
            let mut n = 0usize;
            while n < max {
                let pkt = if acl { self.rx_acl.pop_front() } else { self.rx_events.pop_front() };
                let Some(pkt) = pkt else { break };
                out(&pkt);
                n += 1;
            }
            if n > 0 || max == 0 || timeout_ms == 0 || self.expired(until) {
                return Ok(n);
            }
        }
    }

    /// Destroys transfer rings `6..=1`, then completion rings `4..=1` over Control ring `0`,
    /// writes `SLEEP_QUIESCE` (`3`), and frees every DMA buffer. Idempotent; `Drop` calls it.
    pub fn quiesce(&mut self) {
        if self.started {
            if let Some((created_comp, created_xfer)) = self.ipc.as_ref().map(|i| (i.created_comp, i.created_xfer)) {
                for &r in CREATE_XFER_RINGS.iter().rev() {
                    if created_xfer & (1 << r) != 0 {
                        let msg = encode_destroy_ring(false, r);
                        if self.ctrl_send(CTRL_OP_DESTROY_XFER_RING, r, &msg).is_err() {
                            break;
                        }
                    }
                }
                let _ = self.ctrl_wait(DESTROY_TIMEOUT_MS);
                for &r in CREATE_COMP_RINGS.iter().rev() {
                    if created_comp & (1 << r) != 0 {
                        let msg = encode_destroy_ring(true, r);
                        if self.ctrl_send(CTRL_OP_DESTROY_COMPLETION_RING, r, &msg).is_err() {
                            break;
                        }
                    }
                }
                let _ = self.ctrl_wait(DESTROY_TIMEOUT_MS);
            }
            let _ = self.bar0.w32(self.regs().bar0_sleep_control, SLEEP_QUIESCE);
            self.started = false;
        }
        if let Some(ipc) = self.ipc.take() {
            for buf in (*ipc).into_bufs() {
                self.dma.free(buf);
            }
        }
        if let Some(fw) = self.fw.take() {
            self.dma.free(fw);
        }
        self.rx_events.clear();
        self.rx_acl.clear();
    }
}

impl<M0: Mmio, M2: Mmio, A: DmaAlloc, C: Clock> Drop for BcmPcieTransport<M0, M2, A, C> {
    fn drop(&mut self) {
        self.quiesce();
    }
}

impl<M0: Mmio, M2: Mmio, A: DmaAlloc, C: Clock> HciTransport for BcmPcieTransport<M0, M2, A, C> {
    fn send_cmd(&mut self, pkt: &[u8]) -> Result<(), TransportError> {
        match self.send(false, pkt)? {
            true => Ok(()),
            false => Err(TransportError::QueueFull),
        }
    }

    fn send_acl(&mut self, pkt: &[u8]) -> Result<bool, TransportError> {
        self.send(true, pkt)
    }

    fn poll_events(&mut self, timeout_ms: u32, max_packets: usize, on_event: &mut dyn FnMut(&[u8])) -> Result<usize, TransportError> {
        self.poll_queue(false, timeout_ms, max_packets, on_event)
    }

    fn poll_acl(&mut self, timeout_ms: u32, max_packets: usize, on_acl: &mut dyn FnMut(&[u8])) -> Result<usize, TransportError> {
        self.poll_queue(true, timeout_ms, max_packets, on_acl)
    }

    fn preferred_bd_addr(&self) -> Option<[u8; 6]> {
        self.bd_addr
    }

    fn needs_hci_reset(&self) -> bool {
        // `boot()` already uploaded `.ptb`, ran `HCI_Reset`, and programmed `BD_ADDR` after reset.
        false
    }
}
