//! HCI over the Broadcom PCIe Bluetooth function of Apple's combo chips (BCM4377/4378/4387/4388,
//! [`super::bcm_pcie_regs`]): a clean-room IPC transport in safe Rust.
//!
//! The kernel's `apple,pcie` + DART layer hands over four seams: BAR0 and BAR2 as bounded
//! [`MmioBar`]s, a [`DmaAlloc`] whose buffers are DART-mapped 16 KiB pages (their IOVA is
//! [`DmaMem::bus`]), and a [`Clock`]. [`BcmPcieTransport::boot`] then:
//!
//! 1. reads `<stem>[-<board>].bin` (and `.ptb` where the chip needs calibration) from the
//!    [`FirmwareStore`]; a missing file is an error that names it, and nothing is touched;
//! 2. waits for the boot ROM ([`BOOTSTAGE_WAIT_FW`]), lays out the IPC context, ring state and
//!    rings in DMA memory, names the firmware buffer in BAR2 and rings the firmware doorbell;
//! 3. once the firmware runs ([`BOOTSTAGE_FW_RUNNING`]), creates the eight HCI rings over the
//!    control ring, posts every receive slot, and sends `HCI_Reset`, the `.ptb` in
//!    `HCI_BCM_WRITE_PTB` chunks and the device tree's address with `HCI_BCM_WRITE_BD_ADDR`.
//!
//! Rings: a [`MsgRing`] carries 16-byte transfer descriptors whose `msg_id` is the payload slot,
//! tracked in a 64-bit `in_flight` mask (O(1) slot allocation and release, no scan); a
//! [`CompletionRing`] carries the device's 16-byte completions. Ring indices run modulo the
//! ring size, so a ring holds at most `n_entries - 1` descriptors. The shared ring state is one
//! `head: u16, tail: u16` per ring; the host writes the tails of its rings and the heads of the
//! completion rings, the device the rest. A `Release` fence orders descriptors and ring state
//! before each doorbell; an `Acquire` fence orders the ring state read before the completions.
//! Every value the device writes (indices, slot ids, lengths) is checked before use.
//!
//! [`BcmPcieTransport::quiesce`] (and `Drop`) masks interrupts, destroys the rings (bounded
//! wait), puts the chip to sleep, and only then frees every DMA buffer.
//!
//! Cost per poll: one ring state read plus one descriptor read and one payload copy per packet.
//! DMA footprint: 25 pages of 16 KiB (400 KiB), the firmware buffer apart.
#![forbid(unsafe_code)]

use super::bcm_pcie_regs::*;
use super::hci::{command_packet, le16, parse_event, HciEvent, HCI_BCM_WRITE_BD_ADDR, HCI_BCM_WRITE_PTB, HCI_RESET};
use super::transport::{HciTransport, TransportError};
use crate::firmware::FirmwareStore;
use alloc::vec::Vec;
use core::sync::atomic::{fence, Ordering};
use makepad_os_core::apple_pcie_adt::AdtPcieBluetooth;
use makepad_os_core::drv::{Clock, DmaAlloc, DmaFault, DmaMem, DmaSlice, Mmio, MmioBar, MmioFault};

/// The DART page: every DMA buffer is a whole number of these, aligned to one.
pub const DMA_PAGE: usize = 16384;
pub const MAX_RINGS: usize = 16;

pub const RING_CTRL_TX: u16 = 0;
pub const RING_CTRL_CMPL: u16 = 1;
pub const RING_HCI_CMD_TX: u16 = 2;
pub const RING_HCI_CMD_CMPL: u16 = 3;
pub const RING_HCI_EVT_RX: u16 = 4;
pub const RING_HCI_EVT_CMPL: u16 = 5;
pub const RING_ACL_TX: u16 = 6;
pub const RING_ACL_TX_CMPL: u16 = 7;
pub const RING_ACL_RX: u16 = 8;
pub const RING_ACL_RX_CMPL: u16 = 9;

pub const CTRL_ENTRIES: u16 = 16;
pub const CTRL_MSG_SIZE: usize = 32;
pub const CMD_ENTRIES: u16 = 32;
pub const CMD_SLOT: usize = 288;
pub const EVT_ENTRIES: u16 = 64;
pub const EVT_SLOT: usize = 288;
pub const ACL_ENTRIES: u16 = 64;
pub const ACL_SLOT: usize = 1088;
/// Transfer and completion descriptors.
pub const DESC_SIZE: usize = 16;

/// The shared page: the IPC context at 0, the ring state array after it.
pub const CTX_SIZE: usize = 64;
pub const RING_STATE_OFF: usize = 0x40;
pub const SCRATCH_SIZE: usize = DMA_PAGE;

pub const CTRL_OP_CREATE_TX_RING: u8 = 0x01;
pub const CTRL_OP_CREATE_RX_RING: u8 = 0x02;
pub const CTRL_OP_CREATE_CMPL_RING: u8 = 0x03;
pub const CTRL_OP_DESTROY_RING: u8 = 0x04;
pub const DESC_FLAG_EOP: u16 = 1 << 0;

/// Interrupt mask bits: one per ring.
pub const INT_MASK_RINGS: u32 = (1 << MAX_RINGS) - 1;

/// [`TransportError::HardwareFault`] codes besides the boot stage and the HCI status.
pub const FAULT_DMA: u32 = 0xD3A0_0001;
pub const FAULT_MMIO: u32 = 0xD3A0_0002;
/// The device wrote a ring index outside its ring.
pub const FAULT_RING: u32 = 0xD3A0_0003;
/// A control ring request the firmware refused (`| status`).
pub const FAULT_CTRL: u32 = 0xC7A1_0000;

