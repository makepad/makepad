//! The Wi-Fi SDIO of the MicroDuck's face board: `SDMMC1` with the radio's power line, from
//! docs/hw-specs/wq9201s-sdio.md, rk3566.microduck-face-board-v1 and rk3566.rk3566-soc-io-map.
//!
//! The pads are fixed at 1.8 V, so nothing here is written before the SoC is known to use that
//! level. The probe takes the radio's power away for a moment and identifies the card. Only the WQ9201S on 4 bits then gets a faster clock, still
//! from the crystal, and its functions 1 to 3 enabled for a moment. The one CMD53 that the stock system
//! sends to function 0 then reads over the data lines, slowly and, if that worked, at the faster clock.
//! One that fails leaves a picture of the controller and is the last.
//!
//! If all of that worked and the caller has the owner's firmware, Gate 2 follows: the chip gets its
//! firmware at the faster clock and is asked for its version. Gate 3 then starts the radio, which
//! calibrates itself, and listens on one channel. It asks no network for anything. What follows is the
//! caller's, [`Firmware::station`]: `wifi_net` joins a network there. At the end the chip loses its power.
//!
//! Without power the chip must not get any through its pads either: whenever `WIFI_REG_ON` is low, the six SDIO
//! pads are inputs that pull down. Their pull-ups to 1.8 V could keep it from ever starting anew.
#![forbid(unsafe_code)]

use super::{cru::{hiword, Block, Cru, CRU, XIN24M_HZ}, gpio::{Bank, Pin}, pinmux::{PMU_GRF, SYS_GRF}};
use core::{cell::{Cell, RefCell}, fmt, sync::atomic::{AtomicBool, Ordering}};
use makepad_os_rk3399_soc::{dwmmc::{sdio::{ClockFault, DataFault, DwMmcSdio, HostRegs, SdioConfig, SdioData, SdioResp, SwitchStatus, MIN_CARD_HZ}, CLKENA, PWREN}, mmio::{poll_until, MmioSpace}, SocError};
use wireless::sdio::{
    cccr::{self, CccrStart, Support},
    cis::ManfId,
    cmd::{Command, ResponseKind, R4},
    wq9201s::{self, boot::{BootError, BootFault, BootTrace, WifiBootReport, WqScratch, TRACED}, firmware::FirmwareSet,
        gate3::{ChanDef, FirmwareVersion, Gate3Error, Gate3Fault, Gate3Step, ScanConfig, ScanEntry, ScanSummary, StaInitReport, CHANNELS}, CardInfo, Cmd11Outcome, Gate0Expectation, Operational, PowerStart, RadioQuiesced, StatusBytes, VerifiedIdentity, Wq9201s, DEFAULT_SPEED_HZ, IDENTIFY_HZ, MIN_CLOCK_HZ, POWER_ON_DELAY_MS},
    BusWidth, DataPhase, HostError, SdioError, SdioHost,
};

pub const SDMMC1_BASE: u64 = 0xfe2c_0000;
pub const SDMMC1_FIFO_DEPTH: u32 = 256;
/// The board's limit, below the 208 MHz of SDR104.
pub const SDMMC1_MAX_HZ: u32 = 150_000_000;
/// High runs the radio. Bluetooth may depend on it too.
pub const WIFI_REG_ON: Pin = Pin::new(2, 'C', 0);
/// The radio's Bluetooth side, off while low. This and the next two are only looked at.
pub const BT_REG_ON: Pin = Pin::new(2, 'C', 1);
/// The SoC's own request to the Bluetooth side, so it tells nothing of a link.
const HOST_WAKE_BT: Pin = Pin::new(2, 'B', 1);
/// The Bluetooth side wants the SoC. The device tree calls it active high.
const BT_WAKE_HOST: Pin = Pin::new(2, 'B', 2);
/// The stock system leaves the radio running through a warm reset, with its firmware and its pads at
/// 1.8 V. In that state it offers no voltage window, so the probe takes its power away for this long.
/// Nobody has measured how long the module takes to discharge: this is a guess, and [`power_off_ms`] doubts it.
pub const POWER_OFF_MS: u32 = 500;
const MOST_POWER_OFF_MS: u32 = 4_000;

/// How long the next probe takes the power away, after so many in a row that were soon over.
pub const fn power_off_ms(failed: u32) -> u32 {
    match failed {
        0 => POWER_OFF_MS,
        1 => 2_000,
        _ => MOST_POWER_OFF_MS,
    }
}

const SDMMC1: Block = Block::Sdmmc(1);
/// The controller probably sees half the selected clock. Counting on the whole keeps the card at
/// or below what was asked either way.
const CONFIG: SdioConfig = SdioConfig { base: SDMMC1_BASE, fifo_words: SDMMC1_FIFO_DEPTH, src_hz: XIN24M_HZ, max_hz: SDMMC1_MAX_HZ };
const _: () = assert!(MIN_CARD_HZ == MIN_CLOCK_HZ);

/// Pulls up, then function 1: data on GPIO2_A3 to A6, command on A7, clock on B0. The drive level
/// is left as found, its registers are not in the SoC map.
const PADS: [(u64, u32); 5] = [
    (SYS_GRF + 0x90, hiword(0xffc0, 0x5540)),
    (SYS_GRF + 0x94, hiword(0x0003, 0x0001)),
    (SYS_GRF + 0x20, hiword(0x7000, 0x1000)),
    (SYS_GRF + 0x24, hiword(0x7777, 0x1111)),
    (SYS_GRF + 0x28, hiword(0x0007, 0x0001)),
];
const SDIO_PINS: [Pin; 6] = [Pin::new(2, 'A', 3), Pin::new(2, 'A', 4), Pin::new(2, 'A', 5), Pin::new(2, 'A', 6), Pin::new(2, 'A', 7), Pin::new(2, 'B', 0)];
/// The same pads for a radio without power: pulls down, then GPIOs.
const PADS_OFF: [(u64, u32); 5] = [
    (SYS_GRF + 0x90, hiword(0xffc0, 0xaa80)),
    (SYS_GRF + 0x94, hiword(0x0003, 0x0002)),
    (SYS_GRF + 0x20, hiword(0x7000, 0)),
    (SYS_GRF + 0x24, hiword(0x7777, 0)),
    (SYS_GRF + 0x28, hiword(0x0007, 0)),
];
/// GPIO2_C0 as a GPIO.
const WIFI_REG_ON_MUX: (u64, u32) = (SYS_GRF + 0x30, hiword(0x0007, 0));

/// The clock gates of `UART1`, closed when set. The one of its divided clock, bit 13, says nothing:
/// the output can run from the crystal instead.
const UART1_GATES: u64 = CRU + 0x36c;
const UART1_PCLK_GATE: u32 = 1 << 12;
const UART1_SCLK_GATE: u32 = 1 << 15;
const UART1_STATUS: u64 = 0xfe65_0000 + 0x7c;
const UART_BUSY: u32 = 1 << 0;
const UART_RX_NOT_EMPTY: u32 = 1 << 3;

