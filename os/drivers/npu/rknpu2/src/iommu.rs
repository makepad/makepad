//! The IOMMU: its two-level page table with 4 KiB pages, and its controller.
//!
//! Every mapped range keeps an unmapped page on both sides, so a command stream that runs off the
//! end of a tensor faults instead of reaching the next one.

use crate::{poll, probe::BusGate, reflex::TaskMappings, regs::*, Deadline, DmaMemory, NpuError, NpuIo};

pub const PAGE_SIZE: u32 = 0x1000;
/// The end of the board's DRAM. Everything the device may reach is below it.
pub const PA_LIMIT: u64 = 0x4000_0000;

pub(crate) const PAGE_MASK: u32 = PAGE_SIZE - 1;
const ENTRIES: u32 = 1024;
// Provisional: Gate 2 has to confirm these flags before anyone relies on read-only pages.
const ENTRY_PRESENT: u32 = bit(0);
const PAGE_READ: u32 = bit(1);
const PAGE_WRITE: u32 = bit(2);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    ReadOnly,
    ReadWrite,
}

/// Packs a 40-bit physical page address: PA[31:12] stays in place, PA[39:32] goes to bits [11:4].
/// The order of the two upper nibbles is provisional. No address on this board has them set.
pub(crate) const fn pack_address(pa: u64) -> u32 {
    (pa as u32 & !PAGE_MASK) | ((pa >> 32) as u32 & 0xff) << 4
}

pub(crate) const fn unpack_address(entry: u32) -> u64 {
    (entry & !PAGE_MASK) as u64 | ((entry >> 4 & 0xff) as u64) << 32
}

/// A page table under construction in caller-owned memory: the directory in the first page, then
/// second-level tables as they are needed. The device gets it only once it is [`Self::seal`]ed.
pub struct PageTables<M: DmaMemory> {
    memory: M,
    /// Pages in use, the directory included.
    used: u32,
}

impl<M: DmaMemory> PageTables<M> {
    /// Clears `memory` and starts an empty table in it.
    pub fn new(mut memory: M) -> Result<Self, NpuError> {
        let (base, len) = (memory.base(), memory.len());
        if base & u64::from(PAGE_MASK) != 0 {
            return Err(NpuError::Misaligned(base));
        }
        if len & PAGE_MASK != 0 {
            return Err(NpuError::Misaligned(len.into()));
        }
        if base == 0 || base >= PA_LIMIT || base.checked_add(len.into()).is_none_or(|end| end > PA_LIMIT) {
            return Err(NpuError::AddressRange(base));
        }
        if len < 2 * PAGE_SIZE {
            return Err(NpuError::OutOfTables);
        }
        for offset in (0..len).step_by(4) {
            memory.write32(offset, 0);
        }
        Ok(Self { memory, used: 1 })
    }

    /// The physical address of the directory. `new` checked that it fits.
    pub fn directory(&self) -> u32 {
        self.memory.base() as u32
    }

    /// Maps `len` bytes at `iova` to `pa`. Changes nothing if any page of it, or the page on either
    /// side, is already mapped.
    pub fn map(&mut self, iova: u32, pa: u64, len: u32, access: Access) -> Result<(), NpuError> {
        let end = check_range(iova, len)?;
        if pa & u64::from(PAGE_MASK) != 0 {
            return Err(NpuError::Misaligned(pa));
        }
        // Bounded first, so that the sums below cannot overflow.
        if pa == 0 || pa >= PA_LIMIT || pa + u64::from(len) > PA_LIMIT {
            return Err(NpuError::AddressRange(pa));
        }
        // The device must never reach its own page table.
        let (tables, tables_len) = (self.memory.base(), u64::from(self.memory.len()));
        if pa < tables + tables_len && tables < pa + u64::from(len) {
            return Err(NpuError::AddressRange(pa));
        }
        for page in (iova - PAGE_SIZE..=end).step_by(PAGE_SIZE as usize) {
            if self.entry(page).is_some() {
                return Err(NpuError::GuardViolation(page));
            }
        }
        let missing = (iova >> 22..=(end - 1) >> 22).filter(|&index| !present(self.memory.read32(index * 4))).count();
        if self.used + missing as u32 > self.memory.len() / PAGE_SIZE {
            return Err(NpuError::OutOfTables);
        }
        let flags = match access {
            Access::ReadOnly => ENTRY_PRESENT | PAGE_READ,
            Access::ReadWrite => ENTRY_PRESENT | PAGE_READ | PAGE_WRITE,
        };
        for offset in (0..len).step_by(PAGE_SIZE as usize) {
            let slot = self.page_slot(iova + offset);
            self.memory.write32(slot, pack_address(pa + u64::from(offset)) | flags);
        }
        Ok(())
    }

