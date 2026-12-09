//! Spatialization audio nodes:
//! - `StereoPannerNode` (`StereoPannerState`, W3C §1.29 equal-power stereo/mono panning)
//! - `AudioListener` (`AudioListenerState`, 9 a-rate position/forward/up params)
//! - `PannerNode` (`PannerNodeState`, Three.js `PositionalAudio`: equalpower + structural
//!   HRTF (spherical-head ITD and shadow, elevation-dependent pinna echoes), 3 distance models,
//!   directional sound cones)

use crate::buffer::AudioBus;
use crate::param::{AudioParamState, AutomationRate};
use crate::{AudioError, MAX_SAMPLE_RATE, RENDER_QUANTUM_FRAMES};
use std::f64::consts::FRAC_PI_2;
use std::sync::Arc;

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
        pan_mod: Option<&[f32; RENDER_QUANTUM_FRAMES]>,
        out: &mut AudioBus,
        retire_curve: &mut impl FnMut(Arc<[f32]>),
    ) {
        let mut pan_buf = [0.0f32; RENDER_QUANTUM_FRAMES];
        let is_const = self
            .pan
            .compute_quantum(start_frame, sample_rate, pan_mod, &mut pan_buf, retire_curve);
        out.set_active_channels(2);

        if input.channels() == 1 {
            let src = input.channel(0);
            if is_const {
                let x = (pan_buf[0].clamp(-1.0, 1.0) as f64 + 1.0) * 0.5;
                let gl = (x * FRAC_PI_2).cos() as f32;
                let gr = (x * FRAC_PI_2).sin() as f32;
                for i in 0..RENDER_QUANTUM_FRAMES {
                    out.channel_mut(0)[i] = src[i] * gl;
                    out.channel_mut(1)[i] = src[i] * gr;
                }
            } else {
                for i in 0..RENDER_QUANTUM_FRAMES {
                    let x = (pan_buf[i].clamp(-1.0, 1.0) as f64 + 1.0) * 0.5;
                    let gl = (x * FRAC_PI_2).cos() as f32;
                    let gr = (x * FRAC_PI_2).sin() as f32;
                    out.channel_mut(0)[i] = src[i] * gl;
                    out.channel_mut(1)[i] = src[i] * gr;
                }
            }
        } else {
            let src_l = input.channel(0);
            let src_r = input.channel(1);
            if is_const {
                let pan = pan_buf[0].clamp(-1.0, 1.0) as f64;
                if pan <= 0.0 {
                    let x = pan + 1.0;
                    let gl = (x * FRAC_PI_2).cos() as f32;
                    let gr = (x * FRAC_PI_2).sin() as f32;
                    for i in 0..RENDER_QUANTUM_FRAMES {
                        out.channel_mut(0)[i] = src_l[i] + src_r[i] * gl;
                        out.channel_mut(1)[i] = src_r[i] * gr;
                    }
                } else {
                    let x = pan;
                    let gl = (x * FRAC_PI_2).cos() as f32;
                    let gr = (x * FRAC_PI_2).sin() as f32;
                    for i in 0..RENDER_QUANTUM_FRAMES {
                        out.channel_mut(0)[i] = src_l[i] * gl;
                        out.channel_mut(1)[i] = src_r[i] + src_l[i] * gr;
                    }
                }
            } else {
                for i in 0..RENDER_QUANTUM_FRAMES {
                    let pan = pan_buf[i].clamp(-1.0, 1.0) as f64;
                    if pan <= 0.0 {
                        let x = pan + 1.0;
                        let gl = (x * FRAC_PI_2).cos() as f32;
                        let gr = (x * FRAC_PI_2).sin() as f32;
                        out.channel_mut(0)[i] = src_l[i] + src_r[i] * gl;
                        out.channel_mut(1)[i] = src_r[i] * gr;
                    } else {
                        let x = pan;
                        let gl = (x * FRAC_PI_2).cos() as f32;
                        let gr = (x * FRAC_PI_2).sin() as f32;
                        out.channel_mut(0)[i] = src_l[i] * gl;
                        out.channel_mut(1)[i] = src_r[i] + src_l[i] * gr;
                    }
                }
            }
        }
    }
}

