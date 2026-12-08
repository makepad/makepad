//! Intel `e1000e` 1GbE PCIe Ethernet controller driver:
//! - Discrete PCIe 82574L (including QEMU `-device e1000e`), with MSI-X `IVAR` (`0x8008_0808`),
//!   `EERD` MAC fallback, and `SWSM` semaphore.
//! - Integrated PCH 82577 / 82578 / 82579 / I217 / I218 / I219, with single-vector MSI,
//!   `EXTCNF_CTRL.SWFLAG` semaphore, and BIOS/ME-populated `RAL0`/`RAH0`.
//!
//! Uses legacy 16-byte RX and TX descriptors (universally supported across 82574L, QEMU, and PCH).
//! Explicitly keeps `CTRL_EXT.IAME = 0`, `EIAC = 0`, `IAM = 0` so the kernel's generic IRQ shim
//! never stalls on auto-masked interrupts.

use crate::regs::{
    alloc_rings_and_bufs, e1000e_reg, poll_until, read_mac_eerd, read_ral_rah, write_ral_rah,
    E1000eTxDesc, CTRL, CTRL_EXT, CTRL_EXT_DRV_LOAD, CTRL_EXT_IAME, CTRL_FD, CTRL_RST, CTRL_SLU,
    DESC_LEN, E1000_RXD_ERR_MASK, E1000_RXD_STAT_DD, E1000_RXD_STAT_EOP, E1000_TXD_STAT_DD,
    EERD_E1000E, EVT_LINK, EVT_RX, EVT_TX, EXTCNF_CTRL, EXTCNF_CTRL_SWFLAG, MTA, MTA_ENTRIES, RCTL,
    RCTL_BAM, RCTL_BSIZE_2048, RCTL_EN, RCTL_SECRC, RING_BYTES, STATUS, STATUS_FD, STATUS_LU,
    STATUS_SPEED_MASK, STATUS_SPEED_SHIFT, SWSM, SWSM_SMBI, SWSM_SWESMBI, TCTL, TCTL_COLD_FD,
    TCTL_CT_DEFAULT, TCTL_EN, TCTL_PSP, TIPG, TIPG_DEFAULT,
};
use crate::{IntelFamily, IrqEvents, LinkStatus, BUF_BYTES, MAX_FRAME, MIN_FRAME, RING_LEN};
use core::sync::atomic::{fence, AtomicU8, Ordering};
use makepad_os_core::drv::{Clock, DmaAlloc, DmaMem, Mmio};
use makepad_os_core::hal::HalError;

const RESET_DELAY_NS: u64 = 10_000_000;
const RESET_TIMEOUT_NS: u64 = 200_000_000;
const SEM_TIMEOUT_NS: u64 = 50_000_000;
const POLL_STEP_NS: u64 = 100_000;

fn acquire_sw_sem<M: Mmio>(
    family: IntelFamily,
    mmio: &M,
    clock: &dyn Clock,
) -> Result<(), HalError> {
    match family {
        IntelFamily::E1000ePch => {
            let acquired = poll_until(clock, SEM_TIMEOUT_NS, POLL_STEP_NS, || {
                let v = mmio.r32(EXTCNF_CTRL);
                mmio.w32(EXTCNF_CTRL, v | EXTCNF_CTRL_SWFLAG);
                (mmio.r32(EXTCNF_CTRL) & EXTCNF_CTRL_SWFLAG) != 0
            });
            if acquired { Ok(()) } else { Err(HalError::Io) }
        }
        IntelFamily::E1000eDiscrete => {
            // Phase 1: acquire SMBI (reading SWSM atomically claims SMBI when 0).
            if !poll_until(clock, SEM_TIMEOUT_NS, POLL_STEP_NS, || {
                (mmio.r32(SWSM) & SWSM_SMBI) == 0
            }) {
                return Err(HalError::Io);
            }
            // Phase 2: acquire SWESMBI.
            let acquired = poll_until(clock, SEM_TIMEOUT_NS, POLL_STEP_NS, || {
                let v = mmio.r32(SWSM);
                mmio.w32(SWSM, v | SWSM_SMBI | SWSM_SWESMBI);
                (mmio.r32(SWSM) & SWSM_SWESMBI) != 0
            });
            if !acquired {
                let v = mmio.r32(SWSM);
                mmio.w32(SWSM, v & !(SWSM_SMBI | SWSM_SWESMBI));
                return Err(HalError::Io);
            }
            Ok(())
        }
        IntelFamily::Igc => Err(HalError::Unsupported),
    }
}

