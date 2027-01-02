//! The DW-MMC as an SDIO host: one command at a time, data by PIO, pads fixed at 1.8 V.
//!
//! It knows the controller, the few standard registers of a card's function 0 that it needs, and no
//! board. Nothing allocates. Every wait ends by the clock and by a count, and fails at once on a clock
//! that stands still. Nothing here waits for an interrupt. Only the card's own can be let through to
//! the interrupt controller, see [`DwMmcSdio::enable_sdio_irq`]; it stays masked otherwise.
#![forbid(unsafe_code)]

use super::*;
use core::{cell::Cell, fmt};

/// The card threshold control. Read for a [`DataFault`] and never written.
pub const CARDTHRCTL: u64 = 0x100;
/// The slowest card clock it runs.
pub const MIN_CARD_HZ: u32 = 40_000;
/// The most blocks one CMD53 can name.
pub const MAX_BLOCKS: usize = 511;

/// Every status bit but the card interrupts. Those are cleared only by [`DwMmcSdio::ack_irq`],
/// [`DwMmcSdio::enable_sdio_irq`] and a voltage switch, ahead of which no card has its interrupts on.
const INT_COMMAND_AND_DATA: u32 = 0xFFFF;
/// `INT_HTO` after a CMD11: the card has taken its lines low.
const INT_VOLT_SWITCH: u32 = INT_HTO;
/// Bit 13 reports the end of busy after a write, and a missing start bit only in a read.
const INT_WRITE_ERRORS: u32 = INT_DATA_ERRORS & !INT_SBE;
/// The longest data timeout and 64 clocks for a response. The stall limit below ends a transfer.
const TIMEOUTS: u32 = 0xFFFF_FF40;
/// The R5 flags of a refused CMD53. Its data phase never comes.
const R5_ERRORS: u32 = 0xCB00;
/// The error bits an SDIO card has in an R1: out of range, CRC, illegal command and general.
const R1_ERRORS: u32 = 1 << 31 | R1_CRC_ERROR | 1 << 22 | 1 << 19;
/// The card's own report of a CRC error. An R6 has bit 23 of the card status at bit 15, as an R5 has.
const R1_CRC_ERROR: u32 = 1 << 23;
const R5_R6_CRC_ERROR: u32 = 1 << 15;
/// A write to CCCR 0x06, function 0, ends a data transfer of the card.
const IO_ABORT_MASK: u32 = 1 << 31 | 7 << 28 | 0x1_FFFF << 9;
const IO_ABORT: u32 = 1 << 31 | 0x06 << 9;
/// The card's interrupt enable and pending registers, function 0. Bit 0 of the first is the master.
const CCCR_INT_ENABLE: u8 = 0x04;
const CCCR_INT_PENDING: u8 = 0x05;
/// The bus speed: bit 0 reports SDR25, bits [3:1] select a mode.
const CCCR_BUS_SPEED: u8 = 0x13;
const BUS_SPEED_SELECT: u8 = 0b1110;
/// Bit 0 reports SDR50, bit 1 SDR104.
const CCCR_UHS_SUPPORT: u8 = 0x14;
/// How often, and how far apart, the card is asked for the interrupt to learn from.
const IRQ_POLLS: u32 = 1_000;
const IRQ_POLL_US: u64 = 100;
/// From a cleared latch to the look at whether it stays clear, and how long the bit may take.
const IRQ_SETTLE_US: u64 = 10;
const IRQ_TIMEOUT_US: u64 = 10_000;
/// How long a card may take to answer CMD11 with its lines, and to release them again.
const SWITCH_TIMEOUT_US: u64 = 10_000;
/// The card clock stays off at least 5 ms during the switch.
const SWITCH_CLOCK_OFF_US: u64 = 5_500;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SdioResp {
    None,
    R1,
    /// R1, then busy on data line 0.
    R1b,
    /// No CRC: its check field is all ones.
    R4,
    R5,
    R6,
}

/// The data of a command, in blocks of `block_size` bytes. A byte-mode transfer is one block.
#[derive(Debug)]
pub enum SdioData<'a> {
    None,
    Read { buf: &'a mut [u8], block_size: u16 },
    Write { buf: &'a [u8], block_size: u16 },
}

impl SdioData<'_> {
    /// Length and block size.
    fn shape(&self) -> Option<(usize, u16)> {
        match self {
            Self::None => None,
            Self::Read { buf, block_size } => Some((buf.len(), *block_size)),
            Self::Write { buf, block_size } => Some((buf.len(), *block_size)),
        }
    }

    /// The one transfer that runs at any rate without a tuning.
    fn is_tuning_block(&self, index: u8) -> bool {
        const LEN: usize = TUNING_PATTERN.len();
        index == 19 && matches!(self, Self::Read { buf, block_size } if buf.len() == LEN && usize::from(*block_size) == LEN)
    }
}

/// What a board says about its controller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SdioConfig {
    pub base: u64,
    pub fifo_words: u32,
    /// The clock at the controller. Where a board is not sure, the fastest it can be.
    pub src_hz: u64,
    pub max_hz: u32,
}

/// Where the controller reports the card interrupt. Bit 16 is the usual place for its first slot; the
/// stock system of the RK3566 board unmasks bit 24. No document settles it, so it is measured.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SdioIrqBit {
    Bit16,
    Bit24,
}

impl SdioIrqBit {
    pub const BOTH: u32 = Self::Bit16.mask() | Self::Bit24.mask();

    pub const fn mask(self) -> u32 {
        match self {
            Self::Bit16 => INT_SDIO,
            Self::Bit24 => 1 << 24,
        }
    }

    /// The one that is set in `status`; `None` for neither or both.
    pub const fn only_one_in(status: u32) -> Option<Self> {
        match (status & Self::Bit16.mask() != 0, status & Self::Bit24.mask() != 0) {
            (true, false) => Some(Self::Bit16),
            (false, true) => Some(Self::Bit24),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IrqError {
    /// [`DwMmcSdio::verify_irq_bit`] has not succeeded since the last `init`.
    Unverified,
    /// The function raised no interrupt to learn from.
    NotRaised(u8),
    /// Not exactly one bit followed the card. Holds `RINTSTS`.
    Ambiguous(u32),
    Bus(SocError),
}

impl From<SocError> for IrqError {
    fn from(e: SocError) -> Self { Self::Bus(e) }
}

/// The bus modes at 1.8 V with one data bit per clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BusSpeed {
    Sdr12,
    Sdr25,
    Sdr50,
    Sdr104,
}

impl BusSpeed {
    pub const fn max_hz(self) -> u32 {
        match self {
            Self::Sdr12 => 25_000_000,
            Self::Sdr25 => 50_000_000,
            Self::Sdr50 => 100_000_000,
            Self::Sdr104 => 208_000_000,
        }
    }

    /// Its value in [`BUS_SPEED_SELECT`].
    const fn select(self) -> u8 { (self as u8) << 1 }

    /// The register and bit in which a card reports it.
    const fn support(self) -> Option<(u8, u8)> {
        match self {
            Self::Sdr12 => None,
            Self::Sdr25 => Some((CCCR_BUS_SPEED, 1 << 0)),
            Self::Sdr50 => Some((CCCR_UHS_SUPPORT, 1 << 0)),
            Self::Sdr104 => Some((CCCR_UHS_SUPPORT, 1 << 1)),
        }
    }
}

/// The CMD19 block that the SD Physical Layer Specification fixes for 4 bits. A wrong byte here can
/// only fail a tuning.
pub const TUNING_PATTERN: [u8; 64] = [
    0xff, 0x0f, 0xff, 0x00, 0xff, 0xcc, 0xc3, 0xcc, 0xc3, 0x3c, 0xcc, 0xff, 0xfe, 0xff, 0xfe, 0xef,
    0xff, 0xdf, 0xff, 0xdd, 0xff, 0xfb, 0xff, 0xfb, 0xbf, 0xff, 0x7f, 0xff, 0x77, 0xf7, 0xbd, 0xef,
    0xff, 0xf0, 0xff, 0xf0, 0x0f, 0xfc, 0xcc, 0x3c, 0xcc, 0x33, 0xcc, 0xcf, 0xff, 0xef, 0xff, 0xee,
    0xff, 0xfd, 0xff, 0xfd, 0xdf, 0xff, 0xbf, 0xff, 0xbb, 0xff, 0xf7, 0xff, 0xf7, 0x7f, 0x7b, 0xde,
];
/// Sample phases tried over one turn, within the 40 blocks a card has to send.
const TUNING_STEPS: u32 = 36;
const TUNING_STEP_DEGREES: u16 = 10;
const _: () = assert!(TUNING_STEPS <= 40 && TUNING_STEPS * TUNING_STEP_DEGREES as u32 == 360);
/// The sample phase without tuning.
pub const DEFAULT_PHASE_DEGREES: u16 = 180;

/// The registers that tell how a transfer went. Reading them changes nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HostRegs {
    pub verid: u32,
    pub hcon: u32,
    pub ctrl: u32,
    pub cardthrctl: u32,
    pub fifoth: u32,
    pub ctype: u32,
    pub clkdiv: u32,
    pub tmout: u32,
    pub blksiz: u32,
    pub bytcnt: u32,
    /// Left from the command before if this one got no response.
    pub resp0: u32,
    /// Without the bits that the driver had already cleared.
    pub rintsts: u32,
    pub status: u32,
    /// Bytes moved between the card and the FIFO, and between the FIFO and the host.
    pub tcbcnt: u32,
    pub tbbcnt: u32,
}

/// The clock updates of a rate change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClockStep {
    Stop,
    Divider,
    Start,
}

/// The first clock update that failed in a rate change, or that a busy card held up, as the controller showed it before it was reset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClockFault {
    pub step: ClockStep,
    /// `CMD_START` still set is an update that was never taken.
    pub cmd: u32,
    pub clkena: u32,
    pub regs: HostRegs,
}

const _: () = assert!(core::mem::size_of::<ClockFault>() <= 72 && !core::mem::needs_drop::<ClockFault>());

impl fmt::Display for ClockFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let step = match self.step {
            ClockStep::Stop => "stop",
            ClockStep::Divider => "divider",
            ClockStep::Start => "start",
        };
        let r = &self.regs;
        write!(f, "step={step} cmd={:08x} clkena={:x} clkdiv={} rintsts={:08x} status={:08x}", self.cmd, self.clkena, r.clkdiv, r.rintsts, r.status)
    }
}

/// `RINTSTS` around a voltage switch. The card holds its data lines low meanwhile, and a low data line 1
/// is also how it asks for service, so the switch itself may latch a card interrupt bit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SwitchStatus {
    pub before_cmd11: u32,
    /// Once the card had released its lines.
    pub switched: u32,
    /// Right after both card interrupt bits were cleared.
    pub cleared: u32,
}

/// How far a command with data got.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DataStage {
    /// Data line 0 was low beforehand, or the data side still at work, so the command was not sent.
    Busy,
    /// The FIFO did not come out of its reset, so the command was not sent.
    FifoReset,
    /// The controller did not take the command, or did not finish it.
    CmdPoll,
    /// No response.
    Rto,
    /// A damaged response.
    ResponseCrc,
    /// The card set an error flag in its R5.
    Refused,
    /// A good response, then nothing moved and no error came for as long as
    /// [`DwMmcSdio::set_data_stall_us`] allows. The byte counts tell whether any data came before.
    DataStall,
    /// The controller's own data timeout.
    Drto,
    /// Another data error, which `RINTSTS` names, or a fault of the host.
    Other,
}

/// A failed command with data, as the controller showed it before it was reset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DataFault {
    pub stage: DataStage,
    pub regs: HostRegs,
}

const _: () = assert!(core::mem::size_of::<DataFault>() <= 64 && !core::mem::needs_drop::<DataFault>());

impl fmt::Display for DataFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let stage = match self.stage {
            DataStage::Busy => "busy",
            DataStage::FifoReset => "fifo_reset",
            DataStage::CmdPoll => "cmd_poll",
            DataStage::Rto => "rto",
            DataStage::ResponseCrc => "response_crc",
            DataStage::Refused => "refused",
            DataStage::DataStall => "data_stall",
            DataStage::Drto => "drto",
            DataStage::Other => "other",
        };
        let r = &self.regs;
        write!(f, "stage={stage} resp0={:08x} rintsts={:08x} status={:08x} tcbcnt={} tbbcnt={} ctrl={:08x} cardthrctl={:08x} fifoth={:08x} verid={:08x}",
            r.resp0, r.rintsts, r.status, r.tcbcnt, r.tbbcnt, r.ctrl, r.cardthrctl, r.fifoth, r.verid)
    }
}

/// Call [`DwMmcSdio::init`] first.
pub struct DwMmcSdio<M: MmioSpace> {
    mmio: M,
    config: SdioConfig,
    /// 80 clocks go ahead of the next command, the first one after a start or a power-up.
    send_init: bool,
    /// The controller has taken a stop of the card clock, and no start since.
    clock_stopped: bool,
    /// The rate last set.
    card_hz: u32,
    /// A sample phase passed at this rate, with no CRC error since.
    is_tuned: bool,
    irq: Option<SdioIrqBit>,
    /// The card interrupt goes through to the interrupt controller.
    irq_enabled: bool,
    /// `RINTSTS` ahead of the last CMD11.
    before_cmd11: u32,
    switch_status: Option<SwitchStatus>,
    /// The controller is in an unknown state: not started, or a reset after a failed transfer did not
    /// work. No command goes out until [`DwMmcSdio::init`] or [`DwMmcSdio::set_clock_hz`] succeeds.
    needs_recovery: bool,
    /// A wait failed because the system clock stood still. Cleared when a tuning starts.
    timer_fault: Cell<bool>,
    /// How long a transfer may move nothing.
    data_stall_us: u64,
    /// Of the command under way. `Other` from a good response on.
    stage: DataStage,
    data_fault: Option<DataFault>,
    clock_fault: Option<ClockFault>,
}

const _: () = assert!(core::mem::size_of::<SdioConfig>() <= 24 && !core::mem::needs_drop::<SdioConfig>());

impl<M: MmioSpace> DwMmcSdio<M> {
    pub const fn new(mmio: M, config: SdioConfig) -> Self {
        Self { mmio, config, send_init: true, clock_stopped: false, card_hz: 0, is_tuned: false, irq: None, irq_enabled: false, before_cmd11: 0, switch_status: None, needs_recovery: true, timer_fault: Cell::new(false),
            data_stall_us: DATA_STALL_US, stage: DataStage::Other, data_fault: None, clock_fault: None }
    }

    fn r(&self, off: u64) -> u32 {
        self.mmio.read32(self.config.base + off)
    }
    fn w(&self, off: u64, v: u32) {
        self.mmio.write32(self.config.base + off, v)
    }

