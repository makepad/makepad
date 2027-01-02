#![forbid(unsafe_code)]

use crate::{phy, regs::*, wait_until, NetDevice, NetLink, BUF_LEN, CRC_LEN, RING_LEN, RX_MAX_FRAME};
use core::{
    mem::size_of,
    sync::atomic::{fence, Ordering},
};
use makepad_os_core::{
    drv::{Clock, DmaAlloc, DmaMem, Mmio},
    hal::HalError,
    net_proto::{ETH_MAX_FRAME, ETH_MIN_FRAME},
};

const DART_PAGE: usize = 16 * 1024;
const _: () = assert!(size_of::<RxBd>() * RING_LEN == DART_PAGE && DART_PAGE % BUF_LEN == 0);

fn reset(mmio: &impl Mmio, clock: &impl Clock) -> Result<(), HalError> {
    mmio.w32(MISC_HOST_CTRL, HOST_CTRL | MASK_PCI_INT);
    mmio.w32(MAILBOX_INTERRUPT_0, 1);
    for reg in [MAC_RX_MODE, MAC_TX_MODE, MSGINT_MODE, MAC_MODE].into_iter().chain(BD_ENGINES.into_iter().rev()).chain([
        HOSTCC_MODE,
        RDMAC_MODE,
        WDMAC_MODE,
        BUFMGR_MODE,
    ]) {
        mmio.w32(reg, 0);
    }
    mmio.w32(GRC_FASTBOOT_PC, 0);
    mmio.w32(MEM_WIN_BASE_ADDR, 0);
    mmio.w32(SRAM_BOOTCODE, T3_MAGIC_NUMBER);
    mmio.w32(GRC_MISC_CFG, DISABLE_GRC_RESET_ON_PCIE);
    mmio.w32(GRC_MISC_CFG, CORECLK_RESET | GPHY_KEEP_POWER_DURING_RESET | DISABLE_GRC_RESET_ON_PCIE);
    // BAR0 accesses can abort while the core clocks are resetting.
    crate::settle(clock, 1_000_000);
    if mmio.r32(PCI_VID_DID) != EXPECTED_VID_DID {
        return Err(HalError::Io);
    }
    mmio.w32(MISC_HOST_CTRL, HOST_CTRL | MASK_PCI_INT);
    mmio.w32(MEM_WIN_BASE_ADDR, 0);
    mmio.w32(MEMARB_MODE, ENABLE);
    // A part without NVRAM may never publish the bootcode acknowledgement.
    let _ = wait_until(clock, 50_000_000, 100_000, || mmio.r32(SRAM_BOOTCODE) == !T3_MAGIC_NUMBER);
    mmio.w32(MISC_HOST_CTRL, HOST_CTRL | MASK_PCI_INT);
    mmio.w32(MEMARB_MODE, ENABLE);
    mmio.w32(GRC_MODE, GRC_MODE_VALUE);
    let cfg = mmio.r32(GRC_MISC_CFG);
    mmio.w32(GRC_MISC_CFG, (cfg & !(CORECLK_RESET | GRC_TIMER_PRESCALER_MASK)) | GRC_TIMER_PRESCALER_66MHZ);
    Ok(())
}

/// Register-only quiesce. The reset invalidates all programmed DMA addresses.
pub fn halt(mmio: &impl Mmio, clock: &impl Clock) -> Result<(), HalError> {
    reset(mmio, clock)?;
    mmio.w32(GRC_MODE, 0);
    mmio.w32(MSGINT_MODE, 0);
    mmio.w32(MISC_HOST_CTRL, HOST_CTRL | MASK_PCI_INT);
    mmio.r32(MISC_HOST_CTRL);
    Ok(())
}

fn valid(mac: &[u8; 6]) -> bool {
    *mac != [0; 6] && mac[0] & 1 == 0
}

fn decode_mac(hi: u32, lo: u32) -> [u8; 6] {
    let [a, b] = (hi as u16).to_be_bytes();
    let [c, d, e, f] = lo.to_be_bytes();
    [a, b, c, d, e, f]
}

