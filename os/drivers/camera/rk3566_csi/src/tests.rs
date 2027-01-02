use super::*;
use std::cell::Cell;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::vec::Vec;

mod conversion;
mod live;
mod pipeline;
mod power;

const MCLK_27M: MclkSource = MclkSource::Gpll27Mhz { gpll_hz: GPLL_HZ };
const TABLE: u32 = 0x3000_0000;
const WINDOW: DmaRange = DmaRange { start: 0x2000_0000, len: 0x0100_0000 };
const LEN_1080: u32 = 4_147_200;
/// Each register that can show PD_VI as unusable, with its bit.
const PD_VI_STOPPED: [(u32, u32); 5] = [
    (0xfdd9_0050, 1 << 3),
    (0xfdd9_0060, 1 << 3),
    (0xfdd9_0068, 1 << 3),
    (0xfdd9_0098, 1 << 6),
    (0xfdd9_00a0, 1 << 6),
];
const RECEIVER: ReceiverConfig = ReceiverConfig { lane_mbps: 650, clock_lane: ClockLane::Continuous };

/// The interrupt line. Each wait takes the next events, which then show in INTSTAT.
struct MockIrq {
    arrivals: Vec<u32>,
    raised: Rc<Cell<u32>>,
    /// The handler runs when events arrive.
    connected: bool,
    timeouts: Vec<u64>,
}

impl MockIrq {
    fn new(io: &MockIo, arrivals: &[u32]) -> Self {
        Self { arrivals: arrivals.to_vec(), raised: io.raised.clone(), connected: true, timeouts: Vec::new() }
    }
}

impl VicapIrq for MockIrq {
    fn wait(&mut self, timeout_ns: u64, mut ready: impl FnMut() -> bool) -> bool {
        self.timeouts.push(timeout_ns);
        if !self.arrivals.is_empty() {
            self.raised.set(self.arrivals.remove(0));
        }
        ready() && self.connected
    }
}

/// Registers with the hardware's write masks, INTSTAT's write 1 to clear and the MMU's commands.
struct MockIo {
    regs: BTreeMap<u32, u32>,
    writes: Vec<(u32, u32)>,
    /// INTSTAT bits from a [`MockIrq`], not seen by a read yet.
    raised: Rc<Cell<u32>>,
    /// The time spent in delays.
    delayed_us: u32,
    /// The PHY state reads 0 while the host is held in reset.
    phy_state_needs_host: bool,
    /// Writes to this address do not change `stuck_bits`.
    stuck: Option<u32>,
    stuck_bits: u32,
    /// The host cannot be stopped once it runs.
    latch_host_run: bool,
    /// This write, an address and a value, is lost.
    lost: Option<(u32, u32)>,
    /// The same, but only once the host has been set running.
    lost_after_host_run: Option<(u32, u32)>,
    /// The DMA leaves its buffers just as the capture is disabled.
    fault_at_halt: bool,
}

impl MockIo {
    fn new() -> Self {
        let regs = BTreeMap::from([
            (PMU_GRF_VSEL_LOW, VCCIO6_1V8),
            (PMU_GRF_VSEL_3V3, 0),
            (CRU_GATE_GPIO, GATE_GPIO3_GPIO4),
            (CRU_GATE_VI, GATE_VI_BUS | GATE_VICAP),
            (CRU_GATE_CSI, GATE_CSI_HOST | GATE_CIF_OUT),
            (CRU_GATE_PHY, GATE_PHY),
            (HOST_PHY_STATE, PHY_STATE_STOPPED),
            (PHY_SETTLE_CLOCK, 0x1b),
            (PHY_SETTLE_DATA0, 0x1b),
            (PHY_SETTLE_DATA1, 0x1b),
        ]);
        Self {
            regs,
            writes: Vec::new(),
            raised: Rc::default(),
            delayed_us: 0,
            phy_state_needs_host: false,
            stuck: None,
            stuck_bits: u32::MAX,
            latch_host_run: false,
            lost: None,
            lost_after_host_run: None,
            fault_at_halt: false,
        }
    }

    fn get(&self, address: u32) -> u32 {
        self.regs.get(&address).copied().unwrap_or(0)
    }

    fn position(&self, address: u32, value: u32) -> usize {
        self.writes.iter().position(|write| *write == (address, value)).expect("write not found")
    }

    /// An access to a block that is off, unclocked or in reset can hang the bus.
    fn check_reachable(&self, address: u32) {
        let (gates, resets) = match address >> 16 {
            0xfdfb => ([(CRU_GATE_VI, GATE_VI_BUS), (CRU_GATE_CSI, GATE_CSI_HOST)], (CRU_RESET_VI, RESET_CSI_HOST)),
            0xfdfe => ([(CRU_GATE_VI, GATE_VI_BUS | GATE_VICAP), (CRU_GATE_VI, 0)], (CRU_RESET_VI, RESET_VICAP)),
            0xfe87 => ([(CRU_GATE_PHY, GATE_PHY); 2], (CRU_RESET_PHY, RESET_PHY)),
            0xfe76 | 0xfe77 => ([(CRU_GATE_GPIO, GATE_GPIO3_GPIO4); 2], (CRU_RESET_VI, 0)),
            _ => return,
        };
        if address >> 20 == 0xfdf || address >> 16 == 0xfe87 {
            for (register, stopped) in PD_VI_STOPPED {
                assert_eq!(self.get(register) & stopped, 0, "{address:#x} accessed without power");
            }
        }
        for (register, mask) in gates.into_iter().chain([resets]) {
            assert_eq!(self.get(register) & mask, 0, "{address:#x} accessed while unclocked or in reset");
        }
    }
}

