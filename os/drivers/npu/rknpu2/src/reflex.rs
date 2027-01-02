//! Three perception reflexes that share the NPU: their memory, their schedule and the interrupt.
//!
//! One thread owns the [`ReflexEngine`]. A call returns after a few register accesses, with two
//! exceptions that run only when the caller says the servo loop leaves the time: a start may wait
//! [`SWITCH_WORST_US`] for the IOMMU, and a recovery [`RECOVERY_WORST_US`]. The interrupt handler
//! shares only [`IrqMailbox`] with it, which has no lock.
//!
//! Every task has a page table of its own, with its workload's weights and activations and its own
//! slot's stream, input and output. The device cannot reach any other task's memory, nor an output
//! that the CPU is reading.
//!
//! A task of the NPU cannot be interrupted, so urgent work goes first when the running task ends. The
//! budgets together fit in the shortest period, so that wait never costs a deadline.

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering::*};

use crate::{
    iommu::{Access, Iommu, MmuFault, PageTables, SealedTables, PAGE_SIZE, PA_LIMIT},
    probe::{BusGate, Npu, Phase, RecoveryReport, RECOVERY_WORST_US, SWITCH_WORST_US},
    regcmd::RegcmdStream,
    regs::*,
    Deadline, DmaMemory, NpuError, NpuIo, TICKS_PER_US,
};

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Workload {
    FacePersonGaze,
    BallMotionReflex,
    TinyVadKws,
}

impl Workload {
    pub const COUNT: usize = 3;
    pub const ALL: [Self; Self::COUNT] = [Self::FacePersonGaze, Self::BallMotionReflex, Self::TinyVadKws];

    pub const fn spec(self) -> &'static WorkloadSpec {
        &WORKLOADS[self as usize]
    }
}

/// What a workload may use. The memory sizes are reservations, not measurements of a model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WorkloadSpec {
    /// Channels, height and width of the INT8 input.
    pub input: [u32; 3],
    /// The period when cool, and after each thermal step.
    pub periods_us: [u32; THERMAL_LEVELS],
    /// The period on request, only when cool.
    pub burst_period_us: u32,
    /// The longest the NPU should take.
    pub budget_us: u32,
    /// Breaks a tie of deadlines: the higher goes first.
    pub priority: u8,
    pub weights_len: u32,
    /// Each of the two activation buffers that a model's layers alternate between.
    pub activation_len: u32,
    pub regcmd_len: u32,
    pub output_len: u32,
}

const KIB: u32 = 1024;
const THERMAL_LEVELS: usize = 3;

/// In the order of [`Workload`].
pub const WORKLOADS: [WorkloadSpec; Workload::COUNT] = [
    WorkloadSpec {
        input: [3, 240, 320],
        periods_us: [33_333, 66_667, 133_333],
        burst_period_us: 33_333,
        budget_us: 6_000,
        priority: 0,
        weights_len: 1536 * KIB,
        activation_len: 2048 * KIB,
        regcmd_len: 64 * KIB,
        output_len: 64 * KIB,
    },
    WorkloadSpec {
        input: [3, 120, 160],
        periods_us: [33_333, 66_667, 133_333],
        burst_period_us: 16_667,
        budget_us: 1_500,
        priority: 2,
        weights_len: 256 * KIB,
        activation_len: 512 * KIB,
        regcmd_len: 32 * KIB,
        output_len: 8 * KIB,
    },
    WorkloadSpec {
        input: [1, 49, 40],
        // 25 Hz is the slowest that still hears speech.
        periods_us: [20_000, 40_000, 40_000],
        burst_period_us: 20_000,
        budget_us: 300,
        priority: 1,
        weights_len: 120 * KIB,
        activation_len: 64 * KIB,
        regcmd_len: 16 * KIB,
        output_len: 4 * KIB,
    },
];

// One run of everything fits in the shortest period, so any order meets every deadline.
const _: () = {
    let (mut total, mut shortest, mut i) = (0, u32::MAX, 0);
    while i < Workload::COUNT {
        total += WORKLOADS[i].budget_us;
        if WORKLOADS[i].burst_period_us < shortest {
            shortest = WORKLOADS[i].burst_period_us;
        }
        i += 1;
    }
    assert!(total <= shortest);
};

