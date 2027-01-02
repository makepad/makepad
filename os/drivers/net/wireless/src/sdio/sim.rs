//! A simulated 1.8 V SDIO card and its host controller, for the tests.
//!
//! It keeps the card's side of the protocol: a command in the wrong state gets no answer, and a
//! CMD53 whose conditions the card's own registers do not meet is refused. What a real board
//! would suffer for (a command before the power-on delay, an early or 3.3 V switch) panics.
//!
//! [`WqChip`] adds the WQ9201S behind the card: its registers, boot ROM, DTOP and Wi-Fi firmware. It
//! panics on any frame that differs from `os/docs/hw/rk3566/wq9201s-sdio-protocol.md`, whose numbers it
//! repeats rather than shares with the driver.
#![forbid(unsafe_code)]

use super::cccr::*;
use super::cis::CIS_END;
use super::cmd::{Command, MAX_ADDRESS, MAX_FUNCTION, R5};
use super::wq9201s::{RadioQuiesced, DEFAULT_SPEED_HZ, IDENTIFY_HZ, IDENTITY, MIN_CLOCK_HZ, POWER_ON_DELAY_MS, VENDOR_WUQI_COMMUNITY};
use super::{BusWidth, DataPhase, HostError, SdioHost};
use makepad_os_core::crc32::crc32_ieee;
use std::boxed::Box;
use std::collections::VecDeque;
use std::vec;
use std::vec::Vec;

pub const WINDOW: u32 = 0x00FF_8000;
pub const RCA: u16 = 0x0001;
/// Where the CIS of each function has its extension tuple.
pub const FUNCTION_CIS: [u32; MAX_FUNCTION as usize] = [0x1100, 0x1200, 0x1300, 0x1400, 0x1500, 0x1600, 0x1700];
/// The state field of a card status, all ones: no error.
const CURRENT_STATE: u32 = 0xF << 9;
/// CMD52 that sets I/O reset.
const IO_RESET_ARG: u32 = 0x8000_0C08;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CardState {
    Off,
    Idle,
    /// Ready reported to CMD5.
    Ready,
    Standby,
    Selected,
}

/// How the card takes an I/O reset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IoReset {
    Succeeds,
    Silent,
    /// Answers with these R5 flags and keeps its state.
    Refused(u16),
}

pub struct SimSdioCard {
    // What the card does.
    pub functions: u8,
    pub window: u32,
    pub rca: u16,
    /// `S18A` of the ready R4.
    pub accepts_1v8_switch: bool,
    /// Bits inverted in the ready R4 on the bus.
    pub r4_flip: u32,
    /// CMD5 answers "not ready" this many times.
    pub busy_polls: u32,
    /// Reads of I/O ready before an enabled function shows up in it.
    pub ready_polls: u32,
    pub io_reset: IoReset,
    /// Bits of CCCR 0x07 that writes do not change.
    pub bus_interface_stuck: u8,
    /// Every command with this index fails.
    pub fail_command: Option<(u8, HostError)>,
    pub fail_switch: bool,
    /// The card clock does not stop.
    pub fail_clock_stop: bool,
    /// No delay can be kept.
    pub fail_delay: bool,
    /// Error bits added to the R1 or R6 of the command with this index.
    pub status_error: Option<(u8, u32)>,
    /// The fastest clock the host can make.
    pub max_clock_hz: u32,
    /// Flags added to the R5 of every CMD53.
    pub r5_error: u8,
    pub bt_quiesced: bool,
    /// Bluetooth becomes active after this many checks.
    pub bt_wakes_after: Option<u32>,

    // What it holds.
    /// What is behind the card's functions. Without it they are plain memory.
    pub chip: Option<WqChip>,
    /// Function 0, up to the end of the CIS area.
    pub f0: Vec<u8>,
    /// The registers of every other function.
    pub io: Vec<u8>,
    pub state: CardState,

    // What the host did.
    pub commands: Vec<(u8, u32)>,
    pub reg_on: bool,
    /// Every level driven on `WIFI_REG_ON`.
    pub reg_edges: Vec<bool>,
    pub clock_hz: u32,
    pub width: BusWidth,
    pub switched: bool,
    pub now_ms: u32,
    /// What is left of a millisecond.
    pub now_us: u32,
    pub powered_at_ms: u32,
    pub clock_since_ms: u32,
}

impl SimSdioCard {
    /// Two functions, multi-block support and a device ID of no real chip.
    pub fn new() -> Self {
        let mut card = SimSdioCard {
            functions: 2,
            window: WINDOW,
            rca: RCA,
            accepts_1v8_switch: false,
            r4_flip: 0,
            busy_polls: 0,
            ready_polls: 0,
            io_reset: IoReset::Succeeds,
            bus_interface_stuck: 0,
            fail_command: None,
            fail_switch: false,
            fail_clock_stop: false,
            fail_delay: false,
            status_error: None,
            max_clock_hz: IDENTIFY_HZ,
            r5_error: 0,
            bt_quiesced: true,
            bt_wakes_after: None,
            chip: None,
            f0: vec![0; CIS_END as usize + 1],
            io: vec![0; MAX_ADDRESS as usize + 1],
            state: CardState::Idle,
            commands: Vec::new(),
            reg_on: false,
            reg_edges: Vec::new(),
            clock_hz: 0,
            width: BusWidth::One,
            switched: false,
            now_ms: 0,
            now_us: 0,
            powered_at_ms: 0,
            clock_since_ms: 0,
        };
        card.f0[REVISION as usize] = 0x43;
        card.f0[SD_REVISION as usize] = 0x03;
        card.f0[CAPABILITY as usize] = 0x02;
        card.set_pointer(CIS_POINTER, 0x1000);
        let [low, high] = VENDOR_WUQI_COMMUNITY.to_le_bytes();
        card.f0[0x1000..0x1011].copy_from_slice(&[0x20, 4, low, high, 0x5A, 0x5A, 0x21, 2, 0x0C, 0, 0x22, 4, 0, 0x00, 0x02, 0x32, 0xFF]);
        for (i, (cis, block)) in FUNCTION_CIS.into_iter().zip([512u16, 256, 256, 256, 256, 256, 256]).enumerate() {
            let fbr = (i as u32 + 1) * 0x100;
            card.set_pointer(fbr + CIS_POINTER, cis);
            let tuple = &mut card.f0[cis as usize..];
            tuple[..3].copy_from_slice(&[0x22, 42, 1]);
            tuple[2 + 12..2 + 14].copy_from_slice(&block.to_le_bytes());
            tuple[2 + 28] = 10; // 100 ms
            tuple[2 + 42] = 0xFF;
        }
        card
    }

