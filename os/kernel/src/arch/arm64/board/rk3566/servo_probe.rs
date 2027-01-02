//! Asks the MicroDuck's servos who they are: rk3566.microduck-face-board-v1 "Servo bus". UART3 first
//! proves its 1 Mbaud clock by talking to itself, with no pad connected. Then each servo gets a Ping. If all
//! answer, they are read, and every other ID gets a Ping too. The body's IMU is read as well, its samples
//! twice. None of it changes anything in a device, and no other packet can leave through
//! [`ReadOnlyBus`].
#![forbid(unsafe_code)]

use super::{cru::{Block, Cru, UartClock, CRU}, gpio::Bank, pinmux::Route, rt_board::{ServoUart, BAUD}, wiring::SERVO_BUS};
use core::fmt;
use dxl2::{crc::crc16, packet, xl330, BusConfig, DxlBus, DxlError, HalfDuplexSerial, SyncReadKind};
use makepad_os_rk3399_soc::{mmio::MmioSpace, uart::{divisor, Uart, IIR_FCR, FCR_ENABLE_RESET, LSR, LSR_BI, LSR_DR, LSR_FE, LSR_OE, LSR_PE, MCR, RBR_THR_DLL}, SocError, SocResult};

/// Both legs, then the neck, head and mouth.
pub const SERVOS: [u8; 15] = [10, 11, 12, 13, 14, 20, 21, 22, 23, 24, 30, 31, 32, 33, 34];
/// The `imu_to_dxl` board with the body's IMU. It says that it has a servo's model, and firmware 7.
pub const BODY_IMU: u8 = 200;
/// All sixteen devices of the bus, by ID.
pub const DEVICES: [u8; SERVOS.len() + 1] = {
    let (mut all, mut n) = ([BODY_IMU; SERVOS.len() + 1], 0);
    while n < SERVOS.len() {
        all[n] = SERVOS[n];
        n += 1;
    }
    all
};
/// The line loses a reply now and then.
const TRIES: u32 = 2;

/// Modem control: the transmitter feeds the receiver, and the pad stays at its idle level.
const LOOPBACK: u32 = 1 << 4;
const LOOP_PATTERN: [u8; 16] = [0x00, 0xff, 0x55, 0xaa, 0x01, 0x80, 0x0f, 0xf0, 0x33, 0xcc, 0x7e, 0x81, 0xfe, 0x7f, 0x5a, 0xa5];
/// The pattern three times, which the transmitter's FIFO of 64 takes at once.
const LOOP_LEN: usize = 48;
/// The port pauses between two bytes of its FIFO: a byte takes 11 bits and 3 input clocks, not 10 bits. So the
/// time alone does not tell the rate. The crystal's rate is known, and at the same divisor its bytes have the
/// same number of input clocks: the spans, from the first byte's arrival to the last one's, compare as the
/// rates do. This is the tolerance of that, in percent.
const RATE_TOLERANCE: u64 = 3;
/// Long enough to also measure half the rate.
const LOOP_TIMEOUT_US: u64 = 2_000;
/// Ends a round on a clock that stands still. A look takes far more than the 10 ns at which this would end
/// one ahead of the timeout.
const LOOP_LOOKS: u32 = 200_000;
/// The longest from one arrival to the next, which are 11 us apart at 1 Mbaud. An interrupt that holds the last
/// byte back makes the span of a faster clock look right, and shows here.
const MAX_GAP_US: u32 = 25;
/// One round may still hide a shorter delay.
const LOOP_PASSES: u32 = 2;
/// How many rounds with a longer gap are taken again.
const UNEVEN_ROUNDS: u32 = 1;

/// A rate that the port makes from the crystal.
struct Reference {
    divisor: u16,
    baud: u64,
    /// Where its span has to be. Wide enough for a byte of 10 bits as well as one of 11.
    spans_us: core::ops::RangeInclusive<u32>,
    max_gap_us: u32,
}

/// One for each divisor of [`CLOCKS`]. They should span 350 and 695 us.
const REFERENCES: [Reference; 2] = [Reference { divisor: 1, baud: 1_500_000, spans_us: 305..=390, max_gap_us: 25 },
    Reference { divisor: 2, baud: 750_000, spans_us: 610..=760, max_gap_us: 30 }];

/// The PLL settings that go into the log, by their offset in the CRU: two of the GPLL, then the first of the
/// PLLs at 0x20 and 0x60. Only read.
const PLLS: [u64; 4] = [0x40, 0x44, 0x20, 0x60];

const PULL_UP_US: u64 = 100;
/// How often, and how far apart, the line is looked at before anything is sent: for 1 ms.
const IDLE_LOOKS: u32 = 100;
const IDLE_LOOK_US: u64 = 10;
/// The line status bits that somebody else's traffic leaves: a byte, or any kind of damaged one.
const TRAFFIC: u32 = LSR_DR | LSR_OE | LSR_PE | LSR_FE | LSR_BI;
/// The longest a servo may take to begin its reply.
const REPLY_US: u32 = 3_000;
const PING_LEN: usize = 10;

