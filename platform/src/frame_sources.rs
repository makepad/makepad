//! Who keeps the app awake: `MAKEPAD_FRAME_TRACE=1` counts every frame request (next frame,
//! redraw, timer start and fire, `Event::Signal`) by the source line that made it and prints
//! the busiest sources once a second on stderr:
//!
//! ```text
//! [frame-sources] 1.00s beats=61 next_frame=60 redraw=0 timer=30 signal=0
//!     60 next_frame  apps/commercial/stage/src/foo.rs:123
//!     30 timer       apps/commercial/stage/src/app.rs:456 (fired)
//! ```
//!
//! The header also counts what drawing cost: `lists` draw lists re-recorded and `items` draw
//! items they recorded (a list reused from the last frame counts nothing).
//!
//! A running app is traced the same way with the `frame_sources` trace topic (`makepad inspect
//! <pid> trace topics=frame_sources`), no restart: the report then goes to the app's log
//! (`makepad inspect <pid> log`), where a process without a terminal can be read.
//!
//! While either switch is on, `settled` shows the UI thread's requests since the last beat
//! and its newest 256 beats with requests. Quiet beats are counted between entries. Reading
//! the history leaves it intact. Per-beat entries are formatted only for the reader.
//!
//! An idle app prints nothing (a second with no requests has no line). Off, each hook is one
//! cached `bool` load and one atomic load.

use std::{
    cell::RefCell,
    collections::{HashMap, VecDeque},
    panic::Location,
    sync::OnceLock,
};

/// `MAKEPAD_FRAME_TRACE=1` at start: the report goes to stderr.
fn env_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("MAKEPAD_FRAME_TRACE").is_some_and(|v| v != "0" && !v.is_empty()))
}

/// The `frame_sources` trace topic, switched on in the running app: the report goes to its log.
fn topic_on() -> bool {
    crate::makepad_error_log::trace_enabled("frame_sources")
}

pub fn on() -> bool {
    env_on() || topic_on()
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Kind {
    NextFrame,
    Redraw,
    TimerStart,
    TimerFire,
    Signal,
    /// A thread raised the app signal (`SignalToUI::set_ui_signal`) here.
    SignalRaise,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::NextFrame => "next_frame",
            Kind::Redraw => "redraw",
            Kind::TimerStart => "timer start",
            Kind::TimerFire => "timer fire",
            Kind::Signal => "signal",
            Kind::SignalRaise => "signal by",
        }
    }
}

type Loc = &'static Location<'static>;
type Row = (Kind, Option<Loc>, u32);

/// One traced beat with requests, in order of first ask.
struct Beat {
    n: u64,
    quiet_before: u32,
    rows: Vec<Row>,
}

const BEATS: usize = 256;

struct Trace {
    window_start: f64,
    beats: u32,
    lists: u32,
    items: u64,
    counts: HashMap<(Kind, Option<Loc>), u32>,
    timers: HashMap<u64, Loc>,
    pending: Vec<Row>,
    quiet: u32,
    beat_n: u64,
    ring: VecDeque<Beat>,
    dropped: u64,
}

impl Trace {
    fn request(&mut self, kind: Kind, loc: Option<Loc>) {
        *self.counts.entry((kind, loc)).or_default() += 1;
        if let Some(row) = self.pending.iter_mut().find(|row| row.0 == kind && row.1 == loc) {
            row.2 += 1;
        } else {
            self.pending.push((kind, loc, 1));
        }
    }
}

thread_local! {
    static TRACE: RefCell<Option<Trace>> = const { RefCell::new(None) };
}

fn with(f: impl FnOnce(&mut Trace)) {
    TRACE.with(|t| {
        let mut t = t.borrow_mut();
        let t = t.get_or_insert_with(|| Trace {
            window_start: crate::monotonic_seconds(),
            beats: 0,
            lists: 0,
            items: 0,
            counts: HashMap::new(),
            timers: HashMap::new(),
            pending: Vec::new(),
            quiet: 0,
            beat_n: 0,
            ring: VecDeque::new(),
            dropped: 0,
        });
        f(t);
        flush_if_due(t);
    });
}

/// A frame request from `loc`.
pub fn note(kind: Kind, loc: Loc) {
    if !on() { return; }
    with(|t| t.request(kind, Some(loc)));
}

