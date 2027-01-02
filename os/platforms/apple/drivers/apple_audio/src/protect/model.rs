//! The coil model: two thermal stages in series, coil to magnet and magnet to ambient, each a
//! resistance and a time constant.
//!
//! Every step errs warm. Heat added over `dt` is `P R dt/tau` (at least the exact
//! `P R (1 - exp(-dt/tau))`), and what remains after cooling is `1 / (1 + dt/tau)` (at least the
//! exact `exp(-dt/tau)`), so the modelled coil is never colder than the described one.

use super::profile::Channel;
use super::{AmpSense, Fault};

/// A loud block has at least this many times the silence floor's energy.
const LOUD_ENERGY: f64 = 16.0;

/// Kelvin of each stage above the next.
#[derive(Clone, Copy, Debug)]
pub(super) struct Heat {
    coil: f64,
    magnet: f64,
}

impl Heat {
    /// All of the rise in the magnet, the stage that cools slowest.
    pub fn at_limit(channel: &Channel) -> Self {
        Self { coil: 0.0, magnet: channel.limit_rise }
    }

    fn rise(&self) -> f64 {
        self.coil + self.magnet
    }

    pub fn coil_celsius(&self, channel: &Channel) -> f64 {
        channel.limits.ambient_celsius + self.rise()
    }

    fn cooled(&self, channel: &Channel, seconds: f64) -> Self {
        Self {
            coil: self.coil / (1.0 + seconds / channel.limits.coil_seconds),
            magnet: self.magnet / (1.0 + seconds / channel.limits.magnet_seconds),
        }
    }

    fn add(&mut self, channel: &Channel, joules: f64) {
        self.coil += joules * channel.limits.coil_kelvin_per_watt / channel.limits.coil_seconds;
        self.magnet += joules * channel.limits.magnet_kelvin_per_watt / channel.limits.magnet_seconds;
    }

    pub fn advance(&mut self, channel: &Channel, watts: f64, seconds: f64) {
        *self = self.cooled(channel, seconds);
        self.add(channel, watts * seconds);
    }

    /// The largest gain, at most 1, that ends a block of `watts` at full gain below the limit
    /// with room left for the blind time.
    pub fn thermal_gain(&self, channel: &Channel, watts: f64, seconds: f64) -> f64 {
        let room = channel.limit_rise - channel.blind_rise - self.cooled(channel, seconds).rise();
        let wanted = watts * seconds * channel.kelvin_per_joule();
        if wanted <= room {
            1.0
        } else if room <= 0.0 {
            0.0
        } else {
            sqrt_below(room / wanted)
        }
    }

    /// Adds measured power beyond what was commanded. Less than commanded is not credited.
    pub fn add_excess(&mut self, channel: &Channel, watts: f64, seconds: f64) -> Result<(), Fault> {
        if watts > 0.0 {
            self.add(channel, watts * seconds);
            if self.rise() > channel.limit_rise {
                return Err(Fault::OverTemperature);
            }
        }
        if !self.rise().is_finite() {
            return Err(Fault::ModelDiverged);
        }
        Ok(())
    }

    /// Adds the most the coil can gain unseen, which by design ends at its limit.
    pub fn add_blind(&mut self, channel: &Channel) {
        let rise = channel.blind_rise.min(channel.limit_rise - self.rise());
        if rise > 0.0 {
            // In the slow stage, so that it cools late rather than early.
            self.magnet += rise;
        }
    }
}

/// One amplifier's telemetry for one block, in units.
pub(super) struct Measured {
    volts_sq: f64,
    amps_sq: f64,
    /// Heat in the coil, at most: electrical power, or the current's in the cold coil.
    pub watts: f64,
}

impl Measured {
    pub fn new(channel: &Channel, sense: &AmpSense, frames: usize) -> Result<Self, Fault> {
        if sense.volts.len() != frames || sense.amps.len() != frames {
            return Err(Fault::TelemetryShape);
        }
        let (volts_lsb, amps_lsb) = (channel.unit.volts_per_lsb, channel.unit.amps_per_lsb);
        check_samples(sense.volts, channel.limits.volts_max / volts_lsb)?;
        check_samples(sense.amps, channel.limits.amps_max / amps_lsb)?;
        let mean = |a: &[i16], b: &[i16]| {
            let sum: i64 = a.iter().zip(b).map(|(a, b)| *a as i64 * *b as i64).sum();
            sum as f64 / frames as f64
        };
        let amps_sq = mean(sense.amps, sense.amps) * amps_lsb * amps_lsb;
        let electrical = mean(sense.volts, sense.amps) * volts_lsb * amps_lsb;
        Ok(Self {
            volts_sq: mean(sense.volts, sense.volts) * volts_lsb * volts_lsb,
            amps_sq,
            watts: electrical.max(amps_sq * channel.unit.coil_ohm),
        })
    }

    /// Whether voltage and current fit the speaker and the block that was played.
    pub fn check(&self, channel: &Channel, commanded_watts: f64) -> Result<(), Fault> {
        let l = &channel.limits;
        let floor_sq = l.signal_floor_volts * l.signal_floor_volts;
        let is_silent = self.volts_sq < floor_sq;
        if is_silent && commanded_watts * channel.unit.coil_ohm > LOUD_ENERGY * floor_sq {
            return Err(Fault::SenseSilent);
        }
        let shorted = self.amps_sq * l.impedance_min_ohm * l.impedance_min_ohm > self.volts_sq.max(floor_sq);
        let open = !is_silent && self.volts_sq > self.amps_sq * l.impedance_max_ohm * l.impedance_max_ohm;
        if shorted || open {
            return Err(Fault::SenseImpedance);
        }
        Ok(())
    }
}

/// Refuses what a dead bus, a stuck converter or an overloaded one reads as.
fn check_samples(samples: &[i16], max_lsb: f64) -> Result<(), Fault> {
    let (mut low, mut high) = (i16::MAX, i16::MIN);
    for sample in samples {
        low = low.min(*sample);
        high = high.max(*sample);
    }
    if low == i16::MIN || high == i16::MAX || high.unsigned_abs().max(low.unsigned_abs()) as f64 > max_lsb {
        return Err(Fault::SenseOutOfRange);
    }
    match (low, high) {
        (0, 0) => Err(Fault::SenseAllZeros),
        (-1, -1) => Err(Fault::SenseAllOnes),
        _ if low == high => Err(Fault::SenseFrozen),
        _ => Ok(()),
    }
}

/// The square root of a value in `0..=1`, rounded down (`core` has none).
fn sqrt_below(value: f64) -> f64 {
    if value <= 0.0 {
        return 0.0;
    }
    // Halving the exponent is within 7 percent; Newton then closes in from above.
    let mut root = f64::from_bits((value.to_bits() >> 1) + (1023 << 51));
    for _ in 0..4 {
        root = 0.5 * (root + value / root);
    }
    root.min(value / root)
}
