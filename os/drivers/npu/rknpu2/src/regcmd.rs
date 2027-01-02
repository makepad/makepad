//! Register command streams: 64-bit words that the PC block fetches, each a write to one register.

use crate::{
    iommu::{Access, SealedTables, PAGE_MASK, PAGE_SIZE},
    reflex::TaskMappings,
    regs::*,
    DmaMemory, NpuError,
};

/// Alignment of a stream. The low bits of its base address may hold a mode, so they stay 0.
pub const REGCMD_ALIGN: u32 = 64;
const COMMAND_LEN: u32 = 8;

const PC_BASE_OFFSET: u16 = (PC_BASE_ADDRESS - RKNPU_BASE) as u16;
const PC_AMOUNTS_OFFSET: u16 = (PC_REGISTER_AMOUNTS - RKNPU_BASE) as u16;
const PC_ENABLE_OFFSET: u16 = (PC_OPERATION_ENABLE - RKNPU_BASE) as u16;

/// A block of the NPU that a command can write to.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Block {
    Pc,
    Cna,
    Core,
    Dpu,
    DpuRdma,
    Ppu,
    PpuRdma,
}

impl Block {
    pub const COUNT: usize = 7;

    /// The block that a stream may reach at `offset`. In the PC that is only what a stream's trailer
    /// writes: its interrupt and version registers belong to the CPU.
    pub const fn of(offset: u16) -> Option<Self> {
        if offset & 3 != 0 {
            return None;
        }
        match offset {
            PC_BASE_OFFSET | PC_AMOUNTS_OFFSET | PC_ENABLE_OFFSET => Some(Self::Pc),
            0x1000..=0x1fff => Some(Self::Cna),
            0x3000..=0x3fff => Some(Self::Core),
            0x4000..=0x4fff => Some(Self::Dpu),
            0x5000..=0x5fff => Some(Self::DpuRdma),
            0x6000..=0x6fff => Some(Self::Ppu),
            0x7000..=0x7fff => Some(Self::PpuRdma),
            _ => None,
        }
    }
}

/// The encodings that the specification marks unknown, as someone observed them on this silicon.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HardwareFacts {
    /// Bits [63:48] of a command for each [`Block`], in its order.
    pub selectors: [u16; Block::COUNT],
    /// The interrupt status bits of a finished task. Any other bit counts as an error.
    pub irq_done: u32,
    /// What PC_INTERRUPT_MASK takes to let interrupts through, and to stop them.
    pub irq_mask_open: u32,
    pub irq_mask_closed: u32,
    /// PC_REGISTER_AMOUNTS takes the count less one.
    pub count_less_one: bool,
    /// PC_TASK_CON for one unchained task.
    pub task_con: u32,
}

/// Stands between the unknown encodings and the hardware: locked until Gates 1 to 3 have settled them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProvisionalGate(Option<HardwareFacts>);

impl ProvisionalGate {
    pub const LOCKED: Self = Self(None);

    /// Opens the gate. Only for values read or proven on the hardware, never for an assumption.
    pub fn confirmed_on_hardware(facts: HardwareFacts) -> Result<Self, NpuError> {
        let selectors = &facts.selectors;
        let distinct = selectors.iter().enumerate().all(|(i, s)| *s != 0 && !selectors[..i].contains(s));
        if distinct && facts.irq_done != 0 && facts.irq_mask_open != facts.irq_mask_closed {
            Ok(Self(Some(facts)))
        } else {
            Err(NpuError::BadFacts)
        }
    }

    pub fn facts(&self) -> Result<&HardwareFacts, NpuError> {
        self.0.as_ref().ok_or(NpuError::Unverified)
    }
}

/// One command word: the target block, the value and the register offset.
pub(crate) const fn pack(target: u16, offset: u16, value: u32) -> u64 {
    (target as u64) << 48 | (value as u64) << 16 | offset as u64
}

/// A checked stream of at least one command: where it lies, the page table under which the device can
/// read it there but write it nowhere, and the encodings it was checked with. Only [`Self::check`]
/// and [`RegcmdWriter::finish`] make one. Until its last run, the caller leaves the stream's memory
/// alone.
///
/// It borrows the page table, whose memory therefore cannot be freed or used for another table while
/// the stream can still be started:
///
/// ```compile_fail,E0505
/// # use rk3566_rknpu2::*;
/// fn outlived<M: DmaMemory>(memory: &M, gate: &ProvisionalGate, tables: SealedTables<M>) {
///     let stream = RegcmdStream::check(memory, 1, gate, &tables).unwrap();
///     drop(tables);
///     stream.entries();
/// }
/// ```
pub struct RegcmdStream<'t, M: DmaMemory> {
    base: u32,
    entries: u32,
    tables: &'t SealedTables<M>,
    facts: HardwareFacts,
}

// Not derived: that would ask for a `Copy` memory.
impl<M: DmaMemory> Clone for RegcmdStream<'_, M> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<M: DmaMemory> Copy for RegcmdStream<'_, M> {}

