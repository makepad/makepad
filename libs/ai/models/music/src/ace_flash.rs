//! ACE Music V1 Flash: what the model's stages agree on. The prompts and the
//! song plan, the ABC score's edges, the noise generator, the flow solvers
//! and the window timeline. Nothing here touches a device.
//!
//! The language model writes a plan (`<think>` YAML), optionally an ABC
//! score, then 25 music tokens a second. The DiT renders those into latents
//! one 30.72 s window at a time; the decoder turns latents into 48 kHz audio.

use crate::ace_flash_qwen35::WeightSource;
use crate::{DiffusionError, Result};
use makepad_ai_loader::{MlxDType, MlxSafetensorsHeader};
use std::collections::HashMap;
use std::path::Path;

/// Music tokens, and latent frames, a second.
pub const FRAME_RATE: usize = 25;
pub const MAX_SECONDS: f64 = 600.0;
pub const LATENT_DIM: usize = 128;
/// Positions the loop's initial-state table covers: the longest sequence.
pub const LM_CONTEXT: usize = 24_576;
/// Characters of caption, lyrics and their headings together.
pub const PROMPT_CHARS: usize = 4096;

// --- weights ---------------------------------------------------------------

/// One safetensors file as a [`WeightSource`]. Tensors are read when asked
/// for; the file is never held in memory.
pub struct FlashWeights {
    header: MlxSafetensorsHeader,
    /// Graph name to file name, where they differ.
    alias: HashMap<String, String>,
}

impl FlashWeights {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Ok(Self { header: MlxSafetensorsHeader::load(path)?, alias: HashMap::new() })
    }

    /// Also answer to `prefix` plus each tensor's name.
    pub fn open_as(path: impl AsRef<Path>, prefix: &str) -> Result<Self> {
        let mut this = Self::open(path)?;
        this.alias = this.header.tensors.keys()
            .map(|name| (format!("{prefix}{name}"), name.clone())).collect();
        Ok(this)
    }

    fn name<'a>(&'a self, name: &'a str) -> &'a str { self.alias.get(name).map_or(name, String::as_str) }
}

impl WeightSource for FlashWeights {
    fn shape(&self, name: &str) -> Option<Vec<u64>> { self.header.tensor(self.name(name)).map(|t| t.shape.clone()) }

    fn rows_f32(&self, name: &str, first: usize, count: usize) -> Result<Vec<f32>> {
        let name = self.name(name);
        let entry = self.header.tensor(name).ok_or_else(|| DiffusionError::model(format!("flash tensor {name} is missing")))?;
        let bytes = if entry.shape.is_empty() { self.header.read_tensor_bytes(name)? }
            else { self.header.read_row_run_bytes(name, first as u64, count as u64)? };
        match entry.dtype {
            MlxDType::F32 => Ok(bytes.chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect()),
            MlxDType::BF16 => Ok(bytes.chunks_exact(2).map(|b| f32::from_bits((u16::from_le_bytes([b[0], b[1]]) as u32) << 16)).collect()),
            other => Err(DiffusionError::model(format!("flash tensor {name}: unsupported dtype {other:?}"))),
        }
    }
}

// --- request and prompts ---------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct FlashRequest {
    pub caption: String,
    /// Empty for an instrumental. Section tags and `(backing vocals)` stay.
    pub lyrics: String,
    pub seconds: Option<f64>,
    pub bpm: Option<f64>,
    pub keyscale: Option<String>,
    pub timesignature: Option<String>,
    pub language: Option<String>,
    /// Write an ABC score before the music.
    pub use_abc: bool,
    /// A finished score to sing instead of writing one.
    pub score: Option<String>,
    pub seed: u64,
}

impl FlashRequest {
    pub fn new(caption: impl Into<String>, lyrics: impl Into<String>, seed: u64) -> Self {
        Self {
            caption: caption.into(), lyrics: lyrics.into(), seconds: None, bpm: None, keyscale: None,
            timesignature: None, language: None, use_abc: true, score: None, seed,
        }
    }

    pub fn validate(&self) -> Result<()> {
        let bad = |m: String| Err(DiffusionError::workflow(format!("flash request: {m}")));
        if clean(&self.caption).is_empty() { return bad("the caption is empty".into()); }
        let chars = user_prompt(&self.caption, &self.lyrics).chars().count();
        if chars > PROMPT_CHARS { return bad(format!("caption and lyrics are {chars} characters with their headings, the model reads {PROMPT_CHARS}")); }
        if let Some(s) = self.seconds {
            if !song_length(s) { return bad(format!("{s} seconds is outside {}..={MAX_SECONDS}", 1.0 / FRAME_RATE as f64)); }
        }
        if let Some(b) = self.bpm {
            if !(0.08..=300.0).contains(&b) { return bad(format!("{b} bpm is outside 0.08..=300")); }
        }
        for value in [&self.keyscale, &self.timesignature, &self.language].into_iter().flatten() {
            if value.trim().is_empty() || value.contains(['\n', '\r']) { return bad(format!("{value:?} is not a plan value")); }
        }
        if self.score.as_deref().is_some_and(|s| score_body(s).is_empty()) { return bad("the given score is empty".into()); }
        Ok(())
    }

    /// The plan fields this request fixes, in plan order.
    pub fn given(&self) -> Vec<(&'static str, String)> {
        PLAN_FIELDS.iter().filter_map(|&field| Some((field, match field {
            "bpm" => number(self.bpm?),
            "duration" => number(self.seconds?),
            "keyscale" => { let key = self.keyscale.as_deref()?.trim(); abc_key(key).unwrap_or_else(|| key.into()) }
            "language" => self.language.clone()?,
            "timesignature" => self.timesignature.as_deref()?.split('/').next()?.trim().into(),
            _ => return None,
        }))).collect()
    }
}

/// Whole music tokens in `seconds`.
fn music_frames(seconds: f64) -> usize { (seconds * FRAME_RATE as f64) as usize }

