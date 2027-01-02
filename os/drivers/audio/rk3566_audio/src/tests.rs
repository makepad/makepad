use super::*;
use crate::clock::{enable_i2s1, enable_pdm, exact_fraction, I2S_MCLK_HZ};
use crate::codec::{writable_bits, HEADPHONE_CLOCKS, HEADPHONE_START, RK809_ADDRESS};
use crate::dsp::Decimator3;
use crate::duplex::{FLAG_GAP, FLAG_SPEAKER_ACTIVE, FRAME_BYTES, HEADER_BYTES};
use crate::regs::*;
use crate::speaker::RAMP_STEPS;
use core::sync::atomic::{AtomicBool, Ordering};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, VecDeque};
use std::vec::Vec;

const GPLL_HZ: u32 = 1_188_000_000;

/// Registers with the hardware's write masks, self-clearing bits and FIFOs.
#[derive(Default)]
struct MockIo {
    regs: RefCell<BTreeMap<u64, u32>>,
    writes: RefCell<Vec<(u64, u32)>>,
    mic: RefCell<VecDeque<u32>>,
    speaker: RefCell<VecDeque<u32>>,
    clears_hang: Cell<bool>,
    /// The transmit FIFO takes frames and stays empty.
    leaks: Cell<bool>,
    /// The transmitter plays its FIFO as time passes, into `heard` while the amplifier is on.
    wire: Cell<bool>,
    /// From this time on it plays nothing more, and no underrun says so.
    stalls_at_us: Cell<Option<u64>>,
    /// What the wire has played of the next frame, in 1/1000.
    partial: Cell<u64>,
    heard: RefCell<Vec<i16>>,
    now_us: Cell<u64>,
    /// When the amplifier's pad last went low, and how long ago that was at the codec's last mute.
    amp_low_at: Cell<u64>,
    mute_after_us: Cell<u64>,
    /// The codec does not acknowledge writes to this register.
    nak: Cell<Option<u8>>,
}

impl MockIo {
    fn new() -> Self {
        let io = Self::default();
        io.set(PDM_VERSION, PDM_VERSION_VALUE);
        io.set(I2S_VERSION, I2S_VERSION_VALUE);
        io.set(CRU_CLKSEL_GPLL_DIV, 0x0302);
        io
    }
    fn get(&self, addr: u64) -> u32 {
        self.regs.borrow().get(&addr).copied().unwrap_or(0)
    }
    fn set(&self, addr: u64, value: u32) {
        self.regs.borrow_mut().insert(addr, value);
    }
    fn position(&self, addr: u64, value: u32) -> usize {
        self.writes.borrow().iter().position(|write| *write == (addr, value)).expect("write not found")
    }
    /// Takes `count` frames from the transmit FIFO, as the wire would.
    fn play(&self, count: usize) -> Vec<i16> {
        self.speaker
            .borrow_mut()
            .drain(..count)
            .map(|frame| {
                assert_eq!(frame & 0xffff, frame >> 16, "both sides carry the same sample");
                frame as u16 as i16
            })
            .collect()
    }
}

impl MmioSpace for MockIo {
    fn read32(&self, addr: u64) -> u32 {
        match addr {
            PDM_RXFIFO => self.mic.borrow_mut().pop_front().expect("read from an empty FIFO"),
            PDM_FIFO_CTRL => self.get(addr) & !0xff | self.mic.borrow().len() as u32,
            I2S_TXFIFOLR => self.speaker.borrow().len() as u32,
            _ => self.get(addr),
        }
    }
    fn write32(&self, addr: u64, value: u32) {
        self.writes.borrow_mut().push((addr, value));
        let old = self.get(addr);
        let new = match addr {
            CRU_CLKSEL_I2S1_TX_FRAC => value,
            I2S_TXDR if self.leaks.get() => return,
            I2S_TXDR => {
                self.speaker.borrow_mut().push_back(value);
                assert!(self.speaker.borrow().len() <= 32, "the FIFO overflowed");
                return;
            }
            PDM_CTRL0 | PDM_CTRL1 | PDM_CLK_CTRL => {
                assert_eq!(self.get(PDM_SYSCONFIG) & SYSCONFIG_START, 0, "written while the receiver runs");
                value
            }
            I2S_TXCR | I2S_CKR | I2S_CLKDIV => {
                assert_eq!(self.get(I2S_XFER), 0, "written while the transmitter runs");
                value
            }
            PDM_SYSCONFIG if !self.clears_hang.get() => value & !SYSCONFIG_CLEAR,
            PDM_INT_CLR => {
                self.set(PDM_INT_ST, self.get(PDM_INT_ST) & !value);
                0
            }
            I2S_CLR if !self.clears_hang.get() => {
                self.speaker.borrow_mut().clear();
                0
            }
            I2S_INTCR => {
                if value & INTCR_TX_UNDERRUN_CLEAR != 0 {
                    self.set(I2S_INTSR, self.get(I2S_INTSR) & !INTSR_TX_UNDERRUN);
                }
                value & !INTCR_TX_UNDERRUN_CLEAR
            }
            GPIO1_DATA_L => {
                let new = old & !(value >> 16) | value & (value >> 16);
                if old & !new & PIN_AMP != 0 {
                    self.amp_low_at.set(self.now_us.get());
                }
                new
            }
            _ if matches!(addr >> 16, 0xfdd2 | 0xfdc6 | 0xfe74) => old & !(value >> 16) | value & (value >> 16),
            _ => value,
        };
        self.set(addr, new);
    }
    fn delay_us(&self, us: u64) {
        self.now_us.set(self.now_us.get() + us);
        let stalled = self.stalls_at_us.get().is_some_and(|at| self.now_us.get() > at);
        if !self.wire.get() || stalled || self.get(I2S_XFER) & XFER_TX == 0 {
            return;
        }
        let thousandths = self.partial.get() + us * 48;
        self.partial.set(thousandths % 1000);
        for _ in 0..thousandths / 1000 {
            if self.speaker.borrow().is_empty() {
                self.set(I2S_INTSR, INTSR_TX_UNDERRUN);
                return;
            }
            let sample = self.play(1)[0];
            if self.get(GPIO1_DATA_L) & PIN_AMP != 0 {
                self.heard.borrow_mut().push(sample);
            }
        }
    }
}

struct MockI2c {
    regs: [u8; 256],
    writes: Vec<(u8, u8)>,
    /// Loses writes to this register.
    stuck: Option<u8>,
}

impl MockI2c {
    fn new() -> Self {
        let mut regs = [0; 256];
        regs[0xed] = 0x80;
        regs[0xee] = 0x92;
        Self { regs, writes: Vec::new(), stuck: None }
    }
}

impl I2cBus for &mut MockI2c {
    fn write_reg(&mut self, addr: u8, reg: u8, data: &[u8]) -> Result<(), I2cError> {
        assert_eq!((addr, data.len()), (RK809_ADDRESS, 1), "one register per transfer");
        self.writes.push((reg, data[0]));
        if self.stuck != Some(reg) {
            self.regs[usize::from(reg)] = data[0];
        }
        Ok(())
    }
    fn read_reg(&mut self, addr: u8, reg: u8, buf: &mut [u8]) -> Result<(), I2cError> {
        assert_eq!((addr, buf.len()), (RK809_ADDRESS, 1));
        buf[0] = self.regs[usize::from(reg)];
        Ok(())
    }
}

/// The codec on the same board as a [`MockIo`]: its writes appear in the same log, and take time.
struct BoardI2c<'a> {
    io: &'a MockIo,
    chip: MockI2c,
}

/// Where the log shows codec registers.
const CODEC_LOG: u64 = 1 << 32;

impl I2cBus for &mut BoardI2c<'_> {
    fn write_reg(&mut self, addr: u8, reg: u8, data: &[u8]) -> Result<(), I2cError> {
        assert!((0x12..=0x4f).contains(&reg), "{reg:#x} belongs to the power supply");
        self.io.writes.borrow_mut().push((CODEC_LOG | u64::from(reg), data[0].into()));
        if (reg, data[0]) == (0x38, 0xa1) {
            self.io.mute_after_us.set(self.io.now_us.get() - self.io.amp_low_at.get());
        }
        self.io.delay_us(600);
        if self.io.nak.get() == Some(reg) {
            return Err(I2cError::Nak);
        }
        (&mut self.chip).write_reg(addr, reg, data)
    }
    fn read_reg(&mut self, addr: u8, reg: u8, buf: &mut [u8]) -> Result<(), I2cError> {
        self.io.delay_us(600);
        (&mut self.chip).read_reg(addr, reg, buf)
    }
}

/// A board whose wire plays, with what the stock system may have left behind: the amplifier on.
fn live_board() -> MockIo {
    let io = MockIo::new();
    io.wire.set(true);
    io.set(GPIO1_DATA_L, PIN_AMP);
    io
}

fn identified(bus: &mut MockI2c) -> Rk809CodecGuard<&mut MockI2c> {
    let mut guard = Rk809CodecGuard::new(bus);
    guard.identify().unwrap();
    guard
}

/// An amplifier whose polarity somebody measured.
fn known_amp(io: &MockIo) -> Amplifier<&MockIo> {
    Amplifier::new(io, AmpPolarity::ActiveHigh)
}

fn sine(hz: f64, rate: f64, amplitude: f64, count: usize) -> Vec<i16> {
    (0..count).map(|i| ((i as f64 * hz / rate * core::f64::consts::TAU).sin() * amplitude).round() as i16).collect()
}

fn peak(samples: &[i16]) -> i32 {
    samples.iter().map(|s| i32::from(*s).abs()).max().unwrap_or(0)
}

/// The largest step between neighbours: a click is a large one.
fn largest_step(samples: &[i16]) -> i32 {
    samples.windows(2).map(|w| (i32::from(w[1]) - i32::from(w[0])).abs()).max().unwrap_or(0)
}

#[test]
fn guard_refuses_everything_outside_the_codec_without_a_transfer() {
    let mut bus = MockI2c::new();
    let mut guard = identified(&mut bus);
    // Written out from the datasheet's register summary: undefined, read-only and class D.
    let closed = [0x16, 0x19, 0x1c, 0x1d, 0x23, 0x24, 0x25, 0x26, 0x2d, 0x2e, 0x33, 0x34, 0x39, 0x3a, 0x40, 0x41];
    for reg in 0..=255u8 {
        let open = (0x12..=0x4f).contains(&reg) && !closed.contains(&reg);
        assert_eq!(Rk809CodecGuard::<&mut MockI2c>::is_writable(reg), open, "{reg:#x}");
        for value in [0x00, 0x03, 0xff] {
            if !open {
                assert_eq!(guard.write(reg, value), Err(AudioError::ForbiddenPmicRegister(reg)));
            }
        }
        if !(0x12..=0x4f).contains(&reg) {
            assert_eq!(guard.read(reg), Err(AudioError::ForbiddenPmicRegister(reg)));
        }
    }
    drop(guard);
    assert!(bus.writes.is_empty());

    let mut guard = identified(&mut bus);
    assert_eq!(guard.write(0x13, 0x55), Ok(()));
    assert_eq!(guard.read(0x13), Ok(0x55));
    drop(guard);
    assert_eq!(bus.writes, [(0x13, 0x55)]);
}

