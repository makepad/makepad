use super::*;
use crate::iommu::Iommu;
use crate::regcmd::pack;
use crate::regs::*;
use std::boxed::Box;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::vec;
use std::vec::Vec;

const ARENA: u32 = 0x3000_0000;
const VERSION: u32 = 0x1234_0001;
const SLACK: u32 = RECOVERY_WORST_US;
/// Made up for the mock: the real encodings are unknown.
const FACTS: HardwareFacts = HardwareFacts {
    selectors: [0x01, 0x02, 0x04, 0x08, 0x10, 0x20, 0x40],
    irq_done: 0x100,
    irq_mask_open: 0x1ff,
    irq_mask_closed: 0,
    count_less_one: false,
    task_con: 1,
};
/// Made up as well, and unlike the provisional places: some gates in each register, idle in bit 2.
const BUS_FACTS: ClockBusFacts = ClockBusFacts { clock_gates: [0x1f0, 0xf], bus_idle: bit(2) };
/// Each register that can show PD_NPU as unusable, with the bit that does.
const POWER_BITS: [(u32, u32); 5] = [
    (PMU_BUS_IDLE_REQUEST, BUS_FACTS.bus_idle),
    (PMU_BUS_IDLE_ACK, BUS_FACTS.bus_idle),
    (PMU_BUS_IDLE_STATE, BUS_FACTS.bus_idle),
    (PMU_PWR_DOMAIN_STATUS, PD_NPU),
    (PMU_PWR_GATE, PD_NPU),
];
/// Where the tests that need no arena keep a stream.
const STREAM: u32 = 0x2000_0000;

/// Registers with the write masks, the write 1 to clear and the IOMMU's commands.
struct MockIo {
    regs: BTreeMap<u32, u32>,
    writes: Vec<(u32, u32)>,
    us: u64,
    /// The reset turns paging off and forgets the table.
    reset_clears_mmu: bool,
    /// This IOMMU command is lost.
    lost_command: Option<MmuCommand>,
    irq_enabled: bool,
    publishes: u32,
    consumes: u32,
    /// How long each register access takes.
    access_us: u64,
    accesses: u32,
    /// Raises a fault before the register access or interrupt switch with this number from now, and
    /// runs the handler in `handler` as soon as the interrupt is on.
    fault_in: Option<u32>,
    handler: Option<Rc<IrqMailbox>>,
    /// The last look at the raw fault status came after that fault.
    fault_was_visible: bool,
    /// How long each look at the clock takes.
    look_us: u64,
}

impl MockIo {
    fn new() -> Self {
        Self {
            regs: BTreeMap::from([(PC_VERSION, VERSION), (PC_VERSION_NUM, 7), (PMU_PWR_GATE, bit(9))]),
            writes: Vec::new(),
            us: 0,
            reset_clears_mmu: true,
            lost_command: None,
            irq_enabled: false,
            publishes: 0,
            consumes: 0,
            access_us: 0,
            accesses: 0,
            fault_in: None,
            handler: None,
            fault_was_visible: false,
            look_us: 0,
        }
    }

    fn tick(&mut self) {
        match self.fault_in {
            Some(0) => {
                self.fault_in = None;
                self.fault(0x7000, 0);
            }
            Some(n) => self.fault_in = Some(n - 1),
            None => {}
        }
        self.run_handler();
    }

    fn run_handler(&mut self) {
        if self.irq_enabled && self.get(MMU_INT_RAWSTAT) & self.get(MMU_INT_MASK) != 0 {
            // Taken out, so that the handler's own accesses do not run it again.
            if let Some(handler) = self.handler.take() {
                assert_eq!(handler.on_irq(self, &open_bus()), Ok(IrqOutcome::Fault));
                self.handler = Some(handler);
            }
        }
    }

    fn get(&self, address: u32) -> u32 {
        self.regs.get(&address).copied().unwrap_or(0)
    }

    fn set(&mut self, address: u32, value: u32) {
        self.regs.insert(address, value);
    }

    /// An access to the NPU while it is off, unclocked or in reset can hang the bus.
    fn check_reachable(&self, address: u32) {
        if address & !(RKNPU_SIZE - 1) == RKNPU_BASE {
            assert!(POWER_BITS.iter().all(|(r, bit)| self.get(*r) & bit == 0), "{address:#x} accessed without power");
            for (register, gates) in [CRU_CLKGATE_CON03, CRU_CLKGATE_CON04].into_iter().zip(BUS_FACTS.clock_gates) {
                assert_eq!(self.get(register) & gates, 0, "{address:#x} accessed without a clock");
            }
            assert_eq!(self.get(CRU_SOFTRST_CON02) & RESET_CORE, 0, "{address:#x} accessed in reset");
        }
    }

    fn position(&self, address: u32, value: u32) -> usize {
        self.writes.iter().position(|write| *write == (address, value)).expect("write not found")
    }

    fn assert_order(&self, writes: &[(u32, u32)]) {
        let mut rest = self.writes.iter();
        for write in writes {
            assert!(rest.any(|w| w == write), "{write:x?} missing or out of order in {:x?}", self.writes);
        }
    }

    fn fault(&mut self, iova: u32, status: u32) {
        self.set(MMU_PAGE_FAULT_ADDR, iova);
        self.set(MMU_STATUS, self.get(MMU_STATUS) | STATUS_FAULT | status);
        self.set(MMU_INT_RAWSTAT, MMU_INT_PAGE_FAULT);
    }

    fn pc_interrupt(&mut self, status: u32) {
        self.set(PC_INTERRUPT_STATUS, status);
        self.set(PC_INTERRUPT_RAW_STATUS, status);
    }
}

impl NpuIo for MockIo {
    fn read32(&mut self, address: u32) -> u32 {
        self.tick();
        self.check_reachable(address);
        self.accesses += 1;
        self.us += self.access_us;
        match address {
            MMU_INT_RAWSTAT => {
                self.fault_was_visible = self.get(address) != 0;
                self.get(address)
            }
            MMU_INT_STATUS => self.get(MMU_INT_RAWSTAT) & self.get(MMU_INT_MASK),
            _ => self.get(address),
        }
    }

    fn write32(&mut self, address: u32, value: u32) {
        self.tick();
        self.check_reachable(address);
        self.accesses += 1;
        self.us += self.access_us;
        assert_ne!(address >> 16, PMU_BASE >> 16, "the driver must never write the PMU");
        self.writes.push((address, value));
        match address {
            CRU_SOFTRST_CON02 => {
                assert_eq!(value >> 16, RESET_CORE, "only the core's resets may change");
                assert!(!self.irq_enabled, "a handler could run during the reset");
                self.set(address, self.get(address) & !(value >> 16) | value & 0xffff);
                if value & RESET_CORE != 0 {
                    self.pc_interrupt(0);
                    if self.reset_clears_mmu {
                        self.set(MMU_STATUS, 0);
                        self.set(MMU_DTE_ADDR, 0);
                    }
                }
            }
            MMU_INT_CLEAR => self.set(MMU_INT_RAWSTAT, self.get(MMU_INT_RAWSTAT) & !value),
            PC_INTERRUPT_CLEAR => self.pc_interrupt(self.get(PC_INTERRUPT_STATUS) & !value),
            MMU_COMMAND if self.lost_command.is_some_and(|lost| lost as u32 == value) => {}
            MMU_COMMAND => {
                let status = self.get(MMU_STATUS);
                self.set(
                    MMU_STATUS,
                    match value {
                        0 => status | STATUS_PAGING,
                        1 => status & !STATUS_PAGING,
                        2 => status | STATUS_STALLED,
                        3 => status & !STATUS_STALLED,
                        5 => status & !STATUS_FAULT,
                        _ => status,
                    },
                );
            }
            _ => self.set(address, value),
        }
    }

    fn delay_us(&mut self, us: u32) {
        self.us += u64::from(us);
    }

    fn dma_publish(&mut self) {
        self.publishes += 1;
    }

    fn dma_consume(&mut self) {
        self.consumes += 1;
    }

    fn set_irq_enabled(&mut self, on: bool) {
        // Before the switch: a handler may still run right up to it.
        self.tick();
        self.irq_enabled = on;
        self.run_handler();
    }

    fn ticks(&mut self) -> u64 {
        let now = self.us * TICKS_PER_US;
        self.us += self.look_us;
        now
    }
}

struct MockMemory {
    base: u64,
    words: Vec<u32>,
}

impl MockMemory {
    fn new(base: u64, pages: u32) -> Self {
        Self { base, words: vec![0xdead_beef; (pages * PAGE_SIZE / 4) as usize] }
    }
}

impl DmaMemory for MockMemory {
    fn base(&self) -> u64 {
        self.base
    }

