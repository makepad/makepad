//! SDIO 3.00 cards over any host controller ([`SdioHost`]), written from
//! `docs/hw-specs/wq9201s-sdio.md`:
//!
//! - [`cmd`]: command arguments and responses;
//! - [`cccr`]: the function 0 registers (CCCR and FBR);
//! - [`cis`]: the card information structure;
//! - [`wq9201s`]: power, signalling, enumeration, firmware load, station setup and scans of the WuQi
//!   `WQ9201S`, from the load on by `os/docs/hw/rk3566/wq9201s-sdio-protocol.md`.
//!
//! Nothing here allocates: state is `Copy` and transfers use the caller's buffers. Each register
//! or CIS byte costs one CMD52.
#![forbid(unsafe_code)]

pub mod cccr;
pub mod cis;
pub mod cmd;
pub mod wq9201s;

#[cfg(any(test, feature = "sim"))]
pub mod sim;

use cis::CisError;
use cmd::{Command, EncodeError, ResponseKind, R1, R4, R5, R6};
use wq9201s::RadioQuiesced;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostError {
    /// No response, or no data, in time.
    Timeout,
    /// A CRC error on the command or data lines.
    Crc,
    /// The card did not complete the CMD11 clock stop and restart.
    VoltageSwitch,
    /// The controller itself failed, or the clock that delays rely on.
    Controller,
    /// Another host drives the controller.
    InUse,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BusWidth {
    One,
    Four,
}

/// The data that goes with a command. `block_size` is the length of one block on the bus; a
/// byte-mode transfer is a single block as long as its buffer.
#[derive(Debug)]
pub enum DataPhase<'a> {
    None,
    Read { buf: &'a mut [u8], block_size: u16 },
    Write { buf: &'a [u8], block_size: u16 },
}

/// An SDIO host controller and the board lines of its card.
///
/// The pads are fixed at 1.8 V. An implementation confirms that before it drives them, and offers
/// no other level.
pub trait SdioHost {
    /// Sends `command`, moves its data and waits for the end of both, busy time included.
    ///
    /// Returns bits [39:8] of the response, or 0 for a command without one.
    fn send_cmd(&mut self, command: Command, data: DataPhase<'_>) -> Result<u32, HostError>;
    fn set_bus_width(&mut self, width: BusWidth) -> Result<(), HostError>;
    /// Runs the card clock at `hz` or the nearest rate below it; one that would fall below
    /// [`wq9201s::MIN_CLOCK_HZ`] is an error. 0 masks the card interrupt and stops the clock.
    fn set_clock_hz(&mut self, hz: u32) -> Result<(), HostError>;
    /// The clock stop and restart that follow an accepted CMD11, with the pads left at 1.8 V.
    fn switch_signal_1v8(&mut self) -> Result<(), HostError>;
    /// Waits at least `ms`. An error if that time cannot be kept, as with a clock that stands still:
    /// what has to wait must then not go on.
    fn delay_ms(&mut self, ms: u32) -> Result<(), HostError> { self.delay_us(ms * 1000) }
    /// The same in microseconds.
    fn delay_us(&mut self, us: u32) -> Result<(), HostError>;
    /// Waits until the card asks for service, `us` at most, and returns whether it does. It may also end
    /// early for another reason. A host that does not hear the card waits all of it.
    fn wait_irq(&mut self, us: u32) -> Result<bool, HostError> { self.delay_us(us).map(|()| false) }
    /// Drives `WIFI_REG_ON` physically high, which runs the chip.
    fn radio_on(&mut self) -> Result<(), HostError>;
    /// Drives `WIFI_REG_ON` low. Bluetooth may share this supply, hence the proof. An implementation
    /// still checks for itself what it can: a proof may have grown old.
    fn radio_off(&mut self, proof: RadioQuiesced) -> Result<(), HostError>;
    /// `true` once the Bluetooth links are closed, its HCI user has stopped and the UART is idle.
    fn bt_is_quiesced(&mut self) -> bool;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SdioError {
    /// A clock, width, voltage or power step failed.
    Host(HostError),
    /// The command with this index failed on the bus.
    Command { index: u8, error: HostError },
    /// The card refused CMD52 or CMD53; `flags` are R5 bits [15:8].
    Refused { index: u8, flags: u8 },
    /// The card reported an error to CMD3, CMD7 or CMD11; `errors` are the error bits of its R6
    /// or R1, in place.
    CardStatus { index: u8, errors: u32 },
    Encode(EncodeError),
    Cis(CisError),
    /// Bluetooth is in use, so the shared radio is left as it is.
    BluetoothActive,
    /// The Gate 0 record is not a valid ready R4 whose `S18A` agrees with its CMD11 outcome.
    InvalidExpectation,
    /// The card offered no voltage window.
    NoVoltageWindow,
    /// The card never reported ready to CMD5.
    NotReady(R4),
    /// The ready R4 differs from the one recorded at Gate 0. No CMD11 or CMD3 was sent.
    SignallingMismatch { expected: R4, got: R4 },
    /// CMD3 gave address 0, which selects no card.
    InvalidCardAddress,
    /// A register did not keep what was written.
    Readback { address: u32, wrote: u8, read: u8 },
    /// Another card than the WQ9201S: this function's IDs or class differ, or for 0 the number of
    /// functions.
    WrongIdentity(u8),
    /// The card is not enumerated.
    NotEnumerated,
    /// The card has no such I/O function.
    NoFunction(u8),
    /// The function's CIS gives no usable block size.
    NoBlockSize(u8),
    /// The card takes blocks, and the function's block size has not been set and read back.
    BlockSizeNotSet(u8),
    /// The function did not become ready in time.
    FunctionNotReady(u8),
    /// A failed CMD53 of the function could not be aborted: enumerate again.
    FunctionLost(u8),
    /// CMD53 needs CCCR 0x07 bit 7 set.
    CardDetectConnected,
    /// The card has no multi-block support: use byte mode.
    NoMultiBlock,
}

impl From<HostError> for SdioError {
    fn from(e: HostError) -> Self {
        SdioError::Host(e)
    }
}

impl From<EncodeError> for SdioError {
    fn from(e: EncodeError) -> Self {
        SdioError::Encode(e)
    }
}

impl From<CisError> for SdioError {
    fn from(e: CisError) -> Self {
        SdioError::Cis(e)
    }
}

/// Sends `command` and checks the card status of an R1, R1b or R6. The flags of an R5 are for
/// [`send_io`].
fn send(host: &mut dyn SdioHost, command: Command, data: DataPhase<'_>) -> Result<u32, SdioError> {
    let index = command.index();
    let raw = host.send_cmd(command, data).map_err(|error| SdioError::Command { index, error })?;
    let errors = match command.response() {
        ResponseKind::R1 | ResponseKind::R1b => R1::from_raw(raw).errors(),
        ResponseKind::R6 => R6::from_raw(raw).errors(),
        ResponseKind::None | ResponseKind::R4 | ResponseKind::R5 => 0,
    };
    if errors != 0 {
        return Err(SdioError::CardStatus { index, errors });
    }
    Ok(raw)
}

/// Sends CMD52 or CMD53 and checks the flags of its R5; returns the data byte.
fn send_io(host: &mut dyn SdioHost, command: Command, data: DataPhase<'_>) -> Result<u8, SdioError> {
    let r5 = R5::from_raw(send(host, command, data)?);
    if r5.has_error() {
        return Err(SdioError::Refused { index: command.index(), flags: r5.flags() });
    }
    Ok(r5.data())
}

fn read_byte(host: &mut dyn SdioHost, function: u8, address: u32) -> Result<u8, SdioError> {
    send_io(host, Command::read_direct(function, address)?, DataPhase::None)
}

fn write_byte(host: &mut dyn SdioHost, function: u8, address: u32, value: u8) -> Result<(), SdioError> {
    send_io(host, Command::write_direct(function, address, value, false)?, DataPhase::None).map(|_| ())
}
