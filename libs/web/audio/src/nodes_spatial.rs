//! Spatialization audio nodes:
//! - `StereoPannerNode` (`StereoPannerState`, W3C §1.29 equal-power stereo/mono panning)
//! - `AudioListener` (`AudioListenerState`, 9 a-rate position/forward/up params)
//! - `PannerNode` (`PannerNodeState`, Three.js `PositionalAudio`: equalpower + structural
//!   HRTF (spherical-head ITD and shadow, elevation-dependent pinna echoes), 3 distance models,
//!   directional sound cones)

use crate::detmath::DetMath;
use crate::buffer::AudioBus;
use crate::param::{AudioParamState, AutomationRate, CurveSink};
use crate::{AudioError, Refusal, MAX_SAMPLE_RATE, RENDER_QUANTUM_FRAMES};
use std::f64::consts::FRAC_PI_2;
use std::ops::Range;

/// Equal-power panning of a mono source or the far side of a stereo pair.
#[derive(Clone, Copy)]
enum Pan {
    Mono(f32, f32),
    Left(f32, f32),
    Right(f32, f32),
}

impl Pan {
    fn gains(x: f64) -> (f32, f32) {
        let angle = x * FRAC_PI_2;
        (angle.det_cos() as f32, angle.det_sin() as f32)
    }

    fn mono(x: f64) -> Self {
        let (l, r) = Self::gains(x);
        Self::Mono(l, r)
    }

    fn stereo(pan: f64) -> Self {
        if pan <= 0.0 {
            let (l, r) = Self::gains(pan + 1.0);
            Self::Left(l, r)
        } else {
            let (l, r) = Self::gains(pan);
            Self::Right(l, r)
        }
    }

    /// Select the mixing rule once for the whole interval at this pan.
    #[inline]
    fn mix(self, input: &AudioBus, frames: Range<usize>, mut write: impl FnMut(usize, f32, f32)) {
        let left = input.channel(0);
        match self {
            Self::Mono(gl, gr) => frames.for_each(|i| write(i, left[i] * gl, left[i] * gr)),
            Self::Left(gl, gr) => {
                let right = input.channel(1);
                frames.for_each(|i| write(i, left[i] + right[i] * gl, right[i] * gr));
            }
            Self::Right(gl, gr) => {
                let right = input.channel(1);
                frames.for_each(|i| write(i, left[i] * gl, right[i] + left[i] * gr));
            }
        }
    }
}

/// A fixed pan covers the full block. Automation may change it every frame.
fn pan_ranges(n: usize, constant: bool, mut mix: impl FnMut(Range<usize>)) {
    if constant {
        mix(0..n);
    } else {
        for i in 0..n {
            mix(i..i + 1);
        }
    }
}

/// W3C `StereoPannerNode` DSP state.
#[derive(Clone, Debug)]
pub struct StereoPannerState {
    pub pan: AudioParamState,
}

impl StereoPannerState {
    pub fn new(max_events: usize) -> Self {
        Self {
            pan: AudioParamState::new(0.0, -1.0, 1.0, AutomationRate::ARate, false, max_events),
        }
    }

    pub fn process(
        &mut self,
        start_frame: u64,
        sample_rate: f32,
        input: &AudioBus,
        pan_mod: Option<&[f32]>,
        out: &mut AudioBus,
        retire_curve: &mut impl CurveSink,
    ) {
        let mut pan_buf = [0.0f32; RENDER_QUANTUM_FRAMES];
        let n = out.frames();
        let is_const = self
            .pan
            .compute_quantum(start_frame, sample_rate, pan_mod, &mut pan_buf[..n], retire_curve);
        out.set_active_channels(2);

        pan_ranges(n, is_const, |frames| {
            let value = pan_buf[frames.start].clamp(-1.0, 1.0) as f64;
            let pan = if input.channels() == 1 { Pan::mono((value + 1.0) * 0.5) } else { Pan::stereo(value) };
            pan.mix(input, frames, |i, l, r| {
                out.channel_mut(0)[i] = l;
                out.channel_mut(1)[i] = r;
            });
        });
    }
}

