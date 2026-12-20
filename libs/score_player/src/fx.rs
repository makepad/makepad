//! FX and buses: each reads the sum of its inputs and writes one stereo
//! chunk. Each kind names its parameters in [`FxKind::params`].

use makepad_audio_synth::delay::DelayLine;
use makepad_audio_synth::dsp::{asym_clip, soft_clip, DcBlock, Filter, FilterMode, OnePole, TAU};
use makepad_audio_synth::dynamics::Limiter;
use makepad_audio_synth::reverb::{Reverb, RoomParams};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FxKind {
    Lowpass,
    Highpass,
    Bandpass,
    Delay,
    Reverb,
    Drive,
    Crush,
    Chorus,
    Comp,
    Duck,
    Bus,
    Limiter,
    /// Four bands, each off / peak / low shelf / high shelf / high pass /
    /// low pass, with its frequency, gain and Q.
    Eq,
    /// Stereo width and mid/side levels, with the lows made mono below a
    /// crossover.
    Width,
    /// A DJ deck's three-band isolator: low, mid and high split at two
    /// Linkwitz-Riley crossovers, each band's gain 0 (gone) to 2, a kill and
    /// a solo per band.
    Isolator,
    /// A DJ deck's one-knob filter: the middle passes everything, left
    /// sweeps a low pass down, right a high pass up.
    DjFilter,
}

/// The most parameters an FX has (an Eq's four bands of four).
pub const MAX_FX_PARAMS: usize = 16;

/// An Eq band's shapes, by the number its `bN_type` holds.
pub const EQ_TYPES: [&str; 6] = ["off", "peak", "lowshelf", "highshelf", "highpass", "lowpass"];

/// Frames of input a Reverb with a lowered `dry` keeps at a time.
const DRY_BLOCK: usize = 64;

/// Longest echo a Delay holds, in seconds.
pub const MAX_DELAY_SECS: f32 = 4.0;

impl FxKind {
    /// Frames this effect adds to the timing of its input.
    pub fn latency(self) -> u32 {
        match self {
            Self::Drive => (DRIVE_TAPS - 1) as u32,
            Self::Limiter => makepad_audio_synth::dynamics::LOOKAHEAD as u32,
            _ => 0,
        }
    }

    /// Parameter names by index, with defaults and ranges.
    pub fn params(self) -> &'static [(&'static str, f32, f32, f32)] {
        match self {
            FxKind::Lowpass | FxKind::Highpass | FxKind::Bandpass => &[("cutoff", 1200.0, 20.0, 20000.0), ("res", 0.7, 0.3, 12.0), ("mix", 1.0, 0.0, 1.0)],
            FxKind::Delay => &[("time", 0.75, 0.0625, 8.0), ("feedback", 0.4, 0.0, 0.95), ("mix", 0.3, 0.0, 1.0), ("spread", 0.5, 0.0, 1.0),
                ("tone", 6000.0, 500.0, 20000.0), ("lo_cut", 160.0, 20.0, 2000.0), ("mod_depth", 0.0, 0.0, 3.0), ("dry", 1.0, 0.0, 1.0)],
            FxKind::Reverb => &[("room", 0.6, 0.0, 1.0), ("mix", 0.3, 0.0, 1.0), ("damp", 6000.0, 500.0, 16000.0),
                ("lo_cut", 180.0, 20.0, 2000.0), ("predelay", 20.0, 0.0, 80.0), ("dry", 1.0, 0.0, 1.0)],
            FxKind::Drive => &[("amount", 0.5, 0.0, 1.0), ("mix", 1.0, 0.0, 1.0), ("tone", 8000.0, 500.0, 18000.0),
                ("warmth", 0.0, 0.0, 1.0)],
            FxKind::Crush => &[("bits", 8.0, 2.0, 16.0), ("down", 4.0, 1.0, 32.0), ("mix", 1.0, 0.0, 1.0)],
            FxKind::Chorus => &[("rate", 0.6, 0.05, 8.0), ("depth", 4.0, 0.5, 15.0), ("mix", 0.4, 0.0, 1.0),
                ("width", 1.0, 0.0, 1.0)],
            FxKind::Comp => &[
                ("threshold", -18.0, -60.0, 0.0), ("ratio", 4.0, 1.0, 20.0), ("makeup", 0.0, 0.0, 24.0),
                ("attack", 5.0, 0.1, 200.0), ("release", 120.0, 10.0, 2000.0), ("knee", 6.0, 0.0, 24.0),
            ],
            FxKind::Eq => &[
                ("b1_type", 2.0, 0.0, 5.0), ("b1_freq", 100.0, 20.0, 20000.0), ("b1_gain", 0.0, -24.0, 24.0), ("b1_q", 0.7, 0.1, 18.0),
                ("b2_type", 1.0, 0.0, 5.0), ("b2_freq", 500.0, 20.0, 20000.0), ("b2_gain", 0.0, -24.0, 24.0), ("b2_q", 1.0, 0.1, 18.0),
                ("b3_type", 1.0, 0.0, 5.0), ("b3_freq", 2500.0, 20.0, 20000.0), ("b3_gain", 0.0, -24.0, 24.0), ("b3_q", 1.0, 0.1, 18.0),
                ("b4_type", 3.0, 0.0, 5.0), ("b4_freq", 8000.0, 20.0, 20000.0), ("b4_gain", 0.0, -24.0, 24.0), ("b4_q", 0.7, 0.1, 18.0),
            ],
            FxKind::Width => &[("width", 1.0, 0.0, 2.0), ("mid", 0.0, -24.0, 12.0), ("side", 0.0, -24.0, 12.0), ("bass_mono", 0.0, 0.0, 500.0)],
            FxKind::Duck => &[("depth", 8.0, 0.0, 36.0), ("release", 0.2, 0.02, 2.0),
                ("attack", 1.5, 0.1, 50.0)],
            FxKind::Bus => &[("gain", 1.0, 0.0, 2.0), ("pan", 0.0, -1.0, 1.0)],
            FxKind::Limiter => &[("ceiling", -0.8, -24.0, 0.0), ("gain", 1.0, 0.0, 4.0)],
            FxKind::Isolator => &[
                ("low", 1.0, 0.0, 2.0), ("mid", 1.0, 0.0, 2.0), ("high", 1.0, 0.0, 2.0),
                ("kill_low", 0.0, 0.0, 1.0), ("kill_mid", 0.0, 0.0, 1.0), ("kill_high", 0.0, 0.0, 1.0),
                ("solo_low", 0.0, 0.0, 1.0), ("solo_mid", 0.0, 0.0, 1.0), ("solo_high", 0.0, 0.0, 1.0),
                ("low_hz", 250.0, 40.0, 1000.0), ("high_hz", 2500.0, 1000.0, 12000.0),
            ],
            FxKind::DjFilter => &[("position", 0.5, 0.0, 1.0), ("res", 0.9, 0.5, 4.0)],
        }
    }

    pub fn parse(name: &str) -> Option<FxKind> {
        Some(match name {
            "Lowpass" | "Filter" => FxKind::Lowpass,
            "Highpass" => FxKind::Highpass,
            "Bandpass" => FxKind::Bandpass,
            "Delay" | "Echo" => FxKind::Delay,
            "Reverb" => FxKind::Reverb,
            "Drive" | "Distortion" => FxKind::Drive,
            "Crush" => FxKind::Crush,
            "Chorus" => FxKind::Chorus,
            "Comp" | "Compressor" => FxKind::Comp,
            "Duck" | "Sidechain" => FxKind::Duck,
            "Bus" => FxKind::Bus,
            "Limiter" => FxKind::Limiter,
            "Eq" | "EQ" => FxKind::Eq,
            "Width" | "MidSide" => FxKind::Width,
            "Isolator" => FxKind::Isolator,
            "DjFilter" => FxKind::DjFilter,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            FxKind::Lowpass => "Lowpass",
            FxKind::Highpass => "Highpass",
            FxKind::Bandpass => "Bandpass",
            FxKind::Delay => "Delay",
            FxKind::Reverb => "Reverb",
            FxKind::Drive => "Drive",
            FxKind::Crush => "Crush",
            FxKind::Chorus => "Chorus",
            FxKind::Comp => "Comp",
            FxKind::Duck => "Duck",
            FxKind::Bus => "Bus",
            FxKind::Limiter => "Limiter",
            FxKind::Eq => "Eq",
            FxKind::Width => "Width",
            FxKind::Isolator => "Isolator",
            FxKind::DjFilter => "DjFilter",
        }
    }

    /// A parameter that is a switch (0 or 1): an isolator band's kill and
    /// solo. A control binds it as a toggle.
    pub fn is_toggle(self, name: &str) -> bool {
        self == FxKind::Isolator && (name.starts_with("kill_") || name.starts_with("solo_"))
    }

    pub fn param_index(self, name: &str) -> Option<usize> {
        self.params().iter().position(|(param, ..)| *param == name)
    }

    /// Defaults, clamped values in place.
    pub fn defaults(self) -> [f32; MAX_FX_PARAMS] {
        let mut out = [0.0; MAX_FX_PARAMS];
        for (i, (_, default, ..)) in self.params().iter().enumerate() {
            out[i] = *default;
        }
        out
    }

    pub fn clamp(self, index: usize, value: f32) -> f32 {
        match self.params().get(index) {
            Some((_, default, lo, hi)) => if value.is_finite() { value.clamp(*lo, *hi) } else { *default },
            None => 0.0,
        }
    }
}

