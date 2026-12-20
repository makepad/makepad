//! Melody variants: a loop's part (its phrase: the cycles it walks through
//! from the first it plays until they repeat, 32 bars at most, frozen as
//! notes) rewritten into variants a person auditions, keeps, applies or
//! merges bar by bar. The procedural ones are here and seeded (the same
//! seed, the same variant): variations, more syncopated, simpler, darker,
//! an answer phrase, re-harmonised, busier, humanised. An AI's variants
//! come back in the same form ([`parse_notes`]). Applying is one edit: a
//! loop with code plays the phrase from its cycle on (and its own code
//! before it, and after it when the phrase does not repeat); a pattern or
//! a list becomes a `notes:` list.

use crate::model::{self, CompiledShaders, EvaluatedDocument};
use std::sync::Arc;
use crate::source;
use crate::theory;
use makepad_score_player::presets::DRUM_SLOTS;
use makepad_score_player::{Env, Event, EventKind, NoteOpts, ARP_STEPS, ENV_POINTS};

/// One note of a part: from `beat` (in the cycle) for `dur` beats.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Note {
    pub beat: f64,
    pub note: f32,
    pub dur: f32,
    pub vel: f32,
    /// A drum hit (`note` is its kit slot).
    pub hit: bool,
    pub expr: Expression,
}

/// What a note says beyond pitch, length and level: its pan and the patch
/// overrides (`cutoff`, `res`, `vib`, `bend` …) `play` and `notes:` read.
#[derive(Clone, Copy, Debug, Default)]
pub struct Expression {
    pub pan: f32,
    pub opts: NoteOpts,
}

/// Equal when they are written the same (an unset override is NaN, and a
/// play handle is not part of the note).
impl PartialEq for Expression {
    fn eq(&self, other: &Expression) -> bool {
        self.fields() == other.fields()
    }
}

