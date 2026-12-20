//! A batch: the songs one Generate wrote for a request, their ratings and
//! comments, and the rules learned from them. The songs are written and
//! rendered on their own threads at once; [`Run::poll`] hands the host each
//! song as it moves on, so the first can be heard while the rest arrive.
//!
//! On disk (`~/makepad/local/music-iter/batches/bNNN/`, `MUSIC_ITER_DIR`
//! moves the root): `request.txt`; per song `sK.splash`, `sK.wav`,
//! `sK.card.tsv`, `sK.meta` (title, idea); `ratings.tsv`; `rules.md` (the
//! rules before and after learning, and what changed). `log.md` at the
//! root keeps every batch's songs, ratings and rule changes in order.

use crate::card::{self, Card};
use crate::gen::{self, Progress, Request, SharedWriter};
use crate::render::{Role, Song};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;

/// What the person rates, each optionally up or down.
pub const ASPECTS: [&str; 7] = ["structure", "instruments", "melody", "drums", "bass", "harmony", "mix"];

pub fn root() -> PathBuf {
    match std::env::var_os("MUSIC_ITER_DIR") {
        Some(dir) => PathBuf::from(dir),
        None => PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join("makepad/local/music-iter"),
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum State {
    /// The director is planning the batch's concepts.
    Waiting,
    Writing { turn: usize },
    Rendering,
    /// Revising after a producer's notes (the first version plays already
    /// on disk).
    Revising,
    Ready,
    Failed(String),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub state: State,
    pub title: String,
    pub idea: String,
    pub source: String,
    pub card: Option<Card>,
    pub seconds: f64,
    /// Per aspect of [`ASPECTS`]: None (not rated), up, down.
    pub ratings: [Option<bool>; 7],
    pub feedback: String,
    /// The director's concept card (empty when it wrote without one).
    pub concept: String,
}

impl Default for Entry {
    fn default() -> Self {
        Entry { state: State::Waiting, title: String::new(), idea: String::new(), source: String::new(), card: None, seconds: 0.0, ratings: [None; 7], feedback: String::new(), concept: String::new() }
    }
}

impl Entry {
    pub fn rated(&self) -> bool {
        self.ratings.iter().any(Option::is_some) || !self.feedback.trim().is_empty()
    }
}

pub struct Batch {
    pub id: u32,
    pub dir: PathBuf,
    pub request: Request,
    pub songs: Vec<Entry>,
}

/// A song moved on.
pub enum Update {
    State(usize, State),
    /// The director's card for a song.
    Concept(usize, gen::Concept),
    Ready { index: usize, title: String, idea: String, source: String, card: Card, seconds: f64 },
}

pub struct Run {
    rx: Receiver<Update>,
    pub cancel: makepad_score_live::PrepareControl,
    pending: usize,
}

impl Run {
    /// Apply what arrived to `batch`; true when anything changed.
    pub fn poll(&mut self, batch: &mut Batch) -> bool {
        let mut changed = false;
        while let Ok(update) = self.rx.try_recv() {
            changed = true;
            match update {
                Update::Concept(i, c) => {
                    let e = &mut batch.songs[i];
                    (e.title, e.concept) = (c.title, c.card);
                }
                Update::State(i, state) => {
                    if matches!(state, State::Failed(_)) {
                        self.pending -= 1;
                    }
                    batch.songs[i].state = state;
                }
                Update::Ready { index, title, idea, source, card, seconds } => {
                    self.pending -= 1;
                    let e = &mut batch.songs[index];
                    (e.title, e.idea, e.source, e.card, e.seconds, e.state) = (title, idea, source, Some(card), seconds, State::Ready);
                }
            }
        }
        changed
    }

    pub fn done(&self) -> bool {
        self.pending == 0
    }

    pub fn stop(&self) {
        self.cancel.cancel();
    }
}

/// What a caught panic said, for the song it ended.
fn panic_text(panic: &(dyn std::any::Any + Send)) -> String {
    match (panic.downcast_ref::<&str>(), panic.downcast_ref::<String>()) {
        (Some(s), _) => s.to_string(),
        (_, Some(s)) => s.clone(),
        _ => "a panic without a message".into(),
    }
}

fn next_id(root: &Path) -> u32 {
    std::fs::read_dir(root.join("batches")).map_or(0, |dir| dir.filter_map(|e| e.ok()?.file_name().to_str()?.strip_prefix('b')?.parse::<u32>().ok()).max().unwrap_or(0)) + 1
}

/// Instructions per document read while reviewing history or composing a batch song.
const SONG_INSTRUCTION_BUDGET: u64 = 4_000_000;

/// What a revision must keep: the card's lines, the parts that play and the
/// shapes of the hook.
#[derive(Clone, Default)]
struct Reading {
    card: Card,
    roles: Vec<Role>,
    /// Four-note interval shapes of the lead line.
    hook: HashSet<[i32; 3]>,
    /// The same of every melodic loop, where a hook may have moved.
    melodic: HashSet<[i32; 3]>,
}

impl Reading {
    fn of(song: &Song, card: Card) -> Reading {
        let roles = Role::ALL.into_iter().filter(|role| song.roles.iter().any(|(name, r)| r == role && song.mix.played.iter().any(|p| &p.loop_name == name))).collect();
        let (mut hook, mut melodic, mut highest) = (HashSet::new(), HashSet::new(), f32::MIN);
        for (name, _) in song.roles.iter().filter(|(_, r)| matches!(r, Role::Other | Role::Vocals)) {
            let mut notes: Vec<(f64, f32)> = song.mix.played.iter().filter(|p| &p.loop_name == name && !p.hit).map(|p| (p.beat, p.note)).collect();
            let all = notes.len();
            // The top note of each onset.
            notes.sort_by(|a, b| a.0.total_cmp(&b.0).then(b.1.total_cmp(&a.1)));
            notes.dedup_by(|b, a| (a.0 - b.0).abs() < 1e-6);
            let shapes: HashSet<[i32; 3]> = notes.windows(4).map(|w| [0, 1, 2].map(|i| (w[i + 1].1 - w[i].1).round() as i32)).collect();
            let height = notes.iter().map(|n| n.1).sum::<f32>() / notes.len().max(1) as f32;
            if notes.len() >= 8 && all * 10 <= notes.len() * 13 && height > highest {
                (hook, highest) = (shapes.clone(), height);
            }
            melodic.extend(shapes);
        }
        Reading { card, roles, hook, melodic }
    }
}

/// Why a revision is not kept over the song it revises; None when it is
/// better by the card and loses nothing.
fn veto(before: &Reading, after: &Reading) -> Option<String> {
    let verdict = card::compare(&before.card, &after.card);
    if let Some((key, was, now)) = verdict.regressions.first() {
        return Some(format!("{key} fell {was:.0} -> {now:.0}"));
    }
    for m in &before.card.metrics {
        // "parts" is only there when something is buried.
        if m.key != "parts" && after.card.get(&m.key).is_none() {
            return Some(format!("{} can no longer be measured", m.key));
        }
    }
    if let Some(buried) = after.card.get("parts").filter(|m| before.card.get("parts").is_none() && 100.0 - m.score > card::REGRESSION) {
        return Some(format!("a part is buried: {}", buried.value));
    }
    if let Some(role) = before.roles.iter().find(|role| !after.roles.contains(role)) {
        return Some(format!("the {} part is gone", role.name()));
    }
    if let (Some(was), Some(now)) = (before.card.get("peaks"), after.card.get("peaks")) {
        if now.score < 99.0 && now.score < was.score {
            return Some(format!("it breaks the peak ceiling: {}", now.value));
        }
    }
    if !before.hook.is_empty() && before.hook.intersection(&after.melodic).count() * 2 < before.hook.len() {
        return Some("the hook is gone".into());
    }
    (!verdict.keep).then(|| "no better".into())
}

/// One composer: write song `k` from its card, render, score and keep it.
#[allow(clippy::too_many_arguments)]
fn compose(k: usize, n: usize, concept: Option<gen::Concept>, writer: &dyn gen::Writer, system: &str, request: &Request, recent: &str, cancel: &makepad_score_live::PrepareControl, dir: &Path, tx: &std::sync::mpsc::Sender<Update>) {
    let cancel = &cancel.with_instruction_budget(SONG_INSTRUCTION_BUDGET);
    let progress = |p: Progress| {
        let _ = tx.send(Update::State(k, match p {
            Progress::Writing { turn } => State::Writing { turn },
            Progress::Revising => State::Revising,
            Progress::Rendering => State::Rendering,
        }));
    };
    match gen::write_song(writer, system, request, k, n, recent, concept.as_ref(), cancel, &progress) {
        Ok(w) => {
            let opts = gen::card_opts(request);
            let card = card::score(&w.song, &opts);
            // One producer's pass: the weak lines and the form, as notes for
            // a revision, kept only when it scores better and loses nothing.
            let (w, card, revised) = match gen::critique(&w.song, &card) {
                Some(notes) if !cancel.is_cancelled() => {
                    progress(Progress::Revising);
                    let mut turns = w.history.clone();
                    turns.push(notes.clone());
                    let _ = std::fs::write(dir.join(format!("s{}.notes", k + 1)), &notes);
                    let images: Vec<_> = gen::picture(&w.song.mix).into_iter().collect();
                    match gen::write_from(writer, system, request, turns, &images, cancel, &|_| {}) {
                        Ok(r) => {
                            let rc = card::score(&r.song, &opts);
                            let totals = format!("card {:.0} -> {:.0}", card.total(), rc.total());
                            match veto(&Reading::of(&w.song, card.clone()), &Reading::of(&r.song, rc.clone())) {
                                None => (r, rc, format!("revised: {totals}")),
                                Some(why) => (w, card, format!("revision kept out: {totals} ({why})")),
                            }
                        }
                        Err(e) => {
                            eprintln!("song {} revision: {e}", k + 1);
                            (w, card, format!("revision failed: {e}"))
                        }
                    }
                }
                _ => (w, card, "no revision needed".to_string()),
            };
            if cancel.is_cancelled() {
                let _ = tx.send(Update::State(k, State::Failed("the song was cancelled".into())));
                return;
            }
            let name = format!("s{}", k + 1);
            let _ = std::fs::write(dir.join(format!("{name}.splash")), &w.source);
            let _ = std::fs::write(dir.join(format!("{name}.wav")), crate::render::wav(w.song.mix.rate, &w.song.mix.left, &w.song.mix.right));
            let _ = std::fs::write(dir.join(format!("{name}.card.tsv")), card.to_tsv());
            let _ = std::fs::write(dir.join(format!("{name}.meta")), format!("{}\n{}\nturns {}\n{revised}\n", w.title, w.idea, w.turns));
            let _ = tx.send(Update::Ready { index: k, title: w.title, idea: w.idea, source: w.source, card, seconds: w.song.mix.seconds() });
        }
        Err(e) => {
            eprintln!("song {}: {e}", k + 1);
            let _ = std::fs::write(dir.join(format!("s{}.failed", k + 1)), &e);
            let _ = tx.send(Update::State(k, State::Failed(e)));
        }
    }
}

impl Batch {
    /// A new batch of `n` songs, written and rendered at once.
    pub fn start(writer: SharedWriter, request: Request, n: usize, cancel: &makepad_score_live::PrepareControl) -> Result<(Batch, Run), String> {
        Batch::start_with(writer, request, n, None, cancel)
    }

    /// A new batch written from `cards` (no director): the same concepts
    /// again, e.g. to compare composers or patches before and after.
    pub fn start_with(writer: SharedWriter, request: Request, n: usize, cards: Option<Vec<gen::Concept>>, cancel: &makepad_score_live::PrepareControl) -> Result<(Batch, Run), String> {
        Self::start_on(writer, request, n, cards, Arc::new(|work| {
            std::thread::Builder::new().spawn(work).map(|_| ()).map_err(|e| e.to_string())
        }), cancel)
    }

    /// Schedule the director and each independent song on the host's executor.
    pub fn start_on(writer: SharedWriter, request: Request, n: usize, cards: Option<Vec<gen::Concept>>,
        dispatch: Arc<dyn Fn(Box<dyn FnOnce() + Send>) -> Result<(), String> + Send + Sync>,
        cancel: &makepad_score_live::PrepareControl,
    ) -> Result<(Batch, Run), String> {
        let n = cards.as_ref().map_or(n, Vec::len);
        let root = root();
        let id = next_id(&root);
        let dir = root.join("batches").join(format!("b{id:03}"));
        std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        std::fs::write(dir.join("request.txt"), format!("{}model: {}\n", request.text(), writer.label())).map_err(|e| e.to_string())?;
        let (tx, rx) = channel();
        let cancel = cancel.clone();
        let director = (tx, writer, cancel.clone(), request.clone(), dir.clone());
        let composers = dispatch.clone();
        dispatch(Box::new(move || {
            let (tx, writer, cancel, request, dir) = director;
            // The batches before this one: its own folder is already there.
            let history = match history(&root, id - 1, 3, &cancel) {
                Ok(history) => history,
                Err(error) => {
                    let reason = match error {
                        makepad_score_live::LoadError::Cancelled => "stopped".into(),
                        other => other.to_string(),
                    };
                    for k in 0..n { let _ = tx.send(Update::State(k, State::Failed(reason.clone()))); }
                    return;
                }
            };
            let system = Arc::new(gen::system());
            let recent = Arc::new(verdicts_to(&root, id - 1));
            let planned = match cards {
                Some(cards) => Ok(cards),
                // a director that panics is a plan that failed: the composers still write
                None => std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| gen::direct(&*writer, &request, n, &history, &cancel)))
                    .unwrap_or_else(|p| Err(format!("the director panicked: {}", panic_text(&*p)))),
            };
            let concepts = match planned {
                Ok(cards) => {
                    let mut md = format!("# b{id:03} concepts\n");
                    for (k, c) in cards.iter().enumerate() {
                        md.push_str(&format!("\n## s{}\n{}\n", k + 1, c.card));
                        let _ = std::fs::write(dir.join(format!("s{}.concept", k + 1)), &c.card);
                        let _ = tx.send(Update::Concept(k, c.clone()));
                    }
                    let _ = std::fs::write(dir.join("concepts.md"), md);
                    cards.into_iter().map(Some).collect()
                }
                // Without a plan the composers still write, told to differ.
                Err(e) => {
                    let _ = std::fs::write(dir.join("concepts.failed"), &e);
                    vec![None; n]
                }
            };
            for (k, concept) in concepts.into_iter().enumerate() {
                if cancel.is_cancelled() {
                    let _ = tx.send(Update::State(k, State::Failed("stopped".into())));
                    continue;
                }
                let failure = tx.clone();
                let (tx, writer, cancel, system, recent, request, dir) = (tx.clone(), writer.clone(), cancel.clone(), system.clone(), recent.clone(), request.clone(), dir.clone());
                let started = composers(Box::new(move || {
                    // A composer that panics (writing, rendering or scoring) fails its song with
                    // the panic's text: a dead composer left its song at Rendering for ever.
                    let composed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| compose(k, n, concept, &*writer, &system, &request, &recent, &cancel, &dir, &tx)));
                    if let Err(p) = composed {
                        let e = format!("its composer panicked: {}", panic_text(&*p));
                        let _ = std::fs::write(dir.join(format!("s{}.failed", k + 1)), &e);
                        let _ = tx.send(Update::State(k, State::Failed(e)));
                    }
                }));
                if let Err(error) = started { let _ = failure.send(Update::State(k, State::Failed(error))); }
            }
        }))?;
        let songs = vec![Entry::default(); n];
        Ok((Batch { id, dir, request, songs }, Run { rx, cancel, pending: n }))
    }

    /// Reopen a batch from disk (its finished songs and ratings).
    pub fn open(dir: &Path) -> Option<Batch> {
        let id = dir.file_name()?.to_str()?.strip_prefix('b')?.parse().ok()?;
        let request_text = std::fs::read_to_string(dir.join("request.txt")).ok()?;
        let field = |key: &str| request_text.lines().find_map(|l| l.strip_prefix(key).map(|v| v.trim().to_string()));
        let request = Request {
            prompt: field("Brief:").unwrap_or_default(),
            markers: field("Style:").map(|s| s.split(", ").map(String::from).collect()).unwrap_or_default(),
            seconds: field("Length: about").and_then(|v| v.split(' ').next()?.parse().ok()).unwrap_or(30),
        };
        let mut songs = Vec::new();
        for k in 1.. {
            let name = format!("s{k}");
            let source = std::fs::read_to_string(dir.join(format!("{name}.splash")));
            let failed = std::fs::read_to_string(dir.join(format!("{name}.failed")));
            // A song with only its card was still being written (or the
            // app closed first).
            let planned = dir.join(format!("{name}.concept")).exists();
            if source.is_err() && failed.is_err() && !planned {
                break;
            }
            let meta = std::fs::read_to_string(dir.join(format!("{name}.meta"))).unwrap_or_default();
            let mut lines = meta.lines();
            let mut e = Entry { title: lines.next().unwrap_or("").into(), idea: lines.next().unwrap_or("").into(), ..Entry::default() };
            e.concept = std::fs::read_to_string(dir.join(format!("{name}.concept"))).unwrap_or_default();
            match source {
                Ok(source) => {
                    e.source = source;
                    e.card = std::fs::read_to_string(dir.join(format!("{name}.card.tsv"))).ok().map(|t| Card::from_tsv(&t));
                    e.state = State::Ready;
                    // 16-bit stereo at 48 kHz after a 44-byte header.
                    e.seconds = std::fs::metadata(dir.join(format!("{name}.wav"))).map_or(0.0, |m| m.len().saturating_sub(44) as f64 / (48_000.0 * 4.0));
                }
                Err(_) => e.state = State::Failed(failed.unwrap_or_else(|_| "the batch was still writing it when it was opened".into())),
            }
            songs.push(e);
        }
        let mut batch = Batch { id, dir: dir.to_path_buf(), request, songs };
        batch.read_ratings();
        Some(batch)
    }

    /// The newest batch on disk.
    pub fn latest() -> Option<Batch> {
        let id = next_id(&root()) - 1;
        (id > 0).then(|| Batch::open(&root().join("batches").join(format!("b{id:03}")))).flatten()
    }

    pub fn save_ratings(&self) {
        let mut out = String::from("song\t");
        out.push_str(&ASPECTS.join("\t"));
        out.push_str("\tfeedback\n");
        for (i, e) in self.songs.iter().enumerate() {
            out.push_str(&format!("s{}", i + 1));
            for r in e.ratings {
                out.push_str(match r {
                    Some(true) => "\tup",
                    Some(false) => "\tdown",
                    None => "\t",
                });
            }
            out.push_str(&format!("\t{}\n", e.feedback.replace(['\t', '\n'], " ")));
        }
        let _ = std::fs::write(self.dir.join("ratings.tsv"), out);
    }

    fn read_ratings(&mut self) {
        let Ok(text) = std::fs::read_to_string(self.dir.join("ratings.tsv")) else { return };
        for line in text.lines().skip(1) {
            let f: Vec<&str> = line.split('\t').collect();
            let Some(i) = f.first().and_then(|s| s.strip_prefix('s')?.parse::<usize>().ok()) else { continue };
            let Some(e) = self.songs.get_mut(i.wrapping_sub(1)) else { continue };
            for (a, slot) in e.ratings.iter_mut().enumerate() {
                *slot = match f.get(a + 1) {
                    Some(&"up") => Some(true),
                    Some(&"down") => Some(false),
                    _ => None,
                };
            }
            e.feedback = f.get(ASPECTS.len() + 1).unwrap_or(&"").to_string();
        }
    }

    /// The rated songs as the learner reads them.
    pub fn rated(&self) -> Vec<gen::Rated<'_>> {
        self.songs
            .iter()
            .enumerate()
            .filter(|(_, e)| e.state == State::Ready && e.rated())
            .map(|(i, e)| gen::Rated {
                label: format!("b{:03}/s{}", self.id, i + 1),
                title: &e.title,
                idea: &e.idea,
                source: &e.source,
                ratings: ASPECTS.iter().zip(e.ratings).filter_map(|(a, r)| r.map(|r| (*a, r))).collect(),
                feedback: &e.feedback,
                card: e.card.as_ref().map(Card::report),
                concept: &e.concept,
            })
            .collect()
    }
}

