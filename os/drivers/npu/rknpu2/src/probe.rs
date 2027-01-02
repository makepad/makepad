//! The NPU's life cycle: a read-only probe, the reset, containment, task start and recovery.

use crate::{
    iommu::{Iommu, SealedTables},
    regcmd::{HardwareFacts, ProvisionalGate, RegcmdStream},
    regs::*,
    Deadline, DmaMemory, NpuError, NpuIo, RESET_US, STATE_POLLS, STATE_POLL_US,
};

/// The clocks with a gate that the NPU needs: the core's source and its alternative, the three bus
/// clocks before the domain, the three of the bus interface, and the core's AXI and AHB.
pub const NPU_CLOCKS: u32 = 9;

/// Where the gates of [`NPU_CLOCKS`] and the bus idle bit are, as someone observed them on this silicon.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClockBusFacts {
    /// The gate bits of all those clocks in CRU_CLKGATE_CON03 and CON04.
    pub clock_gates: [u32; 2],
    /// PD_NPU's bit in the bus idle request, acknowledge and state registers.
    pub bus_idle: u32,
}

/// Stands between the NPU's registers and a bus that may hang: locked until the readback on the
/// stock system has settled [`ClockBusFacts`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BusGate(Option<ClockBusFacts>);

impl BusGate {
    pub const LOCKED: Self = Self(None);

    /// Opens the gate. Only for bits seen to change on the hardware, never for an assumption.
    pub fn confirmed_on_hardware(facts: ClockBusFacts) -> Result<Self, NpuError> {
        let [con03, con04] = facts.clock_gates;
        // The upper halves are write masks, so no gate is there.
        let real = (con03 | con04 | facts.bus_idle) >> 16 == 0;
        // The clocks' gates are spread over both registers, so an empty mask has left some out.
        let complete = con03 != 0 && con04 != 0 && con03.count_ones() + con04.count_ones() >= NPU_CLOCKS;
        if real && complete && facts.bus_idle.is_power_of_two() {
            Ok(Self(Some(facts)))
        } else {
            Err(NpuError::BadFacts)
        }
    }

    pub(crate) fn facts(&self) -> Result<&ClockBusFacts, NpuError> {
        self.0.as_ref().ok_or(NpuError::Unverified)
    }

    /// Refuses to go on while an access to the NPU could hang the bus. Reads the PMU and the CRU only.
    fn check(&self, io: &mut impl NpuIo) -> Result<(PmuSnapshot, CruSnapshot), NpuError> {
        let facts = self.facts()?;
        let pmu = PmuSnapshot::read(io);
        pmu.check(facts)?;
        let cru = CruSnapshot::read(io);
        cru.check(facts)?;
        Ok((pmu, cru))
    }
}

/// The power management unit's registers that concern the NPU, read once.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PmuSnapshot {
    pub idle_request: u32,
    pub idle_ack: u32,
    pub idle_state: u32,
    pub power_state: u32,
    pub power_gate: u32,
}

impl PmuSnapshot {
    pub fn read(io: &mut impl NpuIo) -> Self {
        Self {
            idle_request: io.read32(PMU_BUS_IDLE_REQUEST),
            idle_ack: io.read32(PMU_BUS_IDLE_ACK),
            idle_state: io.read32(PMU_BUS_IDLE_STATE),
            power_state: io.read32(PMU_PWR_DOMAIN_STATUS),
            power_gate: io.read32(PMU_PWR_GATE),
        }
    }

    pub fn check(&self, facts: &ClockBusFacts) -> Result<(), NpuError> {
        let off = (self.power_state | self.power_gate) & PD_NPU;
        let idle = (self.idle_request | self.idle_ack | self.idle_state) & facts.bus_idle;
        if off | idle == 0 { Ok(()) } else { Err(NpuError::PowerDomainOff) }
    }
}

/// The clock controller's registers that concern the NPU, read once.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CruSnapshot {
    pub clock_select: [u32; 2],
    /// CON03 and CON04.
    pub clock_gates: [u32; 2],
    pub resets: u32,
}

impl CruSnapshot {
    pub fn read(io: &mut impl NpuIo) -> Self {
        Self {
            clock_select: [io.read32(CRU_CLKSEL_CON07), io.read32(CRU_CLKSEL_CON08)],
            clock_gates: [io.read32(CRU_CLKGATE_CON03), io.read32(CRU_CLKGATE_CON04)],
            resets: io.read32(CRU_SOFTRST_CON02),
        }
    }