/// The native delay follows the whole-frame tempo cuts, including when
/// parameter automation divides the same pass into smaller calls.
#[derive(Default)]
pub struct DelayTempo {
    cuts: [(usize, f32); crate::loop_engine::MAX_TEMPO_SPLITS + 1],
    count: usize,
    next: usize,
    frame: usize,
    seconds: f32,
}

impl DelayTempo {
    pub fn begin(&mut self, tempo: &crate::Tempo, time: &crate::shader::SongTime, rate: f32) {
        self.frame = 0;
        self.next = 0;
        self.count = 0;
        if tempo.nsplits == 0 && time.count <= 1 { return; }
        if time.count != 0 {
            for &(_, frame, _, bpm) in &time.anchors[..time.count as usize] {
                self.cuts[self.count] = (frame.max(0) as usize, 60.0 / bpm);
                self.count += 1;
            }
        } else {
            // An external clock may supply just its beat map.
            self.cuts[0] = (0, (1.0 / (tempo.per_frame * rate as f64)) as f32);
            self.count = 1;
            for &(_, frame, speed) in &tempo.splits[..tempo.nsplits as usize] {
                self.cuts[self.count] = (frame.ceil() as usize, (1.0 / (speed * rate as f64)) as f32);
                self.count += 1;
            }
        }
    }

    fn segment(&mut self, frames: usize, fallback: f32) -> (usize, f32) {
        if self.count == 0 { return (frames, fallback); }
        while self.next < self.count && self.cuts[self.next].0 <= self.frame {
            self.seconds = self.cuts[self.next].1;
            self.next += 1;
        }
        let n = if self.next == self.count { frames } else { frames.min(self.cuts[self.next].0 - self.frame) };
        self.frame += n;
        (n, self.seconds)
    }
}

const DRIVE_TAPS: usize = 16;

fn drive_phases() -> [[f32; DRIVE_TAPS]; 4] {
    std::array::from_fn(|p| {
        let taps = makepad_audio_synth::dsp::sinc_phase::<DRIVE_TAPS>(p as f32 * 0.25);
        let sum = taps.iter().sum::<f32>();
        taps.map(|t| t / sum)
    })
}

#[derive(Clone, Copy, Default)]
pub struct DriveChannel {
    input: [f32; DRIVE_TAPS],
    output: [f32; DRIVE_TAPS],
    dc: DcBlock,
    tone: OnePole,
}

