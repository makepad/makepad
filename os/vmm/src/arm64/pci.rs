//! Single-bus PCI host for arm64 Linux. The register BARs keep their PCI bus
//! addresses and the host translates them below RAM. BAR4 is identity-mapped
//! above RAM so the blob mapper receives the actual Stage-2 IPA.
//! See os/docs/hw/vmm/virtio-gpu-pci.md §§1, 6.

use super::fdt::{Fdt, GIC_PHANDLE};
use super::gic::SpiBus;
use crate::boot_linux_arm64::RAM_BASE;
use crate::guest_mem::{RamLayout, HIGH_RAM_START};
use crate::pci::PCI_WINDOW;
use crate::virtio_gpu::{CacheMode, GpuError, SharedBlob, ShmMapper, ShmSlot, VirtioGpu, BLOB_ALIGNMENT, SHM_SIZE};
use crate::virtio_gpu_pci::VirtioGpuPci;
use crate::{GuestMemory, VmmError};
use makepad_os_core::hv::HvSharedFrame;

pub const ECAM_BASE: u64 = 0x0b00_0000;
const ECAM_SIZE: u64 = 1 << 20;
/// The only populated function, 00:01.0.
pub const GPU_CONFIG: u64 = ECAM_BASE + (1 << 15);
pub const MMIO_BASE: u64 = 0x1000_0000;
const MMIO_SIZE: u64 = PCI_WINDOW.end - PCI_WINDOW.start;
pub const INTX: u32 = 43;
pub use crate::virtio_gpu::FRAME_SIZE as GRANULE;
const _: () = assert!(ECAM_BASE + ECAM_SIZE <= MMIO_BASE && MMIO_BASE + MMIO_SIZE <= RAM_BASE);
const _: () = assert!(GRANULE == 4 * BLOB_ALIGNMENT as u64);

/// Stage-2 operations on a single VM's host-visible aperture. The provider
/// verifies the frame token and address against the VM's pinned allocation.
/// A rejected leaf must leave no PTE behind.
/// Unmap keeps pins until all vCPUs have completed the shootdown.
pub trait Stage2: Send {
    fn map_wb_rw_xn(&mut self, ipa: u64, frame: &HvSharedFrame) -> Result<(), GpuError>;
    fn unmap(&mut self, ipa: u64, len: u64);
    fn shootdown(&mut self);
}

/// The transport retains each blob through unmap and shootdown and rejects
/// overlap. Never round a partial frame up into another allocation.
pub struct Stage2Shm<P>(P);

impl<P: Stage2> Stage2Shm<P> {
    pub fn new(provider: P) -> Self { Self(provider) }
}

impl<P: Stage2> ShmMapper for Stage2Shm<P> {
    fn map(&mut self, slot: ShmSlot, blob: &SharedBlob) -> Result<CacheMode, GpuError> {
        let ShmSlot { gpa, offset, len } = slot;
        if len != blob.len() || len % GRANULE != 0 || offset % GRANULE != 0
            || offset.checked_add(len).is_none_or(|end| end > SHM_SIZE)
            || gpa.checked_sub(offset).is_none_or(|base| base < 2 * HIGH_RAM_START || base % SHM_SIZE != 0)
            || gpa.checked_add(len).is_none()
        {
            return Err(GpuError::InvalidParameter)
        }
        let mut mapped = 0;
        while mapped < len {
            if let Err(err) = blob.frame(mapped).and_then(|frame| self.0.map_wb_rw_xn(gpa + mapped, frame)) {
                if mapped != 0 {
                    self.0.unmap(gpa, mapped);
                    self.0.shootdown();
                }
                return Err(err)
            }
            mapped += GRANULE;
        }
        Ok(CacheMode::Cached)
    }

    fn unmap(&mut self, slot: ShmSlot) { self.0.unmap(slot.gpa, slot.len); }
    fn shootdown(&mut self) { self.0.shootdown(); }
}

pub(crate) struct Pcie {
    gpu: VirtioGpuPci,
    shm: u64,
}

