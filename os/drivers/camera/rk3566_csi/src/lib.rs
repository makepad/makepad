//! Raw capture on the RK3566: GC2093 sensor, CSI D-PHY, CSI host and VICAP DMA.
//!
//! Written from the specification `rk3566.rk3566-csi-gc2093` (`os/docs/hw/rk3566/`). Its open
//! questions are limits of this driver, not guesses in it:
//!
//! - What the sensor's stream registers do when written is not established, so [`Gc2093`] refuses to stream.
//!   [`Gc2093Minimal`] is the bring-up's experiment that is to settle it. Another [`SensorControl`] plugs in
//!   without a change to the driver.
//! - No capture has confirmed the page table's entry flags. [`FrameRing`] maps its two buffers between
//!   unmapped guard pages, and [`Camera::arm`] refuses to capture while paging is off or uses another table.
//! - When a new frame address takes effect is unknown, so the two addresses never change during a
//!   capture and no buffer leaves it.
//! - Nothing yet proves that the DMA has finished after a stop. The buffers stay quarantined until
//!   the caller has [`RetirementEvidence`]. [`FrameRing::rearm`] needs none: it starts the next capture into
//!   the same two buffers, and the MMU confines the VICAP to them all the time.
//!
//! The order of use: [`survey`], which only reads, [`Camera::power_up_domain`], [`Camera::power_on`],
//! [`Camera::start_receiver`], [`FrameRing::arm`], [`Camera::start_stream`], [`Camera::wait_event`] per
//! interrupt, [`Camera::stop_stream`], [`Camera::stop`] or [`Camera::abort`], [`FrameRing::reclaim`],
//! [`raw10_to_nv12`] or [`raw10_to_rgb8`], [`Camera::power_off`], [`Camera::power_down_domain`]. Without the
//! evidence for a reclaim, [`Camera::hold_sensor`] ends it, and the buffers stay the hardware's. Within the
//! domain's power, [`Camera::probe_chip_id`] tests the sensor alone and [`Camera::probe_stop_state`] the receiver.
//!
//! For live pictures, [`Camera::next_frame`] waits for a frame that has just ended. The caller copies it while the
//! VICAP fills the other buffer, [`raw10_to_nv12_copied`], and then asks [`Camera::is_frame_whole`]. After a stop
//! and [`Camera::hold_sensor`], [`Camera::power_on`] and [`FrameRing::rearm`] go on.
#![no_std]
#![forbid(unsafe_code)]

#[cfg(test)]
extern crate std;

mod convert;
mod exposure;
mod frame;
mod iommu;
mod power;
mod regs;
mod ring;
mod sensor;
mod survey;
#[cfg(test)]
mod tests;

pub use frame::{check_buffers, BufferError, DmaRange, FrameLayout, FrameSize, PixelFormat};
pub use convert::{
    raw10_to_nv12, raw10_to_nv12_copied, raw10_to_rgb8, BayerOrder, Conversion, ConvertError, Correction, Nv12Layout, OutputSize, PackedRaw10Order,
    BLOCK_LINES,
};
pub use exposure::{AutoExposure, Meter};
pub use iommu::{DteTable, FrameMap, MapError, PhysRange, PteTable, TableMemory, CAPTURE_IOVA, DRAM_END, PAGE_SIZE};
pub use ring::{FrameDescriptor, FrameRing};
pub use sensor::{
    CameraI2c, Gc2093, Gc2093Minimal, I2cError, SensorControl, StreamRequirements, EXPOSURE_MAX, EXPOSURE_MIN, GC2093_ADDRESS,
    GC2093_CHIP_ID, START_EXPOSURE,
};
pub use survey::{survey, PhySurvey, PhyUnread, Survey};

use regs::*;

/// The GPLL rate that the 27 MHz sensor clock is divided from.
pub const GPLL_HZ: u32 = 1_188_000_000;

/// Where the sensor's clock comes from. A sensor configuration holds for one of these rates only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MclkSource {
    /// The crystal itself. The chip ID was read with it on our robot.
    Osc24Mhz,
    /// The GPLL / 44, the rate of the stock system. `gpll_hz` is the GPLL's rate read from the clock
    /// controller, and must be [`GPLL_HZ`].
    Gpll27Mhz { gpll_hz: u32 },
}

impl MclkSource {
    pub const fn hz(self) -> u32 {
        match self {
            Self::Osc24Mhz => 24_000_000,
            Self::Gpll27Mhz { .. } => 27_000_000,
        }
    }

    /// The source and divider fields of the clock selector.
    fn selection(self) -> Result<u32, CameraError> {
        match self {
            Self::Osc24Mhz => Ok(CLKSEL_CIF_OUT_24M),
            Self::Gpll27Mhz { gpll_hz: GPLL_HZ } => Ok(CLKSEL_CIF_OUT_27M),
            Self::Gpll27Mhz { gpll_hz } => Err(CameraError::GpllRate(gpll_hz)),
        }
    }
}

/// Polls of a hardware state, 100 us apart: 10 ms in all.
const STATE_POLLS: u32 = 100;
const STATE_POLL_US: u32 = 100;
const RESET_US: u32 = 10;

/// The reads of the chip ID that gate 1 asks for.
pub const ID_READS: u32 = 100;
/// The VICAP's interrupt: SPI 146, level-high. Its MMU shares the line, with its own interrupts masked.
pub const VICAP_INTID: u32 = 178;

/// 32-bit register access at physical addresses, and the platform's delay and barrier.
pub trait CameraMmio {
    fn read32(&mut self, address: u32) -> u32;
    fn write32(&mut self, address: u32, value: u32);
    fn delay_us(&mut self, us: u32);
    /// Completes all earlier memory writes before any later register write (`dsb sy`).
    fn dma_barrier(&mut self);
}