    /// Whether the NPU's registers answer, and its clock is one that a divider bounds.
    pub fn check(&self, facts: &ClockBusFacts) -> Result<(), NpuError> {
        for (gates, needed) in self.clock_gates.into_iter().zip(facts.clock_gates) {
            if gates & needed != 0 {
                return Err(NpuError::ClockGated(gates));
            }
        }
        if self.resets & (RESET_CORE | RESET_BIU) != 0 {
            return Err(NpuError::InReset(self.resets));
        }
        if self.clock_select[0] & CLKSEL_PVTPLL != 0 {
            return Err(NpuError::UnknownClockSource(self.clock_select[0]));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NpuIdentity {
    pub version: u32,
    pub version_num: u32,
}

impl NpuIdentity {
    fn read(io: &mut impl NpuIo) -> Result<Self, NpuError> {
        let [version, version_num] = [io.read32(PC_VERSION), io.read32(PC_VERSION_NUM)];
        match [version, version_num].into_iter().find(|word| matches!(*word, 0 | u32::MAX)) {
            Some(word) => Err(NpuError::NoDevice(word)),
            None => Ok(Self { version, version_num }),
        }
    }
}

/// What Gate 0 records. Nothing was written to get it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gate0Report {
    pub pmu: PmuSnapshot,
    pub cru: CruSnapshot,
    pub identity: NpuIdentity,
    pub mmu_status: u32,
}

/// What a recovery saw. After it, no access of the failed task is outstanding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecoveryReport {
    /// The IOMMU's status right after the reset, before it was set up again.
    pub mmu_status_after_reset: u32,
}

impl RecoveryReport {
    /// Whether the reset leaves paging on: an open question of the specification.
    pub fn paging_survived(self) -> bool {
        self.mmu_status_after_reset & STATUS_PAGING != 0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Unknown,
    /// It is powered and answers, in whatever state the loader left it.
    Identified,
    /// The core was reset and is idle. Nothing may be started: its DMA is not contained.
    Reset,
    /// Paging is on with our table, and no task runs.
    Contained,
    Running,
    /// A task failed and the recovery has not succeeded. Its buffers still belong to the hardware.
    Quarantined,
}

/// The longest that [`Npu::start`] waits for the IOMMU when it changes the page table, if its
/// [`Deadline`] is not earlier. No task runs then, so the IOMMU has no access to wait for.
pub const SWITCH_WORST_US: u32 = 200;
/// The longest that [`Npu::recover`] waits: four times for the IOMMU and once for the reset. The time
/// of its register accesses comes on top, which is why it also takes a [`Deadline`].
pub const RECOVERY_WORST_US: u32 = 4 * STATE_POLLS * STATE_POLL_US + 2 * RESET_US;
// A quarter of the 50 Hz servo period.
const _: () = assert!(RECOVERY_WORST_US <= 5_000);

/// It borrows every page table that the device pages with, from the start through the recovery:
///
/// ```compile_fail,E0505
/// # use rk3566_rknpu2::*;
/// fn outlived<M: DmaMemory>(io: &mut impl NpuIo, bus: BusGate, tables: SealedTables<M>) {
///     let mut npu = Npu::new(bus, ProvisionalGate::LOCKED);
///     npu.contain(io, &tables).unwrap();
///     drop(tables);
///     npu.recover(io, Deadline::NONE).unwrap();
/// }
/// ```
///
/// To drop it does not stop the device. So keep it for as long as the device has power, or turn that
/// off first.
pub struct Npu<'t, M: DmaMemory> {
    phase: Phase,
    identity: Option<NpuIdentity>,
    /// What the device pages with, or may if the last change of it failed. None before containment.
    pub(crate) tables: Option<&'t SealedTables<M>>,
    bus: BusGate,
    gate: ProvisionalGate,
}

impl<M: DmaMemory> Default for Npu<'_, M> {
    fn default() -> Self {
        Self::new(BusGate::LOCKED, ProvisionalGate::LOCKED)
    }
}

impl<'t, M: DmaMemory> Npu<'t, M> {
    pub const fn new(bus: BusGate, gate: ProvisionalGate) -> Self {
        Self { phase: Phase::Unknown, identity: None, tables: None, bus, gate }
    }

    pub fn phase(&self) -> Phase {
        self.phase
    }

    pub fn gate(&self) -> &ProvisionalGate {
        &self.gate
    }

