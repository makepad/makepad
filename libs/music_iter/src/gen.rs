//! The model's side of the loop: writing a song as a whole Score from a
//! request (one reply, one ```splash block, repaired with the loader's and
//! the loops' errors), and learning: reading the rated songs' Scores and
//! verdicts and rewriting MUSIC-AGENTS.md's learned rules.
//!
//! A [`Writer`] is one blocking chat turn; [`ClaudeCode`] is Stage's chat
//! provider (the person's `claude` CLI, Opus 5.5 unless
//! `STAGE_MUSIC_MODEL` names another). Each song runs on its own thread, so
//! a batch's songs are written and rendered in parallel.
//!
//! A written song is checked before it is kept (both channels, every section
//! audible, an ending within the length, every cycle's errors), and a
//! producer's revision is shown the render as a picture.

use crate::card::{Card, Opts};
use crate::render::{render_song_checked, RenderError, Song};
use makepad_ai_hub::chat_wire::{ChatMessage, ChatRole};
use makepad_ai_hub::providers::claude::ClaudeCodeChatProvider;
use makepad_ai_hub::providers::provider::{ChatProvider, ProviderEvent, TurnInput};
use makepad_score_live::compose::Composer;
use makepad_score_live::model::AuthoredDoc;
use makepad_score_live::{PrepareControl, RenderOpts, Rendered};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

/// A picture a writer is shown.
pub use makepad_ai_hub::providers::provider::ToolImage;

/// Activity of the turns a panel owns. Silence changes the status only;
/// cancellation remains the person's choice through the turn's flag.
#[derive(Clone, Default)]
pub struct TurnMonitor {
    turns: Arc<Mutex<Vec<Weak<TurnActivity>>>>,
}

/// Held for one running turn. Dropping it removes that turn from the
/// monitor, including when its worker unwinds.
pub struct TurnActivity {
    last_progress: Mutex<Instant>,
}

impl TurnMonitor {
    pub fn begin(&self) -> Arc<TurnActivity> {
        let activity = Arc::new(TurnActivity { last_progress: Mutex::new(Instant::now()) });
        let mut turns = self.turns.lock().unwrap_or_else(|e| e.into_inner());
        turns.retain(|turn| turn.strong_count() > 0);
        turns.push(Arc::downgrade(&activity));
        activity
    }

    pub fn not_responding(&self) -> bool {
        let mut turns = self.turns.lock().unwrap_or_else(|e| e.into_inner());
        let mut quiet = false;
        turns.retain(|turn| {
            let Some(turn) = turn.upgrade() else { return false };
            quiet |= turn.last_progress.lock().unwrap_or_else(|e| e.into_inner()).elapsed() >= Duration::from_secs(60);
            true
        });
        quiet
    }
}

impl TurnActivity {
    /// Tokens, reasoning, status changes and tool events are all progress.
    pub fn progress(&self) {
        *self.last_progress.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
    }
}

/// One blocking chat turn: the system text and the conversation so far
/// (user, assistant, user, …), the reply's text.
pub trait Writer: Send + Sync {
    fn chat(&self, system: &str, turns: &[String], cancel: &dyn Fn() -> bool) -> Result<String, String>;
    fn label(&self) -> String;

    /// A turn with the tools of one MCP server (`mcp`: the
    /// `{"mcpServers":{…}}` config and the `--allowedTools` pattern), which
    /// the model calls as often as it likes within the turn; a writer
    /// without tools answers as [`Writer::chat`].
    fn chat_with(&self, system: &str, turns: &[String], cancel: &dyn Fn() -> bool, mcp: Option<&(String, String)>) -> Result<String, String> {
        let _ = mcp;
        self.chat(system, turns, cancel)
    }

    /// A turn whose last message comes with `images` to look at; a writer
    /// without vision answers as [`Writer::chat`].
    fn chat_seeing(&self, system: &str, turns: &[String], cancel: &dyn Fn() -> bool, images: &[ToolImage]) -> Result<String, String> {
        let _ = images;
        self.chat(system, turns, cancel)
    }
}

pub const DEFAULT_MODEL: &str = "claude-opus-5-5[1m]";

pub struct ClaudeCode {
    pub model: String,
    pub monitor: TurnMonitor,
}

impl Default for ClaudeCode {
    fn default() -> Self {
        ClaudeCode { model: std::env::var("STAGE_MUSIC_MODEL").unwrap_or_else(|_| DEFAULT_MODEL.into()), monitor: TurnMonitor::default() }
    }
}

impl Writer for ClaudeCode {
    fn chat(&self, system: &str, turns: &[String], cancel: &dyn Fn() -> bool) -> Result<String, String> {
        self.chat_with(system, turns, cancel, None)
    }

    fn chat_with(&self, system: &str, turns: &[String], cancel: &dyn Fn() -> bool, mcp: Option<&(String, String)>) -> Result<String, String> {
        self.turn(system, turns, cancel, mcp, &[])
    }

