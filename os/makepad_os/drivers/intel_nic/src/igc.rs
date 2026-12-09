//! Intel `igc` (I225 / I226) 2.5GbE PCIe Ethernet controller driver.
//!
//! Uses Queue 0 advanced one-buffer RX descriptors (`0xC000`) and advanced data TX descriptors
//! (`0xE000`) over coherent DMA rings, with extended MSI-X/MSI interrupt routing (`EICR`/`EIMS`,
//! `IVAR0`/`IVAR_MISC`) and explicit auto-mask disabled so the kernel's generic IRQ shim never
//! stalls.

use crate::regs::{
    alloc_rings_and_bufs, free_rings_and_bufs, igc_reg, poll_until, read_mac_eerd, read_ral_rah,
    write_ral_rah, IgcTxDesc, CTRL, CTRL_EXT, CTRL_EXT_DRV_LOAD, CTRL_EXT_NS_DIS, CTRL_FD,
    CTRL_RST, CTRL_SLU, DESC_LEN, EERD_IGC, EVT_LINK, EVT_RX, EVT_TX, IGC_RXD_ERR_MASK,
    IGC_RXD_STAT_DD, IGC_RXD_STAT_EOP, IGC_STATUS_SPEED_2500, IGC_TXD_STAT_DD, MTA, MTA_ENTRIES,
    RCTL, RCTL_BAM, RCTL_EN, RCTL_SECRC, RING_BYTES, STATUS, STATUS_FD, STATUS_LU,
    STATUS_SPEED_MASK, STATUS_SPEED_SHIFT, TCTL, TCTL_COLD_FD, TCTL_CT_DEFAULT, TCTL_EN, TCTL_PSP,
};
use crate::{IrqEvents, LinkStatus, BUF_BYTES, MAX_FRAME, MIN_FRAME, RING_LEN};
use core::sync::atomic::{fence, AtomicU8, Ordering};
use makepad_os_core::drv::{Clock, DmaAlloc, DmaMem, Mmio};
use makepad_os_core::hal::HalError;

const RESET_DELAY_NS: u64 = 10_000_000;
const RESET_TIMEOUT_NS: u64 = 200_000_000;
const QUEUE_ENABLE_TIMEOUT_NS: u64 = 50_000_000;
const POLL_STEP_NS: u64 = 100_000;

/// Static lock-free quiesce for I225/I226: masks all interrupts, stops RX/TX and Queue 0,
/// and issues a bounded global reset via BAR0 MMIO alone.
pub fn halt<M: Mmio>(mmio: &M, clock: &dyn Clock) {
    mmio.w32(igc_reg::IMC, u32::MAX);
    mmio.w32(igc_reg::EIMC, u32::MAX);
    mmio.w32(RCTL, 0);
    mmio.w32(TCTL, 0);
    mmio.w32(igc_reg::RXDCTL0, 0);
    mmio.w32(igc_reg::TXDCTL0, 0);
    let _ = mmio.r32(igc_reg::ICR);
    mmio.w32(igc_reg::EICR, u32::MAX);

    let ctrl = mmio.r32(CTRL);
    mmio.w32(CTRL, ctrl | CTRL_RST);
    clock.wait(RESET_DELAY_NS);
    let _ = poll_until(clock, RESET_TIMEOUT_NS, POLL_STEP_NS, || {
        (mmio.r32(CTRL) & CTRL_RST) == 0
    });

    mmio.w32(igc_reg::IMC, u32::MAX);
    mmio.w32(igc_reg::EIMC, u32::MAX);
    mmio.w32(RCTL, 0);
    mmio.w32(TCTL, 0);
    let _ = mmio.r32(igc_reg::ICR);
    mmio.w32(igc_reg::EICR, u32::MAX);
}

fn read_link<M: Mmio>(mmio: &M) -> LinkStatus {
    let status = mmio.r32(STATUS);
    if (status & STATUS_LU) == 0 {
        return LinkStatus { up: false, full_duplex: false, speed_mbps: 0 };
    }
    let full_duplex = (status & STATUS_FD) != 0;
    let speed_mbps = match (status >> STATUS_SPEED_SHIFT) & STATUS_SPEED_MASK {
        0 => 10,
        1 => 100,
        _ if (status & IGC_STATUS_SPEED_2500) != 0 => 2500,
        _ => 1000,
    };
    LinkStatus { up: true, full_duplex, speed_mbps }
}

