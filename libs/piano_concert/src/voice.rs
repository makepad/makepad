use crate::{
    hammer::{self, KNOTS},
    plate::Plate,
    scale::{KeyScale, LAST_DAMPER},
    simd::Bank,
    unison::{self, Unison, C64},
    ConcertConfig, BLOCK,
};
use std::f64::consts::{PI, TAU};
const ZERO: C64 = C64 { re: 0., im: 0. };

struct Pole {
    hz: f64,
    loss: f64,
    partial: usize,
    residue: C64,
    ears: [C64; 2],
    diffuse: [C64; 2],
    importance: f64,
}

fn solve(key: &KeyScale, plate: &Plate, rate: f64, c: &ConcertConfig) -> (Vec<Pole>, [Vec<C64>; 6]) {
    let count = (1..=48)
        .take_while(|&n| key.partial(n) < 14000f64.min(rate * 0.44))
        .count()
        .max(1);
    let spectra = hammer::spectra(key, count, c.hammer_hardness);
    let mut poles: Vec<Pole> = Vec::new();
    for n in 1..=count {
        let hz = key.partial(n);
        let (y, ears, rocking) = plate.response(key, hz);
        // The bridge cap also moves against the local spruce impedance.
        let y = y.div(C64::new(1., 0.).add(y.scale(550.)));

        let z = key.tension / key.length * key.strings as f64;
        // The unresolved short bending waves see a resistive characteristic
        // impedance. Resolved modes add their full complex mobility to it.
        let tenor = ((key.midi as f64 - 42.) / 12.).clamp(0., 1.);
        let bridge_loss = z * (1. - 0.32 * tenor) * (0.00052 + y.re) + (0.0014 + 0.0008 * tenor) * hz;
        // Wound strings store more kinetic energy per unit of bridge motion.
        let bass = 1. / (1. + (key.fundamental / 97.).powi(6));
        let winding = (key.fundamental / 50.).powi(4);
        let g = bridge_loss * (1. - bass * (0.62 + 0.20 * winding / (1. + winding)));
        let treble = (key.fundamental / 470.).powi(5);
        let wire_loss = 2.3 * treble / (1. + treble);
        let width = (1. - 0.47 * bass) * TAU * hz * (2f64.powf(c.unison_cents / 2400.) - 1.);
        let offsets = match key.strings {
            1 => [0.; 3],
            2 => [-width, width, 0.],
            _ => [-0.68 * width, -0.65 * width, 1.33 * width],
        };
        let u = Unison {
            strings: key.strings,
            s: 0.14 + wire_loss + 0.85 * (hz / hz.hypot(2400.)).powi(4) + 0.00020 * hz + 2.5e-8 * hz * hz,
            hl: 0.6 + 0.20 * treble / (1. + treble),
            e: offsets,
            shear: TAU * hz * 0.0016,
            e_pol: 0.13 + 0.00010 * hz,
            g,
            pull: z * y.im * (1. - 0.68 * bass),
            chi: 0.056,
            eta: 0.047,
            pd: 0.50 - 0.052 * tenor,
            rho: 0.8,
            h: match key.strings {
                1 => [1., 0., 0.],
                2 => [1.08, 0.92, 0.],
                _ => [1.13, 0.98, 0.89],
            },
        };
        let (modes, m) = unison::solve(&u);
        let first = poles.len();
        for mode in &modes[..m] {
            let residue = mode.main.add(mode.side);
            if residue.abs2() < 10f64.powf(-4.2) {
                continue;
            }
            // Horizontal force rocks the bridge, sampling the transverse
            // derivative of the same plate eigenfunctions. It has its own
            // pressure vector at the microphones throughout the decay.
            let ears =
                std::array::from_fn(|i| ears[i].mul(mode.main).add(rocking[i].mul(mode.side)).div(residue));
            let hz = hz + mode.lambda.im / TAU;
            let loss = -mode.lambda.re;
            if let Some(old) = poles[first..]
                .iter_mut()
                .find(|p| (p.hz - hz).abs() < 0.10 && (p.loss - loss).abs() < 0.13)
            {
                let combined = old.residue.add(residue);
                for i in 0..2 {
                    old.ears[i] = old.ears[i]
                        .mul(old.residue)
                        .add(ears[i].mul(residue))
                        .div(combined);
                }
                old.residue = combined;
            } else {
                poles.push(Pole {
                    hz,
                    loss,
                    partial: n,
                    residue,
                    ears,
                    diffuse: [ZERO; 2],
                    importance: 0.,
                });
            }
        }
        let energy = spectra.iter().map(|s| s[n - 1].abs2()).fold(0., f64::max);
        for p in &mut poles[first..] {
            let radiation = ears.iter().map(|x| x.abs2()).sum::<f64>() + 0.03 * (hz / 3600.).min(1.).powi(2);
            p.importance = energy * p.residue.abs2() * radiation / (1. + 0.1 * p.loss);
        }
    }
    let budget = if key.midi <= 72 { 56 } else { 24 };
    // At most six coupled poles per partial: all eight fit in the bass
    // and middle register budget, even for a three-string unison.
    poles.sort_by(|a, b| {
        let protected = |p: &Pole| key.midi <= 72 && p.partial <= 8;
        protected(b)
            .cmp(&protected(a))
            .then_with(|| b.importance.total_cmp(&a.importance))
    });
    poles.truncate(budget);
    for p in &mut poles {
        // Evaluate propagation at the coupled, damped pole itself. Its
        // diffuse particular solution includes the travel time of each tap.
        p.diffuse = plate.diffuse_response(p.hz, p.loss, rate);
        if rate != 48000. {
            let nominal = plate.nominal_diffuse(p.hz, p.loss);
            for i in 0..2 {
                p.ears[i] = p.ears[i].add(nominal[i]).sub(p.diffuse[i]);
            }
        }
    }
    poles.sort_by_key(|p| p.partial);
    (poles, spectra)
}