    fn len(&self) -> u32 {
        self.words.len() as u32 * 4
    }

    fn read32(&self, offset: u32) -> u32 {
        self.words[offset as usize / 4]
    }

    fn write32(&mut self, offset: u32, value: u32) {
        self.words[offset as usize / 4] = value;
    }
}

fn open_gate() -> ProvisionalGate {
    ProvisionalGate::confirmed_on_hardware(FACTS).unwrap()
}

fn open_bus() -> BusGate {
    BusGate::confirmed_on_hardware(BUS_FACTS).unwrap()
}

/// The device keeps its page tables for good, and so do the tests.
type Tables = &'static SealedTables<MockMemory>;
type TestNpu = Npu<'static, MockMemory>;
type TestEngine = ReflexEngine<'static, MockMemory>;
type TestStream = RegcmdStream<'static, MockMemory>;

fn keep(tables: SealedTables<MockMemory>) -> Tables {
    Box::leak(Box::new(tables))
}

/// The bus is confirmed, the encodings of a task are not.
fn locked_npu() -> TestNpu {
    Npu::new(open_bus(), ProvisionalGate::LOCKED)
}

fn tables(pages: u32) -> PageTables<MockMemory> {
    PageTables::new(MockMemory::new(ARENA.into(), pages)).unwrap()
}

/// A table at `directory` that maps the page of [`STREAM`], and a stream of `entries` there.
fn stream(directory: u32, entries: u32, gate: &ProvisionalGate) -> TestStream {
    let mut tables = PageTables::new(MockMemory::new(directory.into(), 2)).unwrap();
    tables.map(STREAM, STREAM.into(), PAGE_SIZE, Access::ReadOnly).unwrap();
    let mut memory = MockMemory::new(STREAM.into(), 1);
    let mut writer = RegcmdWriter::new(&mut memory, gate).unwrap();
    for _ in 0..entries {
        writer.push(1, 0x8, 1).unwrap();
    }
    writer.finish(keep(tables.seal())).unwrap()
}

fn contained() -> (TestNpu, MockIo) {
    let (mut npu, mut io) = (Npu::new(open_bus(), open_gate()), MockIo::new());
    npu.identify(&mut io, OperatingPoint::BRINGUP).unwrap();
    npu.cold_reset(&mut io).unwrap();
    npu.contain(&mut io, keep(tables(2).seal())).unwrap();
    (npu, io)
}

struct Rig {
    npu: TestNpu,
    io: MockIo,
    engine: TestEngine,
    mailbox: Rc<IrqMailbox>,
}

/// A stream of `entries` where the plan puts that slot's.
fn arena_stream(plan: &ArenaPlan, workload: Workload, slot: usize, entries: u32) -> TestStream {
    let mut memory = MockMemory::new(plan.workloads[workload as usize].regcmd[slot].start.into(), 1);
    let mut writer = RegcmdWriter::new(&mut memory, &open_gate()).unwrap();
    for _ in 0..entries {
        writer.push(1, 0x8, 1).unwrap();
    }
    writer.finish(plan_tables(plan, workload, slot)).unwrap()
}

fn arena_streams(plan: &ArenaPlan, workload: Workload) -> [TestStream; SLOTS] {
    [0, 1].map(|slot| arena_stream(plan, workload, slot, 1))
}

fn plan_tables(plan: &ArenaPlan, workload: Workload, slot: usize) -> Tables {
    let span = plan.table_memory(workload, slot);
    keep(plan.seal(workload, slot, MockMemory::new(span.start.into(), span.len / PAGE_SIZE)).unwrap())
}

impl Rig {
    fn new() -> Self {
        let (npu, mut io) = contained();
        io.us = 0;
        let plan = ArenaPlan::new(ARENA, ChannelAtom::C32).unwrap();
        let mut engine = ReflexEngine::new(&plan);
        for workload in Workload::ALL {
            engine.install(workload, arena_streams(&plan, workload)).unwrap();
        }
        Self { npu, io, engine, mailbox: Rc::new(IrqMailbox::new()) }
    }

    fn input(&mut self, workload: Workload) {
        self.engine.begin_input(workload).unwrap();
        self.engine.commit_input(workload);
    }

    fn poll(&mut self) -> Step {
        self.poll_with(SLACK).unwrap()
    }

    fn poll_with(&mut self, slack: u32) -> Result<Step, NpuError> {
        self.engine.poll(&mut self.npu, &mut self.io, &self.mailbox, slack)
    }

    fn irq(&mut self) -> IrqOutcome {
        assert!(self.io.irq_enabled);
        self.mailbox.on_irq(&mut self.io, &open_bus()).unwrap()
    }

    fn start(&mut self, workload: Workload) {
        self.input(workload);
        assert_eq!(self.poll(), Step::Started(workload));
    }

    /// Runs the task that is started now to its end, after `us`.
    fn finish(&mut self, workload: Workload, us: u64) {
        self.io.us += us;
        self.io.pc_interrupt(FACTS.irq_done);
        assert_eq!(self.irq(), IrqOutcome::Done);
        assert_eq!(self.poll(), Step::Finished(workload));
    }
}

use Workload::{BallMotionReflex as Ball, FacePersonGaze as Face, TinyVadKws as Vad};

#[test]
fn clock_is_capped_at_the_boot_voltage() {
    let point = |mhz: u32, vdd_uv, scaling| OperatingPoint { core_hz: mhz * 1_000_000, vdd_uv, scaling }.check();
    use VoltageScaling::*;
    assert_eq!(VoltageScaling::default(), Disabled);
    assert_eq!(point(600, 900_000, Disabled), Ok(()));
    assert_eq!(point(600, MAX_VDD_UV, Disabled), Ok(()));
    for (mhz, uv) in [
        (601, 900_000),
        (700, 900_000),
        (900, 1_000_000),
        (600, 899_999),
        (600, 1_000_001),
        (600, u32::MAX),
        (0, 900_000),
    ] {
        assert_eq!(point(mhz, uv, Disabled), Err(NpuError::UnsafeClock { core_hz: mhz * 1_000_000, vdd_uv: uv }));
    }
    let (warm, cold) = (PmicVerified { die_mc: COLD_MC }, PmicVerified { die_mc: COLD_MC - 1 });
    for (mhz, uv, scaling) in [
        (600, 900_000, warm),
        (600, 900_000, cold),
        (700, 900_000, warm),
        (700, 925_000, cold),
        (800, 975_000, cold),
        (900, 975_000, warm),
    ] {
        assert_eq!(point(mhz, uv, scaling), Ok(()), "{mhz} MHz at {uv} uV, {scaling:?}");
    }
    for (mhz, uv, scaling) in [
        // What the device tree lists, but below the boot voltage.
        (600, 850_000, warm),
        (700, 875_000, warm),
        (200, 899_999, warm),
        (701, 900_000, warm),
        (900, 974_999, warm),
        (1000, 1_000_000, warm),
        // Enough when warm.
        (700, 900_000, cold),
        (800, 925_000, cold),
        (900, 975_000, cold),
        // It would take more than the rail may carry.
        (900, 1_025_000, cold),
        (600, 1_000_001, warm),
    ] {
        assert!(point(mhz, uv, scaling).is_err(), "{mhz} MHz at {uv} uV, {scaling:?}");
    }
    let mut io = MockIo::new();
    let fast = OperatingPoint { core_hz: 900_000_000, ..OperatingPoint::BRINGUP };
    assert!(matches!(locked_npu().identify(&mut io, fast), Err(NpuError::UnsafeClock { .. })));
}

#[test]
fn gate0_reads_only_and_fails_closed() {
    let mut io = MockIo::new();
    let mut npu = locked_npu();
    let report = npu.identify(&mut io, OperatingPoint::BRINGUP).unwrap();
    assert_eq!(report.identity, NpuIdentity { version: VERSION, version_num: 7 });
    assert_eq!(report.pmu.power_gate, bit(9));
    assert!(io.writes.is_empty());

    // The mock panics on any access to the NPU itself in these states.
    let refused = |address, value| {
        let (mut npu, mut io) = (locked_npu(), MockIo::new());
        io.set(address, value);
        let error = npu.identify(&mut io, OperatingPoint::BRINGUP).unwrap_err();
        assert!(io.writes.is_empty());
        assert_eq!(npu.phase(), Phase::Unknown);
        assert_eq!(npu.cold_reset(&mut io), Err(NpuError::WrongPhase(Phase::Unknown)));
        error
    };
    for (register, bit) in POWER_BITS {
        assert_eq!(refused(register, bit), NpuError::PowerDomainOff);
    }
    for (register, gates) in [CRU_CLKGATE_CON03, CRU_CLKGATE_CON04].into_iter().zip(BUS_FACTS.clock_gates) {
        for gate in (0..16).map(bit).filter(|gate| gates & gate != 0) {
            assert_eq!(refused(register, gate), NpuError::ClockGated(gate));
        }
    }
    for reset in 8..=12 {
        assert_eq!(refused(CRU_SOFTRST_CON02, bit(reset)), NpuError::InReset(bit(reset)));
    }
    assert_eq!(refused(CRU_CLKSEL_CON07, bit(15)), NpuError::UnknownClockSource(bit(15)));
    for version in [0, u32::MAX] {
        assert_eq!(refused(PC_VERSION, version), NpuError::NoDevice(version));
        assert_eq!(refused(PC_VERSION_NUM, version), NpuError::NoDevice(version));
    }
}

