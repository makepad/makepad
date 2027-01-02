//! Intel Wi-Fi 6/6E/7 PCIe NICs (AX200, AX201, AX210, AX211, BE200): power-up, firmware boot
//! from a user-supplied `iwlwifi-*.ucode`, the host command queue, one data queue and the RX
//! queue, behind [`WifiRadio`] for the 802.11 supplicant above it.
//!
//! The driver reaches the device only through the kernel's safe capabilities: `Mmio` for BAR0,
//! `DmaAlloc` for rings and firmware images and `Clock` for bounded waits. It polls; nothing here
//! blocks without a deadline. Encryption is the supplicant's (software CCMP): every frame is sent
//! with hardware encryption off.
//!
//! Register, command and descriptor definitions and the boot order follow Intel's `iwlwifi`,
//! used under its BSD-3-Clause option: `THIRD_PARTY_NOTICES.md` at the repo root lists the files
//! and holds the notice. Boot:
//!
//! 1. [`IwlNic::power_up`]: software reset, power-on init (`INIT_DONE`, or `MAC_INIT` on Bz)
//!    until `MAC_CLOCK_READY`, the hardware revision, and the factory MAC address out of the
//!    `WFMP_MAC_ADDR` periphery registers.
//! 2. [`IwlNic::boot`]: the RX queue and command queue, the runtime image's LMAC/UMAC/paging
//!    sections each in its own DMA buffer, the context info (Gen2) or context info + PRPH scratch
//!    + IML (Gen3/Bz), the self-load kick, then the `ALIVE` notification within 1 s.
//! 3. [`IwlNic::alloc_data_queue`]: a TX queue registered with the scheduler (`SCD_QUEUE_CFG`).
//!
//! [`IwlNic::quiesce`] resets the device before it gives every DMA buffer back, so the device
//! never writes memory that was freed; dropping the NIC does the same.
#![forbid(unsafe_code)]

pub mod regs;
pub mod transport;
pub mod ucode;

#[cfg(test)]
mod mock_iwl;

use alloc::collections::VecDeque;
use alloc::vec::Vec;
use makepad_os_core::drv::{Clock, DmaAlloc, DmaMem, Mmio};
use makepad_os_core::hal::HalError;
use regs::*;
use transport::*;
use ucode::{FirmwareStore, ParsedUcode};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IwlError {
    /// The file does not start with `0` and `IWL\n`.
    BadMagic,
    /// A header or TLV runs past the end of the file.
    Truncated,
    /// A TLV whose length its type does not allow (0: the version string is not UTF-8).
    BadTlv { tlv_type: u32 },
    /// No runtime (LMAC) section.
    NoRuntimeImage,
    /// Gen3 and Bz boot through the image loader; the file has none.
    NoIml,
    /// More sections of one kind than the context info lists (64).
    TooManySections,
    /// No firmware in makepad-store for this part: see the `Display` text for the file to add.
    FirmwareMissing { id: &'static IwlPciId },
    /// A bounded wait ran out: what was waited for.
    Timeout(&'static str),
    Dma(HalError),
    /// The allocator returned memory the device cannot use at that address.
    Misaligned { what: &'static str, bus: u64 },
    /// The TX ring is full; send again once the device has reclaimed slots.
    QueueFull,
    FrameTooLong { len: usize },
    /// The firmware said it did not come up (`ALIVE` status other than `0xCAFE`).
    AliveFailed(u16),
    /// The call needs a running firmware (or a data queue) the NIC does not have.
    NotRunning,
    /// A command answer too short for what it must hold.
    BadResponse { cmd: u8 },
}

impl core::fmt::Display for IwlError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            IwlError::FirmwareMissing { id } => write!(
                f,
                "iwlwifi: no firmware for Intel {}: add {} (or an older API down to -{}) to makepad-store; the Wi-Fi card stays off",
                id.name,
                ucode::firmware_path(id, id.api_max),
                id.api_min
            ),
            other => write!(f, "iwlwifi: {other:?}"),
        }
    }
}