    fn chat_seeing(&self, system: &str, turns: &[String], cancel: &dyn Fn() -> bool, images: &[ToolImage]) -> Result<String, String> {
        match self.turn(system, turns, cancel, None, images) {
            // A picture the model cannot take costs the picture, not the turn.
            Err(e) if !images.is_empty() && !cancel() => {
                eprintln!("the turn with a picture failed ({e}); asking again in text");
                self.turn(system, turns, cancel, None, &[])
            }
            reply => reply,
        }
    }

    fn label(&self) -> String {
        self.model.clone()
    }
}

impl ClaudeCode {
    fn turn(&self, system: &str, turns: &[String], cancel: &dyn Fn() -> bool, mcp: Option<&(String, String)>, images: &[ToolImage]) -> Result<String, String> {
        if cancel() {
            return Err("cancelled".into());
        }
        let activity = self.monitor.begin();
        let mut provider = ClaudeCodeChatProvider::new(Some(self.model.clone()));
        if let Some((config, allowed)) = mcp {
            provider = provider.with_mcp(config.clone(), allowed.clone());
        }
        let messages = turns.iter().enumerate().map(|(i, t)| ChatMessage::new(if i % 2 == 0 { ChatRole::User } else { ChatRole::Assistant }, t.clone())).collect();
        let mut input = TurnInput::new(system.to_string(), messages);
        input.tools_enabled = false;
        if !images.is_empty() {
            if let Err(e) = provider.attach_tool_images(images.to_vec()) {
                eprintln!("no picture for the model: {e}");
            }
        }
        provider.begin_turn(&input)?;
        let mut text = String::new();
        // The turn waits on the model's reply: it holds no CPU (a host pool's permit)
        // meanwhile, so the host's other jobs keep their workers.
        let mut result = Err("cancelled".to_string());
        makepad_core_util::blocking::wait_off_cpu("a model's reply", || {
            result = 'turn: loop {
                if cancel() {
                    provider.cancel();
                    break 'turn Err("cancelled".into());
                }
                let events = provider.poll();
                if !events.is_empty() {
                    activity.progress();
                }
                for event in events {
                    match event {
                        ProviderEvent::Delta(d) => text.push_str(&d),
                        ProviderEvent::Done { text: all } => break 'turn Ok(if all.is_empty() { text } else { all }),
                        ProviderEvent::Error(e) => break 'turn Err(e),
                        _ => {}
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            };
        });
        result
    }
}

/// What the person asks a batch for.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Request {
    pub prompt: String,
    /// The style markers switched on ("deep house", "melancholic", …).
    pub markers: Vec<String>,
    /// About how long each song runs.
    pub seconds: u32,
}

impl Request {
    pub fn text(&self) -> String {
        let mut out = String::new();
        if !self.prompt.trim().is_empty() {
            out.push_str(&format!("Brief: {}\n", self.prompt.trim()));
        }
        if !self.markers.is_empty() {
            out.push_str(&format!("Style: {}\n", self.markers.join(", ")));
        }
        out.push_str(&format!("Length: about {} seconds\n", self.seconds));
        out
    }
}

const SYSTEM_HEAD: &str = "You are the composer of a music generator. You write one complete, finished song as a Score (the Splash document described in the guide below): its instruments, loops, FX, mix and master chain, sections and arrangement. The person listens to several songs per batch and rates them; what they liked and disliked is distilled into the guide's \"Learned from listening\" rules, which override everything else: follow them.\n\nYou have no tools: you answer once, with the whole score. Where the guide names a `score_` tool, it is speaking of the app's interactive chat.\n\nReply with exactly:\nTITLE: <a short title>\nIDEA: <one sentence: the form, the sound palette, the groove, the harmony and the hook you chose>\nthen the whole score in one ```splash code block, and nothing after it. Never use comment directives (//@...). The song must end: its last section has `next: @stop`.\n\nProduction rules (a song that breaks them sounds amateur):\n- Form: sections of 4 or 8 bars (a 1-bar break or fill is the only exception; 16 only in a song over 90 seconds); a thin intro, development, a fuller peak, and an ending that resolves. Something changes every 4 bars: a layer enters or leaves, a fill, a filter or level move, a variation of the hook. Follow the guide's short forms for the length asked.\n- Transitions: mark every section boundary: a drum fill, a riser or reverse swell, a crash on the downbeat, or a 1-beat drop-out.\n- Sounds: use the named presets (`Synth{preset: @saw_lead}` …), kits and Ironfish programs as they are; do not set a node-level `cutoff:` on leads, plucks or stabs (it replaces the patch's filter sweep and dulls it); a pad or bass may be darkened. Use the General MIDI SoundFont only for acoustic instruments (piano, guitars, orchestral, sax, flute), never for synth roles.\n- Top end: hats, shakers or rides play through the peak sections, accented, 12 to 18 dB under the kick; no lowpass below 6 kHz on leads; reverb `damp` 9000 or more; no high-shelf cuts on the lead.\n- Low end: duck the bass under the kick, or keep bass notes off the kick.\n- Level: finish with the guide's master chain and set the limiter's gain for the genre's loudness.\n\n";

pub fn system() -> String {
    format!("{SYSTEM_HEAD}{}", crate::context::score_guide())
}

/// One song's brief from the director: its title and the whole card.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Concept {
    pub title: String,
    pub card: String,
}