const MS: u64 = 1_000_000;
const POLL_STEP_NS: u64 = 100_000;
const BOOTROM_TIMEOUT_MS: u64 = 100;
const BOOT_TIMEOUT_MS: u64 = 2_000;
const CTRL_TIMEOUT_MS: u64 = 100;
/// The bounded wait for ring destruction while quiescing.
const DESTROY_TIMEOUT_MS: u64 = 50;
const CMD_TIMEOUT_MS: u32 = 200;
/// Events a boot-time command answer may come behind.
const BOOT_CMD_MAX_EVENTS: usize = 32;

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

/// What the device tree says about this controller.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BcmBootConfig<'a> {
    /// `brcm,board-type`: picks `<stem>-<board>.bin/.ptb` before the generic files.
    pub board_type: Option<&'a str>,
    /// The controller address, least significant byte first as HCI carries it.
    pub bd_addr: Option<[u8; 6]>,
}

impl<'a> BcmBootConfig<'a> {
    /// The board type and address of an `apple_pcie_adt` Bluetooth node (whose address is kept
    /// most significant byte first, as the device tree stores it).
    pub fn from_adt(bt: &'a AdtPcieBluetooth) -> Self {
        Self { board_type: bt.board_type(), bd_addr: bt.bd_addr.map(|mut a| { a.reverse(); a }) }
    }
}

/// A usable controller address (HCI order): not all zero, not all ones, not a group address.
pub fn bd_addr_valid(a: &[u8; 6]) -> bool {
    *a != [0; 6] && *a != [0xFF; 6] && a[5] & 1 == 0
}

/// One device completion (16 bytes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CompletionEntry {
    pub msg_id: u16,
    pub ring_id: u16,
    pub len: u32,
    pub status: u16,
    pub flags: u16,
}

impl CompletionEntry {
    pub fn decode(b: &[u8; DESC_SIZE]) -> Self {
        Self { msg_id: le16(b, 0), ring_id: le16(b, 2), len: u32::from_le_bytes([b[4], b[5], b[6], b[7]]), status: le16(b, 8), flags: le16(b, 10) }
    }
    pub fn encode(&self) -> [u8; DESC_SIZE] {
        let mut b = [0; DESC_SIZE];
        b[0..2].copy_from_slice(&self.msg_id.to_le_bytes());
        b[2..4].copy_from_slice(&self.ring_id.to_le_bytes());
        b[4..8].copy_from_slice(&self.len.to_le_bytes());
        b[8..10].copy_from_slice(&self.status.to_le_bytes());
        b[10..12].copy_from_slice(&self.flags.to_le_bytes());
        b
    }
}

/// A transfer descriptor (16 bytes): `msg_id`, flags, length (TX: the packet; RX: the slot's
/// capacity), the payload slot's IOVA.
pub fn transfer_entry(msg_id: u16, flags: u16, len: u32, iova: u64) -> [u8; DESC_SIZE] {
    let mut b = [0; DESC_SIZE];
    b[0..2].copy_from_slice(&msg_id.to_le_bytes());
    b[2..4].copy_from_slice(&flags.to_le_bytes());
    b[4..8].copy_from_slice(&len.to_le_bytes());
    b[8..16].copy_from_slice(&iova.to_le_bytes());
    b
}

/// A control ring message (32 bytes).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CtrlMsg {
    pub op: u8,
    pub flags: u8,
    pub tag: u16,
    pub ring_id: u16,
    pub cmpl_ring_id: u16,
    pub n_entries: u16,
    pub entry_size: u16,
    pub msi_vector: u16,
    pub ring_iova: u64,
    pub payload_mtu: u32,
}

impl CtrlMsg {
    pub fn encode(&self) -> [u8; CTRL_MSG_SIZE] {
        let mut b = [0; CTRL_MSG_SIZE];
        b[0] = self.op;
        b[1] = self.flags;
        for (at, v) in [(2, self.tag), (4, self.ring_id), (6, self.cmpl_ring_id), (8, self.n_entries), (10, self.entry_size), (12, self.msi_vector)] {
            b[at..at + 2].copy_from_slice(&v.to_le_bytes());
        }
        b[16..24].copy_from_slice(&self.ring_iova.to_le_bytes());
        b[24..28].copy_from_slice(&self.payload_mtu.to_le_bytes());
        b
    }
    pub fn decode(b: &[u8; CTRL_MSG_SIZE]) -> Self {
        let w = |at| le16(b, at);
        Self {
            op: b[0], flags: b[1], tag: w(2), ring_id: w(4), cmpl_ring_id: w(6), n_entries: w(8), entry_size: w(10), msi_vector: w(12),
            ring_iova: u64::from_le_bytes(b[16..24].try_into().unwrap_or([0; 8])), payload_mtu: u32::from_le_bytes(b[24..28].try_into().unwrap_or([0; 4])),
        }
    }
}

/// A ring the host produces into: transfer descriptors (or control messages) and, for HCI
/// rings, one payload slot per entry. `n_entries` is a power of two in `16..=64`.
pub struct MsgRing<B: DmaMem> {
    pub ring_id: u16,
    pub cmpl_ring_id: u16,
    n_entries: u16,
    slot_stride: usize,
    desc_size: usize,
    desc_buf: B,
    payload_buf: Option<B>,
    /// The occupied `msg_id`s.
    in_flight: u64,
    tail: u16,
}

