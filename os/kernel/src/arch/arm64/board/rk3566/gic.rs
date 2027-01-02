//! The GIC-600, rk3566.rk3566-soc-io-map "Interrupt controller". The shared GICv3 driver runs it;
//! this finds it and checks that its redistributors serve the four cores.
#![forbid(unsafe_code)]

use makepad_os_core::{arm64::{gicr_stride, gicr_typer_matches, GICR_TYPER_LAST}, dtb::{DtbIrqSpec, DtbMemRegion as Region, DtbView}, hal::HalError};
use makepad_os_rk3399_soc::mmio::MmioSpace;

pub const GICD: u64 = 0xfd40_0000;
pub const GICR: u64 = 0xfd46_0000;
pub const GICR_STRIDE: u64 = 0x2_0000;
pub const GICR_LEN: u64 = CORES.len() as u64 * GICR_STRIDE;
const GICR_TYPER: u64 = 8;

/// The Cortex-A55 cores by affinity: the core number is in Aff1, and Aff0 is 0.
pub const CORES: [u64; 4] = [0x000, 0x100, 0x200, 0x300];

/// The shared peripheral interrupts: INTID 32 to 351.
const SPIS: u32 = 320;

/// The INTID of a device-tree interrupt, if this controller has it.
pub fn intid(spec: &DtbIrqSpec) -> Option<u32> { spec.gic_intid().filter(|&id| id < 32 + SPIS) }

/// The distributor and the redistributors, by physical address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Windows {
    pub gicd: u64,
    pub gicr: u64,
    pub gicr_len: u64,
}

impl Windows {
    /// Where the live tree puts the controller, which wins over the documented addresses. Those
    /// serve only a tree without the node; a node this kernel cannot use is an error.
    pub fn from_dtb(dtb: &DtbView, aperture: Region) -> Result<Self, HalError> {
        let Some(node) = dtb.find_by_compatible("arm,gic-v3") else {
            return Ok(Self { gicd: GICD, gicr: GICR, gicr_len: GICR_LEN });
        };
        let frame = |i, least: u64| node.reg_translated(i).filter(|&(pa, len)| {
            pa % 0x1_0000 == 0 && len >= least && pa >= aperture.base
                && pa.checked_add(len).is_some_and(|end| end <= aperture.base + aperture.size)
        }).ok_or(HalError::InvalidArg);
        let ((gicd, _), (gicr, gicr_len)) = (frame(0, 0x1_0000)?, frame(1, GICR_LEN)?);
        Ok(Self { gicd, gicr, gicr_len })
    }

    /// Reads every redistributor's `GICR_TYPER`: one frame for each of the four cores, 128 KiB
    /// apart, the fourth marked as the last. The frame of `CORES[i]` is at `[i]`.
    pub fn check_redistributors(&self, io: &impl MmioSpace) -> Result<[u64; CORES.len()], HalError> {
        let mut frames = [0; CORES.len()];
        for n in 0..CORES.len() {
            let frame = self.gicr + n as u64 * GICR_STRIDE;
            let typer = io.read64(frame + GICR_TYPER);
            let core = CORES.iter().position(|&m| gicr_typer_matches(typer, m)).ok_or(HalError::NotFound)?;
            let last = typer & GICR_TYPER_LAST != 0;
            if frames[core] != 0 || gicr_stride(typer) != GICR_STRIDE || last != (n + 1 == CORES.len()) {
                return Err(HalError::InvalidArg);
            }
            frames[core] = frame;
        }
        Ok(frames)
    }
}

/// Keeps the known cores of the first `listed` entries, in the tree's order and once each. All
/// four when the tree lists none.
pub fn cpu_list(out: &mut [u64], listed: usize) -> usize {
    if listed == 0 {
        let n = CORES.len().min(out.len());
        out[..n].copy_from_slice(&CORES[..n]);
        return n;
    }
    let mut n = 0;
    for i in 0..listed.min(out.len()) {
        if CORES.contains(&out[i]) && !out[..n].contains(&out[i]) {
            out[n] = out[i];
            n += 1;
        }
    }
    n
}
