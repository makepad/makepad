//! Gate 2: from an enumerated chip to running Wi-Fi firmware that has answered a first message.
//!
//! [`Operational::boot_wifi`] sets up functions 1 and 2, hands `dtop` to the boot ROM, lets DTOP load
//! the other four images, waits for the Wi-Fi firmware's ready signal and asks for its version. Every
//! step comes from `os/docs/hw/rk3566/wq9201s-sdio-protocol.md`, sections 1.2 to 3.3; every wait is
//! bounded, and a [`BootError`] names the step that failed.
//!
//! No transmitter is switched on here: that is a message of [`super::gate3`]. The transport below serves
//! [`super::gate4`] too, with its frames of data.
#![forbid(unsafe_code)]

use core::fmt;
use super::super::cccr::{self, CccrStart, INTERRUPT_EXTENSION, INT_ENABLE, INT_PENDING, IO_ENABLE, IO_READY};
use super::super::cmd::{AddressMode, Command, Count, Direction};
use super::super::{read_byte, send_io, write_byte, DataPhase, HostError, SdioError, SdioHost};
use super::firmware::{CheckedSet, FirmwareSet, Image, ImageError, Loadable, DATA_BYTES};
use super::wire::{kind, le16, put32, put_control, put_dtop_command, rx_wire, tx_wire, Credits, DtopReply, FrameError, IoFn, RwnxMsgHdr, StatusBlock, Subframe, Subframes, CONTROL_STREAM, WIRE_BLOCK};
use super::{Operational, Port, TransferMode, ENABLE_TIMEOUT_MS, STATUS_ADDRESS};

/// The chip's own registers in function 0.
pub(in crate::sdio) mod reg {
    /// Read once after the handoff to DTOP.
    pub const HANDOFF: u32 = 0xD8;
    /// Written once after the functions are enabled.
    pub const POST_ENABLE: u32 = 0xE7;
    /// The functions enabled through [`FUNCTION_ENABLE`], from bit 0.
    pub const FUNCTIONS_ENABLED: u32 = 0xE9;
    pub const TX_WAKE: u32 = 0xEA;
    /// Reads 0x11 once both functions are set up.
    pub const SETUP_DONE: u32 = 0xEC;
    pub const DTOP_DOORBELL: u32 = 0xF1;
    pub const DOORBELL_CLEAR: u32 = 0xF3;
    pub const DOORBELL_STATUS: u32 = 0xF5;
    /// Takes [`super::TX_AWAKE`] ahead of a frame of data, which then shows in [`TX_WAKE`].
    pub const TX_WAKE_SET: u32 = 0xF7;
    /// Takes the same value behind it, and [`TX_WAKE`] goes back to 0.
    pub const TX_WAKE_CLEAR: u32 = 0xF9;
    /// One of the `ROM_` states.
    pub const ROM_STATE: u32 = 0xF8;
    pub const FUNCTION_ENABLE: u32 = 0xFA;
}

const ROM_READY: u8 = 0x38;
const ROM_READY_FOR_MORE: u8 = 0x48;
const ROM_DTOP_RUNS: u8 = 0x41;
const TX_AWAKE: u8 = 0x02;

/// [`INT_ENABLE`]: the master enable, bit n for function n.
const INT_MASTER: u8 = 1;
const INT_BOTH: u8 = INT_MASTER | IoFn::Loader.bit() | IoFn::Wlan.bit();

const ROM_CHUNK: usize = 4096;
/// Ahead of each chunk for the boot ROM.
const ROM_HEADER: usize = 16;
const ROM_BURST: usize = 17 * WIRE_BLOCK;
const _: () = assert!(ROM_HEADER + ROM_CHUNK <= ROM_BURST && rx_wire(ROM_CHUNK) == ROM_BURST);

/// A look for a burst, or at the state of an image, costs at least this much of the time there is for it.
const POLL_MS: u32 = 1;
/// Between two looks at a register that no interrupt tells about: first short, as most change at once.
const LOOKS_US: [u32; 3] = [10, 50, 200];
/// The slowest step was seen to take about 60 ms.
pub(super) const STEP_TIMEOUT_MS: u32 = 1000;
/// From the start of the Bluetooth CPU to the first look at it.
const BLUETOOTH_START_MS: u32 = 90;

/// DTOP commands.
pub(in crate::sdio) mod dtop {
    pub const IMAGE_STATE: u8 = 0x02;
    pub const IMAGE_DESC: u8 = 0x03;
    pub const OPEN: u8 = 0x05;
    pub const CLOSE: u8 = 0x06;
    pub const GET_MAC: u8 = 0x07;
    pub const HELLO: u8 = 0x20;
    pub const APPLY_CONFIG: u8 = 0x21;
    pub const SET_CONFIG: u8 = 0x30;
    pub const DATA: u8 = 0xA0;
    pub const COMMIT_OEM: u8 = 0xA1;
    pub const START_WIFI: u8 = 0xA2;
    pub const START_BLUETOOTH: u8 = 0xA3;
    pub const SHUT_DOWN: u8 = 0xB1;
}

/// The state of an image whose CPU has started.
const IMAGE_RUNS: u32 = 1 << 3;
/// The stamp of every DTOP reply to a command that worked.
pub(in crate::sdio) const STAMP_OK: u32 = 0x5835_CF00;
/// The radio that the PHY image is for.
const RF_ID: u16 = 0x4366;
const RF_REV: u16 = 0x0102;

/// Key and value of each board setting, in the order they are sent.
pub(in crate::sdio) const BOARD_CONFIG: [(u32, &[u8]); 6] = [
    (0x0101, &[0x13, 0x02]),
    (0x0101, &[0x16, 0x00]),
    (0x0101, &[0x19, 0x00]),
    (0x0101, &[0x1A, 0x00]),
    (0x0103, &[0x00, 0x00, 0x01, 0x01]),
    (0x0104, &[0x00]),
];

pub(in crate::sdio) const MM_VERSION_REQ: u16 = 0x0004;
pub(in crate::sdio) const MM_VERSION_CFM: u16 = 0x0005;
pub(super) const MM_TASK: u16 = 0;

/// The one buffer of the loader: for the largest burst out and for everything that comes in. Too
/// large for a kernel stack, so the caller keeps it in a static or on the heap.
pub struct WqScratch<T: ?Sized = [u8; ROM_BURST]>(T);

impl WqScratch {
    pub const fn new() -> Self {
        WqScratch([0; ROM_BURST])
    }
}

impl<const N: usize> WqScratch<[u8; N]> {
    /// One with room for `N` bytes, up to what a single CMD53 moves. The chip hands over everything
    /// that waits at once, so this bounds how far the host may fall behind a busy network.
    pub const fn sized() -> Self {
        const { assert!(N >= ROM_BURST && N <= 511 * WIRE_BLOCK && N % WIRE_BLOCK == 0) };
        WqScratch([0; N])
    }
}