impl CameraMmio for MockIo {
    fn read32(&mut self, address: u32) -> u32 {
        self.check_reachable(address);
        if address == HOST_PHY_STATE && self.phy_state_needs_host && self.get(HOST_RUN) == 0 {
            return 0;
        }
        if address == VICAP_INTSTAT {
            *self.regs.entry(address).or_default() |= self.raised.take();
        }
        self.get(address)
    }

    fn write32(&mut self, address: u32, value: u32) {
        self.check_reachable(address);
        self.writes.push((address, value));
        let stuck = if self.stuck == Some(address) { self.stuck_bits } else { 0 };
        if stuck == u32::MAX || self.lost == Some((address, value)) {
            return;
        }
        if address == HOST_RUN && self.latch_host_run && self.get(HOST_RUN) == 1 {
            return;
        }
        if self.lost_after_host_run == Some((address, value)) && self.writes.contains(&(HOST_RUN, 1)) {
            return;
        }
        if address == VICAP_CTRL0 && value & CTRL0_ENABLE == 0 && self.fault_at_halt {
            *self.regs.entry(MMU_STATUS).or_default() |= MMU_FAULT;
        }
        let old = self.get(address);
        let new = match address >> 16 {
            0xfdd2 | 0xfdd9 | 0xfdc6 | 0xfe76 | 0xfe77 => old & !(value >> 16) | value & (value >> 16),
            _ if address == VICAP_INTSTAT => {
                // Bits 0 to 20 are write 1 to clear, bits 21 to 24 plain read/write.
                assert_eq!(value & !0x001f_ffff, 0, "INTSTAT holds bits that must never be written 1");
                old & !value & 0x001f_ffff | value & 0x01e0_0000
            }
            _ => value,
        };
        if address == MMU_COMMAND {
            let status = self.get(MMU_STATUS);
            let status = match value {
                MMU_CMD_PAGING_ON => status | MMU_PAGING,
                MMU_CMD_PAGING_OFF => status & !MMU_PAGING,
                MMU_CMD_STALL => status | MMU_STALLED,
                MMU_CMD_END_STALL => status & !MMU_STALLED,
                _ => status,
            };
            self.regs.insert(MMU_STATUS, status);
        }
        self.regs.insert(address, old & stuck | new & !stuck);
        // The power states follow the gate and the idle request.
        let followers: &[u32] = match address {
            PMU_PWR_GATE => &[PMU_PWR_DOMAIN_STATUS],
            PMU_BUS_IDLE_REQUEST => &[PMU_BUS_IDLE_ACK, PMU_BUS_IDLE_STATE],
            _ => &[],
        };
        for &follower in followers {
            if self.stuck != Some(follower) {
                self.regs.insert(follower, new);
            }
        }
    }

    fn delay_us(&mut self, us: u32) {
        self.delayed_us += us;
    }

    fn dma_barrier(&mut self) {}
}

struct MockI2c {
    id: Result<[u8; 2], I2cError>,
    writes: Vec<Vec<u8>>,
    reads: Vec<Vec<u8>>,
}

impl MockI2c {
    fn new(id: Result<[u8; 2], I2cError>) -> Self {
        Self { id, writes: Vec::new(), reads: Vec::new() }
    }
}

impl CameraI2c for MockI2c {
    fn write(&mut self, address: u8, bytes: &[u8]) -> Result<(), I2cError> {
        assert_eq!(address, 0x37);
        self.writes.push(bytes.to_vec());
        Ok(())
    }

    fn write_read(&mut self, address: u8, out: &[u8], input: &mut [u8]) -> Result<(), I2cError> {
        assert_eq!((address, input.len()), (0x37, 1));
        self.reads.push(out.to_vec());
        let id = self.id?;
        input[0] = match out {
            [0x03, 0xf0] => id[0],
            [0x03, 0xf1] => id[1],
            _ => 0,
        };
        Ok(())
    }
}

fn gc2093() -> MockI2c {
    MockI2c::new(Ok([0x20, 0x93]))
}

fn sensor_ready() -> (Camera, MockIo) {
    let (mut camera, mut io) = (Camera::new(), MockIo::new());
    camera.power_on(&mut io, &mut gc2093(), MCLK_27M).unwrap();
    (camera, io)
}

fn receiver_ready() -> (Camera, MockIo) {
    let (mut camera, mut io) = sensor_ready();
    camera.start_receiver(&mut io, RECEIVER).unwrap();
    (camera, io)
}

fn config(frames: u32) -> CaptureConfig {
    CaptureConfig {
        layout: FrameLayout::unpadded(FrameSize::Full1080, PixelFormat::Raw10In16),
        buffers: [
            DmaRange { start: WINDOW.start, len: LEN_1080 },
            DmaRange { start: WINDOW.start + LEN_1080, len: LEN_1080 },
        ],
        window: WINDOW,
        frames,
    }
}

fn capturing(frames: u32) -> (Camera, MockIo) {
    let (mut camera, mut io) = receiver_ready();
    camera.enable_paging(&mut io, TABLE).unwrap();
    camera.arm(&mut io, &config(frames)).unwrap();
    (camera, io)
}

fn refused_untouched(io: &mut MockIo, mclk: MclkSource) -> CameraError {
    let mut i2c = gc2093();
    let mut camera = Camera::new();
    let error = camera.power_on(io, &mut i2c, mclk).unwrap_err();
    assert!(io.writes.is_empty() && i2c.writes.is_empty() && i2c.reads.is_empty());
    assert_eq!(camera.phase(), Phase::Off);
    error
}