#[test]
fn the_codec_writer_itself_refuses_closed_registers_and_unproven_chips() {
    let mut bus = MockI2c::new();
    let mut guard = Rk809CodecGuard::new(&mut bus);
    assert_eq!(guard.put(0x13, 0), Err(AudioError::NotIdentified));
    guard.identify().unwrap();
    let is_open = |reg: u8| Rk809CodecGuard::<&mut MockI2c>::is_writable(reg);
    for reg in (0..=255u8).filter(|reg| !is_open(*reg)) {
        for value in [0x00, 0x03, 0xff] {
            assert_eq!(guard.put(reg, value), Err(AudioError::ForbiddenPmicRegister(reg)));
        }
    }
    assert_eq!(guard.put(0x31, 0), Err(AudioError::GainAboveCap { reg: 0x31, value: 0 }));
    assert!(guard.bus_mut().writes.is_empty());
    assert_eq!(guard.put(0x13, 0), Ok(()));
    drop(guard);
    assert_eq!(bus.writes, [(0x13, 0)]);
}

#[test]
fn guard_writes_nothing_to_an_unproven_chip() {
    let mut bus = MockI2c::new();
    assert_eq!(Rk809CodecGuard::new(&mut bus).write(0x38, 0xa1), Err(AudioError::NotIdentified));
    for (name, version) in [(0x00, 0x00), (0x81, 0x72), (0x80, 0x82), (0xff, 0xff)] {
        bus.regs[0xed] = name;
        bus.regs[0xee] = version;
        let mut guard = Rk809CodecGuard::new(&mut bus);
        assert_eq!(guard.identify(), Err(AudioError::WrongChip { name, version }));
        assert_eq!(guard.apply(CodecRoutingProfile::Headphone(HeadphoneBoost::Db0)), Err(AudioError::NotIdentified));
    }
    assert!(bus.writes.is_empty());
}

#[test]
fn guard_caps_the_gain() {
    let mut bus = MockI2c::new();
    let mut guard = identified(&mut bus);
    let loud = [(0x31, 0), (0x31, 2), (0x32, 0), (0x35, 0x12), (0x35, 0x22), (0x12, 0x43), (0x14, 0x40)];
    for (reg, value) in loud {
        assert_eq!(guard.write(reg, value), Err(AudioError::GainAboveCap { reg, value }));
    }
    assert_eq!(guard.write(0x17, 0x80), Err(AudioError::ForbiddenCodecValue { reg: 0x17, value: 0x80 }));
    drop(guard);
    assert!(bus.writes.is_empty());

    assert_eq!(DacGain::from_centibels(1), None);
    let code = |centibels| DacGain::from_centibels(centibels).unwrap().code();
    // -1.125 dB is the loudest step. Between two steps the quieter one counts.
    assert_eq!([0, -11, -12, -60, -61, -950, i16::MIN].map(code), [3, 3, 4, 16, 17, 254, 255]);
    assert_eq!(DacGain::default().code(), 3);
}

#[test]
fn guard_refuses_reserved_bits_and_the_headphone_sequence_has_none() {
    let mut bus = MockI2c::new();
    let mut guard = identified(&mut bus);
    // Read-only, reserved and internal bits.
    for (reg, value) in [(0x30, 0x02), (0x30, 0x01), (0x12, 0x07), (0x17, 0x80), (0x38, 0xa5), (0x4b, 0x2f), (0x4b, 0x00), (0x4b, 0x1f), (0x4e, 0x00), (0x4e, 0x07)] {
        assert_eq!(guard.write(reg, value), Err(AudioError::ForbiddenCodecValue { reg, value }));
    }
    for (reg, value) in [(0x4b, 0x0f), (0x4b, 0x17), (0x4e, 0x0f), (0x4e, 0x17)] {
        assert_eq!(guard.write(reg, value), Ok(()));
    }
    drop(guard);
    assert_eq!(bus.writes.len(), 4, "only the defined word lengths");
    for (reg, value) in HEADPHONE_CLOCKS.into_iter().chain(HEADPHONE_START) {
        let bits = writable_bits(reg).expect("on the allowlist");
        assert_eq!(value & !bits, 0, "{reg:#x} = {value:#x}");
    }
}

#[test]
fn guard_powers_outputs_only_after_a_confirmed_silence() {
    let power = [(0x2f, 0x04), (0x2f, 0x03), (0x3d, 0x80), (0x3d, 0x98), (0x15, 0x0f), (0x3f, 0x11), (0x31, 0x03), (0x32, 0x03), (0x35, 0x02), (0x12, 0x03)];
    let refused = |guard: &mut Rk809CodecGuard<&mut MockI2c>, writes: &[(u8, u8)]| {
        for &(reg, value) in writes {
            assert_eq!(guard.write(reg, value), Err(AudioError::UnsafeCodecSequence { reg, value }));
        }
    };
    let mut bus = MockI2c::new();
    let mut guard = identified(&mut bus);
    refused(&mut guard, &power);
    refused(&mut guard, &[(0x38, 0xa0)]);
    drop(guard);
    assert!(bus.writes.is_empty());

    // The boot software left the volume bypass on, and it does not go away.
    bus.regs[0x12] = 0x43;
    bus.stuck = Some(0x12);
    let mut guard = identified(&mut bus);
    let stuck = AudioError::CodecReadback { reg: 0x12, expected: 0x03, found: 0x43 };
    assert_eq!(guard.apply(CodecRoutingProfile::Headphone(HeadphoneBoost::Db0)), Err(stuck));
    refused(&mut guard, &power);
    drop(guard);
    assert!(!bus.writes.iter().any(|write| power[..8].contains(write)));

    bus.stuck = None;
    let mut guard = identified(&mut bus);
    guard.apply(CodecRoutingProfile::Silent).unwrap();
    assert_eq!(guard.read(0x12), Ok(0x03), "the volume registers count");
    for (reg, value) in power {
        assert_eq!(guard.write(reg, value), Ok(()));
    }
    // Only `unmute` ends the mute, and a new identification forgets the silence.
    refused(&mut guard, &[(0x38, 0xa0)]);
    guard.identify().unwrap();
    refused(&mut guard, &power);
}

#[test]
fn a_failed_unmute_or_mute_needs_a_new_start() {
    let io = MockIo::new();
    let amp = known_amp(&io);
    let mut bus = MockI2c::new();
    let mut guard = identified(&mut bus);
    guard.apply(CodecRoutingProfile::Headphone(HeadphoneBoost::Db0)).unwrap();
    guard.bus_mut().stuck = Some(0x32);
    let failed = guard.unmute(DacGain::default(), &amp);
    assert_eq!(failed, Err(AudioError::CodecReadback { reg: 0x32, expected: 3, found: 0xff }));
    assert_eq!([0x38, 0x31, 0x32].map(|reg| guard.read(reg).unwrap()), [0xa1, 0xff, 0xff], "muted again");

    guard.bus_mut().stuck = None;
    guard.unmute(DacGain::default(), &amp).unwrap();
    guard.bus_mut().stuck = Some(0x38);
    assert_eq!(guard.mute(), Err(AudioError::CodecReadback { reg: 0x38, expected: 0xa1, found: 0xa0 }));
    assert_eq!(guard.unmute(DacGain::default(), &amp), Err(AudioError::SilentRoute));
    // The mute is stuck open, so the lowest volume is all that keeps it quiet.
    for (reg, value) in [(0x31, 0x03), (0x32, 0x03), (0x3f, 0x11), (0x38, 0xa1)] {
        assert_eq!(guard.write(reg, value), Err(AudioError::UnsafeCodecSequence { reg, value }));
    }
    assert_eq!([0x31, 0x32].map(|reg| guard.read(reg).unwrap()), [0xff, 0xff]);
}

#[test]
fn an_unknown_amplifier_mutes_a_live_route() {
    let io = MockIo::new();
    let unknown = Amplifier::new(&io, AmpPolarity::Unknown);
    let mut bus = MockI2c::new();
    let mut guard = identified(&mut bus);
    guard.apply(CodecRoutingProfile::Headphone(HeadphoneBoost::Db0)).unwrap();
    guard.unmute(DacGain::default(), &known_amp(&io)).unwrap();
    // While it plays, only `unmute` sets the level.
    let louder = AudioError::UnsafeCodecSequence { reg: 0x31, value: 0x03 };
    assert_eq!(guard.write(0x31, 0x03), Err(louder));
    assert_eq!(guard.unmute(DacGain::default(), &unknown), Err(AudioError::AmpPolarityUnknown));
    assert_eq!([0x38, 0x31, 0x32].map(|reg| guard.read(reg).unwrap()), [0xa1, 0xff, 0xff]);
    // The mute was read back: the route still stands.
    assert_eq!(guard.write(0x31, 0x03), Ok(()));
    guard.unmute(DacGain::default(), &known_amp(&io)).unwrap();

    guard.bus_mut().stuck = Some(0x38);
    let failed = AudioError::CodecReadback { reg: 0x38, expected: 0xa1, found: 0xa0 };
    assert_eq!(guard.unmute(DacGain::default(), &unknown), Err(failed), "not muted, and it says so");
    assert_eq!([0x31, 0x32].map(|reg| guard.read(reg).unwrap()), [0xff, 0xff]);
    assert_eq!(guard.write(0x31, 0x03), Err(louder));
}

#[test]
fn a_mute_never_turns_an_inherited_gain_up() {
    // The boot software left the volume as gain, bypassed, and the mute open.
    let mut bus = MockI2c::new();
    (bus.regs[0x35], bus.regs[0x12], bus.regs[0x38]) = (0x32, 0x43, 0xa0);
    bus.stuck = Some(0x38);
    let mut guard = identified(&mut bus);
    assert_eq!(guard.mute(), Err(AudioError::CodecReadback { reg: 0x38, expected: 0xa1, found: 0xa0 }));
    drop(guard);
    assert_eq!([0x35, 0x31, 0x32, 0x12].map(|reg| bus.regs[reg]), [0x02, 0xff, 0xff, 0x03]);
    assert_eq!(bus.writes[1..], [(0x35, 0x02), (0x31, 0xff), (0x32, 0xff), (0x12, 0x03)], "the direction first");

    // If it stays gain, the lowest code would be the loudest: the volumes are left alone.
    bus.writes.clear();
    (bus.regs[0x35], bus.stuck) = (0x32, Some(0x35));
    let mut guard = identified(&mut bus);
    let stuck = AudioError::CodecReadback { reg: 0x35, expected: 0x02, found: 0x32 };
    assert_eq!(guard.apply(CodecRoutingProfile::Headphone(HeadphoneBoost::Db0)), Err(stuck));
    drop(guard);
    assert_eq!(bus.writes, [(0x38, 0xa1), (0x35, 0x02), (0x3d, 0xe0), (0x2f, 0x07)]);
}

#[test]
fn codec_starts_muted_and_unmutes_at_no_gain() {
    let io = MockIo::new();
    let amp = known_amp(&io);
    let mut bus = MockI2c::new();
    let mut guard = identified(&mut bus);
    guard.apply(CodecRoutingProfile::default()).unwrap();
    assert_eq!(guard.unmute(DacGain::default(), &amp), Err(AudioError::SilentRoute));
    drop(guard);
    let silence = [(0x38, 0xa1), (0x35, 0x02), (0x31, 0xff), (0x32, 0xff), (0x12, 0x03), (0x3d, 0xe0), (0x2f, 0x07)];
    assert_eq!(bus.writes, silence);

    bus.writes.clear();
    let mut guard = identified(&mut bus);
    guard.apply(CodecRoutingProfile::Headphone(HeadphoneBoost::Db0)).unwrap();
    assert_eq!([0x38, 0x31, 0x32].map(|reg| guard.read(reg).unwrap()), [0xa1, 0xff, 0xff], "still muted");
    let unknown = Amplifier::new(&io, AmpPolarity::Unknown);
    assert_eq!(guard.unmute(DacGain::default(), &unknown), Err(AudioError::AmpPolarityUnknown));
    assert_eq!(guard.read(0x38), Ok(0xa1), "an amplifier that may be on hears nothing");
    guard.unmute(DacGain::default(), &amp).unwrap();
    drop(guard);
    let position = |write| bus.writes.iter().position(|w| *w == write).unwrap();
    assert!(position((0x38, 0xa1)) < position((0x2f, 0x04)), "muted before the DAC has power");
    assert_eq!(bus.regs[0x3d] & 0x18, 0, "no headphone boost");
    assert_eq!(bus.writes[bus.writes.len() - 3..], [(0x31, 3), (0x32, 3), (0x38, 0xa0)], "the level first, then the mute ends");
}

