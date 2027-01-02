//! The MicroDuck's first sound, and which level of GPIO1_B0 turns its amplifier on: rk3566.rk3566-audio
//! "Bring-up order". The head's microphones hear a quiet chime with the pad high, then the same chime with
//! the pad low.
//!
//! The codec is in the chip that supplies the CPU and the DRAM, on I2C0, which a second supply shares. So the
//! port is never reset, [`CodecOnlyI2c`] lets no write out but the codec's, and the supplies' registers are
//! compared before and after.
#![forbid(unsafe_code)]

use super::{cru::{Block, Cru, GPLL_HZ}, gpio::Bank};
use core::{fmt, sync::atomic::AtomicBool};
use makepad_os_rk3399_soc::{i2c::{self, I2c, I2cBus as _}, mmio::MmioSpace, SocError, SocResult};
use rk3566_audio::{clock::enable_pdm, codec::{CODEC_FIRST, CODEC_LAST, RK809_ADDRESS}, tone::PEAK_FIRST_SOUND, AmpPad, AmpPolarity, AudioError, CaptureRate, DacGain,
    I2cBus, I2cError, MicStats, MonoMix, PcmRing, PdmConfig, PdmController, Producer, Rk809CodecGuard, SourceRate, SpeakerOutput, SpeakerPath, Tone};

const I2C0: u64 = 0xfdd4_0000;
/// SCL low for 40 and high for 23 units of 8 input clocks: 397 kHz from 200 MHz, which is more than the
/// loader gives the port, and slower from less.
const I2C_LOW: u16 = 39;
const I2C_HIGH: u16 = 22;
const I2C_TIMEOUT_US: u64 = 2_000;

/// The supplies' enables, the voltages of bucks 1 to 4 and of LDOs 1 to 9, then the setup of buck 5, as the
/// RK809's datasheet and the board's own register dump have them. A read changes nothing in any of them, and
/// nothing here is ever written.
pub const SUPPLIES: [u8; 18] = [0xb1, 0xb2, 0xb3, 0xb4, 0xbb, 0xbe, 0xc1, 0xc4, 0xcc, 0xce, 0xd0, 0xd2, 0xd4, 0xd6, 0xd8, 0xda, 0xdc, 0xde];
pub type Supplies = [u8; SUPPLIES.len()];

const SAMPLES: usize = 512;
static SOUND: PcmRing<SAMPLES> = PcmRing::new();
static SOUNDING: AtomicBool = AtomicBool::new(false);

/// Between two looks at the speaker's FIFO, which holds 0.67 ms.
const STEP_US: u64 = 100;
const WINDOW_US: u64 = 200_000;
/// The microphones' start. After 100 ms they still gave more than three times the level of a quiet room.
const SETTLE_US: u64 = 400_000;
/// The end of an echo.
const ECHO_US: u64 = 50_000;
/// What the chime has left after the window.
const REST_US: u64 = 520_000;
/// Three quarters of the 3,200 frames that the silicon gives in a window, at its 16,000 a second. Fewer are a
/// microphone that stalled.
pub const MIN_FRAMES: u32 = 2_400;

/// The audio drivers' view of the registers.
#[derive(Clone, Copy)]
pub struct AudioIo<M>(pub M);

impl<M: MmioSpace> rk3566_audio::MmioSpace for AudioIo<M> {
    fn read32(&self, addr: u64) -> u32 { self.0.read32(addr) }
    fn write32(&self, addr: u64, value: u32) { self.0.write32(addr, value) }
    fn delay_us(&self, us: u64) { self.0.delay_us(us) }
}

/// I2C0 for the RK809's codec. Another chip is not even asked, and a write goes to one register of the codec
/// or nowhere: everything else is an [`I2cError::Bus`] without a transfer.
pub struct CodecOnlyI2c<M: MmioSpace> {
    bus: I2c<M>,
    io: M,
    /// `CLKDIV` and `IEN` as the loader left them.
    found: [u32; 2],
}

impl<M: MmioSpace + Copy> CodecOnlyI2c<M> {
    /// The pins, the clock and the state of the port are the loader's: it has set up the supplies through it.
    pub fn open(io: M) -> SocResult<Self> {
        let cru = Cru::new(io);
        cru.enable(Block::I2c(0))?;
        if cru.is_held(Block::I2c(0))? { return Err(SocError::NoDevice); }
        let mut bus = I2c::new(io, I2C0).with_timeout_us(I2C_TIMEOUT_US);
        if !matches!(bus.version(), 3 | 4) { return Err(SocError::NoDevice); }
        let found = [i2c::CLKDIV, i2c::IEN].map(|reg| io.read32(I2C0 + reg));
        bus.init_divisors(200_000_000, I2C_LOW, I2C_HIGH);
        Ok(Self { bus, io, found })
    }