#[test]
fn an_unconfirmed_bus_is_never_touched() {
    let mut io = MockIo::new();
    let mut npu = TestNpu::new(BusGate::LOCKED, open_gate());
    assert_eq!(npu.identify(&mut io, OperatingPoint::BRINGUP), Err(NpuError::Unverified));
    assert_eq!((io.accesses, npu.phase()), (0, Phase::Unknown));
    assert_eq!(TestNpu::default().identify(&mut io, OperatingPoint::BRINGUP), Err(NpuError::Unverified));
    for facts in [
        ClockBusFacts { bus_idle: 0, ..BUS_FACTS },
        ClockBusFacts { bus_idle: 0b110, ..BUS_FACTS },
        ClockBusFacts { bus_idle: bit(16), ..BUS_FACTS },
        // Only the AXI and AHB gates, or one short, or in the write mask.
        ClockBusFacts { clock_gates: [0x180, 0], ..BUS_FACTS },
        ClockBusFacts { clock_gates: [0x1f0, 0x7], ..BUS_FACTS },
        ClockBusFacts { clock_gates: [0x1f0, 0xf << 16], ..BUS_FACTS },
        // Enough gates, but one register was left out.
        ClockBusFacts { clock_gates: [0x1ff, 0], ..BUS_FACTS },
        ClockBusFacts { clock_gates: [0, 0x1ff], ..BUS_FACTS },
    ] {
        assert_eq!(BusGate::confirmed_on_hardware(facts), Err(NpuError::BadFacts), "{facts:x?}");
    }

    // Neither the interrupt handler nor the IOMMU works without the gate.
    io.set(MMU_INT_RAWSTAT, MMU_INT_ALL);
    io.set(MMU_INT_MASK, MMU_INT_ALL);
    io.pc_interrupt(FACTS.irq_done);
    let mailbox = IrqMailbox::new();
    assert_eq!(mailbox.on_irq(&mut io, &BusGate::LOCKED), Err(NpuError::Unverified));
    assert_eq!(Iommu::new(&BusGate::LOCKED), Err(NpuError::Unverified));
    assert!(npu.iommu().is_err());
    assert_eq!((io.accesses, io.writes.len()), (0, 0));
    assert_eq!(mailbox.on_irq(&mut io, &open_bus()), Ok(IrqOutcome::Fault));
}

#[test]
fn cold_reset_pulses_only_the_core_and_repeats() {
    let (mut npu, mut io) = (locked_npu(), MockIo::new());
    npu.identify(&mut io, OperatingPoint::BRINGUP).unwrap();
    assert_eq!(npu.contain(&mut io, keep(tables(2).seal())), Err(NpuError::WrongPhase(Phase::Identified)));
    for _ in 0..10 {
        assert_eq!(npu.cold_reset(&mut io), Ok(0));
    }
    assert_eq!(io.writes[..2], [(0xfdd2_0408, 0x1800_1800), (0xfdd2_0408, 0x1800_0000)]);
    assert_eq!((io.writes.len(), io.us), (20, 200));
    io.set(PC_VERSION_NUM, 8);
    assert!(matches!(npu.cold_reset(&mut io), Err(NpuError::IdentityChanged { .. })));
    assert_eq!(npu.phase(), Phase::Identified);

    // A loader left paging on: the reset waits for the stall.
    let (mut npu, mut io) = (locked_npu(), MockIo::new());
    io.set(MMU_STATUS, STATUS_PAGING);
    npu.identify(&mut io, OperatingPoint::BRINGUP).unwrap();
    npu.cold_reset(&mut io).unwrap();
    assert_eq!(io.writes[0], (MMU_COMMAND, 2));
}

#[test]
fn paging_goes_on_under_a_stall() {
    let (npu, io) = contained();
    assert_eq!(npu.phase(), Phase::Contained);
    io.assert_order(&[
        (0xfde4_b008, 2),
        (0xfde4_b018, 3),
        (0xfde4_b000, ARENA),
        (0xfde4_b008, 4),
        (0xfde4_b008, 0),
        (0xfde4_b01c, 3),
        (0xfde4_b008, 3),
    ]);
    assert!(io.irq_enabled && io.publishes > 0);
}

#[test]
fn iommu_waits_are_bounded() {
    let iommu = Iommu::new(&open_bus()).unwrap();
    for lost in [MmuCommand::EnableStall, MmuCommand::EnablePaging, MmuCommand::DisableStall] {
        let mut io = MockIo::new();
        io.lost_command = Some(lost);
        assert!(matches!(iommu.enable(&mut io, ARENA, Deadline::NONE), Err(NpuError::MmuTimeout(_))), "{lost:?}");
        assert_eq!(io.us, 1_000);
        if lost == MmuCommand::EnablePaging {
            // Without paging the stall must not end: that would let addresses pass untranslated.
            assert!(!io.writes.contains(&(MMU_COMMAND, MmuCommand::DisableStall as u32)));
        }
    }
    let mut io = MockIo::new();
    assert_eq!(iommu.enable(&mut io, ARENA + 4, Deadline::NONE), Err(NpuError::Misaligned((ARENA + 4).into())));
    for directory in [0, PA_LIMIT as u32, 0xffff_f000] {
        let refused = iommu.enable(&mut io, directory, Deadline::NONE);
        assert_eq!(refused, Err(NpuError::AddressRange(directory.into())));
    }
    assert_eq!(io.accesses, 0);
}

#[test]
fn page_table_maps_both_levels() {
    let mut t = tables(3);
    // Over a 4 MiB boundary, so with two second-level tables.
    let iova = 0x1040_0000 - PAGE_SIZE;
    t.map(iova, 0x2000_0000, 2 * PAGE_SIZE, Access::ReadOnly).unwrap();
    assert_eq!(t.translate(iova + 0x123), Some((0x2000_0123, Access::ReadOnly)));
    assert_eq!(t.translate(iova + PAGE_SIZE), Some((0x2000_1000, Access::ReadOnly)));
    assert_eq!((t.translate(iova - 1), t.translate(iova + 2 * PAGE_SIZE)), (None, None));
    assert_eq!(t.map(0x8000_0000, 0x2100_0000, PAGE_SIZE, Access::ReadWrite), Err(NpuError::OutOfTables));

    t.unmap(iova, PAGE_SIZE).unwrap();
    assert_eq!(t.translate(iova), None);
    assert_eq!(t.unmap(iova, 2 * PAGE_SIZE), Err(NpuError::NotMapped(iova)));
    assert!(t.translate(iova + PAGE_SIZE).is_some());
}

#[test]
fn page_table_packs_40_bits() {
    use crate::iommu::{pack_address, unpack_address};
    assert_eq!(pack_address(0x3abc_d000), 0x3abc_d000);
    assert_eq!(pack_address(0xa5_1234_5000), 0x1234_5a50);
    for pa in [0, 0x3fff_f000, 0xff_ffff_f000, 0x12_3456_7000] {
        assert_eq!(unpack_address(pack_address(pa) | 0xf), pa);
    }
}

