use crate::plate::Delay;
use std::f64::consts::TAU;

pub(crate) struct Room {
    early: [Delay; 2],
    taps: [(usize, usize, f32); 12],
    lines: [Delay; 8],
    base: [usize; 8],
    lfo: [[f64; 2]; 8],
    turn: [[f64; 2]; 8],
    depth: f32,
    air: f32,
    low: [f32; 8],
    gain: [f32; 8],
    spread_corner: f32,
    side_low: [f32; 2],
    mix: f32,
}
impl Room {
    pub fn new(rate: f64, mix: f32) -> Self {
        let depths = [0.038564, 0.046748, 0.051212, 0.054188, 0.061876, 0.065844, 0.073532, 0.076508];
        let base = depths.map(|s| (rate * s).round() as usize);
        let depth = (rate * 0.00018) as f32;
        // Image-source path differences in metres, including the side walls,
        // stage floor and ceiling. Taps exchange sides on alternate paths.
        let paths = [
            2.76, 3.54, 4.27, 5.32, 6.51, 7.36, 8.52, 9.63, 10.54, 11.70, 13.07, 14.4,
        ];
        Self {
            early: std::array::from_fn(|_| Delay::new((0.045 * rate).ceil() as usize)),
            taps: std::array::from_fn(|i| {
                (
                    (paths[i] * rate / 343.).round() as usize,
                    i % 2,
                    0.342 / (1. + 0.19 * i as f32),
                )
            }),
            lines: base.map(|s| Delay::new(s + depth.ceil() as usize + 3)),
            base,
            lfo: std::array::from_fn(|i| {
                let (s, c) = (i as f64).sin_cos();
                [c, s]
            }),
            turn: std::array::from_fn(|i| {
                let (s, c) = (TAU * (0.17 + 0.021 * i as f64) / rate).sin_cos();
                [c, s]
            }),
            depth,
            low: [0.; 8],
            air: (1. - (-TAU * 3000. / rate).exp()) as f32,
            // The feedback matrix is an eight-channel orthonormal Hadamard.
            gain: depths.map(|d| (10f64.powf(-3. * d / 2.604) / 8f64.sqrt()) as f32),
            spread_corner: (1. - (-TAU * 280. / rate).exp()) as f32,
            side_low: [0.; 2],
            mix,
        }
    }
    pub fn render(&mut self, l: &mut [f32], r: &mut [f32]) {
        for (left, right) in l.iter_mut().zip(r) {
            if self.mix > 0. {
                let mut early = [0.; 2];
                for &(d, ear, gain) in &self.taps {
                    let arrival = self.early[ear].tap(d);
                    early[ear] += gain * arrival;
                    early[1 - ear] += 0.72 * gain * arrival;
                }
                self.early[0].push(*left);
                self.early[1].push(*right);
                let mut h = [0.; 8];
                for (i, v) in h.iter_mut().enumerate() {
                    let [x, y] = self.lfo[i];
                    let [c, s] = self.turn[i];
                    self.lfo[i] = [c * x - s * y, s * x + c * y];
                    let d = self.base[i] as f32 + self.depth * x as f32;
                    let j = d as usize;
                    let a = self.lines[i].tap(j);
                    let b = self.lines[i].tap(j + 1);
                    self.low[i] += self.air * (a + (b - a) * (d - j as f32) - self.low[i]);
                    if self.low[i].abs() < 1e-25 {
                        self.low[i] = 0.;
                    }
                    *v = self.low[i];
                }
                let wet = [
                    (h[0] + h[2] - h[4] + h[6]) * 0.45,
                    (h[1] - h[3] + h[5] + h[7]) * 0.45,
                ];
                for stride in [1, 2, 4] {
                    for group in h.chunks_exact_mut(2 * stride) {
                        let (a, b) = group.split_at_mut(stride);
                        for (a, b) in a.iter_mut().zip(b) {
                            let x = *a;
                            *a = x + *b;
                            *b = x - *b;
                        }
                    }
                }
                let feed_l = (*left + 0.4 * early[0]) * 1.10;
                let feed_r = (*right + 0.4 * early[1]) * 1.10;
                let input = [-feed_l, feed_r, -feed_l, feed_r, feed_l, -feed_r, feed_l, -feed_r];
                for (i, line) in self.lines.iter_mut().enumerate() {
                    let value = input[i] + h[i] * self.gain[i];
                    line.push(value);
                }
                let a = early[0] + wet[0];
                let b = early[1] + wet[1];
                let mid = 0.5 * (a + b);
                let side = 0.79 * (a - b);
                // Long wavelengths reach both capsules together. Remove
                // the differential bass from the reverberant field only.
                self.side_low[0] += self.spread_corner * (side - self.side_low[0]);
                let side = side - self.side_low[0];
                self.side_low[1] += self.spread_corner * (side - self.side_low[1]);
                let side = side - self.side_low[1];
                *left += self.mix * (mid + side);
                *right += self.mix * (mid - side);
            }
            // Linked, unity below the knee; preserve the stereo vector.
            let peak = left.abs().max(right.abs());
            const CEILING: f32 = 0.89125094;
            let knee = 0.8 * CEILING;
            if peak > knee {
                let x = peak - knee;
                let gain = (knee + x / (1. + x / (CEILING - knee))) / peak;
                *left *= gain;
                *right *= gain;
            }
        }
    }
    pub fn clear(&mut self) {
        for d in self.early.iter_mut().chain(&mut self.lines) {
            d.clear();
        }
        self.low.fill(0.);
        self.side_low.fill(0.);
        self.lfo = std::array::from_fn(|i| {
            let (s, c) = (i as f64).sin_cos();
            [c, s]
        });
    }
}