/// What learning did.
#[derive(Clone, Debug, PartialEq)]
pub struct Learned {
    pub before: Vec<String>,
    pub after: Vec<String>,
    pub changes: String,
}

impl Learned {
    pub fn added(&self) -> Vec<&String> {
        self.after.iter().filter(|r| !self.before.contains(r)).collect()
    }

    pub fn removed(&self) -> Vec<&String> {
        self.before.iter().filter(|r| !self.after.contains(r)).collect()
    }
}

/// Learn from the batch's ratings: the model rewrites the rules, they go
/// into MUSIC-AGENTS.md, and the batch's `rules.md` and the root's
/// `log.md` record it. Blocking (run it on a thread).
pub fn learn(writer: &dyn gen::Writer, batch: &Batch, cancel: &AtomicBool) -> Result<Learned, String> {
    batch.save_ratings();
    let rated = batch.rated();
    if rated.is_empty() {
        return Err("rate an aspect of a song (or write a comment) first".into());
    }
    let before = crate::context::learned(&crate::context::read());
    let (after, changes) = gen::learn(writer, &rated, &before, &crate::context::today(), cancel)?;
    crate::context::write_learned(&after)?;
    let learned = Learned { before, after, changes };
    let mut md = format!("# b{:03} rules\n\n## Changes\n{}\n\n## Added\n", batch.id, learned.changes);
    for r in learned.added() {
        md.push_str(&format!("+ {r}\n"));
    }
    md.push_str("\n## Removed or merged\n");
    for r in learned.removed() {
        md.push_str(&format!("- {r}\n"));
    }
    md.push_str("\n## Rules now\n");
    for r in &learned.after {
        md.push_str(&format!("- {r}\n"));
    }
    let _ = std::fs::write(batch.dir.join("rules.md"), &md);
    append_log(batch, Some(&learned));
    Ok(learned)
}

