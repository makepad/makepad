//! Mali-T860 MP4 (Midgard) at 0xff9a_0000: identification, soft reset, power-up of the L2 cache,
//! tiler and shader cores, and the interrupt masks. Job submission belongs to the GPU driver
//! proper; this module leaves the GPU powered, reset and quiet.

use crate::mmio::poll;
use makepad_os_core::drv::{Clock, Mmio};

pub const GPU_BASE: u64 = 0xff9a_0000;

pub mod reg {
    pub const GPU_ID: u32 = 0x0000;
    pub const L2_FEATURES: u32 = 0x0004;
    pub const TILER_FEATURES: u32 = 0x000c;
    pub const MEM_FEATURES: u32 = 0x0010;
    pub const MMU_FEATURES: u32 = 0x0014;
    pub const AS_PRESENT: u32 = 0x0018;
    pub const JS_PRESENT: u32 = 0x001c;
    pub const GPU_IRQ_RAWSTAT: u32 = 0x0020;
    pub const GPU_IRQ_CLEAR: u32 = 0x0024;
    pub const GPU_IRQ_MASK: u32 = 0x0028;
    pub const GPU_IRQ_STATUS: u32 = 0x002c;
    pub const GPU_COMMAND: u32 = 0x0030;
    pub const GPU_STATUS: u32 = 0x0034;
    pub const GPU_FAULTSTATUS: u32 = 0x003c;
    pub const SHADER_PRESENT_LO: u32 = 0x0100;
    pub const TILER_PRESENT_LO: u32 = 0x0110;
    pub const L2_PRESENT_LO: u32 = 0x0120;
    pub const SHADER_READY_LO: u32 = 0x0140;
    pub const TILER_READY_LO: u32 = 0x0150;
    pub const L2_READY_LO: u32 = 0x0160;
    pub const SHADER_PWRON_LO: u32 = 0x0180;
    pub const TILER_PWRON_LO: u32 = 0x0190;
    pub const L2_PWRON_LO: u32 = 0x01a0;
    pub const SHADER_PWROFF_LO: u32 = 0x01c0;
    pub const TILER_PWROFF_LO: u32 = 0x01d0;
    pub const L2_PWROFF_LO: u32 = 0x01e0;
    pub const JOB_IRQ_CLEAR: u32 = 0x1004;
    pub const JOB_IRQ_MASK: u32 = 0x1008;
    pub const MMU_IRQ_CLEAR: u32 = 0x2004;
    pub const MMU_IRQ_MASK: u32 = 0x2008;
}

pub mod bits {
    pub const IRQ_GPU_FAULT: u32 = 1 << 0;
    pub const IRQ_MULTIPLE_FAULT: u32 = 1 << 7;
    pub const IRQ_RESET_COMPLETED: u32 = 1 << 8;
    pub const IRQ_POWER_CHANGED_SINGLE: u32 = 1 << 9;
    pub const IRQ_POWER_CHANGED_ALL: u32 = 1 << 10;
    pub const IRQ_CLEAN_CACHES_COMPLETED: u32 = 1 << 17;
    pub const CMD_SOFT_RESET: u32 = 0x01;
    pub const CMD_HARD_RESET: u32 = 0x02;
    pub const CMD_CLEAN_INV_CACHES: u32 = 0x08;
    /// The interrupts a running driver wants.
    pub const IRQ_DEFAULT: u32 = IRQ_GPU_FAULT | IRQ_MULTIPLE_FAULT | IRQ_RESET_COMPLETED | IRQ_POWER_CHANGED_ALL | IRQ_CLEAN_CACHES_COMPLETED;
}

/// The Midgard product id of a T860 (GPU_ID bits 31:16).
pub const PRODUCT_T860: u16 = 0x0860;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GpuInfo {
    pub gpu_id: u32,
    pub product: u16,
    /// (major, minor, status) of the revision.
    pub revision: (u8, u8, u8),
    pub shader_present: u64,
    pub tiler_present: u64,
    pub l2_present: u64,
    pub l2_features: u32,
    pub as_present: u32,
    pub js_present: u32,
}

