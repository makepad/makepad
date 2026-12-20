//! Hearing a score as data, for an AI that cannot listen: levels and sound measurements per node,
//! the master's spectrum in octave bands with a verdict, onsets on the
//! sixteenth grid, and the notes each loop played. Measured on an offline
//! render, which is exactly what plays live.

use crate::build::Samples;
use crate::compose::Played;
use crate::model;
use crate::palette::{measure, Features};
use crate::player::Player;
use crate::render::{render_loaded, RenderOpts};
use crate::theory;
use makepad_audio_engine::{schedule::SPAN, CHUNK};
use makepad_audio_picture::{composite_rgba, mono};
use makepad_audio_synth::dsp::{Filter, FilterMode};
use makepad_flow::live::plan::qualified;
use std::collections::HashMap;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Level {
    pub peak_db: f32,
    pub rms_db: f32,
    /// The first sounding part of a loop or effect in the listened window.
    pub measured: Option<Features>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Heard {
    pub plan_notes: Vec<String>,
    pub from_bar: u32,
    pub bars: u32,
    pub latency: u64,
    pub bpm: f64,
    pub beats_per_bar: f64,
    pub master: Level,
    /// Per loop and FX, in document order.
    pub nodes: Vec<(String, Level)>,
    pub probes: crate::render::ProbeRanges,
    /// Octave band centre (Hz) and its level relative to the loudest band.
    pub bands: Vec<(f32, f32)>,
    pub balance: Vec<String>,
    /// Per bar, the sixteenths with an onset (`x`) or not (`.`).
    pub onsets: Vec<String>,
    /// Per loop: (beat within the window, note name or drum, velocity).
    pub notes: Vec<(String, Vec<(f64, String, f32)>)>,
    /// Per bar of the window: the master's RMS (dBFS) and brightness (the
    /// octave bands' energy centroid, Hz): how a held control moved it.
    pub per_bar: Vec<(f32, f32)>,
    /// The master's side level against its mid (dB): 0 is as wide as it is
    /// loud, [`MONO_DB`] is mono. Over the window, and per bar.
    pub width_db: f32,
    pub per_bar_width: Vec<f32>,
    /// What each loop puts on the master bus, after its inserts.
    pub loop_mix: Vec<LoopMix>,
    /// How hard the window drives the master limiter: the most it has to take
    /// off (dB), and the share of the window where that is over 3 dB.
    pub limit_db: f32,
    pub limit_share: f32,
    pub clashes: Vec<Clash>,
    pub warnings: Vec<String>,
}

/// A loop's level where it sounds, against the bus and against the kick.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LoopMix {
    pub name: String,
    pub vs_master_db: f32,
    pub vs_kick_db: Option<f32>,
}

/// Two notes that grind: a semitone or a minor ninth apart, or a note a
/// flat ninth (any octave) over the bass.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Clash {
    /// In beats from the score's start, and how long both sound.
    pub beat: f64,
    pub beats: f64,
    pub loop_a: String,
    pub loop_b: String,
    pub note_a: f32,
    pub note_b: f32,
}

pub const BANDS: [f32; 10] = [31.5, 63.0, 125.0, 250.0, 500.0, 1000.0, 2000.0, 4000.0, 8000.0, 16000.0];

/// A modern mix's tilt over [`BANDS`], dB under its loudest band.
pub const TILT: [f32; 10] = [-6.0, 0.0, -1.5, -4.0, -6.0, -8.0, -10.0, -12.0, -14.5, -21.0];

/// How far under [`TILT`] a top band may sit before the mix reads dark.
pub const DARK_GRACE_DB: f32 = 3.0;

/// The width reading of a mono signal.
pub const MONO_DB: f32 = -60.0;

/// The side level against the mid level of a stereo pair, dB.
pub fn width_db(left: &[f32], right: &[f32]) -> f32 {
    let (mut mid, mut side) = (0.0f64, 0.0f64);
    for (l, r) in left.iter().zip(right) {
        mid += ((l + r) as f64).powi(2);
        side += ((l - r) as f64).powi(2);
    }
    if side <= 0.0 { MONO_DB } else { ((10.0 * (side / mid.max(1e-20)).log10()) as f32).clamp(MONO_DB, -MONO_DB) }
}

/// Each bar's level (dBFS) and brightness (the octave bands' energy
/// centroid, Hz). A last piece under half a bar is left out.
pub fn bar_tone(mono: &[f32], rate: f32, bar_frames: usize) -> Vec<(f32, f32)> {
    mono.chunks(bar_frames.max(1)).filter(|c| c.len() * 2 > bar_frames).map(|chunk| {
        let rms = (chunk.iter().map(|x| (x * x) as f64).sum::<f64>() / chunk.len() as f64).sqrt() as f32;
        let (mut weighted, mut total) = (0.0f64, 0.0f64);
        for hz in BANDS.iter().copied().filter(|hz| *hz < rate * 0.45) {
            let mut filter = Filter::new(FilterMode::Bandpass);
            filter.set(hz, 1.41, rate);
            let e: f64 = chunk.iter().map(|x| {
                let y = filter.process(*x);
                (y * y) as f64
            }).sum();
            weighted += e * hz as f64;
            total += e;
        }
        let centroid = if total > 1e-12 { (weighted / total) as f32 } else { 0.0 };
        (db(rms), centroid)
    }).collect()
}

/// A bass line: named one, or its notes sit below D3 (the median).
pub fn is_bass_line(name: &str, notes: impl Iterator<Item = f32>) -> bool {
    let name = name.to_lowercase();
    if name.contains("bass") || name.contains("sub") || name.contains("808") {
        return true;
    }
    let mut notes: Vec<f32> = notes.collect();
    notes.sort_by(f32::total_cmp);
    notes.get(notes.len() / 2).is_some_and(|n| *n < 50.0)
}

