//! The speaker amplifier's control pad, GPIO1_B0.

use crate::regs::*;
use crate::{AudioError, MmioSpace};

/// The level that turns the amplifier on. Measure the pad and the speaker with the codec muted, then
/// pass the result to [`crate::SpeakerOutput::with_verified_polarity`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AmpPolarity {
    #[default]
    Unknown,
    ActiveHigh,
    ActiveLow,
    /// For the trial that measures it, and nobody else: a high level counts as on, but no level counts as
    /// off. The pad then only moves when it is told to, and the codec's mute has to keep the speaker quiet.
    UnderTest,
}

/// The MicroDuck's face board V1.0, for a caller that does not say what it relies on. The amplifier is
/// [`AmpPolarity::ActiveHigh`]: in a trial on the robot its own microphones heard a chime with the pad high and not
/// with it low. This stays unknown, so that playing takes an explicit polarity, as MakepadOS's live speaker gives.
pub const FACE_BOARD_V1_AMP: AmpPolarity = AmpPolarity::Unknown;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AmpState {
    Off,
    On,
}

/// How somebody left the pad: its level as an output, its direction and its function.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AmpPad {
    data: u32,
    direction: u32,
    function: u32,
}

impl AmpPad {
    /// Only reads. GPIO1's bus clock must run.
    pub fn read<M: MmioSpace>(io: &M) -> Self {
        Self { data: io.read32(GPIO1_DATA_L) & PIN_AMP, direction: io.read32(GPIO1_DIR_L) & PIN_AMP, function: io.read32(GRF_MUX_GPIO1_B0_B3) & 0x0007 }
    }

    /// Puts the pad back. It never drives a level that it did not have then.
    pub fn restore<M: MmioSpace>(self, io: &M) {
        let (data, direction) = ((GPIO1_DATA_L, hiword(PIN_AMP, self.data)), (GPIO1_DIR_L, hiword(PIN_AMP, self.direction)));
        for (reg, value) in if self.direction == 0 { [direction, data] } else { [data, direction] } { io.write32(reg, value); }
        io.write32(GRF_MUX_GPIO1_B0_B3, hiword(0x0007, self.function));
    }
}

pub struct Amplifier<M: MmioSpace> {
    io: M,
    polarity: AmpPolarity,
    state: AmpState,
}

impl<M: MmioSpace> Amplifier<M> {
    /// Makes the pad an output at its off level. With [`AmpPolarity::Unknown`] that is low, the start
    /// that the specification asks for, and only the codec's mute is sure to keep the speaker quiet:
    /// [`crate::Rk809CodecGuard::unmute`] refuses. GPIO1's bus clock must run.
    pub fn new(io: M, polarity: AmpPolarity) -> Self {
        // The level first, so the pad never drives anything else.
        io.write32(GPIO1_DATA_L, hiword(PIN_AMP, off_level(polarity)));
        io.write32(GPIO1_DIR_L, hiword(PIN_AMP, PIN_AMP));
        io.write32(GRF_MUX_GPIO1_B0_B3, hiword(0x0007, 0));
        Self { io, polarity, state: AmpState::Off }
    }

    pub fn state(&self) -> AmpState {
        self.state
    }

    pub fn polarity(&self) -> AmpPolarity {
        self.polarity
    }

    /// Unmute the codec first, and the [`crate::SpeakerPath`] only after this.
    pub fn enable(&mut self) -> Result<(), AudioError> {
        let level = match self.polarity {
            AmpPolarity::Unknown => return Err(AudioError::AmpPolarityUnknown),
            AmpPolarity::ActiveHigh | AmpPolarity::UnderTest => PIN_AMP,
            AmpPolarity::ActiveLow => 0,
        };
        self.io.write32(GPIO1_DATA_L, hiword(PIN_AMP, level));
        self.state = AmpState::On;
        Ok(())
    }

    /// Leaves the pad alone under [`AmpPolarity::UnderTest`]: either level could be the one that is on.
    pub fn disable(&mut self) {
        if self.polarity != AmpPolarity::UnderTest { self.io.write32(GPIO1_DATA_L, hiword(PIN_AMP, off_level(self.polarity))); }
        self.state = AmpState::Off;
    }

    /// The pad's level, under [`AmpPolarity::UnderTest`] alone.
    pub(crate) fn set_level(&mut self, high: bool) {
        if self.polarity != AmpPolarity::UnderTest { return; }
        self.io.write32(GPIO1_DATA_L, hiword(PIN_AMP, if high { PIN_AMP } else { 0 }));
        self.state = if high { AmpState::On } else { AmpState::Off };
    }

    /// Takes the measured polarity and puts the pad at its off level.
    pub(crate) fn settle_polarity(&mut self, polarity: AmpPolarity) {
        self.polarity = polarity;
        self.disable();
    }
}

fn off_level(polarity: AmpPolarity) -> u32 {
    if polarity == AmpPolarity::ActiveLow { PIN_AMP } else { 0 }
}