/// Position, its trajectories, voltage and temperature: what one Sync Read takes from every servo.
const READING: (u16, usize) = (xl330::PRESENT_POSITION, 15);
const _: () = assert!(xl330::PRESENT_VOLTAGE == READING.0 + 12 && xl330::PRESENT_TEMP == READING.0 + 14);
/// Its Ping came back with the alert bit set, so its error and its return delay are read.
const ALERTED: u8 = 10;
/// The longest that another device may take to begin its reply. The bus also stays quiet for as long after
/// each silent ID, so that a late reply meets no Ping: 3 ms an ID.
const SCAN_REPLY_US: u32 = 1_500;
/// 237 silent IDs take 0.74 s. Traffic that is no reply may not hold the boot for longer than this.
const SCAN_US: u64 = 1_000_000;
/// What the stock system is believed to read from all sixteen devices at once.
const SHARED: (u16, usize) = (xl330::PRESENT_CURRENT, 12);
/// Where the IMU has a sample: [`BodySample`].
const SAMPLE: u16 = 124;
/// The registers of the IMU are read in pieces of this length, from 0 to 255.
const PIECE: usize = 16;
const PIECES: usize = 256 / PIECE;
/// The time between two looks at what changes.
const SAMPLE_US: u64 = 50_000;
/// How many of the other devices are kept.
const MAX_OTHERS: usize = 8;

/// The times of one loopback, in us.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LoopTime {
    /// From the first byte's arrival to the last one's.
    pub span: u32,
    /// From before the first byte was written to the last one's arrival.
    pub total: u32,
    /// The longest from one arrival to the next.
    pub max_gap: u32,
}

/// Why a clock did not pass the loopback.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoopFault {
    /// The port did not take its setup.
    Setup(SocError),
    /// Only this many bytes came back in time.
    Stalled(u8),
    Garbled,
    /// The bytes are right, and come evenly.
    WrongRate(LoopTime),
    /// The bytes are right, but two rounds had too long a gap between two of them, so their spans prove
    /// nothing. This is the second one.
    Uneven(LoopTime),
    /// The bytes are right, and come evenly, but the crystal's span at this divisor is not known.
    NoReference(LoopTime),
}

/// Why no servo was asked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// A pad already belonged to the port, so its loopback could have reached the bus. Nothing was written.
    AlreadyConnected,
    /// No clock passed: no pad was connected.
    NoClock,
    Pins(SocError),
    /// The line was not idle: the receive pad was `low` in this many of [`IDLE_LOOKS`], or the port received
    /// something, by its line status. Nothing was sent.
    BusBusy { low: u32, line_status: u32 },
    /// The first Ping did not get out.
    Send(SocError),
}

/// What a servo answered: its model and firmware.
pub type Answer = Result<(u16, u8), DxlError>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ServoProbe {
    /// The registers at [`PLLS`].
    pub plls: [u32; PLLS.len()],
    /// The loopback from the crystal, on each of [`REFERENCES`].
    pub references: [Option<Result<LoopTime, LoopFault>>; REFERENCES.len()],
    /// The loopback on each of [`CLOCKS`], up to the first that passes.
    pub loops: [Option<Result<LoopTime, LoopFault>>; CLOCKS.len()],
    /// The line status right after the pads were connected, ahead of the watch for traffic. The edge of the
    /// connection itself can show here.
    pub at_connect: u32,
    /// What came back after the first Ping, and how many bytes of it count.
    pub first: ([u8; 32], usize),
    /// The line returns what the port sends.
    pub echo: bool,
    pub servos: Result<[Answer; SERVOS.len()], Fault>,
    /// Only if every servo answered its Ping.
    pub survey: Option<Survey>,
}

/// What a servo measures.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reading {
    pub position: i32,
    pub millivolts: u32,
    pub celsius: u8,
    /// Its Hardware Error Status is not zero.
    pub alert: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Survey {
    /// From the start of the Sync Read's request to the end of its last reply.
    pub syncread_us: u32,
    pub readings: [Result<Reading, DxlError>; SERVOS.len()],
    /// Of [`ALERTED`], in units of 2 us.
    pub return_delay: Result<u8, DxlError>,
    /// Of [`ALERTED`].
    pub hardware_error: Result<u8, DxlError>,
    /// Of [`ALERTED`]: what makes it report a wrong voltage, and what it then does.
    pub config: Result<ServoConfig, DxlError>,
    /// EEPROM setup registers (`addr 9..=63`) for every servo in [`SERVOS`].
    pub eeproms: [Result<ServoEeprom, DxlError>; SERVOS.len()],
    pub others: Others,
    /// Only if the IMU answered a Ping of its own.
    pub imu: Result<ImuLook, DxlError>,
}

/// EEPROM fields of one XL330 checked by `DuckController::identify`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ServoEeprom {
    pub return_delay: u8,
    pub drive_mode: u8,
    pub operating_mode: u8,
    pub startup_cfg: u8,
    pub shutdown: u8,
    pub homing_offset: i32,
    pub max_pos: i32,
    pub min_pos: i32,
}
const _: () = assert!(core::mem::size_of::<ServoEeprom>() <= 20 && !core::mem::needs_drop::<ServoEeprom>());