/// The clashing pairs of pitched notes that sound together for a quarter
/// beat or more, in time order. `is_bass` names the bass loops.
pub fn clashes(played: &[&Played], is_bass: &dyn Fn(&str) -> bool) -> Vec<Clash> {
    let mut sorted: Vec<&Played> = played.iter().copied().filter(|p| !p.hit).collect();
    sorted.sort_by(|a, b| a.beat.total_cmp(&b.beat));
    let mut out = Vec::new();
    for (i, a) in sorted.iter().enumerate() {
        let a_end = a.beat + a.dur as f64;
        for b in sorted[i + 1..].iter().take_while(|b| b.beat < a_end) {
            // One loop's own notes only meet in a chord, not in a slur.
            if b.loop_name == a.loop_name && (b.beat - a.beat).abs() > 1e-6 {
                continue;
            }
            let beats = a_end.min(b.beat + b.dur as f64) - b.beat;
            if beats < 0.25 {
                continue;
            }
            let (low, high) = if a.note <= b.note { (*a, *b) } else { (*b, *a) };
            let apart = (high.note - low.note).round() as i32;
            let grinds = match apart {
                1 => low.note >= 36.0 && low.note < 84.0,
                13 => low.note >= 36.0 && low.note < 72.0,
                _ => false,
            };
            let over_bass = apart % 12 == 1 && is_bass(&low.loop_name) && !is_bass(&high.loop_name);
            if grinds || over_bass {
                out.push(Clash { beat: b.beat, beats, loop_a: low.loop_name.clone(), loop_b: high.loop_name.clone(), note_a: low.note, note_b: high.note });
            }
        }
    }
    out
}

/// A signal's level where it sounds: the RMS of its 10 ms blocks within
/// 40 dB of its loudest one, so a sparse part is not averaged with silence.
#[derive(Clone, Debug, Default)]
pub struct ActiveLevel {
    blocks: Vec<f64>,
    energy: f64,
    frames: usize,
}

impl ActiveLevel {
    const BLOCK: usize = 480;

    pub fn push(&mut self, l: f32, r: f32) {
        self.energy += ((l * l + r * r) * 0.5) as f64;
        self.frames += 1;
        if self.frames == Self::BLOCK {
            self.blocks.push(self.energy / Self::BLOCK as f64);
            (self.energy, self.frames) = (0.0, 0);
        }
    }

    /// dBFS; -180 when nothing sounded.
    pub fn db(&self) -> f32 {
        let last = (self.frames > 0).then(|| self.energy / self.frames as f64);
        let all = || self.blocks.iter().copied().chain(last);
        let floor = all().fold(0.0f64, f64::max) * 1e-4;
        let (sum, count) = all().filter(|e| *e > floor).fold((0.0, 0usize), |(s, n), e| (s + e, n + 1));
        db((sum / count.max(1) as f64).sqrt() as f32)
    }
}

/// Splits the master bus of one live render into groups of loops, pass by
/// pass, from the player's own wiring. A node fed by one group alone is that
/// group's (its output as it is: ducked, filtered, echoed). Where groups
/// meet, a gain stage (Duck, Comp, Bus) scales each group's part by what it
/// did to their sum; any other shared effect leaves the parts dry, and its
/// wet sound belongs to no group.
pub struct BusTap {
    loops: Vec<(String, usize)>,
    sends: Vec<String>,
    groups: usize,
    nodes: Vec<TapNode>,
    /// Frames the bus runs behind the score's time.
    delay: i64,
    pass: BusPass,
}

struct TapNode {
    /// Its output's arena offset.
    span: usize,
    /// The nodes it sums, and whether each is an aux send (a parallel copy).
    inputs: Vec<(usize, bool)>,
    /// The one group all of it comes from.
    group: Option<usize>,
    gain_stage: bool,
    parts: Vec<[Vec<f32>; 2]>,
}

/// One pass of [`BusTap`].
#[derive(Default)]
pub struct BusPass {
    /// The score frame of the first sample (negative while latency fills).
    pub at: i64,
    pub frames: usize,
    /// Per group, left and right, before the master gain and limiter.
    pub parts: Vec<[Vec<f32>; 2]>,
    /// The whole bus, the same way.
    pub bus: [Vec<f32>; 2],
}

fn silent() -> [Vec<f32>; 2] {
    [vec![0.0; CHUNK], vec![0.0; CHUNK]]
}

impl BusTap {
    /// `loops` names each loop's group, below `groups`.
    pub fn new(doc: &model::ScoreDoc, loops: &[(String, usize)], groups: usize) -> BusTap {
        let mut all = loops.to_vec();
        for l in &doc.loops {
            if let Some(&(_, group)) = loops.iter().find(|(name, _)| *name == l.name) {
                all.extend((1..=l.scopes.len()).map(|k| (model::scope_play(&l.name, k), group)));
            }
        }
        let sends = doc.loops.iter().flat_map(|l| l.sends.iter().map(move |(fx, _)| format!("{}_send_{fx}", l.name))).collect();
        BusTap { loops: all, sends, groups, nodes: Vec::new(), delay: 0, pass: BusPass::default() }
    }