/// The VICAP's interrupt line, [`VICAP_INTID`]. It is masked at the interrupt controller except during
/// [`Self::wait`].
pub trait VicapIrq {
    /// Unmasks the line and sleeps until its handler has run and `ready`, which reads the VICAP's status, is
    /// true. Sleeps for at most `timeout_ns`. The handler masks the line, as the status stays set until the
    /// driver clears it. The line is masked again on return, also after a timeout.
    ///
    /// Returns whether the handler ran. If only `ready` became true, the interrupt is missing: return false.
    fn wait(&mut self, timeout_ns: u64, ready: impl FnMut() -> bool) -> bool;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CameraError {
    /// VCCIO6 is not set to exactly 1.8 V, or its pads are in test mode. Holds the two selection registers.
    UnsafeIoVoltage { low: u32, high: u32 },
    /// PD_VI is off, or its bus is idled or asked to idle. An access to its blocks could hang the bus.
    PowerDomainOff,
    /// PD_VI or its bus did not reach a state within 1 ms. Holds the register and its value.
    PowerState { address: u32, found: u32 },
    /// The GPLL does not run at [`GPLL_HZ`].
    GpllRate(u32),
    I2c(I2cError),
    WrongChipId(u16),
    WrongPhase(Phase),
    /// No settle value is specified for this lane rate.
    LaneRate(u32),
    /// A lane is not in stop state. Holds the CSI host's PHY state.
    LanesNotStopped(u32),
    Readback { address: u32, expected: u32, found: u32 },
    /// Paging is off, stalled or faulted, or uses another table. Holds the MMU status.
    MmuNotReady(u32),
    /// The MMU faulted, stopped paging or changed its table during a capture. Holds its status. The DMA
    /// is halted, the buffers quarantined.
    MmuFault(u32),
    Buffer(BufferError),
    Map(MapError),
    /// The sensor's stream registers are not established.
    StreamUnknown,
    /// The sensor configuration was made for another clock or receiver setting.
    StreamMismatch(StreamRequirements),
    /// The sensor may still stream. Stop its stream first. If it does not answer, [`Camera::abort`] halts a
    /// capture, and [`Camera::power_off`] resets the sensor.
    Streaming,
    /// A capture of zero frames.
    NoFrames,
    /// The VICAP reported nothing in time. The capture goes on.
    Deadline,
    /// The VICAP reported these events, but no interrupt arrived in time. They are counted, and the capture goes on.
    InterruptMissing(u32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Off,
    /// The sensor is powered, clocked and identified.
    SensorReady,
    /// The PHY and the CSI host receive. Nothing is written to memory.
    ReceiverReady,
    /// Paging is off, but some receiver blocks may be in reset: the end of [`Camera::stop_receiver`] or of
    /// [`Camera::probe_stop_state`] failed. Only [`Camera::stop_receiver`] goes on.
    ReceiverStopping,
    Capturing,
    /// Capture is disabled, but writes to the buffers may still be outstanding.
    Quarantined,
}

/// Whether the sensor's clock lane stops between bursts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClockLane {
    NonContinuous,
    Continuous,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReceiverConfig {
    /// The measured or derived rate of one data lane. The active payload is only a lower bound for it.
    pub lane_mbps: u32,
    pub clock_lane: ClockLane,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CaptureConfig {
    pub layout: FrameLayout,
    pub buffers: [DmaRange; 2],
    /// Encloses every page that the page table maps: reserved memory that holds nothing else.
    pub window: DmaRange,
    /// Frames after which [`FrameEvent::complete`] is set.
    pub frames: u32,
}

/// Why no write to the buffers is outstanding or can still be issued.
///
/// Elapsed time, a DMA end bit or an intact pattern is not evidence. The specification knows of none
/// so far, so a production caller has nothing to pass here yet and must keep the buffers reserved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RetirementEvidence {
    /// A documented idle state of the DMA was read.
    DocumentedIdle,
    /// Both of these were shown on this hardware; one without the other is not evidence:
    ///
    /// - The VICAP reset completes or discards every outstanding write, and no more are issued.
    /// - Paging survives that reset with the capture's own table, and confines the DMA until the last
    ///   of those writes has finished. A reset that turns paging off first would let them escape.
    ResetShownToDrain,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum EndedFrames {
    #[default]
    None,
    One(u8),
    /// The handler was late by a frame: neither buffer is known to be clean.
    Both,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FrameEvent {
    pub ended: EndedFrames,
    /// The frames that ended had an error, or came out of turn.
    pub bad: bool,
    /// The capture has seen all its frames: stop the stream, then call [`Camera::stop`].
    pub complete: bool,
    /// The bits of the VICAP's interrupt status that were acknowledged.
    pub status: u32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CaptureStats {
    pub frames: u32,
    pub bad_frames: u32,
    /// Bad frames since the last good one.
    pub consecutive_bad: u32,
}

impl CaptureStats {
    /// Errors repeat in consecutive frames: stop, reclaim the buffers and start again.
    pub fn needs_restart(self) -> bool {
        self.consecutive_bad >= 2
    }
}

/// What [`Camera::probe_chip_id`] found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChipIdProbe {
    /// The good reads before the first failure.
    pub good: u32,
    /// What ended the probe before [`ID_READS`] good reads.
    pub failure: Option<CameraError>,
}

impl ChipIdProbe {
    pub fn passed(self) -> bool {
        self.good == ID_READS
    }
}

/// What the VICAP's MMU showed when a capture was no longer known to be confined to its buffers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContainmentLoss {
    pub status: u32,
    /// The page table in use.
    pub table: u32,
    /// The device address that faulted, if `status` shows a fault.
    pub address: u32,
}

/// What [`Camera::probe_stop_state`] found. The clock lane and both data lanes were in stop state, before
/// and after the lane count was set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StopState {
    /// The PHY state right before the lane count was set.
    pub before_lane_count: u32,
    /// The running host at the end.
    pub host: HostRegisters,
    /// What the host's register of data IDs 0 to 3 holds after a write of RAW10's. An observation only.
    pub data_ids1_written: u32,
    /// The lanes did not show stop state within 10 ms while the host was held in reset, but did once it
    /// ran. An observation only: the lanes may also just have needed the longer time.
    pub observed_only_with_host_running: bool,
    pub errors: ReceiverErrors,
}

/// The CSI host's registers. Reading them changes nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HostRegisters {
    pub version: u32,
    /// The lane count minus 1.
    pub lanes: u32,
    /// 1 while the host runs.
    pub run: u32,
    pub phy_state: u32,
    /// Data IDs 0 to 3.
    pub data_ids1: u32,
    pub control: u32,
}

/// The levels at the sensor's two control pads, whatever the SoC drives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PinLevels {
    /// High releases the reset.
    pub reset: bool,
    /// High operates the sensor.
    pub pwdn: bool,
}

/// What the VICAP and its MMU show during a capture and after it. Reading it changes nothing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CaptureRegisters {
    /// Events that nobody has acknowledged yet.
    pub interrupt_status: u32,
    /// The sensor's own frame numbers, from the last frame end [31:16] and start [15:0]. They may stay 0.
    pub frame_numbers: u32,
    pub line_counter: u32,
    pub mmu_status: u32,
    /// Means something only if `mmu_status` shows a fault.
    pub mmu_fault_address: u32,
}

/// Where the lanes were found at rest.
#[derive(Clone, Copy)]
struct LanesAtRest {
    before_lane_count: u32,
    /// Seen only with the host running.
    used_running_host: bool,
}

/// The CSI host's raw error registers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReceiverErrors {
    pub errors1: u32,
    pub errors2: u32,
}

impl ReceiverErrors {
    pub fn any(self) -> bool {
        self.errors1 | self.errors2 != 0
    }

    /// Start of transmission lost or damaged on data lane 0 or 1.
    pub fn suggests_wrong_settle(self) -> bool {
        self.errors1 & 0x3 != 0 || self.errors2 & 0x30 != 0
    }

    /// Checksum or header errors.
    pub fn suggests_wrong_lane_count(self) -> bool {
        self.errors1 & 0x1f00_f000 != 0
    }
}

#[derive(Clone, Copy)]
struct Capture {
    buffers: [DmaRange; 2],
    target: u32,
    stats: CaptureStats,
    /// An error was seen since the last frame end.
    error_pending: bool,
    last_ended: Option<u8>,
    /// The buffer of the newest frame, if that frame is good and nothing has been written over it.
    latest_clean: Option<u8>,
    /// Retirement has reset the VICAP: what its registers show from then on is not about this capture.
    reset: bool,
}

/// How far the receiver's bring-up got, and so what a teardown has to undo. It stays valid after a failed
/// teardown, for the next attempt.
#[derive(Clone, Copy, Default)]
struct Teardown {
    /// How many of [`RECEIVER_GATES`] were written.
    gates: usize,
    /// All gates are open, and the resets were used.
    resets: bool,
    /// The host is clocked and out of reset.
    host: bool,
    /// The PHY is clocked and out of reset, and its lanes may be on.
    phy: bool,
}

/// What a probe has to put back.
#[derive(Clone, Copy)]
struct ProbeTeardown {
    receiver: Teardown,
    /// Address, mask and earlier value of each routing register.
    routing: [(u32, u32, u32); 2],
    /// The phase before the probe.
    resume: Phase,
}

const _: () = assert!(!core::mem::needs_drop::<Camera>() && !core::mem::needs_drop::<FrameEvent>());

pub struct Camera {
    phase: Phase,
    page_table: Option<u32>,
    capture: Option<Capture>,
    mclk_hz: u32,
    receiver: Option<ReceiverConfig>,
    /// The sensor's stream was started and not yet stopped.
    streaming: bool,
    containment_loss: Option<ContainmentLoss>,
    /// The teardown of a probe that is not finished yet.
    probe_teardown: Option<ProbeTeardown>,
    probe_failure: Option<CameraError>,
}