/// Display wrapper for all 15 servos' EEPROM rows on a single log line.
pub struct ServoEeproms<'a>(pub &'a [Result<ServoEeprom, DxlError>; SERVOS.len()]);

impl fmt::Display for ServoEeproms<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (n, (id, eeprom)) in SERVOS.iter().zip(self.0).enumerate() {
            if n != 0 { f.write_str(" ")?; }
            match eeprom {
                Ok(e) => write!(f, "{id}(rd={},dm={:#x},om={},ho={},pos={}..{},sc={:#x},sd={:#x})",
                    e.return_delay, e.drive_mode, e.operating_mode, e.homing_offset, e.min_pos, e.max_pos, e.startup_cfg, e.shutdown)?,
                Err(err) => write!(f, "{id}={err:?}")?,
            }
        }
        Ok(())
    }
}

/// Registers of a servo as they are. Voltages are in units of 0.1 V.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ServoConfig {
    pub max_voltage: u16,
    pub min_voltage: u16,
    pub pwm_limit: u16,
    /// The hardware errors that turn its torque off, as bits.
    pub shutdown: u8,
    pub torque: u8,
    pub goal_pwm: u16,
}

type Piece = Result<[u8; PIECE], DxlError>;

/// A sample of the body's IMU, as it sends it: signed words, low byte first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BodySample {
    /// Its scale is unknown.
    pub gyro: [i16; 3],
    /// x, y and z of a unit quaternion, in units of 2^-15. Its w is not sent.
    pub quat: [i16; 3],
    /// In units of 1/8192 g.
    pub accel: [i16; 3],
    /// Counts the samples.
    pub seq: u16,
}

impl BodySample {
    pub const BYTES: usize = 20;
    const PER_G: f32 = 8192.0;

    pub fn parse(bytes: &[u8; Self::BYTES]) -> Self {
        let word = |n: usize| i16::from_le_bytes([bytes[n * 2], bytes[n * 2 + 1]]);
        let three = |n: usize| [word(n), word(n + 1), word(n + 2)];
        Self { gyro: three(0), quat: three(3), accel: three(6), seq: word(9) as u16 }
    }

    pub fn accel_g(&self) -> [f32; 3] { self.accel.map(|raw| f32::from(raw) / Self::PER_G) }

    /// The length of the acceleration in g: 1 at rest.
    pub fn norm_g(&self) -> f32 {
        let square: u32 = self.accel.iter().map(|&raw| u32::from(raw.unsigned_abs()).pow(2)).sum();
        square.isqrt() as f32 / Self::PER_G
    }
}

/// Two samples, and the us from the start of one Read to the start of the other.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BodySamples(pub [Result<BodySample, DxlError>; 2], pub u32);

/// What the body's IMU sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImuLook {
    /// At [`SHARED`], by a Read, and again [`SAMPLE_US`] later.
    pub shared: [Result<[u8; SHARED.1], DxlError>; 2],
    /// From the same address on, if the short Read worked.
    pub longer: Option<Result<[u8; 32], DxlError>>,
    /// The same bytes by one Sync Read of [`DEVICES`], and how long that took.
    pub together: [Result<[u8; SHARED.1], DxlError>; DEVICES.len()],
    pub together_us: u32,
    pub samples: BodySamples,
    pub pieces: [Piece; PIECES],
    /// [`SAMPLE_US`] later, those that were not all zero.
    pub later: [Option<Piece>; PIECES],
}

const _: () = assert!(core::mem::size_of::<ImuLook>() <= 1024 && !core::mem::needs_drop::<ImuLook>());

/// The devices that are no servo of [`SERVOS`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Others {
    /// How many IDs got a Ping.
    pub asked: usize,
    /// How many answered. The first [`MAX_OTHERS`] are in `first`.
    pub found: usize,
    /// ID, model and firmware.
    pub first: [(u8, u16, u8); MAX_OTHERS],
    /// The first ID at which something other than an answer or silence came.
    pub fault: Option<(u8, DxlError)>,
}

/// A serial line that only lets out a whole Ping or Read to one device, or a Sync Read of [`DEVICES`] or some
/// of them, each once and in their order, with the right length and CRC.
pub struct ReadOnlyBus<S>(pub S);

fn is_read_only(bytes: &[u8]) -> bool {
    let [body @ .., low, high] = bytes else { return false };
    let [0xff, 0xff, 0xfd, 0, id, length_low, length_high, instruction, params @ ..] = body else { return false };
    usize::from(u16::from_le_bytes([*length_low, *length_high])) == params.len() + 3
        && crc16(0, body) == u16::from_le_bytes([*low, *high])
        && match (*instruction, *id, params) {
            (packet::PING, 0..=packet::MAX_ID, []) | (packet::READ, 0..=packet::MAX_ID, [_, _, _, _]) => true,
            (packet::SYNC_READ, packet::BROADCAST, [_, _, _, _, ids @ ..]) => !ids.is_empty() && ids.iter().all(|id| DEVICES.contains(id)) && ids.windows(2).all(|pair| pair[0] < pair[1]),
            _ => false,
        }
}

