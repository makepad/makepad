/// `dma_alloc` flags: the buffer's bus address stays below 4 GiB; the CPU maps it
/// write-combining instead of write-back.
pub const DMA_FLAG_BELOW_4G: u32 = 1 << 0;
pub const DMA_FLAG_CACHE_WC: u32 = 1 << 1;

/// `PciBar::flags` bits.
pub const PCI_BAR_IO: u32 = 1 << 0;
pub const PCI_BAR_64BIT: u32 = 1 << 1;
pub const PCI_BAR_PREFETCH: u32 = 1 << 2;
/// The firmware gave this memory BAR no usable address: it is 0, or it lies outside the
/// windows of the bridge above the function. Nothing maps such a BAR; its driver declines.
pub const PCI_BAR_UNASSIGNED: u32 = 1 << 3;

pub const PCI_MAX_BARS: usize = 6;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PciAddr {
    pub segment: u16,
    pub bus: u8,
    pub dev: u8,
    pub func: u8,
    pub _pad: [u8; 3],
}

impl PciAddr {
    pub const fn new(segment: u16, bus: u8, dev: u8, func: u8) -> Self {
        Self { segment, bus, dev, func, _pad: [0; 3] }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PciBar {
    pub phys: u64,
    pub size: u64,
    /// `PCI_BAR_IO`, `PCI_BAR_64BIT`, `PCI_BAR_PREFETCH`.
    pub flags: u32,
    pub _pad: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PciDeviceDesc {
    pub addr: PciAddr,
    pub vendor_id: u16,
    pub device_id: u16,
    pub class: u8,
    pub subclass: u8,
    pub prog_if: u8,
    pub rev_id: u8,
    pub irq_line: u8,
    pub irq_pin: u8,
    /// Configuration-space offsets of the MSI and MSI-X capabilities (0: none).
    pub msi_cap: u8,
    pub msix_cap: u8,
    /// Extended-capability offset of Resizable BAR (0: none).
    pub rebar_cap: u16,
    pub msix_table_size: u16,
    pub msix_table_bir: u8,
    pub msix_pba_bir: u8,
    pub _pad0: [u8; 2],
    pub msix_table_offset: u32,
    pub msix_pba_offset: u32,
    /// Explicit, so the record has no implicit padding before the 8-byte aligned BARs.
    pub _pad1: u32,
    /// A 64-bit BAR fills its own slot; the slot of its upper half stays empty.
    pub bars: [PciBar; PCI_MAX_BARS],
}

const _: () = {
    assert!(core::mem::size_of::<PciAddr>() == 8);
    assert!(core::mem::size_of::<PciBar>() == 24);
    assert!(core::mem::offset_of!(PciDeviceDesc, vendor_id) == 8);
    assert!(core::mem::offset_of!(PciDeviceDesc, msix_table_offset) == 28);
    assert!(core::mem::offset_of!(PciDeviceDesc, _pad1) == 36);
    assert!(core::mem::offset_of!(PciDeviceDesc, bars) == 40);
    assert!(core::mem::size_of::<PciDeviceDesc>() == 184);
};