#[test]
fn page_table_keeps_guards_and_bounds() {
    let mut t = tables(4);
    let (iova, pa) = (0x1000_0000, 0x2000_0000);
    let mut map = |iova, pa, len| t.map(iova, pa, len, Access::ReadWrite);
    map(iova, pa, 2 * PAGE_SIZE).unwrap();
    // Overlapping, right behind and right before.
    for (near, page) in [(iova, iova), (iova + 0x2000, iova + 0x1000), (iova - 0x1000, iova)] {
        assert_eq!(map(near, pa + 0x10_0000, PAGE_SIZE), Err(NpuError::GuardViolation(page)));
    }
    map(iova + 0x3000, pa + 0x10_0000, PAGE_SIZE).unwrap();

    let far = 0x1010_0000;
    for (iova, pa, len) in [(far + 64, pa, PAGE_SIZE), (far, pa + 64, PAGE_SIZE), (far, pa, 64), (far, pa, 0)] {
        assert!(matches!(map(iova, pa, len), Err(NpuError::Misaligned(_))));
    }
    let bad = [
        (0, pa, PAGE_SIZE),
        (0xffff_f000, pa, PAGE_SIZE),
        (far, 0, PAGE_SIZE),
        (far, PA_LIMIT, PAGE_SIZE),
        (far, PA_LIMIT - 0x1000, 2 * PAGE_SIZE),
        (far, 0x1_0000_0000, PAGE_SIZE),
        (far, u64::MAX & !0xfff, PAGE_SIZE),
        // The page table itself.
        (far, u64::from(ARENA) + 0x3000, PAGE_SIZE),
        (far, u64::from(ARENA) - 0x1000, 2 * PAGE_SIZE),
    ];
    for (iova, pa, len) in bad {
        assert!(matches!(map(iova, pa, len), Err(NpuError::AddressRange(_))), "{iova:#x} {pa:#x}");
    }
    assert_eq!(t.translate(far), None);
    // The last one ends at 0x1000 if the sum wraps.
    for base in [0, PA_LIMIT, PA_LIMIT - 0x1000, u64::MAX - 0xfff] {
        assert!(matches!(PageTables::new(MockMemory::new(base, 2)), Err(NpuError::AddressRange(b)) if b == base));
    }
    assert!(PageTables::new(MockMemory::new(0x2000_0800, 2)).is_err());
}

#[test]
fn regcmd_packs_and_checks() {
    assert_eq!(pack(0x0201, 0x1010, 0xdead_beef), 0x0201_dead_beef_1010);
    let gate = open_gate();
    let mut t = tables(2);
    t.map(STREAM, STREAM.into(), PAGE_SIZE, Access::ReadOnly).unwrap();
    let t = t.seal();
    let mut memory = MockMemory::new(STREAM.into(), 1);
    let mut writer = RegcmdWriter::new(&mut memory, &gate).unwrap();
    for offset in [0x2000, 0x2ffc, 0x8000, 0xaffc, 0xb000, 0xb008, 0xfffc, 0x0000, 0x0020, 0x0034, 0x0040, 0x1002] {
        assert_eq!(writer.push(0x02, offset, 0), Err(NpuError::ReservedOffset(offset)));
    }
    assert_eq!(writer.push(0x04, 0x1010, 0), Err(NpuError::WrongTarget { offset: 0x1010, target: 0x04 }));
    writer.push(0x02, 0x1010, 5).unwrap();
    // A trailer may end the last task, but not go on with a stream that nobody checked.
    for offset in [0x0010, 0x0014] {
        assert_eq!(writer.push(0x01, offset, STREAM), Err(NpuError::ChainedStream(STREAM)));
        writer.push(0x01, offset, 0).unwrap();
    }
    writer.push(0x01, 0x0008, 1).unwrap();
    let stream = writer.finish(&t).unwrap();
    assert_eq!((stream.base(), stream.entries(), stream.len(), stream.tables().directory()), (STREAM, 4, 32, ARENA));
    assert_eq!(memory.words[..2], [0x0005_1010, 0x0002_0000]);
    let again = RegcmdStream::check(&memory, 4, &gate, &t).ok().unwrap();
    assert_eq!((again.base(), again.entries(), again.facts()), (STREAM, 4, stream.facts()));
    assert!(core::ptr::eq(again.tables(), &t));
    assert_eq!(RegcmdStream::check(&memory, 0, &gate, &t).map(drop), Err(NpuError::EmptyStream));
    let empty = RegcmdWriter::new(&mut memory, &gate).unwrap().finish(&t);
    assert_eq!(empty.map(drop), Err(NpuError::EmptyStream));

    let mut check = |offset: u16, value| {
        let word = pack(if offset < 0x1000 { 1 } else { 2 }, offset, value);
        (memory.words[6], memory.words[7]) = (word as u32, (word >> 32) as u32);
        RegcmdStream::check(&memory, 4, &gate, &t).map(drop).unwrap_err()
    };
    assert_eq!(check(0xb000, 0), NpuError::ReservedOffset(0xb000));
    assert_eq!(check(0x0010, 0x4000), NpuError::ChainedStream(0x4000));
    assert_eq!(check(0x0014, 2), NpuError::ChainedStream(2));
}

#[test]
fn a_stream_lies_in_read_only_memory() {
    let gate = open_gate();
    let mut t = tables(2);
    t.map(STREAM, STREAM.into(), PAGE_SIZE, Access::ReadOnly).unwrap();
    t.map(STREAM + 0x4000, u64::from(STREAM) + 0x4000, PAGE_SIZE, Access::ReadWrite).unwrap();
    // Mapped, but to other memory than the stream's.
    t.map(STREAM + 0x8000, u64::from(STREAM) + 0xc000, PAGE_SIZE, Access::ReadOnly).unwrap();
    let t = t.seal();
    let check = |base: u64, entries| {
        let mut memory = MockMemory::new(base, 2);
        for command in memory.words.chunks_mut(2) {
            command.copy_from_slice(&[0x0001_0008, 0x0001_0000]);
        }
        RegcmdStream::check(&memory, entries, &gate, &t).map(drop)
    };
    let base = u64::from(STREAM);
    let page = PAGE_SIZE / 8;
    assert!(check(base, page).is_ok());
    // One command past the end of the mapping, and past the end of the memory.
    assert_eq!(check(base, page + 1), Err(NpuError::UncontainedStream(STREAM + PAGE_SIZE)));
    assert_eq!(check(base + 64, page), Err(NpuError::UncontainedStream(STREAM + PAGE_SIZE)));
    for entries in [2 * page + 1, u32::MAX] {
        assert_eq!(check(base, entries), Err(NpuError::StreamFull));
    }
    for offset in [0x2000, 0x4000, 0x8000] {
        assert_eq!(check(base + offset, 1), Err(NpuError::UncontainedStream(STREAM + offset as u32)));
    }
    assert_eq!(check(0, 1), Err(NpuError::UncontainedStream(0)));
    assert_eq!(check(base + 8, 1), Err(NpuError::Misaligned(base + 8)));
    for outside in [base + (1 << 32), 0xffff_ffc0] {
        assert_eq!(check(outside, 8 + 1), Err(NpuError::AddressRange(outside)));
    }
}

#[test]
fn a_stream_has_no_writable_alias() {
    let page = u64::from(PAGE_SIZE);
    let far = 0x1000_0000;
    // The stream takes the first two of the three pages that are mapped for it.
    let check = |alias: u32, pa: u64, len, access, alias_first: bool| {
        let mut t = tables(3);
        if alias_first {
            t.map(alias, pa, len, access).unwrap();
        }
        t.map(STREAM, STREAM.into(), 3 * PAGE_SIZE, Access::ReadOnly).unwrap();
        if !alias_first {
            t.map(alias, pa, len, access).unwrap();
        }
        let mut memory = MockMemory::new(STREAM.into(), 2);
        for command in memory.words.chunks_mut(2) {
            command.copy_from_slice(&[0x0001_0008, 0x0001_0000]);
        }
        RegcmdStream::check(&memory, PAGE_SIZE / 8 + 1, &open_gate(), &t.seal()).map(drop)
    };
    let base = u64::from(STREAM);
    for alias_first in [false, true] {
        // In another second-level table and in the stream's own, on its first page and on its last.
        for alias in [far, STREAM + 0x10_0000] {
            for pa in [base, base + page] {
                let result = check(alias, pa, PAGE_SIZE, Access::ReadWrite, alias_first);
                assert_eq!(result, Err(NpuError::WritableStream(alias)));
            }
        }
        // The end of a longer range.
        let result = check(far, base - page, 2 * PAGE_SIZE, Access::ReadWrite, alias_first);
        assert_eq!(result, Err(NpuError::WritableStream(far + PAGE_SIZE)));
        // To read it twice is harmless, and so is to write right beside it.
        assert_eq!(check(far, base, PAGE_SIZE, Access::ReadOnly, alias_first), Ok(()));
        for pa in [base - page, base + 2 * page] {
            assert_eq!(check(far, pa, PAGE_SIZE, Access::ReadWrite, alias_first), Ok(()));
        }
    }
}