fn nvram_mac(mmio: &impl Mmio, clock: &impl Clock) -> Result<[u8; 6], HalError> {
    mmio.w32(NVRAM_SWARB, REQ_SET1);
    let result = wait_until(clock, 50_000_000, 10_000, || mmio.r32(NVRAM_SWARB) & GNT1 != 0).and_then(|()| {
        let access = mmio.r32(NVRAM_ACCESS);
        mmio.w32(NVRAM_ACCESS, (access | 1) & !2); // enable reads only
        let read = |addr| {
            mmio.w32(NVRAM_CMD, NVRAM_DONE); // W1C last completion
            mmio.w32(NVRAM_ADDR, addr);
            mmio.w32(NVRAM_CMD, NVRAM_READ_WORD);
            wait_until(clock, 50_000_000, 10_000, || mmio.r32(NVRAM_CMD) & NVRAM_DONE != 0)?;
            Ok(mmio.r32(NVRAM_READ_DATA))
        };
        let mac = read(0x7c).and_then(|hi| read(0x80).map(|lo| decode_mac(hi, lo)));
        mmio.w32(NVRAM_ACCESS, access);
        mac
    });
    mmio.w32(NVRAM_SWARB, REQ_CLR1);
    result
}

fn resolve_mac(mmio: &impl Mmio, clock: &impl Clock, adt: Option<[u8; 6]>) -> Result<[u8; 6], HalError> {
    if let Some(mac) = adt.filter(valid) {
        return Ok(mac);
    }
    let mac = decode_mac(mmio.r32(MAC_ADDR_0_HIGH), mmio.r32(MAC_ADDR_0_LOW));
    if valid(&mac) {
        return Ok(mac);
    }
    let mac = nvram_mac(mmio, clock)?;
    if valid(&mac) {
        Ok(mac)
    } else {
        Err(HalError::Corrupt)
    }
}

fn program_mac(mmio: &impl Mmio, mac: [u8; 6]) {
    let [a, b, c, d, e, f] = mac;
    for i in 0..4 {
        mmio.w32(MAC_ADDR_0_HIGH + 8 * i, u32::from(u16::from_be_bytes([a, b])));
        mmio.w32(MAC_ADDR_0_LOW + 8 * i, u32::from_be_bytes([c, d, e, f]));
        mmio.w32(MAC_HASH_REG_0 + 4 * i, u32::MAX);
    }
    mmio.w32(MAC_TX_BACKOFF_SEED, mac.into_iter().map(u32::from).sum::<u32>() & 0x3ff);
    mmio.w32(MAC_TX_LENGTHS, 0x2620);
    mmio.w32(MAC_RX_MTU_SIZE, RX_MAX_FRAME);
}

fn allocate<A: DmaAlloc>(dma: &mut A) -> Result<[A::Buf; 6], HalError> {
    let sizes = [
        size_of::<StatusBlock>(),
        RING_LEN * size_of::<TxBd>(),
        RING_LEN * size_of::<RxBd>(),
        RING_LEN * size_of::<RxBd>(),
        RING_LEN * BUF_LEN,
        RING_LEN * BUF_LEN,
    ];
    let mut regions = core::array::from_fn(|_| None);
    for (region, len) in regions.iter_mut().zip(sizes) {
        let result = dma.alloc(len, false).and_then(|buf| {
            let error = if buf.len() < len {
                HalError::OutOfMemory
            } else if buf.bus() % DART_PAGE as u64 != 0 {
                HalError::UnalignedAddress
            } else if buf.bus().checked_add((len - 1) as u64).is_none() {
                HalError::InvalidArg
            } else {
                return Ok(buf);
            };
            dma.free(buf);
            Err(error)
        });
        match result {
            Ok(buf) => *region = Some(buf),
            Err(e) => {
                for buf in regions.into_iter().flatten() {
                    dma.free(buf);
                }
                return Err(e);
            }
        }
    }
    Ok(regions.map(|b| b.expect("all six DMA allocations succeeded")))
}