    pub(crate) fn iommu(&self) -> Result<Iommu, NpuError> {
        Iommu::new(&self.bus)
    }

    /// Gate 0: checks the clock, power, clock gates and resets, and only then reads the NPU itself.
    /// Writes nothing.
    pub fn identify(&mut self, io: &mut impl NpuIo, point: OperatingPoint) -> Result<Gate0Report, NpuError> {
        if !matches!(self.phase, Phase::Unknown | Phase::Identified | Phase::Reset) {
            return Err(NpuError::WrongPhase(self.phase));
        }
        self.phase = Phase::Unknown;
        point.check()?;
        let (pmu, cru) = self.bus.check(io)?;
        let identity = NpuIdentity::read(io)?;
        let mmu_status = io.read32(MMU_STATUS);
        self.identity = Some(identity);
        self.phase = Phase::Identified;
        Ok(Gate0Report { pmu, cru, identity, mmu_status })
    }

    /// Gate 1: resets the core and checks that the same device answers. Returns the IOMMU's status
    /// after the reset. Can be repeated.
    pub fn cold_reset(&mut self, io: &mut impl NpuIo) -> Result<u32, NpuError> {
        if !matches!(self.phase, Phase::Identified | Phase::Reset) {
            return Err(NpuError::WrongPhase(self.phase));
        }
        self.phase = Phase::Identified;
        self.bus.check(io)?;
        io.set_irq_enabled(false);
        // A loader may have left paging on. Then the reset must not cut into an access.
        if io.read32(MMU_STATUS) & STATUS_PAGING != 0 {
            self.iommu()?.stall(io, Deadline::NONE)?;
        }
        pulse_reset(io);
        self.check_identity(io)?;
        self.phase = Phase::Reset;
        Ok(io.read32(MMU_STATUS))
    }

    /// Turns on paging with `tables`. Only then can a task start.
    /// The interrupt stays off while the gate is locked: nobody could tell what it means.
    pub fn contain(&mut self, io: &mut impl NpuIo, tables: &'t SealedTables<M>) -> Result<(), NpuError> {
        self.expect(Phase::Reset)?;
        self.bus.check(io)?;
        self.tables = Some(tables);
        self.iommu()?.enable(io, tables.directory(), Deadline::NONE)?;
        self.phase = Phase::Contained;
        self.open_interrupts(io, Deadline::NONE)
    }

    /// Whether [`Self::start`] would take the stream now. Touches no register.
    pub(crate) fn accepts(&self, stream: &RegcmdStream<'t, M>) -> Result<&HardwareFacts, NpuError> {
        self.expect(Phase::Contained)?;
        let facts = self.gate.facts()?;
        if stream.facts() == facts { Ok(facts) } else { Err(NpuError::ForeignStream) }
    }

    /// Starts a checked stream, under the page table it was checked for, and returns the
    /// [`NpuIo::ticks`] at which it did. The caller has written the input. Nothing starts after
    /// `deadline`. If only the time ran out, the NPU stays contained and the call can be repeated. If
    /// the page table could not be changed, the NPU is quarantined with its interrupt off.
    pub fn start(
        &mut self,
        io: &mut impl NpuIo,
        stream: &RegcmdStream<'t, M>,
        deadline: Deadline,
    ) -> Result<u64, NpuError> {
        let facts = *self.accepts(stream)?;
        io.set_irq_enabled(false);
        let started = self.program(io, stream, &facts, deadline);
        if self.phase != Phase::Quarantined {
            io.set_irq_enabled(true);
        }
        started
    }

    fn program(
        &mut self,
        io: &mut impl NpuIo,
        stream: &RegcmdStream<'t, M>,
        facts: &HardwareFacts,
        deadline: Deadline,
    ) -> Result<u64, NpuError> {
        deadline.allow(io, 0)?;
        let directory = stream.tables().directory();
        if self.tables.map(SealedTables::directory) != Some(directory) {
            let iommu = self.iommu()?;
            self.phase = Phase::Quarantined;
            self.tables = Some(stream.tables());
            let switched_by = deadline.min(Deadline::after(io, SWITCH_WORST_US));
            iommu.switch(io, directory, switched_by)?;
            self.phase = Phase::Contained;
            deadline.allow(io, 0)?;
        }
        clear_pc_interrupts(io);
        for (address, value) in [
            (PC_BASE_ADDRESS, stream.base()),
            (PC_REGISTER_AMOUNTS, stream.entries() - u32::from(facts.count_less_one)),
            (PC_TASK_CON, facts.task_con),
        ] {
            deadline.allow(io, 0)?;
            io.write32(address, value);
        }
        io.dma_publish();
        // One look for both: no start is after the deadline. It comes before the doorbell, so that a
        // task's time is never understated.
        let started = io.ticks();
        deadline.check_at(started)?;
        self.phase = Phase::Running;
        io.write32(PC_OPERATION_ENABLE, OPERATION_START);
        Ok(started)
    }