/// No command of a probe starts later than this after its host opened, not counting the time without power, but
/// for those that disable the functions.
pub const PROBE_BUDGET_US: u64 = 5_000_000;
/// The end of that time is kept for disabling the functions. They get as much in any case: a wait that
/// began in time may end late.
const TEARDOWN_US: u64 = 500_000;
/// No command of the firmware's start begins later than this after it. It should take under 2 s.
pub const BOOT_BUDGET_US: u64 = 8_000_000;
/// The same for the station and its scan, of which the radio's calibration takes about 550 ms and the
/// scan 120 ms.
pub const STATION_BUDGET_US: u64 = 6_000_000;
/// For the shutdown, which waits twice for an answer, each time for 1 s and the looks in it.
pub const SHUT_DOWN_US: u64 = 2_500_000;
/// Of a boot trial the radio's work leaves this much: for the shutdown, then for the rest of the boot and the
/// trial's end.
pub const TRIAL_TAIL_US: u64 = 6_000_000;
/// For the look at a failed step.
const TRACE_US: u64 = 250_000;
/// What the last command ahead of the shutdown, the look at a failure and the log may take beyond their time.
const LATE_US: u64 = 500_000;
/// The least of a boot trial that has to be left at the start of the firmware. The radio uses all there is,
/// up to [`TRIAL_TAIL_US`] before the end.
pub const WIFI_BUDGET_US: u64 = 16_000_000;
const _: () = assert!(BOOT_BUDGET_US < WIFI_BUDGET_US - TRIAL_TAIL_US && SHUT_DOWN_US + 2 * LATE_US < TRIAL_TAIL_US);
const _: () = assert!(MOST_POWER_OFF_MS as u64 * 1000 + PROBE_BUDGET_US + TRIAL_TAIL_US <= WIFI_BUDGET_US);
/// Channel 1, at 2412 MHz.
const SCANNED: &[ChanDef] = CHANNELS.split_at(1).0;
/// Room for the access points of a scan. More are only counted.
pub const SCAN_ENTRIES: usize = 16;
/// The card clock for the functions: half the crystal, which the controller divides by 2.
const FUNCTIONS_HZ: u32 = 12_000_000;
const _: () = assert!(FUNCTIONS_HZ <= DEFAULT_SPEED_HZ && XIN24M_HZ == 2 * FUNCTIONS_HZ as u64);
/// The longest CMD53 of a probe takes 3 ms even at 200 kHz, so silence for this long is a failure.
const PROBE_STALL_US: u64 = 250_000;
/// The functions the stock Wi-Fi driver binds, and their bits in the I/O enable and ready registers.
const WIFI_FUNCTIONS: [u8; 3] = [1, 2, 3];
const WIFI_FUNCTION_BITS: u8 = 0b1110;
/// CMD5 is repeated for this long, this far apart.
const READY_TIMEOUT_MS: u32 = 1_000;
const READY_POLL_MS: u32 = 10;
/// A driven pad follows within nanoseconds. This only forgives a slow one.
const REG_ON_SETTLE_US: u64 = 100;
/// The first 74 clocks, at any rate [`IDENTIFY_HZ`] can come out as.
const CLOCK_START_MS: u32 = 2;

/// Says whether the SoC's voltage selection for `VCCIO4` is confirmed to be 1.8 V. It only reads.
pub type Vccio4Is1v8<M> = fn(&M) -> bool;

/// The whole selection of `VCCIO4`: 1.8 V on, 2.5 V, 3.3 V and the pads' test mode off. A wrong
/// level can damage the pads, so anything else counts as unconfirmed and is never corrected here.
pub fn vccio4_is_1v8<M: MmioSpace>(io: &M) -> bool {
    const V1_8: u32 = 1 << 4;
    const V2_5: u32 = 1 << 11;
    const V3_3: u32 = 1 << 4;
    const IDDQ: u32 = 1 << 11;
    let [low, high] = io_voltage_registers(io);
    low & (V1_8 | V2_5) == V1_8 && high & (V3_3 | IDDQ) == 0
}

/// Says whether this kernel has no user of the radio's Bluetooth side at this moment, and nothing that
/// needs its link. It is asked again each time that matters, so it has to look at live state. The radio's
/// pins and `UART1` are checked besides.
pub type HciIsStopped<M> = fn(&M) -> bool;

/// The two registers that select the I/O voltages: 1.8 V and 2.5 V, then 3.3 V. Read only.
pub fn io_voltage_registers(io: &impl MmioSpace) -> [u32; 2] { [io.read32(PMU_GRF + 0x140), io.read32(PMU_GRF + 0x144)] }

/// The R4 is the one this host read on the board. Nobody watched the stock system send CMD11: that it
/// succeeds follows from `S18A` and from the SDR104 the stock system runs, which needs the switch.
pub const GATE0: Option<Gate0Expectation> = match Gate0Expectation::from_capture(R4::from_raw(0xf1ff_8000), Cmd11Outcome::Succeeded) {
    Ok(expected) => Some(expected),
    Err(_) => panic!("not a valid Gate 0 record"),
};

fn host_error(e: SocError) -> HostError {
    match e {
        SocError::Timeout => HostError::Timeout,
        SocError::Crc => HostError::Crc,
        _ => HostError::Controller,
    }
}

static SDMMC1_IN_USE: AtomicBool = AtomicBool::new(false);

/// The right to drive `SDMMC1` and `WIFI_REG_ON`. There is one: the register access can be copied, so
/// two hosts could work against each other.
struct Claim(());

impl Claim {
    fn take() -> Result<Self, HostError> {
        if SDMMC1_IN_USE.swap(true, Ordering::Acquire) { Err(HostError::InUse) } else { Ok(Self(())) }
    }
}

impl Drop for Claim {
    fn drop(&mut self) { SDMMC1_IN_USE.store(false, Ordering::Release); }
}

/// The levels at the radio's control pads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RadioPins {
    pub wifi_reg_on: bool,
    pub bt_reg_on: bool,
    pub host_wake_bt: bool,
    pub bt_wake_host: bool,
}

impl RadioPins {
    /// By reads alone. `None` while their bank may not be read.
    pub fn read<M: MmioSpace>(io: &M) -> Option<Self> {
        if Cru::new(io).is_enabled(Block::Gpio(WIFI_REG_ON.bank())) != Ok(true) { return None; }
        let bank = Bank::open(io, WIFI_REG_ON.bank()).ok()?;
        let level = |pin| bank.read(pin).ok();
        Some(Self { wifi_reg_on: level(WIFI_REG_ON)?, bt_reg_on: level(BT_REG_ON)?, host_wake_bt: level(HOST_WAKE_BT)?, bt_wake_host: level(BT_WAKE_HOST)? })
    }
}

/// Between two looks for the card's interrupt without a line to sleep on.
const IRQ_LOOK_US: u32 = 10;

/// The card's interrupt at the GIC, for the one thread that sleeps on it.
pub trait CardIrq: Sync {
    /// Whether this thread may sleep now.
    fn can_park(&self) -> bool;
    /// Sleeps until the card asks or somebody wakes this thread, unless `ready` says that it asks already.
    /// `unmask` lets it ask. Somebody who was here before the sleep ends it ahead of both.
    fn park(&self, timeout_ns: u64, unmask: &dyn Fn(), ready: &dyn Fn() -> bool);
    /// Sleeps until somebody wakes this thread. The card does not.
    fn sleep(&self, timeout_ns: u64);
}