/// W3C `AudioListener` 9-parameter state evaluated once per render quantum.
#[derive(Clone, Debug)]
pub struct AudioListenerState {
    pub position_x: AudioParamState,
    pub position_y: AudioParamState,
    pub position_z: AudioParamState,
    pub forward_x: AudioParamState,
    pub forward_y: AudioParamState,
    pub forward_z: AudioParamState,
    pub up_x: AudioParamState,
    pub up_y: AudioParamState,
    pub up_z: AudioParamState,
    // Pre-evaluated per-quantum buffers:
    pub q_pos_x: [f32; RENDER_QUANTUM_FRAMES],
    pub q_pos_y: [f32; RENDER_QUANTUM_FRAMES],
    pub q_pos_z: [f32; RENDER_QUANTUM_FRAMES],
    pub q_fwd_x: [f32; RENDER_QUANTUM_FRAMES],
    pub q_fwd_y: [f32; RENDER_QUANTUM_FRAMES],
    pub q_fwd_z: [f32; RENDER_QUANTUM_FRAMES],
    pub q_up_x: [f32; RENDER_QUANTUM_FRAMES],
    pub q_up_y: [f32; RENDER_QUANTUM_FRAMES],
    pub q_up_z: [f32; RENDER_QUANTUM_FRAMES],
    pub q_constant: bool,
}

impl AudioListenerState {
    pub fn new(max_events: usize) -> Self {
        let p = |def: f32| {
            AudioParamState::new(def, -f32::MAX, f32::MAX, AutomationRate::ARate, false, max_events)
        };
        Self {
            position_x: p(0.0),
            position_y: p(0.0),
            position_z: p(0.0),
            forward_x: p(0.0),
            forward_y: p(0.0),
            forward_z: p(-1.0),
            up_x: p(0.0),
            up_y: p(1.0),
            up_z: p(0.0),
            q_pos_x: [0.0; RENDER_QUANTUM_FRAMES],
            q_pos_y: [0.0; RENDER_QUANTUM_FRAMES],
            q_pos_z: [0.0; RENDER_QUANTUM_FRAMES],
            q_fwd_x: [0.0; RENDER_QUANTUM_FRAMES],
            q_fwd_y: [0.0; RENDER_QUANTUM_FRAMES],
            q_fwd_z: [-1.0; RENDER_QUANTUM_FRAMES],
            q_up_x: [0.0; RENDER_QUANTUM_FRAMES],
            q_up_y: [1.0; RENDER_QUANTUM_FRAMES],
            q_up_z: [0.0; RENDER_QUANTUM_FRAMES],
            q_constant: true,
        }
    }

    pub fn param_mut(&mut self, index: u8) -> Option<&mut AudioParamState> {
        match index {
            0 => Some(&mut self.position_x),
            1 => Some(&mut self.position_y),
            2 => Some(&mut self.position_z),
            3 => Some(&mut self.forward_x),
            4 => Some(&mut self.forward_y),
            5 => Some(&mut self.forward_z),
            6 => Some(&mut self.up_x),
            7 => Some(&mut self.up_y),
            8 => Some(&mut self.up_z),
            _ => None,
        }
    }