impl Default for Camera {
    fn default() -> Self {
        Self::new()
    }
}

impl Camera {
    pub const fn new() -> Self {
        Self {
            phase: Phase::Off,
            page_table: None,
            capture: None,
            mclk_hz: 0,
            receiver: None,
            streaming: false,
            containment_loss: None,
            probe_teardown: None,
            probe_failure: None,
        }
    }

    pub fn phase(&self) -> Phase {
        self.phase
    }

    /// Counts of the running or quarantined capture.
    pub fn stats(&self) -> Option<CaptureStats> {
        self.capture.map(|capture| capture.stats)
    }

    /// The buffers that belong to the hardware: neither read, write, reuse nor free them.
    pub fn hardware_buffers(&self) -> Option<[DmaRange; 2]> {
        self.capture.map(|capture| capture.buffers)
    }

    /// The page table that the VICAP's MMU may still read, also after an error: neither change, reuse nor
    /// free it. Cleared once the capture is retired, or [`Self::disable_paging`] or [`Self::stop_receiver`]
    /// has succeeded. Call that again if it failed.
    pub fn page_table(&self) -> Option<u32> {
        self.page_table
    }

    /// The first sign that the DMA of the last capture may have left its buffers. Kept until the next
    /// capture, also after retirement.
    pub fn containment_loss(&self) -> Option<ContainmentLoss> {
        self.containment_loss
    }

    /// Why the last [`Self::probe_stop_state`] failed before its teardown. If the teardown fails too, the
    /// probe returns that error instead.
    pub fn probe_failure(&self) -> Option<CameraError> {
        self.probe_failure
    }

    /// Turns on PD_VI, which also holds the ISP, and ends its bus idle state. Each state has 1 ms. Writes
    /// nothing if the domain is in use already. What its blocks held before is lost.
    pub fn power_up_domain(&self, io: &mut impl CameraMmio) -> Result<(), CameraError> {
        self.expect(Phase::Off)?;
        power::up(io)
    }

    /// Idles PD_VI's bus and turns the domain off. Each state has 1 ms. A bus that does not go idle keeps its
    /// power. The caller must know that nothing else uses the domain: it also holds the ISP.
    pub fn power_down_domain(&self, io: &mut impl CameraMmio) -> Result<(), CameraError> {
        self.expect(Phase::Off)?;
        power::down(io)
    }

    /// Gate 1: powers the sensor, reads its chip ID up to [`ID_READS`] times and powers it down again. Stops at
    /// the first read that fails. Never writes a sensor register. An error before the first good read is returned
    /// as from [`Self::power_on`].
    pub fn probe_chip_id(
        &mut self,
        io: &mut impl CameraMmio,
        i2c: &mut impl CameraI2c,
        mclk: MclkSource,
    ) -> Result<ChipIdProbe, CameraError> {
        self.power_on(io, i2c, mclk)?;
        let mut probe = ChipIdProbe { good: 1, failure: None };
        while probe.good < ID_READS && probe.failure.is_none() {
            match sensor::identify(&mut Gc2093, i2c) {
                Ok(()) => probe.good += 1,
                Err(error) => probe.failure = Some(error),
            }
        }
        self.power_off(io)?;
        Ok(probe)
    }

    /// Clocks and powers the sensor and proves its identity. Checks the clock's source, the pad voltage
    /// and PD_VI before the first write. Also after [`Self::hold_sensor`]: the capture then stays quarantined.
    pub fn power_on(&mut self, io: &mut impl CameraMmio, i2c: &mut impl CameraI2c, mclk: MclkSource) -> Result<(), CameraError> {
        let is_held = self.phase == Phase::Quarantined && self.mclk_hz == 0;
        if !is_held {
            self.expect(Phase::Off)?;
        }
        let selection = mclk.selection()?;
        check_pad_voltage(io)?;
        check_power_domain(io)?;
        // Without this clock the GPIO registers must not be touched, not even to undo.
        set_masked(io, CRU_GATE_GPIO, GATE_GPIO3_GPIO4, 0)?;
        let result = sensor_on(io, selection).and_then(|()| sensor::identify(&mut Gc2093, i2c));
        match result {
            Ok(()) => {
                if !is_held {
                    self.phase = Phase::SensorReady;
                }
                self.mclk_hz = mclk.hz();
            }
            Err(_) => sensor_off(io),
        }
        result
    }

    /// Holds the sensor in reset and stops its clock, which also ends a stream that cannot be stopped over
    /// I2C. Then stops a receiver that has no capture. If only that fails, go on with [`Self::stop_receiver`].
    pub fn power_off(&mut self, io: &mut impl CameraMmio) -> Result<(), CameraError> {
        if !matches!(self.phase, Phase::SensorReady | Phase::ReceiverReady) {
            return Err(CameraError::WrongPhase(self.phase));
        }
        sensor_off(io);
        check_readback(io, GPIO4_DATA_H, PIN_RESET, 0)?;
        self.streaming = false;
        self.mclk_hz = 0;
        if self.phase == Phase::ReceiverReady {
            self.stop_receiver(io)?;
        }
        self.receiver = None;
        self.phase = Phase::Off;
        Ok(())
    }

    /// Holds the sensor in reset and stops its clock while a halted capture keeps its buffers: for a caller
    /// without [`RetirementEvidence`]. The buffers stay quarantined, mapped and confined.
    pub fn hold_sensor(&mut self, io: &mut impl CameraMmio) -> Result<(), CameraError> {
        self.expect(Phase::Quarantined)?;
        sensor_off(io);
        check_readback(io, GPIO4_DATA_H, PIN_RESET, 0)?;
        self.streaming = false;
        self.mclk_hz = 0;
        Ok(())
    }

    /// Reads one register of the identified sensor.
    pub fn read_sensor(&self, i2c: &mut impl CameraI2c, register: u16) -> Result<u8, CameraError> {
        if self.phase == Phase::Off {
            return Err(CameraError::WrongPhase(self.phase));
        }
        sensor::read_register(i2c, register)
    }

    /// Writes one register of the identified sensor.
    pub fn write_sensor(&mut self, i2c: &mut impl CameraI2c, register: u16, value: u8) -> Result<(), CameraError> {
        if self.phase == Phase::Off {
            return Err(CameraError::WrongPhase(self.phase));
        }
        sensor::write_register(i2c, register, value)
    }

    /// Starts the sensor's stream into a running receiver or an armed capture. Writes to the sensor only if
    /// its configuration fits the clock and the receiver. A start that fails is stopped again.
    pub fn start_stream(&mut self, i2c: &mut impl CameraI2c, sensor: &mut impl SensorControl) -> Result<(), CameraError> {
        if !matches!(self.phase, Phase::ReceiverReady | Phase::Capturing) {
            return Err(CameraError::WrongPhase(self.phase));
        }
        if self.streaming {
            return Err(CameraError::Streaming);
        }
        let needs = sensor.requirements()?;
        if needs.mclk_hz != self.mclk_hz || self.receiver != Some(needs.receiver) {
            return Err(CameraError::StreamMismatch(needs));
        }
        sensor::identify(sensor, i2c)?;
        self.streaming = true;
        let result = sensor.start_stream(i2c);
        if result.is_err() {
            // The first error is the one to report. If this fails too, the stream still counts as running.
            let _ = self.stop_stream(i2c, sensor);
        }
        result
    }

    /// Stops the sensor's stream, before [`Self::stop`]. After an error, call it again.
    pub fn stop_stream(&mut self, i2c: &mut impl CameraI2c, sensor: &mut impl SensorControl) -> Result<(), CameraError> {
        if self.streaming {
            sensor.stop_stream(i2c)?;
            self.streaming = false;
        }
        Ok(())
    }