/// The fields a concept card has, in order.
pub const CONCEPT_FIELDS: [&str; 12] = ["TITLE", "SUBGENRE", "TEMPO", "KEY", "PROGRESSION", "PALETTE", "FORM", "FEEL", "MOOD", "LEAD", "HOOK", "DIFFERS"];

const DIRECTOR_SYSTEM: &str = "You are the director of a music generator. A person asks for a batch of short songs; {n} composers will each write one song, in parallel, from a concept card you give them, and the person rates them to teach the generator their taste. Your job is VARIETY WITH INTENT: {n} clearly different songs, each a strong, idiomatic take on the brief. A batch where the songs share a key, a tempo band, a progression family, a palette or a title is a failed batch.\n\nSpread the {n} cards across these axes, so no two cards share more than two of them: sub-genre (use the guide's genre and era palettes), tempo (spread at least 25 bpm across the batch, unless the brief fixes a tempo), key and mode (different tonics; mix major, minor and modal), progression family, sound palette (lead, bass, pads, drums: name the engine's presets, recipes, kits, Ironfish programs or General MIDI instruments from the guide), form, rhythm feel (straight, swung, half-time, four-on-the-floor, broken), mood, lead voice, and title (unrelated titles, none reused from recent batches). Honour the brief, the style markers and the guide's Learned-from-listening rules (they are the person's taste); avoid the keys, progressions, titles and palettes of the recent batches unless the person liked them.\n\nReply with exactly {n} cards, each starting with a line `=== CONCEPT k` (k = 1..{n}), then one line per field, in this order: TITLE, SUBGENRE, TEMPO (a bpm), KEY (tonic and mode), PROGRESSION (chord symbols), PALETTE, FORM (sections with bar counts that fit the length), FEEL, MOOD, LEAD, HOOK (the motif's idea in a few words), DIFFERS (one line: how this card differs from the others). Nothing else.";

pub fn director_system(n: usize) -> String {
    format!("{}\n\n# The production guide\n\n{}", DIRECTOR_SYSTEM.replace("{n}", &n.to_string()), crate::context::read())
}

/// The director's message: the request and what recent batches did.
pub fn director_prompt(req: &Request, n: usize, history: &str) -> String {
    let mut out = format!("Plan a batch of {n} songs.\n\n{}", req.text());
    out.push_str(&format!("Every song is about {} seconds: plan forms that fit (at B bpm, about {}*B/240 bars of 4/4).\n", req.seconds, req.seconds));
    if history.trim().is_empty() {
        out.push_str("\nNo recent batches.\n");
    } else {
        out.push_str(&format!("\nRecent batches (title, key, tempo, palette, the person's ratings): do not repeat their titles, keys and progressions, and move away from what was disliked:\n{history}\n"));
    }
    out
}

/// The cards of a director's reply.
pub fn parse_concepts(reply: &str) -> Vec<Concept> {
    reply
        .split("=== CONCEPT")
        .skip(1)
        .filter_map(|part| {
            let body: Vec<&str> = part.lines().skip(1).map(str::trim).filter(|l| !l.is_empty() && !l.starts_with("```")).collect();
            let title = body.iter().find_map(|l| l.strip_prefix("TITLE:")).map(|t| t.trim().to_string())?;
            Some(Concept { title, card: body.join("\n") })
        })
        .collect()
}

/// Ask the director for `n` cards (one more turn if it gave too few or
/// repeated a title).
/// What the director is told about the song library's tools, when it has
/// them.
const DIRECTOR_TOOLS: &str = "\n\n# Real songs to ground the cards in\n\nYou have two tools on a library of real songs as MIDI: `midi_lookup` finds songs by decade, genre, tag, artist or title (\"80s synthpop\", \"italo disco\", \"artist:jan hammer\"), and `midi_transcribe` reads one as compact text: its tempo, key, form, parts and instruments, and per bar its chords and each part on a sixteenth grid (detail `chords`, `drums`, `melody` or `bass`, and `bars` such as 1-16, keep it short). When the brief names an era, a style or an artist, look up two or three fitting songs, read their form, groove and harmony (chords and drums, 8-16 bars), and ground the cards in what you read: tempos, forms, drum patterns, progressions, palettes. Never copy a melody or a whole progression; a card says what it takes from a reference in its PALETTE or FEEL line. Skip the tools when the brief needs no reference.";

pub fn direct(writer: &dyn Writer, req: &Request, n: usize, history: &str, cancel: &makepad_score_live::PrepareControl) -> Result<Vec<Concept>, String> {
    let tools = crate::context::midi_tools();
    let system = if tools.is_some() { format!("{}{DIRECTOR_TOOLS}", director_system(n)) } else { director_system(n) };
    let mut turns = vec![director_prompt(req, n, history)];
    for _ in 0..2 {
        let reply = writer.chat_with(&system, &turns, &|| cancel.is_cancelled(), tools.as_ref())?;
        let cards = parse_concepts(&reply);
        let mut titles: Vec<String> = cards.iter().map(|c| c.title.to_lowercase()).collect();
        titles.sort();
        titles.dedup();
        if cards.len() >= n && titles.len() >= n {
            return Ok(cards.into_iter().take(n).collect());
        }
        turns.push(reply);
        turns.push(format!("That gave {} cards with {} distinct titles; send exactly {n} cards, all different, in the format asked.", cards.len(), titles.len()));
    }
    Err("the director did not plan the batch".into())
}

