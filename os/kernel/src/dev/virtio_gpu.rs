//! VirtIO-GPU on the kernel's own PCI functions. The driver is
//! `makepad_os_core::virtio::gpu`; this gives it config space, BARs, DMA and the queues.
//!
//! The kernel only asks the device for its display and resets it: the JIT image finds the
//! function through the PAL and drives it from there.

use crate::arch::x86_64::time::monotonic_ns;
use crate::mm::{self, vmm, PAGE_SIZE};
use makepad_os_core::hal::HalError;
use makepad_os_core::virtio::{gpu, DescBuf, DriverQueue, QUEUE_AVAIL_OFFSET, QUEUE_DESC_OFFSET, QUEUE_SIZE, QUEUE_USED_OFFSET};

const _: () = assert!(gpu::QUEUE_PAGE == PAGE_SIZE as usize);

struct KernelBus {
    index: u32,
    /// Kernel addresses and sizes of the BARs mapped so far.
    bars: [(u64, u64); 6],
    dma: *mut u8,
    dma_phys: u64,
    queues: [DriverQueue; 2],
}

impl KernelBus {
    /// The address of an access of `width` bytes, if it lies in a mapped BAR.
    fn at(&self, bar: u8, offset: u64, width: u8) -> Option<u64> {
        let &(va, size) = self.bars.get(usize::from(bar))?;
        let end = offset.checked_add(width.into())?;
        (end <= size && offset % u64::from(width) == 0).then(|| va + offset)
    }
}

impl gpu::Bus for KernelBus {
    fn config_read32(&mut self, offset: u16) -> u32 {
        super::pci::config_read32(self.index, offset).unwrap_or(u32::MAX)
    }
    fn config_write32(&mut self, offset: u16, value: u32) {
        // A refused write leaves decoding off, which the driver sees as a device that
        // never acknowledges.
        let _ = super::pci::config_write32(self.index, offset, value);
    }
    fn map_bar(&mut self, bar: u8) -> bool {
        let Some(slot) = self.bars.get_mut(usize::from(bar)) else { return false };
        match super::pci::map_bar(self.index, bar, false) {
            Ok(mapped) => {
                *slot = mapped;
                true
            }
            Err(_) => false,
        }
    }
    fn read(&mut self, bar: u8, offset: u64, width: u8) -> u32 {
        let Some(at) = self.at(bar, offset, width) else { return u32::MAX };
        // SAFETY: `at` checked the aligned access against the BAR's uncached mapping.
        unsafe {
            match width {
                1 => (at as *const u8).read_volatile().into(),
                2 => (at as *const u16).read_volatile().into(),
                _ => (at as *const u32).read_volatile(),
            }
        }
    }
    fn write(&mut self, bar: u8, offset: u64, width: u8, value: u32) {
        let Some(at) = self.at(bar, offset, width) else { return };
        // SAFETY: as in `read`.
        unsafe {
            match width {
                1 => (at as *mut u8).write_volatile(value as u8),
                2 => (at as *mut u16).write_volatile(value as u16),
                _ => (at as *mut u32).write_volatile(value),
            }
        }
    }
    fn dma_address(&self) -> u64 {
        self.dma_phys
    }
    fn dma_write(&mut self, offset: usize, data: &[u8]) {
        if offset.checked_add(data.len()).is_some_and(|end| end <= gpu::DMA_BYTES) {
            // SAFETY: inside the driver's DMA area, and `data` is not part of it.
            unsafe { core::ptr::copy_nonoverlapping(data.as_ptr(), self.dma.add(offset), data.len()) };
        }
    }
    fn dma_read(&mut self, offset: usize, out: &mut [u8]) {
        if offset.checked_add(out.len()).is_some_and(|end| end <= gpu::DMA_BYTES) {
            // SAFETY: as in `dma_write`.
            unsafe { core::ptr::copy_nonoverlapping(self.dma.add(offset), out.as_mut_ptr(), out.len()) };
        }
    }
    fn queue_size(&self) -> u16 {
        QUEUE_SIZE as u16
    }
    fn queue_areas(&self) -> [u64; 3] {
        [QUEUE_DESC_OFFSET as u64, QUEUE_AVAIL_OFFSET as u64, QUEUE_USED_OFFSET as u64]
    }
    fn add_chain(&mut self, queue: usize, request: (u64, u32), response: (u64, u32)) -> Option<u16> {
        self.queues.get_mut(queue)?.add_chain(&[
            DescBuf { addr: request.0, len: request.1, device_writes: false },
            DescBuf { addr: response.0, len: response.1, device_writes: true },
        ])
    }
    fn pop_used(&mut self, queue: usize) -> Option<(u16, u32)> {
        self.queues.get_mut(queue)?.pop_used()
    }
    fn now_ns(&self) -> u64 {
        monotonic_ns()
    }
    fn relax(&mut self) {
        vmm::service_shootdown();
        core::hint::spin_loop();
    }
}

/// Asks the first VirtIO-GPU function for its display, then leaves it reset.
pub fn init() -> Result<gpu::DisplayInfo, HalError> {
    let index = (0..super::pci::count())
        .find(|&i| super::pci::info(i).is_ok_and(|d| d.vendor_id == gpu::PCI_VENDOR && d.device_id == gpu::PCI_DEVICE))
        .ok_or(HalError::NotFound)?;
    super::pci::enable_device(index, true, true)?;
    let (dma_phys, dma) = match mm::dma::alloc(gpu::DMA_BYTES, 0) {
        Ok((va, phys)) => (phys, va as *mut u8),
        Err(e) => {
            let _ = super::pci::stop_device(index);
            return Err(e);
        }
    };
    // SAFETY: two zeroed pages of this allocation, used only by these queues and the device.
    let queues = unsafe { [DriverQueue::bind(dma), DriverQueue::bind(dma.add(gpu::QUEUE_PAGE))] };
    let bus = KernelBus { index, bars: [(0, 0); 6], dma, dma_phys, queues };
    let (result, quiet) = match gpu::Driver::start(bus) {
        Ok(mut driver) => {
            let info = driver.display_info();
            let quiet = driver.reset();
            (info, quiet)
        }
        Err((e, _)) => (Err(e), e != gpu::Error::Timeout),
    };
    // Bus mastering goes off first: whatever the device believes, it reaches no memory.
    let stopped = super::pci::stop_device(index).is_ok();
    if quiet || stopped {
        let _ = mm::dma::free(dma as u64);
    } else {
        kprintln!("[virtio-gpu] the device did not stop, DMA pages quarantined");
    }
    result.map_err(|e| {
        kprintln!("[virtio-gpu] {:?}", e);
        match e {
            gpu::Error::Unsupported => HalError::Unsupported,
            _ => HalError::Io,
        }
    })
}