    /// Gate 2a: brings up the PHY and the CSI host, checks that the clock lane and both data lanes are in
    /// stop state, and takes everything down again, also after an error. Writes no memory and leaves the
    /// sensor alone, so it can run with the sensor held in reset or powered. Each wait ends after 10 ms,
    /// with [`CameraError::LanesNotStopped`] if the lanes are not at rest. If the teardown does not read
    /// back, its error is returned and [`Self::stop_receiver`] tries it again.
    pub fn probe_stop_state(&mut self, io: &mut impl CameraMmio, config: ReceiverConfig) -> Result<StopState, CameraError> {
        self.expect_no_stream()?;
        if !matches!(self.phase, Phase::Off | Phase::SensorReady) {
            return Err(CameraError::WrongPhase(self.phase));
        }
        let settle = settle_value(config.lane_mbps)?;
        check_pad_voltage(io)?;
        check_power_domain(io)?;
        let routing = [(GRF_VI_CON0, VI_CON0_MASK), (GRF_VI_CON1, VI_CON1_MASK)]
            .map(|(address, mask)| (address, mask, io.read32(address) & mask));
        let mut teardown = ProbeTeardown { receiver: Teardown::default(), routing, resume: self.phase };
        let found = receiver_on(io, settle, config.clock_lane, &mut teardown.receiver).and_then(|lanes| {
            let host = host_registers(io)?;
            let errors = ReceiverErrors { errors1: io.read32(HOST_ERRORS1), errors2: io.read32(HOST_ERRORS2) };
            // Comes last: the teardown's reset undoes it.
            io.write32(HOST_DATA_IDS1, DATA_TYPE_RAW10);
            Ok(StopState {
                before_lane_count: lanes.before_lane_count,
                host,
                data_ids1_written: io.read32(HOST_DATA_IDS1),
                observed_only_with_host_running: lanes.used_running_host,
                errors,
            })
        });
        self.probe_failure = found.err();
        self.probe_teardown = Some(teardown);
        self.finish_probe(io)?;
        found
    }

    /// Takes down what a probe brought up. Until that has read back, only another attempt is possible.
    fn finish_probe(&mut self, io: &mut impl CameraMmio) -> Result<(), CameraError> {
        if let Some(teardown) = &mut self.probe_teardown {
            self.phase = Phase::ReceiverStopping;
            teardown.run(io)?;
            self.phase = teardown.resume;
            self.probe_teardown = None;
        }
        Ok(())
    }

    /// Resets and programs the PHY and the CSI host for two lanes. The host passes every data type on, and the
    /// VICAP selects RAW10. The sensor must not stream.
    pub fn start_receiver(&mut self, io: &mut impl CameraMmio, config: ReceiverConfig) -> Result<(), CameraError> {
        self.expect_no_stream()?;
        self.expect(Phase::SensorReady)?;
        let settle = settle_value(config.lane_mbps)?;
        check_power_domain(io)?;
        let mut teardown = Teardown::default();
        if let Err(error) = receiver_on(io, settle, config.clock_lane, &mut teardown) {
            // The first error is the one to report. The next start programs everything again.
            let _ = teardown.run(io);
            return Err(error);
        }
        self.receiver = Some(config);
        self.phase = Phase::ReceiverReady;
        Ok(())
    }

    /// Stops a receiver that has no capture, and its paging, or finishes the teardown of a probe. The sensor
    /// must not stream. After an error, call it again.
    pub fn stop_receiver(&mut self, io: &mut impl CameraMmio) -> Result<(), CameraError> {
        self.expect_no_stream()?;
        if self.probe_teardown.is_some() {
            return self.finish_probe(io);
        }
        if self.phase != Phase::ReceiverStopping {
            self.expect(Phase::ReceiverReady)?;
            check_power_domain(io)?;
            paging_off(io)?;
            receiver_quiet(io);
            self.receiver = None;
            // A reset that fails may still hold some blocks, so a repeated call must not touch them.
            self.phase = Phase::ReceiverStopping;
        }
        receiver_off(io)?;
        self.page_table = None;
        self.phase = Phase::SensorReady;
        Ok(())
    }

    /// The errors that the CSI host has seen. How the hardware clears them is not known.
    pub fn receiver_errors(&self, io: &mut impl CameraMmio) -> Result<ReceiverErrors, CameraError> {
        if !matches!(self.phase, Phase::ReceiverReady | Phase::Capturing) {
            return Err(CameraError::WrongPhase(self.phase));
        }
        check_power_domain(io)?;
        Ok(ReceiverErrors { errors1: io.read32(HOST_ERRORS1), errors2: io.read32(HOST_ERRORS2) })
    }

    /// The CSI host's raw PHY state: data lane 0 and 1 stopped at bits 4 and 5, clock receiving 8, clock stopped 10.
    pub fn phy_state(&self, io: &mut impl CameraMmio) -> Result<u32, CameraError> {
        if !matches!(self.phase, Phase::ReceiverReady | Phase::Capturing) {
            return Err(CameraError::WrongPhase(self.phase));
        }
        check_power_domain(io)?;
        Ok(io.read32(HOST_PHY_STATE))
    }

    /// The raw registers of a running or quarantined capture.
    pub fn capture_registers(&self, io: &mut impl CameraMmio) -> Result<CaptureRegisters, CameraError> {
        if !matches!(self.phase, Phase::Capturing | Phase::Quarantined) {
            return Err(CameraError::WrongPhase(self.phase));
        }
        check_power_domain(io)?;
        // A retirement that failed may have left the VICAP in reset, where its registers are out of reach.
        check_readback(io, CRU_RESET_VI, RESET_VICAP, 0)?;
        Ok(CaptureRegisters {
            interrupt_status: io.read32(VICAP_INTSTAT),
            frame_numbers: io.read32(VICAP_FRAME_NUMBERS),
            line_counter: io.read32(VICAP_LINE_COUNTER),
            mmu_status: io.read32(MMU_STATUS),
            mmu_fault_address: io.read32(MMU_FAULT_ADDRESS),
        })
    }

    /// Turns on the VICAP's paging with the caller's table, which maps only the capture window. After an
    /// error the MMU may still use the table: check [`Self::page_table`].
    pub fn enable_paging(&mut self, io: &mut impl CameraMmio, table: u32) -> Result<(), CameraError> {
        self.expect_no_stream()?;
        self.expect(Phase::ReceiverReady)?;
        check_power_domain(io)?;
        // Until this succeeds, an earlier table stays in use.
        paging_off(io)?;
        self.page_table = Some(table);
        io.write32(MMU_INT_MASK, 0);
        write_checked(io, MMU_TABLE, table)?;
        io.write32(MMU_COMMAND, MMU_CMD_DROP_CACHE);
        io.dma_barrier();
        io.write32(MMU_COMMAND, MMU_CMD_PAGING_ON);
        wait_bits(io, MMU_STATUS, MMU_HEALTH_MASK, MMU_PAGING, STATE_POLLS).map_err(CameraError::MmuNotReady)
    }

    /// Turns paging off and takes the table away from the MMU, for a receiver that has no capture. After an
    /// error the table is still in use: call it again.
    pub fn disable_paging(&mut self, io: &mut impl CameraMmio) -> Result<(), CameraError> {
        self.expect_no_stream()?;
        self.expect(Phase::ReceiverReady)?;
        check_power_domain(io)?;
        paging_off(io)?;
        write_checked(io, MMU_TABLE, 0)?;
        self.page_table = None;
        Ok(())
    }