/// The seam between a Wi-Fi NIC and the 802.11 supplicant: raw 802.11 frames in and out.
pub trait WifiRadio {
    fn mac_addr(&self) -> [u8; 6];
    /// Queues one 802.11 MPDU (header included, FCS excluded) for transmission.
    fn tx_80211(&mut self, frame: &[u8]) -> Result<(), IwlError>;
    /// Hands every received 802.11 MPDU to `on_frame`; returns how many.
    fn poll_rx_80211(&mut self, on_frame: &mut dyn FnMut(&[u8])) -> Result<usize, IwlError>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NicState {
    Off,
    PoweredUp,
    Alive,
}

/// `iwl_tx_cmd_gen2/gen3.flags`: rate from the command, no hardware encryption.
pub const IWL_TX_FLAGS_CMD_RATE: u32 = 1 << 0;
pub const IWL_TX_FLAGS_ENCRYPT_DIS: u32 = 1 << 1;
/// `rate_n_flags` (v2): legacy OFDM, rate index 0 (6 Mb/s), antenna A. Management and EAPOL
/// frames go at the basic rate; the firmware's rate scaling takes over once associated.
pub const TX_RATE_6M_OFDM_ANT_A: u32 = 1 << 14 | 2 << 8;
/// `iwl_tx_queue_cfg_cmd.flags`: enable.
pub const TX_QUEUE_CFG_ENABLE_QUEUE: u16 = 1 << 0;

/// The TX command in front of an MPDU: Gen2 20 bytes, Gen3/Bz 28.
pub fn tx_cmd_header(family: IwlFamily, frame_len: u16) -> Vec<u8> {
    let flags = IWL_TX_FLAGS_CMD_RATE | IWL_TX_FLAGS_ENCRYPT_DIS;
    let mut h = Vec::with_capacity(28);
    h.extend_from_slice(&frame_len.to_le_bytes());
    match family {
        IwlFamily::Gen2 => {
            h.extend_from_slice(&0u16.to_le_bytes()); // offload_assist
            h.extend_from_slice(&flags.to_le_bytes());
        }
        IwlFamily::Gen3 | IwlFamily::Bz => {
            h.extend_from_slice(&(flags as u16).to_le_bytes());
            h.extend_from_slice(&0u32.to_le_bytes()); // offload_assist
        }
    }
    h.extend_from_slice(&[0; 8]); // dram_info: no PN, the frame is already sealed
    h.extend_from_slice(&TX_RATE_6M_OFDM_ANT_A.to_le_bytes());
    if family != IwlFamily::Gen2 {
        h.extend_from_slice(&[0; 8]);
    }
    h
}

/// `iwl_rx_mpdu_desc` in front of a received MPDU: v1 (48 bytes) before AX210, v3 (64) after.
/// Its first field is the MPDU length.
pub const fn rx_mpdu_desc_len(family: IwlFamily) -> usize {
    match family {
        IwlFamily::Gen2 => 48,
        IwlFamily::Gen3 | IwlFamily::Bz => 64,
    }
}

const NIC_ACCESS_TIMEOUT_NS: u64 = 10_000_000;
const MAC_CLOCK_TIMEOUT_NS: u64 = 25_000_000;
const ALIVE_TIMEOUT_NS: u64 = 1_000_000_000;
const CMD_TIMEOUT_NS: u64 = 500_000_000;
const POLL_STEP_NS: u64 = 10_000;

pub struct IwlNic<M: Mmio, A: DmaAlloc, C: Clock> {
    mmio: M,
    dma: A,
    clock: C,
    id: &'static IwlPciId,
    hw_rev: u32,
    mac: [u8; 6],
    state: NicState,
    /// Firmware sections, context info, PRPH scratch and info, IML.
    images: Vec<A::Buf>,
    cmd_q: Option<TxQueue<A::Buf>>,
    data_q: Option<TxQueue<A::Buf>>,
    rxq: Option<RxQueue<A::Buf>>,
    rx_frames: VecDeque<Vec<u8>>,
    alive_status: Option<u16>,
}

impl<M: Mmio, A: DmaAlloc, C: Clock> IwlNic<M, A, C> {
    pub fn new(mmio: M, dma: A, clock: C, id: &'static IwlPciId) -> Self {
        Self { mmio, dma, clock, id, hw_rev: 0, mac: [0; 6], state: NicState::Off, images: Vec::new(), cmd_q: None, data_q: None, rxq: None, rx_frames: VecDeque::new(), alive_status: None }
    }