    /// The seven functions of the WQ9201S, each with its ID tuple ahead of the others.
    pub fn stock() -> Self {
        let mut card = SimSdioCard { functions: MAX_FUNCTION, ..Self::new() };
        card.f0[INTERRUPT_EXTENSION as usize] = ASYNC_INTERRUPT;
        for (fbr, (cis, id)) in (0x100u32..).step_by(0x100).zip(FUNCTION_CIS.into_iter().zip(IDENTITY)) {
            card.f0[fbr as usize] = id.class;
            let ([v0, v1], [d0, d1]) = (id.vendor.to_le_bytes(), id.device.to_le_bytes());
            let start = cis - 6;
            card.f0[start as usize..cis as usize].copy_from_slice(&[0x20, 4, v0, v1, d0, d1]);
            card.set_pointer(fbr + CIS_POINTER, start);
        }
        card
    }

    pub fn set_pointer(&mut self, register: u32, pointer: u32) {
        self.f0[register as usize..][..3].copy_from_slice(&pointer.to_le_bytes()[..3]);
    }

    /// The R4 the card gives once it is ready, before `r4_flip`.
    pub fn ready_r4(&self) -> u32 {
        1 << 31 | (self.functions as u32) << 28 | (self.accepts_1v8_switch as u32) << 24 | self.window
    }

    fn has_multi_block(&self) -> bool {
        self.f0[CAPABILITY as usize] & 2 != 0
    }

    fn u16_at(&self, address: u32) -> u16 {
        u16::from_le_bytes([self.f0[address as usize], self.f0[address as usize + 1]])
    }

    fn reset_io(&mut self) -> Result<u32, HostError> {
        match self.io_reset {
            IoReset::Succeeds => {
                for register in [IO_ENABLE, IO_READY, BUS_INTERFACE] {
                    self.f0[register as usize] = 0;
                }
                self.state = CardState::Idle;
                Ok(IO_RESET as u32)
            }
            IoReset::Silent => Err(HostError::Timeout),
            IoReset::Refused(flags) => Ok(flags as u32),
        }
    }

    fn direct(&mut self, arg: u32) -> u32 {
        let (function, address, value) = (arg >> 28 & 7, arg >> 9 & MAX_ADDRESS, arg as u8);
        if function > self.functions as u32 {
            return R5::FUNCTION_NUMBER as u32;
        }
        if let Some(chip) = self.chip.as_mut().filter(|_| function == 0) {
            if let Some(read) = chip.register(address, (arg >> 31 != 0).then_some(value)) {
                return read as u32;
            }
        }
        let has_multi_block = self.has_multi_block();
        let memory = if function == 0 { &mut self.f0 } else { &mut self.io };
        let Some(byte) = memory.get_mut(address as usize) else { return R5::OUT_OF_RANGE as u32 };
        if arg >> 31 == 0 {
            if (function, address) == (0, IO_READY) {
                if self.ready_polls > 0 {
                    self.ready_polls -= 1;
                } else {
                    self.f0[IO_READY as usize] = self.f0[IO_ENABLE as usize];
                }
                return self.f0[IO_READY as usize] as u32;
            }
            return *byte as u32;
        }
        // Without multi-block support the block sizes are read-only zeros.
        let block_size = has_multi_block && (1..=MAX_FUNCTION as u32).any(|f| address & !1 == f * 0x100 + BLOCK_SIZE);
        match (function, address) {
            (0, BUS_INTERFACE) => *byte = *byte & self.bus_interface_stuck | value & !self.bus_interface_stuck,
            (0, IO_ENABLE) => *byte = value,
            (0, INTERRUPT_EXTENSION) => *byte = *byte & !ASYNC_INTERRUPT_ENABLE | value & ASYNC_INTERRUPT_ENABLE,
            (0, _) if !block_size => {}
            _ => *byte = value,
        }
        if arg >> 27 & 1 != 0 { *byte as u32 } else { value as u32 }
    }

    fn extended(&mut self, arg: u32, data: DataPhase<'_>) -> u32 {
        let (function, address) = (arg >> 28 & 7, (arg >> 9 & MAX_ADDRESS) as usize);
        let (is_block, increments, count) = (arg >> 27 & 1 != 0, arg >> 26 & 1 != 0, (arg & 0x1FF) as usize);
        let bus = self.f0[BUS_INTERFACE as usize];
        let card_width = if bus & WIDTH_MASK == WIDTH_FOUR { BusWidth::Four } else { BusWidth::One };
        assert_eq!(self.width, card_width, "host and card disagree on the bus width");
        // Of function 0 only reads are simulated: nothing writes it with a CMD53.
        if function > self.functions as u32 || function == 0 && arg >> 31 != 0 {
            return R5::FUNCTION_NUMBER as u32;
        }
        let fbr_block = self.u16_at(function * 0x100 + BLOCK_SIZE);
        let largest = match function {
            0 => 512,
            n => self.u16_at(FUNCTION_CIS[n as usize - 1] + 2 + 12) as usize,
        };
        let is_allowed = (function == 0 || self.f0[IO_READY as usize] >> function & 1 != 0)
            && bus & CD_DISABLE != 0
            && if is_block { self.has_multi_block() && count != 0 } else { (if count == 0 { 512 } else { count }) <= largest };
        if !is_allowed {
            return R5::ERROR as u32;
        }
        let (block_size, len) = match &data {
            DataPhase::None => panic!("CMD53 without data"),
            DataPhase::Read { buf, block_size } => (*block_size, buf.len()),
            DataPhase::Write { buf, block_size } => (*block_size, buf.len()),
        };
        let expected = match (is_block, count) {
            (true, n) => (fbr_block, n * fbr_block as usize),
            (false, 0) => (512, 512),
            (false, n) => (n as u16, n),
        };
        assert_eq!((block_size, len), expected, "the data phase does not match the argument");
        if let Some(chip) = &mut self.chip {
            assert!(!increments, "the chip's ports are FIFOs");
            chip.transfer(function, address, data);
            return (self.r5_error as u32) << 8;
        }
        let at = |i: usize| if increments { address + i } else { address };
        match data {
            DataPhase::Read { buf, .. } => {
                let memory = if function == 0 { &self.f0 } else { &self.io };
                buf.iter_mut().enumerate().for_each(|(i, b)| *b = memory[at(i)]);
            }
            DataPhase::Write { buf, .. } => buf.iter().enumerate().for_each(|(i, b)| self.io[at(i)] = *b),
            DataPhase::None => {}
        }
        (self.r5_error as u32) << 8
    }
}