    /// The nodes the master hears, each after what it sums.
    fn plan(&mut self, instance: &Player) {
        let prefix = format!("{}/", instance.name);
        let master = format!("{prefix}master");
        let live: HashMap<&str, _> = instance.slice.nodes.iter().map(|n| (n.id.as_str(), n)).collect();
        let feeds = |id: &str| -> Vec<String> {
            live.get(id).and_then(|n| n.inputs.iter().find(|i| i.port == "audio"))
                .map_or(Vec::new(), |i| i.sources.iter().map(|s| qualified(&s.from.node)).collect())
        };
        let mut index: HashMap<String, usize> = HashMap::new();
        // Per planned node: the groups it hears (None: a loop in no group).
        let mut heard: Vec<Vec<Option<usize>>> = Vec::new();
        let mut stack = vec![(master.clone(), false)];
        while let Some((id, ready)) = stack.pop() {
            if index.contains_key(&id) {
                continue;
            }
            let name = id.strip_prefix(&prefix).unwrap_or(&id);
            let source = self.loops.iter().find(|(l, _)| l == name).map(|(_, g)| *g);
            let inputs = if source.is_some() { Vec::new() } else { feeds(&id) };
            if !ready && !inputs.is_empty() {
                stack.push((id.clone(), true));
                stack.extend(inputs.into_iter().map(|i| (i, false)));
                continue;
            }
            let Some(&span) = instance.layout.audio_probes.get(&format!("{id}.audio")) else { continue };
            let inputs: Vec<(usize, bool)> = inputs.iter().filter_map(|i| {
                let send = self.sends.iter().any(|s| i.strip_prefix(&prefix) == Some(s.as_str()));
                index.get(i).map(|&n| (n, send))
            }).collect();
            let mut groups: Vec<Option<usize>> = inputs.iter().flat_map(|(n, _)| heard[*n].iter().copied()).collect();
            if inputs.is_empty() {
                groups.push(source);
            }
            groups.sort();
            groups.dedup();
            let group = match groups[..] {
                [one] if id != master => one,
                _ => None,
            };
            let gain_stage = live.get(id.as_str()).is_some_and(|n| matches!(n.type_name.as_str(), "Duck" | "Comp" | "Bus" | "Limiter"));
            index.insert(id, self.nodes.len());
            heard.push(groups);
            self.nodes.push(TapNode { span: span as usize * SPAN, inputs, group, gain_stage, parts: (0..self.groups).map(|_| silent()).collect() });
        }
        self.delay = instance.layout.nodes.iter().find(|n| n.id == master).map_or(0, |n| n.l_in as i64);
        self.pass.parts = (0..self.groups).map(|_| silent()).collect();
        self.pass.bus = silent();
    }

    /// Call from a render's observer with what it was given.
    pub fn observe(&mut self, frame: usize, instance: &Player) -> &BusPass {
        if self.nodes.is_empty() {
            self.plan(instance);
        }
        let n = (instance.schedule.last_frames as usize).min(CHUNK);
        let arena = &instance.schedule.arena;
        self.pass.at = frame as i64 - n as i64 - self.delay;
        self.pass.frames = n;
        // The master is planned last; it is the bus, not a node of its own.
        let count = self.nodes.len().saturating_sub(1);
        for at in 0..count {
            let (done, rest) = self.nodes.split_at_mut(at);
            let node = &mut rest[0];
            let out = &arena[node.span..][..SPAN];
            for part in &mut node.parts {
                part.iter_mut().for_each(|c| c[..n].fill(0.0));
            }
            if let Some(group) = node.group {
                node.parts[group][0][..n].copy_from_slice(&out[..n]);
                node.parts[group][1][..n].copy_from_slice(&out[CHUNK..CHUNK + n]);
                continue;
            }
            for channel in 0..2 {
                for i in 0..n {
                    let k = channel * CHUNK + i;
                    let gain = if node.gain_stage {
                        let sum: f32 = node.inputs.iter().map(|(from, _)| arena[done[*from].span + k]).sum();
                        if sum.abs() > 1e-7 { (out[k] / sum).clamp(0.0, 8.0) } else { 1.0 }
                    } else {
                        1.0
                    };
                    for (group, part) in node.parts.iter_mut().enumerate() {
                        part[channel][i] = gain * node.inputs.iter().filter(|(_, send)| !send).map(|(from, _)| done[*from].parts[group][channel][i]).sum::<f32>();
                    }
                }
            }
        }
        if let Some((master, done)) = self.nodes.split_last() {
            for channel in 0..2 {
                for i in 0..n {
                    let k = channel * CHUNK + i;
                    self.pass.bus[channel][i] = master.inputs.iter().map(|(from, _)| arena[done[*from].span + k]).sum();
                    for (group, part) in self.pass.parts.iter_mut().enumerate() {
                        part[channel][i] = master.inputs.iter().map(|(from, _)| done[*from].parts[group][channel][i]).sum();
                    }
                }
            }
        }
        &self.pass
    }
}

/// The picture of [`render_audio_picture_png`], in pixels.
pub const PICTURE_SIZE: (usize, usize) = (1024, 512);

/// The frequency guides drawn across the picture's spectrogram, which spans
/// 35 Hz to 11 kHz on a log scale.
pub const PICTURE_GUIDES_HZ: [f32; 5] = [63.0, 250.0, 1000.0, 4000.0, 10_000.0];

/// The pixel row of `hz` in a spectrogram `height` rows tall.
fn picture_row(hz: f32, rate: f32, height: usize) -> usize {
    let (bottom, top) = (35.0f32, 11_000.0f32.min(rate * 0.5));
    let row = ((hz / bottom).ln() / (top / bottom).ln() * height as f32) as usize;
    height - 1 - row.min(height - 1)
}