/// The first message for song `k` of `n` of a batch.
pub fn song_prompt(req: &Request, k: usize, n: usize, recent: &str, concept: Option<&Concept>) -> String {
    let bars = |bpm: f64| (req.seconds as f64 * bpm / 240.0).round();
    let mut out = format!("Write song {} of {n} of this batch.\n\n{}\n", k + 1, req.text());
    if let Some(c) = concept {
        out.push_str(&format!("Your concept card from the director. Follow it: its title, sub-genre, tempo, key, progression, palette, form, feel, mood, lead and hook (adapt a detail only when the engine cannot do it). The batch's other songs follow other cards, so do not drift toward a generic version of the brief.\n{}\n\n", c.card));
    }
    out.push_str(&format!(
        "Fit the length: at a tempo of B bpm in 4/4, {} seconds is about {}·B/240 bars (e.g. {} bars at 120 bpm, {} at 128).\n",
        req.seconds, req.seconds, bars(120.0), bars(128.0)
    ));
    if n > 1 && concept.is_none() {
        out.push_str("The batch's songs are heard side by side to learn what the person likes, so make this one clearly its own: within the brief and style, choose its tempo, sound palette, groove, form and hook independently of the obvious first idea");
        out.push_str(&format!(" (this is variation {} of {n}).\n", k + 1));
    }
    // One reference excerpt when the style matches one (the request, the
    // markers and the card's sub-genre and palette).
    let style = format!("{} {} {}", req.prompt, req.markers.join(" "), concept.map_or("", |c| c.card.as_str()));
    if let Some(reference) = crate::context::reference_for(&style) {
        out.push('\n');
        out.push_str(&reference);
    }
    if !recent.trim().is_empty() {
        out.push_str(&format!("\nThe person's last verdicts (what to avoid repeating and what to keep):\n{recent}\n"));
    }
    out
}

/// TITLE, IDEA and the score of a reply.
pub fn parse_song(reply: &str) -> Option<(String, String, String)> {
    let line = |key: &str| reply.lines().find_map(|l| l.trim().strip_prefix(key).map(|v| v.trim().to_string())).unwrap_or_default();
    let mut source = None;
    let mut rest = reply;
    while let Some(at) = rest.find("```") {
        let after = &rest[at + 3..];
        let body_start = after.find('\n').map_or(after.len(), |n| n + 1);
        let Some(end) = after[body_start..].find("```") else { break };
        let body = &after[body_start..body_start + end];
        if body.contains("Score{") {
            source = Some(body.trim().to_string() + "\n");
        }
        rest = &after[body_start + end + 3..];
    }
    let source = source.or_else(|| reply.find("use mod.score").map(|at| reply[at..].trim().to_string() + "\n"))?;
    Some((line("TITLE:"), line("IDEA:"), source))
}

/// A song as written and rendered.
pub struct Written {
    pub title: String,
    pub idea: String,
    pub source: String,
    pub song: Song,
    /// Model turns it took (1 = first try).
    pub turns: usize,
    /// The conversation so far (a revision continues it).
    pub history: Vec<String>,
}

/// How a song's writing goes, for the list.
#[derive(Clone, Debug, PartialEq)]
pub enum Progress {
    Writing { turn: usize },
    /// A producer's revision of a song that played.
    Revising,
    Rendering,
}

/// Write song `k` of `n`, render it (mix, stems, dry lead) and repair what
/// does not load or whose loops fail, up to `max_turns` model turns.
pub fn write_song(writer: &dyn Writer, system: &str, req: &Request, k: usize, n: usize, recent: &str, concept: Option<&Concept>, cancel: &makepad_score_live::PrepareControl, progress: &dyn Fn(Progress)) -> Result<Written, String> {
    write_from(writer, system, req, vec![song_prompt(req, k, n, recent, concept)], &[], cancel, progress)
}