/// The whole reservation, page tables and guard pages included.
pub const ARENA_MAX: u32 = 16 * KIB * KIB;
/// Every tensor starts on this boundary at least.
pub const ARENA_ALIGN: u32 = 64;
/// Inputs, outputs and streams exist twice: the CPU has one while the NPU has the other.
pub const SLOTS: usize = 2;

/// A directory and tables for the five 4 MiB ranges that the arena can touch.
const TABLES_LEN: u32 = 6 * PAGE_SIZE;

/// INT8 channels that the hardware stores side by side. Which one the RK3566 uses is not known yet;
/// memory planned for 32 also holds 16.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ChannelAtom {
    C16,
    #[default]
    C32,
}

/// The size of an INT8 tensor with its channels padded to whole atoms, if it fits in 32 bits.
pub const fn padded_tensor_bytes([channels, height, width]: [u32; 3], atom: ChannelAtom) -> Option<u32> {
    let atom = match atom {
        ChannelAtom::C16 => 16,
        ChannelAtom::C32 => 32,
    };
    let Some(channels) = channels.checked_next_multiple_of(atom) else { return None };
    let Some(plane) = height.checked_mul(width) else { return None };
    let Some(bytes) = channels.checked_mul(plane) else { return None };
    bytes.checked_next_multiple_of(ARENA_ALIGN)
}

/// A physical range. The device sees it at the same address.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DmaSpan {
    pub start: u32,
    pub len: u32,
}

impl DmaSpan {
    pub fn end(self) -> u32 {
        self.start + self.len
    }

    /// The pages that it takes.
    fn mapped_len(self) -> u32 {
        self.len.next_multiple_of(PAGE_SIZE)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WorkloadSpans {
    pub weights: DmaSpan,
    pub activations: [DmaSpan; 2],
    pub regcmd: [DmaSpan; SLOTS],
    pub input: [DmaSpan; SLOTS],
    pub output: [DmaSpan; SLOTS],
}

/// Every range that the device may reach during one task, and how.
pub type TaskMappings = [(DmaSpan, Access); 6];

/// Where everything lies in one contiguous reservation, with an unmapped page around each range. Only
/// [`Self::new`] makes one, so the ranges of two tasks never overlap by accident.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ArenaPlan {
    pub(crate) tables: [[DmaSpan; SLOTS]; Workload::COUNT],
    pub(crate) workloads: [WorkloadSpans; Workload::COUNT],
    pub(crate) len: u32,
}

impl ArenaPlan {
    pub fn new(base: u32, atom: ChannelAtom) -> Result<Self, NpuError> {
        if base % PAGE_SIZE != 0 {
            return Err(NpuError::Misaligned(base.into()));
        }
        if base == 0 || u64::from(base) + u64::from(ARENA_MAX) > PA_LIMIT {
            return Err(NpuError::AddressRange(base.into()));
        }
        let mut input_len = [0; Workload::COUNT];
        for (len, spec) in input_len.iter_mut().zip(&WORKLOADS) {
            *len = padded_tensor_bytes(spec.input, atom).ok_or(NpuError::ArenaTooLarge(u64::MAX))?;
        }
        let mut next = base;
        let mut take = |len: u32| {
            let span = DmaSpan { start: next, len };
            next += span.mapped_len() + PAGE_SIZE;
            span
        };
        let tables = Workload::ALL.map(|_| [take(TABLES_LEN), take(TABLES_LEN)]);
        let workloads = Workload::ALL.map(|workload| {
            let (spec, input_len) = (workload.spec(), input_len[workload as usize]);
            WorkloadSpans {
                weights: take(spec.weights_len),
                activations: [take(spec.activation_len), take(spec.activation_len)],
                regcmd: [take(spec.regcmd_len), take(spec.regcmd_len)],
                input: [take(input_len), take(input_len)],
                output: [take(spec.output_len), take(spec.output_len)],
            }
        });
        let len = next - base;
        if len > ARENA_MAX {
            return Err(NpuError::ArenaTooLarge(len.into()));
        }
        Ok(Self { tables, workloads, len })
    }

    /// Bytes from the base, the last guard page included.
    pub fn len(&self) -> u32 {
        self.len
    }

    /// The memory for a task's page table. Never mapped for the device.
    pub fn table_memory(&self, workload: Workload, slot: usize) -> DmaSpan {
        self.tables[workload as usize][slot]
    }

