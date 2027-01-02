//! The WuQi `WQ9201S`: power, 1.8 V signalling, identity and bus setup, then the start of its firmware.
//!
//! [`Wq9201s::enumerate`] writes no registers but the I/O reset and CCCR 0x07. Everything after it
//! (function setup, CMD53, the firmware load and its use) is a separate call on [`Operational`], which only a
//! [`VerifiedIdentity`] opens. The firmware load and all behind it are proven against the simulated card only.
//!
//! - [`boot`]: the firmware load, up to the first answer of the Wi-Fi firmware;
//! - [`gate3`]: the setup of that firmware, a station interface and scans;
//! - [`gate4`]: joining a WPA2 network, its keys, and frames of Ethernet both ways;
//! - [`firmware`]: the owner's images and their checks;
//! - [`wire`]: the layouts on the data lines.
//!
//! `WIFI_REG_ON` may feed Bluetooth too, and with it the gamepad. It goes low only against a
//! [`RadioQuiesced`], which exists once the card clock has stopped and Bluetooth has been confirmed
//! quiet; no error path in here asks for one. A caller that gives up may, with [`Wq9201s::power_off`].
//!
//! The owner's firmware files stay in the robot's own storage: [`check_firmware_files`] looks at their
//! sizes, [`Operational::boot_wifi`] takes their contents from the caller.
#![forbid(unsafe_code)]

pub mod boot;
pub mod firmware;
pub mod gate3;
pub mod gate4;
pub mod wire;

use super::cccr::{self, Cccr, Fbr, WIDTH_FOUR, WIDTH_MASK};
use super::cis::{parse_cis, Cis, CisKind};
use super::cmd::{AddressMode, Command, Count, Direction, EncodeError, MAX_ADDRESS, MAX_FUNCTION, R4, R6};
use super::{read_byte, send, send_io, BusWidth, DataPhase, HostError, SdioError, SdioHost};

/// The vendor ID a project with the same chip reports. On the owned robot only function 1 has it,
/// and what the common CIS says is unknown: identity is [`CardInfo::verify_identity`].
pub const VENDOR_WUQI_COMMUNITY: u16 = 0x0297;

/// From `WIFI_REG_ON` high to the first command, as the device tree asks.
pub const POWER_ON_DELAY_MS: u32 = 200;
pub const IDENTIFY_HZ: u32 = 400_000;
/// The fastest card clock of Default Speed, which needs no bus speed selected in the card.
pub const DEFAULT_SPEED_HZ: u32 = 25_000_000;
/// The slowest card clock a host may run.
pub const MIN_CLOCK_HZ: u32 = 40_000;
/// Covers the clocks a card needs before its first command, at any rate a host may run.
const CLOCK_START_MS: u32 = 2;
const _: () = assert!(MIN_CLOCK_HZ / 1000 * CLOCK_START_MS >= 74);
const READY_TIMEOUT_MS: u32 = 1000;
const READY_POLL_MS: u32 = 10;
/// Used where the CIS of a function names no timeout.
const ENABLE_TIMEOUT_MS: u32 = 1000;
/// The largest block this driver selects, and the largest byte-mode CMD53.
const BLOCK_SIZE: u16 = 512;

/// Vendor, device and class of one function.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FunctionId {
    pub vendor: u16,
    pub device: u16,
    pub class: u8,
}

const fn id(vendor: u16, device: u16, class: u8) -> FunctionId {
    FunctionId { vendor, device, class }
}

/// Functions 1 to 7 as the stock system lists them.
pub const IDENTITY: [FunctionId; MAX_FUNCTION as usize] = [
    id(0x0297, 0x5348, 0x00),
    id(0x0298, 0x5349, 0x07),
    id(0x0299, 0x534A, 0x02),
    id(0x029A, 0x534B, 0x03),
    id(0x029B, 0x534C, 0x04),
    id(0x029C, 0x534D, 0x04),
    id(0x029D, 0x534E, 0x06),
];

/// Proof that a card is the WQ9201S. Whatever is specific to the chip asks for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VerifiedIdentity(());

/// Proof that the card clock has stopped and that Bluetooth was quiet right after. It is good for
/// one [`SdioHost::radio_off`]: use it at once.
#[derive(Debug)]
#[must_use]
pub struct RadioQuiesced(());

impl RadioQuiesced {
    /// Stops the card clock, then asks for Bluetooth. After an error the radio stays powered.
    pub fn confirm(host: &mut dyn SdioHost) -> Result<RadioQuiesced, SdioError> {
        host.set_clock_hz(0)?;
        check_bt_quiet(host)?;
        Ok(RadioQuiesced(()))
    }
}

/// What the Gate 0 capture shows of CMD11.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cmd11Outcome {
    NotIssued,
    Succeeded,
    Failed,
}

/// The signalling the stock system was seen to use on this board (Gate 0).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gate0Expectation {
    r4: R4,
}