impl Default for WqScratch {
    fn default() -> Self {
        Self::new()
    }
}

/// What the chip says of itself once DTOP runs. The addresses are the owner's own: keep them out of
/// anything that leaves the robot, logs included. `Debug` does not show them.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ChipInfo {
    pub rf_id: u16,
    pub rf_rev: u16,
    pub wlan_mac: [u8; 6],
    pub bt_mac: [u8; 6],
}

impl fmt::Debug for ChipInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const REDACTED: &str = "<redacted>";
        f.debug_struct("ChipInfo")
            .field("rf_id", &format_args!("{:#06x}", self.rf_id))
            .field("rf_rev", &format_args!("{:#06x}", self.rf_rev))
            .field("wlan_mac", &REDACTED)
            .field("bt_mac", &REDACTED)
            .finish()
    }
}

/// More than the 36 bytes of the known release.
const VERSION_BYTES: usize = 64;

/// What [`Operational::boot_wifi`] found out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WifiBootReport {
    pub chip_info: ChipInfo,
    /// Of function 2, as last reported.
    pub fn2_credits: Credits,
    /// The parameters of the version message, or as many as fit.
    pub version_cfm_bytes: [u8; VERSION_BYTES],
    /// Their number in the message.
    pub version_cfm_len: u16,
    /// See [`BootError::odd_stamp`].
    pub odd_stamp: Option<(u8, u32)>,
}

const _: () = assert!(core::mem::size_of::<WifiBootReport>() <= 104 && !core::mem::needs_drop::<WifiBootReport>());

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BootStep {
    /// The images are checked. Nothing has been sent.
    CheckImages,
    EnableFunctions,
    /// The boot ROM takes `dtop`.
    BootRom,
    Handoff,
    Hello,
    GetMac,
    BoardConfig,
    Load(Image),
    BootReady,
    Version,
    ShutDown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BootFault {
    Sdio(SdioError),
    Image(Image, ImageError),
    /// A register of function 0 did not read as it must, in time.
    Register { address: u32, expected: u8, read: u8 },
    /// The chip grants no frame on this function.
    NoCredit(IoFn),
    /// Nothing, or not what was waited for, came on this function in time.
    NoAnswer(IoFn),
    /// More bytes wait than the buffer holds.
    TooLong(IoFn, u32),
    Frame(FrameError),
    /// An image is in the wrong state: running before it was loaded, or not running after its start.
    ImageState(u32),
    /// The PHY image is for another radio.
    WrongRadio { rf_id: u16, rf_rev: u16 },
}

impl From<SdioError> for BootFault {
    fn from(e: SdioError) -> Self {
        BootFault::Sdio(e)
    }
}

impl From<HostError> for BootFault {
    fn from(e: HostError) -> Self {
        BootFault::Sdio(e.into())
    }
}

impl From<FrameError> for BootFault {
    fn from(e: FrameError) -> Self {
        BootFault::Frame(e)
    }
}

/// A failed step. The chip has to lose its power before it can be booted again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BootError {
    pub step: BootStep,
    pub fault: BootFault,
    /// The first DTOP command whose reply had another stamp than every successful one seen so far, and
    /// that stamp. What it means is unknown, so it fails nothing by itself.
    pub odd_stamp: Option<(u8, u32)>,
}

/// The chip's own registers of function 0 that a [`BootTrace`] holds, in this order.
pub const TRACED: [u32; 5] = [reg::FUNCTIONS_ENABLED, reg::TX_WAKE, reg::SETUP_DONE, reg::DOORBELL_STATUS, reg::ROM_STATE];

/// What the chip shows after a failed step, for a log. Nothing in it tells one chip from another.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BootTrace {
    pub cccr: Result<CccrStart, SdioError>,
    /// The registers at [`TRACED`].
    pub registers: Result<[u8; TRACED.len()], SdioError>,
    /// `None` after a fault of the bus: function 0 has no abort, so no CMD53 may follow one.
    pub status: Option<Result<StatusBlock, SdioError>>,
}

impl<H: SdioHost> Operational<'_, H> {
    /// Looks at the chip after `fault`, by reads alone. Goes ahead of [`Operational::shut_down`], which
    /// changes what there is to see.
    pub fn trace(&mut self, fault: &BootFault) -> BootTrace {
        let registers = read_traced(self.host);
        let cccr = cccr::read_start(self.host);
        let status = (!matches!(fault, BootFault::Sdio(_))).then(|| read_status(self.host));
        BootTrace { cccr, registers, status }
    }

    /// Loads `firmware` into a chip that has just been powered, and starts it. The images are checked
    /// before anything is sent. About 400 exchanges, with every wait in [`SdioHost::delay_ms`].
    ///
    /// After an error, [`Operational::shut_down`] stops what runs.
    pub fn boot_wifi(&mut self, firmware: &FirmwareSet<'_>, scratch: &mut WqScratch<[u8]>) -> Result<WifiBootReport, BootError> {
        let mut loader = Loader { chip: self, buf: &mut scratch.0, step: BootStep::CheckImages, odd_stamp: None };
        loader.boot(firmware).map_err(|fault| loader.error(fault))
    }

    /// Tells DTOP to stop its subsystems, if it runs, then masks the card's interrupts and disables both
    /// functions, even if an earlier part failed. The first failure is the one reported.
    pub fn shut_down(&mut self, scratch: &mut WqScratch<[u8]>) -> Result<(), BootError> {
        self.end(scratch, true)
    }

    /// As [`Operational::shut_down`], but DTOP is told nothing and runs on. For a chip that loses its power next.
    pub fn disable(&mut self, scratch: &mut WqScratch<[u8]>) -> Result<(), BootError> {
        self.end(scratch, false)
    }

    fn end(&mut self, scratch: &mut WqScratch<[u8]>, stops_dtop: bool) -> Result<(), BootError> {
        let mut loader = Loader { chip: self, buf: &mut scratch.0, step: BootStep::ShutDown, odd_stamp: None };
        loader.shut_down(stops_dtop).map_err(|fault| loader.error(fault))
    }
}

fn read_traced(host: &mut dyn SdioHost) -> Result<[u8; TRACED.len()], SdioError> {
    let mut registers = [0; TRACED.len()];
    for (register, address) in registers.iter_mut().zip(TRACED) {
        *register = read_byte(host, 0, address)?;
    }
    Ok(registers)
}

fn read_status(host: &mut dyn SdioHost) -> Result<StatusBlock, SdioError> {
    let mut bytes = [0; WIRE_BLOCK];
    let command = Command::extended(Direction::Read, 0, STATUS_ADDRESS, AddressMode::Fixed, Count::Bytes(WIRE_BLOCK as u32))?;
    send_io(host, command, DataPhase::Read { buf: &mut bytes, block_size: WIRE_BLOCK as u16 })?;
    Ok(StatusBlock::parse(&bytes))
}