    pub fn evaluate_quantum(
        &mut self,
        start_frame: u64,
        sample_rate: f32,
        retire_curve: &mut impl FnMut(Arc<[f32]>),
    ) {
        let c0 = self.position_x.compute_quantum(start_frame, sample_rate, None, &mut self.q_pos_x, retire_curve);
        let c1 = self.position_y.compute_quantum(start_frame, sample_rate, None, &mut self.q_pos_y, retire_curve);
        let c2 = self.position_z.compute_quantum(start_frame, sample_rate, None, &mut self.q_pos_z, retire_curve);
        let c3 = self.forward_x.compute_quantum(start_frame, sample_rate, None, &mut self.q_fwd_x, retire_curve);
        let c4 = self.forward_y.compute_quantum(start_frame, sample_rate, None, &mut self.q_fwd_y, retire_curve);
        let c5 = self.forward_z.compute_quantum(start_frame, sample_rate, None, &mut self.q_fwd_z, retire_curve);
        let c6 = self.up_x.compute_quantum(start_frame, sample_rate, None, &mut self.q_up_x, retire_curve);
        let c7 = self.up_y.compute_quantum(start_frame, sample_rate, None, &mut self.q_up_y, retire_curve);
        let c8 = self.up_z.compute_quantum(start_frame, sample_rate, None, &mut self.q_up_z, retire_curve);
        self.q_constant = c0 && c1 && c2 && c3 && c4 && c5 && c6 && c7 && c8;
    }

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
        if !self.ref_distance.is_finite() || self.ref_distance < 0.0 {
            return Err(AudioError::Range("refDistance must be >= 0".into()));
        }
        if !self.max_distance.is_finite() || self.max_distance <= 0.0 {
            return Err(AudioError::Range("maxDistance must be > 0".into()));
        }
        if !self.rolloff_factor.is_finite() || self.rolloff_factor < 0.0 {
            return Err(AudioError::Range("rolloffFactor must be >= 0".into()));
        }
        if !self.cone_inner_angle.is_finite() || !self.cone_outer_angle.is_finite() {
            return Err(AudioError::Range("cone angles must be finite".into()));
        }
        if !self.cone_outer_gain.is_finite()
            || !(0.0..=1.0).contains(&self.cone_outer_gain)
        {
            return Err(AudioError::InvalidState(
                "coneOuterGain must be in [0, 1]".into(),
            ));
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
        let p = |def: f32| {
            AudioParamState::new(def, -f32::MAX, f32::MAX, AutomationRate::ARate, false, max_events)
        };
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

    pub fn set_config(&mut self, cfg: PannerConfig) -> Result<(), AudioError> {
        cfg.validate()?;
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
        mods: [Option<&[f32; RENDER_QUANTUM_FRAMES]>; 6],
        out: &mut AudioBus,
        retire_curve: &mut impl FnMut(Arc<[f32]>),
    ) {
        let mut px = [0.0f32; RENDER_QUANTUM_FRAMES];
        let mut py = [0.0f32; RENDER_QUANTUM_FRAMES];
        let mut pz = [0.0f32; RENDER_QUANTUM_FRAMES];
        let mut ox = [1.0f32; RENDER_QUANTUM_FRAMES];
        let mut oy = [0.0f32; RENDER_QUANTUM_FRAMES];
        let mut oz = [0.0f32; RENDER_QUANTUM_FRAMES];
        let c0 = self.position_x.compute_quantum(start_frame, sample_rate, mods[0], &mut px, retire_curve);
        let c1 = self.position_y.compute_quantum(start_frame, sample_rate, mods[1], &mut py, retire_curve);
        let c2 = self.position_z.compute_quantum(start_frame, sample_rate, mods[2], &mut pz, retire_curve);
        let c3 = self.orientation_x.compute_quantum(start_frame, sample_rate, mods[3], &mut ox, retire_curve);
        let c4 = self.orientation_y.compute_quantum(start_frame, sample_rate, mods[4], &mut oy, retire_curve);
        let c5 = self.orientation_z.compute_quantum(start_frame, sample_rate, mods[5], &mut oz, retire_curve);

        let all_const = c0 && c1 && c2 && c3 && c4 && c5 && listener.q_constant;
        out.set_active_channels(2);
        let is_mono = input.channels() == 1;
        let sr = sample_rate as f64;

        let mut cached = if all_const {
            let (l_pos, l_fwd, l_up) = listener.sample_vectors(0);
            Some(compute_spatial(
                &self.config,
                [px[0] as f64, py[0] as f64, pz[0] as f64],
                [ox[0] as f64, oy[0] as f64, oz[0] as f64],
                l_pos,
                l_fwd,
                l_up,
            ))
        } else {
            None
        };

        for i in 0..RENDER_QUANTUM_FRAMES {
            let sp = match cached {
                Some(s) => s,
                None => {
                    let (l_pos, l_fwd, l_up) = listener.sample_vectors(i);
                    let s = compute_spatial(
                        &self.config,
                        [px[i] as f64, py[i] as f64, pz[i] as f64],
                        [ox[i] as f64, oy[i] as f64, oz[i] as f64],
                        l_pos,
                        l_fwd,
                        l_up,
                    );
                    if all_const {
                        cached = Some(s);
                    }
                    s
                }
            };

            let total_gain = (sp.distance_gain * sp.cone_gain) as f32;
            let (mut l_sig, mut r_sig) = if is_mono {
                let s = input.channel(0)[i];
                let x = (sp.folded_azimuth_rad + FRAC_PI_2) / std::f64::consts::PI;
                let gl = (x * FRAC_PI_2).cos() as f32;
                let gr = (x * FRAC_PI_2).sin() as f32;
                (s * gl, s * gr)
            } else {
                let sl = input.channel(0)[i];
                let sr_in = input.channel(1)[i];
                let pan = (sp.folded_azimuth_rad / FRAC_PI_2).clamp(-1.0, 1.0);
                if pan <= 0.0 {
                    let x = pan + 1.0;
                    let gl = (x * FRAC_PI_2).cos() as f32;
                    let gr = (x * FRAC_PI_2).sin() as f32;
                    (sl + sr_in * gl, sr_in * gr)
                } else {
                    let x = pan;
                    let gl = (x * FRAC_PI_2).cos() as f32;
                    let gr = (x * FRAC_PI_2).sin() as f32;
                    (sl * gl, sr_in + sl * gr)
                }
            };

            if self.config.panning_model == PanningModel::Hrtf {
                // Spherical-head Woodworth ITD (up to 0.66 ms), pinna echoes behind each ear's
                // direct path, then the contralateral head-shadow LP.
                let az = sp.folded_azimuth_rad;
                let itd_secs =
                    (0.00033 * (az.sin() + az)).clamp(-HRTF_MAX_ITD_SECS, HRTF_MAX_ITD_SECS);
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

                let shadow = az.sin().abs() as f32;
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

            out.channel_mut(0)[i] = l_sig * total_gain;
            out.channel_mut(1)[i] = r_sig * total_gain;
        }
    }
}

#[derive(Clone, Copy)]
struct SpatialTerms {
    folded_azimuth_rad: f64,
    /// HRTF only (zero for equal-power): pinna echo delays behind the direct path.
    pinna_delay_secs: [f64; 5],
    distance_gain: f64,
    cone_gain: f64,
}

fn compute_spatial(
    cfg: &PannerConfig,
    src_pos: [f64; 3],
    src_orient: [f64; 3],
    lst_pos: [f64; 3],
    lst_fwd: [f64; 3],
    lst_up: [f64; 3],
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
                (d / ref_d).powf(-cfg.rolloff_factor.max(0.0))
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
        let mut az = x.atan2(z); // [-PI, PI], +PI/2 = right, -PI/2 = left
        if az > FRAC_PI_2 {
            az = std::f64::consts::PI - az;
        } else if az < -FRAC_PI_2 {
            az = -std::f64::consts::PI - az;
        }
        (az, (dot3(sl, up) / dist).clamp(-1.0, 1.0).asin())
    };
    let mut pinna_delay_secs = [0.0; 5];
    if cfg.panning_model == PanningModel::Hrtf {
        let tilt = FRAC_PI_2 - elevation_rad;
        let spread = (0.5 * folded_azimuth_rad).cos();
        for (k, d) in pinna_delay_secs.iter_mut().enumerate() {
            *d = (PINNA_A[k] * spread * (PINNA_D[k] * tilt).sin() + PINNA_B[k]) / 44_100.0;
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
        let angle_deg = dot3(s_to_l, o_norm).clamp(-1.0, 1.0).acos().to_degrees();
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

    SpatialTerms {
        folded_azimuth_rad,
        pinna_delay_secs,
        distance_gain,
        cone_gain,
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