impl SdioHost for SimSdioCard {
    fn send_cmd(&mut self, command: Command, data: DataPhase<'_>) -> Result<u32, HostError> {
        let (index, arg) = (command.index(), command.arg());
        assert!(self.reg_on, "CMD{index} without power");
        assert!(self.now_ms - self.powered_at_ms >= POWER_ON_DELAY_MS, "CMD{index} before the power-on delay");
        let clocks = (self.now_ms - self.clock_since_ms) as u64 * self.clock_hz as u64 / 1000;
        assert!(clocks >= 74, "CMD{index} after {clocks} clocks");
        let fastest = if self.state == CardState::Selected { DEFAULT_SPEED_HZ } else { IDENTIFY_HZ };
        assert!((MIN_CLOCK_HZ..=fastest).contains(&self.clock_hz), "CMD{index} at {} Hz", self.clock_hz);
        self.commands.push((index, arg));
        if let Some((_, error)) = self.fail_command.filter(|f| f.0 == index) {
            return Err(error);
        }
        let status = self.status_error.filter(|s| s.0 == index).map_or(CURRENT_STATE, |s| CURRENT_STATE | s.1);
        match (index, self.state) {
            // An I/O card keeps its state: only an I/O reset or its supply changes it.
            (0, _) => Ok(0),
            (52, CardState::Idle | CardState::Ready | CardState::Standby | CardState::Selected) if arg == IO_RESET_ARG => self.reset_io(),
            (5, CardState::Idle) if arg == 0 => Ok(self.ready_r4() & !(1 << 31 | 1 << 24)),
            (5, CardState::Idle) => {
                assert_eq!(arg, 1 << 24 | self.window, "CMD5 asks for 1.8 V and an offered window");
                if self.busy_polls > 0 {
                    self.busy_polls -= 1;
                    return Ok(self.ready_r4() & !(1 << 31 | 1 << 24));
                }
                self.state = CardState::Ready;
                Ok(self.ready_r4() ^ self.r4_flip)
            }
            (11, CardState::Ready) if self.accepts_1v8_switch => Ok(status),
            (3, CardState::Ready) => {
                assert_eq!(self.switched, self.accepts_1v8_switch, "CMD3 before the accepted switch");
                self.state = CardState::Standby;
                Ok((self.rca as u32) << 16 | status)
            }
            (7, CardState::Standby) if arg >> 16 == self.rca as u32 => {
                self.state = CardState::Selected;
                Ok(status)
            }
            (52, CardState::Selected) => Ok(self.direct(arg)),
            (53, CardState::Selected) => Ok(self.extended(arg, data)),
            _ => Err(HostError::Timeout),
        }
    }

    fn set_bus_width(&mut self, width: BusWidth) -> Result<(), HostError> {
        self.width = width;
        Ok(())
    }

    fn set_clock_hz(&mut self, hz: u32) -> Result<(), HostError> {
        if hz == 0 && self.fail_clock_stop {
            return Err(HostError::Controller);
        }
        // A clock that only changes its rate has already given the first clocks.
        if self.clock_hz == 0 {
            self.clock_since_ms = self.now_ms;
        }
        self.clock_hz = hz.min(self.max_clock_hz);
        Ok(())
    }

    fn switch_signal_1v8(&mut self) -> Result<(), HostError> {
        assert_eq!(self.commands.last(), Some(&(11, 0)), "a switch without CMD11");
        if self.fail_switch {
            return Err(HostError::VoltageSwitch);
        }
        self.switched = true;
        Ok(())
    }

    fn delay_us(&mut self, us: u32) -> Result<(), HostError> {
        if self.fail_delay {
            return Err(HostError::Controller);
        }
        self.now_us += us;
        self.now_ms += self.now_us / 1000;
        self.now_us %= 1000;
        Ok(())
    }

    /// A look at the pending interrupts stands for a millisecond, so each one after the first takes one more.
    fn wait_irq(&mut self, us: u32) -> Result<bool, HostError> {
        let mut left = us;
        while left != 0 {
            self.delay_us(left.min(1000))?;
            left -= left.min(1000);
            let Some(chip) = &mut self.chip else { continue };
            if chip.asks() { return Ok(true); }
            if left != 0 { chip.pending(); }
        }
        Ok(false)
    }

    fn radio_on(&mut self) -> Result<(), HostError> {
        self.reg_edges.push(true);
        if !self.reg_on {
            self.powered_at_ms = self.now_ms;
        }
        (self.reg_on, self.state) = (true, CardState::Idle);
        Ok(())
    }

    fn radio_off(&mut self, _: RadioQuiesced) -> Result<(), HostError> {
        assert!(self.bt_quiesced && self.clock_hz == 0, "the shared supply cut under a live radio");
        self.reg_edges.push(false);
        (self.reg_on, self.state) = (false, CardState::Off);
        Ok(())
    }

    fn bt_is_quiesced(&mut self) -> bool {
        match &mut self.bt_wakes_after {
            Some(0) => self.bt_quiesced = false,
            Some(n) => *n -= 1,
            None => {}
        }
        self.bt_quiesced
    }
}

/// What goes wrong in [`WqChip`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WqFault {
    None,
    /// Register 0xec reads 0.
    SetupUnfinished,
    RomNeverReady,
    /// The boot ROM takes one burst and no more.
    RomStalls,
    /// The bytes for the boot ROM change on their way.
    RomBadByte,
    DoorbellDead,
    LoaderWithoutCredit,
    /// No reply to this DTOP command.
    Silent(u8),
    /// The reply to this DTOP command names another.
    Echo(u8),
    /// The reply to this DTOP command has another stamp.
    Stamp(u8),
    /// The reply to this DTOP command is longer than any buffer.
    Endless(u8),
    OtherRadio,
    WifiAlreadyRuns,
    BluetoothDead,
    WifiDead,
    WlanWithoutCredit,
    /// The boot message is cut short.
    CutSubframe,
    /// The Wi-Fi firmware sends events for ever, and never that it has booted.
    Babble,
    /// The Wi-Fi firmware confirms this message and never acknowledges it.
    Unacked(u16),
    /// It acknowledges this message and never confirms it.
    Unconfirmed(u16),
    /// The confirmation of this message has one byte too many.
    LongConfirm(u16),
    /// The confirmation of this message says that it failed.
    Refuses(u16),
    /// It has no room for a frame.
    NoTxRoom,
    /// The credits of function 2 stand still, as if it took no more frames.
    WlanStalls,
    /// It does not wake up for a frame of data.
    NeverAwake,
    /// It does not go back to sleep after one.
    NeverAsleep,
}