    pub fn id(&self) -> &'static IwlPciId {
        self.id
    }
    pub fn state(&self) -> NicState {
        self.state
    }
    pub fn hw_rev(&self) -> u32 {
        self.hw_rev
    }

    /// DMA buffers the NIC holds now (0 once quiesced).
    pub fn dma_buffers_held(&self) -> usize {
        self.images.len() + 3 * (usize::from(self.cmd_q.is_some()) + usize::from(self.data_q.is_some())) + 4 * usize::from(self.rxq.is_some())
    }

    fn set_bits(&self, reg: u32, bits: u32) {
        self.mmio.w32(reg, self.mmio.r32(reg) | bits);
    }

    fn clear_bits(&self, reg: u32, bits: u32) {
        self.mmio.w32(reg, self.mmio.r32(reg) & !bits);
    }

    /// Polls `reg` until `(value & mask) == want` or `timeout_ns` passes.
    fn poll_bits(&self, reg: u32, mask: u32, want: u32, timeout_ns: u64, what: &'static str) -> Result<(), IwlError> {
        let deadline = self.clock.now_ns().saturating_add(timeout_ns);
        loop {
            if self.mmio.r32(reg) & mask == want {
                return Ok(());
            }
            if self.clock.now_ns() >= deadline {
                return Err(IwlError::Timeout(what));
            }
            self.clock.wait(POLL_STEP_NS);
        }
    }

    /// Keeps the MAC awake for periphery access; [`Self::release_nic_access`] lets it sleep.
    fn grab_nic_access(&self) -> Result<(), IwlError> {
        self.set_bits(CSR_GP_CNTRL, self.id.family.mac_access_req());
        let mask = CSR_GP_CNTRL_REG_FLAG_MAC_CLOCK_READY | CSR_GP_CNTRL_REG_FLAG_GOING_TO_SLEEP;
        self.poll_bits(CSR_GP_CNTRL, mask, CSR_GP_CNTRL_REG_FLAG_MAC_CLOCK_READY, NIC_ACCESS_TIMEOUT_NS, "MAC access").inspect_err(|_| self.release_nic_access())
    }

    fn release_nic_access(&self) {
        self.clear_bits(CSR_GP_CNTRL, self.id.family.mac_access_req());
    }

    pub fn read_prph(&self, addr: u32) -> Result<u32, IwlError> {
        self.grab_nic_access()?;
        self.mmio.w32(HBUS_TARG_PRPH_RADDR, prph_window_addr(addr, self.id.family));
        let v = self.mmio.r32(HBUS_TARG_PRPH_RDAT);
        self.release_nic_access();
        Ok(v)
    }

    pub fn write_prph(&self, addr: u32, v: u32) -> Result<(), IwlError> {
        self.grab_nic_access()?;
        self.mmio.w32(HBUS_TARG_PRPH_WADDR, prph_window_addr(addr, self.id.family));
        self.mmio.w32(HBUS_TARG_PRPH_WDAT, v);
        self.release_nic_access();
        Ok(())
    }

    /// Reset and power-on init; reads the revision and the MAC address.
    pub fn power_up(&mut self) -> Result<(), IwlError> {
        self.mmio.w32(CSR_INT_MASK, 0); // polled: no interrupts
        self.mmio.w32(CSR_INT, u32::MAX);
        self.set_bits(CSR_RESET, CSR_RESET_REG_FLAG_SW_RESET);
        self.clock.wait(5_000);
        self.set_bits(CSR_GP_CNTRL, self.id.family.init_done());
        let ready = CSR_GP_CNTRL_REG_FLAG_MAC_CLOCK_READY;
        self.poll_bits(CSR_GP_CNTRL, ready, ready, MAC_CLOCK_TIMEOUT_NS, "MAC clock ready")?;
        self.hw_rev = self.mmio.r32(CSR_HW_REV);
        self.mac = mac_from_wfmp(self.read_prph(WFMP_MAC_ADDR_0)?, self.read_prph(WFMP_MAC_ADDR_1)?);
        self.state = NicState::PoweredUp;
        Ok(())
    }