/// A timer was started at `loc`; its fires are counted against that line.
pub fn timer_started(timer_id: u64, loc: Loc) {
    if !on() { return; }
    with(|t| {
        t.timers.insert(timer_id, loc);
        t.request(Kind::TimerStart, Some(loc));
    });
}

pub fn timer_fired(timer_id: u64) {
    if !on() { return; }
    with(|t| {
        let loc = t.timers.get(&timer_id).copied();
        t.request(Kind::TimerFire, loc);
    });
}

pub fn signal() {
    if !on() { return; }
    with(|t| t.request(Kind::Signal, None));
}

/// A frame beat ran (the paint clock ticked).
pub fn beat() {
    if !on() { return; }
    with(|t| {
        t.beats += 1;
        t.beat_n += 1;
        if t.pending.is_empty() {
            t.quiet = t.quiet.saturating_add(1);
        } else {
            if t.ring.len() == BEATS {
                t.ring.pop_front();
                t.dropped += 1;
            }
            t.ring.push_back(Beat {
                n: t.beat_n,
                quiet_before: std::mem::take(&mut t.quiet),
                rows: std::mem::take(&mut t.pending),
            });
        }
    });
}

fn row_text(&(kind, loc, n): &Row) -> String {
    match loc {
        Some(loc) => format!("{} {}:{} x{n}", kind.name(), loc.file(), loc.line()),
        None => format!("{} - x{n}", kind.name()),
    }
}

/// The frame requests reported by `settled` while tracing.
#[derive(Default)]
pub struct Asked {
    /// Requests since the last traced beat, in order of first ask.
    pub sources: Vec<String>,
    /// The newest beats with requests, oldest first.
    pub beats: Vec<String>,
    /// Beats with requests evicted from the history.
    pub dropped: u64,
}

/// Peek at this thread's trace without advancing the beat or flushing the per-second report.
pub fn asked() -> Option<Asked> {
    if !on() { return None; }
    Some(TRACE.with_borrow(|trace| {
        let Some(t) = trace else { return Asked::default(); };
        let beats = t.ring.iter().map(|beat| {
            let mut line = format!("{} quiet_before={}:", beat.n, beat.quiet_before);
            for (i, row) in beat.rows.iter().enumerate() {
                line.push_str(if i == 0 { " " } else { "; " });
                line.push_str(&row_text(row));
            }
            line
        }).collect();
        Asked {
            sources: t.pending.iter().map(row_text).collect(),
            beats,
            dropped: t.dropped,
        }
    }))
}

/// A draw list was re-recorded with `items` draw items.
pub fn recorded(items: usize) {
    if !on() { return; }
    with(|t| {
        t.lists += 1;
        t.items += items as u64;
    });
}

fn flush_if_due(t: &mut Trace) {
    let now = crate::monotonic_seconds();
    let el = (now - t.window_start).max(0.0);
    if el < 1.0 { return; }
    t.window_start = now;
    let beats = std::mem::take(&mut t.beats);
    let lists = std::mem::take(&mut t.lists);
    let items = std::mem::take(&mut t.items);
    if t.counts.is_empty() && beats == 0 && lists == 0 { return; }
    let mut per_kind: HashMap<Kind, u32> = HashMap::new();
    for ((k, _), n) in &t.counts { *per_kind.entry(*k).or_default() += n; }
    let g = |k| per_kind.get(&k).copied().unwrap_or(0);
    let mut out = format!(
        "[frame-sources] {el:.2}s beats={beats} next_frame={} redraw={} timer_fire={} timer_start={} signal={} lists={lists} items={items}\n",
        g(Kind::NextFrame), g(Kind::Redraw), g(Kind::TimerFire), g(Kind::TimerStart), g(Kind::Signal)
    );
    for (at, n) in crate::makepad_network::ui_signal::take_signal_sources() {
        *t.counts.entry((Kind::SignalRaise, Some(at))).or_default() += n;
    }
    let mut rows: Vec<_> = t.counts.drain().collect();
    rows.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.0.cmp(&b.0.0)));
    for ((kind, loc), n) in rows.into_iter().take(12) {
        let at = loc.map(|l| format!("{}:{}", l.file(), l.line())).unwrap_or_else(|| "-".into());
        out.push_str(&format!("    {n:5} {:<11} {at}\n", kind.name()));
    }
    if env_on() {
        eprint!("{out}");
    } else {
        crate::makepad_error_log::log!("{}", out.trim_end());
    }
}