fn next(index: u16) -> u16 {
    (index + 1) % RING_LEN as u16
}

fn rcb(mmio: &impl Mmio, reg: u32, bus: u64, len_flags: u32, nic_addr: u32) {
    mmio.w32(reg, (bus >> 32) as u32);
    mmio.w32(reg + 4, bus as u32);
    mmio.w32(reg + 8, len_flags);
    mmio.w32(reg + 12, nic_addr);
}

pub struct Bcm57762<M: Mmio, B: DmaMem> {
    mmio: M,
    status_blk: B,
    tx_ring: B,
    rx_std_ring: B,
    rx_ret_ring: B,
    tx_bufs: B,
    rx_bufs: B,
    tx_prod: u16,
    tx_cons: u16,
    rx_std_prod: u16,
    rx_ret_cons: u16,
    last_ack: StatusSnapshot,
    mac: [u8; 6],
    link: NetLink,
    link_poll: Option<phy::LinkPoll>,
    rx_bad: u64,
    running: bool,
}

impl<M: Mmio, B: DmaMem> Bcm57762<M, B> {
    pub fn start<A: DmaAlloc<Buf = B>>(
        mmio: M, dma: &mut A, clock: &impl Clock, adt_mac: Option<[u8; 6]>,
    ) -> Result<Self, HalError> {
        reset(&mmio, clock)?;
        // Complete fallible MDIO/NVRAM operations before publishing a single DMA address.
        let setup = (|| {
            let mac = resolve_mac(&mmio, clock, adt_mac)?;
            phy::init(&mmio, clock)?;
            let link = phy::read_link(&mmio, clock)?;
            Ok((mac, link, allocate(dma)?))
        })();
        let (mac, link, [status_blk, tx_ring, rx_std_ring, rx_ret_ring, tx_bufs, rx_bufs]) = match setup {
            Ok(parts) => parts,
            Err(error) => {
                mmio.w32(GRC_MODE, 0);
                return Err(error);
            }
        };
        program_mac(&mmio, mac);
        let mut nic = Self {
            mmio,
            status_blk,
            tx_ring,
            rx_std_ring,
            rx_ret_ring,
            tx_bufs,
            rx_bufs,
            tx_prod: 0,
            tx_cons: 0,
            rx_std_prod: 0,
            rx_ret_cons: 0,
            last_ack: StatusSnapshot::default(),
            mac,
            link,
            link_poll: None,
            rx_bad: 0,
            running: true,
        };
        nic.configure();
        Ok(nic)
    }

    fn post_rx(&mut self, slot: u16) {
        let addr = self.rx_bufs.bus() + u64::from(slot) * BUF_LEN as u64;
        let bd = RxBd {
            addr_hi: (addr >> 32) as u32,
            addr_lo: addr as u32,
            idx_len: (u32::from(self.rx_std_prod) << 16) | BUF_LEN as u32,
            opaque: u32::from(slot),
            type_flags: 0,
            ..RxBd::default()
        };
        bd.put(&self.rx_std_ring, self.rx_std_prod);
        self.rx_std_prod = next(self.rx_std_prod);
    }

