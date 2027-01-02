//! The page table of the VICAP's own MMU: two levels, 4 KiB pages.
//!
//! It maps the two frame buffers and nothing else. An unmapped guard page lies before, between and
//! after them, so a DMA that leaves its buffer faults instead of reaching other memory.

use crate::frame::DmaRange;

pub const PAGE_SIZE: u32 = 0x1000;
/// Where the guard page before the first frame lies for the VICAP. This is above all DRAM, so an address
/// meant for the MMU is never the physical address of a page that the system uses.
pub const CAPTURE_IOVA: u32 = 0x8000_0000;
/// The end of the board's DRAM.
pub const DRAM_END: u64 = 0x4000_0000;

const ENTRIES: usize = 1024;
/// What one second-level table maps.
const TABLE_SPAN: u32 = PAGE_SIZE * ENTRIES as u32;
// Provisional, as in the specification: no capture has confirmed the flags yet.
const PRESENT: u32 = 1 << 0;
const READ: u32 = 1 << 1;
const WRITE: u32 = 1 << 2;

/// The first level: each entry points to a [`PteTable`].
#[repr(C, align(4096))]
pub struct DteTable([u32; ENTRIES]);

/// The second level: each entry points to a page.
#[repr(C, align(4096))]
pub struct PteTable([u32; ENTRIES]);

const _: () = assert!(size_of::<DteTable>() == PAGE_SIZE as usize && size_of::<PteTable>() == PAGE_SIZE as usize);
const _: () = assert!(CAPTURE_IOVA % TABLE_SPAN == 0 && CAPTURE_IOVA as u64 >= DRAM_END);

impl DteTable {
    pub const fn new() -> Self {
        Self([0; ENTRIES])
    }
}

impl Default for DteTable {
    fn default() -> Self {
        Self::new()
    }
}

impl PteTable {
    pub const fn new() -> Self {
        Self([0; ENTRIES])
    }
}

impl Default for PteTable {
    fn default() -> Self {
        Self::new()
    }
}

/// Physical memory, in whole pages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PhysRange {
    pub start: u64,
    pub len: u64,
}

impl PhysRange {
    fn check(self) -> Result<(), MapError> {
        let page = u64::from(PAGE_SIZE);
        if self.start % page != 0 || self.len % page != 0 || self.len == 0 {
            return Err(MapError::Misaligned(self));
        }
        if self.start == 0 || self.start.checked_add(self.len).is_none_or(|end| end > DRAM_END) {
            return Err(MapError::OutsideDram(self));
        }
        Ok(())
    }

    /// Both ranges have passed [`Self::check`].
    fn overlaps(self, other: Self) -> bool {
        self.start < other.start + other.len && other.start < self.start + self.len
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MapError {
    /// A range does not start and end on a page boundary, or is empty.
    Misaligned(PhysRange),
    OutsideDram(PhysRange),
    /// The buffers and the tables share memory: the device could change its own page table.
    Overlap(PhysRange, PhysRange),
    /// This many second-level tables are needed.
    TooFewTables(usize),
}

/// The caller's memory for the page table, with the physical address of each part. Two second-level
/// tables map two 1920x1080 frames of 16 bits per pixel with their guards.
pub struct TableMemory<'a> {
    pub directory: &'a mut DteTable,
    pub directory_physical: u64,
    pub tables: &'a mut [PteTable],
    pub tables_physical: u64,
}

/// Packs a 40-bit physical page address: PA[31:12] stays in place, PA[39:32] goes to bits [11:4].
pub(crate) const fn pack_address(physical: u64) -> u32 {
    physical as u32 & !(PAGE_SIZE - 1) | ((physical >> 32) as u32 & 0xff) << 4
}

const fn unpack_address(entry: u32) -> u64 {
    (entry & !(PAGE_SIZE - 1)) as u64 | ((entry >> 4 & 0xff) as u64) << 32
}

/// A finished page table. Nothing changes it while it exists, and the device must stop using it first.
pub struct FrameMap<'a> {
    first_level: &'a DteTable,
    tables: &'a [PteTable],
    directory: u32,
    tables_physical: u64,
    frames: [DmaRange; 2],
}

