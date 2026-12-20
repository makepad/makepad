//! Code generators: a loop's part written from a few musical choices, as
//! score code a person can read and keep editing (an arpeggio, a voice-led
//! chord progression, a Euclidean rhythm, ratchets, a bassline, a drum
//! fill, a melodic hook) or the part it has rewritten (transposed, moved
//! into a scale, thinned or filled, humanised, given a velocity curve, set
//! in a groove's pocket). An editor panel's generator widgets call these, preview
//! the result by audition and write it as one edit. Every generator is a
//! pure function of its choices (and of the part it rewrites): a `seed`
//! picks the same "random" order every time.
//!
//! [`GENERATORS`] lists each with its parameters (what a widget draws);
//! [`generate`] answers the field edits on the loop.

use crate::model::ScoreDoc;
use crate::source;
use crate::theory;
use crate::vary::{self, Expression, Note};
use makepad_score_player::presets::DRUM_SLOTS;

/// What a parameter is.
#[derive(Clone, Debug, PartialEq)]
pub enum ParamKind {
    /// One of these names.
    Choice(&'static [&'static str]),
    /// A number in `min..=max` moving by `step`.
    Number { min: f64, max: f64, step: f64 },
    /// A note name (`a2`).
    Note,
    /// Words (`"1 5 6 4"`).
    Text,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Param {
    pub name: &'static str,
    pub kind: ParamKind,
    /// Its value when none is given, as text.
    pub default: &'static str,
}

const fn choice(name: &'static str, options: &'static [&'static str], default: &'static str) -> Param {
    Param { name, kind: ParamKind::Choice(options), default }
}

const fn number(name: &'static str, min: f64, max: f64, step: f64, default: &'static str) -> Param {
    Param { name, kind: ParamKind::Number { min, max, step }, default }
}

const fn note(name: &'static str, default: &'static str) -> Param {
    Param { name, kind: ParamKind::Note, default }
}

const fn text(name: &'static str, default: &'static str) -> Param {
    Param { name, kind: ParamKind::Text, default }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Generator {
    pub name: &'static str,
    pub label: &'static str,
    /// What it does, in a line.
    pub about: &'static str,
    pub params: &'static [Param],
}

/// The arp's own patterns (`makepad_audio_synth::kit::arp`) that step one
/// note at a time, and `reach`: chord tones in the order a player reaches.
const ARP_PATTERNS: [&str; 10] = ["up", "down", "updown", "downup", "converge", "diverge", "thumb", "pinky", "random", "reach"];
const RATES: [&str; 6] = ["1", "2", "3", "4", "6", "8"];
const VOICINGS: [&str; 5] = ["close", "open", "drop2", "spread", "voice_led"];
const RHYTHMS: [&str; 7] = ["whole", "half", "stabs", "pulse", "syncopated", "broken", "pads"];
const CURVES: [&str; 7] = ["flat", "rise", "fall", "accent", "swell", "random", "gentle"];
const GROOVES: [&str; 8] = ["mpc_54", "mpc_58", "mpc_62", "dilla", "laid_back", "bossa", "dnb_shuffle", "house_swing"];
const BASS_STYLES: [&str; 6] = ["offbeat", "rolling", "octave", "syncopated", "sub_glide", "funk"];
const FILL_STYLES: [&str; 5] = ["snare_roll", "tom_cascade", "kick_drop", "ghost_turnaround", "amen_chop"];
const CONTOURS: [&str; 4] = ["arch", "rise", "fall", "call_response"];

pub const GENERATORS: [Generator; 13] = [
    Generator {
        name: "arp",
        label: "Arpeggio",
        about: "an arpeggio over a chord: pattern, rate (steps a beat), octaves, gate, swing, ratchets, a velocity curve",
        params: &[
            note("root", "a2"),
            choice("chord", &theory::CHORD_KINDS, "minor"),
            choice("pattern", &ARP_PATTERNS, "up"),
            choice("rate", &RATES, "4"),
            number("octaves", 1.0, 4.0, 1.0, "2"),
            number("gate", 0.1, 1.0, 0.05, "0.5"),
            number("swing", 0.0, 0.5, 0.01, "0"),
            number("repeats", 1.0, 4.0, 1.0, "1"),
            choice("curve", &CURVES, "accent"),
            number("beats", 1.0, 16.0, 1.0, "4"),
            number("seed", 0.0, 999.0, 1.0, "1"),
        ],
    },
    Generator {
        name: "chords",
        label: "Chord progression",
        about: "a progression on scale degrees in a key, voice-led from chord to chord with no low thirds: chord size, voicing, inversion, rhythm, bars per chord",
        params: &[
            note("root", "c3"),
            choice("scale", &theory::SCALE_KINDS, "minor"),
            text("degrees", "1 6 3 7"),
            choice("size", &["triad", "seventh", "ninth"], "triad"),
            choice("voicing", &VOICINGS, "close"),
            number("inversion", 0.0, 3.0, 1.0, "0"),
            choice("rhythm", &RHYTHMS, "half"),
            number("bars", 1.0, 4.0, 1.0, "1"),
            choice("curve", &CURVES, "gentle"),
            choice("voice_lead", &["on", "off"], "on"),
        ],
    },
    Generator {
        name: "euclid",
        label: "Euclidean rhythm",
        about: "hits spread evenly over steps, rotated; ratchets repeat each hit",
        params: &[
            number("hits", 0.0, 32.0, 1.0, "5"),
            number("steps", 1.0, 32.0, 1.0, "16"),
            number("rotate", 0.0, 31.0, 1.0, "0"),
            choice("rate", &RATES, "4"),
            number("repeats", 1.0, 4.0, 1.0, "1"),
            choice("curve", &CURVES, "accent"),
        ],
    },
    Generator {
        name: "transpose",
        label: "Transpose",
        about: "every note of the part moved by semitones and octaves",
        params: &[number("semitones", -12.0, 12.0, 1.0, "0"), number("octaves", -3.0, 3.0, 1.0, "0")],
    },
    Generator {
        name: "scale",
        label: "Scale",
        about: "every note of the part moved to the nearest note of a scale on a root",
        params: &[note("root", "c4"), choice("scale", &theory::SCALE_KINDS, "minor")],
    },
    Generator {
        name: "density",
        label: "Density",
        about: "a hit pattern thinned (below 0.5, downbeats kept last) or filled (above 0.5, ghost notes between)",
        params: &[number("amount", 0.0, 1.0, 0.05, "0.5"), number("seed", 0.0, 999.0, 1.0, "1")],
    },
    Generator {
        name: "humanize",
        label: "Humanise",
        about: "timing (beats) and velocity nudged, the same every time",
        params: &[number("time", 0.0, 0.05, 0.001, "0.01"), number("vel", 0.0, 0.5, 0.01, "0.1")],
    },
    Generator {
        name: "velocity",
        label: "Velocity curve",
        about: "a hit pattern's velocities shaped over its steps",
        params: &[choice("curve", &CURVES, "accent"), number("amount", 0.0, 1.0, 0.05, "0.6"), number("seed", 0.0, 999.0, 1.0, "1")],
    },
    Generator {
        name: "swing",
        label: "Swing",
        about: "the loop's swing (every second step late)",
        params: &[number("amount", 0.0, 0.5, 0.01, "0.12")],
    },
    Generator {
        name: "groove",
        label: "Groove",
        about: "a drum or melodic loop set in a named pocket: microtiming per step and lane, and its accents",
        params: &[
            choice("template", &GROOVES, "mpc_58"),
            number("amount", 0.0, 1.5, 0.05, "1"),
            number("accent", 0.0, 1.0, 0.05, "1"),
            number("seed", 0.0, 999.0, 1.0, "1"),
        ],
    },
    Generator {
        name: "bass",
        label: "Bassline",
        about: "a bass that follows a progression: roots, fifths, octaves and passing notes in a style, leaving the kick its downbeats",
        params: &[
            note("root", "a1"),
            choice("scale", &theory::SCALE_KINDS, "minor"),
            text("degrees", "1 6 3 7"),
            choice("style", &BASS_STYLES, "offbeat"),
            number("bars", 1.0, 4.0, 1.0, "1"),
            number("seed", 0.0, 999.0, 1.0, "1"),
        ],
    },
    Generator {
        name: "fill",
        label: "Drum fill",
        about: "a one or two bar transition: subdivisions that speed up, rising levels and ghost hits",
        params: &[
            choice("style", &FILL_STYLES, "snare_roll"),
            number("bars", 1.0, 2.0, 1.0, "1"),
            number("intensity", 0.0, 1.0, 0.05, "0.7"),
            number("seed", 0.0, 999.0, 1.0, "1"),
        ],
    },
    Generator {
        name: "hook",
        label: "Hook",
        about: "a melody from a motif: stated, repeated, its tail varied, with rests, chord tones on beats 1 and 3 and one highest note",
        params: &[
            note("root", "c4"),
            choice("scale", &theory::SCALE_KINDS, "minor"),
            text("degrees", "1 6 3 7"),
            choice("bars", &["4", "8"], "8"),
            choice("motif_bars", &["1", "2"], "1"),
            number("density", 0.0, 1.0, 0.05, "0.5"),
            choice("contour", &CONTOURS, "arch"),
            number("seed", 0.0, 999.0, 1.0, "1"),
        ],
    },
];

/// The generator named `name`.
pub fn find(name: &str) -> Option<&'static Generator> {
    GENERATORS.iter().find(|g| g.name == name)
}

/// One field of the loop: set to code text, or removed (`None`).
#[derive(Clone, Debug, PartialEq)]
pub struct FieldEdit {
    pub field: String,
    pub value: Option<String>,
}

fn set(field: &str, value: String) -> FieldEdit {
    FieldEdit { field: field.into(), value: Some(value) }
}

fn remove(field: &str) -> FieldEdit {
    FieldEdit { field: field.into(), value: None }
}

/// A parameter's value: as given, else its default.
struct Args<'a> {
    gen: &'a Generator,
    given: &'a [(String, String)],
}

