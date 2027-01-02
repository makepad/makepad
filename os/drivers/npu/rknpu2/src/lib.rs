//! The RK3566's neural accelerator: probe, reset, contained DMA and a reflex task scheduler.
//!
//! Written from the specification `docs/hw-specs/rk3566-rknpu2.md`. Its open questions are limits of
//! this driver, not guesses in it:
//!
//! - The block selectors of a register command, the PC's interrupt bits and its task control are
//!   unknown. A caller who has confirmed them on hardware passes them as [`HardwareFacts`]. Without
//!   them no command stream can be built and no task started.
//! - The layouts inside the CNA, CORE, DPU and PPU blocks are unknown, so this crate has no model
//!   compiler. It checks where a command writes, not what.
//! - Where the clock gates and the bus idle bit are is provisional. A caller who has confirmed them
//!   passes them as [`ClockBusFacts`]. Without them the driver never touches the NPU. It refuses to go
//!   on if a clock is stopped or the bus idle, and never writes those registers.
//! - The core clock and `vdd_npu` are the caller's to measure. The driver changes neither.
//!
//! Page tables are [`SealedTables`] before the device or a stream's check sees them. A stream and the
//! [`Npu`] borrow theirs, so its memory cannot go to another use while either of them is there.
//!
//! The order of use: [`Npu::identify`] (Gate 0, reads only), [`Npu::cold_reset`] and
//! [`Npu::contain`] (Gate 1), then [`ReflexEngine::poll`] from a thread below the servo loop's
//! priority and [`IrqMailbox::on_irq`] from the handler of [`regs::INTID`].
#![no_std]
#![forbid(unsafe_code)]

#[cfg(test)]
extern crate std;

mod iommu;
mod probe;
mod reflex;
mod regcmd;
pub mod regs;
#[cfg(test)]
mod tests;

pub use iommu::{Access, MmuFault, PageTables, SealedTables, PA_LIMIT, PAGE_SIZE};
pub use probe::{
    BusGate, ClockBusFacts, CruSnapshot, Gate0Report, Npu, NpuIdentity, Phase, PmuSnapshot, RecoveryReport,
    NPU_CLOCKS, RECOVERY_WORST_US, SWITCH_WORST_US,
};
pub use reflex::{
    padded_tensor_bytes, ArenaPlan, ChannelAtom, DmaSpan, FailureCause, IrqMailbox, IrqOutcome, Output,
    ReflexEngine, ReflexJobDesc, ReflexStats, Step, TaskMappings, Workload, WorkloadSpec, ARENA_ALIGN, ARENA_MAX,
    HARD_TIMEOUT_US, SLOTS, THERMAL_DWELL_US, THERMAL_LIMIT_MC, THERMAL_RESUME_MC, WORKLOADS,
};
pub use regcmd::{Block, HardwareFacts, ProvisionalGate, RegcmdStream, RegcmdWriter, REGCMD_ALIGN};

/// Ticks of the 24 MHz system counter in a microsecond.
pub const TICKS_PER_US: u64 = 24;

/// 32-bit register access at physical addresses, and the platform's delay, barriers and clock.
pub trait NpuIo {
    fn read32(&mut self, address: u32) -> u32;
    fn write32(&mut self, address: u32, value: u32);
    fn delay_us(&mut self, us: u32);
    /// Completes all earlier memory writes before any later register write (`dsb sy`).
    fn dma_publish(&mut self);
    /// Orders later reads of DMA memory after the completion that was just seen (`dsb osh`).
    fn dma_consume(&mut self);
    /// Turns [`regs::INTID`] off or on at the interrupt controller. Once it is off, no handler of it
    /// runs any more, on any core.
    fn set_irq_enabled(&mut self, on: bool);
    /// The system counter, which never goes back.
    fn ticks(&mut self) -> u64;
}