impl<S: HalfDuplexSerial<Error = SocError>> HalfDuplexSerial for ReadOnlyBus<S> {
    type Error = SocError;

    fn write_all(&mut self, bytes: &[u8]) -> SocResult<()> {
        if is_read_only(bytes) { self.0.write_all(bytes) } else { Err(SocError::ReadOnly) }
    }
    fn read_byte_timeout(&mut self, timeout_us: u32) -> SocResult<Option<u8>> { self.0.read_byte_timeout(timeout_us) }
    fn flush_rx(&mut self) -> SocResult<()> { self.0.flush_rx() }
    fn now_us(&self) -> Option<u64> { self.0.now_us() }
}

/// In the order they are tried. The two whole divisions of the GPLL are 0.34% fast. At the first one the
/// port divides by 2, at the others by 1.
const CLOCKS: [(UartClock, &str); 4] = [(UartClock::Usb480m { div: 30 }, "usb480m/30"), (UartClock::Gpll { div: 37 }, "gpll/37"),
    (UartClock::Gpll { div: 74 }, "gpll/74"), (UartClock::Gpll16m, "gpll/3*4/99")];

/// Takes up to 1.8 s. At the end the port's pads and clock are as they were, and the port is as after a
/// reset: out of its loopback and with nothing to send. Without a clock that passes, its pads are not
/// touched at all. If one of them is connected from the start, nothing is even written.
#[inline(never)]
pub fn probe<M: MmioSpace + Copy>(io: M) -> ServoProbe {
    let mut seen = ServoProbe { plls: PLLS.map(|reg| io.read32(CRU + reg)), references: [None; REFERENCES.len()], loops: [None; CLOCKS.len()], at_connect: 0, first: ([0; 32], 0), echo: false, servos: Err(Fault::NoClock), survey: None };
    if Route::ServoBus.has_connected_pad(&io) {
        seen.servos = Err(Fault::AlreadyConnected);
        return seen;
    }
    let cru = Cru::new(io);
    let clock_was = cru.uart_clock_setting(3);
    for (slot, Reference { baud, spans_us, max_gap_us, .. }) in seen.references.iter_mut().zip(REFERENCES) {
        *slot = Some(set_up(io, UartClock::Xin24m, baud).and_then(|()| loop_back(&io, max_gap_us, |time| {
            if spans_us.contains(&time.span) { Ok(()) } else { Err(LoopFault::WrongRate(time)) }
        })));
    }
    for (slot, (clock, _)) in seen.loops.iter_mut().zip(CLOCKS) {
        let reference = REFERENCES.iter().zip(seen.references).find_map(|(reference, time)| match (divisor(clock.hz(), BAUD), time) {
            (Ok((by, _)), Some(Ok(time))) if by == reference.divisor => Some((reference.baud, time.span)),
            _ => None,
        });
        let passed = set_up(io, clock, BAUD).and_then(|()| loop_back(&io, MAX_GAP_US, |time| match reference {
            Some((baud, span)) if is_at_baud(time.span, baud, span) => Ok(()),
            Some(_) => Err(LoopFault::WrongRate(time)),
            None => Err(LoopFault::NoReference(time)),
        }));
        *slot = Some(passed);
        if passed.is_ok() {
            let pads_were = Route::ServoBus.undo(&io);
            seen.servos = ask(io, &mut seen);
            for (reg, value) in pads_were.into_iter().flatten() { io.write32(reg, value); }
            break;
        }
    }
    // No pad is connected any more, so what a clock that stood still left in the FIFO reaches nobody. The
    // reset drops it. It lets the port go even on a stopped timer, and there is nothing else to do about one.
    io.write32(SERVO_BUS + MCR, 0);
    let _ = cru.reset(Block::Uart(3));
    if let Ok(was) = clock_was { let _ = cru.restore_uart_clock(3, was); }
    seen
}

/// Whether `span_us` is that of [`BAUD`], within [`RATE_TOLERANCE`], when `baud` takes `reference_us`.
fn is_at_baud(span_us: u32, baud: u64, reference_us: u32) -> bool {
    let (found, right) = (u64::from(span_us) * BAUD, u64::from(reference_us) * baud);
    found.abs_diff(right) * 100 <= right * RATE_TOLERANCE
}

/// The port at `baud`, connected to itself alone.
fn set_up<M: MmioSpace + Copy>(io: M, clock: UartClock, baud: u64) -> Result<(), LoopFault> {
    let cru = Cru::new(io);
    let start = || {
        let hz = cru.set_uart_clock(3, clock)?;
        cru.enable(Block::Uart(3))?;
        cru.reset(Block::Uart(3))?;
        Uart::new(io, SERVO_BUS).init(hz, baud)
    };
    start().map_err(LoopFault::Setup)?;
    io.write32(SERVO_BUS + MCR, LOOPBACK);
    Ok(())
}