/// Continue a conversation whose last message asks for a whole song: up to
/// three turns until one loads and plays. `images` go with the first turn.
pub fn write_from(writer: &dyn Writer, system: &str, req: &Request, mut turns: Vec<String>, images: &[ToolImage], cancel: &makepad_score_live::PrepareControl, progress: &dyn Fn(Progress)) -> Result<Written, String> {
    const MAX_TURNS: usize = 3;
    let mut last_error = String::new();
    for turn in 1..=MAX_TURNS {
        progress(Progress::Writing { turn });
        let images = if turn == 1 { images } else { &[] };
        let reply = if images.is_empty() { writer.chat(system, &turns, &|| cancel.is_cancelled())? } else { writer.chat_seeing(system, &turns, &|| cancel.is_cancelled(), images)? };
        turns.push(reply.clone());
        let problem = match parse_song(&reply) {
            None => "Your reply had no ```splash block with a whole score (`use mod.score.*` … `Score{…}`). Send the whole song again in the format asked.".to_string(),
            Some((title, idea, source)) => {
                progress(Progress::Rendering);
                let cap = req.seconds as f64 * 1.6 + 12.0;
                let length = match makepad_score_live::model::read_document_controlled(&source, cancel) {
                    Ok(read) => Some(makepad_score_live::render::natural_length(&read.doc)),
                    Err(error @ (makepad_score_live::LoadError::Unfinished { .. } | makepad_score_live::LoadError::Memory { .. })) => return Err(error.to_string()),
                    Err(makepad_score_live::LoadError::Cancelled) => return Err("the song was cancelled".into()),
                    Err(makepad_score_live::LoadError::Problems(_)) => None,
                };
                let opts = RenderOpts { seconds: length.map(|s| s.min(cap)), ..RenderOpts::default() };
                match render_song_checked(&source, &opts, true, cancel) {
                    _ if cancel.is_cancelled() => return Err("the song was cancelled".into()),
                    Ok(song) => match song_problem(&song, &source, cap, cancel) {
                        None => return Ok(Written { title, idea, source, song, turns: turn, history: turns }),
                        Some(problem) => format!("{problem}\nFix it and send the whole song again in the same format."),
                    },
                    Err(RenderError::Load(error @ (makepad_score_live::LoadError::Unfinished { .. } | makepad_score_live::LoadError::Memory { .. }))) => return Err(error.to_string()),
                    Err(error) => format!("The score does not load:\n{}\nFix it and send the whole song again in the same format.", error.into_message()),
                }
            }
        };
        last_error = problem.clone();
        turns.push(problem);
    }
    Err(format!("no playable song after {MAX_TURNS} turns: {}", last_error.lines().next().unwrap_or("")))
}

/// The scorecard's targets for what was asked: the genre of the brief and
/// the style markers.
pub fn card_opts(req: &Request) -> Opts {
    Opts::for_style(&format!("{} {}", req.prompt, req.markers.join(" ")))
}

/// Why a rendered song cannot be kept: loops that failed in any cycle, a
/// song that does not end within its length (`cap` seconds of music), or
/// audio that is broken or mostly silent.
fn song_problem(song: &Song, source: &str, cap: f64, control: &PrepareControl) -> Option<String> {
    let errors = cycle_errors(song, source, control);
    if !errors.is_empty() {
        return Some(format!("The score loads but some loops fail while playing (they render silence):\n{}", errors.join("\n")));
    }
    let doc: &AuthoredDoc = &song.doc;
    let ends = doc.arrange.iter().any(|name| doc.sections.iter().any(|s| &s.name == name && s.next.as_deref() == Some("stop")));
    if !ends {
        return Some("The song never ends: arrange its sections and give the last one `next: @stop`.".into());
    }
    let music = makepad_score_live::render::natural_length(doc) - makepad_score_live::render::tail_seconds(doc);
    if music > cap {
        return Some(format!("The arrangement runs {music:.0} seconds and its ending is cut off; {cap:.0} is the most: shorten it."));
    }
    let mix = &song.mix;
    let frame = |beat: f64| ((mix.seconds_at(beat) * mix.rate as f64) as usize).min(mix.left.len());
    let end = doc.arrangement_beats();
    let beats: Vec<usize> = (0..=end.ceil() as usize).map(|b| frame((b as f64).min(end))).collect();
    let starts: Vec<&(f64, String)> = mix.sections.iter().filter(|s| s.0 < end).collect();
    let regions: Vec<(&str, std::ops::Range<usize>)> = starts.iter().enumerate()
        .filter_map(|(i, (from, name))| {
            let to = starts.get(i + 1).map_or(end, |next| next.0);
            // A bar of silence before a drop is a choice.
            (to - from >= 2.0 * mix.beats_per_bar).then(|| (name.as_str(), frame(*from)..frame(to)))
        })
        .collect();
    audio_problem(&mix.left, &mix.right, &beats, &regions)
}

/// What is wrong with the samples themselves: `beats` are the frames where
/// the music's beats start and end, `regions` its sections.
fn audio_problem(left: &[f32], right: &[f32], beats: &[usize], regions: &[(&str, std::ops::Range<usize>)]) -> Option<String> {
    if left.iter().chain(right).any(|v| !v.is_finite()) {
        return Some("The render has samples that are not finite numbers: a filter or feedback setting blows up.".into());
    }
    let sounds = |r: &std::ops::Range<usize>| [left, right].iter().any(|c| c.get(r.clone()).is_some_and(|c| c.iter().any(|v| v.abs() > 1e-3)));
    if !sounds(&(0..left.len().min(right.len()))) {
        return Some("The score renders silence.".into());
    }
    if let Some((name, _)) = regions.iter().find(|(_, r)| !r.is_empty() && !sounds(r)) {
        return Some(format!("Section `{name}` renders silence."));
    }
    let windows: Vec<std::ops::Range<usize>> = beats.windows(2).filter(|w| w[1] > w[0]).map(|w| w[0]..w[1]).collect();
    let heard = windows.iter().filter(|w| sounds(w)).count();
    (heard * 3 < windows.len()).then(|| format!("The song is mostly silence: only {heard} of its {} beats make a sound.", windows.len()))
}