/// Exists only on pads confirmed at 1.8 V, and once at a time.
pub struct Rk3566SdioHost<M: MmioSpace + Copy> {
    pub(super) io: M,
    controller: DwMmcSdio<M>,
    hci_is_stopped: HciIsStopped<M>,
    /// No command starts from here on. Only a probe has one: after a failed CMD53 the abort must
    /// still go out.
    pub(super) deadline_us: Option<u64>,
    /// Where this thread may sleep until the card asks. Without it the card is polled.
    pub(super) line: Option<&'static dyn CardIrq>,
    bus: Bus,
    last_command: Option<Command>,
    /// Of the last CMD5 that failed.
    query_fault: Option<QueryFault>,
    /// `WIFI_REG_ON` did not do as it was told.
    power_fault: Option<HostError>,
    /// This host has seen `WIFI_REG_ON` low after it took it low.
    was_off: bool,
    _claim: Claim,
}

impl<M: MmioSpace + Copy> Rk3566SdioHost<M> {
    /// Resets `SDMMC1`, with the card clock stopped. The radio's power line keeps its level, and the pads stay as
    /// they are until [`SdioHost::radio_on`] connects them. `InUse`, with nothing written, while another host exists.
    pub fn open(io: M, is_1v8: Vccio4Is1v8<M>, hci_is_stopped: HciIsStopped<M>) -> Result<Self, HostError> {
        if !is_1v8(&io) { return Err(HostError::Controller); }
        let claim = Claim::take()?;
        Self::start(io, hci_is_stopped, claim).map_err(|_| HostError::Controller)
    }

    fn start(io: M, hci_is_stopped: HciIsStopped<M>, claim: Claim) -> Result<Self, SocError> {
        let cru = Cru::new(io);
        cru.enable(Block::Gpio(WIFI_REG_ON.bank()))?;
        Bank::open(io, WIFI_REG_ON.bank())?;
        cru.set_sdmmc_source(1, XIN24M_HZ)?;
        cru.enable(SDMMC1)?;
        cru.reset(SDMMC1)?;
        let mut controller = DwMmcSdio::new(io, CONFIG);
        if let Err(e) = controller.init() {
            let _ = cru.stop_sdmmc(1);
            return Err(e.into());
        }
        Ok(Self { io, controller, hci_is_stopped, deadline_us: None, line: None, bus: Bus { width: BusWidth::One, max_hz: 0, phases: cru.sdmmc_phases(1)?, switch: None }, last_command: None, query_fault: None, power_fault: None, was_off: false, _claim: claim })
    }

    /// Looks until the card asks, `us` at most.
    fn look_for_irq(&self, us: u32) -> Result<(), HostError> {
        let mut left = us;
        while left != 0 && !self.controller.sdio_irq_pending() {
            let pause = left.min(IRQ_LOOK_US);
            self.io.try_delay_us(u64::from(pause)).map_err(|_| HostError::Controller)?;
            left -= pause;
        }
        Ok(())
    }

    /// `Io` if the pin does not follow. It is left driven then: Bluetooth may depend on it.
    fn drive_reg_on(&self, on: bool) -> Result<(), SocError> {
        let bank = Bank::open(self.io, WIFI_REG_ON.bank())?;
        // The level comes before the direction, so a line that is high stays high.
        bank.set_output(WIFI_REG_ON, on)?;
        self.io.write32(WIFI_REG_ON_MUX.0, WIFI_REG_ON_MUX.1);
        poll_until(&self.io, REG_ON_SETTLE_US, || bank.read(WIFI_REG_ON) == Ok(on)).map_err(|_| SocError::Io)
    }

    /// Takes every way for current into the radio, then its power.
    fn cut_power(&mut self) -> Result<(), SocError> {
        let bank = Bank::open(self.io, WIFI_REG_ON.bank())?;
        self.controller.set_power(false);
        for pin in SDIO_PINS { bank.set_input(pin)?; }
        for (reg, value) in PADS_OFF { self.io.write32(reg, value); }
        self.drive_reg_on(false)?;
        self.was_off = true;
        Ok(())
    }

    fn look_at_query(&self) -> QueryFault {
        let HostRegs { rintsts, status, clkdiv, .. } = self.controller.regs();
        QueryFault { rintsts, status, clkdiv, clkena: self.io.read32(SDMMC1_BASE + CLKENA), pwren: self.io.read32(SDMMC1_BASE + PWREN), was_off: self.was_off,
            reg_on: Bank::open(self.io, WIFI_REG_ON.bank()).and_then(|bank| bank.read(WIFI_REG_ON)).ok(), phases: self.bus.phases }
    }
}

impl<M: MmioSpace + Copy> SdioHost for Rk3566SdioHost<M> {
    fn send_cmd(&mut self, command: Command, data: DataPhase<'_>) -> Result<u32, HostError> {
        if self.deadline_us.is_some_and(|end| self.io.now_us() >= end) { return Err(HostError::Timeout); }
        self.last_command = Some(command);
        let resp = match command.response() {
            ResponseKind::None => SdioResp::None,
            ResponseKind::R1 => SdioResp::R1,
            ResponseKind::R1b => SdioResp::R1b,
            ResponseKind::R4 => SdioResp::R4,
            ResponseKind::R5 => SdioResp::R5,
            ResponseKind::R6 => SdioResp::R6,
        };
        let data = match data {
            DataPhase::None => SdioData::None,
            DataPhase::Read { buf, block_size } => SdioData::Read { buf, block_size },
            DataPhase::Write { buf, block_size } => SdioData::Write { buf, block_size },
        };
        let result = self.controller.send_cmd(command.index(), command.arg(), resp, data).map_err(host_error);
        if result.is_err() && command.index() == 5 { self.query_fault = Some(self.look_at_query()); }
        result
    }

    fn set_bus_width(&mut self, width: BusWidth) -> Result<(), HostError> {
        self.controller.set_four_bits(width == BusWidth::Four);
        self.bus.width = width;
        Ok(())
    }

    fn set_clock_hz(&mut self, hz: u32) -> Result<(), HostError> {
        // The real rate may be half of the one the controller is set to.
        if hz != 0 && hz < 2 * MIN_CLOCK_HZ { return Err(HostError::Controller); }
        self.bus.max_hz = self.controller.set_clock_hz(hz).map_err(host_error)?;
        Ok(())
    }

    fn switch_signal_1v8(&mut self) -> Result<(), HostError> {
        let switched = self.controller.switch_signal_1v8();
        self.bus.switch = self.controller.switch_status();
        switched.map_err(|_| HostError::VoltageSwitch)
    }

    fn delay_us(&mut self, us: u32) -> Result<(), HostError> {
        // No `Timeout`, which would be a silent card.
        self.io.try_delay_us(u64::from(us)).map_err(|_| HostError::Controller)
    }

