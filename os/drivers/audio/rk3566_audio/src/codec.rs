//! The RK809's codec, behind a guard. The same chip at the same address makes the CPU, logic and
//! DRAM supplies, so a write to the wrong register can stop the board.
//!
//! Four rules hold for every write: the register is on the list below, the value sets only bits that
//! can be written, one transfer carries one byte (the chip would count on into the next register),
//! and the output gain stays under the cap. The registers that decide what the outputs play take
//! single writes only under a confirmed mute, and only [`Rk809CodecGuard::unmute`] ends that mute.

use crate::{AmpPolarity, Amplifier, AudioError, I2cBus, MmioSpace};

/// On I2C0. The same address on I2C3 is the face's LED driver.
pub const RK809_ADDRESS: u8 = 0x20;

/// The codec's registers. 0x00 to 0x11 are the real-time clock, 0x50 and up the battery gauge, the
/// regulators, the power sequencing and the interrupts.
pub const CODEC_FIRST: u8 = 0x12;
pub const CODEC_LAST: u8 = 0x4f;

const CHIP_NAME: u8 = 0xed;
const CHIP_VERSION: u8 = 0xee;
/// Digits 8, 0 and 9 of the name: all of the first register, the high half of the second.
const RK809_NAME: u8 = 0x80;
const RK809_NAME_LAST: u8 = 0x9;

const VOLUME_CONTROL: u8 = 0x12;
const SOFT_RESET: u8 = 0x14;
const CLOCK_ENABLE: u8 = 0x15;
const REFERENCE: u8 = 0x17;
const DAC_POWER: u8 = 0x2f;
const POP_CONTROL: u8 = 0x30;
const DAC_VOLUME_LEFT: u8 = 0x31;
const DAC_VOLUME_RIGHT: u8 = 0x32;
const DAC_RATE: u8 = 0x35;
const DAC_MUTE: u8 = 0x38;
const HEADPHONE_POWER: u8 = 0x3d;
const HEADPHONE_PUMP: u8 = 0x3f;
const RECEIVE_WIDTH: u8 = 0x4b;
const TRANSMIT_WIDTH: u8 = 0x4e;

/// The register's reset value: both volumes in use, changes at once.
const VOLUME_IN_USE: u8 = 0x03;
const VOLUME_BYPASS_DAC: u8 = 1 << 6;
const SOFT_RESET_START: u8 = 1 << 6;
const DAC_POSITIVE_GAIN: u8 = 0b11 << 4;
/// 48 kHz, and the volume registers attenuate.
const DAC_RATE_48K: u8 = 0x02;
const MUTED: u8 = 1;
/// The register's reset value: only the speaker output's filter, which this board does not use.
const DAC_MUTE_BASE: u8 = 0xa0;
const VOLUME_MIN: u8 = 0xff;
/// Codes 0 to 2 are forbidden by the datasheet, so the loudest is 3.
const VOLUME_MAX: u8 = 3;
/// 1 is off, for each stage. Bits 4 and 3 are the [`HeadphoneBoost`].
const HEADPHONE_OFF: u8 = 0xe0;
const HEADPHONE_ON: u8 = 0x80;
const DAC_OFF: u8 = 0x07;
/// The only two word lengths that the datasheet defines.
const WIDTH_16: u8 = 0x0f;
const WIDTH_24: u8 = 0x17;

/// The bits of a register that hold what is written to them, or `None` for a register that must not
/// be written: outside the codec, undefined, read-only, or one of the speaker (class D) outputs.
pub(crate) const fn writable_bits(reg: u8) -> Option<u8> {
    Some(match reg {
        0x12 => 0xf3,
        0x13 | 0x15 | 0x1a | 0x1b | 0x1f | 0x21 | 0x27..=0x29 | 0x2b | 0x2c | 0x2f => 0xff,
        0x31 | 0x32 | 0x36 | 0x3d | 0x43..=0x46 | 0x48 => 0xff,
        0x14 => 0x1f,
        0x17 => 0x7e,
        0x18 => 0xef,
        0x1e | 0x2a | 0x35 => 0xf7,
        0x20 | 0x37 => 0x77,
        0x22 => 0xf0,
        // Bits 1 and 0 are the DAC's mute and power status.
        0x30 => 0xb0,
        0x38 => 0xfb,
        0x3b | 0x3c | 0x3e | 0x4b | 0x4e => 0x1f,
        0x3f => 0x3f,
        0x42 | 0x49 => 0x0f,
        0x47 => 0x07,
        0x4a | 0x4d => 0x7f,
        0x4c => 0x27,
        0x4f => 0xbf,
        _ => return None,
    })
}

