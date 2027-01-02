//! RP1 host-only DWC3 handoff (docs/hw-specs/rpi5-rp1-io.md §5).
//!
//! Give each core controller one controller-relative MMIO window and use the same
//! translated allocator through start, pump, class-driver transfers and free.
//! The core takes all ring, context, scratchpad and TRB pointers from DmaMem::bus.

use crate::dma::Rp1Dma;
use crate::msix::Mode;
use crate::rp1::{Irq, USBH0, USBH1};
use makepad_os_core::drv::{Clock, DmaAlloc, Mmio, MmioBar};
use makepad_os_core::hal::HalError;
use makepad_os_core::xhci;

pub const WINDOW_SIZE: u32 = 0x10_0000;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Host {
    UsbH0,
    UsbH1,
}

impl Host {
    pub const fn bar1_offset(self) -> u32 {
        match self {
            Self::UsbH0 => USBH0,
            Self::UsbH1 => USBH1,
        }
    }

    /// The controller one of whose lines `irq` is.
    pub fn of(irq: Irq) -> Option<Self> {
        [Self::UsbH0, Self::UsbH1].into_iter().find(|host| host.irqs().contains(&irq))
    }

    /// Main line followed by interrupters 0..3. Route all five until the board
    /// confirms which line carries interrupter 0.
    pub const fn irqs(self) -> [Irq; 5] {
        use Irq::*;
        match self {
            Self::UsbH0 => [UsbHost0, UsbHost0Int0, UsbHost0Int1, UsbHost0Int2, UsbHost0Int3],
            Self::UsbH1 => [UsbHost1, UsbHost1Int0, UsbHost1Int1, UsbHost1Int2, UsbHost1Int3],
        }
    }
}

const GLOBALS: u32 = 0xc100;
const GCTL: u32 = 0xc110;
const GSNPSID: u32 = 0xc120;
const HCCPARAMS1: u32 = 0x10;
const DBOFF: u32 = 0x14;
const RTSOFF: u32 = 0x18;
const IMAN_IE: u32 = 1 << 1;

/// The xHCI capability exposed to core ends before the DWC3 global and device
/// registers. Even a bad extended-capability link cannot reset the PHY.
pub struct HostRegs<M: Mmio> {
    regs: MmioBar<M>,
    caps: [u32; 7],
    mode: Mode,
}

impl<M: Mmio> HostRegs<M> {
    fn new(mmio: M, mode: Mode) -> Result<Self, HalError> {
        if mmio.r32(GSNPSID) >> 16 != 0x5533 {
            return Err(HalError::NotFound);
        }
        if (mmio.r32(GCTL) >> 12) & 3 != 1 {
            return Err(HalError::Unsupported);
        }

        // Validate and pass on the same immutable capability words. A changed
        // RTSOFF between reads must never move IMAN outside the polling mask.
        let caps: [u32; 7] = core::array::from_fn(|i| mmio.r32(i as u32 * 4));
        let op = caps[0] & 0xff;
        let slots = caps[1] & 0xff;
        let ports = caps[1] >> 24;
        let hcc = caps[HCCPARAMS1 as usize / 4];
        if hcc & 1 == 0 || hcc == u32::MAX || op < 0x20 || op & 3 != 0 || slots == 0 || ports == 0 {
            return Err(HalError::Unsupported);
        }
        let db = caps[DBOFF as usize / 4] & !3;
        let rt = caps[RTSOFF as usize / 4] & !0x1f;
        let ports_end = op + 0x400 + 16 * ports;
        let db_end = db.saturating_add(4 * (slots + 1));
        let rt_end = rt.saturating_add(0x40); // Runtime and interrupter 0.
        if db < ports_end || rt < ports_end || db_end > GLOBALS || rt_end > GLOBALS
            || (db < rt_end && rt < db_end)
        {
            return Err(HalError::InvalidArg);
        }
        Ok(Self { regs: MmioBar::new(mmio, GLOBALS), caps, mode })
    }

    fn command(&self) -> u32 {
        self.caps[0] & 0xff
    }

    fn mask(&self, off: u32, value: u32) -> u32 {
        if self.mode == Mode::Polling {
            if off == self.command() {
                return value & !xhci::CMD_INTE;
            }
            if off == (self.caps[RTSOFF as usize / 4] & !0x1f) + 0x20 {
                return value & !IMAN_IE;
            }
        }
        value
    }
}