/// The overrides that are one number, by the name a score writes.
fn scalars(o: &mut NoteOpts) -> [(&'static str, &mut f32); 14] {
    [
        ("cutoff", &mut o.cutoff), ("res", &mut o.res), ("attack", &mut o.attack), ("decay", &mut o.decay),
        ("sustain", &mut o.sustain), ("release", &mut o.release), ("drive", &mut o.drive), ("detune", &mut o.detune),
        ("rate", &mut o.rate), ("start", &mut o.start), ("finish", &mut o.finish), ("onset", &mut o.onset),
        ("fit", &mut o.fit), ("stretch", &mut o.stretch),
    ]
}

impl Expression {
    /// `cutoff: 900 vib: [5, 0.3, 0]`: empty when the note says nothing more.
    fn fields(&self) -> String {
        let num = |v: f32| makepad_edit_values::number::fmt_num(v as f64, 3);
        // Commas: a negative number after a space would read as a subtraction.
        let list = |v: &[f32]| format!("[{}]", v.iter().map(|v| num(*v)).collect::<Vec<_>>().join(", "));
        let mut out = Vec::new();
        if self.pan.abs() > 1e-4 {
            out.push(format!("pan: {}", num(self.pan)));
        }
        let mut o = self.opts;
        for (name, value) in scalars(&mut o) {
            if value.is_finite() {
                out.push(format!("{name}: {}", num(*value)));
            }
        }
        if o.looped {
            out.push("looped: true".into());
        }
        let mut curve = 1.0;
        for (name, env) in [("env", o.env), ("cutoff_env", o.cutoff_env), ("bend", o.bend)] {
            if env.n > 0 {
                out.push(format!("{name}: {}", list(env.pts[..env.n as usize].concat().as_slice())));
                if env.curve > 0.0 {
                    curve = env.curve;
                }
            }
        }
        if curve != 1.0 {
            out.push(format!("curve: {}", num(curve)));
        }
        if o.vib_depth > 0.0 {
            out.push(format!("vib: {}", list(&[o.vib_rate, o.vib_depth, o.vib_delay])));
        }
        if o.arp_n > 0 {
            out.push(format!("arp: {} arp_step: {}", list(&o.arp[..o.arp_n as usize]), num(o.arp_step)));
        }
        out.join(" ")
    }

    /// The inside of a `{…}` as [`Expression::fields`] writes it.
    fn parse(body: &str) -> Expression {
        let spaced = body.replace(':', " : ").replace('[', " [ ").replace(']', " ] ").replace(',', " ");
        let mut words = spaced.split_whitespace().peekable();
        let mut values: Vec<(&str, Vec<f32>)> = Vec::new();
        while let Some(key) = words.next() {
            if words.next_if_eq(&":").is_none() {
                continue;
            }
            let mut list = Vec::new();
            let mut depth = 0;
            for word in words.by_ref() {
                match word {
                    "[" => depth += 1,
                    "]" => depth -= 1,
                    "true" => list.push(1.0),
                    word => list.extend(word.parse::<f32>().ok()),
                }
                if depth <= 0 {
                    break;
                }
            }
            values.push((key, list));
        }
        let get = |key: &str| values.iter().find(|(k, _)| *k == key).map(|(_, v)| v.as_slice());
        let one = |key: &str| get(key).and_then(|v| v.first().copied());
        let mut out = Expression { pan: one("pan").unwrap_or(0.0).clamp(-1.0, 1.0), opts: NoteOpts::default() };
        let o = &mut out.opts;
        for (name, slot) in scalars(o) {
            if let Some(value) = one(name) {
                *slot = value;
            }
        }
        o.looped = one("looped").is_some_and(|v| v != 0.0);
        let curve = one("curve").unwrap_or(1.0).clamp(0.1, 10.0);
        let env = |key: &str| {
            let mut env = Env { curve, ..Default::default() };
            for pair in get(key).unwrap_or(&[]).chunks_exact(2).take(ENV_POINTS) {
                env.pts[env.n as usize] = [pair[0], pair[1]];
                env.n += 1;
            }
            env
        };
        o.env = env("env");
        o.cutoff_env = env("cutoff_env");
        o.bend = env("bend");
        if let Some([rate, depth, rest @ ..]) = get("vib") {
            (o.vib_rate, o.vib_depth, o.vib_delay) = (*rate, *depth, rest.first().copied().unwrap_or(0.0));
        }
        if let Some(arp) = get("arp") {
            o.arp_n = arp.len().min(ARP_STEPS) as u8;
            o.arp[..o.arp_n as usize].copy_from_slice(&arp[..o.arp_n as usize]);
            o.arp_step = one("arp_step").unwrap_or(0.0625);
        }
        out
    }
}

fn number(v: f64) -> String {
    makepad_edit_values::number::fmt_num(v, 3)
}

fn name_of(n: &Note) -> String {
    if n.hit {
        format!("@{}", DRUM_SLOTS.get(n.note as usize).copied().unwrap_or("kick"))
    } else {
        format!("@{}", theory::note_name(n.note))
    }
}

/// Whether any note says more than pitch, length and level.
pub(crate) fn expressive(notes: &[Note]) -> bool {
    notes.iter().any(|n| !n.expr.fields().is_empty())
}

/// The entries [`player_code`] plays: `[beat note dur vel]`, a hit's length
/// 0; with `options`, the fourth is the whole `{…}` for `play` or `hit`.
pub(crate) fn entries(notes: &[Note], options: bool) -> Vec<String> {
    notes.iter().map(|n| {
        let dur = number(if n.hit { 0.0 } else { n.dur as f64 });
        let vel = makepad_edit_values::number::fmt_num(n.vel as f64, 2);
        if options {
            let length = if n.hit { String::new() } else { format!("dur: {dur} ") };
            format!("[{}, {}, {dur}, {{{length}amp: {vel} {}}}]", number(n.beat), name_of(n), n.expr.fields())
        } else {
            format!("[{} {} {dur} {vel}]", number(n.beat), name_of(n))
        }
    }).collect()
}

/// The `for` that plays `list` (the [`entries`] of `notes`, sorted by beat
/// from the cycle's start), naming each `item`: hits with `hit`, notes with
/// `play`. It leaves the cursor at the last note.
pub(crate) fn player_code(list: &str, item: &str, notes: &[Note], indent: &str) -> String {
    let (play, hit) = if expressive(notes) {
        (format!("play({item}[1], {item}[3])"), format!("hit({item}[1], {item}[3])"))
    } else {
        (format!("play({item}[1], {{dur: {item}[2] amp: {item}[3]}})"), format!("hit({item}[1], {{amp: {item}[3]}})"))
    };
    let fire = match (notes.iter().any(|n| !n.hit), notes.iter().any(|n| n.hit)) {
        (_, false) => play,
        (false, true) => hit,
        (true, true) => format!("if {item}[2] > 0 {{ {play} }} else {{ {hit} }}"),
    };
    format!("for {item} in {list} {{\n{indent}    if {item}[0] > beat() {{ sleep({item}[0] - beat()) }}\n{indent}    {fire}\n{indent}}}")
}

/// A loop's part: its notes over `beats` (its phrase: `beats / cycle`
/// cycles of the loop from cycle number `first`; `repeats`: the phrase
/// comes round again for good, else the loop's own code follows it).
#[derive(Clone, Debug, PartialEq)]
pub struct Part {
    pub beats: f64,
    pub beats_per_bar: f64,
    pub notes: Vec<Note>,
    pub cycle: f64,
    pub first: u32,
    pub repeats: bool,
}

impl Part {
    pub fn bars(&self) -> usize {
        (self.beats / self.beats_per_bar.max(1.0)).ceil().max(1.0) as usize
    }

    /// The notes as a score writes them: `[[beat note dur vel, {…}] …]`.
    pub fn text(&self) -> String {
        let items: Vec<String> = self.notes.iter().map(|n| {
            let extra = n.expr.fields();
            let extra = if extra.is_empty() { extra } else { format!(", {{{extra}}}") };
            format!("[{} {} {} {}{extra}]", number(n.beat), name_of(n), number(n.dur as f64), makepad_edit_values::number::fmt_num(n.vel as f64, 2))
        }).collect();
        format!("[{}]", items.join(" "))
    }
}

/// What a loop plays in its first cycle, frozen (generated loops included).
pub fn part_of_controlled(src: &str, node: &str, control: &crate::PrepareControl) -> Result<Part, crate::LoadError> {
    let loaded = model::read_document_controlled(src, control)?;
    let at = loaded.doc.outline.node(node).map_or(0, |entry| entry.span.start);
    part_from(loaded, node).map_err(|message| {
        let (line, col) = source::line_col(src, at);
        crate::LoadError::Problems(vec![model::Diag { line: line as u32, col: col as u32, node: Some(node.into()), message }])
    })
}

fn diagnostic(errors: Vec<model::Diag>) -> String {
    errors.into_iter().map(|d| d.message).collect::<Vec<_>>().join("; ")
}

/// A voice selection uses the programs of the revision and evaluates its loops once.
pub fn part_from(loaded: impl Into<EvaluatedDocument>, node: &str) -> Result<Part, String> {
    let loaded = loaded.into();
    let bar = loaded.doc.beats_per_bar();
    if loaded.doc.loop_def(node).is_none() {
        return Err(format!("`{node}` is not a loop"));
    }
    // Its phrase: the cycles it walks through before they repeat (32 bars
    // at most), so a melody written bar by bar is varied whole.
    let end = loaded.doc.arrangement_beats().max(16.0 * bar).min(1024.0) + bar;
    let (mut heard, loaded) = crate::compose::events_of(loaded, node, end);
    heard.sort_by(|a, b| a.beat.total_cmp(&b.beat));
    let phrase = crate::render::phrase_notes_of(loaded, node, 32.0 * bar).ok_or_else(|| format!("`{node}` plays nothing in the score"))?;
    let (len, notes, durs) = (phrase.beats, phrase.notes, phrase.durs);
    let expressions = expressions_of(&heard, &notes, 0.0);
    let notes = notes.iter().zip(expressions).enumerate().map(|(i, ((beat, note, vel, hit), expr))| Note {
        beat: *beat,
        note: *note,
        dur: durs.get(i).copied().filter(|d| *d > 0.0).unwrap_or(0.25),
        vel: (*vel * 1000.0).round() / 1000.0,
        hit: *hit,
        expr,
    }).collect();
    Ok(Part { beats: len.max(1.0), beats_per_bar: bar, notes, cycle: phrase.cycle.max(0.25), first: phrase.first, repeats: phrase.repeats })
}

/// What each phrase note (beat, note, level, hit) was played with, found in
/// what the loop sent (sorted by beat).
fn expressions_of(heard: &[Event], notes: &[(f64, f32, f32, bool)], loop_pan: f32) -> Vec<Expression> {
    let sounds = |e: &&Event| matches!(e.kind, EventKind::Note | EventKind::Hit(..) | EventKind::Sample | EventKind::Sung(..));
    let first = notes.iter().map(|n| n.0).fold(f64::MAX, f64::min);
    let offset = heard.iter().find(sounds).map_or(0.0, |e| e.beat - first);
    let mut used = vec![false; heard.len()];
    notes.iter().map(|&(beat, note, _, hit)| {
        let at = beat + offset;
        let from = heard.partition_point(|e| e.beat < at - 1e-6);
        let found = (from..heard.len()).take_while(|&i| heard[i].beat <= at + 1e-6).find(|&i| {
            !used[i] && sounds(&&heard[i]) && match heard[i].kind {
                EventKind::Hit(slot, _) => hit && slot as f32 == note,
                _ => !hit && heard[i].note == note,
            }
        });
        let Some(i) = found else { return Expression::default() };
        used[i] = true;
        let e = &heard[i];
        let mut opts = e.opts;
        // A `glide()` on the note is the same motion written on the note: a
        // bend of its pitch, and a cutoff envelope when it starts from one.
        for g in heard.iter().filter(|g| g.kind == EventKind::Glide && opts.handle != 0 && g.opts.handle == opts.handle && g.loop_key == e.loop_key) {
            let (t0, t1) = ((g.beat - e.beat).max(0.0) as f32, (g.beat - e.beat).max(0.0) as f32 + g.dur);
            let from = if opts.bend.n > 0 { opts.bend.level(t0) } else { 0.0 };
            let to = if g.note.is_finite() { g.note - e.note } else if g.opts.glide_from.is_finite() { from + g.opts.glide_from } else { from };
            if to != from {
                ramp(&mut opts.bend, t0, t1, from, to);
            }
            if g.opts.cutoff.is_finite() && opts.cutoff.is_finite() {
                let from = if opts.cutoff_env.n > 0 { opts.cutoff_env.level(t0) } else { opts.cutoff };
                ramp(&mut opts.cutoff_env, t0, t1, from, g.opts.cutoff);
            }
        }
        opts.handle = 0;
        Expression { pan: (e.pan - loop_pan).clamp(-1.0, 1.0), opts }
    }).collect()
}

/// Add a linear move to an envelope's breakpoints (as many as it holds).
fn ramp(env: &mut Env, t0: f32, t1: f32, from: f32, to: f32) {
    for point in [[t0, from], [t1, to]] {
        if (env.n as usize) < ENV_POINTS && (env.n == 0 || env.pts[env.n as usize - 1] != point) {
            env.pts[env.n as usize] = point;
            env.n += 1;
        }
    }
}

/// The `fn(i) { … }` of a loop's code: its parameter and its body.
fn code_of(src: &str, node: &str) -> Option<(String, String)> {
    let outline = source::outline(src);
    let ctor = outline.node(node)?;
    let text = ctor.field("code")?.value.text(src).trim().to_string();
    let open = text.find('(')?;
    let close = open + text[open..].find(')')?;
    let param = text[open + 1..close].trim().to_string();
    let body_open = close + text[close..].find('{')?;
    let body_close = text.rfind('}')?;
    (body_close > body_open).then(|| (if param.is_empty() { "i".to_string() } else { param }, text[body_open + 1..body_close].to_string()))
}

/// `src` with loop `node` playing `part` (as a `notes:` list; its code,
/// pattern and note go), checked to load.
pub fn apply(src: &str, node: &str, part: &Part, control: &crate::PrepareControl) -> Result<String, String> {
    crate::drive(apply_async(src, node, part, control))
}

pub async fn apply_async(src: &str, node: &str, part: &Part, control: &crate::PrepareControl) -> Result<String, String> {
    apply_prepared_async(src, node, part, None, control).await.map(|(source, _)| source)
}

/// Fully validate the rewrite and keep the exact programs its composer will use.
pub fn apply_prepared(src: &str, node: &str, part: &Part, programs: Option<&Arc<CompiledShaders>>, control: &crate::PrepareControl) -> Result<(String, Arc<CompiledShaders>), String> {
    crate::drive(apply_prepared_async(src, node, part, programs, control))
}

pub async fn apply_prepared_async(src: &str, node: &str, part: &Part, programs: Option<&Arc<CompiledShaders>>, control: &crate::PrepareControl) -> Result<(String, Arc<CompiledShaders>), String> {
    if control.is_cancelled() { return Err("the variation was cancelled".into()); }
    let code = code_of(src, node);
    let next = if let Some((param, body)) = &code {
        rewrite_code(src, node, part, param, body)?
    } else {
        rewrite_notes(src, node, part)?
    };
    let reused = if let Some(set) = programs {
        set.evaluate_rewrite_async(&next, control).await.map_err(|e| e.describe(diagnostic))?.map(|loaded| (loaded, set.clone()))
    } else {
        None
    };
    let (loaded, shaders) = match reused {
        Some(pair) => pair,
        None => {
            let loaded = model::load(&next, control).await.map_err(|e| e.describe(diagnostic))?;
            let shaders = CompiledShaders::from_doc(&loaded.doc);
            (loaded, shaders)
        }
    };
    if code.is_some() {
        if let Some(error) = crate::render::loop_error_of(loaded, node) {
            return Err(format!("`{node}` would not play: {error}"));
        }
    }
    if control.is_cancelled() { return Err("the variation was cancelled".into()); }
    Ok((next, shaders))
}

fn rewrite_notes(src: &str, node: &str, part: &Part) -> Result<String, String> {
    let mut next = src.to_string();
    for key in ["code", "hits", "note", "step"] {
        if let Ok(splice) = source::remove_field(&next, node, key) {
            next = makepad_edit_values::apply_splices(&next, 0, &[splice])?;
        }
    }
    for (key, value) in [("notes", part.text()), ("beats", makepad_edit_values::number::fmt_num(part.beats, 3))] {
        let splice = source::set_field(&next, node, key, &value)?;
        next = makepad_edit_values::apply_splices(&next, 0, &[splice])?;
    }
    Ok(next)
}

/// A loop with code made to play `part`: its cycles from `first` on take
/// the phrase's notes, cycle by cycle; before it (and after it, when the
/// phrase does not repeat) the loop's own code plays as it did.
fn rewrite_code(src: &str, node: &str, part: &Part, param: &str, body: &str) -> Result<String, String> {
    let cycles = ((part.beats / part.cycle).round() as usize).max(1);
    let slices: Vec<Vec<Note>> = (0..cycles).map(|k| {
        let (t0, t1) = (k as f64 * part.cycle, (k + 1) as f64 * part.cycle);
        part.notes.iter().filter(|n| n.beat >= t0 - 1e-9 && n.beat < t1 - 1e-9).map(|n| Note { beat: n.beat - t0, ..*n }).collect()
    }).collect();
    // Its own names (a body may use `phrase`, `k` or `n` for its own).
    let within = if part.repeats { String::new() } else { format!(" && vary_k < {cycles}") };
    let cycle = makepad_edit_values::number::fmt_num(part.cycle, 3);
    let own = if body.trim().is_empty() { format!("sleep({cycle} - beat())") } else { body.trim().to_string() };
    // One player for every cycle, so every list is written the way it reads.
    let all = slices.concat();
    let options = expressive(&all);
    let lists: Vec<String> = slices.iter().map(|slice| format!("[{}]", entries(slice, options).join(" "))).collect();
    let player = player_code("vary_cycles[vary_k % vary_count]", "vary_n", &all, "            ");
    let code = format!(
        "fn({param}) {{\n        let vary_k = {param} - {first}\n        if vary_k >= 0{within} {{\n            let vary_cycles = [{phrase}]\n            let vary_count = {cycles}\n            {player}\n            sleep({cycle} - beat())\n        }} else {{\n            {own}\n        }}\n    }}",
        first = part.first,
        phrase = lists.join("\n                "),
    );
    let mut next = src.to_string();
    for key in ["hits", "note", "step", "notes"] {
        if let Ok(splice) = source::remove_field(&next, node, key) {
            next = makepad_edit_values::apply_splices(&next, 0, &[splice])?;
        }
    }
    for (key, value) in [("code", code), ("beats", cycle.clone())] {
        let splice = source::set_field(&next, node, key, &value)?;
        next = makepad_edit_values::apply_splices(&next, 0, &[splice])?;
    }
    Ok(next)
}

/// Bar by bar from the parts chosen (`choice[bar]`: an index into
/// `parts`); a bar past the choices is the first part's.
pub fn merge(parts: &[&Part], choice: &[usize]) -> Part {
    let base = parts[0];
    let bar = base.beats_per_bar;
    let mut notes = Vec::new();
    for b in 0..base.bars() {
        let from = parts.get(choice.get(b).copied().unwrap_or(0)).copied().unwrap_or(base);
        let (t0, t1) = (b as f64 * bar, (b + 1) as f64 * bar);
        notes.extend(from.notes.iter().filter(|n| n.beat >= t0 - 1e-9 && n.beat < t1 - 1e-9).copied());
    }
    Part { notes, ..base.clone() }
}

/// The procedural variants, by name.
pub const KINDS: [(&str, &str); 11] = [
    ("variations", "4 variations"),
    ("syncopated", "More syncopated"),
    ("simpler", "Simpler"),
    ("darker", "Darker"),
    ("answer", "Answer phrase"),
    ("reharmonise", "Re-harmonise"),
    ("busier", "Busier"),
    ("humanise", "Humanise"),
    ("invert", "Invert"),
    ("octave_lift", "Octave lift"),
    ("call_response", "Call and response"),
];

/// A small deterministic generator (SplitMix64).
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Rng {
        Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0x2545_F491_4F6C_DD1D)
    }

    fn next(&mut self) -> f64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        ((z ^ (z >> 31)) >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// The part's key: the root and scale (of major and natural minor) that
/// hold most of its notes, its lowest best-fitting note the root.
pub fn key_of(part: &Part) -> (f32, &'static [i32]) {
    let pcs: Vec<i32> = part.notes.iter().filter(|n| !n.hit).map(|n| (n.note.round() as i32).rem_euclid(12)).collect();
    let mut best = (0i32, theory::scale_kind("minor").unwrap(), -1i32);
    for root in 0..12 {
        for kind in ["minor", "major"] {
            let scale = theory::scale_kind(kind).unwrap();
            let fit = pcs.iter().filter(|pc| scale.contains(&((*pc - root).rem_euclid(12)))).count() as i32 * 4
                + pcs.iter().filter(|pc| **pc == root).count() as i32;
            if fit > best.2 {
                best = (root, scale, fit);
            }
        }
    }
    let low = part.notes.iter().filter(|n| !n.hit).map(|n| n.note).fold(f32::MAX, f32::min);
    let low = if low == f32::MAX { 48.0 } else { low };
    let root = low - ((low.round() as i32 - best.0).rem_euclid(12)) as f32;
    (root, best.1)
}

/// `note` moved by `steps` degrees of the scale on `root` (snapped first).
fn degree(note: f32, steps: i32, root: f32, scale: &[i32]) -> f32 {
    let rel = (note - root).round() as i32;
    let octave = rel.div_euclid(12);
    let pc = rel.rem_euclid(12);
    let mut idx = scale.iter().position(|s| *s >= pc).unwrap_or(scale.len() - 1) as i32;
    // A tie snaps down, so a darker mode lowers the degree it replaces.
    if scale[idx as usize] != pc && idx > 0 && pc - scale[idx as usize - 1] <= scale[idx as usize] - pc {
        idx -= 1;
    }
    let total = octave * scale.len() as i32 + idx + steps;
    let (o, i) = (total.div_euclid(scale.len() as i32), total.rem_euclid(scale.len() as i32));
    root + (o * 12 + scale[i as usize]) as f32
}

/// How many scale degrees `note` is above `root` (snapped first).
fn degrees_above(note: f32, root: f32, scale: &[i32]) -> i32 {
    let snapped = degree(note, 0, root, scale);
    let rel = (snapped - root).round() as i32;
    let idx = scale.iter().position(|s| *s == rel.rem_euclid(12)).unwrap_or(0);
    rel.div_euclid(12) * scale.len() as i32 + idx as i32
}

/// A note a variation leaves standing: the kick on a bar's first beat, the
/// snare or clap on beats 2 and 4, a pitched note on the first or middle
/// beat (where the chord is stated).
fn anchor(n: &Note, beats_per_bar: f64) -> bool {
    let at = n.beat.rem_euclid(beats_per_bar);
    // A groove or humanising moves a hit a little off its beat.
    let on = |beat: f64| (at - beat).abs() < 0.1 || (at - beat - beats_per_bar).abs() < 0.1;
    if !n.hit {
        return on(0.0) || on((beats_per_bar / 2.0).floor());
    }
    match DRUM_SLOTS.get(n.note as usize).copied() {
        Some("kick") => on(0.0),
        Some("snare" | "clap") => on(1.0) || on(3.0),
        _ => false,
    }
}

/// The grid the part is written on (the smallest step between onsets).
fn grid(part: &Part) -> f64 {
    let mut beats: Vec<f64> = part.notes.iter().map(|n| n.beat).collect();
    beats.sort_by(f64::total_cmp);
    beats.windows(2).map(|w| w[1] - w[0]).filter(|d| *d > 1e-3).fold(0.5f64, f64::min).max(0.125)
}

fn within(n: &Note, region: Option<(f64, f64)>) -> bool {
    region.is_none_or(|(a, b)| n.beat >= a - 1e-9 && n.beat < b - 1e-9)
}

/// Variants of `part` of a kind (one, or `n` for "variations"), seeded;
/// only the notes in `region` (beats) change. Each with its label.
pub fn vary(part: &Part, kind: &str, n: usize, seed: u64, region: Option<(f64, f64)>) -> Result<Vec<(String, Part)>, String> {
    let (root, scale) = key_of(part);
    let g = grid(part);
    let one = |label: &str, f: &dyn Fn(&mut Rng, &Part) -> Vec<Note>, s: u64| -> (String, Part) {
        let mut rng = Rng::new(seed.wrapping_add(s));
        let mut notes = f(&mut rng, part);
        notes.sort_by(|a, b| a.beat.total_cmp(&b.beat));
        notes.retain(|n| n.beat >= 0.0 && n.beat < part.beats - 1e-9);
        (label.to_string(), Part { notes, ..part.clone() })
    };
    // Each transform leaves the notes outside the region as they are.
    let keep_out = |p: &Part| -> Vec<Note> { p.notes.iter().filter(|n| !within(n, region)).copied().collect() };
    let inside = |p: &Part| -> Vec<Note> { p.notes.iter().filter(|n| within(n, region)).copied().collect() };
    let variation = |rng: &mut Rng, p: &Part| -> Vec<Note> {
        let mut out = keep_out(p);
        for mut n in inside(p) {
            let stays = anchor(&n, p.beats_per_bar);
            if !n.hit && !stays {
                let r = rng.next();
                if r < 0.3 {
                    n.note = degree(n.note, if rng.next() < 0.5 { 1 } else { -1 }, root, scale);
                } else if r < 0.4 {
                    n.note = degree(n.note, if rng.next() < 0.5 { 2 } else { -2 }, root, scale);
                } else if r < 0.45 {
                    n.note += if n.note < root + 12.0 { 12.0 } else { -12.0 };
                }
            }
            if rng.next() < 0.15 {
                // A rest instead (never the first note of a bar).
                if !stays && (n.beat / p.beats_per_bar).fract() > 1e-6 {
                    continue;
                }
            }
            n.vel = (n.vel * (0.85 + 0.3 * rng.next() as f32)).clamp(0.1, 1.0);
            out.push(n);
        }
        out
    };
    Ok(match kind {
        "variations" => (0..n.max(1)).map(|k| {
            let (_, p) = one("", &variation, k as u64 * 7919);
            (format!("Variation {}", k + 1), p)
        }).collect(),
        "syncopated" => vec![one("More syncopated", &|rng, p| {
            let mut out = keep_out(p);
            let onsets: Vec<f64> = p.notes.iter().map(|n| n.beat).collect();
            for mut n in inside(p) {
                let on_beat = (n.beat / (2.0 * g)).fract() < 1e-6;
                // Pushed only into a step that is free (a dense line stays).
                let free = !onsets.iter().any(|b| (b - (n.beat - g)).abs() < 1e-6);
                if on_beat && free && (n.beat / p.beats_per_bar).fract() > 1e-6 && rng.next() < 0.6 {
                    // Pushed: a grid step early, held over the beat.
                    n.beat -= g;
                    n.dur += g as f32;
                }
                out.push(n);
            }
            out
        }, 1)],
        "simpler" => vec![one("Simpler", &|rng, p| {
            let mut out = keep_out(p);
            let mut kept: Vec<Note> = Vec::new();
            for n in inside(p) {
                let strong = (n.beat).fract() < 1e-6;
                if strong || rng.next() < 0.35 {
                    kept.push(n);
                }
            }
            // Each note held to the next.
            for i in 0..kept.len() {
                if !kept[i].hit {
                    let next = kept.get(i + 1).map_or(p.beats, |m| m.beat);
                    kept[i].dur = ((next - kept[i].beat) * 0.9).max(kept[i].dur as f64) as f32;
                }
            }
            out.extend(kept);
            out
        }, 2)],
        "darker" => vec![one("Darker", &|_rng, p| {
            let minor = theory::scale_kind("phrygian").unwrap();
            let mut out = keep_out(p);
            for mut n in inside(p) {
                if !n.hit {
                    // Into the darker mode on the root, the top down an octave.
                    n.note = degree(n.note, 0, root, minor);
                    if n.note > root + 12.0 {
                        n.note -= 12.0;
                    }
                }
                n.vel *= 0.85;
                out.push(n);
            }
            out
        }, 3)],
        "answer" => vec![one("Answer phrase", &|_rng, p| {
            // The phrase's contour turned over around its first note, the
            // last note brought home to the root.
            let mut out = keep_out(p);
            let notes = inside(p);
            let first = notes.iter().find(|n| !n.hit).map_or(root, |n| n.note);
            let last = notes.iter().rposition(|n| !n.hit);
            for (i, mut n) in notes.into_iter().enumerate() {
                if !n.hit {
                    let steps = ((first - n.note) / 2.0).round() as i32;
                    n.note = degree(first, steps, root, scale);
                    if Some(i) == last {
                        n.note = root + 12.0 * ((n.note - root) / 12.0).round();
                    }
                }
                out.push(n);
            }
            out
        }, 4)],
        "reharmonise" => vec![one("Re-harmonised", &|_rng, p| {
            // The relative key's mode (minor ↔ major on the same notes moved).
            let other: &[i32] = if scale == theory::scale_kind("minor").unwrap() { theory::scale_kind("dorian").unwrap() } else { theory::scale_kind("mixolydian").unwrap() };
            let mut out = keep_out(p);
            let moved = inside(p).iter().any(|n| !n.hit && degree(n.note, 0, root, other) != n.note);
            for mut n in inside(p) {
                if !n.hit {
                    n.note = if moved {
                        degree(n.note, 0, root, other)
                    } else {
                        // The mode changes nothing here: each bar over another
                        // chord of the key instead (i, iv, vi, v), its shape kept.
                        let bar = (n.beat / p.beats_per_bar).floor() as usize;
                        degree(n.note, [0, 3, 5, 4][bar % 4], root, scale)
                    };
                }
                out.push(n);
            }
            out
        }, 5)],
        "busier" => vec![one("Busier", &|rng, p| {
            let mut out = keep_out(p);
            let notes = inside(p);
            for (i, n) in notes.iter().enumerate() {
                out.push(*n);
                let next = notes.get(i + 1);
                let gap = next.map_or(p.beats, |m| m.beat) - n.beat;
                if gap >= 2.0 * g && rng.next() < 0.7 {
                    let mut pass = *n;
                    pass.beat = n.beat + gap / 2.0;
                    pass.dur = (gap / 2.0 * 0.8) as f32;
                    pass.vel = n.vel * 0.7;
                    if !n.hit {
                        let target = next.filter(|m| !m.hit).map_or(n.note, |m| m.note);
                        pass.note = degree(n.note, if target >= n.note { 1 } else { -1 }, root, scale);
                    }
                    out.push(pass);
                }
            }
            out
        }, 6)],
        "humanise" => vec![one("Humanised", &|rng, p| {
            let mut out = keep_out(p);
            for mut n in inside(p) {
                n.beat = (n.beat + (rng.next() - 0.5) * 0.04).max(0.0);
                n.vel = (n.vel * (0.8 + 0.35 * rng.next() as f32)).clamp(0.1, 1.0);
                out.push(n);
            }
            out
        }, 7)],
        "invert" => vec![one("Inverted", &|_rng, p| {
            // Turned over, degree by degree, around the tonic nearest the line.
            let mut out = keep_out(p);
            let pitched: Vec<f32> = inside(p).iter().filter(|n| !n.hit).map(|n| n.note).collect();
            let mean = pitched.iter().sum::<f32>() / pitched.len().max(1) as f32;
            let axis = root + 12.0 * ((mean - root) / 12.0).round();
            for mut n in inside(p) {
                if !n.hit {
                    n.note = degree(axis, -degrees_above(n.note, axis, scale), axis, scale).clamp(0.0, 127.0);
                }
                out.push(n);
            }
            out
        }, 8)],
        "octave_lift" => vec![one("Octave lift", &|_rng, p| {
            // The last chorus: up an octave and a little harder; a chord of
            // three or more opens as drop 2.
            let mut out = keep_out(p);
            let mut lifted = inside(p);
            for n in &mut lifted {
                if !n.hit && n.note <= 108.0 {
                    n.note += 12.0;
                }
                n.vel = (n.vel * 1.1).min(1.0);
            }
            let onsets: Vec<(f64, f32)> = lifted.iter().filter(|n| !n.hit).map(|n| (n.beat, n.note)).collect();
            for n in &mut lifted {
                let chord: Vec<f32> = onsets.iter().filter(|o| (o.0 - n.beat).abs() < 1e-6).map(|o| o.1).collect();
                if !n.hit && chord.len() > 2 && chord.iter().filter(|other| **other > n.note).count() == 1 {
                    n.note -= 12.0;
                }
            }
            out.extend(lifted);
            out
        }, 9)],
        "call_response" => vec![one("Call and response", &|_rng, p| {
            // Each group (four bars, or the whole of a shorter part) states
            // its first half, then answers it a third higher, comes home to
            // the root and breathes.
            let group = (4.0 * p.beats_per_bar).min(p.beats);
            let half = group / 2.0;
            let breath = (half / 4.0).min(1.0);
            let groups = (p.beats / group).floor().max(1.0) as usize;
            let answered = |n: &Note| {
                let k = (n.beat / group).floor();
                (k as usize) < groups && n.beat - k * group >= half - 1e-9 && !n.hit && within(n, region)
            };
            let mut out: Vec<Note> = p.notes.iter().filter(|n| !answered(n)).copied().collect();
            for k in 0..groups {
                let start = k as f64 * group;
                let call: Vec<&Note> = p.notes.iter().filter(|n| !n.hit && n.beat >= start - 1e-9 && n.beat < start + half - 1e-9).collect();
                let end = start + group - breath;
                let last = call.iter().map(|n| n.beat + half).filter(|beat| *beat < end - 1e-9).fold(f64::MIN, f64::max);
                for n in call {
                    let mut answer = Note { beat: n.beat + half, ..*n };
                    if answer.beat >= end - 1e-9 || !within(&answer, region) {
                        continue;
                    }
                    answer.note = degree(n.note, 2, root, scale);
                    if answer.beat == last {
                        answer.note = root + 12.0 * ((answer.note - root) / 12.0).round();
                        answer.dur = (end - answer.beat) as f32;
                    }
                    answer.dur = answer.dur.min((end - answer.beat) as f32);
                    out.push(answer);
                }
            }
            out
        }, 10)],
        other => return Err(format!("no variant `{other}` (there are {})", KINDS.iter().map(|k| k.0).collect::<Vec<_>>().join(", "))),
    })
}

/// A part written as `[[beat note dur vel] …]` (an AI's answer), read;
/// the cycle's length and bar from `like`.
pub fn parse_notes(text: &str, like: &Part) -> Result<Part, String> {
    // Each note's `{…}` is set aside (its own lists would split the notes).
    let mut maps = Vec::new();
    let mut plain = String::new();
    let mut rest = text;
    while let Some(at) = rest.find('{') {
        let Some(len) = rest[at..].find('}') else { break };
        plain.push_str(&rest[..at]);
        plain.push_str(&format!(" ~{} ", maps.len()));
        maps.push(Expression::parse(&rest[at + 1..at + len]));
        rest = &rest[at + len + 1..];
    }
    plain.push_str(rest);
    let text = plain.as_str();
    // The last list (an answer that corrects itself ends with it).
    let open = text.rfind("[[").ok_or("no `[[beat note dur vel] …]` list")?;
    let close = open + text[open..].find("]]").ok_or("the list is not closed")? + 2;
    let body = &text[open + 1..close - 1];
    let mut notes = Vec::new();
    for item in body.split(']') {
        let item = item.trim().trim_start_matches(['[', ',', ' ']);
        if item.is_empty() {
            continue;
        }
        let mut words: Vec<&str> = item.split([' ', ',']).filter(|w| !w.is_empty()).collect();
        let written = words.iter().position(|w| w.starts_with('~')).and_then(|at| words.remove(at)[1..].parse::<usize>().ok()).and_then(|k| maps.get(k).copied());
        if words.len() < 2 {
            continue;
        }
        let beat = words[0].parse::<f64>().map_err(|_| format!("`{item}`: a beat is a number"))?;
        let name = words[1].trim_start_matches('@');
        let (note, hit) = match DRUM_SLOTS.iter().position(|s| *s == name) {
            Some(slot) => (slot as f32, true),
            None => (theory::note_number(name).or_else(|| name.parse::<f32>().ok()).ok_or_else(|| format!("`{name}` is not a note"))?, false),
        };
        let dur = words.get(2).and_then(|w| w.parse::<f32>().ok()).unwrap_or(0.25);
        let vel = words.get(3).and_then(|w| w.parse::<f32>().ok()).unwrap_or(0.8);
        if beat >= 0.0 && beat < like.beats {
            // A note the answer kept without saying how it was played keeps that.
            let kept = like.notes.iter().find(|n| (n.beat - beat).abs() < 1e-3 && n.note == note && n.hit == hit);
            let expr = written.or_else(|| kept.map(|n| n.expr)).unwrap_or_default();
            notes.push(Note { beat, note, dur, vel, hit, expr });
        }
    }
    if notes.is_empty() {
        return Err("the answer has no notes".into());
    }
    notes.sort_by(|a, b| a.beat.total_cmp(&b.beat));
    Ok(Part { notes, ..like.clone() })
}

#[cfg(test)]
#[test]
fn a_voice_and_its_variation_reuse_the_loaded_shaders() {
    let source = r#"use mod.score.*
let clock = Clock{}
let lead = Shader{code: "fn voice() { gate * velocity }"}
let line = Loop{play: lead beats: 2 code: fn(i) { play(@c4) sleep(1) play(@g4) sleep(1) }}
Score{clock lead line}"#;
    let loaded = model::test_load(source).unwrap();
    let programs = CompiledShaders::from_doc(&loaded.doc);
    let compiles = model::SHADER_COMPILES.with(|n| n.get());
    assert!(compiles > 0);
    let word = crate::PrepareControl::default();
    let part = part_from(programs.evaluate_controlled(source, &word).unwrap(), "line").unwrap();
    assert_eq!(part.notes.len(), 2);
    assert_eq!(crate::render::cycle_notes_of(loaded).len(), 1);
    let (_, reused) = apply_prepared(source, "line", &part, Some(&programs), &crate::PrepareControl::default()).unwrap();
    assert!(Arc::ptr_eq(&programs, &reused));
    assert_eq!(model::SHADER_COMPILES.with(|n| n.get()), compiles);
    let changed = source.replace("gate * velocity", "gate * 0.5");
    let (rewritten, fresh) = apply_prepared(&changed, "line", &part, Some(&programs), &crate::PrepareControl::default()).unwrap();
    assert!(!Arc::ptr_eq(&programs, &fresh));
    assert_eq!(model::SHADER_COMPILES.with(|n| n.get()), compiles + 1);
    assert_eq!(part_from(fresh.evaluate_controlled(&rewritten, &word).unwrap(), "line").unwrap().notes, part.notes);
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCORE: &str = r#"use mod.score.*
let clock = Clock{bpm: 120}
let kit = Drums{}
let lead = Synth{}
let tune = Loop{play: lead beats: 4 notes: [[0 @c4 1 0.8, {cutoff: 900 pan: -0.5}] [1 @d4 1 0.6, {vib: [5, 0.3]}] [2 @e4 1 0.7, {bend: [0, -2, 0.25, 0]}] [3 @a4 1 0.6] [3.5 @b4 0.5 0.6]]}
let coded = Loop{play: lead beats: 2 code: fn(i) { let h = play(@c4, {dur: 2 res: 0.4}) sleep(1) glide(h, {note: @g4}, 0.5) play(@e4, {pan: 0.25}) sleep(1) }}
let drums = Loop{play: kit beats: 4 code: fn(i) { for s in 0..8 { if s == 0 { hit(@kick) } if s % 4 == 2 { hit(@snare) } hit(@hat, {amp: 0.5}) sleep(0.5) } }}
Score{clock kit lead tune coded drums}"#;

    fn part(source: &str, node: &str) -> Part {
        part_of_controlled(source, node, &crate::PrepareControl::default()).unwrap()
    }

    #[test]
    fn note_options_survive_extracting_and_applying() {
        let control = crate::PrepareControl::default();
        for node in ["tune", "coded"] {
            let before = part(SCORE, node);
            let next = apply(SCORE, node, &before, &control).unwrap();
            assert_eq!(part(&next, node).notes, before.notes, "{next}");
            // An AI is shown the options and may hand them back.
            assert_eq!(parse_notes(&before.text(), &before).unwrap().notes, before.notes);
        }
        let tune = part(SCORE, "tune");
        assert_eq!((tune.notes[0].vel, tune.notes[0].expr.opts.cutoff, tune.notes[0].expr.pan), (0.8, 900.0, -0.5));
        assert_eq!((tune.notes[1].expr.opts.vib_depth, tune.notes[2].expr.opts.bend.n), (0.3, 2));
        // The glide is written on the note it moved.
        let coded = part(SCORE, "coded");
        assert_eq!((coded.notes[0].expr.opts.res, coded.notes[1].expr.pan), (0.4, 0.25));
        assert_eq!(coded.notes[0].expr.opts.bend.level(1.5), 7.0);
        let bare = parse_notes("[[0 @c4 1 0.5]]", &tune).unwrap();
        assert_eq!(bare.notes[0].expr, tune.notes[0].expr);
    }

    #[test]
    fn darker_only_lowers() {
        let scale = r#"use mod.score.*
let clock = Clock{}
let lead = Synth{}
let up = Loop{play: lead beats: 4 notes: [[0 @c4] [0.5 @d4] [1 @e4] [1.5 @f4] [2 @g4] [2.5 @a4] [3 @b4] [3.5 @c4]]}
Score{clock lead up}"#;
        let before = part(scale, "up");
        let dark = vary(&before, "darker", 1, 1, None).unwrap().remove(0).1;
        let names: Vec<String> = dark.notes.iter().map(|n| theory::note_name(n.note)).collect();
        assert_eq!(names, ["c4", "cs4", "ds4", "f4", "g4", "gs4", "as4", "c4"]);
    }

    #[test]
    fn variations_keep_the_anchors() {
        let before = part(SCORE, "drums");
        for (label, varied) in vary(&before, "variations", 8, 3, None).unwrap() {
            for (beat, slot) in [(0.0, 0.0), (1.0, 1.0), (3.0, 1.0)] {
                assert!(varied.notes.iter().any(|n| n.note == slot && n.beat == beat), "{label}: {beat}");
            }
        }
        let tune = part(SCORE, "tune");
        for (label, varied) in vary(&tune, "variations", 8, 3, None).unwrap() {
            for n in [tune.notes[0], tune.notes[2]] {
                assert!(varied.notes.iter().any(|v| v.beat == n.beat && v.note == n.note), "{label}");
            }
        }
    }

    #[test]
    fn new_transforms_apply_to_code_and_lists() {
        let control = crate::PrepareControl::default();
        for node in ["tune", "coded", "drums"] {
            let before = part(SCORE, node);
            for (kind, _) in KINDS {
                let varied = vary(&before, kind, 1, 1, None).unwrap().remove(0).1;
                apply(SCORE, node, &varied, &control).unwrap_or_else(|e| panic!("{node} {kind}: {e}"));
            }
        }
        let tune = part(SCORE, "tune");
        let one = |kind: &str| vary(&tune, kind, 1, 1, None).unwrap().remove(0).1;
        assert!(one("octave_lift").notes.iter().zip(&tune.notes).all(|(a, b)| a.note == b.note + 12.0));
        assert!(one("invert").notes[1].note < one("invert").notes[0].note);
        let answer = one("call_response");
        assert!(answer.notes.iter().all(|n| n.beat < 2.0 || n.beat + n.dur as f64 <= 3.5 + 1e-6));
        assert_eq!(answer.notes[..2], tune.notes[..2]);
    }
}