    /// Hands both buffers to the hardware and enables capture. The CPU must have cleaned and
    /// invalidated them. Start the sensor's stream only after this succeeds. If a register does not
    /// read back, the buffers are quarantined: check [`Camera::hardware_buffers`] after an error.
    pub fn arm(&mut self, io: &mut impl CameraMmio, config: &CaptureConfig) -> Result<(), CameraError> {
        self.expect_no_stream()?;
        self.expect(Phase::ReceiverReady)?;
        if config.frames == 0 {
            return Err(CameraError::NoFrames);
        }
        check_buffers(&config.layout, &config.buffers, config.window).map_err(CameraError::Buffer)?;
        check_power_domain(io)?;
        let status = io.read32(MMU_STATUS);
        let table = io.read32(MMU_TABLE);
        if !paging_healthy(status) || self.page_table != Some(table) {
            return Err(CameraError::MmuNotReady(status));
        }
        let lanes = io.read32(HOST_PHY_STATE);
        if lanes & PHY_STATE_STOPPED != PHY_STATE_STOPPED {
            return Err(CameraError::LanesNotStopped(lanes));
        }

        // The buffers belong to the hardware from the first address write on.
        self.containment_loss = None;
        self.capture = Some(Capture::new(config));
        let result = capture_on(io, config);
        match result {
            Ok(()) => self.phase = Phase::Capturing,
            Err(_) => {
                // The first error is the one to report. A loss of containment is kept.
                let _ = self.halt(io);
            }
        }
        result
    }

    /// Starts a halted capture again, into the buffers that it still has. Needs the sensor powered, by
    /// [`Self::power_on`], and not streaming. Neither resets the VICAP nor touches its paging, so a write that is
    /// left over from before is confined as ever. Refused once containment was lost. After an error the capture is
    /// halted as before.
    fn rearm(&mut self, io: &mut impl CameraMmio, receiver: ReceiverConfig, config: &CaptureConfig) -> Result<(), CameraError> {
        self.expect_no_stream()?;
        self.expect(Phase::Quarantined)?;
        let is_same = self.capture.is_some_and(|capture| capture.buffers == config.buffers && !capture.reset);
        if !is_same || self.mclk_hz == 0 {
            return Err(CameraError::WrongPhase(self.phase));
        }
        if config.frames == 0 {
            return Err(CameraError::NoFrames);
        }
        check_buffers(&config.layout, &config.buffers, config.window).map_err(CameraError::Buffer)?;
        let settle = settle_value(receiver.lane_mbps)?;
        check_power_domain(io)?;
        check_readback(io, CRU_RESET_VI, RESET_VICAP, 0)?;
        if let Some(loss) = self.containment_loss {
            return Err(CameraError::MmuFault(loss.status));
        }
        self.check_containment(io)?;
        // Ends the host's old errors. Capture is off, and until the reset is released nothing may touch the host.
        set_masked(io, CRU_RESET_VI, RESET_CSI_HOST, RESET_CSI_HOST)?;
        io.delay_us(RESET_US);
        set_masked(io, CRU_RESET_VI, RESET_CSI_HOST, 0)?;

        self.receiver = Some(receiver);
        self.capture = Some(Capture::new(config));
        let result = program_link(io, settle, receiver.clock_lane)
            .and_then(|_| set_field(io, VICAP_MIPI_CTRL, MIPI_CTRL_DMA_IDLE, 0))
            .and_then(|()| capture_on(io, config));
        match result {
            Ok(()) => self.phase = Phase::Capturing,
            Err(_) => {
                // The first error is the one to report. A loss of containment is kept.
                let _ = self.halt(io);
            }
        }
        result
    }

    /// Sleeps until a frame ends that had not ended before the call, and returns its slot. Frames before it are
    /// skipped and not counted. `None` if it had an error or this came too late for it: see
    /// [`CaptureStats::needs_restart`]. Fails with [`CameraError::Deadline`] once the VICAP is silent for
    /// `silence_ns`: longer than a frame takes from its start to its end.
    ///
    /// Until the slot's next frame starts, one frame time later, the VICAP writes to the other buffer.
    pub fn next_frame(&mut self, io: &mut impl CameraMmio, irq: &mut impl VicapIrq, silence_ns: u64) -> Result<Option<u8>, CameraError> {
        // A start, the end, and errors between them.
        const EVENTS: u32 = 4;
        self.acknowledge(io, Capture::skip)?;
        for _ in 0..EVENTS {
            let event = self.wait_event(io, irq, silence_ns)?;
            match event.ended {
                EndedFrames::None => {}
                EndedFrames::One(slot) if !event.bad => return Ok(Some(slot)),
                _ => return Ok(None),
            }
        }
        Err(CameraError::Deadline)
    }

    /// Whether the VICAP has still not begun to write over the frame in `slot`. Ask after the frame was copied, and
    /// drop the copy if not.
    pub fn is_frame_whole(&mut self, io: &mut impl CameraMmio, slot: u8) -> Result<bool, CameraError> {
        self.expect(Phase::Capturing)?;
        check_power_domain(io)?;
        // Not acknowledged: the next wait does that.
        let pending = io.read32(VICAP_INTSTAT);
        if let Err(error) = self.check_containment(io) {
            let _ = self.halt(io);
            return Err(error);
        }
        let slot = usize::from(slot);
        Ok(pending & (INT_FRAME_START[slot] | INT_FRAME_END[slot]) == 0)
    }

    /// Acknowledges the pending events and counts the frames that ended. An ended frame still belongs
    /// to the hardware. Halts the DMA if its containment is lost.
    pub fn service(&mut self, io: &mut impl CameraMmio) -> Result<FrameEvent, CameraError> {
        Ok(self.service_pending(io)?.0)
    }

    /// [`Self::service`], with the events that it acknowledged.
    fn service_pending(&mut self, io: &mut impl CameraMmio) -> Result<(FrameEvent, u32), CameraError> {
        self.acknowledge(io, Capture::record)
    }

    /// Acknowledges the pending events and has `take` note them.
    fn acknowledge<T>(&mut self, io: &mut impl CameraMmio, take: fn(&mut Capture, u32) -> T) -> Result<(T, u32), CameraError> {
        let (Phase::Capturing, Some(capture)) = (self.phase, &mut self.capture) else {
            return Err(CameraError::WrongPhase(self.phase));
        };
        check_power_domain(io)?;
        let pending = io.read32(VICAP_INTSTAT) & INT_ACK_MASK;
        if pending != 0 {
            io.write32(VICAP_INTSTAT, pending);
        }
        let event = take(capture, pending);
        if let Err(error) = self.check_containment(io) {
            // This check has failed already, so a second failure adds nothing.
            let _ = self.halt(io);
            return Err(error);
        }
        Ok((event, pending))
    }

    /// Sleeps until the VICAP's interrupt, then does what [`Self::service`] does. A frame causes two events, its
    /// start and its end, so an event may have no ended frame. After [`CameraError::Deadline`] and
    /// [`CameraError::InterruptMissing`] the capture still runs.
    pub fn wait_event(&mut self, io: &mut impl CameraMmio, irq: &mut impl VicapIrq, timeout_ns: u64) -> Result<FrameEvent, CameraError> {
        self.expect(Phase::Capturing)?;
        // Without power the status is out of reach. The service after the wait reports that.
        let interrupted =
            irq.wait(timeout_ns, || check_power_domain(io).is_err() || io.read32(VICAP_INTSTAT) & INT_ENABLE != 0);
        let (event, pending) = self.service_pending(io)?;
        match (interrupted, pending & INT_ENABLE) {
            (true, _) => Ok(event),
            (false, 0) => Err(CameraError::Deadline),
            (false, pending) => Err(CameraError::InterruptMissing(pending)),
        }
    }