    /// Reads this part's firmware from `store`, powers up and boots. Without the file the NIC is
    /// left quiescent and the error's `Display` names the file to add.
    pub fn start(&mut self, store: &dyn FirmwareStore) -> Result<u16, IwlError> {
        let (api, bytes) = ucode::load_ucode(store, self.id)?;
        let fw = ucode::parse_iwl_tlv_ucode(&bytes)?;
        self.power_up().and_then(|()| self.boot(&fw)).inspect_err(|_| self.quiesce())?;
        Ok(api)
    }

    fn copy_sections(&mut self, secs: &[&ucode::UcodeSection<'_>]) -> Result<Vec<u64>, IwlError> {
        if secs.len() > IWL_MAX_DRAM_ENTRY {
            return Err(IwlError::TooManySections);
        }
        let mut addrs = Vec::with_capacity(secs.len());
        for s in secs {
            let buf = self.dma.alloc(s.data.len().max(1), false).map_err(IwlError::Dma)?;
            buf.write(0, s.data);
            addrs.push(buf.bus());
            self.images.push(buf);
        }
        Ok(addrs)
    }

    fn alloc_image(&mut self, bytes: usize) -> Result<usize, IwlError> {
        let mut set = alloc_set(&mut self.dma, &[(bytes, RING_ALIGN, "context info")])?;
        self.images.push(set.pop().unwrap());
        Ok(self.images.len() - 1)
    }

    /// Loads `fw`'s runtime image and waits for `ALIVE`. Any failure quiesces the NIC.
    pub fn boot(&mut self, fw: &ParsedUcode<'_>) -> Result<(), IwlError> {
        if self.state != NicState::PoweredUp {
            return Err(IwlError::NotRunning);
        }
        self.boot_inner(fw).inspect_err(|_| self.quiesce())
    }

    fn boot_inner(&mut self, fw: &ParsedUcode<'_>) -> Result<(), IwlError> {
        let family = self.id.family;
        if family != IwlFamily::Gen2 && fw.iml.is_none() {
            return Err(IwlError::NoIml);
        }
        let rxq = RxQueue::alloc(&mut self.dma, family)?;
        let rx_doorbell = rxq.doorbell();
        let rings = RingAddrs { free_rbd: rxq.free_ring_bus(), used_rbd: rxq.used_ring_bus(), rb_status: rxq.status_bus(), cmd_queue: 0 };
        self.rxq = Some(rxq);
        let cmd_q = TxQueue::alloc(&mut self.dma, CMD_QUEUE_ID, CMD_QUEUE_SLOTS, family)?;
        let rings = RingAddrs { cmd_queue: cmd_q.tfd_bus(), ..rings };
        self.cmd_q = Some(cmd_q);
        let img = fw.rt_image();
        let umac = self.copy_sections(&img.umac)?;
        let lmac = self.copy_sections(&img.lmac)?;
        let paging = self.copy_sections(&img.paging)?;
        let dram = [&umac[..], &lmac[..], &paging[..]];
        match family {
            IwlFamily::Gen2 => {
                let ci = self.alloc_image(ctxt_gen2::LEN)?;
                write_ctxt_info_gen2(&self.images[ci], self.hw_rev, rings, dram);
                self.mmio.w32(rx_doorbell.0, rx_doorbell.1);
                self.mmio.w64(CSR_CTXT_INFO_BA, self.images[ci].bus());
                self.write_prph(UREG_CPU_INIT_RUN, 1)?;
            }
            IwlFamily::Gen3 | IwlFamily::Bz => {
                let iml = fw.iml.unwrap_or_default();
                let ci = self.alloc_image(ctxt_gen3::LEN)?;
                let scratch = self.alloc_image(ctxt_gen3::SCRATCH_LEN)?;
                let info = self.alloc_image(ctxt_gen3::PRPH_INFO_LEN)?;
                let iml_at = self.alloc_image(iml.len().max(1))?;
                self.images[iml_at].write(0, iml);
                write_ctxt_info_gen3(&self.images[ci], &self.images[scratch], self.images[info].bus(), self.hw_rev, rings, dram);
                self.mmio.w32(rx_doorbell.0, rx_doorbell.1);
                self.mmio.w64(CSR_CTXT_INFO_ADDR, self.images[ci].bus());
                self.mmio.w64(CSR_IML_DATA_ADDR, self.images[iml_at].bus());
                self.mmio.w32(CSR_IML_SIZE_ADDR, iml.len() as u32);
                if family == IwlFamily::Bz {
                    self.set_bits(CSR_GP_CNTRL, CSR_GP_CNTRL_REG_FLAG_ROM_START);
                } else {
                    self.set_bits(CSR_CTXT_INFO_BOOT_CTRL, CSR_AUTO_FUNC_BOOT_ENA);
                }
            }
        }
        let deadline = self.clock.now_ns().saturating_add(ALIVE_TIMEOUT_NS);
        loop {
            self.pump_rx(None);
            match self.alive_status {
                Some(IWL_ALIVE_STATUS_OK) => break,
                Some(status) => return Err(IwlError::AliveFailed(status)),
                None if self.clock.now_ns() >= deadline => return Err(IwlError::Timeout("ALIVE")),
                None => self.clock.wait(100_000),
            }
        }
        self.state = NicState::Alive;
        Ok(())
    }

    /// Handles every received packet: `ALIVE`, received MPDUs, TX completions, and the answer to
    /// command `want_seq`, which it returns.
    fn pump_rx(&mut self, want_seq: Option<u16>) -> Option<Vec<u8>> {
        let family = self.id.family;
        let Some(rxq) = self.rxq.as_mut() else { return None };
        let mut answer = None;
        let mut tx_done: Vec<u16> = Vec::new();
        let (alive, frames) = (&mut self.alive_status, &mut self.rx_frames);
        let processed = rxq.poll(|p| match (p.group, p.cmd) {
            (LEGACY_GROUP, UCODE_ALIVE_NTFY) if p.payload.len() >= 2 => *alive = Some(u16::from_le_bytes([p.payload[0], p.payload[1]])),
            (LEGACY_GROUP, REPLY_RX_MPDU_CMD) => {
                let d = rx_mpdu_desc_len(family);
                if p.payload.len() >= d {
                    let len = usize::from(u16::from_le_bytes([p.payload[0], p.payload[1]]) & 0x3FFF);
                    if let Some(frame) = p.payload.get(d..d + len) {
                        frames.push_back(frame.to_vec());
                    }
                }
            }
            _ if p.seq & SEQ_RX_FRAME == 0 && Some(p.seq) == want_seq => answer = Some(p.payload.to_vec()),
            (LEGACY_GROUP, TX_CMD) if p.seq & SEQ_RX_FRAME == 0 => tx_done.push(p.seq),
            _ => {}
        });
        if processed > 0 {
            let (reg, v) = rxq.doorbell();
            self.mmio.w32(reg, v);
        }
        for seq in tx_done {
            if let Some(q) = self.data_q.as_mut().filter(|q| q.id == seq_to_queue(seq)) {
                q.reclaim_through(seq_to_index(seq));
            }
        }
        answer
    }

    /// Sends host command `group`/`cmd` and waits for its answer's payload.
    pub fn send_cmd(&mut self, group: u8, cmd: u8, version: u8, payload: &[u8]) -> Result<Vec<u8>, IwlError> {
        if self.state != NicState::Alive {
            return Err(IwlError::NotRunning);
        }
        let q = self.cmd_q.as_mut().ok_or(IwlError::NotRunning)?;
        let seq = queue_to_seq(q.id) | q.next_index();
        let len = payload.len() as u16;
        let hdr = [cmd, group, seq as u8, (seq >> 8) as u8, len as u8, (len >> 8) as u8, 0, version];
        let idx = q.push(&[&hdr, payload], None)?;
        self.mmio.w32(HBUS_TARG_WRPTR, q.doorbell());
        let deadline = self.clock.now_ns().saturating_add(CMD_TIMEOUT_NS);
        loop {
            if let Some(answer) = self.pump_rx(Some(seq)) {
                if let Some(q) = self.cmd_q.as_mut() {
                    q.reclaim_through(idx);
                }
                return Ok(answer);
            }
            if self.clock.now_ns() >= deadline {
                return Err(IwlError::Timeout("command answer"));
            }
            self.clock.wait(POLL_STEP_NS);
        }
    }

    /// Allocates the data TX queue for station `sta_id`, traffic id `tid`, and registers it with
    /// the scheduler. Returns the queue number the firmware gave it.
    pub fn alloc_data_queue(&mut self, sta_id: u8, tid: u8) -> Result<u16, IwlError> {
        if self.state != NicState::Alive {
            return Err(IwlError::NotRunning);
        }
        if let Some(q) = self.data_q.as_ref() {
            return Ok(q.id);
        }
        let q = TxQueue::alloc(&mut self.dma, 0, DATA_QUEUE_SLOTS, self.id.family)?;
        let mut cfg = Vec::with_capacity(24);
        cfg.extend_from_slice(&[sta_id, tid]);
        cfg.extend_from_slice(&TX_QUEUE_CFG_ENABLE_QUEUE.to_le_bytes());
        cfg.extend_from_slice(&tfd_queue_cb_size(DATA_QUEUE_SLOTS).to_le_bytes());
        cfg.extend_from_slice(&q.bc_bus().to_le_bytes());
        cfg.extend_from_slice(&q.tfd_bus().to_le_bytes());
        let answer = match self.send_cmd(LEGACY_GROUP, SCD_QUEUE_CFG, 0, &cfg) {
            Ok(a) if a.len() >= 2 => a,
            other => {
                q.free(&mut self.dma);
                return Err(other.err().unwrap_or(IwlError::BadResponse { cmd: SCD_QUEUE_CFG }));
            }
        };
        let mut q = q;
        q.id = u16::from_le_bytes([answer[0], answer[1]]);
        let id = q.id;
        self.data_q = Some(q);
        Ok(id)
    }

    /// Resets the device (its DMA stops), then gives back every DMA buffer. Safe to call twice.
    pub fn quiesce(&mut self) {
        if self.state != NicState::Off || self.dma_buffers_held() > 0 {
            self.set_bits(CSR_RESET, CSR_RESET_REG_FLAG_SW_RESET);
            self.clock.wait(5_000);
            self.clear_bits(CSR_GP_CNTRL, self.id.family.init_done() | self.id.family.mac_access_req());
        }
        for q in [self.cmd_q.take(), self.data_q.take()].into_iter().flatten() {
            q.free(&mut self.dma);
        }
        if let Some(rxq) = self.rxq.take() {
            rxq.free(&mut self.dma);
        }
        for buf in self.images.drain(..) {
            self.dma.free(buf);
        }
        self.rx_frames.clear();
        self.alive_status = None;
        self.state = NicState::Off;
    }
}

impl<M: Mmio, A: DmaAlloc, C: Clock> WifiRadio for IwlNic<M, A, C> {
    fn mac_addr(&self) -> [u8; 6] {
        self.mac
    }