/// Every runtime error of every cycle up to the arrangement's end (the
/// render keeps only each loop's last cycle's).
fn cycle_errors(song: &Song, source: &str, control: &PrepareControl) -> Vec<String> {
    let mut out: Vec<String> = song.mix.errors.iter().map(|d| format!("{d:?}")).collect();
    if let Ok(loaded) = makepad_score_live::model::read_document_controlled(source, control) {
        let end = loaded.doc.arrangement_beats();
        let mut composer = Composer::new(loaded);
        let (mut events, mut beat) = (Vec::new(), 0.0);
        while beat < end && out.len() < 12 && !control.is_cancelled() {
            // Shorter than any cycle worth the name, so each cycle's error is seen.
            beat = (beat + 0.25f64).min(end);
            composer.pump(beat, &mut events);
            events.clear();
            composer.history.clear();
            composer.osc_out.clear();
            composer.tempo_out.clear();
            composer.automation_out.clear();
            for error in composer.errors() {
                let text = format!("{error:?}");
                if !out.contains(&text) {
                    out.push(text);
                }
            }
        }
    }
    out.truncate(12);
    out
}

/// The render as a picture for the model: spectrogram over waveform, with
/// bar ticks and section lines.
pub fn picture(mix: &Rendered) -> Option<ToolImage> {
    let png = makepad_score_live::listen::render_audio_picture_png(&mix.left, &mix.right, mix.rate, &mix.sections, mix.bpm, mix.beats_per_bar)?;
    Some(ToolImage { label: "spectrogram and waveform of the render".into(), png: png.into() })
}

/// [`picture`] as a tool result carries it.
pub fn picture_base64(mix: &Rendered) -> Option<String> {
    let image = picture(mix)?;
    String::from_utf8(makepad_ai_hub::makepad_base64::base64_encode(&image.png, &makepad_ai_hub::makepad_base64::BASE64_STANDARD)).ok()
}

/// What the picture shows, for the message it comes with.
const PICTURE_NOTE: &str = "If a picture comes with this message it is your render: a log-frequency spectrogram (35 Hz to 11 kHz, dashed guides at 63, 250, 1k, 4k and 10k Hz) over its waveform, ticks at bars and lines at sections. Look for a muddy 200-500 Hz band, an empty top, soft transients and whether the peak looks bigger than what leads to it.";

/// The producer's notes on a rendered song: the scorecard's weak lines and
/// what the arrangement lacks, as a request for a revised whole song; None
/// when there is nothing worth a revision.
pub fn critique(song: &Song, card: &Card) -> Option<String> {
    let mut notes: Vec<String> = card.weakest(4).iter().filter(|m| m.score < 75.0).map(|m| format!("- {} ({:.0}/100): {}. Fix: {}", m.key, m.score, m.value, m.fix)).collect();
    let bpb = song.mix.beats_per_bar.max(1.0);
    let sections = &song.mix.sections;
    let short: Vec<String> = sections.windows(2).filter(|w| (w[1].0 - w[0].0) / bpb < 4.0).map(|w| w[0].1.clone()).collect();
    if !short.is_empty() {
        notes.push(format!("- sections shorter than 4 bars ({}): build sections of 4 or 8 bars; a 1-bar break or fill is the only exception", short.join(", ")));
    }
    if sections.len() < 3 {
        notes.push("- fewer than three sections: give it an intro, a development and an ending".into());
    }
    (!notes.is_empty()).then(|| format!(
        "A producer listened to the render. Revise the song to fix these points, keeping its concept, title, key, tempo and hook, and every part it has:\n{}\n{PICTURE_NOTE}\nSend the whole revised song in the same format.",
        notes.join("\n")
    ))
}

/// A rated song as the learner reads it.
pub struct Rated<'a> {
    pub label: String,
    pub title: &'a str,
    pub idea: &'a str,
    pub source: &'a str,
    /// (aspect, liked) for the rated aspects only.
    pub ratings: Vec<(&'static str, bool)>,
    pub feedback: &'a str,
    pub card: Option<String>,
    /// The director's concept card it was written from.
    pub concept: &'a str,
}

