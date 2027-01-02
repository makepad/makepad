//! From the link the EEPROM trained to mapped, quiet RP1 peripherals: docs/hw-specs/rpi5-rp1-io.md
//! §§1–3. Nothing here resets or retrains PCIe2.

use makepad_os_core::drv::Mmio;
use makepad_os_core::hal::HalError;
use crate::msix::{Route, Rp1Msix};
use crate::pcie::{RootPort, Rp1Bars, Window, RP1_DMA};
use crate::rp1::{BAR1_LEN, SYSINFO};

/// Where the firmware maps the peripherals for the CPU, RP1 datasheet §2.3.1.
pub const BAR1_CPU: u64 = 0x1f_0000_0000;

pub struct Rp1<M> {
    pub bars: Rp1Bars,
    pub msix: Rp1Msix<M>,
    /// Why there are no interrupts, unless the caller passed no route.
    pub irq_error: Option<HalError>,
}

impl<M: Mmio> Rp1<M> {
    /// `ranges` and `dma_ranges` are the root port's windows from the device tree. `map` returns
    /// the registers at a CPU address as Device memory. Every interrupt source is off
    /// afterwards. Without working MSI-X the devices are still usable by polling.
    pub fn probe(
        root: &mut RootPort<impl Mmio>, ranges: &[Window], dma_ranges: &[Window], route: Option<Route>,
        mut map: impl FnMut(u64, u32) -> Result<M, HalError>,
    ) -> Result<Self, HalError> {
        let dma = *dma_ranges.iter().find(|w| w.bus == RP1_DMA.bus).ok_or(HalError::NotMapped)?;
        let bars = root.probe_rp1(ranges, dma)?;
        if bars.bar1.cpu != BAR1_CPU {
            return Err(HalError::Unsupported);
        }
        let bar1 = map(bars.bar1.cpu, BAR1_LEN)?;
        // A link that dropped since the configuration reads answers all ones.
        if bar1.r32(SYSINFO) == u32::MAX {
            return Err(HalError::Io);
        }
        let mut msix = Rp1Msix::polling(bar1);
        let irq_error = route.and_then(|route| {
            let len = bars.bar0.len as u32;
            map(bars.bar0.cpu, len).and_then(|table| msix.install(root, &table, len, route)).err()
        });
        Ok(Self { bars, msix, irq_error })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::Regs;
    use crate::msix::Mode;
    use crate::pcie::Port;
    use std::vec::Vec;

    const OUT: Window = Window { cpu: BAR1_CPU, bus: 0, len: 0xffff_fffc };
    /// The board's second inbound entry must not be taken for RAM.
    const DOORBELL: Window = Window { cpu: 0x10_0013_0000, bus: 0xff_ffff_f000, len: 0x1000 };

    /// A trained PCIe2 with RP1 enumerated.
    fn root_port() -> Regs {
        let regs = Regs::default();
        for (off, value) in [
            (0x4068, 0xb0), (0x4034, 31), (0x4038, 16), (0x40ac, 1),
            (0x8000, 0x0001_1de4), (0x8004, 1 << 20), (0x8010, 0x40_0000), (0x8018, 0x41_0000),
            (0x8034, 0x40), (0x8040, 0x11), (0x8042 & !3, 63 << 16 | 0x11), (0x8044, 0),
        ] {
            regs.set(off, value);
        }
        // The status half of COMMAND is write-one-to-clear.
        regs.masks.borrow_mut().insert(0x8004, 0xffff);
        regs
    }

    struct Bars { table: Regs, peripherals: Regs }

    fn probe<'a>(rc: &Regs, bars: &'a Bars, dma: &[Window], route: Option<Route>, mapped: &mut Vec<(u64, u32)>) -> Result<Rp1<&'a Regs>, HalError> {
        Rp1::probe(&mut RootPort::new(Port::Pcie2, rc), &[OUT], dma, route, |pa, len| {
            mapped.push((pa, len));
            Ok(if pa == BAR1_CPU { &bars.peripherals } else { &bars.table })
        })
    }

    fn bars() -> Bars { Bars { table: Regs::default(), peripherals: Regs::default() } }

    #[test]
    fn maps_the_live_bars_and_installs_the_vectors() {
        let (rc, bars, mut mapped) = (root_port(), bars(), Vec::new());
        let rp1 = probe(&rc, &bars, &[DOORBELL, RP1_DMA], Some(Route::MIP0), &mut mapped).unwrap();
        assert_eq!((rp1.irq_error, rp1.msix.mode()), (None, Mode::Msix));
        assert_eq!(mapped, [(BAR1_CPU, 0x40_0000), (BAR1_CPU + 0x40_0000, 0x4000)]);
        assert_eq!(bars.table.r32(6 * 16 + 8), 6);
        // The link, the windows and the BARs stay as the EEPROM left them.
        assert!(rc.writes.borrow().iter().all(|&(off, _)| matches!(off, 0x9000 | 0x8004 | 0x8040)));
    }

    #[test]
    fn broken_msix_leaves_the_devices_to_polling() {
        for (off, value) in [(0x8034, 0), (0x8040, 0x7ff << 16 | 0x11), (0x8044, 4)] {
            let (rc, bars) = (root_port(), bars());
            rc.set(off, value);
            let rp1 = probe(&rc, &bars, &[RP1_DMA], Some(Route::MIP0), &mut Vec::new()).unwrap();
            assert_eq!(rp1.msix.mode(), Mode::Polling);
            assert!(rp1.irq_error.is_some());
        }
        let rp1 = probe(&root_port(), &bars(), &[RP1_DMA], None, &mut Vec::new()).map(|rp1| rp1.irq_error);
        assert_eq!(rp1, Ok(None));
    }

    #[test]
    fn an_absent_or_foreign_endpoint_is_never_mapped() {
        for (off, value, error) in [
            (0x4068, 0, HalError::NotFound), (0x4068, u32::MAX, HalError::NotFound),
            (0x8000, 0, HalError::NotFound), (0x8000, u32::MAX, HalError::NotFound),
            (0x8000, 0x0002_1de4, HalError::NotFound), (0x4038, 0, HalError::NotMapped),
            // BAR1 somewhere else in the window.
            (0x8014, 0x80_0000, HalError::Unsupported),
        ] {
            let (rc, mut mapped) = (root_port(), Vec::new());
            rc.set(off, value);
            assert_eq!(probe(&rc, &bars(), &[RP1_DMA], Some(Route::MIP0), &mut mapped).err(), Some(error), "{off:#x}");
            assert!(mapped.is_empty());
        }
        let (rc, mut mapped) = (root_port(), Vec::new());
        assert_eq!(probe(&rc, &bars(), &[DOORBELL], None, &mut mapped).err(), Some(HalError::NotMapped));
        assert!(mapped.is_empty() && rc.writes.borrow().is_empty());
    }

    #[test]
    fn a_link_lost_during_the_probe_writes_no_peripheral() {
        let (rc, bars) = (root_port(), bars());
        bars.peripherals.set(SYSINFO, u32::MAX);
        assert_eq!(probe(&rc, &bars, &[RP1_DMA], Some(Route::MIP0), &mut Vec::new()).err(), Some(HalError::Io));
        assert!(bars.peripherals.writes.borrow().is_empty());
    }
}