#[test]
fn the_boost_is_set_under_the_mute_and_never_while_it_plays() {
    use HeadphoneBoost::*;
    let io = MockIo::new();
    let amp = known_amp(&io);
    for (boost, power) in [(Db0, 0x80), (Db3, 0x88), (Db6, 0x90), (Db9, 0x98)] {
        let mut bus = MockI2c::new();
        let mut guard = identified(&mut bus);
        guard.apply(CodecRoutingProfile::Headphone(boost)).unwrap();
        assert_eq!([0x38, 0x31, 0x32, 0x3d].map(|reg| guard.read(reg).unwrap()), [0xa1, 0xff, 0xff, power], "{boost:?}, still muted");
        guard.unmute(DacGain::default(), &amp).unwrap();
        for value in [0x80, 0x88, 0x90, 0x98] {
            assert_eq!(guard.write(0x3d, value), Err(AudioError::UnsafeCodecSequence { reg: 0x3d, value }));
        }
        guard.apply(CodecRoutingProfile::Silent).unwrap();
        drop(guard);
        let stage: Vec<u8> = bus.writes.iter().filter(|(reg, _)| *reg == 0x3d).map(|(_, value)| *value).collect();
        assert_eq!(stage, [0xe0, power, 0xe0], "one step up, and off without any boost");
    }
}

#[test]
fn a_failed_codec_start_ends_silent() {
    let mut bus = MockI2c::new();
    bus.stuck = Some(0x3f);
    let mut guard = identified(&mut bus);
    let failed = guard.apply(CodecRoutingProfile::Headphone(HeadphoneBoost::Db0));
    assert_eq!(failed, Err(AudioError::CodecReadback { reg: 0x3f, expected: 0x11, found: 0 }));
    assert_eq!(guard.unmute(DacGain::default(), &known_amp(&MockIo::new())), Err(AudioError::SilentRoute));
    drop(guard);
    assert_eq!([0x38, 0x31, 0x3d, 0x2f].map(|reg| bus.regs[reg]), [0xa1, 0xff, 0xe0, 0x07]);
}

#[test]
fn amplifier_starts_off_and_needs_a_known_polarity() {
    let io = MockIo::new();
    let mut amp = Amplifier::new(&io, AmpPolarity::default());
    assert_eq!(amp.state(), AmpState::Off);
    assert_eq!(amp.enable(), Err(AudioError::AmpPolarityUnknown));
    assert_eq!(amp.state(), AmpState::Off);
    // Level, direction, function.
    assert_eq!(*io.writes.borrow(), [(0xfe74_0000, 0x0100_0000), (0xfe74_0008, 0x0100_0100), (0xfdc6_0008, 0x0007_0000)]);

    for (polarity, on, off) in [(AmpPolarity::ActiveHigh, PIN_AMP, 0), (AmpPolarity::ActiveLow, 0, PIN_AMP)] {
        io.writes.borrow_mut().clear();
        let mut amp = Amplifier::new(&io, polarity);
        assert_eq!((amp.state(), io.get(GPIO1_DATA_L)), (AmpState::Off, off));
        assert_eq!(io.writes.borrow()[0], (GPIO1_DATA_L, hiword(PIN_AMP, off)), "off before the pad drives");
        amp.enable().unwrap();
        assert_eq!((amp.state(), io.get(GPIO1_DATA_L)), (AmpState::On, on));
        amp.disable();
        assert_eq!((amp.state(), io.get(GPIO1_DATA_L)), (AmpState::Off, off));
    }
}

#[test]
fn clocks_are_exact_and_the_pads_connected() {
    let io = MockIo::new();
    enable_i2s1(&io, GPLL_HZ).unwrap();
    let fraction = u64::from(io.get(0xfdd2_0140));
    assert_eq!(u64::from(GPLL_HZ / 2) * (fraction >> 16), 12_288_000 * (fraction & 0xffff));
    assert_eq!(io.get(0xfdd2_013c), 0x0401, "fraction of half the GPLL, to the pad too");
    let mclk_hz = enable_pdm(&io, GPLL_HZ);
    assert_eq!(mclk_hz, 297_000_000, "the nominal 300 MHz tap");

    assert_eq!([io.get(0xfdc6_0000), io.get(0xfdc6_0004), io.get(0xfdc6_0008)], [0x1100, 0x1013, 0x1300]);
    assert_eq!([io.get(CRU_RESET_AUDIO), io.get(CRU_RESET_AUDIO_BUS), io.get(CRU_GATE_AUDIO), io.get(CRU_GATE_I2S1)], [0; 4]);

    assert_eq!(exact_fraction(100_000_000, 3_072_000), Ok((96, 3125)));
    // An odd rate has no exact fraction that fits.
    let source_hz = 1_187_999_998 / 2;
    assert_eq!(enable_i2s1(&io, 1_187_999_998), Err(AudioError::ClockRatio { source_hz, target_hz: I2S_MCLK_HZ }));
    assert!(exact_fraction(1_000, 1_000).is_err() && exact_fraction(0, 5).is_err() && exact_fraction(5, 0).is_err());
}

#[test]
fn pdm_configures_the_microphone_path() {
    let io = MockIo::new();
    let config = PdmConfig { mclk_hz: 297_000_000, rate: CaptureRate::Hz48000, mix: MonoMix::Average, interrupt_frames: 64 };
    PdmController::new(&io, config).start().unwrap();
    let clock = io.get(PDM_CLK_CTRL);
    assert_eq!([8, 10, 12, 14].map(|shift| clock >> shift & 3), [1, 0, 2, 3], "input map");
    assert_eq!(clock & 0xff, 1 << 5 | 2, "clock on, fractional divider, 4-fold CIC");
    assert_eq!(io.get(PDM_CTRL0), 0x0a00_036f, "path 0, 48 kHz, 16 bits");
    let fraction = u64::from(io.get(PDM_CTRL1));
    assert_eq!(297_000_000 * (fraction >> 16), 3_072_000 * (fraction & 0xffff));
    assert_eq!(io.get(PDM_FIFO_CTRL), 63 << 8);
    assert!(io.position(PDM_SYSCONFIG, SYSCONFIG_CLEAR) < io.position(PDM_SYSCONFIG, SYSCONFIG_START));

    let slow = PdmConfig { rate: CaptureRate::Hz16000, ..config };
    PdmController::new(&io, slow).start().unwrap();
    let fraction = u64::from(io.get(PDM_CTRL1));
    assert_eq!(297_000_000 * (fraction >> 16), 2_048_000 * (fraction & 0xffff));
    assert_eq!((io.get(PDM_CTRL0) >> 5 & 7, io.get(PDM_CLK_CTRL) & 0xff), (1, 1 << 5 | 1), "8-fold CIC: 16-fold gave 8,003 frames a second");

    io.clears_hang.set(true);
    assert_eq!(PdmController::new(&io, config).start(), Err(AudioError::ClearTimeout));
    io.set(PDM_VERSION, 0);
    let writes = io.writes.borrow().len();
    assert_eq!(PdmController::new(&io, config).start(), Err(AudioError::WrongController { address: 0xfe44_0000, version: 0 }));
    assert_eq!(io.writes.borrow().len(), writes);
}

#[test]
fn pdm_drains_mixes_and_reports_overruns() {
    let io = MockIo::new();
    let config = PdmConfig { mclk_hz: 297_000_000, rate: CaptureRate::Hz16000, mix: MonoMix::Average, interrupt_frames: 64 };
    let ring = PcmRing::<128>::new();
    let (mut mic_in, mut mic_out) = (ring.producer().unwrap(), ring.consumer().unwrap());
    let word = |left: i16, right: i16| u32::from(left as u16) | u32::from(right as u16) << 16;

    for (mix, expected) in [(MonoMix::Average, -1000), (MonoMix::Left, 1000), (MonoMix::Right, -3000)] {
        let mut pdm = PdmController::new(&io, PdmConfig { mix, ..config });
        pdm.start().unwrap();
        io.mic.borrow_mut().extend([word(1000, -3000), word(i16::MIN, i16::MIN), word(i16::MAX, i16::MAX)]);
        assert_eq!(pdm.service(&mut mic_in), 3);
        assert_eq!([mic_out.pop(), mic_out.pop(), mic_out.pop()], [Some(expected), Some(i16::MIN), Some(i16::MAX)]);
        assert_eq!((pdm.service(&mut mic_in), mic_out.pop()), (0, None));
    }

    let mut pdm = PdmController::new(&io, PdmConfig { rate: CaptureRate::Hz48000, ..config });
    pdm.start().unwrap();
    io.mic.borrow_mut().extend([0; 96]);
    pdm.service(&mut mic_in);
    assert_eq!((mic_out.len(), pdm.overruns(), mic_out.lost()), (32, 0, 0), "a third of the frames");
    io.set(PDM_INT_ST, INT_OVERFLOW);
    pdm.service(&mut mic_in);
    pdm.service(&mut mic_in);
    assert_eq!((pdm.overruns(), mic_out.lost()), (1, 1), "counted once and cleared");
    pdm.stop().unwrap();
    assert_eq!((io.get(PDM_SYSCONFIG), io.get(PDM_CLK_CTRL) & CLK_CTRL_CLOCK_ON), (0, 0));
}

#[test]
fn pdm_interrupts_empty_the_fifo_and_a_stuck_line_ends() {
    let io = MockIo::new();
    let ring = PcmRing::<128>::new();
    let (mut mic_in, mut mic_out) = (ring.producer().unwrap(), ring.consumer().unwrap());
    let mut pdm = PdmController::new(&io, PdmConfig { mclk_hz: 297_000_000, rate: CaptureRate::Hz16000, mix: MonoMix::Average, interrupt_frames: 64 });
    pdm.start().unwrap();
    assert_eq!(io.get(PDM_INT_EN), INT_THRESHOLD | INT_OVERFLOW);
    let low = || io.mic.borrow().is_empty() && io.get(PDM_INT_ST) & INT_OVERFLOW == 0;
    // An overflow comes with a full FIFO. Both are gone after one interrupt.
    for (frames, overflow) in [(64, 0), (70, 0), (128, INT_OVERFLOW)] {
        io.mic.borrow_mut().extend((0..frames).map(|_| 0x0007_0007));
        io.set(PDM_INT_ST, overflow);
        assert_eq!((pdm.service_irq(&mut mic_in), low()), (Ok(frames), true));
        assert_eq!((mic_out.len(), mic_out.pop()), (frames, Some(7)));
        mic_out.skip_to_latest(0);
    }
    assert_eq!(pdm.overruns(), 1);

    // A frame now and then does not make it a good line, for either way to serve it.
    let mut stats = MicStats::new();
    for measures in [false, true] {
        let mut serve = || if measures { pdm.measure_irq(&mut stats) } else { pdm.service_irq(&mut mic_in) };
        for n in 0..16 {
            io.mic.borrow_mut().extend((0..n % 2).map(|_| 1));
            assert_eq!(serve(), Ok(n % 2));
        }
        io.mic.borrow_mut().extend([1; 64]);
        assert_eq!(serve(), Ok(64), "a good one starts the count over");
        assert!((0..16).all(|_| serve() == Ok(0)));
        assert_eq!(serve(), Err(AudioError::InterruptStuck));
    }
    // So does a new start.
    (0..16).for_each(|_| _ = pdm.service_irq(&mut mic_in));
    pdm.start().unwrap();
    assert_eq!((pdm.service_irq(&mut mic_in), stats.frames()), (Ok(0), 72));
    pdm.stop().unwrap();
    assert_eq!(io.get(PDM_INT_EN), 0);
}

