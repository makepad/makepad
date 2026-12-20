//! Algorithmic room reverb: early reflections + an 8-line feedback delay
//! network (Householder mixing, per-line damping, slow modulation), with
//! room presets that crossfade when the listener moves between zones.
//!
//! Line lengths are fixed at construction (prime-ish, spread over 30-110 ms
//! at the device rate) so a preset change never moves a read head and never
//! pitches the tail; a room differs by decay, damping, pre-delay, early
//! reflection pattern and wet level, all smoothed.
//!
//! Beside the tail runs a parallel-wall slap-back ([`SlapbackParams`]): a
//! stereo pair of damped feedback echoes on lines sized once for
//! [`SLAPBACK_MAX_MS`], so a hard corridor or a tiled hall flutters without
//! the audio thread allocating.
//!
//! Once its send and every line have stayed below [`SILENT`] for the length
//! of its longest line (or its room has no wet return and no slap-back), the
//! reverb clears its lines and sleeps: silent blocks then only move its
//! parameter glides, until the send sounds again.

use crate::delay::{Allpass, DelayLine};
use crate::dsp::{finite, OnePole, Smooth, TAU};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum RoomPreset {
    /// No reverb at all.
    Dry,
    /// Open air: a ground bounce and a faint distant slap.
    #[default]
    Outdoor,
    /// A small room or cabin.
    Room,
    /// A large hall or warehouse.
    Hall,
    /// A road/rail tunnel: long, dense, metallic low-mids.
    Tunnel,
    /// A cave: long, dark, huge pre-delay.
    Cave,
    /// A stadium or arena: big slap-back and a long diffuse tail.
    Arena,
    /// A city street between buildings: flutter slaps, short tail.
    Street,
}

impl RoomPreset {
    pub const ALL: [RoomPreset; 8] = [
        RoomPreset::Dry,
        RoomPreset::Outdoor,
        RoomPreset::Room,
        RoomPreset::Hall,
        RoomPreset::Tunnel,
        RoomPreset::Cave,
        RoomPreset::Arena,
        RoomPreset::Street,
    ];

    pub fn parse(s: &str) -> Option<RoomPreset> {
        Some(match s {
            "dry" | "none" | "off" => RoomPreset::Dry,
            "outdoor" | "outside" | "open" | "field" => RoomPreset::Outdoor,
            "room" | "cabin" | "small" | "interior" => RoomPreset::Room,
            "hall" | "warehouse" | "church" | "large" => RoomPreset::Hall,
            "tunnel" | "pipe" | "corridor" => RoomPreset::Tunnel,
            "cave" | "cavern" | "dungeon" => RoomPreset::Cave,
            "arena" | "stadium" | "hangar" => RoomPreset::Arena,
            "street" | "city" | "alley" | "canyon" => RoomPreset::Street,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            RoomPreset::Dry => "dry",
            RoomPreset::Outdoor => "outdoor",
            RoomPreset::Room => "room",
            RoomPreset::Hall => "hall",
            RoomPreset::Tunnel => "tunnel",
            RoomPreset::Cave => "cave",
            RoomPreset::Arena => "arena",
            RoomPreset::Street => "street",
        }
    }

    pub fn params(self) -> RoomParams {
        let p = |decay, damp_hz, predelay_ms, er_level, er_spacing_ms, wet| RoomParams {
            decay_s: decay,
            damp_hz,
            predelay_ms,
            er_level,
            er_spacing_ms,
            wet,
        };
        match self {
            RoomPreset::Dry => p(0.2, 8000.0, 0.0, 0.0, 5.0, 0.0),
            RoomPreset::Outdoor => p(0.35, 5000.0, 12.0, 0.25, 9.0, 0.08),
            RoomPreset::Room => p(0.55, 6500.0, 4.0, 0.55, 3.5, 0.18),
            RoomPreset::Hall => p(2.2, 5200.0, 22.0, 0.45, 9.0, 0.28),
            RoomPreset::Tunnel => p(3.2, 2600.0, 8.0, 0.8, 6.0, 0.42),
            RoomPreset::Cave => p(4.5, 1800.0, 45.0, 0.5, 17.0, 0.40),
            RoomPreset::Arena => p(2.8, 4200.0, 60.0, 0.6, 24.0, 0.30),
            RoomPreset::Street => p(0.9, 4800.0, 14.0, 0.7, 11.0, 0.16),
        }
    }
}

/// The continuous parameters a preset sets (and that a zone may override).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RoomParams {
    /// RT60 in seconds.
    pub decay_s: f32,
    /// Loop damping low-pass corner.
    pub damp_hz: f32,
    pub predelay_ms: f32,
    /// Early reflection level 0..1.
    pub er_level: f32,
    /// Spacing of the early reflection pattern (room size).
    pub er_spacing_ms: f32,
    /// Wet send return level.
    pub wet: f32,
}