    /// The card's interrupt goes through to the GIC only meanwhile.
    fn wait_irq(&mut self, us: u32) -> Result<bool, HostError> {
        let Some(line) = self.line.filter(|line| line.can_park()) else {
            self.controller.enable_sdio_irq();
            let waited = self.look_for_irq(us);
            self.controller.disable_sdio_irq();
            return waited.map(|()| self.controller.sdio_irq_pending());
        };
        let (controller, was_heard) = (RefCell::new(&mut self.controller), Cell::new(false));
        line.park(u64::from(us) * 1000, &|| {
            controller.borrow_mut().enable_sdio_irq();
            was_heard.set(true);
        }, &|| controller.borrow().sdio_irq_pending());
        // Somebody had woken this thread already: what is latched is from before.
        if !was_heard.get() { return Ok(false); }
        self.controller.disable_sdio_irq();
        Ok(self.controller.sdio_irq_pending())
    }

    fn radio_on(&mut self) -> Result<(), HostError> {
        for (reg, value) in PADS { self.io.write32(reg, value); }
        self.controller.set_power(true);
        self.controller.card_powered_up();
        self.drive_reg_on(true).map_err(host_error).inspect_err(|&e| self.power_fault = Some(e))
    }

    /// The proof only says how it was. Both conditions are read again right before the line goes low.
    fn radio_off(&mut self, _: RadioQuiesced) -> Result<(), HostError> {
        if !(self.controller.is_stopped() && self.bt_is_quiesced()) { return Err(HostError::Controller); }
        self.cut_power().map_err(host_error).inspect_err(|&e| self.power_fault = Some(e))
    }

    fn bt_is_quiesced(&mut self) -> bool { bt_is_quiesced(&self.io, self.hci_is_stopped) }
}

/// Whether nothing speaks for a use of Bluetooth, by reads alone: no user in this kernel, `UART1` idle, and
/// the Bluetooth side off or not asking for the SoC. Pins that cannot be read count as in use. A side that
/// is on cannot be asked whether it still holds a link from before this boot.
fn bt_is_quiesced<M: MmioSpace>(io: &M, hci_is_stopped: HciIsStopped<M>) -> bool {
    hci_is_stopped(io) && uart1_is_idle(io) && RadioPins::read(io).is_some_and(|pins| !(pins.bt_reg_on && pins.bt_wake_host))
}

/// Whether `UART1`, the way to the Bluetooth side, is known to be idle. Only reads.
pub fn uart1_is_idle<M: MmioSpace>(io: &M) -> bool {
    let gates = io.read32(UART1_GATES);
    if gates & UART1_PCLK_GATE == 0 {
        io.read32(UART1_STATUS) & (UART_BUSY | UART_RX_NOT_EMPTY) == 0
    } else {
        // Its registers cannot be read now. Only without a clock is it surely idle.
        gates & UART1_SCLK_GATE != 0
    }
}

/// How the host runs the bus. Nothing here sets a phase, so a sample phase is never tuned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bus {
    pub width: BusWidth,
    /// The card clock, or twice it: see [`CONFIG`].
    pub max_hz: u32,
    /// The two phase registers of `SDMMC1`, as the loader left them.
    pub phases: [u32; 2],
    /// Of the switch that follows CMD11, if one worked.
    pub switch: Option<SwitchStatus>,
}

/// What a probe found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Found {
    /// The ready answer to CMD5, for Gate 0. The card went no further.
    Signalling(R4),
    /// With the bus at the last rate it was set up for. The functions are tried on the WQ9201S alone,
    /// and only on 4 bits.
    Card(CardInfo, Bus, Option<WifiFunctions>),
}

/// What became of functions 1 to 3.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WifiFunctions {
    /// What was read once all were ready, or what stopped them.
    pub ready: Result<FunctionsReady, SdioError>,
    /// Whether the card clock went back to [`IDENTIFY_HZ`] before they were disabled.
    pub slowed: Result<(), HostError>,
    /// Whether all were seen disabled before the card clock stopped.
    pub disabled: Result<(), SdioError>,
}

impl WifiFunctions {
    /// Whether the chip can go on: it sent the block at both rates, and its functions are off again.
    fn all_worked(&self) -> bool {
        matches!(self.ready, Ok(FunctionsReady { status_fast: Ok(Ok(_)), .. })) && self.slowed.is_ok() && self.disabled.is_ok()
    }
}

/// Read back at the raised clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FunctionsReady {
    pub block_sizes: [u16; 3],
    /// The first registers of the card.
    pub start: CccrStart,
    /// A card that refuses these reads still gets the rest of the probe.
    pub support: Result<Support, SdioError>,
    /// The functions that asked for service ahead of the first CMD53, and the controller right after
    /// that was read. Its `RINTSTS` may show the same request.
    pub int_pending: u8,
    pub host: HostRegs,
    /// The block that the stock system reads, at [`IDENTIFY_HZ`] and then at the raised clock.
    pub status_slow: StatusRead,
    /// `STATUS` right after the first of them. Bit 10: the controller's data side was still at work.
    pub host_status: u32,
    pub status_fast: Result<StatusRead, NotRead>,
    /// How many bytes of the whole block differ between the two, once both are there. The card may change
    /// the block by itself, so a few are not yet a bad bus.
    pub differing: Option<u16>,
    /// A clock update on the way to the raised clock that only a reset of the controller got through.
    pub recovered: Option<ClockFault>,
}

/// The start of the block or, if its CMD53 failed on the bus, what the controller showed.
pub type StatusRead = Result<[u8; 8], (SdioError, Option<DataFault>)>;

/// Why the second CMD53 was not sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotRead {
    /// Function 0 has no abort, so the first one may have left the card in the middle of its transfer.
    FirstFailed,
    /// The clock did not get to the faster rate. With the first update that failed, if one did.
    Clock(HostError, Option<ClockFault>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// `VCCIO4` is not confirmed at 1.8 V: nothing was written.
    PadVoltage,
    /// `SDMMC1` did not start.
    Controller(HostError),
    /// The radio's power line could not be driven, or did not follow: no command was sent.
    Power(HostError),
    Card(SdioError),
}

/// The controller, the radio's power line and the sample phases, right after a CMD5 that failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QueryFault {
    /// Without the bits that the driver had already cleared.
    pub rintsts: u32,
    pub status: u32,
    pub clkena: u32,
    pub clkdiv: u32,
    pub pwren: u32,
    /// Whether `WIFI_REG_ON` was seen low before, and its level now.
    pub was_off: bool,
    pub reg_on: Option<bool>,
    pub phases: [u32; 2],
}

impl fmt::Display for QueryFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "rintsts={:08x} status={:08x} clkena={:x} clkdiv={} pwren={:x} reg_on_was_low={} reg_on_rb={:?} phases={:x?}",
            self.rintsts, self.status, self.clkena, self.clkdiv, self.pwren, self.was_off, self.reg_on, self.phases)
    }
}

/// How the start of the firmware ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gate2 {
    pub result: Result<WifiBootReport, BootFailure>,
    pub ms: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BootFailure {
    /// The faster clock did not start: nothing of the firmware was sent.
    Clock(SdioError, Option<ClockFault>),
    Boot(BootError, Evidence),
}

/// What there is to see right after a step failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Evidence {
    /// The last command of the step.
    pub last: Option<Command>,
    /// How the controller saw a CMD53 that failed.
    pub data: Option<DataFault>,
    /// The chip's registers, unless the chip itself refused something.
    pub trace: Option<BootTrace>,
}