#[test]
fn unsafe_pad_voltage_writes_nothing() {
    // The 3.3 V reset state, 2.5 V, nothing selected, every double selection, and 1.8 V in test mode.
    for (low, high) in
        [(0, 0x40), (0x2000, 0), (0, 0), (0x40, 0x40), (0x2040, 0), (0x2000, 0x40), (0x2040, 0x40), (0x54, 0x20ab)]
    {
        let mut io = MockIo::new();
        io.regs.insert(PMU_GRF_VSEL_LOW, low);
        io.regs.insert(PMU_GRF_VSEL_3V3, high);
        let error = CameraError::UnsafeIoVoltage { low, high };
        assert_eq!(refused_untouched(&mut io, MCLK_27M), error);
        assert_eq!(Camera::new().probe_stop_state(&mut io, RECEIVER), Err(error));
        assert!(io.writes.is_empty());
    }
    // The same bits as the robot's loader leaves them, without the test mode.
    let mut io = MockIo::new();
    io.regs.extend([(PMU_GRF_VSEL_LOW, 0x54), (PMU_GRF_VSEL_3V3, 0xab)]);
    Camera::new().power_on(&mut io, &mut gc2093(), MCLK_27M).unwrap();
}

#[test]
fn vccio5_bits_do_not_decide_the_camera_voltage() {
    let mut io = MockIo::new();
    io.regs.insert(PMU_GRF_VSEL_LOW, VCCIO6_1V8 | bit(12));
    io.regs.insert(PMU_GRF_VSEL_3V3, bit(5));
    Camera::new().power_on(&mut io, &mut gc2093(), MCLK_27M).unwrap();
}

#[test]
fn power_domain_off_or_idle_and_wrong_gpll_write_nothing() {
    for (address, value) in PD_VI_STOPPED {
        let mut io = MockIo::new();
        io.regs.insert(address, value);
        assert_eq!(refused_untouched(&mut io, MCLK_27M), CameraError::PowerDomainOff);
    }
    let wrong = MclkSource::Gpll27Mhz { gpll_hz: 1_200_000_000 };
    assert_eq!(refused_untouched(&mut MockIo::new(), wrong), CameraError::GpllRate(1_200_000_000));
}

#[test]
fn power_domain_lost_later_stops_every_step() {
    const OFF: CameraError = CameraError::PowerDomainOff;
    for (address, value) in PD_VI_STOPPED {
        let lose_power = |io: &mut MockIo| {
            io.regs.insert(address, value);
            io.writes.clear();
        };
        let (mut camera, mut io) = sensor_ready();
        lose_power(&mut io);
        assert_eq!(camera.start_receiver(&mut io, RECEIVER), Err(OFF));
        assert!(io.writes.is_empty());

        let (mut camera, mut io) = receiver_ready();
        lose_power(&mut io);
        assert_eq!(camera.receiver_errors(&mut io), Err(OFF));
        assert_eq!(camera.enable_paging(&mut io, TABLE), Err(OFF));
        assert_eq!(camera.arm(&mut io, &config(1)), Err(OFF));
        assert_eq!(camera.stop_receiver(&mut io), Err(OFF));
        assert!(io.writes.is_empty());

        let (mut camera, mut io) = capturing(4);
        lose_power(&mut io);
        assert_eq!(camera.service(&mut io), Err(OFF));
        assert_eq!(camera.receiver_errors(&mut io), Err(OFF));
        let mut irq = MockIrq::new(&io, &[bit(8)]);
        assert_eq!(camera.wait_event(&mut io, &mut irq, 0), Err(OFF));
        assert_eq!(camera.stop(&mut io, &mut irq, 0), Err(OFF));
        assert_eq!(camera.abort(&mut io), Err(OFF));
        assert_eq!((camera.phase(), io.writes.len()), (Phase::Capturing, 0));

        let (mut camera, mut io) = capturing(4);
        camera.abort(&mut io).unwrap();
        lose_power(&mut io);
        assert_eq!(camera.retire(&mut io, RetirementEvidence::DocumentedIdle), Err(OFF));
        assert_eq!(camera.hardware_buffers(), Some(config(4).buffers));
        assert!(io.writes.is_empty());
    }
}

#[test]
fn unidentified_sensor_is_never_written_and_is_powered_down() {
    let cases = [
        (Ok([0x20, 0x53]), CameraError::WrongChipId(0x2053)),
        (Ok([0x93, 0x20]), CameraError::WrongChipId(0x9320)),
        (Err(I2cError::Nack), CameraError::I2c(I2cError::Nack)),
    ];
    for (id, expected) in cases {
        let (mut camera, mut io, mut i2c) = (Camera::new(), MockIo::new(), MockI2c::new(id));
        assert_eq!(camera.power_on(&mut io, &mut i2c, MCLK_27M), Err(expected));
        assert_eq!(camera.write_sensor(&mut i2c, 0x0003, 1), Err(CameraError::WrongPhase(Phase::Off)));
        assert!(i2c.writes.is_empty());
        assert_eq!(io.get(GPIO3_DATA_H) & PIN_PWDN, 0);
        assert_eq!(io.get(GPIO4_DATA_H) & PIN_RESET, 0);
        assert_eq!(io.get(CRU_GATE_CSI) & GATE_CIF_OUT, GATE_CIF_OUT);
    }
}

#[test]
fn power_on_sets_pins_and_clock_then_identifies_the_sensor() {
    let (mut camera, mut io, mut i2c) = (Camera::new(), MockIo::new(), gc2093());
    camera.power_on(&mut io, &mut i2c, MCLK_27M).unwrap();
    assert_eq!(i2c.reads, [[0x03, 0xf0], [0x03, 0xf1]]);
    assert!(i2c.writes.is_empty());
    assert_eq!(io.get(0xfdc6_006c), 0x11);
    assert_eq!(io.get(0xfdc6_0070), 0x01);
    assert_eq!(io.get(0xfdc6_0300), 0x4000);
    assert_eq!((io.get(GPIO3_DIR_H), io.get(GPIO4_DIR_H)), (0x40, 0x02));

    let clock = io.position(0xfdd2_018c, 0xff00_2b00);
    let clock_on = io.position(0xfdd2_034c, 0x0100_0000);
    let operating = io.position(0xfe76_0004, 0x0040_0040);
    let released = io.position(0xfe77_0004, 0x0002_0002);
    assert!(io.position(0xfe77_0004, 0x0002_0000) < io.position(0xfe77_000c, 0x0002_0002));
    assert!(clock < clock_on && clock_on < operating && operating < released);

    camera.write_sensor(&mut i2c, 0x1234, 0x56).unwrap();
    assert_eq!(i2c.writes, [[0x12, 0x34, 0x56]]);
    camera.power_off(&mut io).unwrap();
    assert_eq!(camera.phase(), Phase::Off);
}