const LINES: usize = 8;
/// Line lengths in ms at any rate (mutually prime once converted).
const LINE_MS: [f32; LINES] = [29.7, 37.1, 41.1, 43.7, 53.3, 61.9, 71.3, 83.9];
const ER_TAPS: usize = 8;
const ER_PATTERN: [(f32, f32, f32); ER_TAPS] = [
    // (spacing multiple, gain, pan -1..1)
    (1.0, 0.9, -0.6),
    (1.7, 0.75, 0.7),
    (2.3, 0.6, -0.3),
    (3.1, 0.55, 0.4),
    (3.9, 0.45, -0.8),
    (4.6, 0.38, 0.9),
    (5.7, 0.3, -0.1),
    (6.8, 0.25, 0.2),
];

const CONTROL: usize = 64;

/// A send sample or line write at or below this is silence (-120 dBFS).
pub const SILENT: f32 = 1.0e-6;

/// The longest slap-back round trip the lines hold, ms.
pub const SLAPBACK_MAX_MS: f32 = 110.0;
/// The right echo arrives this much later than the left, ms: two walls
/// never sit exactly symmetric about the head, and the offset widens it.
const SLAPBACK_SPREAD_MS: f32 = 0.7;
/// Each repeat between the walls keeps this share of the echo gain.
const SLAPBACK_FEEDBACK: f32 = 0.6;

/// A parallel-wall slap-back: a short discrete echo between two hard facing
/// walls, and its fading repeats. Zero gain is off.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SlapbackParams {
    /// Round trip between the walls, ms (1..100).
    pub delay_ms: f32,
    /// Echo level 0..0.6 of the send; each repeat is quieter again.
    pub gain: f32,
    /// High cut of each bounce, Hz.
    pub damp_hz: f32,
}

impl SlapbackParams {
    pub const OFF: SlapbackParams = SlapbackParams { delay_ms: 20.0, gain: 0.0, damp_hz: 6000.0 };
}

impl Default for SlapbackParams {
    fn default() -> Self {
        SlapbackParams::OFF
    }
}

#[derive(Clone, Copy, Default)]
struct Modulation {
    phase: f32,
    offset: f32,
    step: f32,
}

/// Stereo reverb with a shared feedback network.
pub struct Reverb {
    rate: f32,
    predelay: [DelayLine; 2],
    diffusers: [[Allpass; 4]; 2],
    low_cut: [OnePole; 2],
    lines: [DelayLine; LINES],
    line_len: [f32; LINES],
    damp: [OnePole; LINES],
    modulation: [Modulation; LINES],
    decay: Smooth,
    damp_hz: Smooth,
    predelay_ms: Smooth,
    predelay_coef: f32,
    er_level: Smooth,
    er_spacing: Smooth,
    wet: Smooth,
    coef: f32,
    control_left: usize,
    feedback: [f32; LINES],
    target: RoomParams,
    slap: [DelayLine; 2],
    slap_damp: [OnePole; 2],
    /// Round trip in ms, glided per sample like the pre-delay.
    slap_delay: Smooth,
    slap_gain: Smooth,
    slap_damp_hz: Smooth,
    slap_target: SlapbackParams,
    /// The lines hold silence: a silent block only moves the glides.
    asleep: bool,
    /// Samples since the network last carried more than [`SILENT`].
    quiet: usize,
    /// Quiet samples after which every line holds only silence (the longest line).
    settle: usize,
    /// Fed through [`Reverb::process`]: the shared send ran one pre-delay and
    /// one diffuser chain, and the right ones sat idle.
    mono_send: bool,
}