/// Sound as a picture a model can look at: a log-frequency spectrogram over
/// a waveform strip, dashed guides at [`PICTURE_GUIDES_HZ`], a tick at each
/// bar (from the first sample) and a full-height line where each section
/// starts (`sections`: beat and name, at a steady `bpm`). PNG bytes; `None`
/// for silence or less than 4096 frames.
pub fn render_audio_picture_png(left: &[f32], right: &[f32], rate: f32, sections: &[(f64, String)], bpm: f64, beats_per_bar: f64) -> Option<Vec<u8>> {
    let (w, h) = PICTURE_SIZE;
    let frames: Vec<(f32, f32)> = left.iter().copied().zip(right.iter().copied()).collect();
    let samples = mono(&frames);
    let (mut rgba, regions) = composite_rgba(&samples, rate.round() as u32, w, h)?;
    let spectrum = regions.fft.3 as usize;
    let mut blend = |x: usize, y: usize, alpha: f32| {
        for c in &mut rgba[(y * w + x) * 4..][..3] {
            *c = (*c as f32 + (255.0 - *c as f32) * alpha) as u8;
        }
    };
    for hz in PICTURE_GUIDES_HZ {
        let y = picture_row(hz, rate, spectrum);
        for x in (0..w).filter(|x| x % 8 < 3) {
            blend(x, y, 0.35);
        }
    }
    // Spectrogram columns are windows of 4096 frames spread from the first
    // sample to the last; the wave strip is plainly linear.
    let stride = ((samples.len() - 4096) as f64 / (w - 1) as f64).max(1.0);
    let mut line = |beat: f64, section: bool| {
        let at = beat * 60.0 / bpm * rate as f64;
        if at < 0.0 || at >= samples.len() as f64 {
            return;
        }
        let x = (((at - 2048.0) / stride).round().max(0.0) as usize).min(w - 1);
        if section {
            (0..spectrum).filter(|y| y % 4 < 3).for_each(|y| blend(x, y, 0.55));
        } else {
            (0..10).for_each(|y| blend(x, y, 0.6));
        }
        let x = ((at / samples.len() as f64 * w as f64) as usize).min(w - 1);
        (spectrum..h).for_each(|y| blend(x, y, if section { 0.7 } else { 0.3 }));
    };
    let beats = samples.len() as f64 / rate as f64 * bpm / 60.0;
    // Bars closer than 4 pixels would paint the top edge solid.
    if beats_per_bar > 0.0 && beats / beats_per_bar <= (w / 4) as f64 {
        (0..(beats / beats_per_bar).ceil() as usize).for_each(|bar| line(bar as f64 * beats_per_bar, false));
    }
    sections.iter().for_each(|(beat, _)| line(*beat, true));
    Some(png_rgb(w, h, &rgba))
}

/// An 8-bit RGB PNG of RGBA pixels (the alpha is dropped).
fn png_rgb(w: usize, h: usize, rgba: &[u8]) -> Vec<u8> {
    let mut raw = Vec::with_capacity(h * (w * 3 + 1));
    for row in rgba.chunks_exact(w * 4) {
        raw.push(0); // no filter
        row.chunks_exact(4).for_each(|px| raw.extend_from_slice(&px[..3]));
    }
    let mut out = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    let mut header = Vec::with_capacity(13);
    header.extend_from_slice(&(w as u32).to_be_bytes());
    header.extend_from_slice(&(h as u32).to_be_bytes());
    header.extend_from_slice(&[8, 2, 0, 0, 0]); // 8-bit RGB, deflate, no interlace
    for (kind, data) in [(b"IHDR", header), (b"IDAT", makepad_fast_inflate::zlib_compress(&raw, 6)), (b"IEND", Vec::new())] {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        let start = out.len();
        out.extend_from_slice(kind);
        out.extend_from_slice(&data);
        let crc = makepad_fast_inflate::crc32(&out[start..]);
        out.extend_from_slice(&crc.to_be_bytes());
    }
    out
}

// The catalogue measures a note over three seconds. Four leaves room for its tail
// while keeping a long listen from storing the whole window for every node.
const NODE_CAPTURE_SECONDS: usize = 4;
const SOUNDING_PEAK: f32 = 0.001; // -60 dBFS

#[derive(Default)]
struct NodeCapture {
    peak_probe: Option<u16>,
    audio_span: Option<u16>,
    peak: f32,
    sum: f64,
    chunks: usize,
    mono: Vec<f32>,
}

fn db(x: f32) -> f32 {
    if x <= 1e-9 { -180.0 } else { 20.0 * x.log10() }
}

fn round1(x: f32) -> f32 {
    (x * 10.0).round() / 10.0
}

/// Hear bars `from_bar..from_bar + bars` with Clock `params` set and
/// fields `held` live from their moments ([`crate::held`]).
pub fn listen(source: &str, from_bar: u32, bars: u32, params: Vec<(String, f32)>, held: Vec<crate::held::Held>, samples: &dyn Samples, control: &crate::PrepareControl) -> Result<Heard, crate::LoadError> {
    let loaded = model::load_controlled(source, control)?;
    listen_loaded(loaded, from_bar, bars, params, held, samples, control)
}