#[test]
fn receiver_programs_phy_and_host_in_order() {
    let (camera, io) = receiver_ready();
    assert_eq!(camera.phase(), Phase::ReceiverReady);
    assert_eq!(io.get(CRU_CLKSEL_VI), 0x4000);
    assert_eq!((io.get(CRU_GATE_VI), io.get(CRU_RESET_VI), io.get(CRU_RESET_PHY)), (0, 0, 0));
    assert!(io.writes.contains(&(0xfdc6_0344, 0x1880_0000)));
    assert!(io.writes.contains(&(0xfdc6_0340, 0x01f0_0130)));
    for address in [0xfe87_0160, 0xfe87_01e0, 0xfe87_0260] {
        assert_eq!(io.get(address), 0x10);
    }
    assert_eq!((io.get(0xfe87_0000), io.get(0xfe87_0080), io.get(0xfe87_0128)), (0x4d, 1, 0x30));
    assert_eq!((io.get(0xfdfb_0004), io.get(0xfdfb_0010)), (1, 1));
    // The VICAP selects the data type, not the host.
    assert!(io.writes.iter().all(|write| write.0 != 0xfdfb_0018));
    assert!(io.position(HOST_RUN, 0) < io.position(HOST_LANES, 1));
    assert!(io.position(HOST_LANES, 1) < io.position(HOST_RUN, 1));
    assert!(io.position(PHY_SETTLE_CLOCK, 0x10) < io.position(PHY_LANE_ENABLE, 0x4d));
    // The VI bus resets also hold the ISP, and capture stays off.
    assert!(io.writes.iter().all(|&(address, value)| address != CRU_RESET_VI || value >> 16 & 0x7 == 0));
    assert_eq!(io.get(VICAP_CTRL0), 0);
}

#[test]
fn settle_values_follow_the_lane_rate_bands() {
    let table = [(300, 0x08), (399, 0x08), (400, 0x0b), (500, 0x0e), (600, 0x10), (700, 0x12), (800, 0x16), (1000, 0x16)];
    for (rate, value) in table {
        assert_eq!(settle_value(rate), Ok(value));
    }
    for rate in [0, 299, 1001] {
        let (mut camera, mut io) = sensor_ready();
        io.writes.clear();
        let config = ReceiverConfig { lane_mbps: rate, ..RECEIVER };
        assert_eq!(camera.start_receiver(&mut io, config), Err(CameraError::LaneRate(rate)));
        assert!(io.writes.is_empty());
    }
}

#[test]
fn lane_count_waits_for_stopped_lanes() {
    let (mut camera, mut io) = sensor_ready();
    io.regs.insert(HOST_PHY_STATE, bit(4) | bit(10));
    assert_eq!(camera.start_receiver(&mut io, RECEIVER), Err(CameraError::LanesNotStopped(bit(4) | bit(10))));
    assert!(io.writes.iter().all(|&(address, _)| address != HOST_LANES));
    assert_eq!((camera.phase(), io.get(PHY_LANE_ENABLE)), (Phase::SensorReady, 0));

    // A host that reports the PHY state only while it runs.
    let (mut camera, mut io) = sensor_ready();
    io.phy_state_needs_host = true;
    camera.start_receiver(&mut io, RECEIVER).unwrap();
    let host: Vec<_> = io.writes.iter().filter(|write| matches!(write.0, HOST_RUN | HOST_LANES)).copied().collect();
    assert_eq!(host, [(HOST_RUN, 0), (HOST_RUN, 1), (HOST_RUN, 0), (HOST_LANES, 1), (HOST_RUN, 1)]);
}

#[test]
fn lane_count_is_not_set_in_a_running_host() {
    // The write that stops the host again after the fallback is lost, or the one before the first check.
    for needs_host in [true, false] {
        let (mut camera, mut io) = sensor_ready();
        io.phy_state_needs_host = needs_host;
        io.regs.insert(HOST_RUN, u32::from(!needs_host));
        io.latch_host_run = true;
        let error = CameraError::Readback { address: HOST_RUN, expected: 0, found: 1 };
        assert_eq!(camera.probe_stop_state(&mut io, RECEIVER), Err(error));
        assert!(io.writes.iter().all(|write| write.0 != HOST_LANES));
        assert_eq!((camera.phase(), camera.probe_failure()), (Phase::SensorReady, Some(error)));
    }
}

#[test]
fn lost_register_write_is_reported() {
    let (mut camera, mut io) = sensor_ready();
    io.stuck = Some(PHY_LANE_ENABLE);
    let error = CameraError::Readback { address: PHY_LANE_ENABLE, expected: 0x4d, found: 0 };
    assert_eq!(camera.start_receiver(&mut io, RECEIVER), Err(error));
    assert_eq!(camera.phase(), Phase::SensorReady);
}

#[test]
fn unclocked_gpio_is_never_touched() {
    let (mut camera, mut io, mut i2c) = (Camera::new(), MockIo::new(), gc2093());
    io.stuck = Some(CRU_GATE_GPIO);
    let error = CameraError::Readback { address: CRU_GATE_GPIO, expected: 0, found: GATE_GPIO3_GPIO4 };
    assert_eq!(camera.power_on(&mut io, &mut i2c, MCLK_27M), Err(error));
    assert_eq!((camera.phase(), i2c.reads.len()), (Phase::Off, 0));
    assert_eq!(io.writes, [(CRU_GATE_GPIO, GATE_GPIO3_GPIO4 << 16)]);
}