impl Reverb {
    pub fn new(rate: f32) -> Self {
        let rate = finite(rate, 48_000.0).clamp(8_000.0, 384_000.0);
        let ms = |m: f32| (m * 0.001 * rate) as usize;
        let lines = std::array::from_fn(|i| DelayLine::new(ms(LINE_MS[i] * 1.1) + 8));
        let line_len = std::array::from_fn(|i| LINE_MS[i] * 0.001 * rate);
        let p = RoomPreset::Outdoor.params();
        // Pre-delay + the widest early reflection pattern.
        let predelay: [DelayLine; 2] = std::array::from_fn(|_| DelayLine::new(ms(80.0 + 30.0 * 7.0) + 8));
        let slap: [DelayLine; 2] = std::array::from_fn(|_| DelayLine::new(ms(SLAPBACK_MAX_MS) + 8));
        let settle = lines.iter().chain(&predelay).chain(&slap).map(DelayLine::capacity).max().unwrap_or(0);
        Reverb {
            rate,
            predelay,
            diffusers: std::array::from_fn(|_| [
                Allpass::new(ms(4.77), 0.7),
                Allpass::new(ms(3.59), 0.7),
                Allpass::new(ms(12.7), 0.6),
                Allpass::new(ms(9.31), 0.6),
            ]),
            low_cut: [OnePole::new(180.0, rate); 2],
            lines,
            line_len,
            damp: [OnePole::new(p.damp_hz, rate); LINES],
            modulation: [Modulation::default(); LINES],
            decay: Smooth::new(p.decay_s),
            damp_hz: Smooth::new(p.damp_hz),
            predelay_ms: Smooth::new(p.predelay_ms),
            predelay_coef: Smooth::coef(0.8, rate),
            er_level: Smooth::new(p.er_level),
            er_spacing: Smooth::new(p.er_spacing_ms),
            wet: Smooth::new(p.wet),
            coef: Smooth::coef(0.8, rate / CONTROL as f32),
            control_left: 0,
            feedback: [0.0; LINES],
            target: p,
            slap,
            slap_damp: [OnePole::new(SlapbackParams::OFF.damp_hz, rate); 2],
            slap_delay: Smooth::new(SlapbackParams::OFF.delay_ms),
            slap_gain: Smooth::new(0.0),
            slap_damp_hz: Smooth::new(SlapbackParams::OFF.damp_hz),
            slap_target: SlapbackParams::OFF,
            asleep: true,
            quiet: 0,
            settle,
            mono_send: false,
        }
    }

    pub fn set_room(&mut self, p: RoomParams) {
        self.target = p;
        self.decay.target = finite(p.decay_s, 1.0).clamp(0.05, 20.0);
        self.damp_hz.target = finite(p.damp_hz, 5000.0).clamp(200.0, 18_000.0);
        self.predelay_ms.target = finite(p.predelay_ms, 10.0).clamp(0.0, 80.0);
        self.er_level.target = finite(p.er_level, 0.3).clamp(0.0, 1.0);
        self.er_spacing.target = finite(p.er_spacing_ms, 8.0).clamp(1.0, 30.0);
        self.wet.target = finite(p.wet, 0.2).clamp(0.0, 1.0);
    }

    /// Jump to a room without the crossfade (a fresh scene, offline renders).
    pub fn snap_room(&mut self, p: RoomParams) {
        self.set_room(p);
        self.control_left = 0;
        for s in [
            &mut self.decay,
            &mut self.damp_hz,
            &mut self.predelay_ms,
            &mut self.er_level,
            &mut self.er_spacing,
            &mut self.wet,
        ] {
            s.value = s.target;
        }
    }

    pub fn room(&self) -> RoomParams {
        self.target
    }

    /// Glide to a slap-back (a room change); zero gain fades it out.
    pub fn set_slapback(&mut self, p: SlapbackParams) {
        let max = SLAPBACK_MAX_MS - SLAPBACK_SPREAD_MS - 2.0;
        self.slap_target = p;
        self.slap_delay.target = finite(p.delay_ms, 20.0).clamp(1.0, max);
        self.slap_gain.target = finite(p.gain, 0.0).clamp(0.0, 0.6);
        self.slap_damp_hz.target = finite(p.damp_hz, 6000.0).clamp(500.0, 18_000.0);
    }

    /// Jump to a slap-back without the glide (a fresh scene).
    pub fn snap_slapback(&mut self, p: SlapbackParams) {
        self.set_slapback(p);
        for s in [&mut self.slap_delay, &mut self.slap_gain, &mut self.slap_damp_hz] {
            s.value = s.target;
        }
        for filter in &mut self.slap_damp {
            filter.set(self.slap_damp_hz.value, self.rate);
        }
    }