    /// [`poll_until`], with a clock that stands still told apart from a condition that stays away.
    fn poll(&self, timeout_us: u64, done: impl FnMut() -> bool) -> SocResult<()> {
        let start = self.mmio.now_us();
        // Every pause that worked moved the clock on, so only a failed one ends it ahead of time.
        poll_until(&self.mmio, timeout_us, done).map_err(|e| {
            if self.mmio.now_us().wrapping_sub(start) < timeout_us { self.clock_stands_still() } else { e }
        })
    }

    fn pause(&self, us: u64) -> SocResult<()> {
        self.mmio.try_delay_us(us).map_err(|_| self.clock_stands_still())
    }

    /// A fault of the host: a `Timeout` would blame the card.
    fn clock_stands_still(&self) -> SocError {
        self.timer_fault.set(true);
        SocError::Io
    }

    /// Resets the controller. Leaves the card clock stopped, a 1-bit bus and no interrupt. A
    /// config it cannot run with is refused before anything is written.
    pub fn init(&mut self) -> SocResult<()> {
        let SdioConfig { fifo_words, src_hz, max_hz, .. } = self.config;
        if !(2..=0x1000).contains(&fifo_words) || src_hz == 0 || max_hz < MIN_CARD_HZ {
            return Err(SocError::InvalidArg);
        }
        self.card_powered_up();
        (self.irq, self.irq_enabled, self.switch_status) = (None, false, None);
        self.set_power(true);
        self.w(CLKENA, 0);
        self.w(IDINTEN, 0);
        self.w(BMOD, 0);
        self.needs_recovery = true;
        self.reset(CTRL_ALL_RESETS)?;
        self.needs_recovery = false;
        self.w(INTMASK, 0);
        self.w(RINTSTS, u32::MAX);
        self.w(TMOUT, TIMEOUTS);
        let half = fifo_words / 2;
        self.w(FIFOTH, (2 << 28) | ((half - 1) << 16) | half);
        self.w(CTYPE, 0);
        self.w(UHS_REG, UHS_VOLT_1V8);
        self.stop_clock(0)
    }

    /// Call when the card gets its power back: its next command needs the first clocks again, and a
    /// tuning is over.
    pub fn card_powered_up(&mut self) {
        self.send_init = true;
        self.is_tuned = false;
    }

    /// The controller's own word on the card's power, on after [`DwMmcSdio::init`]. Off only with the card clock stopped.
    pub fn set_power(&mut self, on: bool) { self.w(PWREN, u32::from(on)); }

    /// Runs `resets`. The only other bit of `CTRL` in use here lets the card interrupt through, and stays.
    fn reset(&self, resets: u32) -> SocResult<()> {
        self.w(CTRL, resets | if self.irq_enabled { CTRL_INT_ENABLE } else { 0 });
        self.poll(CMD_TIMEOUT_US, || self.r(CTRL) & resets == 0).map_err(|_| SocError::Io)
    }

    /// Brings the controller back after a fault. Until that works it takes no command.
    fn recover(&mut self, resets: u32) -> SocResult<()> {
        self.needs_recovery = true;
        self.reset(resets)?;
        self.w(RINTSTS, INT_COMMAND_AND_DATA);
        // A reset needs the clock settings handed over again.
        self.latch_clock(0)?;
        self.needs_recovery = false;
        Ok(())
    }

    /// Waits until the controller has taken the last write to `CMD`. One that does not is broken,
    /// which is no silent card. A refusal stays in `RINTSTS` for [`DwMmcSdio::regs`]: whatever writes
    /// `CMD` next clears it first.
    fn wait_taken(&self) -> SocResult<()> {
        self.poll(CMD_TIMEOUT_US, || self.r(CMD) & CMD_START == 0).map_err(|_| SocError::Io)?;
        if self.r(RINTSTS) & INT_HLE != 0 { return Err(SocError::Io); }
        Ok(())
    }

    /// Hands `CLKDIV` and `CLKENA` to the card side. `extra` is `CMD_VOLT_SWITCH` for CMD11,
    /// `CMD_WAIT_PRVDATA` to stop a running clock on an idle bus ahead of a change, and 0 otherwise. A
    /// plain stop does not wait: a card that holds data line 0 low must not keep its clock running. Nor
    /// does anything once the clock is off: a card without a clock cannot let go of that line.
    fn latch_clock(&self, extra: u32) -> SocResult<()> {
        // An old refusal is not this one's. The card interrupts stay.
        self.w(RINTSTS, INT_HLE);
        self.w(CMD, CMD_START | CMD_USE_HOLD_REG | CMD_UPDATE_CLOCK_ONLY | extra);
        self.wait_taken()
    }

    /// `extra` as for [`DwMmcSdio::latch_clock`]. An update that is not taken ends in a reset.
    fn stop_clock(&mut self, extra: u32) -> SocResult<()> {
        self.clock_stopped = false;
        self.is_tuned = false;
        self.w(CLKENA, 0);
        // A command that never ended blocks the update.
        if self.latch_clock(extra).is_err() || self.needs_recovery {
            self.record_clock_fault(ClockStep::Stop);
            self.recover(CTRL_ALL_RESETS)?;
        }
        self.clock_stopped = true;
        Ok(())
    }

    /// Whether the card clock is known to be off, as of now. `CLKENA` alone does not say: the card
    /// side may not have taken it. Nor does this host's own last stop: someone else may have started
    /// the clock since.
    pub fn is_stopped(&self) -> bool {
        self.clock_stopped && self.r(CLKENA) == 0
    }

    /// Runs the card clock at `hz` or the nearest rate below it, and returns that rate. 0 masks the
    /// card interrupt and stops the clock. A rate out of range changes nothing. Any change ends a
    /// tuning, and resets a controller that a failed transfer left in an unknown state. One that does not
    /// take the new rate is reset and asked once more; [`DwMmcSdio::take_clock_fault`] tells. If it still
    /// does not, or if the card stays busy for too long, the clock is stopped. From there the next change
    /// waits for nobody.
    pub fn set_clock_hz(&mut self, hz: u32) -> SocResult<u32> {
        self.clock_fault = None;
        if hz == 0 {
            self.disable_sdio_irq();
            return self.stop_clock(0).map(|()| 0);
        }
        if !(MIN_CARD_HZ..=self.config.max_hz).contains(&hz) {
            return Err(SocError::InvalidArg);
        }
        let src = self.config.src_hz;
        let div = clk_div(src, u64::from(hz))?;
        // At most `hz`, so it fits.
        let reached = if div == 0 { src } else { src / (2 * u64::from(div)) } as u32;
        if reached < MIN_CARD_HZ {
            return Err(SocError::InvalidArg);
        }
        // A stopped card has no transfer to finish, and one cut off by a reset needs clocks to let go.
        let wait = if self.is_stopped() { 0 } else {
            if let Err(e) = self.wait_not_busy() {
                self.record_clock_fault(ClockStep::Stop);
                // The change is off, and the card may not keep the old clock either.
                self.stop_clock(0)?;
                return Err(e);
            }
            // The data side ends a few card clocks after `INT_DTO`, and needs those clocks. One that
            // never ends, with the bus free, is the controller's fault: `stop_clock` resets it.
            if self.poll(CMD_TIMEOUT_US, || self.is_data_idle()).is_err() { self.needs_recovery = true; }
            CMD_WAIT_PRVDATA
        };
        self.stop_clock(wait)?;
        if let Err((step, _)) = self.start_clock(div) {
            self.record_clock_fault(step);
            self.w(CLKENA, 0);
            let retried = self.recover(CTRL_ALL_RESETS).and_then(|()| self.start_clock(div).map_err(|(_, e)| e));
            if let Err(e) = retried {
                // No register tells whether the card side took the start after all, perhaps right after the time
                // limit. Only a stop that it takes says that the clock is off. With that on record the next
                // change does not wait for a card without a clock.
                self.stop_clock(0)?;
                return Err(e);
            }
        }
        self.clock_stopped = false;
        self.card_hz = reached;
        Ok(reached)
    }

    /// Sets the divider of a stopped clock, then starts it.
    fn start_clock(&self, div: u32) -> Result<(), (ClockStep, SocError)> {
        self.w(CLKSRC, 0);
        self.w(CLKDIV, div);
        self.latch_clock(0).map_err(|e| (ClockStep::Divider, e))?;
        // Without `CLKENA_LOW_PWR`: a card needs its clock to raise an interrupt.
        self.w(CLKENA, 1);
        self.latch_clock(0).map_err(|e| (ClockStep::Start, e))
    }

    /// Goes before any reset or stop, which clear what there is to see. The first fault of a change stays.
    fn record_clock_fault(&mut self, step: ClockStep) {
        if self.clock_fault.is_none() { self.clock_fault = Some(ClockFault { step, cmd: self.r(CMD), clkena: self.r(CLKENA), regs: self.regs() }); }
    }

    /// Ends a tuning.
    pub fn set_four_bits(&mut self, four: bool) {
        self.is_tuned = false;
        self.w(CTYPE, u32::from(four));
    }

    /// The card holds data line 0 low.
    fn is_busy(&self) -> bool {
        self.r(STATUS) & STATUS_DATA_BUSY != 0
    }

    /// Neither the card nor the controller's data side is at work.
    fn is_data_idle(&self) -> bool {
        self.r(STATUS) & (STATUS_DATA_BUSY | STATUS_DATA_MC_BUSY) == 0
    }

    fn wait_not_busy(&self) -> SocResult<()> {
        self.poll(DATA_TIMEOUT_US, || !self.is_busy())
    }

    /// Limits how long a transfer may move nothing, and how long one waits for a busy card before it
    /// starts. Never longer than the 1 s it is without this.
    pub fn set_data_stall_us(&mut self, us: u64) { self.data_stall_us = us.min(DATA_STALL_US); }

    /// The fault of the last command with data, if it failed and this was not asked before.
    pub fn take_data_fault(&mut self) -> Option<DataFault> { self.data_fault.take() }

    /// What went wrong first in the last [`DwMmcSdio::set_clock_hz`], if anything did and this was not asked
    /// before. If that change succeeded, a reset of the controller helped.
    pub fn take_clock_fault(&mut self) -> Option<ClockFault> { self.clock_fault.take() }

    pub fn regs(&self) -> HostRegs {
        HostRegs {
            verid: self.r(VERID), hcon: self.r(HCON), ctrl: self.r(CTRL), cardthrctl: self.r(CARDTHRCTL), fifoth: self.r(FIFOTH),
            ctype: self.r(CTYPE), clkdiv: self.r(CLKDIV), tmout: self.r(TMOUT), blksiz: self.r(BLKSIZ), bytcnt: self.r(BYTCNT),
            resp0: self.r(RESP0), rintsts: self.r(RINTSTS), status: self.r(STATUS), tcbcnt: self.r(TCBCNT), tbbcnt: self.r(TBBCNT),
        }
    }

    /// Goes before any reset, which clears what there is to see.
    fn record_data_fault(&mut self, result: SocResult<u32>) {
        let regs = self.regs();
        let stage = match (self.stage, result) {
            (DataStage::Other, Ok(_)) => DataStage::Refused,
            (DataStage::Other, Err(_)) if regs.rintsts & INT_DRTO != 0 => DataStage::Drto,
            (DataStage::Other, Err(SocError::Timeout)) if regs.rintsts & INT_DATA_ERRORS == 0 => DataStage::DataStall,
            (stage, _) => stage,
        };
        self.data_fault = Some(DataFault { stage, regs });
    }

    /// Sends a command, moves its data and waits for the end of both, busy time included. Returns
    /// bits [39:8] of the response, or 0 for a command without one.
    ///
    /// `Timeout` is a card that does not answer, `Crc` a damaged answer or damaged data, and
    /// everything else a fault of the controller or the caller. After a failed transfer the caller
    /// ends the card's side with a write to CCCR 0x06. Above the rate of SDR50, only the block that
    /// [`DwMmcSdio::tune`] reads moves before a tuning, and again after a CRC error that either side
    /// reports.
    ///
    /// If the controller cannot be reset after a failed transfer, that is the error, and every command
    /// is an `Io` until [`DwMmcSdio::set_clock_hz`] brings it back.
    pub fn send_cmd(&mut self, index: u8, arg: u32, resp: SdioResp, data: SdioData<'_>) -> SocResult<u32> {
        let shape = data.shape();
        if index > 63 || shape.is_some_and(|(len, block)| !is_shape_valid(len, block)) {
            return Err(SocError::InvalidArg);
        }
        if self.needs_recovery { return Err(SocError::Io); }
        if shape.is_some() && !data.is_tuning_block(index) && !self.is_tuned && self.card_hz > BusSpeed::Sdr50.max_hz() {
            return Err(SocError::InvalidArg);
        }
        let is_abort = index == 52 && arg & IO_ABORT_MASK == IO_ABORT;
        if shape.is_some() {
            (self.data_fault, self.stage) = (None, DataStage::Busy);
            if let Err(e) = self.poll(self.data_stall_us, || self.is_data_idle()) {
                self.record_data_fault(Err(e));
                return Err(e);
            }
        } else if !is_abort {
            self.wait_not_busy()?;
        }
        if let Some((len, block)) = shape {
            if let Err(e) = self.reset(CTRL_FIFO_RESET) {
                self.needs_recovery = true;
                self.stage = DataStage::FifoReset;
                self.record_data_fault(Err(e));
                return Err(e);
            }
            self.w(BLKSIZ, u32::from(block));
            self.w(BYTCNT, len as u32);
        }
        let result = self.exchange(index, arg, resp, is_abort, data);
        if result == Err(SocError::Crc) { self.is_tuned = false; }
        if shape.is_some() && !matches!(result, Ok(r) if !is_refused(resp, r)) {
            self.record_data_fault(result);
            // The card side may still wait for `BYTCNT` bytes. Only a controller reset ends that.
            self.recover(CTRL_RESET | CTRL_FIFO_RESET)?;
        }
        result
    }