// Keep each listener parameter's index, timeline, quantum buffer and initial value together.
macro_rules! listener_parameters {
    ($($index:literal => $state:ident, $buffer:ident, $default:expr),+ $(,)?) => {
        pub(crate) const LISTENER_PARAM_COUNT: usize = [$($index),+].len();

        /// W3C `AudioListener` 9-parameter state evaluated once per render quantum.
        #[derive(Clone, Debug)]
        pub struct AudioListenerState {
            $(pub $state: AudioParamState,)+
            // Pre-evaluated per-quantum buffers.
            $(pub $buffer: [f32; RENDER_QUANTUM_FRAMES],)+
            pub q_constant: bool,
            /// Connected inputs of the nine params (positionX .. upZ), mixed to mono for this block.
            pub(crate) param_mod: Box<[[f32; RENDER_QUANTUM_FRAMES]; LISTENER_PARAM_COUNT]>,
            pub(crate) param_has_mod: [bool; LISTENER_PARAM_COUNT],
        }

        impl AudioListenerState {
            pub fn new(max_events: usize) -> Self {
                Self {
                    $($state: AudioParamState::full_range($default, max_events),)+
                    $($buffer: [$default; RENDER_QUANTUM_FRAMES],)+
                    q_constant: true,
                    param_mod: Box::new([[0.0; RENDER_QUANTUM_FRAMES]; LISTENER_PARAM_COUNT]),
                    param_has_mod: [false; LISTENER_PARAM_COUNT],
                }
            }

            pub fn param_mut(&mut self, index: u8) -> Option<&mut AudioParamState> {
                match index {
                    $($index => Some(&mut self.$state),)+
                    _ => None,
                }
            }

            pub fn evaluate_quantum(
                &mut self, start_frame: u64, sample_rate: f32, frames: usize,
                retire_curve: &mut impl CurveSink,
            ) {
                let n = frames.min(RENDER_QUANTUM_FRAMES);
                let mut constant = true;
                $(
                    let modulation = self.param_has_mod[$index].then(|| &self.param_mod[$index][..n]);
                    // Advance all timelines even after encountering a varying one.
                    constant &= self.$state.compute_quantum(
                        start_frame, sample_rate, modulation, &mut self.$buffer[..n], retire_curve,
                    );
                )+
                self.q_constant = constant;
            }
        }
    };
}

listener_parameters! {
    0 => position_x, q_pos_x, 0.0,
    1 => position_y, q_pos_y, 0.0,
    2 => position_z, q_pos_z, 0.0,
    3 => forward_x, q_fwd_x, 0.0,
    4 => forward_y, q_fwd_y, 0.0,
    5 => forward_z, q_fwd_z, -1.0,
    6 => up_x, q_up_x, 0.0,
    7 => up_y, q_up_y, 1.0,
    8 => up_z, q_up_z, 0.0,
}

impl AudioListenerState {
    #[inline]
    fn sample_vectors(&self, i: usize) -> ([f64; 3], [f64; 3], [f64; 3]) {
        (
            [self.q_pos_x[i] as f64, self.q_pos_y[i] as f64, self.q_pos_z[i] as f64],
            [self.q_fwd_x[i] as f64, self.q_fwd_y[i] as f64, self.q_fwd_z[i] as f64],
            [self.q_up_x[i] as f64, self.q_up_y[i] as f64, self.q_up_z[i] as f64],
        )
    }
}

/// W3C `PanningModelType`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum PanningModel {
    #[default]
    EqualPower,
    Hrtf,
}

impl PanningModel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::EqualPower => "equalpower",
            Self::Hrtf => "HRTF",
        }
    }
}

/// W3C `DistanceModelType`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum DistanceModel {
    Linear,
    #[default]
    Inverse,
    Exponential,
}