impl Gate0Expectation {
    /// Takes the ready R4 of the capture and whether a CMD11 succeeded after it. The two valid
    /// records are `S18A` = 0 without CMD11 (the card already signals at 1.8 V) and `S18A` = 1
    /// with it.
    pub const fn from_capture(r4: R4, cmd11: Cmd11Outcome) -> Result<Gate0Expectation, SdioError> {
        let agrees = match cmd11 {
            Cmd11Outcome::NotIssued => !r4.accepts_1v8_switch(),
            Cmd11Outcome::Succeeded => r4.accepts_1v8_switch(),
            Cmd11Outcome::Failed => false,
        };
        if !agrees || !r4.is_ready() || r4.num_functions() == 0 || r4.voltage_window() == 0 || !r4.has_clear_stuff_bits() {
            return Err(SdioError::InvalidExpectation);
        }
        Ok(Gate0Expectation { r4 })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PowerStart {
    /// Takes `WIFI_REG_ON` low for `off_ms`, then high. The shortest time that discharges the
    /// module is not known.
    Cycle { off_ms: u32 },
    /// The loader left the chip running: leaves the line alone and resets the card's I/O side.
    AlreadyOn,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FunctionInfo {
    pub fbr: Fbr,
    pub cis: Cis,
}

/// What enumeration found out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CardInfo {
    pub r4: R4,
    pub rca: u16,
    pub cccr: Cccr,
    pub cis: Cis,
    /// Function n at index n - 1.
    pub functions: [Option<FunctionInfo>; MAX_FUNCTION as usize],
}

impl CardInfo {
    pub fn function(&self, function: u8) -> Option<&FunctionInfo> {
        self.functions.get((function as usize).checked_sub(1)?)?.as_ref()
    }

    /// Whether the common CIS names `vendor`, such as [`VENDOR_WUQI_COMMUNITY`].
    pub fn has_vendor(&self, vendor: u16) -> bool {
        self.cis.manfid.is_some_and(|id| id.vendor == vendor)
    }

    /// Whether this is an I/O card with exactly the functions of [`IDENTITY`]. One without an ID
    /// tuple differs.
    pub fn verify_identity(&self) -> Result<VerifiedIdentity, SdioError> {
        if self.r4.num_functions() != MAX_FUNCTION || self.r4.has_memory() {
            return Err(SdioError::WrongIdentity(0));
        }
        for (n, (info, wanted)) in (1..).zip(self.functions.iter().zip(IDENTITY)) {
            let found = info.and_then(|i| i.cis.manfid.map(|m| id(m.vendor, m.device, i.fbr.interface_code)));
            if found != Some(wanted) {
                return Err(SdioError::WrongIdentity(n));
            }
        }
        Ok(VerifiedIdentity(()))
    }
}

const _: () = assert!(!core::mem::needs_drop::<CardInfo>());

/// Where a CMD53 goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Port {
    pub function: u8,
    pub address: u32,
    pub mode: AddressMode,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransferMode {
    /// One transfer of 1 to 512 bytes.
    Bytes,
    /// Whole blocks of the size set with [`Operational::set_block_size`].
    Blocks,
}

/// The enumerated card and what has been set up on it since.
#[derive(Clone, Copy)]
struct Session {
    info: CardInfo,
    /// By function; 0 until set.
    block_sizes: [u16; MAX_FUNCTION as usize + 1],
    /// Bit n: function n is enabled and ready.
    ready: u8,
    /// Bit n: a transfer of function n failed and could not be aborted.
    lost: u8,
    /// The firmware that loads the other images has taken over from the boot ROM.
    dtop_runs: bool,
    /// Of the next message to the Wi-Fi firmware. The first one is 1.
    control_seq: u16,
    /// Of the next frame of data to it. The first one is 1.
    data_seq: u16,
    /// The frames the Wi-Fi firmware has room for at least: as many as it last said, less those sent since.
    tx_free: u8,
    /// It is kept awake for frames of data.
    tx_awake: bool,
}

impl Session {
    fn function(&self, function: u8) -> Result<&FunctionInfo, SdioError> {
        let info = self.info.function(function).ok_or(SdioError::NoFunction(function))?;
        if self.lost >> function & 1 != 0 {
            return Err(SdioError::FunctionLost(function));
        }
        Ok(info)
    }

    /// The most the function takes in one block or one byte-mode CMD53 (SDIO 3.00 §16.7.4).
    fn max_block_size(&self, function: u8) -> Result<u16, SdioError> {
        let size = self.function(function)?.cis.max_block_size.filter(|&n| n != 0);
        Ok(size.ok_or(SdioError::NoBlockSize(function))?.min(BLOCK_SIZE))
    }

    /// Without multi-block support there is no block size to set.
    fn check_block_size_set(&self, function: u8) -> Result<(), SdioError> {
        if self.info.cccr.has_multi_block() && self.block_sizes[function as usize] == 0 {
            return Err(SdioError::BlockSizeNotSet(function));
        }
        Ok(())
    }
}

pub struct Wq9201s<H: SdioHost> {
    host: H,
    session: Option<Session>,
}

impl<H: SdioHost> Wq9201s<H> {
    pub const fn new(host: H) -> Self {
        Wq9201s { host, session: None }
    }

    pub fn into_host(self) -> H {
        self.host
    }

    pub const fn host(&self) -> &H {
        &self.host
    }

    /// For what the host alone knows, such as its time limits. A function that is enabled or disabled
    /// through it has to be set up again by [`Operational`] before it is used there.
    pub fn host_mut(&mut self) -> &mut H {
        &mut self.host
    }

    pub fn card(&self) -> Option<&CardInfo> {
        self.session.as_ref().map(|s| &s.info)
    }

    /// Starts the chip and identifies it, then disconnects card detect and selects 4 bits.
    ///
    /// Bluetooth must be quiet. On any error the previous session is gone, the card clock stops
    /// and the radio stays powered.
    pub fn enumerate(&mut self, start: PowerStart, expected: Gate0Expectation) -> Result<&CardInfo, SdioError> {
        self.session = None;
        match check_bt_quiet(&mut self.host).and_then(|()| power_up(&mut self.host, start)).and_then(|()| identify(&mut self.host, expected)) {
            Ok(info) => Ok(&self.session.insert(Session { info, block_sizes: [0; MAX_FUNCTION as usize + 1], ready: 0, lost: 0, dtop_runs: false, control_seq: 1, data_seq: 1, tx_free: 0, tx_awake: false }).info),
            Err(e) => {
                // The first failure is the one to report.
                let _ = self.host.set_clock_hz(0);
                Err(e)
            }
        }
    }

    /// Stops the card and, only if Bluetooth is quiet, takes `WIFI_REG_ON` low. The robot must be
    /// in a state where losing the gamepad moves nothing.
    pub fn power_off(&mut self) -> Result<(), SdioError> {
        self.session = None;
        reg_off(&mut self.host)
    }

    /// The chip's own functions, once the card is known to be the WQ9201S. Any other card can only be
    /// enumerated. The proof may come from a card that is gone, so this one is compared too.
    pub fn bind(&mut self, _: &VerifiedIdentity) -> Result<Operational<'_, H>, SdioError> {
        let session = self.session.as_mut().ok_or(SdioError::NotEnumerated)?;
        session.info.verify_identity()?;
        Ok(Operational { host: &mut self.host, session })
    }
}

/// An enumerated WQ9201S: function setup and CMD53. What it sets up lasts as long as the enumeration,
/// not only as long as this.
pub struct Operational<'a, H: SdioHost> {
    host: &'a mut H,
    session: &'a mut Session,
}

impl<H: SdioHost> Operational<'_, H> {
    /// See [`Wq9201s::host_mut`].
    pub fn host_mut(&mut self) -> &mut H {
        self.host
    }

    /// The frames the Wi-Fi firmware has room for at least, as far as it has said.
    pub fn tx_free(&self) -> u8 {
        self.session.tx_free
    }

    /// Whether the chip is kept awake for more frames of data, see [`Operational::release_tx`].
    pub fn is_tx_awake(&self) -> bool {
        self.session.tx_awake
    }

    /// Runs the card clock at `hz` or the nearest rate below it, and never above
    /// [`DEFAULT_SPEED_HZ`].
    pub fn set_clock_hz(&mut self, hz: u32) -> Result<(), SdioError> {
        Ok(self.host.set_clock_hz(hz.min(DEFAULT_SPEED_HZ))?)
    }

    /// Selects the smaller of 512 bytes and the largest block in the function's CIS; returns it.
    /// A card without multi-block support has no block size to set.
    pub fn set_block_size(&mut self, function: u8) -> Result<u16, SdioError> {
        let session = &mut *self.session;
        let size = session.max_block_size(function)?;
        if !session.info.cccr.has_multi_block() {
            return Err(SdioError::NoMultiBlock);
        }
        // Half-written sizes must not be used.
        session.block_sizes[function as usize] = 0;
        cccr::set_block_size(self.host, function, size)?;
        session.block_sizes[function as usize] = size;
        Ok(size)
    }

    /// Enables a function and waits until it is ready, as long as its CIS allows. On a card with
    /// multi-block support, [`Operational::set_block_size`] comes first.
    pub fn enable_function(&mut self, function: u8) -> Result<(), SdioError> {
        let session = &mut *self.session;
        let timeout_ms = session.function(function)?.cis.enable_timeout_ms.unwrap_or(ENABLE_TIMEOUT_MS);
        session.max_block_size(function)?;
        session.check_block_size_set(function)?;
        session.ready &= !(1 << function);
        cccr::enable_function(self.host, function, timeout_ms)?;
        session.ready |= 1 << function;
        Ok(())
    }

    /// Fills `buf` with one CMD53.
    pub fn read_extended(&mut self, port: Port, mode: TransferMode, buf: &mut [u8]) -> Result<(), SdioError> {
        let (command, block_size) = self.prepare(Direction::Read, port, mode, buf.len())?;
        self.transfer(port.function, command, DataPhase::Read { buf, block_size })
    }

    /// Writes `buf` with one CMD53. After an error the card may have taken part of it: do not
    /// repeat a write to a FIFO.
    pub fn write_extended(&mut self, port: Port, mode: TransferMode, buf: &[u8]) -> Result<(), SdioError> {
        let (command, block_size) = self.prepare(Direction::Write, port, mode, buf.len())?;
        self.transfer(port.function, command, DataPhase::Write { buf, block_size })
    }

    /// The command for `len` bytes and its block size on the bus.
    fn prepare(&self, direction: Direction, port: Port, mode: TransferMode, len: usize) -> Result<(Command, u16), SdioError> {
        let session = &*self.session;
        let function = port.function;
        let max_bytes = session.max_block_size(function)?;
        if session.ready >> function & 1 == 0 {
            return Err(SdioError::FunctionNotReady(function));
        }
        if !session.info.cccr.is_card_detect_disabled() {
            return Err(SdioError::CardDetectConnected);
        }
        session.check_block_size_set(function)?;
        let bad_count = EncodeError::Count(len);
        let bytes = u32::try_from(len).map_err(|_| bad_count)?;
        let (count, block_size) = match mode {
            TransferMode::Bytes => {
                if bytes > max_bytes as u32 {
                    return Err(bad_count.into());
                }
                (Count::Bytes(bytes), bytes as u16)
            }
            TransferMode::Blocks => {
                if !session.info.cccr.has_multi_block() {
                    return Err(SdioError::NoMultiBlock);
                }
                let size = session.block_sizes[function as usize];
                if bytes % size as u32 != 0 {
                    return Err(bad_count.into());
                }
                (Count::Blocks(bytes / size as u32), size)
            }
        };
        let command = Command::extended(direction, function, port.address, port.mode, count)?;
        // Both are in range by now, so the sum cannot wrap.
        let last = port.address + (bytes - 1);
        if port.mode == AddressMode::Increment && last > MAX_ADDRESS {
            return Err(EncodeError::Address(last).into());
        }
        Ok((command, block_size))
    }

    fn transfer(&mut self, function: u8, command: Command, data: DataPhase<'_>) -> Result<(), SdioError> {
        let result = send_io(self.host, command, data).map(|_| ());
        // The transfer's own failure is the one to report.
        if result.is_err() && cccr::abort_function(self.host, function).is_err() {
            self.session.lost |= 1 << function;
        }
        result
    }
}