impl Pcie {
    pub(crate) fn new(gpu: VirtioGpu, mem: &mut GuestMemory, ram_bytes: u64, bits: u32) -> Result<Self, VmmError> {
        // VirtioGpuPci uses the extent above 4 GiB to place the 64-bit BAR.
        // Its DMA view is solely the machine's actual contiguous RAM slot.
        let end = RAM_BASE.checked_add(ram_bytes).ok_or(VmmError::Layout("arm64 RAM wraps"))?;
        let layout = RamLayout { low_end: end.min(HIGH_RAM_START), high_len: end.saturating_sub(HIGH_RAM_START) };
        let gpu = VirtioGpuPci::new(gpu, mem, layout, bits)?;
        let shm = u64::from(gpu.config_dword(0x24)) << 32;
        Ok(Self { gpu, shm })
    }

    pub(crate) fn device_tree(&self, f: &mut Fdt) {
        f.node(&format!("pcie@{ECAM_BASE:x}"));
        f.string("compatible", "pci-host-ecam-generic");
        f.string("device_type", "pci");
        f.cells("#address-cells", &[3]);
        f.cells("#size-cells", &[2]);
        f.cells("#interrupt-cells", &[1]);
        f.reg(&[ECAM_BASE, ECAM_SIZE]);
        f.cells("bus-range", &[0, 0]);
        f.prop("dma-coherent", &[]);
        let high = (self.shm >> 32) as u32;
        f.cells("ranges", &[
            0x0200_0000, 0, PCI_WINDOW.start as u32, 0, MMIO_BASE as u32, 0, MMIO_SIZE as u32,
            0x4300_0000, high, 0, high, 0, (SHM_SIZE >> 32) as u32, SHM_SIZE as u32,
        ]);
        // 00:01.0 INTA -> level-high SPI. The GIC has no child address cells.
        f.cells("interrupt-map-mask", &[0xf800, 0, 0, 7]);
        f.cells("interrupt-map", &[1 << 11, 0, 0, 1, GIC_PHANDLE, 0, INTX - 32, 4]);
        f.end();
    }

    fn bar(&self, reg: u32) -> u64 {
        u64::from(self.gpu.config_dword(reg) & !15) | u64::from(self.gpu.config_dword(reg + 4)) << 32
    }

    // The common endpoint exposes a 4 KiB alignment after feature negotiation.
    // Present the Stage-2 granule on both paths to the device config register.
    fn aligned(value: u64, off: u64) -> u64 {
        if (0x2010..0x2014).contains(&off) {
            let shift = 8 * (off & 3);
            if value == u64::from(BLOB_ALIGNMENT) >> shift { return GRANULE >> shift }
        }
        value
    }

    fn config(&mut self, at: u64, size: u8, write: Option<u64>) -> u64 {
        let mask = u64::MAX >> (64 - 8 * size);
        if !(GPU_CONFIG..GPU_CONFIG + 4096).contains(&at) || size > 4 || at % u64::from(size) != 0 {
            return mask
        }
        let reg = (at - GPU_CONFIG) as u32;
        // The emulated GIC has no ITS. Skip the MSI-X capability, including
        // writes to its control word, and expose the transport's ISR via INTA.
        if (0x40..0x4c).contains(&reg) { return 0 }
        if let Some(value) = write {
            self.gpu.config_write(reg, size, value as u32);
            if (0x20..0x28).contains(&reg) && self.bar(0x20) != self.shm {
                // Sizing and relocation probes must never create translations
                // outside the single prefetchable range advertised to Linux.
                self.gpu.gpu.set_shm_base(u64::MAX);
            }
            return 0
        }
        let value = match reg & !3 {
            0x34 => 0x4c,
            0x3c => u64::from(self.gpu.config_dword(reg)) | 1 << 8,
            0xa0 => Self::aligned(self.gpu.config_dword(reg).into(), self.gpu.config_dword(0x98).into()),
            _ => self.gpu.config_dword(reg).into(),
        };
        (value >> (8 * (reg & 3))) & mask
    }
}

impl SpiBus for Pcie {
    fn mmio(&mut self, addr: u64, size: usize, write: Option<u64>) -> Option<u64> {
        if !matches!(size, 1 | 2 | 4 | 8) { return None }
        let size = size as u8;
        if (ECAM_BASE..ECAM_BASE + ECAM_SIZE).contains(&addr) {
            return Some(self.config(addr, size, write))
        }
        let bus = if (MMIO_BASE..MMIO_BASE + MMIO_SIZE).contains(&addr) {
            PCI_WINDOW.start + (addr - MMIO_BASE)
        } else if (self.shm..self.shm + SHM_SIZE).contains(&addr) {
            if self.bar(0x20) != self.shm { return Some(u64::MAX) }
            addr
        } else {
            return None
        };
        if let Some(value) = write {
            self.gpu.mmio_write(bus, size, value);
            Some(0)
        } else {
            let value = self.gpu.mmio_read(bus, size);
            if bus >= self.shm { return Some(value) }
            Some(Self::aligned(value, bus.wrapping_sub(self.bar(0x10))))
        }
    }