impl DriveChannel {
    #[inline]
    fn drive(&mut self, x: f32, phases: &[[f32; DRIVE_TAPS]; 4], gain: f32, bias: f32) -> (f32, f32) {
        self.input.copy_within(..DRIVE_TAPS - 1, 1);
        self.input[0] = x;
        self.output.copy_within(1.., 0);
        self.output[DRIVE_TAPS - 1] = 0.0;
        for taps in phases {
            let up = self.input.iter().zip(taps).map(|(x, t)| x * t).sum::<f32>();
            let shaped = asym_clip(up * gain, bias) * 0.25;
            // Transpose the interpolator to low-pass and decimate. Each
            // phase contributes at the same net delay of TAPS - 1 frames.
            for (out, t) in self.output.iter_mut().rev().zip(taps) {
                *out += shaped * t;
            }
        }
        (self.input[DRIVE_TAPS - 1], self.output[0])
    }
}

pub enum FxState {
    Filter { l: Filter, r: Filter, cutoff: f32, res: f32 },
    Delay {
        l: DelayLine, r: DelayLine, time: f32, tempo: DelayTempo,
        tone: [OnePole; 2], lo_cut: [OnePole; 2], phase: f32,
    },
    Reverb { room: Box<Reverb>, fresh: bool },
    Drive { channels: [DriveChannel; 2], phases: [[f32; DRIVE_TAPS]; 4] },
    Crush { hold_l: f32, hold_r: f32, count: f32 },
    Chorus { l: DelayLine, r: DelayLine, phase: f32 },
    /// The detector's level (dB) and the gain reduction it applies now.
    Comp { env_db: f32, reduction_db: f32 },
    Eq { bands: [Biquad; 4], set: [[f32; 4]; 4] },
    Width { side_hp: Biquad, crossover: f32 },
    Duck { peak: f32, level: f32 },
    Bus { gain: f32 },
    Limiter { limiter: Limiter, ceiling: f32 },
    /// Low split (two low passes, two high passes) at `low_hz`, the upper
    /// part split again at `high_hz`, and each band's gain as it ramps.
    Isolator { split: [[Biquad; 2]; 4], corners: [f32; 2], gains: [f32; 3] },
    /// The two sides' filters, what they were designed for, and the wet
    /// amount as it ramps (0 in the middle).
    DjFilter { lp: Biquad, hp: Biquad, set: [f32; 2], wet: f32, high: bool },
}

/// The DJ filter's dead middle: within this of 0.5 it passes everything.
pub const DJ_FILTER_DEADZONE: f32 = 0.02;
/// Where the low pass sweeps (fully left: its lowest) and the high pass.
pub const DJ_LP_HZ: (f32, f32) = (20000.0, 150.0);
pub const DJ_HP_HZ: (f32, f32) = (20.0, 6000.0);

/// Which side a DJ filter knob is on and its corner: `None` in the middle,
/// `Some((false, hz))` a low pass, `Some((true, hz))` a high pass, each
/// swept on a log scale from the middle to its end.
pub fn dj_filter_corner(position: f32) -> Option<(bool, f32)> {
    let centre = 0.5;
    if !position.is_finite() || (position - centre).abs() <= DJ_FILTER_DEADZONE {
        return None;
    }
    let sweep = |(from, to): (f32, f32), t: f32| from * (to / from).powf(t.clamp(0.0, 1.0));
    let t = ((position - centre).abs() - DJ_FILTER_DEADZONE) / (centre - DJ_FILTER_DEADZONE);
    if position < centre {
        Some((false, sweep(DJ_LP_HZ, t)))
    } else {
        Some((true, sweep(DJ_HP_HZ, t)))
    }
}

/// An isolator band's gain: 0 when killed or when another band is soloed.
pub fn isolator_gains(p: &[f32; MAX_FX_PARAMS]) -> [f32; 3] {
    let solo = [p[6], p[7], p[8]].map(|v| v > 0.5);
    let any_solo = solo.iter().any(|on| *on);
    std::array::from_fn(|band| {
        let killed = p[3 + band] > 0.5 || (any_solo && !solo[band]);
        if killed { 0.0 } else { p[band].max(0.0) }
    })
}

fn room_of(room: f32, damp: f32, predelay_ms: f32) -> RoomParams {
    RoomParams { decay_s: 0.3 + room * room * 8.0, damp_hz: damp, predelay_ms, er_level: 0.35, er_spacing_ms: 4.0 + room * 10.0, wet: 1.0 }
}

impl FxState {
    pub fn new(kind: FxKind, rate: f32) -> FxState {
        let max = (MAX_DELAY_SECS * rate) as usize + 8;
        match kind {
            FxKind::Lowpass | FxKind::Highpass | FxKind::Bandpass => {
                let mode = match kind { FxKind::Highpass => FilterMode::Highpass, FxKind::Bandpass => FilterMode::Bandpass, _ => FilterMode::Lowpass };
                FxState::Filter { l: Filter::new(mode), r: Filter::new(mode), cutoff: f32::NAN, res: f32::NAN }
            }
            FxKind::Delay => FxState::Delay {
                l: DelayLine::new(max), r: DelayLine::new(max), time: f32::NAN, tempo: DelayTempo::default(),
                tone: [OnePole::default(); 2], lo_cut: [OnePole::default(); 2], phase: 0.0,
            },
            FxKind::Reverb => FxState::Reverb { room: Box::new(Reverb::new(rate)), fresh: true },
            FxKind::Drive => FxState::Drive { channels: [DriveChannel::default(); 2], phases: drive_phases() },
            FxKind::Crush => FxState::Crush { hold_l: 0.0, hold_r: 0.0, count: 0.0 },
            FxKind::Chorus => FxState::Chorus { l: DelayLine::new((0.05 * rate) as usize + 8), r: DelayLine::new((0.05 * rate) as usize + 8), phase: 0.0 },
            FxKind::Comp => FxState::Comp { env_db: -120.0, reduction_db: 0.0 },
            FxKind::Eq => FxState::Eq { bands: [Biquad::default(); 4], set: [[f32::NAN; 4]; 4] },
            FxKind::Width => FxState::Width { side_hp: Biquad::default(), crossover: f32::NAN },
            FxKind::Duck => FxState::Duck { peak: 0.0, level: 0.0 },
            // NaN: the first block takes the configured gain as it is.
            FxKind::Bus => FxState::Bus { gain: f32::NAN },
            FxKind::Limiter => FxState::Limiter { limiter: Limiter::new(rate, -0.8), ceiling: -0.8 },
            FxKind::Isolator => FxState::Isolator { split: [[Biquad::default(); 2]; 4], corners: [f32::NAN; 2], gains: [1.0; 3] },
            FxKind::DjFilter => FxState::DjFilter { lp: Biquad::default(), hp: Biquad::default(), set: [f32::NAN; 2], wet: 0.0, high: false },
        }
    }

