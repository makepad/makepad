//! Speaking length, load-bearing steel core and tension in SI units.
use std::f64::consts::PI;

pub const FIRST_KEY: u8 = 21;
pub const LAST_KEY: u8 = 108;
pub const LAST_DAMPER: u8 = 89;

#[derive(Clone, Copy, Debug)]
pub struct KeyScale {
    pub midi: u8,
    pub length: f64,
    pub core_diameter: f64,
    pub tension: f64,
    pub b: f64,
    pub fundamental: f64,
    pub strings: usize,
    pub felt_exponent: f64,
    pub crown_width: f64,
    pub strike_ratio: f64,
    pub damper_ratio: f64,
    /// Fractional coordinates in the vibrating plate.
    pub bridge: [f64; 2],
}

impl KeyScale {
    pub fn partial(&self, n: usize) -> f64 {
        let n = n as f64;
        self.fundamental * n * ((1.0 + self.b * n * n) / (1.0 + self.b)).sqrt()
    }
    pub(crate) fn position(&self) -> f64 {
        (self.midi - FIRST_KEY) as f64 / 87.0
    }
}

// Speaking length (m), drawn wire core (mm), tension (N). The winding adds
// linear mass without contributing appreciably to bending stiffness.
const SCALE: [(u8, f64, f64, f64); 10] = [
    (21, 2.08, 1.486, 810.),
    (24, 1.99, 1.306, 810.),
    (33, 1.75, 1.056, 820.),
    (36, 1.65, 1.033, 810.),
    (48, 1.10, 1.033, 760.),
    (60, 0.62, 1.013, 780.),
    (72, 0.331, 0.947, 750.),
    (84, 0.187, 0.888, 750.),
    (96, 0.099, 0.807, 700.),
    (108, 0.052, 0.736, 700.),
];

pub fn build_scale() -> [KeyScale; 88] {
    let mut scale = std::array::from_fn(|i| {
        let midi = FIRST_KEY + i as u8;
        let k = i as f64 / 87.;
        let a = SCALE.partition_point(|p| p.0 < midi).max(1);
        let (lo, hi) = (SCALE[a - 1], SCALE[a]);
        let t = (midi - lo.0) as f64 / (hi.0 - lo.0) as f64;
        let length = lo.1 * (hi.1 / lo.1).powf(t);
        let core_diameter = 0.001 * (lo.2 + t * (hi.2 - lo.2));
        let tension = lo.3 + t * (hi.3 - lo.3);
        let b = PI.powi(3) * 2.0e11 * core_diameter.powi(4) / (64. * tension * length * length);
        let smoother = k.powi(3) * (10. + k * (-15. + 6. * k));
        KeyScale {
            midi,
            length,
            core_diameter,
            tension,
            b,
            fundamental: 0.,
            strings: if midi < 29 {
                1
            } else if midi < 42 {
                2
            } else {
                3
            },
            felt_exponent: 2.6 + 0.7 * smoother,
            crown_width: 0.012 - 0.0075 * k,
            strike_ratio: 1. / (8.6 + 3.9 * k),
            damper_ratio: 1. / (6.5 + 1.5 * k),
            bridge: [0.12 + 0.77 * k, 0.77 - 0.52 * k + 0.085 * (PI * k).sin()],
        }
    });
    // Solve octave matches in both directions from the temperament octave.
    // For a low note and the note above, match partial 2m below to m above.
    let octave_ratio = |lower: &KeyScale, upper: &KeyScale| {
        let m = if lower.midi < 57 {
            2. + 2. * ((57. - lower.midi as f64) / 36.).min(1.)
        } else {
            (2. - (lower.midi as f64 - 57.) / 15.).max(1.)
        };
        2. * (((1. + lower.b * (2. * m).powi(2)) / (1. + lower.b))
            / ((1. + upper.b * m * m) / (1. + upper.b)))
            .sqrt()
    };
    let octave = octave_ratio(&scale[36], &scale[48]);
    for key in 58..=69 {
        scale[key - 21].fundamental = 440. * octave.powf((key as f64 - 69.) / 12.);
    }
    for i in (0..37).rev() {
        scale[i].fundamental = scale[i + 12].fundamental / octave_ratio(&scale[i], &scale[i + 12]);
    }
    for i in 49..88 {
        scale[i].fundamental = scale[i - 12].fundamental * octave_ratio(&scale[i - 12], &scale[i]);
    }
    scale
}