/// A batch's entry in `log.md`: its request, songs, ratings and the rule
/// changes learned from them.
pub fn append_log(batch: &Batch, learned: Option<&Learned>) {
    let mut out = format!("\n## b{:03} ({})\n{}", batch.id, crate::context::today(), batch.request.text());
    for (i, e) in batch.songs.iter().enumerate() {
        let ratings: Vec<String> = ASPECTS.iter().zip(e.ratings).filter_map(|(a, r)| r.map(|r| format!("{a} {}", if r { "up" } else { "down" }))).collect();
        let field = |key: &str| e.concept.lines().find_map(|l| l.strip_prefix(key)).map(|v| v.trim().to_string());
        if let (Some(genre), Some(tempo), Some(key)) = (field("SUBGENRE:"), field("TEMPO:"), field("KEY:")) {
            out.push_str(&format!("- s{} concept: {genre} · {tempo} · {key}\n", i + 1));
        }
        out.push_str(&format!(
            "- s{} \"{}\" card {}: {}{}\n",
            i + 1,
            e.title,
            e.card.as_ref().map_or("-".into(), |c| format!("{:.0}", c.total())),
            if ratings.is_empty() { "unrated".into() } else { ratings.join(", ") },
            if e.feedback.trim().is_empty() { String::new() } else { format!(" -- \"{}\"", e.feedback.trim()) }
        ));
    }
    if let Some(l) = learned {
        out.push_str(&format!("Rules: {}\n", l.changes.lines().next().unwrap_or("")));
        for r in l.added() {
            out.push_str(&format!("  + {r}\n"));
        }
        for r in l.removed() {
            out.push_str(&format!("  - {r}\n"));
        }
    }
    let path = root().join("log.md");
    let mut text = std::fs::read_to_string(&path).unwrap_or_else(|_| "# Music iteration log\n".into());
    text.push_str(&out);
    let _ = std::fs::write(path, text);
}