pub struct IgcNic<M: Mmio, B: DmaMem> {
    mmio: M,
    tx_ring: B,
    rx_ring: B,
    tx_bufs: B,
    rx_bufs: B,
    tx_cur: u16,
    tx_dirty: u16,
    rx_cur: u16,
    rx_in_jumbo: bool,
    mac: [u8; 6],
    rx_bad: u64,
    events: AtomicU8,
}

impl<M: Mmio, B: DmaMem> IgcNic<M, B> {
    /// Brings up an Intel I225/I226 controller on BAR0.
    ///
    /// On any failure (reset timeout, invalid MAC, DMA OOM, queue enable timeout), frees all
    /// allocated DMA buffers and leaves the controller silenced.
    pub fn start<A: DmaAlloc<Buf = B>>(
        mmio: M,
        dma: &mut A,
        clock: &dyn Clock,
    ) -> Result<Self, HalError> {
        // 1. Mask all interrupts and stop RX/TX.
        mmio.w32(igc_reg::IMC, u32::MAX);
        mmio.w32(igc_reg::EIMC, u32::MAX);
        mmio.w32(RCTL, 0);
        mmio.w32(TCTL, 0);
        let _ = mmio.r32(STATUS);

        // 2. Read MAC from RAL0/RAH0 before reset; fallback to NVM words 0..3 via EERD.
        let mac = match read_ral_rah(&mmio, true) {
            Some(mac) => mac,
            None => read_mac_eerd(&mmio, clock, EERD_IGC)?,
        };

        // 3. Global reset (10 ms settle, 200 ms poll).
        let ctrl = mmio.r32(CTRL);
        mmio.w32(CTRL, ctrl | CTRL_RST);
        clock.wait(RESET_DELAY_NS);
        if !poll_until(clock, RESET_TIMEOUT_NS, POLL_STEP_NS, || {
            (mmio.r32(CTRL) & CTRL_RST) == 0
        }) {
            return Err(HalError::Io);
        }
        mmio.w32(igc_reg::IMC, u32::MAX);
        mmio.w32(igc_reg::EIMC, u32::MAX);
        let _ = mmio.r32(igc_reg::ICR);
        mmio.w32(igc_reg::EICR, u32::MAX);

        // 4. Signal driver ownership, set link-up + full-duplex, restore MAC, zero MTA.
        let ctrl_ext = (mmio.r32(CTRL_EXT) | CTRL_EXT_DRV_LOAD) & !CTRL_EXT_NS_DIS;
        mmio.w32(CTRL_EXT, ctrl_ext);
        mmio.w32(CTRL, mmio.r32(CTRL) | CTRL_SLU | CTRL_FD);
        write_ral_rah(&mmio, mac);
        for i in 0..MTA_ENTRIES {
            mmio.w32(MTA + i * 4, 0);
        }

        // 5. Allocate coherent DMA rings and 2 KiB packet buffer pools (clean rollback on OOM).
        let [tx_ring, rx_ring, tx_bufs, rx_bufs] = alloc_rings_and_bufs(dma)?;

        for slot in 0..RING_LEN {
            let d = slot * DESC_LEN;
            let buf_off = (slot * BUF_BYTES) as u64;
            // RX Read descriptor: pkt_addr at 0..8, hdr_addr = 0 at 8..16.
            rx_ring.w64(d, rx_bufs.bus() + buf_off);
            rx_ring.w64(d + 8, 0);
            // TX descriptor cleared (DD = 0).
            tx_ring.w64(d, 0);
            tx_ring.w64(d + 8, 0);
        }
        fence(Ordering::Release);

        // 6. Program RX Queue 0.
        mmio.w32(igc_reg::RDBAL0, rx_ring.bus() as u32);
        mmio.w32(igc_reg::RDBAH0, (rx_ring.bus() >> 32) as u32);
        mmio.w32(igc_reg::RDLEN0, RING_BYTES as u32);
        mmio.w32(
            igc_reg::SRRCTL0,
            igc_reg::SRRCTL_BSIZE_2K | igc_reg::SRRCTL_DESCTYPE_ADV_ONEBUF,
        );
        mmio.w32(igc_reg::RDH0, 0);
        mmio.w32(igc_reg::RDT0, 0);
        mmio.w32(igc_reg::RXDCTL0, mmio.r32(igc_reg::RXDCTL0) | igc_reg::RXDCTL_ENABLE);
        if !poll_until(clock, QUEUE_ENABLE_TIMEOUT_NS, POLL_STEP_NS, || {
            (mmio.r32(igc_reg::RXDCTL0) & igc_reg::RXDCTL_ENABLE) != 0
        }) {
            mmio.w32(igc_reg::RXDCTL0, 0);
            free_rings_and_bufs(dma, [tx_ring, rx_ring, tx_bufs, rx_bufs]);
            return Err(HalError::Io);
        }
        mmio.w32(igc_reg::RDT0, (RING_LEN - 1) as u32);
        mmio.w32(RCTL, RCTL_EN | RCTL_BAM | RCTL_SECRC);

        // 7. Program TX Queue 0.
        mmio.w32(igc_reg::TDBAL0, tx_ring.bus() as u32);
        mmio.w32(igc_reg::TDBAH0, (tx_ring.bus() >> 32) as u32);
        mmio.w32(igc_reg::TDLEN0, RING_BYTES as u32);
        mmio.w32(igc_reg::TDH0, 0);
        mmio.w32(igc_reg::TDT0, 0);
        mmio.w32(igc_reg::TXDCTL0, mmio.r32(igc_reg::TXDCTL0) | igc_reg::TXDCTL_ENABLE);
        if !poll_until(clock, QUEUE_ENABLE_TIMEOUT_NS, POLL_STEP_NS, || {
            (mmio.r32(igc_reg::TXDCTL0) & igc_reg::TXDCTL_ENABLE) != 0
        }) {
            mmio.w32(RCTL, 0);
            mmio.w32(igc_reg::RXDCTL0, 0);
            mmio.w32(igc_reg::TXDCTL0, 0);
            free_rings_and_bufs(dma, [tx_ring, rx_ring, tx_bufs, rx_bufs]);
            return Err(HalError::Io);
        }
        mmio.w32(TCTL, TCTL_EN | TCTL_PSP | TCTL_CT_DEFAULT | TCTL_COLD_FD);

        // 8. Configure MSI-X/MSI routing (keep EIAME=0, EIAC=0, IAM=0 so kernel IRQ shim never stalls).
        mmio.w32(igc_reg::GPIE, igc_reg::GPIE_MSIX_MODE | igc_reg::GPIE_PBA);
        mmio.w32(igc_reg::EIAC, 0);
        mmio.w32(igc_reg::IAM, 0);
        mmio.w32(igc_reg::IVAR0, igc_reg::IVAR0_Q0_VEC0);
        mmio.w32(igc_reg::IVAR_MISC, igc_reg::IVAR_MISC_OTHER_VEC0);
        let _ = mmio.r32(igc_reg::ICR);
        mmio.w32(igc_reg::EICR, u32::MAX);
        mmio.w32(igc_reg::IMS, igc_reg::IMS_LSC);
        mmio.w32(igc_reg::EIMS, igc_reg::EIMS_ENABLE);

        Ok(Self {
            mmio,
            tx_ring,
            rx_ring,
            tx_bufs,
            rx_bufs,
            tx_cur: 0,
            tx_dirty: 0,
            rx_cur: 0,
            rx_in_jumbo: false,
            mac,
            rx_bad: 0,
            events: AtomicU8::new(0),
        })
    }

