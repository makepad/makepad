//! The guest-physical memory map (plan §2.3) and bounds-checked access to guest RAM.
//!
//! Guest RAM is a few slots (low RAM below the PCI hole, optional high RAM above 4 GiB), each
//! a host view the hypervisor mapped. Every access is checked against one slot: an access that
//! leaves a slot, or lands where no RAM is, is a [`MemFault`], never a panic.

use crate::VmmError;
use makepad_os_core::hv::HV_MAX_MEM_SLOTS;

/// Linux `boot_params` ("zero page"), passed in `RSI`.
pub const ZERO_PAGE_GPA: u64 = 0x7000;
/// The initial 64-bit GDT: `0x10` code, `0x18` data.
pub const GDT_GPA: u64 = 0x8000;
/// Identity page tables: PML4, PDPT, then four 2 MiB-page directories (`0..4 GiB`).
pub const PML4_GPA: u64 = 0x9000;
pub const PDPT_GPA: u64 = 0xA000;
pub const PD_GPA: u64 = 0xB000;
pub const PAGE_TABLES_END: u64 = 0xF000;
/// The kernel command line (NUL-terminated).
pub const CMDLINE_GPA: u64 = 0x2_0000;
pub const CMDLINE_MAX: usize = 4095;
/// Reserved from here to 1 MiB: EBDA, ACPI tables, BIOS area.
pub const EBDA_START: u64 = 0x9_FC00;
pub const ACPI_RSDP_GPA: u64 = 0xE_0000;
pub const HIMEM_START: u64 = 0x10_0000;
/// Where a `bzImage` payload goes unless it prefers higher.
pub const KERNEL_DEFAULT_LOAD: u64 = 0x100_0000;
/// Low RAM ends at most here: the PCI hole starts.
pub const LOW_RAM_END_MAX: u64 = 0xB000_0000;
pub const ECAM_BASE: u64 = 0xB000_0000;
pub const ECAM_SIZE: u64 = 0x1000_0000;
pub const VIRTIO_MMIO_BASE: u64 = 0xD000_0000;
pub const VIRTIO_MMIO_STRIDE: u64 = 0x1000;
pub const VIRTIO_MMIO_SLOTS: u64 = 16;
pub const IOAPIC_BASE: u64 = 0xFEC0_0000;
pub const LAPIC_BASE: u64 = 0xFEE0_0000;
pub const HIGH_RAM_START: u64 = 1 << 32;
pub const RAM_MIN: u64 = 256 << 20;
pub const RAM_MAX: u64 = 8 << 30;
const RAM_ALIGN: u64 = 2 << 20;

/// Where the guest's RAM lies for a configured size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RamLayout {
    /// RAM is `0..low_end`.
    pub low_end: u64,
    /// Bytes of RAM from `HIGH_RAM_START` (0 when everything fits below the hole).
    pub high_len: u64,
}

impl RamLayout {
    /// Clamps `ram_bytes` to `RAM_MIN..=RAM_MAX`, rounds it down to 2 MiB and splits it at the
    /// PCI hole.
    pub fn for_ram_bytes(ram_bytes: u64) -> Self {
        let total = ram_bytes.clamp(RAM_MIN, RAM_MAX) & !(RAM_ALIGN - 1);
        let low_end = total.min(LOW_RAM_END_MAX);
        Self { low_end, high_len: total - low_end }
    }

    pub fn total(&self) -> u64 {
        self.low_end + self.high_len
    }
}

/// An access outside guest RAM.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemFault {
    pub gpa: u64,
    pub len: u64,
}

/// A host view of one mapped slot of guest RAM.
///
/// `jit_host` implements it over the `GuestRam` window `vm_map_mem` returns (the one place
/// that turns that address into a slice); tests and the mock hypervisor use `Vec<u8>`.
pub trait RamBacking: Send {
    fn bytes(&self) -> &[u8];
    fn bytes_mut(&mut self) -> &mut [u8];
}

impl RamBacking for Vec<u8> {
    fn bytes(&self) -> &[u8] {
        self
    }

    fn bytes_mut(&mut self) -> &mut [u8] {
        self
    }
}

struct RamSlot {
    gpa: u64,
    backing: Box<dyn RamBacking>,
}

impl RamSlot {
    fn len(&self) -> u64 {
        self.backing.bytes().len() as u64
    }

    /// The slot-relative range of `[gpa, gpa + len)`, if it lies wholly in this slot.
    fn range(&self, gpa: u64, len: u64) -> Option<std::ops::Range<usize>> {
        let start = gpa.checked_sub(self.gpa)?;
        let end = start.checked_add(len)?;
        if end > self.len() {
            return None;
        }
        Some(usize::try_from(start).ok()?..usize::try_from(end).ok()?)
    }
}