    /// Every range that the device may reach while it runs the workload with this slot, and how.
    pub fn mappings(&self, workload: Workload, slot: usize) -> TaskMappings {
        let w = &self.workloads[workload as usize];
        [
            (w.weights, Access::ReadOnly),
            (w.regcmd[slot], Access::ReadOnly),
            (w.input[slot], Access::ReadOnly),
            (w.activations[0], Access::ReadWrite),
            (w.activations[1], Access::ReadWrite),
            (w.output[slot], Access::ReadWrite),
        ]
    }

    /// The page table of that workload and slot, with [`Self::mappings`] and nothing else. `memory` is
    /// the one at [`Self::table_memory`]. The engine takes only streams that were checked against it.
    pub fn seal<M: DmaMemory>(&self, workload: Workload, slot: usize, memory: M) -> Result<SealedTables<M>, NpuError> {
        let mut tables = PageTables::new(memory)?;
        let mappings = self.mappings(workload, slot);
        for (span, access) in mappings {
            tables.map(span.start, span.start.into(), span.mapped_len(), access)?;
        }
        Ok(tables.seal_for(mappings))
    }
}

/// One task for the hardware: a workload with one of its two slots.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReflexJobDesc {
    /// The directory of its page table.
    pub directory: u32,
    pub regcmd_iova: u32,
    pub input_iova: u32,
    pub input_len: u32,
    pub output_iova: u32,
    pub output_len: u32,
    pub budget_us: u32,
    pub workload: Workload,
    pub slot: u8,
    pub priority: u8,
    pub reserved: u8,
}

const _: () = assert!(size_of::<ReflexJobDesc>() == 32 && !core::mem::needs_drop::<ReflexJobDesc>());

/// How the interrupt handler hands its findings to the engine's thread.
///
/// Each record carries the number of the task it belongs to, and is written once per task before that
/// number is published. So a late record of an earlier task is never taken for the current one.
pub struct IrqMailbox {
    task: AtomicU32,
    fault_task: AtomicU32,
    fault_iova: AtomicU32,
    fault_status: AtomicU32,
    fault_interrupts: AtomicU32,
    done_task: AtomicU32,
    done_status: AtomicU32,
    done_task_status: AtomicU32,
    done_ticks: AtomicU64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IrqOutcome {
    NotOurs,
    /// The IOMMU stopped an access. The engine's thread has to recover the NPU.
    Fault,
    /// The PC block reported. The engine's thread decides whether that is success.
    Done,
}

struct Completion {
    status: u32,
    task_status: u32,
    ticks: u64,
}

impl Default for IrqMailbox {
    fn default() -> Self {
        Self::new()
    }
}

impl IrqMailbox {
    pub const fn new() -> Self {
        Self {
            task: AtomicU32::new(1),
            fault_task: AtomicU32::new(0),
            fault_iova: AtomicU32::new(0),
            fault_status: AtomicU32::new(0),
            fault_interrupts: AtomicU32::new(0),
            done_task: AtomicU32::new(0),
            done_status: AtomicU32::new(0),
            done_task_status: AtomicU32::new(0),
            done_ticks: AtomicU64::new(0),
        }
    }

    /// The handler of the shared interrupt. It takes what both sources have pending. A fault goes
    /// before a completion, which is then dropped: a task whose access was stopped may still report
    /// that it is done. Without a confirmed `bus` it touches no register.
    pub fn on_irq(&self, io: &mut impl NpuIo, bus: &BusGate) -> Result<IrqOutcome, NpuError> {
        let iommu = Iommu::new(bus)?;
        let task = self.task.load(Acquire);
        let pending = io.read32(MMU_INT_STATUS);
        let fault = iommu.capture_fault(io, pending);
        if let Some(fault) = fault {
            if self.fault_task.load(Relaxed) != task {
                self.fault_iova.store(fault.iova, Relaxed);
                self.fault_status.store(fault.status, Relaxed);
                self.fault_interrupts.store(fault.interrupts, Relaxed);
                self.fault_task.store(task, Release);
            }
        }
        let status = io.read32(PC_INTERRUPT_STATUS);
        let ticks = io.ticks();
        let task_status = io.read32(PC_TASK_STATUS);
        if status != 0 {
            io.write32(PC_INTERRUPT_CLEAR, status);
        }
        if fault.is_some() {
            return Ok(IrqOutcome::Fault);
        }
        if status == 0 {
            return Ok(IrqOutcome::NotOurs);
        }
        if self.done_task.load(Relaxed) != task {
            self.done_status.store(status, Relaxed);
            self.done_task_status.store(task_status, Relaxed);
            self.done_ticks.store(ticks, Relaxed);
            self.done_task.store(task, Release);
        }
        Ok(IrqOutcome::Done)
    }