/// Attenuation of the DAC. There is no gain above the datasheet's top step of -1.125 dB: that is
/// what 0 dB gives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DacGain(u8);

impl DacGain {
    /// Rounds down to a step of 0.375 dB, and ends at -95 dB. Refuses a positive gain.
    pub fn from_centibels(centibels: i16) -> Option<Self> {
        if centibels > 0 {
            return None;
        }
        // A step is 3.75 cB.
        let steps = (i32::from(centibels).unsigned_abs() * 4).div_ceil(15);
        Some(Self(steps.clamp(VOLUME_MAX.into(), VOLUME_MIN.into()) as u8))
    }

    pub fn code(self) -> u8 {
        self.0
    }
}

impl Default for DacGain {
    fn default() -> Self {
        Self(VOLUME_MAX)
    }
}

/// Analog gain of the headphone stage, on top of the [`DacGain`]. A route sets it while it is muted.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum HeadphoneBoost {
    #[default]
    Db0 = 0,
    Db3 = 1,
    Db6 = 2,
    /// What the stock system of the face board V1.0 plays with.
    Db9 = 3,
}

impl HeadphoneBoost {
    /// The headphone register with the stage on.
    const fn power(self) -> u8 {
        HEADPHONE_ON | (self as u8) << 3
    }
}

/// How the DAC reaches the speaker amplifier.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CodecRoutingProfile {
    /// Muted, with the DAC and the headphone stage off.
    #[default]
    Silent,
    /// The datasheet's headphone path for a 12.288 MHz master clock and 48 kHz. The stock
    /// system of the face board V1.0 has the same route and clocks set up, with
    /// [`HeadphoneBoost::Db9`].
    Headphone(HeadphoneBoost),
}