    pub fn slapback(&self) -> SlapbackParams {
        self.slap_target
    }

    pub fn clear(&mut self) {
        self.control_left = 0;
        self.modulation.fill(Modulation::default());
        self.sleep();
    }

    /// Asleep with every glide arrived: a silent block leaves it silent and
    /// moves nothing but its modulation phase, so a host may skip the call.
    pub fn resting(&self) -> bool {
        let arrived = |s: &Smooth, coef: f32| s.value + (s.target - s.value) * coef == s.value;
        self.asleep
            && [&self.decay, &self.damp_hz, &self.er_level, &self.er_spacing, &self.wet, &self.slap_gain, &self.slap_damp_hz]
                .into_iter().all(|s| arrived(s, self.coef))
            && [&self.predelay_ms, &self.slap_delay].into_iter().all(|s| arrived(s, self.predelay_coef))
    }

    /// Process a block: `send` is the mono send bus; the wet stereo result
    /// is ADDED to `out_l`/`out_r`.
    pub fn process(&mut self, send: &[f32], out_l: &mut [f32], out_r: &mut [f32]) {
        self.mono_send = true;
        // Both sides hear the same send: one pre-delay and diffuser chain serve both.
        self.process_inner(Some(send), out_l, out_r, 1.0, 1);
    }

    /// Add the wet return in place. Mix controls the stereo send, so closing
    /// it lets the tail decay. The low cut in Hz affects only the return.
    pub fn process_stereo(&mut self, l: &mut [f32], r: &mut [f32], mix: f32, lo_cut: f32) {
        let hz = finite(lo_cut, 180.0).clamp(20.0, 2000.0);
        for filter in &mut self.low_cut {
            filter.set(hz, self.rate);
        }
        if self.mono_send {
            // The right side sat idle under a mono send: it starts from silence.
            self.predelay[1].clear();
            self.diffusers[1].iter_mut().for_each(Allpass::clear);
            self.mono_send = false;
        }
        self.process_inner(None, l, r, finite(mix, 0.0).clamp(0.0, 1.0), 2);
    }

    /// One control tick: glide the room and set the coefficients of the next
    /// [`CONTROL`] samples.
    fn control(&mut self) {
        let decay = self.decay.next(self.coef);
        let damp_hz = self.damp_hz.next(self.coef);
        self.er_level.next(self.coef);
        self.er_spacing.next(self.coef);
        if self.wet.next(self.coef) < 1.0e-6 && self.wet.target == 0.0 {
            self.wet.value = 0.0;
        }
        if self.slap_gain.next(self.coef) < 1.0e-6 && self.slap_gain.target == 0.0 {
            self.slap_gain.value = 0.0;
        }
        let slap_hz = self.slap_damp_hz.next(self.coef);
        for filter in &mut self.slap_damp {
            filter.set(slap_hz, self.rate);
        }
        for k in 0..LINES {
            self.feedback[k] = 10f32.powf(-3.0 * self.line_len[k] / (decay * self.rate));
            self.damp[k].set(damp_hz * (1.0 - 0.04 * k as f32), self.rate);
            // Independent slow sweeps of ±0.125 ms. Interpolate the
            // offsets between control ticks to avoid stepped pitch.
            let m = &mut self.modulation[k];
            let hz = 0.23 + 0.071 * k as f32;
            m.phase = (m.phase + hz * CONTROL as f32 / self.rate).fract();
            let next = (TAU * m.phase).sin() * (0.000125 * self.rate);
            m.step = (next - m.offset) / CONTROL as f32;
        }
        self.control_left = CONTROL;
    }

    /// Clear every line and filter (all silent or unheard) and skip the
    /// network until the send sounds in an open room.
    fn sleep(&mut self) {
        self.predelay.iter_mut().for_each(DelayLine::clear);
        self.diffusers.iter_mut().flatten().for_each(Allpass::clear);
        self.lines.iter_mut().for_each(DelayLine::clear);
        self.slap.iter_mut().for_each(DelayLine::clear);
        for filter in self.damp.iter_mut().chain(&mut self.low_cut).chain(&mut self.slap_damp) {
            filter.z = 0.0;
        }
        self.asleep = true;
    }