impl<B: DmaMem> MsgRing<B> {
    fn new(ring_id: u16, cmpl_ring_id: u16, n_entries: u16, desc_size: usize, slot_stride: usize, desc_buf: B, payload_buf: Option<B>) -> Self {
        debug_assert!(n_entries.is_power_of_two() && (16..=64).contains(&n_entries));
        Self { ring_id, cmpl_ring_id, n_entries, slot_stride, desc_size, desc_buf, payload_buf, in_flight: 0, tail: 0 }
    }
    pub fn n_entries(&self) -> u16 {
        self.n_entries
    }
    pub fn slot_stride(&self) -> usize {
        self.slot_stride
    }
    /// Descriptors the ring holds at once.
    pub fn capacity(&self) -> u32 {
        u32::from(self.n_entries) - 1
    }
    pub fn in_flight(&self) -> u32 {
        self.in_flight.count_ones()
    }
    pub fn tail(&self) -> u16 {
        self.tail
    }
    pub fn desc_iova(&self) -> u64 {
        self.desc_buf.bus()
    }
    fn mask(&self) -> u64 {
        if self.n_entries >= 64 { u64::MAX } else { (1u64 << self.n_entries) - 1 }
    }
    /// The lowest free slot, while the ring has room.
    fn free_slot(&self) -> Option<u16> {
        if self.in_flight() >= self.capacity() {
            return None;
        }
        let free = !self.in_flight & self.mask();
        (free != 0).then(|| free.trailing_zeros() as u16)
    }
    fn slot_iova(&self, msg_id: u16) -> u64 {
        self.payload_buf.as_ref().map_or(0, |p| p.bus() + (usize::from(msg_id) * self.slot_stride) as u64)
    }
    /// Writes `desc` at the tail for slot `msg_id`; returns the new tail.
    fn post_raw(&mut self, msg_id: u16, desc: &[u8]) -> Result<u16, TransportError> {
        DmaSlice::new(&self.desc_buf).write_checked(usize::from(self.tail) * self.desc_size, desc)?;
        self.in_flight |= 1 << msg_id;
        self.tail = (self.tail + 1) % self.n_entries;
        Ok(self.tail)
    }
    /// Posts slot `msg_id` with `len` bytes (TX) or its capacity (RX).
    fn post(&mut self, msg_id: u16, len: usize) -> Result<u16, TransportError> {
        let desc = transfer_entry(msg_id, DESC_FLAG_EOP, len as u32, self.slot_iova(msg_id));
        self.post_raw(msg_id, &desc)
    }
    fn payload(&self) -> Result<DmaSlice<'_, B>, TransportError> {
        Ok(DmaSlice::new(self.payload_buf.as_ref().ok_or(TransportError::NotReady)?))
    }
    fn write_payload(&self, msg_id: u16, data: &[u8]) -> Result<(), TransportError> {
        Ok(self.payload()?.write_checked(usize::from(msg_id) * self.slot_stride, data)?)
    }
    fn read_payload(&self, msg_id: u16, dst: &mut [u8]) -> Result<(), TransportError> {
        Ok(self.payload()?.read_checked(usize::from(msg_id) * self.slot_stride, dst)?)
    }
    /// Frees slot `msg_id`; `false` for an id that was not in flight (a device error).
    fn release(&mut self, msg_id: u16) -> bool {
        if msg_id >= self.n_entries || self.in_flight & 1 << msg_id == 0 {
            return false;
        }
        self.in_flight &= !(1 << msg_id);
        true
    }
    fn into_bufs(self) -> (B, Option<B>) {
        (self.desc_buf, self.payload_buf)
    }
}

/// A ring the device produces completions into.
pub struct CompletionRing<B: DmaMem> {
    pub ring_id: u16,
    n_entries: u16,
    desc_buf: B,
    head: u16,
}

impl<B: DmaMem> CompletionRing<B> {
    fn new(ring_id: u16, n_entries: u16, desc_buf: B) -> Self {
        Self { ring_id, n_entries, desc_buf, head: 0 }
    }
    pub fn n_entries(&self) -> u16 {
        self.n_entries
    }
    pub fn head(&self) -> u16 {
        self.head
    }
    pub fn desc_iova(&self) -> u64 {
        self.desc_buf.bus()
    }
    fn entry(&self, at: u16) -> Result<CompletionEntry, TransportError> {
        let mut b = [0; DESC_SIZE];
        DmaSlice::new(&self.desc_buf).read_checked(usize::from(at) * DESC_SIZE, &mut b)?;
        Ok(CompletionEntry::decode(&b))
    }
}

fn ring_state<B: DmaMem>(shared: &B, ring: u16) -> Result<(u16, u16), TransportError> {
    let mut b = [0; 4];
    DmaSlice::new(shared).read_checked(RING_STATE_OFF + 4 * usize::from(ring), &mut b)?;
    Ok((le16(&b, 0), le16(&b, 2)))
}

fn set_ring_state<B: DmaMem>(shared: &B, ring: u16, tail: bool, v: u16) -> Result<(), TransportError> {
    Ok(DmaSlice::new(shared).write_checked(RING_STATE_OFF + 4 * usize::from(ring) + if tail { 2 } else { 0 }, &v.to_le_bytes())?)
}