fn release_sw_sem<M: Mmio>(family: IntelFamily, mmio: &M) {
    match family {
        IntelFamily::E1000ePch => {
            let v = mmio.r32(EXTCNF_CTRL);
            mmio.w32(EXTCNF_CTRL, v & !EXTCNF_CTRL_SWFLAG);
        }
        IntelFamily::E1000eDiscrete => {
            let v = mmio.r32(SWSM);
            mmio.w32(SWSM, v & !(SWSM_SMBI | SWSM_SWESMBI));
        }
        IntelFamily::Igc => {}
    }
}

/// Static lock-free quiesce for `e1000e` (both 82574L and PCH): masks interrupts, disables RX/TX,
/// clears MSI-X routing on discrete 82574L, and issues a bounded global reset via BAR0 MMIO alone.
pub fn halt<M: Mmio>(family: IntelFamily, mmio: &M, clock: &dyn Clock) {
    mmio.w32(e1000e_reg::IMC, u32::MAX);
    mmio.w32(RCTL, 0);
    mmio.w32(TCTL, 0);
    if family == IntelFamily::E1000eDiscrete {
        mmio.w32(e1000e_reg::EIAC, 0);
        mmio.w32(e1000e_reg::IAM, 0);
        mmio.w32(e1000e_reg::IVAR, 0);
    }
    let icr = mmio.r32(e1000e_reg::ICR);
    if icr != 0 {
        mmio.w32(e1000e_reg::ICR, icr);
    }

    let ctrl = mmio.r32(CTRL);
    mmio.w32(CTRL, ctrl | CTRL_RST);
    clock.wait(RESET_DELAY_NS);
    let _ = poll_until(clock, RESET_TIMEOUT_NS, POLL_STEP_NS, || {
        (mmio.r32(CTRL) & CTRL_RST) == 0
    });

    mmio.w32(e1000e_reg::IMC, u32::MAX);
    mmio.w32(RCTL, 0);
    mmio.w32(TCTL, 0);
    let icr = mmio.r32(e1000e_reg::ICR);
    if icr != 0 {
        mmio.w32(e1000e_reg::ICR, icr);
    }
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
        _ => 1000,
    };
    LinkStatus { up: true, full_duplex, speed_mbps }
}