    pub fn supplies(&mut self) -> Result<Supplies, I2cError> {
        let mut values = [0; SUPPLIES.len()];
        for (value, reg) in values.iter_mut().zip(SUPPLIES) { self.read_reg(RK809_ADDRESS, reg, core::slice::from_mut(value))?; }
        Ok(values)
    }

    /// Gives the port back as it was.
    pub fn close(self) {
        for (reg, value) in [i2c::CLKDIV, i2c::IEN].into_iter().zip(self.found) { self.io.write32(I2C0 + reg, value); }
    }
}

fn bus_error(e: SocError) -> I2cError {
    match e {
        SocError::Nak => I2cError::Nak,
        SocError::Timeout => I2cError::Timeout,
        _ => I2cError::Bus,
    }
}

impl<M: MmioSpace> I2cBus for CodecOnlyI2c<M> {
    fn write_reg(&mut self, addr: u8, reg: u8, data: &[u8]) -> Result<(), I2cError> {
        // The chip counts on into the next register, so one transfer is one byte.
        if addr != RK809_ADDRESS || !(CODEC_FIRST..=CODEC_LAST).contains(&reg) || data.len() != 1 { return Err(I2cError::Bus); }
        self.bus.write_reg(addr, reg, data).map_err(bus_error)
    }
    fn read_reg(&mut self, addr: u8, reg: u8, buf: &mut [u8]) -> Result<(), I2cError> {
        if addr != RK809_ADDRESS { return Err(I2cError::Bus); }
        self.bus.read_reg(addr, reg, buf).map_err(bus_error)
    }
}

impl<M: MmioSpace> I2cBus for &mut CodecOnlyI2c<M> {
    fn write_reg(&mut self, addr: u8, reg: u8, data: &[u8]) -> Result<(), I2cError> { (**self).write_reg(addr, reg, data) }
    fn read_reg(&mut self, addr: u8, reg: u8, buf: &mut [u8]) -> Result<(), I2cError> { (**self).read_reg(addr, reg, buf) }
}

/// What the microphones heard in one window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Level {
    pub mean_square: u64,
    pub peak: u16,
    pub frames: u32,
}

/// The four windows: silence, the chime with the pad high, the chime with the pad low, silence. The last one
/// has the codec still on and the pad still low.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Heard {
    pub before: Level,
    pub high: Level,
    pub low: Level,
    pub after: Level,
    /// Of the speaker's FIFO during the two chimes, and of the microphones' during any window.
    pub underruns: u32,
    pub overruns: u32,
}