/// Takes the completions the device has written since the last call, at most `max`, and hands
/// each to `each`; then publishes the new head. Returns how many were taken.
fn reap<B: DmaMem>(shared: &B, cr: &mut CompletionRing<B>, max: usize, each: &mut dyn FnMut(CompletionEntry) -> Result<(), TransportError>) -> Result<usize, TransportError> {
    let (_, tail) = ring_state(shared, cr.ring_id)?;
    if tail >= cr.n_entries {
        return Err(TransportError::HardwareFault(FAULT_RING));
    }
    fence(Ordering::Acquire);
    let mut n = 0;
    while cr.head != tail && n < max {
        each(cr.entry(cr.head)?)?;
        cr.head = (cr.head + 1) % cr.n_entries;
        n += 1;
    }
    if n > 0 {
        set_ring_state(shared, cr.ring_id, false, cr.head)?;
    }
    Ok(n)
}

/// Every DMA buffer of a running controller.
struct Ipc<B: DmaMem> {
    /// The IPC context and the ring state array.
    shared: B,
    scratch: B,
    ctrl: MsgRing<B>,
    ctrl_cmpl: CompletionRing<B>,
    cmd: MsgRing<B>,
    cmd_cmpl: CompletionRing<B>,
    evt: MsgRing<B>,
    evt_cmpl: CompletionRing<B>,
    acl_tx: MsgRing<B>,
    acl_tx_cmpl: CompletionRing<B>,
    acl_rx: MsgRing<B>,
    acl_rx_cmpl: CompletionRing<B>,
    /// Rings the firmware has created (bit per ring id).
    created: u32,
    /// The status of the last refused control request.
    ctrl_error: Option<u16>,
    /// What each control slot asked for: (op, ring).
    ctrl_ops: [(u8, u16); CTRL_ENTRIES as usize],
}

impl<B: DmaMem> Ipc<B> {
    /// The buffer sizes, in the order [`Ipc::from_bufs`] takes them.
    const SIZES: [usize; 16] = [
        CTX_SIZE + 4 * MAX_RINGS, SCRATCH_SIZE,
        CTRL_ENTRIES as usize * CTRL_MSG_SIZE, CTRL_ENTRIES as usize * DESC_SIZE,
        CMD_ENTRIES as usize * DESC_SIZE, CMD_ENTRIES as usize * CMD_SLOT, CMD_ENTRIES as usize * DESC_SIZE,
        EVT_ENTRIES as usize * DESC_SIZE, EVT_ENTRIES as usize * EVT_SLOT, EVT_ENTRIES as usize * DESC_SIZE,
        ACL_ENTRIES as usize * DESC_SIZE, ACL_ENTRIES as usize * ACL_SLOT, ACL_ENTRIES as usize * DESC_SIZE,
        ACL_ENTRIES as usize * DESC_SIZE, ACL_ENTRIES as usize * ACL_SLOT, ACL_ENTRIES as usize * DESC_SIZE,
    ];

    fn from_bufs(mut bufs: Vec<B>) -> Self {
        let mut next = || bufs.remove(0);
        let (shared, scratch) = (next(), next());
        let ctrl = MsgRing::new(RING_CTRL_TX, RING_CTRL_CMPL, CTRL_ENTRIES, CTRL_MSG_SIZE, 0, next(), None);
        let ctrl_cmpl = CompletionRing::new(RING_CTRL_CMPL, CTRL_ENTRIES, next());
        let cmd = MsgRing::new(RING_HCI_CMD_TX, RING_HCI_CMD_CMPL, CMD_ENTRIES, DESC_SIZE, CMD_SLOT, next(), Some(next()));
        let cmd_cmpl = CompletionRing::new(RING_HCI_CMD_CMPL, CMD_ENTRIES, next());
        let evt = MsgRing::new(RING_HCI_EVT_RX, RING_HCI_EVT_CMPL, EVT_ENTRIES, DESC_SIZE, EVT_SLOT, next(), Some(next()));
        let evt_cmpl = CompletionRing::new(RING_HCI_EVT_CMPL, EVT_ENTRIES, next());
        let acl_tx = MsgRing::new(RING_ACL_TX, RING_ACL_TX_CMPL, ACL_ENTRIES, DESC_SIZE, ACL_SLOT, next(), Some(next()));
        let acl_tx_cmpl = CompletionRing::new(RING_ACL_TX_CMPL, ACL_ENTRIES, next());
        let acl_rx = MsgRing::new(RING_ACL_RX, RING_ACL_RX_CMPL, ACL_ENTRIES, DESC_SIZE, ACL_SLOT, next(), Some(next()));
        let acl_rx_cmpl = CompletionRing::new(RING_ACL_RX_CMPL, ACL_ENTRIES, next());
        Self { shared, scratch, ctrl, ctrl_cmpl, cmd, cmd_cmpl, evt, evt_cmpl, acl_tx, acl_tx_cmpl, acl_rx, acl_rx_cmpl, created: 0, ctrl_error: None, ctrl_ops: [(0, 0); CTRL_ENTRIES as usize] }
    }

    fn into_bufs(self) -> Vec<B> {
        let mut out = alloc::vec![self.shared, self.scratch];
        for ring in [self.ctrl, self.cmd, self.evt, self.acl_tx, self.acl_rx] {
            let (desc, payload) = ring.into_bufs();
            out.push(desc);
            out.extend(payload);
        }
        for cr in [self.ctrl_cmpl, self.cmd_cmpl, self.evt_cmpl, self.acl_tx_cmpl, self.acl_rx_cmpl] {
            out.push(cr.desc_buf);
        }
        out
    }

