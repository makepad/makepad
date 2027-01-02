//! What has to be known about a board's speakers before they may make a sound.
//!
//! Every field is required and there is no `Default`: a value that was not measured cannot be
//! expressed, and [`SpeakerProfile::new`] is the only way to a profile.

use super::seconds;

/// The board model and the one unit the calibration was made on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BoardIdentity {
    pub board: u32,
    pub unit: u64,
}

/// What a speaker of this board model can take, and how its amplifier drives it.
#[derive(Clone, Copy, Debug)]
pub struct ChannelLimits {
    /// Peak volts at the coil for a full-scale sample.
    pub full_scale_volts: f64,
    /// Warmest air the speaker works in.
    pub ambient_celsius: f64,
    /// Warmest the coil may get.
    pub coil_limit_celsius: f64,
    /// Coil to magnet, kelvin per watt.
    pub coil_kelvin_per_watt: f64,
    pub coil_seconds: f64,
    /// Magnet to ambient, kelvin per watt.
    pub magnet_kelvin_per_watt: f64,
    pub magnet_seconds: f64,
    /// Largest cone travel per volt at any frequency, resonance included.
    pub excursion_mm_per_volt: f64,
    pub excursion_limit_mm: f64,
    /// The impedance range of a healthy speaker over the audio band.
    pub impedance_min_ohm: f64,
    pub impedance_max_ohm: f64,
    /// Telemetry beyond these peaks is not believed.
    pub volts_max: f64,
    pub amps_max: f64,
    /// Telemetry below this RMS voltage counts as silence.
    pub signal_floor_volts: f64,
}

/// What was measured on this one unit.
#[derive(Clone, Copy, Debug)]
pub struct ChannelCalibration {
    /// Coil resistance when cold, its lowest.
    pub coil_ohm: f64,
    /// Telemetry scales.
    pub volts_per_lsb: f64,
    pub amps_per_lsb: f64,
}

#[derive(Clone, Copy, Debug)]
pub struct Deadlines {
    /// Oldest telemetry to play on, counted from when its block was played.
    pub telemetry_ns: u64,
    /// Longest time between two blocks, and between two watchdog checks.
    pub service_ns: u64,
    /// From the decision to mute until the coil gets no more current.
    pub mute_latency_ns: u64,
}