#[test]
fn unverified_encodings_never_reach_the_hardware() {
    let locked = ProvisionalGate::default();
    let mut memory = MockMemory::new(STREAM.into(), 1);
    assert!(matches!(RegcmdWriter::new(&mut memory, &locked), Err(NpuError::Unverified)));
    let unchecked = RegcmdStream::check(&memory, 1, &locked, &tables(2).seal()).map(drop);
    assert_eq!(unchecked, Err(NpuError::Unverified));
    let mut same = FACTS.selectors;
    same[3] = same[2];
    for facts in [
        HardwareFacts { selectors: same, ..FACTS },
        HardwareFacts { selectors: [0; 7], ..FACTS },
        HardwareFacts { irq_done: 0, ..FACTS },
        HardwareFacts { irq_mask_open: 0, ..FACTS },
    ] {
        assert_eq!(ProvisionalGate::confirmed_on_hardware(facts), Err(NpuError::BadFacts));
    }
    let (mut npu, mut io) = (locked_npu(), MockIo::new());
    npu.identify(&mut io, OperatingPoint::BRINGUP).unwrap();
    npu.cold_reset(&mut io).unwrap();
    // Pending from the loader, in registers whose meaning is not confirmed.
    io.pc_interrupt(0x3);
    npu.contain(&mut io, keep(tables(2).seal())).unwrap();
    let stream = stream(ARENA, 1, &open_gate());
    assert_eq!(npu.start(&mut io, &stream, Deadline::NONE), Err(NpuError::Unverified));
    npu.recover(&mut io, Deadline::NONE).unwrap();
    assert_eq!(npu.phase(), Phase::Contained);
    let pc = |address: u32| (PC_OPERATION_ENABLE..=PC_TASK_STATUS).contains(&address);
    assert!(io.writes.iter().all(|(address, _)| !pc(*address)), "{:x?}", io.writes);
    assert!(!io.irq_enabled);
}

#[test]
fn start_rings_the_doorbell_last() {
    let (mut npu, mut io) = contained();
    let gate = open_gate();
    let other = ProvisionalGate::confirmed_on_hardware(HardwareFacts { count_less_one: true, ..FACTS }).unwrap();
    io.writes.clear();
    assert_eq!(npu.start(&mut io, &stream(ARENA, 12, &other), Deadline::NONE), Err(NpuError::ForeignStream));
    assert!(io.writes.is_empty());
    let doorbell = [(0xfde4_0010, STREAM), (0xfde4_0014, 12), (0xfde4_0030, 1), (0xfde4_0008, 1)];
    npu.start(&mut io, &stream(ARENA, 12, &gate), Deadline::NONE).unwrap();
    assert_eq!(io.writes, doorbell);
    let again = npu.start(&mut io, &stream(ARENA, 12, &gate), Deadline::NONE);
    assert_eq!(again, Err(NpuError::WrongPhase(Phase::Running)));

    // The table that the stream was checked for goes in first, under a stall.
    npu.finish();
    io.writes.clear();
    npu.start(&mut io, &stream(ARENA + 0x4000, 12, &gate), Deadline::NONE).unwrap();
    assert_eq!(io.writes[..4], [(MMU_COMMAND, 2), (MMU_DTE_ADDR, ARENA + 0x4000), (MMU_COMMAND, 4), (MMU_COMMAND, 3)]);
    assert_eq!(io.writes[4..], doorbell);
    assert!(io.irq_enabled);
}

/// The compiler keeps a borrowed table alive. This is that the stream's own one is borrowed.
#[test]
fn the_streams_table_stays_through_the_recovery() {
    let (mut npu, mut io) = contained();
    let stream = stream(ARENA + 0x4000, 1, &open_gate());
    let held = |npu: &TestNpu| npu.tables.is_some_and(|tables| core::ptr::eq(tables, stream.tables()));
    assert!(!held(&npu));
    npu.start(&mut io, &stream, Deadline::NONE).unwrap();
    assert!(held(&npu));
    // Twice out of time, then done.
    for us in [0, 2 * RESET_US, RECOVERY_WORST_US] {
        io.set(MMU_DTE_ADDR, 0);
        let deadline = Deadline::after(&mut io, us);
        io.access_us = u64::from(us != RECOVERY_WORST_US);
        assert_eq!(npu.recover(&mut io, deadline).is_ok(), us == RECOVERY_WORST_US);
        assert!(held(&npu));
    }
    assert_eq!((npu.phase(), io.get(MMU_DTE_ADDR)), (Phase::Contained, ARENA + 0x4000));
    assert_eq!(stream.tables().translate(STREAM), Some((STREAM.into(), Access::ReadOnly)));

    // Also when the change to another table fails half way: the device may have either.
    io.lost_command = Some(MmuCommand::DisableStall);
    let next = self::stream(ARENA + 0x8000, 1, &open_gate());
    assert!(npu.start(&mut io, &next, Deadline::NONE).is_err());
    assert!(core::ptr::eq(npu.tables.unwrap(), next.tables()));
    io.lost_command = None;
    npu.recover(&mut io, Deadline::NONE).unwrap();
    assert_eq!(io.get(MMU_DTE_ADDR), ARENA + 0x8000);
}

#[test]
fn a_start_is_never_after_its_deadline() {
    // The clock moves on by 1 us at each of the five looks before the doorbell, the last one at 4 us.
    for us in 0..=6 {
        let (mut npu, mut io) = contained();
        let stream = stream(ARENA, 1, &open_gate());
        (io.us, io.look_us) = (0, 1);
        io.writes.clear();
        let started = npu.start(&mut io, &stream, Deadline(us * TICKS_PER_US));
        let in_time = us >= 4;
        assert_eq!(started, if in_time { Ok(4 * TICKS_PER_US) } else { Err(NpuError::OutOfTime) }, "{us}");
        assert_eq!(io.writes.contains(&(PC_OPERATION_ENABLE, OPERATION_START)), in_time);
        assert_eq!(npu.phase(), if in_time { Phase::Running } else { Phase::Contained });
    }
}

#[test]
fn arena_fits_with_guards() {
    assert!(ArenaPlan::new(ARENA + 64, ChannelAtom::C32).is_err());
    assert!(ArenaPlan::new(0x3f80_0000, ChannelAtom::C32).is_err());
    // The second base touches one more second-level table.
    for (base, atom) in [(ARENA, ChannelAtom::C32), (ARENA + 0x3f_f000, ChannelAtom::C16)] {
        let plan = ArenaPlan::new(base, atom).unwrap();
        assert!(plan.len <= ARENA_MAX);
        let tasks = || Workload::ALL.into_iter().flat_map(|workload| [(workload, 0), (workload, 1)]);
        let mut sorted: Vec<_> = tasks().flat_map(|(w, slot)| plan.mappings(w, slot)).map(|(span, _)| span).collect();
        sorted.extend(plan.tables.as_flattened());
        sorted.sort_by_key(|span| span.start);
        sorted.dedup();
        assert_eq!(sorted.len(), 27 + 6);
        for pair in sorted.windows(2) {
            assert_eq!(pair[1].start % ARENA_ALIGN, 0);
            assert!(pair[1].start >= pair[0].end().next_multiple_of(PAGE_SIZE) + PAGE_SIZE);
        }
        assert!(sorted.last().unwrap().end() <= base + plan.len);

        for (workload, slot) in tasks() {
            let t = plan_tables(&plan, workload, slot);
            let spans = plan.mappings(workload, slot);
            for (span, access) in spans {
                assert_eq!(t.translate(span.end() - 1), Some((u64::from(span.end() - 1), access)));
                assert_eq!(t.translate(span.start - 1), None);
                assert_eq!(t.translate(span.end().next_multiple_of(PAGE_SIZE)), None);
            }
            // No page table, and nothing that belongs to another task only.
            for span in &sorted {
                assert_eq!(t.translate(span.start).is_some(), spans.iter().any(|(own, _)| own == span));
            }
            let writable = spans.iter().filter(|(_, access)| *access == Access::ReadWrite).count();
            assert_eq!(writable, 3);
        }
    }
    assert_eq!(padded_tensor_bytes([3, 240, 320], ChannelAtom::C16), Some(16 * 240 * 320));
    assert_eq!(padded_tensor_bytes([1, 3, 1], ChannelAtom::C32), Some(128));
    for shape in [[u32::MAX, 1, 1], [1, 1 << 16, 1 << 16], [32, 1 << 14, 1 << 13], [32, 0x07ff_ffff, 1]] {
        let bytes = shape.into_iter().try_fold(1u32, u32::checked_mul);
        assert_eq!(padded_tensor_bytes(shape, ChannelAtom::C32), bytes.and_then(|b| b.checked_next_multiple_of(64)));
    }
    assert_eq!(padded_tensor_bytes([u32::MAX, 1, 1], ChannelAtom::C32), None);
}