const LEARN_SYSTEM: &str = "You maintain the \"Learned from listening\" section of MUSIC-AGENTS.md, the production guide a music AI reads before it writes a song as a Score (a Splash document). The person listened to songs that AI wrote and rated aspects of each (up = liked, down = disliked; an aspect without a rating says nothing and must be ignored) and sometimes wrote a comment. You get each rated song's concept card (the director's plan: sub-genre, tempo, key, progression, palette, form, feel, mood), its Score source, its ratings, the comment and an objective scorecard.\n\nWork out WHY: compare the songs whose aspect was liked with those whose same aspect was disliked, and find what the Score sources concretely did differently (tempo, instruments and presets, drum patterns and velocities, bass rhythm and register, chord voicings and progressions, hook shape and repetition, section lengths and layering, FX and levels). Learn at two levels: the CONCEPT (which sub-genres, tempos, moods, palettes, forms the person likes or rejects, e.g. `do: favour darkwave and minimal wave for 80s requests; their cold drum machines were liked twice`) and the CRAFT inside a song. Then rewrite the section's rule list:\n- one line per rule: `YYYY-MM-DD do: <rule, concrete, with numbers or Score terms where possible>; <short why>` or `YYYY-MM-DD don't: ...` (use the date given for new rules, keep old rules' dates);\n- never paste the person's raw words; write the cause behind the reaction as a rule that applies to the next song;\n- merge a new rule with an old one on the same point; delete old rules the new verdicts contradict; keep the rest;\n- each rule at most about 35 words: a general rule for the next song, not a description of one song's exact notes or bar plan (one example value is fine);
- a rule only from evidence: an aspect rated on at least one song; prefer patterns seen on several songs;\n- at most 30 lines.\n\nReply with the whole new rule list in one ```md code block (only the `- ` lines), then a line `CHANGES:` and one short paragraph on what you added, merged or removed and why.";

/// The learner's message.
pub fn learn_prompt(rated: &[Rated], rules: &[String], today: &str) -> String {
    let mut out = format!("Today is {today}.\n\nThe current rules:\n");
    if rules.is_empty() {
        out.push_str("(none yet)\n");
    }
    for r in rules {
        out.push_str(&format!("- {r}\n"));
    }
    for s in rated {
        out.push_str(&format!("\n## {} \"{}\"\nIdea: {}\n", s.label, s.title, s.idea));
        if !s.concept.trim().is_empty() {
            out.push_str(&format!("Concept card:\n{}\n", s.concept.trim()));
        }
        let ups: Vec<&str> = s.ratings.iter().filter(|(_, up)| *up).map(|(a, _)| *a).collect();
        let downs: Vec<&str> = s.ratings.iter().filter(|(_, up)| !*up).map(|(a, _)| *a).collect();
        out.push_str(&format!("Liked: {}\nDisliked: {}\n", if ups.is_empty() { "-".into() } else { ups.join(", ") }, if downs.is_empty() { "-".into() } else { downs.join(", ") }));
        if !s.feedback.trim().is_empty() {
            out.push_str(&format!("Comment: {}\n", s.feedback.trim()));
        }
        if let Some(card) = &s.card {
            out.push_str(card);
        }
        out.push_str(&format!("```splash\n{}\n```\n", s.source.trim()));
    }
    out
}

/// The rules and the CHANGES paragraph of a learner's reply.
pub fn parse_rules(reply: &str) -> Option<(Vec<String>, String)> {
    let start = reply.find("```")?;
    let after = &reply[start + 3..];
    let body_start = after.find('\n')? + 1;
    let end = after[body_start..].find("```")?;
    let rules: Vec<String> = after[body_start..body_start + end].lines().filter_map(|l| l.trim().strip_prefix("- ")).map(|l| l.trim().to_string()).filter(|l| !l.is_empty() && l != "(none yet)").collect();
    let changes = reply.find("CHANGES:").map(|at| reply[at + 8..].trim().to_string()).unwrap_or_default();
    Some((rules, changes))
}

/// Ask the learner for the new rules.
pub fn learn(writer: &dyn Writer, rated: &[Rated], rules: &[String], today: &str, cancel: &AtomicBool) -> Result<(Vec<String>, String), String> {
    let reply = writer.chat(LEARN_SYSTEM, &[learn_prompt(rated, rules, today)], &|| cancel.load(Ordering::Relaxed))?;
    let (mut new, changes) = parse_rules(&reply).ok_or_else(|| "the learner's reply had no rule list".to_string())?;
    new.truncate(30);
    Ok((new, changes))
}

/// A writer for tests and offline runs: replies from a closure.
pub struct Scripted<F: Fn(&str, &[String]) -> Result<String, String> + Send + Sync>(pub F);

impl<F: Fn(&str, &[String]) -> Result<String, String> + Send + Sync> Writer for Scripted<F> {
    fn chat(&self, system: &str, turns: &[String], _cancel: &dyn Fn() -> bool) -> Result<String, String> {
        (self.0)(system, turns)
    }

    fn label(&self) -> String {
        "scripted".into()
    }
}

pub type SharedWriter = Arc<dyn Writer>;

#[cfg(test)]
mod song_tests {
    use super::*;

    const SONG: &str = "use mod.score.*\nlet clock = Clock{bpm: 120}\nlet kit = Drums{kit: @analog_hybrid}\nlet kick = Loop{play: kit hits: \"x...x...x...x...\" amp: 0.9}\nlet a = Section{bars: 2 loops: [kick] next: @stop}\nScore{clock kit kick a arrange: [a]}\n";

    #[test]
    fn a_part_on_the_right_alone_is_sound_and_silence_and_bad_samples_are_not() {
        let tone: Vec<f32> = (0..4000).map(|i| (i as f32 * 0.2).sin() * 0.5).collect();
        let silent = vec![0.0f32; 4000];
        let beats = [0, 1000, 2000, 3000, 4000];
        let all = [("a", 0..4000)];
        assert_eq!(audio_problem(&silent, &tone, &beats, &all), None, "the right channel counts");
        assert!(audio_problem(&silent, &silent, &beats, &all).unwrap().contains("silence"));
        let mut click = silent.clone();
        click[10] = 0.9;
        assert!(audio_problem(&click, &silent, &beats, &[]).unwrap().contains("mostly silence"));
        let mut half = silent.clone();
        half[..2000].copy_from_slice(&tone[..2000]);
        assert!(audio_problem(&half, &half, &beats, &[("a", 0..2000), ("b", 2000..4000)]).unwrap().contains("Section `b`"));
        let mut bad = tone.clone();
        bad[5] = f32::NAN;
        assert!(audio_problem(&tone, &bad, &beats, &all).unwrap().contains("finite"));
    }