#[test]
fn failed_clock_or_reset_undoes_only_its_own_stages() {
    let closed = [(CRU_GATE_VI, GATE_VICAP), (CRU_GATE_CSI, GATE_CSI_HOST), (CRU_GATE_PHY, GATE_PHY)];
    let failures = [(CRU_GATE_VI, 1), (CRU_GATE_CSI, 2), (CRU_GATE_PHY, 3), (CRU_CLKSEL_VI, 3), (CRU_RESET_VI, 3)];
    for (address, stages) in failures {
        let (mut camera, mut io) = sensor_ready();
        io.writes.clear();
        io.stuck = Some(address);
        let result = camera.start_receiver(&mut io, RECEIVER);
        assert!(matches!(result, Err(CameraError::Readback { address: found, .. }) if found == address));
        assert_eq!(camera.phase(), Phase::SensorReady);
        // Only the clock controller was written, and only the stages that were reached. The lanes of a PHY
        // that is clocked and out of reset are turned off.
        let others: Vec<_> = io.writes.iter().filter(|write| write.0 >> 16 != 0xfdd2).copied().collect();
        let phy_reached = stages == 3 && address != CRU_GATE_PHY;
        assert_eq!(others, if phy_reached { std::vec![(PHY_LANE_ENABLE, 0)] } else { Vec::new() });
        for (index, (register, gate)) in closed.into_iter().enumerate() {
            assert_eq!(io.get(register) & gate, gate);
            assert_eq!(io.writes.contains(&(register, gate << 16 | gate)), index < stages);
        }
        io.stuck = None;
        camera.start_receiver(&mut io, RECEIVER).unwrap();
    }
}

#[test]
fn stop_receiver_turns_paging_off_first() {
    let (mut camera, mut io) = receiver_ready();
    camera.enable_paging(&mut io, TABLE).unwrap();
    for (stuck, error, phase) in [
        (MMU_COMMAND, CameraError::MmuNotReady(MMU_PAGING), Phase::ReceiverReady),
        (
            CRU_RESET_VI,
            CameraError::Readback { address: CRU_RESET_VI, expected: RESET_RECEIVER, found: 0 },
            Phase::ReceiverStopping,
        ),
    ] {
        io.stuck = Some(stuck);
        assert_eq!(camera.stop_receiver(&mut io), Err(error));
        assert_eq!((camera.phase(), io.get(CRU_GATE_VI) & GATE_VICAP), (phase, 0));
        assert_eq!(camera.page_table(), Some(TABLE));
    }
    assert_eq!(io.get(MMU_STATUS), 0);
    io.stuck = None;
    camera.stop_receiver(&mut io).unwrap();
    assert_eq!((camera.phase(), io.get(CRU_GATE_VI) & GATE_VICAP), (Phase::SensorReady, GATE_VICAP));
    assert_eq!(camera.page_table(), None);
}

#[test]
fn partial_reset_is_completed_without_touching_a_block_in_reset() {
    // The reset bits that do not take: the host's, the VICAP's, and one of the VICAP's five.
    for missing in [RESET_CSI_HOST, RESET_VICAP, bit(7)] {
        let (mut camera, mut io) = receiver_ready();
        camera.enable_paging(&mut io, TABLE).unwrap();
        (io.stuck, io.stuck_bits) = (Some(CRU_RESET_VI), missing);
        let found = RESET_RECEIVER & !missing;
        let error = CameraError::Readback { address: CRU_RESET_VI, expected: RESET_RECEIVER, found };
        assert_eq!(camera.stop_receiver(&mut io), Err(error));
        io.writes.clear();
        assert_eq!(camera.stop_receiver(&mut io), Err(error));
        assert_eq!(io.get(CRU_GATE_VI) & GATE_VICAP, 0);

        let stopping = CameraError::WrongPhase(Phase::ReceiverStopping);
        assert_eq!(camera.receiver_errors(&mut io), Err(stopping));
        assert_eq!(camera.enable_paging(&mut io, TABLE), Err(stopping));
        assert_eq!(camera.arm(&mut io, &config(1)), Err(stopping));

        io.stuck = None;
        camera.stop_receiver(&mut io).unwrap();
        assert!(io.writes.iter().all(|write| write.0 >> 16 == 0xfdd2));
        assert_eq!((camera.phase(), io.get(CRU_RESET_VI)), (Phase::SensorReady, RESET_RECEIVER));
        assert_eq!(io.get(CRU_GATE_VI) & GATE_VICAP, GATE_VICAP);
        camera.start_receiver(&mut io, RECEIVER).unwrap();
    }
}

#[test]
fn lost_end_of_stall_is_reported_and_repeated() {
    let (mut camera, mut io) = receiver_ready();
    camera.enable_paging(&mut io, TABLE).unwrap();
    io.lost = Some((MMU_COMMAND, MMU_CMD_END_STALL));
    // The second call finds paging off already, but the MMU still stalled.
    for _ in 0..2 {
        assert_eq!(camera.stop_receiver(&mut io), Err(CameraError::MmuNotReady(MMU_STALLED)));
        assert_eq!((camera.phase(), io.get(CRU_RESET_VI)), (Phase::ReceiverReady, 0));
    }
    io.lost = None;
    camera.stop_receiver(&mut io).unwrap();
    assert_eq!((camera.phase(), io.get(MMU_STATUS)), (Phase::SensorReady, 0));
}

#[test]
fn paging_with_a_fault_is_not_accepted() {
    let (mut camera, mut io) = receiver_ready();
    io.regs.insert(MMU_STATUS, MMU_FAULT);
    let error = CameraError::MmuNotReady(MMU_PAGING | MMU_FAULT);
    assert_eq!(camera.enable_paging(&mut io, TABLE), Err(error));
    assert_eq!(camera.arm(&mut io, &config(1)), Err(error));
}