/// The guest's RAM: safe, bounds-checked reads and writes by guest-physical address.
#[derive(Default)]
pub struct GuestMemory {
    slots: Vec<RamSlot>,
}

impl GuestMemory {
    pub fn new() -> Self {
        Self::default()
    }

    /// Guest RAM held in `Vec`s, laid out as `layout` says.
    pub fn with_layout(layout: &RamLayout) -> Self {
        let mut mem = Self::new();
        let low: Box<dyn RamBacking> = Box::new(vec![0u8; layout.low_end as usize]);
        mem.slots.push(RamSlot { gpa: 0, backing: low });
        if layout.high_len != 0 {
            let high: Box<dyn RamBacking> = Box::new(vec![0u8; layout.high_len as usize]);
            mem.slots.push(RamSlot { gpa: HIGH_RAM_START, backing: high });
        }
        mem
    }

    /// Adds a slot of RAM at `gpa`. Slots may not overlap, and there are at most
    /// `HV_MAX_MEM_SLOTS` of them.
    pub fn add_slot(&mut self, gpa: u64, backing: Box<dyn RamBacking>) -> Result<(), VmmError> {
        let len = backing.bytes().len() as u64;
        let end = gpa.checked_add(len).ok_or(VmmError::Layout("RAM slot wraps"))?;
        if len == 0 || self.slots.len() >= HV_MAX_MEM_SLOTS {
            return Err(VmmError::Layout("RAM slot empty or too many slots"));
        }
        if self.slots.iter().any(|s| gpa < s.gpa + s.len() && s.gpa < end) {
            return Err(VmmError::Layout("RAM slots overlap"));
        }
        self.slots.push(RamSlot { gpa, backing });
        Ok(())
    }

    /// Whether `[gpa, gpa + len)` is RAM, all in one slot.
    pub fn contains(&self, gpa: u64, len: u64) -> bool {
        self.slots.iter().any(|s| s.range(gpa, len).is_some())
    }

    pub fn slice(&self, gpa: u64, len: u64) -> Result<&[u8], MemFault> {
        for slot in &self.slots {
            if let Some(range) = slot.range(gpa, len) {
                return Ok(&slot.backing.bytes()[range]);
            }
        }
        Err(MemFault { gpa, len })
    }

    pub fn slice_mut(&mut self, gpa: u64, len: u64) -> Result<&mut [u8], MemFault> {
        for slot in &mut self.slots {
            if let Some(range) = slot.range(gpa, len) {
                return Ok(&mut slot.backing.bytes_mut()[range]);
            }
        }
        Err(MemFault { gpa, len })
    }

    pub fn read_bytes(&self, gpa: u64, buf: &mut [u8]) -> Result<(), MemFault> {
        buf.copy_from_slice(self.slice(gpa, buf.len() as u64)?);
        Ok(())
    }

    pub fn write_bytes(&mut self, gpa: u64, data: &[u8]) -> Result<(), MemFault> {
        self.slice_mut(gpa, data.len() as u64)?.copy_from_slice(data);
        Ok(())
    }

    pub fn fill(&mut self, gpa: u64, len: u64, byte: u8) -> Result<(), MemFault> {
        self.slice_mut(gpa, len)?.fill(byte);
        Ok(())
    }

    fn read_array<const N: usize>(&self, gpa: u64) -> Result<[u8; N], MemFault> {
        let mut buf = [0u8; N];
        self.read_bytes(gpa, &mut buf)?;
        Ok(buf)
    }

    pub fn read_u8(&self, gpa: u64) -> Result<u8, MemFault> {
        Ok(self.read_array::<1>(gpa)?[0])
    }

    pub fn read_u16(&self, gpa: u64) -> Result<u16, MemFault> {
        Ok(u16::from_le_bytes(self.read_array(gpa)?))
    }

    pub fn read_u32(&self, gpa: u64) -> Result<u32, MemFault> {
        Ok(u32::from_le_bytes(self.read_array(gpa)?))
    }

    pub fn read_u64(&self, gpa: u64) -> Result<u64, MemFault> {
        Ok(u64::from_le_bytes(self.read_array(gpa)?))
    }

    pub fn write_u8(&mut self, gpa: u64, value: u8) -> Result<(), MemFault> {
        self.write_bytes(gpa, &[value])
    }

    pub fn write_u16(&mut self, gpa: u64, value: u16) -> Result<(), MemFault> {
        self.write_bytes(gpa, &value.to_le_bytes())
    }

    pub fn write_u32(&mut self, gpa: u64, value: u32) -> Result<(), MemFault> {
        self.write_bytes(gpa, &value.to_le_bytes())
    }

    pub fn write_u64(&mut self, gpa: u64, value: u64) -> Result<(), MemFault> {
        self.write_bytes(gpa, &value.to_le_bytes())
    }
}