impl Deadlines {
    /// Longest time the coil can be driven without the model knowing: a deadline runs out just
    /// after a watchdog check, the next check finds it, and the mute takes its time.
    pub(super) fn blind_ns(&self) -> u64 {
        self.telemetry_ns
            .max(self.service_ns)
            .saturating_add(self.service_ns)
            .saturating_add(self.mute_latency_ns)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProfileError {
    /// Zero, negative, infinite or not a number.
    BadValue { channel: usize, field: &'static str },
    /// Two values that cannot both be right.
    Contradiction { channel: usize, what: &'static str },
    /// Full power during the deadlines alone would take the coil to its limit.
    DeadlinesTooLong { channel: usize },
    ZeroDeadline,
    ZeroSampleRate,
}

/// A complete, checked profile for `N` channels.
#[derive(Clone, Debug)]
pub struct SpeakerProfile<const N: usize> {
    pub(super) board: BoardIdentity,
    pub(super) sample_rate: u32,
    pub(super) deadlines: Deadlines,
    pub(super) channels: [Channel; N],
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Channel {
    pub limits: ChannelLimits,
    pub unit: ChannelCalibration,
    /// The coil's limit above ambient.
    pub limit_rise: f64,
    /// Kelvin the coil can gain in [`Deadlines::blind_ns`], kept free below the limit.
    pub blind_rise: f64,
}

impl<const N: usize> SpeakerProfile<N> {
    pub fn new(
        board: BoardIdentity,
        sample_rate: u32,
        deadlines: Deadlines,
        limits: [ChannelLimits; N],
        calibration: [ChannelCalibration; N],
    ) -> Result<Self, ProfileError> {
        if sample_rate == 0 {
            return Err(ProfileError::ZeroSampleRate);
        }
        if deadlines.telemetry_ns == 0 || deadlines.service_ns == 0 || deadlines.mute_latency_ns == 0 {
            return Err(ProfileError::ZeroDeadline);
        }
        let mut channels = core::array::from_fn(|ch| Channel {
            limits: limits[ch],
            unit: calibration[ch],
            limit_rise: 0.0,
            blind_rise: 0.0,
        });
        for (ch, channel) in channels.iter_mut().enumerate() {
            channel.check(ch, seconds(deadlines.blind_ns()))?;
        }
        Ok(Self { board, sample_rate, deadlines, channels })
    }
}

impl Channel {
    fn check(&mut self, channel: usize, blind_seconds: f64) -> Result<(), ProfileError> {
        let (l, u) = (self.limits, self.unit);
        let fields = [
            ("full_scale_volts", l.full_scale_volts),
            ("ambient_celsius", l.ambient_celsius),
            ("coil_limit_celsius", l.coil_limit_celsius),
            ("coil_kelvin_per_watt", l.coil_kelvin_per_watt),
            ("coil_seconds", l.coil_seconds),
            ("magnet_kelvin_per_watt", l.magnet_kelvin_per_watt),
            ("magnet_seconds", l.magnet_seconds),
            ("excursion_mm_per_volt", l.excursion_mm_per_volt),
            ("excursion_limit_mm", l.excursion_limit_mm),
            ("impedance_min_ohm", l.impedance_min_ohm),
            ("impedance_max_ohm", l.impedance_max_ohm),
            ("volts_max", l.volts_max),
            ("amps_max", l.amps_max),
            ("signal_floor_volts", l.signal_floor_volts),
            ("coil_ohm", u.coil_ohm),
            ("volts_per_lsb", u.volts_per_lsb),
            ("amps_per_lsb", u.amps_per_lsb),
        ];
        for (field, value) in fields {
            if !(value.is_finite() && value > 0.0) {
                return Err(ProfileError::BadValue { channel, field });
            }
        }
        let rail = i16::MAX as f64;
        let contradictions = [
            ("coil limit is not above ambient", l.coil_limit_celsius <= l.ambient_celsius),
            (
                "coil resistance is outside the impedance range",
                u.coil_ohm < l.impedance_min_ohm || u.coil_ohm > l.impedance_max_ohm,
            ),
            ("full scale is beyond the plausible voltage", l.full_scale_volts > l.volts_max),
            ("full scale is beyond the plausible current", l.full_scale_volts / u.coil_ohm > l.amps_max),
            ("voltage telemetry cannot reach its plausible range", u.volts_per_lsb * rail < l.volts_max),
            ("current telemetry cannot reach its plausible range", u.amps_per_lsb * rail < l.amps_max),
            ("signal floor is not below full scale", l.signal_floor_volts >= l.full_scale_volts),
        ];
        if let Some((what, _)) = contradictions.iter().find(|(_, wrong)| *wrong) {
            return Err(ProfileError::Contradiction { channel, what });
        }
        self.limit_rise = l.coil_limit_celsius - l.ambient_celsius;
        self.blind_rise = self.full_scale_watts() * self.kelvin_per_joule() * blind_seconds;
        // Written so that a value that is not a number is refused too.
        if !(self.blind_rise < self.limit_rise) {
            return Err(ProfileError::DeadlinesTooLong { channel });
        }
        Ok(())
    }

    /// Watts of a full-scale square wave into the cold coil: the most there can be.
    pub fn full_scale_watts(&self) -> f64 {
        self.limits.full_scale_volts * self.limits.full_scale_volts / self.unit.coil_ohm
    }

    /// How fast the coil and its magnet heat together when nothing leaves.
    pub fn kelvin_per_joule(&self) -> f64 {
        self.limits.coil_kelvin_per_watt / self.limits.coil_seconds
            + self.limits.magnet_kelvin_per_watt / self.limits.magnet_seconds
    }

    /// The gain at which a sample peak reaches the excursion limit.
    pub fn excursion_gain(&self, peak: f64) -> f64 {
        let travel = peak * self.limits.full_scale_volts * self.limits.excursion_mm_per_volt;
        if travel <= self.limits.excursion_limit_mm {
            1.0
        } else {
            self.limits.excursion_limit_mm / travel
        }
    }
}