    /// Stops after the sensor's stream has stopped: sleeps up to two frame times for the
    /// frame in progress, then halts the DMA. Returns whether a frame ended in that time.
    pub fn stop(&mut self, io: &mut impl CameraMmio, irq: &mut impl VicapIrq, frame_time_us: u32) -> Result<bool, CameraError> {
        if self.streaming {
            return Err(CameraError::Streaming);
        }
        // What is pending now ended before the stop.
        self.service(io)?;
        let frames = |camera: &Self| camera.stats().unwrap_or_default().frames;
        let before = frames(self);
        // A start or an error may come before the end, and each takes one of the waits.
        const WAITS: u64 = 4;
        for _ in 0..WAITS {
            match self.wait_event(io, irq, u64::from(frame_time_us) * 1000 * 2 / WAITS) {
                Ok(_) | Err(CameraError::Deadline | CameraError::InterruptMissing(_)) => {}
                Err(error) => return Err(error),
            }
            if frames(self) != before {
                break;
            }
        }
        let ended = frames(self) != before;
        self.halt(io)?;
        Ok(ended)
    }

    /// Halts the DMA at once, in the middle of a frame. Also halts it if it returns
    /// [`CameraError::MmuFault`]: the capture is then quarantined and has no clean frame.
    pub fn abort(&mut self, io: &mut impl CameraMmio) -> Result<(), CameraError> {
        self.expect(Phase::Capturing)?;
        check_power_domain(io)?;
        self.halt(io)
    }

    /// Resets the VICAP, stops its clocks and gives the buffers back to the caller. Until this
    /// succeeds, the mapping must stay in place. Paging is off afterwards. After an error the buffers are
    /// still quarantined: call it again.
    pub fn retire(&mut self, io: &mut impl CameraMmio, evidence: RetirementEvidence) -> Result<[DmaRange; 2], CameraError> {
        Ok(self.retire_capture(io, evidence)?.buffers)
    }

    /// [`Self::retire`], with the capture as it ended.
    fn retire_capture(&mut self, io: &mut impl CameraMmio, _evidence: RetirementEvidence) -> Result<Capture, CameraError> {
        let (Phase::Quarantined, Some(capture)) = (self.phase, &mut self.capture) else {
            return Err(CameraError::WrongPhase(self.phase));
        };
        check_power_domain(io)?;
        // The last look at what the DMA did since the halt: the reset may clear it. It does not stop the
        // retirement, but leaves no frame clean. An attempt whose reset failed is followed by another look.
        if !capture.reset {
            if io.read32(CRU_RESET_VI) & RESET_VICAP == 0 {
                capture.drop_overwritten(io.read32(VICAP_INTSTAT));
                let _ = self.check_containment(io);
            } else {
                // Partly in reset, so its registers are out of reach and nothing shows what the DMA did.
                capture.latest_clean = None;
            }
        }
        // The reset comes first: it may be what drains the writes, and paging confines them until then.
        // After an error, this also releases every block again before its registers are touched.
        reset_receiver(io)?;
        if let Some(capture) = &mut self.capture {
            capture.reset = true;
        }
        release_receiver(io)?;
        // Whether paging survives the reset is not known, so here only a fault counts.
        let status = io.read32(MMU_STATUS);
        if status & MMU_FAULT != 0 {
            self.lose_containment(io, status);
        }
        paging_off(io)?;
        receiver_quiet(io);
        receiver_off(io)?;
        let capture = self.capture.take().ok_or(CameraError::WrongPhase(self.phase))?;
        self.page_table = None;
        self.receiver = None;
        self.phase = Phase::SensorReady;
        Ok(capture)
    }

    /// Checks that the MMU still confines the DMA with the capture's own table. If not, no frame is clean.
    fn check_containment(&mut self, io: &mut impl CameraMmio) -> Result<(), CameraError> {
        let status = io.read32(MMU_STATUS);
        if paging_healthy(status) && self.page_table == Some(io.read32(MMU_TABLE)) {
            return Ok(());
        }
        self.lose_containment(io, status);
        Err(CameraError::MmuFault(status))
    }

    fn lose_containment(&mut self, io: &mut impl CameraMmio, status: u32) {
        if let Some(capture) = &mut self.capture {
            capture.latest_clean = None;
        }
        let loss = ContainmentLoss { status, table: io.read32(MMU_TABLE), address: io.read32(MMU_FAULT_ADDRESS) };
        self.containment_loss.get_or_insert(loss);
    }

    /// Disables capture, then the receiver. Leaves the resets, clocks and paging alone: a reset may
    /// turn paging off while writes are outstanding. Fails if the DMA was not confined up to here, but has
    /// halted it also then.
    fn halt(&mut self, io: &mut impl CameraMmio) -> Result<(), CameraError> {
        let control = io.read32(VICAP_CTRL0);
        io.write32(VICAP_CTRL0, control & !CTRL0_ENABLE);
        io.write32(VICAP_INTEN, 0);
        let mipi = io.read32(VICAP_MIPI_CTRL);
        io.write32(VICAP_MIPI_CTRL, mipi | MIPI_CTRL_DMA_IDLE);
        receiver_quiet(io);
        // Frames that came in since the last service may have gone over the newest one.
        let missed = io.read32(VICAP_INTSTAT);
        if let Some(capture) = &mut self.capture {
            capture.drop_overwritten(missed);
        }
        self.phase = Phase::Quarantined;
        self.check_containment(io)
    }

    fn expect_no_stream(&self) -> Result<(), CameraError> {
        if self.streaming { Err(CameraError::Streaming) } else { Ok(()) }
    }

    fn expect(&self, phase: Phase) -> Result<(), CameraError> {
        if self.phase == phase { Ok(()) } else { Err(CameraError::WrongPhase(self.phase)) }
    }
}

impl Capture {
    fn new(config: &CaptureConfig) -> Self {
        Self {
            buffers: config.buffers,
            target: config.frames,
            stats: CaptureStats::default(),
            error_pending: false,
            last_ended: None,
            latest_clean: None,
            reset: false,
        }
    }

    /// Passes over the frames that ended: the next one may be in either slot. An error may belong to a frame that
    /// is still coming in, so it counts against that.
    fn skip(&mut self, pending: u32) {
        self.error_pending |= pending & INT_ERRORS != 0;
        (self.last_ended, self.latest_clean) = (None, None);
    }

    /// Forgets the newest frame if `pending` shows that its buffer was written again.
    fn drop_overwritten(&mut self, pending: u32) {
        let ended = INT_FRAME_END[0] | INT_FRAME_END[1];
        if self.latest_clean.is_some_and(|slot| pending & (ended | INT_FRAME_START[usize::from(slot)]) != 0) {
            self.latest_clean = None;
        }
    }

    fn record(&mut self, pending: u32) -> FrameEvent {
        self.error_pending |= pending & INT_ERRORS != 0;
        let ended = match INT_FRAME_END.map(|end| pending & end != 0) {
            [false, false] => EndedFrames::None,
            [true, false] => EndedFrames::One(0),
            [false, true] => EndedFrames::One(1),
            [true, true] => EndedFrames::Both,
        };
        let (count, in_turn) = match ended {
            EndedFrames::None => (0, true),
            EndedFrames::One(index) => (1, self.last_ended.replace(index) != Some(index)),
            EndedFrames::Both => {
                self.last_ended = None;
                (2, false)
            }
        };
        let bad = count != 0 && (self.error_pending || !in_turn);
        self.drop_overwritten(pending);
        if let (EndedFrames::One(index), false) = (ended, bad) {
            self.latest_clean = Some(index);
        }
        if count != 0 {
            self.error_pending = false;
            self.stats.frames = self.stats.frames.saturating_add(count);
            if bad {
                self.stats.bad_frames = self.stats.bad_frames.saturating_add(count);
                self.stats.consecutive_bad = self.stats.consecutive_bad.saturating_add(count);
            } else {
                self.stats.consecutive_bad = 0;
            }
        }
        FrameEvent { ended, bad, complete: self.stats.frames >= self.target, status: pending }
    }
}

