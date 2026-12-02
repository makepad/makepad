//! The blow is integrated on a fixed physical time grid, independently of
//! the host rate. Only its complex force spectrum reaches the audio thread.
use crate::{scale::KeyScale, unison::C64};
use std::f64::consts::{PI, TAU};
pub(crate) const KNOTS: [u8; 6] = [18, 38, 60, 82, 105, 127];
// Fixed contact grid, more than thirteen evaluations per cycle even at the
// highest retained string partial. Host block size never enters the solve.
const RATE: f64 = 192000.;

// Shorter treble shanks deliver a narrower range of contact times for
// the same range of key speeds. Overall strike energy is regulated separately.
pub(crate) fn contact_velocity(key: &KeyScale, velocity: u8) -> f64 {
    let leverage = 0.58 + 0.42 / (1. + (key.fundamental / 218.).powi(2));
    68. + leverage * (velocity as f64 - 68.)
}

fn force(key: &KeyScale, velocity: f64, hardness: f64) -> Vec<f64> {
    let k = key.position();
    let mass = 0.0118 * (0.28f64).powf(k);
    let speed = 0.23 + 4.6 * (velocity / 127.).powf(1.55);
    let compression = 0.00195 * (0.16f64).powf(k) * (1.18 - 0.44 * velocity / 127.);
    // Stored work at the calibration compression equals the kinetic energy
    // of a 3 m/s hammer. Integrate separate hammer and string displacements.
    let exponent = key.felt_exponent;
    let force_scale = 0.5 * mass * 9. * (exponent + 1.) / compression * hardness;
    let impedance = key.strings as f64 * key.tension / (2. * key.length * key.fundamental);
    let delay = (RATE * key.strike_ratio / key.fundamental).round().max(1.) as usize;
    let mut samples = Vec::with_capacity(2048);
    let (mut v, mut x, mut string_v, mut reflected) = (speed, 0.0, 0.0, 0.0);
    let smooth = 1. - (-4. / delay as f64).exp();
    let mut separated = 0;
    // Follow at least one returning wave after separation for double contact.
    for i in 0..(0.024 * RATE) as usize {
        let strain = (x / compression).max(0.);
        let du = v - string_v;
        let f = force_scale * strain.powf(exponent) * (1. + 0.22 * du / (1. + du.abs()));
        let incident = if i >= delay { samples[i - delay] } else { 0. };
        reflected += smooth * (0.88 * incident - reflected);
        string_v = (f - reflected) / (2. * impedance);
        v -= f / (mass * RATE);
        x += (v - string_v) / RATE;
        samples.push(f);
        if x <= 0. && v < 0. {
            separated += 1;
        } else {
            separated = 0;
        }
        if separated > delay {
            break;
        }
    }
    while samples.last() == Some(&0.) {
        samples.pop();
    }
    samples
}

pub(crate) fn spectra(key: &KeyScale, count: usize, hardness: f64) -> [Vec<C64>; 6] {
    let turns: Vec<_> = (1..=count)
        .map(|n| C64::expj(TAU * key.partial(n) / RATE))
        .collect();
    let coefficients: Vec<_> = turns.iter().map(|z| 2. * z.re).collect();
    let spatial: Vec<_> = (1..=count)
        .map(|n| {
            let a = n as f64 * PI;
            let crown = 1.18 * a * key.crown_width / key.length;
            (a * key.strike_ratio).sin() * crown.sin() / (crown * RATE)
        })
        .collect();
    std::array::from_fn(|i| {
        let velocity = contact_velocity(key, KNOTS[i]);
        let force = force(key, velocity, hardness);
        // Compression shortens the relaxation time of the outer felt.
        // The soft surface and denser core transmit the force in series.
        let compression = velocity / 127.;
        let corner = (1750. + 4700. * compression.powi(3)) * hardness.sqrt();
        // Longitudinally distributed cap loading cancels opposite lobes.
        // On the long wound strings the local bridge velocity dominates.
        let middle = (key.fundamental / 180.).powi(4);
        let cap = 5.2 * middle / (1. + middle) / (1. + (key.fundamental / 395.).powi(5));
        // Goertzel at the actual stiff-string frequencies. Reversing the
        // samples gives the negative-exponent Fourier convention directly.
        // Each inner iteration is independent across partials.
        let mut current = vec![0.; count];
        let mut previous = vec![0.; count];
        for &sample in force.iter().rev() {
            for j in 0..count {
                let next = sample + coefficients[j] * current[j] - previous[j];
                previous[j] = current[j];
                current[j] = next;
            }
        }
        (0..count)
            .map(|j| {
                C64::new(current[j], 0.)
                    .sub(turns[j].scale(previous[j]))
                    .scale({
                        let n = (j + 1) as f64;
                        let relaxation = 1. / (1. + (key.partial(j + 1) / corner).powi(2));
                        spatial[j] * (1. + cap / n.powi(4)) * relaxation
                    })
            })
            .collect()
    })
}

/// Universal amplitude law, independently of string mass or force spectrum.
pub(crate) fn level(velocity: u8, range: f64, touch_slope: f64) -> f64 {
    let t = (velocity.clamp(1, 127) as f64 - 1.) / 126.;
    let x = t.powf(1.8);
    let response = x / (x + touch_slope * (1.0 - x));
    10f64.powf((response - 1.) * range / 20.)
}