/// Takes [`LOOP_PASSES`] even rounds that `check` lets pass, and returns the times of the most even one: a
/// short delay that hides in one round does not get into the result.
fn loop_back<M: MmioSpace>(io: &M, max_gap_us: u32, check: impl Fn(LoopTime) -> Result<(), LoopFault>) -> Result<LoopTime, LoopFault> {
    let (mut passed, mut uneven, mut best) = (0, 0, None::<LoopTime>);
    loop {
        let time = loop_round(io)?;
        if time.max_gap > max_gap_us {
            uneven += 1;
            if uneven > UNEVEN_ROUNDS { return Err(LoopFault::Uneven(time)); }
            continue;
        }
        check(time)?;
        let most_even = best.filter(|best| best.max_gap <= time.max_gap).unwrap_or(time);
        best = Some(most_even);
        passed += 1;
        if passed == LOOP_PASSES { return Ok(most_even); }
    }
}

/// Sends [`LOOP_PATTERN`] three times to itself.
fn loop_round<M: MmioSpace>(io: &M) -> Result<LoopTime, LoopFault> {
    let sent: [u8; LOOP_LEN] = core::array::from_fn(|n| LOOP_PATTERN[n % LOOP_PATTERN.len()]);
    io.write32(SERVO_BUS + IIR_FCR, FCR_ENABLE_RESET);
    let (mut came, mut len) = ([0; LOOP_LEN], 0);
    let start = io.now_us();
    for byte in sent { io.write32(SERVO_BUS + RBR_THR_DLL, byte.into()); }
    let (mut first, mut last, mut max_gap) = (start, start, 0);
    // Without a pause between two looks, so that each byte is seen as it arrives.
    for _ in 0..LOOP_LOOKS {
        if io.read32(SERVO_BUS + LSR) & LSR_DR != 0 {
            came[len] = io.read32(SERVO_BUS + RBR_THR_DLL) as u8;
            let now = io.now_us();
            if len == 0 { first = now; } else { max_gap = max_gap.max(now.saturating_sub(last)); }
            last = now;
            len += 1;
            if len == LOOP_LEN { break; }
        } else if io.now_us().saturating_sub(start) > LOOP_TIMEOUT_US {
            break;
        }
    }
    if len < LOOP_LEN { return Err(LoopFault::Stalled(len as u8)); }
    if came != sent { return Err(LoopFault::Garbled); }
    Ok(LoopTime { span: last.saturating_sub(first) as u32, total: last.saturating_sub(start) as u32, max_gap: max_gap as u32 })
}

/// Connects the pads, checks that the line is idle, then pings and reads.
#[inline(never)]
fn ask<M: MmioSpace + Copy>(io: M, seen: &mut ServoProbe) -> Result<[Answer; SERVOS.len()], Fault> {
    Cru::new(io).enable(Block::Gpio(3)).map_err(Fault::Pins)?;
    let bank = Bank::open(io, 3).map_err(Fault::Pins)?;
    let receive = Route::ServoBus.pins().nth(1).ok_or(Fault::Pins(SocError::NoDevice))?;
    let mut ping = [0; PING_LEN];
    packet::encode_ping(&mut ping, SERVOS[0]).map_err(|_| Fault::Send(SocError::InvalidArg))?;
    io.write32(SERVO_BUS + MCR, 0);
    Route::ServoBus.connect(&io).map_err(Fault::Pins)?;
    io.try_delay_us(PULL_UP_US).map_err(Fault::Pins)?;
    // The watch starts with an empty port. A read of the line status clears its errors.
    seen.at_connect = io.read32(SERVO_BUS + LSR) & TRAFFIC;
    io.write32(SERVO_BUS + IIR_FCR, FCR_ENABLE_RESET);
    io.read32(SERVO_BUS + LSR);
    let (mut low, mut line_status) = (0, 0);
    for _ in 0..IDLE_LOOKS {
        io.try_delay_us(IDLE_LOOK_US).map_err(Fault::Pins)?;
        low += u32::from(!bank.read(receive).map_err(Fault::Pins)?);
        // What came between two looks at the pad is still here.
        line_status |= io.read32(SERVO_BUS + LSR) & TRAFFIC;
    }
    if low != 0 || line_status != 0 { return Err(Fault::BusBusy { low, line_status }); }

    let mut line = ReadOnlyBus(ServoUart::on_open_port(io));
    line.write_all(&ping).map_err(Fault::Send)?;
    let (bytes, len) = &mut seen.first;
    while *len < bytes.len() {
        let Some(byte) = line.read_byte_timeout(REPLY_US).map_err(Fault::Send)? else { break };
        bytes[*len] = byte;
        *len += 1;
    }
    seen.echo = bytes[..*len].starts_with(&ping);

    let mut bus = DxlBus::new(line, BusConfig { strip_tx_echo: seen.echo, reply_timeout_us: REPLY_US, ..BusConfig::default() });
    let servos = SERVOS.map(|id| retry(|| bus.ping(id).map(|(model, firmware, _)| (model, firmware))));
    if servos.iter().all(Result::is_ok) { seen.survey = Some(survey(&io, &mut bus)); }
    Ok(servos)
}