impl Evidence {
    fn take<M: MmioSpace + Copy>(io: M, wifi: &mut Wq9201s<Rk3566SdioHost<M>>, chip: &VerifiedIdentity, fault: Option<&BootFault>) -> Self {
        let host = wifi.host_mut();
        let (last, data) = (host.last_command, host.controller.take_data_fault());
        host.deadline_us = Some(io.now_us().saturating_add(TRACE_US));
        let trace = fault.and_then(|fault| Some(wifi.bind(chip).ok()?.trace(fault)));
        Self { last, data, trace }
    }
}

/// What became of the station and its scan.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gate3 {
    pub sta: Result<StaInitReport, Gate3Error>,
    pub sta_ms: u32,
    /// `None` without a station.
    pub scan: Option<Result<ScanSummary, Gate3Error>>,
    /// Of the access points that were kept, in dBm.
    pub best_rssi: Option<i8>,
    /// Of both.
    pub ms: u32,
    pub evidence: Option<Evidence>,
}

impl Gate3 {
    /// The interface to remove. Firmware that failed to answer is not asked again: that would only take
    /// time from the shutdown.
    fn removable(&self) -> Option<u8> {
        let is_mute = matches!(self.scan, Some(Err(Gate3Error { fault: Gate3Fault::Link(_), .. })));
        self.sta.ok().filter(|_| !is_mute).map(|sta| sta.vif_idx)
    }
}

/// The end of the radio's use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WifiOff {
    /// `None` if there was no interface, or no firmware that answers.
    pub remove_if: Option<Result<(), Gate3Error>>,
    /// With [`Firmware::skip_dtop_shutdown`] only the card's interrupts and functions were turned off.
    pub shut_down: Result<(), BootError>,
    pub skipped_dtop: bool,
    /// Whether `WIFI_REG_ON` went low. It stays high if Bluetooth is not quiet.
    pub radio_off: Result<(), SdioError>,
    pub ms: u32,
}

/// How the card clock ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClockEnd {
    /// The controller took the stop.
    Stopped,
    /// It did not, so the clock controller took the clock away from all of `SDMMC1`.
    Gated(HostError),
    /// Not even that worked: the card may still have its clock.
    Running(HostError),
}

/// One line for the log: the result, the last command that went out before any teardown, and how the clock
/// ended, if the controller was opened at all. Last what a failed CMD5 left, if that ended the probe. What the firmware did has lines of its own: [`Firmware::log`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Summary(pub Result<Found, Fault>, pub Option<Command>, pub Option<ClockEnd>, pub Option<QueryFault>);

/// What the caller does with the station that Gate 3 started at this address, until the time in
/// microseconds: [`Firmware::station`]. It returns the interface that is left, or the fault that silenced the
/// chip.
pub type UseStation<'a, M> = &'a mut dyn FnMut(&mut Operational<'_, Rk3566SdioHost<M>>, &StaInitReport, [u8; 6], &mut WqScratch<[u8]>, u64, &mut dyn FnMut(fmt::Arguments<'_>)) -> Result<u8, BootFault>;

/// What Gates 2 and 3 need of the caller.
pub struct Firmware<'a, M: MmioSpace + Copy> {
    /// The owner's images.
    pub images: &'a FirmwareSet<'a>,
    /// The one buffer for everything that goes to the chip and comes from it.
    pub scratch: &'a mut WqScratch<[u8]>,
    /// The radio's work ends here, and its shutdown begins.
    pub end_us: u64,
    pub station: Option<UseStation<'a, M>>,
    /// For what the scan hears: names and addresses, which are not for a log.
    pub entries: &'a mut [ScanEntry],
    /// Gets each line as soon as it is known. It should store it at once.
    pub log: &'a mut dyn FnMut(fmt::Arguments<'_>),
    /// Leaves DTOP's own shutdown out at the end: a chip that took it did not answer after a warm reset. The power
    /// goes in any case.
    pub skip_dtop_shutdown: bool,
}

/// Identifies the radio, tries functions 1 to 3 of a WQ9201S, and leaves them disabled, the card
/// clock stopped and `WIFI_REG_ON` high. With a Gate 0 record it first takes that line low for `off_ms`, once
/// Bluetooth is known to be quiet, and a radio that is not identified then loses its power again: the time until
/// the next probe discharges it. Without a record the line never goes low, and the probe stops after CMD5. With
/// `firmware` Gates 2 and 3 follow, after which the line is low.
pub fn probe_summary<M: MmioSpace + Copy>(io: M, is_1v8: Vccio4Is1v8<M>, hci_is_stopped: HciIsStopped<M>, gate0: Option<Gate0Expectation>, off_ms: u32, mut firmware: Option<Firmware<'_, M>>) -> Summary {
    let mut summary = Summary(Err(Fault::PadVoltage), None, None, None);
    summary.0 = probe(io, is_1v8, hci_is_stopped, gate0, off_ms, &mut firmware, &mut summary);
    if let Some(unused) = firmware { (unused.log)(format_args!("gate2: skipped: the probe ahead of it did not pass")); }
    summary
}

fn probe<M: MmioSpace + Copy>(io: M, is_1v8: Vccio4Is1v8<M>, hci_is_stopped: HciIsStopped<M>, gate0: Option<Gate0Expectation>, off_ms: u32, firmware: &mut Option<Firmware<'_, M>>,
    Summary(_, last_command, clock, query_fault): &mut Summary) -> Result<Found, Fault> {
    if !is_1v8(&io) { return Err(Fault::PadVoltage); }
    if !bt_is_quiesced(&io, hci_is_stopped) { return Err(Fault::Card(SdioError::BluetoothActive)); }
    let mut host = Rk3566SdioHost::open(io, is_1v8, hci_is_stopped).map_err(Fault::Controller)?;
    let off_us = if gate0.is_some() { u64::from(off_ms) * 1000 } else { 0 };
    let end_us = io.now_us().saturating_add(off_us + PROBE_BUDGET_US);
    host.deadline_us = Some(end_us.saturating_sub(TEARDOWN_US));
    let (found, host) = match gate0 {
        Some(expected) => {
            let mut wifi = Wq9201s::new(host);
            let card = wifi.enumerate(PowerStart::Cycle { off_ms }, expected).copied();
            let chip = card.and_then(|card| card.verify_identity());
            let is_four_bits = wifi.host().bus.width == BusWidth::Four;
            let set_up = chip.ok().filter(|_| is_four_bits).map(|chip| set_up_functions(&mut wifi, &chip).map(|()| chip));
            let ready = set_up.map(|set_up| set_up.and_then(|chip| read_functions(wifi.host_mut(), &chip)));
            let bus = wifi.host().bus;
            *last_command = wifi.host().last_command;
            let functions = ready.map(|ready| {
                let host = wifi.host_mut();
                // The faster rate may be what failed. At whatever rate is left, disabling is worth a try.
                let mut slowed = host.set_clock_hz(IDENTIFY_HZ);
                // A card that held the bus too long has lost its clock. It gets it back: without one it takes no command.
                if slowed.is_err() && host.controller.is_stopped() { slowed = host.set_clock_hz(IDENTIFY_HZ); }
                host.deadline_us = Some(end_us.max(io.now_us().saturating_add(TEARDOWN_US)));
                WifiFunctions { ready, slowed, disabled: disable_functions(host) }
            });
            if let (Ok(chip), true) = (chip, functions.as_ref().is_some_and(WifiFunctions::all_worked)) {
                if let Some(firmware) = firmware.take() { run_firmware(io, &mut wifi, &chip, firmware); }
            }
            // What ended the probe is the one to report. Under Bluetooth the power stays.
            if card.is_err() { let _ = wifi.power_off(); }
            (card.map(|card| Found::Card(card, bus, functions)), wifi.into_host())
        }
        None => {
            let found = host.radio_on().map_err(SdioError::from).and_then(|()| query_signalling(&mut host)).map(Found::Signalling);
            *last_command = host.last_command;
            (found, host)
        }
    };
    if matches!(found, Err(SdioError::Command { index: 5, .. })) { *query_fault = host.query_fault; }
    let power_fault = host.power_fault.filter(|_| host.last_command.is_none());
    *clock = Some(end_clock(io, host));
    found.map_err(|e| power_fault.map_or(Fault::Card(e), Fault::Power))
}