/// The last two batches' verdicts, short, for the next batch's prompt.
pub fn recent_verdicts(root: &Path) -> String {
    verdicts_to(root, next_id(root) - 1)
}

/// [`recent_verdicts`] as of batch `last`.
fn verdicts_to(root: &Path, last: u32) -> String {
    let mut out = String::new();
    for id in last.saturating_sub(1).max(1)..=last {
        let Some(b) = Batch::open(&root.join("batches").join(format!("b{id:03}"))) else { continue };
        for (i, e) in b.songs.iter().enumerate().filter(|(_, e)| e.rated()) {
            let ratings: Vec<String> = ASPECTS.iter().zip(e.ratings).filter_map(|(a, r)| r.map(|r| format!("{a} {}", if r { "liked" } else { "disliked" }))).collect();
            out.push_str(&format!("- b{id:03}/s{} \"{}\" ({}): {}{}\n", i + 1, e.title, e.idea, ratings.join(", "), if e.feedback.trim().is_empty() { String::new() } else { format!("; \"{}\"", e.feedback.trim()) }));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gen::Scripted;

    /// A batch with a scripted model: songs arrive (one after a repair),
    /// ratings round trip, learning rewrites the rules in a copy of the
    /// guide and the log records it. Then a batch whose workers panic: its
    /// songs fail with the panic's text and it ends.
    #[test]
    fn a_batch_writes_renders_rates_and_learns() {
        let dir = std::env::temp_dir().join(format!("music_iter_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let guide = dir.join("MUSIC-AGENTS.md");
        std::fs::write(&guide, makepad_score_live::guide::MUSIC_AGENTS).unwrap();
        std::env::set_var("MUSIC_ITER_DIR", &dir);
        std::env::set_var("MUSIC_AGENTS_MD", &guide);
        let song = "use mod.score.*\nlet clock = Clock{bpm: 120}\nlet kit = Drums{kit: @analog_hybrid}\nlet bass = Synth{preset: @acid}\nlet kick = Loop{play: kit hits: \"x...x...x...x...\" amp: 0.9}\nlet line = Loop{play: bass beats: 4 code: fn(i) { for s in 0..8 { play(choose([@a1 @c2 @e2]), {dur: 0.2}) sleep(0.5) } }}\nlet a = Section{bars: 4 loops: [kick line] next: @stop}\nScore{clock kit bass kick line a arrange: [a]}\n";
        let writer: SharedWriter = Arc::new(Scripted(move |system: &str, turns: &[String]| {
            if system.contains("You are the director") {
                let cards: String = (1..=2).map(|k| format!("=== CONCEPT {k}\nTITLE: Song {k}\nSUBGENRE: techno\nTEMPO: 12{k}\nKEY: A minor\nPROGRESSION: i\nPALETTE: 909\nFORM: a 4\nFEEL: straight\nMOOD: dark\nLEAD: acid\nHOOK: three notes\nDIFFERS: number {k}\n")).collect();
                return Ok(cards);
            }
            if system.contains("Learned from listening\" section") {
                return Ok("```md\n- 2026-10-01 do: a four-on-the-floor 909 kick; the drums were liked.\n```\nCHANGES: added one rule from the liked drums.".into());
            }
            // Song 2's first reply has no score: it is asked again.
            if turns[0].contains("song 2 of") && turns.len() == 1 {
                return Ok("TITLE: Nothing\nIDEA: none".into());
            }
            Ok(format!("TITLE: Test\nIDEA: a kick and an acid line\n```splash\n{song}```\n"))
        }));
        let req = Request { prompt: "a test".into(), markers: vec!["techno".into()], seconds: 8 };
        let (mut batch, mut run) = Batch::start(writer.clone(), req, 2, &makepad_score_live::PrepareControl::default()).unwrap();
        let t0 = std::time::Instant::now();
        while !run.done() && t0.elapsed().as_secs() < 120 {
            run.poll(&mut batch);
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(batch.songs.iter().all(|e| e.state == State::Ready), "{:?}", batch.songs.iter().map(|e| &e.state).collect::<Vec<_>>());
        assert!(batch.songs[0].card.as_ref().unwrap().total() > 0.0);
        assert!(batch.songs[1].concept.contains("TITLE: Song 2"), "each song carries its card");
        assert!(std::fs::read_to_string(batch.dir.join("concepts.md")).unwrap().contains("## s2"));
        batch.songs[0].ratings[3] = Some(true);
        batch.songs[1].ratings[2] = Some(false);
        batch.songs[1].feedback = "too busy".into();
        batch.save_ratings();
        let reopened = Batch::open(&batch.dir).unwrap();
        assert_eq!(reopened.songs[0].ratings[3], Some(true));
        assert_eq!(reopened.songs[1].feedback, "too busy");
        assert_eq!(reopened.rated().len(), 2);
        let learned = learn(&*writer, &reopened, &AtomicBool::new(false)).unwrap();
        assert_eq!(learned.added().len(), 1);
        assert_eq!(crate::context::learned(&std::fs::read_to_string(&guide).unwrap()), learned.after);
        assert!(std::fs::read_to_string(dir.join("log.md")).unwrap().contains("drums up"));
        assert!(recent_verdicts(&dir).contains("too busy"));
        let word = makepad_score_live::PrepareControl::default();
        let h = history(&dir, next_id(&dir) - 1, 3, &word).unwrap();
        let iterations = 512;
        let budgeted = word.with_instruction_budget(iterations);
        let slow = format!("use mod.score.*\nlet n = 0\nfor i in 0..{iterations} {{ n += i }}\nScore{{}}");
        let slow_path = batch.dir.join("s1.splash");
        std::fs::write(&slow_path, &slow).unwrap();
        let short_history = history(&dir, next_id(&dir) - 1, 3, &budgeted).unwrap();
        let reason = makepad_score_live::model::evaluated_palette_controlled(&slow, &budgeted).unwrap_err();
        assert!(matches!(reason, makepad_score_live::LoadError::Unfinished { .. }), "the history fixture exceeds the caller's budget");
        let (_, after) = short_history.split_once(&reason.to_string()).expect("history records the unfinished read");
        assert!(after.contains("too busy"), "history still includes the following song's feedback");
        std::fs::write(slow_path, &reopened.songs[0].source).unwrap();

        let writer = Scripted(|_: &str, turns: &[String]| {
            assert_eq!(turns.len(), 1, "an unfinished song must not be sent back for repair");
            Ok(format!("TITLE: Long\n```splash\n{slow}\n```"))
        });
        let (updates, _receiver) = channel();
        let index = reopened.songs.len();
        compose(index, index + 1, None, &writer, "", &reopened.request, "", &budgeted, &batch.dir, &updates);
        let recorded = std::fs::read_to_string(batch.dir.join(format!("s{}.failed", index + 1))).unwrap();
        assert_eq!(recorded, reason.to_string(), "the generated song records the same unfinished outcome");

        word.cancel();
        assert!(matches!(history(&dir, next_id(&dir) - 1, 3, &word), Err(makepad_score_live::LoadError::Cancelled)), "stopping the batch stops its history read");
        assert!(h.contains("(techno)") && h.contains("120 bpm") && h.contains("drums liked"), "{h}");
        // The next batch reads the batches before it, not its own empty folder.
        let seen = Arc::new(std::sync::Mutex::new(String::new()));
        let told = seen.clone();
        let next: SharedWriter = Arc::new(Scripted(move |system: &str, turns: &[String]| {
            if system.contains("You are the director") {
                told.lock().unwrap().push_str(&turns[0]);
                return Err("no plan".to_string());
            }
            told.lock().unwrap().push_str(&turns[0]);
            Err("no song".to_string())
        }));
        let before = next_id(&dir) - 1;
        let (mut after, mut run) = Batch::start(next, reopened.request.clone(), 1, &makepad_score_live::PrepareControl::default()).unwrap();
        let t0 = std::time::Instant::now();
        while !run.done() && t0.elapsed().as_secs() < 120 {
            run.poll(&mut after);
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let told = seen.lock().unwrap().clone();
        assert!(told.contains(&format!("b{before:03} (")) && !told.contains(&format!("b{:03} (", after.id)), "{told}");
        assert!(told.contains("too busy"), "the composer reads the last verdicts: {told}");
        assert!(std::fs::read_to_string(dir.join("log.md")).unwrap().contains("concept: techno"));
        // A director and composers that panic: each song fails with its panic's text and the
        // batch ends (a dead worker left its songs at Rendering, and its batch never ended).
        let boom: SharedWriter = Arc::new(Scripted(|system: &str, _: &[String]| -> Result<String, String> {
            if system.contains("You are the director") {
                panic!("a test director's panic");
            }
            panic!("a test composer's panic");
        }));
        let req = Request { prompt: "a panic".into(), markers: vec!["techno".into()], seconds: 8 };
        let (mut failed, mut run) = Batch::start(boom, req, 2, &makepad_score_live::PrepareControl::default()).unwrap();
        let t0 = std::time::Instant::now();
        while !run.done() && t0.elapsed().as_secs() < 120 {
            run.poll(&mut failed);
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let states: Vec<_> = failed.songs.iter().map(|e| &e.state).collect();
        assert!(run.done(), "a panicking worker ends its song: {states:?}");
        assert!(states.iter().all(|s| matches!(s, State::Failed(e) if e.contains("its composer panicked: a test composer's panic"))), "{states:?}");
        assert!(std::fs::read_to_string(failed.dir.join("concepts.failed")).unwrap().contains("the director panicked: a test director's panic"));
        let reopened = Batch::open(&failed.dir).unwrap();
        assert!(matches!(&reopened.songs[1].state, State::Failed(e) if e.contains("a test composer's panic")), "reopened: {:?}", reopened.songs[1].state);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod veto_tests {
    use super::*;
    use crate::card::Metric;

    fn reading(lines: &[(&str, f32)], roles: &[Role]) -> Reading {
        let metrics = lines.iter().map(|(key, score)| Metric { key: (*key).into(), score: *score, value: String::new(), fix: String::new() }).collect();
        Reading { card: Card { metrics }, roles: roles.to_vec(), ..Reading::default() }
    }

    #[test]
    fn a_revision_is_kept_only_when_it_is_better_and_loses_nothing() {
        let parts = [Role::Drums, Role::Bass, Role::Other];
        let before = reading(&[("balance", 60.0), ("harmony", 90.0), ("peaks", 100.0)], &parts);
        let with = |balance, harmony, peaks| reading(&[("balance", balance), ("harmony", harmony), ("peaks", peaks)], &parts);
        assert_eq!(veto(&before, &with(80.0, 90.0, 100.0)), None);
        assert_eq!(veto(&before, &with(60.0, 90.0, 100.0)).as_deref(), Some("no better"), "an equal total");
        assert!(veto(&before, &with(100.0, 81.0, 100.0)).unwrap().contains("harmony fell"), "nine points");
        assert!(veto(&before, &with(100.0, 90.0, 95.0)).unwrap().contains("ceiling"));
        let mut dropped = with(100.0, 90.0, 100.0);
        dropped.roles = vec![Role::Drums, Role::Other];
        assert!(veto(&before, &dropped).unwrap().contains("bass part is gone"));
        assert!(veto(&before, &reading(&[("balance", 100.0), ("peaks", 100.0)], &parts)).unwrap().contains("harmony"));
        let (mut hooked, mut moved) = (before.clone(), with(80.0, 90.0, 100.0));
        hooked.hook = [[2, 2, 1], [1, -1, 3]].into();
        assert_eq!(veto(&hooked, &moved).as_deref(), Some("the hook is gone"));
        moved.melodic = [[2, 2, 1], [5, 5, 5]].into();
        assert_eq!(veto(&hooked, &moved), None, "half the hook's shapes, on another instrument");
    }
}

/// What the `batches` batches up to batch `last` made, for the director: per song its
/// title, sub-genre, key (the scorecard's reading), tempo, palette (the
/// instruments it played) and the person's ratings.
pub fn history(root: &Path, last: u32, batches: u32, control: &makepad_score_live::PrepareControl) -> Result<String, makepad_score_live::LoadError> {
    let control = &control.with_instruction_budget(SONG_INSTRUCTION_BUDGET);
    if control.is_cancelled() { return Err(makepad_score_live::LoadError::Cancelled); }
    let mut out = String::new();
    for id in last.saturating_sub(batches - 1).max(1)..=last {
        let Some(b) = Batch::open(&root.join("batches").join(format!("b{id:03}"))) else { continue };
        out.push_str(&format!("b{id:03} ({}):\n", b.request.text().lines().collect::<Vec<_>>().join("; ")));
        for (index, e) in b.songs.iter().enumerate().filter(|(_, e)| e.state == State::Ready) {
            let key = e.card.as_ref().and_then(|c| c.get("harmony")).and_then(|m| m.value.split(':').next()).unwrap_or("?").to_string();
            let genre = e.concept.lines().find_map(|l| l.strip_prefix("SUBGENRE:")).unwrap_or("").trim().to_string();
            let (bpm, instruments) = match makepad_score_live::model::evaluated_palette_controlled(&e.source, control) {
                Ok(palette) => palette.unwrap_or_default(),
                Err(makepad_score_live::LoadError::Problems(_)) => Default::default(),
                Err(error @ (makepad_score_live::LoadError::Unfinished { .. } | makepad_score_live::LoadError::Memory { .. })) => {
                    let item = format!("b{id:03}/s{} \"{}\": {error}", index + 1, e.title);
                    eprintln!("{item}");
                    out.push_str(&format!("- {item}\n"));
                    continue;
                }
                Err(cancelled) => return Err(cancelled),
            };
            let palette = instruments.join(", ");
            let ratings: Vec<String> = ASPECTS.iter().zip(e.ratings).filter_map(|(a, r)| r.map(|r| format!("{a} {}", if r { "liked" } else { "disliked" }))).collect();
            out.push_str(&format!(
                "- \"{}\"{} · {key} · {bpm:.0} bpm · {palette} · {}{}\n",
                e.title,
                if genre.is_empty() { String::new() } else { format!(" ({genre})") },
                if ratings.is_empty() { "unrated".into() } else { ratings.join(", ") },
                if e.feedback.trim().is_empty() { String::new() } else { format!("; \"{}\"", e.feedback.trim()) }
            ));
        }
    }
    Ok(out)
}