    /// Unmaps `len` bytes at `iova`. Changes nothing if any page of it is not mapped.
    pub fn unmap(&mut self, iova: u32, len: u32) -> Result<(), NpuError> {
        let pages = || (0..len).step_by(PAGE_SIZE as usize).map(|offset| iova + offset);
        check_range(iova, len)?;
        if let Some(hole) = pages().find(|&page| self.entry(page).is_none()) {
            return Err(NpuError::NotMapped(hole));
        }
        for page in pages() {
            let slot = self.page_slot(page);
            self.memory.write32(slot, 0);
        }
        Ok(())
    }

    /// Where the device's access to `iova` goes.
    pub fn translate(&self, iova: u32) -> Option<(u64, Access)> {
        let entry = self.entry(iova)?;
        let access = if entry & PAGE_WRITE != 0 { Access::ReadWrite } else { Access::ReadOnly };
        Some((unpack_address(entry) | u64::from(iova & PAGE_MASK), access))
    }

    /// Ends the changes. From here on, what a stream was checked against stays true.
    pub fn seal(self) -> SealedTables<M> {
        SealedTables { tables: self, task: None }
    }

    /// For a table that holds the mappings of `task` and no others.
    pub(crate) fn seal_for(self, task: TaskMappings) -> SealedTables<M> {
        SealedTables { tables: self, task: Some(task) }
    }

    fn entry(&self, iova: u32) -> Option<u32> {
        let table = self.memory.read32((iova >> 22) * 4);
        if !present(table) {
            return None;
        }
        let entry = self.memory.read32(self.table_offset(table) + page_index(iova) * 4);
        present(entry).then_some(entry)
    }

    /// The offset of the page entry for `iova`, whose second-level table is added if it is missing.
    fn page_slot(&mut self, iova: u32) -> u32 {
        let directory_slot = (iova >> 22) * 4;
        let mut table = self.memory.read32(directory_slot);
        if !present(table) {
            table = pack_address(self.memory.base() + u64::from(self.used * PAGE_SIZE)) | ENTRY_PRESENT;
            self.used += 1;
            self.memory.write32(directory_slot, table);
        }
        self.table_offset(table) + page_index(iova) * 4
    }

    fn table_offset(&self, entry: u32) -> u32 {
        (unpack_address(entry) - self.memory.base()) as u32
    }
}

/// A finished page table, which nothing can change any more. The device pages only with these, and a
/// command stream is checked only against these.
pub struct SealedTables<M: DmaMemory> {
    tables: PageTables<M>,
    task: Option<TaskMappings>,
}

impl<M: DmaMemory> SealedTables<M> {
    /// The physical address of the directory.
    pub fn directory(&self) -> u32 {
        self.tables.directory()
    }

    /// Where the device's access to `iova` goes.
    pub fn translate(&self, iova: u32) -> Option<(u64, Access)> {
        self.tables.translate(iova)
    }

    /// All that the table maps, if [`crate::ArenaPlan::seal`] made it.
    pub(crate) fn task(&self) -> Option<&TaskMappings> {
        self.task.as_ref()
    }

    /// A device address where the device can write to physical memory in `start..end`, both on a page
    /// boundary. Reads every entry, so it is for the set-up only.
    pub(crate) fn writable_alias(&self, start: u64, end: u64) -> Option<u32> {
        let memory = &self.tables.memory;
        (0..ENTRIES).filter(|index| present(memory.read32(index * 4))).find_map(|index| {
            let table = self.tables.table_offset(memory.read32(index * 4));
            (0..ENTRIES)
                .find(|page| {
                    let entry = memory.read32(table + page * 4);
                    present(entry) && entry & PAGE_WRITE != 0 && (start..end).contains(&unpack_address(entry))
                })
                .map(|page| index << 22 | page << 12)
        })
    }
}

const fn present(entry: u32) -> bool {
    entry & ENTRY_PRESENT != 0
}

const fn page_index(iova: u32) -> u32 {
    iova >> 12 & (ENTRIES - 1)
}

/// The end of a device range that leaves room for a guard page on both sides.
fn check_range(iova: u32, len: u32) -> Result<u32, NpuError> {
    if iova & PAGE_MASK != 0 {
        return Err(NpuError::Misaligned(iova.into()));
    }
    if len == 0 || len & PAGE_MASK != 0 {
        return Err(NpuError::Misaligned(len.into()));
    }
    match iova.checked_add(len) {
        Some(end) if iova != 0 => Ok(end),
        _ => Err(NpuError::AddressRange(iova.into())),
    }
}