// Integrate the stereo power of each coherent unison over its complex
// poles. Different partials are orthogonal; prompt/aftersound cross terms
// within a partial matter both to regulation and to the passive bed.
struct EnergyWindow {
    terms: Vec<(usize, usize, C64)>,
}
impl EnergyWindow {
    fn new(poles: &[Pole], start: f64, end: f64) -> Self {
        let mut terms = Vec::with_capacity(poles.len() * 3);
        for (i, p) in poles.iter().enumerate() {
            let l = p.ears[0].add(p.diffuse[0]);
            let r = p.ears[1].add(p.diffuse[1]);
            for (j, q) in poles[..=i].iter().enumerate().rev().take_while(|(_, q)| q.partial == p.partial) {
                let d = C64::new(-p.loss - q.loss, TAU * (p.hz - q.hz));
                let exp = |t: f64| C64::expj(d.im * t).scale((t * d.re).exp());
                let integral = exp(end).sub(exp(start)).div(d.scale(end - start));
                let ql = q.ears[0].add(q.diffuse[0]).conj();
                let qr = q.ears[1].add(q.diffuse[1]).conj();
                let sym = if i == j { 0.5 } else { 1. };
                terms.push((i, j, l.mul(ql).add(r.mul(qr)).mul(integral).scale(sym)));
            }
        }
        Self { terms }
    }
    fn power(&self, excitation: &[C64]) -> f64 {
        self.terms.iter().map(|&(i, j, w)| excitation[i].mul(excitation[j].conj()).mul(w).re).sum()
    }
}

// The imaginary output of a complex pole driven on its real axis obeys
// a real second-order recurrence, with a one-sample delay in the input.
struct Longitudinal {
    twice_real: f64,
    radius_squared: f64,
    imaginary: f64,
    current: f64,
    previous: f64,
}

impl Longitudinal {
    fn advance(&mut self, prior_force: f64) -> f32 {
        let next = self.twice_real * self.current - self.radius_squared * self.previous
            + self.imaginary * prior_force;
        self.previous = self.current;
        self.current = next;
        next as f32
    }
}