#[test]
fn only_a_slots_own_stream_can_be_installed() {
    let mut rig = Rig::new();
    let plan = ArenaPlan::new(ARENA, ChannelAtom::C32).unwrap();
    let [first, second] = arena_streams(&plan, Ball);
    assert_eq!(rig.engine.install(Ball, [second, first]), Err(NpuError::ForeignStream));
    assert_eq!(rig.engine.install(Ball, arena_streams(&plan, Face)), Err(NpuError::ForeignStream));
    // Under the right table, but not where the slot's streams go.
    let t = plan_tables(&plan, Ball, 0);
    let base = rig.engine.job(Ball, 0).regcmd_iova + PAGE_SIZE;
    let mut memory = MockMemory::new(base.into(), 1);
    let mut writer = RegcmdWriter::new(&mut memory, &open_gate()).unwrap();
    writer.push(1, 0x8, 1).unwrap();
    let moved = writer.finish(t).unwrap();
    assert_eq!(rig.engine.install(Ball, [moved, second]), Err(NpuError::AddressRange(base.into())));
    rig.start(Ball);
    assert_eq!(rig.engine.install(Ball, [first, second]), Err(NpuError::WrongPhase(Phase::Running)));
}

#[test]
fn a_stream_of_another_layout_is_foreign() {
    let plans = [ChannelAtom::C16, ChannelAtom::C32].map(|atom| ArenaPlan::new(ARENA, atom).unwrap());
    let [narrow, wide] = &plans;
    let spans = |plan: &ArenaPlan, workload| plan.workloads[workload as usize];
    // The same tables and streams, but one plan's output lies on another output of the other plan.
    assert_eq!(narrow.tables, wide.tables);
    assert_eq!(spans(narrow, Face).regcmd, spans(wide, Face).regcmd);
    let written = spans(wide, Face).output[1];
    for held in spans(narrow, Vad).output {
        assert!(written.start <= held.start && held.end() <= written.end());
    }
    for (own, other) in [(narrow, wide), (wide, narrow)] {
        let mut engine = ReflexEngine::new(own);
        for workload in Workload::ALL {
            let [first, second] = arena_streams(own, workload);
            let foreign = arena_streams(other, workload);
            assert_eq!(engine.install(workload, foreign), Err(NpuError::ForeignStream));
            assert_eq!(engine.install(workload, [first, foreign[1]]), Err(NpuError::ForeignStream));
            assert_eq!(engine.install(workload, [first, second]), Ok(()));
        }
    }

    // A table with the right directory that no plan has sealed.
    let slot = wide.table_memory(Ball, 0);
    let mut t = PageTables::new(MockMemory::new(slot.start.into(), slot.len / PAGE_SIZE)).unwrap();
    let regcmd = spans(wide, Ball).regcmd[0];
    t.map(regcmd.start, regcmd.start.into(), regcmd.len, Access::ReadOnly).unwrap();
    let mut memory = MockMemory::new(regcmd.start.into(), 1);
    let mut writer = RegcmdWriter::new(&mut memory, &open_gate()).unwrap();
    writer.push(1, 0x8, 1).unwrap();
    let unplanned = writer.finish(keep(t.seal())).unwrap();
    let [_, second] = arena_streams(wide, Ball);
    assert_eq!(ReflexEngine::new(wide).install(Ball, [unplanned, second]), Err(NpuError::ForeignStream));
}

#[test]
fn a_stream_fits_in_its_slot() {
    let mut plan = ArenaPlan::new(ARENA, ChannelAtom::C32).unwrap();
    // The page table maps whole pages, so it does not catch this.
    plan.workloads[Vad as usize].regcmd[0].len = 64;
    let mut engine = ReflexEngine::new(&plan);
    let second = arena_stream(&plan, Vad, 1, 9);
    assert_eq!(engine.install(Vad, [arena_stream(&plan, Vad, 0, 9), second]), Err(NpuError::StreamFull));
    assert_eq!(engine.install(Vad, [arena_stream(&plan, Vad, 0, 8), second]), Ok(()));
}

#[test]
fn a_run_publishes_its_output() {
    let mut rig = Rig::new();
    assert_eq!(rig.poll(), Step::Idle);
    rig.start(Face);
    assert_eq!(rig.engine.begin_input(Face), None);
    assert_eq!(rig.poll(), Step::Busy(Face));
    assert_eq!(rig.irq(), IrqOutcome::NotOurs);
    rig.finish(Face, 5_000);
    assert_eq!(rig.io.consumes, 1);
    let output = rig.engine.hold_output(Face).unwrap();
    assert_eq!((output.span.start, output.ticks), (rig.engine.job(Face, 0).output_iova, 5_000 * TICKS_PER_US));

    // The next run writes to the other slot. The one after it would write to the held output.
    rig.io.us = 40_000;
    rig.start(Face);
    assert_eq!(rig.io.get(PC_BASE_ADDRESS), rig.engine.job(Face, 1).regcmd_iova);
    rig.finish(Face, 7_000);
    assert_eq!((rig.engine.begin_input(Face), rig.engine.hold_output(Face)), (None, None));
    rig.engine.commit_input(Face);
    rig.io.us = 100_000;
    assert_eq!(rig.poll(), Step::Idle);
    rig.engine.release_output(Face);
    rig.start(Face);
    let stats = rig.engine.stats(Face);
    assert_eq!((stats.runs, stats.overruns, stats.failures), (2, 1, 0));
    assert_eq!((stats.max_ticks, stats.total_ticks), (7_000 * TICKS_PER_US, 12_000 * TICKS_PER_US));
}

#[test]
fn a_fault_wins_over_a_completion() {
    let mut rig = Rig::new();
    rig.start(Ball);
    rig.finish(Ball, 1_000);
    rig.io.us = 40_000;
    rig.start(Ball);
    // Both at once: a write by bus master 3 to an unmapped page, and "done".
    rig.io.fault(0xdead_b000, STATUS_FAULT_IS_WRITE | 3 << 6);
    rig.io.pc_interrupt(FACTS.irq_done);
    rig.io.writes.clear();
    assert_eq!(rig.irq(), IrqOutcome::Fault);
    // Both sources are quiet after one call, so the shared line falls. No wait in the handler.
    let done = (PC_INTERRUPT_CLEAR, FACTS.irq_done);
    assert_eq!(rig.io.writes, [(MMU_INT_MASK, 0), (MMU_INT_CLEAR, 1), (MMU_COMMAND, 5), done]);
    assert_eq!((rig.io.get(MMU_INT_RAWSTAT), rig.io.get(PC_INTERRUPT_STATUS)), (0, 0));
    assert_eq!(rig.irq(), IrqOutcome::NotOurs);

    let Step::Recovered { workload: Some(Ball), cause: FailureCause::MmuFault(fault), report } = rig.poll() else {
        panic!("not recovered");
    };
    assert_eq!((fault.iova, fault.is_write, fault.bus_id, fault.interrupts), (0xdead_b000, true, 3, 1));
    assert!(!report.paging_survived());
    // Neither this run's output nor the last good one, which the stream could have written to.
    assert_eq!(rig.engine.hold_output(Ball), None);
    assert_eq!((rig.engine.stats(Ball).runs, rig.engine.stats(Ball).failures, rig.io.consumes), (1, 1, 1));
    rig.io.us = 80_000;
    rig.start(Ball);
    rig.finish(Ball, 1_000);
}

#[test]
fn a_fault_after_the_completion_still_counts() {
    let mut rig = Rig::new();
    rig.start(Vad);
    rig.io.pc_interrupt(FACTS.irq_done);
    assert_eq!(rig.irq(), IrqOutcome::Done);
    rig.io.fault(0x5000, 0);
    assert!(matches!(rig.poll(), Step::Recovered { cause: FailureCause::MmuFault(_), .. }));
    assert_eq!(rig.engine.hold_output(Vad), None);

    // With no task at all.
    rig.io.fault(0x6000, 0);
    assert_eq!(rig.irq(), IrqOutcome::Fault);
    assert!(matches!(rig.poll(), Step::Recovered { workload: None, .. }));
}

#[test]
fn a_new_mailbox_is_empty() {
    let mut rig = Rig::new();
    rig.mailbox = Rc::new(IrqMailbox::default());
    assert_eq!(rig.poll(), Step::Idle);
}

/// A handler takes the fault away at any moment while the engine retires the task.
#[test]
fn a_fault_during_the_retirement_is_never_lost() {
    let (mut before, mut after) = (0, 0);
    for access in 0.. {
        let mut rig = Rig::new();
        rig.start(Face);
        rig.io.pc_interrupt(FACTS.irq_done);
        assert_eq!(rig.irq(), IrqOutcome::Done);
        rig.io.handler = Some(rig.mailbox.clone());
        rig.io.fault_in = Some(access);
        let step = rig.poll();
        if rig.io.fault_in.is_some() {
            assert_eq!(step, Step::Finished(Face));
            break;
        }
        if let Step::Recovered { workload, cause, .. } = step {
            assert_eq!(workload, Some(Face));
            assert!(matches!(cause, FailureCause::MmuFault(fault) if fault.iova == 0x7000));
            before += 1;
        } else {
            // It came after the last look, when the task was already over. The next call finds it.
            assert_eq!((step, rig.io.fault_was_visible), (Step::Finished(Face), false));
            assert!(matches!(rig.poll(), Step::Recovered { workload: None, cause: FailureCause::MmuFault(_), .. }));
            after += 1;
        }
        assert_eq!(rig.engine.hold_output(Face), None);
    }
    // At the switch off, at the look itself; then at the switch back on.
    assert_eq!((before, after), (2, 1));
}