    #[test]
    fn a_song_must_end_within_its_length_and_every_cycle_is_checked() {
        let control = PrepareControl::default();
        let check = |src: &str, cap: f64| {
            let song = crate::render::render_song(src, &RenderOpts { seconds: Some(4.0), ..RenderOpts::default() }, false, &control).unwrap();
            song_problem(&song, src, cap, &control)
        };
        assert_eq!(check(SONG, 24.0), None);
        assert!(check(&SONG.replace(" next: @stop", ""), 24.0).unwrap().contains("never ends"));
        assert!(check(SONG, 2.0).unwrap().contains("cut off"));
        // An error in the second cycle that the third does not repeat.
        let flaky = SONG.replace("hits: \"x...x...x...x...\"", "beats: 4 code: fn(i) { if i == 1 { let n = @c4 + 12 play(n) } hit(@kick) sleep(4) }").replace("bars: 2", "bars: 3");
        let problem = check(&flaky, 24.0);
        assert!(problem.as_ref().is_some_and(|p| p.contains("fail while playing")), "{problem:?}");
    }

    #[test]
    fn a_revision_turn_carries_the_render_as_a_picture_once() {
        struct Looks(Mutex<Vec<usize>>);
        impl Writer for Looks {
            fn chat(&self, _: &str, _: &[String], _: &dyn Fn() -> bool) -> Result<String, String> {
                self.0.lock().unwrap().push(0);
                Ok(format!("TITLE: A\n```splash\n{SONG}```"))
            }
            fn chat_seeing(&self, _: &str, _: &[String], _: &dyn Fn() -> bool, images: &[ToolImage]) -> Result<String, String> {
                makepad_ai_hub::providers::provider::validate_tool_images(images)?;
                self.0.lock().unwrap().push(images.len());
                Ok("no score yet".into())
            }
            fn label(&self) -> String {
                "looks".into()
            }
        }
        let control = PrepareControl::default();
        let song = crate::render::render_song(SONG, &RenderOpts { seconds: Some(4.0), ..RenderOpts::default() }, false, &control).unwrap();
        let images: Vec<ToolImage> = picture(&song.mix).into_iter().collect();
        assert_eq!(images.len(), 1);
        assert!(picture_base64(&song.mix).unwrap().len() < 900 * 1024, "a tool result can carry it");
        let writer = Looks(Mutex::new(Vec::new()));
        let request = Request { seconds: 8, ..Request::default() };
        write_from(&writer, "", &request, vec!["revise".into()], &images, &control, &|_| {}).unwrap();
        assert_eq!(*writer.0.lock().unwrap(), [1, 0], "the picture goes with the first turn only");
    }

    #[test]
    fn the_prompts_fit_the_batch() {
        let composer = system();
        for chat_only in ["Work in small steps", "score_listen", "score_guide", "instrument_search", "midi_lookup", "score_render"] {
            assert!(!composer.contains(chat_only), "the composer has no tools: {chat_only}");
        }
        assert!(composer.contains("## Mixing and mastering") && composer.contains("## Learned from listening"));
        let director = director_system(3);
        assert!(director.contains("exactly 3 cards") && !director.contains("five"));
        let jazz = card_opts(&Request { prompt: "a late jazz trio".into(), ..Request::default() });
        assert_eq!(jazz.genre, crate::card::GenreProfile::AcousticBand);
        let ambient = card_opts(&Request { markers: vec!["ambient".into()], ..Request::default() });
        assert_eq!(ambient.genre, crate::card::GenreProfile::Ambient);
    }
}

#[cfg(test)]
mod monitor_tests {
    use super::*;

    fn backdate(activity: &TurnActivity, by: Duration) {
        *activity.last_progress.lock().unwrap() = Instant::now().checked_sub(by).unwrap();
    }

    #[test]
    fn a_fresh_turn_is_responding() {
        let monitor = TurnMonitor::default();
        let _turn = monitor.begin();
        assert!(!monitor.not_responding());
    }

    #[test]
    fn a_silent_turn_is_not_responding_until_progress_arrives() {
        let monitor = TurnMonitor::default();
        let turn = monitor.begin();
        backdate(&turn, Duration::from_secs(61));
        assert!(monitor.not_responding());
        turn.progress();
        assert!(!monitor.not_responding());
    }

    #[test]
    fn a_finished_turn_no_longer_counts() {
        let monitor = TurnMonitor::default();
        let turn = monitor.begin();
        backdate(&turn, Duration::from_secs(61));
        drop(turn);
        assert!(!monitor.not_responding());
    }

    #[test]
    fn a_cancelled_turn_never_starts() {
        let writer = ClaudeCode::default();
        let cancel = AtomicBool::new(true);
        assert_eq!(writer.chat_with("s", &["hi".into()], &|| cancel.load(Ordering::Relaxed), None), Err("cancelled".to_string()));
        assert!(!writer.monitor.not_responding());
    }
}