    fn reclaim_tx(&mut self) {
        while self.tx_dirty != self.tx_cur {
            let slot = (self.tx_dirty as usize) % RING_LEN;
            let status = self.tx_ring.r32(slot * DESC_LEN + 12);
            if (status & IGC_TXD_STAT_DD) == 0 {
                break;
            }
            self.tx_dirty = self.tx_dirty.wrapping_add(1);
        }
    }

    /// Transmits one Ethernet frame, zero-padding frames shorter than 60 bytes.
    pub fn send(&mut self, frame: &[u8]) -> bool {
        self.reclaim_tx();
        if frame.is_empty()
            || frame.len() > MAX_FRAME
            || (self.tx_cur.wrapping_sub(self.tx_dirty) as usize) >= RING_LEN - 1
        {
            return false;
        }
        let slot = (self.tx_cur as usize) % RING_LEN;
        let buf_off = slot * BUF_BYTES;
        self.tx_bufs.write(buf_off, frame);
        if frame.len() < MIN_FRAME {
            self.tx_bufs.write(buf_off + frame.len(), &[0u8; MIN_FRAME][frame.len()..]);
        }
        let wire_len = frame.len().max(MIN_FRAME);
        let desc = IgcTxDesc::new_data(self.tx_bufs.bus() + buf_off as u64, wire_len);
        let d = slot * DESC_LEN;
        self.tx_ring.w64(d, desc.buf_addr);
        self.tx_ring.w32(d + 8, desc.cmd_type_len);
        self.tx_ring.w32(d + 12, desc.olinfo_status);
        fence(Ordering::Release);
        self.tx_cur = self.tx_cur.wrapping_add(1);
        self.mmio.w32(igc_reg::TDT0, ((self.tx_cur as usize) % RING_LEN) as u32);
        true
    }