impl<'a> FrameMap<'a> {
    /// Clears the tables and maps `buffers`. Writes nothing if an argument is refused.
    pub fn build(memory: TableMemory<'a>, buffers: [PhysRange; 2]) -> Result<Self, MapError> {
        let TableMemory { directory, directory_physical, tables, tables_physical } = memory;
        let [first, second] = buffers;
        first.check()?;
        second.check()?;
        let own_directory = PhysRange { start: directory_physical, len: PAGE_SIZE.into() };
        own_directory.check()?;
        // Two buffers in DRAM and three guard pages.
        let needed = (first.len + second.len + 3 * u64::from(PAGE_SIZE)).div_ceil(TABLE_SPAN.into()) as usize;
        if tables.len() < needed {
            return Err(MapError::TooFewTables(needed));
        }
        let own_tables = PhysRange { start: tables_physical, len: tables.len() as u64 * u64::from(PAGE_SIZE) };
        own_tables.check()?;
        let ranges = [first, second, own_directory, own_tables];
        for (index, &range) in ranges.iter().enumerate() {
            if let Some(&other) = ranges[index + 1..].iter().find(|other| range.overlaps(**other)) {
                return Err(MapError::Overlap(range, other));
            }
        }

        // Disjoint buffers in DRAM are at most 1 GiB together, so no device address overflows.
        let frame0 = DmaRange { start: CAPTURE_IOVA + PAGE_SIZE, len: first.len as u32 };
        let frame1 = DmaRange { start: frame0.start + frame0.len + PAGE_SIZE, len: second.len as u32 };

        directory.0.fill(0);
        for table in tables.iter_mut() {
            table.0.fill(0);
        }
        for (frame, buffer) in [(frame0, first), (frame1, second)] {
            for offset in (0..frame.len).step_by(PAGE_SIZE as usize) {
                let (table, page) = split(frame.start + offset);
                tables[table].0[page] = pack_address(buffer.start + u64::from(offset)) | PRESENT | READ | WRITE;
            }
        }
        let first_entry = (CAPTURE_IOVA / TABLE_SPAN) as usize;
        for (index, entry) in directory.0[first_entry..][..needed].iter_mut().enumerate() {
            *entry = pack_address(tables_physical + index as u64 * u64::from(PAGE_SIZE)) | PRESENT;
        }
        Ok(Self { first_level: directory, tables, directory: directory_physical as u32, tables_physical, frames: [frame0, frame1] })
    }

    /// The physical address of the first level, for [`crate::Camera::enable_paging`].
    pub fn directory(&self) -> u32 {
        self.directory
    }

    /// Both buffers as the VICAP sees them.
    pub fn frames(&self) -> [DmaRange; 2] {
        self.frames
    }

    /// From the first mapped byte to the last. Only the guard page between the frames is not mapped.
    pub fn window(&self) -> DmaRange {
        let [first, second] = self.frames;
        DmaRange { start: first.start, len: second.start + second.len - first.start }
    }

    /// Where the device's access to `iova` goes. `None` is a fault.
    pub fn translate(&self, iova: u32) -> Option<u64> {
        let table = self.first_level.0[(iova / TABLE_SPAN) as usize];
        if table & PRESENT == 0 {
            return None;
        }
        let table = (unpack_address(table) - self.tables_physical) / u64::from(PAGE_SIZE);
        let entry = self.tables[table as usize].0[(iova / PAGE_SIZE) as usize % ENTRIES];
        (entry & PRESENT != 0).then(|| unpack_address(entry) | u64::from(iova % PAGE_SIZE))
    }
}

/// The second-level table of an address from [`CAPTURE_IOVA`] on, and the entry in it.
const fn split(iova: u32) -> (usize, usize) {
    let page = ((iova - CAPTURE_IOVA) / PAGE_SIZE) as usize;
    (page / ENTRIES, page % ENTRIES)
}

#[cfg(test)]
impl FrameMap<'_> {
    /// Both levels as the MMU reads them from memory.
    pub(crate) fn levels(&self) -> (&DteTable, &[PteTable]) {
        (self.first_level, self.tables)
    }
}

#[cfg(test)]
impl DteTable {
    pub(crate) fn entries(&self) -> &[u32; ENTRIES] {
        &self.0
    }
}

#[cfg(test)]
impl PteTable {
    pub(crate) fn entries(&self) -> &[u32; ENTRIES] {
        &self.0
    }
}