impl Args<'_> {
    fn text(&self, name: &str) -> String {
        if let Some((_, v)) = self.given.iter().find(|(k, _)| k == name) {
            return v.trim().trim_start_matches('@').trim_matches('"').to_string();
        }
        self.gen.params.iter().find(|p| p.name == name).map_or(String::new(), |p| p.default.to_string())
    }

    fn num(&self, name: &str) -> f64 {
        let value = self.text(name).parse::<f64>().unwrap_or(0.0);
        match self.gen.params.iter().find(|p| p.name == name).map(|p| &p.kind) {
            Some(ParamKind::Number { min, max, step }) => {
                let v = value.clamp(*min, *max);
                if *step >= 1.0 { v.round() } else { v }
            }
            _ => value,
        }
    }

    fn note(&self, name: &str) -> Result<f32, String> {
        let t = self.text(name);
        theory::note_number(&t).ok_or_else(|| format!("`{t}` is not a note"))
    }

    /// The `scale` and the `degrees` of a progression in it.
    fn progression(&self) -> Result<(&'static [i32], Vec<i32>), String> {
        let scale = theory::scale_kind(&self.text("scale")).ok_or("no such scale")?;
        let degrees: Vec<i32> = self.text("degrees").split_whitespace().filter_map(|d| d.parse::<i32>().ok()).filter(|d| (1..=7).contains(d)).collect();
        if degrees.is_empty() {
            return Err("`degrees` are scale degrees 1-7, like \"1 5 6 4\"".into());
        }
        Ok((scale, degrees))
    }
}

/// The note `index` scale steps above `root` (0 is the root; below it too).
fn step_note(root: f32, scale: &[i32], index: i32) -> f32 {
    let n = scale.len() as i32;
    root + (scale[index.rem_euclid(n) as usize] + 12 * index.div_euclid(n)) as f32
}

/// A small deterministic generator (the same seed, the same numbers).
struct Rng(u64);