/// Whether a song may be this long: at least one music token.
fn song_length(seconds: f64) -> bool { seconds <= MAX_SECONDS && music_frames(seconds) > 0 }

fn number(v: f64) -> String { if v.fract() == 0.0 { format!("{v:.0}") } else { format!("{v}") } }

fn clean(text: &str) -> &str { text.trim_start_matches('\u{feff}').trim() }

/// A line that is only `[a tag]`: a section, an arrangement note, a timestamp.
fn is_tag(line: &str) -> bool { line.starts_with('[') && line.ends_with(']') }

pub fn is_instrumental(lyrics: &str) -> bool {
    clean(lyrics).lines().map(str::trim).all(|l| l.is_empty() || is_tag(l))
}

pub fn normalize_lyrics(lyrics: &str) -> String {
    if is_instrumental(lyrics) { return "[Instrumental]".into(); }
    clean(lyrics).replace("\r\n", "\n").replace('\r', "\n").lines().map(str::trim).collect::<Vec<_>>().join("\n")
}

/// What [`PROMPT_CHARS`] counts. A longer one is refused, never cut.
fn user_prompt(caption: &str, lyrics: &str) -> String {
    format!("# Caption\n{}\n\n# Lyric\n{}\n", clean(caption), normalize_lyrics(lyrics))
}

/// The chat up to where the assistant starts writing its plan.
pub fn chat_prompt(caption: &str, lyrics: &str, use_abc: bool) -> String {
    let user = user_prompt(caption, lyrics);
    format!("<|im_start|>system\n{INSTRUCTION}<|im_end|>\n<|im_start|>user\n{user}\n\n# Reference\nnone\nuse_abc: {use_abc}<|im_end|>\n<|im_start|>assistant\n")
}

const INSTRUCTION: &str = "# Instruction\nGenerate audio semantic tokens based on the given conditions:";

/// What the DiT's prompt encoder reads.
pub fn prompt_condition(plan: &Plan, caption: &str, seconds: f64) -> String {
    let field = |name| plan.get(name).unwrap_or("N/A");
    format!("{INSTRUCTION}\n\n# Caption\n{}\n\n# Metas\n- bpm: {}\n- timesignature: {}\n- keyscale: {}\n- duration: {} seconds\n<|endoftext|>\n",
        plan.get("caption").unwrap_or(clean(caption)), field("bpm"), field("timesignature"), field("keyscale"), seconds.ceil() as u64)
}

/// What the DiT's lyrics encoder reads.
pub fn lyric_condition(plan: &Plan, lyrics: &str) -> String {
    format!("# Languages\n{}\n\n# Lyric\n{}<|endoftext|>\n", lyric_language(plan, lyrics), normalize_lyrics(lyrics))
}

/// ISO code of the lyrics: `zxx` without words, else the plan's, else the
/// script the words are written in.
pub fn lyric_language(plan: &Plan, lyrics: &str) -> String {
    if is_instrumental(lyrics) { return "zxx".into(); }
    if let Some(code) = plan.get("language") {
        let code = code.split([',', ' ', '/']).next().unwrap_or("");
        if (2..=3).contains(&code.len()) && code.bytes().all(|b| b.is_ascii_lowercase()) && !matches!(code, "und" | "zxx") {
            return code.into();
        }
    }
    let mut votes: Vec<(&str, usize)> = Vec::new();
    for c in lyrics.lines().filter(|l| !is_tag(l.trim())).flat_map(str::chars) {
        let code = match c as u32 {
            0x3040..=0x30ff => "ja", 0xac00..=0xd7af | 0x1100..=0x11ff => "ko", 0x4e00..=0x9fff => "zh",
            0x0400..=0x04ff => "ru", 0x0600..=0x06ff => "ar", 0x0900..=0x097f => "hi", 0x0e00..=0x0e7f => "th",
            0x0370..=0x03ff => "el", 0x0590..=0x05ff => "he", _ if c.is_alphabetic() => "en", _ => continue,
        };
        match votes.iter_mut().find(|v| v.0 == code) { Some(v) => v.1 += 1, None => votes.push((code, 1)) }
    }
    // Japanese is written with Chinese characters too; kana settles it.
    if votes.iter().any(|v| v.0 == "ja") { return "ja".into(); }
    votes.into_iter().max_by_key(|v| v.1).map_or("en", |v| v.0).into()
}

// --- the plan --------------------------------------------------------------