/// Hear the requested bars using the completed load's document, programs and VM.
pub fn listen_loaded(loaded: model::Loaded, from_bar: u32, bars: u32, params: Vec<(String, f32)>, held: Vec<crate::held::Held>, samples: &dyn Samples, control: &crate::PrepareControl) -> Result<Heard, crate::LoadError> {
    if control.is_cancelled() { return Err(crate::LoadError::Cancelled); }
    let doc = loaded.doc.clone();
    let beats_per_bar = doc.beats_per_bar();
    let bpm = doc.clock.bpm;
    let seconds_per_beat = 60.0 / bpm;
    let bars = bars.clamp(1, 64);
    let start_s = from_bar as f64 * beats_per_bar * seconds_per_beat;
    let end_s = (from_bar + bars) as f64 * beats_per_bar * seconds_per_beat;
    let rate = 48_000.0f32;
    let (w0, w1) = ((start_s * rate as f64) as usize, (end_s * rate as f64) as usize);
    let mut nodes: Vec<_> = doc.loops.iter().map(|l| &l.name).chain(doc.fx.iter().map(|f| &f.name))
        .map(|name| (name, NodeCapture::default())).collect();
    let max_frames = NODE_CAPTURE_SECONDS * rate as usize;
    let opts = RenderOpts { rate, seconds: Some(end_s), seed: None, params, start: None, held };
    let each: Vec<(String, usize)> = doc.loops.iter().enumerate().map(|(i, l)| (l.name.clone(), i)).collect();
    let mut tap = BusTap::new(&doc, &each, each.len());
    let mut levels_of = vec![ActiveLevel::default(); each.len()];
    let mut bus = ActiveLevel::default();
    let ceiling = 10f32.powf(doc.ceiling / 20.0);
    // Per 10 ms of bus, its loudest sample as the limiter gets it.
    let (mut drive, mut block_peak, mut block_frames) = (Vec::new(), 0.0f32, 0usize);
    let rendered = render_loaded(loaded, &opts, samples, control, &mut |frame, instance| {
        let pass = tap.observe(frame, instance);
        for i in 0..pass.frames {
            let at = pass.at + i as i64;
            if at < w0 as i64 || at >= w1 as i64 {
                continue;
            }
            bus.push(pass.bus[0][i], pass.bus[1][i]);
            for (level, part) in levels_of.iter_mut().zip(&pass.parts) {
                level.push(part[0][i], part[1][i]);
            }
            block_peak = block_peak.max(pass.bus[0][i].abs()).max(pass.bus[1][i].abs());
            block_frames += 1;
            if block_frames == ActiveLevel::BLOCK {
                drive.push(block_peak);
                (block_peak, block_frames) = (0.0, 0);
            }
        }
        let chunk_start = frame - instance.schedule.last_frames as usize;
        if chunk_start == 0 {
            for (name, node) in &mut nodes {
                let id = format!("{}/{name}", instance.name);
                node.peak_probe = instance.layout.probes.get(&format!("{id}.peak")).copied();
                node.audio_span = instance.layout.audio_probes.get(&format!("{id}.audio")).copied();
            }
        }
        if frame <= w0 || frame > w1 + CHUNK {
            return;
        }
        let start = chunk_start.max(w0);
        let end = frame.min(w1);
        for (_, node) in &mut nodes {
            let Some(probe) = node.peak_probe else { continue };
            let peak = instance.schedule.probes[probe as usize];
            node.peak = node.peak.max(peak);
            node.sum += (peak * peak * 0.5) as f64;
            node.chunks += 1;

            if start >= end || node.mono.len() == max_frames || (node.mono.is_empty() && peak <= SOUNDING_PEAK) {
                continue;
            }
            let Some(span) = node.audio_span else { continue };
            let count = (end - start).min(max_frames - node.mono.len());
            let offset = span as usize * SPAN + (start - chunk_start);
            let left = &instance.schedule.arena[offset..offset + count];
            let right = &instance.schedule.arena[offset + CHUNK..offset + CHUNK + count];
            if node.mono.is_empty() {
                // The meter holds earlier peaks. Only sound inside the window starts a capture.
                if !left.iter().chain(right).any(|x| x.abs() > SOUNDING_PEAK) {
                    continue;
                }
                node.mono = Vec::with_capacity((w1 - start).min(max_frames));
            }
            node.mono.extend(left.iter().zip(right).map(|(l, r)| (l + r) * 0.5));
        }
    })?;
    let w1 = w1.min(rendered.left.len());
    let w0 = w0.min(w1);
    let mono: Vec<f32> = rendered.left[w0..w1].iter().zip(&rendered.right[w0..w1]).map(|(a, b)| (a + b) * 0.5).collect();
    let mut heard = Heard { plan_notes: rendered.plan_notes, from_bar, bars, bpm, beats_per_bar, latency: rendered.latency, probes: rendered.probes, ..Heard::default() };
    let (mut peak, mut ms) = (0.0f32, 0.0f64);
    for (l, r) in rendered.left[w0..w1].iter().zip(&rendered.right[w0..w1]) {
        peak = peak.max(l.abs()).max(r.abs());
        ms += ((l * l + r * r) * 0.5) as f64;
    }
    let rms = (ms / mono.len().max(1) as f64).sqrt() as f32;
    heard.master = Level { peak_db: round1(db(peak)), rms_db: round1(db(rms)), measured: None };
    for (name, node) in nodes {
        let measured = (!node.mono.is_empty()).then(|| measure(&node.mono, &node.mono, rate));
        heard.nodes.push((name.clone(), Level {
            peak_db: round1(db(node.peak)),
            rms_db: round1(db((node.sum / node.chunks.max(1) as f64).sqrt() as f32)),
            measured,
        }));
    }
    // Octave bands: a band-pass per centre, the RMS of each.
    heard.width_db = round1(width_db(&rendered.left[w0..w1], &rendered.right[w0..w1]));
    let over: Vec<f32> = drive.iter().map(|p| db(p * doc.master / ceiling)).collect();
    heard.limit_db = round1(over.iter().copied().fold(0.0, f32::max));
    heard.limit_share = (over.iter().filter(|o| **o > 3.0).count() as f32 / over.len().max(1) as f32 * 100.0).round() / 100.0;
    let mut levels = Vec::new();
    for hz in BANDS {
        if hz >= rate * 0.45 {
            continue;
        }
        let mut filter = Filter::new(FilterMode::Bandpass);
        filter.set(hz, 1.41, rate);
        let e: f64 = mono.iter().map(|x| {
            let y = filter.process(*x);
            (y * y) as f64
        }).sum();
        levels.push((hz, db((e / mono.len().max(1) as f64).sqrt() as f32)));
    }
    // Each bar: its level, the bands' energy centroid and its width.
    let bar_frames = ((beats_per_bar * seconds_per_beat) * rate as f64) as usize;
    heard.per_bar = bar_tone(&mono, rate, bar_frames).into_iter().map(|(rms, centroid)| (round1(rms), centroid.round())).collect();
    heard.per_bar_width = rendered.left[w0..w1].chunks(bar_frames.max(1)).zip(rendered.right[w0..w1].chunks(bar_frames.max(1)))
        .take(heard.per_bar.len()).map(|(l, r)| round1(width_db(l, r))).collect();
    let top = levels.iter().map(|(_, l)| *l).fold(-180.0f32, f32::max);
    heard.bands = levels.iter().map(|(hz, l)| (*hz, round1(l - top))).collect();
    let band = |hz: f32| heard.bands.iter().find(|(h, _)| *h == hz).map_or(-60.0, |(_, l)| *l);
    let low = band(63.0).max(band(31.5));
    let lowmid = band(250.0).max(band(500.0));
    let presence = band(2000.0).max(band(4000.0));
    let air = band(8000.0).max(band(16000.0));
    if heard.master.rms_db < -50.0 {
        heard.balance.push("silent: nothing audible in this window".into());
    } else {
        if low < -24.0 {
            heard.balance.push(format!("thin: little low end (63 Hz band {low:.0} dB below the loudest)"));
        }
        if lowmid > low + 3.0 && lowmid > presence + 9.0 {
            heard.balance.push("muddy: 250-500 Hz dominates; high-pass pads and keys, lower mids".into());
        }
        if presence > -2.0 && presence > low + 6.0 {
            heard.balance.push("harsh: 2-4 kHz leads the mix; soften leads and hats".into());
        }
        if band(8000.0) < TILT[8] - DARK_GRACE_DB && band(16000.0) < TILT[9] - DARK_GRACE_DB {
            heard.balance.push(format!("dull: 8 kHz is {:.0} dB under the loudest band (aim {:.0}); open filters or add hats/air", -air, TILT[8]));
        }
        if heard.balance.is_empty() {
            heard.balance.push("balanced".into());
        }
    }
    // The 4x true-peak limiter reserves headroom under the ceiling, so pre-limiter drive detects clamping too.
    if peak >= ceiling * 0.99 || heard.limit_db > 0.1 {
        heard.warnings.push(format!("the master reaches the limiter's ceiling ({:.1} dBFS), up to {:.1} dB over it before limiting", doc.ceiling, heard.limit_db));
    }
    if heard.limit_db > 6.0 || heard.limit_share > 0.1 {
        heard.warnings.push(format!("heavy limiting: the bus runs more than 3 dB over the ceiling {:.0}% of the time; lower loop amps or the master", heard.limit_share * 100.0));
    }
    if heard.master.rms_db > -6.0 {
        heard.warnings.push("very loud: RMS above -6 dBFS".into());
    }
    // Onsets: a rise in short-time energy of the high-passed signal.
    let hop = 256usize;
    let mut hp = Filter::new(FilterMode::Highpass);
    hp.set(150.0, 0.707, rate);
    // A little from before the window, so an onset on its first frame rises.
    let pre = w0.min(8 * hop);
    let filtered: Vec<f32> = rendered.left[w0 - pre..w1].iter().zip(&rendered.right[w0 - pre..w1]).map(|(a, b)| hp.process((a + b) * 0.5)).collect();
    // Energy over 1024 frames every 256: long enough that a low note's
    // own cycle does not read as a rise.
    let energies: Vec<f32> = (0..filtered.len() / hop).map(|i| {
        let s = &filtered[i * hop..(i * hop + 4 * hop).min(filtered.len())];
        s.iter().map(|y| y * y).sum::<f32>() / s.len().max(1) as f32
    }).collect();
    let loudest = energies.iter().copied().fold(0.0f32, f32::max);
    let sixteenth_s = seconds_per_beat * 0.25;
    let steps_per_bar = (beats_per_bar * 4.0).round() as usize;
    let mut grid = vec![vec![false; steps_per_bar]; bars as usize];
    let mut last = usize::MAX;
    for i in 4..energies.len() {
        let before = energies[i - 4..i].iter().sum::<f32>() / 4.0;
        if energies[i] > before * 2.5 && energies[i] > loudest * 0.05 && (last == usize::MAX || i - last > 6) {
            last = i;
            // The rise shows once the attack is well inside the window.
            let t = ((i * hop + 3 * hop) as f64 - pre as f64) / rate as f64;
            if t < -sixteenth_s * 0.5 {
                continue;
            }
            let step = (t / sixteenth_s).round().max(0.0) as usize;
            let (bar, at) = (step / steps_per_bar.max(1), step % steps_per_bar.max(1));
            if bar < grid.len() {
                grid[bar][at] = true;
            }
        }
    }
    heard.onsets = grid.iter().map(|bar| bar.iter().map(|on| if *on { 'x' } else { '.' }).collect()).collect();
    let w_beat0 = from_bar as f64 * beats_per_bar;
    let w_beat1 = (from_bar + bars) as f64 * beats_per_bar;
    let inside: Vec<&Played> = rendered.played.iter().filter(|p| p.beat >= w_beat0 - 1e-9 && p.beat < w_beat1).collect();
    let bass: Vec<&str> = doc.loops.iter().map(|l| l.name.as_str())
        .filter(|name| is_bass_line(name, inside.iter().filter(|p| p.loop_name == *name && !p.hit).map(|p| p.note)))
        .collect();
    heard.clashes = clashes(&inside, &|name| bass.contains(&name));
    // The kick: a loop that hits it, one named for it first.
    let kicks = |name: &str| inside.iter().any(|p| p.loop_name == name && p.hit && p.note == 0.0);
    let kick = doc.loops.iter().position(|l| l.name.contains("kick") && kicks(&l.name))
        .or_else(|| doc.loops.iter().position(|l| kicks(&l.name)));
    let kick_db = kick.map(|k| levels_of[k].db()).filter(|db| *db > -90.0);
    heard.loop_mix = doc.loops.iter().zip(&levels_of).filter(|(_, level)| level.db() > -90.0).map(|(l, level)| LoopMix {
        name: l.name.clone(),
        vs_master_db: round1(level.db() - bus.db()),
        vs_kick_db: kick_db.map(|k| round1(level.db() - k)),
    }).collect();
    for l in &doc.loops {
        let notes: Vec<(f64, String, f32)> = rendered.played.iter().filter(|p| p.loop_name == l.name && p.beat >= w_beat0 - 1e-9 && p.beat < w_beat1)
            .map(|p| {
                let name = if p.hit { makepad_score_player::presets::DRUM_SLOTS.get(p.note as usize).copied().unwrap_or("?").to_string() } else { theory::note_name(p.note) };
                (p.beat - w_beat0, name, (p.vel * 100.0).round() / 100.0)
            }).collect();
        if notes.is_empty() {
            heard.warnings.push(format!("loop `{}` played nothing here", l.name));
        }
        heard.notes.push((l.name.clone(), notes));
    }
    if control.is_cancelled() { return Err(crate::LoadError::Cancelled); }
    Ok(heard)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_live_slot_reads_each_generations_probes() {
        let src = "use mod.score.*\nlet clock = Clock{bpm: 120}\nlet kit = Drums{kit: @analog_hybrid}\nlet b = Synth{preset: @sub}\nlet kick = Loop{play: kit hits: \"x...x...x...x...\"}\nlet bass = Loop{play: b beats: 4 code: fn(i) { play(@a1, {dur: 3.5}) sleep(4) }}\nScore{clock kit b kick bass}\n";
        let calls = (0..8).map(|i| format!("probe(p{i}, value)")).collect::<Vec<_>>().join("\n");
        let effect = format!("var tick = int(0)\nfn block() {{\nlet value = if tick == 0 {{ -7 }} elif tick == 4498 {{ 12 }} else {{ (tick % 13) - 6 }}\n{calls}\ntick = tick + 1\n}}\nfn effect(l, r) {{ vec2(l, r) }}");
        let src = src.replace("Score{clock kit b kick bass}", &format!("let meter = ShaderFx{{in: [bass] code: {effect:?}}}\nScore{{clock kit b kick bass meter}}"));
        // A refresh keeps the sounding effect but the new generation has its own ring.
        let slot = crate::node::slot("probe_readback");
        slot.set_source(&src, &crate::PrepareControl::default()).unwrap();
        let mut registry = makepad_flow::document::Registry::with_builtins();
        makepad_audio_engine::nodes::register_nodes(&mut registry).unwrap();
        crate::node::register(&mut registry).unwrap();
        let score = crate::player::live_node(&crate::node::descriptor(), "score".into(),
            &[("score", makepad_flow::Literal::Str(slot.name().into()))], &[]);
        let mut live = makepad_audio_engine::nested::factory(crate::node::TYPE).unwrap()(&score, 48_000, 1, None).unwrap();
        let node_id = format!("{}/meter", slot.name());
        let (mut l, mut r) = ([0.0; CHUNK], [0.0; CHUNK]);
        live.run(&Default::default(), &mut l, &mut r);
        let first = slot.playing();
        slot.refresh().unwrap();
        let (names, records, folded) = slot.probes(&node_id).unwrap();
        assert_eq!((names[0].as_str(), records.len(), records[0].frame, folded), ("p0", 8, 0, 0));
        assert!(slot.probes(&node_id).unwrap().1.is_empty(), "the reader drains the playing generation");
        live.run(&Default::default(), &mut l, &mut r);
        assert_ne!(slot.playing(), first);
        let (_, records, _) = slot.probes(&node_id).unwrap();
        assert_eq!((records.len(), records[0].frame, records[0].last), (8, CHUNK as u32, 1.0));
        slot.pump().unwrap();
    }

    const DUCKED: &str = "use mod.score.*\nlet clock = Clock{bpm: 120}\nlet kit = Drums{kit: @analog_hybrid}\nlet b = Synth{preset: @sub}\nlet kick = Loop{play: kit hits: \"x...x...x...x...\"}\nlet bass = Loop{play: b beats: 4 code: fn(i) { play(@a1, {dur: 3.9}) sleep(4) }}\nlet pump = Duck{in: [bass] key: kick depth: 24 release: 0.2}\nScore{clock kit b kick bass pump}\n";

    fn hear(src: &str, bars: u32) -> Heard {
        listen(src, 0, bars, Vec::new(), Vec::new(), &crate::NoSamples, &crate::PrepareControl::default()).unwrap()
    }

    #[test]
    fn a_loops_level_is_read_after_its_inserts() {
        let bass = |heard: &Heard| heard.loop_mix.iter().find(|l| l.name == "bass").unwrap().vs_kick_db.unwrap();
        let ducked = hear(DUCKED, 1);
        let open = hear(&DUCKED.replace("depth: 24", "depth: 0"), 1);
        assert!(bass(&ducked) < bass(&open) - 3.0, "ducked {:?}, open {:?}", ducked.loop_mix, open.loop_mix);
    }

    #[test]
    fn a_hot_master_is_told_and_a_grinding_note_is_named() {
        let src = "use mod.score.*\nlet clock = Clock{bpm: 120}\nlet s = Synth{preset: @sub}\nlet bass = Loop{play: s beats: 4 amp: 2.0 code: fn(i) { play(@a1, {dur: 3.9}) sleep(4) }}\nlet lead = Loop{play: s beats: 4 amp: 2.0 code: fn(i) { play(@as3, {dur: 3.9}) sleep(4) }}\nScore{clock s bass lead master: 2.0}\n";
        let heard = hear(src, 2);
        assert!(heard.warnings.iter().any(|w| w.contains("limiter's ceiling")), "{:?} {:?}", heard.master, heard.warnings);
        assert!(heard.warnings.iter().any(|w| w.contains("heavy limiting")), "{:?}", heard.warnings);
        assert_eq!((heard.clashes.len(), heard.clashes[0].loop_a.as_str(), heard.clashes[0].loop_b.as_str()), (2, "bass", "lead"), "{:?}", heard.clashes);
        assert_eq!(heard.width_db, MONO_DB);
        assert_eq!(heard.per_bar_width.len(), heard.per_bar.len());
        let json = crate::tools::heard_json(&heard);
        assert_eq!(json.get("clashes").and_then(|c| c.get("total")), Some(&makepad_strict_json::Value::Int(2)), "{}", json.to_json());
    }

    #[test]
    fn a_cut_note_list_says_so() {
        let src = "use mod.score.*\nlet clock = Clock{bpm: 120}\nlet kit = Drums{kit: @analog_hybrid}\nlet hats = Loop{play: kit hits: \"xxxxxxxxxxxxxxxx\"}\nScore{clock kit hats}\n";
        let json = crate::tools::heard_json(&hear(src, 5));
        let cut = json.get("notes_truncated").and_then(|n| n.get("hats")).expect("the cut loop");
        assert_eq!(cut.get("total"), Some(&makepad_strict_json::Value::Int(80)), "{}", json.to_json());
        assert_eq!(json.get("truncated"), Some(&makepad_strict_json::Value::Bool(true)));
    }

    #[test]
    fn the_picture_is_a_png_with_guides_on_their_frequencies() {
        let rate = 48_000.0;
        let tone: Vec<f32> = (0..96_000).map(|i| (i as f32 / rate * 1000.0 * std::f32::consts::TAU).sin() * 0.5).collect();
        let png = render_audio_picture_png(&tone, &tone, rate, &[(0.0, "intro".into()), (2.0, "drop".into())], 120.0, 4.0).unwrap();
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        let be = |at: usize| u32::from_be_bytes(png[at..at + 4].try_into().unwrap()) as usize;
        let (w, h) = (be(16), be(20));
        assert_eq!((w, h), PICTURE_SIZE);
        // IHDR is 25 bytes after the signature; IDAT's data follows its length and name.
        let idat = &png[41..41 + be(33)];
        let raw = makepad_fast_inflate::zlib_decompress_vec(idat).unwrap();
        assert_eq!(raw.len(), h * (w * 3 + 1));
        // The tone's own row is the brightest, and the 1 kHz guide runs on it.
        let spectrum = h - h / 8;
        let bright = |y: usize| raw[y * (w * 3 + 1) + 1 + 500 * 3..][..3].iter().map(|c| *c as u32).sum::<u32>();
        let brightest = (0..spectrum).max_by_key(|y| bright(*y)).unwrap();
        assert!(brightest.abs_diff(picture_row(1000.0, rate, spectrum)) <= 4, "{brightest}");
        assert!(render_audio_picture_png(&[0.0; 8192], &[0.0; 8192], rate, &[], 120.0, 4.0).is_none());
    }

    #[test]
    fn hearing_a_beat_finds_its_kicks_and_its_bass() {
        let src = "use mod.score.*\nlet clock = Clock{bpm: 120}\nlet kit = Drums{kit: @analog_hybrid}\nlet b = Synth{preset: @sub}\nlet kick = Loop{play: kit hits: \"x...x...x...x...\"}\nlet bass = Loop{play: b beats: 4 code: fn(i) { play(@a1, {dur: 3.5}) sleep(4) }}\nScore{clock kit b kick bass}\n";
        // Eight probes per pass fill the ring before the end of this render.
        // The first value is the minimum, the final spill holds the maximum.
        let calls = (0..8).map(|i| format!("probe(p{i}, value)")).collect::<Vec<_>>().join("\n");
        let effect = format!("var tick = int(0)\nfn block() {{\nlet value = if tick == 0 {{ -7 }} elif tick == 4498 {{ 12 }} else {{ (tick % 13) - 6 }}\n{calls}\ntick = tick + 1\n}}\nfn effect(l, r) {{ vec2(l, r) }}");
        let src = src.replace("Score{clock kit b kick bass}", &format!("let meter = ShaderFx{{in: [bass] code: {effect:?}}}\nScore{{clock kit b kick bass meter}}"));
        let heard = listen(&src, 1, 2, Vec::new(), Vec::new(), &crate::NoSamples, &crate::PrepareControl::default()).unwrap();
        let answer = crate::tools::heard_json(&heard);
        let probes = answer.get("probes").and_then(|nodes| nodes.get("meter")).expect("effect probe ranges");
        for i in 0..8 {
            let range = probes.get(&format!("p{i}")).expect("named probe").as_arr().unwrap();
            assert_eq!(range, [-7.0, 12.0, -5.0].map(makepad_strict_json::Value::F64), "probe p{i}");
        }
        assert_eq!(heard.onsets.len(), 2);
        assert_eq!(&heard.onsets[0][..1], "x", "{:?}", heard.onsets);
        assert_eq!(heard.onsets[0].matches('x').count(), 4, "{:?}", heard.onsets);
        assert!(heard.master.rms_db > -40.0 && heard.master.peak_db <= 0.0, "{:?}", heard.master);
        assert!(heard.nodes.iter().all(|(_, l)| l.rms_db > -60.0), "{:?}", heard.nodes);
        let features = |name| heard.nodes.iter().find(|(n, _)| n == name).unwrap().1.measured.unwrap();
        let kick = features("kick");
        let sub = features("bass");
        // The kick starts with a click. The A1 sub puts nearly all its energy below 250 Hz.
        assert!(kick.attack_ms < 25.0, "kick attack: {kick:?}");
        assert!(sub.low > 0.9 && sub.centroid < kick.centroid, "bass {sub:?}, kick {kick:?}");
        assert!(heard.bands.iter().any(|(hz, l)| *hz <= 63.0 && *l > -12.0), "{:?}", heard.bands);
        let bass = &heard.notes.iter().find(|(n, _)| n == "bass").unwrap().1;
        assert_eq!(bass.len(), 2);
        assert_eq!(bass[0].1, "a1");
    }
}