    /// Gain reduction now, dB (≤ 0): a Comp's, else 0.
    pub fn reduction_db(&self) -> f32 {
        match self {
            FxState::Comp { reduction_db, .. } => *reduction_db,
            _ => 0.0,
        }
    }

    /// Process in place. Comp and Duck listen to the stereo key. Without a
    /// key, Comp listens to its input and Duck takes the scalar side level.
    #[allow(clippy::too_many_arguments)]
    pub fn process(&mut self, kind: FxKind, p: &[f32; MAX_FX_PARAMS], l: &mut [f32], r: &mut [f32], rate: f32, seconds_per_beat: f32, side: f32, key: Option<(&[f32], &[f32])>) {
        let n = l.len().min(r.len());
        match self {
            FxState::Filter { l: fl, r: fr, cutoff, res } => {
                if *cutoff != p[0] || *res != p[1] {
                    *cutoff = p[0];
                    *res = p[1];
                    fl.set(p[0], p[1], rate);
                    fr.set(p[0], p[1], rate);
                }
                let mix = p[2];
                for i in 0..n {
                    l[i] += (fl.process(l[i]) - l[i]) * mix;
                    r[i] += (fr.process(r[i]) - r[i]) * mix;
                }
            }
            FxState::Delay { l: dl, r: dr, time, tempo, tone, lo_cut, phase } => {
                tone[0].set(p[4], rate);
                tone[1].set(p[4], rate);
                lo_cut[0].set(p[5], rate);
                lo_cut[1].set(p[5], rate);
                let depth = p[6] * 0.001 * rate;
                let mut at = 0;
                while at < n {
                    let (frames, seconds_per_beat) = tempo.segment(n - at, seconds_per_beat);
                    let target = (p[0] * seconds_per_beat * rate).clamp(2.0, (MAX_DELAY_SECS * rate) - 2.0);
                    if !time.is_finite() {
                        *time = target;
                    }
                    let (feedback, mix, spread, dry) = (p[1], p[2], p[3], p[7]);
                    for i in at..at + frames {
                        *time += (target - *time) * 0.001;
                        // Common tape speed variation keeps the stereo pair in tune.
                        *phase += 0.37 / rate;
                        if *phase >= 1.0 { *phase -= 1.0; }
                        let delay = if depth > 0.0 { *time + depth * (*phase * TAU).sin() } else { *time };
                        let a = dl.read(delay);
                        let b = dr.read(delay);
                        let (x, y) = (l[i], r[i]);
                        // Filter only the repeats. Spread 1 crosses the entire return.
                        let fa = tone[0].lp(lo_cut[0].hp(a));
                        let fb = tone[1].lp(lo_cut[1].hp(b));
                        let into_l = x + (fa * (1.0 - spread) + fb * spread) * feedback;
                        let into_r = y + (fb * (1.0 - spread) + fa * spread) * feedback;
                        dl.push(soft_clip(into_l));
                        dr.push(soft_clip(into_r));
                        l[i] = x * dry + a * mix;
                        r[i] = y * dry + b * mix;
                    }
                    at += frames;
                }
            }
            FxState::Reverb { room, fresh } => {
                let want = room_of(p[0], p[2], p[4]);
                if *fresh {
                    room.snap_room(want);
                    *fresh = false;
                } else if room.room() != want {
                    room.set_room(want);
                }
                let cut = 1.0 - p[5];
                if cut <= 0.0 {
                    room.process_stereo(l, r, p[1], p[3]);
                } else {
                    // The room adds its return to its input: take that much
                    // of the input back out.
                    for (l, r) in l[..n].chunks_mut(DRY_BLOCK).zip(r[..n].chunks_mut(DRY_BLOCK)) {
                        let (mut dry_l, mut dry_r) = ([0.0; DRY_BLOCK], [0.0; DRY_BLOCK]);
                        dry_l[..l.len()].copy_from_slice(l);
                        dry_r[..r.len()].copy_from_slice(r);
                        room.process_stereo(l, r, p[1], p[3]);
                        for i in 0..l.len() {
                            l[i] -= dry_l[i] * cut;
                            r[i] -= dry_r[i] * cut;
                        }
                    }
                }
            }
            FxState::Drive { channels, phases } => {
                let gain = 1.0 + p[0] * 24.0;
                let norm = 1.0 / soft_clip(gain).max(0.1);
                let bias = p[3] * 0.6;
                for (channel, buf) in channels.iter_mut().zip([l, r]) {
                    channel.tone.set(p[2], rate);
                    for x in &mut buf[..n] {
                        let (dry, wet) = channel.drive(*x, phases, gain, bias);
                        let wet = channel.tone.lp(channel.dc.process(wet) * norm);
                        *x = dry + (wet - dry) * p[1];
                    }
                }
            }
            FxState::Crush { hold_l, hold_r, count } => {
                let levels = 2f32.powf(p[0].round().max(1.0) - 1.0);
                let down = p[1].max(1.0);
                let mix = p[2];
                for i in 0..n {
                    *count += 1.0;
                    if *count >= down {
                        *count -= down;
                        *hold_l = (l[i] * levels).round() / levels;
                        *hold_r = (r[i] * levels).round() / levels;
                    }
                    l[i] += (*hold_l - l[i]) * mix;
                    r[i] += (*hold_r - r[i]) * mix;
                }
            }
            FxState::Chorus { l: dl, r: dr, phase } => {
                let depth = p[1] * 0.0005 * rate;
                let base = 0.012 * rate + depth;
                let mix = p[2] * 0.5;
                for i in 0..n {
                    *phase += p[0] / rate;
                    if *phase >= 1.0 { *phase -= 1.0; }
                    let (s, c) = (*phase * TAU).sin_cos();
                    dl.push(l[i]);
                    dr.push(r[i]);
                    // Four phases, with the second pair 5 ms behind the first.
                    // Positive taps keep the mid intact as the image widens.
                    let a = 0.5 * (dl.read(base + depth * s) + dl.read(base + 0.005 * rate - depth * s));
                    let b = 0.5 * (dr.read(base + depth * c) + dr.read(base + 0.005 * rate - depth * c));
                    let mid = 0.5 * (a + b);
                    let side = 0.5 * (a - b) * p[3];
                    l[i] += (mid + side - l[i]) * mix;
                    r[i] += (mid - side - r[i]) * mix;
                }
            }
            FxState::Comp { env_db, reduction_db } => {
                let (threshold, ratio, knee) = (p[0], p[1].max(1.0), p[5].max(0.0));
                let makeup = makepad_audio_synth::dsp::db_to_gain(p[2]);
                let attack = 1.0 - (-1.0 / (p[3].max(0.1) * 0.001 * rate)).exp();
                let release = 1.0 - (-1.0 / (p[4].max(1.0) * 0.001 * rate)).exp();
                let slope = 1.0 - 1.0 / ratio;
                for i in 0..n {
                    let (kl, kr) = key.map_or((l[i], r[i]), |(a, b)| (a.get(i).copied().unwrap_or(0.0), b.get(i).copied().unwrap_or(0.0)));
                    let level = 20.0 * kl.abs().max(kr.abs()).max(1e-6).log10();
                    let c = if level > *env_db { attack } else { release };
                    *env_db += (level - *env_db) * c;
                    let over = *env_db - threshold;
                    let k = knee * 0.5;
                    let gr = if over <= -k { 0.0 } else if over >= k || k <= 0.0 { over * slope } else { slope * (over + k) * (over + k) / (4.0 * k) };
                    *reduction_db = -gr;
                    let g = makepad_audio_synth::dsp::db_to_gain(-gr) * makeup;
                    l[i] *= g;
                    r[i] *= g;
                }
            }
            FxState::Eq { bands, set } => {
                for b in 0..4 {
                    let band = [p[b * 4], p[b * 4 + 1], p[b * 4 + 2], p[b * 4 + 3]];
                    if band != set[b] {
                        set[b] = band;
                        bands[b].design(band, rate);
                    }
                }
                for i in 0..n {
                    let (mut a, mut c) = (l[i], r[i]);
                    for (b, band) in bands.iter_mut().enumerate() {
                        if set[b][0].round() as i32 != 0 {
                            (a, c) = band.process(a, c);
                        }
                    }
                    l[i] = a;
                    r[i] = c;
                }
            }
            FxState::Width { side_hp, crossover } => {
                let (width, mid, side_gain) = (p[0].max(0.0), makepad_audio_synth::dsp::db_to_gain(p[1]), makepad_audio_synth::dsp::db_to_gain(p[2]));
                if *crossover != p[3] {
                    *crossover = p[3];
                    side_hp.design([4.0, p[3].max(10.0), 0.0, std::f32::consts::FRAC_1_SQRT_2], rate);
                }
                let mono_bass = p[3] > 0.0;
                for i in 0..n {
                    let m = (l[i] + r[i]) * 0.5;
                    let mut s = (l[i] - r[i]) * 0.5;
                    // Bass mono: the side through a high pass at the crossover.
                    if mono_bass {
                        s = side_hp.process(s, 0.0).0;
                    }
                    let (m, s) = (m * mid, s * width * side_gain);
                    l[i] = m + s;
                    r[i] = m - s;
                }
            }
            FxState::Duck { peak, level } => {
                let attack = 1.0 - (-1.0 / (0.001 * p[2].max(0.1) * rate)).exp();
                let release = (-1.0 / (p[1].max(0.01) * rate)).exp();
                for i in 0..n {
                    // Capture even a one-frame hit. Slew the gain independently
                    // so abrupt key edges never step the signal.
                    let target = key.map_or(side, |(a, b)| {
                        let l = a.get(i).copied().unwrap_or(0.0);
                        let r = b.get(i).copied().unwrap_or(0.0);
                        2.5 * l.abs().max(r.abs())
                    });
                    *peak = (*peak * release).max(target.min(1.0));
                    *level += (*peak - *level) * attack;
                    let g = makepad_audio_synth::dsp::db_to_gain(-p[0] * *level);
                    l[i] *= g;
                    r[i] *= g;
                }
            }
            FxState::Limiter { limiter, ceiling } => {
                if *ceiling != p[0] {
                    *ceiling = p[0];
                    limiter.ceiling = makepad_audio_synth::dsp::db_to_gain(p[0]);
                }
                for i in 0..n {
                    let (a, b) = limiter.process(l[i] * p[1], r[i] * p[1]);
                    l[i] = a;
                    r[i] = b;
                }
            }
            FxState::Isolator { split, corners, gains } => {
                let (low_hz, high_hz) = (p[9], p[10].max(p[9] * 1.5));
                if corners[0] != low_hz || corners[1] != high_hz {
                    *corners = [low_hz, high_hz];
                    let q = std::f32::consts::FRAC_1_SQRT_2;
                    // Two Butterworth sections each: a Linkwitz-Riley split.
                    for (stage, (kind, hz)) in [(5.0, low_hz), (4.0, low_hz), (5.0, high_hz), (4.0, high_hz)].into_iter().enumerate() {
                        for section in split[stage].iter_mut() {
                            section.design([kind, hz, 0.0, q], rate);
                        }
                    }
                }
                let target = isolator_gains(p);
                let k = 1.0 - (-1.0 / (0.005 * rate)).exp();
                for i in 0..n {
                    let x = (l[i], r[i]);
                    let cascade = |pair: &mut [Biquad; 2], (a, b): (f32, f32)| {
                        let (a, b) = pair[0].process(a, b);
                        pair[1].process(a, b)
                    };
                    let [low_lp, low_hp, high_lp, high_hp] = split;
                    let low = cascade(low_lp, x);
                    let upper = cascade(low_hp, x);
                    let mid = cascade(high_lp, upper);
                    let high = cascade(high_hp, upper);
                    for (gain, target) in gains.iter_mut().zip(target) {
                        *gain += (target - *gain) * k;
                    }
                    l[i] = low.0 * gains[0] + mid.0 * gains[1] + high.0 * gains[2];
                    r[i] = low.1 * gains[0] + mid.1 * gains[1] + high.1 * gains[2];
                }
            }
            FxState::DjFilter { lp, hp, set, wet, high } => {
                let corner = dj_filter_corner(p[0]);
                if [p[0], p[1]] != *set {
                    *set = [p[0], p[1]];
                    if let Some((is_high, hz)) = corner {
                        let band = [if is_high { 4.0 } else { 5.0 }, hz, 0.0, p[1]];
                        if is_high { hp.design(band, rate) } else { lp.design(band, rate) }
                    }
                }
                // Crossing the middle: the old side fades out before the
                // new one comes in.
                let wanted = corner.map(|(is_high, _)| is_high);
                let mut switching = wanted.is_some() && wanted != Some(*high);
                let mut target = if wanted == Some(*high) { 1.0 } else { 0.0 };
                let k = 1.0 - (-1.0 / (0.01 * rate)).exp();
                for i in 0..n {
                    if switching && *wet < 1e-3 {
                        *high = !*high;
                        target = 1.0;
                        switching = false;
                    }
                    *wet += (target - *wet) * k;
                    let (a, b) = if *high { hp.process(l[i], r[i]) } else { lp.process(l[i], r[i]) };
                    l[i] += (a - l[i]) * *wet;
                    r[i] += (b - r[i]) * *wet;
                }
            }
            FxState::Bus { gain } => {
                let (pl, pr) = crate::voice::pan_gains(p[1]);
                let (pl, pr) = (pl * std::f32::consts::SQRT_2, pr * std::f32::consts::SQRT_2);
                if !gain.is_finite() {
                    *gain = p[0];
                }
                for i in 0..n {
                    *gain += (p[0] - *gain) * 0.002;
                    l[i] *= *gain * pl.min(1.0);
                    r[i] *= *gain * pr.min(1.0);
                }
            }
        }
        let _ = kind;
    }
}