/// The plan's fields, in the order the model writes them.
pub const PLAN_FIELDS: [&str; 6] = ["bpm", "caption", "duration", "keyscale", "language", "timesignature"];

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Plan { fields: Vec<(&'static str, String)> }

/// One `key: value` of the plan's text, with the bytes it spans.
struct Entry { key: String, value: String, start: usize, end: usize }

impl Plan {
    pub fn get(&self, field: &str) -> Option<&str> { self.fields.iter().find(|f| f.0 == field).map(|f| f.1.as_str()) }

    /// Parse `<think>…</think>`. The plan is one flat YAML mapping of
    /// scalars; anything else is malformed and the stage tries again.
    pub fn parse(text: &str) -> Result<Self> {
        let mut plan = Self::default();
        for entry in entries(text)? {
            let Some(&field) = PLAN_FIELDS.iter().find(|&&f| f == entry.key) else { continue };
            plan.fields.retain(|f| f.0 != field);
            if !matches!(entry.value.as_str(), "" | "N/A" | "null" | "~" | "None") { plan.fields.push((field, entry.value)); }
        }
        let seconds = plan.seconds();
        if !seconds.is_some_and(song_length) {
            return Err(malformed(format!("duration {:?}", plan.get("duration"))));
        }
        Ok(plan)
    }

    pub fn seconds(&self) -> Option<f64> { self.get("duration")?.parse().ok() }

    /// Music tokens the song may have. The plan holds the requested duration
    /// when there is one.
    pub fn music_budget(&self) -> usize { music_frames(self.seconds().unwrap_or(MAX_SECONDS).min(MAX_SECONDS)) }
}

fn malformed(what: impl std::fmt::Display) -> DiffusionError { DiffusionError::model(format!("flash plan is malformed: {what}")) }

/// The bytes between `<think>` and `</think>`.
fn plan_body(text: &str) -> (usize, usize) {
    let start = text.find("<think>").map_or(0, |i| i + 7);
    (start, text[start..].find("</think>").map_or(text.len(), |i| start + i))
}

fn entries(text: &str) -> Result<Vec<Entry>> {
    let (start, end) = plan_body(text);
    let mut entries: Vec<Entry> = Vec::new();
    let mut raw: Vec<Vec<&str>> = Vec::new();
    let mut at = start;
    for line in text[start..end].split_inclusive('\n') {
        let (from, to) = (at, at + line.len());
        at = to;
        let line = line.trim_end();
        let nested = line.starts_with([' ', '\t']);
        if line.is_empty() || nested {
            // A wrapped value goes on, indented.
            if let (Some(entry), Some(lines)) = (entries.last_mut(), raw.last_mut()) {
                lines.push(line.trim());
                if nested { entry.end = to; }
            } else if nested { return Err(malformed(format!("{line:?} before any field"))); }
            continue;
        }
        if line.starts_with('#') { continue; }
        let Some((key, value)) = line.split_once(':').filter(|(_, v)| v.is_empty() || v.starts_with(' ')) else {
            return Err(malformed(format!("{line:?} is not a field")));
        };
        entries.push(Entry { key: key.trim().into(), value: String::new(), start: from, end: to });
        raw.push(vec![value.trim()]);
    }
    for (entry, lines) in entries.iter_mut().zip(raw) { entry.value = scalar(&lines)?; }
    Ok(entries)
}

/// A YAML scalar from its trimmed lines: plain, quoted, or a block.
fn scalar(lines: &[&str]) -> Result<String> {
    let first = lines[0];
    if matches!(first, "|" | "|-" | "|+") { return Ok(lines[1..].join("\n").trim_end().into()); }
    // Folding: one line break is a space, a blank line is a line break.
    let fold = |lines: &[&str]| lines.iter().fold(String::new(), |mut out, line| {
        if line.is_empty() { out.push('\n'); return out; }
        if !out.is_empty() && !out.ends_with('\n') { out.push(' '); }
        out + line
    });
    if matches!(first, ">" | ">-" | ">+") { return Ok(fold(&lines[1..]).trim_end().into()); }
    let text = fold(lines).trim_end().to_string();
    match text.chars().next() {
        Some(quote @ ('\'' | '"')) => {
            let mut out = String::new();
            let mut chars = text[1..].chars().peekable();
            while let Some(c) = chars.next() {
                match c {
                    '\'' if quote == '\'' && chars.peek() == Some(&'\'') => { chars.next(); out.push('\''); }
                    '\\' if quote == '"' => out.push(match chars.next() {
                        Some('n') => '\n', Some('t') => '\t', Some(c @ ('"' | '\\' | '/' | ' ')) => c,
                        Some(kind @ ('x' | 'u' | 'U')) => {
                            let digits: String = chars.by_ref().take(match kind { 'x' => 2, 'u' => 4, _ => 8 }).collect();
                            u32::from_str_radix(&digits, 16).ok().and_then(char::from_u32).ok_or_else(|| malformed(format!("escape {digits:?}")))?
                        }
                        other => return Err(malformed(format!("escape {other:?}"))),
                    }),
                    c if c == quote => {
                        let rest: String = chars.collect();
                        if !rest.trim().is_empty() && !rest.trim_start().starts_with('#') { return Err(malformed(format!("{rest:?} after a quoted value"))); }
                        return Ok(out);
                    }
                    c => out.push(c),
                }
            }
            Err(malformed("an open quote"))
        }
        Some(c) if "[]{}&*!|>%@`,".contains(c) => Err(malformed(format!("{text:?} is not a scalar"))),
        _ => {
            let text = text.split_once(" #").map_or(text.as_str(), |t| t.0).trim_end();
            if text.contains(": ") || text.ends_with(':') { return Err(malformed(format!("{text:?} nests a mapping"))); }
            Ok(text.into())
        }
    }
}

fn same_value(a: &str, b: &str) -> bool {
    match (a.parse::<f64>(), b.parse::<f64>()) { (Ok(a), Ok(b)) => a == b, _ => a == b }
}

/// Byte offset of a field the plan lacks: before the first field after it.
fn missing_at(entries: &[Entry], field: &str, end: usize) -> usize {
    let rank = |key: &str| PLAN_FIELDS.iter().position(|&f| f == key);
    entries.iter().find(|e| rank(&e.key) > rank(field)).map_or(end, |e| e.start)
}

/// `text` before `at`, ending in a whole line.
fn lines_before(text: &str, at: usize) -> String {
    let head = &text[..at];
    format!("{head}{}", if head.is_empty() || head.ends_with('\n') { "" } else { "\n" })
}

/// The plan cut at the first field that is not what the request fixed, with
/// the requested value written there. The model goes on from it, so what
/// follows is written knowing that value. `None` when the plan agrees.
pub fn given_plan_prefix(text: &str, given: &[(&'static str, String)]) -> Result<Option<String>> {
    let entries = entries(text)?;
    for (field, value) in given {
        let cut = match entries.iter().rev().find(|e| e.key == *field) {
            Some(e) if same_value(&e.value, value) => continue,
            Some(e) => e.start,
            None => missing_at(&entries, field, plan_body(text).1),
        };
        return Ok(Some(format!("{}{field}: {value}\n", lines_before(text, cut))));
    }
    Ok(None)
}

/// The plan with the tempo, key and meter its score settled on. A value the
/// request fixed stays.
pub fn plan_following_score(text: &str, score: &str, given: &[(&'static str, String)]) -> Result<String> {
    let mut text = text.to_string();
    let header = |tag: &str| score.lines().map(str::trim).find_map(|l| l.strip_prefix(tag)).map(str::trim).filter(|v| !v.is_empty());
    let bpm = header("Q:").and_then(abc_tempo).map(|b| number((b * 10.0).round() / 10.0));
    let meter = header("M:").and_then(|m| match m { "C" => Some("4"), "C|" => Some("2"), m => m.split_once('/').map(|m| m.0.trim()) })
        .map(str::to_string);
    for (field, value) in [("bpm", bpm), ("keyscale", header("K:").and_then(abc_key)), ("timesignature", meter)] {
        let Some(value) = value.filter(|_| !given.iter().any(|g| g.0 == field)) else { continue };
        let entries = entries(&text)?;
        let (from, to) = match entries.iter().rev().find(|e| e.key == field) {
            Some(e) if same_value(&e.value, &value) => continue,
            Some(e) => (e.start, e.end),
            None => { let at = missing_at(&entries, field, plan_body(&text).1); (at, at) }
        };
        text = format!("{}{field}: {value}\n{}", lines_before(&text, from), &text[to..]);
    }
    Ok(text)
}

/// A `Q:` tempo in quarter notes a minute: `1/4=120`, `3/8=60`, `120`.
fn abc_tempo(q: &str) -> Option<f64> {
    let (beat, rate) = q.rsplit_once('=').unwrap_or(("1/4", q));
    let (a, b) = beat.trim().split_once('/')?;
    let bpm = rate.trim().parse::<f64>().ok()? * a.trim().parse::<f64>().ok()? / b.trim().parse::<f64>().ok()? * 4.0;
    (bpm.is_finite() && bpm > 0.0).then_some(bpm)
}

/// `Am`, `F#m`, `Bb`, `D minor` as the plan spells keys: `B♭ major`.
fn abc_key(key: &str) -> Option<String> {
    let letter = key.chars().next().filter(|c| ('A'..='G').contains(c))?;
    let rest = &key[1..];
    let (sign, rest) = match rest.as_bytes().first() { Some(b'#') => ("#", &rest[1..]), Some(b'b') => ("♭", &rest[1..]), _ => ("", rest) };
    let tonic = format!("{letter}{sign}");
    let mode = rest.split_whitespace().next().unwrap_or("").to_ascii_lowercase();
    match mode.get(..3).unwrap_or(&mode) {
        "" | "maj" => Some(format!("{tonic} major")),
        "m" | "min" => Some(format!("{tonic} minor")),
        // Voice and clef settings may follow the tonic; modes have no plan spelling.
        _ if mode.contains('=') => Some(format!("{tonic} major")),
        _ => None,
    }
}

// --- the score -------------------------------------------------------------

pub const ABC_CLOSE: &str = "</abc>";

/// An unfinished score up to its last complete bar; `None` without one.
/// Header fields, comments and quoted chord names hold no bar lines.
pub fn completed_abc_prefix(score: &str) -> Option<&str> {
    let mut last = None;
    let mut at = 0;
    for line in score.split_inclusive('\n') {
        let b = line.as_bytes();
        let field = b.len() > 1 && b[0].is_ascii_alphabetic() && b[1] == b':';
        let mut quoted = false;
        for (i, &c) in b.iter().enumerate().take_while(|_| !field) {
            match c {
                b'"' => quoted = !quoted,
                b'%' if !quoted => break,
                b'|' if !quoted => last = Some(at + i + 1 + usize::from(matches!(b.get(i + 1), Some(b'|' | b']' | b':')))),
                _ => {}
            }
        }
        at += line.len();
    }
    last.map(|end| &score[..end])
}

/// A score without its tags.
pub fn score_body(score: &str) -> &str { score.trim().trim_start_matches("<abc>").trim_end_matches(ABC_CLOSE).trim() }

/// A score as the later stages read it: inside `<abc>` tags, closed once.
pub fn closed_score(score: &str) -> String { format!("\n<abc>\n{}\n{ABC_CLOSE}", score_body(score)) }

// --- noise -----------------------------------------------------------------

fn threefry2x32(key: [u32; 2], counter: [u32; 2]) -> [u32; 2] {
    const ROTATE: [[u32; 4]; 2] = [[13, 15, 26, 6], [17, 29, 16, 24]];
    let keys = [key[0], key[1], key[0] ^ key[1] ^ 0x1bd1_1bda];
    let mut a = counter[0].wrapping_add(key[0]);
    let mut b = counter[1].wrapping_add(key[1]);
    for block in 0..5 {
        for shift in ROTATE[block % 2] {
            a = a.wrapping_add(b);
            b = a ^ b.rotate_left(shift);
        }
        a = a.wrapping_add(keys[(block + 1) % 3]);
        b = b.wrapping_add(keys[(block + 2) % 3]).wrapping_add(block as u32 + 1);
    }
    [a, b]
}

/// Inverse error function: Giles' polynomial, then Newton steps in f64.
fn erfinv(x: f64) -> f64 {
    let w = -((1.0 - x) * (1.0 + x)).ln();
    let poly = |w: f64, c: [f64; 9]| c.iter().fold(0.0, |p, c| p * w + c);
    let mut y = x * if w < 5.0 {
        poly(w - 2.5, [2.81022636e-08, 3.43273939e-07, -3.5233877e-06, -4.39150654e-06, 0.00021858087,
            -0.00125372503, -0.00417768164, 0.246640727, 1.50140941])
    } else {
        poly(w.sqrt() - 3.0, [-0.000200214257, 0.000100950558, 0.00134934322, -0.00367342844, 0.00573950773,
            -0.0076224613, 0.00943887047, 1.00167406, 2.83297682])
    };
    // erfc keeps the residual exact in the tails, where erf rounds to one.
    let tail = 1.0 - x.abs();
    for _ in 0..2 {
        let a = y.abs();
        let slope = 2.0 / std::f64::consts::PI.sqrt() * (-a * a).exp();
        y += (erfc(a) - tail) / slope * y.signum();
    }
    y
}

/// Complementary error function for `x >= 0`.
fn erfc(x: f64) -> f64 {
    let gauss = (-x * x).exp() / std::f64::consts::PI.sqrt();
    if x < 2.5 {
        // erf's series of positive terms.
        let (mut term, mut sum) = (2.0 * x, 2.0 * x);
        for n in 1..60 {
            term *= 2.0 * x * x / (2 * n + 1) as f64;
            sum += term;
        }
        1.0 - gauss * sum
    } else {
        gauss / (1..=60).rev().fold(x, |d, k| x + k as f64 / 2.0 / d)
    }
}

/// `frames` rows of [`LATENT_DIM`] normals. The counters depend on the frame
/// count, so a shorter window takes the first rows of a full window's draw.
pub fn seeded_noise(frames: usize, seed: u64) -> Vec<f32> {
    let half = frames * LATENT_DIM / 2;
    let key = [(seed >> 32) as u32, seed as u32];
    let mut out = vec![0.0f32; 2 * half];
    let upper = 1.0f32 - f32::EPSILON / 2.0;
    let normal = |bits: u32| {
        let u = (bits as f32 * (1.0 / 4_294_967_296.0)).min(upper) * 2.0 - upper;
        (erfinv(u as f64) * std::f64::consts::SQRT_2) as f32
    };
    for i in 0..half {
        let [a, b] = threefry2x32(key, [i as u32, (half + i) as u32]);
        out[i] = normal(a);
        out[half + i] = normal(b);
    }
    out
}

/// The noise of a song's window of `frames`. As in the release, every window
/// takes the first rows of the same draw. Windows start [`HOP_FRAMES`] apart,
/// so the frames two of them share still get different rows.
pub fn window_noise(seed: u64, frames: usize) -> Vec<f32> {
    let mut noise = seeded_noise(WINDOW_FRAMES, seed);
    noise.truncate(frames * LATENT_DIM);
    noise
}

// --- flow solvers ----------------------------------------------------------

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FlowSolver { Ab3, Midpoint, Euler }

impl FlowSolver {
    /// Model evaluations of `steps` intervals.
    pub fn evaluations(self, steps: usize) -> usize {
        match self { Self::Ab3 => steps + 1, Self::Midpoint => 2 * steps, Self::Euler => steps }
    }
}

/// `steps + 1` times from 1 (noise) to 0 (clean).
pub fn flow_times(steps: usize, shift: f64) -> Vec<f64> {
    (0..=steps).map(|i| {
        let u = 1.0 - i as f64 / steps as f64;
        shift * u / (1.0 + (shift - 1.0) * u)
    }).collect()
}

/// Weights of past velocities, newest first, that carry the state from
/// `start` to `end`: the mean over the step of each node's Lagrange basis.
fn adams_bashforth(nodes: &[f64], start: f64, end: f64) -> Vec<f64> {
    // Two Gauss points integrate up to cubics exactly; the basis is quadratic.
    let (mid, reach) = ((start + end) / 2.0, (end - start) / 2.0 / 3f64.sqrt());
    (0..nodes.len()).map(|i| [mid - reach, mid + reach].iter().map(|x| {
        (0..nodes.len()).filter(|&j| j != i).map(|j| (x - nodes[j]) / (nodes[i] - nodes[j])).product::<f64>()
    }).sum::<f64>() / 2.0).collect()
}

/// Integrate the flow from `noise` to the clean latents. `velocity(state, t)`
/// is the state's time derivative; `t` runs from 1 to 0.
pub fn solve_flow(solver: FlowSolver, steps: usize, shift: f64, noise: &[f32], velocity: &mut dyn FnMut(&[f32], f64) -> Result<Vec<f32>>) -> Result<Vec<f32>> {
    if steps == 0 { return Err(DiffusionError::workflow("flash flow needs at least one step")); }
    let times = flow_times(steps, shift);
    if !(shift > 0.0) || times.iter().any(|t| !t.is_finite()) {
        return Err(DiffusionError::workflow(format!("flash flow shift {shift} is not a positive number")));
    }
    let mut velocity = |state: &[f32], t: f64| {
        let v = velocity(state, t)?;
        if v.len() != state.len() { return Err(DiffusionError::model(format!("flash velocity has {} values for {}", v.len(), state.len()))); }
        Ok(v)
    };
    let mut state = noise.to_vec();
    let mut history: Vec<(f64, Vec<f32>)> = Vec::new();
    for (i, w) in times.windows(2).enumerate() {
        let (start, end) = (w[0], w[1]);
        let first = velocity(&state, start)?;
        let step = (end - start) as f32;
        // One midpoint step starts the multistep history.
        if solver == FlowSolver::Midpoint || (solver == FlowSolver::Ab3 && i == 0) {
            let half: Vec<f32> = state.iter().zip(&first).map(|(x, v)| x + step / 2.0 * v).collect();
            let middle = velocity(&half, (start + end) / 2.0)?;
            for (x, v) in state.iter_mut().zip(&middle) { *x += step * v; }
            if solver == FlowSolver::Ab3 { history.push((start, first)); }
            continue;
        }
        history.insert(0, (start, first));
        history.truncate(if solver == FlowSolver::Ab3 { 3 } else { 1 });
        let nodes: Vec<f64> = history.iter().map(|h| h.0).collect();
        for (weight, (_, v)) in adams_bashforth(&nodes, start, end).iter().zip(&history) {
            let scale = step * *weight as f32;
            for (x, v) in state.iter_mut().zip(v) { *x += scale * v; }
        }
    }
    Ok(state)
}

// --- the window timeline ---------------------------------------------------

pub const WINDOW_FRAMES: usize = 768;
/// Frames a window shares with the one before it.
pub const CONTEXT_FRAMES: usize = 256;
pub const HOP_FRAMES: usize = WINDOW_FRAMES - CONTEXT_FRAMES;
/// Shared frames at the seam that are rendered again and blended.
pub const REDO_FRAMES: usize = 16;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Window { pub start: usize, pub end: usize, pub overlap: usize }

impl Window {
    pub fn frames(&self) -> usize { self.end - self.start }
    /// Shared frames that stay exactly as the window before rendered them.
    pub fn locked(&self) -> usize { self.overlap - self.overlap.min(REDO_FRAMES) }
}

pub fn windows(frames: usize) -> Vec<Window> {
    let mut out: Vec<Window> = Vec::new();
    while out.last().map_or(0, |w| w.end) < frames {
        let previous = out.last().map_or(0, |w| w.end);
        let overlap = previous.min(CONTEXT_FRAMES);
        let start = previous - overlap;
        out.push(Window { start, end: frames.min(start + WINDOW_FRAMES), overlap });
    }
    out
}

/// Put the shared frames of a finished window back: locked ones as they
/// were, the redone ones blended from the old render into the new.
pub fn join_overlap(window: Window, reference: &[f32], result: &mut [f32]) {
    let (locked, redo) = (window.locked(), window.overlap - window.locked());
    result[..locked * LATENT_DIM].copy_from_slice(&reference[..locked * LATENT_DIM]);
    for i in 0..redo {
        let weight = if redo > 1 { i as f32 / (redo - 1) as f32 } else { 0.0 };
        let row = (locked + i) * LATENT_DIM..(locked + i + 1) * LATENT_DIM;
        for (new, old) in result[row.clone()].iter_mut().zip(&reference[row]) { *new = old + weight * (*new - old); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLAN: &str = "<think>\nbpm: 120\ncaption: 'A bright pop song: it''s\n  warm, and #1'\nduration: 60\nkeyscale: F# minor\nlanguage: en\ntimesignature: '4'\n</think>";

    #[test]
    fn a_file_answers_to_prefixed_names() {
        // The loop file's own names; one of them has a dot of its own.
        let header = br#"{"dt_bias":{"dtype":"BF16","shape":[2],"data_offsets":[0,4]},"log_a":{"dtype":"BF16","shape":[2],"data_offsets":[4,8]},"projection.weight":{"dtype":"BF16","shape":[2,2],"data_offsets":[8,16]}}"#;
        let mut file = (header.len() as u64).to_le_bytes().to_vec();
        file.extend_from_slice(header);
        for v in 1..=8 { file.extend_from_slice(&((v as f32).to_bits() >> 16).to_le_bytes()[..2]); }
        let path = std::env::temp_dir().join(format!("ace_flash_alias_{}.safetensors", std::process::id()));
        std::fs::write(&path, file).unwrap();
        let read = || -> Result<_> {
            let w = FlashWeights::open_as(&path, "loop.")?;
            Ok((w.shape("loop.projection.weight"), w.shape("loop.weight"), w.rows_f32("loop.log_a", 0, 2)?, w.rows_f32("loop.projection.weight", 1, 1)?))
        };
        let got = read();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(got.unwrap(), (Some(vec![2, 2]), None, vec![3.0, 4.0], vec![7.0, 8.0]));
    }

    #[test]
    fn prompts_match_the_model_contract() {
        assert_eq!(chat_prompt(" pop ", "\u{feff}[Verse]\r\n hi (oh yeah) \r", true),
            "<|im_start|>system\n# Instruction\nGenerate audio semantic tokens based on the given conditions:<|im_end|>\n<|im_start|>user\n# Caption\npop\n\n# Lyric\n[Verse]\nhi (oh yeah)\n\n\n# Reference\nnone\nuse_abc: true<|im_end|>\n<|im_start|>assistant\n");
        assert!(chat_prompt("pop", "[Intro]\n\n[00:10]", false).contains("# Lyric\n[Instrumental]\n\n\n# Reference\nnone\nuse_abc: false<"));
        let plan = Plan::parse(PLAN).unwrap();
        assert_eq!(prompt_condition(&plan, "x", 59.2), "# Instruction\nGenerate audio semantic tokens based on the given conditions:\n\n# Caption\nA bright pop song: it's warm, and #1\n\n# Metas\n- bpm: 120\n- timesignature: 4\n- keyscale: F# minor\n- duration: 60 seconds\n<|endoftext|>\n");
        assert!(prompt_condition(&Plan::default(), " x ", 1.0).contains("# Caption\nx\n\n# Metas\n- bpm: N/A\n"));
        assert_eq!(lyric_condition(&plan, "hello"), "# Languages\nen\n\n# Lyric\nhello<|endoftext|>\n");
        for (lyrics, code) in [("[Verse]", "zxx"), ("", "zxx"), ("[Verse]\n東京の夜", "ja"), ("我爱你", "zh"), ("사랑", "ko"), ("la la", "en")] {
            assert_eq!(lyric_language(&Plan::default(), lyrics), code, "{lyrics}");
        }
    }

    #[test]
    fn requests_are_checked() {
        let mut r = FlashRequest::new("pop", "la", 1);
        r.validate().unwrap();
        r.seconds = Some(12.99);
        assert_eq!(r.given(), [("duration", "12.99".to_string())]);
        for (seconds, fits) in [(0.04, true), (600.0, true), (0.039, false), (0.0, false), (-1.0, false), (601.0, false), (f64::NAN, false), (f64::INFINITY, false)] {
            r.seconds = Some(seconds);
            assert_eq!(r.validate().is_ok(), fits, "{seconds}");
        }
        assert!(FlashRequest::new(" ", "", 1).validate().is_err());
        // The headings count, and whatever passes reaches the model whole.
        let room = PROMPT_CHARS - user_prompt("", "b").chars().count() + 1;
        for (caption, lyrics) in [("é".repeat(room - 4), "b\nbb"), ("a".into(), &"b".repeat(room - 1)[..])] {
            let fits = FlashRequest::new(caption, lyrics, 1);
            fits.validate().unwrap();
            assert!(chat_prompt(&fits.caption, lyrics, false).contains(&format!("\n# Lyric\n{lyrics}\n\n\n# Reference\n")));
            assert!(FlashRequest::new(format!("{}a", fits.caption), lyrics, 1).validate().is_err());
        }
        r = FlashRequest::new("pop", "", 1);
        (r.keyscale, r.timesignature) = (Some("Eb minor".into()), Some("6/8".into()));
        assert_eq!(r.given(), [("keyscale", "E♭ minor".to_string()), ("timesignature", "6".into())]);
        r.keyscale = Some("A minor\n</think>".into());
        assert!(r.validate().is_err());
        for (score, fits) in [("", false), ("   ", false), ("<abc>  </abc>", false), ("\n<abc>\n</abc>\n", false), ("ab|", true), ("<abc>ab|</abc>", true)] {
            for use_abc in [true, false] {
                let r = FlashRequest { score: Some(score.into()), use_abc, ..FlashRequest::new("pop", "", 1) };
                assert_eq!(r.validate().is_ok(), fits, "{score:?}");
            }
        }
    }

    #[test]
    fn plans_parse_flat_yaml_and_refuse_the_rest() {
        let plan = Plan::parse(PLAN).unwrap();
        assert_eq!((plan.get("caption"), plan.seconds()), (Some("A bright pop song: it's warm, and #1"), Some(60.0)));
        assert_eq!((plan.get("keyscale"), plan.get("timesignature")), (Some("F# minor"), Some("4")));
        assert_eq!(["60", "12.99", "0.04", "600"].map(|s| Plan::parse(&format!("duration: {s}")).unwrap().music_budget()), [1500, 324, 1, 15_000]);
        let block = Plan::parse("<think>\nbpm: N/A\ncaption: >-\n  a\n  b\n\n  c\nduration: 30.5 # s\nextra: x\n</think>").unwrap();
        assert_eq!((block.get("bpm"), block.get("caption"), block.seconds()), (None, Some("a b\nc"), Some(30.5)));
        assert_eq!(Plan::parse("duration: 5\ncaption: \"a\\n\\\"b\\u00e9\"").unwrap().get("caption"), Some("a\n\"b\u{e9}"));
        for bad in ["bpm: 90", "duration: 0", "duration: 0.01", "duration: 0.039", "duration: 601", "duration: nan", "duration: soon", "duration: 5\nloose words",
            "duration: 5\ncaption: 'open", "duration: 5\ncaption: a: b", "duration: 5\ncaption: [a]", "  x\nduration: 5"] {
            assert!(Plan::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn requested_fields_cut_the_plan() {
        let cut = |given: &[(&'static str, String)]| given_plan_prefix(PLAN, given).unwrap();
        assert_eq!(cut(&[("bpm", "120.0".into()), ("duration", "60".into())]), None);
        assert_eq!(cut(&[("bpm", "90".into())]).unwrap(), "<think>\nbpm: 90\n");
        assert!(cut(&[("duration", "61".into())]).unwrap().ends_with("#1'\nduration: 61\n"));
        let sparse = |field| given_plan_prefix("<think>\nbpm: 1\nlanguage: en\n</think>", &[(field, "x".into())]).unwrap().unwrap();
        assert_eq!(sparse("keyscale"), "<think>\nbpm: 1\nkeyscale: x\n");
        assert_eq!(sparse("timesignature"), "<think>\nbpm: 1\nlanguage: en\ntimesignature: x\n");
        let tight = |field| given_plan_prefix("<think>duration: 9</think>", &[(field, "x".into())]).unwrap().unwrap();
        assert_eq!((tight("bpm"), tight("keyscale")), ("<think>\nbpm: x\n".into(), "<think>duration: 9\nkeyscale: x\n".into()));
    }

    #[test]
    fn the_plan_follows_its_score() {
        let score = "X:1\nM:3/4\nQ:1/4=96\nK:Bbm\nabc|";
        let plan = Plan::parse(&plan_following_score(PLAN, score, &[("bpm", "120".into())]).unwrap()).unwrap();
        assert_eq!((plan.get("bpm"), plan.get("keyscale"), plan.get("timesignature")), (Some("120"), Some("B♭ minor"), Some("3")));
        assert_eq!(plan.get("caption"), Some("A bright pop song: it's warm, and #1"));
        let same = "M:4/4\nQ:1/4=120\nK:F#m\n";
        assert_eq!(plan_following_score(PLAN, same, &[]).unwrap(), PLAN);
        let added = plan_following_score("<think>\nduration: 9\n</think>", score, &[]).unwrap();
        assert_eq!(added, "<think>\nbpm: 96\nduration: 9\nkeyscale: B♭ minor\ntimesignature: 3\n</think>");
        let tight = plan_following_score("<think>\nduration: 9</think>", score, &[]).unwrap();
        assert_eq!(tight, "<think>\nbpm: 96\nduration: 9\nkeyscale: B♭ minor\ntimesignature: 3\n</think>");
        assert_eq!(plan_following_score(PLAN, "K:♭B\n", &[]).unwrap(), PLAN);
        assert_eq!(["1/4=96", "3/8=60", "120", "1/4=x", "1/0=9"].map(abc_tempo), [Some(96.0), Some(90.0), Some(120.0), None, None]);
        assert_eq!(["C", "Dmaj", "Bbm", "F# clef=bass"].map(|k| abc_key(k).unwrap()), ["C major", "D major", "B♭ minor", "F# major"]);
        for key in ["E dorian", "", "none", "♭B", "B♭", "é", "A♭♭♭"] { assert_eq!(abc_key(key), None, "{key}"); }
    }

    #[test]
    fn a_cut_score_keeps_whole_bars() {
        assert_eq!(completed_abc_prefix("K:C|\nabc|de"), Some("K:C|\nabc|"));
        assert_eq!(completed_abc_prefix("K:C\n\"A|B\"ab %x|\ncd"), None);
        assert_eq!(completed_abc_prefix("ab|]\n% a | b\nc"), Some("ab|]"));
        assert_eq!(closed_score("<abc>\nab|\n</abc>"), "\n<abc>\nab|\n</abc>");
        assert_eq!(closed_score("ab|"), "\n<abc>\nab|\n</abc>");
    }

    #[test]
    fn noise_is_threefry_through_erfinv() {
        // Random123's known answers for threefry2x32-20.
        assert_eq!(threefry2x32([0, 0], [0, 0]), [0x6b20_0159, 0x99ba_4efe]);
        assert_eq!(threefry2x32([!0, !0], [!0, !0]), [0x1cb9_96fc, 0xbb00_2be7]);
        assert_eq!(threefry2x32([0x1319_8a2e, 0x0370_7344], [0x243f_6a88, 0x85a3_08d3]), [0xc492_3a9c, 0x483d_f7a0]);
        for (x, y) in [(0.5, 0.476_936_276_204_469_9), (-0.9, -1.163_087_153_676_674), (0.999_999, 3.458_910_737_279_5), (0.0, 0.0)] {
            assert!((erfinv(x) - y).abs() < 1e-9, "{x}: {}", erfinv(x));
        }
        let noise = seeded_noise(WINDOW_FRAMES, 7);
        assert_eq!(noise.len(), WINDOW_FRAMES * LATENT_DIM);
        assert_eq!(noise, seeded_noise(WINDOW_FRAMES, 7));
        assert_ne!(noise[..64], seeded_noise(WINDOW_FRAMES, 7 << 32)[..64]);
        // A short window takes a full one's first rows, and the rows two
        // windows give their shared frames are unrelated.
        assert_eq!(window_noise(7, WINDOW_FRAMES), noise);
        assert_eq!(window_noise(7, 12), noise[..12 * LATENT_DIM]);
        let tail = &noise[HOP_FRAMES * LATENT_DIM..];
        let along = tail.iter().zip(&noise).map(|(a, b)| (a * b) as f64).sum::<f64>() / tail.len() as f64;
        assert!(along.abs() < 0.03, "shared frames correlate: {along}");
        let n = noise.len() as f64;
        let mean = noise.iter().map(|&v| v as f64).sum::<f64>() / n;
        let var = noise.iter().map(|&v| (v as f64).powi(2)).sum::<f64>() / n;
        assert!(mean.abs() < 0.015 && (var - 1.0).abs() < 0.02, "{mean} {var}");
    }

    #[test]
    fn solvers_converge_at_their_order() {
        assert_eq!(flow_times(2, 1.0), [1.0, 0.5, 0.0]);
        assert_eq!(flow_times(2, 3.0), [1.0, 0.75, 0.0]);
        let close = |a: Vec<f64>, b: &[f64]| assert!(a.iter().zip(b).all(|(a, b)| (a - b).abs() < 1e-12), "{a:?}");
        close(adams_bashforth(&[1.0], 1.0, 0.9), &[1.0]);
        close(adams_bashforth(&[0.9, 1.0], 0.9, 0.8), &[1.5, -0.5]);
        close(adams_bashforth(&[0.8, 0.9, 1.0], 0.8, 0.7), &[23.0 / 12.0, -16.0 / 12.0, 5.0 / 12.0]);
        // x' = x + t from t = 1, x = 1 is 3 e^(t-1) - t - 1.
        let error = |solver: FlowSolver, steps: usize| {
            let mut calls = 0;
            let x = solve_flow(solver, steps, 1.0, &[1.0], &mut |x, t| { calls += 1; Ok(vec![x[0] + t as f32]) }).unwrap();
            assert_eq!(calls, solver.evaluations(steps));
            (x[0] as f64 - (3.0 * (-1f64).exp() - 1.0)).abs()
        };
        assert_eq!(FlowSolver::Ab3.evaluations(15), 16);
        for (solver, order) in [(FlowSolver::Euler, 1.0), (FlowSolver::Midpoint, 2.0), (FlowSolver::Ab3, 3.0)] {
            let rate = (error(solver, 8) / error(solver, 16)).log2();
            assert!((rate - order).abs() < 0.5, "{solver:?} converges at order {rate}");
        }
        let solve = |steps, shift| solve_flow(FlowSolver::Ab3, steps, shift, &[1.0], &mut |x, _| Ok(x.to_vec()));
        assert!(solve(1, 3.0).is_ok() && solve(0, 1.0).is_err());
        for shift in [0.0, -1.0, 1.0e-300, f64::NAN, f64::INFINITY] { assert!(solve(2, shift).is_err(), "{shift}"); }
        // The midpoint's velocity is checked like the first.
        let short = solve_flow(FlowSolver::Midpoint, 1, 1.0, &[1.0, 1.0], &mut |x, t| Ok(x[..if t == 1.0 { 2 } else { 1 }].to_vec()));
        assert!(short.is_err());
    }

    #[test]
    fn windows_overlap_and_join() {
        let w = |start, end, overlap| Window { start, end, overlap };
        assert_eq!(windows(0), []);
        assert_eq!(windows(100), [w(0, 100, 0)]);
        assert_eq!(windows(768), [w(0, 768, 0)]);
        assert_eq!(windows(1500), [w(0, 768, 0), w(512, 1280, 256), w(1024, 1500, 256)]);
        assert_eq!(windows(769)[1], w(512, 769, 256));
        assert_eq!(windows(1500)[1].locked(), 240);
        assert_eq!(HOP_FRAMES, 512);
        let mut new = vec![1.0; 768 * LATENT_DIM];
        join_overlap(w(512, 1280, 256), &vec![0.0; 256 * LATENT_DIM], &mut new);
        let row = |i: usize| new[i * LATENT_DIM];
        assert_eq!((row(0), row(239), row(240), row(255), row(256)), (0.0, 0.0, 0.0, 1.0, 1.0));
        assert!((row(247) - 7.0 / 15.0).abs() < 1e-6);
    }
}