    /// The 64-byte IPC context, little-endian.
    fn write_context(&self, version: u16) -> Result<(), TransportError> {
        let mut c = [0u8; CTX_SIZE];
        c[0..2].copy_from_slice(&version.to_le_bytes());
        c[2..4].copy_from_slice(&(CTX_SIZE as u16).to_le_bytes());
        c[8..16].copy_from_slice(&(self.shared.bus() + RING_STATE_OFF as u64).to_le_bytes());
        c[16..24].copy_from_slice(&self.ctrl.desc_iova().to_le_bytes());
        c[24..32].copy_from_slice(&self.ctrl_cmpl.desc_iova().to_le_bytes());
        c[32..34].copy_from_slice(&CTRL_ENTRIES.to_le_bytes());
        c[34..36].copy_from_slice(&CTRL_ENTRIES.to_le_bytes());
        c[40..48].copy_from_slice(&self.scratch.bus().to_le_bytes());
        c[48..52].copy_from_slice(&(SCRATCH_SIZE as u32).to_le_bytes());
        // 0x38: no firmware log ring.
        Ok(DmaSlice::new(&self.shared).write_checked(0, &c)?)
    }

    /// The control message that creates `ring` (completion rings carry no payload).
    fn create_msg(&self, ring: u16) -> CtrlMsg {
        let (op, (id, cmpl, n, iova), mtu) = match ring {
            RING_HCI_CMD_TX => (CTRL_OP_CREATE_TX_RING, tx(&self.cmd), CMD_SLOT),
            RING_HCI_EVT_RX => (CTRL_OP_CREATE_RX_RING, tx(&self.evt), EVT_SLOT),
            RING_ACL_TX => (CTRL_OP_CREATE_TX_RING, tx(&self.acl_tx), ACL_SLOT),
            RING_ACL_RX => (CTRL_OP_CREATE_RX_RING, tx(&self.acl_rx), ACL_SLOT),
            _ => {
                let cr = [&self.cmd_cmpl, &self.evt_cmpl, &self.acl_tx_cmpl, &self.acl_rx_cmpl].into_iter().find(|c| c.ring_id == ring);
                let (n, iova) = cr.map_or((0, 0), |c| (c.n_entries, c.desc_iova()));
                (CTRL_OP_CREATE_CMPL_RING, (ring, ring, n, iova), 0)
            }
        };
        fn tx<B: DmaMem>(r: &MsgRing<B>) -> (u16, u16, u16, u64) {
            (r.ring_id, r.cmpl_ring_id, r.n_entries, r.desc_iova())
        }
        CtrlMsg { op, ring_id: id, cmpl_ring_id: cmpl, n_entries: n, entry_size: DESC_SIZE as u16, msi_vector: id, ring_iova: iova, payload_mtu: mtu as u32, ..CtrlMsg::default() }
    }
}

/// Counters for the OS's diagnostics.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BcmStats {
    pub cmds_sent: u32,
    pub acl_sent: u32,
    pub events_received: u32,
    pub acl_received: u32,
    /// Completions naming a slot that was not in flight, or another ring.
    pub bad_completions: u32,
    /// Receive completions with an error status (the slot is reposted, nothing delivered).
    pub rx_errors: u32,
    /// Events dropped while a boot-time command waited for its answer.
    pub boot_events_dropped: u32,
}

/// The HCI rings in creation order: completion rings first, so each transfer ring's
/// completions have a home before it exists.
pub const HCI_RINGS: [u16; 8] = [RING_HCI_CMD_CMPL, RING_HCI_EVT_CMPL, RING_ACL_TX_CMPL, RING_ACL_RX_CMPL, RING_HCI_CMD_TX, RING_HCI_EVT_RX, RING_ACL_TX, RING_ACL_RX];

pub struct BcmPcieTransport<M0: Mmio, M2: Mmio, A: DmaAlloc, C: Clock> {
    bar0: MmioBar<M0>,
    bar2: MmioBar<M2>,
    dma: A,
    clock: C,
    id: &'static BcmBtPciId,
    bd_addr: Option<[u8; 6]>,
    ipc: Option<Ipc<A::Buf>>,
    fw: Option<A::Buf>,
    /// The chip was woken: quiescing has registers to reset.
    started: bool,
    pub stats: BcmStats,
}

/// Reads one firmware file, the board's own first.
fn load(store: &dyn FirmwareStore, id: &BcmBtPciId, board: Option<&str>, ext: &str) -> Option<Vec<u8>> {
    firmware_paths(id, board, ext).into_iter().flatten().find_map(|p| store.load_firmware(&p)).filter(|b| !b.is_empty())
}

impl<M0: Mmio, M2: Mmio, A: DmaAlloc, C: Clock> BcmPcieTransport<M0, M2, A, C> {
    /// Boots the controller (see the module documentation). On failure everything allocated is
    /// freed and the chip is put back to sleep.
    pub fn boot(id: &'static BcmBtPciId, bar0: MmioBar<M0>, bar2: MmioBar<M2>, dma: A, clock: C, store: &dyn FirmwareStore, cfg: BcmBootConfig) -> Result<Self, TransportError> {
        let mut t = Self { bar0, bar2, dma, clock, id, bd_addr: cfg.bd_addr.filter(bd_addr_valid), ipc: None, fw: None, started: false, stats: BcmStats::default() };
        t.start(store, cfg.board_type)?;
        Ok(t)
    }