/// One stereo biquad (RBJ's cookbook), for an Eq band.
#[derive(Clone, Copy, Debug, Default)]
pub struct Biquad {
    b: [f32; 3],
    a: [f32; 2],
    z_l: [f32; 2],
    z_r: [f32; 2],
}

impl Biquad {
    /// Coefficients for a band `[type, freq, gain dB, q]` (see [`EQ_TYPES`]).
    pub fn coefficients(band: [f32; 4], rate: f32) -> ([f32; 3], [f32; 2]) {
        let (kind, freq, gain, q) = (band[0].round() as i32, band[1].clamp(10.0, rate * 0.45), band[2], band[3].max(0.05));
        let w = std::f32::consts::TAU * freq / rate;
        let (sin, cos) = w.sin_cos();
        let alpha = sin / (2.0 * q);
        let a_gain = 10f32.powf(gain / 40.0);
        let (b0, b1, b2, a0, a1, a2) = match kind {
            1 => (1.0 + alpha * a_gain, -2.0 * cos, 1.0 - alpha * a_gain, 1.0 + alpha / a_gain, -2.0 * cos, 1.0 - alpha / a_gain),
            2 => {
                let s = 2.0 * a_gain.sqrt() * alpha;
                (a_gain * ((a_gain + 1.0) - (a_gain - 1.0) * cos + s), 2.0 * a_gain * ((a_gain - 1.0) - (a_gain + 1.0) * cos), a_gain * ((a_gain + 1.0) - (a_gain - 1.0) * cos - s),
                 (a_gain + 1.0) + (a_gain - 1.0) * cos + s, -2.0 * ((a_gain - 1.0) + (a_gain + 1.0) * cos), (a_gain + 1.0) + (a_gain - 1.0) * cos - s)
            }
            3 => {
                let s = 2.0 * a_gain.sqrt() * alpha;
                (a_gain * ((a_gain + 1.0) + (a_gain - 1.0) * cos + s), -2.0 * a_gain * ((a_gain - 1.0) + (a_gain + 1.0) * cos), a_gain * ((a_gain + 1.0) + (a_gain - 1.0) * cos - s),
                 (a_gain + 1.0) - (a_gain - 1.0) * cos + s, 2.0 * ((a_gain - 1.0) - (a_gain + 1.0) * cos), (a_gain + 1.0) - (a_gain - 1.0) * cos - s)
            }
            4 => ((1.0 + cos) * 0.5, -(1.0 + cos), (1.0 + cos) * 0.5, 1.0 + alpha, -2.0 * cos, 1.0 - alpha),
            5 => ((1.0 - cos) * 0.5, 1.0 - cos, (1.0 - cos) * 0.5, 1.0 + alpha, -2.0 * cos, 1.0 - alpha),
            _ => (1.0, 0.0, 0.0, 1.0, 0.0, 0.0),
        };
        ([b0 / a0, b1 / a0, b2 / a0], [a1 / a0, a2 / a0])
    }

