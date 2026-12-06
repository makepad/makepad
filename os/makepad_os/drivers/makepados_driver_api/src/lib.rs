//! What MakepadOS offers a trusted source driver: the device primitives of the kernel, behind
//! the resident JIT image's driver functions (jit_host's `driver_pal`). The driver manager
//! compiles this crate from the store with the drivers that match the machine's hardware; a
//! driver names it in its manifest's `deps`.
//!
//! Every call is checked against the capabilities the calling driver's manifest asks for: a
//! call it may not make answers as if there were nothing (no device, no memory).

extern "C" {
    fn mkd_log(ptr: *const u8, len: usize);
    fn mkd_monotonic_ns() -> u64;
    fn mkd_pci_count() -> u32;
    fn mkd_pci_ident(index: u32) -> u64;
    fn mkd_pci_config_read32(index: u32, offset: u16, out: *mut u32) -> i32;
    fn mkd_pci_map_bar(index: u32, bar: u8, out_va: *mut u64, out_size: *mut u64) -> i32;
    fn mkd_dma_alloc(bytes: usize, out_va: *mut u64, out_dma: *mut u64) -> i32;
    fn mkd_dma_free(va: u64) -> i32;
    fn mkd_report(value: u64) -> u64;
}

/// A PCI function as the kernel found it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PciIdent {
    pub vendor: u16,
    pub device: u16,
    pub class: u8,
    pub subclass: u8,
}

/// Writes a line to the console, prefixed with the driver's name.
pub fn log(text: &str) {
    unsafe { mkd_log(text.as_ptr(), text.len()) }
}

/// Nanoseconds since boot.
pub fn monotonic_ns() -> u64 {
    unsafe { mkd_monotonic_ns() }
}

/// The PCI functions the kernel found (0 without PCI, or without the `pci` capability).
pub fn pci_count() -> u32 {
    unsafe { mkd_pci_count() }
}

/// The identity of PCI function `index`.
pub fn pci_ident(index: u32) -> Option<PciIdent> {
    let v = unsafe { mkd_pci_ident(index) };
    if v == u64::MAX {
        return None;
    }
    Some(PciIdent { vendor: v as u16, device: (v >> 16) as u16, class: (v >> 32) as u8, subclass: (v >> 40) as u8 })
}

/// One aligned dword of function `index`'s configuration space.
pub fn pci_config_read32(index: u32, offset: u16) -> Option<u32> {
    let mut v = 0u32;
    (unsafe { mkd_pci_config_read32(index, offset, &mut v) } == 0).then_some(v)
}

/// BAR `bar` of function `index` mapped uncached: its address and length.
pub fn pci_map_bar(index: u32, bar: u8) -> Option<(u64, u64)> {
    let (mut va, mut size) = (0u64, 0u64);
    (unsafe { mkd_pci_map_bar(index, bar, &mut va, &mut size) } == 0).then_some((va, size))
}

/// Zeroed, physically contiguous memory a device may read and write.
pub struct DmaBuffer {
    va: u64,
    dma: u64,
    len: usize,
}

impl DmaBuffer {
    pub fn alloc(len: usize) -> Option<DmaBuffer> {
        let (mut va, mut dma) = (0u64, 0u64);
        (unsafe { mkd_dma_alloc(len, &mut va, &mut dma) } == 0 && va != 0).then_some(DmaBuffer { va, dma, len })
    }

    /// Its kernel address: what the driver reads and writes through raw pointers.
    pub fn as_mut_ptr(&self) -> *mut u8 {
        self.va as *mut u8
    }

    /// Its bus address: what a device is given.
    pub fn bus_addr(&self) -> u64 {
        self.dma
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl Drop for DmaBuffer {
    fn drop(&mut self) {
        unsafe {
            mkd_dma_free(self.va);
        }
    }
}

/// Reports an entry's result (a probe's, a remove's) to the driver manager and returns it:
/// an entry ends with this.
pub fn report(value: u64) -> u64 {
    unsafe { mkd_report(value) }
}
