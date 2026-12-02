use crate::{plate::Plate, scale::KeyScale, simd::Bank, unison::C64, ConcertConfig, BLOCK};
use std::f64::consts::TAU;

pub(crate) struct Resonance {
    poles: Vec<(f64, f64)>,
    free_gain: [f32; 88],
    halo: Bank,
    contact_share: [f32; 176],
    strings: Bank,
    pedal: f32,
    ringing: bool,
    halo_level: f32,
    string_level: f32,
    noise: u32,
    breath: f32,
    low: f32,
    fall: f32,
    filter: f32,
    foley: f32,
}
impl Resonance {
    pub fn new(keys: &[KeyScale; 88], plate: &Plate, rate: f64, c: &ConcertConfig) -> Self {
        let mut halo = Bank::new(176);
        let mut contact_share = [0.; 176];
        for (i, share) in contact_share.iter_mut().enumerate() {
            let (hz, loss) = match i {
                0..64 => {
                    let k = &keys[24 + i];
                    let ratio = 6.1 - 4.1 * i as f64 / 63.;
                    let segment = k.length / ratio;
                    let stiff = (1. + k.b * ratio * ratio) / (1. + k.b);
                    (k.fundamental * k.length / segment * stiff.sqrt(), 2.3)
                }
                64..128 => {
                    let k = &keys[69 + (i - 64) % 19];
                    (k.partial(1 + (i - 64) / 19), 1.2)
                }
                128..160 => (72. * (24f64).powf((i - 128) as f64 / 31.), 1.8),
                _ => (keys[3 + (i - 160) * 4].partial(2), 7.),
            };
            // The shorter duplex segments respond to the compressed felt
            // core. Long case modes follow the whole blow.
            *share = (hz / hz.hypot(1450.)).powi(2) as f32;
            let phase = (i as f64 * 2.39996).sin();
            let angle = 0.55 * phase.signum() * (hz * c.stereo_width / 220.).atan();
            let ears = [C64::expj(phase + angle), C64::expj(phase - angle)];
            // The cabinet and duplex segments radiate through the board;
            // the shortest segments couple less air to the microphones.
            let bay = (hz / 3300.).powi(2);
            let rib = 1. + 1.60 * bay / ((1. - bay).powi(2) + bay);
            let radiation = 2.38 * rib / ((1. + (hz / 2000.).powi(2)) * (1. + (hz / 4100.).powi(2)));
            halo.pole(i, hz, loss, rate, 0.0015 * loss / rate, ears.map(|e| e.scale(radiation)));
        }
        let mut strings = Bank::new(88 * 6);
        let mut poles = Vec::new();
        let mut free_power = [0f64; 88];
        for (i, k) in keys.iter().enumerate() {
            for n in 1..=6 {
                let hz = k.partial(n);
                if hz > 14000f64.min(0.45 * rate) {
                    continue;
                }
                let (_, ears, _) = plate.response(k, hz);
                let loss = 1.3 + 0.0007 * hz;
                poles.push((TAU * hz, loss));
                let norm = (0.5 * (ears[0].abs2() + ears[1].abs2())).sqrt().max(1e-10);
                // On an unstruck string both the drive and the return cross
                // the bridge. Short waves transfer less power on each pass.
                let transmission = 1. / ((1. + (hz / 2100.).powi(2)) * (1. + (hz / 4200.).powi(2)));
                let slot = 6 * i + n - 1;
                strings.pole(
                    slot,
                    hz,
                    loss,
                    rate,
                    0.008 * loss / rate,
                    ears.map(|e| e.scale(transmission / norm)),
                );
                for (j, key) in keys.iter().enumerate() {
                    let order = hz / key.fundamental;
                    // Invert the stiff string dispersion before finding the
                    // nearest line; the harmonics grow apart in the bass.
                    let n = (2. * order * order * (1. + key.b)
                        / (1. + (1. + 4. * key.b * order * order * (1. + key.b)).sqrt()))
                    .sqrt()
                    .round()
                    .max(1.) as usize;
                    if (key.partial(n) - hz).abs() > (0.3 * key.fundamental).min(12.) {
                        let shape = ((slot * 29 + key.midi as usize * 37) % 83) as f64 / 41. - 1.;
                        free_power[j] +=
                            0.5 * (shape * transmission).powi(2) * ((-0.6 * loss).exp() - (-2.6 * loss).exp()) / (2. * loss);
                    }
                }
            }
        }
        Self {
            poles,
            free_gain: free_power.map(|v| (0.0353 / v.sqrt()) as f32),
            halo,
            contact_share,
            strings,
            pedal: 0.,
            ringing: false,
            halo_level: c.halo as f32,
            string_level: c.sympathetic as f32,
            noise: 1,
            breath: 0.,
            low: 0.,
            fall: (-130. / rate).exp() as f32,
            filter: (1. - (-TAU * 1300. / rate).exp()) as f32,
            foley: c.hammer_noise as f32,
        }
    }
    /// Real part of the open string bed's mobility at the source pole.
    /// The forced component reradiates with the struck string; free poles
    /// retain the independently evolving response after the bridge unloads.
    pub fn conductance(&self, hz: f64) -> f64 {
        let w = TAU * hz;
        let g: f64 = self
            .poles
            .iter()
            .map(|&(omega, loss)| loss * loss / (loss * loss + (omega - w).powi(2)))
            .sum();
        g / (1. + g)
    }
    pub fn pedal(&mut self, v: f32) {
        self.breath += (self.pedal - v).max(0.) * 0.0001 * self.foley;
        self.pedal = v;
        self.ringing |= v > 0.;
    }
    pub fn release(&mut self) {
        self.breath += 0.000015 * self.foley;
    }
    pub fn strike(&mut self, key: u8, amplitude: f32, velocity: f32) {
        let compression = 0.82 * ((velocity / 68.).powi(2) - 1.);
        // Broadband bridge impulse projects onto duplex, top strings, case
        // and the small movement left under a closed felt wedge.
        for (i, p) in self.halo.packs.iter_mut().enumerate() {
            for j in 0..8 {
                let mode = 8 * i + j;
                let phase = ((mode * 37 + key as usize * 19) % 89) as f32 / 44. - 1.;
                let felt = 1. + compression * self.contact_share[mode];
                p.im[j] += phase * amplitude * felt * 0.00552 * self.halo_level;
            }
        }
        if self.pedal > 0. {
            for (i, p) in self.strings.packs.iter_mut().enumerate() {
                for j in 0..8 {
                    let phase = (((8 * i + j) * 29 + key as usize * 37) % 83) as f32 / 41. - 1.;
                    p.im[j] += phase
                        * amplitude
                        * self.free_gain[(key - 21) as usize]
                        * self.string_level
                        * self.pedal;
                }
            }
        }
    }
    pub fn render(&mut self, bridge: &[f32], action: &[f32], l: &mut [f32], r: &mut [f32]) {
        let mut drive = [0.; BLOCK];
        // The shank also strikes the keybed, transmitting its short burst
        // through the case and into the attached harp and string segments.
        for ((d, x), impact) in drive.iter_mut().zip(bridge).zip(action) {
            *d = *x * self.halo_level + 0.02 * impact;
        }
        self.halo.run::<true, false>(&drive, l, r, &mut [0.; BLOCK]);
        if self.ringing {
            for (d, x) in drive.iter_mut().zip(bridge) {
                *d = *x * self.pedal * self.string_level;
            }
            self.strings.run::<true, false>(&drive, l, r, &mut [0.; BLOCK]);
        }
        for (a, b) in l.iter_mut().zip(r) {
            if self.breath < 1e-12 {
                self.breath = 0.;
                self.low = 0.;
                break;
            }
            self.noise ^= self.noise << 13;
            self.noise ^= self.noise >> 17;
            self.noise ^= self.noise << 5;
            self.low += self.filter * (self.noise as i32 as f32 / i32::MAX as f32 - self.low);
            *a += self.low * self.breath;
            *b += self.low * self.breath * 0.86;
            self.breath *= self.fall;
        }
    }
    pub fn flush(&mut self) {
        self.halo.flush_quiet();
        if self.pedal == 0. && self.ringing {
            self.ringing = self.strings.flush_quiet();
        }
    }
    pub fn clear(&mut self) {
        self.halo.clear();
        self.strings.clear();
        self.noise = 1;
        self.breath = 0.;
        self.low = 0.;
        self.pedal = 0.;
        self.ringing = false;
    }
}