#[test]
fn pdm_measures_each_channel_ahead_of_the_mix() {
    let io = MockIo::new();
    let ring = PcmRing::<8>::new();
    let mut mic_in = ring.producer().unwrap();
    for (mix, rate) in [(MonoMix::Average, CaptureRate::Hz16000), (MonoMix::Left, CaptureRate::Hz48000)] {
        let mut pdm = PdmController::new(&io, PdmConfig { mclk_hz: 297_000_000, rate, mix, interrupt_frames: 64 });
        pdm.start().unwrap();
        let mut stats = MicStats::new();
        assert_eq!(pdm.service_measured(&mut mic_in, &mut stats), 0);
        assert_eq!((stats.frames(), std::format!("{stats}")), (0, "L=[] R=[]".into()));
        // More than the ring holds, in two parts. Left is in the low half.
        io.mic.borrow_mut().extend([0xfffe_0064, 0x0000_ff9c, 0x8000_0000]);
        assert_eq!(pdm.service_measured(&mut mic_in, &mut stats), 3);
        io.mic.borrow_mut().extend([0x0001_0000; 17]);
        pdm.service_measured(&mut mic_in, &mut stats);
        let expected = "L=[-100..100, nz=2, avg=10] R=[-32768..1, nz=19, avg=1639] L-R=[avg=1649]";
        assert_eq!((stats.frames(), std::format!("{stats}").as_str()), (20, expected), "{mix:?}");
        // 2 * 100^2 + 2^2 + 32768^2 + 17, over 40 samples.
        assert_eq!((stats.mean_square(), stats.peak()), (26_844_046, 32_768));
        io.mic.borrow_mut().extend([0x0003_fffc; 2]);
        let (mut alone, overruns) = (MicStats::new(), pdm.overruns());
        assert_eq!((alone.mean_square(), alone.peak()), (0, 0));
        io.set(PDM_INT_ST, INT_OVERFLOW);
        assert_eq!((pdm.measure(&mut alone), pdm.overruns() - overruns, io.get(PDM_INT_ST)), (2, 1, 0));
        assert_eq!((alone.frames(), alone.mean_square(), alone.peak()), (2, 12, 4));
        // Without them the same frames go by unmeasured.
        io.mic.borrow_mut().push_back(0x7fff_7fff);
        assert_eq!((pdm.service(&mut mic_in), stats.frames()), (1, 20));
    }
}

#[test]
fn decimator_keeps_speech_rejects_aliases_and_never_clips() {
    let run = |input: &[i16]| {
        let mut decimator = Decimator3::new();
        input.iter().filter_map(|s| decimator.push(*s)).collect::<Vec<_>>()
    };
    for hz in [200.0, 1000.0, 4000.0, 6800.0] {
        let out = run(&sine(hz, 48_000.0, 32_767.0, 4800));
        assert_eq!(out.len(), 1600);
        // The same tone at the new rate, by projection: level, and what is not the tone.
        let (mut re, mut im) = (0.0, 0.0);
        let settled = &out[800..];
        for (i, s) in settled.iter().enumerate() {
            let angle = i as f64 * hz / 16_000.0 * core::f64::consts::TAU;
            re += f64::from(*s) * angle.cos();
            im += f64::from(*s) * angle.sin();
        }
        let level = (re * re + im * im).sqrt() * 2.0 / settled.len() as f64;
        let total = settled.iter().map(|s| f64::from(*s).powi(2)).sum::<f64>() * 2.0 / settled.len() as f64;
        assert!((32_300.0..32_767.0).contains(&level), "{hz} Hz comes out at {level}");
        assert!((total - level * level).abs() < total * 1e-4, "{hz} Hz is distorted");
        assert!(peak(settled) < 32_767, "{hz} Hz clips");
    }
    for hz in [9200.0, 12_000.0, 15_000.0, 20_000.0] {
        assert!(peak(&run(&sine(hz, 48_000.0, 32_767.0, 4800))[100..]) < 140, "{hz} Hz folds back");
    }
    // A full-scale square overshoots right after its edges: it saturates there and does not wrap.
    let square: Vec<i16> = (0..4800).map(|i| if i / 200 % 2 == 0 { i16::MAX } else { i16::MIN }).collect();
    for (i, s) in run(&square).iter().enumerate().skip(100) {
        let middle = (3 * i + 2).wrapping_sub(36);
        if (3..197).contains(&(middle % 200)) {
            assert_eq!(*s > 0, square[middle] > 0);
        }
    }
}

#[test]
fn ring_keeps_order_counts_losses_and_has_one_owner_per_end() {
    let ring = PcmRing::<8>::new();
    let mut producer = ring.producer().unwrap();
    let mut consumer = ring.consumer().unwrap();
    assert!(ring.producer().is_none() && ring.consumer().is_none());
    for round in 0..5i16 {
        assert_eq!(producer.push((0..6).map(|i| round * 10 + i)), 6);
        let mut got = [0; 6];
        assert!(!consumer.read_exact(7, |_, _| unreachable!()));
        assert!(consumer.read_exact(6, |i, s| got[i] = s));
        assert_eq!(got, core::array::from_fn(|i| round * 10 + i as i16));
    }
    assert_eq!(producer.push(0..12), 8, "the older samples stay");
    assert_eq!((consumer.lost(), producer.free()), (4, 0));
    assert_eq!(consumer.skip_to_latest(2), 6);
    assert_eq!([consumer.pop(), consumer.pop(), consumer.pop()], [Some(6), Some(7), None]);
    assert!(consumer.take_gap(), "the reader skipped some");
    // A gap shows with the first sample after it, not before. The first one is the overflow above.
    producer.push(0..3);
    producer.note_lost(1);
    assert_eq!(producer.push(3..10), 5);
    let gaps = core::array::from_fn(|_| (consumer.pop().unwrap(), consumer.take_gap()));
    assert_eq!(gaps, [(0, true), (1, false), (2, false), (3, true), (4, false), (5, false), (6, false), (7, false)]);
    producer.push(20..22);
    assert_eq!((consumer.pop(), consumer.take_gap()), (Some(20), true));
    assert_eq!((consumer.pop(), consumer.take_gap()), (Some(21), false));
    drop((producer, consumer));
    assert!(ring.producer().is_some() && ring.consumer().is_some());
}

#[test]
fn ring_crosses_threads() {
    static RING: PcmRing<64> = PcmRing::new();
    let writer = std::thread::spawn(|| {
        let mut producer = RING.producer().unwrap();
        for sample in 0..20_000 {
            while producer.free() == 0 {
                std::thread::yield_now();
            }
            producer.push(core::iter::once(sample));
        }
    });
    let mut consumer = RING.consumer().unwrap();
    for expected in 0..20_000 {
        let sample = loop {
            match consumer.pop() {
                Some(sample) => break sample,
                None => std::thread::yield_now(),
            }
        };
        assert_eq!(sample, expected);
    }
    writer.join().unwrap();
}

#[test]
fn i2s_runs_at_48_khz_from_the_master_clock() {
    let io = MockIo::new();
    I2sController::new(&io).start().unwrap();
    let (divider, frame) = (io.get(I2S_CLKDIV), io.get(I2S_CKR));
    for shift in [0, 8] {
        let sclk = I2S_MCLK_HZ / ((divider >> shift & 0xff) + 1);
        assert_eq!((sclk, sclk / ((frame >> shift & 0xff) + 1)), (3_072_000, 48_000));
    }
    assert_eq!(frame >> 27, 0b00010, "master, both directions on the transmitter's LRCK");
    assert_eq!(io.get(I2S_TXCR), 0x7200_000f, "16-bit stereo I2S");
    assert_eq!(io.play(32), [0; 32], "starts with silence");
    // Stop, clear, configure, fill, start. The same values as the stock system's.
    let mut expected = std::vec![
        (0xfe41_001c, 0),
        (0xfe41_0020, 3),
        (0xfe41_0000, 0x7200_000f),
        (0xfe41_0008, 0x1000_3f3f),
        (0xfe41_0038, 0x0303),
        (0xfe41_0010, 0),
        (0xfe41_0014, 0x01f0_0107),
    ];
    expected.extend([(0xfe41_0024, 0); 32]);
    expected.push((0xfe41_001c, 1));
    assert_eq!(*io.writes.borrow(), expected);

    io.set(I2S_VERSION, 1);
    assert_eq!(I2sController::new(&io).start(), Err(AudioError::WrongController { address: 0xfe41_0000, version: 1 }));
}

#[test]
fn speaker_ramps_interpolates_and_falls_silent_without_replay() {
    let io = MockIo::new();
    let active = AtomicBool::new(true);
    let ring = PcmRing::<1024>::new();
    let mut speech = ring.producer().unwrap();
    let mut path = SpeakerPath::new(ring.consumer().unwrap(), &active, 320);
    let mut i2s = I2sController::new(&io);
    i2s.start().unwrap();
    let run = |i2s: &mut I2sController<&MockIo>, path: &mut SpeakerPath<'_, 1024>, frames: usize| {
        let mut played = Vec::new();
        for _ in 0..frames / 16 {
            played.extend(io.play(16));
            assert_eq!(i2s.service(path), Ok(16));
        }
        played
    };

    // Muted: speech goes by unheard.
    speech.push([8000; 640].into_iter());
    assert_eq!(peak(&run(&mut i2s, &mut path, 2400)), 0);
    assert!(path.is_silent() && speech.is_empty() && !active.load(Ordering::Relaxed));
    assert_eq!(path.starved(), 0);

    path.set_muted(false);
    speech.push([9000; 640].into_iter());
    let played = run(&mut i2s, &mut path, 1024);
    assert!(active.load(Ordering::Relaxed) && !path.is_silent());
    assert_eq!(i2s.stop(&path), Err(AudioError::StillAudible));
    assert_eq!(peak(&played), 9000);
    assert!(largest_step(&played) <= 9000 / i32::from(RAMP_STEPS) + 1 + 9000 / 3 / 64, "starts without a click");

    // The speech ends. It fades out over 5.3 ms, then only zeros, however long it takes.
    let played = run(&mut i2s, &mut path, 4096);
    let last = played.iter().rposition(|s| *s != 0).unwrap();
    assert!((896..1300).contains(&last), "silent after {last} frames");
    assert!(largest_step(&played) <= 9000 / i32::from(RAMP_STEPS) + 1);
    assert!(path.is_silent() && !active.load(Ordering::Relaxed));

    // Mute in the middle of a tone.
    speech.push(sine(440.0, 16_000.0, 9000.0, 960).into_iter());
    let before = run(&mut i2s, &mut path, 1600);
    path.set_muted(true);
    let after = run(&mut i2s, &mut path, 640);
    assert!(peak(&before[1000..]) > 8500 && !after.is_empty());
    assert!(largest_step(&before[1000..]).max(largest_step(&after)) < 600, "no step beyond the tone's own");
    assert_eq!(peak(&after[300..]), 0);
    assert_eq!(i2s.stop(&path), Ok(()));
}

