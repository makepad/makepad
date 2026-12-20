use super::{read32, write32, GicV3Controller, GICD_CTLR, GICD_ISENABLER, GICD_ICENABLER, GIC_SPURIOUS};
use makepad_os_core::{dtb::DtbView, hal::{HalError, IrqController}};

const GICD_SGIR: u64 = 0xF00;
const GICC_CTLR: u64 = 0x000;
const GICC_PMR: u64 = 0x004;
const GICC_IAR: u64 = 0x00C;
const GICC_EOIR: u64 = 0x010;

/// `reg` of an `arm,gic-400` node: distributor first, CPU interface second.
pub struct GicV2Controller {
    pub gicd: u64,
    pub gicc: u64,
}

impl IrqController for GicV2Controller {
    unsafe fn init(&self) -> Result<(), HalError> {
        write32(self.gicd, GICD_CTLR, 1);
        write32(self.gicc, GICC_PMR, 0xFF);
        write32(self.gicc, GICC_CTLR, 1);
        Ok(())
    }
    fn ack(&self) -> Option<u32> {
        let id = unsafe { read32(self.gicc, GICC_IAR) } & 0x3FF;
        (id < GIC_SPURIOUS).then_some(id)
    }
    fn eoi(&self, irq: u32) {
        unsafe { write32(self.gicc, GICC_EOIR, irq) }
    }
    fn enable(&self, irq: u32) {
        unsafe { write32(self.gicd, GICD_ISENABLER + u64::from(irq / 32) * 4, 1 << (irq % 32)) }
    }
    fn disable(&self, irq: u32) {
        unsafe { write32(self.gicd, GICD_ICENABLER + u64::from(irq / 32) * 4, 1 << (irq % 32)) }
    }
    fn send_ipi(&self, target_core: u32, vector: u8) {
        // SGI `vector` (0..=15) to the CPU-interface bit of `target_core`.
        unsafe { write32(self.gicd, GICD_SGIR, (1 << (16 + (target_core & 7))) | u32::from(vector & 0xF)) }
    }
}

pub enum PlatformIrq {
    GicV2(GicV2Controller),
    GicV3(GicV3Controller),
}

impl PlatformIrq {
    /// Picks the controller the device tree describes; its registers are reached at
    /// physical address + `va_offset` (the kernel's device window).
    pub fn probe(dtb: &DtbView, va_offset: u64) -> Option<Self> {
        if let Some(node) = dtb.find_by_compatible("arm,gic-v3") {
            let (gicr, gicr_len) = node.reg(1)?;
            return Some(Self::GicV3(GicV3Controller { gicd: node.reg(0)?.0 + va_offset, gicr: gicr + va_offset, gicr_len }));
        }
        if let Some(node) = dtb.find_by_compatible("arm,gic-400") {
            return Some(Self::GicV2(GicV2Controller { gicd: node.reg(0)?.0 + va_offset, gicc: node.reg(1)?.0 + va_offset }));
        }
        None
    }

    pub fn controller(&self) -> &dyn IrqController {
        match self {
            Self::GicV2(c) => c,
            Self::GicV3(c) => c,
        }
    }
}