#[test]
fn a_fault_right_after_the_recovery_is_a_new_one() {
    let mut rig = Rig::new();
    rig.start(Face);
    rig.io.us += u64::from(HARD_TIMEOUT_US);
    // Finds out how many accesses the recovery takes: the last is the switch of the interrupt.
    rig.io.handler = Some(rig.mailbox.clone());
    rig.io.fault_in = Some(u32::MAX);
    assert!(matches!(rig.poll(), Step::Recovered { cause: FailureCause::Timeout, .. }));
    let last = u32::MAX - rig.io.fault_in.unwrap() - 1;

    let mut rig = Rig::new();
    rig.start(Face);
    rig.io.us += u64::from(HARD_TIMEOUT_US);
    rig.io.handler = Some(rig.mailbox.clone());
    rig.io.fault_in = Some(last);
    assert!(matches!(rig.poll(), Step::Recovered { cause: FailureCause::Timeout, .. }));
    assert!(matches!(rig.poll(), Step::Recovered { workload: None, cause: FailureCause::MmuFault(_), .. }));
    assert_eq!(rig.poll(), Step::Idle);
}

#[test]
fn a_late_completion_is_a_timeout() {
    for (us, in_time) in [(HARD_TIMEOUT_US, true), (HARD_TIMEOUT_US + 1, false)] {
        let mut rig = Rig::new();
        rig.start(Vad);
        rig.io.us += u64::from(us);
        rig.io.pc_interrupt(FACTS.irq_done);
        assert_eq!(rig.irq(), IrqOutcome::Done);
        // What counts is when it finished, not when the engine looks.
        rig.io.us += 50_000;
        let step = rig.poll();
        if in_time {
            assert_eq!(step, Step::Finished(Vad));
        } else {
            assert!(matches!(step, Step::Recovered { cause: FailureCause::Timeout, .. }));
        }
        assert_eq!(rig.engine.hold_output(Vad).is_some(), in_time);
    }
}

#[test]
fn a_failure_takes_every_output_back() {
    let mut rig = Rig::new();
    for workload in [Ball, Vad] {
        rig.start(workload);
        rig.finish(workload, 100);
    }
    let held = rig.engine.hold_output(Ball).unwrap();
    rig.start(Face);
    // Not even the running task could have written to what the CPU reads.
    let plan = ArenaPlan::new(ARENA, ChannelAtom::C32).unwrap();
    assert_eq!(rig.io.get(MMU_DTE_ADDR), plan.tables[Face as usize][0].start);
    assert!(plan.mappings(Face, 0).iter().all(|(span, _)| *span != held.span));
    assert!(plan.mappings(Ball, 1).iter().all(|(span, _)| *span != held.span));

    rig.io.fault(0x5000, STATUS_FAULT_IS_WRITE);
    assert_eq!(rig.irq(), IrqOutcome::Fault);
    assert_eq!(rig.poll_with(0), Ok(Step::RecoveryDeferred));
    let install = |rig: &mut Rig| rig.engine.install(Vad, arena_streams(&plan, Vad));
    rig.engine.release_output(Ball);
    assert_eq!(install(&mut rig), Err(NpuError::WrongPhase(Phase::Quarantined)));
    assert_eq!(Workload::ALL.map(|workload| rig.engine.hold_output(workload)), [None; 3]);
    assert!(matches!(rig.poll(), Step::Recovered { workload: Some(Face), .. }));
    assert_eq!(Workload::ALL.map(|workload| rig.engine.hold_output(workload)), [None; 3]);
    install(&mut rig).unwrap();
    rig.io.us = 40_000;
    rig.start(Vad);
    rig.finish(Vad, 100);
    assert!(rig.engine.hold_output(Vad).is_some() && rig.engine.hold_output(Ball).is_none());
}

#[test]
fn a_task_whose_table_does_not_go_in_never_starts() {
    let mut rig = Rig::new();
    rig.input(Ball);
    let writes = rig.io.writes.len();
    assert_eq!(rig.poll_with(SWITCH_WORST_US - 1), Ok(Step::StartDeferred(Ball)));
    assert_eq!(rig.io.writes.len(), writes);
    rig.io.lost_command = Some(MmuCommand::EnableStall);
    assert_eq!(rig.poll_with(SWITCH_WORST_US), Ok(Step::RecoveryDeferred));
    assert!(rig.io.us <= u64::from(SWITCH_WORST_US));
    assert!(rig.io.writes.iter().all(|(address, _)| *address != PC_OPERATION_ENABLE));
    assert_eq!((rig.npu.phase(), rig.io.irq_enabled), (Phase::Quarantined, false));
    rig.io.lost_command = None;
    let cause = FailureCause::PageTable(NpuError::OutOfTime);
    assert!(matches!(rig.poll(), Step::Recovered { workload: None, cause: c, .. } if c == cause));
    // The input is still good.
    assert_eq!(rig.poll(), Step::Started(Ball));
}

#[test]
fn a_start_keeps_to_the_callers_deadline() {
    let doorbells = |io: &MockIo| io.writes.iter().filter(|(address, _)| *address == PC_OPERATION_ENABLE).count();
    let mut seen = [false; 3];
    for access_us in 0..=100 {
        let mut rig = Rig::new();
        rig.input(Ball);
        rig.io.access_us = access_us;
        let step = rig.poll_with(SWITCH_WORST_US).unwrap();
        // Between two looks at the clock are at most three accesses.
        assert!(rig.io.us <= u64::from(SWITCH_WORST_US) + 3 * access_us, "{access_us}");
        assert_eq!(doorbells(&rig.io), usize::from(step == Step::Started(Ball)));
        let (outcome, phase) = match step {
            Step::Started(Ball) => {
                assert!(rig.io.us <= u64::from(SWITCH_WORST_US) + access_us, "{access_us}");
                (0, Phase::Running)
            }
            Step::StartDeferred(Ball) => (1, Phase::Contained),
            // Within the change of the page table.
            Step::RecoveryDeferred => (2, Phase::Quarantined),
            step => panic!("{step:?}"),
        };
        seen[outcome] = true;
        assert_eq!((rig.npu.phase(), rig.io.irq_enabled), (phase, phase != Phase::Quarantined));
    }
    assert_eq!(seen, [true; 3]);

    // The time went into the page table, so the next call has enough of it.
    let mut rig = Rig::new();
    rig.input(Ball);
    rig.io.access_us = 30;
    assert_eq!(rig.poll_with(200), Ok(Step::StartDeferred(Ball)));
    let before = rig.io.us;
    assert_eq!(rig.poll_with(200), Ok(Step::Started(Ball)));
    assert!(rig.io.us - before <= 200);
    rig.io.access_us = 0;
    rig.finish(Ball, 1_000);
}

#[test]
fn a_task_is_timed_from_its_doorbell() {
    let mut rig = Rig::new();
    rig.input(Ball);
    // Twelve accesses before the doorbell, most of them for the page table.
    rig.io.access_us = 11;
    assert_eq!(rig.poll(), Step::Started(Ball));
    assert_eq!(rig.io.us, 12 * 11 + 11);
    rig.io.access_us = 0;
    rig.finish(Ball, 19_900);
    assert!(rig.io.us > u64::from(HARD_TIMEOUT_US));
    assert_eq!(rig.engine.stats(Ball).last_ticks, (19_900 + 11) * TICKS_PER_US);
}

#[test]
fn an_unknown_status_is_an_error() {
    let mut rig = Rig::new();
    rig.start(Vad);
    rig.io.pc_interrupt(FACTS.irq_done | 1);
    rig.irq();
    let Step::Recovered { cause, .. } = rig.poll() else { panic!("not recovered") };
    assert_eq!(cause, FailureCause::TaskError { status: 0x101, task_status: 0 });
}