#[test]
fn arm_failure_after_the_first_address_quarantines_the_buffers() {
    let [address0, address1] = VICAP_FRAME_ADDR;
    let [stride0, stride1] = VICAP_FRAME_STRIDE;
    for stuck in [address0, stride0, address1, stride1, VICAP_CTRL1, VICAP_INTEN, VICAP_CTRL0] {
        let (mut camera, mut io) = receiver_ready();
        camera.enable_paging(&mut io, TABLE).unwrap();
        io.stuck = Some(stuck);
        let result = camera.arm(&mut io, &config(1));
        assert!(matches!(result, Err(CameraError::Readback { address, .. }) if address == stuck));
        assert_eq!((camera.phase(), camera.hardware_buffers()), (Phase::Quarantined, Some(config(1).buffers)));
        assert_eq!((io.get(VICAP_CTRL0) & CTRL0_ENABLE, io.get(MMU_STATUS)), (0, MMU_PAGING));
    }
}

#[test]
fn failed_retire_keeps_the_quarantine() {
    for evidence in [RetirementEvidence::DocumentedIdle, RetirementEvidence::ResetShownToDrain] {
        let (mut camera, mut io) = capturing(4);
        camera.abort(&mut io).unwrap();
        for (stuck, error) in [
            (CRU_RESET_VI, CameraError::Readback { address: CRU_RESET_VI, expected: RESET_RECEIVER, found: 0 }),
            (MMU_COMMAND, CameraError::MmuNotReady(MMU_PAGING)),
        ] {
            io.stuck = Some(stuck);
            assert_eq!(camera.retire(&mut io, evidence), Err(error));
            assert_eq!((camera.phase(), camera.hardware_buffers()), (Phase::Quarantined, Some(config(4).buffers)));
            assert_eq!((io.get(MMU_STATUS), io.get(CRU_GATE_VI) & GATE_VICAP), (MMU_PAGING, 0));
        }
        io.stuck = None;
        assert_eq!(camera.retire(&mut io, evidence), Ok(config(4).buffers));
        assert_eq!((camera.phase(), io.get(MMU_STATUS)), (Phase::SensorReady, 0));
    }
}

#[test]
fn leftover_paging_is_turned_off_and_capture_needs_its_own_table() {
    let (mut camera, mut io) = sensor_ready();
    io.regs.insert(MMU_STATUS, MMU_PAGING);
    camera.start_receiver(&mut io, RECEIVER).unwrap();
    assert_eq!(io.get(MMU_STATUS) & (MMU_PAGING | MMU_STALLED), 0);
    io.writes.clear();
    assert_eq!(camera.arm(&mut io, &config(1)), Err(CameraError::MmuNotReady(0)));

    camera.enable_paging(&mut io, TABLE).unwrap();
    io.writes.clear();
    io.regs.insert(MMU_TABLE, TABLE + 0x1000);
    assert_eq!(camera.arm(&mut io, &config(1)), Err(CameraError::MmuNotReady(MMU_PAGING)));
    io.regs.insert(MMU_TABLE, TABLE);
    io.regs.insert(HOST_PHY_STATE, bit(8));
    assert_eq!(camera.arm(&mut io, &config(1)), Err(CameraError::LanesNotStopped(bit(8))));
    assert!(io.writes.is_empty());
}

#[test]
fn arm_programs_both_frames_and_enables_capture_last() {
    let (camera, io) = capturing(4);
    assert_eq!(camera.phase(), Phase::Capturing);
    assert_eq!((io.get(0xfdfe_00a4), io.get(0xfdfe_00a8)), (WINDOW.start, WINDOW.start + LEN_1080));
    assert_eq!((io.get(0xfdfe_00b4), io.get(0xfdfe_00b8)), (3840, 3840));
    assert_eq!(io.get(0xfdfe_0084), 0x0438_0780);
    assert_eq!(io.get(0xfdfe_0124), 0x001d_0303);
    assert_eq!(io.writes.last(), Some(&(0xfdfe_0080, 0x0000_ac03)));

    let (mut camera, mut io) = receiver_ready();
    camera.enable_paging(&mut io, TABLE).unwrap();
    let layout = FrameLayout::unpadded(FrameSize::Hd720, PixelFormat::Raw10Packed);
    camera.arm(&mut io, &CaptureConfig { layout, ..config(1) }).unwrap();
    assert_eq!((io.get(VICAP_CTRL1), io.get(VICAP_FRAME_STRIDE[0])), (0x02d0_0500, 1600));
    assert_eq!(io.get(VICAP_CTRL0), 0xac43);
}

#[test]
fn frame_extents_match_the_specification() {
    let extent = |format, stride| FrameLayout { size: FrameSize::Full1080, format, stride }.extent();
    assert_eq!(extent(PixelFormat::Raw10In16, 3840), Ok(4_147_200));
    assert_eq!(extent(PixelFormat::Raw10In16, 3904), Ok(4_216_256));
    assert_eq!(extent(PixelFormat::Raw10Packed, 2400), Ok(2_592_000));
    for stride in [0, 3832, 3844, 0x10_0000] {
        assert_eq!(extent(PixelFormat::Raw10In16, stride), Err(BufferError::Stride));
    }
}