    fn configure(&mut self) {
        self.mmio.w32(BUFMGR_MBUF_LOW_WATER, 0);
        self.mmio.w32(BUFMGR_DMA_LOW_WATER, 0x2a);
        self.mmio.w32(BUFMGR_HIGH_WATER, 0xa0);
        self.mmio.w32(BUFMGR_MODE, ENABLE);
        self.mmio.w32(FTQ_RESET, u32::MAX);
        self.mmio.w32(FTQ_RESET, 0);
        for i in 1..4u32 {
            self.mmio.w32(SRAM_TX_RCB + i * 16 + 8, RCB_DISABLED);
            self.mmio.w32(SRAM_RX_RET_RCB + i * 16 + 8, RCB_DISABLED);
        }
        for i in 0..8u32 {
            self.mmio.w32(MAC_RCV_RULE_0 + 8 * i, 0);
            self.mmio.w32(MAC_RCV_RULE_0 + 8 * i + 4, 0);
        }
        self.mmio.w32(MAC_RCV_RULE_CFG, RCV_RULE_CFG_DEFAULT_CLASS);
        self.mmio.w32(MAC_LOW_WMARK_MAX_RX_FRAME, 1);
        self.mmio.w32(MAC_RSS_INDIR_0, 0);
        self.mmio.w32(RCVLPC_CONFIG, RCVLPC_CONFIG_1LIST);
        rcb(&self.mmio, JUMBO_RCB, 0, RCB_DISABLED, 0);
        rcb(&self.mmio, STD_RCB, self.rx_std_ring.bus(), STD_RCB_LENGTH, 0x6000);
        self.mmio.w32(RCVBDI_STD_THRESH, 25);
        self.mmio.w32(RCVBDI_JUMBO_THRESH, 0);
        self.mmio.w32(RCVBDI_STD_REPLENISH_LWM, 32);
        self.mmio.w32(RCVBDI_JUMBO_REPLENISH_LWM, 16);
        rcb(&self.mmio, SRAM_TX_RCB, self.tx_ring.bus(), (RING_LEN as u32) << 16, 0x4000);
        rcb(&self.mmio, SRAM_RX_RET_RCB, self.rx_ret_ring.bus(), (RING_LEN as u32) << 16, 0);
        for i in 0..8 {
            self.status_blk.w32(4 * i, 0);
        }
        self.mmio.w32(HOSTCC_STATUS_ADDR, (self.status_blk.bus() >> 32) as u32);
        self.mmio.w32(HOSTCC_STATUS_ADDR + 4, self.status_blk.bus() as u32);
        self.mmio.w32(HOSTCC_RX_TICKS, 25);
        self.mmio.w32(HOSTCC_TX_TICKS, 25);
        self.mmio.w32(HOSTCC_RX_MAX, 1);
        self.mmio.w32(HOSTCC_TX_MAX, 1);
        self.mmio.w32(HOSTCC_RX_MAX_INT, 1);
        self.mmio.w32(HOSTCC_TX_MAX_INT, 1);
        self.mmio.w32(HOSTCC_MODE, ENABLE | HOSTCC_MODE_32BYTE);
        self.mmio.w32(MAILBOX_SNDHOST_PROD_IDX_0, 0);
        self.mmio.w32(MAILBOX_RCVRET_CON_IDX_0, 0);
        self.mmio.w32(MAILBOX_RCV_STD_PROD_IDX, 0);
        for slot in 0..RING_LEN as u16 - 1 {
            self.post_rx(slot);
        }
        fence(Ordering::Release);
        self.mmio.w32(WDMAC_MODE, ENABLE | (1 << 29)); // publish status before interrupt
        self.mmio.w32(RDMAC_LSO_CRPTEN_CTRL, self.mmio.r32(RDMAC_LSO_CRPTEN_CTRL) | RDMAC_LSO_CRPTEN_CTRL_FIFO_FIX);
        self.mmio.w32(RDMAC_MODE, RDMAC_MODE_VALUE);
        for engine in BD_ENGINES {
            self.mmio.w32(engine, ENABLE);
        }
        self.mmio.w32(MAILBOX_RCV_STD_PROD_IDX, u32::from(self.rx_std_prod));
        self.mmio.w32(MAC_MODE, MAC_DMA);
        phy::sync_mac(&self.mmio, self.link);
        self.mmio.w32(MAC_TX_MODE, ENABLE | MAC_TX_MODE_MBUF_LOCKUP_FIX);
        self.mmio.w32(MAC_RX_MODE, ENABLE);
        self.mmio.w32(MISC_HOST_CTRL, HOST_CTRL | MASK_PCI_INT);
        self.mmio.w32(MAILBOX_INTERRUPT_0, 0);
    }