/// Gate 2, then Gate 3: starts the firmware at the faster clock, and with it a station that listens on
/// [`SCANNED`]. A station that works is then the caller's until its time is up. Whatever comes of it, the chip
/// is then disabled and loses its power. Each result goes to the log before the next part begins, so a part
/// that hangs takes none with it.
#[inline(never)]
fn run_firmware<M: MmioSpace + Copy>(io: M, wifi: &mut Wq9201s<Rk3566SdioHost<M>>, chip: &VerifiedIdentity, Firmware { images, scratch, end_us: work_end, station, entries, log, skip_dtop_shutdown }: Firmware<'_, M>) {
    let start = io.now_us();
    wifi.host_mut().deadline_us = Some(start.saturating_add(BOOT_BUDGET_US).min(work_end));
    let clock = wifi.host_mut().set_clock_hz(FUNCTIONS_HZ);
    let booted = match clock {
        Ok(()) => wifi.bind(chip).map(|mut chip| chip.boot_wifi(images, scratch)),
        Err(e) => Err(e.into()),
    };
    let ms = ms_since(&io, start);
    let result = match booted {
        Ok(Ok(report)) => Ok(report),
        Ok(Err(e)) => Err(BootFailure::Boot(e, Evidence::take(io, wifi, chip, Some(&e.fault)))),
        Err(e) => Err(BootFailure::Clock(e, wifi.host_mut().controller.take_clock_fault())),
    };
    log(format_args!("gate2: {}", Gate2 { result, ms }));

    let mut vif_idx = None;
    if let Ok(report) = &result {
        let gate3 = start_and_scan(io, wifi, chip, report.chip_info.wlan_mac, scratch, entries, work_end);
        vif_idx = gate3.removable();
        log(format_args!("gate3: {gate3}"));
        if let (Ok(sta), Some(_), Some(station), Ok(mut chip_)) = (&gate3.sta, vif_idx, station, wifi.bind(chip)) {
            let used = station(&mut chip_, sta, report.chip_info.wlan_mac, scratch, work_end, log);
            vif_idx = used.ok();
            if let Err(fault) = used { log(format_args!("station: lost: {fault:?}{}", Evidence::take(io, wifi, chip, Some(&fault)))); }
        }
    }

    let start = io.now_us();
    wifi.host_mut().deadline_us = Some(start.saturating_add(SHUT_DOWN_US));
    let (remove_if, shut_down) = match (&result, wifi.bind(chip)) {
        // Without its clock the chip takes no command. It started nothing either.
        (Err(BootFailure::Clock(..)), _) | (_, Err(_)) => (None, Ok(())),
        (_, Ok(mut chip)) => (vif_idx.map(|vif_idx| chip.remove_if(vif_idx, scratch)), if skip_dtop_shutdown { chip.disable(scratch) } else { chip.shut_down(scratch) }),
    };
    let radio_off = wifi.power_off();
    log(format_args!("off: {}", WifiOff { remove_if, shut_down, skipped_dtop: skip_dtop_shutdown, radio_off, ms: ms_since(&io, start) }));
}

/// Gate 3: a station interface, and one scan that sends nothing.
#[inline(never)]
fn start_and_scan<M: MmioSpace + Copy>(io: M, wifi: &mut Wq9201s<Rk3566SdioHost<M>>, chip: &VerifiedIdentity, wlan_mac: [u8; 6], scratch: &mut WqScratch<[u8]>, entries: &mut [ScanEntry], work_end: u64) -> Gate3 {
    let start = io.now_us();
    wifi.host_mut().deadline_us = Some(start.saturating_add(STATION_BUDGET_US).min(work_end));
    let (mut sta_ms, mut scan, mut best_rssi) = (0, None, None);
    let sta = match wifi.bind(chip) {
        Ok(mut chip) => {
            let sta = chip.start_sta(wlan_mac, scratch);
            sta_ms = ms_since(&io, start);
            if let Ok(sta) = &sta {
                let scanned = chip.scan(&ScanConfig::passive(sta.vif_idx, SCANNED), entries, scratch);
                best_rssi = scanned.ok().and_then(|found| entries.get(..found.stored)?.iter().map(|entry| entry.rssi).max());
                scan = Some(scanned);
            }
            sta
        }
        Err(e) => Err(Gate3Error { step: Gate3Step::CheckInput, fault: Gate3Fault::Link(e.into()) }),
    };
    let ms = ms_since(&io, start);
    let failed = sta.err().or(scan.and_then(Result::err));
    let evidence = failed.map(|e| Evidence::take(io, wifi, chip, if let Gate3Fault::Link(fault) = &e.fault { Some(fault) } else { None }));
    Gate3 { sta, sta_ms, scan, best_rssi, ms, evidence }
}

fn ms_since<M: MmioSpace>(io: &M, start_us: u64) -> u32 { (io.now_us().saturating_sub(start_us) / 1000) as u32 }

/// Stops the card clock for good, by the clock controller if the SD controller does not. That is the end of
/// the host: the registers behind a closed gate may not be touched.
fn end_clock<M: MmioSpace + Copy>(io: M, mut host: Rk3566SdioHost<M>) -> ClockEnd {
    let Err(e) = host.set_clock_hz(0) else { return ClockEnd::Stopped };
    match Cru::new(io).stop_sdmmc(1) {
        Ok(()) => ClockEnd::Gated(e),
        Err(_) => ClockEnd::Running(e),
    }
}

/// Raises the card clock and enables functions 1 to 3. Whatever this returns, [`disable_functions`]
/// has to follow.
fn set_up_functions<H: SdioHost>(wifi: &mut Wq9201s<H>, chip: &VerifiedIdentity) -> Result<(), SdioError> {
    let mut wifi = wifi.bind(chip)?;
    wifi.set_clock_hz(FUNCTIONS_HZ)?;
    for function in WIFI_FUNCTIONS {
        wifi.set_block_size(function)?;
        wifi.enable_function(function)?;
    }
    Ok(())
}