    fn exchange(&mut self, index: u8, arg: u32, resp: SdioResp, is_abort: bool, data: SdioData<'_>) -> SocResult<u32> {
        let mut flags = command_flags(index, resp, &data, is_abort);
        if self.send_init {
            flags |= CMD_SEND_INIT;
        }
        self.stage = DataStage::CmdPoll;
        if index == 11 { self.before_cmd11 = self.r(RINTSTS); }
        self.w(RINTSTS, INT_COMMAND_AND_DATA);
        self.w(CMDARG, arg);
        self.w(CMD, flags);
        self.wait_taken()?;
        self.send_init = false;

        let done = INT_CMD_DONE | INT_RTO | INT_RE | if index == 11 { INT_VOLT_SWITCH } else { 0 };
        let mut st = 0;
        self.poll(CMD_TIMEOUT_US, || {
            st = self.r(RINTSTS);
            st & done != 0
        }).map_err(|_| SocError::Io)?;
        self.w(RINTSTS, st & (INT_CMD_DONE | INT_RTO | INT_RE | INT_RCRC));
        if resp == SdioResp::None {
            return Ok(0);
        }
        if st & INT_RTO != 0 {
            self.stage = DataStage::Rto;
            return Err(SocError::Timeout);
        }
        if st & INT_RE != 0 || (st & INT_RCRC != 0 && resp != SdioResp::R4) {
            self.stage = DataStage::ResponseCrc;
            return Err(SocError::Crc);
        }
        self.stage = DataStage::Other;
        let response = self.r(RESP0);
        if reports_crc_error(resp, response) { self.is_tuned = false; }
        if is_refused(resp, response) {
            return Ok(response);
        }
        match data {
            SdioData::None if resp == SdioResp::R1b => self.wait_not_busy()?,
            SdioData::None => {}
            SdioData::Read { buf, .. } => self.read_fifo(buf)?,
            SdioData::Write { buf, .. } => self.write_fifo(buf)?,
        }
        Ok(response)
    }

    /// Bytes fill the FIFO's words from the low end; the last word may hold fewer than 4.
    fn read_fifo(&self, buf: &mut [u8]) -> SocResult<()> {
        let mut words = buf.chunks_mut(4);
        let mut idle = Idle { since_us: self.mmio.now_us(), polls: 0 };
        loop {
            // Before the count: once the transfer is over, the FIFO holds all that is left of it.
            let st = self.r(RINTSTS);
            if let Some(e) = DwMmc::<M>::data_error(st) { return Err(e); }
            let count = status_fifo_count(self.r(STATUS)) as usize;
            if count > words.len() { return Err(SocError::Io); }
            for word in words.by_ref().take(count) {
                word.copy_from_slice(&self.r(DATA).to_le_bytes()[..word.len()]);
            }
            self.w(RINTSTS, INT_RXDR);
            if st & INT_DTO != 0 {
                self.w(RINTSTS, INT_DTO);
                return if words.len() == 0 { Ok(()) } else { Err(SocError::Io) };
            }
            self.check_stall(count != 0, &mut idle)?;
        }
    }

    fn write_fifo(&self, buf: &[u8]) -> SocResult<()> {
        let mut words = buf.chunks(4);
        let mut idle = Idle { since_us: self.mmio.now_us(), polls: 0 };
        loop {
            let st = self.r(RINTSTS);
            if let Some(e) = DwMmc::<M>::data_error(st & INT_WRITE_ERRORS) { return Err(e); }
            if st & INT_DTO != 0 {
                self.w(RINTSTS, INT_DTO);
                // Over before it had all of the data.
                if words.len() != 0 { return Err(SocError::Io); }
                return self.wait_not_busy();
            }
            let room = self.config.fifo_words.saturating_sub(status_fifo_count(self.r(STATUS))) as usize;
            let mut moved = false;
            for _ in 0..room.min(words.len()) {
                // No word goes into a transfer that has ended; the next turn says how it did.
                if self.r(RINTSTS) & (INT_DTO | INT_WRITE_ERRORS) != 0 { break; }
                let Some(word) = words.next() else { break };
                let mut bytes = [0; 4];
                bytes[..word.len()].copy_from_slice(word);
                self.w(DATA, u32::from_le_bytes(bytes));
                moved = true;
            }
            self.w(RINTSTS, INT_TXDR);
            self.check_stall(moved, &mut idle)?;
        }
    }

    fn check_stall(&self, moved: bool, idle: &mut Idle) -> SocResult<()> {
        let now = self.mmio.now_us();
        if moved {
            *idle = Idle { since_us: now, polls: 0 };
        } else if now.wrapping_sub(idle.since_us) >= self.data_stall_us || idle.polls >= self.data_stall_us {
            return Err(SocError::Timeout);
        } else {
            idle.polls += 1;
            self.pause(1)?;
        }
        Ok(())
    }

    /// The clock stop and restart after an accepted CMD11; the pads stay at 1.8 V. Clears the card
    /// interrupt bits: none is a request yet. On an error the card clock is off.
    pub fn switch_signal_1v8(&mut self) -> SocResult<()> {
        let result = self.run_switch();
        self.switch_status = result.ok();
        let switched = result.map(|_| ());
        self.w(RINTSTS, INT_COMMAND_AND_DATA);
        if switched.is_err() {
            self.w(CLKENA, 0);
            match self.latch_clock(CMD_VOLT_SWITCH) {
                Ok(()) => self.clock_stopped = true,
                Err(_) => self.stop_clock(0)?,
            }
        }
        switched
    }

    /// What the last voltage switch left in `RINTSTS`, if it worked.
    pub fn switch_status(&self) -> Option<SwitchStatus> { self.switch_status }

    fn run_switch(&self) -> SocResult<SwitchStatus> {
        if self.is_stopped() { return Err(SocError::InvalidArg); }
        self.poll(SWITCH_TIMEOUT_US, || self.is_busy())?;
        self.w(CLKENA, 0);
        self.latch_clock(CMD_VOLT_SWITCH)?;
        self.w(UHS_REG, UHS_VOLT_1V8);
        // A card that did not get this time must not get its clock back.
        self.pause(SWITCH_CLOCK_OFF_US)?;
        self.w(CLKENA, 1);
        self.latch_clock(CMD_VOLT_SWITCH)?;
        self.poll(SWITCH_TIMEOUT_US, || !self.is_busy())?;
        let switched = self.r(RINTSTS);
        self.w(RINTSTS, SdioIrqBit::BOTH);
        self.pause(IRQ_SETTLE_US)?;
        Ok(SwitchStatus { before_cmd11: self.before_cmd11, switched, cleared: self.r(RINTSTS) })
    }

    /// CMD52 to function 0. A refused one is an `Io`.
    fn direct(&mut self, address: u8, write: Option<u8>) -> SocResult<u8> {
        let arg = u32::from(address) << 9 | write.map_or(0, |v| 1 << 31 | u32::from(v));
        let r5 = self.send_cmd(52, arg, SdioResp::R5, SdioData::None)?;
        if is_refused(SdioResp::R5, r5) { return Err(SocError::Io); }
        Ok(r5 as u8)
    }

    /// Writes a register of function 0 and reads it back.
    fn write_checked(&mut self, address: u8, value: u8) -> SocResult<()> {
        self.direct(address, Some(value))?;
        if self.direct(address, None)? != value { return Err(SocError::Io); }
        Ok(())
    }

    /// Finds the bit that follows the card interrupt, with one that `function`, 1 to 7, is raising on
    /// a selected card. Neither bit may be set while the card's interrupts are off, before and after,
    /// and exactly one while they are on. Leaves the card's interrupts off, or reports that it could
    /// not; `INTMASK` is not touched.
    pub fn verify_irq_bit(&mut self, function: u8) -> Result<SdioIrqBit, IrqError> {
        self.irq = None;
        if !(1..=7).contains(&function) { return Err(SocError::InvalidArg.into()); }
        self.check_irq_quiet()?;
        let found = self.find_irq_bit(function);
        let is_quiet = self.check_irq_quiet();
        // First: a card whose interrupts may still be on matters more than why the search failed.
        is_quiet?;
        let bit = found?;
        self.irq = Some(bit);
        Ok(bit)
    }

    /// Turns the card's interrupts off and clears the latch, which has to stay clear.
    fn check_irq_quiet(&mut self) -> Result<(), IrqError> {
        self.write_checked(CCCR_INT_ENABLE, 0)?;
        self.w(RINTSTS, SdioIrqBit::BOTH);
        self.pause(IRQ_SETTLE_US)?;
        let status = self.r(RINTSTS);
        if status & SdioIrqBit::BOTH != 0 { return Err(IrqError::Ambiguous(status)); }
        Ok(())
    }

    fn find_irq_bit(&mut self, function: u8) -> Result<SdioIrqBit, IrqError> {
        self.write_checked(CCCR_INT_ENABLE, 1 | 1 << function)?;
        let mut polls = 0;
        while self.direct(CCCR_INT_PENDING, None)? & 1 << function == 0 {
            if polls >= IRQ_POLLS { return Err(IrqError::NotRaised(function)); }
            polls += 1;
            self.pause(IRQ_POLL_US)?;
        }
        // Neither bit in time shows in the status below.
        let _ = self.poll(IRQ_TIMEOUT_US, || self.r(RINTSTS) & SdioIrqBit::BOTH != 0);
        self.pause(IRQ_SETTLE_US)?;
        let status = self.r(RINTSTS);
        SdioIrqBit::only_one_in(status).ok_or(IrqError::Ambiguous(status))
    }

    /// Whether the card asks for service, masked or not.
    pub fn poll_irq(&self) -> Result<bool, IrqError> {
        let bit = self.irq.ok_or(IrqError::Unverified)?;
        Ok(self.r(RINTSTS) & bit.mask() != 0)
    }

    /// Clears the latched card interrupt. It comes back at once unless the card's cause is gone.
    pub fn ack_irq(&mut self) -> Result<(), IrqError> {
        let bit = self.irq.ok_or(IrqError::Unverified)?;
        self.w(RINTSTS, bit.mask());
        Ok(())
    }

    /// Where the card interrupt may show: in the bit that was measured, or else in either.
    fn irq_bits(&self) -> u32 { self.irq.map_or(SdioIrqBit::BOTH, SdioIrqBit::mask) }

    /// Lets the card interrupt through to the interrupt controller. Forgets what was latched before: a card
    /// that still asks holds its line, and is latched again at once.
    pub fn enable_sdio_irq(&mut self) {
        let base = self.config.base;
        self.w(RINTSTS, SdioIrqBit::BOTH);
        self.mmio.modify32(base + INTMASK, SdioIrqBit::BOTH, self.irq_bits());
        self.irq_enabled = true;
        self.mmio.modify32(base + CTRL, 0, CTRL_INT_ENABLE);
    }

    /// Masks the card interrupt. What is latched stays, see [`DwMmcSdio::sdio_irq_pending`].
    pub fn disable_sdio_irq(&mut self) {
        let base = self.config.base;
        self.mmio.modify32(base + INTMASK, SdioIrqBit::BOTH, 0);
        if core::mem::take(&mut self.irq_enabled) { self.mmio.modify32(base + CTRL, CTRL_INT_ENABLE, 0); }
    }

    /// Whether the card has asked for service since the latch was last cleared, masked or not. Unlike
    /// [`DwMmcSdio::poll_irq`] it needs no measured bit, and so may also report noise on the other one.
    pub fn sdio_irq_pending(&self) -> bool { self.r(RINTSTS) & self.irq_bits() != 0 }

    /// Moves a selected card and the clock to `speed`, tunes for SDR104, and returns the rate. The
    /// pads keep their level. Every mode but SDR12 needs 4 bits and a card that reports it.
    /// `set_phase` sets the board's sample phase, in degrees below 360.
    ///
    /// After a failure the bus is back at SDR12, or stopped if the card does not follow. No mode has
    /// run on hardware yet: a boot probe stays at its first clock.
    pub fn set_bus_speed(&mut self, speed: BusSpeed, set_phase: &mut dyn FnMut(u16)) -> SocResult<u32> {
        let support = match speed.support() {
            None => Ok(true),
            Some(_) if self.r(CTYPE) & 1 == 0 => Ok(false),
            Some((register, bit)) => self.direct(register, None).map(|v| v & bit != 0),
        };
        let result = match support {
            Ok(true) => self.change_speed(speed, set_phase),
            Ok(false) => return Err(SocError::InvalidArg),
            // A card that fails this may fail at its present rate.
            Err(e) => Err(e),
        };
        if result.is_err() && self.change_speed(BusSpeed::Sdr12, set_phase).is_err() { self.set_clock_hz(0)?; }
        result
    }

    /// The card changes its mode at a rate that every mode allows.
    fn change_speed(&mut self, speed: BusSpeed, set_phase: &mut dyn FnMut(u16)) -> SocResult<u32> {
        self.set_clock_hz(BusSpeed::Sdr12.max_hz().min(self.config.max_hz))?;
        set_phase(DEFAULT_PHASE_DEGREES);
        let old = self.direct(CCCR_BUS_SPEED, None)?;
        self.write_checked(CCCR_BUS_SPEED, old & !BUS_SPEED_SELECT | speed.select())?;
        let reached = self.set_clock_hz(speed.max_hz().min(self.config.max_hz))?;
        if speed == BusSpeed::Sdr104 { self.tune(set_phase)?; }
        Ok(reached)
    }

    /// Reads the CMD19 block once at each sample phase and keeps the centre of the longest range that
    /// passed, which it returns in degrees. `Crc` if none did, and `Io` if the system clock
    /// stands still or the controller needs a reset first.
    pub fn tune(&mut self, set_phase: &mut dyn FnMut(u16)) -> SocResult<u16> {
        // Ahead of the first phase: no command would go out to try it.
        if self.needs_recovery { return Err(SocError::Io); }
        if self.r(CTYPE) & 1 == 0 { return Err(SocError::InvalidArg); }
        self.is_tuned = false;
        self.timer_fault.set(false);
        let result = self.find_phase(set_phase);
        set_phase(*result.as_ref().unwrap_or(&DEFAULT_PHASE_DEGREES));
        self.is_tuned = result.is_ok();
        result
    }

    fn find_phase(&mut self, set_phase: &mut dyn FnMut(u16)) -> SocResult<u16> {
        let mut passed = 0;
        for step in 0..TUNING_STEPS {
            set_phase(step as u16 * TUNING_STEP_DEGREES);
            let mut buf = [0; TUNING_PATTERN.len()];
            let block_size = buf.len() as u16;
            match self.send_cmd(19, 0, SdioResp::R1, SdioData::Read { buf: &mut buf, block_size }) {
                Ok(r1) => passed |= u64::from(r1 & R1_ERRORS == 0 && buf == TUNING_PATTERN) << step,
                // A wrong phase damages or loses the block or the response. A controller that did
                // not come back from a reset is no wrong phase, and neither is a stopped clock.
                Err(e) if self.needs_recovery || self.timer_fault.get() => return Err(e),
                Err(_) => {}
            }
        }
        pick_step(passed).map(|step| step as u16 * TUNING_STEP_DEGREES).ok_or(SocError::Crc)
    }
}