    pub fn design(&mut self, band: [f32; 4], rate: f32) {
        (self.b, self.a) = Self::coefficients(band, rate);
    }

    #[inline]
    pub fn process(&mut self, l: f32, r: f32) -> (f32, f32) {
        let tick = |z: &mut [f32; 2], x: f32, b: &[f32; 3], a: &[f32; 2]| {
            let y = b[0] * x + z[0];
            z[0] = b[1] * x - a[0] * y + z[1];
            z[1] = b[2] * x - a[1] * y;
            y
        };
        (tick(&mut self.z_l, l, &self.b, &self.a), tick(&mut self.z_r, r, &self.b, &self.a))
    }
}

/// An Eq's response at `freq` Hz, in dB (for its curve): the sum of its
/// bands' magnitudes.
pub fn eq_response_db(p: &[f32], freq: f32, rate: f32) -> f32 {
    let w = std::f32::consts::TAU * freq / rate;
    let mut db = 0.0;
    for band in p.chunks_exact(4).take(4) {
        if band[0].round() as i32 == 0 {
            continue;
        }
        let (b, a) = Biquad::coefficients([band[0], band[1], band[2], band[3]], rate);
        // |H(e^jw)|
        let (c1, s1, c2, s2) = (w.cos(), w.sin(), (2.0 * w).cos(), (2.0 * w).sin());
        let (nr, ni) = (b[0] + b[1] * c1 + b[2] * c2, -(b[1] * s1 + b[2] * s2));
        let (dr, di) = (1.0 + a[0] * c1 + a[1] * c2, -(a[0] * s1 + a[1] * s2));
        let mag = ((nr * nr + ni * ni) / (dr * dr + di * di).max(1e-20)).sqrt();
        db += 20.0 * mag.max(1e-9).log10();
    }
    db
}