#[test]
fn speech_that_came_while_muted_never_plays() {
    let active = AtomicBool::new(false);
    let ring = PcmRing::<1024>::new();
    let mut speech = ring.producer().unwrap();
    let mut path = SpeakerPath::new(ring.consumer().unwrap(), &active, 480);
    let render = |path: &mut SpeakerPath<'_, 1024>, frames: usize| {
        let mut out = std::vec![0; frames];
        path.render(&mut out);
        out.iter().map(|frame| *frame as u16 as i16).collect::<Vec<_>>()
    };
    // One frame, less than the prebuffer, arrives before a render, and one right before the unmute.
    speech.push([8000; 320].into_iter());
    render(&mut path, 32);
    assert!(speech.is_empty());
    speech.push([8000; 320].into_iter());
    path.set_muted(false);
    assert_eq!(peak(&render(&mut path, 4800)), 0);

    // Speech plays, and runs out while the mute fades: not starved, and what comes then is dropped.
    speech.push([500; 480].into_iter());
    assert_eq!(peak(&render(&mut path, 1380)), 500);
    path.set_muted(true);
    render(&mut path, 100);
    speech.push([8000; 320].into_iter());
    assert!(peak(&render(&mut path, 600)) <= 500);
    path.set_muted(false);
    assert_eq!((peak(&render(&mut path, 4800)), path.starved()), (0, 0));
    speech.push([700; 480].into_iter());
    assert_eq!(peak(&render(&mut path, 1200)), 700, "new speech plays");

    // A mute shorter than its fade: what came meanwhile plays neither in the fade nor after it.
    for fade in [0, 30, 200] {
        render(&mut path, 1200);
        speech.push([500; 480].into_iter());
        assert_eq!(peak(&render(&mut path, 1380)), 500);
        path.set_muted(true);
        speech.push([8000; 320].into_iter());
        assert!(peak(&render(&mut path, fade)) <= 500);
        path.set_muted(false);
        assert!(peak(&render(&mut path, 4800)) <= 500);
        speech.push([700; 480].into_iter());
        assert_eq!(peak(&render(&mut path, 1200)), 700);
    }
}

#[test]
fn a_fifo_underrun_restarts_with_silence_and_a_ramp() {
    let io = MockIo::new();
    let active = AtomicBool::new(false);
    let ring = PcmRing::<4096>::new();
    let mut speech = ring.producer().unwrap();
    let mut path = SpeakerPath::new(ring.consumer().unwrap(), &active, 320);
    let mut i2s = I2sController::new(&io);
    i2s.start().unwrap();
    path.set_muted(false);
    speech.push([9000; 4096].into_iter());
    for _ in 0..40 {
        io.play(32);
        i2s.service(&mut path).unwrap();
    }
    assert_eq!(peak(&io.play(32)), 9000);

    io.set(I2S_INTSR, INTSR_TX_UNDERRUN);
    io.clears_hang.set(true);
    assert_eq!(i2s.service(&mut path), Err(AudioError::ClearTimeout));
    assert_eq!((io.get(I2S_XFER), i2s.underruns()), (0, 0), "stands still");
    io.clears_hang.set(false);
    io.writes.borrow_mut().clear();
    assert_eq!(i2s.service(&mut path), Ok(0));
    assert!(io.position(I2S_XFER, 0) < io.position(I2S_CLR, CLR_TX_RX));
    assert!(io.position(I2S_CLR, CLR_TX_RX) < io.position(I2S_XFER, XFER_TX));
    let mut played = Vec::new();
    for _ in 0..12 {
        played.extend(io.play(32));
        i2s.service(&mut path).unwrap();
    }
    assert_eq!((peak(&played[..32]), peak(&played), i2s.underruns()), (0, 9000, 1));
    assert!(largest_step(&played) <= 9000 / i32::from(RAMP_STEPS) + 1);
}

#[test]
fn a_failed_restart_is_finished_before_speech_goes_on() {
    let io = MockIo::new();
    let active = AtomicBool::new(false);
    let ring = PcmRing::<4096>::new();
    let mut speech = ring.producer().unwrap();
    let mut path = SpeakerPath::new(ring.consumer().unwrap(), &active, 320);
    let mut i2s = I2sController::new(&io);
    i2s.start().unwrap();
    path.set_muted(false);
    speech.push([9000; 4096].into_iter());
    for _ in 0..40 {
        io.play(32);
        i2s.service(&mut path).unwrap();
    }
    assert!(active.load(Ordering::Relaxed));

    let queued = speech.len();
    io.play(32);
    io.set(I2S_INTSR, INTSR_TX_UNDERRUN);
    io.clears_hang.set(true);
    assert_eq!(i2s.service(&mut path), Err(AudioError::ClearTimeout));
    assert!(!active.load(Ordering::Relaxed), "a stopped transmitter plays nothing");
    // The interrupt's state clears on its own. The transmitter still stands.
    io.set(I2S_INTSR, 0);
    assert_eq!(i2s.service(&mut path), Err(AudioError::ClearTimeout));
    io.clears_hang.set(false);
    assert_eq!(i2s.service(&mut path), Ok(0));
    assert_eq!((io.get(I2S_XFER), i2s.underruns(), speech.len()), (XFER_TX, 1, queued), "no speech was spent");
    assert_eq!(io.play(32), [0; 32]);
    assert_eq!(i2s.service(&mut path), Ok(32));
    assert_eq!(i2s.underruns(), 1);
}

#[test]
fn an_interrupt_leaves_the_line_low_or_gives_up() {
    let io = MockIo::new();
    let active = AtomicBool::new(false);
    let ring = PcmRing::<1024>::new();
    let mut path = SpeakerPath::new(ring.consumer().unwrap(), &active, 320);
    let mut i2s = I2sController::new(&io);
    i2s.start().unwrap();
    // The threshold is 16: at that level the line is up, and a refill takes it above.
    let threshold = io.get(I2S_INTCR) >> INTCR_TX_THRESHOLD_SHIFT & 0x1f;
    for left in [16, 1, 0] {
        io.play(32 - left);
        assert!(io.read32(I2S_TXFIFOLR) <= threshold);
        assert_eq!(i2s.service_irq(&mut path), Ok(32 - left));
        assert_eq!(io.read32(I2S_TXFIFOLR), 32);
    }
    // A block that raises the line one frame early is in order, however long it goes on.
    for _ in 0..100 {
        io.play(15);
        assert_eq!(i2s.service_irq(&mut path), Ok(15));
    }
    // An underrun is cleared, not only refilled.
    io.play(32);
    io.set(I2S_INTSR, INTSR_TX_UNDERRUN);
    assert_eq!(i2s.service_irq(&mut path), Ok(0));
    assert_eq!((io.get(I2S_INTSR), io.read32(I2S_TXFIFOLR), io.get(I2S_XFER), i2s.underruns()), (0, 32, XFER_TX, 1));

    // A line that is up for no reason. One good refill, and the count starts again.
    for _ in 0..15 {
        assert_eq!(i2s.service_irq(&mut path), Ok(0));
    }
    io.play(16);
    assert_eq!(i2s.service_irq(&mut path), Ok(16));
    // The FIFO plays on meanwhile, which does not make it a good one.
    for n in 0..16 {
        io.play(n % 2);
        assert_eq!(i2s.service_irq(&mut path), Ok(n % 2));
    }
    io.play(1);
    assert_eq!(i2s.service_irq(&mut path), Err(AudioError::InterruptStuck));

    // A FIFO that takes frames and never fills, and a transmitter that always runs dry.
    io.speaker.borrow_mut().clear();
    io.leaks.set(true);
    for is_dry in [false, true] {
        let mut calls = 0;
        let error = loop {
            io.set(I2S_INTSR, if is_dry { INTSR_TX_UNDERRUN } else { 0 });
            calls += 1;
            match i2s.service_irq(&mut path) {
                Ok(_) => assert!(calls < 100),
                Err(e) => break e,
            }
        };
        assert_eq!((error, calls), (AudioError::InterruptStuck, 17));
    }
}

#[test]
fn held_speech_waits_and_flushed_speech_is_gone() {
    let active = AtomicBool::new(false);
    let ring = PcmRing::<2048>::new();
    let mut speech = ring.producer().unwrap();
    let mut path = SpeakerPath::new(ring.consumer().unwrap(), &active, 480);
    let render = |path: &mut SpeakerPath<'_, 2048>, frames: usize| {
        let mut out = std::vec![0; frames];
        path.render(&mut out);
        out.iter().map(|frame| *frame as u16 as i16).collect::<Vec<_>>()
    };
    // The output opens for 100 ms. Not one sample of the speech is spent meanwhile.
    path.hold();
    speech.push([500; 640].into_iter());
    assert_eq!(peak(&render(&mut path, 4800)), 0);
    assert!(path.is_silent() && path.has_queued() && speech.len() == 640);
    path.release();
    let played = render(&mut path, 2400);
    let heard = played.iter().filter(|sample| **sample != 0).count();
    assert!((1900..=1920 + 260).contains(&heard), "all 40 ms: {heard}");
    assert!(!path.has_queued() && largest_step(&played) < 20);

    // A hold in the middle of a word fades, and the rest of the word waits.
    speech.push([500; 1280].into_iter());
    assert_eq!(peak(&render(&mut path, 1600)), 500);
    path.hold();
    let faded = render(&mut path, 600);
    assert!(largest_step(&faded) < 5 && faded[260..] == [0; 340] && path.is_silent());
    let left = speech.len();
    render(&mut path, 600);
    assert!(left > 500 && speech.len() == left);
    path.release();
    assert_eq!(peak(&render(&mut path, 600)), 500);

    // Flushed in the middle of a word, with the next word right behind it: a fade, and then all of that.
    speech.flush();
    speech.push((0..640).map(|_| -700));
    assert!(path.has_queued());
    let played = render(&mut path, 4800);
    assert!(largest_step(&played) < 10, "{}", largest_step(&played));
    let (old, new) = (played.iter().filter(|s| **s > 0).count(), played.iter().filter(|s| **s < 0).count());
    assert!(old <= 260 && (1900..=1920 + 260).contains(&new), "{old} {new}");
    assert!(path.is_finished());

    // While held, and ahead of anything played.
    path.hold();
    speech.push([500; 600].into_iter());
    speech.flush();
    assert!(!path.has_queued());
    speech.push([300; 480].into_iter());
    assert!(path.has_queued());
    path.release();
    assert_eq!(peak(&render(&mut path, 2400)), 300);
}