    /// Asleep: move the per-sample glides and the modulation exactly as the
    /// network would over `count` samples of silence.
    fn rest(&mut self, count: usize) {
        for _ in 0..count {
            self.predelay_ms.next(self.predelay_coef);
            self.slap_delay.next(self.predelay_coef);
        }
        for m in &mut self.modulation {
            for _ in 0..count {
                m.offset += m.step;
            }
        }
    }

    /// `sides` pre-delay and diffuser chains run: 1 when both sides hear the
    /// same mono send (the right side reads the left one's), 2 otherwise.
    fn process_inner(&mut self, mono: Option<&[f32]>, out_l: &mut [f32], out_r: &mut [f32], mix: f32, sides: usize) {
        let n = out_l.len().min(out_r.len());
        let n = mono.map_or(n, |send| send.len().min(n));
        let mut i = 0;
        while i < n {
            if self.control_left == 0 {
                self.control();
                if !self.asleep && self.quiet >= self.settle {
                    self.sleep();
                }
            }
            let count = self.control_left.min(n - i);
            self.control_left -= count;
            let end = i + count;
            // No wet return and no slap-back: the room adds nothing.
            let dry = self.wet.value == 0.0 && self.wet.target == 0.0 && self.slap_gain.value == 0.0 && self.slap_gain.target == 0.0;
            if dry && !self.asleep {
                self.sleep();
            }
            if self.asleep {
                let loud = |x: f32| x.abs() > SILENT;
                let sounding = match mono {
                    Some(send) => send[i..end].iter().any(|&x| loud(x)),
                    None => out_l[i..end].iter().chain(&out_r[i..end]).any(|&x| loud(x * mix)),
                };
                if dry || !sounding {
                    self.rest(count);
                    i = end;
                    continue;
                }
                self.asleep = false;
            }
            let er_level = self.er_level.value;
            let er_spacing = self.er_spacing.value * 0.001 * self.rate;
            let wet = self.wet.value;
            let slap_gain = self.slap_gain.value;
            let slap_spread = SLAPBACK_SPREAD_MS * 0.001 * self.rate;
            let mut quiet = self.quiet;
            for j in i..end {
                let predelay = self.predelay_ms.next(self.predelay_coef) * 0.001 * self.rate;
                let input = match mono {
                    Some(send) => [send[j]; 2],
                    None => [out_l[j] * mix, out_r[j] * mix],
                };
                let x = [finite(input[0], 0.0), finite(input[1], 0.0)];
                let mut d = [0.0; 2];
                for ch in 0..sides {
                    self.predelay[ch].push(x[ch]);
                    // The cubic read needs a sample on the near side.
                    d[ch] = if predelay < 1.0 {
                        x[ch] + (self.predelay[ch].tap(2) - x[ch]) * predelay
                    } else {
                        self.predelay[ch].read(predelay + 1.0)
                    };
                    for ap in &mut self.diffusers[ch] {
                        d[ch] = ap.process(d[ch]);
                    }
                }
                if sides == 1 {
                    d[1] = d[0];
                }
                let mut er_l = 0.0;
                let mut er_r = 0.0;
                for (mult, g, pan) in ER_PATTERN {
                    let tap = predelay + er_spacing * mult + 1.0;
                    let l = self.predelay[0].read(tap);
                    let r = if sides == 1 { l } else { self.predelay[1].read(tap) };
                    er_l += (0.8 * l + 0.2 * r) * g * (1.0 - pan) * 0.5;
                    er_r += (0.8 * r + 0.2 * l) * g * (1.0 + pan) * 0.5;
                }
                let mut level = x[0].abs().max(x[1].abs()).max(d[0].abs()).max(d[1].abs());
                let mut outs = [0.0f32; LINES];
                for k in 0..LINES {
                    let m = &mut self.modulation[k];
                    m.offset += m.step;
                    outs[k] = self.lines[k].read(self.line_len[k] + m.offset);
                }
                // Householder: y = x - 2/N * sum(x).
                let sum: f32 = outs.iter().sum::<f32>() * (2.0 / LINES as f32);
                for k in 0..LINES {
                    let v = self.damp[k].lp(outs[k] - sum) * self.feedback[k];
                    let input = if k % 2 == 0 { d[0] } else { -d[1] };
                    let w = v + input * 0.9;
                    level = level.max(w.abs());
                    self.lines[k].push(w);
                }
                let tail_l = outs[0] - outs[2] + outs[4] - outs[6];
                let tail_r = outs[1] - outs[3] + outs[5] - outs[7];
                let mut l = tail_l * 0.7 + er_l * er_level;
                let mut r = tail_r * 0.7 + er_r * er_level;
                if mono.is_none() {
                    l = self.low_cut[0].hp(l);
                    r = self.low_cut[1].hp(r);
                }
                // The slap lines always take the input, so an echo that
                // fades in never replays stale audio; only a live one reads.
                let slap_ms = self.slap_delay.next(self.predelay_coef);
                let mut slap = [0.0f32; 2];
                for ch in 0..2 {
                    let w = if slap_gain > 0.0 {
                        let tap = slap_ms * 0.001 * self.rate + if ch == 1 { slap_spread } else { 0.0 };
                        let echo = self.slap_damp[ch].lp(self.slap[ch].read(tap));
                        slap[ch] = echo * slap_gain;
                        x[ch] + slap[ch] * SLAPBACK_FEEDBACK
                    } else {
                        x[ch]
                    };
                    level = level.max(w.abs());
                    self.slap[ch].push(w);
                }
                quiet = if level > SILENT { 0 } else { quiet + 1 };
                out_l[j] += l * wet + slap[0];
                out_r[j] += r * wet + slap[1];
            }
            self.quiet = quiet;
            i = end;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn energy_after(preset: RoomPreset, from_s: f32) -> f32 {
        let rate = 48_000.0;
        let mut r = Reverb::new(rate);
        r.snap_room(preset.params());
        let mut send = vec![0.0; 96_000];
        send[0] = 1.0;
        let (mut l, mut rr) = (vec![0.0; 96_000], vec![0.0; 96_000]);
        r.process(&send, &mut l, &mut rr);
        let start = (from_s * rate) as usize;
        l[start..].iter().chain(rr[start..].iter()).map(|x| x * x).sum()
    }

    #[test]
    fn a_cave_rings_longer_than_a_room_and_stays_finite() {
        let cave = energy_after(RoomPreset::Cave, 0.8);
        let room = energy_after(RoomPreset::Room, 0.8);
        assert!(cave.is_finite() && room.is_finite());
        assert!(cave > room * 20.0, "cave {cave} room {room}");
    }

    #[test]
    fn dry_is_silent() {
        assert!(energy_after(RoomPreset::Dry, 0.0) < 1.0e-6);
    }

    #[test]
    fn a_slapback_echoes_at_its_delay_repeats_quieter_and_turns_off() {
        let mut room = Reverb::new(48_000.0);
        room.snap_room(RoomPreset::Dry.params());
        room.snap_slapback(SlapbackParams { delay_ms: 20.0, gain: 0.4, damp_hz: 18_000.0 });
        assert_eq!(room.slapback().gain, 0.4);
        let mut send = vec![0.0; 9600];
        send[0] = 1.0;
        let (mut l, mut r) = (vec![0.0; 9600], vec![0.0; 9600]);
        room.process(&send, &mut l, &mut r);
        assert!(l.iter().chain(&r).all(|x| x.is_finite()));
        let first = |v: &[f32]| v.iter().position(|x| x.abs() > 0.01);
        // 20 ms at 48 kHz, the right wall 0.7 ms later.
        assert_eq!(first(&l), Some(960));
        let right = first(&r).unwrap();
        assert!((990..=996).contains(&right), "{right}");
        let peak = |v: &[f32]| v.iter().fold(0.0f32, |a, x| a.max(x.abs()));
        let echo = peak(&l[950..1000]);
        let repeat = peak(&l[1900..1960]);
        assert!(echo > 0.3 && repeat > 0.01 && repeat < echo * 0.5, "{echo} then {repeat}");
        // Off is silent, and garbage parameters read as off.
        for off in [SlapbackParams::OFF, SlapbackParams { delay_ms: f32::NAN, gain: f32::INFINITY, damp_hz: f32::NAN }] {
            room.clear();
            room.snap_slapback(off);
            let (mut l, mut r) = (vec![0.0; 9600], vec![0.0; 9600]);
            room.process(&send, &mut l, &mut r);
            assert!(l.iter().chain(&r).all(|&x| x == 0.0));
        }
        // Turned off with a glide, the echo fades rather than stopping.
        room.snap_slapback(SlapbackParams { delay_ms: 20.0, gain: 0.4, damp_hz: 18_000.0 });
        room.set_slapback(SlapbackParams::OFF);
        let (mut l, mut r) = (vec![0.0; 9600], vec![0.0; 9600]);
        room.process(&send, &mut l, &mut r);
        let fading = peak(&l[950..1000]);
        assert!(fading > 0.1 && fading < echo, "{fading}");
    }

    #[test]
    fn stereo_injection_preserves_pan_until_the_network_scatters_the_tail() {
        let mut room = Reverb::new(16_000.0);
        room.snap_room(RoomParams { er_level: 0.0, predelay_ms: 10.0, ..RoomPreset::Hall.params() });
        for left in [true, false] {
            room.clear();
            let (mut l, mut r) = ([0.0; 2048], [0.0; 2048]);
            if left { l[0] = 1.0; } else { r[0] = 1.0; }
            room.process_stereo(&mut l, &mut r, 1.0, 180.0);
            let (near, far) = if left { (&l, &r) } else { (&r, &l) };
            // Both first arrivals precede 60 ms. A crossfeed through the
            // matrix takes two lines plus the pre-delay, about 77 ms.
            assert_eq!(near[0], 1.0);
            assert!(near[1..600].iter().all(|&x| x == 0.0));
            assert!(near[600..960].iter().any(|x| x.abs() > 0.01));
            assert!(far[..960].iter().all(|&x| x == 0.0));
            assert!(far[960..].iter().any(|x| x.abs() > 0.001));
        }
    }

    #[test]
    fn wet_low_cut_reduces_bass_in_the_tail_and_keeps_the_midrange() {
        let tail = |hz: f32, cut: f32| {
            let mut room = Reverb::new(8192.0);
            room.snap_room(RoomPreset::Hall.params());
            let (mut l, mut r) = ([0.0; 2048], [0.0; 2048]);
            for (i, sample) in l.iter_mut().enumerate() {
                let t = i as f32 / 8192.0;
                *sample = (TAU * hz * t).sin() * (TAU * 2.0 * t).sin().powi(2);
            }
            room.process_stereo(&mut l, &mut r, 1.0, cut);
            l.fill(0.0);
            r.fill(0.0);
            room.process_stereo(&mut l, &mut r, 0.0, cut);
            l.iter().chain(&r).map(|x| x * x).sum::<f32>()
        };
        assert!(tail(64.0, 180.0) < tail(64.0, 20.0) * 0.25);
        assert!(tail(1024.0, 180.0) > tail(1024.0, 20.0) * 0.7);
    }

    #[test]
    fn a_room_change_keeps_its_control_cadence_across_calls() {
        let render = |pass| {
            let mut room = Reverb::new(8192.0);
            room.snap_room(RoomPreset::Room.params());
            let send: Vec<_> = (0..2048).map(|i| if i % 97 == 0 { 0.75 } else { 0.0 }).collect();
            let (mut l, mut r) = (vec![0.0; send.len()], vec![0.0; send.len()]);
            for (start, end) in [(0, 256), (256, send.len())] {
                if start == 256 { room.set_room(RoomPreset::Cave.params()); }
                for i in (start..end).step_by(pass) {
                    let stop = (i + pass).min(end);
                    room.process(&send[i..stop], &mut l[i..stop], &mut r[i..stop]);
                }
            }
            l.into_iter().zip(r).map(|(l, r)| [l.to_bits(), r.to_bits()]).collect::<Vec<_>>()
        };
        let aligned = render(256);
        for pass in [64, 97, 1] {
            for (i, (a, b)) in render(pass).iter().zip(&aligned).enumerate() {
                assert_eq!(a, b, "room at frame {i}, pass {pass}");
            }
        }
        let mut room = Reverb::new(8192.0);
        room.set_room(RoomPreset::Cave.params());
        room.process(&[0.0; 7], &mut [0.0; 7], &mut [0.0; 7]);
        let before = room.decay.value;
        room.clear();
        room.process(&[0.0], &mut [0.0], &mut [0.0]);
        assert!(room.decay.value > before, "clear starts a fresh control interval");
    }

    #[test]
    fn a_mono_send_through_one_side_matches_two_sides_bit_for_bit() {
        let rate = 16_000.0;
        let send: Vec<f32> = (0..6144u32)
            .map(|i| if i % 1500 < 400 { (i.wrapping_mul(2_654_435_761) >> 8) as f32 / 8_388_608.0 - 1.0 } else { 0.0 })
            .collect();
        let render = |sides| {
            let mut room = Reverb::new(rate);
            room.snap_room(RoomPreset::Arena.params());
            room.snap_slapback(SlapbackParams { delay_ms: 30.0, gain: 0.3, damp_hz: 6000.0 });
            let (mut l, mut r) = (vec![0.0; send.len()], vec![0.0; send.len()]);
            for at in (0..send.len()).step_by(256) {
                // No pre-delay (the integer tap), then a glide to another room.
                if at == 2048 { room.snap_room(RoomParams { predelay_ms: 0.0, ..RoomPreset::Hall.params() }); }
                if at == 4096 { room.set_room(RoomPreset::Cave.params()); }
                room.process_inner(Some(&send[at..at + 256]), &mut l[at..at + 256], &mut r[at..at + 256], 1.0, sides);
            }
            l.into_iter().chain(r).map(f32::to_bits).collect::<Vec<_>>()
        };
        let one = render(1);
        assert!(one.iter().any(|&x| f32::from_bits(x).abs() > 1.0e-3), "the room sounds");
        assert!(one == render(2), "one shared pre-delay and diffuser chain is the two identical ones");
    }

    #[test]
    fn a_silent_reverb_sleeps_and_wakes_as_if_it_had_run() {
        let rate = 16_000.0;
        // Three seconds, in whole blocks.
        let gap = 188 * 256;
        let render = |sleeps: bool| {
            let mut room = Reverb::new(rate);
            room.snap_room(RoomPreset::Room.params());
            if !sleeps { room.settle = usize::MAX; }
            let mut send = vec![0.0; gap + 16_000];
            send[0] = 1.0;
            send[gap] = 1.0;
            let (mut l, mut r) = (vec![0.0; send.len()], vec![0.0; send.len()]);
            let mut asleep_before = false;
            for at in (0..send.len()).step_by(256) {
                if at == gap { asleep_before = room.asleep; }
                let end = (at + 256).min(send.len());
                room.process(&send[at..end], &mut l[at..end], &mut r[at..end]);
            }
            (l, r, asleep_before)
        };
        let (l, r, slept) = render(true);
        let (ref_l, ref_r, ran) = render(false);
        assert!(slept && !ran, "the quiet tail sleeps; the reference runs on");
        assert!(l[gap - 4000..gap].iter().chain(&r[gap - 4000..gap]).all(|&x| x == 0.0), "asleep it adds nothing");
        assert!(l[gap..].iter().any(|x| x.abs() > 1.0e-3), "the next sound wakes it");
        let diff = l.iter().chain(&r).zip(ref_l.iter().chain(&ref_r)).fold(0.0f32, |m, (a, b)| m.max((a - b).abs()));
        assert!(diff < 1.0e-5, "only a tail below {SILENT} was cleared: {diff}");
    }

    #[test]
    fn a_dry_room_skips_its_network_and_opens_without_a_click() {
        let mut room = Reverb::new(16_000.0);
        room.snap_room(RoomPreset::Dry.params());
        let send: Vec<f32> = (0..16_000).map(|i| (i as f32 * 0.37).sin() * 0.5).collect();
        let (mut l, mut r) = (vec![0.0; send.len()], vec![0.0; send.len()]);
        room.process(&send[..8000], &mut l[..8000], &mut r[..8000]);
        assert!(room.asleep && l.iter().chain(&r).all(|&x| x == 0.0), "a dry room adds nothing");
        room.set_room(RoomPreset::Hall.params());
        room.process(&send[8000..], &mut l[8000..], &mut r[8000..]);
        assert!(!room.asleep, "an open room wakes to its send");
        let peak = |v: &[f32]| v.iter().fold(0.0f32, |a, x| a.max(x.abs()));
        // Its first tenth of a second against its fifth (the wet glide is 0.8 s).
        let opening = peak(&l[8000..9600]).max(peak(&r[8000..9600]));
        let later = peak(&l[14_400..]).max(peak(&r[14_400..]));
        assert!(later > 1.0e-3 && opening < later * 0.5, "the return fades in: {opening} then {later}");
    }
}