fn read_functions<M: MmioSpace + Copy>(host: &mut Rk3566SdioHost<M>, chip: &VerifiedIdentity) -> Result<FunctionsReady, SdioError> {
    let mut block_sizes = [0; WIFI_FUNCTIONS.len()];
    for (size, function) in block_sizes.iter_mut().zip(WIFI_FUNCTIONS) { *size = cccr::Fbr::read(host, function)?.block_size; }
    let start = cccr::read_start(host)?;
    let support = cccr::read_support(host);
    host.set_clock_hz(IDENTIFY_HZ)?;
    let int_pending = cccr::read_int_pending(host)?;
    let regs = host.controller.regs();
    host.controller.set_data_stall_us(PROBE_STALL_US);
    let slow = read_status(host, chip);
    let host_status = host.controller.regs().status;
    let mut recovered = None;
    let fast = match slow {
        Ok(_) => match host.set_clock_hz(FUNCTIONS_HZ) {
            Ok(()) => {
                recovered = host.controller.take_clock_fault();
                Ok(read_status(host, chip))
            }
            Err(e) => Err(NotRead::Clock(e, host.controller.take_clock_fault())),
        },
        Err(_) => Err(NotRead::FirstFailed),
    };
    let differing = match (&slow, &fast) {
        (Ok(slow), Ok(Ok(fast))) => Some(slow.iter().zip(fast).filter(|(a, b)| a != b).count() as u16),
        _ => None,
    };
    Ok(FunctionsReady { block_sizes, start, support, int_pending, host: regs, status_slow: first8(slow), host_status, status_fast: fast.map(first8), differing, recovered })
}

fn first8(read: Result<StatusBytes, (SdioError, Option<DataFault>)>) -> StatusRead { read.map(|block| [0, 1, 2, 3, 4, 5, 6, 7].map(|i| block[i])) }

/// One CMD53 at the present clock.
fn read_status<M: MmioSpace + Copy>(host: &mut Rk3566SdioHost<M>, chip: &VerifiedIdentity) -> Result<StatusBytes, (SdioError, Option<DataFault>)> {
    wq9201s::read_status_block(host, chip).map_err(|e| (e, host.controller.take_data_fault()))
}

/// The last one enabled goes first. One that fails does not keep the others on; the first failure is
/// the one to report.
fn disable_functions(host: &mut dyn SdioHost) -> Result<(), SdioError> {
    WIFI_FUNCTIONS.into_iter().rev().fold(Ok(()), |result, function| {
        let disabled = cccr::disable_function(host, function);
        result.and(disabled)
    })
}

/// The first steps of enumeration, up to the ready R4 and no further.
fn query_signalling(host: &mut dyn SdioHost) -> Result<R4, SdioError> {
    host.delay_ms(POWER_ON_DELAY_MS)?;
    host.set_bus_width(BusWidth::One)?;
    host.set_clock_hz(IDENTIFY_HZ)?;
    host.delay_ms(CLOCK_START_MS)?;
    // The card may be running since before this boot.
    cccr::reset_io(host)?;
    send(host, Command::GO_IDLE_STATE)?;
    let window = R4::from_raw(send(host, Command::IO_QUERY_WINDOW)?).voltage_window();
    if window == 0 { return Err(SdioError::NoVoltageWindow); }
    let mut waited = 0;
    loop {
        let r4 = R4::from_raw(send(host, Command::io_send_op_cond_1v8(window))?);
        if r4.is_ready() { return Ok(r4); }
        if waited >= READY_TIMEOUT_MS { return Err(SdioError::NotReady(r4)); }
        host.delay_ms(READY_POLL_MS)?;
        waited += READY_POLL_MS;
    }
}

fn send(host: &mut dyn SdioHost, command: Command) -> Result<u32, SdioError> {
    host.send_cmd(command, DataPhase::None).map_err(|error| SdioError::Command { index: command.index(), error })
}

impl Summary {
    fn write_last_command(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.1.map_or(Ok(()), |c| write!(f, ", last CMD{} {:#010x}", c.index(), c.arg()))
    }
}

fn write_status(f: &mut fmt::Formatter<'_>, read: &StatusRead) -> fmt::Result {
    match read {
        Ok(first8) => write!(f, "ok(256B, first8={first8:02x?})"),
        Err((e, None)) => write!(f, "failed({e:?})"),
        Err((e, Some(fault))) => write!(f, "failed({e:?} {fault})"),
    }
}

/// `ok`, or the error.
struct Outcome<'a, E>(&'a Result<(), E>);

impl<E: fmt::Debug> fmt::Display for Outcome<'_, E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Ok(()) => f.write_str("ok"),
            Err(e) => write!(f, "{e:?}"),
        }
    }
}

impl fmt::Display for Evidence {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(c) = self.last { write!(f, " last=CMD{} {:#010x}", c.index(), c.arg())?; }
        if let Some(fault) = self.data { write!(f, " host({fault})")?; }
        let Some(trace) = &self.trace else { return Ok(()) };
        match &trace.cccr {
            Ok(start) => write!(f, " cccr={start:02x?}")?,
            Err(e) => write!(f, " cccr={e:?}")?,
        }
        match &trace.registers {
            Ok(registers) => for (address, value) in TRACED.iter().zip(registers) { write!(f, " {address:#04x}={value:02x}")?; },
            Err(e) => write!(f, " chip_registers={e:?}")?,
        }
        match &trace.status {
            Some(Ok(status)) => write!(f, " {status:?}"),
            Some(Err(e)) => write!(f, " status_block={e:?}"),
            None => Ok(()),
        }
    }
}

/// Never an address of the chip, only whether it has one.
impl fmt::Display for Gate2 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let ms = self.ms;
        match &self.result {
            Ok(r) => {
                let (chip, version) = (&r.chip_info, &r.version_cfm_bytes[..r.version_cfm_bytes.len().min(r.version_cfm_len.into())]);
                write!(f, "ok rf_id={:#06x} rf_rev={:#06x} wlan_mac_nz={} bt_mac_nz={} fn2_credits={}", chip.rf_id, chip.rf_rev, chip.wlan_mac != [0; 6], chip.bt_mac != [0; 6], r.fn2_credits.window)?;
                match r.firmware_version() {
                    Ok(FirmwareVersion { version_lmac: [major, minor, patch, build], max_vif_nb, default_country, .. }) =>
                        write!(f, " lmac=v{major}.{minor}.{patch}.{build} max_vif={max_vif_nb} country={}", default_country.escape_ascii())?,
                    Err(e) => write!(f, " lmac={e:?}")?,
                }
                write!(f, " ver_len={} ver={version:02x?} odd_stamp={:x?} ms={ms}", r.version_cfm_len, r.odd_stamp)
            }
            Err(BootFailure::Clock(e, fault)) => {
                write!(f, "err=no 12 MHz clock: {e:?} ms={ms}")?;
                fault.map_or(Ok(()), |fault| write!(f, " clock({fault})"))
            }
            Err(BootFailure::Boot(e, evidence)) => write!(f, "err={e:?} ms={ms}{evidence}"),
        }
    }
}