impl<'t, M: DmaMemory> RegcmdStream<'t, M> {
    /// The device address, which is also the physical one.
    pub fn base(&self) -> u32 {
        self.base
    }

    pub fn entries(&self) -> u32 {
        self.entries
    }

    /// Bytes.
    pub fn len(&self) -> u32 {
        self.entries * COMMAND_LEN
    }

    /// The page table that the stream runs under.
    pub fn tables(&self) -> &'t SealedTables<M> {
        self.tables
    }

    /// All that the device can reach while it runs the stream, if the table came from an
    /// [`crate::ArenaPlan`].
    pub(crate) fn task(&self) -> Option<&TaskMappings> {
        self.tables.task()
    }

    pub(crate) fn facts(&self) -> &HardwareFacts {
        &self.facts
    }

    /// Checks the first `entries` commands in `memory`, such as a stream compiled earlier.
    pub fn check(
        memory: &impl DmaMemory,
        entries: u32,
        gate: &ProvisionalGate,
        tables: &'t SealedTables<M>,
    ) -> Result<Self, NpuError> {
        let facts = gate.facts()?;
        if entries > memory.len() / COMMAND_LEN {
            return Err(NpuError::StreamFull);
        }
        for offset in (0..entries * COMMAND_LEN).step_by(COMMAND_LEN as usize) {
            let word = u64::from(memory.read32(offset + 4)) << 32 | u64::from(memory.read32(offset));
            check_command(facts, (word >> 48) as u16, word as u16, (word >> 16) as u32)?;
        }
        Self::contained(memory.base(), entries, facts, tables)
    }

    /// For `entries` checked commands that fit in the memory at `base`.
    fn contained(
        base: u64,
        entries: u32,
        facts: &HardwareFacts,
        tables: &'t SealedTables<M>,
    ) -> Result<Self, NpuError> {
        if entries == 0 {
            return Err(NpuError::EmptyStream);
        }
        if base % u64::from(REGCMD_ALIGN) != 0 {
            return Err(NpuError::Misaligned(base));
        }
        let start = u32::try_from(base).map_err(|_| NpuError::AddressRange(base))?;
        let end = start.checked_add(entries * COMMAND_LEN).ok_or(NpuError::AddressRange(base))?;
        let first = start & !PAGE_MASK;
        for page in (first..end).step_by(PAGE_SIZE as usize) {
            if tables.translate(page) != Some((page.into(), Access::ReadOnly)) {
                return Err(NpuError::UncontainedStream(page));
            }
        }
        // Every page up to here is below the end of the DRAM, so this does not overflow.
        if let Some(alias) = tables.writable_alias(first.into(), end.next_multiple_of(PAGE_SIZE).into()) {
            return Err(NpuError::WritableStream(alias));
        }
        Ok(Self { base: start, entries, tables, facts: *facts })
    }
}

fn check_command(facts: &HardwareFacts, target: u16, offset: u16, value: u32) -> Result<(), NpuError> {
    let block = Block::of(offset).ok_or(NpuError::ReservedOffset(offset))?;
    if facts.selectors[block as usize] != target {
        return Err(NpuError::WrongTarget { offset, target });
    }
    // A trailer that ends the last task may clear the next stream's address and length, not set them.
    if matches!(offset, PC_BASE_OFFSET | PC_AMOUNTS_OFFSET) && value != 0 {
        return Err(NpuError::ChainedStream(value));
    }
    Ok(())
}

/// Builds a stream at the start of the memory that the device will read it from.
pub struct RegcmdWriter<'a, M: DmaMemory> {
    out: &'a mut M,
    entries: u32,
    facts: HardwareFacts,
}

impl<'a, M: DmaMemory> RegcmdWriter<'a, M> {
    /// Refused while the gate is locked.
    pub fn new(out: &'a mut M, gate: &ProvisionalGate) -> Result<Self, NpuError> {
        Ok(Self { out, entries: 0, facts: *gate.facts()? })
    }

    /// Adds a write of `value` to the register at `offset`, whose block the caller names by `target`.
    pub fn push(&mut self, target: u16, offset: u16, value: u32) -> Result<(), NpuError> {
        check_command(&self.facts, target, offset, value)?;
        if self.entries == self.out.len() / COMMAND_LEN {
            return Err(NpuError::StreamFull);
        }
        let (at, word) = (self.entries * COMMAND_LEN, pack(target, offset, value));
        self.out.write32(at, word as u32);
        self.out.write32(at + 4, (word >> 32) as u32);
        self.entries += 1;
        Ok(())
    }

    /// `tables` is the page table that the stream will run under.
    pub fn finish<T: DmaMemory>(self, tables: &SealedTables<T>) -> Result<RegcmdStream<'_, T>, NpuError> {
        RegcmdStream::contained(self.out.base(), self.entries, &self.facts, tables)
    }
}