impl Teardown {
    /// Turns the PHY's lanes off, holds the receiver in reset, stops its clocks and reads all of it back.
    /// Takes every step also after a failure (`and` evaluates its argument first) and reports the first one. The PHY keeps its clock while its lanes may be on.
    fn run(&mut self, io: &mut impl CameraMmio) -> Result<(), CameraError> {
        let mut result = Ok(());
        // The reset below may hold the host from now on, so a second attempt must not touch it.
        if core::mem::take(&mut self.host) {
            io.write32(HOST_RUN, 0);
        }
        if self.phy {
            io.write32(PHY_LANE_ENABLE, 0);
            result = check_readback(io, PHY_LANE_ENABLE, PHY_LANES_MASK, 0);
            self.phy = result.is_err();
        }
        if self.resets {
            result = result.and(reset_receiver(io));
        }
        for &(address, _, close) in &RECEIVER_GATES[..self.gates] {
            if address != CRU_GATE_PHY || !self.phy {
                result = result.and(set_masked(io, address, close, close));
            }
        }
        result
    }
}

impl ProbeTeardown {
    fn run(&mut self, io: &mut impl CameraMmio) -> Result<(), CameraError> {
        let mut result = self.receiver.run(io);
        for (address, mask, value) in self.routing {
            result = result.and(set_masked(io, address, mask, value));
        }
        result
    }
}

/// Requires exactly the 1.8 V selection of VCCIO6, outside test mode. Another one can damage the camera's pads.
fn check_pad_voltage(io: &mut impl CameraMmio) -> Result<(), CameraError> {
    let low = io.read32(PMU_GRF_VSEL_LOW);
    let high = io.read32(PMU_GRF_VSEL_3V3);
    if low & (VCCIO6_1V8 | VCCIO6_2V5) == VCCIO6_1V8 && high & (VCCIO6_3V3 | VCCIO6_IDDQ) == 0 {
        Ok(())
    } else {
        Err(CameraError::UnsafeIoVoltage { low, high })
    }
}

fn check_power_domain(io: &mut impl CameraMmio) -> Result<(), CameraError> {
    let off = (io.read32(PMU_PWR_GATE) | io.read32(PMU_PWR_DOMAIN_STATUS)) & PD_VI_OFF;
    // A request that is not acknowledged yet can idle the bus at any moment.
    let idle = (io.read32(PMU_BUS_IDLE_REQUEST) | io.read32(PMU_BUS_IDLE_ACK) | io.read32(PMU_BUS_IDLE_STATE)) & PD_VI_BUS_IDLE;
    if off | idle != 0 {
        return Err(CameraError::PowerDomainOff);
    }
    Ok(())
}

/// The PHY's settle value for a lane rate. A rate on a boundary takes the faster row.
fn settle_value(lane_mbps: u32) -> Result<u32, CameraError> {
    Ok(match lane_mbps {
        300..=399 => 0x08,
        400..=499 => 0x0b,
        500..=599 => 0x0e,
        600..=699 => 0x10,
        700..=799 => 0x12,
        800..=1000 => 0x16,
        _ => return Err(CameraError::LaneRate(lane_mbps)),
    })
}

/// The waits are generous choices of our own: the sensor's datasheet values are not known.
fn sensor_on(io: &mut impl CameraMmio, mclk: u32) -> Result<(), CameraError> {
    // Both pins low, the level before the direction.
    set_masked(io, GPIO4_DATA_H, PIN_RESET, 0)?;
    set_masked(io, GPIO3_DATA_H, PIN_PWDN, 0)?;
    set_masked(io, GPIO4_DIR_H, PIN_RESET, PIN_RESET)?;
    set_masked(io, GPIO3_DIR_H, PIN_PWDN, PIN_PWDN)?;
    set_masked(io, GRF_MUX_GPIO3_C4_C7, 0x0700, 0)?;
    // Stop MCLK before its source changes and its pin connects.
    set_masked(io, CRU_GATE_CSI, GATE_CIF_OUT, GATE_CIF_OUT)?;
    set_masked(io, GRF_MUX_GPIO4_C0_C3, 0x0077, 0x0001)?;
    set_masked(io, GRF_MUX_GPIO4_B4_B7, 0x0077, 0x0011)?;
    set_masked(io, GRF_I2C_GROUP, bit(14), bit(14))?;

    set_masked(io, CRU_CLKSEL_CIF_OUT, CLKSEL_CIF_OUT_MASK, mclk)?;
    set_masked(io, CRU_GATE_CSI, GATE_CIF_OUT, 0)?;
    io.delay_us(10_000);
    set_masked(io, GPIO3_DATA_H, PIN_PWDN, PIN_PWDN)?;
    io.delay_us(10_000);
    set_masked(io, GPIO4_DATA_H, PIN_RESET, PIN_RESET)?;
    io.delay_us(20_000);
    Ok(())
}

fn sensor_off(io: &mut impl CameraMmio) {
    write_masked(io, GPIO4_DATA_H, PIN_RESET, 0);
    write_masked(io, GPIO3_DATA_H, PIN_PWDN, 0);
    write_masked(io, CRU_GATE_CSI, GATE_CIF_OUT, GATE_CIF_OUT);
}

/// Clocks, resets and programs the receiver. `teardown` follows each stage, also up to a failure: the blocks'
/// own registers are touched only once their clocks run and their resets are released.
fn receiver_on(
    io: &mut impl CameraMmio,
    settle: u32,
    clock_lane: ClockLane,
    teardown: &mut Teardown,
) -> Result<LanesAtRest, CameraError> {
    for (address, open, _) in RECEIVER_GATES {
        teardown.gates += 1;
        set_masked(io, address, open, 0)?;
    }
    teardown.resets = true;
    // An earlier system may have left the PHY out of reset with its lanes on.
    teardown.phy = io.read32(CRU_RESET_PHY) & RESET_PHY == 0;
    set_masked(io, CRU_CLKSEL_VI, CLKSEL_VI_MASK, CLKSEL_VI_VALUE)?;
    reset_receiver(io)?;
    release_receiver(io)?;
    set_masked(io, CRU_RESET_PHY, RESET_PHY, 0)?;
    (teardown.host, teardown.phy) = (true, true);
    program_receiver(io, settle, clock_lane)
}

fn program_receiver(io: &mut impl CameraMmio, settle: u32, clock_lane: ClockLane) -> Result<LanesAtRest, CameraError> {
    // An earlier system may have left paging on with a table of its own.
    paging_off(io)?;
    program_link(io, settle, clock_lane)
}

/// Programs the routing, the PHY and the host, and leaves the VICAP and its MMU alone.
fn program_link(io: &mut impl CameraMmio, settle: u32, clock_lane: ClockLane) -> Result<LanesAtRest, CameraError> {
    set_masked(io, GRF_VI_CON1, VI_CON1_MASK, 0)?;
    set_masked(io, GRF_VI_CON0, VI_CON0_MASK, VI_CON0_TWO_LANES)?;
    set_field(io, PHY_CLOCK_MODE, PHY_NOT_DIGITAL_RESET | PHY_DUAL_CLOCK_LANES, PHY_NOT_DIGITAL_RESET)?;
    let mode = match clock_lane {
        ClockLane::NonContinuous => 0,
        ClockLane::Continuous => PHY_CLOCK_LANE_MODE_MASK,
    };
    set_field(io, PHY_CLOCK_LANE_MODE, PHY_CLOCK_LANE_MODE_MASK, mode)?;
    for address in [PHY_SETTLE_CLOCK, PHY_SETTLE_DATA0, PHY_SETTLE_DATA1] {
        set_field(io, address, PHY_SETTLE_MASK, settle)?;
    }
    write_checked(io, PHY_LANE_ENABLE, PHY_TWO_LANES)?;

    // The lane count may change only while the lanes are stopped. The PHY state may need a running
    // host, so a failed check is repeated with the host at its reset lane count.
    write_checked(io, HOST_RUN, 0)?;
    let lanes = match wait_lanes_stopped(io) {
        Ok(before_lane_count) => LanesAtRest { before_lane_count, used_running_host: false },
        Err(_) => {
            write_checked(io, HOST_RUN, 1)?;
            let before_lane_count = wait_lanes_stopped(io)?;
            write_checked(io, HOST_RUN, 0)?;
            LanesAtRest { before_lane_count, used_running_host: true }
        }
    };
    write_checked(io, HOST_LANES, 1)?;
    write_checked(io, HOST_RUN, 1)?;
    wait_lanes_stopped(io)?;
    Ok(lanes)
}