#[cfg(test)]
mod deck_tests {
    use super::*;

    const RATE: f32 = 48_000.0;

    fn bin_power(x: &[f32], hz: f32) -> f32 {
        let (mut re, mut im) = (0.0, 0.0);
        for (i, &v) in x.iter().enumerate() {
            let (sin, cos) = (TAU * hz * i as f32 / RATE).sin_cos();
            re += cos * v;
            im += sin * v;
        }
        re * re + im * im
    }

    #[test]
    fn drive_rejects_folded_harmonics_at_full_gain() {
        let kind = FxKind::Drive;
        let mut p = kind.defaults();
        p[0] = 1.0;
        p[2] = 18000.0;
        let mut state = FxState::new(kind, RATE);
        let mut l: [f32; 512] = std::array::from_fn(|i| (TAU * 7.0 * (i % 32) as f32 / 32.0).sin());
        let mut r = l;
        let mut tone = OnePole::new(p[2], RATE);
        let direct = l.map(|x| tone.lp(soft_clip(x * 25.0)));
        state.process(kind, &p, &mut l, &mut r, RATE, 0.5, 0.0, None);
        // At 10.5 kHz the third and fifth harmonics fold to 16.5 and 4.5 kHz.
        let mirrors = |x: &[f32]| {
            (bin_power(x, 16500.0) + bin_power(x, 4500.0)) / bin_power(x, 10500.0)
        };
        assert!(bin_power(&l[256..], 10500.0) > bin_power(&direct[256..], 10500.0) * 0.8);
        assert!(mirrors(&l[256..]) < mirrors(&direct[256..]) * 0.02);
        assert_eq!(l, r);
    }

    #[test]
    fn drive_aligns_dry_audio_and_removes_tube_bias() {
        let kind = FxKind::Drive;
        let mut p = kind.defaults();
        p[1] = 0.0;
        let mut state = FxState::new(kind, RATE);
        let (mut l, mut r) = ([0.0; 64], [0.0; 64]);
        l[0] = 1.0;
        state.process(kind, &p, &mut l, &mut r, RATE, 0.5, 0.0, None);
        assert_eq!(l[kind.latency() as usize], 1.0);
        assert_eq!(l.iter().sum::<f32>(), 1.0);
        p[1] = 1.0;
        p[3] = 1.0;
        for _ in 0..128 {
            l = std::array::from_fn(|i| 0.08 * (TAU * i as f32 / 64.0).sin());
            state.process(kind, &p, &mut l, &mut r, RATE, 0.5, 0.0, None);
        }
        assert!(bin_power(&l, 1500.0) > 1.0);
        assert!(l.iter().sum::<f32>().abs() < 0.01);
    }

    #[test]
    fn duck_responds_on_the_key_frame_even_across_a_split() {
        let kind = FxKind::Duck;
        let p = kind.defaults();
        let mut key = [0.0; 256];
        key[17] = -0.5;
        let silent = [0.0; 256];
        let mut state = FxState::new(kind, RATE);
        let (mut l, mut r) = ([1.0; 256], [1.0; 256]);
        for range in [0..18, 18..256] {
            let stereo = (&silent[range.clone()], &key[range.clone()]);
            state.process(kind, &p, &mut l[range.clone()], &mut r[range], RATE, 0.5, 1.0, Some(stereo));
        }
        assert_eq!(l, r);
        assert_eq!(l[..17], [1.0; 17]);
        assert!((0.97..1.0).contains(&l[17]));
        assert!(l[17 + 48] < 0.7);
        let mut fallback = FxState::new(kind, RATE);
        l.fill(1.0);
        fallback.process(kind, &p, &mut l, &mut r, RATE, 0.5, 0.5, None);
        assert!(l[96] < 0.8);
    }

    #[test]
    fn delay_feedback_damps_both_ends_of_each_repeat() {
        let kind = FxKind::Delay;
        let mut p = kind.defaults();
        p[0] = 0.0625; // 1500 frames
        p[1] = 0.8;
        p[2] = 1.0;
        p[3] = 0.0;
        let mut state = FxState::new(kind, RATE);
        let (mut l, mut r) = ([0.0; 1500], [0.0; 1500]);
        l[0] = 0.01;
        let mut previous = [0.0; 3];
        for echo in 0..4 {
            state.process(kind, &p, &mut l, &mut r, RATE, 0.5, 0.0, None);
            let power = [64.0, 1024.0, 16000.0].map(|hz| bin_power(&l, hz));
            if echo >= 2 {
                assert!(power[0] < previous[0] * 0.15);
                assert!(power[1] > previous[1] * 0.5);
                assert!(power[2] < previous[2] * 0.2);
            }
            previous = power;
            l.fill(0.0);
        }
    }

    #[test]
    fn a_return_at_no_dry_leaks_nothing_and_an_insert_keeps_it() {
        for kind in [FxKind::Delay, FxKind::Reverb] {
            let render = |dry: f32| {
                let mut p = kind.defaults();
                p[kind.param_index("mix").unwrap()] = 1.0;
                p[kind.param_index("dry").unwrap()] = dry;
                if kind == FxKind::Delay {
                    p[0] = 0.0625; // 1500 frames
                }
                let mut state = FxState::new(kind, RATE);
                let (mut l, mut r) = ([0.0; 4096], [0.0; 4096]);
                l[0] = 0.5;
                r[0] = 0.5;
                state.process(kind, &p, &mut l, &mut r, RATE, 0.5, 0.0, None);
                l
            };
            let (wet, both) = (render(0.0), render(1.0));
            let arrival = wet.iter().position(|x| *x != 0.0).expect("a return");
            assert!(arrival > 500, "{kind:?} leaks at {arrival}");
            assert_eq!(both[0], 0.5, "{kind:?} insert");
            for i in 1..wet.len() {
                assert!((both[i] - wet[i]).abs() < 1e-6, "{kind:?} frame {i}");
            }
        }
    }