/// The datasheet's headphone sequence up to the DAC. The word length is 16 bits instead of 24,
/// and the first value leaves out the read-only mute status that the datasheet's 0x02 includes.
pub(crate) const HEADPHONE_CLOCKS: [(u8, u8); 14] = [
    (POP_CONTROL, 0x00),
    (CLOCK_ENABLE, 0xff),
    (REFERENCE, 0x40),
    // PLL.
    (0x42, 0x04),
    (0x43, 0x58),
    (0x44, 0x2d),
    (0x45, 0x0c),
    (0x46, 0xa5),
    (0x47, 0x00),
    (DAC_RATE, DAC_RATE_48K),
    // I2S receiver: slave, normal format, 16 bits, started.
    (0x48, 0x00),
    (0x49, 0x00),
    (0x4a, 0x00),
    (RECEIVE_WIDTH, WIDTH_16),
];
/// The headphone stage itself comes last, with its [`HeadphoneBoost`].
pub(crate) const HEADPHONE_START: [(u8, u8); 4] = [
    (0x4c, 0x20),
    (CLOCK_ENABLE, 0x0f),
    (DAC_POWER, 0x04),
    (HEADPHONE_PUMP, 0x11),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Output {
    /// May be audible: no complete silence was read back, or a mute failed since.
    Unproven,
    /// The mute was read back and holds.
    Muted,
    /// [`Rk809CodecGuard::unmute`] ended the mute.
    Live,
}

/// The only way to the codec. Takes the bus, I2C0, for itself or as a `&mut` borrow.
pub struct Rk809CodecGuard<B: I2cBus> {
    bus: B,
    identified: bool,
    output: Output,
    profile: CodecRoutingProfile,
}

impl<B: I2cBus> Rk809CodecGuard<B> {
    pub fn new(bus: B) -> Self {
        Self { bus, identified: false, output: Output::Unproven, profile: CodecRoutingProfile::Silent }
    }

    /// Proves that the device is an RK809. Only reads. No write works before this, which also
    /// catches a bus mixed up with I2C3.
    pub fn identify(&mut self) -> Result<(), AudioError> {
        self.identified = false;
        self.forget_silence();
        let name = self.read_byte(CHIP_NAME)?;
        let version = self.read_byte(CHIP_VERSION)?;
        if name != RK809_NAME || version >> 4 != RK809_NAME_LAST {
            return Err(AudioError::WrongChip { name, version });
        }
        self.identified = true;
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn bus_mut(&mut self) -> &mut B {
        &mut self.bus
    }

    /// Whether `reg` is on the allowlist.
    pub fn is_writable(reg: u8) -> bool {
        writable_bits(reg).is_some()
    }

    /// Writes one codec register. Checks everything before the bus is touched. Never ends the mute.
    /// The registers behind the output's level and power are open only while the output is known to
    /// be muted: after [`Rk809CodecGuard::apply`], and not between an unmute and the next mute.
    pub fn write(&mut self, reg: u8, value: u8) -> Result<(), AudioError> {
        self.check(reg, value)?;
        let unmutes = reg == DAC_MUTE && value & MUTED == 0;
        if unmutes || shapes_output(reg) && self.output != Output::Muted {
            return Err(AudioError::UnsafeCodecSequence { reg, value });
        }
        self.put(reg, value)
    }

    /// The register is on the allowlist, the value is allowed in it, and the chip is an RK809.
    fn check(&self, reg: u8, value: u8) -> Result<(), AudioError> {
        check_value(reg, value)?;
        if self.identified { Ok(()) } else { Err(AudioError::NotIdentified) }
    }

    /// The only transfer that writes, so no caller gets around the checks. Should the allowlist ever
    /// be wrong, the machine stops here before a regulator changes.
    pub(crate) fn put(&mut self, reg: u8, value: u8) -> Result<(), AudioError> {
        self.check(reg, value)?;
        assert!((CODEC_FIRST..=CODEC_LAST).contains(&reg), "RK809 register {reg:#x} is not the codec's");
        self.bus.write_reg(RK809_ADDRESS, reg, &[value]).map_err(AudioError::I2c)
    }

    /// Reads one codec register.
    pub fn read(&mut self, reg: u8) -> Result<u8, AudioError> {
        if !(CODEC_FIRST..=CODEC_LAST).contains(&reg) {
            return Err(AudioError::ForbiddenPmicRegister(reg));
        }
        self.read_byte(reg)
    }

    /// Sets up the route and leaves it muted. I2S1 must run: the codec needs its master clock. If a
    /// step fails, the outputs are turned off again as far as the bus allows.
    pub fn apply(&mut self, profile: CodecRoutingProfile) -> Result<(), AudioError> {
        self.silence()?;
        if let CodecRoutingProfile::Headphone(boost) = profile {
            let result = self.start_headphone(boost);
            if result.is_err() {
                // The first error is the one that says what went wrong.
                let _ = self.silence();
                return result;
            }
        }
        self.profile = profile;
        Ok(())
    }

    /// Sets the level, then ends the mute. The codec's mute is all that keeps an amplifier of unknown
    /// polarity quiet: without a known one this mutes a route that already plays, and then refuses
    /// with [`AudioError::AmpPolarityUnknown`], or with the error of that mute if it failed. If a step
    /// fails, it mutes again as far as the bus allows.
    pub fn unmute<M: MmioSpace>(&mut self, gain: DacGain, amplifier: &Amplifier<M>) -> Result<(), AudioError> {
        if amplifier.polarity() == AmpPolarity::Unknown {
            self.mute()?;
            return Err(AudioError::AmpPolarityUnknown);
        }
        if self.profile == CodecRoutingProfile::Silent {
            return Err(AudioError::SilentRoute);
        }
        self.output = Output::Live;
        let result = self
            .write_checked(DAC_VOLUME_LEFT, gain.code())
            .and_then(|()| self.write_checked(DAC_VOLUME_RIGHT, gain.code()))
            .and_then(|()| self.write_checked(DAC_MUTE, DAC_MUTE_BASE));
        if result.is_err() {
            let _ = self.mute();
        }
        result
    }

    /// Mutes at once: ramp the [`crate::SpeakerPath`] down first. Tries every write that cannot make
    /// it louder, and returns the first error. After an error the route has to be applied again.
    pub fn mute(&mut self) -> Result<(), AudioError> {
        let muted = self.write_checked(DAC_MUTE, DAC_MUTE_BASE | MUTED);
        let result = muted.and(self.attenuate());
        if result.is_err() {
            self.forget_silence();
        } else if self.output == Output::Live {
            self.output = Output::Muted;
        }
        result
    }

    /// The lowest volume, which has to do if the mute itself fails. The boot software may have turned
    /// the volume into gain, and then the lowest code is the loudest: without a confirmed direction
    /// the volumes stay as they are. It may also have left the volumes bypassed: they count again
    /// only once they are low.
    fn attenuate(&mut self) -> Result<(), AudioError> {
        self.write_checked(DAC_RATE, DAC_RATE_48K)?;
        let left = self.write_checked(DAC_VOLUME_LEFT, VOLUME_MIN);
        let right = self.write_checked(DAC_VOLUME_RIGHT, VOLUME_MIN);
        let in_use = self.write_checked(VOLUME_CONTROL, VOLUME_IN_USE);
        left.and(right).and(in_use)
    }

    /// Muted, headphone stage and DAC off.
    fn silence(&mut self) -> Result<(), AudioError> {
        self.forget_silence();
        let muted = self.mute();
        let headphone = self.write_checked(HEADPHONE_POWER, HEADPHONE_OFF);
        let dac = self.write_checked(DAC_POWER, DAC_OFF);
        let result = muted.and(headphone).and(dac);
        if result.is_ok() {
            self.output = Output::Muted;
        }
        result
    }

    fn forget_silence(&mut self) {
        self.output = Output::Unproven;
        self.profile = CodecRoutingProfile::Silent;
    }

    fn start_headphone(&mut self, boost: HeadphoneBoost) -> Result<(), AudioError> {
        for (reg, value) in HEADPHONE_CLOCKS.into_iter().chain(HEADPHONE_START) {
            self.write_checked(reg, value)?;
        }
        self.write_checked(HEADPHONE_POWER, boost.power())
    }

    fn write_checked(&mut self, reg: u8, value: u8) -> Result<(), AudioError> {
        self.put(reg, value)?;
        let bits = writable_bits(reg).unwrap_or(0);
        let (expected, found) = (value, self.read(reg)? & bits);
        if expected != found {
            return Err(AudioError::CodecReadback { reg, expected, found });
        }
        Ok(())
    }

    fn read_byte(&mut self, reg: u8) -> Result<u8, AudioError> {
        let mut value = [0];
        self.bus.read_reg(RK809_ADDRESS, reg, &mut value).map_err(AudioError::I2c)?;
        Ok(value[0])
    }
}

/// Whether the register decides if the outputs play, or how loud: mute, volume, power and the DAC's
/// digital channel.
fn shapes_output(reg: u8) -> bool {
    matches!(
        reg,
        VOLUME_CONTROL | CLOCK_ENABLE | DAC_POWER | DAC_VOLUME_LEFT | DAC_VOLUME_RIGHT | DAC_RATE | DAC_MUTE | HEADPHONE_POWER | HEADPHONE_PUMP
    )
}

fn check_value(reg: u8, value: u8) -> Result<(), AudioError> {
    let Some(bits) = writable_bits(reg) else {
        return Err(AudioError::ForbiddenPmicRegister(reg));
    };
    let too_loud = match reg {
        DAC_VOLUME_LEFT | DAC_VOLUME_RIGHT => value < VOLUME_MAX,
        // Would turn attenuation into gain.
        DAC_RATE => value & DAC_POSITIVE_GAIN != 0,
        // Would ignore the volume registers.
        VOLUME_CONTROL => value & VOLUME_BYPASS_DAC != 0,
        // Would put the volume registers back to 0, the loudest code.
        SOFT_RESET => value & SOFT_RESET_START != 0,
        _ => false,
    };
    if too_loud {
        return Err(AudioError::GainAboveCap { reg, value });
    }
    let undefined = matches!(reg, RECEIVE_WIDTH | TRANSMIT_WIDTH) && !matches!(value, WIDTH_16 | WIDTH_24);
    if undefined || value & !bits != 0 {
        return Err(AudioError::ForbiddenCodecValue { reg, value });
    }
    Ok(())
}