/// An access point that scans hear by themselves.
pub struct SimAp {
    /// The channel it is heard on, in MHz.
    pub freq: u16,
    /// Heard only by a scan that asks for this name.
    pub hidden: Option<Vec<u8>>,
    /// Its result, as [`beacon_at`] makes one.
    pub result: Vec<u8>,
}

/// What the host did, as a [`Peer`] hears of it.
pub enum Heard<'a> {
    /// It sent this Ethernet frame.
    Ethernet(&'a [u8]),
    /// It gave the firmware the message with this ID, which has its answer.
    Message(u16),
}

/// Answers the host with bursts of subframes.
pub type Peer = Box<dyn FnMut(Heard<'_>) -> Vec<Vec<u8>>>;

pub struct WqChip {
    pub fault: WqFault,
    /// Of the image that the boot ROM starts.
    pub dtop_crc: u32,
    /// The answers of the Wi-Fi firmware come one by one.
    pub answers_apart: bool,

    int_enable: u8,
    functions: u8,
    rom_state: u8,
    /// Reads of the ROM state until it shows.
    rom_busy: u8,
    rom_body: Vec<u8>,
    doorbell: u8,
    dtop_runs: bool,
    /// By function, from 1.
    wr: [u32; 2],
    rd: [u32; 2],
    window: [u8; 2],
    done: [u8; 2],
    /// Each with the looks at the pending interrupts that find nothing before it.
    queued: [VecDeque<(u32, Vec<u8>)>; 2],
    ready: [Option<Vec<u8>>; 2],
    /// The next look at the pending interrupts finds nothing yet.
    is_late: bool,
    session: Option<([u32; 5], Vec<u8>)>,
    bluetooth_polls: Option<u32>,
    wifi_starts: bool,
    radio_runs: bool,
    has_interface: bool,
    has_security: bool,
    /// Register 0xea.
    awake: u8,

    /// Command and payload length of everything DTOP got.
    pub log: Vec<(u8, usize)>,
    pub config: Vec<Vec<u8>>,
    /// Description and bytes of every image loaded by DTOP.
    pub images: Vec<([u32; 5], Vec<u8>)>,
    /// Sequence number and ID of every message to the Wi-Fi firmware.
    pub messages: Vec<(u16, u16)>,
    /// The parameters of the last one.
    pub last_param: Vec<u8>,
    /// The subframes that a scan brings between its acknowledgement and its end.
    pub air: Vec<Vec<u8>>,
    /// The bursts that follow the confirmation of a connection, 100 looks apart.
    pub joining: Vec<Vec<u8>>,
    /// The same for the connections after it, one entry for each.
    pub joins: VecDeque<Vec<Vec<u8>>>,
    pub aps: Vec<SimAp>,
    /// Everything behind the access point.
    pub peer: Option<Peer>,
    /// The channels of every scan, in MHz.
    pub scans: Vec<Vec<u16>>,
    /// Sequence number and contents of every Ethernet frame sent.
    pub sent: Vec<(u16, Vec<u8>)>,
}

/// The reply to GET_MAC: no address of a real device.
pub const CHIP_INFO: [u8; 32] = [0x66, 0x43, 0x02, 0x01, 2, 0, 0, 0, 0, 1, 2, 0, 0, 0, 0, 2, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9];

/// The version of the known release.
pub const VERSION_CFM: [u8; 36] = [
    0x00, 0x02, 0x08, 0x06, 0xFB, 0xFF, 0x12, 0x00, 0x47, 0x40, 0x01, 0x00, 0x00, 0x00, 0x00, 0x02, 0, 0, 0, 0, 0xFF, 0xFF, 0x3B, 0xD0, 12, 0, 4, 0x43, 0x4E, 1, 0, 0xFF, 3, 0, 0, 0,
];

/// Where the images of [`image`] go, and where they start.
pub const LOAD: u32 = 0x1000_0000;
pub const ENTRY: u32 = 0x1000_0080;

/// An executable image around bytes of no real firmware.
pub fn image(img_type: u32, body_len: usize) -> Vec<u8> {
    let body: Vec<u8> = (0..body_len).map(|n| (n * 31 >> 3) as u8 ^ img_type as u8).collect();
    let mut file: Vec<u8> = [0xA4E4_9A17, img_type, LOAD, ENTRY, 0x0420_305E, body_len as u32, crc32_ieee(&body)].iter().flat_map(|word| word.to_le_bytes()).collect();
    file.resize(64, 0);
    file.extend(body);
    file
}

fn half(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

fn word(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}

fn subframe(seq: u16, kind: u32, body: &[u8]) -> Vec<u8> {
    stream_subframe(0x2033, 6, seq, kind, body)
}

fn stream_subframe(class: u32, stream: u32, seq: u16, kind: u32, body: &[u8]) -> Vec<u8> {
    let len = (24 + body.len()).div_ceil(4) * 4 + 4;
    let mut frame = Vec::new();
    for w in [(len as u32) << 12 | class, (seq as u32) << 16 | stream, kind, 0, 0, body.len() as u32] {
        frame.extend(w.to_le_bytes());
    }
    frame.extend(body);
    frame.resize(len, 0xEE);
    frame
}

/// A message from the firmware. Its two task fields hold whatever was there before.
pub fn message(id: u16, param: &[u8]) -> Vec<u8> {
    let mut body = id.to_le_bytes().to_vec();
    body.extend([0xEE; 4]);
    body.extend((param.len() as u16).to_le_bytes());
    body.extend(param);
    subframe(3, 6, &body)
}

/// The access point `n`, heard at `rssi` dBm on channel 6, with these elements in its beacon.
pub fn beacon(n: u8, rssi: i8, elements: &[u8]) -> Vec<u8> {
    beacon_at(n, rssi, 2437, elements)
}

/// The same on the channel at `freq` MHz.
pub fn beacon_at(n: u8, rssi: i8, freq: u16, elements: &[u8]) -> Vec<u8> {
    let mut frame = vec![0x80, 0, 0, 0];
    frame.extend([0xFF; 6]);
    frame.extend([2, 0, 0, 0, 0, n].repeat(2));
    frame.extend([0; 2 + 8]);
    frame.extend([100, 0, 0x11, 0x04]);
    frame.extend(elements);
    let mut param = (frame.len() as u16).to_le_bytes().to_vec();
    let [low, high] = freq.to_le_bytes();
    param.extend([0x80, 0, low, high, (freq > 5000) as u8, 0xFF, 0, rssi as u8, 0, 0]);
    param.extend(frame);
    message(0x1004, &param)
}

/// A probe request of another station, as it is received outside the results.
pub fn probe_request(mpdu: &[u8]) -> Vec<u8> {
    received(&[0, 0, 0x6C, 0x09, 0x6C, 0x09, 0x6C, 0x09, 2, 0xFF, 0xFF], mpdu)
}

/// An Ethernet frame from the access point, on 80 MHz at 5200 MHz.
pub fn ethernet(eth: &[u8]) -> Vec<u8> {
    received(&[1, 2, 0x50, 0x14, 0x5A, 0x14, 0, 0, 0, 0, 0], eth)
}

fn received(tail: &[u8; 11], frame: &[u8]) -> Vec<u8> {
    let mut body = vec![0; 80];
    body[0] = 3;
    body[0x10..0x14].copy_from_slice(&(frame.len() as u32).to_le_bytes());
    body[0x40..0x4B].copy_from_slice(tail);
    body.extend(frame);
    stream_subframe(0x0833, 7, 0, 0x1000, &body)
}

/// An event that is no message.
pub fn event(kind: u32, body: &[u8]) -> Vec<u8> {
    subframe(4, kind, body)
}

/// The end of an association with the access point 02:00:00:00:00:02 at 5200 MHz.
pub fn connected(status: u16) -> Vec<u8> {
    let mut param = vec![0; 1024];
    param[..2].copy_from_slice(&status.to_le_bytes());
    param[2..0x1E].copy_from_slice(&[2, 0, 0, 0, 0, 2, 0, 0, 0, 0, 1, 0, 176, 0, 187, 0, 0, 0, 1, 2, 0x50, 0x14, 0x5A, 0x14, 0, 0, 23, 0]);
    message(0x1802, &param)
}

impl WqChip {
    pub fn new(fault: WqFault, dtop_crc: u32) -> Self {
        WqChip {
            fault,
            dtop_crc,
            answers_apart: false,
            int_enable: 0,
            functions: 0,
            rom_state: 0x38,
            rom_busy: 1,
            rom_body: Vec::new(),
            doorbell: 0,
            dtop_runs: false,
            // The counters of function 1 wrap soon.
            wr: [u32::MAX - 100, 0],
            rd: [u32::MAX - 100, 0],
            window: [0; 2],
            done: [0; 2],
            queued: Default::default(),
            ready: Default::default(),
            is_late: false,
            session: None,
            bluetooth_polls: None,
            wifi_starts: false,
            radio_runs: false,
            has_interface: false,
            has_security: false,
            awake: 0,
            log: Vec::new(),
            config: Vec::new(),
            images: Vec::new(),
            messages: Vec::new(),
            last_param: Vec::new(),
            air: Vec::new(),
            joining: Vec::new(),
            joins: VecDeque::new(),
            aps: Vec::new(),
            peer: None,
            scans: Vec::new(),
            sent: Vec::new(),
        }
    }

    /// Lets the subframes of `burst` wait for the host, all at once.
    pub fn receives(&mut self, burst: &[Vec<u8>]) {
        self.queued[1].push_back((0, burst.concat()));
    }

    pub fn int_enable(&self) -> u8 {
        self.int_enable
    }

    fn register(&mut self, address: u32, write: Option<u8>) -> Option<u8> {
        if let Some(value) = write {
            match address {
                0x04 => self.int_enable = value,
                0xE7 => assert_eq!(value, 0),
                0xF1 => {
                    assert_eq!((value, self.rom_state, self.rom_busy), (1, 0x41, 0), "DTOP is called before it runs");
                    self.doorbell = (self.fault != WqFault::DoorbellDead) as u8;
                }
                0xF3 => {
                    assert_eq!((value, self.doorbell), (1, 1));
                    (self.doorbell, self.dtop_runs) = (0, true);
                    self.window[0] = (self.fault != WqFault::LoaderWithoutCredit) as u8;
                }
                0xF7 | 0xF9 => {
                    assert_eq!((value, self.int_enable), (2, 0x03), "the chip is woken with its interrupt masked");
                    self.awake = match (address, self.fault) {
                        (0xF7, WqFault::NeverAwake) => 0,
                        (0xF7, _) | (_, WqFault::NeverAsleep) => 2,
                        _ => 0,
                    };
                }
                0xFA => {
                    assert_eq!(value, self.functions + 1, "function 1 comes first");
                    self.functions |= value;
                }
                0xC0.. if address < 0x100 => panic!("a write to the unknown register {address:#x}"),
                _ => return None,
            }
            return Some(value);
        }
        Some(match address {
            0x04 => self.int_enable,
            0x05 => self.pending(),
            0xD8 => 0,
            0xEA => self.awake,
            0xE9 => self.functions,
            0xEC => if self.functions == 3 && self.fault != WqFault::SetupUnfinished { 0x11 } else { 0 },
            0xF5 => self.doorbell,
            0xF8 if self.functions & 1 == 0 || self.fault == WqFault::RomNeverReady => 0,
            0xF8 if self.rom_busy > 0 => {
                self.rom_busy -= 1;
                0
            }
            0xF8 => self.rom_state,
            0xC0.. if address < 0x100 => panic!("a read of the unknown register {address:#x}"),
            _ => return None,
        })
    }

    /// Whether the next look finds something that the host has not masked.
    fn asks(&self) -> bool {
        let waits = |n: usize| self.ready[n].is_some() || self.queued[n].front().is_some_and(|(looks, _)| *looks == 0);
        !self.is_late && self.int_enable & 1 != 0 && (0..2).any(|n| self.int_enable >> (n + 1) & 1 != 0 && waits(n))
    }

    fn pending(&mut self) -> u8 {
        if core::mem::take(&mut self.is_late) {
            return 0;
        }
        if self.fault == WqFault::Babble && self.wifi_starts && self.queued[1].is_empty() {
            self.queued[1].push_back((0, subframe(0, 11, &[0; 8])));
        }
        let mut bits = 0;
        for n in 0..2 {
            if let Some((looks @ 1.., _)) = self.queued[n].front_mut() {
                *looks -= 1;
            } else if self.ready[n].is_none() {
                self.ready[n] = self.queued[n].pop_front().map(|(_, frame)| frame);
                self.wr[n] = self.wr[n].wrapping_add(self.ready[n].as_ref().map_or(0, |f| f.len() as u32));
            }
            bits |= (self.ready[n].is_some() as u8) << (n + 1);
        }
        bits
    }

    fn answer(&mut self, function: usize, frame: Vec<u8>) {
        self.queued[function - 1].push_back((0, frame));
        self.is_late = true;
    }

    fn status(&self) -> [u8; 256] {
        let mut block = [0; 256];
        for n in 0..2 {
            block[n * 4..][..4].copy_from_slice(&self.wr[n].to_le_bytes());
            block[0x1C + n * 4..][..4].copy_from_slice(&self.rd[n].to_le_bytes());
            let (window, done) = (self.window[n], self.done[n]);
            block[0x38 + n * 4..][..4].copy_from_slice(&[window, done, window.wrapping_add(done), if window == 0 { 0 } else { 3 }]);
        }
        block
    }

    fn transfer(&mut self, function: u32, address: usize, data: DataPhase<'_>) {
        let n = function as usize;
        match data {
            DataPhase::Read { buf, .. } if n == 0 => {
                assert_eq!((address, buf.len()), (0x9000, 256));
                buf.copy_from_slice(&self.status());
            }
            DataPhase::Read { buf, .. } => {
                assert_eq!(self.int_enable, 0x07 & !(1 << n), "function {n} is read unmasked");
                let frame = self.ready[n - 1].take().expect("a read of an empty FIFO");
                assert_eq!((address, buf.len()), (frame.len(), (address.div_ceil(256) + 1) * 256));
                self.rd[n - 1] = self.rd[n - 1].wrapping_add(address as u32);
                buf.fill(0xEE);
                buf[..address].copy_from_slice(&frame);
                buf[address..][..256].copy_from_slice(&self.status());
            }
            DataPhase::Write { buf, .. } if n == 1 && !self.dtop_runs => self.rom_burst(address, buf),
            DataPhase::Write { buf, .. } => {
                assert_eq!(self.int_enable, 0x07 & !(1 << n), "function {n} is written unmasked");
                assert_eq!((address, buf.len()), (word(buf, 0) as usize, (address / 256 + 1) * 256));
                assert_ne!(self.window[n - 1], 0, "a frame without credit");
                let is_data = n == 2 && word(buf, 4) == 1;
                assert_eq!(self.awake, if is_data { 2 } else { 0 }, "awake for data alone");
                if n == 1 || self.fault != WqFault::WlanStalls {
                    self.done[n - 1] = self.done[n - 1].wrapping_add(1);
                }
                match n {
                    1 => self.dtop(buf),
                    2 if is_data => self.data(buf),
                    2 => self.message(buf),
                    _ => panic!("function {n} is never used"),
                }
            }
            DataPhase::None => unreachable!(),
        }
    }

    fn rom_burst(&mut self, address: usize, buf: &[u8]) {
        let wanted = if self.rom_body.is_empty() { 0x38 } else { 0x48 };
        assert_eq!((self.rom_state, self.rom_busy), (wanted, 0), "a burst before the boot ROM is ready");
        assert_eq!((address, buf.len(), &buf[..4]), (0, 4352, &b"WQFW"[..]));
        let (total, load, len) = (word(buf, 4) as usize, word(buf, 8), word(buf, 12) as usize);
        assert_eq!((load, len), (LOAD, (total - self.rom_body.len()).min(4096)));
        self.rom_body.extend(&buf[16..16 + len]);
        assert!(buf[16 + len..].iter().all(|&b| b == 0), "the rest is zero");
        if self.fault == WqFault::RomBadByte {
            self.rom_body[0] ^= 1;
        }
        let is_whole = self.rom_body.len() == total;
        self.rom_busy = if self.fault == WqFault::RomStalls { u8::MAX } else { 3 };
        self.rom_state = match is_whole {
            false => 0x48,
            true if crc32_ieee(&self.rom_body) == self.dtop_crc => 0x41,
            true => 0x00,
        };
        if self.fault == WqFault::RomStalls {
            self.rom_state = 0;
        }
    }

    fn dtop(&mut self, buf: &[u8]) {
        let len = word(buf, 0x14) as usize;
        assert_eq!((word(buf, 0) as usize, word(buf, 4), &buf[12..16]), (24 + len, 7, &b"WQMG"[..]));
        assert_eq!((buf[8..12].to_vec(), word(buf, 0x18)), ((16 + len as u32).to_be_bytes().to_vec(), 0));
        let (command, payload) = (word(buf, 0x10) as u8, &buf[0x1C..0x1C + len]);
        assert!(buf[0x1C + len..].iter().all(|&b| b == 0), "the rest is zero");
        self.log.push((command, len));
        let mut body = self.run(command, payload);
        if self.fault == WqFault::Silent(command) {
            return;
        }
        if self.fault == WqFault::Endless(command) {
            body.resize(5000, 0);
        }
        let echo = command ^ (self.fault == WqFault::Echo(command)) as u8;
        let stamp = if self.fault == WqFault::Stamp(command) { 7u32 } else { 0x5835_CF00 };
        let mut frame = b"wqWQ\0\x01".to_vec();
        frame.extend((16 + body.len() as u16).to_be_bytes());
        frame.extend(b"WQMG");
        frame.extend([echo, 0x7D, 0x01, 0x2E]);
        frame.extend((body.len() as u32).to_le_bytes());
        frame.extend(stamp.to_le_bytes());
        frame.extend(body);
        self.answer(1, frame);
    }

    fn run(&mut self, command: u8, payload: &[u8]) -> Vec<u8> {
        match command {
            0x07 if self.fault == WqFault::OtherRadio => return vec![1; 32],
            0x07 => return CHIP_INFO.to_vec(),
            0x20 => assert_eq!(payload, [4, 0, 0, 0, 2, 0, 0, 0]),
            0x02 => {
                let runs = match (word(payload, 0), &mut self.bluetooth_polls) {
                    (2, _) => self.fault == WqFault::WifiAlreadyRuns,
                    (3, Some(0)) => self.fault != WqFault::BluetoothDead,
                    (3, Some(polls)) => {
                        *polls -= 1;
                        false
                    }
                    _ => false,
                };
                return vec![(runs as u8) << 3, 0, 0, 0];
            }
            0x05 => assert!(self.session.replace(([0; 5], Vec::new())).is_none(), "a session in a session"),
            0x03 => self.session.as_mut().unwrap().0 = [0, 4, 8, 12, 16].map(|at| word(payload, at)),
            0xA0 => {
                let (desc, bytes) = self.session.as_mut().unwrap();
                bytes.extend(payload);
                assert!(payload.len() <= 1000 && bytes.len() <= desc[3] as usize);
            }
            0xA1 | 0xA2 | 0xA3 => {
                let (desc, bytes) = self.session.as_ref().unwrap();
                assert_eq!((desc[3] as usize, desc[4]), (bytes.len(), crc32_ieee(bytes)));
                assert_eq!(desc[0], [4, 2, 3][command as usize - 0xA1]);
                match command {
                    0xA2 => self.wifi_starts = true,
                    0xA3 => self.bluetooth_polls = Some(2),
                    _ => {}
                }
            }
            0x06 => {
                self.images.push(self.session.take().unwrap());
                if self.wifi_starts && self.fault != WqFault::WifiDead {
                    self.window[1] = if self.fault == WqFault::WlanWithoutCredit { 0 } else { 0x77 };
                    let mut ready = subframe(0, 8, &[0; 8]);
                    if self.fault == WqFault::CutSubframe {
                        ready.truncate(28);
                    }
                    if self.fault != WqFault::Babble {
                        self.answer(2, ready);
                    }
                }
            }
            0x30 => self.config.push(payload.to_vec()),
            0x21 | 0xB1 => assert!(payload.is_empty()),
            _ => panic!("the unknown command {command:#x}"),
        }
        Vec::new()
    }

    fn tell(&mut self, heard: Heard<'_>) {
        if let Some(peer) = &mut self.peer {
            let bursts = peer(heard);
            self.queued[1].extend(bursts.into_iter().map(|burst| (1, burst)));
        }
    }

    fn data(&mut self, buf: &[u8]) {
        let len = half(buf, 0x40) as usize;
        let (seq, eth) = (half(buf, 0x0E), &buf[0x80..0x80 + len]);
        let sub_len = (24 + 96 + len).div_ceil(4) * 4;
        let is_eapol = eth[12..14] == [0x88, 0x8E];
        let is_arp_or_bcast = eth[12..14] == [0x08, 0x06] || eth[..6] == [0xFF; 6];
        let mut expected = vec![0; buf.len()];
        let words = [
            (0x00, 8 + sub_len as u32),
            (0x04, 1),
            (0x08, (sub_len as u32) << 12 | 0x0833),
            (0x0C, (seq as u32) << 16 | 0x1003),
            (0x10, is_eapol as u32),
            (0x1C, 96 + len as u32),
            (0x40, len as u32),
            (0x4C, 1),
            (0x78, if is_eapol || is_arp_or_bcast { 0x0042 } else { 0x0002 }),
            (0x7C, 0xA5A5_A5A5),
        ];
        words.iter().for_each(|(at, value): &(usize, u32)| expected[*at..at + 4].copy_from_slice(&value.to_le_bytes()));
        expected[0x54..0x5A].copy_from_slice(&eth[..6]);
        expected[0x5A..0x60].copy_from_slice(&eth[6..12]);
        expected[0x60..0x62].copy_from_slice(&eth[12..14]);
        expected[0x76] = 0xFF;
        expected[0x80..0x80 + len].copy_from_slice(eth);
        assert_eq!(buf, expected, "a frame of data");
        self.sent.push((seq, eth.to_vec()));
        self.tell(Heard::Ethernet(eth));
    }

    fn message(&mut self, buf: &[u8]) {
        let (total, len) = (word(buf, 0) as usize, word(buf, 0x1C) as usize);
        let sub_len = (24 + len).div_ceil(4) * 4;
        assert_eq!((total, word(buf, 4), word(buf, 8)), (8 + sub_len, 2, (sub_len as u32) << 12 | 0x2033));
        assert_eq!((word(buf, 12) & 0xFFFF, word(buf, 16), word(buf, 20), word(buf, 24)), (0x4001, 1, 0, 0));
        let (seq, id) = (half(buf, 14), half(buf, 0x20));
        assert_eq!((half(buf, 0x22), half(buf, 0x24), half(buf, 0x26) as usize), (id >> 10, 0x1F, len - 8));
        let (param, padding) = buf[0x28..].split_at(len - 8);
        assert!(padding.iter().all(|&b| b == 0), "the rest is zero");
        self.messages.push((seq, id));
        self.last_param = param.to_vec();

        let confirm = self.confirm(id, param).map(|mut body| {
            match self.fault {
                WqFault::LongConfirm(wrong) if wrong == id => body.push(0),
                // The scan names its interface first, the new interface itself last.
                WqFault::Refuses(wrong) if wrong == id => body[(id == 0x1000) as usize] = 9,
                _ => {}
            }
            message(id + 1, &body)
        });
        let ack = (self.fault != WqFault::Unacked(id)).then(|| {
            let [low, high] = id.to_le_bytes();
            subframe(2, 5, &[low, high, 0xEE, 0xEE, 0xEE, 0xEE, 0xEE, 0xEE])
        });
        let confirm = confirm.filter(|_| self.fault != WqFault::Unconfirmed(id));
        let first = [Some(subframe(1, 11, &[0; 8])), ack].into_iter().flatten();
        match id {
            // Their confirmation always comes by itself: after the calibration, or behind the results.
            0x0002 => {
                first.for_each(|frame| self.answer(2, frame));
                self.queued[1].extend(confirm.map(|frame| (if self.radio_runs { 3 } else { 550 }, frame)));
                self.radio_runs = true;
            }
            0x1000 => {
                first.for_each(|frame| self.answer(2, frame));
                let air = core::mem::take(&mut self.air);
                let survey = message(0x004F, &[0x6C, 0x09, 0xA2, 0, 0xB0, 0xAD, 1, 0, 31, 0, 0, 0]);
                if self.answers_apart {
                    air.into_iter().for_each(|frame| self.queued[1].push_back((40, frame)));
                } else if !air.is_empty() {
                    self.queued[1].push_back((40, air.concat()));
                }
                self.queued[1].push_back((70, [Some(survey), confirm].into_iter().flatten().flatten().collect()));
            }
            0x1800 => {
                self.answer(2, first.chain(confirm).flatten().collect());
                let mut joining = core::mem::take(&mut self.joining);
                if joining.is_empty() {
                    joining = self.joins.pop_front().unwrap_or_default();
                }
                self.queued[1].extend(joining.into_iter().map(|burst| (100, burst)));
            }
            _ if self.answers_apart => first.chain(confirm).for_each(|frame| self.answer(2, frame)),
            _ => self.answer(2, first.chain(confirm).flatten().collect()),
        }
        self.tell(Heard::Message(id));
    }

    /// Checks the parameters of a message, and gives those of its confirmation if it has one.
    fn confirm(&mut self, id: u16, param: &[u8]) -> Option<Vec<u8>> {
        // The non-zero bytes of the longer messages, by offset.
        let holds = |len: usize, fields: &[(usize, &[u8])]| {
            let mut expected = vec![0; len];
            fields.iter().for_each(|&(at, bytes)| expected[at..at + bytes.len()].copy_from_slice(bytes));
            assert_eq!(param, expected, "the parameters of {id:#06x}");
        };
        match id {
            0x0000 => {
                holds(0, &[]);
                self.has_interface = false;
                Some(Vec::new())
            }
            0x0002 => {
                holds(92, &[(0, &[15]), (0x44, &[20])]);
                Some(Vec::new())
            }
            0x0004 => {
                holds(0, &[]);
                Some(VERSION_CFM.to_vec())
            }
            0x0006 => {
                assert!(self.radio_runs, "an interface before the start");
                // The address starts at the third byte.
                holds(10, &[(2, &[2, 0, 0, 0, 0, 1])]);
                self.has_interface = true;
                Some(vec![0, 0])
            }
            0x0008 => {
                holds(1, &[]);
                assert!(core::mem::take(&mut self.has_interface), "no such interface");
                Some(Vec::new())
            }
            0x0024 => {
                // The index, the station, 16 bytes of CCMP.
                assert_eq!((param.len(), &param[2..8], &param[0x18..0x2B]), (44, &[0, 0, 16, 0, 0, 0][..], &[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2, 0, 0][..]));
                match (param[0], param[1], param[0x2B]) {
                    (0, 0, 1) => Some(vec![0, 0x10]),
                    (index @ 1..=3, 0xFF, 0) => Some(vec![0, index]),
                    other => panic!("the key {other:?}"),
                }
            }
            0x0056 => {
                holds(3, &[(1, &[0xBA, 4])]);
                None
            }
            0x006D => {
                holds(5, &[(1, &[192, 0, 2, 2])]);
                Some(Vec::new())
            }
            0x006F => {
                holds(36, &[(1, &[0xFF, 0x25])]);
                Some(vec![0x25, 0, 2, 0, 0, 0x11])
            }
            0x007C => {
                holds(0, &[]);
                Some((1..=23).collect())
            }
            0x0080 => {
                holds(36, &[(0, &[0x00, 0x20, 0x00, 0x01, 0x1D, 0x00, 0xBF, 0x00])]);
                None
            }
            0x0084 => {
                holds(1, &[]);
                None
            }
            0x1000 => {
                assert!(self.has_interface, "a scan without an interface");
                let extra = half(param, 0x148) as usize;
                assert_eq!(param.len(), 340 + extra);
                assert!((1..=42).contains(&param[0x14B]) && param[0x14C] <= 2);
                let unused = param[param[0x14B] as usize * 6..0xFC].iter().chain(&param[0x144..0x148]).chain(&param[0x14E..0x150]);
                assert!(unused.copied().all(|b| b == 0) && param[0x13E..0x144] == [0xFF; 6]);
                let channels: Vec<u16> = (0..param[0x14B] as usize).map(|n| half(param, n * 6)).collect();
                let asked: Vec<&[u8]> = (0..param[0x14C] as usize).map(|n| &param[0xFC + n * 33..][..33]).map(|name| &name[1..1 + name[0] as usize]).collect();
                let heard = self.aps.iter().filter(|ap| channels.contains(&ap.freq) && ap.hidden.as_ref().is_none_or(|name| asked.contains(&&name[..])));
                self.air.extend(heard.map(|ap| ap.result.clone()));
                self.scans.push(channels);
                let results = self.air.iter().filter(|f| word(f, 0) & 0x3FFF == 0x2033 && half(f, 24) == 0x1004).count();
                Some(vec![param[0x14A], 0, results as u8])
            }
            0x1400 => {
                holds(112, &[
                    (0x00, &[0x63, 0x09, 0x1F, 0xFF]),
                    (0x20, &[0x31, 0x71, 0x90, 0x33, 0xFE, 0xFF, 0x86, 0x01, 0xFE, 0xFF, 0x86, 0x01]),
                    (0x2C, &[0x02, 0x00, 0x02, 0x00, 0x00, 0x00]),
                    (0x32, &[0x06, 0x70, 0xFA, 0x5B, 0x0D, 0xC0, 0xCF, 0x04, 0x82, 0x32, 0x00]),
                    (0x3E, &[0xFE, 0xFF, 0xFE, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]),
                    (0x4A, &[0x38, 0x1C, 0xC7, 0x01]),
                    (0x64, &[0x64, 0x00, 0x02, 0x01, 0x01, 0x01, 0x00, 0x00, 0x00, 0x01]),
                ]);
                Some(Vec::new())
            }
            0x1402 => {
                let low = [2412, 2417, 2422, 2427, 2432, 2437, 2442, 2447, 2452, 2457, 2462, 2467, 2472, 2484].into_iter().map(|f| (f, 0, if f > 2462 { 1 } else { 0 }));
                let high = (5180..=5320).step_by(20).chain((5500..=5720).step_by(20)).chain((5745..=5825).step_by(20));
                let high = high.map(|f| (f, 1, if (5260..=5720).contains(&f) { 5 } else { 1 }));
                let mut expected: Vec<u8> = low.chain(high).flat_map(|(f, band, flags)| [f as u8, (f >> 8) as u8, band, flags, 20, 0]).collect();
                expected.resize(252, 0);
                expected.extend([14, 25]);
                assert_eq!(param, expected);
                Some(Vec::new())
            }
            0x1404 => {
                assert!(matches!(param, [0, 0 | 1]));
                Some(Vec::new())
            }
            0x1413 => {
                holds(1, &[]);
                Some(Vec::new())
            }
            0x1419 => {
                holds(0, &[]);
                Some(vec![if self.fault == WqFault::NoTxRoom { 0 } else { 0x77 }])
            }
            0x1421 => {
                holds(16, &[(1, &[2, 0, 0, 2, 0xAC, 0x0F, 0, 4, 0xAC, 0x0F, 0, 4, 0xAC, 0x0F])]);
                self.has_security = true;
                None
            }
            0x1800 => {
                assert!(self.has_interface && self.has_security, "a connection ahead of its setup");
                let (ssid, elements) = (param[0] as usize, half(param, 0x3C) as usize);
                assert_eq!(param.len(), 64 + elements);
                assert!((1..=32).contains(&ssid) && param[1 + ssid..0x21].iter().all(|&b| b == 0));
                assert_eq!(param[0x2A] == 1, half(param, 0x28) > 5000, "the band of the channel");
                assert_eq!(param[0x2B..0x3C], [0, 0, 0, 0, 0, 9, 0, 0, 0, 0x88, 0x8E, 0, 0, 0, 0, 1, 0]);
                assert_eq!((param[0x27], &param[0x3E..0x40]), (0, &[0, 0][..]));
                Some(vec![0])
            }
            0x1803 => {
                assert_eq!(param, [0, 0, 3, 0]);
                None
            }
            _ => panic!("the unknown message {id:#06x}"),
        }
    }
}