#[test]
fn a_flush_makes_room_while_nothing_plays() {
    let active = AtomicBool::new(false);
    let ring = PcmRing::<2048>::new();
    let mut speech = ring.producer().unwrap();
    let mut path = SpeakerPath::new(ring.consumer().unwrap(), &active, 480);
    // At rest, a look at the queue does it. While the output opens, the next interrupt does.
    let looks: [fn(&mut SpeakerPath<'_, 2048>); 2] = [|path| assert!(!path.has_queued()), |path| path.render(&mut [0; 16])];
    for look in looks {
        path.hold();
        assert_eq!(speech.push([500; 2048].into_iter()), 2048);
        path.render(&mut [0; 16]);
        assert_eq!(speech.free(), 0);
        speech.flush();
        look(&mut path);
        assert_eq!(speech.push([300; 480].into_iter()), 480);
        assert!(path.has_queued());
        path.release();
        let mut out = [0; 2400];
        path.render(&mut out);
        let played = out.map(|frame| frame as u16 as i16);
        let heard = played.iter().filter(|sample| **sample != 0).count();
        assert!(peak(&played) == 300 && (1400..=1440 + 260).contains(&heard), "only the new word, and all of it: {heard}");
        assert!(path.is_finished());
    }

    // A flush that a drop has covered does not come back.
    path.hold();
    speech.push([500; 600].into_iter());
    speech.flush();
    path.drop_queued();
    speech.push([500; 600].into_iter());
    assert!(path.has_queued() && speech.len() == 600);

    // What arrives once the answer is given is not dropped with the rest.
    path.drop_queued_if(|| false);
    assert_eq!(speech.len(), 600);
    path.drop_queued_if(|| speech.push([300; 480].into_iter()) == 480);
    assert_eq!(speech.len(), 480);
}

#[test]
fn upsampler_draws_straight_lines_and_a_short_word_still_plays() {
    let active = AtomicBool::new(false);
    let ring = PcmRing::<1024>::new();
    let mut speech = ring.producer().unwrap();
    let mut path = SpeakerPath::new(ring.consumer().unwrap(), &active, 480);
    path.set_muted(false);
    // Less than the prebuffer: it plays once it has waited that long.
    speech.push((0..200).map(|i| i * 30 - 3000));
    let mut out = [0; 480 * 3];
    path.render(&mut out);
    assert!(out[..477 * 3].iter().all(|frame| *frame == 0));
    let mut out = [0; 200 * 3];
    path.render(&mut out);
    let steady: Vec<i32> = out[270..590].iter().map(|frame| i32::from(*frame as u16 as i16)).collect();
    assert!(steady.windows(2).all(|w| w[1] - w[0] == 10), "30 per input sample is 10 per output frame");
    // Full scale both ways stays in range.
    assert_eq!([0, 1, 2, 3].map(|phase| crate::dsp::interpolate3(i16::MIN, i16::MAX, phase)), [i16::MIN, -10923, 10922, i16::MAX]);
    assert!((3..=u8::MAX).all(|phase| crate::dsp::interpolate3(i16::MIN, i16::MAX, phase) == i16::MAX));
}

#[test]
fn frames_round_trip_with_the_echo_flag_and_gap_flag() {
    let mic_ring = PcmRing::<2048>::new();
    let speaker_ring = PcmRing::<2048>::new();
    let (mut mic_in, mut mic_out) = (mic_ring.producer().unwrap(), mic_ring.consumer().unwrap());
    let (mut speaker_in, mut speaker_out) = (speaker_ring.producer().unwrap(), speaker_ring.consumer().unwrap());
    let (mut robot, mut desktop) = (AudioDuplexFramer::new(), AudioDuplexFramer::new());
    let mut frame = [0; FRAME_BYTES];
    assert_eq!(FRAME_BYTES - HEADER_BYTES, 640);

    mic_in.push(0..319);
    assert!(!robot.pack_mic(&mut mic_out, false, &mut frame), "not a whole frame yet");
    mic_in.push(319..1000);
    // Lost in the fourth frame, with three whole ones still waiting.
    mic_in.note_lost(1);
    mic_in.push(1000..1600);
    // Active at a frame's start or at its end marks the frame.
    let active = [false, true, false, false, false];
    let marked = [false, true, true, false, false];
    for i in 0..5 {
        assert!(robot.pack_mic(&mut mic_out, active[i], &mut frame));
        assert_eq!(frame[1] & FLAG_SPEAKER_ACTIVE != 0, marked[i]);
        assert_eq!(frame[1] & FLAG_GAP != 0, i == 3);
        assert_eq!(frame[4..8], (i as u32).to_le_bytes());
        assert_eq!(desktop.unpack_speaker(&frame, &mut speaker_in), Ok(SpeakerPush::Queued { lost: 0 }));
    }
    assert!((0..1600).all(|expected| speaker_out.pop() == Some(expected)));

    for bad in [&frame[..FRAME_BYTES - 1], &frame[..4], &[]] {
        assert_eq!(desktop.unpack_speaker(bad, &mut speaker_in), Err(AudioError::BadFrame));
    }
    for (at, value) in [(0, 9), (2, 0)] {
        let mut bad = frame;
        bad[at] = value;
        assert_eq!(desktop.unpack_speaker(&bad, &mut speaker_in), Err(AudioError::BadFrame));
    }
}

/// A speaker frame of one level.
fn speaker_frame(sequence: u32) -> [u8; FRAME_BYTES] {
    let mut bytes = [0; FRAME_BYTES];
    bytes[0] = 1;
    bytes[2..4].copy_from_slice(&320u16.to_le_bytes());
    bytes[4..8].copy_from_slice(&sequence.to_le_bytes());
    bytes[8..].chunks_exact_mut(2).for_each(|s| s.copy_from_slice(&6400i16.to_le_bytes()));
    bytes
}

#[test]
fn a_delayed_old_frame_does_not_undo_a_restart() {
    let ring = PcmRing::<4096>::new();
    let (mut input, mut output) = (ring.producer().unwrap(), ring.consumer().unwrap());
    let mut framer = AudioDuplexFramer::new();
    let mut queued = |sequences: &[u32]| {
        let mut queued = Vec::new();
        for &sequence in sequences {
            output.skip_to_latest(0);
            match framer.unpack_speaker(&speaker_frame(sequence), &mut input).unwrap() {
                SpeakerPush::Queued { lost } => queued.push((sequence, lost)),
                push => assert_eq!(push, SpeakerPush::Late),
            }
        }
        queued
    };
    assert_eq!(queued(&[1000, 0, 1, 2, 3, 4, 1000, 5, 6, 7, 8]), [(1000, 0), (4, 0), (5, 0), (6, 0), (7, 0), (8, 0)]);
    // Also one that never arrived before the restart, and a repeated one. A real loss still counts.
    assert_eq!(queued(&[1003, 9, 900, 900, 10, 40]), [(9, 0), (10, 0), (40, 29)]);
    // A long outage of the new stream ends with a run, and past the old stream's end at once.
    assert_eq!(queued(&[500, 501, 502, 503, 504, 505]), [(504, 463), (505, 0)]);
    // After a second restart the first stream is still known.
    assert_eq!(queued(&[0, 1, 2, 3, 4, 1000, 505, 5]), [(4, 0), (5, 0)]);
    assert_eq!(queued(&[2000, 2001]), [(2000, 1994), (2001, 0)]);
}

#[test]
fn lost_speaker_frames_become_silence_with_soft_edges() {
    let ring = PcmRing::<4096>::new();
    let (mut input, mut output) = (ring.producer().unwrap(), ring.consumer().unwrap());
    let mut framer = AudioDuplexFramer::new();
    let mut push = |sequence, input: &mut Producer<'_, 4096>| framer.unpack_speaker(&speaker_frame(sequence), input).unwrap();

    // The sequence number may wrap.
    assert_eq!(push(u32::MAX, &mut input), SpeakerPush::Queued { lost: 0 });
    assert_eq!(push(2, &mut input), SpeakerPush::Queued { lost: 2 });
    assert_eq!(push(1, &mut input), SpeakerPush::Late);
    assert_eq!(push(2, &mut input), SpeakerPush::Late);
    let mut heard = Vec::new();
    while let Some(sample) = output.pop() {
        heard.push(sample);
    }
    assert_eq!(heard.len(), 4 * 320, "the timing holds");
    assert!(heard[320 + 32..3 * 320].iter().all(|s| *s == 0) && heard[3 * 320 + 32..].iter().all(|s| *s == 6400));
    assert!(largest_step(&heard) <= 200);

    // The queue ran dry during the gap: no more silence on top.
    assert_eq!(push(5, &mut input), SpeakerPush::Queued { lost: 2 });
    assert_eq!(output.len(), 320);
    // A long gap is shortened.
    assert_eq!(push(1000, &mut input), SpeakerPush::Queued { lost: 994 });
    assert_eq!(output.len(), 320 + 5 * 320 + 320);
    // Old frames that the network held back are no new start, one by one or between new ones.
    for old in [7, 8, 9, 10] {
        assert_eq!(push(old, &mut input), SpeakerPush::Late);
    }
    assert_eq!(push(1001, &mut input), SpeakerPush::Queued { lost: 0 });
    for old in [11, 12, 300, 500, 501, 0] {
        assert_eq!(push(old, &mut input), SpeakerPush::Late);
    }
    assert_eq!(output.len(), 8 * 320);
    // A sender that did start again is believed after five frames in sequence, duplicates aside.
    for sequence in [1, 1, 2, 3] {
        assert_eq!(push(sequence, &mut input), SpeakerPush::Late);
    }
    for sequence in 4..8 {
        assert_eq!(push(sequence, &mut input), SpeakerPush::Queued { lost: 0 });
    }
    // 4096 samples hold twelve frames.
    assert_eq!(push(8, &mut input), SpeakerPush::Full);
    assert_eq!(output.skip_to_latest(0), 12 * 320);
    assert_eq!(push(8, &mut input), SpeakerPush::Queued { lost: 0 }, "the refused frame can come again");
    // Also if it is the one that completes the run.
    let mut sequence = 2000;
    while push(sequence, &mut input) != SpeakerPush::Full {
        sequence += 1;
    }
    for sequence in 100..104 {
        assert_eq!(push(sequence, &mut input), SpeakerPush::Late);
    }
    assert_eq!(push(104, &mut input), SpeakerPush::Full);
    output.skip_to_latest(0);
    assert_eq!(push(104, &mut input), SpeakerPush::Queued { lost: 0 });
}

#[test]
fn the_speaker_starts_drains_and_stops_without_a_pop() {
    let io = live_board();
    let mut bus = BoardI2c { io: &io, chip: MockI2c::new() };
    let active = AtomicBool::new(false);
    let ring = PcmRing::<1024>::new();
    let mut music = ring.producer().unwrap();
    let mut path = SpeakerPath::with_rate(ring.consumer().unwrap(), &active, 64, SourceRate::Hz48000);
    let mut speaker = SpeakerOutput::with_verified_polarity(&io, &mut bus, AmpPolarity::ActiveHigh);
    speaker.start(GPLL_HZ, DacGain::default(), &mut path).unwrap();
    assert_eq!(speaker.amplifier_state(), AmpState::On);
    let setup_underruns = speaker.underruns();

    // The gain reaches its top within the zeros, so the wire carries the samples unchanged.
    let samples = sine(440.0, 48_000.0, 300.0, 700);
    music.push([0; 256].into_iter());
    music.push(samples.iter().copied());
    speaker.drain(&mut path).unwrap();
    assert!(path.is_finished());
    let heard = io.heard.take();
    // The fade that follows the queue takes 1/256 off its last sample.
    let (last, exact) = samples.split_last().unwrap();
    let played = heard.windows(samples.len()).find(|window| window.starts_with(exact)).expect("every sample, in order");
    assert!(i32::from(*last).abs_diff(played[exact.len()].into()) <= 2);

    // Stopped in the middle of a tone.
    music.push(sine(440.0, 48_000.0, 3000.0, 1024).into_iter());
    for _ in 0..40 {
        io.delay_us(250);
        speaker.service(&mut path).unwrap();
    }
    assert!(active.load(Ordering::Relaxed));
    speaker.stop(&mut path).unwrap();
    assert_eq!(speaker.underruns(), setup_underruns, "the FIFO never ran dry in front of an open amplifier");
    let heard = io.heard.take();
    assert!(peak(&heard) > 2900 && largest_step(&heard) < 200);
    assert_eq!(peak(&heard[heard.len() - 32..]), 0, "silent before the amplifier goes off");
    assert!(!active.load(Ordering::Relaxed) && speaker.amplifier_state() == AmpState::Off);

    let on = (GPIO1_DATA_L, hiword(PIN_AMP, PIN_AMP));
    let off = (GPIO1_DATA_L, hiword(PIN_AMP, 0));
    let writes = io.writes.borrow();
    let is_codec = |write: &(u64, u32)| write.0 & CODEC_LOG != 0;
    let (first_on, last_off) = (writes.iter().position(|w| *w == on).unwrap(), writes.iter().rposition(|w| *w == off).unwrap());
    assert_eq!(writes[0], off, "off before anything else");
    assert_eq!(writes[..first_on].iter().rfind(|w| is_codec(w)), Some(&(CODEC_LOG | 0x38, 0xa0)), "on only after the codec's unmute");
    assert!(!writes[first_on..last_off].iter().any(is_codec), "no codec change that the amplifier could hear");
    assert_eq!(writes[last_off..].iter().find(|w| is_codec(w)), Some(&(CODEC_LOG | 0x38, 0xa1)), "the mute follows the amplifier");
    let (muted, halted) = (writes.iter().rposition(is_codec).unwrap(), writes.iter().rposition(|w| *w == (I2S_XFER, 0)).unwrap());
    assert!(last_off < muted && muted < halted, "the codec's frames stop last");
    drop(writes);

    // Off is off, and it starts again.
    let count = io.writes.borrow().len();
    speaker.stop(&mut path).unwrap();
    assert_eq!(io.writes.borrow().len(), count);
    speaker.start(GPLL_HZ, DacGain::default(), &mut path).unwrap();
    assert_eq!(speaker.amplifier_state(), AmpState::On);
}

#[test]
fn a_dead_transmitter_cannot_hold_up_the_stop() {
    let io = live_board();
    let mut bus = BoardI2c { io: &io, chip: MockI2c::new() };
    let active = AtomicBool::new(false);
    let ring = PcmRing::<1024>::new();
    let mut path = SpeakerPath::new(ring.consumer().unwrap(), &active, 320);
    let mut speaker = SpeakerOutput::with_verified_polarity(&io, &mut bus, AmpPolarity::ActiveHigh);
    speaker.start(GPLL_HZ, DacGain::default(), &mut path).unwrap();
    ring.producer().unwrap().push([3000; 1024].into_iter());
    for _ in 0..80 {
        io.delay_us(250);
        speaker.service(&mut path).unwrap();
    }
    assert!(!path.is_silent());

    io.wire.set(false);
    assert_eq!(speaker.drain(&mut path), Err(AudioError::DrainTimeout));
    assert_eq!(speaker.stop(&mut path), Err(AudioError::DrainTimeout));
    assert_eq!((speaker.amplifier_state(), io.get(GPIO1_DATA_L), io.get(I2S_XFER)), (AmpState::Off, 0, 0));
    assert!(path.is_silent() && !active.load(Ordering::Relaxed));
    drop(speaker);
    assert_eq!([0x38, 0x31, 0x3d, 0x2f].map(|reg| bus.chip.regs[reg]), [0xa1, 0xff, 0xe0, 0x07]);
}

#[test]
fn a_stalled_fifo_fails_the_start_and_the_stop() {
    let io = live_board();
    let mut bus = BoardI2c { io: &io, chip: MockI2c::new() };
    let active = AtomicBool::new(false);
    let ring = PcmRing::<256>::new();
    let mut path = SpeakerPath::new(ring.consumer().unwrap(), &active, 64);
    let mut speaker = SpeakerOutput::with_verified_polarity(&io, &mut bus, AmpPolarity::ActiveHigh);
    let on = (GPIO1_DATA_L, hiword(PIN_AMP, PIN_AMP));
    // The FIFO stays full, and no underrun says so.
    io.wire.set(false);
    assert_eq!(speaker.start(GPLL_HZ, DacGain::default(), &mut path), Err(AudioError::TransmitterStalled));
    assert!(!io.writes.borrow().contains(&on));
    assert_eq!((speaker.underruns(), io.get(I2S_XFER)), (0, 0));
    assert_eq!(speaker.stop(&mut path), Ok(()), "off already");

    // Nothing is queued and the path is silent, but the last frames never leave the FIFO.
    io.wire.set(true);
    speaker.start(GPLL_HZ, DacGain::default(), &mut path).unwrap();
    io.wire.set(false);
    assert!(path.is_finished());
    assert_eq!(speaker.drain(&mut path), Err(AudioError::DrainTimeout));
    assert_eq!(speaker.stop(&mut path), Err(AudioError::DrainTimeout));
    assert_eq!((io.get(GPIO1_DATA_L), io.get(I2S_XFER)), (0, 0));
    drop(speaker);
    assert_eq!([0x38, 0x31, 0x3d, 0x2f].map(|reg| bus.chip.regs[reg]), [0xa1, 0xff, 0xe0, 0x07]);
}

#[test]
fn a_transmitter_that_stalls_late_fails_the_start() {
    let active = AtomicBool::new(false);
    let start = |stalls_at_us| {
        let io = live_board();
        io.stalls_at_us.set(stalls_at_us);
        let ring = PcmRing::<256>::new();
        let mut path = SpeakerPath::new(ring.consumer().unwrap(), &active, 64);
        let mut bus = BoardI2c { io: &io, chip: MockI2c::new() };
        let mut speaker = SpeakerOutput::with_verified_polarity(&io, &mut bus, AmpPolarity::ActiveHigh);
        let result = speaker.start(GPLL_HZ, DacGain::default(), &mut path);
        let opened = io.writes.borrow().contains(&(GPIO1_DATA_L, hiword(PIN_AMP, PIN_AMP)));
        if result.is_err() {
            assert_eq!((speaker.amplifier_state(), io.get(GPIO1_DATA_L), io.get(I2S_XFER)), (AmpState::Off, 0, 0));
            assert!(path.is_silent());
        }
        (result, opened, io.now_us.get())
    };
    let (result, opened, end) = start(None);
    assert_eq!((result, opened), (Ok(()), true));
    // The start ends with 50 ms for the codec, the amplifier's start, and 50 ms more.
    for before_the_end_of_a_settle in [20_000, 3_000] {
        for (settle_end, opened) in [(end - 50_000, false), (end, true)] {
            let (result, was_opened, _) = start(Some(settle_end - before_the_end_of_a_settle));
            assert_eq!((result, was_opened), (Err(AudioError::TransmitterStalled), opened), "{before_the_end_of_a_settle} us");
        }
    }
}

#[test]
fn an_underrun_recovers_behind_a_closed_amplifier() {
    let io = live_board();
    let mut bus = BoardI2c { io: &io, chip: MockI2c::new() };
    let active = AtomicBool::new(false);
    let ring = PcmRing::<8192>::new();
    let mut path = SpeakerPath::with_rate(ring.consumer().unwrap(), &active, 64, SourceRate::Hz48000);
    let mut speaker = SpeakerOutput::with_verified_polarity(&io, &mut bus, AmpPolarity::ActiveHigh);
    speaker.start(GPLL_HZ, DacGain::default(), &mut path).unwrap();
    let setup_underruns = speaker.underruns();
    ring.producer().unwrap().push([3000; 8192].into_iter());
    let feed = |speaker: &mut SpeakerOutput<_, _>, path: &mut SpeakerPath<'_, 8192>, times: usize| {
        for _ in 0..times {
            io.delay_us(250);
            speaker.service(path).unwrap();
        }
    };
    feed(&mut speaker, &mut path, 80);
    assert_eq!(peak(&io.heard.take()), 3000);

    // Serviced too late, and then the transmitter does not clear.
    io.delay_us(1_000);
    io.heard.borrow_mut().clear();
    io.writes.borrow_mut().clear();
    io.clears_hang.set(true);
    for _ in 0..2 {
        assert_eq!(speaker.service(&mut path), Err(AudioError::ClearTimeout));
        assert_eq!((speaker.amplifier_state(), io.get(GPIO1_DATA_L), io.get(I2S_XFER)), (AmpState::Off, 0, 0));
    }
    assert!(io.position(GPIO1_DATA_L, hiword(PIN_AMP, 0)) < io.position(I2S_XFER, 0), "the amplifier first");
    assert!(!active.load(Ordering::Relaxed));

    io.clears_hang.set(false);
    speaker.service(&mut path).unwrap();
    feed(&mut speaker, &mut path, 38);
    assert_eq!(speaker.amplifier_state(), AmpState::Off, "9.5 ms");
    feed(&mut speaker, &mut path, 4);
    assert_eq!(speaker.amplifier_state(), AmpState::On);
    feed(&mut speaker, &mut path, 240);
    let heard = io.heard.take();
    let first = heard.iter().position(|sample| *sample != 0).unwrap();
    assert!(first >= 2400 && peak(&heard) == 3000, "50 ms of silence, then the rest: {first}");
    assert!(largest_step(&heard) <= 3000 / i32::from(RAMP_STEPS) + 1);
    assert_eq!(speaker.underruns(), setup_underruns + 1);

    // A stop in the middle of a recovery does not open the amplifier again.
    io.delay_us(1_000);
    speaker.service(&mut path).unwrap();
    feed(&mut speaker, &mut path, 38);
    io.writes.borrow_mut().clear();
    speaker.stop(&mut path).unwrap();
    assert!(!io.writes.borrow().contains(&(GPIO1_DATA_L, hiword(PIN_AMP, PIN_AMP))));

    // Off is off, whatever the interrupt says.
    io.set(I2S_INTSR, INTSR_TX_UNDERRUN);
    io.writes.borrow_mut().clear();
    assert_eq!((speaker.service(&mut path), speaker.drain(&mut path)), (Ok(0), Ok(())));
    ring.producer().unwrap().push([3000; 8].into_iter());
    assert_eq!(speaker.drain(&mut path), Err(AudioError::DrainTimeout), "these cannot play");
    assert!(io.writes.borrow().is_empty());
}

#[test]
fn a_failed_stop_can_be_repeated() {
    let io = live_board();
    let mut bus = BoardI2c { io: &io, chip: MockI2c::new() };
    let active = AtomicBool::new(false);
    let ring = PcmRing::<256>::new();
    let mut path = SpeakerPath::new(ring.consumer().unwrap(), &active, 64);
    let mut speaker = SpeakerOutput::with_verified_polarity(&io, &mut bus, AmpPolarity::ActiveHigh);
    let nak = Err(AudioError::I2c(I2cError::Nak));

    // The codec does not take its power-down.
    speaker.start(GPLL_HZ, DacGain::default(), &mut path).unwrap();
    io.nak.set(Some(0x3d));
    assert_eq!(speaker.stop(&mut path), nak);
    assert_eq!((speaker.amplifier_state(), io.get(I2S_XFER)), (AmpState::Off, 0));
    assert!(io.mute_after_us.get() >= 10_000);
    io.set(I2S_INTSR, INTSR_TX_UNDERRUN);
    assert_eq!((speaker.service(&mut path), io.get(I2S_XFER)), (Ok(0), 0), "stays stopped");
    assert_eq!(speaker.stop(&mut path), nak);
    assert_eq!(speaker.start(GPLL_HZ, DacGain::default(), &mut path), nak);
    io.nak.set(None);
    io.writes.borrow_mut().clear();
    assert_eq!(speaker.stop(&mut path), Ok(()));
    assert!(io.writes.borrow().contains(&(CODEC_LOG | 0x3d, 0xe0)));
    io.writes.borrow_mut().clear();
    assert_eq!(speaker.stop(&mut path), Ok(()));
    assert!(io.writes.borrow().is_empty(), "only now it is off");

    // The transmitter does not clear: the amplifier still gets its 10 ms before the mute.
    speaker.start(GPLL_HZ, DacGain::default(), &mut path).unwrap();
    io.delay_us(1_000);
    io.clears_hang.set(true);
    assert_eq!(speaker.stop(&mut path), Err(AudioError::ClearTimeout));
    assert!(io.mute_after_us.get() >= 10_000, "{}", io.mute_after_us.get());
    assert_eq!(speaker.stop(&mut path), Err(AudioError::ClearTimeout));
    io.writes.borrow_mut().clear();
    assert!(path.is_finished());
    assert_eq!(speaker.drain(&mut path), Err(AudioError::DrainTimeout), "the FIFO still holds what never played");
    assert!(io.writes.borrow().is_empty());
    io.clears_hang.set(false);
    assert_eq!(speaker.stop(&mut path), Ok(()));
    assert_eq!(speaker.drain(&mut path), Ok(()));

    // A codec that does not answer at the start leaves nothing to undo.
    io.nak.set(Some(0x38));
    assert_eq!(speaker.start(GPLL_HZ, DacGain::default(), &mut path), nak);
    io.nak.set(None);
    speaker.start(GPLL_HZ, DacGain::default(), &mut path).unwrap();
    assert_eq!(speaker.amplifier_state(), AmpState::On);
}

#[test]
fn the_trial_switches_the_amplifier_alone() {
    let io = live_board();
    let mut i2c = BoardI2c { io: &io, chip: MockI2c::new() };
    let (ring, active) = (PcmRing::<4096>::new(), AtomicBool::new(false));
    let mut source = ring.producer().unwrap();
    let mut path = SpeakerPath::with_rate(ring.consumer().unwrap(), &active, 1, SourceRate::Hz48000);
    let mut speaker = SpeakerOutput::with_verified_polarity(&io, &mut i2c, AmpPolarity::UnderTest);
    speaker.set_amplifier_level(true);
    assert_eq!(speaker.amplifier_state(), AmpState::Off, "the speaker is off");
    speaker.start(GPLL_HZ, DacGain::default(), &mut path).unwrap();
    let mut play = |speaker: &mut SpeakerOutput<_, _>| {
        source.push([300; 480].into_iter());
        speaker.drain(&mut path).unwrap();
        core::mem::take(&mut *io.heard.borrow_mut()).into_iter().any(|sample| sample != 0)
    };
    assert!(play(&mut speaker));
    speaker.set_amplifier_level(false);
    assert_eq!((play(&mut speaker), io.get(GPIO1_DATA_L) & PIN_AMP, io.get(I2S_XFER)), (false, 0, XFER_TX), "it plays on behind a closed amplifier");
    speaker.set_amplifier_level(true);
    assert!(play(&mut speaker));
    // An underrun does not move the pad either: no level is known to be off.
    io.writes.borrow_mut().clear();
    io.delay_us(5_000);
    speaker.service(&mut path).unwrap();
    assert!(io.writes.borrow().iter().all(|w| w.0 != GPIO1_DATA_L));
}

#[test]
fn the_trials_result_closes_the_amplifier_ahead_of_the_codec() {
    for (polarity, off) in [(AmpPolarity::ActiveHigh, Some(0)), (AmpPolarity::ActiveLow, Some(PIN_AMP)), (AmpPolarity::UnderTest, None)] {
        for high in [false, true] {
            let io = live_board();
            let mut bus = BoardI2c { io: &io, chip: MockI2c::new() };
            let (ring, active) = (PcmRing::<256>::new(), AtomicBool::new(false));
            let mut path = SpeakerPath::new(ring.consumer().unwrap(), &active, 64);
            let mut speaker = SpeakerOutput::with_verified_polarity(&io, &mut bus, AmpPolarity::UnderTest);
            speaker.start(GPLL_HZ, DacGain::default(), &mut path).unwrap();
            speaker.set_amplifier_level(high);
            io.writes.borrow_mut().clear();
            if off.is_some() { speaker.settle_polarity(polarity); }
            let settled = io.now_us.get();
            speaker.stop(&mut path).unwrap();
            let writes = io.writes.borrow();
            let pad: Vec<_> = writes.iter().enumerate().filter(|(_, w)| w.0 == GPIO1_DATA_L).map(|(at, w)| (at, w.1)).collect();
            let codec: Vec<_> = writes.iter().enumerate().filter(|(_, w)| w.0 & CODEC_LOG != 0).map(|(at, w)| (at, w.0 as u8, w.1)).collect();
            assert!(codec.iter().any(|w| w.1 == 0x2f) && settled + 10_000 <= io.now_us.get());
            match off {
                Some(off) => assert!(pad.iter().all(|w| w.1 == hiword(PIN_AMP, off) && w.0 < codec[0].0) && !pad.is_empty(), "{polarity:?} {pad:x?}"),
                None => assert!(pad.is_empty(), "the pad stays as it is: {pad:x?}"),
            }
            assert_eq!(io.get(GPIO1_DATA_L), off.unwrap_or(if high { PIN_AMP } else { 0 }));
            // The mute and the lowest volume come before anything loses its power.
            assert_eq!((codec[0].1, codec[0].2), (0x38, 0xa1));
            assert!(codec.iter().position(|w| (w.1, w.2) == (0x31, 0xff)) < codec.iter().position(|w| w.1 == 0x3d));
        }
    }
}

#[test]
fn the_amplifiers_pad_goes_back_to_how_it_was_found() {
    for (data, direction, function) in [(0, 0, 0), (PIN_AMP, 0, 0), (0, PIN_AMP, 0), (PIN_AMP, PIN_AMP, 0), (PIN_AMP, PIN_AMP, 3)] {
        let io = MockIo::new();
        // The neighbours on the same registers stay out of it.
        for (reg, value) in [(GPIO1_DATA_L, data | 1), (GPIO1_DIR_L, direction | 2), (GRF_MUX_GPIO1_B0_B3, function | 0x10)] { io.set(reg, value); }
        let pad = AmpPad::read(&&io);
        assert!(io.writes.borrow().is_empty());
        let mut amp = Amplifier::new(&io, AmpPolarity::UnderTest);
        amp.enable().unwrap();
        io.writes.borrow_mut().clear();
        pad.restore(&&io);
        assert_eq!([GPIO1_DATA_L, GPIO1_DIR_L, GRF_MUX_GPIO1_B0_B3].map(|reg| io.get(reg)), [data | 1, direction | 2, function | 0x10]);
        assert_eq!(io.writes.borrow()[0].0, if direction == 0 { GPIO1_DIR_L } else { GPIO1_DATA_L }, "an input never drives its old level");
    }
}

#[test]
fn a_failed_speaker_start_never_opens_the_amplifier() {
    let active = AtomicBool::new(false);
    let start = |chip: MockI2c, polarity| {
        let io = live_board();
        let ring = PcmRing::<256>::new();
        let mut path = SpeakerPath::new(ring.consumer().unwrap(), &active, 64);
        let mut bus = BoardI2c { io: &io, chip };
        let mut speaker = SpeakerOutput::with_verified_polarity(&io, &mut bus, polarity);
        let result = speaker.start(GPLL_HZ, DacGain::default(), &mut path);
        assert_eq!(speaker.stop(&mut path), Ok(()), "nothing is left to stop");
        assert!(io.heard.borrow().is_empty());
        assert_eq!((io.get(GPIO1_DATA_L), io.get(I2S_XFER)), (0, 0));
        (result, bus.chip)
    };
    let (result, chip) = start(MockI2c { stuck: Some(0x3f), ..MockI2c::new() }, AmpPolarity::ActiveHigh);
    assert_eq!(result, Err(AudioError::CodecReadback { reg: 0x3f, expected: 0x11, found: 0 }));
    assert_eq!([0x38, 0x3d, 0x2f].map(|reg| chip.regs[reg]), [0xa1, 0xe0, 0x07]);

    let (result, chip) = start(MockI2c::new(), FACE_BOARD_V1_AMP);
    assert_eq!((result, chip.regs[0x38]), (Err(AudioError::AmpPolarityUnknown), 0xa1));

    let mut other = MockI2c::new();
    other.regs[0xed] = 0x81;
    let (result, chip) = start(other, AmpPolarity::ActiveHigh);
    assert_eq!(result, Err(AudioError::WrongChip { name: 0x81, version: 0x92 }));
    assert!(chip.writes.is_empty());
}

#[test]
fn stereo_reaches_the_one_speaker_as_an_average() {
    let ring = PcmRing::<4>::new();
    let mut out = ring.consumer().unwrap();
    let frames = [[1000, 3000], [i16::MAX, i16::MAX], [i16::MIN, i16::MIN], [-5, 5], [1, 1]];
    assert_eq!(ring.producer().unwrap().push_stereo(&frames), 4);
    assert_eq!([0; 4].map(|_| out.pop().unwrap()), [2000, i16::MAX, i16::MIN, 0]);
    assert_eq!(out.lost(), 1);
}

#[test]
fn tones_are_soft_exact_in_length_and_free_of_clicks() {
    for rate in [SourceRate::Hz16000, SourceRate::Hz48000] {
        let per_ms = rate.hz() as usize / 1000;
        for (tone, ms) in [(Tone::chime(rate, tone::PEAK_FIRST_SOUND), 700), (Tone::quack(rate, tone::PEAK_FIRST_SOUND), 360)] {
            assert_eq!(tone.len(), ms * per_ms);
            let samples: Vec<i16> = tone.collect();
            assert_eq!(samples.len(), ms * per_ms);
            assert!((200..=328).contains(&peak(&samples)), "{}", peak(&samples));
            assert_eq!((samples[0], *samples.last().unwrap()), (0, 0));
            // The steepest a sum of harmonics below 3.2 kHz can be at 16 kHz.
            assert!(largest_step(&samples) < 328);
        }
        // 50 ms within the first bell: C6 crosses zero upwards 52 times.
        let first: Vec<i16> = Tone::chime(rate, 1000).skip(10 * per_ms).take(50 * per_ms).collect();
        let crossings = first.windows(2).filter(|w| w[0] < 0 && w[1] >= 0).count();
        assert!((51..=53).contains(&crossings), "{crossings}");
        assert!(peak(&Tone::chime(rate, u16::MAX).collect::<Vec<_>>()) <= 3277, "no tone is loud");
    }
}

#[test]
fn a_chime_plays_through_a_ring_smaller_than_itself() {
    let io = live_board();
    let mut bus = BoardI2c { io: &io, chip: MockI2c::new() };
    let active = AtomicBool::new(false);
    let ring = PcmRing::<1024>::new();
    let mut feed = ring.producer().unwrap();
    let mut path = SpeakerPath::new(ring.consumer().unwrap(), &active, 320);
    let mut speaker = SpeakerOutput::with_verified_polarity(&io, &mut bus, AmpPolarity::ActiveHigh);
    speaker.start(GPLL_HZ, DacGain::default(), &mut path).unwrap();
    let mut tone = Tone::chime(SourceRate::Hz16000, tone::PEAK_FIRST_SOUND);
    while tone.len() != 0 {
        feed.push(tone.by_ref().take(feed.free()));
        io.delay_us(250);
        speaker.service(&mut path).unwrap();
    }
    speaker.drain(&mut path).unwrap();
    speaker.stop(&mut path).unwrap();
    assert_eq!(path.starved(), 1, "only at its end");
    let heard = io.heard.take();
    assert!((200..=328).contains(&peak(&heard)) && largest_step(&heard) < 120);
    let (first, last) = (heard.iter().position(|s| *s != 0).unwrap(), heard.iter().rposition(|s| *s != 0).unwrap());
    assert!((32_000..=33_600).contains(&(last - first)), "0.7 s at 48 kHz, less the 25 ms at its end that round to zero: {}", last - first);
}