    pub fn poll_link(&mut self, clock: &impl Clock) -> NetLink {
        if self.running {
            self.link_poll = None;
            let link = phy::read_link(&self.mmio, clock).unwrap_or_default();
            self.set_link(link);
        }
        self.link
    }

    /// Start a periodic sample or continue a pending one without waiting for MDIO.
    pub fn service_link(&mut self, clock: &impl Clock, start: bool) -> NetLink {
        if !self.running || (!start && self.link_poll.is_none()) { return self.link; }
        let now = clock.now_ns();
        let poll = self.link_poll.get_or_insert_with(|| phy::LinkPoll::new(now));
        if let Some(link) = poll.advance(&self.mmio, now).unwrap_or(Some(NetLink::default())) {
            self.link_poll = None;
            self.set_link(link);
        }
        self.link
    }

    /// A link sample is under way: [`Self::service_link`] has to move it on.
    pub fn link_poll_active(&self) -> bool { self.link_poll.is_some() }

    fn set_link(&mut self, link: NetLink) {
        if self.link != link {
            phy::sync_mac(&self.mmio, link);
            self.link = link;
        }
    }

    fn ack(&mut self, status: StatusSnapshot) {
        // The 8-bit tag can wrap within one burst. Queue movement still needs an ACK.
        if self.rx_ret_cons == status.rx_ret_prod && self.last_ack != status {
            self.last_ack = status;
            // The NIC owns the status cache line. A CPU writeback could erase a newer DMA update.
            fence(Ordering::Release);
            self.mmio.w32(MAILBOX_INTERRUPT_0, u32::from(status.tag) << 24);
            let _ = self.mmio.r32(MAILBOX_INTERRUPT_0);
        }
    }

    pub fn ack_irq(&mut self) {
        if self.running {
            self.ack(StatusBlock::snapshot(&self.status_blk));
        }
    }

    /// Lets the chip send messages. Only after its PCI MSI capability was enabled; the other bits
    /// keep what the reset gave them.
    pub fn enable_messages(&mut self) {
        if self.running { self.mmio.w32(MSGINT_MODE, self.mmio.r32(MSGINT_MODE) | ENABLE); }
    }

    /// Only unmask once the PCIe endpoint and its interrupt receiver are both armed. False if the
    /// chip does not report the state asked for.
    pub fn set_interrupts(&mut self, enabled: bool) -> bool {
        if !self.running { return false; }
        let want = host_ctrl(enabled);
        self.mmio.w32(MISC_HOST_CTRL, want);
        // The upper half is the chip's revision.
        self.mmio.r32(MISC_HOST_CTRL) & 0xffff == want
    }

    pub fn stop(&mut self, clock: &impl Clock) -> Result<(), HalError> {
        self.running = false;
        self.link = NetLink::default();
        halt(&self.mmio, clock)
    }

    fn refresh_tx(&mut self) {
        self.tx_cons = (self.status_blk.r32(0x10) >> 16) as u16;
        fence(Ordering::Acquire);
    }