    pub fn id(&self) -> &'static BcmBtPciId {
        self.id
    }
    pub fn bar0(&self) -> &MmioBar<M0> {
        &self.bar0
    }
    pub fn dma(&self) -> &A {
        &self.dma
    }
    /// Descriptors in flight on (command, ACL TX, event RX, ACL RX).
    pub fn in_flight(&self) -> [u32; 4] {
        self.ipc.as_ref().map_or([0; 4], |i| [i.cmd.in_flight(), i.acl_tx.in_flight(), i.evt.in_flight(), i.acl_rx.in_flight()])
    }
    /// The rings the firmware has created, a bit per ring id.
    pub fn created_rings(&self) -> u32 {
        self.ipc.as_ref().map_or(0, |i| i.created)
    }

    fn deadline(&self, ms: u64) -> u64 {
        self.clock.now_ns().saturating_add(ms * MS)
    }
    /// `true` once `deadline` has passed; otherwise waits one step.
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
    fn doorbell(&self, ring: u16, index: u16, is_completion: bool) -> Result<(), TransportError> {
        fence(Ordering::Release);
        Ok(self.bar0.w32(self.regs().bar0_doorbell, doorbell_val(ring, index, is_completion))?)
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

    fn start(&mut self, store: &dyn FirmwareStore, board: Option<&str>) -> Result<(), TransportError> {
        let id = self.id;
        let bin = load(store, id, board, "bin").ok_or(TransportError::FirmwareMissing(id.generic_bin_path()))?;
        if bin.len() > FW_MAX_BYTES {
            return Err(TransportError::BadFrame);
        }
        let ptb = if id.send_ptb {
            let ptb = load(store, id, board, "ptb").ok_or(TransportError::CalibrationMissing(id.generic_ptb_path()))?;
            PtbChunkIter::new(&ptb).map_err(|_| TransportError::BadFrame)?;
            Some(ptb)
        } else {
            None
        };

        // The boot ROM must be waiting for firmware.
        let until = self.deadline(BOOTROM_TIMEOUT_MS);
        loop {
            match self.bootstage()? {
                BOOTSTAGE_WAIT_FW => break,
                BOOTSTAGE_IPC_FAULT => return Err(TransportError::HardwareFault(BOOTSTAGE_IPC_FAULT)),
                _ if self.expired(until) => return Err(TransportError::Timeout),
                _ => {}
            }
        }
        self.started = true;
        let r = *self.regs();
        self.bar0.w32(r.bar0_sleep_control, SLEEP_AWAKE)?;

        let fw = self.alloc(bin.len())?;
        DmaSlice::new(&fw).write_checked(0, &bin)?;
        let (fw_iova, fw_len) = (fw.bus(), bin.len() as u32);
        self.fw = Some(fw);
        let mut bufs = Vec::with_capacity(Ipc::<A::Buf>::SIZES.len());
        for size in Ipc::<A::Buf>::SIZES {
            match self.alloc(size) {
                Ok(b) => bufs.push(b),
                Err(e) => {
                    bufs.into_iter().for_each(|b| self.dma.free(b));
                    return Err(e);
                }
            }
        }
        let ipc = Ipc::from_bufs(bufs);
        ipc.write_context(if id.family == BcmBtFamily::Bcm4377 { 1 } else { 2 })?;
        let (ctx, states) = (ipc.shared.bus(), ipc.shared.bus() + RING_STATE_OFF as u64);
        self.ipc = Some(ipc);

        let lo_hi = |v: u64| (v as u32, (v >> 32) as u32);
        for (lo, hi, v) in [(r.bar2_context_addr_lo, r.bar2_context_addr_hi, ctx), (r.bar2_ring_state_lo, r.bar2_ring_state_hi, states), (r.bar2_fw_addr_lo, r.bar2_fw_addr_hi, fw_iova)] {
            self.bar2.w32(lo, lo_hi(v).0)?;
            self.bar2.w32(hi, lo_hi(v).1)?;
        }
        self.bar2.w32(r.bar2_fw_size, fw_len)?;
        if r.has_rti() {
            self.bar0.w32(r.bar0_rti_window_lo, lo_hi(fw_iova).0)?;
            self.bar0.w32(r.bar0_rti_window_hi, lo_hi(fw_iova).1)?;
            self.bar0.w32(r.bar0_rti_window_size, fw_len)?;
            self.bar0.w32(r.bar0_rti_control, RTI_ENABLE)?;
        }
        self.bar2.w32(r.bar2_bootstage, BOOTSTAGE_FW_DOWNLOAD)?;
        fence(Ordering::Release);
        self.bar0.w32(r.bar0_fw_doorbell, FW_DOORBELL_KICK)?;

        let until = self.deadline(BOOT_TIMEOUT_MS);
        loop {
            match self.bootstage()? {
                BOOTSTAGE_FW_RUNNING => break,
                BOOTSTAGE_IPC_FAULT => return Err(TransportError::HardwareFault(BOOTSTAGE_IPC_FAULT)),
                _ if self.expired(until) => return Err(TransportError::Timeout),
                _ => {}
            }
        }
        self.bar0.w32(r.bar0_int_mask, INT_MASK_RINGS)?;

        for ring in HCI_RINGS {
            let msg = self.ipc.as_ref().ok_or(TransportError::NotReady)?.create_msg(ring);
            self.ctrl_send(msg)?;
        }
        self.ctrl_wait(CTRL_TIMEOUT_MS)?;
        self.restock_all()?;

        self.boot_command(HCI_RESET, &[])?;
        if let Some(ptb) = ptb {
            for chunk in PtbChunkIter::new(&ptb).map_err(|_| TransportError::BadFrame)? {
                self.boot_command(HCI_BCM_WRITE_PTB, chunk)?;
            }
        }
        if let Some(addr) = self.bd_addr {
            self.boot_command(HCI_BCM_WRITE_BD_ADDR, &addr)?;
        }
        Ok(())
    }

    /// Posts one control message; its tag is its slot.
    fn ctrl_send(&mut self, mut msg: CtrlMsg) -> Result<(), TransportError> {
        let ipc = self.ipc.as_mut().ok_or(TransportError::NotReady)?;
        let slot = ipc.ctrl.free_slot().ok_or(TransportError::QueueFull)?;
        msg.tag = slot;
        ipc.ctrl_ops[usize::from(slot)] = (msg.op, msg.ring_id);
        let tail = ipc.ctrl.post_raw(slot, &msg.encode())?;
        set_ring_state(&ipc.shared, RING_CTRL_TX, true, tail)?;
        self.doorbell(RING_CTRL_TX, tail, false)
    }

    /// Takes control completions until none is in flight or `ms` passed.
    fn ctrl_wait(&mut self, ms: u64) -> Result<(), TransportError> {
        let until = self.deadline(ms);
        loop {
            let ipc = self.ipc.as_mut().ok_or(TransportError::NotReady)?;
            let Ipc { shared, ctrl, ctrl_cmpl, created, ctrl_error, ctrl_ops, .. } = ipc;
            let bad = &mut self.stats.bad_completions;
            let n = reap(shared, ctrl_cmpl, usize::MAX, &mut |e| {
                if e.ring_id != RING_CTRL_TX || !ctrl.release(e.msg_id) {
                    *bad += 1;
                } else if e.status != 0 {
                    *ctrl_error = Some(e.status);
                } else {
                    // The tag is the slot, and the slot remembers what was asked.
                    match ctrl_ops[usize::from(e.msg_id)] {
                        (CTRL_OP_DESTROY_RING, ring) => *created &= !(1 << ring),
                        (_, ring) => *created |= 1 << ring,
                    }
                }
                Ok(())
            })?;
            let (head, idle, err) = (ctrl_cmpl.head, ctrl.in_flight == 0, ctrl_error.take());
            if n > 0 {
                self.doorbell(RING_CTRL_CMPL, head, true)?;
            }
            if let Some(status) = err {
                return Err(TransportError::HardwareFault(FAULT_CTRL | u32::from(status)));
            }
            if idle {
                return Ok(());
            }
            if self.expired(until) {
                return Err(TransportError::Timeout);
            }
        }
    }

    /// Posts every free receive slot of both receive rings.
    fn restock_all(&mut self) -> Result<(), TransportError> {
        for ring_id in [RING_HCI_EVT_RX, RING_ACL_RX] {
            let ipc = self.ipc.as_mut().ok_or(TransportError::NotReady)?;
            let ring = if ring_id == RING_HCI_EVT_RX { &mut ipc.evt } else { &mut ipc.acl_rx };
            let mut tail = None;
            while let Some(slot) = ring.free_slot() {
                tail = Some(ring.post(slot, ring.slot_stride)?);
            }
            if let Some(tail) = tail {
                set_ring_state(&ipc.shared, ring_id, true, tail)?;
                self.doorbell(ring_id, tail, false)?;
            }
        }
        Ok(())
    }

    /// Sends a command during boot and waits for its Command Complete with status 0.
    fn boot_command(&mut self, opcode: u16, params: &[u8]) -> Result<(), TransportError> {
        self.send_cmd(&command_packet(opcode, params))?;
        let mut answer = None;
        for _ in 0..BOOT_CMD_MAX_EVENTS {
            let mut dropped = 0;
            let got = self.poll_events(CMD_TIMEOUT_MS, 1, &mut |e| match parse_event(e) {
                Some(HciEvent::CommandComplete { opcode: op, ret }) if op == opcode => answer = Some(ret.first().copied().unwrap_or(0)),
                _ => dropped += 1,
            })?;
            self.stats.boot_events_dropped += dropped;
            match answer {
                Some(0) => return Ok(()),
                Some(status) => return Err(TransportError::HardwareFault(u32::from(opcode) << 16 | u32::from(status))),
                None if got == 0 => return Err(TransportError::Timeout),
                None => {}
            }
        }
        Err(TransportError::Timeout)
    }

    /// Frees the transmit slots of `acl` (else command) the device has completed.
    fn reap_tx(&mut self, acl: bool) -> Result<(), TransportError> {
        let Some(ipc) = self.ipc.as_mut() else { return Err(TransportError::NotReady) };
        let (ring, cr) = if acl { (&mut ipc.acl_tx, &mut ipc.acl_tx_cmpl) } else { (&mut ipc.cmd, &mut ipc.cmd_cmpl) };
        let (id, bad) = (ring.ring_id, &mut self.stats.bad_completions);
        let n = reap(&ipc.shared, cr, usize::MAX, &mut |e| {
            if e.ring_id != id || !ring.release(e.msg_id) {
                *bad += 1;
            }
            Ok(())
        })?;
        let (cid, head) = (cr.ring_id, cr.head);
        if n > 0 {
            self.doorbell(cid, head, true)?;
        }
        Ok(())
    }

    /// Hands at most `max` received packets of `acl` (else events) to `out`, reposting each
    /// slot at once.
    fn reap_rx(&mut self, acl: bool, max: usize, out: &mut dyn FnMut(&[u8])) -> Result<usize, TransportError> {
        let Some(ipc) = self.ipc.as_mut() else { return Err(TransportError::NotReady) };
        let (ring, cr) = if acl { (&mut ipc.acl_rx, &mut ipc.acl_rx_cmpl) } else { (&mut ipc.evt, &mut ipc.evt_cmpl) };
        let stats = &mut self.stats;
        let (id, stride) = (ring.ring_id, ring.slot_stride);
        let mut buf = [0u8; ACL_SLOT];
        let (mut delivered, mut tail) = (0usize, None);
        let n = reap(&ipc.shared, cr, max, &mut |e| {
            if e.ring_id != id || !ring.release(e.msg_id) {
                stats.bad_completions += 1;
                return Ok(());
            }
            if e.status == 0 {
                let len = (e.len as usize).min(stride);
                ring.read_payload(e.msg_id, &mut buf[..len])?;
                out(&buf[..len]);
                delivered += 1;
            } else {
                stats.rx_errors += 1;
            }
            tail = Some(ring.post(e.msg_id, stride)?);
            Ok(())
        })?;
        if acl {
            stats.acl_received += delivered as u32;
        } else {
            stats.events_received += delivered as u32;
        }
        let (cid, head) = (cr.ring_id, cr.head);
        if let Some(tail) = tail {
            set_ring_state(&ipc.shared, id, true, tail)?;
        }
        if n > 0 {
            self.doorbell(cid, head, true)?;
        }
        if let Some(tail) = tail {
            self.doorbell(id, tail, false)?;
        }
        Ok(delivered)
    }

    /// One packet onto the command or ACL ring; `Ok(false)` when the ring is full.
    fn send(&mut self, acl: bool, pkt: &[u8]) -> Result<bool, TransportError> {
        let stride = if acl { ACL_SLOT } else { CMD_SLOT };
        if pkt.is_empty() || pkt.len() > stride {
            return Err(TransportError::BadFrame);
        }
        let full = |t: &Self| t.ipc.as_ref().map_or(true, |i| if acl { &i.acl_tx } else { &i.cmd }.free_slot().is_none());
        if full(self) {
            self.reap_tx(acl)?;
            if full(self) {
                return Ok(false);
            }
        }
        let ipc = self.ipc.as_mut().ok_or(TransportError::NotReady)?;
        let ring = if acl { &mut ipc.acl_tx } else { &mut ipc.cmd };
        let slot = ring.free_slot().ok_or(TransportError::QueueFull)?;
        ring.write_payload(slot, pkt)?;
        let (id, tail) = (ring.ring_id, ring.post(slot, pkt.len())?);
        set_ring_state(&ipc.shared, id, true, tail)?;
        self.doorbell(id, tail, false)?;
        if acl {
            self.stats.acl_sent += 1;
        } else {
            self.stats.cmds_sent += 1;
        }
        Ok(true)
    }

    fn poll(&mut self, acl: bool, timeout_ms: u32, max: usize, out: &mut dyn FnMut(&[u8])) -> Result<usize, TransportError> {
        let until = self.deadline(u64::from(timeout_ms));
        loop {
            self.reap_tx(acl)?;
            let n = self.reap_rx(acl, max, out)?;
            if n > 0 || max == 0 || timeout_ms == 0 || self.expired(until) {
                return Ok(n);
            }
        }
    }

    /// Reads and clears the interrupt status, for the kernel's interrupt handler.
    pub fn ack_interrupts(&mut self) -> Result<u32, TransportError> {
        let status = self.bar0.r32(self.regs().bar0_int_status)?;
        if status != 0 {
            self.bar0.w32(self.regs().bar0_int_status, status)?;
        }
        Ok(status)
    }

    /// Stops the controller and frees every DMA buffer: interrupts masked, the rings destroyed
    /// (waiting at most 50 ms), the chip asleep and its boot registers cleared, then the buffers
    /// returned. Idempotent; `Drop` calls it.
    pub fn quiesce(&mut self) {
        if self.started {
            let r = *self.regs();
            let _ = self.bar0.w32(r.bar0_int_mask, 0);
            let created = self.created_rings();
            for ring in HCI_RINGS.iter().rev().copied().filter(|&ring| created & 1 << ring != 0) {
                let msg = CtrlMsg { op: CTRL_OP_DESTROY_RING, ring_id: ring, ..CtrlMsg::default() };
                if self.ctrl_send(msg).is_err() {
                    break;
                }
            }
            let _ = self.ctrl_wait(DESTROY_TIMEOUT_MS);
            let _ = self.bar0.w32(r.bar0_sleep_control, SLEEP_ASLEEP);
            if r.has_rti() {
                let _ = self.bar0.w32(r.bar0_rti_control, 0);
            }
            for off in [r.bar2_context_addr_lo, r.bar2_context_addr_hi, r.bar2_ring_state_lo, r.bar2_ring_state_hi, r.bar2_fw_addr_lo, r.bar2_fw_addr_hi, r.bar2_fw_size] {
                let _ = self.bar2.w32(off, 0);
            }
            let _ = self.bar2.w32(r.bar2_bootstage, BOOTSTAGE_IDLE);
            self.started = false;
        }
        if let Some(ipc) = self.ipc.take() {
            for buf in ipc.into_bufs() {
                self.dma.free(buf);
            }
        }
        if let Some(fw) = self.fw.take() {
            self.dma.free(fw);
        }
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
        self.poll(false, timeout_ms, max_packets, on_event)
    }

    fn poll_acl(&mut self, timeout_ms: u32, max_packets: usize, on_acl: &mut dyn FnMut(&[u8])) -> Result<usize, TransportError> {
        self.poll(true, timeout_ms, max_packets, on_acl)
    }

    fn preferred_bd_addr(&self) -> Option<[u8; 6]> {
        self.bd_addr
    }
}