/// Needs the host powered, clocked and out of reset: a read could hang the bus otherwise.
fn host_registers(io: &mut impl CameraMmio) -> Result<HostRegisters, CameraError> {
    check_power_domain(io)?;
    for (address, mask) in [(CRU_GATE_VI, GATE_VI_BUS), (CRU_GATE_CSI, GATE_CSI_HOST), (CRU_RESET_VI, RESET_CSI_HOST)] {
        check_readback(io, address, mask, 0)?;
    }
    Ok(HostRegisters {
        version: io.read32(HOST_VERSION),
        lanes: io.read32(HOST_LANES),
        run: io.read32(HOST_RUN),
        phy_state: io.read32(HOST_PHY_STATE),
        data_ids1: io.read32(HOST_DATA_IDS1),
        control: io.read32(HOST_CONTROL),
    })
}

/// Reads the sensor's control pads, and writes nothing. Fails while their GPIO banks have no clock.
pub fn pin_levels(io: &mut impl CameraMmio) -> Result<PinLevels, CameraError> {
    check_readback(io, CRU_GATE_GPIO, GATE_GPIO3_GPIO4, 0)?;
    // Both pins are in the high half of their bank.
    Ok(PinLevels { reset: io.read32(GPIO4_LEVEL) >> 16 & PIN_RESET != 0, pwdn: io.read32(GPIO3_LEVEL) >> 16 & PIN_PWDN != 0 })
}

/// Resets a quiet receiver, then stops its clocks. They keep running if the reset fails, so that the
/// caller can try again. Touches only the clock controller, so it is safe with any block in reset.
fn receiver_off(io: &mut impl CameraMmio) -> Result<(), CameraError> {
    reset_receiver(io)?;
    close_gates(io, &RECEIVER_GATES);
    Ok(())
}

/// Holds the host in reset and turns the PHY's lanes off. Both must be clocked.
fn receiver_quiet(io: &mut impl CameraMmio) {
    io.write32(HOST_RUN, 0);
    io.write32(PHY_LANE_ENABLE, 0);
}

/// Holds the VICAP and the host in reset. The VI bus resets serve the ISP too and stay.
fn reset_receiver(io: &mut impl CameraMmio) -> Result<(), CameraError> {
    set_masked(io, CRU_RESET_VI, RESET_RECEIVER, RESET_RECEIVER)?;
    io.delay_us(RESET_US);
    Ok(())
}

fn release_receiver(io: &mut impl CameraMmio) -> Result<(), CameraError> {
    set_masked(io, CRU_RESET_VI, RESET_RECEIVER, 0)
}

/// A gate that stays open is harmless, so this is not checked.
fn close_gates(io: &mut impl CameraMmio, gates: &[(u32, u32, u32)]) {
    for &(address, _, close) in gates {
        write_masked(io, address, close, close);
    }
}

/// Programs both frames and enables capture last.
fn capture_on(io: &mut impl CameraMmio, config: &CaptureConfig) -> Result<(), CameraError> {
    io.write32(VICAP_INTSTAT, INT_ACK_MASK);
    for (index, buffer) in config.buffers.iter().enumerate() {
        write_checked(io, VICAP_FRAME_ADDR[index], buffer.start)?;
        write_checked(io, VICAP_FRAME_STRIDE[index], config.layout.stride)?;
    }
    let size = config.layout.size;
    write_checked(io, VICAP_CTRL1, size.lines() << 16 | size.width())?;
    write_checked(io, VICAP_INTEN, INT_ENABLE)?;
    let packed = match config.layout.format {
        PixelFormat::Raw10In16 => 0,
        PixelFormat::Raw10Packed => CTRL0_PACKED,
    };
    io.dma_barrier();
    write_checked(io, VICAP_CTRL0, DATA_TYPE_RAW10 << CTRL0_DATA_TYPE_SHIFT | packed | CTRL0_RAW10 | CTRL0_ENABLE)
}

fn paging_healthy(status: u32) -> bool {
    status & MMU_HEALTH_MASK == MMU_PAGING
}

/// Leaves the MMU with paging off and not stalled, also after an attempt that got only part of the way.
fn paging_off(io: &mut impl CameraMmio) -> Result<(), CameraError> {
    let status = io.read32(MMU_STATUS);
    if status & (MMU_PAGING | MMU_STALLED) == 0 {
        return Ok(());
    }
    if status & MMU_PAGING != 0 {
        io.write32(MMU_COMMAND, MMU_CMD_STALL);
        wait_bits(io, MMU_STATUS, MMU_STALLED, MMU_STALLED, STATE_POLLS).map_err(CameraError::MmuNotReady)?;
        io.write32(MMU_COMMAND, MMU_CMD_PAGING_OFF);
    }
    io.write32(MMU_COMMAND, MMU_CMD_END_STALL);
    wait_bits(io, MMU_STATUS, MMU_PAGING | MMU_STALLED, 0, STATE_POLLS).map_err(CameraError::MmuNotReady)
}

/// Returns the PHY state right after the lanes were seen at rest.
fn wait_lanes_stopped(io: &mut impl CameraMmio) -> Result<u32, CameraError> {
    wait_bits(io, HOST_PHY_STATE, PHY_STATE_STOPPED, PHY_STATE_STOPPED, STATE_POLLS).map_err(CameraError::LanesNotStopped)?;
    Ok(io.read32(HOST_PHY_STATE))
}

/// Waits for `mask` to read `value`, at most `polls` times [`STATE_POLL_US`]. Fails with the last reading.
fn wait_bits(io: &mut impl CameraMmio, address: u32, mask: u32, value: u32, polls: u32) -> Result<(), u32> {
    let mut found = io.read32(address);
    for _ in 0..polls {
        if found & mask == value {
            return Ok(());
        }
        io.delay_us(STATE_POLL_US);
        found = io.read32(address);
    }
    if found & mask == value { Ok(()) } else { Err(found) }
}

/// Writes a register whose high half selects the bits that change.
fn write_masked(io: &mut impl CameraMmio, address: u32, mask: u32, value: u32) {
    io.write32(address, mask << 16 | value);
}

fn set_masked(io: &mut impl CameraMmio, address: u32, mask: u32, value: u32) -> Result<(), CameraError> {
    write_masked(io, address, mask, value);
    check_readback(io, address, mask, value)
}

/// Changes a field of a register without a write mask.
fn set_field(io: &mut impl CameraMmio, address: u32, mask: u32, value: u32) -> Result<(), CameraError> {
    let old = io.read32(address);
    io.write32(address, old & !mask | value);
    check_readback(io, address, mask, value)
}

fn write_checked(io: &mut impl CameraMmio, address: u32, value: u32) -> Result<(), CameraError> {
    io.write32(address, value);
    check_readback(io, address, u32::MAX, value)
}

fn check_readback(io: &mut impl CameraMmio, address: u32, mask: u32, expected: u32) -> Result<(), CameraError> {
    let found = io.read32(address) & mask;
    if found == expected { Ok(()) } else { Err(CameraError::Readback { address, expected, found }) }
}