    /// Sample the DMA status once. Dropping the burst publishes all completed
    /// descriptors, even when the caller reaches its budget or exits early.
    pub fn batch(&mut self) -> impl NetDevice + '_ {
        let status = if self.running {
            let status = StatusBlock::snapshot(&self.status_blk);
            fence(Ordering::Acquire);
            self.tx_cons = status.tx_cons;
            status
        } else {
            StatusSnapshot::default()
        };
        Batch {
            status, tx: self.tx_prod, rx: self.rx_ret_cons, posted: self.rx_std_prod, nic: self,
        }
    }

    fn enqueue(&mut self, frame: &[u8]) -> bool {
        if !self.running || frame.is_empty() || frame.len() > ETH_MAX_FRAME {
            return false;
        }
        let end = next(self.tx_prod);
        if end == self.tx_cons || self.tx_cons >= RING_LEN as u16 {
            return false;
        }
        let offset = usize::from(self.tx_prod) * BUF_LEN;
        self.tx_bufs.write(offset, frame);
        if frame.len() < ETH_MIN_FRAME {
            self.tx_bufs.write(offset + frame.len(), &[0u8; ETH_MIN_FRAME][frame.len()..]);
        }
        let addr = self.tx_bufs.bus() + offset as u64;
        let len = frame.len().max(ETH_MIN_FRAME) as u32;
        TxBd { addr_hi: (addr >> 32) as u32, addr_lo: addr as u32, len_flags: (len << 16) | TXD_FLAG_END, vlan_tag: 0 }
            .put(&self.tx_ring, self.tx_prod);
        self.tx_prod = end;
        true
    }

    fn ring_tx(&self) {
        fence(Ordering::Release);
        self.mmio.w32(MAILBOX_SNDHOST_PROD_IDX_0, u32::from(self.tx_prod));
    }

    fn receive(&mut self, status: StatusSnapshot, out: &mut [u8]) -> Option<usize> {
        if !self.running || status.rx_ret_prod >= RING_LEN as u16 {
            return None;
        }
        // Only consume the finite batch that was published with this tag.
        while self.rx_ret_cons != status.rx_ret_prod {
            let bd = RxBd::get(&self.rx_ret_ring, self.rx_ret_cons);
            let len = (bd.idx_len as u16) as usize;
            // Only 511 buffers were posted. The return cookie identifies the buffer
            // independently of the return descriptor's position in its ring.
            let posted = bd.opaque < RING_LEN as u32 - 1;
            let good = posted
                && bd.type_flags & (RXD_FLAG_END | RXD_FLAG_ERROR) == RXD_FLAG_END
                && bd.err_vlan & RXD_ERR_MASK == 0
                && (CRC_LEN + 1..=BUF_LEN).contains(&len);
            let copied = if good {
                let n = (len - CRC_LEN).min(out.len());
                self.rx_bufs.read(bd.opaque as usize * BUF_LEN, &mut out[..n]);
                Some(n)
            } else {
                self.rx_bad += 1;
                None
            };
            if posted {
                self.post_rx(bd.opaque as u16);
            }
            self.rx_ret_cons = next(self.rx_ret_cons);
            if copied.is_some() {
                return copied;
            }
        }
        None
    }
}

struct Batch<'a, M: Mmio, B: DmaMem> {
    nic: &'a mut Bcm57762<M, B>,
    status: StatusSnapshot,
    tx: u16,
    rx: u16,
    posted: u16,
}

impl<M: Mmio, B: DmaMem> Batch<'_, M, B> {
    fn flush_tx(&mut self) {
        if self.tx != self.nic.tx_prod {
            self.nic.ring_tx();
            self.tx = self.nic.tx_prod;
        }
    }
}

impl<M: Mmio, B: DmaMem> Drop for Batch<'_, M, B> {
    fn drop(&mut self) {
        if !self.nic.running { return; }
        self.flush_tx();
        let nic = &mut self.nic;
        if self.rx != nic.rx_ret_cons {
            fence(Ordering::Release);
            if self.posted != nic.rx_std_prod {
                nic.mmio.w32(MAILBOX_RCV_STD_PROD_IDX, u32::from(nic.rx_std_prod));
            }
            nic.mmio.w32(MAILBOX_RCVRET_CON_IDX_0, u32::from(nic.rx_ret_cons));
        }
        nic.ack(self.status);
    }
}

