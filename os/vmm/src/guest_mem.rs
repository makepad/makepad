//! The guest-physical memory map (plan §2.3) and bounds-checked access to guest RAM.
//!
//! Guest RAM is a few slots (low RAM below the PCI hole, optional high RAM above 4 GiB), each
//! a host view the hypervisor mapped. Every access is checked against one slot: an access that
//! leaves a slot, or lands where no RAM is, is a [`MemFault`], never a panic.

use crate::VmmError;
use makepad_os_core::hv::{HV_MAX_MEM_SLOT_BYTES, HV_MAX_MEM_SLOTS};
use std::sync::{Arc, RwLock};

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
pub const RAM_MAX: u64 = HV_MAX_MEM_SLOT_BYTES;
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

/// A live VM may change these bytes at any time. Copy data across this boundary, never
/// borrow a Rust slice over memory a running guest can write. Length is fixed at mapping.
pub trait RamBacking: Send + Sync {
    fn len(&self) -> usize;
    fn read(&self, offset: usize, dst: &mut [u8]);
    fn write(&self, offset: usize, src: &[u8]);
    fn fill(&self, offset: usize, len: usize, byte: u8);
}

impl RamBacking for RwLock<Vec<u8>> {
    fn len(&self) -> usize {
        self.read().unwrap().len()
    }

    fn read(&self, offset: usize, dst: &mut [u8]) {
        dst.copy_from_slice(&self.read().unwrap()[offset..offset + dst.len()]);
    }

    fn write(&self, offset: usize, src: &[u8]) {
        self.write().unwrap()[offset..offset + src.len()].copy_from_slice(src);
    }

    fn fill(&self, offset: usize, len: usize, byte: u8) {
        self.write().unwrap()[offset..offset + len].fill(byte);
    }
}

/// A private buffer can offer slices until it is shared with another device.
pub enum RamStorage {
    Private(Vec<u8>),
    Shared(Arc<dyn RamBacking>),
}

impl From<Box<Vec<u8>>> for RamStorage {
    fn from(bytes: Box<Vec<u8>>) -> Self {
        Self::Private(*bytes)
    }
}

impl From<Box<dyn RamBacking>> for RamStorage {
    fn from(backing: Box<dyn RamBacking>) -> Self {
        Self::Shared(Arc::from(backing))
    }
}

struct RamSlot {
    gpa: u64,
    len: u64,
    storage: RamStorage,
}