impl<M: Mmio> Mmio for HostRegs<M> {
    fn r8(&self, off: u32) -> u8 { self.regs.r8(off).unwrap_or(u8::MAX) }
    fn r16(&self, off: u32) -> u16 { self.regs.r16(off).unwrap_or(u16::MAX) }
    fn r32(&self, off: u32) -> u32 {
        if off <= RTSOFF && off & 3 == 0 {
            return self.caps[off as usize / 4];
        }
        let value = self.regs.r32(off).unwrap_or(u32::MAX);
        if off == self.command() + 4 {
            crate::dsb(); // USBSTS before the next event ring read.
        }
        value
    }
    fn w8(&self, off: u32, v: u8) {
        let _ = self.regs.w8(off, self.mask(off, u32::from(v)) as u8);
    }
    fn w16(&self, off: u32, v: u16) {
        let _ = self.regs.w16(off, self.mask(off, u32::from(v)) as u16);
    }
    fn w32(&self, off: u32, v: u32) {
        crate::dsb(); // Publish DMA stores before run, ERDP and doorbells.
        let _ = self.regs.w32(off, self.mask(off, v));
    }
}

pub type Controller<M, A> = xhci::Controller<HostRegs<M>, Rp1Dma<A>>;

/// The EEPROM must have selected host mode. Only core's USBCMD.HCRST is used.
/// Back `dma` with page-aligned NormalNcDma memory. Call `pump_with` on a timer
/// and, for MSI-X, on wake from any of the host's vectors. The timer also drives
/// polling with both interrupt enables clear. Halt before freeing the controller.
pub fn start<M: Mmio, A: DmaAlloc>(
    mmio: M,
    dma: &mut Rp1Dma<A>,
    clock: &impl Clock,
    mode: Mode,
) -> Result<Controller<M, A>, HalError> {
    xhci::Controller::start(HostRegs::new(mmio, mode)?, dma, clock)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::{Buffer, Pool, Regs, Timer};
    use crate::pcie::RP1_INBOUND_DMA_OFFSET;
    use core::cell::{Cell, RefCell};
    use makepad_os_core::drv::DmaMem;
    use makepad_os_core::xhci::{trb, CMD_HCRST, CMD_INTE, CMD_RUN, STS_CNR, STS_EINT, STS_HCH};
    use std::vec::Vec;

    const CMD: u32 = 0x40;
    const STS: u32 = CMD + 4;
    const IMAN: u32 = 0x1020;
    const ERSTBA: u32 = IMAN + 0x10;
    const ERDP: u32 = IMAN + 0x18;

    struct Device {
        regs: Regs,
        stuck: bool,
        enumeration: RefCell<Option<(Buffer, Buffer)>>,
        slot_ctx: Cell<u64>,
    }

    impl Device {
        fn new() -> Self {
            let regs = Regs::default();
            for (off, value) in [
                (GSNPSID, 0x5533_330b), (GCTL, 1 << 12), (0, 0x0120_0000 | CMD),
                (4, 2 << 24 | 4 << 8 | 8), (8, 2 << 27), (HCCPARAMS1, 5),
                (DBOFF, 0x2000), (RTSOFF, 0x1000), (CMD, CMD_RUN | CMD_INTE), (CMD + 8, 1),
            ] {
                regs.set(off, value);
            }
            Self { regs, stuck: false, enumeration: RefCell::default(), slot_ctx: Cell::new(0) }
        }
    }

    impl Mmio for Device {
        fn r8(&self, _: u32) -> u8 { unreachable!() }
        fn r16(&self, _: u32) -> u16 { unreachable!() }
        fn w8(&self, _: u32, _: u8) { unreachable!() }
        fn w16(&self, _: u32, _: u16) { unreachable!() }

        fn r32(&self, off: u32) -> u32 {
            assert!(off < GLOBALS || matches!(off, GCTL | GSNPSID));
            let value = self.regs.r32(off);
            if off == CMD && value == CMD_HCRST {
                self.regs.set(CMD, 0);
            }
            if off == STS && value & STS_CNR != 0 && !self.stuck {
                self.regs.set(STS, STS_HCH);
            }
            value
        }

        fn w32(&self, off: u32, value: u32) {
            assert!(off < GLOBALS);
            let status = self.regs.r32(STS);
            self.regs.w32(off, value);
            match off {
                CMD => {
                    if value == CMD_HCRST {
                        assert_eq!(status, STS_HCH);
                        self.regs.set(STS, STS_HCH | STS_CNR);
                    } else if value & CMD_RUN == 0 {
                        self.regs.set(STS, STS_HCH);
                    } else {
                        assert_eq!(status, STS_HCH);
                        self.regs.set(STS, 0);
                    }
                }
                STS => self.regs.set(STS, status & !value),
                IMAN => self.regs.set(IMAN, value & IMAN_IE),
                0x2000 => {
                    // Complete Enable Slot then Address Device, with slot ID 1.
                    let state = self.enumeration.borrow();
                    let (events, dcbaa) = state.as_ref().unwrap();
                    let ptr = self.regs.r64(ERDP) & !15;
                    let at = (ptr - RP1_INBOUND_DMA_OFFSET - events.bus()) as usize;
                    events.w64(at, (self.regs.r64(CMD + 0x18) & !1) + at as u64);
                    events.w32(at + 8, u32::from(xhci::CC_SUCCESS) << 24);
                    events.w32(at + 12, 1 << 24 | trb::EV_COMMAND << 10 | xhci::TRB_CYCLE);
                    self.slot_ctx.set(dcbaa.r64(8));
                }
                // Stop at the first Get Descriptor transfer, leaving the TRBs for inspection.
                0x2004 => self.regs.set(STS, xhci::STS_HSE),
                _ => {}
            }
        }
    }

    fn backing(dma: &Rp1Dma<Pool>, bus: u64) -> &Buffer {
        dma.inner().buffers.iter().find(|buf| buf.bus() + RP1_INBOUND_DMA_OFFSET == bus)
            .expect("pointer must name a translated allocation")
    }

    #[test]
    fn dual_host_map() {
        assert_eq!(Host::UsbH0.bar1_offset(), 0x20_0000);
        assert_eq!(Host::UsbH1.bar1_offset(), 0x30_0000);
        assert_eq!(Host::UsbH0.irqs().map(|irq| irq as u8), [30, 31, 32, 33, 34]);
        assert_eq!(Host::UsbH1.irqs().map(|irq| irq as u8), [35, 36, 37, 38, 39]);
        assert_eq!(Host::of(Irq::UsbHost0Int3), Some(Host::UsbH0));
        assert_eq!(Host::of(Irq::UsbHost1), Some(Host::UsbH1));
        assert_eq!(Host::of(Irq::Eth), None);
    }

    #[test]
    fn core_resets_host_and_consumes_events_in_both_modes() {
        for mode in [Mode::Polling, Mode::Msix] {
            let dev = Device::new();
            let mut dma = Rp1Dma::new(Pool::new(0x1_0000_0000));
            let clock = Timer::default();
            let mut ctl = start(&dev, &mut dma, &clock, mode).unwrap();
            assert_eq!(ctl.root_ports(), 2);
            assert_eq!(ctl.slots(), 8);
            let irq = mode == Mode::Msix;
            let run = CMD_RUN | if irq { CMD_INTE } else { 0 };
            let commands: Vec<_> = dev.regs.writes.borrow().iter().filter(|(off, _)| *off == CMD)
                .map(|&(_, v)| v).collect();
            assert_eq!(commands, [0, CMD_HCRST, run]);
            assert_eq!(dev.r32(IMAN), if irq { IMAN_IE } else { 0 });
            for port in [CMD + 0x400, CMD + 0x410] {
                assert_ne!(dev.r32(port) & xhci::PORT_PP, 0);
            }

            let dcbaa = backing(&dma, dev.r64(CMD + 0x30));
            let array = backing(&dma, dcbaa.r64(0));
            assert!(backing(&dma, array.r64(0)).len() >= 8192);
            assert_eq!(array.r64(8), array.r64(0) + 4096);
            let cmd_ring = dev.r64(CMD + 0x18) & !1;
            assert_eq!(backing(&dma, cmd_ring).r64(4096 - 16), cmd_ring);
            let event_ring = dev.r64(ERDP);
            assert_eq!(backing(&dma, dev.r64(ERSTBA)).r64(0), event_ring);
            let events = backing(&dma, event_ring);
            events.w64(0, 1 << 24);
            events.w32(12, trb::EV_PORT << 10 | xhci::TRB_CYCLE);
            if irq {
                dev.regs.set(STS, STS_EINT);
                dev.regs.set(IMAN, IMAN_IE | 1);
            }
            let allocated = dma.inner().buffers.len();
            assert!(ctl.pump(&mut dma, &clock, &mut |_| {}));
            assert_eq!(dma.inner().buffers.len(), allocated);
            assert_eq!(dev.r64(ERDP), (event_ring + 16) | 8);
            assert_eq!(dev.r32(STS), 0);
            assert_eq!(dev.r32(IMAN), if irq { IMAN_IE } else { 0 });
            let quiet = ctl.halt(&clock);
            assert!(quiet);
            ctl.free(&mut dma, quiet);
            assert_eq!(dma.inner().freed.len(), allocated);
        }
    }

    #[test]
    fn transfer_data_link_and_context_use_bus_addresses() {
        for size in [32, 64] {
            let dev = Device::new();
            let clock = Timer::default();
            let mut dma = Rp1Dma::new(Pool::new(0x0123_4000));
            let csz = if size == 64 { 4 } else { 0 };
            dev.regs.set(HCCPARAMS1, (0x800 / 4) << 16 | csz | 1);
            dev.regs.set(0x800, 3 << 24 | 2); // USB3 protocol on port 1.
            dev.regs.set(0x808, 1 << 8 | 1);
            let mut ctl = start(&dev, &mut dma, &clock, Mode::Polling).unwrap();
            let events = backing(&dma, dev.r64(ERDP));
            let dcbaa = backing(&dma, dev.r64(CMD + 0x30));
            *dev.enumeration.borrow_mut() = Some((events.clone(), dcbaa.clone()));
            dev.regs.set(CMD + 0x400, xhci::PORT_PP | xhci::PORT_CCS | xhci::PORT_PED | 4 << 10);
            ctl.pump(&mut dma, &clock, &mut |_| {});
            assert!(ctl.is_quiet());
            let cmd = backing(&dma, dev.r64(CMD + 0x18) & !1);
            assert_eq!(cmd.r32(28) >> 10 & 0x3f, trb::ADDRESS_DEVICE);
            let input = backing(&dma, cmd.r64(16));
            let ring_bus = input.r64(2 * size + 8) & !1;
            let ring = backing(&dma, ring_bus);
            assert_eq!(ring.r64(4096 - 16), ring_bus);
            assert_eq!(ring.r32(28) >> 10 & 0x3f, trb::DATA);
            assert!(backing(&dma, ring.r64(16)).len() >= 8192);
            assert_eq!(backing(&dma, dev.slot_ctx.get()).len(), 4096);
            ctl.free(&mut dma, true);
            assert_eq!(dma.inner().freed.len(), dma.inner().buffers.len());
        }
    }

    #[test]
    fn invalid_caps_or_device_mode_refused_before_any_reset_or_dma() {
        for (off, value) in [(GCTL, 2 << 12), (GSNPSID, u32::MAX), (HCCPARAMS1, 4),
                             (DBOFF, GCTL), (RTSOFF, u32::MAX), (RTSOFF, 0x2000)] {
            let dev = Device::new();
            dev.regs.set(off, value);
            let mut dma = Rp1Dma::new(Pool::new(0));
            assert!(start(&dev, &mut dma, &Timer::default(), Mode::Polling).is_err());
            assert!(dev.regs.writes.borrow().is_empty());
            assert!(dma.inner().buffers.is_empty());
        }
    }

    #[test]
    fn bad_extended_capability_link_cannot_write_global_reset() {
        let dev = Device::new();
        let head = GLOBALS - 4;
        dev.regs.set(HCCPARAMS1, (head / 4) << 16 | 1);
        dev.regs.set(head, 1); // Legacy support, control would be in DWC3.
        let regs = HostRegs::new(&dev, Mode::Polling).unwrap();
        assert!(xhci::legacy_handoff(&regs, head, &Timer::default()));
        assert_eq!(dev.regs.writes.borrow().as_slice(), &[(head, 1 | 1 << 24)]);
    }

    #[test]
    fn stuck_cnr_after_host_reset_times_out_without_allocating() {
        let dev = Device { stuck: true, ..Device::new() };
        let mut dma = Rp1Dma::new(Pool::new(0));
        assert_eq!(start(&dev, &mut dma, &Timer::default(), Mode::Polling).err(), Some(HalError::Io));
        assert!(dma.inner().buffers.is_empty());
        assert_eq!(dev.r32(CMD), 0);
    }
}