fn retry<T>(mut ask: impl FnMut() -> Result<T, DxlError>) -> Result<T, DxlError> {
    let mut answer = Err(DxlError::Timeout);
    for _ in 0..TRIES {
        answer = ask();
        if answer.is_ok() { break; }
    }
    answer
}

#[inline(never)]
fn survey<M: MmioSpace, S: HalfDuplexSerial>(io: &M, bus: &mut DxlBus<S>) -> Survey {
    let mut readings = [Err(DxlError::Timeout); SERVOS.len()];
    // A wait for a late reply is no part of the time. Its failure comes back from the Sync Read.
    let _ = bus.settled_at_us();
    let start = io.now_us();
    let sent = bus.sync_read(SyncReadKind::Separate, READING.0, READING.1, &SERVOS, &mut |index, item| {
        readings[index] = item.and_then(|item| match *item.data {
            [p0, p1, p2, p3, .., v0, v1, celsius] => Ok(Reading { position: i32::from_le_bytes([p0, p1, p2, p3]), millivolts: u32::from(u16::from_le_bytes([v0, v1])) * 100, celsius, alert: item.status.alert() }),
            _ => Err(DxlError::UnexpectedReply),
        });
    });
    let syncread_us = io.now_us().saturating_sub(start) as u32;
    if let Err(e) = sent { readings = [Err(e); SERVOS.len()]; }
    let mut read = |addr| retry(|| {
        let mut byte = [0];
        bus.read(ALERTED, addr, &mut byte).map(|_| byte[0])
    });
    let (return_delay, hardware_error) = (read(xl330::RETURN_DELAY), read(xl330::HARDWARE_ERROR));
    let config = read_config(bus);
    let eeproms = SERVOS.map(|id| read_eeprom(bus, id));
    let others = find_others(io, bus);
    bus.config.reply_timeout_us = REPLY_US;
    let imu = retry(|| bus.ping(BODY_IMU)).map(|_| look_at_imu(io, bus));
    Survey { syncread_us, readings, return_delay, hardware_error, config, eeproms, others, imu }
}

fn read_bytes<const N: usize, S: HalfDuplexSerial>(bus: &mut DxlBus<S>, id: u8, addr: u16) -> Result<[u8; N], DxlError> {
    retry(|| {
        let mut bytes = [0; N];
        bus.read(id, addr, &mut bytes).map(|_| bytes)
    })
}

fn read_eeprom<S: HalfDuplexSerial>(bus: &mut DxlBus<S>, id: u8) -> Result<ServoEeprom, DxlError> {
    const FIRST: u16 = xl330::RETURN_DELAY;
    const LEN: usize = (xl330::SHUTDOWN + 1 - FIRST) as usize;
    const STARTUP_CONFIGURATION: u16 = 60;
    let raw: [u8; LEN] = read_bytes(bus, id, FIRST)?;
    let byte = |addr: u16| raw[usize::from(addr - FIRST)];
    let word = |addr: u16| i32::from_le_bytes([byte(addr), byte(addr + 1), byte(addr + 2), byte(addr + 3)]);
    Ok(ServoEeprom {
        return_delay: byte(xl330::RETURN_DELAY),
        drive_mode: byte(xl330::DRIVE_MODE),
        operating_mode: byte(xl330::OPERATING_MODE),
        startup_cfg: byte(STARTUP_CONFIGURATION),
        shutdown: byte(xl330::SHUTDOWN),
        homing_offset: word(xl330::HOMING_OFFSET),
        max_pos: word(xl330::MAX_POSITION_LIMIT),
        min_pos: word(xl330::MIN_POSITION_LIMIT),
    })
}

fn read_config<S: HalfDuplexSerial>(bus: &mut DxlBus<S>) -> Result<ServoConfig, DxlError> {
    const _: () = assert!(xl330::MIN_VOLTAGE_LIMIT == xl330::MAX_VOLTAGE_LIMIT + 2 && xl330::PWM_LIMIT == xl330::MAX_VOLTAGE_LIMIT + 4 && xl330::TORQUE_ENABLE == xl330::SHUTDOWN + 1);
    let [max_low, max_high, min_low, min_high, pwm_low, pwm_high] = read_bytes(bus, ALERTED, xl330::MAX_VOLTAGE_LIMIT)?;
    let [shutdown, torque] = read_bytes(bus, ALERTED, xl330::SHUTDOWN)?;
    Ok(ServoConfig {
        max_voltage: u16::from_le_bytes([max_low, max_high]), min_voltage: u16::from_le_bytes([min_low, min_high]), pwm_limit: u16::from_le_bytes([pwm_low, pwm_high]),
        shutdown, torque, goal_pwm: u16::from_le_bytes(read_bytes(bus, ALERTED, xl330::GOAL_PWM)?),
    })
}