    fn tx_80211(&mut self, frame: &[u8]) -> Result<(), IwlError> {
        if self.state != NicState::Alive {
            return Err(IwlError::NotRunning);
        }
        if frame.len() > TX_SLOT_BYTES - 32 {
            return Err(IwlError::FrameTooLong { len: frame.len() });
        }
        // Completions free slots: take them in before deciding the ring is full.
        self.pump_rx(None);
        let family = self.id.family;
        let q = self.data_q.as_mut().ok_or(IwlError::NotRunning)?;
        let seq = queue_to_seq(q.id) | q.next_index();
        let hdr = [TX_CMD, LEGACY_GROUP, seq as u8, (seq >> 8) as u8];
        let tx = tx_cmd_header(family, frame.len() as u16);
        q.push(&[&hdr, &tx, frame], Some(frame.len() as u16))?;
        self.mmio.w32(HBUS_TARG_WRPTR, q.doorbell());
        Ok(())
    }

    fn poll_rx_80211(&mut self, on_frame: &mut dyn FnMut(&[u8])) -> Result<usize, IwlError> {
        if self.state != NicState::Alive {
            return Err(IwlError::NotRunning);
        }
        self.pump_rx(None);
        let n = self.rx_frames.len();
        for f in self.rx_frames.drain(..) {
            on_frame(&f);
        }
        Ok(n)
    }
}

impl<M: Mmio, A: DmaAlloc, C: Clock> Drop for IwlNic<M, A, C> {
    fn drop(&mut self) {
        self.quiesce();
    }
}