    #[test]
    fn a_bus_starts_at_its_gain_and_ramps_to_a_new_one() {
        let kind = FxKind::Bus;
        let mut p = kind.defaults();
        p[0] = 0.0;
        let mut state = FxState::new(kind, RATE);
        let (mut l, mut r) = ([1.0; 64], [1.0; 64]);
        state.process(kind, &p, &mut l, &mut r, RATE, 0.5, 0.0, None);
        assert_eq!((l, r), ([0.0; 64], [0.0; 64]));
        p[0] = 1.0;
        l.fill(1.0);
        r.fill(1.0);
        state.process(kind, &p, &mut l, &mut r, RATE, 0.5, 0.0, None);
        assert!(l[0] < 0.01 && l[63] > l[0] && l[63] < 0.5, "{} {}", l[0], l[63]);
    }

    #[test]
    fn chorus_width_preserves_the_mono_sum() {
        let kind = FxKind::Chorus;
        let render = |width| {
            let mut state = FxState::new(kind, RATE);
            let mut p = kind.defaults();
            p[3] = width;
            let mut l = [0.0; 1400];
            l[0] = 1.0;
            let mut r = l;
            state.process(kind, &p, &mut l, &mut r, RATE, 0.5, 0.0, None);
            (l, r)
        };
        let (mono, right) = render(0.0);
        assert_eq!(mono, right);
        let (l, r) = render(1.0);
        assert!(l.iter().zip(&r).any(|(a, b)| (a - b).abs() > 0.05));
        for i in 0..mono.len() {
            assert!((l[i] + r[i] - 2.0 * mono[i]).abs() < 1e-6);
        }
    }

    #[test]
    fn limiter_matches_the_export_true_peak_meter() {
        use makepad_audio_dsp::loudness::true_peak;
        let kind = FxKind::Limiter;
        let p = kind.defaults();
        let ceiling = makepad_audio_synth::dsp::db_to_gain(p[0]);
        let mut state = FxState::new(kind, RATE);
        let mut l: [f32; 2048] = std::array::from_fn(|i| match i {
            128..=511 => [0.87, 0.87, -0.87, -0.87][i % 4],
            1000..=1001 => 0.89,
            _ => 0.0,
        });
        let mut r = l.map(|x| -x);
        assert!(true_peak(&l) > 1.2);
        state.process(kind, &p, &mut l, &mut r, RATE, 0.5, 0.0, None);
        for x in [&l, &r] {
            let peak = true_peak(x);
            assert!(peak <= ceiling as f64 && peak > 0.9 * ceiling as f64, "{peak}");
        }
    }

    /// The RMS of `kind` with `params` over a sine at `hz`, after it settles.
    fn rms_through(kind: FxKind, params: &[(&str, f32)], hz: f32) -> f32 {
        let mut p = kind.defaults();
        for (name, value) in params {
            p[kind.param_index(name).unwrap()] = *value;
        }
        let mut state = FxState::new(kind, RATE);
        let mut sum = 0.0;
        let mut count = 0;
        let mut t = 0usize;
        for chunk in 0..200 {
            let mut l: Vec<f32> = (0..256).map(|i| (std::f32::consts::TAU * hz * (t + i) as f32 / RATE).sin()).collect();
            let mut r = l.clone();
            t += 256;
            state.process(kind, &p, &mut l, &mut r, RATE, 0.5, 0.0, None);
            if chunk >= 100 {
                sum += l.iter().map(|v| v * v).sum::<f32>();
                count += l.len();
            }
        }
        (sum / count as f32).sqrt()
    }

    #[test]
    fn the_isolator_at_unity_passes_every_band_and_a_kill_takes_one_away() {
        let unity = std::f32::consts::FRAC_1_SQRT_2;
        for hz in [60.0, 800.0, 8000.0] {
            let rms = rms_through(FxKind::Isolator, &[], hz);
            assert!((rms - unity).abs() < 0.03, "{hz} Hz at unity: {rms}");
        }
        assert!(rms_through(FxKind::Isolator, &[("kill_low", 1.0)], 60.0) < 0.05);
        assert!(rms_through(FxKind::Isolator, &[("kill_low", 1.0)], 8000.0) > 0.65, "the other bands stay");
        assert!(rms_through(FxKind::Isolator, &[("solo_high", 1.0)], 800.0) < 0.08, "a solo takes the others away");
        assert!(rms_through(FxKind::Isolator, &[("high", 2.0)], 8000.0) > 1.3);
        assert!(rms_through(FxKind::Isolator, &[("mid", 0.0)], 800.0) < 0.1);
    }

    #[test]
    fn the_dj_filter_passes_in_the_middle_and_sweeps_either_side() {
        assert_eq!(dj_filter_corner(0.5), None);
        assert_eq!(dj_filter_corner(0.5 + DJ_FILTER_DEADZONE * 0.5), None);
        assert_eq!(dj_filter_corner(0.0), Some((false, DJ_LP_HZ.1)));
        let (high, hz) = dj_filter_corner(1.0).unwrap();
        assert!(high && (hz - DJ_HP_HZ.1).abs() < 1.0);
        let (_, quarter) = dj_filter_corner(0.25).unwrap();
        assert!(quarter < DJ_LP_HZ.0 && quarter > DJ_LP_HZ.1);
        let unity = std::f32::consts::FRAC_1_SQRT_2;
        assert!((rms_through(FxKind::DjFilter, &[], 5000.0) - unity).abs() < 0.01, "the middle passes");
        assert!(rms_through(FxKind::DjFilter, &[("position", 0.0)], 5000.0) < 0.05, "fully left cuts the highs");
        assert!(rms_through(FxKind::DjFilter, &[("position", 0.0)], 60.0) > 0.6, "and keeps the lows");
        assert!(rms_through(FxKind::DjFilter, &[("position", 1.0)], 60.0) < 0.05, "fully right cuts the lows");
    }
}