    fn ack_irqs(&self) {
        let mut bits = 0u8;
        let eicr = self.mmio.r32(igc_reg::EICR);
        if eicr != 0 {
            self.mmio.w32(igc_reg::EICR, eicr);
            if (eicr & igc_reg::EICR_Q0) != 0 {
                bits |= EVT_RX | EVT_TX;
            }
            if (eicr & igc_reg::EICR_OTHER) != 0 {
                let icr = self.mmio.r32(igc_reg::ICR);
                if icr != 0 {
                    self.mmio.w32(igc_reg::ICR, icr);
                    if (icr & igc_reg::IMS_LSC) != 0 {
                        bits |= EVT_LINK;
                    }
                }
            }
        } else {
            let icr = self.mmio.r32(igc_reg::ICR);
            if icr != 0 {
                self.mmio.w32(igc_reg::ICR, icr);
                if (icr & igc_reg::IMS_LSC) != 0 {
                    bits |= EVT_LINK;
                }
            }
        }
        if bits != 0 {
            self.events.fetch_or(bits, Ordering::AcqRel);
        }
    }

    /// Copies the next complete valid received frame into `out` (truncating if `out` is smaller).
    /// Bad frames and multi-descriptor fragments are counted in `rx_bad` and skipped.
    pub fn recv(&mut self, out: &mut [u8]) -> Option<usize> {
        let mut acknowledged = false;
        for _ in 0..=RING_LEN {
            let slot = (self.rx_cur as usize) % RING_LEN;
            let d = slot * DESC_LEN;
            let status_err = self.rx_ring.r32(d + 8);
            if (status_err & IGC_RXD_STAT_DD) == 0 {
                if acknowledged {
                    return None;
                }
                self.ack_irqs();
                acknowledged = true;
                continue;
            }
            fence(Ordering::Acquire);
            let eop = (status_err & IGC_RXD_STAT_EOP) != 0;
            let len = (self.rx_ring.r32(d + 12) & 0xFFFF) as usize;
            let mut delivered = None;

            if !eop {
                if !self.rx_in_jumbo {
                    self.rx_bad += 1;
                }
                self.rx_in_jumbo = true;
            } else if self.rx_in_jumbo {
                self.rx_in_jumbo = false;
            } else if (status_err & IGC_RXD_ERR_MASK) == 0 && len > 0 && len <= BUF_BYTES {
                let copied = len.min(out.len());
                self.rx_bufs.read(slot * BUF_BYTES, &mut out[..copied]);
                delivered = Some(copied);
            } else {
                self.rx_bad += 1;
            }

            // Re-arm RX read descriptor and advance tail.
            self.rx_ring.w64(d, self.rx_bufs.bus() + (slot * BUF_BYTES) as u64);
            self.rx_ring.w64(d + 8, 0);
            fence(Ordering::Release);
            self.mmio.w32(igc_reg::RDT0, slot as u32);
            self.rx_cur = self.rx_cur.wrapping_add(1);

            if delivered.is_some() {
                return delivered;
            }
        }
        None
    }

    pub fn tx_idle(&mut self) -> bool {
        self.reclaim_tx();
        self.tx_dirty == self.tx_cur
    }

    pub fn link(&self) -> LinkStatus {
        read_link(&self.mmio)
    }

    pub fn mac(&self) -> [u8; 6] {
        self.mac
    }

    pub fn rx_bad(&self) -> u64 {
        self.rx_bad
    }

    pub fn take_events(&self) -> IrqEvents {
        self.ack_irqs();
        let bits = self.events.swap(0, Ordering::AcqRel);
        IrqEvents {
            rx: (bits & EVT_RX) != 0,
            tx: (bits & EVT_TX) != 0,
            link_change: (bits & EVT_LINK) != 0,
        }
    }

    pub fn stop(&mut self, clock: &dyn Clock) {
        halt(&self.mmio, clock);
        self.tx_dirty = self.tx_cur;
        self.events.store(0, Ordering::Release);
    }
}