impl Heard {
    /// Whether a high level turns the amplifier on. `None` unless one chime is 6 dB above the other and above
    /// both silences, with every window whole: a gap in the sound also closes the amplifier.
    pub fn amp_active_high(&self) -> Option<bool> {
        let Self { before, high, low, after, .. } = self;
        if self.underruns != 0 || self.overruns != 0 || [before, high, low, after].into_iter().any(|level| level.frames < MIN_FRAMES) { return None; }
        let is_heard = |chime: &Level, other: &Level| chime.mean_square >= 4 * other.mean_square.max(before.mean_square).max(after.mean_square).max(1);
        match (is_heard(high, low), is_heard(low, high)) {
            (true, false) => Some(true),
            (false, true) => Some(false),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// GPIO1 is no bank this kernel knows. Nothing was touched.
    Pins(SocError),
    /// I2C0 has no clock, is held in reset or is no version this kernel knows.
    Port(SocError),
    /// The chip did not say that it is an RK809: nothing was written to it.
    Chip(AudioError),
    /// The supplies could not be read first: nothing was written to the chip.
    Supplies(I2cError),
    /// Somebody else holds the sound's ring.
    Busy,
    Audio(AudioError),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SpeakerCheck {
    pub heard: Result<Heard, Fault>,
    /// The supplies' registers before and after. `None` after a failed read.
    pub supplies: [Option<Supplies>; 2],
    /// Whether the speaker and the microphones went off again, once they were on.
    pub stopped: Option<Result<(), AudioError>>,
}

impl SpeakerCheck {
    fn amp_active_high(&self) -> Option<bool> { self.heard.ok()?.amp_active_high() }

    /// Whether the codec is known to be off and the supplies to be as they were. If not, nobody may use the
    /// audio for the rest of this boot.
    pub fn is_sound(&self) -> bool { is_sound(&self.supplies, &self.stopped) }

    /// How many of the supplies' registers changed.
    pub fn drift(&self) -> Option<usize> { drift(&self.supplies) }
}

/// See [`SpeakerCheck::is_sound`]. Without a first look at the supplies nothing was written.
pub fn is_sound(supplies: &[Option<Supplies>; 2], stopped: &Option<Result<(), AudioError>>) -> bool {
    supplies[0].is_none() || drift(supplies) == Some(0) && !matches!(stopped, Some(Err(_)))
}

/// How many registers differ between two looks.
pub fn drift(supplies: &[Option<Supplies>; 2]) -> Option<usize> {
    let [Some(before), Some(after)] = supplies else { return None };
    Some(before.iter().zip(after).filter(|(a, b)| a != b).count())
}

/// Takes 2.1 s. Whatever it finds, the codec ends muted and off and the clocks of the bit stream stop. The
/// amplifier's pad goes to its off level before that. If nobody knows which one that is, it stays as it is until
/// the codec is off, and then goes back to how the loader left it.
#[inline(never)]
pub fn check<M: MmioSpace + Copy>(io: M) -> SpeakerCheck {
    let mut seen = SpeakerCheck { heard: Err(Fault::Busy), supplies: [None; 2], stopped: None };
    // A bank without its clock takes no writes, and the audio driver writes the amplifier's pad first of all.
    if let Err(e) = Cru::new(io).enable(Block::Gpio(1)).and_then(|()| Bank::open(io, 1)) {
        seen.heard = Err(Fault::Pins(e));
        return seen;
    }
    let mut bus = match CodecOnlyI2c::open(io) {
        Ok(bus) => bus,
        Err(e) => {
            seen.heard = Err(Fault::Port(e));
            return seen;
        }
    };
    seen.heard = Rk809CodecGuard::new(&mut bus).identify().map_err(Fault::Chip)
        .and_then(|()| bus.supplies().map_err(Fault::Supplies))
        .and_then(|supplies| {
            seen.supplies[0] = Some(supplies);
            play(AudioIo(io), &mut bus, &mut seen.stopped)
        });
    if seen.supplies[0].is_some() { seen.supplies[1] = bus.supplies().ok(); }
    bus.close();
    seen
}

#[inline(never)]
fn play<M: MmioSpace + Copy>(io: AudioIo<M>, bus: &mut CodecOnlyI2c<M>, stopped: &mut Option<Result<(), AudioError>>) -> Result<Heard, Fault> {
    let (Some(source), Some(drain)) = (SOUND.producer(), SOUND.consumer()) else { return Err(Fault::Busy) };
    let path = SpeakerPath::with_rate(drain, &SOUNDING, SAMPLES / 2, SourceRate::Hz48000);
    let pad = AmpPad::read(&io);
    let speaker = SpeakerOutput::with_verified_polarity(io, bus, AmpPolarity::UnderTest);
    let mclk_hz = enable_pdm(&io, GPLL_HZ);
    let mic = PdmController::new(io, PdmConfig { mclk_hz, rate: CaptureRate::Hz16000, mix: MonoMix::Average, interrupt_frames: 64 });
    let mut room = Room { io, speaker, path, source, mic };
    let heard = room.listen();
    let active_high = heard.ok().and_then(|heard| heard.amp_active_high());
    // The amplifier goes off ahead of the codec, which could click.
    if let Some(high) = active_high { room.speaker.settle_polarity(if high { AmpPolarity::ActiveHigh } else { AmpPolarity::ActiveLow }); }
    let speaker = room.speaker.stop(&mut room.path);
    let done = speaker.and(room.mic.stop());
    let ok = done.is_ok();
    *stopped = Some(done);
    if active_high.is_none() && ok { pad.restore(&io); }
    heard.map_err(Fault::Audio)
}

/// The speaker and the microphones, which both need service all the time.
struct Room<'a, M: MmioSpace + Copy> {
    io: AudioIo<M>,
    speaker: SpeakerOutput<AudioIo<M>, &'a mut CodecOnlyI2c<M>>,
    path: SpeakerPath<'static, SAMPLES>,
    source: Producer<'static, SAMPLES>,
    mic: PdmController<AudioIo<M>>,
}

impl<M: MmioSpace + Copy> Room<'_, M> {
    fn listen(&mut self) -> Result<Heard, AudioError> {
        let chime = || Tone::chime(SourceRate::Hz48000, PEAK_FIRST_SOUND);
        self.mic.start()?;
        self.run(SETTLE_US, None)?;
        let (before, mut overruns) = self.window(None)?;
        self.speaker.start(GPLL_HZ, DacGain::default(), &mut self.path)?;
        self.run(ECHO_US, None)?;
        // The setup of the codec let the FIFO run dry.
        let underruns = self.speaker.underruns();
        let mut tone = chime();
        let (high, lost) = self.window(Some(&mut tone))?;
        overruns += lost;
        self.run(REST_US, Some(&mut tone))?;
        self.speaker.drain(&mut self.path)?;
        self.speaker.set_amplifier_level(false);
        self.run(ECHO_US, None)?;
        let (low, lost) = self.window(Some(&mut chime()))?;
        overruns += lost;
        let underruns = self.speaker.underruns().wrapping_sub(underruns);
        // The codec stays on: which way the amplifier goes off is only known after the last window.
        self.path.set_muted(true);
        self.run(ECHO_US, None)?;
        let (after, lost) = self.window(None)?;
        Ok(Heard { before, high, low, after, underruns, overruns: overruns + lost })
    }

    /// What is heard from now on, and how often the microphones' FIFO overflowed meanwhile.
    fn window(&mut self, tone: Option<&mut Tone>) -> Result<(Level, u32), AudioError> {
        // What came during a wait is old.
        self.mic.measure(&mut MicStats::new());
        let overruns = self.mic.overruns();
        let stats = self.run(WINDOW_US, tone)?;
        let level = Level { mean_square: stats.mean_square(), peak: stats.peak(), frames: stats.frames() };
        Ok((level, self.mic.overruns().wrapping_sub(overruns)))
    }

    /// Counted, so it also ends on a clock that stands still.
    fn run(&mut self, us: u64, mut tone: Option<&mut Tone>) -> Result<MicStats, AudioError> {
        let mut stats = MicStats::new();
        for _ in 0..us / STEP_US {
            if let Some(tone) = tone.as_deref_mut() {
                let free = self.source.free();
                self.source.push(tone.take(free));
            }
            self.speaker.service(&mut self.path)?;
            self.mic.measure(&mut stats);
            rk3566_audio::MmioSpace::delay_us(&self.io, STEP_US);
        }
        Ok(stats)
    }
}

impl fmt::Display for Level {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let tenths = (self.mean_square * 100).isqrt();
        write!(f, "(rms={}.{} peak={} frames={})", tenths / 10, tenths % 10, self.peak, self.frames)
    }
}