impl DistanceModel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Linear => "linear",
            Self::Inverse => "inverse",
            Self::Exponential => "exponential",
        }
    }
}

/// Non-`AudioParam` configuration parameters for `PannerNode`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PannerConfig {
    pub panning_model: PanningModel,
    pub distance_model: DistanceModel,
    pub ref_distance: f64,
    pub max_distance: f64,
    pub rolloff_factor: f64,
    pub cone_inner_angle: f64,
    pub cone_outer_angle: f64,
    pub cone_outer_gain: f64,
}

impl Default for PannerConfig {
    fn default() -> Self {
        Self {
            panning_model: PanningModel::EqualPower,
            distance_model: DistanceModel::Inverse,
            ref_distance: 1.0,
            max_distance: 10_000.0,
            rolloff_factor: 1.0,
            cone_inner_angle: 360.0,
            cone_outer_angle: 360.0,
            cone_outer_gain: 0.0,
        }
    }
}

impl PannerConfig {
    pub fn validate(&self) -> Result<(), AudioError> {
        Ok(self.check()?)
    }

    fn check(&self) -> Result<(), Refusal> {
        if !self.ref_distance.is_finite() || self.ref_distance < 0.0 {
            return Err(Refusal::Range("refDistance must be >= 0"));
        }
        if !self.max_distance.is_finite() || self.max_distance <= 0.0 {
            return Err(Refusal::Range("maxDistance must be > 0"));
        }
        if !self.rolloff_factor.is_finite() || self.rolloff_factor < 0.0 {
            return Err(Refusal::Range("rolloffFactor must be >= 0"));
        }
        if !self.cone_inner_angle.is_finite() || !self.cone_outer_angle.is_finite() {
            return Err(Refusal::Range("cone angles must be finite"));
        }
        if !self.cone_outer_gain.is_finite()
            || !(0.0..=1.0).contains(&self.cone_outer_gain)
        {
            return Err(Refusal::InvalidState("coneOuterGain must be in [0, 1]"));
        }
        Ok(())
    }
}

/// Largest spherical-head (Woodworth) interaural time difference.
const HRTF_MAX_ITD_SECS: f64 = 0.00066;
/// Brown–Duda structural pinna model (IEEE Trans. Speech Audio Process. 6(5), 1998, Table I):
/// echo `k` has reflection coefficient `PINNA_RHO[k]` and a delay of
/// `A[k] cos(az / 2) sin(D[k] (90° - el)) + B[k]` samples at 44.1 kHz, so the response
/// depends on elevation as well as azimuth. The coefficients sum to zero: unity gain at DC.
const PINNA_RHO: [f32; 5] = [0.5, -1.0, 0.5, -0.25, 0.25];
const PINNA_A: [f64; 5] = [1.0, 5.0, 5.0, 5.0, 5.0];
const PINNA_B: [f64; 5] = [2.0, 4.0, 7.0, 11.0, 13.0];
const PINNA_D: [f64; 5] = [1.0, 0.5, 0.5, 0.5, 0.5];
const PINNA_MAX_DELAY_SECS: f64 = 18.0 / 44_100.0;
/// Per-ear HRTF delay ring: a power of two holding the ITD plus the longest pinna echo (and the
/// fractional read's extra frame) at the highest context sample rate.
const HRTF_RING_LEN: usize = 1024;
const _: () = assert!(
    (HRTF_MAX_ITD_SECS + PINNA_MAX_DELAY_SECS) * MAX_SAMPLE_RATE as f64 + 2.0
        <= HRTF_RING_LEN as f64
);

/// W3C `PannerNode` DSP state with equal-power and spherical-head HRTF spatialization.
#[derive(Clone, Debug)]
pub struct PannerNodeState {
    pub config: PannerConfig,
    pub position_x: AudioParamState,
    pub position_y: AudioParamState,
    pub position_z: AudioParamState,
    pub orientation_x: AudioParamState,
    pub orientation_y: AudioParamState,
    pub orientation_z: AudioParamState,
    // HRTF delay lines (ITD and pinna echoes, allocated once) & contralateral head-shadow LP state.
    hrtf_delay_l: Box<[f32]>,
    hrtf_delay_r: Box<[f32]>,
    hrtf_write_pos: usize,
    hrtf_lp_l: f32,
    hrtf_lp_r: f32,
}