pub(crate) struct Voice {
    bank: Bank,
    onset: Bank,
    strikes: [Vec<C64>; 6],
    base: Vec<[f32; 2]>,
    open_taps: Vec<[f32; 4]>,
    closed_taps: Vec<[f32; 4]>,
    bed: f32,
    bed_target: f32,
    bed_step: f32,
    felt_loss: Vec<f32>,
    damp: f32,
    target: f32,
    step: f32,
    age: usize,
    attack: Vec<f32>,
    pub active: bool,
    pub down: bool,
    pub caught: bool,
    undamped: bool,
    pub halo_rms: f32,

    longitudinal: [Longitudinal; 2],
    prior_force: f64,
    phantom_gain: f32,
    compression: f32,
    strain_stiffening: f32,

    knock_age: usize,
    knock: Vec<f32>,
    percussion: f32,
}

impl Voice {
    pub fn new(
        key: &KeyScale,
        plate: &Plate,
        bed: &crate::resonance::Resonance,
        rate: f64,
        c: &ConcertConfig,
    ) -> Self {
        let (mut poles, spectra) = solve(key, plate, rate, c);
        // A shared bridge displacement radiates as a monopole at long
        // wavelengths. Across the board the pressure gradient acquires a
        // quadrature component as the wavelength approaches the aperture.
        // Steer the two capsules around their common complex pressure.
        let x = (key.bridge[0] - 0.5) * 1.46;
        let near = |mic: f64| ((x - mic).powi(2) + 0.45f64.powi(2)).sqrt();
        let pan = (near(0.42) / near(-0.42)).powf(0.32 * c.stereo_width);
        let mut partial = 0;
        let mut steer = C64::new(1., 0.);
        for p in &mut poles {
            let l = p.ears[0].add(p.diffuse[0]);
            let r = p.ears[1].add(p.diffuse[1]);
            if partial != p.partial {
                // Refocus the spaced array on the bridge before applying
                // its aperture. Use one delay for all poles of this partial
                // so their measured prompt/aftersound interference survives.
                let cross = l.mul(r.conj());
                steer = cross.scale(1. / cross.abs2().sqrt().max(1e-30));
                partial = p.partial;
            }
            let center = l.add(r.mul(steer)).scale(0.5);
            let angle = 0.55 * (p.hz * c.stereo_width / 220.).atan();
            let phase = C64::expj(angle);
            p.ears = [
                center.mul(phase).scale(pan).sub(p.diffuse[0]),
                center.mul(phase.conj()).scale(1. / pan).sub(p.diffuse[1]),
            ];
        }
        let mut bank = Bank::new(poles.len());
        let mut base = Vec::new();
        let mut felt_loss = Vec::new();
        for (i, p) in poles.iter().enumerate() {
            bank.pole(i, p.hz, p.loss, rate, 0., p.ears);
            base.push([bank.packs[i / 8].cr[i % 8], bank.packs[i / 8].ci[i % 8]]);
            let contact = (PI * p.partial as f64 * key.damper_ratio).sin().powi(2);
            // The broad felt wedge also contacts adjacent string positions;
            // it leaves no perfectly free nodal partial under the damper.
            felt_loss.push(
                (((11.45 + 0.40 * ((60. - key.midi as f64) / 24.).clamp(0., 1.))
                    + 3.20 * contact * (1. + 0.05 * key.partial(p.partial) / key.fundamental))
                    / rate) as f32,
            );
        }
        let onset_energy = EnergyWindow::new(&poles, 0.02, 0.30);
        // Regulate the blow to a broad register curve. Restoring equal RMS
        // to every key would undo the smaller radiating area in the treble.
        let register = 0.17 + 0.57 / (1. + (key.fundamental / 545.).powf(2.5));
        let strikes = std::array::from_fn(|k| {
            let mut s: Vec<C64> = poles
                .iter()
                .map(|p| spectra[k][p.partial - 1].mul(p.residue))
                .collect();
            // Radiation energy includes coherent residues of each unison.
            // Average over the attack measurement window, including decay.
            let energy = onset_energy.power(&s);
            let normalization = 0.135 * register / (2. * energy).max(1e-20).sqrt();
            for a in &mut s {
                *a = a.scale(normalization);
            }
            s
        });
        let energy = EnergyWindow::new(&poles, 0.3, 1.3).power(&strikes[2]);
        let halo_rms = (0.5 * energy).max(0.).sqrt() as f32;
        let coupling: Vec<_> = poles.iter().map(|p| bed.conductance(p.hz)).collect();
        let bed_excitation: Vec<_> = strikes[2]
            .iter()
            .zip(&coupling)
            .map(|(a, &g)| a.scale(g))
            .collect();
        let mixed: Vec<_> = strikes[2]
            .iter()
            .zip(&bed_excitation)
            .map(|(a, &b)| a.add(b))
            .collect();
        let sustain_energy = EnergyWindow::new(&poles, 1., 3.);
        let dry = sustain_energy.power(&strikes[2]);
        let free = sustain_energy.power(&bed_excitation);
        let cross = sustain_energy.power(&mixed) - dry - free;
        // Solve the quadratic energy balance for the passive bed's return.
        // Store only its extra radiated pressure; the free poles live in the
        // shared bank and are excited even by keys that have been released.
        let gain = 2. * (10f64.powf(0.15) - 1.) * dry
            / (cross + (cross * cross + 4. * free * dry * (10f64.powf(0.15) - 1.)).sqrt()).max(1e-20);
        let open_taps = poles
            .iter()
            .zip(&coupling)
            .map(|(p, &g)| {
                let [l, r] =
                    std::array::from_fn(|i| p.ears[i].add(p.diffuse[i]).scale(g * gain * c.sympathetic));
                [l.re as f32, -l.im as f32, r.re as f32, -r.im as f32]
            })
            .collect();
        // Interpolate magnitude and unwrapped phase independently: two
        // physical blows can differ in time centroid by half a period.
        let mut strikes = strikes;
        for i in 0..poles.len() {
            let mut last = 0.;
            for knot in &mut strikes {
                let a = knot[i];
                let angle = a.im.atan2(a.re);
                let phase = last + (angle - last + PI).rem_euclid(TAU) - PI;
                knot[i] = C64::new(a.abs2().sqrt(), phase);
                last = phase;
            }
        }
        let bass_bloom = (0.001 + 0.022 * (key.fundamental / 55.).min(1.).powi(4))
            / (1. + (key.fundamental / 100.).powi(4));
        let length = ((0.0012 - 0.00085 * key.position() + bass_bloom) * rate).round() as usize;
        let attack = (0..length)
            .map(|i| (0.5 - 0.5 * (PI * i as f64 / (length - 1) as f64).cos()) as f32)
            .collect();
        let k = key.position();
        let knock_length = ((0.025 - 0.013 * k) * rate) as usize;
        let mut seed = key.midi as u32;
        let grain: Vec<f64> = (0..(8000. * knock_length as f64 / rate).ceil() as usize + 2)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                seed as i32 as f64 / i32::MAX as f64
            })
            .collect();
        let noise_gain = 18. * 10f64.powf(c.hammer_tone_db / 20.);
        let knock = (0..knock_length)
            .map(|i| {
                let t = i as f64 / rate;
                let env = (PI * i as f64 / knock_length as f64).sin().powi(2) * (-210. * t).exp();
                let at = t * 8000.;
                let j = at as usize;
                let noise = grain[j] + (grain[j + 1] - grain[j]) * (at - j as f64);
                (env * (TAU * t * (480. + 720. * k)).sin() * (110. + noise_gain * noise)) as f32
            })
            .collect();
        let longitudinal = [1., 2.].map(|n| {
            let hz = 5000. / (2. * key.length) * n;
            let pole = C64::expj(TAU * hz / rate).scale((-(8. + 3. * n) / rate).exp());
            Longitudinal {
                twice_real: 2. * pole.re,
                radius_squared: pole.abs2(),
                imaginary: pole.im,
                current: 0.,
                previous: 0.,
            }
        });
        Self {
            onset: bank.clone(),
            bank,
            strikes,
            base,
            closed_taps: poles
                .iter()
                .map(|p| {
                    [
                        p.ears[0].re as f32,
                        -p.ears[0].im as f32,
                        p.ears[1].re as f32,
                        -p.ears[1].im as f32,
                    ]
                })
                .collect(),
            open_taps,
            bed: 0.,
            bed_target: 0.,
            bed_step: (BLOCK as f64 / (rate * 0.015)) as f32,
            felt_loss,
            damp: 0.,
            target: 0.,
            step: (BLOCK as f64 / (rate * (0.045 - 0.030 * k))) as f32,
            age: length,
            attack,
            active: false,
            down: false,
            caught: false,
            undamped: key.midi > LAST_DAMPER,
            halo_rms,

            longitudinal,
            prior_force: 0.,
            strain_stiffening: (16. * (1.72 / key.length).powi(2)) as f32,
            compression: 1.,
            phantom_gain: if key.midi <= 72 {
                // The long bass strings drive the longitudinal branch most
                // strongly. Its input is squared bridge force, upstream of
                // the soundboard pressure gain used to regulate the blow.
                (c.phantoms * 160000. * (key.length / 1.65).min(1.).powi(2) / rate) as f32
            } else {
                0.
            },

            knock_age: knock_length,
            knock,
            percussion: 0.,
        }
    }
    pub fn damper(&mut self, lift: f32) {
        self.target = if self.undamped || self.down || self.caught {
            0.
        } else {
            1. - lift
        };
    }
    pub fn pedal(&mut self, lift: f32) {
        self.bed_target = lift;
    }
    fn bed_amount(&mut self, next: f32) {
        for (i, taps) in self.open_taps.iter().enumerate() {
            let (g, j) = (i / 8, i % 8);
            for b in [&mut self.bank, &mut self.onset] {
                let p = &mut b.packs[g];
                let base = self.closed_taps[i];
                p.out_l[j] = base[0] + next * taps[0];
                p.lag_l[j] = base[1] + next * taps[1];
                p.out_r[j] = base[2] + next * taps[2];
                p.lag_r[j] = base[3] + next * taps[3];
            }
        }
        self.bed = next;
    }
    pub fn control(&mut self, flush: bool) {
        if self.bed != self.bed_target {
            self.bed_amount(self.bed + (self.bed_target - self.bed).clamp(-self.bed_step, self.bed_step));
        }
        if self.damp != self.target {
            self.damp += (self.target - self.damp).clamp(-self.step, self.step);
            for (i, &[cr, ci]) in self.base.iter().enumerate() {
                let d = 1. - self.damp * self.felt_loss[i];
                for b in [&mut self.bank, &mut self.onset] {
                    let p = &mut b.packs[i / 8];
                    p.cr[i % 8] = cr * d;
                    p.ci[i % 8] = ci * d;
                }
            }
        }
        if flush && self.age == self.attack.len() {
            self.active = self.bank.flush_quiet()
                || self.knock_age < self.knock.len()
                || self
                    .longitudinal
                    .iter()
                    .any(|s| s.current.abs().max(s.previous.abs()) > 1e-20);
        }
    }
    pub fn strike(&mut self, v: u8, soft: bool, c: &ConcertConfig) -> f32 {
        let velocity = v.min(127);
        let timbre = if soft {
            velocity.saturating_sub(12)
        } else {
            velocity
        };
        let hi = KNOTS.partition_point(|&x| x < timbre).clamp(1, 5);
        let t = ((timbre as f64 - KNOTS[hi - 1] as f64) / (KNOTS[hi] - KNOTS[hi - 1]) as f64).clamp(0., 1.);
        let level = hammer::level(velocity, c.dynamics_db, c.touch_slope) * if soft { 0.84 } else { 1. };
        let prior = self.attack.get(self.age).copied().unwrap_or(0.);
        for i in 0..self.base.len() {
            let (g, j) = (i / 8, i % 8);
            let old = &mut self.bank.packs[g];
            let new = &mut self.onset.packs[g];
            old.re[j] += prior * new.re[j];
            old.im[j] += prior * new.im[j];
            let felt = 0.12 + 0.3 * level as f32;
            let polar = self.strikes[hi - 1][i]
                .scale(1. - t)
                .add(self.strikes[hi][i].scale(t));
            let amp = C64::expj(polar.im).scale(polar.re * level);
            new.re[j] = amp.re as f32 - felt * old.re[j];
            new.im[j] = amp.im as f32 - felt * old.im[j];
        }
        self.age = 0;
        self.knock_age = 0;
        self.active = true;
        self.down = true;
        self.target = 0.;
        // Increasing longitudinal tension stiffens the string at large
        // amplitudes, reducing the compliance available to the quadratic drive.
        self.compression = 1. / (1. + self.strain_stiffening * level as f32);
        self.percussion = (level * c.hammer_noise) as f32;
        level as f32
    }
    pub fn render(
        &mut self,
        l: &mut [f32],
        r: &mut [f32],
        bridge: &mut [f32; BLOCK],
        action: &mut [f32; BLOCK],
    ) {
        let n = l.len();
        let knocks = n.min(self.knock.len() - self.knock_age);
        for (out, impact) in action[..knocks].iter_mut().zip(&self.knock[self.knock_age..]) {
            *out += impact * self.percussion;
        }
        self.knock_age += knocks;
        if self.phantom_gain == 0. && self.age == self.attack.len() {
            self.bank.run::<false, true>(&[], l, r, bridge);
            return;
        }
        let mut force = [0.; BLOCK];
        self.bank.run::<false, true>(&[], l, r, &mut force);
        if self.age < self.attack.len() {
            let count = n.min(self.attack.len() - self.age);
            let (mut a, mut b, mut f) = ([0.; BLOCK], [0.; BLOCK], [0.; BLOCK]);
            self.onset
                .run::<false, true>(&[], &mut a[..count], &mut b[..count], &mut f);
            for j in 0..count {
                let w = self.attack[self.age + j];
                l[j] += a[j] * w;
                r[j] += b[j] * w;
                force[j] += f[j] * w;
            }
            self.age += count;
            if self.age == self.attack.len() {
                // Merge the two free solutions at the same sample instant.
                // The caller splits the interval at this boundary.
                debug_assert_eq!(count, n);
                for (old, new) in self.bank.packs.iter_mut().zip(&mut self.onset.packs) {
                    for i in 0..8 {
                        old.re[i] += new.re[i];
                        old.im[i] += new.im[i];
                    }
                }
            }
        }
        if self.phantom_gain != 0. {
            let [first, second] = &mut self.longitudinal;
            for j in 0..n {
                let a = first.advance(self.prior_force);
                let b = second.advance(self.prior_force);
                self.prior_force = (force[j] * force[j] * self.phantom_gain * self.compression) as f64;
                l[j] = (l[j] + a) + b;
                r[j] = (r[j] + a) + b;
            }
        }
        for j in 0..n {
            bridge[j] += force[j];
        }
    }
    pub fn onset_left(&self) -> usize {
        self.attack.len() - self.age
    }
    pub fn clear(&mut self) {
        if self.bed != 0. {
            self.bed_amount(0.);
        }
        self.bed_target = 0.;
        self.bank.clear();
        self.onset.clear();
        self.active = false;
        self.down = false;
        self.caught = false;
        self.age = self.attack.len();
        self.knock_age = self.knock.len();

        self.target = 0.;
        self.damp = 0.;
        for (i, &[cr, ci]) in self.base.iter().enumerate() {
            for b in [&mut self.bank, &mut self.onset] {
                let p = &mut b.packs[i / 8];
                p.cr[i % 8] = cr;
                p.ci[i % 8] = ci;
            }
        }
        self.prior_force = 0.;
        for s in &mut self.longitudinal {
            s.current = 0.;
            s.previous = 0.;
        }
    }
}