/// Physically contiguous memory that the device reads: mapped Normal Non-Cacheable, or cleaned by
/// the implementation on every write. While a value exists, no other one has any of its memory.
pub trait DmaMemory {
    fn base(&self) -> u64;
    /// Bytes.
    fn len(&self) -> u32;
    fn read32(&self, offset: u32) -> u32;
    fn write32(&mut self, offset: u32, value: u32);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NpuError {
    UnsafeClock { core_hz: u32, vdd_uv: u32 },
    /// The core runs from its ring oscillator, so nobody knows its rate. Holds the clock selection.
    UnknownClockSource(u32),
    /// PD_NPU is off or its bus is idled. An access to the NPU could hang the bus.
    PowerDomainOff,
    /// A bus clock is stopped. Holds the gate register.
    ClockGated(u32),
    /// The core or its bus interface is held in reset. Holds the reset register.
    InReset(u32),
    /// The version register reads as if nothing answers. Holds its value.
    NoDevice(u32),
    /// The identity changed across a reset.
    IdentityChanged { expected: NpuIdentity, found: NpuIdentity },
    WrongPhase(Phase),
    /// The IOMMU did not reach a state in time. Holds its status.
    MmuTimeout(u32),
    /// The caller's [`Deadline`] does not leave time for the next step.
    OutOfTime,
    /// The table address does not read back. Holds what did.
    MmuTable(u32),
    /// An address or a length is not on the boundary it needs.
    Misaligned(u64),
    /// Outside the board's DRAM or the 32-bit device address space.
    AddressRange(u64),
    /// The range, or a guard page beside it, is already mapped. Holds the device address.
    GuardViolation(u32),
    NotMapped(u32),
    /// The table memory has no room for another second-level table.
    OutOfTables,
    /// The arena needs this many bytes, more than the reservation.
    ArenaTooLarge(u64),
    /// A hardware encoding that has not been confirmed is needed.
    Unverified,
    /// The confirmed encodings contradict each other.
    BadFacts,
    /// A command's register is reserved, unknown or not for command streams.
    ReservedOffset(u16),
    /// A command's target is not the block that its register belongs to.
    WrongTarget { offset: u16, target: u16 },
    /// A command would make the PC go on with another stream, which nobody checked. Holds the value.
    ChainedStream(u32),
    /// A part of the stream is not in memory that the device can only read. Holds its device address.
    UncontainedStream(u32),
    /// The device could write to the stream through another mapping. Holds that device address.
    WritableStream(u32),
    /// The stream was checked for another task or arena, or with other encodings.
    ForeignStream,
    EmptyStream,
    /// The stream does not fit in its memory.
    StreamFull,
}

/// When the caller needs the core back, on the clock of [`NpuIo::ticks`]. It counts all time that
/// passes, the register accesses included. One access that has begun cannot be cut short.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Deadline(u64);

impl Deadline {
    pub const NONE: Self = Self(u64::MAX);

    pub fn after(io: &mut impl NpuIo, us: u32) -> Self {
        Self(io.ticks().saturating_add(u64::from(us) * TICKS_PER_US))
    }

    /// Whether `us` more fit.
    fn allow(self, io: &mut impl NpuIo, us: u32) -> Result<(), NpuError> {
        self.check_at(io.ticks().saturating_add(u64::from(us) * TICKS_PER_US))
    }

    /// Whether `ticks` is not after it.
    fn check_at(self, ticks: u64) -> Result<(), NpuError> {
        if ticks <= self.0 { Ok(()) } else { Err(NpuError::OutOfTime) }
    }
}

fn poll(io: &mut impl NpuIo, address: u32, mask: u32, value: u32, deadline: Deadline) -> Result<u32, NpuError> {
    let mut found = io.read32(address);
    for _ in 0..STATE_POLLS {
        if found & mask == value {
            return Ok(found);
        }
        deadline.allow(io, STATE_POLL_US)?;
        io.delay_us(STATE_POLL_US);
        found = io.read32(address);
    }
    if found & mask == value {
        Ok(found)
    } else {
        Err(NpuError::MmuTimeout(found))
    }
}

/// Polls of a hardware state: 1 ms in all.
const STATE_POLLS: u32 = 100;
const STATE_POLL_US: u32 = 10;
const RESET_US: u32 = 10;