/// Reads alone: it takes about 120 ms, most of them the waits ahead of the two second looks.
#[inline(never)]
fn look_at_imu<M: MmioSpace, S: HalfDuplexSerial>(io: &M, bus: &mut DxlBus<S>) -> ImuLook {
    let first = read_bytes(bus, BODY_IMU, SHARED.0);
    let longer = first.is_ok().then(|| read_bytes(bus, BODY_IMU, SHARED.0));
    let mut together = [Err(DxlError::Timeout); DEVICES.len()];
    let _ = bus.settled_at_us();
    let start = io.now_us();
    let sent = bus.sync_read(SyncReadKind::Separate, SHARED.0, SHARED.1, &DEVICES, &mut |index, item| {
        together[index] = item.and_then(|item| item.data.try_into().map_err(|_| DxlError::UnexpectedReply));
    });
    let together_us = io.now_us().saturating_sub(start) as u32;
    if let Err(e) = sent { together = [Err(e); DEVICES.len()]; }
    let samples = take_samples(io, bus);
    let mut piece = |n: usize| read_bytes(bus, BODY_IMU, (n * PIECE) as u16);
    let pieces: [Piece; PIECES] = core::array::from_fn(&mut piece);
    // On a clock that stands still the second look comes at once, and shows no change.
    let _ = io.try_delay_us(SAMPLE_US);
    let later = core::array::from_fn(|n| matches!(pieces[n], Ok(bytes) if bytes != [0; PIECE]).then(|| piece(n)));
    ImuLook { shared: [first, read_bytes(bus, BODY_IMU, SHARED.0)], longer, together, together_us, samples, pieces, later }
}

fn take_samples<M: MmioSpace, S: HalfDuplexSerial>(io: &M, bus: &mut DxlBus<S>) -> BodySamples {
    let mut take = || {
        let _ = bus.settled_at_us();
        (io.now_us(), read_bytes(bus, BODY_IMU, SAMPLE).map(|bytes| BodySample::parse(&bytes)))
    };
    let (start, first) = take();
    let _ = io.try_delay_us(SAMPLE_US);
    let (end, second) = take();
    BodySamples([first, second], end.saturating_sub(start) as u32)
}

/// One Ping to every ID but 0 and those of [`SERVOS`].
fn find_others<M: MmioSpace, S: HalfDuplexSerial>(io: &M, bus: &mut DxlBus<S>) -> Others {
    bus.config.reply_timeout_us = SCAN_REPLY_US;
    let mut others = Others::default();
    let start = io.now_us();
    for id in (1..=packet::MAX_ID).filter(|id| !SERVOS.contains(id)) {
        if io.now_us().saturating_sub(start) > SCAN_US { break; }
        others.asked += 1;
        match bus.ping(id) {
            Ok((model, firmware, _)) => {
                if let Some(slot) = others.first.get_mut(others.found) { *slot = (id, model, firmware); }
                others.found += 1;
            }
            Err(DxlError::Timeout) => {}
            Err(e) => {
                others.fault.get_or_insert((id, e));
                // The port or the line is of no use any more.
                if matches!(e, DxlError::Serial | DxlError::BusNoisy) { break; }
            }
        }
    }
    others
}

struct Looped<'a>(&'a Result<LoopTime, LoopFault>);

impl fmt::Display for Looped<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Ok(LoopTime { span, total, max_gap }) => write!(f, "ok(span={span} total={total} max_gap={max_gap} us)"),
            Err(e) => write!(f, "failed({e:?})"),
        }
    }
}

impl fmt::Display for ServoProbe {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("loopback")?;
        let mut clock = "none";
        for (time, reference) in self.references.iter().zip(REFERENCES) {
            if let Some(time) = time { write!(f, " ref_div{}={}", reference.divisor, Looped(time))?; }
        }
        for (time, (_, name)) in self.loops.iter().zip(CLOCKS) {
            let Some(time) = time else { continue };
            if time.is_ok() { clock = name; }
            write!(f, " {name}={}", Looped(time))?;
        }
        write!(f, " clock={clock} cru_pll(")?;
        for (n, (reg, value)) in PLLS.iter().zip(self.plls).enumerate() { write!(f, "{}{reg:02x}={value:08x}", if n == 0 { "" } else { " " })?; }
        f.write_str(") ")?;
        let servos = match &self.servos {
            Ok(servos) => servos,
            Err(Fault::NoClock) => return f.write_str("nothing sent: no clock passed the loopback"),
            Err(Fault::AlreadyConnected) => return f.write_str("nothing sent: a pad was already connected"),
            Err(Fault::BusBusy { low, line_status }) => return write!(f, "nothing sent: rx_idle=false, low in {low} of {IDLE_LOOKS} looks, line_status={line_status:02x} at_connect={:02x}", self.at_connect),
            Err(fault) => return write!(f, "stopped: {fault:?}"),
        };
        let found = servos.iter().filter(|answer| answer.is_ok()).count();
        write!(f, "rx_idle=true at_connect={:02x} first={:02x?} echo={} found={found}/{}", self.at_connect, &self.first.0[..self.first.1], self.echo, SERVOS.len())?;
        for (id, answer) in SERVOS.iter().zip(servos) {
            match answer {
                Ok((model, firmware)) => write!(f, " {id}=({model}, {firmware})")?,
                Err(e) => write!(f, " {id}={e:?}")?,
            }
        }
        match &self.survey {
            Some(survey) => write!(f, " {survey}"),
            None => f.write_str(" syncread=skipped, a servo is missing"),
        }
    }
}