/// Where the stock system reads function 0 ahead of every transfer of function 2.
const STATUS_ADDRESS: u32 = 0x0_9000;
/// What it reads there: [`wire::StatusBlock`] and bytes of no known use.
pub type StatusBytes = [u8; 256];

/// Reads the status block just as the stock system does: one CMD53 in byte mode at a fixed address.
pub fn read_status_block(host: &mut dyn SdioHost, _: &VerifiedIdentity) -> Result<StatusBytes, SdioError> {
    let mut block = [0; 256];
    cccr::read_extended(host, STATUS_ADDRESS, AddressMode::Fixed, &mut block)?;
    Ok(block)
}

fn check_bt_quiet(host: &mut dyn SdioHost) -> Result<(), SdioError> {
    if !host.bt_is_quiesced() {
        return Err(SdioError::BluetoothActive);
    }
    Ok(())
}

/// The one place that takes the shared radio supply away.
fn reg_off(host: &mut dyn SdioHost) -> Result<(), SdioError> {
    let proof = RadioQuiesced::confirm(host)?;
    Ok(host.radio_off(proof)?)
}

/// Leaves the chip powered for at least [`POWER_ON_DELAY_MS`], in 1-bit mode with a slow clock.
fn power_up(host: &mut dyn SdioHost, start: PowerStart) -> Result<(), SdioError> {
    if let PowerStart::Cycle { off_ms } = start {
        reg_off(host)?;
        let waited = host.delay_ms(off_ms);
        // Power comes back even if the pause could not be kept.
        host.radio_on()?;
        waited?;
    }
    // Nobody knows when a line that was already high went up.
    host.delay_ms(POWER_ON_DELAY_MS)?;
    host.set_bus_width(BusWidth::One)?;
    host.set_clock_hz(IDENTIFY_HZ)?;
    host.delay_ms(CLOCK_START_MS)?;
    // A chip that kept some charge through the pause may still run, so it is reset too. Whatever it says to
    // that, its power was off and CMD0 comes next. One that ran on must not have refused.
    let reset = cccr::reset_io(host);
    if start == PowerStart::AlreadyOn { reset } else { Ok(()) }
}

fn identify(host: &mut dyn SdioHost, expected: Gate0Expectation) -> Result<CardInfo, SdioError> {
    send(host, Command::GO_IDLE_STATE, DataPhase::None)?;
    let r4 = negotiate(host, expected)?;
    let rca = R6::from_raw(send(host, Command::SEND_RELATIVE_ADDR, DataPhase::None)?).rca();
    if rca == 0 {
        return Err(SdioError::InvalidCardAddress);
    }
    send(host, Command::select_card(rca), DataPhase::None)?;

    let mut cccr = Cccr::read(host)?;
    let cis = parse_cis(CisKind::Common, cccr.cis_pointer, &mut |a| read_byte(host, 0, a))?;
    let mut functions = [None; MAX_FUNCTION as usize];
    for (function, info) in (1..=r4.num_functions()).zip(&mut functions) {
        let fbr = Fbr::read(host, function)?;
        let cis = parse_cis(CisKind::Function, fbr.cis_pointer, &mut |a| read_byte(host, 0, a))?;
        *info = Some(FunctionInfo { fbr, cis });
    }

    cccr.bus_interface = cccr::configure_bus(host, &cccr)?;
    if cccr.bus_interface & WIDTH_MASK == WIDTH_FOUR {
        host.set_bus_width(BusWidth::Four)?;
    }
    Ok(CardInfo { r4, rca, cccr, cis, functions })
}

/// CMD5 until the card is ready, then the branch Gate 0 recorded, or no further command.
fn negotiate(host: &mut dyn SdioHost, expected: Gate0Expectation) -> Result<R4, SdioError> {
    // Hardware telemetry shows CMD5(0) can time out briefly while the chip finishes waking after
    // power-on; retry across a bounded window before treating the card as silent.
    let mut wake_waited = 0;
    let window = loop {
        match send(host, Command::IO_QUERY_WINDOW, DataPhase::None) {
            Ok(raw) => break R4::from_raw(raw).voltage_window(),
            Err(SdioError::Command { index: 5, error: HostError::Timeout }) if wake_waited < 150 => {
                host.delay_ms(READY_POLL_MS)?;
                wake_waited += READY_POLL_MS;
            }
            Err(e) => return Err(e),
        }
    };
    if window == 0 {
        // A zero window would only ask again.
        return Err(SdioError::NoVoltageWindow);
    }
    let mut waited = 0;
    let r4 = loop {
        let r4 = R4::from_raw(send(host, Command::io_send_op_cond_1v8(window), DataPhase::None)?);
        if r4.is_ready() {
            break r4;
        }
        if waited >= READY_TIMEOUT_MS {
            return Err(SdioError::NotReady(r4));
        }
        host.delay_ms(READY_POLL_MS)?;
        waited += READY_POLL_MS;
    };
    if r4 != expected.r4 {
        return Err(SdioError::SignallingMismatch { expected: expected.r4, got: r4 });
    }
    if r4.accepts_1v8_switch() {
        send(host, Command::VOLTAGE_SWITCH, DataPhase::None)?;
        host.switch_signal_1v8()?;
    }
    Ok(r4)
}

/// One of the owner's firmware files. It stays in the robot's own storage and is never shipped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FirmwareFile {
    pub name: &'static str,
    pub bytes: u64,
}

const fn file(name: &'static str, bytes: u64) -> FirmwareFile {
    FirmwareFile { name, bytes }
}

/// The files of the stock release on the inspected robot. Another release may differ.
pub const FIRMWARE_FILES: [FirmwareFile; 6] = [
    file("wq9201_fw_wifi_1_1_sdio.bin", 330_396),
    file("wq9201_fw_dtop_1_1_sdio.bin", 106_612),
    file("wq9201_fw_bt_1_1_uart.bin", 51_324),
    file("wq9201_phy_1_1_4366_0102.bin", 12_288),
    file("wq9201_oem_1_1_0366.bin", 256),
    file("wq_wlan_settings.ini", 231),
];