    fn levels(&self) -> u32 {
        // PCI status bit 3 mirrors the ISR. Command bit 10 masks INTx.
        if self.gpu.config_dword(4) & ((1 << 19) | (1 << 10)) == 1 << 19 { 1 << (INTX - 32) } else { 0 }
    }

    fn poll(&mut self) { self.gpu.poll(); }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::virtio_gpu::PinnedFrames;
    use std::sync::{Arc, atomic::{AtomicU32, Ordering}};

    struct Pins([HvSharedFrame; 2], Arc<[[AtomicU32; 4096]; 2]>);
    impl PinnedFrames for Pins {
        fn count(&self) -> usize { self.0.len() }
        fn frame(&self, index: usize) -> (&HvSharedFrame, &[AtomicU32; 4096]) { (&self.0[index], &self.1[index]) }
    }

    #[test]
    fn stage2_rejects_partial_frames_and_rolls_back_before_failure() {
        const BASE: u64 = 8 << 30;
        struct Frames {
            words: Arc<[[AtomicU32; 4096]; 2]>,
            installed: bool,
            flushed: bool,
        }

        impl Stage2 for Frames {
            fn map_wb_rw_xn(&mut self, ipa: u64, frame: &HvSharedFrame) -> Result<(), GpuError> {
                assert_eq!(frame.pa, ipa - BASE + GRANULE);
                assert_eq!(frame.token, frame.pa / GRANULE);
                if ipa != BASE { return Err(GpuError::OutOfMemory) }
                for (i, page) in self.words[0].chunks_exact(1024).enumerate() {
                    page[0].store(i as u32 + 1, Ordering::SeqCst);
                }
                self.installed = true;
                Ok(())
            }
            fn unmap(&mut self, ipa: u64, len: u64) {
                assert!(self.installed);
                assert_eq!((ipa, len), (BASE, GRANULE));
                self.installed = false;
            }
            fn shootdown(&mut self) {
                assert!(!self.installed);
                self.flushed = true;
            }
        }

        let words = Arc::new([const { [const { AtomicU32::new(0) }; 4096] }; 2]);
        let mut mapper = Stage2Shm::new(Frames { words: words.clone(), installed: false, flushed: false });
        let slot = ShmSlot { gpa: BASE, offset: 0, len: GRANULE * 2 };
        assert_eq!(mapper.map(slot, &SharedBlob::new(slot.len).unwrap()), Err(GpuError::InvalidResource));
        let blob = SharedBlob::pinned(Pins([1, 2].map(|token| HvSharedFrame {
            token, pa: token * GRANULE, len: GRANULE, ..Default::default()
        }), words)).unwrap();
        for bad in [
            ShmSlot { offset: 4096, gpa: BASE + 4096, ..slot },
            ShmSlot { offset: SHM_SIZE - GRANULE, gpa: BASE + SHM_SIZE - GRANULE, ..slot },
            ShmSlot { gpa: BASE + GRANULE, ..slot },
            ShmSlot { gpa: BASE - SHM_SIZE, ..slot },
            ShmSlot { gpa: u64::MAX - GRANULE + 1, offset: SHM_SIZE - GRANULE, ..slot },
            ShmSlot { len: GRANULE, ..slot },
        ] {
            assert_eq!(mapper.map(bad, &blob), Err(GpuError::InvalidParameter));
        }
        let partial = SharedBlob::new(4096).unwrap();
        assert_eq!(mapper.map(ShmSlot { len: 4096, ..slot }, &partial), Err(GpuError::InvalidParameter));
        assert!(!mapper.0.installed && !mapper.0.flushed);
        assert_eq!(mapper.map(slot, &blob), Err(GpuError::OutOfMemory));
        assert!(!mapper.0.installed && mapper.0.flushed);
        for i in 0..4 {
            assert_eq!(blob.word(i * 4096).unwrap().load(Ordering::SeqCst), i as u32 + 1);
            assert_eq!(blob.word(GRANULE + i * 4096).unwrap().load(Ordering::SeqCst), 0);
        }
    }
}