    /// The running task has finished without an error.
    pub(crate) fn finish(&mut self) {
        debug_assert_eq!(self.phase, Phase::Running);
        self.phase = Phase::Contained;
    }

    /// Resets the NPU after a fault, an error or a timeout and contains it again. Begins no step that
    /// `deadline` has no time for, and does not succeed after it. After an error the NPU stays
    /// quarantined with its interrupt off, and the call can be repeated.
    pub fn recover(&mut self, io: &mut impl NpuIo, deadline: Deadline) -> Result<RecoveryReport, NpuError> {
        if !matches!(self.phase, Phase::Contained | Phase::Running | Phase::Quarantined) {
            return Err(NpuError::WrongPhase(self.phase));
        }
        // All three phases come after the containment, which set the table.
        let tables = self.tables.ok_or(NpuError::WrongPhase(self.phase))?;
        let iommu = self.iommu()?;
        self.phase = Phase::Quarantined;
        // At the controller too: a handler must not read a register while the core is in reset.
        io.set_irq_enabled(false);
        deadline.allow(io, 0)?;
        self.bus.check(io)?;
        deadline.allow(io, 0)?;
        if let Ok(facts) = self.gate.facts() {
            io.write32(PC_INTERRUPT_MASK, facts.irq_mask_closed);
        }
        io.write32(MMU_INT_MASK, 0);
        // Without the stall there is no reset: it could cut into an access that is on the bus.
        iommu.stall(io, deadline)?;
        // The pulse is never cut short, or the core would stay in reset.
        deadline.allow(io, 2 * RESET_US)?;
        pulse_reset(io);
        deadline.allow(io, 0)?;
        self.check_identity(io)?;
        let mmu_status_after_reset = io.read32(MMU_STATUS);
        deadline.allow(io, 0)?;
        // Sets the table and paging again in any case, before the stall ends.
        iommu.enable(io, tables.directory(), deadline)?;
        self.open_interrupts(io, deadline)?;
        self.phase = Phase::Contained;
        Ok(RecoveryReport { mmu_status_after_reset })
    }

    /// Lets interrupts through, if their encoding is confirmed. After `deadline` they stay off at the
    /// controller.
    fn open_interrupts(&self, io: &mut impl NpuIo, deadline: Deadline) -> Result<(), NpuError> {
        deadline.allow(io, 0)?;
        if let Ok(facts) = self.gate.facts() {
            clear_pc_interrupts(io);
            deadline.allow(io, 0)?;
            io.write32(PC_INTERRUPT_MASK, facts.irq_mask_open);
            deadline.allow(io, 0)?;
            io.set_irq_enabled(true);
            // A pending interrupt may have run its handler right there.
            if let Err(late) = deadline.allow(io, 0) {
                io.set_irq_enabled(false);
                return Err(late);
            }
        }
        Ok(())
    }

    fn check_identity(&self, io: &mut impl NpuIo) -> Result<(), NpuError> {
        let found = NpuIdentity::read(io)?;
        match self.identity {
            Some(expected) if expected != found => Err(NpuError::IdentityChanged { expected, found }),
            _ => Ok(()),
        }
    }

    fn expect(&self, phase: Phase) -> Result<(), NpuError> {
        if self.phase == phase { Ok(()) } else { Err(NpuError::WrongPhase(self.phase)) }
    }
}

/// Resets the core and its register interface. The bus interface's resets stay as they are.
fn pulse_reset(io: &mut impl NpuIo) {
    io.write32(CRU_SOFTRST_CON02, hiword(RESET_CORE, RESET_CORE));
    io.delay_us(RESET_US);
    io.write32(CRU_SOFTRST_CON02, hiword(RESET_CORE, 0));
    io.delay_us(RESET_US);
}

fn clear_pc_interrupts(io: &mut impl NpuIo) {
    let raw = io.read32(PC_INTERRUPT_RAW_STATUS);
    if raw != 0 {
        io.write32(PC_INTERRUPT_CLEAR, raw);
    }
}