/// What the IOMMU recorded about an access that it stopped.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MmuFault {
    pub iova: u32,
    pub status: u32,
    /// Page fault, bus error or both, as in [`MMU_INT_ALL`].
    pub interrupts: u32,
    /// Provisional, like `bus_id`.
    pub is_write: bool,
    pub bus_id: u8,
}

impl MmuFault {
    pub(crate) fn new(iova: u32, status: u32, interrupts: u32) -> Self {
        Self {
            iova,
            status,
            interrupts,
            is_write: status & STATUS_FAULT_IS_WRITE != 0,
            bus_id: (status >> STATUS_FAULT_BUS_SHIFT & STATUS_FAULT_BUS_MASK) as u8,
        }
    }
}

/// The IOMMU's registers. Every wait is bounded, and on an error the IOMMU is left stalled where it
/// can be, so nothing passes it. To have one is the proof of a confirmed [`BusGate`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Iommu(());

impl Iommu {
    pub fn new(bus: &BusGate) -> Result<Self, NpuError> {
        bus.facts().map(|_| Self(()))
    }

    pub fn stall(self, io: &mut impl NpuIo, deadline: Deadline) -> Result<(), NpuError> {
        command(io, MmuCommand::EnableStall);
        poll(io, MMU_STATUS, STATUS_STALLED, STATUS_STALLED, deadline).map(drop)
    }

    fn unstall(self, io: &mut impl NpuIo, deadline: Deadline) -> Result<(), NpuError> {
        deadline.allow(io, 0)?;
        command(io, MmuCommand::DisableStall);
        poll(io, MMU_STATUS, STATUS_PAGING | STATUS_STALLED | STATUS_FAULT, STATUS_PAGING, deadline).map(drop)
    }

    /// Sets the directory and forgets the translations of the one before. Only under a stall.
    fn set_directory(self, io: &mut impl NpuIo, directory: u32, deadline: Deadline) -> Result<(), NpuError> {
        deadline.allow(io, 0)?;
        io.write32(MMU_DTE_ADDR, directory);
        let found = io.read32(MMU_DTE_ADDR);
        if found != directory {
            return Err(NpuError::MmuTable(found));
        }
        io.dma_publish();
        command(io, MmuCommand::ZapCache);
        Ok(())
    }

    /// Turns paging on with the directory at `directory`. The stall ends only once paging is on.
    pub fn enable(self, io: &mut impl NpuIo, directory: u32, deadline: Deadline) -> Result<(), NpuError> {
        if directory & PAGE_MASK != 0 {
            return Err(NpuError::Misaligned(directory.into()));
        }
        if directory == 0 || u64::from(directory) >= PA_LIMIT {
            return Err(NpuError::AddressRange(directory.into()));
        }
        self.stall(io, deadline)?;
        io.write32(MMU_INT_CLEAR, MMU_INT_ALL);
        self.set_directory(io, directory, deadline)?;
        command(io, MmuCommand::EnablePaging);
        poll(io, MMU_STATUS, STATUS_PAGING, STATUS_PAGING, deadline)?;
        io.write32(MMU_INT_MASK, MMU_INT_ALL);
        self.unstall(io, deadline)
    }

    /// Goes over to the directory of another [`SealedTables`] while paging stays on. A fault that is
    /// pending stays pending.
    pub fn switch(self, io: &mut impl NpuIo, directory: u32, deadline: Deadline) -> Result<(), NpuError> {
        self.stall(io, deadline)?;
        self.set_directory(io, directory, deadline)?;
        self.unstall(io, deadline)
    }

    /// Takes a pending fault: records it, masks and clears the interrupt and releases the faulted
    /// access. Nothing here waits, so an interrupt handler may call it.
    pub fn capture_fault(self, io: &mut impl NpuIo, pending: u32) -> Option<MmuFault> {
        if pending == 0 {
            return None;
        }
        let iova = io.read32(MMU_PAGE_FAULT_ADDR);
        let status = io.read32(MMU_STATUS);
        // Masked until the recovery: the released access faults again, and must not raise a storm.
        io.write32(MMU_INT_MASK, 0);
        io.write32(MMU_INT_CLEAR, pending);
        if status & STATUS_FAULT != 0 {
            command(io, MmuCommand::PageFaultDone);
        }
        Some(MmuFault::new(iova, status, pending))
    }
}

fn command(io: &mut impl NpuIo, command: MmuCommand) {
    io.write32(MMU_COMMAND, command as u32);
}