#[test]
fn a_timeout_resets_and_contains_again() {
    for reset_clears_mmu in [true, false] {
        let mut rig = Rig::new();
        rig.io.reset_clears_mmu = reset_clears_mmu;
        rig.start(Face);
        rig.io.us += u64::from(HARD_TIMEOUT_US) - 1;
        assert_eq!(rig.poll(), Step::Busy(Face));
        rig.io.us += 1;
        rig.io.writes.clear();
        let Step::Recovered { workload: Some(Face), cause: FailureCause::Timeout, report } = rig.poll() else {
            panic!("not recovered");
        };
        assert_eq!(report.paging_survived(), !reset_clears_mmu);
        // The table and paging are set again either way, before the stall ends.
        rig.io.assert_order(&[
            (PC_INTERRUPT_MASK, FACTS.irq_mask_closed),
            (MMU_INT_MASK, 0),
            (MMU_COMMAND, 2),
            (CRU_SOFTRST_CON02, 0x1800_1800),
            (CRU_SOFTRST_CON02, 0x1800_0000),
            (MMU_DTE_ADDR, ARENA),
            (MMU_COMMAND, 4),
            (MMU_COMMAND, 0),
            (MMU_INT_MASK, 3),
            (MMU_COMMAND, 3),
            (PC_INTERRUPT_MASK, FACTS.irq_mask_open),
        ]);
        assert!(rig.io.position(MMU_COMMAND, 0) < rig.io.position(MMU_COMMAND, 3));
        assert_eq!((rig.io.get(MMU_STATUS), rig.io.get(MMU_DTE_ADDR)), (STATUS_PAGING, ARENA));
        assert!(rig.io.irq_enabled);
        assert_eq!(rig.npu.phase(), Phase::Contained);
    }
}

#[test]
fn buffers_stay_quarantined_until_a_clean_recovery() {
    let mut rig = Rig::new();
    rig.start(Ball);
    rig.io.us += u64::from(HARD_TIMEOUT_US);
    rig.io.lost_command = Some(MmuCommand::EnableStall);
    let before = rig.io.us;
    rig.io.writes.clear();
    assert!(matches!(rig.poll_with(SLACK), Err(NpuError::MmuTimeout(_))));
    // An access may still be on the bus, so there is no reset.
    assert!(rig.io.writes.iter().all(|(address, _)| *address != CRU_SOFTRST_CON02));
    assert!(rig.io.us - before <= u64::from(RECOVERY_WORST_US));
    assert_eq!((rig.npu.phase(), rig.io.irq_enabled), (Phase::Quarantined, false));
    assert_eq!(rig.engine.begin_input(Ball), None);
    // Other work waits as well.
    rig.input(Vad);
    assert!(rig.poll_with(SLACK).is_err());
    rig.io.lost_command = None;
    assert!(matches!(rig.poll(), Step::Recovered { workload: Some(Ball), .. }));
    assert!(rig.engine.begin_input(Ball).is_some());
    assert_eq!(rig.poll(), Step::Started(Vad));
}

#[test]
fn recovery_never_takes_the_servo_loops_time() {
    let mut rig = Rig::new();
    rig.start(Face);
    rig.io.us += u64::from(HARD_TIMEOUT_US);
    let (now, writes) = (rig.io.us, rig.io.writes.len());
    assert_eq!(rig.poll_with(SLACK - 1), Ok(Step::RecoveryDeferred));
    assert_eq!((rig.io.us, rig.io.writes.len()), (now, writes));
    assert!(matches!(rig.poll(), Step::Recovered { .. }));
}

#[test]
fn slow_registers_count_against_the_slack() {
    let reset = |rig: &Rig| rig.io.writes.iter().filter(|(address, _)| *address == CRU_SOFTRST_CON02).count();
    let (mut stopped, mut recovered) = ([false; 2], false);
    for access_us in (50..=600).step_by(10) {
        let mut rig = Rig::new();
        rig.start(Face);
        rig.io.us += u64::from(HARD_TIMEOUT_US);
        rig.io.access_us = access_us;
        rig.io.writes.clear();
        let before = rig.io.us;
        match rig.poll_with(SLACK) {
            Ok(Step::Recovered { .. }) => {
                assert!(rig.io.us - before <= u64::from(SLACK), "{access_us}");
                assert_eq!((rig.npu.phase(), rig.io.irq_enabled), (Phase::Contained, true));
                recovered = true;
            }
            result => {
                assert_eq!(result, Err(NpuError::OutOfTime), "{access_us}");
                assert_eq!((rig.npu.phase(), rig.io.irq_enabled), (Phase::Quarantined, false));
                // Never between the two halves of the reset.
                assert!(matches!(reset(&rig), 0 | 2));
                stopped[reset(&rig) / 2] = true;
            }
        }
        // The step that was under way still ends: the longest one reads the ten PMU and CRU registers.
        assert!(rig.io.us - before <= u64::from(SLACK) + 10 * access_us, "{access_us}");
        // The next try starts from any of these states.
        rig.io.access_us = 0;
        if rig.npu.phase() == Phase::Quarantined {
            assert!(matches!(rig.poll(), Step::Recovered { workload: Some(Face), .. }));
        }
    }
    assert!(recovered);
    assert_eq!(stopped, [true; 2]);
}

/// The switch of the interrupt runs the handler of a pending one before it returns.
#[test]
fn a_handler_at_the_end_of_the_recovery_counts_against_the_slack() {
    let timed_out = |fault_in| {
        let mut rig = Rig::new();
        rig.start(Face);
        rig.io.us = u64::from(HARD_TIMEOUT_US);
        rig.io.access_us = 120;
        rig.io.handler = Some(rig.mailbox.clone());
        rig.io.fault_in = Some(fault_in);
        rig
    };
    let took = |rig: &Rig| rig.io.us - u64::from(HARD_TIMEOUT_US);
    let mut rig = timed_out(u32::MAX);
    assert!(matches!(rig.poll_with(SLACK), Ok(Step::Recovered { .. })));
    assert_eq!(took(&rig), 3_980);
    let last = u32::MAX - rig.io.fault_in.unwrap() - 1;

    // The same again, but the handler makes eight accesses more.
    let mut rig = timed_out(last);
    assert_eq!(rig.poll_with(SLACK), Err(NpuError::OutOfTime));
    assert_eq!(took(&rig), 3_980 + 8 * 120);
    assert_eq!((rig.npu.phase(), rig.io.irq_enabled), (Phase::Quarantined, false));
    assert_eq!(rig.engine.begin_input(Face), None);
    rig.io.access_us = 0;
    assert!(matches!(rig.poll(), Step::Recovered { workload: Some(Face), cause: FailureCause::Timeout, .. }));
    assert_eq!((rig.npu.phase(), rig.io.irq_enabled), (Phase::Contained, true));
    assert_eq!(rig.poll(), Step::Idle);
}

#[test]
fn the_earliest_deadline_goes_first() {
    let mut rig = Rig::new();
    for workload in Workload::ALL {
        rig.input(workload);
    }
    // 20 ms before the two 33 ms ones, of which the ball has priority.
    for (workload, us) in [(Vad, 300), (Ball, 1_500), (Face, 6_000)] {
        assert_eq!(rig.poll(), Step::Started(workload));
        rig.finish(workload, us);
    }
    // Not again before its period is over, and never without a new input.
    rig.input(Vad);
    rig.io.us = 19_999;
    assert_eq!(rig.poll(), Step::Idle);
    rig.io.us = 20_000;
    assert_eq!(rig.poll(), Step::Started(Vad));
    rig.finish(Vad, 300);
    rig.io.us = 105_000;
    assert_eq!(rig.poll(), Step::Idle);
    // Missed periods are dropped, and the cadence stays on its grid.
    rig.start(Vad);
    rig.finish(Vad, 300);
    assert_eq!(rig.engine.stats(Vad).skipped, 3);
    rig.input(Vad);
    rig.io.us = 119_999;
    assert_eq!(rig.poll(), Step::Idle);
    rig.io.us = 120_000;
    assert_eq!(rig.poll(), Step::Started(Vad));
}

#[test]
fn heat_slows_the_cadence_in_steps() {
    let mut engine = Rig::new().engine;
    let periods = |engine: &TestEngine| Workload::ALL.map(|workload| engine.period_us(workload));
    let second = u64::from(THERMAL_DWELL_US) * TICKS_PER_US;
    engine.set_ball_burst(true);
    engine.set_temperature(0, 74_999);
    assert_eq!(periods(&engine), [33_333, 16_667, 20_000]);
    engine.set_temperature(0, 75_000);
    assert_eq!(periods(&engine), [66_667, 66_667, 40_000]);
    engine.set_temperature(second - 1, 90_000);
    assert_eq!(periods(&engine), [66_667, 66_667, 40_000]);
    engine.set_temperature(second, 90_000);
    engine.set_temperature(2 * second, 90_000);
    assert_eq!(periods(&engine), [133_333, 133_333, 40_000]);
    // Between the limits nothing changes.
    engine.set_temperature(9 * second, 70_000);
    assert_eq!(periods(&engine), [133_333, 133_333, 40_000]);
    engine.set_temperature(9 * second, 69_999);
    engine.set_temperature(10 * second, 60_000);
    assert_eq!(periods(&engine), [33_333, 16_667, 20_000]);
}