impl fmt::Display for SpeakerCheck {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.drift() {
            Some(drift) => write!(f, "pmic_drift={drift}/{}", SUPPLIES.len())?,
            None => f.write_str("pmic_drift=unknown")?,
        }
        if let Some(before) = &self.supplies[0] {
            write!(f, " pmic={before:02x?}")?;
            for ((reg, a), b) in SUPPLIES.iter().zip(before).zip(self.supplies[1].iter().flatten()) {
                if a != b { write!(f, " CHANGED {reg:02x}:{a:02x}->{b:02x}")?; }
            }
        }
        match &self.heard {
            Ok(h) => {
                write!(f, " quiet_before={} high={} low={} quiet_after={} underruns={} overruns={} amp_active_high=", h.before, h.high, h.low, h.after, h.underruns, h.overruns)?;
                match h.amp_active_high() {
                    Some(high) => write!(f, "{high}")?,
                    None => f.write_str("inconclusive")?,
                }
            }
            Err(fault) => write!(f, " failed: {fault:?}")?,
        }
        match &self.stopped {
            Some(Ok(())) => f.write_str(" stopped=ok")?,
            Some(Err(e)) => write!(f, " stopped=err({e:?})")?,
            None => return f.write_str(" never started"),
        }
        f.write_str(match (self.amp_active_high(), matches!(self.stopped, Some(Ok(())))) {
            (Some(true), _) => " amp_state=off(low)",
            (Some(false), _) => " amp_state=off(high)",
            (None, true) => " amp_state=restored_initial",
            (None, false) => " amp_state=left_after_stop_error",
        })
    }
}