    /// Starts a new number, so that every record so far is out of date, and returns the old one.
    /// 0 marks an empty record.
    fn next_task(&self) -> u32 {
        let task = self.task.load(Relaxed);
        self.task.store(task.checked_add(1).unwrap_or(1), Release);
        task
    }

    fn done(&self) -> Option<Completion> {
        (self.done_task.load(Acquire) == self.task.load(Relaxed)).then(|| Completion {
            status: self.done_status.load(Relaxed),
            task_status: self.done_task_status.load(Relaxed),
            ticks: self.done_ticks.load(Relaxed),
        })
    }

    fn fault(&self, task: u32) -> Option<MmuFault> {
        (self.fault_task.load(Acquire) == task).then(|| {
            MmuFault::new(
                self.fault_iova.load(Relaxed),
                self.fault_status.load(Relaxed),
                self.fault_interrupts.load(Relaxed),
            )
        })
    }

    /// The fault of `task`, or one that no handler has seen yet. Only with the interrupt off: a
    /// handler could otherwise take a fault away between the two looks.
    fn take_fault(&self, io: &mut impl NpuIo, iommu: Iommu, task: u32) -> Option<MmuFault> {
        self.fault(task).or_else(|| {
            let pending = io.read32(MMU_INT_RAWSTAT) & MMU_INT_ALL;
            iommu.capture_fault(io, pending)
        })
    }
}

/// A task that takes longer than this has failed, also if it reports in the end.
pub const HARD_TIMEOUT_US: u32 = 20_000;
/// From this temperature on, the cadence goes down a step at a time.
pub const THERMAL_LIMIT_MC: i32 = 75_000;
/// Below this one it comes back.
pub const THERMAL_RESUME_MC: i32 = 70_000;
/// Between two steps, so that each can take effect.
pub const THERMAL_DWELL_US: u32 = 1_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailureCause {
    MmuFault(MmuFault),
    /// The PC reported something other than a finished task.
    TaskError { status: u32, task_status: u32 },
    Timeout,
    /// The IOMMU did not take the next task's page table. That task has not started.
    PageTable(NpuError),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// Nothing is due.
    Idle,
    /// The NPU is at work.
    Busy(Workload),
    Started(Workload),
    /// Its output is valid.
    Finished(Workload),
    /// It is due, but the servo loop needs the time that its start could take. Call again.
    StartDeferred(Workload),
    /// A task failed, but the servo loop needs the time that a recovery could take. Call again.
    RecoveryDeferred,
    Recovered { workload: Option<Workload>, cause: FailureCause, report: RecoveryReport },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReflexStats {
    pub runs: u32,
    pub failures: u32,
    /// Runs that took longer than the budget.
    pub overruns: u32,
    /// Whole periods without a run, for want of an input or of the NPU.
    pub skipped: u32,
    /// Latencies from start to interrupt, in [`TICKS_PER_US`].
    pub last_ticks: u64,
    pub max_ticks: u64,
    pub total_ticks: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Output {
    pub span: DmaSpan,
    /// When the task finished.
    pub ticks: u64,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Input {
    #[default]
    Empty,
    /// The CPU is writing it.
    Begun,
    Ready,
}

#[derive(Clone, Copy, Default)]
struct Lane {
    /// The slot of the next task. The other one holds the latest output, if there is one.
    slot: u8,
    input: Input,
    /// When its last task was due.
    released: Option<u64>,
    latest: Option<Output>,
    /// The slot whose output the CPU is reading.
    held: Option<u8>,
    stats: ReflexStats,
}

#[derive(Clone, Copy)]
struct Active {
    workload: Workload,
    /// When the doorbell was rung.
    started: u64,
}

/// Each stream that is installed brings its own page table along, borrowed for as long as the engine.
pub struct ReflexEngine<'t, M: DmaMemory> {
    plan: ArenaPlan,
    jobs: [[ReflexJobDesc; SLOTS]; Workload::COUNT],
    streams: [Option<[RegcmdStream<'t, M>; SLOTS]>; Workload::COUNT],
    lanes: [Lane; Workload::COUNT],
    active: Option<Active>,
    /// While this is set, the interrupt is off.
    failed: Option<(Option<Workload>, FailureCause)>,
    thermal_level: u8,
    thermal_changed: Option<u64>,
    ball_burst: bool,
}

impl<'t, M: DmaMemory> ReflexEngine<'t, M> {
    pub fn new(plan: &ArenaPlan) -> Self {
        let jobs = Workload::ALL.map(|workload| {
            let (spans, spec) = (&plan.workloads[workload as usize], workload.spec());
            [0u8, 1].map(|slot| {
                let index = usize::from(slot);
                ReflexJobDesc {
                    directory: plan.tables[workload as usize][index].start,
                    regcmd_iova: spans.regcmd[index].start,
                    input_iova: spans.input[index].start,
                    input_len: spans.input[index].len,
                    output_iova: spans.output[index].start,
                    output_len: spans.output[index].len,
                    budget_us: spec.budget_us,
                    workload,
                    slot,
                    priority: spec.priority,
                    reserved: 0,
                }
            })
        });
        Self {
            plan: *plan,
            jobs,
            streams: [None; Workload::COUNT],
            lanes: [Lane::default(); Workload::COUNT],
            active: None,
            failed: None,
            thermal_level: 0,
            thermal_changed: None,
            ball_burst: false,
        }
    }

    pub fn job(&self, workload: Workload, slot: usize) -> &ReflexJobDesc {
        &self.jobs[workload as usize][slot]
    }

    pub fn stats(&self, workload: Workload) -> &ReflexStats {
        &self.lanes[workload as usize].stats
    }

    /// Makes a workload runnable. Each stream lies in its slot's memory, from the start, and reads the
    /// input and writes the output of that slot. It was checked against the page table that this
    /// engine's plan sealed for the slot: another plan may use the same addresses for other tensors.
    /// Refused after a failure until the recovery.
    pub fn install(
        &mut self,
        workload: Workload,
        streams: [RegcmdStream<'t, M>; SLOTS],
    ) -> Result<(), NpuError> {
        if self.failed.is_some() {
            return Err(NpuError::WrongPhase(Phase::Quarantined));
        }
        if self.owned_by_hardware(workload) {
            return Err(NpuError::WrongPhase(Phase::Running));
        }
        for (job, stream) in self.jobs[workload as usize].iter().zip(&streams) {
            let slot = usize::from(job.slot);
            let directory = stream.tables().directory();
            if directory != job.directory || stream.task() != Some(&self.plan.mappings(workload, slot)) {
                return Err(NpuError::ForeignStream);
            }
            if stream.base() != job.regcmd_iova {
                return Err(NpuError::AddressRange(stream.base().into()));
            }
            if stream.len() > self.plan.workloads[workload as usize].regcmd[slot].len {
                return Err(NpuError::StreamFull);
            }
        }
        self.streams[workload as usize] = Some(streams);
        Ok(())
    }

    /// The memory for the next input, if the CPU may write it now. The task waits for
    /// [`Self::commit_input`], also when an earlier input had been committed.
    pub fn begin_input(&mut self, workload: Workload) -> Option<DmaSpan> {
        let running = self.owned_by_hardware(workload);
        let lane = &mut self.lanes[workload as usize];
        if running || lane.held == Some(lane.slot) {
            return None;
        }
        lane.input = Input::Begun;
        let job = &self.jobs[workload as usize][usize::from(lane.slot)];
        Some(DmaSpan { start: job.input_iova, len: job.input_len })
    }

    /// The input is written. Does nothing without a granted [`Self::begin_input`].
    pub fn commit_input(&mut self, workload: Workload) {
        let input = &mut self.lanes[workload as usize].input;
        if *input == Input::Begun {
            *input = Input::Ready;
        }
    }

    /// The latest valid output. No task writes to it until [`Self::release_output`]. After a failure
    /// there is none until the workload has succeeded again.
    pub fn hold_output(&mut self, workload: Workload) -> Option<Output> {
        let lane = &mut self.lanes[workload as usize];
        let output = lane.latest?;
        // The reader still has the other one.
        if lane.held == Some(lane.slot) {
            return None;
        }
        lane.held = Some(lane.slot ^ 1);
        Some(output)
    }

    pub fn release_output(&mut self, workload: Workload) {
        self.lanes[workload as usize].held = None;
    }

    /// Runs the ball reflex at 60 Hz while the chip is cool.
    pub fn set_ball_burst(&mut self, on: bool) {
        self.ball_burst = on;
    }

    /// Slows the cadence down a step when hot and back up when cool, at most once per
    /// [`THERMAL_DWELL_US`]. A running task is not affected.
    pub fn set_temperature(&mut self, now: u64, millicelsius: i32) {
        let level = match millicelsius {
            THERMAL_LIMIT_MC.. => (self.thermal_level + 1).min(THERMAL_LEVELS as u8 - 1),
            ..THERMAL_RESUME_MC => self.thermal_level.saturating_sub(1),
            _ => return,
        };
        let settled = self.thermal_changed.is_none_or(|at| now.saturating_sub(at) >= ticks(THERMAL_DWELL_US));
        if level != self.thermal_level && settled {
            self.thermal_level = level;
            self.thermal_changed = Some(now);
        }
    }

    pub fn period_us(&self, workload: Workload) -> u32 {
        let spec = workload.spec();
        if self.thermal_level == 0 && self.ball_burst && workload == Workload::BallMotionReflex {
            spec.burst_period_us
        } else {
            spec.periods_us[usize::from(self.thermal_level)]
        }
    }

    /// Does the next thing: takes a result, recovers from a failure or starts the most urgent task.
    /// Call it after an interrupt and on a timer. `servo_slack_us` is the time until the servo loop
    /// next needs this core. After an error of the recovery, the next call tries again.
    pub fn poll(
        &mut self,
        npu: &mut Npu<'t, M>,
        io: &mut impl NpuIo,
        mailbox: &IrqMailbox,
        servo_slack_us: u32,
    ) -> Result<Step, NpuError> {
        let deadline = Deadline::after(io, servo_slack_us);
        if self.failed.is_none() {
            match self.collect(npu, io, mailbox)? {
                Some(step) => return Ok(step),
                None if self.failed.is_none() => return self.start_next(npu, io, mailbox, deadline),
                None => {}
            }
        }
        if servo_slack_us < RECOVERY_WORST_US {
            return Ok(Step::RecoveryDeferred);
        }
        self.recover(npu, io, mailbox, deadline)
    }

    /// The state of the running task. `None` if there is none, or if it is now in `failed`.
    fn collect(
        &mut self,
        npu: &mut Npu<'t, M>,
        io: &mut impl NpuIo,
        mailbox: &IrqMailbox,
    ) -> Result<Option<Step>, NpuError> {
        let task = mailbox.task.load(Relaxed);
        if mailbox.fault(task).is_none() {
            let Some(Active { workload, started }) = self.active else { return Ok(None) };
            if mailbox.done().is_none() && io.ticks().saturating_sub(started) < ticks(HARD_TIMEOUT_US) {
                return Ok(Some(Step::Busy(workload)));
            }
        }
        let iommu = npu.iommu()?;
        // Something has ended. From here on no handler runs, so what is read now stays true until the
        // task is retired. After a failure the interrupt stays off until the recovery.
        io.set_irq_enabled(false);
        if let Some(fault) = mailbox.take_fault(io, iommu, task) {
            self.fail(FailureCause::MmuFault(fault));
            return Ok(None);
        }
        let Some(Active { workload, started }) = self.active else { return Ok(None) };
        let in_time = |done: &Completion| done.ticks.saturating_sub(started) <= ticks(HARD_TIMEOUT_US);
        let Some(done) = mailbox.done().filter(in_time) else {
            self.fail(FailureCause::Timeout);
            return Ok(None);
        };
        if done.status != npu.gate().facts()?.irq_done {
            self.fail(FailureCause::TaskError { status: done.status, task_status: done.task_status });
            return Ok(None);
        }
        io.dma_consume();
        npu.finish();
        self.active = None;
        self.complete(workload, started, done.ticks);
        io.set_irq_enabled(true);
        Ok(Some(Step::Finished(workload)))
    }

    fn complete(&mut self, workload: Workload, started: u64, finished: u64) {
        let lane = &mut self.lanes[workload as usize];
        let job = &self.jobs[workload as usize][usize::from(lane.slot)];
        let took = finished.saturating_sub(started);
        lane.latest = Some(Output { span: DmaSpan { start: job.output_iova, len: job.output_len }, ticks: finished });
        lane.slot ^= 1;
        lane.stats.runs += 1;
        lane.stats.overruns += u32::from(took > ticks(job.budget_us));
        lane.stats.last_ticks = took;
        lane.stats.max_ticks = lane.stats.max_ticks.max(took);
        lane.stats.total_ticks += took;
    }

    /// Records a failure. No workload has a valid output until it succeeds again. The page tables
    /// should have kept the others' safe, but the hardware has just shown that something is wrong.
    fn fail(&mut self, cause: FailureCause) {
        let workload = self.active.map(|active| active.workload);
        for lane in &mut self.lanes {
            lane.latest = None;
        }
        if let Some(workload) = workload {
            self.lanes[workload as usize].stats.failures += 1;
        }
        self.failed = Some((workload, cause));
    }

    fn recover(
        &mut self,
        npu: &mut Npu<'t, M>,
        io: &mut impl NpuIo,
        mailbox: &IrqMailbox,
        deadline: Deadline,
    ) -> Result<Step, NpuError> {
        let Some((workload, cause)) = self.failed else { return Ok(Step::Idle) };
        // Before the recovery turns the interrupt on: a fault from then on is a new one.
        mailbox.next_task();
        let report = npu.recover(io, deadline)?;
        // Only now do the failed task's buffers belong to the CPU again.
        self.failed = None;
        self.active = None;
        Ok(Step::Recovered { workload, cause, report })
    }

    fn start_next(
        &mut self,
        npu: &mut Npu<'t, M>,
        io: &mut impl NpuIo,
        mailbox: &IrqMailbox,
        deadline: Deadline,
    ) -> Result<Step, NpuError> {
        let now = io.ticks();
        let Some((workload, release, stream)) = self.most_urgent(now) else { return Ok(Step::Idle) };
        npu.accepts(&stream)?;
        let iommu = npu.iommu()?;
        if deadline.allow(io, SWITCH_WORST_US).is_err() {
            return Ok(Step::StartDeferred(workload));
        }
        // A fault that came since `collect` looked belongs to no task, but still needs the recovery.
        io.set_irq_enabled(false);
        let previous = mailbox.next_task();
        if let Some(fault) = mailbox.take_fault(io, iommu, previous) {
            self.fail(FailureCause::MmuFault(fault));
            return Ok(Step::RecoveryDeferred);
        }
        // The NPU takes the stream, so only the time or the page table can go wrong. The input stays
        // ready.
        let started = match npu.start(io, &stream, deadline) {
            Ok(started) => started,
            Err(NpuError::OutOfTime) if npu.phase() == Phase::Contained => return Ok(Step::StartDeferred(workload)),
            Err(error) => {
                self.fail(FailureCause::PageTable(error));
                return Ok(Step::RecoveryDeferred);
            }
        };
        let period = ticks(self.period_us(workload));
        let lane = &mut self.lanes[workload as usize];
        // Missed periods are dropped, never caught up with: only the newest input matters.
        let missed = (now - release) / period;
        lane.stats.skipped = lane.stats.skipped.saturating_add(u32::try_from(missed).unwrap_or(u32::MAX));
        lane.released = Some(release + missed * period);
        lane.input = Input::Empty;
        self.active = Some(Active { workload, started });
        Ok(Step::Started(workload))
    }

    /// Of the tasks that are due and have an input, the one with the earliest deadline, when it was
    /// due, and its stream.
    fn most_urgent(&self, now: u64) -> Option<(Workload, u64, RegcmdStream<'t, M>)> {
        Workload::ALL
            .into_iter()
            .filter_map(|workload| {
                let lane = &self.lanes[workload as usize];
                let stream = &self.streams[workload as usize].as_ref()?[usize::from(lane.slot)];
                let period = ticks(self.period_us(workload));
                let release = lane.released.map_or(now, |released| released + period);
                (lane.input == Input::Ready && release <= now).then_some((workload, release, period, stream))
            })
            .min_by_key(|&(workload, release, period, _)| (release + period, u8::MAX - workload.spec().priority))
            .map(|(workload, release, _, stream)| (workload, release, *stream))
    }

    fn owned_by_hardware(&self, workload: Workload) -> bool {
        self.active.is_some_and(|active| active.workload == workload)
    }
}

const fn ticks(us: u32) -> u64 {
    us as u64 * TICKS_PER_US
}