impl<M: Mmio, B: DmaMem> NetDevice for Batch<'_, M, B> {
    fn mac(&self) -> [u8; 6] { self.nic.mac() }
    fn link(&self) -> NetLink { self.nic.link() }
    fn rx_bad(&self) -> u64 { self.nic.rx_bad() }

    fn send(&mut self, frame: &[u8]) -> bool {
        // OTA replies can wait for room inside a burst. Make progress even
        // when they fill the ring or wait for the last ACK to leave the wire.
        if self.nic.running && next(self.nic.tx_prod) == self.nic.tx_cons {
            self.flush_tx();
            self.nic.refresh_tx();
        }
        self.nic.enqueue(frame)
    }

    fn tx_idle(&mut self) -> bool {
        self.flush_tx();
        self.nic.tx_idle()
    }

    fn recv(&mut self, out: &mut [u8]) -> Option<usize> {
        self.nic.receive(self.status, out)
    }
}

impl<M: Mmio, B: DmaMem> NetDevice for Bcm57762<M, B> {
    fn mac(&self) -> [u8; 6] {
        self.mac
    }
    fn link(&self) -> NetLink {
        self.link
    }
    fn rx_bad(&self) -> u64 {
        self.rx_bad
    }

    fn send(&mut self, frame: &[u8]) -> bool {
        if !self.running { return false; }
        self.refresh_tx();
        if !self.enqueue(frame) { return false; }
        self.ring_tx();
        true
    }

    fn tx_idle(&mut self) -> bool {
        if !self.running {
            return true;
        }
        self.refresh_tx();
        self.tx_prod == self.tx_cons
    }

    fn recv(&mut self, out: &mut [u8]) -> Option<usize> {
        self.batch().recv(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    /// An MDIO port that answers each read `busy` polls after it was issued: link up, 1 Gb/s.
    struct Mdio { command: Cell<u32>, busy: Cell<u32> }
    impl Mmio for Mdio {
        fn r8(&self, _: u32) -> u8 { 0 }
        fn w8(&self, _: u32, _: u8) {}
        fn r16(&self, _: u32) -> u16 { 0 }
        fn w16(&self, _: u32, _: u16) {}
        fn r32(&self, off: u32) -> u32 {
            if off != MAC_MI_COM { return 0; }
            if self.busy.get() != 0 {
                self.busy.set(self.busy.get() - 1);
                return MI_BUSY;
            }
            if (self.command.get() >> 16) & 31 == 1 { 4 } else { 7 << 8 }
        }
        fn w32(&self, off: u32, v: u32) {
            if off == MAC_MI_COM {
                self.command.set(v);
                self.busy.set(2);
            }
        }
    }

    struct NoMem;
    impl DmaMem for NoMem {
        fn bus(&self) -> u64 { 0 }
        fn len(&self) -> usize { 0 }
        fn read(&self, _: usize, _: &mut [u8]) {}
        fn write(&self, _: usize, _: &[u8]) {}
        fn r32(&self, _: usize) -> u32 { 0 }
        fn w32(&self, _: usize, _: u32) {}
        fn r64(&self, _: usize) -> u64 { 0 }
        fn w64(&self, _: usize, _: u64) {}
    }

    struct Still;
    impl Clock for Still {
        fn now_ns(&self) -> u64 { 0 }
        fn wait(&self, _: u64) {}
    }

    #[test]
    fn a_link_sample_is_active_only_from_its_start_to_its_answer() {
        let mut nic = Bcm57762 {
            mmio: Mdio { command: Cell::new(0), busy: Cell::new(0) }, status_blk: NoMem, tx_ring: NoMem, rx_std_ring: NoMem,
            rx_ret_ring: NoMem, tx_bufs: NoMem, rx_bufs: NoMem, tx_prod: 0, tx_cons: 0, rx_std_prod: 0, rx_ret_cons: 0,
            last_ack: StatusSnapshot::default(), mac: [0; 6], link: NetLink::default(), link_poll: None, rx_bad: 0, running: true,
        };
        nic.service_link(&Still, false);
        assert!(!nic.link_poll_active(), "nobody asked for a sample");
        nic.service_link(&Still, true);
        let steps = (1..100).find(|_| {
            assert!(nic.link_poll_active());
            nic.service_link(&Still, false);
            !nic.link_poll_active()
        });
        assert!(steps.is_some_and(|n| n > 1) && nic.link().up);
    }
}