/// The centre of the longest run of steps that passed, bit n for step n. Phases are angles, so a run
/// goes on from the last step to the first. If every step passed, it is half a turn.
fn pick_step(passed: u64) -> Option<u32> {
    let mut best = (0, 0);
    for start in 0..TUNING_STEPS {
        let length = (0..TUNING_STEPS).take_while(|n| passed >> ((start + n) % TUNING_STEPS) & 1 != 0).count() as u32;
        if length > best.0 { best = (length, start); }
    }
    match best {
        (0, _) => None,
        (TUNING_STEPS, _) => Some(TUNING_STEPS / 2),
        (length, start) => Some((start + (length - 1) / 2) % TUNING_STEPS),
    }
}

/// Since when, and for how many polls, a transfer has moved nothing.
struct Idle {
    since_us: u64,
    polls: u64,
}

/// Blocks of a size that is no multiple of the FIFO word would share words, which is not known to
/// work: such a size is only taken for a single block.
fn is_shape_valid(len: usize, block: u16) -> bool {
    let block = usize::from(block);
    block != 0 && len != 0 && len % block == 0 && len / block <= MAX_BLOCKS && (len == block || block % 4 == 0)
}

fn is_refused(resp: SdioResp, response: u32) -> bool {
    resp == SdioResp::R5 && response & R5_ERRORS != 0
}

fn reports_crc_error(resp: SdioResp, response: u32) -> bool {
    response & match resp {
        SdioResp::R1 | SdioResp::R1b => R1_CRC_ERROR,
        SdioResp::R5 | SdioResp::R6 => R5_R6_CRC_ERROR,
        SdioResp::None | SdioResp::R4 => 0,
    } != 0
}