#[test]
fn bad_buffers_never_reach_the_hardware() {
    let (mut camera, mut io) = receiver_ready();
    camera.enable_paging(&mut io, TABLE).unwrap();
    io.writes.clear();
    let first = DmaRange { start: WINDOW.start, len: LEN_1080 };
    let at = |start| DmaRange { start, len: LEN_1080 };
    let end = WINDOW.start + WINDOW.len;
    let cases = [
        (at(first.start + LEN_1080 + 8), BufferError::Misaligned),
        (DmaRange { len: LEN_1080 + 8, ..at(first.start + LEN_1080) }, BufferError::Misaligned),
        (DmaRange { len: LEN_1080 - 64, ..at(first.start + LEN_1080) }, BufferError::TooSmall),
        (at(first.start + LEN_1080 - 64), BufferError::Overlap),
        (first, BufferError::Overlap),
        (at(first.start - 64), BufferError::OutsideWindow),
        (at(end - LEN_1080 + 64), BufferError::OutsideWindow),
        (at(0xffff_ffc0), BufferError::OutsideWindow),
    ];
    for (second, expected) in cases {
        let bad = CaptureConfig { buffers: [first, second], ..config(1) };
        assert_eq!(camera.arm(&mut io, &bad), Err(CameraError::Buffer(expected)));
    }
    let past_4g = CaptureConfig { window: DmaRange { start: WINDOW.start, len: 0xffff_ffc0 }, ..config(1) };
    assert_eq!(camera.arm(&mut io, &past_4g), Err(CameraError::Buffer(BufferError::OutsideWindow)));
    assert_eq!(camera.arm(&mut io, &config(0)), Err(CameraError::NoFrames));
    assert!(io.writes.is_empty());
}

#[test]
fn service_counts_frames_and_acknowledges_only_clearable_bits() {
    let (mut camera, mut io) = capturing(3);
    let mut service = |io: &mut MockIo, bits: u32| {
        io.regs.insert(VICAP_INTSTAT, bits);
        let event = camera.service(io).unwrap();
        (event.ended, event.bad, event.complete, camera.stats().unwrap().consecutive_bad)
    };
    assert_eq!(service(&mut io, 0), (EndedFrames::None, false, false, 0));
    // An acknowledge writes 0 to the plain line interrupt bit 21, which clears it.
    assert_eq!(service(&mut io, bit(0) | bit(8) | bit(21)), (EndedFrames::One(0), false, false, 0));
    assert_eq!(io.writes.last(), Some(&(VICAP_INTSTAT, bit(0) | bit(8))));
    assert_eq!(io.get(VICAP_INTSTAT), 0);
    // An error before the frame's end marks that frame.
    assert_eq!(service(&mut io, bit(16)), (EndedFrames::None, false, false, 0));
    assert_eq!(service(&mut io, bit(9)), (EndedFrames::One(1), true, false, 1));
    assert_eq!(service(&mut io, bit(8)), (EndedFrames::One(0), false, true, 0));
    // The same frame twice in a row, then both at once.
    assert_eq!(service(&mut io, bit(8)), (EndedFrames::One(0), true, true, 1));
    assert_eq!(service(&mut io, bit(8) | bit(9)), (EndedFrames::Both, true, true, 3));
    assert_eq!(camera.stats(), Some(CaptureStats { frames: 6, bad_frames: 4, consecutive_bad: 3 }));
}

#[test]
fn mmu_fault_halts_the_dma_and_keeps_the_containment() {
    for status in [MMU_PAGING | MMU_FAULT, 0] {
        let (mut camera, mut io) = capturing(4);
        io.regs.insert(MMU_STATUS, status);
        io.writes.clear();
        assert_eq!(camera.service(&mut io), Err(CameraError::MmuFault(status)));
        assert_eq!((camera.phase(), io.get(VICAP_CTRL0) & CTRL0_ENABLE), (Phase::Quarantined, 0));
        assert_eq!(camera.hardware_buffers(), Some(config(4).buffers));
        assert!(io.writes.iter().all(|&(address, _)| !matches!(address, MMU_COMMAND | MMU_TABLE | CRU_RESET_VI)));
    }
}

#[test]
fn page_table_change_during_a_capture_halts_the_dma() {
    let (mut camera, mut io) = capturing(4);
    io.regs.insert(MMU_TABLE, TABLE + 0x1000);
    assert_eq!(camera.service(&mut io), Err(CameraError::MmuFault(MMU_PAGING)));
    assert_eq!((camera.phase(), io.get(VICAP_CTRL0) & CTRL0_ENABLE), (Phase::Quarantined, 0));
    assert_eq!(camera.hardware_buffers(), Some(config(4).buffers));
}

#[test]
fn stop_waits_for_the_frame_then_quarantines_until_retired() {
    let (mut camera, mut io) = capturing(4);
    let mut irq = MockIrq::new(&io, &[bit(0), bit(8)]);
    io.writes.clear();
    (io.delayed_us, irq.timeouts) = (0, Vec::new());
    assert_eq!(camera.stop(&mut io, &mut irq, 33_333), Ok(true));
    assert_eq!(camera.stats().unwrap().frames, 1);
    // It sleeps for the interrupt and never in a delay loop.
    assert_eq!((io.delayed_us, irq.timeouts), (0, std::vec![16_666_500; 2]));
    let halted = [
        (VICAP_INTSTAT, bit(0)),
        (VICAP_INTSTAT, bit(8)),
        (VICAP_CTRL0, 0xac02),
        (VICAP_INTEN, 0),
        (VICAP_MIPI_CTRL, bit(16)),
        (HOST_RUN, 0),
        (PHY_LANE_ENABLE, 0),
    ];
    assert_eq!(io.writes, halted);

    // Nothing but evidence of retirement leaves the quarantine.
    let quarantined = CameraError::WrongPhase(Phase::Quarantined);
    assert_eq!(camera.arm(&mut io, &config(1)), Err(quarantined));
    assert_eq!(camera.start_receiver(&mut io, RECEIVER), Err(quarantined));
    assert_eq!(camera.stop_receiver(&mut io), Err(quarantined));
    assert_eq!(camera.power_off(&mut io), Err(quarantined));
    assert_eq!(camera.hardware_buffers(), Some(config(4).buffers));
    assert_eq!(io.writes, halted);

    assert_eq!(camera.retire(&mut io, RetirementEvidence::DocumentedIdle), Ok(config(4).buffers));
    let reset = io.position(CRU_RESET_VI, 0x8f80_8f80);
    assert!(io.position(VICAP_CTRL0, 0xac02) < reset);
    // Paging confines the DMA until the reset, and is off before the clocks stop.
    let unpaged = io.position(MMU_COMMAND, MMU_CMD_PAGING_OFF);
    assert!(reset < unpaged && unpaged < io.position(CRU_GATE_VI, 0x0e00_0e00));
    assert_eq!(io.get(MMU_STATUS), 0);
    // The bus clocks that the ISP shares keep running.
    assert_eq!(io.get(CRU_GATE_VI) & GATE_VI_BUS, 0);
    assert_eq!((camera.phase(), camera.hardware_buffers()), (Phase::SensorReady, None));

    // A second capture needs its paging set up again.
    camera.start_receiver(&mut io, RECEIVER).unwrap();
    assert_eq!(camera.arm(&mut io, &config(1)), Err(CameraError::MmuNotReady(0)));
}