/// A register of one byte, in hex.
struct Byte<'a>(&'a Result<u8, DxlError>);

impl fmt::Display for Byte<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Ok(value) => write!(f, "{value:#04x}"),
            Err(e) => write!(f, "{e:?}"),
        }
    }
}

impl fmt::Display for Survey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let good = || self.readings.iter().flatten();
        write!(f, "syncread={}/{} in {} us", good().count(), SERVOS.len(), self.syncread_us)?;
        let (volts, temps) = (good().map(|r| r.millivolts), good().map(|r| r.celsius));
        if let (Some(low), Some(high), Some(cold), Some(warm)) = (volts.clone().min(), volts.max(), temps.clone().min(), temps.max()) {
            write!(f, " voltage={low}..{high} mV temp={cold}..{warm} C")?;
        }
        f.write_str(" positions(")?;
        for (n, (id, reading)) in SERVOS.iter().zip(&self.readings).enumerate() {
            let space = if n == 0 { "" } else { " " };
            match reading {
                Ok(reading) => write!(f, "{space}{id}={}{}", reading.position, if reading.alert { "!alert" } else { "" })?,
                Err(e) => write!(f, "{space}{id}={e:?}")?,
            }
        }
        write!(f, ") id{ALERTED}(return_delay={} x 2 us, hw_err={})", Byte(&self.return_delay), Byte(&self.hardware_error))?;
        match &self.config {
            Ok(c) => write!(f, " id{ALERTED}_cfg(max_v={} min_v={} pwm_lim={} shutdown={:#04x} torque={} goal_pwm={})", c.max_voltage, c.min_voltage, c.pwm_limit, c.shutdown, c.torque, c.goal_pwm)?,
            Err(e) => write!(f, " id{ALERTED}_cfg={e:?}")?,
        }
        let Others { asked, found, first, fault } = &self.others;
        write!(f, " extra_devs={:?} found={found} asked={asked}", &first[..(*found).min(MAX_OTHERS)])?;
        if let Some((id, e)) = fault { write!(f, " first_fault={id}:{e:?}")?; }
        Ok(())
    }
}

/// Bytes in hex.
struct Bytes<'a, const N: usize>(&'a Result<[u8; N], DxlError>);

impl<const N: usize> fmt::Display for Bytes<'_, N> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Ok(bytes) => write!(f, "{bytes:02x?}"),
            Err(e) => write!(f, "{e:?}"),
        }
    }
}

impl fmt::Display for BodySamples {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self([first, second], us) = self;
        match first {
            Ok(s) => {
                let [x, y, z] = s.accel_g();
                write!(f, "gyro_raw={:?} quat_q15={:?} accel_g=[{x:.3}, {y:.3}, {z:.3}] norm_g={:.3} seq={}", s.gyro, s.quat, s.norm_g(), s.seq)?;
            }
            Err(e) => write!(f, "failed({e:?})")?,
        }
        match second {
            Ok(s) => write!(f, " -> {} in {us} us, then gyro_raw={:?} quat_q15={:?} norm_g={:.3}", s.seq, s.gyro, s.quat, s.norm_g()),
            Err(e) => write!(f, " -> failed({e:?})"),
        }
    }
}

/// A line of its own, as it is long. Every piece is named by its address: `zero` has those without any
/// other value, and `t2_same` those that had not changed at the second look.
impl fmt::Display for ImuLook {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let addresses = |f: &mut fmt::Formatter<'_>, name: &str, has: &dyn Fn(usize) -> bool| {
            write!(f, " {name}=")?;
            f.debug_list().entries((0..PIECES).filter(|&n| has(n)).map(|n| n * PIECE)).finish()
        };
        write!(f, "imu{BODY_IMU}_read@{}={}", SHARED.0, Bytes(&self.shared[0]))?;
        if let Some(longer) = &self.longer { write!(f, " imu{BODY_IMU}_read32@{}={}", SHARED.0, Bytes(longer))?; }
        write!(f, " syncread={}/{} in {} us", self.together.iter().flatten().count(), DEVICES.len(), self.together_us)?;
        for (id, answer) in DEVICES.iter().zip(&self.together) {
            if answer.is_err() || *id == BODY_IMU { write!(f, " sync{id}={}", Bytes(answer))?; }
        }
        for (n, piece) in self.pieces.iter().enumerate() {
            if *piece != Ok([0; PIECE]) { write!(f, " imu{BODY_IMU}@{:03}={}", n * PIECE, Bytes(piece))?; }
        }
        addresses(f, "zero", &|n| self.pieces[n] == Ok([0; PIECE]))?;
        write!(f, " imu{BODY_IMU}_t2@{}={}", SHARED.0, Bytes(&self.shared[1]))?;
        for (n, later) in self.later.iter().enumerate() {
            if let Some(later) = later.as_ref().filter(|later| **later != self.pieces[n]) { write!(f, " imu{BODY_IMU}_t2@{:03}={}", n * PIECE, Bytes(later))?; }
        }
        addresses(f, "t2_same", &|n| self.later[n] == Some(self.pieces[n]))
    }
}