impl RamSlot {
    /// The slot-relative range of `[gpa, gpa + len)`, if it lies wholly in this slot.
    fn range(&self, gpa: u64, len: u64) -> Option<std::ops::Range<usize>> {
        let start = gpa.checked_sub(self.gpa)?;
        let end = start.checked_add(len)?;
        if end > self.len {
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
        mem.add_slot(0, Box::new(vec![0u8; layout.low_end as usize])).unwrap();
        if layout.high_len != 0 {
            mem.add_slot(HIGH_RAM_START, Box::new(vec![0u8; layout.high_len as usize])).unwrap();
        }
        mem
    }

    /// A device's own address map over the same fixed-size RAM, built once at startup.
    pub fn shared_view(&mut self) -> Self {
        let slots = self.slots.iter_mut().map(|slot| {
            let backing = match &mut slot.storage {
                RamStorage::Shared(backing) => backing.clone(),
                RamStorage::Private(bytes) => {
                    let backing = Arc::new(RwLock::new(std::mem::take(bytes)));
                    slot.storage = RamStorage::Shared(backing.clone());
                    backing
                }
            };
            RamSlot { gpa: slot.gpa, len: slot.len, storage: RamStorage::Shared(backing) }
        }).collect();
        Self { slots }
    }

    /// Adds a non-overlapping RAM slot at the given guest address.
    pub fn add_slot(&mut self, gpa: u64, storage: impl Into<RamStorage>) -> Result<(), VmmError> {
        let storage = storage.into();
        let len = match &storage {
            RamStorage::Private(bytes) => bytes.len(),
            RamStorage::Shared(backing) => backing.len(),
        } as u64;
        let end = gpa.checked_add(len).ok_or(VmmError::Layout("RAM slot wraps"))?;
        if len == 0 || self.slots.len() >= HV_MAX_MEM_SLOTS {
            return Err(VmmError::Layout("RAM slot empty or too many slots"));
        }
        if self.slots.iter().any(|s| gpa < s.gpa + s.len && s.gpa < end) {
            return Err(VmmError::Layout("RAM slots overlap"));
        }
        self.slots.push(RamSlot { gpa, len, storage });
        Ok(())
    }

    /// Whether `[gpa, gpa + len)` is RAM, all in one slot.
    pub fn contains(&self, gpa: u64, len: u64) -> bool {
        self.slots.iter().any(|s| s.range(gpa, len).is_some())
    }

    /// Borrow private RAM only. Use read_bytes for mapped or shared memory.
    pub fn slice(&self, gpa: u64, len: u64) -> Result<&[u8], MemFault> {
        let (slot, range) = self.locate(gpa, len)?;
        let RamStorage::Private(bytes) = &slot.storage else { return Err(MemFault { gpa, len }) };
        Ok(&bytes[range])
    }

    pub fn slice_mut(&mut self, gpa: u64, len: u64) -> Result<&mut [u8], MemFault> {
        let (slot, range) = self.locate_mut(gpa, len)?;
        let RamStorage::Private(bytes) = &mut slot.storage else { return Err(MemFault { gpa, len }) };
        Ok(&mut bytes[range])
    }

    fn locate(&self, gpa: u64, len: u64) -> Result<(&RamSlot, std::ops::Range<usize>), MemFault> {
        self.slots.iter().find_map(|s| Some((s, s.range(gpa, len)?))).ok_or(MemFault { gpa, len })
    }

    fn locate_mut(&mut self, gpa: u64, len: u64) -> Result<(&mut RamSlot, std::ops::Range<usize>), MemFault> {
        self.slots.iter_mut().find_map(|s| {
            let range = s.range(gpa, len)?;
            Some((s, range))
        }).ok_or(MemFault { gpa, len })
    }

    pub fn read_bytes(&self, gpa: u64, buf: &mut [u8]) -> Result<(), MemFault> {
        let (slot, range) = self.locate(gpa, buf.len() as u64)?;
        match &slot.storage {
            RamStorage::Private(bytes) => buf.copy_from_slice(&bytes[range]),
            RamStorage::Shared(backing) => backing.read(range.start, buf),
        }
        Ok(())
    }

    pub fn write_bytes(&mut self, gpa: u64, data: &[u8]) -> Result<(), MemFault> {
        let (slot, range) = self.locate_mut(gpa, data.len() as u64)?;
        match &mut slot.storage {
            RamStorage::Private(bytes) => bytes[range].copy_from_slice(data),
            RamStorage::Shared(backing) => backing.write(range.start, data),
        }
        Ok(())
    }

    pub fn fill(&mut self, gpa: u64, len: u64, byte: u8) -> Result<(), MemFault> {
        let (slot, range) = self.locate_mut(gpa, len)?;
        match &mut slot.storage {
            RamStorage::Private(bytes) => bytes[range].fill(byte),
            RamStorage::Shared(backing) => backing.fill(range.start, range.len(), byte),
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_memory_views_keep_high_addresses_and_check_the_slot_boundary() {
        let layout = RamLayout::for_ram_bytes(u64::MAX);
        assert_eq!(layout.total(), RAM_MAX);
        assert_eq!(RamLayout::for_ram_bytes(16 << 30).total(), RAM_MAX.min(16 << 30));
        let base = HIGH_RAM_START + (12 << 30);
        let mut mem = GuestMemory::new();
        mem.add_slot(base, Box::new(vec![0u8; 16])).unwrap();
        let mut other = mem.shared_view();
        std::thread::scope(|s| {
            let job = s.spawn(|| other.write_u64(base + 8, 41).unwrap());
            mem.write_u64(base, 42).unwrap();
            job.join().unwrap();
        });
        assert_eq!(other.read_u64(base), Ok(42));
        assert_eq!(mem.read_u64(base + 8), Ok(41));
        assert!(mem.read_u64(base + 9).is_err());
        assert!(other.write_u64(u64::MAX, 1).is_err());
    }
}