fn command_flags(index: u8, resp: SdioResp, data: &SdioData<'_>, is_abort: bool) -> u32 {
    let flags = CMD_START | CMD_USE_HOLD_REG | u32::from(index)
        | if is_abort { CMD_STOP_ABORT } else { CMD_WAIT_PRVDATA }
        | if index == 11 { CMD_VOLT_SWITCH } else { 0 };
    flags | match resp {
        SdioResp::None => 0,
        SdioResp::R4 => CMD_RESP_EXPECTED,
        SdioResp::R1 | SdioResp::R1b | SdioResp::R5 | SdioResp::R6 => CMD_RESP_EXPECTED | CMD_CHECK_CRC,
    } | match data {
        SdioData::None => 0,
        SdioData::Read { .. } => CMD_DATA_EXPECTED,
        SdioData::Write { .. } => CMD_DATA_EXPECTED | CMD_WRITE,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mmio::{MockDevice, MockMmio, MockRegs};
    use std::{collections::VecDeque, rc::Rc};

    const B: u64 = 0xfe2c_0000;
    const FIFO: usize = 256;
    const CONFIG: SdioConfig = SdioConfig { base: B, fifo_words: FIFO as u32, src_hz: 24_000_000, max_hz: 150_000_000 };

    /// The controller, with a card that answers every command the same way.
    #[derive(Default)]
    struct Bus {
        response: u32,
        /// Raised instead of the end of the command, and with the first of the data.
        fault: u32,
        data_fault: u32,
        /// What the card sends.
        card: Vec<u8>,
        /// What it received, as whole FIFO words.
        got: Vec<u8>,
        /// Bytes of this transfer received.
        received: usize,
        fifo: VecDeque<u32>,
        pending: VecDeque<u32>,
        /// `CMD` and `CMDARG` of each command.
        sent: Vec<(u32, u32)>,
        /// The clock the card sees: the latched `CLKENA`.
        clock: u32,
        /// Reads of `STATUS` that still show busy, and what the next command or write adds.
        busy: u32,
        busy_after: u32,
        /// Data line 0 while a voltage switch runs. `Some(true)`: low until the clock is back.
        switching: Option<bool>,
        ignores_cmd11: bool,
        /// Card interrupt bits that a switch latches.
        switch_irqs: u32,
        holds_after_switch: bool,
        /// `CMD` is never taken.
        dead: bool,
        /// Commands are taken but never end.
        silent: bool,
        /// Status bits the transfer never raises.
        withheld: u32,
        stuck_busy: bool,
        /// Data line 0 is low while the card has no clock. An update that waits is not taken then.
        busy_when_stopped: bool,
        fifo_resets: u32,
        /// The card side waits for data.
        armed: bool,
        /// Reads of `STATUS` that show the data side at work after the end of the data, and how many
        /// each transfer adds. Until then the controller refuses a clock update that does not wait.
        closing: u32,
        closing_after: u32,
        /// Clock updates are refused.
        refuses_update: bool,
        /// How the next update that starts the clock fails.
        fails_start: Option<FailedStart>,
        /// How many updates with the divider of a stopped clock are refused, not counting one right after a reset.
        refused_dividers: u32,
        /// The start fails as many times more.
        fails_again: u32,
        /// The card side takes that update after the driver gave up, and before the stop.
        takes_late: bool,
        /// A controller reset was not followed by a clock update yet.
        unlatched: bool,
        /// A reset of the controller never ends.
        stuck_reset: bool,
        /// Nor does one of the FIFO alone.
        stuck_fifo_reset: bool,
        /// A write ends after this many bytes.
        ends_early: Option<usize>,
        /// A CMD52 with this argument gets no answer, after so many that do.
        silent_direct: Option<(u32, u32)>,
        /// The registers from CCCR 0 on. With them CMD52 reads and writes, and the clock is checked
        /// against the bus speed.
        cccr: Option<[u8; 0x20]>,
        /// A bus speed the card takes and does not keep.
        forgets_speed: bool,
        /// The clock at the controller, for that check.
        src_hz: u32,
        /// The functions that ask for service, what the controller then raises, and what it always does.
        irq_cause: u8,
        irq_bits: u32,
        irq_noise: u32,
        /// The sample phase, and which ones CMD19 passes at.
        phase: Rc<Cell<u16>>,
        good_phase: Option<fn(u16) -> bool>,
        /// Error bits in the R1 of CMD19, by phase.
        tuning_r1: Option<fn(u16) -> u32>,
        /// A sample phase at which CMD19 never raises these status bits.
        hangs_at: Option<(u16, u32)>,
        /// A command that hangs there ends in `INT_RTO` after all, after this many reads of `RINTSTS`.
        late_rto: Option<u32>,
        /// Written words that the bus has not taken out of the FIFO yet. It takes 3 by each look at the status.
        unsent: usize,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum FailedStart { Refused, NeverTaken, TakenLate }

    impl Bus {
        /// The bus has moved all of the data.
        fn end_data(&mut self, regs: &mut MockRegs, bits: u32) {
            raise(regs, bits & !self.withheld);
            self.closing = self.closing_after;
            self.armed = self.withheld & INT_DTO != 0;
        }

        fn refill(&mut self, regs: &mut MockRegs) {
            while self.fifo.len() < FIFO {
                let Some(w) = self.pending.pop_front() else { break };
                self.fifo.push_back(w);
            }
            // The bus is done once the last word is in the FIFO.
            if self.pending.is_empty() { self.end_data(regs, INT_DTO); }
        }

        fn raise_irq(&self, regs: &mut MockRegs) {
            let enabled = self.cccr.map_or(0, |c| c[4]);
            let is_raised = enabled & 1 != 0 && enabled & self.irq_cause != 0;
            raise(regs, self.irq_noise | if is_raised { self.irq_bits } else { 0 });
        }

        fn direct(&mut self, regs: &MockRegs, arg: u32) {
            let Some(cccr) = &mut self.cccr else { return };
            cccr[5] = self.irq_cause;
            let at = (arg >> 9 & 0x1_ffff) as usize;
            if arg >> 31 != 0 {
                cccr[at] = match at {
                    0x13 if self.forgets_speed => cccr[at],
                    0x13 => cccr[at] & 1 | arg as u8 & !1,
                    _ => arg as u8,
                };
            }
            let limit = [25, 50, 100, 208][usize::from(cccr[0x13] >> 1 & 7)] * 1_000_000;
            let div = regs.get(B + CLKDIV);
            assert!(self.src_hz / (2 * div).max(1) <= limit, "too fast for the bus speed");
            self.response = 0x1000 | u32::from(cccr[at]);
        }

        /// What a tuning block meets at this phase: a lost response, a CRC error or a wrong byte.
        fn tuning(&mut self) -> (u32, u32) {
            self.card = TUNING_PATTERN.to_vec();
            let phase = self.phase.get();
            if self.good_phase.is_none_or(|good| good(phase)) { return (0, 0); }
            match phase / 10 % 3 {
                0 => (INT_RTO, 0),
                1 => (0, INT_DCRC),
                _ => { self.card[63] ^= 1; (0, 0) }
            }
        }

        fn command(&mut self, regs: &mut MockRegs, cmd: u32) {
            self.sent.push((cmd, regs.get(B + CMDARG)));
            assert_ne!(self.clock, 0, "a command without a clock");
            assert!(!self.armed, "a command while the card side waits for data");
            assert!(!self.unlatched, "a command without a clock update after a reset");
            self.armed = cmd & CMD_DATA_EXPECTED != 0;
            self.received = 0;
            assert!(regs.get(B + RINTSTS) & 0xffff == 0, "a stale status");
            let (mut fault, mut data_fault) = (self.fault, self.data_fault);
            match cmd & 0x3f {
                52 => {
                    let arg = regs.get(B + CMDARG);
                    self.direct(regs, arg);
                    if let Some((_, good)) = self.silent_direct.as_mut().filter(|s| s.0 == arg) {
                        if *good == 0 { fault = INT_RTO; } else { *good -= 1; }
                    }
                }
                19 => {
                    (fault, data_fault) = self.tuning();
                    let phase = self.phase.get();
                    self.withheld = self.hangs_at.filter(|h| h.0 == phase).map_or(0, |h| h.1);
                    if let Some(r1) = self.tuning_r1 { self.response = r1(self.phase.get()); }
                }
                _ => {}
            }
            regs.set(B + RESP0, self.response);
            if self.silent || self.withheld & INT_CMD_DONE != 0 { return; }
            raise(regs, if fault != 0 { fault } else { INT_CMD_DONE });
            self.raise_irq(regs);
            if fault != 0 { return; }
            if cmd & CMD_VOLT_SWITCH != 0 && !self.ignores_cmd11 {
                self.switching = Some(true);
                raise(regs, self.switch_irqs);
            }
            if cmd & CMD_DATA_EXPECTED == 0 {
                self.busy = self.busy_after;
                return;
            }
            assert!(self.fifo.is_empty(), "a FIFO with old data");
            if cmd & 0x3f == 53 && self.response & R5_ERRORS != 0 { return; }
            raise(regs, data_fault);
            if cmd & CMD_WRITE == 0 && data_fault == 0 {
                assert_eq!(regs.get(B + BYTCNT) as usize, self.card.len());
                self.pending = self.card.chunks(4).map(|c| {
                    // What the controller leaves in the unused bytes is not the caller's.
                    let mut w = [0xEE; 4];
                    w[..c.len()].copy_from_slice(c);
                    u32::from_le_bytes(w)
                }).collect();
                self.refill(regs);
            }
        }
    }

    fn raise(regs: &mut MockRegs, bits: u32) {
        let old = regs.get(B + RINTSTS);
        regs.set(B + RINTSTS, old | bits);
    }

    impl MockDevice for Bus {
        fn read(&mut self, regs: &mut MockRegs, addr: u64) -> Option<u32> {
            match addr - B {
                STATUS => {
                    let busy = self.stuck_busy || self.busy != 0 || self.switching == Some(true) || self.busy_when_stopped && self.clock == 0;
                    self.busy = self.busy.saturating_sub(1);
                    let closing = self.closing != 0;
                    self.closing = self.closing.saturating_sub(u32::from(self.closing != u32::MAX));
                    self.unsent = self.unsent.saturating_sub(3);
                    Some(((self.fifo.len() + self.unsent) as u32) << 17 | if busy { STATUS_DATA_BUSY } else { 0 } | if closing { STATUS_DATA_MC_BUSY } else { 0 })
                }
                DATA => {
                    let w = self.fifo.pop_front().expect("a read of an empty FIFO");
                    if !self.pending.is_empty() { self.refill(regs); }
                    Some(w)
                }
                RINTSTS if self.withheld & INT_CMD_DONE != 0 => {
                    if self.late_rto == Some(0) { raise(regs, INT_RTO); }
                    self.late_rto = self.late_rto.and_then(|reads| reads.checked_sub(1));
                    None
                }
                _ => None,
            }
        }

        fn write(&mut self, regs: &mut MockRegs, addr: u64, v: u32) -> bool {
            match addr - B {
                CTRL if self.stuck_reset && v & CTRL_RESET != 0 || self.stuck_fifo_reset && v == CTRL_FIFO_RESET => regs.set(addr, v),
                CTRL => {
                    if v & CTRL_FIFO_RESET != 0 {
                        (self.fifo.clear(), self.pending.clear());
                        self.unsent = 0;
                        self.fifo_resets += 1;
                    }
                    if v & CTRL_RESET != 0 {
                        (self.armed, self.unlatched, self.closing) = (false, true, 0);
                        // It also drops a command that was never taken.
                        regs.set(B + CMD, 0);
                    }
                    regs.set(addr, v & !CTRL_ALL_RESETS);
                }
                RINTSTS => { let old = regs.get(addr); regs.set(addr, old & !v); self.raise_irq(regs); }
                CLKENA if self.takes_late => {
                    // Between the time limit and this write, which comes too late for it.
                    (self.takes_late, self.clock) = (false, regs.get(addr));
                    regs.set(B + CMD, 0);
                    return false;
                }
                CMD if self.dead => regs.set(addr, v),
                CMD if self.busy_when_stopped && self.clock == 0 && v & CMD_UPDATE_CLOCK_ONLY != 0 && v & CMD_WAIT_PRVDATA != 0 => regs.set(addr, v),
                CMD if v & CMD_UPDATE_CLOCK_ONLY != 0 && (self.refuses_update || self.closing != 0 && v & CMD_WAIT_PRVDATA == 0) => raise(regs, INT_HLE),
                CMD if v & CMD_UPDATE_CLOCK_ONLY != 0 && self.clock == 0 && regs.get(B + CLKENA) == 0 && !self.unlatched && self.refused_dividers != 0 => {
                    self.refused_dividers -= 1;
                    raise(regs, INT_HLE);
                }
                CMD if v & CMD_UPDATE_CLOCK_ONLY != 0 && self.clock == 0 && regs.get(B + CLKENA) != 0 && self.fails_start.is_some() => {
                    if self.fails_start == Some(FailedStart::Refused) { raise(regs, INT_HLE); } else { regs.set(addr, v); }
                    self.takes_late = self.fails_start == Some(FailedStart::TakenLate);
                    if self.fails_again == 0 { self.fails_start = None; }
                    self.fails_again = self.fails_again.saturating_sub(1);
                }
                CMD if v & CMD_UPDATE_CLOCK_ONLY != 0 => {
                    if self.switching.is_some() { assert_ne!(v & CMD_VOLT_SWITCH, 0, "a clock change outside the switch"); }
                    let clock = regs.get(B + CLKENA);
                    if self.clock == 0 && clock != 0 && self.switching.is_some() {
                        self.switching = self.holds_after_switch.then_some(true);
                    }
                    self.clock = clock;
                    self.unlatched = false;
                }
                CMD => self.command(regs, v),
                DATA => {
                    self.unsent += 1;
                    assert!(self.unsent <= FIFO, "a word for a full FIFO");
                    self.got.extend(v.to_le_bytes());
                    self.received += 4;
                    if self.received >= self.ends_early.unwrap_or(regs.get(B + BYTCNT) as usize) {
                        self.busy = self.busy_after;
                        self.end_data(regs, INT_DTO | INT_SBE);
                    }
                }
                _ => return false,
            }
            true
        }
    }

    fn host(bus: Bus) -> DwMmcSdio<MockMmio<Bus>> {
        let mut host = DwMmcSdio::new(MockMmio::with_device(bus), CONFIG);
        host.init().unwrap();
        host.set_clock_hz(400_000).unwrap();
        host
    }

    fn bus(host: &DwMmcSdio<MockMmio<Bus>>) -> core::cell::RefMut<'_, Bus> { host.mmio.dev.borrow_mut() }

    /// The command bits without start, hold register, index and first clocks.
    fn flags(host: &DwMmcSdio<MockMmio<Bus>>) -> u32 {
        let (cmd, _) = *bus(host).sent.last().unwrap();
        assert_eq!(cmd & (CMD_START | CMD_USE_HOLD_REG), CMD_START | CMD_USE_HOLD_REG);
        cmd & !(CMD_START | CMD_USE_HOLD_REG | CMD_SEND_INIT | 0x3f)
    }

    fn plain(host: &mut DwMmcSdio<MockMmio<Bus>>, index: u8, resp: SdioResp) -> SocResult<u32> {
        host.send_cmd(index, 0, resp, SdioData::None)
    }

    fn read(host: &mut DwMmcSdio<MockMmio<Bus>>, buf: &mut [u8], block_size: u16) -> SocResult<u32> {
        host.send_cmd(53, 0x1000_0000, SdioResp::R5, SdioData::Read { buf, block_size })
    }

    fn write(host: &mut DwMmcSdio<MockMmio<Bus>>, buf: &[u8], block_size: u16) -> SocResult<u32> {
        host.send_cmd(53, 0x9000_0000, SdioResp::R5, SdioData::Write { buf, block_size })
    }

    fn pattern(len: usize) -> Vec<u8> { (0..len).map(|i| (i * 7 >> 3) as u8 ^ i as u8).collect() }

    #[test]
    fn init_leaves_a_quiet_controller_at_1v8() {
        let mut host = DwMmcSdio::new(MockMmio::with_device(Bus::default()), CONFIG);
        host.mmio.set(B + INTMASK, u32::MAX);
        host.init().unwrap();
        for (reg, value) in [(PWREN, 1), (INTMASK, 0), (TMOUT, 0xffff_ff40), (FIFOTH, 0x207f_0080), (CTYPE, 0), (UHS_REG, 1),
            (CLKENA, 0), (CTRL, 0), (BMOD, 0), (IDINTEN, 0)] { assert_eq!(host.mmio.get(B + reg), value, "{reg:#x}"); }
        assert_eq!(host.mmio.writes_to(B + CTRL), [CTRL_ALL_RESETS]);
        assert_eq!(host.mmio.writes_to(B + RINTSTS)[0], u32::MAX);
        assert!(host.is_stopped());
        for on in [false, true] {
            host.set_power(on);
            assert_eq!(host.mmio.get(B + PWREN), u32::from(on));
        }

        for config in [SdioConfig { fifo_words: 0, ..CONFIG }, SdioConfig { fifo_words: 1, ..CONFIG }, SdioConfig { fifo_words: 0x1001, ..CONFIG },
            SdioConfig { src_hz: 0, ..CONFIG }, SdioConfig { max_hz: MIN_CARD_HZ - 1, ..CONFIG }] {
            let mut host = DwMmcSdio::new(MockMmio::with_device(Bus::default()), config);
            assert_eq!(host.init(), Err(SocError::InvalidArg), "{config:?}");
            assert!(host.mmio.writes().is_empty() && !host.is_stopped(), "{config:?}");
        }

        /// Resets that never end.
        struct Stuck;
        impl MockDevice for Stuck {}
        let mut host = DwMmcSdio::new(MockMmio::with_device(Stuck), CONFIG);
        assert_eq!(host.init(), Err(SocError::Io));
        assert!(host.mmio.now_us() < 1_000_000);
    }

    #[test]
    fn the_clock_stays_at_or_below_what_was_asked() {
        let mut host = host(Bus::default());
        host.config.src_hz = 300_000_000;
        assert_eq!(host.set_clock_hz(150_000_000), Ok(150_000_000));
        assert_eq!((host.mmio.get(B + CLKDIV), host.mmio.get(B + CLKENA)), (1, 1), "no low-power bit");
        assert_eq!(host.set_clock_hz(149_000_000), Ok(75_000_000), "the next divider");
        host.mmio.clear_writes();
        // The last is in range, but 375 is no divider.
        for hz in [150_000_001, u32::MAX, MIN_CARD_HZ - 1, 1, 400_000] {
            assert_eq!(host.set_clock_hz(hz), Err(SocError::InvalidArg), "{hz}");
        }
        assert!(host.mmio.writes().is_empty(), "a refused rate changes nothing");
        host.config.src_hz = 24_000_000;
        assert_eq!((host.set_clock_hz(400_000), host.mmio.get(B + CLKDIV)), (Ok(400_000), 30));
        assert_eq!(host.set_clock_hz(100_000_000), Ok(24_000_000));
        assert_eq!(host.set_clock_hz(MIN_CARD_HZ), Err(SocError::InvalidArg), "300 is no divider");
        host.config.src_hz = 60_000;
        assert_eq!(host.set_clock_hz(50_000), Err(SocError::InvalidArg), "30 kHz is too slow");

        // Stopping also works with a card that holds the bus, and with the interrupt open.
        host.config.src_hz = CONFIG.src_hz;
        host.set_clock_hz(400_000).unwrap();
        host.mmio.set(B + INTMASK, SdioIrqBit::BOTH | INT_DTO);
        bus(&host).stuck_busy = true;
        assert_eq!(host.set_clock_hz(400_000), Err(SocError::Timeout), "no change during a transfer");
        assert_eq!(host.take_clock_fault().map(|fault| (fault.step, fault.clkena)), Some((ClockStep::Stop, 1)));
        assert_eq!((host.is_stopped(), bus(&host).clock), (true, 0), "and the old clock does not go on");
        assert_eq!(host.set_clock_hz(400_000), Ok(400_000), "the next change waits for nobody");
        // A controller that does not take that stop either is the fault to report.
        bus(&host).refuses_update = true;
        assert_eq!((host.set_clock_hz(400_000), host.is_stopped()), (Err(SocError::Io), false));
        bus(&host).refuses_update = false;
        assert_eq!(host.set_clock_hz(0), Ok(0));
        assert_eq!((host.mmio.get(B + INTMASK), host.mmio.get(B + CLKENA), bus(&host).clock), (INT_DTO, 0, 0));
        assert_eq!(host.set_clock_hz(400_000), Ok(400_000), "from a stop it starts all the same");
    }

    #[test]
    fn a_clock_change_waits_for_the_end_of_the_data() {
        let mut host = host(Bus { card: pattern(256), closing_after: 20, ..Bus::default() });
        let updates = |host: &DwMmcSdio<MockMmio<Bus>>| {
            let all = host.mmio.writes_to(B + CMD);
            all.into_iter().filter(|v| v & CMD_UPDATE_CLOCK_ONLY != 0).map(|v| v & CMD_WAIT_PRVDATA != 0).collect::<Vec<_>>()
        };
        let card_irqs = SdioIrqBit::BOTH;
        // From 400 kHz to 12 MHz right after a CMD53, with the refusal of an earlier update left over.
        assert_eq!(read(&mut host, &mut [0; 256], 256), Ok(0));
        assert_ne!(host.regs().status & STATUS_DATA_MC_BUSY, 0, "the transfer is over and the data side is not");
        host.mmio.set(B + RINTSTS, INT_HLE | card_irqs);
        host.mmio.clear_writes();
        assert_eq!((host.set_clock_hz(12_000_000), host.mmio.get(B + CLKDIV)), (Ok(12_000_000), 1));
        assert_eq!((updates(&host), host.mmio.writes_to(B + CTRL)), (vec![true, false, false], vec![]), "only the stop waits, and no reset is needed");
        assert_eq!((host.mmio.get(B + RINTSTS), bus(&host).clock), (card_irqs, 1), "the card interrupts stay latched");
        // The next transfer waits for it too, and a data side that never ends is reset.
        for _ in 0..2 { assert_eq!(read(&mut host, &mut [0; 256], 256), Ok(0)); }
        bus(&host).closing = u32::MAX;
        host.mmio.clear_writes();
        let before = host.mmio.now_us();
        assert_eq!(host.set_clock_hz(400_000), Ok(400_000));
        assert!(host.mmio.now_us() - before < 200_000);
        assert_eq!(host.mmio.writes_to(B + CTRL), [CTRL_ALL_RESETS]);
        assert_eq!(host.take_clock_fault().map(|fault| fault.step), Some(ClockStep::Stop));
        assert_eq!(read(&mut host, &mut [0; 256], 256), Ok(0));
        // A stop waits for nobody: neither the card nor the data side.
        (bus(&host).stuck_busy, bus(&host).closing) = (true, u32::MAX);
        host.mmio.clear_writes();
        assert_eq!((host.set_clock_hz(0), bus(&host).clock), (Ok(0), 0));
        assert!(updates(&host).iter().all(|&waits| !waits));
        // From a stop there is nothing to wait for.
        host.mmio.clear_writes();
        assert_eq!(host.set_clock_hz(400_000), Ok(400_000));
        assert_eq!(updates(&host), [false; 3]);
        // An update that is refused even after a reset is seen in the registers.
        (bus(&host).stuck_busy, bus(&host).refuses_update) = (false, true);
        assert_eq!(host.set_clock_hz(12_000_000), Err(SocError::Io));
        assert_eq!(host.regs().rintsts, INT_HLE | card_irqs);
        bus(&host).refuses_update = false;
        assert_eq!(host.set_clock_hz(12_000_000), Ok(12_000_000));
        assert_eq!(read(&mut host, &mut [0; 256], 256), Ok(0));
    }

    #[test]
    fn a_card_busy_without_its_clock_does_not_block_a_clock_change() {
        let mut host = host(Bus { card: pattern(256), closing_after: 20, busy_when_stopped: true, ..Bus::default() });
        assert_eq!(read(&mut host, &mut [0; 256], 256), Ok(0));
        host.mmio.clear_writes();
        let before = host.mmio.now_us();
        assert_eq!(host.set_clock_hz(12_000_000), Ok(12_000_000));
        assert!(host.mmio.now_us() - before < 1_000, "nothing ran into a time limit");
        assert_eq!((host.mmio.writes_to(B + CTRL), host.mmio.get(B + CLKDIV), bus(&host).clock), (vec![], 1, 1));
        let mut buf = [0; 256];
        assert_eq!((read(&mut host, &mut buf, 256), buf.as_slice()), (Ok(0), pattern(256).as_slice()));
        // The same from a stop, where the line is low to begin with.
        assert_eq!(host.set_clock_hz(0), Ok(0));
        assert_ne!(host.regs().status & STATUS_DATA_BUSY, 0);
        assert_eq!(host.set_clock_hz(400_000), Ok(400_000));
        assert_eq!(host.regs().status & STATUS_DATA_BUSY, 0);
    }

    #[test]
    fn a_clock_update_that_fails_gets_one_reset_and_one_more_try() {
        for (step, fails) in [(ClockStep::Divider, None), (ClockStep::Start, Some(FailedStart::Refused)), (ClockStep::Start, Some(FailedStart::NeverTaken)),
            (ClockStep::Start, Some(FailedStart::TakenLate))] {
            let mut host = host(Bus { card: pattern(256), busy_when_stopped: true, ..Bus::default() });
            host.set_four_bits(true);
            let kept = |host: &DwMmcSdio<MockMmio<Bus>>| [CTYPE, UHS_REG, FIFOTH, TMOUT].map(|reg| host.mmio.get(B + reg));
            let before = kept(&host);
            (bus(&host).fails_start, bus(&host).refused_dividers) = (fails, u32::from(step == ClockStep::Divider));
            host.mmio.clear_writes();
            assert_eq!(host.set_clock_hz(12_000_000), Ok(12_000_000), "{step:?} {fails:?}");
            assert_eq!((host.is_stopped(), bus(&host).clock, host.mmio.get(B + CLKDIV)), (false, 1, 1));
            assert_eq!((host.mmio.writes_to(B + CTRL), kept(&host)), (vec![CTRL_ALL_RESETS], before), "the bus mode survives the reset");
            assert_eq!(host.mmio.writes_to(B + CLKENA), if step == ClockStep::Divider { vec![0, 0, 1] } else { vec![0, 1, 0, 1] });
            let fault = host.take_clock_fault().unwrap();
            assert_eq!((fault.step, fault.clkena, fault.regs.clkdiv), (step, u32::from(step == ClockStep::Start), 1));
            let refused = matches!(fails, None | Some(FailedStart::Refused));
            assert_eq!((fault.regs.rintsts & INT_HLE != 0, fault.cmd & CMD_START != 0), (refused, !refused), "{fails:?}");
            assert_eq!(host.take_clock_fault(), None);
            assert_eq!(read(&mut host, &mut [0; 256], 256), Ok(0));
            assert_eq!((host.set_clock_hz(400_000), host.take_clock_fault()), (Ok(400_000), None), "nothing is left over");
        }
        let fault = ClockFault { step: ClockStep::Start, cmd: 0xa020_0000, clkena: 1, regs: HostRegs { clkdiv: 1, rintsts: 0x1000, status: 0x206, ..host(Bus::default()).regs() } };
        assert_eq!(fault.to_string(), "step=start cmd=a0200000 clkena=1 clkdiv=1 rintsts=00001000 status=00000206");
    }

    #[test]
    fn a_clock_update_that_fails_twice_leaves_a_stopped_clock() {
        // Resets: the one before the second try, and one more for a stop that meets an update that hangs.
        for (step, fails, resets) in [(ClockStep::Divider, None, 1), (ClockStep::Start, Some(FailedStart::Refused), 1), (ClockStep::Start, Some(FailedStart::NeverTaken), 2),
            (ClockStep::Start, Some(FailedStart::TakenLate), 1)] {
            let mut host = host(Bus { card: pattern(256), busy_when_stopped: true, ..Bus::default() });
            (bus(&host).fails_start, bus(&host).fails_again) = (fails, 1);
            bus(&host).refused_dividers = if step == ClockStep::Divider { 2 } else { 0 };
            host.mmio.clear_writes();
            let before = host.mmio.now_us();
            assert_eq!(host.set_clock_hz(12_000_000), Err(SocError::Io), "{step:?} {fails:?}");
            assert!(host.mmio.now_us() - before < 1_000_000);
            assert_eq!((host.is_stopped(), host.mmio.get(B + CLKENA), bus(&host).clock), (true, 0, 0), "{fails:?}");
            assert_eq!(host.mmio.writes_to(B + CTRL).len(), resets, "{fails:?}");
            assert_eq!(host.take_clock_fault().map(|fault| fault.step), Some(step));
            // Data line 0 is low, and nothing waits for it.
            assert_ne!(host.regs().status & STATUS_DATA_BUSY, 0);
            let before = host.mmio.now_us();
            assert_eq!(host.set_clock_hz(400_000), Ok(400_000));
            assert!(host.mmio.now_us() - before < 1_000);
            assert_eq!((host.is_stopped(), bus(&host).clock), (false, 1));
            assert_eq!(read(&mut host, &mut [0; 256], 256), Ok(0));
        }
    }

    #[test]
    fn commands_carry_the_bits_of_their_response() {
        let mut host = host(Bus { response: 0x90ff_8000, ..Bus::default() });
        assert_eq!(plain(&mut host, 0, SdioResp::None), Ok(0));
        assert_eq!(flags(&host), CMD_WAIT_PRVDATA);
        assert_ne!(bus(&host).sent[0].0 & CMD_SEND_INIT, 0, "80 clocks before the first command");
        let checked = CMD_WAIT_PRVDATA | CMD_RESP_EXPECTED | CMD_CHECK_CRC;
        for (index, resp, expected) in [(5, SdioResp::R4, CMD_WAIT_PRVDATA | CMD_RESP_EXPECTED), (3, SdioResp::R6, checked),
            (7, SdioResp::R1b, checked), (11, SdioResp::R1, checked | CMD_VOLT_SWITCH)] {
            assert_eq!(plain(&mut host, index, resp), Ok(0x90ff_8000));
            assert_eq!(flags(&host), expected, "CMD{index}");
            bus(&host).switching = None;
        }
        assert!(bus(&host).sent[1..].iter().all(|c| c.0 & CMD_SEND_INIT == 0));
        host.card_powered_up();
        for expected in [CMD_SEND_INIT, 0] {
            plain(&mut host, 0, SdioResp::None).unwrap();
            assert_eq!(bus(&host).sent.last().unwrap().0 & CMD_SEND_INIT, expected, "once per power-up");
        }
        // The write to CCCR 0x06 must reach a card whose transfer never ended.
        bus(&host).response = 0x1008;
        bus(&host).stuck_busy = true;
        assert_eq!(host.send_cmd(52, 0x8000_0c01, SdioResp::R5, SdioData::None), Ok(0x1008));
        assert_eq!(flags(&host), CMD_STOP_ABORT | CMD_RESP_EXPECTED | CMD_CHECK_CRC);
        // Other registers, other functions and reads are ordinary commands, which wait.
        for arg in [0x0000_0c00, 0x8000_0e82, 0x9000_0c01] {
            assert_eq!(host.send_cmd(52, arg, SdioResp::R5, SdioData::None), Err(SocError::Timeout), "{arg:#x}");
        }
        bus(&host).stuck_busy = false;
        assert_eq!(host.send_cmd(52, 0x8000_0e82, SdioResp::R5, SdioData::None), Ok(0x1008));
        assert_eq!(flags(&host), checked);
        assert_eq!(plain(&mut host, 64, SdioResp::None), Err(SocError::InvalidArg));
    }

    #[test]
    fn command_faults_keep_their_kind() {
        let mut host = host(Bus::default());
        for (fault, resp, error) in [
            (INT_RTO, SdioResp::R4, Some(SocError::Timeout)),
            (INT_RTO | INT_CMD_DONE, SdioResp::R5, Some(SocError::Timeout)),
            (INT_RCRC | INT_CMD_DONE, SdioResp::R6, Some(SocError::Crc)),
            (INT_RCRC | INT_CMD_DONE, SdioResp::R4, None),
            (INT_RE, SdioResp::R1, Some(SocError::Crc)),
            (INT_HLE, SdioResp::R1, Some(SocError::Io)),
        ] {
            bus(&host).fault = fault;
            assert_eq!(plain(&mut host, 5, resp).err(), error, "{fault:#x}");
        }
        // A controller that is stuck is no silent card, and never holds the caller.
        for (dead, silent) in [(false, true), (true, false)] {
            (bus(&host).fault, bus(&host).dead, bus(&host).silent) = (0, dead, silent);
            let before = host.mmio.now_us();
            assert_eq!(plain(&mut host, 5, SdioResp::R4), Err(SocError::Io));
            assert!(host.mmio.now_us() - before < 1_000_000);
        }
        assert_eq!(host.set_clock_hz(0), Err(SocError::Io));
        assert_eq!((host.is_stopped(), host.mmio.get(B + CLKENA), bus(&host).clock), (false, 0, 1), "the card still has its clock");
        bus(&host).dead = false;
        assert_eq!(host.set_clock_hz(0), Ok(0));
        assert_eq!((host.is_stopped(), bus(&host).clock), (true, 0));
        host.set_clock_hz(400_000).unwrap();
        assert!(!host.is_stopped());
    }

    #[test]
    fn busy_after_r1b_is_waited_out() {
        let mut host = host(Bus { busy_after: 50, ..Bus::default() });
        assert_eq!(plain(&mut host, 7, SdioResp::R1b), Ok(0));
        assert_eq!(bus(&host).busy, 0);
        plain(&mut host, 7, SdioResp::R1).unwrap();
        assert_eq!(bus(&host).busy, 50, "only R1b waits");
        bus(&host).busy_after = u32::MAX;
        bus(&host).busy = 0;
        assert_eq!(plain(&mut host, 7, SdioResp::R1b), Err(SocError::Timeout));
    }

    #[test]
    fn data_of_any_length_crosses_the_fifo() {
        let mut host = host(Bus { busy_after: 3, ..Bus::default() });
        let blocks = [(512, 512), (1024, 512), (8 * 512, 512), (511 * 8, 8), (64, 4), (256, 256), (2 * 256, 256), (4 * 256, 256), (17 * 256, 256)];
        for (len, block) in (1..=9).chain([511]).map(|n| (n, n)).chain(blocks) {
            let data = pattern(len);
            bus(&host).card = data.clone();
            // Guard bytes on both sides of the caller's slice.
            let mut buf = vec![0x5a; len + 2];
            assert_eq!(read(&mut host, &mut buf[1..=len], block as u16), Ok(0), "{len} bytes");
            assert_eq!((&buf[1..=len], buf[0], buf[len + 1]), (&data[..], 0x5a, 0x5a));
            assert_eq!((host.mmio.get(B + BLKSIZ), host.mmio.get(B + BYTCNT)), (block as u32, len as u32));
            assert_eq!(flags(&host), CMD_WAIT_PRVDATA | CMD_RESP_EXPECTED | CMD_CHECK_CRC | CMD_DATA_EXPECTED, "no auto-stop");

            bus(&host).got.clear();
            assert_eq!(write(&mut host, &data, block as u16), Ok(0));
            let got = core::mem::take(&mut bus(&host).got);
            assert_eq!((&got[..len], got.len()), (&data[..], len.next_multiple_of(4)));
            assert!(got[len..].iter().all(|&b| b == 0), "nothing beyond the slice leaves");
            assert_ne!(flags(&host) & CMD_WRITE, 0);
            assert_eq!(bus(&host).busy, 0, "the card has stored it");
        }
        let sent = bus(&host).sent.len();
        for (len, block) in [(0, 4), (4, 0), (0, 0), (6, 4), (6, 3), (512 * 4, 4)] {
            assert_eq!(read(&mut host, &mut vec![0; len], block), Err(SocError::InvalidArg), "{len} / {block}");
            assert_eq!(write(&mut host, &vec![0; len], block), Err(SocError::InvalidArg), "{len} / {block}");
        }
        assert_eq!(bus(&host).sent.len(), sent);
    }

    #[test]
    fn a_failed_transfer_leaves_an_empty_fifo() {
        let mut host = host(Bus { card: pattern(8), ..Bus::default() });
        let mut buf = [0; 8];
        for (fault, error) in [(INT_DCRC, SocError::Crc), (INT_DRTO, SocError::Timeout), (INT_HTO, SocError::Timeout),
            (INT_FRUN, SocError::Io), (INT_EBE, SocError::Io)] {
            bus(&host).data_fault = fault;
            for is_read in [true, false] {
                bus(&host).fifo_resets = 0;
                let result = if is_read { read(&mut host, &mut buf, 8) } else { write(&mut host, &[0; 8], 8) };
                assert_eq!((result, bus(&host).fifo_resets), (Err(error), 2), "{fault:#x}: before and after");
            }
        }
        bus(&host).data_fault = INT_SBE;
        assert_eq!(read(&mut host, &mut buf, 8), Err(SocError::Io), "no start bit");
        bus(&host).data_fault = 0;
        assert_eq!(read(&mut host, &mut buf, 8), Ok(0), "the next transfer works");
        assert_eq!(buf[..], pattern(8));

        // A write that ends too soon, before the first word or after some, takes no further one.
        for (bytes, error_bits) in [(0, INT_DTO), (64, 0)] {
            (bus(&host).ends_early, bus(&host).data_fault) = (Some(bytes), error_bits);
            bus(&host).got.clear();
            assert_eq!(write(&mut host, &[1; 2048], 512), Err(SocError::Io), "{bytes}");
            assert_eq!(bus(&host).got.len(), bytes, "no word after the end");
        }
        (bus(&host).ends_early, bus(&host).data_fault) = (None, 0);
        assert_eq!(write(&mut host, &[1; 8], 8), Ok(0));

        // The transfer that never ends.
        bus(&host).withheld = INT_DTO;
        let before = host.mmio.now_us();
        assert_eq!(read(&mut host, &mut buf, 8), Err(SocError::Timeout));
        assert_eq!(write(&mut host, &buf, 8), Err(SocError::Timeout));
        assert!(host.mmio.now_us() - before < 3_000_000);

        // A refused CMD53 gives its flags at once, with no wait for data.
        (bus(&host).withheld, bus(&host).response, bus(&host).fifo_resets) = (0, 0x0800, 0);
        let before = host.mmio.now_us();
        assert_eq!(read(&mut host, &mut buf, 8), Ok(0x0800));
        assert!(host.mmio.now_us() - before < 1_000 && bus(&host).fifo_resets == 2);
        assert_eq!(write(&mut host, &buf, 8), Ok(0x0800));
        assert_eq!(host.mmio.writes_to(B + CTRL).last(), Some(&(CTRL_RESET | CTRL_FIFO_RESET)));
        // The mock takes no command while the card side still waits for that data.
        bus(&host).response = 0;
        assert_eq!(host.send_cmd(52, 0x8000_0c01, SdioResp::R5, SdioData::None), Ok(0));
        assert_eq!(read(&mut host, &mut buf, 8), Ok(0));
        assert_eq!((&buf[..], bus(&host).clock), (&pattern(8)[..], 1), "the clock runs on");
    }

    #[test]
    fn a_failed_transfer_shows_where_it_stopped() {
        let mut host = host(Bus { card: pattern(16), response: 0x2000, ..Bus::default() });
        for (reg, value) in [(VERID, 0x270a), (HCON, 1), (CARDTHRCTL, 0x0200_0001), (TCBCNT, 4), (TBBCNT, 8)] { host.mmio.set(B + reg, value); }
        host.set_data_stall_us(250_000);
        let mut buf = [0; 16];
        type Change = fn(&mut Bus);
        let cases: [(Change, DataStage, SocResult<u32>, u32); 9] = [
            (|b| b.stuck_busy = true, DataStage::Busy, Err(SocError::Timeout), 0),
            (|b| b.silent = true, DataStage::CmdPoll, Err(SocError::Io), 0),
            (|b| b.fault = INT_RTO, DataStage::Rto, Err(SocError::Timeout), 0),
            (|b| b.fault = INT_CMD_DONE | INT_RCRC, DataStage::ResponseCrc, Err(SocError::Crc), 0),
            (|b| b.response = 0x0900, DataStage::Refused, Ok(0x0900), 0),
            (|b| b.withheld = INT_DTO, DataStage::DataStall, Err(SocError::Timeout), 0),
            (|b| b.data_fault = INT_DRTO, DataStage::Drto, Err(SocError::Timeout), INT_DRTO),
            (|b| b.data_fault = INT_HTO, DataStage::Other, Err(SocError::Timeout), INT_HTO),
            (|b| b.data_fault = INT_DCRC, DataStage::Other, Err(SocError::Crc), INT_DCRC),
        ];
        for (change, stage, result, rintsts) in cases {
            assert_eq!(read(&mut host, &mut buf, 16), Ok(0x2000), "before {stage:?}");
            assert_eq!(host.take_data_fault(), None);
            change(&mut bus(&host));
            let before = host.mmio.now_us();
            assert_eq!(read(&mut host, &mut buf, 16), result, "{stage:?}");
            assert!(host.mmio.now_us() - before < 300_000, "{stage:?} ends within the shorter limit");
            let fault = host.take_data_fault().unwrap();
            assert_eq!((fault.stage, fault.regs.rintsts), (stage, rintsts), "seen before the reset clears it");
            assert_eq!((fault.regs.blksiz, fault.regs.bytcnt, fault.regs.clkdiv), (16, 16, 30));
            assert_eq!(host.take_data_fault(), None, "given once");
            let mut bus = bus(&host);
            (bus.stuck_busy, bus.silent, bus.fault, bus.response, bus.withheld, bus.data_fault) = (false, false, 0, 0x2000, 0, 0);
        }
        bus(&host).withheld = INT_DTO;
        read(&mut host, &mut buf, 16).unwrap_err();
        bus(&host).withheld = 0;
        // A command without data leaves the fault alone.
        plain(&mut host, 52, SdioResp::R5).unwrap();
        assert_eq!(host.take_data_fault().unwrap().to_string(), "stage=data_stall resp0=00002000 rintsts=00000000 status=00000000 \
            tcbcnt=4 tbbcnt=8 ctrl=00000000 cardthrctl=02000001 fifoth=207f0080 verid=0000270a");
        // A FIFO that stays in reset ends it before the command.
        bus(&host).stuck_fifo_reset = true;
        let sent = bus(&host).sent.len();
        assert_eq!(read(&mut host, &mut buf, 16), Err(SocError::Io));
        let fault = host.take_data_fault().unwrap();
        assert_eq!((fault.stage, fault.regs.ctrl, bus(&host).sent.len()), (DataStage::FifoReset, CTRL_FIFO_RESET, sent));
        assert!(fault.to_string().starts_with("stage=fifo_reset "));
        bus(&host).stuck_fifo_reset = false;
        host.set_clock_hz(400_000).unwrap();
        assert_eq!(read(&mut host, &mut buf, 16), Ok(0x2000));
        assert!(host.mmio.writes_to(B + CARDTHRCTL).is_empty(), "read only");
        host.set_data_stall_us(u64::MAX);
        assert_eq!(host.data_stall_us, DATA_STALL_US);
    }

    #[test]
    fn a_controller_that_does_not_recover_takes_no_command() {
        let mut host = host(Bus { card: pattern(8), ..Bus::default() });
        for refused in [false, true] {
            // After a failed transfer, and after one the card refused.
            (bus(&host).data_fault, bus(&host).response) = if refused { (0, 0x0800) } else { (INT_DCRC, 0) };
            bus(&host).stuck_reset = true;
            assert_eq!(write(&mut host, &[1; 8], 8), Err(SocError::Io), "not the card's fault any more");
            (bus(&host).data_fault, bus(&host).response) = (0, 0);
            let sent = bus(&host).sent.len();
            assert_eq!(read(&mut host, &mut [0; 8], 8), Err(SocError::Io));
            assert_eq!(host.send_cmd(52, 0x8000_0c01, SdioResp::R5, SdioData::None), Err(SocError::Io));
            assert_eq!((host.set_clock_hz(0), host.is_stopped()), (Err(SocError::Io), false));
            bus(&host).stuck_reset = false;
            assert_eq!(plain(&mut host, 3, SdioResp::R6), Err(SocError::Io), "only a reset that worked helps");
            assert_eq!(bus(&host).sent.len(), sent, "refused before the bus");
            host.set_clock_hz(400_000).unwrap();
            assert_eq!(read(&mut host, &mut [0; 8], 8), Ok(0));
        }
        assert_eq!(DwMmcSdio::new(MockMmio::with_device(Bus::default()), CONFIG).send_cmd(0, 0, SdioResp::None, SdioData::None), Err(SocError::Io), "nor before init");
    }

    #[test]
    fn a_stop_counts_only_while_the_clock_is_off() {
        let mut host = host(Bus::default());
        host.set_clock_hz(0).unwrap();
        assert!(host.is_stopped());
        host.mmio.write32(B + CLKENA, 1);
        assert!(!host.is_stopped(), "someone else started it");
        // The register alone is no proof either.
        host.set_clock_hz(400_000).unwrap();
        host.mmio.write32(B + CLKENA, 0);
        assert!(!host.is_stopped());
    }

    #[test]
    fn the_1v8_switch_stops_the_clock_and_waits_for_the_card() {
        let mut host = host(Bus::default());
        plain(&mut host, 11, SdioResp::R1).unwrap();
        host.mmio.clear_writes();
        let before = host.mmio.now_us();
        assert_eq!(host.switch_signal_1v8(), Ok(()));
        assert!(host.mmio.now_us() - before >= 5_000);
        assert_eq!((host.mmio.writes_to(B + CLKENA), bus(&host).clock), (vec![0, 1], 1));
        assert!(host.mmio.writes_to(B + UHS_REG).iter().all(|&v| v == UHS_VOLT_1V8));
        plain(&mut host, 3, SdioResp::R6).unwrap();

        // CMD11 may end with the lines going low instead of a finished command.
        bus(&host).fault = INT_VOLT_SWITCH;
        assert_eq!(plain(&mut host, 11, SdioResp::R1), Ok(0));

        // Data line 0 never falls, or never rises again.
        for (ignores_cmd11, holds_after_switch) in [(true, false), (false, true)] {
            let mut host = self::host(Bus { ignores_cmd11, holds_after_switch, ..Bus::default() });
            plain(&mut host, 11, SdioResp::R1).unwrap();
            let before = host.mmio.now_us();
            assert!(host.switch_signal_1v8().is_err());
            assert_eq!(host.switch_status(), None);
            assert!(host.mmio.now_us() - before < 100_000);
            assert_eq!((host.is_stopped(), bus(&host).clock), (true, 0));
        }
        host.set_clock_hz(0).unwrap();
        assert_eq!(host.switch_signal_1v8(), Err(SocError::InvalidArg), "no clock to stop");
    }

    #[test]
    fn a_card_interrupt_bit_latched_by_the_switch_is_seen_and_cleared() {
        for (before, latched) in [(0, 1 << 24), (1 << 24, 0), (0, INT_SDIO), (0, 0)] {
            let mut host = host(Bus { switch_irqs: latched, ..Bus::default() });
            assert_eq!(host.switch_status(), None);
            host.mmio.set(B + RINTSTS, before);
            plain(&mut host, 11, SdioResp::R1).unwrap();
            host.mmio.clear_writes();
            host.switch_signal_1v8().unwrap();
            assert_eq!(host.switch_status(), Some(SwitchStatus { before_cmd11: before, switched: before | latched, cleared: 0 }));
            assert_eq!(host.mmio.writes_to(B + RINTSTS).iter().filter(|&&v| v & SdioIrqBit::BOTH != 0).collect::<Vec<_>>(), [&SdioIrqBit::BOTH]);
            assert!(host.mmio.writes_to(B + INTMASK).is_empty(), "nothing is unmasked");
            plain(&mut host, 3, SdioResp::R6).unwrap();
            assert_eq!(host.mmio.get(B + RINTSTS), 0, "it stays clear");
        }
        // One that is still raised shows.
        let mut host = host(Bus { irq_noise: 1 << 24, ..Bus::default() });
        plain(&mut host, 11, SdioResp::R1).unwrap();
        host.switch_signal_1v8().unwrap();
        assert_eq!(host.switch_status().map(|s| s.cleared), Some(1 << 24));
    }

    #[test]
    fn the_card_interrupt_goes_through_only_while_it_is_enabled() {
        for bit in [SdioIrqBit::Bit16, SdioIrqBit::Bit24] {
            let mut host = host(Bus { card: pattern(64), ..Bus::default() });
            let lines = |host: &DwMmcSdio<MockMmio<Bus>>| (host.mmio.get(B + INTMASK), host.mmio.get(B + CTRL));
            host.mmio.set(B + RINTSTS, SdioIrqBit::BOTH);
            host.enable_sdio_irq();
            assert!(!host.sdio_irq_pending(), "what was latched before is forgotten");
            assert_eq!(lines(&host), (SdioIrqBit::BOTH, CTRL_INT_ENABLE));
            // The reset of the FIFO ahead of a transfer leaves it on.
            let mut buf = [0; 64];
            read(&mut host, &mut buf, 64).unwrap();
            assert_eq!(lines(&host), (SdioIrqBit::BOTH, CTRL_INT_ENABLE));
            host.mmio.set(B + RINTSTS, bit.mask());
            assert!(host.sdio_irq_pending(), "either bit counts until one is measured");
            host.disable_sdio_irq();
            assert!(host.sdio_irq_pending(), "only masked");
            assert_eq!(lines(&host), (0, 0));
            // A stopped clock and a new start end it too.
            host.enable_sdio_irq();
            host.set_clock_hz(0).unwrap();
            assert_eq!(lines(&host), (0, 0));
            host.enable_sdio_irq();
            host.init().unwrap();
            assert_eq!(lines(&host), (0, 0));
        }
        // Once measured, only that bit.
        let mut host = host(Bus { cccr: Some([0; 0x20]), irq_cause: 1 << 2, irq_bits: SdioIrqBit::Bit24.mask(), ..Bus::default() });
        host.verify_irq_bit(2).unwrap();
        host.enable_sdio_irq();
        assert_eq!(host.mmio.get(B + INTMASK), SdioIrqBit::Bit24.mask());
        host.mmio.set(B + RINTSTS, INT_SDIO);
        assert!(!host.sdio_irq_pending());
    }

    /// The bus with a clock that moves only while the flag is set.
    struct Frozen(MockMmio<Bus>, Rc<Cell<bool>>);
    impl MmioSpace for Frozen {
        fn read32(&self, addr: u64) -> u32 { self.0.read32(addr) }
        fn write32(&self, addr: u64, value: u32) {
            self.0.write32(addr, value);
            self.0.clear_writes();
        }
        fn delay_us(&self, us: u64) { if self.1.get() { self.0.delay_us(us) } }
        fn now_us(&self) -> u64 { if self.1.get() { self.0.now_us() } else { 7 } }
    }

    #[test]
    fn every_wait_ends_with_a_clock_that_stands_still() {
        let frozen = |bus: Bus| {
            let mut host = DwMmcSdio::new(Frozen(MockMmio::with_device(bus), Rc::default()), CONFIG);
            host.init().unwrap();
            host.set_clock_hz(400_000).unwrap();
            host
        };
        let mut host = frozen(Bus { card: pattern(8), withheld: INT_DTO, ..Bus::default() });
        let mut buf = [0; 8];
        // The FIFO, in both directions.
        let read = SdioData::Read { buf: &mut buf, block_size: 8 };
        assert_eq!(host.send_cmd(53, 0x1000_0000, SdioResp::R5, read), Err(SocError::Io));
        let write = SdioData::Write { buf: &[0; 8], block_size: 8 };
        assert_eq!(host.send_cmd(53, 0x9000_0000, SdioResp::R5, write), Err(SocError::Io));
        // Busy, before a command and before a clock change.
        host.mmio.0.dev.borrow_mut().stuck_busy = true;
        assert_eq!(host.send_cmd(3, 0, SdioResp::R6, SdioData::None), Err(SocError::Io));
        assert_eq!((host.set_clock_hz(200_000), host.is_stopped()), (Err(SocError::Io), true));
        // The end of a command, its start, and a clock update.
        host.mmio.0.dev.borrow_mut().stuck_busy = false;
        host.set_clock_hz(400_000).unwrap();
        host.mmio.0.dev.borrow_mut().silent = true;
        assert_eq!(host.send_cmd(3, 0, SdioResp::R6, SdioData::None), Err(SocError::Io));
        host.mmio.0.dev.borrow_mut().dead = true;
        assert_eq!(host.send_cmd(3, 0, SdioResp::R6, SdioData::None), Err(SocError::Io));
        assert_eq!(host.set_clock_hz(0), Err(SocError::Io));
        // The voltage switch, at both of its waits.
        for (ignores_cmd11, holds_after_switch) in [(true, false), (false, true)] {
            let mut host = frozen(Bus { ignores_cmd11, holds_after_switch, ..Bus::default() });
            host.send_cmd(11, 0, SdioResp::R1, SdioData::None).unwrap();
            assert_eq!(host.switch_signal_1v8(), Err(SocError::Io));
        }
        // A card that plays along: the time without a clock cannot be kept, so the clock stays off.
        let mut host = frozen(Bus::default());
        host.send_cmd(11, 0, SdioResp::R1, SdioData::None).unwrap();
        assert_eq!(host.switch_signal_1v8(), Err(SocError::Io));
        assert_eq!((host.is_stopped(), host.mmio.0.dev.borrow().clock), (true, 0));
        // The search for the interrupt bit.
        let mut host = frozen(Bus { cccr: Some([0; 0x20]), irq_cause: 1 << 2, irq_bits: INT_SDIO, ..Bus::default() });
        assert_eq!(host.verify_irq_bit(2), Err(IrqError::Bus(SocError::Io)));
    }

    #[test]
    fn progress_starts_the_count_of_idle_polls_again() {
        let host = DwMmcSdio::new(MockMmio::with_device(Bus::default()), CONFIG);
        let mut idle = Idle { since_us: 0, polls: DATA_STALL_US - 1 };
        assert_eq!((host.check_stall(false, &mut idle), host.check_stall(true, &mut idle)), (Ok(()), Ok(())));
        assert_eq!((host.check_stall(false, &mut idle), idle.polls), (Ok(()), 1));
        idle.polls = DATA_STALL_US;
        assert_eq!(host.check_stall(false, &mut idle), Err(SocError::Timeout));
    }

    #[test]
    fn the_irq_bit_is_measured() {
        let card = |irq_bits| Bus { cccr: Some([0; 0x20]), irq_cause: 1 << 2, irq_bits, ..Bus::default() };
        for bit in [SdioIrqBit::Bit16, SdioIrqBit::Bit24] {
            let mut host = host(card(bit.mask()));
            assert_eq!((host.poll_irq(), host.ack_irq()), (Err(IrqError::Unverified), Err(IrqError::Unverified)));
            for function in [0, 8, 255] { assert_eq!(host.verify_irq_bit(function), Err(IrqError::Bus(SocError::InvalidArg))); }
            assert!(bus(&host).sent.is_empty());
            assert_eq!(host.verify_irq_bit(1), Err(IrqError::NotRaised(1)), "another function asks");
            assert_eq!(host.poll_irq(), Err(IrqError::Unverified));
            assert_eq!(host.verify_irq_bit(2), Ok(bit));
            assert_eq!((host.poll_irq(), bus(&host).cccr.unwrap()[4]), (Ok(false), 0), "off again");

            host.direct(CCCR_INT_ENABLE, Some(0b101)).unwrap();
            assert_eq!(host.poll_irq(), Ok(true));
            host.ack_irq().unwrap();
            assert_eq!(host.poll_irq(), Ok(true), "the cause is still there");
            bus(&host).irq_cause = 0;
            plain(&mut host, 3, SdioResp::R6).unwrap();
            assert_eq!(host.poll_irq(), Ok(true), "commands leave the latch alone");
            host.ack_irq().unwrap();
            assert_eq!(host.poll_irq(), Ok(false));
            // A failed try, or a new start, takes the bit back.
            assert_eq!(host.verify_irq_bit(2), Err(IrqError::NotRaised(2)));
            assert_eq!(host.poll_irq(), Err(IrqError::Unverified));
            bus(&host).irq_cause = 1 << 2;
            host.verify_irq_bit(2).unwrap();
            host.init().unwrap();
            assert_eq!(host.ack_irq(), Err(IrqError::Unverified));
            assert!(host.mmio.writes_to(B + INTMASK).iter().all(|&v| v == 0));
        }
        // Neither bit, both, or one that is set without the card.
        for irq_bits in [0, SdioIrqBit::BOTH] {
            let mut host = host(card(irq_bits));
            assert!(matches!(host.verify_irq_bit(2), Err(IrqError::Ambiguous(st)) if st & SdioIrqBit::BOTH == irq_bits));
            assert_eq!((host.poll_irq(), bus(&host).cccr.unwrap()[4]), (Err(IrqError::Unverified), 0));
        }
        let mut host = host(Bus { irq_noise: SdioIrqBit::Bit24.mask(), ..card(INT_SDIO) });
        assert!(matches!(host.verify_irq_bit(2), Err(IrqError::Ambiguous(_))));
        bus(&host).silent = true;
        assert_eq!(host.verify_irq_bit(2), Err(IrqError::Bus(SocError::Io)));
        // The card's interrupts cannot be turned off again, whether the search worked or not. The
        // first write of 0 still works.
        for irq_cause in [1 << 2, 0] {
            let mut host = self::host(Bus { irq_cause, silent_direct: Some((0x8000_0800, 1)), ..card(INT_SDIO) });
            assert_eq!(host.verify_irq_bit(2), Err(IrqError::Bus(SocError::Timeout)), "{irq_cause}");
            assert_eq!(host.poll_irq(), Err(IrqError::Unverified));
        }
        // The stock system's INTMASK.
        assert_eq!(SdioIrqBit::only_one_in(0x0100_b7cf), Some(SdioIrqBit::Bit24));
    }

    #[test]
    fn tuning_takes_the_centre_of_the_longest_range() {
        let steps = |ranges: &[(u32, u32)]| ranges.iter().flat_map(|&(a, b)| a..=b).fold(0u64, |m, s| m | 1 << (s % TUNING_STEPS));
        let cases: [(&[(u32, u32)], Option<u32>); 6] = [(&[], None), (&[(0, 35)], Some(18)), (&[(7, 7)], Some(7)),
            (&[(2, 4), (10, 16), (20, 23)], Some(13)),
            // Over the end of the turn.
            (&[(33, 39), (10, 14)], Some(0)), (&[(30, 37)], Some(33))];
        for (ranges, step) in cases { assert_eq!(pick_step(steps(ranges)), step, "{ranges:?}"); }
    }

    /// A card that reports every mode, on 4 bits, with a clock that reaches them.
    fn fast_card(good_phase: fn(u16) -> bool) -> (DwMmcSdio<MockMmio<Bus>>, Rc<Cell<u16>>) {
        let mut cccr = [0; 0x20];
        (cccr[0x13], cccr[0x14]) = (0x01, 0b11);
        let mut host = host(Bus { cccr: Some(cccr), src_hz: 300_000_000, good_phase: Some(good_phase), ..Bus::default() });
        host.config.src_hz = 300_000_000;
        host.set_four_bits(true);
        let phase = bus(&host).phase.clone();
        (host, phase)
    }

    fn sent(host: &DwMmcSdio<MockMmio<Bus>>, index: u32) -> usize { bus(host).sent.iter().filter(|c| c.0 & 0x3f == index).count() }

    #[test]
    fn the_bus_speed_follows_the_card_and_sdr104_is_tuned() {
        let (mut host, phase) = fast_card(|d| (20..=30).contains(&d) || (90..=180).contains(&d));
        let mut set = |d| phase.set(d);
        for (speed, hz, select) in [(BusSpeed::Sdr25, 50_000_000, 0x03), (BusSpeed::Sdr50, 75_000_000, 0x05), (BusSpeed::Sdr12, 25_000_000, 0x01)] {
            assert_eq!(host.set_bus_speed(speed, &mut set), Ok(hz));
            assert_eq!((sent(&host, 19), phase.get(), bus(&host).cccr.unwrap()[0x13]), (0, DEFAULT_PHASE_DEGREES, select));
        }
        assert_eq!(host.set_bus_speed(BusSpeed::Sdr104, &mut set), Ok(150_000_000), "the board's limit");
        assert_eq!((phase.get(), sent(&host, 19), bus(&host).cccr.unwrap()[0x13]), (130, 36, 0x07));
        assert_eq!(write(&mut host, &[1; 8], 8), Ok(0x1007));

        // A CRC error ends the tuning, and so does another clock. Commands go on.
        bus(&host).data_fault = INT_DCRC;
        assert_eq!(write(&mut host, &[1; 8], 8), Err(SocError::Crc));
        bus(&host).data_fault = 0;
        let before = sent(&host, 53);
        assert_eq!(write(&mut host, &[1; 8], 8), Err(SocError::InvalidArg));
        assert!(host.direct(CCCR_BUS_SPEED, None).is_ok());
        assert_eq!(host.tune(&mut set), Ok(130));
        host.set_clock_hz(150_000_000).unwrap();
        assert_eq!(write(&mut host, &[1; 8], 8), Err(SocError::InvalidArg));
        assert_eq!(sent(&host, 53), before, "refused before the bus");
        assert_eq!(host.set_bus_speed(BusSpeed::Sdr25, &mut set), Ok(50_000_000));
        assert_eq!((phase.get(), write(&mut host, &[1; 8], 8)), (DEFAULT_PHASE_DEGREES, Ok(0x1003)));
        assert!(host.mmio.writes_to(B + UHS_REG).iter().all(|&v| v == UHS_VOLT_1V8), "the pads keep their level");
    }

    #[test]
    fn a_tuning_ends_with_what_it_was_made_for() {
        let (mut host, phase) = fast_card(|_| true);
        let mut set = |d| phase.set(d);
        host.set_bus_speed(BusSpeed::Sdr104, &mut set).unwrap();
        type Change = fn(&mut DwMmcSdio<MockMmio<Bus>>);
        let report = |index, resp, response| move |host: &mut DwMmcSdio<MockMmio<Bus>>| {
            // Without the register file, which makes its own answers.
            let cccr = bus(host).cccr.take();
            bus(host).response = response;
            assert_eq!(host.send_cmd(index, 0, resp, SdioData::None), Ok(response));
            (bus(host).cccr, bus(host).response) = (cccr, 0);
        };
        let ends: [(Change, &str); 2] = [(|h| h.card_powered_up(), "power"), (|h| h.set_four_bits(true), "width")];
        for (change, what) in ends {
            assert_eq!(write(&mut host, &[1; 8], 8).err(), None, "tuned before {what}");
            change(&mut host);
            assert_eq!(write(&mut host, &[1; 8], 8), Err(SocError::InvalidArg), "{what}");
            host.tune(&mut set).unwrap();
        }
        // The card reports a CRC error: in an R5, an R6 and an R1. The same bits elsewhere do not count.
        for (index, resp, response, ends) in [(52, SdioResp::R5, 0x9000, true), (3, SdioResp::R6, 0x0001_8000, true),
            (7, SdioResp::R1, 1 << 23, true), (7, SdioResp::R1b, 1 << 23, true), (52, SdioResp::R5, 0x1800, false),
            (3, SdioResp::R6, 1 << 23, false), (7, SdioResp::R1, 1 << 15, false), (5, SdioResp::R4, 0x0080_8000, false)] {
            report(index, resp, response)(&mut host);
            assert_eq!(write(&mut host, &[1; 8], 8).is_err(), ends, "{resp:?} {response:#x}");
            host.tune(&mut set).unwrap();
        }
        // In the R5 of the transfer itself.
        bus(&host).response = 0x8000;
        assert_eq!(write(&mut host, &[1; 8], 8), Ok(0x8000));
        bus(&host).response = 0;
        assert_eq!(write(&mut host, &[1; 8], 8), Err(SocError::InvalidArg));

        // Untuned, CMD19 is only the 64-byte read.
        let before = sent(&host, 19);
        let mut buf = [0; 128];
        for (len, block_size) in [(8, 8), (128, 64), (64, 32), (128, 128)] {
            let data = SdioData::Read { buf: &mut buf[..len], block_size };
            assert_eq!(host.send_cmd(19, 0, SdioResp::R1, data), Err(SocError::InvalidArg), "{len}");
        }
        assert_eq!(host.send_cmd(19, 0, SdioResp::R1, SdioData::Write { buf: &TUNING_PATTERN, block_size: 64 }), Err(SocError::InvalidArg));
        assert_eq!(sent(&host, 19), before);
        assert_eq!(host.send_cmd(19, 0, SdioResp::R1, SdioData::Read { buf: &mut buf[..64], block_size: 64 }), Ok(0));
        host.tune(&mut set).unwrap();
        host.init().unwrap();
        assert!(!host.is_tuned);
    }

    #[test]
    fn an_errored_tuning_answer_is_a_failed_phase() {
        // The block is right at every phase.
        let (mut host, phase) = fast_card(|_| true);
        let mut set = |d| phase.set(d);
        host.set_clock_hz(150_000_000).unwrap();
        let cases: [fn(u16) -> u32; 4] = [|d| u32::from(d < 180) << 31, |d| u32::from(d < 180) << 23, |d| u32::from(d < 180) << 22, |d| u32::from(d < 180) << 19];
        for r1 in cases {
            bus(&host).tuning_r1 = Some(r1);
            assert_eq!(host.tune(&mut set), Ok(260), "the centre of 180 to 350");
        }
        bus(&host).tuning_r1 = Some(|_| 1 << 23);
        assert_eq!((host.tune(&mut set), host.is_tuned), (Err(SocError::Crc), false));
        // The state bits are no error.
        bus(&host).tuning_r1 = Some(|_| 0xF << 9);
        assert_eq!(host.tune(&mut set), Ok(180));

        // A controller that does not come back from a failed phase ends the tuning at once.
        let (mut host, phase) = fast_card(|_| false);
        bus(&host).stuck_reset = true;
        assert_eq!(host.tune(&mut |d| phase.set(d)), Err(SocError::Io));
        assert_eq!(sent(&host, 19), 1);
        // Until a reset works, another try leaves the phase alone.
        bus(&host).stuck_reset = false;
        let mut phases = 0;
        assert_eq!(host.tune(&mut |_| phases += 1), Err(SocError::Io));
        assert_eq!((phases, sent(&host, 19)), (0, 1));
        bus(&host).good_phase = None;
        host.set_clock_hz(150_000_000).unwrap();
        assert_eq!(host.tune(&mut |d| phase.set(d)), Ok(180));
    }

    #[test]
    fn a_clock_that_stops_ends_the_tuning() {
        // Every phase passes but the second, whose data or command never ends. In the last case the
        // command times out at the second look for its end, past the one in `wait_taken`.
        for (bits, late_rto) in [(INT_DTO, None), (INT_CMD_DONE, None), (INT_CMD_DONE, Some(2))] {
            for stops in [false, true] {
                let bus = Bus { hangs_at: Some((10, bits)), late_rto, ..Bus::default() };
                let (phase, runs) = (bus.phase.clone(), Rc::new(Cell::new(true)));
                let mut host = DwMmcSdio::new(Frozen(MockMmio::with_device(bus), runs.clone()), CONFIG);
                host.init().unwrap();
                host.set_clock_hz(400_000).unwrap();
                host.set_four_bits(true);
                let mut phases = Vec::new();
                let result = host.tune(&mut |d| {
                    phase.set(d);
                    phases.push(d);
                    // Only for that phase: the clock is back before the next one.
                    runs.set(!(stops && d == 10));
                });
                if stops {
                    assert_eq!((result, host.is_tuned, host.needs_recovery), (Err(SocError::Io), false, false), "{bits:#x} {late_rto:?}");
                    assert_eq!(phases, [0, 10, DEFAULT_PHASE_DEGREES], "the first phase passed and is not taken");
                } else {
                    assert_eq!((result, host.is_tuned, phases.len()), (Ok(190), true, 37), "{bits:#x} {late_rto:?}: a bad phase like any other");
                }
            }
        }
    }

    #[test]
    fn a_failed_bus_speed_falls_back() {
        let (mut host, phase) = fast_card(|_| false);
        let mut set = |d| phase.set(d);
        assert_eq!(host.set_bus_speed(BusSpeed::Sdr104, &mut set), Err(SocError::Crc));
        assert_eq!((host.card_hz, phase.get(), bus(&host).cccr.unwrap()[0x13]), (25_000_000, DEFAULT_PHASE_DEGREES, 0x01));
        assert_eq!(write(&mut host, &[1; 8], 8), Ok(0x1001));

        // A mode the card does not report, or that needs 4 bits, is refused before anything changes.
        bus(&host).cccr.as_mut().unwrap()[0x14] = 0b01;
        host.mmio.clear_writes();
        assert_eq!(host.set_bus_speed(BusSpeed::Sdr104, &mut set), Err(SocError::InvalidArg));
        host.set_four_bits(false);
        for speed in [BusSpeed::Sdr25, BusSpeed::Sdr50] { assert_eq!(host.set_bus_speed(speed, &mut set), Err(SocError::InvalidArg)); }
        assert_eq!(host.tune(&mut set), Err(SocError::InvalidArg));
        assert!(host.mmio.writes_to(B + CLKENA).is_empty());

        // What the card reports cannot be read: back to SDR12, or a stop where that fails too.
        host.set_four_bits(true);
        assert_eq!(host.set_bus_speed(BusSpeed::Sdr50, &mut set), Ok(75_000_000));
        bus(&host).silent_direct = Some((0x14 << 9, 0));
        assert_eq!(host.set_bus_speed(BusSpeed::Sdr104, &mut set), Err(SocError::Timeout));
        assert_eq!((host.is_stopped(), host.card_hz, bus(&host).cccr.unwrap()[0x13]), (false, 25_000_000, 0x01));
        bus(&host).silent_direct = Some((0x13 << 9, 0));
        assert_eq!(host.set_bus_speed(BusSpeed::Sdr25, &mut set), Err(SocError::Timeout));
        assert!(host.is_stopped());
        bus(&host).silent_direct = None;
        host.set_clock_hz(25_000_000).unwrap();

        // A card that keeps no mode, and a controller that dies.
        bus(&host).forgets_speed = true;
        assert_eq!(host.set_bus_speed(BusSpeed::Sdr50, &mut set), Err(SocError::Io));
        assert_eq!(host.card_hz, 25_000_000);
        bus(&host).dead = true;
        let before = host.mmio.now_us();
        assert_eq!(host.tune(&mut set), Err(SocError::Io));
        assert!(host.mmio.now_us() - before < 1_000_000, "no 36 tries");
        assert_eq!(host.set_bus_speed(BusSpeed::Sdr12, &mut set), Err(SocError::Io));
    }
}