#[test]
fn stop_without_frames_and_abort_are_bounded() {
    let (mut camera, mut io) = capturing(4);
    let mut irq = MockIrq::new(&io, &[]);
    assert_eq!(camera.stop(&mut io, &mut irq, 33_333), Ok(false));
    assert_eq!(camera.phase(), Phase::Quarantined);
    // Two frame times in all.
    assert_eq!(irq.timeouts.iter().sum::<u64>(), 2 * 33_333_000);

    let (mut camera, mut io) = capturing(4);
    camera.abort(&mut io).unwrap();
    assert_eq!(camera.phase(), Phase::Quarantined);
    assert_eq!(io.get(VICAP_CTRL0) & CTRL0_ENABLE, 0);
}

#[test]
fn receiver_errors_are_told_apart() {
    let (camera, mut io) = receiver_ready();
    assert!(!camera.receiver_errors(&mut io).unwrap().any());
    io.regs.insert(HOST_ERRORS2, bit(4));
    let errors = camera.receiver_errors(&mut io).unwrap();
    assert!(errors.any() && errors.suggests_wrong_settle() && !errors.suggests_wrong_lane_count());
    io.regs.insert(HOST_ERRORS2, 0);
    io.regs.insert(HOST_ERRORS1, bit(24) | bit(28));
    let errors = camera.receiver_errors(&mut io).unwrap();
    assert!(errors.suggests_wrong_lane_count() && !errors.suggests_wrong_settle());
}

#[test]
fn frames_are_awaited_by_interrupt() {
    let (mut camera, mut io) = capturing(2);
    let mut irq = MockIrq::new(&io, &[bit(0), bit(0) | bit(8), bit(16), bit(9), 0]);
    io.delayed_us = 0;
    let mut wait = |camera: &mut Camera, io: &mut MockIo| camera.wait_event(io, &mut irq, 50_000_000);
    let event = |ended, bad, complete, status| Ok(FrameEvent { ended, bad, complete, status });
    assert_eq!(wait(&mut camera, &mut io), event(EndedFrames::None, false, false, bit(0)));
    assert_eq!(wait(&mut camera, &mut io), event(EndedFrames::One(0), false, false, bit(0) | bit(8)));
    assert_eq!(wait(&mut camera, &mut io), event(EndedFrames::None, false, false, bit(16)));
    assert_eq!(wait(&mut camera, &mut io), event(EndedFrames::One(1), true, true, bit(9)));
    assert_eq!(wait(&mut camera, &mut io), Err(CameraError::Deadline));
    assert_eq!((camera.phase(), io.delayed_us), (Phase::Capturing, 0));

    // A frame without an interrupt is counted, but not taken for a working line.
    let mut irq = MockIrq { connected: false, ..MockIrq::new(&io, &[bit(8)]) };
    assert_eq!(camera.wait_event(&mut io, &mut irq, 1), Err(CameraError::InterruptMissing(bit(8))));
    assert_eq!((camera.phase(), camera.stats().unwrap().frames), (Phase::Capturing, 3));

    // The MMU's interrupt is masked, so its fault shows at the deadline at the latest.
    io.regs.insert(MMU_STATUS, MMU_PAGING | MMU_FAULT);
    assert_eq!(camera.wait_event(&mut io, &mut irq, 1), Err(CameraError::MmuFault(MMU_PAGING | MMU_FAULT)));
    assert_eq!(camera.wait_event(&mut io, &mut irq, 1), Err(CameraError::WrongPhase(Phase::Quarantined)));
}

#[test]
fn repeated_errors_ask_for_a_restart() {
    // Every kind of error on two frames in a row, then a good capture after stop and start.
    for error in [bit(16), bit(18), bit(19), bit(20)] {
        let (mut camera, mut io) = capturing(9);
        let mut irq = MockIrq::new(&io, &[bit(8) | error, bit(9) | error, 0, 0, 0, 0]);
        for restart in [false, true] {
            assert!(camera.wait_event(&mut io, &mut irq, 1).unwrap().bad);
            assert_eq!(camera.stats().unwrap().needs_restart(), restart);
        }
        camera.stop(&mut io, &mut irq, 1).unwrap();
        camera.retire(&mut io, RetirementEvidence::DocumentedIdle).unwrap();
        camera.start_receiver(&mut io, RECEIVER).unwrap();
        camera.enable_paging(&mut io, TABLE).unwrap();
        camera.arm(&mut io, &config(1)).unwrap();
        irq.arrivals = std::vec![bit(8)];
        assert_eq!(camera.wait_event(&mut io, &mut irq, 1), Ok(FrameEvent { ended: EndedFrames::One(0), bad: false, complete: true, status: bit(8) }));
        assert_eq!(camera.stats(), Some(CaptureStats { frames: 1, bad_frames: 0, consecutive_bad: 0 }));
    }
}