pub struct E1000eNic<M: Mmio, B: DmaMem> {
    family: IntelFamily,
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

impl<M: Mmio, B: DmaMem> E1000eNic<M, B> {
    /// Brings up an Intel 82574L (`E1000eDiscrete`) or PCH (`E1000ePch`) controller on BAR0.
    pub fn start<A: DmaAlloc<Buf = B>>(
        family: IntelFamily,
        mmio: M,
        dma: &mut A,
        clock: &dyn Clock,
    ) -> Result<Self, HalError> {
        if !matches!(family, IntelFamily::E1000eDiscrete | IntelFamily::E1000ePch) {
            return Err(HalError::Unsupported);
        }

        // 1. Mask all interrupts and stop RX/TX.
        mmio.w32(e1000e_reg::IMC, u32::MAX);
        mmio.w32(RCTL, 0);
        mmio.w32(TCTL, 0);
        let _ = mmio.r32(STATUS);

        // 2. Acquire family semaphore around MAC read + global reset.
        acquire_sw_sem(family, &mmio, clock)?;

        // 3. Read MAC before reset: RAL0/RAH0 first; on 82574L fall back to EERD words 0..3.
        let mac_res = match family {
            IntelFamily::E1000eDiscrete => match read_ral_rah(&mmio, true) {
                Some(mac) => Ok(mac),
                None => read_mac_eerd(&mmio, clock, EERD_E1000E),
            },
            IntelFamily::E1000ePch => read_ral_rah(&mmio, true)
                .or_else(|| read_ral_rah(&mmio, false))
                .ok_or(HalError::Corrupt),
            IntelFamily::Igc => Err(HalError::Unsupported),
        };
        let mac = match mac_res {
            Ok(mac) => mac,
            Err(e) => {
                release_sw_sem(family, &mmio);
                return Err(e);
            }
        };

        // 4. Global reset (10 ms settle, 200 ms poll).
        let ctrl = mmio.r32(CTRL);
        mmio.w32(CTRL, ctrl | CTRL_RST);
        clock.wait(RESET_DELAY_NS);
        let reset_ok = poll_until(clock, RESET_TIMEOUT_NS, POLL_STEP_NS, || {
            (mmio.r32(CTRL) & CTRL_RST) == 0
        });
        release_sw_sem(family, &mmio);
        if !reset_ok {
            return Err(HalError::Io);
        }

        mmio.w32(e1000e_reg::IMC, u32::MAX);
        let icr = mmio.r32(e1000e_reg::ICR);
        if icr != 0 {
            mmio.w32(e1000e_reg::ICR, icr);
        }

        // 5. Driver loaded (explicitly keep CTRL_EXT.IAME = 0!), SLU|FD, restore MAC, zero MTA.
        let ctrl_ext = (mmio.r32(CTRL_EXT) | CTRL_EXT_DRV_LOAD) & !CTRL_EXT_IAME;
        mmio.w32(CTRL_EXT, ctrl_ext);
        mmio.w32(CTRL, mmio.r32(CTRL) | CTRL_SLU | CTRL_FD);
        write_ral_rah(&mmio, mac);
        for i in 0..MTA_ENTRIES {
            mmio.w32(MTA + i * 4, 0);
        }

        // 6. Allocate coherent DMA rings and 2 KiB packet buffers (clean rollback on OOM).
        let [tx_ring, rx_ring, tx_bufs, rx_bufs] = alloc_rings_and_bufs(dma)?;

        for slot in 0..RING_LEN {
            let d = slot * DESC_LEN;
            let buf_off = (slot * BUF_BYTES) as u64;
            // Legacy RX descriptor: addr at 0..8, len/csum/status/errors/special cleared at 8..16.
            rx_ring.w64(d, rx_bufs.bus() + buf_off);
            rx_ring.w64(d + 8, 0);
            // Legacy TX descriptor cleared.
            tx_ring.w64(d, 0);
            tx_ring.w64(d + 8, 0);
        }
        fence(Ordering::Release);

        // 7. Program RX ring and enable receiver.
        mmio.w32(e1000e_reg::RDBAL, rx_ring.bus() as u32);
        mmio.w32(e1000e_reg::RDBAH, (rx_ring.bus() >> 32) as u32);
        mmio.w32(e1000e_reg::RDLEN, RING_BYTES as u32);
        mmio.w32(e1000e_reg::RDH, 0);
        mmio.w32(e1000e_reg::RDT, (RING_LEN - 1) as u32);
        mmio.w32(e1000e_reg::RDTR, 0);
        mmio.w32(e1000e_reg::RXDCTL, e1000e_reg::XDCTL_GRAN);
        mmio.w32(RCTL, RCTL_EN | RCTL_BAM | RCTL_BSIZE_2048 | RCTL_SECRC);

        // 8. Program TX ring and enable transmitter.
        mmio.w32(e1000e_reg::TDBAL, tx_ring.bus() as u32);
        mmio.w32(e1000e_reg::TDBAH, (tx_ring.bus() >> 32) as u32);
        mmio.w32(e1000e_reg::TDLEN, RING_BYTES as u32);
        mmio.w32(e1000e_reg::TDH, 0);
        mmio.w32(e1000e_reg::TDT, 0);
        mmio.w32(e1000e_reg::TXDCTL, e1000e_reg::XDCTL_GRAN);
        mmio.w32(TIPG, TIPG_DEFAULT);
        mmio.w32(TCTL, TCTL_EN | TCTL_PSP | TCTL_CT_DEFAULT | TCTL_COLD_FD);

        // 9. Program interrupts (discrete 82574L MSI-X vs PCH single MSI).
        mmio.w32(e1000e_reg::ITR, e1000e_reg::ITR_DEFAULT);
        let icr = mmio.r32(e1000e_reg::ICR);
        if icr != 0 {
            mmio.w32(e1000e_reg::ICR, icr);
        }
        match family {
            IntelFamily::E1000eDiscrete => {
                // Keep EIAC/IAM/EITR0 = 0 so interrupts are never auto-masked under kernel IRQ shim.
                mmio.w32(e1000e_reg::EIAC, 0);
                mmio.w32(e1000e_reg::IAM, 0);
                mmio.w32(e1000e_reg::EITR0, 0);
                mmio.w32(e1000e_reg::IVAR, e1000e_reg::IVAR_DISCRETE_VEC0);
                mmio.w32(e1000e_reg::IMS, e1000e_reg::IMS_DISCRETE);
            }
            IntelFamily::E1000ePch => {
                // Never touch 0x00DC..0x00E8 on PCH variants.
                mmio.w32(e1000e_reg::IMS, e1000e_reg::IMS_PCH);
            }
            IntelFamily::Igc => {}
        }

        Ok(Self {
            family,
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
            let status = self.tx_ring.r32(slot * DESC_LEN + 12) as u8;
            if (status & E1000_TXD_STAT_DD) == 0 {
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
        let wire_len = frame.len().max(MIN_FRAME) as u16;
        let desc = E1000eTxDesc::new_frame(self.tx_bufs.bus() + buf_off as u64, wire_len);
        let d = slot * DESC_LEN;
        self.tx_ring.w64(d, desc.addr);
        self.tx_ring.w32(d + 8, u32::from(desc.len) | (u32::from(desc.cmd) << 24));
        self.tx_ring.w32(d + 12, 0);
        fence(Ordering::Release);
        self.tx_cur = self.tx_cur.wrapping_add(1);
        self.mmio.w32(e1000e_reg::TDT, ((self.tx_cur as usize) % RING_LEN) as u32);
        true
    }

    fn ack_irqs(&self) {
        let icr = self.mmio.r32(e1000e_reg::ICR);
        if icr != 0 {
            self.mmio.w32(e1000e_reg::ICR, icr);
            let mut bits = 0u8;
            if (icr & (e1000e_reg::ICR_RXQ0 | e1000e_reg::ICR_RXT0)) != 0 {
                bits |= EVT_RX;
            }
            if (icr & (e1000e_reg::ICR_TXQ0 | e1000e_reg::ICR_TXDW)) != 0 {
                bits |= EVT_TX;
            }
            if (icr & e1000e_reg::ICR_LSC) != 0 {
                bits |= EVT_LINK;
            }
            if bits != 0 {
                self.events.fetch_or(bits, Ordering::AcqRel);
            }
        }
    }

    /// Copies the next complete valid received frame into `out` (truncating if `out` is smaller).
    /// Multi-descriptor fragments and errored frames are counted in `rx_bad` and skipped.
    pub fn recv(&mut self, out: &mut [u8]) -> Option<usize> {
        let mut acknowledged = false;
        for _ in 0..=RING_LEN {
            let slot = (self.rx_cur as usize) % RING_LEN;
            let d = slot * DESC_LEN;
            let word3 = self.rx_ring.r32(d + 12);
            let status = word3 as u8;
            let errors = (word3 >> 8) as u8;
            if (status & E1000_RXD_STAT_DD) == 0 {
                if acknowledged {
                    return None;
                }
                self.ack_irqs();
                acknowledged = true;
                continue;
            }
            fence(Ordering::Acquire);
            let eop = (status & E1000_RXD_STAT_EOP) != 0;
            let len = (self.rx_ring.r32(d + 8) & 0xFFFF) as usize;
            let mut delivered = None;

            if !eop {
                if !self.rx_in_jumbo {
                    self.rx_bad += 1;
                }
                self.rx_in_jumbo = true;
            } else if self.rx_in_jumbo {
                self.rx_in_jumbo = false;
            } else if (errors & E1000_RXD_ERR_MASK) == 0 && len > 0 && len <= BUF_BYTES {
                let copied = len.min(out.len());
                self.rx_bufs.read(slot * BUF_BYTES, &mut out[..copied]);
                delivered = Some(copied);
            } else {
                self.rx_bad += 1;
            }

            // Re-arm RX descriptor and advance tail.
            self.rx_ring.w64(d, self.rx_bufs.bus() + (slot * BUF_BYTES) as u64);
            self.rx_ring.w64(d + 8, 0);
            fence(Ordering::Release);
            self.mmio.w32(e1000e_reg::RDT, slot as u32);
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
        halt(self.family, &self.mmio, clock);
        self.tx_dirty = self.tx_cur;
        self.events.store(0, Ordering::Release);
    }
}