/// The folder with the owner's files. It has no way to write.
pub trait FirmwareDir {
    /// Whether its partition is open for reading only, without a journal replay.
    fn is_read_only(&self) -> bool;
    /// The length of a file, or `None` if it does not exist.
    fn file_bytes(&mut self, name: &str) -> Option<u64>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FirmwareError {
    NotReadOnly,
    Missing(&'static str),
    WrongSize { name: &'static str, expected: u64, found: u64 },
}

/// Whether all of [`FIRMWARE_FILES`] are there with their exact lengths, for a verified card. It
/// catches a cut file before any is read; [`firmware::FirmwareSet`] is checked by content.
pub fn check_firmware_files(_: VerifiedIdentity, dir: &mut dyn FirmwareDir) -> Result<(), FirmwareError> {
    if !dir.is_read_only() {
        return Err(FirmwareError::NotReadOnly);
    }
    for FirmwareFile { name, bytes: expected } in FIRMWARE_FILES {
        let found = dir.file_bytes(name).ok_or(FirmwareError::Missing(name))?;
        if found != expected {
            return Err(FirmwareError::WrongSize { name, expected, found });
        }
    }
    Ok(())
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::cis::{CisError, ManfId, CIS_END, FUNCID_SDIO};
    use super::super::cmd::{R1, R5};
    use super::super::sim::{IoReset, SimSdioCard, FUNCTION_CIS, RCA, WINDOW};
    use super::super::HostError;
    use super::*;

    const CYCLE: PowerStart = PowerStart::Cycle { off_ms: 50 };

    fn expectation(sim: &SimSdioCard) -> Gate0Expectation {
        let cmd11 = if sim.accepts_1v8_switch { Cmd11Outcome::Succeeded } else { Cmd11Outcome::NotIssued };
        Gate0Expectation::from_capture(R4::from_raw(sim.ready_r4()), cmd11).unwrap()
    }

    pub fn enumerated(sim: SimSdioCard) -> Wq9201s<SimSdioCard> {
        let expected = expectation(&sim);
        let mut wifi = Wq9201s::new(sim);
        wifi.enumerate(CYCLE, expected).unwrap();
        wifi
    }

    /// Enumerates `sim`, which must fail with the clock stopped and the radio still powered.
    fn enumerate_fails(sim: SimSdioCard, expected: Gate0Expectation) -> (SdioError, SimSdioCard) {
        let mut wifi = Wq9201s::new(sim);
        let e = wifi.enumerate(CYCLE, expected).unwrap_err();
        assert!(wifi.card().is_none());
        let sim = wifi.into_host();
        assert_eq!((sim.clock_hz, sim.reg_on), (0, true), "{e:?}");
        (e, sim)
    }

    fn identity() -> VerifiedIdentity {
        enumerated(SimSdioCard::stock()).card().unwrap().verify_identity().unwrap()
    }

    pub fn chip(wifi: &mut Wq9201s<SimSdioCard>) -> Operational<'_, SimSdioCard> {
        wifi.bind(&wifi.card().unwrap().verify_identity().unwrap()).unwrap()
    }

    /// Function 1 enabled, with its block size set.
    fn ready_card(sim: SimSdioCard) -> Wq9201s<SimSdioCard> {
        let mut wifi = enumerated(sim);
        assert_eq!(chip(&mut wifi).set_block_size(1), Ok(512));
        chip(&mut wifi).enable_function(1).unwrap();
        wifi
    }

    const fn port(address: u32, mode: AddressMode) -> Port {
        Port { function: 1, address, mode }
    }

    #[test]
    fn both_signalling_branches_enumerate() {
        for accepts in [false, true] {
            let sim = SimSdioCard { accepts_1v8_switch: accepts, busy_polls: 3, ..SimSdioCard::new() };
            let wifi = enumerated(sim);
            let card = *wifi.card().unwrap();
            let sim = wifi.into_host();
            let start: &[(u8, u32)] = &[(52, 0x8000_0C08), (0, 0), (5, 0), (5, 1 << 24 | WINDOW), (5, 1 << 24 | WINDOW), (5, 1 << 24 | WINDOW), (5, 1 << 24 | WINDOW)];
            let select = [(3, 0), (7, (RCA as u32) << 16)];
            let cmd11: &[(u8, u32)] = if accepts { &[(11, 0)] } else { &[] };
            let expected = [start, cmd11, &select].concat();
            assert_eq!(sim.commands[..expected.len()], expected, "S18A {accepts}");
            assert_eq!(sim.switched, accepts);

            assert_eq!((card.rca, card.r4.num_functions(), card.cccr.cis_pointer), (RCA, 2, 0x1000));
            assert_eq!(card.cis.manfid, Some(ManfId { vendor: VENDOR_WUQI_COMMUNITY, device: 0x5A5A }));
            assert!(card.has_vendor(VENDOR_WUQI_COMMUNITY) && !card.has_vendor(0x5A5A));
            assert_eq!(card.cis.function_code, Some(FUNCID_SDIO));
            assert_eq!(card.function(1).unwrap().cis.max_block_size, Some(512));
            assert_eq!(card.function(2).unwrap().cis.max_block_size, Some(256));
            assert!(card.function(0).is_none() && card.function(3).is_none() && card.function(255).is_none());

            // 4 bits with card detect off, and no other register written.
            assert_eq!((sim.f0[0x07], sim.width, card.cccr.bus_interface), (0x82, BusWidth::Four, 0x82));
            let writes: std::vec::Vec<u32> = sim.commands.iter().filter(|&&(i, a)| i == 52 && a >> 31 != 0).map(|c| c.1).collect();
            assert_eq!(writes, [0x8000_0C08, 0x8000_0E82]);
            assert!(sim.commands.iter().all(|c| c.0 != 53));
            assert_eq!(sim.reg_edges, [false, true]);
        }
    }

    #[test]
    fn a_difference_from_gate_0_stops_before_cmd11_and_cmd3() {
        let plain = SimSdioCard::new();
        let switching = || SimSdioCard { accepts_1v8_switch: true, ..SimSdioCard::new() };
        let one_function = SimSdioCard { functions: 1, ..SimSdioCard::new() };
        // One bit of the answer at a time: the stuff bits, memory present and the window.
        let flipped = [25, 26, 27, 15, 0].map(|bit| (SimSdioCard { r4_flip: 1 << bit, ..SimSdioCard::new() }, expectation(&plain)));
        let flipped_switching = [25, 26, 27, 15, 0].map(|bit| (SimSdioCard { r4_flip: 1 << bit, ..switching() }, expectation(&switching())));
        let cases = [(switching(), expectation(&plain)), (SimSdioCard::new(), expectation(&switching())), (one_function, expectation(&plain))];
        for (sim, expected) in cases.into_iter().chain(flipped).chain(flipped_switching) {
            let got = R4::from_raw(sim.ready_r4() ^ sim.r4_flip);
            let (e, sim) = enumerate_fails(sim, expected);
            assert_eq!(e, SdioError::SignallingMismatch { expected: expected.r4, got });
            assert!(sim.commands[1..].iter().all(|c| c.0 == 0 || c.0 == 5), "{:?}", sim.commands);
            assert!(!sim.switched);
        }
    }

    #[test]
    fn an_inconsistent_gate_0_record_is_refused() {
        use Cmd11Outcome::*;
        let record = |raw, cmd11| Gate0Expectation::from_capture(R4::from_raw(raw), cmd11);
        assert!(record(0x9000_8000, NotIssued).is_ok() && record(0x9100_8000, Succeeded).is_ok());
        assert!(record(0x9800_8000, NotIssued).is_ok(), "a combo card is a valid record");
        assert!(record(0xF1FF_8000, Succeeded).is_ok(), "the board's own");
        let inconsistent = [(0x9000_8000, Succeeded), (0x9000_8000, Failed), (0x9100_8000, NotIssued), (0x9100_8000, Failed)];
        // Not ready, no function, no window, and each stuff bit.
        let invalid = [0x1000_8000, 0x8000_8000, 0x9000_0000, 0x9200_8000, 0x9400_8000].map(|raw| (raw, NotIssued));
        for (raw, cmd11) in inconsistent.into_iter().chain(invalid) {
            assert_eq!(record(raw, cmd11), Err(SdioError::InvalidExpectation), "{raw:#x} {cmd11:?}");
        }
    }

    #[test]
    fn failed_negotiation_steps_are_named() {
        let expected = expectation(&SimSdioCard::new());
        let (e, sim) = enumerate_fails(SimSdioCard { busy_polls: u32::MAX, ..SimSdioCard::new() }, expected);
        assert!(matches!(e, SdioError::NotReady(r4) if !r4.is_ready()));
        assert_eq!(sim.commands.iter().filter(|c| c.0 == 5).count(), 102, "one query, then every 10 ms for 1 s");

        assert_eq!(enumerate_fails(SimSdioCard { window: 0, ..SimSdioCard::new() }, expected).0, SdioError::NoVoltageWindow);
        assert_eq!(enumerate_fails(SimSdioCard { rca: 0, ..SimSdioCard::new() }, expected).0, SdioError::InvalidCardAddress);
        for index in [5, 3, 7, 52] {
            let sim = SimSdioCard { fail_command: Some((index, HostError::Timeout)), ..SimSdioCard::new() };
            assert_eq!(enumerate_fails(sim, expected).0, SdioError::Command { index, error: HostError::Timeout });
        }
        let switching = SimSdioCard { accepts_1v8_switch: true, fail_switch: true, ..SimSdioCard::new() };
        let expected = expectation(&switching);
        let (e, sim) = enumerate_fails(switching, expected);
        assert_eq!(e, SdioError::Host(HostError::VoltageSwitch));
        assert!(sim.commands.iter().all(|c| c.0 != 3));
    }

    #[test]
    fn an_error_in_the_card_status_stops_enumeration() {
        let r1 = [R1::OUT_OF_RANGE, R1::COM_CRC_ERROR, R1::ILLEGAL_COMMAND, R1::ERROR];
        let r6 = [R6::COM_CRC_ERROR, R6::ILLEGAL_COMMAND, R6::ERROR];
        for (index, bits) in [(11, &r1[..]), (3, &r6[..]), (7, &r1[..])] {
            for &errors in bits {
                let sim = SimSdioCard { accepts_1v8_switch: true, status_error: Some((index, errors)), ..SimSdioCard::new() };
                let expected = expectation(&sim);
                let (e, sim) = enumerate_fails(sim, expected);
                assert_eq!(e, SdioError::CardStatus { index, errors });
                assert_eq!(sim.commands.last().unwrap().0, index, "nothing follows the refused command");
                assert_eq!(sim.switched, index != 11, "a refused CMD11 starts no switch");
            }
        }
    }

    #[test]
    fn the_slowest_clock_still_gives_the_first_clocks() {
        let wifi = enumerated(SimSdioCard { max_clock_hz: MIN_CLOCK_HZ, ..SimSdioCard::new() });
        assert_eq!(wifi.host.clock_hz, MIN_CLOCK_HZ);
    }

    #[test]
    fn a_running_chip_is_reset_without_touching_its_power() {
        for io_reset in [IoReset::Succeeds, IoReset::Silent] {
            let sim = SimSdioCard { reg_on: true, io_reset, ..SimSdioCard::new() };
            let expected = expectation(&sim);
            let mut wifi = Wq9201s::new(sim);
            wifi.enumerate(PowerStart::AlreadyOn, expected).unwrap();
            let sim = wifi.into_host();
            assert_eq!(sim.commands[..2], [(52, 0x8000_0C08), (0, 0)]);
            assert!(sim.reg_edges.is_empty());
        }
        for flag in [R5::COM_CRC_ERROR, R5::ILLEGAL_COMMAND, R5::ERROR, R5::FUNCTION_NUMBER, R5::OUT_OF_RANGE] {
            let sim = SimSdioCard { reg_on: true, io_reset: IoReset::Refused(flag), ..SimSdioCard::new() };
            let expected = expectation(&sim);
            let mut wifi = Wq9201s::new(sim);
            let e = wifi.enumerate(PowerStart::AlreadyOn, expected).unwrap_err();
            assert_eq!(e, SdioError::Refused { index: 52, flags: (flag >> 8) as u8 });
            assert_eq!(wifi.host.commands, [(52, 0x8000_0C08)], "no CMD0 after a refusal");
            assert_eq!((wifi.host.clock_hz, wifi.host.reg_on), (0, true));
        }
        // After a power cycle no answer to it ends the start.
        for io_reset in [IoReset::Silent, IoReset::Refused(R5::ERROR)] {
            let sim = enumerated(SimSdioCard { io_reset, ..SimSdioCard::new() }).into_host();
            assert_eq!((&sim.commands[..3], sim.reg_edges.as_slice()), (&[(52, 0x8000_0C08), (0, 0), (5, 0)][..], &[false, true][..]), "{io_reset:?}");
        }
        // A card in use needs the reset before it answers CMD5 again.
        let mut wifi = ready_card(SimSdioCard::stock());
        let expected = expectation(&wifi.host);
        wifi.enumerate(PowerStart::AlreadyOn, expected).unwrap();
        assert_eq!(wifi.host.reg_edges, [false, true]);

        let sim = SimSdioCard { reg_on: true, fail_command: Some((52, HostError::Controller)), ..SimSdioCard::new() };
        let expected = expectation(&sim);
        let e = Wq9201s::new(sim).enumerate(PowerStart::AlreadyOn, expected).unwrap_err();
        assert_eq!(e, SdioError::Command { index: 52, error: HostError::Controller }, "a broken controller is no silent card");
    }

    #[test]
    fn active_bluetooth_keeps_the_radio_powered() {
        let sim = SimSdioCard { reg_on: true, bt_quiesced: false, ..SimSdioCard::new() };
        let expected = expectation(&sim);
        let mut wifi = Wq9201s::new(sim);
        for start in [CYCLE, PowerStart::AlreadyOn] {
            assert_eq!(wifi.enumerate(start, expected), Err(SdioError::BluetoothActive));
        }
        assert!(wifi.host.commands.is_empty() && wifi.host.reg_edges.is_empty());

        let mut wifi = enumerated(SimSdioCard::new());
        wifi.host.bt_quiesced = false;
        assert_eq!(wifi.power_off(), Err(SdioError::BluetoothActive));
        assert_eq!((wifi.host.reg_on, wifi.host.clock_hz), (true, 0), "SDIO stops, the supply stays");
        assert_eq!(wifi.bind(&identity()).err(), Some(SdioError::NotEnumerated));
        wifi.host.bt_quiesced = true;
        assert_eq!(wifi.power_off(), Ok(()));
        assert!(!wifi.host.reg_on);

        // A session in use ends when Bluetooth refuses the next start.
        for start in [CYCLE, PowerStart::AlreadyOn] {
            let mut wifi = ready_card(SimSdioCard::stock());
            wifi.host.bt_quiesced = false;
            wifi.host.commands.clear();
            wifi.host.reg_edges.clear();
            assert_eq!(wifi.enumerate(start, expected), Err(SdioError::BluetoothActive));
            assert_eq!((wifi.host.clock_hz, wifi.host.reg_on), (0, true));
            assert_eq!(wifi.bind(&identity()).err(), Some(SdioError::NotEnumerated));
            assert!(wifi.card().is_none() && wifi.host.commands.is_empty() && wifi.host.reg_edges.is_empty());
        }

        // Bluetooth that wakes up between the first check and the power cycle still wins.
        let sim = SimSdioCard { reg_on: true, bt_wakes_after: Some(1), ..SimSdioCard::new() };
        let mut wifi = Wq9201s::new(sim);
        assert_eq!(wifi.enumerate(CYCLE, expected), Err(SdioError::BluetoothActive));
        assert!(wifi.host.reg_on && wifi.host.reg_edges.is_empty());
    }

    #[test]
    fn a_clock_that_does_not_stop_keeps_the_radio_powered() {
        let mut wifi = enumerated(SimSdioCard::new());
        let expected = expectation(&wifi.host);
        wifi.host.fail_clock_stop = true;
        wifi.host.reg_edges.clear();
        let stuck = SdioError::Host(HostError::Controller);
        assert_eq!(RadioQuiesced::confirm(&mut wifi.host).unwrap_err(), stuck);
        assert_eq!((wifi.power_off(), wifi.enumerate(CYCLE, expected).map(|_| ())), (Err(stuck), Err(stuck)));
        assert!(wifi.host.reg_on && wifi.host.reg_edges.is_empty());
    }

    fn stock_card() -> CardInfo {
        *enumerated(SimSdioCard::stock()).card().unwrap()
    }

    #[test]
    fn only_the_seven_recorded_functions_are_the_chip() {
        let stock = stock_card();
        assert!(stock.verify_identity().is_ok());
        let switched = enumerated(SimSdioCard { accepts_1v8_switch: true, ..SimSdioCard::stock() });
        assert_eq!(format!("{:?}", switched.card().unwrap().r4), "R4(0xf1ff8000)", "the R4 of the board");
        assert!(switched.host.switched && switched.card().unwrap().verify_identity().is_ok());
        let wrong = |n| Err(SdioError::WrongIdentity(n));
        for n in 1..=MAX_FUNCTION {
            let changes: [fn(&mut FunctionInfo); 4] = [
                |f| f.cis.manfid.as_mut().unwrap().vendor ^= 1,
                |f| f.cis.manfid.as_mut().unwrap().device ^= 0x100,
                |f| f.fbr.interface_code ^= 1,
                |f| f.cis.manfid = None,
            ];
            for change in changes {
                let mut card = stock;
                change(card.functions[n as usize - 1].as_mut().unwrap());
                assert_eq!(card.verify_identity(), wrong(n));
            }
            let mut card = stock;
            card.functions[n as usize - 1] = None;
            assert_eq!(card.verify_identity(), wrong(n));
        }
        // Six functions, or memory beside them.
        for raw in [0xE0FF_8000, 0xF8FF_8000] {
            assert_eq!(CardInfo { r4: R4::from_raw(raw), ..stock }.verify_identity(), wrong(0));
        }
        assert_eq!(enumerated(SimSdioCard::new()).card().unwrap().verify_identity(), wrong(0), "the right vendor alone is not enough");
    }

    #[test]
    fn only_the_chip_itself_is_set_up() {
        // Any card can be looked at, but even the proof of another card opens nothing on it.
        let mut wifi = enumerated(SimSdioCard::new());
        wifi.host.commands.clear();
        assert_eq!(wifi.bind(&identity()).err(), Some(SdioError::WrongIdentity(0)));
        let mut sim = SimSdioCard::stock();
        sim.f0[0x300] = 0x0F;
        let mut wifi = enumerated(sim);
        wifi.host.commands.clear();
        assert_eq!(wifi.bind(&identity()).err(), Some(SdioError::WrongIdentity(3)));
        assert!(wifi.host.commands.is_empty());

        // What was set up stays for the next handle.
        let mut wifi = ready_card(SimSdioCard::stock());
        assert_eq!(chip(&mut wifi).read_extended(port(0, AddressMode::Fixed), TransferMode::Bytes, &mut [0; 4]), Ok(()));
    }

    #[test]
    fn a_delay_that_cannot_be_kept_stops_the_start() {
        let stopped = SdioError::Host(HostError::Controller);
        for start in [CYCLE, PowerStart::AlreadyOn] {
            let sim = SimSdioCard { reg_on: true, fail_delay: true, ..SimSdioCard::new() };
            let expected = expectation(&sim);
            let mut wifi = Wq9201s::new(sim);
            assert_eq!(wifi.enumerate(start, expected), Err(stopped));
            assert_eq!((wifi.host.reg_on, wifi.host.clock_hz), (true, 0), "power is back");
            assert!(wifi.host.commands.is_empty());
        }
        // A function that cannot be waited for is disabled again.
        let mut wifi = enumerated(SimSdioCard { ready_polls: 4, ..SimSdioCard::stock() });
        chip(&mut wifi).set_block_size(1).unwrap();
        wifi.host.fail_delay = true;
        assert_eq!((chip(&mut wifi).enable_function(1), wifi.host.f0[0x02]), (Err(stopped), 0));
    }

    #[test]
    fn firmware_files_need_their_exact_sizes() {
        struct Files(bool, [Option<u64>; FIRMWARE_FILES.len()]);
        impl FirmwareDir for Files {
            fn is_read_only(&self) -> bool {
                self.0
            }
            fn file_bytes(&mut self, name: &str) -> Option<u64> {
                self.1[FIRMWARE_FILES.iter().position(|f| f.name == name)?]
            }
        }
        let card = stock_card().verify_identity().unwrap();
        let sizes = FIRMWARE_FILES.map(|f| Some(f.bytes));
        assert_eq!(check_firmware_files(card, &mut Files(true, sizes)), Ok(()));
        assert_eq!(check_firmware_files(card, &mut Files(false, sizes)), Err(FirmwareError::NotReadOnly));
        for (n, FirmwareFile { name, bytes: expected }) in FIRMWARE_FILES.into_iter().enumerate() {
            let check = |size| {
                let mut sizes = sizes;
                sizes[n] = size;
                check_firmware_files(card, &mut Files(true, sizes))
            };
            for found in [0, expected - 1, expected + 1] {
                assert_eq!(check(Some(found)), Err(FirmwareError::WrongSize { name, expected, found }));
            }
            assert_eq!(check(None), Err(FirmwareError::Missing(name)));
        }
    }

    #[test]
    fn bus_setup_keeps_other_bits_and_checks_the_readback() {
        // The bit is still there without the I/O reset.
        let mut sim = SimSdioCard { io_reset: IoReset::Silent, ..SimSdioCard::new() };
        sim.f0[0x07] = 0x20;
        assert_eq!(enumerated(sim).into_host().f0[0x07], 0xA2);

        let expected = expectation(&SimSdioCard::new());
        let (e, _) = enumerate_fails(SimSdioCard { bus_interface_stuck: 0x80, ..SimSdioCard::new() }, expected);
        assert_eq!(e, SdioError::Readback { address: 0x07, wrote: 0x82, read: 0x02 });

        // A low-speed card without 4-bit support stays at 1 bit, with card detect off all the same.
        let mut sim = SimSdioCard::new();
        sim.f0[0x08] = 0x42;
        let sim = enumerated(sim).into_host();
        assert_eq!((sim.f0[0x07], sim.width), (0x80, BusWidth::One));
        let mut sim = SimSdioCard::new();
        sim.f0[0x08] = 0xC2;
        assert_eq!(enumerated(sim).into_host().width, BusWidth::Four);
    }

    #[test]
    fn a_bad_cis_stops_enumeration() {
        let expected = expectation(&SimSdioCard::new());
        for (register, pointer) in [(0x09, 0x0FFF), (0x09, CIS_END + 1), (0x109, 0), (0x209, 0xFF_FFFF)] {
            let mut sim = SimSdioCard::new();
            sim.set_pointer(register, pointer);
            assert_eq!(enumerate_fails(sim, expected).0, SdioError::Cis(CisError::Pointer(pointer)));
        }
        let mut sim = SimSdioCard::new();
        sim.set_pointer(0x09, CIS_END - 4);
        sim.f0[CIS_END as usize - 4..].copy_from_slice(&[0x20, 4, 0x97, 0x02, 0x34]);
        assert_eq!(enumerate_fails(sim, expected).0, SdioError::Cis(CisError::OutOfRange(CIS_END - 4)));

        // A last tuple cut off by the end of the area keeps its fields.
        let mut sim = SimSdioCard::new();
        sim.set_pointer(0x09, CIS_END - 5);
        sim.f0[CIS_END as usize - 5..].copy_from_slice(&[0x20, 0xFF, 0x97, 0x02, 0x34, 0x12]);
        assert_eq!(enumerated(sim).card().unwrap().cis.manfid, Some(ManfId { vendor: 0x0297, device: 0x1234 }));
    }

    #[test]
    fn functions_are_set_up_within_what_their_cis_allows() {
        let mut wifi = enumerated(SimSdioCard { ready_polls: 4, ..SimSdioCard::stock() });
        assert_eq!((chip(&mut wifi).set_block_size(1), chip(&mut wifi).set_block_size(2)), (Ok(512), Ok(256)));
        assert_eq!((wifi.host.f0[0x110..0x112].to_vec(), wifi.host.f0[0x210..0x212].to_vec()), ([0, 2].to_vec(), [0, 1].to_vec()));
        for function in [0, 8] {
            assert_eq!(chip(&mut wifi).set_block_size(function), Err(SdioError::NoFunction(function)));
            assert_eq!(chip(&mut wifi).enable_function(function), Err(SdioError::NoFunction(function)));
        }
        chip(&mut wifi).enable_function(1).unwrap();
        chip(&mut wifi).enable_function(2).unwrap();
        assert_eq!(wifi.host.f0[0x02], 0b110);
        assert_eq!((cccr::disable_function(&mut wifi.host, 1), wifi.host.f0[0x02]), (Ok(()), 0b100), "the other one stays");
        for function in [0, 8] {
            assert_eq!(cccr::disable_function(&mut wifi.host, function), Err(EncodeError::Function(function).into()));
        }

        // The CIS of the simulated functions allows 100 ms.
        let mut wifi = enumerated(SimSdioCard { ready_polls: u32::MAX, ..SimSdioCard::stock() });
        chip(&mut wifi).set_block_size(1).unwrap();
        let before = wifi.host.now_ms;
        assert_eq!(chip(&mut wifi).enable_function(1), Err(SdioError::FunctionNotReady(1)));
        assert_eq!((wifi.host.now_ms - before, wifi.host.f0[0x02]), (100, 0), "disabled again");

        let mut sim = SimSdioCard::stock();
        let at = FUNCTION_CIS[0] as usize + 2 + 12;
        sim.f0[at..at + 2].copy_from_slice(&0x4000u16.to_le_bytes());
        assert_eq!(chip(&mut enumerated(sim)).set_block_size(1), Ok(512));

        // A largest block of zero, or none, leaves the function unusable with and without blocks.
        for capability in [0x02, 0x00] {
            for missing in [false, true] {
                let mut sim = SimSdioCard::stock();
                sim.f0[0x08] = capability;
                sim.f0[at..at + 2].fill(0);
                if missing {
                    sim.f0[FUNCTION_CIS[0] as usize] = 0xFF;
                }
                let mut wifi = enumerated(sim);
                assert_eq!(wifi.card().unwrap().function(1).unwrap().cis.max_block_size, if missing { None } else { Some(0) });
                assert_eq!(chip(&mut wifi).set_block_size(1), Err(SdioError::NoBlockSize(1)));
                assert_eq!(chip(&mut wifi).enable_function(1), Err(SdioError::NoBlockSize(1)));
                // Even one marked ready moves nothing.
                wifi.session.as_mut().unwrap().ready = 0b10;
                assert_eq!(chip(&mut wifi).read_extended(port(0, AddressMode::Fixed), TransferMode::Bytes, &mut [0]), Err(SdioError::NoBlockSize(1)));
                assert!(wifi.host.commands.iter().all(|c| c.0 != 53) && wifi.host.f0[0x02] == 0);
            }
        }
    }

    #[test]
    fn the_clock_of_a_bound_card_stays_within_default_speed() {
        let mut wifi = enumerated(SimSdioCard { max_clock_hz: u32::MAX, ..SimSdioCard::stock() });
        for (asked, got) in [(12_000_000, 12_000_000), (DEFAULT_SPEED_HZ + 1, DEFAULT_SPEED_HZ), (u32::MAX, DEFAULT_SPEED_HZ), (0, 0)] {
            assert_eq!((chip(&mut wifi).set_clock_hz(asked), wifi.host.clock_hz), (Ok(()), got));
        }
        wifi.host.fail_clock_stop = true;
        assert_eq!(chip(&mut wifi).set_clock_hz(0), Err(SdioError::Host(HostError::Controller)));
    }

    #[test]
    fn the_first_registers_come_alike_over_both_kinds_of_line() {
        let mut wifi = enumerated(SimSdioCard { max_clock_hz: u32::MAX, ..SimSdioCard::stock() });
        chip(&mut wifi).set_clock_hz(12_000_000).unwrap();
        for function in 1..=3 {
            chip(&mut wifi).set_block_size(function).unwrap();
            chip(&mut wifi).enable_function(function).unwrap();
        }
        wifi.host.commands.clear();
        let direct = cccr::read_start(&mut wifi.host).unwrap();
        assert_eq!(direct, [0x43, 3, 0x0E, 0x0E, 0, 0, 0, 0x82, 2, 0, 0x10, 0, 0, 0, 0, 0]);
        assert!(wifi.host.commands.iter().all(|c| c.0 == 52 && c.1 >> 31 == 0));
        assert_eq!(cccr::read_start_extended(&mut wifi.host), Ok(direct));
        assert_eq!(wifi.host.commands.last(), Some(&(53, 0x0400_0010)), "a read of function 0 that counts up from 0");

        // The chip's own block: 256 bytes, all from one address.
        wifi.host.f0[0x9000..0x9002].copy_from_slice(&[0xA5, 0x5A]);
        let proof = wifi.card().unwrap().verify_identity().unwrap();
        assert_eq!(read_status_block(&mut wifi.host, &proof), Ok([0xA5; 256]));
        assert_eq!(wifi.host.commands.last(), Some(&(53, 0x0120_0100)), "as in the stock trace");

        // Nothing follows a failed one.
        wifi.host.fail_command = Some((53, HostError::Crc));
        assert_eq!(cccr::read_start_extended(&mut wifi.host), Err(SdioError::Command { index: 53, error: HostError::Crc }));
        assert_eq!(wifi.host.commands.last().unwrap().0, 53);
        (wifi.host.fail_command, wifi.host.r5_error) = (None, 0x08);
        assert_eq!(cccr::read_start_extended(&mut wifi.host), Err(SdioError::Refused { index: 53, flags: 0x08 }));

        // None is sent with card detect connected.
        wifi.host.f0[0x07] = WIDTH_FOUR;
        wifi.host.commands.clear();
        assert_eq!(cccr::read_start_extended(&mut wifi.host), Err(SdioError::CardDetectConnected));
        assert!(wifi.host.commands.iter().all(|c| c.0 == 52));
    }

    #[test]
    fn byte_mode_stops_at_the_largest_block_of_the_function() {
        let mut buf = [0u8; 257];
        let port = Port { function: 2, ..port(0, AddressMode::Increment) };
        for capability in [0x02, 0x00] {
            let mut sim = SimSdioCard::stock();
            sim.f0[0x08] = capability;
            let mut wifi = enumerated(sim);
            if capability != 0 {
                chip(&mut wifi).set_block_size(2).unwrap();
            }
            chip(&mut wifi).enable_function(2).unwrap();
            assert_eq!(chip(&mut wifi).read_extended(port, TransferMode::Bytes, &mut buf[..256]), Ok(()));
            assert_eq!(chip(&mut wifi).write_extended(port, TransferMode::Bytes, &buf[..256]), Ok(()));
            wifi.host.commands.clear();
            let too_long = Err(SdioError::Encode(EncodeError::Count(257)));
            assert_eq!(chip(&mut wifi).read_extended(port, TransferMode::Bytes, &mut buf), too_long);
            assert_eq!(chip(&mut wifi).write_extended(port, TransferMode::Bytes, &buf), too_long);
            assert!(wifi.host.commands.is_empty());
        }
    }

    #[test]
    fn cmd53_moves_bytes_and_blocks() {
        let mut wifi = ready_card(SimSdioCard::stock());
        let mut data = [0u8; 1024];
        for (i, b) in data.iter_mut().enumerate() {
            *b = (i * 7 >> 3) as u8;
        }
        let mut back = [0u8; 1024];
        chip(&mut wifi).write_extended(port(0x40, AddressMode::Increment), TransferMode::Blocks, &data).unwrap();
        assert_eq!(wifi.host.commands.last(), Some(&(53, 0x9C00_8002)));
        chip(&mut wifi).read_extended(port(0x40, AddressMode::Increment), TransferMode::Blocks, &mut back).unwrap();
        assert_eq!(back, data);

        for len in [1, 3, 511, 512] {
            back.fill(0);
            chip(&mut wifi).write_extended(port(0x800, AddressMode::Increment), TransferMode::Bytes, &data[1..=len]).unwrap();
            chip(&mut wifi).read_extended(port(0x800, AddressMode::Increment), TransferMode::Bytes, &mut back[..len]).unwrap();
            assert_eq!(back[..len], data[1..=len], "{len} bytes");
        }

        // A fixed address keeps only the last byte of the simulated register.
        chip(&mut wifi).write_extended(port(MAX_ADDRESS, AddressMode::Fixed), TransferMode::Bytes, &data[..100]).unwrap();
        chip(&mut wifi).read_extended(port(MAX_ADDRESS, AddressMode::Fixed), TransferMode::Bytes, &mut back[..2]).unwrap();
        assert_eq!(back[..2], [data[99]; 2]);
    }

    #[test]
    fn cmd53_is_refused_before_the_bus_when_its_conditions_fail() {
        let mut buf = [0u8; 513];
        let up = |address| port(address, AddressMode::Increment);
        let mut wifi = Wq9201s::new(SimSdioCard::stock());
        assert_eq!(wifi.bind(&identity()).err(), Some(SdioError::NotEnumerated));

        let mut wifi = enumerated(SimSdioCard::stock());
        assert_eq!(chip(&mut wifi).read_extended(up(0), TransferMode::Bytes, &mut buf[..4]), Err(SdioError::FunctionNotReady(1)));
        assert_eq!(chip(&mut wifi).enable_function(1), Err(SdioError::BlockSizeNotSet(1)));
        assert_eq!(wifi.host.f0[0x02], 0);
        chip(&mut wifi).set_block_size(1).unwrap();
        chip(&mut wifi).enable_function(1).unwrap();
        // A block size that did not verify stops both modes until it is set again.
        wifi.host.fail_command = Some((52, HostError::Crc));
        assert_eq!(chip(&mut wifi).set_block_size(1), Err(SdioError::Command { index: 52, error: HostError::Crc }));
        wifi.host.fail_command = None;
        for mode in [TransferMode::Bytes, TransferMode::Blocks] {
            assert_eq!(chip(&mut wifi).read_extended(up(0), mode, &mut buf[..512]), Err(SdioError::BlockSizeNotSet(1)));
        }
        chip(&mut wifi).set_block_size(1).unwrap();
        let count = |n| Err(SdioError::Encode(EncodeError::Count(n)));
        assert_eq!(chip(&mut wifi).read_extended(up(0), TransferMode::Bytes, &mut []), count(0));
        assert_eq!(chip(&mut wifi).read_extended(up(0), TransferMode::Blocks, &mut []), count(0));
        assert_eq!(chip(&mut wifi).read_extended(up(0), TransferMode::Bytes, &mut buf), count(513));
        assert_eq!(chip(&mut wifi).read_extended(up(0), TransferMode::Blocks, &mut buf), count(513), "not whole blocks");
        assert_eq!(chip(&mut wifi).read_extended(up(MAX_ADDRESS), TransferMode::Bytes, &mut buf[..2]), Err(SdioError::Encode(EncodeError::Address(MAX_ADDRESS + 1))));
        assert_eq!(chip(&mut wifi).read_extended(Port { function: 8, ..up(0) }, TransferMode::Bytes, &mut buf[..1]), Err(SdioError::NoFunction(8)));
        wifi.session.as_mut().unwrap().info.cccr.bus_interface = 0x02;
        assert_eq!(chip(&mut wifi).read_extended(up(0), TransferMode::Bytes, &mut buf[..4]), Err(SdioError::CardDetectConnected));
        assert!(wifi.host.commands.iter().all(|c| c.0 != 53));

        // Without multi-block support byte mode works, and the read-only block size is left alone.
        let mut sim = SimSdioCard::stock();
        sim.f0[0x08] &= !0b10;
        let mut wifi = enumerated(sim);
        assert_eq!(chip(&mut wifi).set_block_size(1), Err(SdioError::NoMultiBlock));
        chip(&mut wifi).enable_function(1).unwrap();
        assert!(!wifi.host.commands.iter().any(|&(i, a)| i == 52 && a >> 31 != 0 && [0x110, 0x111].contains(&(a >> 9 & MAX_ADDRESS))));
        assert_eq!(cccr::set_block_size(&mut wifi.host, 1, 512), Err(SdioError::Readback { address: 0x111, wrote: 2, read: 0 }), "the card keeps its zeros");
        assert_eq!(chip(&mut wifi).read_extended(up(0), TransferMode::Blocks, &mut buf[..512]), Err(SdioError::NoMultiBlock));
        assert_eq!(chip(&mut wifi).read_extended(up(0), TransferMode::Bytes, &mut buf[..512]), Ok(()));
    }

    #[test]
    fn a_failed_cmd53_aborts_its_function_and_is_not_repeated() {
        let mut wifi = ready_card(SimSdioCard::stock());
        for error in [HostError::Crc, HostError::Timeout] {
            wifi.host.commands.clear();
            wifi.host.fail_command = Some((53, error));
            let r = chip(&mut wifi).write_extended(port(0, AddressMode::Fixed), TransferMode::Bytes, &[1, 2, 3, 4]);
            assert_eq!(r, Err(SdioError::Command { index: 53, error }));
            assert_eq!(wifi.host.commands, [(53, 0x9000_0004), (52, 0x8000_0C01)]);
        }
        wifi.host.fail_command = None;
        wifi.host.r5_error = 0x08;
        let r = chip(&mut wifi).write_extended(port(0, AddressMode::Fixed), TransferMode::Bytes, &[1]);
        assert_eq!(r, Err(SdioError::Refused { index: 53, flags: 0x08 }));
        assert!(wifi.host.reg_on, "an SDIO error never cuts the supply");

        // Without the abort the function is lost until the next enumeration; others go on.
        chip(&mut wifi).set_block_size(2).unwrap();
        chip(&mut wifi).enable_function(2).unwrap();
        wifi.host.fail_command = Some((52, HostError::Timeout));
        let r = chip(&mut wifi).write_extended(port(0, AddressMode::Fixed), TransferMode::Bytes, &[1]);
        assert_eq!(r, Err(SdioError::Refused { index: 53, flags: 0x08 }), "the first failure is reported");
        (wifi.host.fail_command, wifi.host.r5_error) = (None, 0);
        wifi.host.commands.clear();
        let lost = Err(SdioError::FunctionLost(1));
        assert_eq!(chip(&mut wifi).write_extended(port(0, AddressMode::Fixed), TransferMode::Bytes, &[1]), lost);
        assert_eq!((chip(&mut wifi).enable_function(1), chip(&mut wifi).set_block_size(1).map(|_| ())), (lost, lost));
        for function in [0, 8, 9] {
            assert_eq!(cccr::abort_function(&mut wifi.host, function), Err(EncodeError::Function(function).into()));
        }
        assert!(wifi.host.commands.is_empty());
        assert_eq!(chip(&mut wifi).write_extended(Port { function: 2, ..port(0, AddressMode::Fixed) }, TransferMode::Bytes, &[1]), Ok(()));
        let expected = expectation(&wifi.host);
        wifi.enumerate(CYCLE, expected).unwrap();
        chip(&mut wifi).set_block_size(1).unwrap();
        assert_eq!(chip(&mut wifi).enable_function(1), Ok(()));
    }
}