/// Counts and levels alone: no name and no address of a network, which would tell where the robot is.
impl fmt::Display for Gate3 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.sta {
            Ok(sta) => write!(f, "sta=ok vif={} credits={}", sta.vif_idx, sta.tx_credits)?,
            Err(e) => write!(f, "sta={e:?}")?,
        }
        write!(f, " sta_ms={}", self.sta_ms)?;
        match &self.scan {
            Some(Ok(found)) => write!(f, " scan=ok aps={} total_seen={} dropped={} malformed={} overheard={} best_rssi={:?} survey={:?}",
                found.stored, found.total_seen, found.dropped, found.malformed, found.overheard, self.best_rssi, found.survey)?,
            Some(Err(e)) => write!(f, " scan={e:?}")?,
            None => f.write_str(" scan=skipped")?,
        }
        write!(f, " ms={}", self.ms)?;
        self.evidence.map_or(Ok(()), |evidence| write!(f, "{evidence}"))
    }
}

impl fmt::Display for WifiOff {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.remove_if {
            Some(removed) => write!(f, "remove_if={}", Outcome(removed))?,
            None => f.write_str("remove_if=skipped")?,
        }
        write!(f, " shut_down={}", Outcome(&self.shut_down))?;
        if self.skipped_dtop { f.write_str(" dtop=skipped")?; }
        write!(f, " radio_off={} ms={}", Outcome(&self.radio_off), self.ms)
    }
}

impl fmt::Display for Summary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.write_result(f)?;
        match self.2 {
            None | Some(ClockEnd::Stopped) => Ok(()),
            Some(ClockEnd::Gated(e)) => write!(f, " clock_stopped=false ({e:?}) sdmmc1_gated=true"),
            Some(ClockEnd::Running(e)) => write!(f, " clock_stopped=false ({e:?}) sdmmc1_gated=false"),
        }
    }
}

impl Summary {
    fn write_result(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let r4 = |f: &mut fmt::Formatter<'_>, r4: R4| write!(f, "R4={:#010x} functions={} S18A={}", r4.raw(), r4.num_functions(), u8::from(r4.accepts_1v8_switch()));
        match &self.0 {
            Ok(Found::Signalling(answer)) => {
                r4(f, *answer)?;
                f.write_str(", stopped before CMD3: no Gate 0 record")
            }
            Ok(Found::Card(card, bus, functions)) => {
                r4(f, card.r4)?;
                write!(f, " rca={:#06x}", card.rca)?;
                let id = |f: &mut fmt::Formatter<'_>, id: Option<ManfId>| match id {
                    Some(id) => write!(f, "{:04x}:{:04x}", id.vendor, id.device),
                    None => f.write_str("none"),
                };
                f.write_str(" id=")?;
                id(f, card.cis.manfid)?;
                let c = &card.cccr;
                write!(f, " cccr={:02x}/{:02x} caps={:02x} speed={:02x} bus={:02x}", c.revision, c.sd_revision, c.capability, c.bus_speed, c.bus_interface)?;
                for (n, info) in (1..).zip(card.functions.iter().map_while(Option::as_ref)) {
                    write!(f, " f{n}=")?;
                    id(f, info.cis.manfid)?;
                    write!(f, "/{:02x}/{}", info.fbr.interface_code, info.cis.max_block_size.unwrap_or(0))?;
                }
                if let Some(size) = card.cis.max_block_size { write!(f, " fn0_blk={size}")?; }
                if let Some(s) = bus.switch { write!(f, " cmd11_rintsts(before={:08x} switched={:08x} cleared={:08x})", s.before_cmd11, s.switched, s.cleared)?; }
                let bits = match bus.width { BusWidth::One => 1, BusWidth::Four => 4 };
                write!(f, ", {bits} bits, clock<={} Hz, not tuned, phases {:x?}, ", bus.max_hz, bus.phases)?;
                if let Err(e) = card.verify_identity() { return write!(f, "not the WQ9201S: {e:?}"); }
                f.write_str("is the WQ9201S")?;
                let Some(WifiFunctions { ready, slowed, disabled }) = functions else { return f.write_str(", f1-f3 not tried: not on 4 bits") };
                match ready {
                    Ok(FunctionsReady { block_sizes, start, support, int_pending, host: h, status_slow, host_status, status_fast, differing, recovered }) => {
                        let (ioex, iorx) = (start[cccr::IO_ENABLE as usize], start[cccr::IO_READY as usize]);
                        let state = if ioex & iorx & WIFI_FUNCTION_BITS == WIFI_FUNCTION_BITS { "ready" } else { "not all ready" };
                        write!(f, ", f1-f3 {state}: blk_sizes={block_sizes:?} ioex={ioex:02x} iorx={iorx:02x}")?;
                        match support {
                            Ok(s) => write!(f, " cccr12={:02x} cccr14={:02x} cccr16={:02x}", s.power_control, s.uhs, s.interrupt_extension)?,
                            Err(e) => write!(f, " cccr12/14/16=failed({e:?})")?,
                        }
                        write!(f, " host(verid={:08x} hcon={:08x} ctrl={:08x} cardthrctl={:08x} fifoth={:08x} ctype={:x} clkdiv={} tmout={:08x} blksiz={} bytcnt={})",
                            h.verid, h.hcon, h.ctrl, h.cardthrctl, h.fifoth, h.ctype, h.clkdiv, h.tmout, h.blksiz, h.bytcnt)?;
                        write!(f, " cccr05={int_pending:02x} rintsts={:08x} cmd53_0x09000_400khz=", h.rintsts)?;
                        write_status(f, status_slow)?;
                        write!(f, " status={host_status:08x} cmd53_0x09000_12mhz=")?;
                        match status_fast {
                            Ok(read) => write_status(f, read)?,
                            Err(NotRead::FirstFailed) => f.write_str("skipped(the 400 kHz read failed)")?,
                            Err(NotRead::Clock(e, None)) => write!(f, "skipped(no 12 MHz clock: {e:?})")?,
                            Err(NotRead::Clock(e, Some(fault))) => write!(f, "skipped(no 12 MHz clock: {e:?}, {fault})")?,
                        }
                        if let Some(differing) = differing { write!(f, " same_as_400khz={} ({differing} of 256 bytes differ)", *differing == 0)?; }
                        if let Some(fault) = recovered { write!(f, " clock_recovered({fault})")?; }
                    }
                    Err(e) => {
                        write!(f, ", f1-f3 failed: {e:?}")?;
                        self.write_last_command(f)?;
                        let timeouts = WIFI_FUNCTIONS.map(|n| card.function(n).and_then(|info| info.cis.enable_timeout_ms));
                        write!(f, ", CIS timeouts {timeouts:?} ms,")?;
                    }
                }
                write!(f, " f1-f3_disabled={}", disabled.is_ok())?;
                if let Err(e) = disabled { write!(f, " ({e:?})")?; }
                slowed.map_or_else(|e| write!(f, ", not back at 400 kHz: {e:?}"), Ok)
            }
            Err(Fault::PadVoltage) => f.write_str("not started: VCCIO4 is not confirmed at 1.8 V"),
            Err(fault) => {
                write!(f, "failed: {fault:?}")?;
                self.write_last_command(f)?;
                self.3.map_or(Ok(()), |fault| write!(f, ", cmd5({fault})"))
            }
        }
    }
}