impl PannerNodeState {
    pub fn new(max_events: usize) -> Self {
        let p = |def| AudioParamState::full_range(def, max_events);
        Self {
            config: PannerConfig::default(),
            position_x: p(0.0),
            position_y: p(0.0),
            position_z: p(0.0),
            orientation_x: p(1.0),
            orientation_y: p(0.0),
            orientation_z: p(0.0),
            hrtf_delay_l: vec![0.0; HRTF_RING_LEN].into_boxed_slice(),
            hrtf_delay_r: vec![0.0; HRTF_RING_LEN].into_boxed_slice(),
            hrtf_write_pos: 0,
            hrtf_lp_l: 0.0,
            hrtf_lp_r: 0.0,
        }
    }

    pub fn set_config(&mut self, cfg: PannerConfig) -> Result<(), Refusal> {
        cfg.check()?;
        self.config = cfg;
        Ok(())
    }

    pub fn has_pending_tail(&self) -> bool {
        self.config.panning_model == PanningModel::Hrtf
            && (self.hrtf_lp_l != 0.0
                || self.hrtf_lp_r != 0.0
                || self.hrtf_delay_l.iter().any(|&v| v != 0.0)
                || self.hrtf_delay_r.iter().any(|&v| v != 0.0))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn process(
        &mut self,
        start_frame: u64,
        sample_rate: f32,
        listener: &AudioListenerState,
        input: &AudioBus,
        mods: [Option<&[f32]>; 6],
        out: &mut AudioBus,
        retire_curve: &mut impl CurveSink,
    ) {
        let n = out.frames();
        let timelines = [
            &mut self.position_x, &mut self.position_y, &mut self.position_z,
            &mut self.orientation_x, &mut self.orientation_y, &mut self.orientation_z,
        ];
        let mut pose = [[0.0; RENDER_QUANTUM_FRAMES]; 6];
        let mut all_const = listener.q_constant;
        for ((param, values), modulation) in timelines.into_iter().zip(&mut pose).zip(mods) {
            all_const &= param.compute_quantum(start_frame, sample_rate, modulation, &mut values[..n], retire_curve);
        }
        let [px, py, pz, ox, oy, oz] = &pose;
        out.set_active_channels(2);
        let is_mono = input.channels() == 1;
        let sr = sample_rate as f64;

        let mut render = |sp: &SpatialTerms, i: usize, mut l_sig: f32, mut r_sig: f32| {
            if self.config.panning_model == PanningModel::Hrtf {
                // Spherical-head Woodworth ITD (up to 0.66 ms), pinna echoes behind each ear's
                // direct path, then the contralateral head-shadow LP.
                let az = sp.folded_azimuth_rad;
                let itd_secs =
                    (0.00033 * (sp.azimuth_sine + az)).clamp(-HRTF_MAX_ITD_SECS, HRTF_MAX_ITD_SECS);
                let itd_samples = itd_secs.abs() * sr;
                let (delay_l, delay_r) = if itd_secs >= 0.0 {
                    (itd_samples, 0.0)
                } else {
                    (0.0, itd_samples)
                };

                let wp = self.hrtf_write_pos;
                self.hrtf_delay_l[wp] = l_sig;
                self.hrtf_delay_r[wp] = r_sig;
                l_sig = pinna_path(&self.hrtf_delay_l, wp, delay_l, &sp.pinna_delay_secs, sr);
                r_sig = pinna_path(&self.hrtf_delay_r, wp, delay_r, &sp.pinna_delay_secs, sr);
                self.hrtf_write_pos = (wp + 1) & (HRTF_RING_LEN - 1);

                let shadow = sp.azimuth_sine.abs() as f32;
                let coeff = 0.65 * shadow; // contralateral high-frequency attenuation
                if az > 0.0 {
                    // Source on right -> left ear shadowed
                    self.hrtf_lp_l = (1.0 - coeff) * l_sig + coeff * self.hrtf_lp_l;
                    l_sig = self.hrtf_lp_l;
                } else if az < 0.0 {
                    // Source on left -> right ear shadowed
                    self.hrtf_lp_r = (1.0 - coeff) * r_sig + coeff * self.hrtf_lp_r;
                    r_sig = self.hrtf_lp_r;
                }
            }

            out.channel_mut(0)[i] = l_sig * sp.gain;
            out.channel_mut(1)[i] = r_sig * sp.gain;
        };
        pan_ranges(n, all_const, |frames| {
            let i = frames.start;
            let (l_pos, l_fwd, l_up) = listener.sample_vectors(i);
            let sp = compute_spatial(
                &self.config,
                [px[i] as f64, py[i] as f64, pz[i] as f64],
                [ox[i] as f64, oy[i] as f64, oz[i] as f64],
                l_pos, l_fwd, l_up, is_mono,
            );
            sp.pan.mix(input, frames, |i, l, r| render(&sp, i, l, r));
        });
    }
}

struct SpatialTerms {
    folded_azimuth_rad: f64,
    /// HRTF only (zero for equal-power): pinna echo delays behind the direct path.
    pinna_delay_secs: [f64; 5],
    azimuth_sine: f64,
    pan: Pan,
    gain: f32,
}

fn compute_spatial(
    cfg: &PannerConfig,
    src_pos: [f64; 3],
    src_orient: [f64; 3],
    lst_pos: [f64; 3],
    lst_fwd: [f64; 3],
    lst_up: [f64; 3],
    mono: bool,
) -> SpatialTerms {
    let sl = [
        src_pos[0] - lst_pos[0],
        src_pos[1] - lst_pos[1],
        src_pos[2] - lst_pos[2],
    ];
    let dist = norm3(sl);

    // Distance attenuation (W3C §1.25.4).
    let distance_gain = match cfg.distance_model {
        DistanceModel::Linear => {
            let ref_d = cfg.ref_distance;
            let max_d = cfg.max_distance;
            let d = dist.clamp(ref_d.min(max_d), max_d);
            let denom = max_d - ref_d;
            if denom.abs() < 1e-12 {
                1.0
            } else {
                let roll = cfg.rolloff_factor.clamp(0.0, 1.0);
                (1.0 - roll * (d - ref_d) / denom).clamp(0.0, 1.0)
            }
        }
        DistanceModel::Inverse => {
            let ref_d = cfg.ref_distance;
            if ref_d <= 0.0 {
                0.0
            } else {
                let d = dist.max(ref_d);
                let denom = ref_d + cfg.rolloff_factor.max(0.0) * (d - ref_d);
                if denom <= 0.0 {
                    1.0
                } else {
                    ref_d / denom
                }
            }
        }
        DistanceModel::Exponential => {
            let ref_d = cfg.ref_distance;
            if ref_d <= 0.0 {
                0.0
            } else {
                let d = dist.max(ref_d);
                (d / ref_d).det_powf(-cfg.rolloff_factor.max(0.0))
            }
        }
    };

    // Azimuth and elevation in the listener's orthonormal basis (W3C §6.4.1).
    let (folded_azimuth_rad, elevation_rad) = if dist < 1e-12 {
        (0.0, 0.0)
    } else {
        let fwd = normalize3(lst_fwd, [0.0, 0.0, -1.0]);
        let right = normalize3(cross3(fwd, lst_up), [1.0, 0.0, 0.0]);
        let up = cross3(right, fwd);
        let x = dot3(sl, right);
        let z = dot3(sl, fwd);
        let mut az = x.det_atan2(z); // [-PI, PI], +PI/2 = right, -PI/2 = left
        if az > FRAC_PI_2 {
            az = std::f64::consts::PI - az;
        } else if az < -FRAC_PI_2 {
            az = -std::f64::consts::PI - az;
        }
        (az, (dot3(sl, up) / dist).clamp(-1.0, 1.0).det_asin())
    };
    let mut pinna_delay_secs = [0.0; 5];
    let mut azimuth_sine = 0.0;
    if cfg.panning_model == PanningModel::Hrtf {
        azimuth_sine = folded_azimuth_rad.det_sin();
        let tilt = FRAC_PI_2 - elevation_rad;
        let spread = (0.5 * folded_azimuth_rad).det_cos();
        for (k, d) in pinna_delay_secs.iter_mut().enumerate() {
            *d = (PINNA_A[k] * spread * (PINNA_D[k] * tilt).det_sin() + PINNA_B[k]) / 44_100.0;
        }
    }

    // Directional sound cone gain (W3C §1.25.5).
    let orient_len = norm3(src_orient);
    let cone_gain = if dist < 1e-12
        || orient_len < 1e-12
        || (cfg.cone_inner_angle >= 360.0 && cfg.cone_outer_angle >= 360.0)
    {
        1.0
    } else {
        let s_to_l = [-sl[0] / dist, -sl[1] / dist, -sl[2] / dist];
        let o_norm = [
            src_orient[0] / orient_len,
            src_orient[1] / orient_len,
            src_orient[2] / orient_len,
        ];
        let angle_deg = dot3(s_to_l, o_norm).clamp(-1.0, 1.0).det_acos().to_degrees();
        let half_inner = 0.5 * cfg.cone_inner_angle.abs();
        let half_outer = 0.5 * cfg.cone_outer_angle.abs();
        if angle_deg <= half_inner {
            1.0
        } else if angle_deg >= half_outer {
            cfg.cone_outer_gain
        } else {
            let x = (angle_deg - half_inner) / (half_outer - half_inner);
            1.0 + (cfg.cone_outer_gain - 1.0) * x
        }
    };

    let pan = if mono {
        Pan::mono((folded_azimuth_rad + FRAC_PI_2) / std::f64::consts::PI)
    } else {
        Pan::stereo((folded_azimuth_rad / FRAC_PI_2).clamp(-1.0, 1.0))
    };
    SpatialTerms {
        folded_azimuth_rad,
        pinna_delay_secs,
        azimuth_sine,
        pan,
        gain: (distance_gain * cone_gain) as f32,
    }
}

#[inline]
fn dot3(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

#[inline]
fn cross3(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

#[inline]
fn norm3(v: [f64; 3]) -> f64 {
    dot3(v, v).sqrt()
}

#[inline]
fn normalize3(v: [f64; 3], fallback: [f64; 3]) -> [f64; 3] {
    let n = norm3(v);
    if n < 1e-12 {
        fallback
    } else {
        [v[0] / n, v[1] / n, v[2] / n]
    }
}

/// One ear's direct path `delay` frames back plus its pinna echoes behind it.
#[inline]
fn pinna_path(ring: &[f32], wp: usize, delay: f64, pinna_secs: &[f64; 5], sr: f64) -> f32 {
    let mut y = read_frac_ring(ring, wp, delay);
    for (rho, secs) in PINNA_RHO.iter().zip(pinna_secs) {
        y += rho * read_frac_ring(ring, wp, delay + secs * sr);
    }
    y
}

#[inline]
fn read_frac_ring(ring: &[f32], wp: usize, delay: f64) -> f32 {
    let d0 = delay.floor() as usize;
    let frac = (delay - d0 as f64) as f32;
    let idx0 = wp.wrapping_sub(d0) & (HRTF_RING_LEN - 1);
    let idx1 = idx0.wrapping_sub(1) & (HRTF_RING_LEN - 1);
    ring[idx0] + (ring[idx1] - ring[idx0]) * frac
}