/// What comes behind the acknowledgement of a message.
pub(super) enum Incoming<'a> {
    /// The ID and the parameters of a confirmation or an indication.
    Message(u16, &'a [u8]),
    Other(Subframe<'a>),
}

impl<'a> Incoming<'a> {
    pub(super) fn split(frame: Subframe<'a>) -> Result<Incoming<'a>, FrameError> {
        if !is_event(&frame, kind::MESSAGE) {
            return Ok(Incoming::Other(frame));
        }
        let (header, param) = RwnxMsgHdr::split(frame.body)?;
        Ok(Incoming::Message(header.id, param))
    }
}

/// The time for a register to change.
struct Looks {
    left_us: u32,
    pauses: core::iter::Copied<core::slice::Iter<'static, u32>>,
}

impl Looks {
    fn new(timeout_ms: u32) -> Self { Looks { left_us: timeout_ms * 1000, pauses: LOOKS_US.iter().copied() } }

    /// Waits for the next look. False once the time is up.
    fn pause(&mut self, host: &mut dyn SdioHost) -> Result<bool, HostError> {
        if self.left_us == 0 { return Ok(false); }
        let [.., longest] = LOOKS_US;
        let us = self.pauses.next().unwrap_or(longest);
        host.delay_us(us)?;
        self.left_us = self.left_us.saturating_sub(us);
        Ok(true)
    }
}

/// Talks to the chip on both functions, through the one buffer.
pub(super) struct Loader<'o, 'c, 's, H: SdioHost> {
    pub(super) chip: &'o mut Operational<'c, H>,
    /// At least [`ROM_BURST`] bytes, in whole blocks.
    pub(super) buf: &'s mut [u8],
    step: BootStep,
    odd_stamp: Option<(u8, u32)>,
}

impl<'o, 'c, 's, H: SdioHost> Loader<'o, 'c, 's, H> {
    /// For messages to firmware that has answered [`BootStep::Version`].
    pub(super) fn booted(chip: &'o mut Operational<'c, H>, scratch: &'s mut WqScratch<[u8]>) -> Self {
        Loader { chip, buf: &mut scratch.0, step: BootStep::Version, odd_stamp: None }
    }

    fn error(&self, fault: BootFault) -> BootError {
        BootError { step: self.step, fault, odd_stamp: self.odd_stamp }
    }

    fn boot(&mut self, firmware: &FirmwareSet<'_>) -> Result<WifiBootReport, BootFault> {
        let CheckedSet { dtop: (header, body), oem, bt, phy, wifi } = firmware.check().map_err(|(image, e)| BootFault::Image(image, e))?;
        self.step = BootStep::EnableFunctions;
        self.enable_functions()?;
        self.step = BootStep::BootRom;
        self.upload_dtop(header.load_addr, body)?;
        self.step = BootStep::Handoff;
        self.hand_off()?;

        self.step = BootStep::Hello;
        self.dtop(dtop::HELLO, &words::<2, 8>([4, 2]))?;
        self.step = BootStep::GetMac;
        let chip_info = self.chip_info()?;
        if (chip_info.rf_id, chip_info.rf_rev) != (RF_ID, RF_REV) {
            return Err(BootFault::WrongRadio { rf_id: chip_info.rf_id, rf_rev: chip_info.rf_rev });
        }

        self.step = BootStep::Load(Image::Oem);
        self.expect_stopped(oem.id)?;
        self.load(&oem)?;
        self.dtop(dtop::COMMIT_OEM, &[])?;
        self.dtop(dtop::CLOSE, &[])?;
        self.step = BootStep::BoardConfig;
        self.configure_board()?;
        self.step = BootStep::Load(Image::Bluetooth);
        self.expect_stopped(bt.id)?;
        self.load(&bt)?;
        self.dtop(dtop::START_BLUETOOTH, &[])?;
        self.wait_running(bt.id)?;
        self.dtop(dtop::CLOSE, &[])?;
        self.step = BootStep::Load(Image::Phy);
        self.load(&phy)?;
        self.dtop(dtop::CLOSE, &[])?;
        self.step = BootStep::Load(Image::Wifi);
        self.expect_stopped(wifi.id)?;
        self.load(&wifi)?;
        self.dtop(dtop::START_WIFI, &[])?;
        self.dtop(dtop::CLOSE, &[])?;

        self.step = BootStep::BootReady;
        self.wait_boot_ready()?;
        self.step = BootStep::Version;
        let mut version_cfm_bytes = [0; VERSION_BYTES];
        let (version_cfm_len, fn2_credits) = self.send_control_request(MM_VERSION_REQ, MM_TASK, &[], MM_VERSION_CFM, &mut version_cfm_bytes, STEP_TIMEOUT_MS)?;
        Ok(WifiBootReport { chip_info, fn2_credits, version_cfm_bytes, version_cfm_len, odd_stamp: self.odd_stamp })
    }

    fn shut_down(&mut self, stops_dtop: bool) -> Result<(), BootFault> {
        let released = self.release_tx();
        let stopped = if stops_dtop && core::mem::take(&mut self.chip.session.dtop_runs) { self.dtop(dtop::SHUT_DOWN, &[]).map(|_| ()) } else { Ok(()) };
        self.chip.session.ready &= !(IoFn::Loader.bit() | IoFn::Wlan.bit());
        let masked = self.write_register(INT_ENABLE, 0);
        let wlan = cccr::disable_function(self.chip.host, IoFn::Wlan.number());
        let loader = cccr::disable_function(self.chip.host, IoFn::Loader.number());
        released?;
        stopped?;
        masked?;
        wlan?;
        Ok(loader?)
    }

    // Function 0.

    fn write_register(&mut self, address: u32, value: u8) -> Result<(), SdioError> {
        write_byte(self.chip.host, 0, address, value)
    }

    /// Reads a register until it is `expected`, for about `timeout_ms`; once if that is 0.
    fn expect_register(&mut self, address: u32, expected: u8, timeout_ms: u32) -> Result<(), BootFault> {
        let mut looks = Looks::new(timeout_ms);
        loop {
            let read = read_byte(self.chip.host, 0, address)?;
            if read == expected {
                return Ok(());
            }
            if !looks.pause(self.chip.host)? {
                return Err(BootFault::Register { address, expected, read });
            }
        }
    }

    fn read_status(&mut self) -> Result<StatusBlock, SdioError> {
        read_status(self.chip.host)
    }

    /// Enables function 1, then 2, each with its interrupt and a block of 256 bytes.
    fn enable_functions(&mut self) -> Result<(), BootFault> {
        let cccr = self.chip.session.info.cccr;
        if !cccr.has_multi_block() {
            return Err(SdioError::NoMultiBlock.into());
        }
        if !cccr.is_card_detect_disabled() {
            return Err(SdioError::CardDetectConnected.into());
        }
        self.chip.session.dtop_runs = false;
        (self.chip.session.control_seq, self.chip.session.data_seq) = (1, 1);
        (self.chip.session.tx_free, self.chip.session.tx_awake) = (0, false);
        let extension = read_byte(self.chip.host, 0, INTERRUPT_EXTENSION)?;
        if extension & cccr::ASYNC_INTERRUPT != 0 { self.write_register(INTERRUPT_EXTENSION, extension | cccr::ASYNC_INTERRUPT_ENABLE)?; }
        let mut interrupts = INT_MASTER;
        for function in [IoFn::Loader, IoFn::Wlan] {
            let (number, session) = (function.number(), &mut *self.chip.session);
            if (session.max_block_size(number)? as usize) < WIRE_BLOCK {
                return Err(SdioError::NoBlockSize(number).into());
            }
            let timeout_ms = session.function(number)?.cis.enable_timeout_ms.unwrap_or(ENABLE_TIMEOUT_MS);
            session.ready &= !function.bit();
            session.block_sizes[number as usize] = 0;
            cccr::enable_function(self.chip.host, number, timeout_ms)?;
            let masked = interrupts;
            interrupts |= function.bit();
            self.write_register(INT_ENABLE, interrupts)?;
            cccr::set_block_size(self.chip.host, number, WIRE_BLOCK as u16)?;
            self.chip.session.block_sizes[number as usize] = WIRE_BLOCK as u16;
            self.chip.session.ready |= function.bit();
            // The chip's own masks count functions from bit 0.
            self.write_register(reg::FUNCTION_ENABLE, function.bit() >> 1)?;
            self.expect_register(reg::FUNCTIONS_ENABLED, interrupts >> 1, 0)?;
            if function == IoFn::Loader {
                // It asks for service once; the read is the service.
                self.write_register(INT_ENABLE, masked)?;
                self.read_status()?;
                self.write_register(INT_ENABLE, interrupts)?;
            }
        }
        self.write_register(reg::POST_ENABLE, 0)?;
        let both = IoFn::Loader.bit() | IoFn::Wlan.bit();
        for (address, expected) in [(IO_ENABLE, both), (IO_READY, both), (INT_ENABLE, INT_BOTH), (INT_PENDING, 0), (reg::FUNCTIONS_ENABLED, both >> 1), (reg::TX_WAKE, 0), (reg::SETUP_DONE, 0x11)] {
            self.expect_register(address, expected, 0)?;
        }
        Ok(())
    }

    // Function 1.

    fn upload_dtop(&mut self, load_addr: u32, body: &[u8]) -> Result<(), BootFault> {
        let port = Port { function: IoFn::Loader.number(), address: 0, mode: AddressMode::Fixed };
        let mut ready = ROM_READY;
        for chunk in body.chunks(ROM_CHUNK) {
            self.expect_register(reg::ROM_STATE, ready, STEP_TIMEOUT_MS)?;
            ready = ROM_READY_FOR_MORE;
            self.buf[..4].copy_from_slice(b"WQFW");
            for (at, word) in [(4, body.len() as u32), (8, load_addr), (12, chunk.len() as u32)] {
                put32(self.buf, at, word);
            }
            let (data, padding) = self.buf[ROM_HEADER..ROM_BURST].split_at_mut(chunk.len());
            data.copy_from_slice(chunk);
            padding.fill(0);
            self.chip.write_extended(port, TransferMode::Blocks, &self.buf[..ROM_BURST])?;
        }
        self.expect_register(reg::ROM_STATE, ROM_DTOP_RUNS, STEP_TIMEOUT_MS)
    }

    fn hand_off(&mut self) -> Result<(), BootFault> {
        self.write_register(reg::DTOP_DOORBELL, 1)?;
        self.expect_register(reg::DOORBELL_STATUS, 1, STEP_TIMEOUT_MS)?;
        self.write_register(reg::DOORBELL_CLEAR, 1)?;
        self.expect_register(reg::HANDOFF, 0, 0)?;
        self.chip.session.dtop_runs = true;
        Ok(())
    }

    /// One command to DTOP and the body of its reply.
    fn dtop(&mut self, command: u8, payload: &[u8]) -> Result<&[u8], BootFault> {
        let frame_len = put_dtop_command(self.buf, command, payload);
        self.send(IoFn::Loader, frame_len)?;
        let (len, _) = self.receive(IoFn::Loader, &mut { STEP_TIMEOUT_MS })?;
        let reply = DtopReply::parse(&self.buf[..len], command)?;
        if reply.stamp != STAMP_OK {
            self.odd_stamp.get_or_insert((command, reply.stamp));
        }
        Ok(reply.body)
    }

    fn chip_info(&mut self) -> Result<ChipInfo, BootFault> {
        let Ok(body) = <&[u8; 32]>::try_from(self.dtop(dtop::GET_MAC, &[])?) else { return Err(FrameError::Length.into()) };
        let mac = |at: usize| [body[at], body[at + 1], body[at + 2], body[at + 3], body[at + 4], body[at + 5]];
        Ok(ChipInfo { rf_id: le16(body, 0), rf_rev: le16(body, 2), wlan_mac: mac(4), bt_mac: mac(10) })
    }

    fn image_state(&mut self, id: u32) -> Result<u32, BootFault> {
        let Ok(state) = <[u8; 4]>::try_from(self.dtop(dtop::IMAGE_STATE, &id.to_le_bytes())?) else { return Err(FrameError::Length.into()) };
        Ok(u32::from_le_bytes(state))
    }

    /// Never loads over a CPU that runs.
    fn expect_stopped(&mut self, id: u32) -> Result<(), BootFault> {
        match self.image_state(id)? {
            0 => Ok(()),
            state => Err(BootFault::ImageState(state)),
        }
    }

    fn wait_running(&mut self, id: u32) -> Result<(), BootFault> {
        self.chip.host.delay_ms(BLUETOOTH_START_MS)?;
        let mut left = STEP_TIMEOUT_MS;
        loop {
            let state = self.image_state(id)?;
            if state & IMAGE_RUNS != 0 {
                return Ok(());
            }
            if left == 0 {
                return Err(BootFault::ImageState(state));
            }
            // The question itself is an exchange with DTOP, so a shorter pause would only keep it busy.
            self.chip.host.delay_ms(POLL_MS)?;
            left = left.saturating_sub(POLL_MS);
        }
    }

    /// Opens a session and sends the image in it. Starting, committing and closing differ by image.
    fn load(&mut self, image: &Loadable<'_>) -> Result<(), BootFault> {
        self.dtop(dtop::OPEN, &[])?;
        self.dtop(dtop::IMAGE_DESC, &words::<5, 20>([image.id, image.load_addr, image.entry_addr, image.body.len() as u32, image.crc32]))?;
        for chunk in image.body.chunks(DATA_BYTES) {
            self.dtop(dtop::DATA, chunk)?;
        }
        Ok(())
    }

    fn configure_board(&mut self) -> Result<(), BootFault> {
        for (key, value) in BOARD_CONFIG {
            let mut setting = [0; 12];
            put32(&mut setting, 0, key);
            put32(&mut setting, 4, value.len() as u32);
            setting[8..8 + value.len()].copy_from_slice(value);
            self.dtop(dtop::SET_CONFIG, &setting[..8 + value.len()])?;
        }
        self.dtop(dtop::APPLY_CONFIG, &[]).map(|_| ())
    }

    // Function 2.

    fn wait_boot_ready(&mut self) -> Result<(), BootFault> {
        let mut left = STEP_TIMEOUT_MS;
        loop {
            let (len, status) = self.receive(IoFn::Wlan, &mut left)?;
            for frame in Subframes::new(&self.buf[..len]) {
                if is_event(&frame?, kind::BOOT_READY) {
                    return if status.credits(IoFn::Wlan).window == 0 { Err(BootFault::NoCredit(IoFn::Wlan)) } else { Ok(()) };
                }
            }
        }
    }

    /// Sends a message that is only acknowledged.
    pub(super) fn send_control_ack_only(&mut self, id: u16, dest_id: u16, param: &[u8], timeout_ms: u32) -> Result<Credits, BootFault> {
        let frame_len = put_control(self.buf, self.chip.session.control_seq, id, dest_id, param);
        self.exchange(id, frame_len, None, timeout_ms, &mut |_| {})
    }

    /// Sends a message and waits for its acknowledgement and for message `confirm_id`. Fills `out` with
    /// the parameters of the latter, and returns their number and the credits left.
    pub(super) fn send_control_request(&mut self, id: u16, dest_id: u16, param: &[u8], confirm_id: u16, out: &mut [u8], timeout_ms: u32) -> Result<(u16, Credits), BootFault> {
        let frame_len = put_control(self.buf, self.chip.session.control_seq, id, dest_id, param);
        let mut param_len = 0;
        let credits = self.exchange(id, frame_len, Some(confirm_id), timeout_ms, &mut |incoming| {
            if let Incoming::Message(id, param) = incoming {
                if id == confirm_id {
                    let kept = param.len().min(out.len());
                    out[..kept].copy_from_slice(&param[..kept]);
                    param_len = param.len() as u16;
                }
            }
        })?;
        Ok((param_len, credits))
    }

    /// [`Loader::send_control_request`] whose confirmation has to fill `out` exactly.
    pub(super) fn request(&mut self, id: u16, dest_id: u16, param: &[u8], confirm_id: u16, out: &mut [u8], timeout_ms: u32) -> Result<Credits, BootFault> {
        let (len, credits) = self.send_control_request(id, dest_id, param, confirm_id, out, timeout_ms)?;
        if len as usize != out.len() {
            return Err(FrameError::Length.into());
        }
        Ok(credits)
    }

    /// Sends message `id`, which is at the start of the buffer, then waits for its acknowledgement and,
    /// if there is one, for the message `confirm`. They may come together or apart, with others between
    /// them. `on_frame` gets everything behind the acknowledgement, the confirmation included. What comes
    /// ahead of it belongs to an earlier message, perhaps one that timed out, and is dropped.
    pub(super) fn exchange(&mut self, id: u16, frame_len: usize, confirm: Option<u16>, timeout_ms: u32, on_frame: &mut dyn FnMut(Incoming<'_>)) -> Result<Credits, BootFault> {
        self.send(IoFn::Wlan, frame_len)?;
        let session = &mut *self.chip.session;
        session.control_seq = session.control_seq.wrapping_add(1);

        let (mut is_taken, mut is_confirmed) = (false, confirm.is_none());
        let mut left = timeout_ms;
        loop {
            let (len, status) = self.receive(IoFn::Wlan, &mut left)?;
            for frame in Subframes::new(&self.buf[..len]) {
                let frame = frame?;
                if is_event(&frame, kind::COMMAND_ACK) {
                    is_taken |= frame.body.len() >= 2 && le16(frame.body, 0) == id;
                } else if !is_taken {
                    continue;
                } else {
                    let incoming = Incoming::split(frame)?;
                    is_confirmed |= matches!(incoming, Incoming::Message(id, _) if confirm == Some(id));
                    on_frame(incoming);
                }
            }
            if is_taken && is_confirmed {
                return Ok(status.credits(IoFn::Wlan));
            }
        }
    }

    /// Waits for the next burst, and gives all of it to `on_frame`.
    pub(super) fn receive_burst(&mut self, left: &mut u32, on_frame: &mut dyn FnMut(Incoming<'_>)) -> Result<(), BootFault> {
        let (len, _) = self.receive(IoFn::Wlan, left)?;
        for frame in Subframes::new(&self.buf[..len]) {
            on_frame(Incoming::split(frame?)?);
        }
        Ok(())
    }

    /// Sends the frame of data at the start of the buffer. The chip is woken for the first one and then kept
    /// awake for more, until [`Loader::release_tx`]; the stock system wakes it for each. The chip is asked for
    /// its room only once what it last said is used up.
    pub(super) fn send_data(&mut self, frame_len: usize) -> Result<(), BootFault> {
        let sent = self.send_awake(frame_len);
        if sent.is_err() {
            // The chip may sleep again and ask for service. The first failure is the one to report.
            let _ = self.release_tx();
        }
        let unmasked = self.unmask();
        sent?;
        Ok(unmasked?)
    }

    fn send_awake(&mut self, frame_len: usize) -> Result<(), BootFault> {
        self.mask(IoFn::Wlan)?;
        if !self.chip.session.tx_awake {
            // From here on it may be awake, whatever it answers.
            self.chip.session.tx_awake = true;
            self.write_register(reg::TX_WAKE_SET, TX_AWAKE)?;
            self.expect_register(reg::TX_WAKE, TX_AWAKE, STEP_TIMEOUT_MS)?;
        }
        if self.chip.session.tx_free == 0 { self.await_credit(IoFn::Wlan)?; }
        self.write_frame(IoFn::Wlan, frame_len)?;
        self.chip.session.data_seq = self.chip.session.data_seq.wrapping_add(1);
        Ok(())
    }

    /// Lets a chip sleep that was kept awake for frames of data. Tried once.
    pub(super) fn release_tx(&mut self) -> Result<(), BootFault> {
        if !core::mem::take(&mut self.chip.session.tx_awake) { return Ok(()); }
        self.mask(IoFn::Wlan)?;
        let released = self.write_register(reg::TX_WAKE_CLEAR, TX_AWAKE).map_err(BootFault::from).and_then(|()| self.expect_register(reg::TX_WAKE, 0, STEP_TIMEOUT_MS));
        let unmasked = self.unmask();
        released?;
        Ok(unmasked?)
    }

    // Both.

    fn mask(&mut self, function: IoFn) -> Result<(), SdioError> {
        self.write_register(INT_ENABLE, INT_BOTH & !function.bit())
    }

    fn unmask(&mut self) -> Result<(), SdioError> {
        self.write_register(INT_ENABLE, INT_BOTH)
    }

    /// Whether the chip takes another frame. To DTOP none is under way then, so any window is a free
    /// credit. To the Wi-Fi firmware some may be. Its credits count messages and data together, while
    /// each has sequence numbers of its own.
    fn has_credit(&self, function: IoFn, credits: Credits) -> bool {
        let session = &*self.chip.session;
        let next = session.control_seq.wrapping_add(session.data_seq).wrapping_sub(1) as u8;
        credits.window != 0 && (function == IoFn::Loader || credits.tx_credit_head != next)
    }

    fn note_credits(&mut self, credits: Credits) {
        let session = &mut *self.chip.session;
        let next = session.control_seq.wrapping_add(session.data_seq).wrapping_sub(1) as u8;
        // More than the window is no room but a number out of step, and the chip is asked again.
        let free = credits.tx_credit_head.wrapping_sub(next);
        session.tx_free = if free <= credits.window { free } else { 0 };
    }

    /// Waits until the chip takes another frame, and leaves the function masked for it.
    fn await_credit(&mut self, function: IoFn) -> Result<(), BootFault> {
        let mut looks = Looks::new(STEP_TIMEOUT_MS);
        self.mask(function)?;
        loop {
            let credits = self.read_status()?.credits(function);
            if function == IoFn::Wlan {
                self.note_credits(credits);
            }
            if self.has_credit(function, credits) {
                return Ok(());
            }
            self.unmask()?;
            if !looks.pause(self.chip.host)? {
                return Err(BootFault::NoCredit(function));
            }
            self.mask(function)?;
        }
    }

    fn write_frame(&mut self, function: IoFn, frame_len: usize) -> Result<(), SdioError> {
        let (mode, wire) = tx_wire(frame_len);
        let port = Port { function: function.number(), address: frame_len as u32, mode: AddressMode::Fixed };
        let written = self.chip.write_extended(port, mode, &self.buf[..wire]);
        if function == IoFn::Wlan {
            // After a failure only the chip knows.
            let free = &mut self.chip.session.tx_free;
            *free = if written.is_ok() { free.saturating_sub(1) } else { 0 };
        }
        written
    }

    /// Sends the message at the start of the buffer. The chip is kept awake for data alone.
    fn send(&mut self, function: IoFn, frame_len: usize) -> Result<(), BootFault> {
        self.release_tx()?;
        self.await_credit(function)?;
        self.write_frame(function, frame_len)?;
        Ok(self.unmask()?)
    }

    /// Waits until the function has something and reads all of it to the start of the buffer. Returns
    /// its length and the status that came behind it. Each look costs `left` at least one, so a chip
    /// that never stops talking ends a wait too, and the wait for the next one ends when the card asks.
    fn receive(&mut self, function: IoFn, left: &mut u32) -> Result<(usize, StatusBlock), BootFault> {
        let mut asks = false;
        loop {
            if *left == 0 {
                return Err(BootFault::NoAnswer(function));
            }
            *left = left.saturating_sub(POLL_MS);
            if let Some(burst) = self.try_receive(function)? {
                return Ok(burst);
            }
            // A card that asks and has nothing here would use up the time at once.
            asks = if asks { self.chip.host.delay_ms(POLL_MS).map(|()| false) } else { self.chip.host.wait_irq(POLL_MS * 1000) }?;
        }
    }

    /// One look of [`Loader::receive`], which waits for nothing.
    pub(super) fn try_receive(&mut self, function: IoFn) -> Result<Option<(usize, StatusBlock)>, BootFault> {
        if cccr::read_int_pending(self.chip.host)? & function.bit() == 0 {
            return Ok(None);
        }
        self.mask(function)?;
        let pending = self.read_status()?.pending(function);
        let len = pending as usize;
        // The status block behind it takes the last block.
        if len == 0 || len > self.buf.len() - WIRE_BLOCK {
            self.unmask()?;
            return if len == 0 { Ok(None) } else { Err(BootFault::TooLong(function, pending)) };
        }
        let port = Port { function: function.number(), address: pending, mode: AddressMode::Fixed };
        self.chip.read_extended(port, TransferMode::Blocks, &mut self.buf[..rx_wire(len)])?;
        self.unmask()?;
        let Some(status) = self.buf[len..].first_chunk() else { return Err(FrameError::Length.into()) };
        let status = StatusBlock::parse(status);
        self.note_credits(status.credits(IoFn::Wlan));
        Ok(Some((len, status)))
    }
}

fn is_event(frame: &Subframe<'_>, kind: u32) -> bool {
    frame.is_control && frame.stream == CONTROL_STREAM && frame.kind == kind
}

/// `N` words as the `B` bytes of a payload, low byte first.
fn words<const N: usize, const B: usize>(words: [u32; N]) -> [u8; B] {
    const { assert!(B == N * 4) };
    let mut bytes = [0; B];
    for (n, word) in words.into_iter().enumerate() {
        put32(&mut bytes, n * 4, word);
    }
    bytes
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::super::sim::{SimSdioCard, WqChip, WqFault, CHIP_INFO, VERSION_CFM};
    use super::super::super::sim::{image, ENTRY, LOAD};
    use super::super::tests::{chip, enumerated};
    use super::super::Wq9201s;
    use super::*;
    use makepad_os_core::crc32::crc32_ieee;
    use std::vec::Vec;

    /// Images of no real firmware, in three bursts and a few messages.
    struct Files {
        dtop: Vec<u8>,
        oem: Vec<u8>,
        bt: Vec<u8>,
        phy: Vec<u8>,
        wifi: Vec<u8>,
    }

    impl Files {
        fn new() -> Files {
            Files {
                dtop: image(0x1101, 2 * 4096 + 0x34),
                oem: (0..=255).collect(),
                bt: image(0x1103, 1260),
                phy: (0..12_288).map(|n| (n >> 5) as u8).collect(),
                wifi: image(0x1102, 2332),
            }
        }

        fn set(&self) -> FirmwareSet<'_> {
            FirmwareSet { dtop: &self.dtop, oem: &self.oem, bt: &self.bt, phy: &self.phy, wifi: &self.wifi }
        }
    }

    fn powered(files: &Files, fault: WqFault) -> Wq9201s<SimSdioCard> {
        let chip = WqChip::new(fault, crc32_ieee(&files.dtop[64..]));
        let mut wifi = enumerated(SimSdioCard { chip: Some(chip), ..SimSdioCard::stock() });
        wifi.host.commands.clear();
        wifi
    }

    pub fn sim(wifi: &Wq9201s<SimSdioCard>) -> &WqChip {
        wifi.host.chip.as_ref().unwrap()
    }

    fn boot(wifi: &mut Wq9201s<SimSdioCard>, files: &Files) -> Result<WifiBootReport, BootError> {
        chip(wifi).boot_wifi(&files.set(), &mut WqScratch::new())
    }

    /// A chip whose Wi-Fi firmware has answered its first message, and then has this fault.
    pub fn booted(fault: WqFault) -> (Wq9201s<SimSdioCard>, WifiBootReport) {
        let files = Files::new();
        let mut wifi = powered(&files, WqFault::None);
        let report = boot(&mut wifi, &files).unwrap();
        wifi.host.chip.as_mut().unwrap().fault = fault;
        (wifi, report)
    }

    fn shut_down(wifi: &mut Wq9201s<SimSdioCard>) -> Result<(), BootError> {
        chip(wifi).shut_down(&mut WqScratch::new())
    }

    /// The arguments of every CMD53 but the reads of the status block.
    fn transfers(wifi: &Wq9201s<SimSdioCard>) -> Vec<u32> {
        wifi.host.commands.iter().filter(|c| c.0 == 53 && c.1 != 0x0120_0100).map(|c| c.1).collect()
    }

    #[test]
    fn the_five_images_boot_the_chip_in_the_recorded_order() {
        let files = Files::new();
        let mut wifi = powered(&files, WqFault::None);
        let report = boot(&mut wifi, &files).unwrap();
        let mac = |at: usize| <[u8; 6]>::try_from(&CHIP_INFO[at..at + 6]).unwrap();
        assert_eq!(report.chip_info, ChipInfo { rf_id: 0x4366, rf_rev: 0x0102, wlan_mac: mac(4), bt_mac: mac(10) });
        assert_eq!(report.fn2_credits, Credits { window: 0x77, tx_done_seq: 1, tx_credit_head: 0x78, active_mask: 3 });
        assert!(report.version_cfm_len == 36 && report.version_cfm_bytes[..36] == VERSION_CFM && report.version_cfm_bytes[36..] == [0; 28]);
        assert_eq!(report.odd_stamp, None);

        let chip = sim(&wifi);
        let mut log = std::vec![(0x20, 8), (0x07, 0), (0x02, 4), (0x05, 0), (0x03, 20), (0xA0, 256), (0xA1, 0), (0x06, 0)];
        log.extend([(0x30, 10), (0x30, 10), (0x30, 10), (0x30, 10), (0x30, 12), (0x30, 9), (0x21, 0)]);
        log.extend([(0x02, 4), (0x05, 0), (0x03, 20), (0xA0, 1000), (0xA0, 260), (0xA3, 0), (0x02, 4), (0x02, 4), (0x02, 4), (0x06, 0)]);
        log.extend([(0x05, 0), (0x03, 20)]);
        log.extend([(0xA0, 1000); 12]);
        log.extend([(0xA0, 288), (0x06, 0)]);
        log.extend([(0x02, 4), (0x05, 0), (0x03, 20), (0xA0, 1000), (0xA0, 1000), (0xA0, 332), (0xA2, 0), (0x06, 0)]);
        assert_eq!(chip.log, log);
        let crc = crc32_ieee;
        let images = [
            ([4, 0, 0, 256, crc(&files.oem)], files.oem.clone()),
            ([3, LOAD, ENTRY, 1260, crc(&files.bt[64..])], files.bt[64..].to_vec()),
            ([5, 0, 0, 12_288, 0], files.phy.clone()),
            ([2, LOAD, ENTRY, 2332, crc(&files.wifi[64..])], files.wifi[64..].to_vec()),
        ];
        assert!(chip.images == images);
        assert_eq!(chip.config[0], [1, 1, 0, 0, 2, 0, 0, 0, 0x13, 0x02]);
        assert_eq!(chip.config[4..], [&[3, 1, 0, 0, 4, 0, 0, 0, 0, 0, 1, 1][..], &[4, 1, 0, 0, 1, 0, 0, 0, 0]]);
        assert_eq!(chip.messages, [(1, MM_VERSION_REQ)]);
        assert_eq!((chip.int_enable(), wifi.session.as_ref().unwrap().control_seq), (0x07, 2), "ready for the next message");

        let all = transfers(&wifi);
        assert_eq!(all[..5], [0x9800_0011, 0x9800_0011, 0x9800_0011, 0x9000_0100 | 32 << 9, 0x1800_0002 | 24 << 9]);
        assert!(all.contains(&(0x9800_0005 | 0x400 << 9)), "1000 bytes of data");
        // Boot ready, the version's request, then the credits, acknowledgement and version in one read.
        assert_eq!(all[all.len() - 3..], [0x2800_0002 | 0x24 << 9, 0xA000_0100 | 40 << 9, 0x2800_0002 | (36 + 36 + 72) << 9]);
        let vendor: Vec<u32> = wifi.host.commands.iter().filter(|&&(i, a)| i == 52 && a >> 31 != 0 && a >> 9 & 0x1FFFF >= 0xC0 && a >> 9 & 0x1FFFF < 0x100).map(|c| c.1).collect();
        assert_eq!(vendor, [0x8001_F401, 0x8001_F402, 0x8001_CE00, 0x8001_E201, 0x8001_E601]);
    }

    #[test]
    fn no_address_gets_into_a_log() {
        let info = ChipInfo { rf_id: RF_ID, rf_rev: RF_REV, wlan_mac: [0xA1, 0xB2, 0xC3, 0xD4, 0xE5, 0xF6], bt_mac: [0xA1, 0xB2, 0xC3, 0xD4, 0xE5, 0xF7] };
        assert_eq!(std::format!("{info:?}"), r#"ChipInfo { rf_id: 0x4366, rf_rev: 0x0102, wlan_mac: "<redacted>", bt_mac: "<redacted>" }"#);
        let report = WifiBootReport { chip_info: info, fn2_credits: Credits::default(), version_cfm_bytes: [0; VERSION_BYTES], version_cfm_len: 0, odd_stamp: None };
        for text in [std::format!("{info:?}"), std::format!("{info:#?}"), std::format!("{info:02x?}"), std::format!("{report:?}"), std::format!("{report:02x?}")] {
            let text = text.to_lowercase();
            for byte in info.wlan_mac.into_iter().chain(info.bt_mac) {
                assert!(!text.contains(&std::format!("{byte:02x}")) && !text.contains(&std::format!("{byte}")), "{byte:02x} in {text}");
            }
        }
    }

    #[test]
    fn a_failed_step_is_traced_by_reads_alone() {
        let files = Files::new();
        let mut wifi = powered(&files, WqFault::RomStalls);
        let error = boot(&mut wifi, &files).unwrap_err();
        wifi.host.commands.clear();
        let trace = chip(&mut wifi).trace(&error.fault);
        assert_eq!(trace.registers, Ok([0x03, 0, 0x11, 0, 0]));
        let cccr = trace.cccr.unwrap();
        assert_eq!((cccr[IO_ENABLE as usize], cccr[IO_READY as usize], cccr[INT_ENABLE as usize]), (0x06, 0x06, 0x07));
        assert_eq!(trace.status.unwrap().unwrap().credits(IoFn::Loader), Credits::default());
        assert!(wifi.host.commands.iter().all(|c| c.1 >> 31 == 0), "nothing is written");
        assert_eq!(wifi.host.commands.iter().filter(|c| c.0 == 53).count(), 1);
        // After a fault of the bus no CMD53 follows.
        wifi.host.commands.clear();
        let fault = BootFault::Sdio(SdioError::Command { index: 53, error: HostError::Crc });
        assert_eq!(chip(&mut wifi).trace(&fault).status, None);
        assert!(wifi.host.commands.iter().all(|c| c.0 == 52));
    }

    #[test]
    fn the_chip_is_shut_down_before_its_functions_are_disabled() {
        let files = Files::new();
        let mut wifi = powered(&files, WqFault::None);
        boot(&mut wifi, &files).unwrap();
        assert_eq!(shut_down(&mut wifi), Ok(()));
        assert_eq!((sim(&wifi).log.last(), sim(&wifi).int_enable(), wifi.host.f0[0x02]), (Some(&(0xB1, 0)), 0, 0));
        // DTOP is asked only once.
        let count = sim(&wifi).log.len();
        assert_eq!((shut_down(&mut wifi), sim(&wifi).log.len()), (Ok(()), count));

        // A chip that loses its power next is only made quiet.
        let mut wifi = powered(&files, WqFault::None);
        boot(&mut wifi, &files).unwrap();
        let sent = transfers(&wifi).len();
        assert_eq!(chip(&mut wifi).disable(&mut WqScratch::new()), Ok(()));
        assert_eq!((transfers(&wifi).len(), sim(&wifi).int_enable(), wifi.host.f0[0x02]), (sent, 0, 0));

        // Without an answer the functions still go off.
        let mut wifi = powered(&files, WqFault::Silent(0xB1));
        boot(&mut wifi, &files).unwrap();
        assert_eq!(shut_down(&mut wifi).unwrap_err(), BootError { step: BootStep::ShutDown, fault: BootFault::NoAnswer(IoFn::Loader), odd_stamp: None });
        assert_eq!((sim(&wifi).int_enable(), wifi.host.f0[0x02]), (0, 0));
    }

    #[test]
    fn answers_may_come_one_by_one() {
        let files = Files::new();
        let mut wifi = powered(&files, WqFault::None);
        wifi.host.chip.as_mut().unwrap().answers_apart = true;
        assert_eq!(boot(&mut wifi, &files).unwrap().version_cfm_len, 36);
        // An unknown stamp is told and fails nothing.
        let mut wifi = powered(&files, WqFault::Stamp(0x21));
        assert_eq!(boot(&mut wifi, &files).unwrap().odd_stamp, Some((0x21, 7)));
    }

    #[test]
    fn every_failure_names_its_step_and_ends_in_time() {
        use {BootFault::*, BootStep::*, IoFn::*};
        let register = |address, expected, read| Register { address, expected, read };
        let files = Files::new();
        for (fault, step, expected) in [
            (WqFault::SetupUnfinished, EnableFunctions, register(0xEC, 0x11, 0)),
            (WqFault::RomNeverReady, BootRom, register(0xF8, 0x38, 0)),
            (WqFault::RomStalls, BootRom, register(0xF8, 0x48, 0)),
            (WqFault::RomBadByte, BootRom, register(0xF8, 0x41, 0)),
            (WqFault::DoorbellDead, Handoff, register(0xF5, 1, 0)),
            (WqFault::LoaderWithoutCredit, Hello, NoCredit(Loader)),
            (WqFault::Silent(0x20), Hello, NoAnswer(Loader)),
            (WqFault::Echo(0x20), Hello, Frame(FrameError::Command(0x21))),
            (WqFault::Endless(0x07), GetMac, TooLong(Loader, 5024)),
            (WqFault::OtherRadio, GetMac, WrongRadio { rf_id: 0x0101, rf_rev: 0x0101 }),
            (WqFault::Silent(0xA1), Load(super::Image::Oem), NoAnswer(Loader)),
            (WqFault::Silent(0x30), BoardConfig, NoAnswer(Loader)),
            (WqFault::BluetoothDead, Load(super::Image::Bluetooth), ImageState(0)),
            (WqFault::WifiAlreadyRuns, Load(super::Image::Wifi), ImageState(8)),
            (WqFault::Silent(0xA2), Load(super::Image::Wifi), NoAnswer(Loader)),
            (WqFault::WifiDead, BootReady, NoAnswer(Wlan)),
            (WqFault::WlanWithoutCredit, BootReady, NoCredit(Wlan)),
            (WqFault::CutSubframe, BootReady, Frame(FrameError::Length)),
            (WqFault::Babble, BootReady, NoAnswer(Wlan)),
            (WqFault::Unacked(4), Version, NoAnswer(Wlan)),
            (WqFault::Unconfirmed(4), Version, NoAnswer(Wlan)),
        ] {
            let mut wifi = powered(&files, fault);
            let before = wifi.host.now_ms;
            assert_eq!(boot(&mut wifi, &files), Err(BootError { step, fault: expected, odd_stamp: None }), "{fault:?}");
            assert!(wifi.host.now_ms - before < 3000, "{fault:?}");
            // DTOP is told to stop only where it runs.
            let runs = !matches!(step, EnableFunctions | BootRom | Handoff);
            let _ = shut_down(&mut wifi);
            assert_eq!(sim(&wifi).log.last() == Some(&(0xB1, 0)), runs && fault != WqFault::LoaderWithoutCredit, "{fault:?}");
            assert_eq!((sim(&wifi).int_enable(), wifi.host.f0[0x02], wifi.host.reg_on), (0, 0, true), "{fault:?}");
        }
    }

    #[test]
    fn a_bad_image_sends_nothing() {
        let mut files = Files::new();
        files.wifi[100] ^= 1;
        let mut wifi = powered(&files, WqFault::None);
        let e = boot(&mut wifi, &files).unwrap_err();
        assert!(e.step == BootStep::CheckImages && matches!(e.fault, BootFault::Image(Image::Wifi, ImageError::Crc { .. })), "{e:?}");
        assert!(wifi.host.commands.is_empty());
    }

    #[test]
    fn a_bus_error_ends_the_boot() {
        let files = Files::new();
        let mut wifi = powered(&files, WqFault::None);
        wifi.host.r5_error = 0x08;
        let refused = BootFault::Sdio(SdioError::Refused { index: 53, flags: 0x08 });
        assert_eq!(boot(&mut wifi, &files).unwrap_err(), BootError { step: BootStep::EnableFunctions, fault: refused, odd_stamp: None });
        assert_eq!(wifi.host.commands.last(), Some(&(53, 0x0120_0100)), "the last command");

        let mut wifi = powered(&files, WqFault::None);
        wifi.host.f0[0x08] &= !0b10;
        wifi.session.as_mut().unwrap().info.cccr.capability &= !0b10;
        assert_eq!(boot(&mut wifi, &files).unwrap_err().fault, BootFault::Sdio(SdioError::NoMultiBlock));
        assert!(wifi.host.commands.is_empty());
    }
}