impl Rng {
    fn new(seed: f64) -> Rng {
        Rng((seed as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xD1B5_4A32_D192_ED03)
    }

    fn next(&mut self) -> f64 {
        // SplitMix64.
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        ((z ^ (z >> 31)) >> 11) as f64 / (1u64 << 53) as f64
    }
}

fn num_text(v: f64) -> String {
    makepad_edit_values::number::fmt_num(v, 3)
}

/// The velocity at step `i` of `n` under a curve.
fn curve(name: &str, i: usize, n: usize, amount: f64, rng: &mut Rng) -> f64 {
    let t = if n > 1 { i as f64 / (n - 1) as f64 } else { 0.0 };
    let shape = match name {
        "rise" => 0.4 + 0.6 * t,
        "fall" => 1.0 - 0.6 * t,
        "accent" => if i % 4 == 0 { 1.0 } else if i % 2 == 0 { 0.75 } else { 0.55 },
        "swell" => 0.45 + 0.55 * (std::f64::consts::PI * t).sin(),
        // A soft swell with the first of each four leaning in.
        "gentle" => 0.7 + 0.12 * (std::f64::consts::PI * t).sin() + if i % 4 == 0 { 0.07 } else { 0.0 },
        "random" => 0.45 + 0.55 * rng.next(),
        _ => 0.8,
    };
    (0.8 + (shape - 0.8) * amount).clamp(0.05, 1.0)
}

fn note_list(notes: &[f32]) -> String {
    format!("[{}]", notes.iter().map(|n| format!("@{}", theory::note_name(*n))).collect::<Vec<_>>().join(" "))
}

/// The edits generator `name` makes on loop `node` of `src` with `given`
/// parameters (others at their defaults).
pub fn generate(src: &str, node: &str, name: &str, given: &[(String, String)]) -> Result<Vec<FieldEdit>, String> {
    let gen = find(name).ok_or_else(|| format!("no generator `{name}` (there are {})", GENERATORS.iter().map(|g| g.name).collect::<Vec<_>>().join(", ")))?;
    let args = Args { gen, given };
    let outline = source::outline(src);
    let ctor = outline.node(node).ok_or_else(|| format!("no node `{node}`"))?;
    if !matches!(ctor.type_name.as_str(), "Loop" | "Stinger") {
        return Err(format!("`{node}` is a {}, not a Loop", ctor.type_name));
    }
    let field = |key: &str| ctor.field(key).map(|f| f.value.text(src).to_string());
    match name {
        "arp" => {
            let root = args.note("root")?;
            let kind = theory::chord_kind(&args.text("chord")).ok_or("no such chord")?;
            let octaves = args.num("octaves") as i32;
            let mut tones: Vec<f32> = Vec::new();
            for o in 0..octaves.max(1) {
                tones.extend(theory::chord(root + 12.0 * o as f32, kind, 0));
            }
            let mut rng = Rng::new(args.num("seed"));
            let order: Vec<f32> = match args.text("pattern").as_str() {
                "random" => {
                    let mut t = tones.clone();
                    for i in (1..t.len()).rev() {
                        let j = (rng.next() * (i + 1) as f64) as usize;
                        t.swap(i, j.min(i));
                    }
                    t
                }
                // Chord tones in the order a player reaches: root, fifth, third, the rest.
                "reach" => {
                    let mut t = tones.clone();
                    t.sort_by_key(|n| (((n - root).rem_euclid(12.0) as i32) * 7 % 12, (*n * 10.0) as i32));
                    t
                }
                // The arp's own step order.
                name => {
                    let pattern = makepad_audio_synth::kit::arp::pattern(name).unwrap_or(0);
                    let mut idx = vec![0u16; tones.len() * 2 + 2];
                    let n = makepad_audio_synth::kit::arp::order(pattern, tones.len(), &mut idx);
                    idx[..n].iter().map(|i| tones[*i as usize]).collect()
                }
            };
            let rate = args.num("rate").max(1.0);
            let repeats = args.num("repeats").max(1.0) as usize;
            let beats = args.num("beats").max(1.0);
            let steps = (beats * rate).round() as usize;
            let gate = args.num("gate");
            let curve_name = args.text("curve");
            let step = 1.0 / rate;
            let vels: Vec<String> = (0..steps).map(|i| num_text((curve(&curve_name, i, steps, 1.0, &mut rng) * 100.0).round() / 100.0)).collect();
            let play = if repeats > 1 {
                format!("for r in 0..{repeats} {{ play(notes[s % {}], {{dur: {} vel: vels[s]}}) sleep({}) }}", order.len(), num_text(step / repeats as f64 * gate), num_text(step / repeats as f64))
            } else {
                format!("play(notes[s % {}], {{dur: {} vel: vels[s]}}) sleep({})", order.len(), num_text(step * gate), num_text(step))
            };
            let code = format!(
                "fn(i) {{\n        let notes = {}\n        let vels = [{}]\n        for s in 0..{steps} {{ {play} }}\n    }}",
                note_list(&order),
                vels.join(" ")
            );
            let mut edits = vec![set("code", code), set("beats", num_text(beats)), remove("hits"), remove("notes")];
            let swing = args.num("swing");
            edits.push(if swing > 0.0 { set("swing", num_text(swing)) } else { remove("swing") });
            Ok(edits)
        }
        "chords" => {
            let root = args.note("root")?;
            let size = match args.text("size").as_str() {
                "seventh" => 4,
                "ninth" => 5,
                _ => 3,
            };
            let (scale, degrees) = args.progression()?;
            let inversion = args.num("inversion") as i32;
            let voicing = args.text("voicing");
            let mut chords: Vec<Vec<f32>> = degrees.iter().map(|d| {
                // Stacked thirds of the scale from the degree.
                let mut notes: Vec<f32> = (0..size).map(|k| step_note(root, scale, d - 1 + 2 * k as i32)).collect();
                for _ in 0..inversion.min(size as i32 - 1) {
                    notes.sort_by(f32::total_cmp);
                    notes[0] += 12.0;
                }
                notes.sort_by(f32::total_cmp);
                match voicing.as_str() {
                    // The second note an octave up.
                    "open" if notes.len() > 2 => notes[1] += 12.0,
                    // The second from the top an octave down.
                    "drop2" if notes.len() > 2 => {
                        let k = notes.len() - 2;
                        notes[k] -= 12.0;
                    }
                    // The root an octave down, the top an octave up.
                    "spread" if notes.len() > 1 => {
                        notes[0] -= 12.0;
                        let last = notes.len() - 1;
                        notes[last] += 12.0;
                    }
                    _ => {}
                }
                notes.sort_by(f32::total_cmp);
                notes
            }).collect();
            if !matches!(args.text("voice_lead").as_str(), "off" | "false" | "0") {
                chords = theory::voice_lead(&chords);
            }
            let bars = args.num("bars").max(1.0);
            let per = 4.0 * bars;
            let every = |step: f64| -> Vec<f64> { (0..(per / step) as usize).map(|h| h as f64 * step).collect() };
            let rhythm = args.text("rhythm");
            let (hits, dur): (Vec<f64>, f64) = match rhythm.as_str() {
                "whole" => (vec![0.0], per * 0.95),
                "pads" => (vec![0.0], per),
                "stabs" => ((0..(per as usize)).filter(|b| b % 2 == 1).map(|b| b as f64 + 0.5).collect(), 0.3),
                "pulse" => (every(0.5), 0.4),
                "broken" => (every(0.5), 0.9),
                "syncopated" => ((0..bars as usize).flat_map(|bar| [0.0, 1.5, 3.0].map(|h| h + 4.0 * bar as f64)).collect(), 0.9),
                _ => (every(2.0), 1.9),
            };
            let mut rng = Rng::new(1.0);
            let curve_name = args.text("curve");
            let n = hits.len();
            let total = n * chords.len();
            let vels: Vec<String> = (0..total).map(|i| num_text((curve(&curve_name, i, total, 1.0, &mut rng) * 100.0).round() / 100.0)).collect();
            let beats = per * chords.len() as f64;
            // The rests before each hit, and after the last to the chord's end.
            let gaps: Vec<String> = hits.iter().enumerate().map(|(k, h)| num_text(h - if k == 0 { 0.0 } else { hits[k - 1] })).collect();
            let tail = per - hits.last().copied().unwrap_or(0.0);
            let what = if rhythm == "broken" { format!("c[k % {size}]") } else { "c".to_string() };
            // A pad swells in.
            let attack = if rhythm == "pads" { " attack: 0.3" } else { "" };
            let code = format!(
                "fn(i) {{\n        let prog = [{}]\n        let gaps = [{}]\n        let vels = [{}]\n        for j in 0..{} {{\n            let c = prog[j]\n            for k in 0..{n} {{ sleep(gaps[k]) play({what}, {{dur: {} vel: vels[j * {n} + k]{attack}}}) }}\n            sleep({})\n        }}\n    }}",
                chords.iter().map(|c| note_list(c)).collect::<Vec<_>>().join(" "),
                gaps.join(" "),
                vels.join(" "),
                chords.len(),
                num_text(dur),
                num_text(tail),
            );
            Ok(vec![set("code", code), set("beats", num_text(beats)), remove("hits"), remove("notes")])
        }
        "groove" => {
            let code = field("code").unwrap_or_default();
            if let Some(call) = ["fx(", "sample(", "sing("].into_iter().find(|call| code.contains(call)) {
                return Err(format!("`{node}` uses {call}), which a written-out groove would lose"));
            }
            // The pocket is set on what the loop plays, which takes running
            // the score: [`apply`] does that, on its caller's control.
            Ok(vec![set(GROOVE, format!("{} {} {} {}", args.text("template"), num_text(args.num("amount")), num_text(args.num("accent")), num_text(args.num("seed"))))])
        }
        "bass" => {
            let root = args.note("root")?;
            let (scale, degrees) = args.progression()?;
            let bars = args.num("bars").max(1.0) as usize;
            let notes = bassline(root, scale, &degrees, &args.text("style"), bars, args.num("seed"));
            Ok(written(notes, (4 * bars * degrees.len()) as f64, true))
        }
        "fill" => {
            let bars = args.num("bars").max(1.0);
            let notes = fill(&args.text("style"), 4.0 * bars, args.num("intensity") as f32, args.num("seed"));
            Ok(written(notes, 4.0 * bars, field("play").is_some()))
        }
        "hook" => {
            let root = args.note("root")?;
            let (scale, degrees) = args.progression()?;
            let bars = if args.text("bars") == "4" { 4 } else { 8 };
            let motif = if args.text("motif_bars") == "2" { 2 } else { 1 };
            let notes = hook(root, scale, &degrees, bars, motif, args.num("density"), &args.text("contour"), args.num("seed"));
            Ok(written(notes, 4.0 * bars as f64, true))
        }
        "euclid" => {
            let steps = args.num("steps").max(1.0) as i32;
            let hits = theory::euclid(args.num("hits") as i32, steps, args.num("rotate") as i32);
            let rate = args.num("rate").max(1.0);
            let repeats = args.num("repeats").max(1.0) as usize;
            let mut rng = Rng::new(1.0);
            let curve_name = args.text("curve");
            let digits: Vec<char> = hits.iter().enumerate().map(|(i, on)| {
                if !*on {
                    return '.';
                }
                let v = curve(&curve_name, i, hits.len(), 1.0, &mut rng);
                if v >= 0.95 { 'X' } else { char::from(b'0' + ((v * 10.0).round().clamp(1.0, 9.0)) as u8) }
            }).collect();
            let step = 1.0 / rate;
            if repeats > 1 {
                // Ratchets: each hit repeated within its step, in code.
                // The drum the loop plays now: its `note`, else the first
                // hit its code makes.
                let drum = field("note").or_else(|| {
                    let code = field("code")?;
                    let at = code.find("hit(@")? + 4;
                    let end = at + code[at..].find(|c: char| !(c.is_alphanumeric() || c == '_' || c == '@'))?;
                    Some(code[at..end].to_string())
                }).unwrap_or_else(|| "@kick".into());
                let pattern: String = digits.iter().collect();
                let code = format!(
                    "fn(i) {{\n        let pat = steps(\"{pattern}\")\n        for s in 0..{} {{\n            let v = pat[s]\n            if v {{ for r in 0..{repeats} {{ hit({drum}, {{amp: v}}) sleep({}) }} }} else {{ sleep({}) }}\n        }}\n    }}",
                    hits.len(),
                    num_text(step / repeats as f64),
                    num_text(step)
                );
                Ok(vec![set("code", code), set("beats", num_text(hits.len() as f64 * step)), remove("hits"), remove("notes")])
            } else {
                let pattern: String = digits.iter().collect();
                Ok(vec![set("hits", format!("{pattern:?}")), set("step", num_text(step)), remove("code"), remove("notes")])
            }
        }
        "transpose" | "scale" => {
            let shift = args.num("semitones") + 12.0 * args.num("octaves");
            let snap = if name == "scale" {
                let root = args.note("root")?;
                let kind = theory::scale_kind(&args.text("scale")).ok_or("no such scale")?.to_vec();
                Some((root, kind))
            } else {
                None
            };
            let move_note = |n: f32| -> f32 {
                match &snap {
                    Some((root, kind)) => {
                        // The nearest scale note (ties go down).
                        let mut best = n;
                        let mut best_d = f32::MAX;
                        for o in -1..=11 {
                            for s in kind {
                                let c = root.rem_euclid(12.0) + (o * 12 + s) as f32;
                                let d = (c - n).abs();
                                if d < best_d - 1e-3 {
                                    best = c;
                                    best_d = d;
                                }
                            }
                        }
                        best
                    }
                    None => n + shift as f32,
                }
            };
            let mut edits = Vec::new();
            let mut written = false;
            for key in ["code", "notes", "note"] {
                if let Some(text) = field(key) {
                    written |= map_notes(&text, &|n| n) != text || text.contains('@');
                    let next = map_notes(&text, &move_note);
                    if next != text {
                        edits.push(set(key, next));
                    }
                }
            }
            if edits.is_empty() {
                return Err(if written { format!("`{node}`'s written notes are already there: nothing moves") } else { format!("`{node}` writes no notes to move (its notes are computed or it plays a drum)") });
            }
            Ok(edits)
        }
        "density" => {
            let hits = field("hits").ok_or_else(|| format!("`{node}` has no hit pattern (`hits:`)"))?;
            let pattern = hits.trim().trim_matches('"');
            let amount = args.num("amount");
            let mut rng = Rng::new(args.num("seed"));
            let chars: Vec<char> = pattern.chars().collect();
            let steps: Vec<usize> = chars.iter().enumerate().filter(|(_, c)| !c.is_whitespace() && **c != '|').map(|(i, _)| i).collect();
            let mut out = chars.clone();
            for (k, &i) in steps.iter().enumerate() {
                let hit = !matches!(chars[i], '.' | '-' | '_');
                let downbeat = k % 4 == 0;
                let r = rng.next();
                if hit && amount < 0.5 && !downbeat && r < (0.5 - amount) * 2.0 {
                    out[i] = '.';
                } else if !hit && amount > 0.5 && r < (amount - 0.5) * 2.0 {
                    out[i] = 'o';
                }
            }
            let next: String = out.into_iter().collect();
            Ok(vec![set("hits", format!("{next:?}"))])
        }
        "velocity" => {
            let hits = field("hits").ok_or_else(|| format!("`{node}` has no hit pattern (`hits:`)"))?;
            let pattern = hits.trim().trim_matches('"');
            let mut rng = Rng::new(args.num("seed"));
            let curve_name = args.text("curve");
            let amount = args.num("amount");
            let n = pattern.chars().filter(|c| !c.is_whitespace() && *c != '|').count();
            let mut k = 0;
            let next: String = pattern.chars().map(|c| {
                if c.is_whitespace() || c == '|' {
                    return c;
                }
                let i = k;
                k += 1;
                if matches!(c, '.' | '-' | '_') {
                    return c;
                }
                let v = curve(&curve_name, i, n, amount, &mut rng);
                if v >= 0.95 { 'X' } else { char::from(b'0' + ((v * 10.0).round().clamp(1.0, 9.0)) as u8) }
            }).collect();
            Ok(vec![set("hits", format!("{next:?}"))])
        }
        "humanize" => Ok(vec![set("humanize", format!("{{time: {} vel: {}}}", num_text(args.num("time")), num_text(args.num("vel"))))]),
        "swing" => {
            let amount = args.num("amount");
            Ok(vec![if amount > 0.0 { set("swing", num_text(amount)) } else { remove("swing") }])
        }
        _ => Err(format!("no generator `{name}`")),
    }
}

/// The edit `generate` answers for a groove: its choices, not a loop field.
const GROOVE: &str = "groove";

/// The loop's fields with what it plays set in the pocket `choices` names
/// (template, amount, accent, seed).
async fn grooved(src: &str, node: &str, choices: &str, control: &crate::PrepareControl) -> Result<Vec<FieldEdit>, String> {
    let mut words = choices.split(' ');
    let template = words.next().unwrap_or("");
    let [amount, accent, seed] = [(); 3].map(|_| words.next().and_then(|w| w.parse::<f64>().ok()).unwrap_or(1.0));
    let mut loaded = crate::model::read_document(src, control).await.map_err(|e| e.describe(|d| d.into_iter().map(|d| d.message).collect::<Vec<_>>().join("; ")))?;
    // The loop is read straight and at full level: swing and humanising
    // would add to the pocket's timing, and `follow` applies again later.
    let doc = std::sync::Arc::make_mut(&mut loaded.doc);
    doc.clock.swing = 0.0;
    if let Some(l) = doc.loops.iter_mut().find(|l| l.name == node) {
        (l.swing, l.humanize, l.follow) = (None, None, None);
    }
    let bpm = loaded.doc.clock.bpm;
    let has_play = loaded.doc.loop_def(node).is_some_and(|l| l.play.is_some());
    let part = vary::part_from(loaded, node)?;
    let mut notes = part.notes;
    for n in &mut notes {
        n.vel = n.vel.min(1.0);
    }
    pocket(&mut notes, template, amount, accent as f32, seed, bpm, part.beats);
    let mut edits = written(notes, part.beats, has_play);
    // The pocket is the timing: no swing or humanising on top.
    edits.extend([set("swing", "0".into()), remove("humanize")]);
    Ok(edits)
}

/// The fields of a loop whose code plays `notes` over `beats`. A drum loop
/// without `play:` keeps a silent pattern, which is what gives it its kit.
fn written(mut notes: Vec<Note>, beats: f64, has_play: bool) -> Vec<FieldEdit> {
    notes.sort_by(|a, b| a.beat.total_cmp(&b.beat));
    let options = vary::expressive(&notes);
    let list = vary::entries(&notes, options).join("\n            ");
    let player = vary::player_code("line", "n", &notes, "        ");
    let beats = num_text(beats);
    let code = format!("fn(i) {{\n        let line = [\n            {list}\n        ]\n        {player}\n        sleep({beats} - beat())\n    }}");
    let mut edits = vec![set("code", code), set("beats", beats), remove("notes"), remove("step")];
    if !has_play && notes.iter().all(|n| n.hit) {
        edits.extend([set("hits", "\".\"".into()), set("note", "@kick".into())]);
    } else {
        edits.push(remove("hits"));
    }
    edits
}

/// Move each note into a groove `template`'s pocket: a swing of the second
/// sixteenth (beats), a lane's push or drag (milliseconds at `bpm`), both
/// scaled by `amount`, and the accent of its place, `depth` of the way.
fn pocket(notes: &mut [Note], template: &str, amount: f64, depth: f32, seed: f64, bpm: f64, beats: f64) {
    let mut rng = Rng::new(seed);
    for n in notes {
        let step = (n.beat * 4.0).round() as i64;
        let on_grid = (n.beat * 4.0 - step as f64).abs() < 0.25;
        let late = on_grid && step.rem_euclid(2) == 1;
        let and = on_grid && step.rem_euclid(4) == 2;
        let drum = if n.hit { DRUM_SLOTS.get(n.note as usize).copied().unwrap_or("") } else { "" };
        let kick = drum == "kick";
        let back = matches!(drum, "snare" | "clap" | "rim" | "snap");
        let hat = matches!(drum, "hat" | "ohat" | "shaker" | "ride");
        let swung = |by: f64| if late && !kick { by } else { 0.0 };
        let (swing, ms, accents): (f64, f64, [f32; 4]) = match template {
            "mpc_54" => (swung(0.02), 0.0, [1.0, 0.72, 0.88, 0.68]),
            "mpc_62" => (swung(0.06), 0.0, [1.0, 0.72, 0.88, 0.68]),
            "dilla" => {
                let ms = if back {
                    15.0
                } else if kick {
                    if step.rem_euclid(16) == 0 { 0.0 } else if step.rem_euclid(4) >= 2 { 12.0 } else { -8.0 }
                } else if late {
                    28.0
                } else if and {
                    -10.0
                } else {
                    6.0
                };
                // The hand is never quite the same twice; the one stays put.
                let loose = if step.rem_euclid(16) == 0 { 0.0 } else { (rng.next() - 0.5) * 12.0 };
                (0.0, ms + loose, [1.0, 0.6, 0.82, 0.66])
            }
            "laid_back" => (0.0, if kick { 0.0 } else if back { 16.0 } else if hat { 8.0 } else { 12.0 }, [0.96, 0.76, 0.86, 0.72]),
            "bossa" => (0.0, if late && !kick { 6.0 } else { 0.0 }, [1.0; 4]),
            "dnb_shuffle" => (if back { 0.0 } else { swung(0.03) }, if back { 8.0 } else { 0.0 }, [1.0, 0.55, 0.82, 0.62]),
            "house_swing" => (swung(0.035), if back { 10.0 } else { 0.0 }, if hat { [0.72, 0.62, 1.0, 0.62] } else { [1.0, 0.7, 0.85, 0.7] }),
            _ => (swung(0.04), 0.0, [1.0, 0.72, 0.88, 0.68]),
        };
        let accent = match template {
            // The clave's five sixteenths of the bar.
            "bossa" => if matches!(step.rem_euclid(16), 0 | 3 | 6 | 10 | 12) { 1.0 } else { 0.66 },
            _ => accents[step.rem_euclid(4) as usize],
        };
        n.beat = (n.beat + amount * (swing + ms / 1000.0 * bpm / 60.0)).clamp(0.0, (beats - 0.01).max(0.0));
        n.vel = (n.vel * (1.0 - (1.0 - accent) * depth)).clamp(0.05, 1.0);
    }
}

fn pitched(beat: f64, note: f32, dur: f64, vel: f32) -> Note {
    Note { beat, note, dur: dur as f32, vel, hit: false, expr: Expression::default() }
}

/// A bass for `degrees`, `bars` bars of 4/4 each.
fn bassline(root: f32, scale: &[i32], degrees: &[i32], style: &str, bars: usize, seed: f64) -> Vec<Note> {
    let mut rng = Rng::new(seed);
    let len = scale.len() as i32;
    // Every chord's root within the octave above `root`.
    let index = |d: i32| (d - 1).rem_euclid(len);
    let mut out = Vec::new();
    let mut last = None;
    for (c, d) in degrees.iter().enumerate() {
        let i = index(*d);
        let r = step_note(root, scale, i);
        let fifth = step_note(root, scale, i + 4);
        let octave = r + 12.0;
        // The scale note under the next chord's root leads into it.
        let pass = step_note(root, scale, index(degrees[(c + 1) % degrees.len()]) - 1);
        for bar in 0..bars {
            let at = (4 * (c * bars + bar)) as f64;
            let change = bar + 1 == bars;
            let lead = if change { pass } else { r };
            // (beat of the bar, note, length, level)
            let line: Vec<(f64, f32, f64, f32)> = match style {
                "rolling" => (0..4).flat_map(|b| {
                    let b = b as f64;
                    let top = if b == 3.0 && change { pass } else if rng.next() < 0.25 { octave } else { r };
                    [(b + 0.25, r, 0.2, 0.62), (b + 0.5, r, 0.2, 0.85), (b + 0.75, top, 0.2, 0.7)]
                }).collect(),
                "octave" => (0..8).map(|k| (k as f64 * 0.5, if k == 7 && change { pass } else if k % 2 == 0 { r } else { octave }, 0.4, if k % 2 == 0 { 0.9 } else { 0.66 })).collect(),
                "syncopated" => vec![(0.0, r, 0.6, 0.95), (0.75, r, 0.5, 0.7), (1.5, fifth, 0.4, 0.75), (2.0, r, 0.6, 0.9), (2.75, octave, 0.25, 0.62), (3.5, if change { pass } else { fifth }, 0.4, 0.72)],
                "sub_glide" => vec![(0.0, r, 2.5, 0.9), (2.75, if change { pass } else { r }, 1.1, 0.76)],
                "funk" => vec![(0.0, r, 0.35, 0.95), (0.75, octave, 0.15, 0.45), (1.5, r, 0.3, 0.7), (2.0, r, 0.3, 0.9), (2.75, fifth, 0.2, 0.55), (3.25, octave, 0.2, 0.75), (3.75, lead, 0.2, 0.6)],
                _ => {
                    let turn = if change { pass } else if rng.next() < 0.5 { octave } else { r };
                    vec![(0.5, r, 0.4, 0.86), (1.5, r, 0.4, 0.76), (2.5, r, 0.4, 0.84), (3.5, turn, 0.4, 0.72)]
                }
            };
            for (k, (beat, note, dur, vel)) in line.into_iter().enumerate() {
                let mut n = pitched(at + beat, note, dur, vel);
                // A new chord's first sub slides in from the last one.
                if let Some(from) = last.filter(|from| style == "sub_glide" && k == 0 && *from != r) {
                    n.expr.opts.bend = makepad_score_player::Env { n: 2, curve: 1.0, ..Default::default() };
                    n.expr.opts.bend.pts[..2].copy_from_slice(&[[0.0, from - r], [0.25, 0.0]]);
                }
                out.push(n);
            }
            last = Some(r);
        }
    }
    out
}

/// A drum fill over `beats`, growing to its end.
fn fill(style: &str, beats: f64, intensity: f32, seed: f64) -> Vec<Note> {
    let mut rng = Rng::new(seed);
    let mut out: Vec<Note> = Vec::new();
    let mut hit = |beat: f64, drum: &str, level: f32| {
        // Louder towards the end, and with the intensity.
        let rise = 0.5 + 0.5 * (beat / beats) as f32;
        let note = DRUM_SLOTS.iter().position(|d| *d == drum).unwrap_or(0) as f32;
        out.push(Note { beat, note, dur: 0.25, vel: (level * rise * (0.75 + 0.25 * intensity)).clamp(0.05, 1.0), hit: true, expr: Expression::default() });
    };
    let sixteenths = (beats * 4.0) as usize;
    match style {
        "tom_cascade" => {
            for (q, drum) in ["snare", "tom_hi", "tom_mid", "tom_lo"].into_iter().enumerate() {
                let step = if q == 0 || intensity < 0.35 { 0.5 } else { 0.25 };
                let from = q as f64 * beats / 4.0;
                for k in 0..(beats / 4.0 / step) as usize {
                    let beat = from + k as f64 * step;
                    hit(beat, drum, if k == 0 { 1.0 } else if k % 2 == 0 { 0.82 } else { 0.6 });
                }
                hit(from, "kick", 0.85);
            }
        }
        "kick_drop" => {
            // Kicks closing in, then a beat of nothing before the drop.
            let end = beats - 1.0;
            let mut beat = 0.0;
            while beat < end - 1e-9 {
                let step = if beat < end * 0.4 { 1.0 } else if beat < end * 0.75 || intensity < 0.5 { 0.5 } else { 0.25 };
                hit(beat, "kick", 1.0);
                if beat >= end * 0.4 {
                    hit(beat + step / 2.0, "snare", 0.45);
                }
                beat += step;
            }
            hit(0.0, "crash", 0.7);
        }
        "ghost_turnaround" => {
            for s in 0..sixteenths {
                let beat = s as f64 * 0.25;
                let last_beat = s + 4 >= sixteenths;
                match s % 16 {
                    0 | 10 => hit(beat, "kick", 0.95),
                    4 | 12 => hit(beat, "snare", 1.0),
                    _ if last_beat => hit(beat, "snare", 0.4 + 0.2 * (s % 4) as f32),
                    3 | 7 | 9 | 11 if rng.next() < 0.45 + 0.5 * intensity as f64 => hit(beat, "snare", 0.28),
                    _ => {}
                }
                if s % 2 == 0 && !last_beat {
                    hit(beat, "hat", if s % 4 == 0 { 0.6 } else { 0.42 });
                }
            }
        }
        "amen_chop" => {
            // The break's slices, its last bar cut up by the seed.
            let mut order = [0usize, 1, 2, 3];
            let cut = 1 + (rng.next() * 3.0) as usize % 3;
            order.swap(2, cut);
            for s in 0..sixteenths {
                let beat = s as f64 * 0.25;
                let step = if s + 16 >= sixteenths { order[(s % 16) / 4] * 4 + s % 4 } else { s % 16 };
                match step {
                    0 | 2 | 10 | 11 => hit(beat, "kick", 0.95),
                    4 | 12 => hit(beat, "snare", 1.0),
                    7 | 9 | 15 => hit(beat, "snare", 0.36),
                    _ => {}
                }
                if s % 2 == 0 {
                    hit(beat, "ride", if s % 4 == 0 { 0.6 } else { 0.4 });
                }
            }
            if intensity > 0.7 {
                for k in 0..4 {
                    hit(beats - 0.5 + k as f64 * 0.125, "snare", 0.6 + 0.1 * k as f32);
                }
            }
        }
        _ => {
            // A snare roll: eighths, then sixteenths, then thirty-seconds.
            let mut beat = 0.0;
            while beat < beats - 1e-9 {
                let step = if beat < beats * 0.5 { 0.5 } else if beat < beats * 0.75 || intensity < 0.5 { 0.25 } else { 0.125 };
                let ghost = step < 0.5 && (beat / step).round() as i64 % 2 == 1;
                hit(beat, "snare", if ghost { 0.55 } else { 0.95 });
                if beat.fract() < 1e-9 && beat < beats * 0.75 {
                    hit(beat, "kick", 0.85);
                }
                beat += step;
            }
        }
    }
    // Two parts of a style can land the same drum on a step.
    out.sort_by(|a, b| a.beat.total_cmp(&b.beat).then(a.note.total_cmp(&b.note)));
    out.dedup_by(|a, b| a.note == b.note && (a.beat - b.beat).abs() < 1e-9);
    out
}

/// A melody of `bars` bars from a motif of `motif` bars, one chord a bar.
#[allow(clippy::too_many_arguments)]
fn hook(root: f32, scale: &[i32], degrees: &[i32], bars: usize, motif: usize, density: f64, contour: &str, seed: f64) -> Vec<Note> {
    let mut rng = Rng::new(seed);
    let len = scale.len() as i32;
    let chord = |bar: usize| degrees[bar % degrees.len()] - 1;
    // How far the motif moves to follow that chord: the shorter way round,
    // so the line keeps its register.
    let shift = |bar: usize| if chord(bar) > len / 2 { chord(bar) - len } else { chord(bar) };
    // The chord tone of `bar` nearest scale step `at`.
    let tone = |bar: usize, at: i32| -> i32 {
        (-2..=3).flat_map(|o| [0, 2, 4].map(|k| chord(bar) + k + o * len))
            .min_by_key(|t| ((t - at).abs(), *t))
            .unwrap_or(at)
    };
    let walk = |rng: &mut Rng, up: bool| -> i32 {
        let size = if rng.next() < 0.75 { 1 } else { 2 };
        if (rng.next() < 0.7) == up { size } else { -size }
    };
    // The motif: its eighths (beats 1 and 3 always, never the last: the
    // bar breathes) and each note's steps above its chord.
    let mut cells: Vec<Vec<(usize, i32)>> = Vec::new();
    let mut at = 2;
    for m in 0..motif {
        let mut extra = [2usize, 6, 3, 1, 5];
        for i in (1..extra.len()).rev() {
            extra.swap(i, ((rng.next() * (i + 1) as f64) as usize).min(i));
        }
        let mut positions = vec![0, 4];
        positions.extend_from_slice(&extra[..(density * 5.0).round() as usize]);
        positions.sort_unstable();
        let up = match contour {
            "rise" => true,
            "fall" => false,
            "call_response" => m == 0,
            _ => m + 1 < motif || motif == 1,
        };
        let cell = positions.iter().map(|&pos| {
            // An arch turns over half way through the bar.
            at += walk(&mut rng, up != (contour == "arch" && motif == 1 && pos >= 4));
            at = at.clamp(-1, len);
            (pos, at)
        }).collect();
        cells.push(cell);
    }
    // Where the line goes over the second half.
    let lift = |bar: usize| -> i32 {
        if bar < bars / 2 || bars < 8 {
            return 0;
        }
        match contour {
            "rise" => 2,
            "fall" => -2,
            "call_response" => if (bar / motif) % 2 == 1 { -2 } else { 1 },
            _ => if bar < 6 { 2 } else { 0 },
        }
    };
    let mut line: Vec<(usize, usize, i32)> = Vec::new();
    for bar in 0..bars {
        let mut tail = 0;
        for &(pos, offset) in &cells[bar % motif] {
            let mut step = shift(bar) + offset + lift(bar);
            // Bar 4 keeps the motif's head and turns its tail another way.
            if bar == 3 && pos >= 4 {
                if pos == 4 {
                    tail = step + 2;
                } else {
                    tail += walk(&mut rng, contour == "fall");
                }
                step = tail;
            }
            step = step.clamp(-2, len + 4);
            if pos % 4 == 0 {
                step = tone(bar, step);
            }
            line.push((bar, pos, step));
        }
    }
    // Home: the last note is the tonic, or on beat 1 or 3 the chord's tone
    // nearest it.
    if let Some(last) = line.last_mut() {
        let home = len * (last.2 as f64 / len as f64).round() as i32;
        last.2 = if last.1 % 4 == 0 { tone(last.0, home) } else { home };
    }
    // One highest note, on beat 3 of bar 6 (bar 3 of four).
    let peak_bar = if bars == 8 { 5 } else { 2 };
    let top = line.iter().filter(|n| (n.0, n.1) != (peak_bar, 4)).map(|n| n.2).max().unwrap_or(0);
    let peak = (top + 1..=top + len).find(|&s| tone(peak_bar, s) == s).unwrap_or(top + 1);
    if let Some(n) = line.iter_mut().find(|n| (n.0, n.1) == (peak_bar, 4)) {
        n.2 = peak;
    }
    line.iter().enumerate().map(|(k, &(bar, pos, step))| {
        // Held to the next note, and off by the bar's last eighth.
        let end = line.get(k + 1).filter(|n| n.0 == bar).map_or(7, |n| n.1);
        let vel = if (bar, pos) == (peak_bar, 4) { 1.0 } else if pos == 0 { 0.9 } else if pos == 4 { 0.8 } else { 0.62 + 0.08 * rng.next() as f32 };
        pitched((bar * 4) as f64 + pos as f64 * 0.5, step_note(root, scale, step), (end - pos) as f64 * 0.5, vel)
    }).collect()
}

/// `text` with every note id (`@a2`, `@fs3`, `@eb4`) moved by `f`: the
/// numbers, names and code around them as written.
pub fn map_notes(text: &str, f: &dyn Fn(f32) -> f32) -> String {
    let b = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    let mut last = 0;
    while i < b.len() {
        if b[i] == b'@' && i + 1 < b.len() && (b'a'..=b'g').contains(&b[i + 1].to_ascii_lowercase()) {
            let mut j = i + 2;
            while j < b.len() && (b[j].is_ascii_alphanumeric() || b[j] == b'_' || b[j] == b'#') {
                j += 1;
            }
            let word = &text[i + 1..j];
            // A note id has an octave digit (`@a2`), so names like `@acid` stay.
            if word.bytes().any(|c| c.is_ascii_digit()) {
                if let Some(n) = theory::note_number(word) {
                    out.push_str(&text[last..i]);
                    out.push('@');
                    out.push_str(&theory::note_name(f(n).clamp(0.0, 127.0)));
                    last = j;
                }
            }
            i = j;
            continue;
        }
        i += 1;
    }
    out.push_str(&text[last..]);
    out
}

/// `src` with generator edits applied to loop `node` (a field set, added
/// or removed), as one new source.
pub fn apply(src: &str, node: &str, edits: &[FieldEdit], control: &crate::PrepareControl) -> Result<String, String> {
    crate::drive(apply_async(src, node, edits, control))
}

pub async fn apply_async(src: &str, node: &str, edits: &[FieldEdit], control: &crate::PrepareControl) -> Result<String, String> {
    let edits = match edits {
        [edit] if edit.field == GROOVE => grooved(src, node, edit.value.as_deref().unwrap_or(""), control).await?,
        edits => edits.to_vec(),
    };
    let mut next = src.to_string();
    for edit in &edits {
        let splice = match &edit.value {
            Some(value) => source::set_field(&next, node, &edit.field, value)?,
            None => match source::remove_field(&next, node, &edit.field) {
                Ok(splice) => splice,
                Err(_) => continue,
            },
        };
        next = makepad_edit_values::apply_splices(&next, 0, &[splice])?;
    }
    ScoreDoc::load(&next, control).await.map_err(|e| e.describe(|d| d.into_iter().map(|d| d.message).collect::<Vec<_>>().join("; ")))?;
    Ok(next)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCORE: &str = r#"use mod.score.*
let clock = Clock{bpm: 120 swing: 0.2}
let kit = Drums{}
let lead = Synth{}
let line = Loop{play: lead beats: 4 code: fn(i) { play(@c4) }}
let drum = Loop{play: kit hits: "x.x.x.x.x.x.x.x." note: @hat}
let bare = Loop{hits: "x...x...x...x..." note: @kick}
let tick = Loop{play: kit hits: "xxxx" note: @hat}
Score{clock kit lead line drum bare tick}"#;

    fn run(node: &str, name: &str, given: &[(&str, &str)]) -> (String, vary::Part) {
        let given: Vec<(String, String)> = given.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        let control = crate::PrepareControl::default();
        let edits = generate(SCORE, node, name, &given).unwrap();
        let next = apply(SCORE, node, &edits, &control).unwrap();
        crate::model::test_load(&next).unwrap();
        let part = vary::part_of_controlled(&next, node, &control).unwrap();
        (next, part)
    }

    /// Pitches by onset.
    fn chords(part: &vary::Part) -> Vec<Vec<f32>> {
        let mut out: Vec<(f64, Vec<f32>)> = Vec::new();
        for n in &part.notes {
            match out.last_mut() {
                Some((beat, notes)) if (*beat - n.beat).abs() < 1e-6 => notes.push(n.note),
                _ => out.push((n.beat, vec![n.note])),
            }
        }
        out.into_iter().map(|(_, mut notes)| { notes.sort_by(f32::total_cmp); notes }).collect()
    }

    #[test]
    fn voice_led_chords_move_less_and_keep_thirds_above_c3() {
        let moved = |c: &[Vec<f32>]| c.windows(2).map(|w| w[0].iter().zip(&w[1]).map(|(a, b)| (a - b).abs()).sum::<f32>()).sum::<f32>();
        let base = [("root", "a2"), ("rhythm", "whole"), ("size", "seventh")];
        let led = chords(&run("line", "chords", &base).1);
        let plain = chords(&run("line", "chords", &[&base[..], &[("voice_lead", "off")]].concat()).1);
        assert!(moved(&led) < moved(&plain), "{led:?} {plain:?}");
        for chord in &led {
            for (i, &low) in chord.iter().enumerate() {
                assert!(low >= 48.0 || chord[i + 1..].iter().all(|n| n - low >= 5.0), "{chord:?}");
            }
        }
        for rhythm in ["syncopated", "broken", "pads"] {
            let part = run("line", "chords", &[("rhythm", rhythm)]).1;
            assert!(part.notes.iter().any(|n| n.vel != part.notes[0].vel), "{rhythm}");
        }
    }

    #[test]
    fn grooves_move_and_accent_a_loop() {
        for template in GROOVES {
            let (code, part) = run("drum", "groove", &[("template", template)]);
            assert!(code.contains("swing: 0"));
            assert_eq!(part.notes.len(), 8, "{template}");
            assert!(part.notes.iter().any(|n| n.vel != part.notes[0].vel), "{template}");
        }
        // The Clock's swing is not added to the pocket's.
        assert!((run("tick", "groove", &[("template", "mpc_58")]).1.notes[1].beat - 0.29).abs() < 2e-3);
        let part = run("drum", "groove", &[("template", "laid_back")]).1;
        // 8 ms at 120 bpm.
        assert!((part.notes[1].beat - 0.516).abs() < 2e-3, "{}", part.notes[1].beat);
        let part = run("bare", "groove", &[("template", "mpc_62")]).1;
        assert!(part.notes.iter().all(|n| n.hit && n.note == 0.0 && n.beat.fract() == 0.0));
    }

    #[test]
    fn basslines_fills_and_hooks_play_with_accents_and_rests() {
        let lively = |part: &vary::Part, what: &str| {
            assert!(!part.notes.is_empty(), "{what}");
            assert!(part.notes.iter().any(|n| n.vel != part.notes[0].vel), "{what}");
        };
        for style in BASS_STYLES {
            let part = run("line", "bass", &[("style", style)]).1;
            lively(&part, style);
            assert_eq!(part.beats, 16.0);
            if matches!(style, "offbeat" | "rolling") {
                assert!(part.notes.iter().all(|n| n.beat.fract() != 0.0), "{style} leaves the kick's beats");
            } else {
                assert_eq!(part.notes[0].note, 33.0, "{style} starts on the root");
            }
        }
        assert!(run("line", "bass", &[("style", "sub_glide")]).1.notes.iter().any(|n| n.expr.opts.bend.n == 2));
        for style in FILL_STYLES {
            for node in ["drum", "bare"] {
                let part = run(node, "fill", &[("style", style), ("bars", "2")]).1;
                lively(&part, style);
                assert!(part.notes.iter().all(|n| n.hit && n.beat < 8.0));
            }
        }
        for (contour, motif, bars) in [("arch", "1", "8"), ("rise", "2", "8"), ("fall", "1", "4"), ("call_response", "2", "4")] {
            let part = run("line", "hook", &[("contour", contour), ("motif_bars", motif), ("bars", bars), ("seed", "7")]).1;
            lively(&part, contour);
            let top = part.notes.iter().map(|n| n.note).fold(0.0, f32::max);
            let peaks: Vec<f64> = part.notes.iter().filter(|n| n.note == top).map(|n| n.beat).collect();
            assert_eq!(peaks, [if bars == "8" { 22.0 } else { 10.0 }], "{contour}");
            for bar in 0..part.bars() {
                let end = (bar * 4) as f64 + 4.0;
                assert!(part.notes.iter().all(|n| n.beat >= end || n.beat + n.dur as f64 <= end - 0.5 + 1e-3), "{contour}: bar {bar} breathes");
            }
        }
        assert_eq!(run("line", "hook", &[]).0, run("line", "hook", &[]).0);
    }
}