impl GpuInfo {
    pub fn shader_cores(&self) -> u32 {
        self.shader_present.count_ones()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GpuError {
    NotT860 { gpu_id: u32 },
    ResetTimeout,
    PowerTimeout { unit: &'static str },
}

const MS: u64 = 1_000_000;

pub struct Mali<M: Mmio> {
    pub m: M,
}

impl<M: Mmio> Mali<M> {
    pub fn new(m: M) -> Self {
        Self { m }
    }

    pub fn info(&self) -> GpuInfo {
        let id = self.m.r32(reg::GPU_ID);
        GpuInfo {
            gpu_id: id,
            product: (id >> 16) as u16,
            revision: (((id >> 12) & 0xf) as u8, ((id >> 4) & 0xff) as u8, (id & 0xf) as u8),
            shader_present: self.m.r64(reg::SHADER_PRESENT_LO),
            tiler_present: self.m.r64(reg::TILER_PRESENT_LO),
            l2_present: self.m.r64(reg::L2_PRESENT_LO),
            l2_features: self.m.r32(reg::L2_FEATURES),
            as_present: self.m.r32(reg::AS_PRESENT),
            js_present: self.m.r32(reg::JS_PRESENT),
        }
    }

    /// Soft reset; waits for RESET_COMPLETED (raw status, interrupts masked).
    pub fn soft_reset(&self, clock: &impl Clock) -> Result<(), GpuError> {
        self.m.w32(reg::GPU_IRQ_MASK, 0);
        self.m.w32(reg::GPU_IRQ_CLEAR, !0);
        self.m.w32(reg::GPU_COMMAND, bits::CMD_SOFT_RESET);
        if !poll(clock, 100 * MS, 10_000, || self.m.r32(reg::GPU_IRQ_RAWSTAT) & bits::IRQ_RESET_COMPLETED != 0) {
            return Err(GpuError::ResetTimeout);
        }
        self.m.w32(reg::GPU_IRQ_CLEAR, !0);
        Ok(())
    }

    fn power_unit(&self, clock: &impl Clock, pwron: u32, ready: u32, mask: u64, unit: &'static str) -> Result<(), GpuError> {
        if mask == 0 {
            return Ok(());
        }
        self.m.w64(pwron, mask);
        if poll(clock, 100 * MS, 10_000, || self.m.r64(ready) & mask == mask) {
            Ok(())
        } else {
            Err(GpuError::PowerTimeout { unit })
        }
    }

    /// Identify, soft reset, L2 then tiler then shader cores on, interrupts unmasked.
    pub fn power_on(&self, clock: &impl Clock) -> Result<GpuInfo, GpuError> {
        let info = self.info();
        if info.product != PRODUCT_T860 {
            return Err(GpuError::NotT860 { gpu_id: info.gpu_id });
        }
        self.soft_reset(clock)?;
        self.power_unit(clock, reg::L2_PWRON_LO, reg::L2_READY_LO, info.l2_present, "l2")?;
        self.power_unit(clock, reg::TILER_PWRON_LO, reg::TILER_READY_LO, info.tiler_present, "tiler")?;
        self.power_unit(clock, reg::SHADER_PWRON_LO, reg::SHADER_READY_LO, info.shader_present, "shader")?;
        self.m.w32(reg::GPU_IRQ_CLEAR, !0);
        self.m.w32(reg::JOB_IRQ_CLEAR, !0);
        self.m.w32(reg::MMU_IRQ_CLEAR, !0);
        self.m.w32(reg::GPU_IRQ_MASK, bits::IRQ_DEFAULT);
        self.m.w32(reg::JOB_IRQ_MASK, !0);
        self.m.w32(reg::MMU_IRQ_MASK, !0);
        Ok(info)
    }

    /// Shader cores, tiler, then L2 off; interrupts masked.
    pub fn power_off(&self) {
        let info = self.info();
        self.m.w32(reg::GPU_IRQ_MASK, 0);
        self.m.w32(reg::JOB_IRQ_MASK, 0);
        self.m.w32(reg::MMU_IRQ_MASK, 0);
        self.m.w64(reg::SHADER_PWROFF_LO, info.shader_present);
        self.m.w64(reg::TILER_PWROFF_LO, info.tiler_present);
        self.m.w64(reg::L2_PWROFF_LO, info.l2_present);
    }

    /// The GPU interrupt line: returns and acknowledges the pending causes.
    pub fn take_irq(&self) -> u32 {
        let s = self.m.r32(reg::GPU_IRQ_STATUS);
        if s != 0 {
            self.m.w32(reg::GPU_IRQ_CLEAR, s);
        }
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mmio::sim::{FakeClock, RegSim};

    /// A T860 MP4 model: reset completes on command, power domains follow PWRON/PWROFF.
    fn t860() -> RegSim {
        let s = RegSim::new();
        s.set(reg::GPU_ID, 0x0860_2000);
        s.set(reg::SHADER_PRESENT_LO, 0xf);
        s.set(reg::TILER_PRESENT_LO, 1);
        s.set(reg::L2_PRESENT_LO, 1);
        s.set(reg::L2_FEATURES, 0x0710_0206);
        s.set(reg::AS_PRESENT, 0xff);
        s.set(reg::JS_PRESENT, 0x7);
        s.on_write(|r, off, v| {
            let ready = |pwr: u32| pwr - 0x40;
            match off {
                reg::GPU_COMMAND if v == bits::CMD_SOFT_RESET => {
                    r.set(reg::GPU_IRQ_RAWSTAT, r.get(reg::GPU_IRQ_RAWSTAT) | bits::IRQ_RESET_COMPLETED);
                    for rd in [reg::SHADER_READY_LO, reg::TILER_READY_LO, reg::L2_READY_LO] {
                        r.set(rd, 0);
                    }
                }
                reg::GPU_IRQ_CLEAR => {
                    r.set(reg::GPU_IRQ_RAWSTAT, r.get(reg::GPU_IRQ_RAWSTAT) & !v);
                    r.set(reg::GPU_IRQ_STATUS, r.get(reg::GPU_IRQ_STATUS) & !v);
                    return true;
                }
                reg::SHADER_PWRON_LO | reg::TILER_PWRON_LO | reg::L2_PWRON_LO => r.set(ready(off), r.get(ready(off)) | v),
                reg::SHADER_PWROFF_LO | reg::TILER_PWROFF_LO | reg::L2_PWROFF_LO => r.set(ready(off - 0x40), r.get(ready(off - 0x40)) & !v),
                _ => {}
            }
            false
        });
        s
    }

    #[test]
    fn identifies_resets_and_powers_the_t860() {
        let s = t860();
        let g = Mali::new(s.clone());
        let clock = FakeClock::default();
        let info = g.power_on(&clock).unwrap();
        assert_eq!((info.product, info.revision, info.shader_cores()), (0x0860, (2, 0, 0), 4), "T860 r2p0, MP4");
        assert_eq!((s.get(reg::L2_READY_LO), s.get(reg::TILER_READY_LO), s.get(reg::SHADER_READY_LO)), (1, 1, 0xf), "all units ready");
        assert_eq!(s.get(reg::GPU_IRQ_MASK), bits::IRQ_DEFAULT);
        let order: alloc::vec::Vec<u32> = s.writes().into_iter().map(|w| w.0).filter(|&o| [reg::L2_PWRON_LO, reg::TILER_PWRON_LO, reg::SHADER_PWRON_LO].contains(&o)).collect();
        assert_eq!(order, vec![reg::L2_PWRON_LO, reg::TILER_PWRON_LO, reg::SHADER_PWRON_LO], "L2 first, shaders last");

        s.set(reg::GPU_IRQ_STATUS, bits::IRQ_GPU_FAULT);
        assert_eq!(g.take_irq(), bits::IRQ_GPU_FAULT);
        assert_eq!(g.take_irq(), 0, "acknowledged");
        g.power_off();
        assert_eq!((s.get(reg::SHADER_READY_LO), s.get(reg::L2_READY_LO)), (0, 0));
    }

    #[test]
    fn wrong_gpu_and_timeouts() {
        let clock = FakeClock::default();
        let s = RegSim::new();
        s.set(reg::GPU_ID, 0x0750_0000);
        assert_eq!(Mali::new(s).power_on(&clock), Err(GpuError::NotT860 { gpu_id: 0x0750_0000 }));
        let s = RegSim::new();
        s.set(reg::GPU_ID, 0x0860_0000);
        assert_eq!(Mali::new(s.clone()).power_on(&clock), Err(GpuError::ResetTimeout));
        s.set(reg::GPU_IRQ_RAWSTAT, bits::IRQ_RESET_COMPLETED);
        s.set(reg::L2_PRESENT_LO, 1);
        assert_eq!(Mali::new(s).power_on(&clock), Err(GpuError::PowerTimeout { unit: "l2" }));
    }
}
