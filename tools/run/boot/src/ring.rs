//! The JIT ring: a small ring in the running app's caption that answers "is the UI waiting on
//! the JIT?". No text in it. The run shows it only past a real wait -- the UI blocked on the JIT
//! for 100 ms (postframe::BLOCK_SHOW_NS), or makepad rebuilding itself -- never for short first
//! compiles or background work alone (hal_run `Watch`). While it shows and the JIT builds anything
//! (lazy compiles, builds ahead, O2/O3 tier-up, the settle rebuild, warm-cache links) a bright
//! head with a fading tail turns around it, faster the more builds finish a second; work the program waits for (lazy
//! compiles, builds ahead, a UI block) turns bright and fast, background tier-up slower and dimmer,
//! but it always moves: nothing static means busy. Under the head a progress arc from the top
//! covers the builds finished of those queued since the JIT got busy (when a queue says). Once
//! nothing has been built for half a second the ring fades out and is gone: nothing static means
//! idle either. A program stopped on invalidated code (amber) or a panic (red) shows a solid dot
//! that stays while the program is stopped on it, or waits (a failed rebuild or patch, a change
//! that needs a restart). Hovering it shows a tooltip: the live numbers, or what the dot means and
//! what a click does. A dot takes a click (the run restarts the app for a waiting change, opens
//! the inspect view at a failure, or the paused view). From that click until the restart the ring
//! turns, its arc cargo's progress when makepad builds first, its tooltip what happens, and it
//! takes clicks to do nothing; any other busy ring is display only, and a click, a scroll or a
//! drag over it is the app's. Placement follows the caption the app draws
//! (`WindowCaption`):
//! just left of window buttons at the caption's right (Windows, Linux), else ~12 pt from the
//! window's right edge (macOS), vertically centred. It is a badge of the window
//! (`window_kind::BADGE` with `window_style::BADGE_HOVER`): the HAL composes it over the app's
//! frames, which neither wait for it nor pay for it; session 0 sees the pointer hover over it,
//! and a press on the dot once the dot shows fully (`window_style::BADGE_PRESS`, on the dot's
//! square alone; a new dot fades in, and a press as it comes is the app's under it); other input
//! stays the app's, a drag that crosses the dot and a press that began elsewhere too. The tooltip draws in the same badge layer while hovered. Every value eases on this
//! session's clock; the ring is the boot document's `jit_ring_px` (GPU), one quad.
use makepad_hal::{AppCaption, Id};
use std::time::{Duration, Instant};

/// The ring's diameter, the ring badge's side (it takes the pointer), the ring's distance to the
/// window's right edge (no window buttons at the right) and to window buttons at its right (pt).
pub const RING: f32 = 14.0;
pub const SIDE: f32 = 24.0;
const EDGE: f32 = 12.0;
const BUTTON_GAP: f32 = 8.0;
/// the caption's height when the app reports none (a caption row of the stock height)
const CAPTION: f32 = 28.0;
/// the tooltip: its height, padding, distance below the ring badge, font size, max width (pt)
pub const TIP_H: f32 = 22.0;
pub const TIP_PAD: f32 = 8.0;
const TIP_GAP: f32 = 2.0;
pub const TIP_FONT: f32 = 11.0;
/// Maximum tooltip plate width so untruncated AI status reads cleanly without clipping.
pub const TIP_MAX_W: f32 = 480.0;
/// Extra leading space reserved when the tooltip plate renders its GPU mini AI star (`✦ `).
pub const TIP_STAR_LEAD: f32 = 13.0;
/// the pointer rests this long on the ring before the tooltip shows
const TIP_AFTER: Duration = Duration::from_millis(250);
/// How long an AI `Done` emerald star stays illuminated before fading cleanly to idle.
pub const AI_DONE_SHOW: Duration = Duration::from_secs(6);
/// How long an AI `Failed` coral star stays illuminated before fading cleanly to idle.
pub const AI_FAILED_SHOW: Duration = Duration::from_secs(8);
/// time constants (s): the progress arc, the foreground / background blend, the head's pace, the fades
const FILL: f32 = 0.25;
const BLEND: f32 = 0.3;
const PACE: f32 = 0.4;
const SHOW: f32 = 0.12;
const HIDE: f32 = 0.15;
/// the ring or its dot shows fully at this opacity (it eases there from nothing in about half a
/// second)
const SHOWN: f32 = 0.99;
/// the head's turns a second with work the program waits for and with background work, at a
/// trickle; up to twice that as the build rate rises to RATE_TOP builds a second (logarithmic);
/// reduce motion: a third of it, still moving
const SPIN_FG: f32 = 0.9;
const SPIN_BG: f32 = 0.4;
/// Gentle breathing / shimmer cycle rate (turns/s) for the glowing AI star.
const SPIN_AI: f32 = 0.55;
const RATE_TOP: f32 = 1000.0;
/// the ring draws at most this often
pub const FRAME: Duration = Duration::from_nanos(33_333_333);

/// Lifecycle state of an AI task shown as a glittering 4-point star in the JIT orb.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AiState {
    /// Queued or actively working (glittering warm amber-gold star, mode 4.0).
    Working,
    /// Completed cleanly (emerald-mint star glow, mode 5.0; auto-expires).
    Done,
    /// Failed (coral-red star pulse, mode 6.0; auto-expires).
    Failed,
}

/// AI task status shown by the unified top-right JIT orb / glowing AI star.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct AiStatus {
    pub state: AiState,
    /// Workflow mode (`"implement"`, `"live_edit"`, `"prototype"`, or empty).
    pub mode: String,
    /// Human-readable status summary shown in the hover tooltip.
    pub note: String,
    /// Elapsed working duration (formatted as `12s` under 60 s, `7m 24s` at >= 60 s).
    pub elapsed: Duration,
    /// Update timestamp (epoch ms), used to detect fresh completions and order updates.
    pub at_ms: u64,
}

impl AiStatus {
    fn mode_value(&self) -> f32 {
        match self.state {
            AiState::Working => 4.0,
            AiState::Done => 5.0,
            AiState::Failed => 6.0,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum OrbKind {
    Ring,
    Dot,
    AiStar,
}

/// What the program is stopped on (a solid dot that stays while it is).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Alert {
    /// a stale access: code the JIT invalidated was run (amber)
    Stale,
    /// a panic (red)
    Panic,
    /// rebuilding makepad for a change it cannot patch failed: the app runs the previous code (amber)
    RebuildFailed,
    /// a live edit was refused: previous code keeps running; the watcher will retry (amber)
    PatchFailed,
    /// a change waits for a restart: the app runs the previous code; a click restarts it (amber)
    UpdateReady,
}

/// What the run sees of the JIT (hal_run): it is busy (a ring without a `Want` fades out).
#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub struct Want {
    /// builds finished out of the queues since the JIT got busy, and builds still queued or
    /// running (ahead, O2, O3)
    pub done: u64,
    pub pending: u64,
    /// of the pending: functions queued or building ahead, O2 / verified O1 builds, O3 builds
    pub ahead: u64,
    pub o2: u64,
    pub o3: u64,
    /// a program thread compiles lazily (the UI thread's JIT duty cycle is up, or first compiles
    /// finished) without a queue to show
    pub lazy: bool,
    /// the UI is blocked on the JIT right now
    pub block: bool,
    /// the settle rebuild runs
    pub settling: bool,
    /// of the builds a second, warm-cache links (no compile)
    pub linking: bool,
    /// builds finished a second (smoothed)
    pub rate: f32,
    /// how long the JIT has been busy
    pub busy: Duration,
    /// makepad rebuilds itself in the background (1) or waits for the app to restart into the
    /// rebuilt binary (2), for a change the running process cannot take
    pub rebuild: u8,
    /// the person asked for the restart this leads to: nothing is left to click
    pub restart_asked: bool,
}

impl Want {
    /// Work the program waits for (bright and fast); else background tier-up (slower, dimmer).
    fn foreground(&self) -> bool {
        self.ahead > 0 && !self.linking || self.lazy || self.block || self.restart_asked
    }

    /// The builds finished of those queued since the JIT got busy (None: no queue says).
    fn progress(&self) -> Option<f32> {
        let total = self.done + self.pending;
        (self.pending > 0 && total > 0).then(|| self.done as f32 / total as f32)
    }
}

/// One frame of the ring: its eased values (document `jit_ring_px`).
#[derive(Clone, Copy, Debug)]
pub struct Look {
    /// the progress arc from the top (0..1; 0: no queue says)
    pub fill: f32,
    /// 0 work the program waits for .. 1 background tier-up (dimmer); 2 the amber dot, 3 the red one;
    /// 4 AI working star, 5 AI done star, 6 AI failed star
    pub mode: f32,
    pub opacity: f32,
    /// the head's turn (or AI star shimmer phase) so far (turns)
    pub spin: f32,
    pub hover: f32,
}

impl Look {
    /// What its pixels show, to 1/1024 of each value: the dot (`mode` 2 or 3) stands still, so its
    /// frames differ only by its mode, opacity and hover; the ring's head and the glowing AI star
    /// (`mode` 4, 5 or 6) animate smoothly every frame via `spin`.
    pub fn pixels(&self) -> [i32; 5] {
        let q = |v: f32| (v * 1024.0).round() as i32;
        let dot = self.mode >= 1.5 && self.mode < 3.5;
        let star = self.mode >= 3.5;
        [
            q(self.mode),
            q(self.opacity),
            q(self.hover),
            if dot { 0 } else { q(self.spin.fract()) },
            if dot || star { 0 } else { q(self.fill) },
        ]
    }
}

/// What a frame of the ring's badge showed (`Ring::shown`): a frame that would show the same is
/// not drawn.
#[derive(Clone, PartialEq)]
pub struct Shown {
    pub badge: Id,
    pub look: [i32; 5],
    pub ring: [f32; 4],
    /// the tooltip's text and place, while it shows
    pub tip: Option<(String, [f32; 4])>,
    pub dark: bool,
    pub dpi: f32,
    pub viewport: [f32; 2],
}

pub struct Ring {
    /// the ring's badge (its place for the pointer) while it shows, and the slot it reuses (a
    /// new generation each time); the ring and its tooltip draw in the window's badge layer
    pub window: Option<Id>,
    pub slot: Option<Id>,
    /// the tooltip shows (its glyphs are pinned)
    pub tip: bool,
    /// where they were placed last (window points)
    pub placed: [f32; 4],
    pub tip_placed: [f32; 4],
    want: Option<Want>,
    alert: Option<Alert>,
    ai: Option<AiStatus>,
    fill: f32,
    /// 0 foreground .. 1 background, eased
    back: f32,
    /// the head's turns a second, eased
    pace: f32,
    opacity: f32,
    spin: f32,
    hover: f32,
    /// the pointer is on the ring since
    pub hovered: Option<Instant>,
    /// the last alert, last AI star state, and which orb shape last showed (fade-out keeps it)
    last_alert: Alert,
    last_ai_state: AiState,
    visual: OrbKind,
    /// the dot that shows now came at this time (it fades in from nothing then)
    dot_since: Option<Instant>,
    /// When the current terminal AI state (`Done`/`Failed`) first showed, for local auto-expiry.
    ai_terminal_since: Option<(AiState, u64, Instant)>,
    last: Instant,
    pub next_frame: Instant,
    /// what the badge's last frame showed
    pub shown: Option<Shown>,
    /// paced by the display: the beat the ring last looked at, and whether its frame then
    /// showed something new (it moves: the next beat is asked for)
    pub beat: u64,
    pub moving: bool,
}

fn ease(x: f32, target: f32, dt: f32, rise: f32, fall: f32) -> f32 {
    let tau = if target > x { rise } else { fall };
    x + (target - x) * (1.0 - (-dt / tau).exp())
}

impl Ring {
    pub fn new() -> Self {
        Self {
            window: None,
            slot: None,
            tip: false,
            placed: [0.0; 4],
            tip_placed: [0.0; 4],
            want: None,
            alert: None,
            ai: None,
            fill: 0.0,
            back: 0.0,
            pace: 0.0,
            opacity: 0.0,
            spin: 0.0,
            hover: 0.0,
            hovered: None,
            last_alert: Alert::Panic,
            last_ai_state: AiState::Working,
            visual: OrbKind::Ring,
            dot_since: None,
            ai_terminal_since: None,
            last: Instant::now(),
            next_frame: Instant::now(),
            shown: None,
            beat: 0,
            moving: false,
        }
    }

    /// The run's wish this turn: the JIT's work (`None`: settled) and what the program is
    /// stopped on (no AI state).
    #[cfg(test)]
    pub fn set(&mut self, want: Option<Want>, alert: Option<Alert>) {
        self.set_with_ai(want, alert, None);
    }

    /// The run's wish this turn including optional AI task status (shown as a glowing
    /// 4-point AI star when no critical JIT alert or foreground JIT UI block owns the orb).
    pub fn set_with_ai(&mut self, want: Option<Want>, alert: Option<Alert>, ai: Option<AiStatus>) {
        let now = Instant::now();
        // Track terminal AI expiry (`Done` ~6 s, `Failed` ~8 s) so the star fades cleanly to idle.
        let active_ai = match ai {
            Some(status) => match status.state {
                AiState::Working => {
                    self.ai_terminal_since = None;
                    Some(status)
                }
                AiState::Done | AiState::Failed => {
                    let since = match self.ai_terminal_since {
                        Some((st, at_ms, t)) if st == status.state && at_ms == status.at_ms => t,
                        _ => {
                            self.ai_terminal_since = Some((status.state, status.at_ms, now));
                            now
                        }
                    };
                    let limit = if status.state == AiState::Done { AI_DONE_SHOW } else { AI_FAILED_SHOW };
                    (now.saturating_duration_since(since) < limit).then_some(status)
                }
            },
            None => {
                self.ai_terminal_since = None;
                None
            }
        };
        let wants_any = want.is_some() || alert.is_some() || active_ai.is_some();
        if self.window.is_none() && wants_any {
            // a new orb starts from nothing
            self.fill = want.and_then(|w| w.progress()).unwrap_or(0.0);
            self.back = want.is_some_and(|w| !w.foreground()) as u8 as f32;
            self.pace = if let Some(w) = want {
                pace(&w)
            } else if active_ai.is_some() {
                SPIN_AI
            } else {
                0.0
            };
            self.opacity = 0.0;
            self.spin = 0.0;
            self.hover = 0.0;
            self.last = now;
            self.next_frame = now;
        }
        let fg_block = want.is_some_and(|w| w.block || w.restart_asked || w.rebuild > 0);
        if let Some(alert) = alert {
            if self.alert != Some(alert) {
                // a new dot fades in from nothing, over a busy ring or star too: a press as it
                // comes was aimed at what was there before it (`takes_press`)
                self.dot_since = Some(now);
                self.opacity = 0.0;
            }
            self.last_alert = alert;
            self.visual = OrbKind::Dot;
        } else {
            self.dot_since = None;
            if fg_block {
                self.visual = OrbKind::Ring;
            } else if let Some(ref ai_status) = active_ai {
                self.last_ai_state = ai_status.state;
                self.visual = OrbKind::AiStar;
            } else if want.is_some() {
                self.visual = OrbKind::Ring;
            }
        }
        self.want = want;
        self.alert = alert;
        self.ai = active_ai;
    }

    /// True when the orb currently displays the glowing AI star (no JIT alert or foreground JIT block).
    pub fn showing_ai_star(&self) -> bool {
        self.alert.is_none()
            && !self.want.is_some_and(|w| w.block || w.restart_asked || w.rebuild > 0)
            && self.ai.is_some()
    }

    pub fn wanted(&self) -> bool {
        self.want.is_some() || self.alert.is_some() || self.ai.is_some()
    }

    /// The ring has faded out and nothing is wanted: it can go.
    pub fn done(&self) -> bool {
        !self.wanted() && self.opacity < 0.004
    }

    /// The dot shows fully: it has faded all the way in.
    pub fn dot_shown(&self) -> bool {
        self.alert.is_some() && self.opacity >= SHOWN
    }

    /// How long the dot that shows now has been there.
    pub fn dot_age(&self) -> Option<Duration> {
        self.dot_since.filter(|_| self.alert.is_some()).map(|t| t.elapsed())
    }

    /// The badge takes a press (`window_style::BADGE_PRESS`): a dot once it shows fully (while it
    /// fades in, a press is the app's under it: one as the dot came was aimed at the app), or the
    /// ring of the restart the person asked for (a repeat click does nothing, and never reaches
    /// the caption under it).
    pub fn takes_press(&self, restart_asked: bool) -> bool {
        self.dot_shown() || restart_asked
    }

    /// The dot's own square in the ring's badge placed at `placed`: where a badge that takes
    /// presses takes them (the caption around the dot stays the app's).
    pub fn dot_rect(placed: [f32; 4]) -> [f32; 4] {
        let (cx, cy) = (placed[0] + placed[2] * 0.5, placed[1] + placed[3] * 0.5);
        [cx - RING * 0.5, cy - RING * 0.5, RING, RING]
    }

    /// A press at `p` (window points) on the badge placed at `placed` landed on the dot itself,
    /// not in the corners of its square.
    pub fn on_dot(placed: [f32; 4], p: [f32; 2]) -> bool {
        let (cx, cy) = (placed[0] + placed[2] * 0.5, placed[1] + placed[3] * 0.5);
        let (dx, dy) = (p[0] - cx, p[1] - cy);
        dx * dx + dy * dy <= RING * RING * 0.25
    }

    /// The tooltip shows: the pointer has rested on the ring.
    pub fn tip_shown(&self) -> bool {
        self.window.is_some() && self.hovered.is_some_and(|t| t.elapsed() >= TIP_AFTER)
    }

    /// How soon the tooltip is due (the pointer rests on the ring, it does not show yet).
    pub fn tip_due(&self) -> Option<Duration> {
        self.hovered.map(|t| TIP_AFTER.saturating_sub(t.elapsed())).filter(|d| !d.is_zero())
    }

    /// Where the ring's badge goes on a window `size` points wide with the app's `caption`.
    pub fn place(size: [f32; 2], caption: Option<AppCaption>) -> [f32; 4] {
        let c = caption.unwrap_or_default();
        let [bx, by, bw, bh] = c.buttons;
        let buttons_right = bw > 0.0 && bh > 0.0 && bx + bw * 0.5 > size[0] * 0.5;
        let (x, y) = if buttons_right {
            // just left of the window buttons (minimise first), on their middle
            (bx - BUTTON_GAP - RING * 0.5, by + bh * 0.5)
        } else {
            let y = if c.height > 0.0 { c.top + c.height * 0.5 } else { CAPTION * 0.5 };
            (size[0] - EDGE - RING * 0.5, y)
        };
        let x = x.clamp(SIDE * 0.5, (size[0] - SIDE * 0.5).max(SIDE * 0.5));
        let y = y.max(SIDE * 0.5);
        [(x - SIDE * 0.5).round(), (y - SIDE * 0.5).round(), SIDE, SIDE]
    }

    /// Where the tooltip `width` points wide goes under the ring's badge at `ring`
    /// (expanding cleanly up to `TIP_MAX_W` while staying inside the window).
    pub fn place_tip(ring: [f32; 4], width: f32, size: [f32; 2]) -> [f32; 4] {
        let max_w = (size[0] - 8.0).max(40.0).min(TIP_MAX_W);
        let w = (width + 2.0 * TIP_PAD).min(max_w);
        let right = (ring[0] + ring[2] * 0.5 + RING * 0.5 + TIP_PAD).min(size[0] - 4.0);
        let x = (right - w).max(4.0);
        [x.round(), ring[1] + ring[2] + TIP_GAP, w.ceil(), TIP_H]
    }

    /// The tooltip's line: the AI task status when showing the AI star, or what the JIT
    /// does / what it is stopped on (mentioning active AI status when both are live).
    pub fn tip_text(&self) -> String {
        if self.showing_ai_star() {
            if let Some(ai) = &self.ai {
                return ai_tip_text(ai);
            }
        }
        let base = summary(self.want, self.alert);
        match &self.ai {
            Some(ai) => append_ai_note(&base, ai),
            None => base,
        }
    }

    /// This frame's look (advances the easing).
    pub fn look(&mut self, reduce_motion: bool) -> Look {
        let now = Instant::now();
        let dt = now.duration_since(self.last).as_secs_f32().min(0.1);
        self.last = now;
        let shown = self.wanted() as u8 as f32;
        self.opacity = ease(self.opacity, shown, dt, SHOW, HIDE);
        let hover = self.hovered.is_some() as u8 as f32;
        self.hover = ease(self.hover, hover, dt, 0.06, 0.12);
        let showing_star = self.showing_ai_star()
            || (!self.wanted() && self.visual == OrbKind::AiStar);
        if showing_star {
            self.pace = ease(self.pace, SPIN_AI, dt, PACE, PACE);
        } else if let Some(w) = self.want {
            let back = (!w.foreground()) as u8 as f32;
            self.back = ease(self.back, back, dt, BLEND, BLEND);
            // no queue says: the progress arc goes (the head alone turns)
            self.fill = ease(self.fill, w.progress().unwrap_or(0.0), dt, FILL, FILL);
            self.pace = ease(self.pace, pace(&w), dt, PACE, PACE);
        }
        // the head / AI star always animates while shown (fading out too); the dot stands still
        let pace = self.pace * if reduce_motion { 0.33 } else { 1.0 };
        self.spin = (self.spin + dt * pace) % 1000.0;
        // priority: alert dot > foreground JIT block/restart > AI star > ordinary JIT ring;
        // fading out preserves whichever orb shape last showed.
        let alert = self.alert.or(
            (!self.wanted() && self.visual == OrbKind::Dot).then_some(self.last_alert),
        );
        let mode = if let Some(alert) = alert {
            match alert {
                Alert::Stale | Alert::RebuildFailed | Alert::PatchFailed | Alert::UpdateReady => 2.0,
                Alert::Panic => 3.0,
            }
        } else if self.showing_ai_star() {
            self.ai.as_ref().map_or(4.0, AiStatus::mode_value)
        } else if !self.wanted() && self.visual == OrbKind::AiStar {
            match self.last_ai_state {
                AiState::Working => 4.0,
                AiState::Done => 5.0,
                AiState::Failed => 6.0,
            }
        } else {
            self.back
        };
        Look { fill: self.fill, mode, opacity: self.opacity, spin: self.spin, hover: self.hover }
    }

}

/// Format an elapsed duration concisely: `12s` under 60 s, `7m 24s` at >= 60 s.
pub fn format_elapsed(elapsed: Duration) -> String {
    let secs = elapsed.as_secs();
    if secs < 60 {
        format!("{secs}s")
    } else {
        format!("{}m {:02}s", secs / 60, secs % 60)
    }
}

fn ai_note_display(ai: &AiStatus) -> String {
    let clean: String = ai
        .note
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let mode_lower = ai.mode.trim().to_ascii_lowercase();
    if clean.is_empty() {
        return match mode_lower.as_str() {
            "prototype" => "designing prototype".into(),
            "implement" => "implementing".into(),
            _ => "live editing".into(),
        };
    }
    if mode_lower == "prototype" && !clean.to_ascii_lowercase().contains("prototype") {
        format!("Prototype: {clean}")
    } else {
        clean
    }
}

/// Format the AI star's 1-line hover tooltip (`"✦ AI · <note> · <elapsed> · click to inspect & steer"`,
/// `"✦ AI done · <note> · click to inspect & steer"`, or `"✦ AI failed · <note> · click to inspect & steer"`).
pub fn ai_tip_text(ai: &AiStatus) -> String {
    let note = ai_note_display(ai);
    match ai.state {
        AiState::Working => format!(
            "\u{2726} AI \u{b7} {note} \u{b7} {} \u{b7} click to inspect & steer",
            format_elapsed(ai.elapsed)
        ),
        AiState::Done => {
            if ai.note.trim().is_empty() {
                "\u{2726} AI done \u{b7} click to inspect & steer".into()
            } else {
                format!("\u{2726} AI done \u{b7} {note} \u{b7} click to inspect & steer")
            }
        }
        AiState::Failed => {
            if ai.note.trim().is_empty() {
                "\u{2726} AI failed \u{b7} click to inspect & steer".into()
            } else {
                format!("\u{2726} AI failed \u{b7} {note} \u{b7} click to inspect & steer")
            }
        }
    }
}

/// Append a concise AI status note onto an existing JIT alert / foreground tooltip.
pub fn append_ai_note(base: &str, ai: &AiStatus) -> String {
    let note = ai_note_display(ai);
    let suffix = match ai.state {
        AiState::Working => format!("AI: {note} ({})", format_elapsed(ai.elapsed)),
        AiState::Done => format!("AI done: {note}"),
        AiState::Failed => format!("AI failed: {note}"),
    };
    format!("{base} \u{b7} {suffix}")
}

/// The head's turns a second for this work: a base by kind, up to twice it with the build rate.
fn pace(w: &Want) -> f32 {
    let base = if w.foreground() { SPIN_FG } else { SPIN_BG };
    let boost = ((1.0 + w.rate.max(0.0)).log10() / (1.0 + RATE_TOP).log10()).clamp(0.0, 1.0);
    base * (1.0 + boost)
}

/// What the JIT does, what is queued, how fast it goes, how long it has been at it (the ring's
/// tooltip and the run's inspect view), or what the program is stopped on.
pub fn summary(want: Option<Want>, alert: Option<Alert>) -> String {
    if let Some(alert) = alert {
        return match alert {
            Alert::Stale => format!("paused on invalidated code · {tool} inspect {} panics", std::process::id(), tool = relax_base::tool_name()),
            Alert::Panic => format!("paused on a panic · {tool} inspect {} panics", std::process::id(), tool = relax_base::tool_name()),
            Alert::RebuildFailed => "building the new JIT failed · the app runs the previous code (see the terminal)".into(),
            Alert::PatchFailed => "Live patch not applied · previous code is running · retrying when sources settle or change".into(),
            Alert::UpdateReady => "Update ready · click to restart".into(),
        };
    }
    let Some(w) = want else { return "settled".into() };
    let mut parts = Vec::new();
    match w.rebuild {
        1 => parts.push("building the new JIT".to_string()),
        2 => parts.push("restarting into the new JIT".to_string()),
        _ => {}
    }
    if w.block {
        parts.push("UI waiting on the JIT".to_string());
    }
    if w.ahead > 0 && w.linking {
        // the queue ahead is warm-cache links (a warm start's manifest): nothing is compiled
        parts.push(format!("installing {} cached fns", w.ahead));
    } else if w.ahead > 0 {
        parts.push(format!("compiling {} fns", w.ahead));
    } else if w.lazy || w.block {
        parts.push("compiling".to_string());
    }
    if w.o2 > 0 {
        parts.push(format!("O2 queue {}", w.o2));
    }
    if w.o3 > 0 {
        parts.push(format!("O3 queue {}", w.o3));
    }
    if w.settling {
        parts.push("settle rebuild".to_string());
    }
    if parts.is_empty() {
        parts.push(if w.linking { "warm install" } else { "finishing" }.to_string());
    } else if w.linking && w.ahead == 0 {
        parts.push("warm install".to_string());
    }
    if let Some(p) = w.progress() {
        // the last word gets the percentage ("warm install 30%", "O3 queue 40 · 62%")
        parts.push(format!("{:.0}%", p * 100.0));
    }
    if w.rate >= 1.0 {
        parts.push(format!("{:.0} fns/s", w.rate));
    }
    parts.push(format!("{:.1} s", w.busy.as_secs_f32()));
    parts.join(" · ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caption(caption: [f32; 4], buttons: [f32; 4]) -> Option<AppCaption> {
        Some(AppCaption { top: caption[1], height: caption[3], buttons, dark: false })
    }

    #[test]
    fn macos_ring_sits_at_the_captions_right_edge() {
        // traffic lights at the left of a 28 pt caption
        let r = Ring::place([900.0, 600.0], caption([0.0, 0.0, 900.0, 28.0], [7.0, 6.0, 54.0, 16.0]));
        // ring's right edge 12 pt from the window's, centred on the caption
        assert_eq!(r[0] + r[2] * 0.5 + RING * 0.5, 900.0 - EDGE);
        assert_eq!(r[1] + r[3] * 0.5, 14.0);
    }

    #[test]
    fn windows_ring_sits_left_of_the_minimise_button() {
        // minimise / maximise / close, 46 x 29 each, at the right of a 29 pt caption
        let r = Ring::place([800.0, 600.0], caption([0.0, 0.0, 800.0, 29.0], [662.0, 0.0, 138.0, 29.0]));
        assert_eq!(r[0] + r[2] * 0.5 + RING * 0.5, 662.0 - BUTTON_GAP);
        assert_eq!(r[1] + r[3] * 0.5, 14.5f32.round().max(14.0));
    }

    #[test]
    fn no_caption_reported_keeps_the_top_right() {
        let r = Ring::place([400.0, 300.0], None);
        assert_eq!(r[0] + r[2] * 0.5 + RING * 0.5, 400.0 - EDGE);
        assert_eq!(r[1], 2.0);
    }

    #[test]
    fn ring_badge_stays_in_the_room_apps_keep_free() {
        // apps keep `CAPTION_BADGE_ROOM` free left of the window buttons, else at the right edge
        let room = makepad_hal::CAPTION_BADGE_ROOM;
        let r = Ring::place([800.0, 600.0], caption([0.0, 0.0, 800.0, 29.0], [662.0, 0.0, 138.0, 29.0]));
        assert!(r[0] >= 662.0 - room && r[0] + r[2] <= 662.0);
        let r = Ring::place([900.0, 600.0], caption([0.0, 0.0, 900.0, 28.0], [7.0, 6.0, 54.0, 16.0]));
        assert!(r[0] >= 900.0 - room && r[0] + r[2] <= 900.0);
    }

    #[test]
    fn tooltip_stays_in_the_window() {
        let ring = Ring::place([300.0, 200.0], None);
        let tip = Ring::place_tip(ring, 400.0, [300.0, 200.0]);
        assert_eq!(tip[0], 4.0);
        assert!(tip[1] >= ring[1] + ring[3]);
    }

    /// Steps the ring `n` times 50 ms apart with `want`; the last look.
    fn run(ring: &mut Ring, want: Want, n: usize) -> Look {
        for _ in 0..n {
            ring.set(Some(want), None);
            ring.last -= Duration::from_millis(50);
            ring.look(false);
        }
        ring.last -= Duration::from_millis(50);
        ring.look(false)
    }

    #[test]
    fn the_progress_fills_as_the_queue_drains_and_the_head_always_turns() {
        let mut ring = Ring::new();
        ring.window = Some(Id::new(1, 1));
        ring.set(Some(Want { pending: 100, ahead: 100, ..Default::default() }), None);
        let a = ring.look(false);
        assert!(a.mode < 0.5 && a.fill < 0.1, "{a:?}");
        let b = run(&mut ring, Want { done: 90, pending: 10, ahead: 10, rate: 200.0, ..Default::default() }, 40);
        assert!(b.fill > 0.8 && b.mode < 0.05, "{b:?}");
        // background tier-up: dimmer, still turning
        let bg = Want { done: 12, pending: 40, o3: 40, rate: 5.0, ..Default::default() };
        let c = run(&mut ring, bg, 40);
        assert!(c.mode > 0.95 && (c.fill - 12.0 / 52.0).abs() < 0.02, "{c:?}");
        let d = run(&mut ring, bg, 4);
        assert!(d.spin > c.spin + 0.05, "the head stood still: {c:?} {d:?}");
        assert_eq!(ring.tip_text(), "O3 queue 40 · 23% · 5 fns/s · 0.0 s");
        // a lazy compile without a queue: no progress arc, the head turns fast
        let e = run(&mut ring, Want { lazy: true, rate: 30.0, ..Default::default() }, 40);
        assert!(e.fill < 0.02 && e.mode < 0.05, "{e:?}");
        assert!(ring.pace > SPIN_FG, "{}", ring.pace);
        ring.set(None, Some(Alert::Stale));
        assert_eq!(ring.look(false).mode, 2.0);
    }

    /// Steps the ring's look `n` times 50 ms apart (the wish set as it is).
    fn age(ring: &mut Ring, n: usize) {
        for _ in 0..n {
            ring.last -= Duration::from_millis(50);
            ring.look(false);
        }
    }

    /// A dot takes a press only once it shows fully: it fades in from nothing, over a busy ring
    /// too, and a press while it does is the app's under it (a click the moment the dot came was
    /// aimed at the app, and restarted it).
    #[test]
    fn a_dot_takes_a_press_only_once_it_shows_fully() {
        let mut ring = Ring::new();
        ring.window = Some(Id::new(1, 1));
        let busy = Want { lazy: true, ..Default::default() };
        run(&mut ring, busy, 40);
        assert!(!ring.takes_press(false), "a busy ring leaves input with the app");
        ring.set(Some(busy), Some(Alert::UpdateReady));
        assert!(!ring.takes_press(false), "the dot has just come");
        assert!(ring.dot_age().is_some_and(|a| a < Duration::from_secs(1)));
        age(&mut ring, 4);
        assert!(!ring.takes_press(false), "200 ms in, the dot still fades in: {}", ring.opacity);
        age(&mut ring, 8);
        assert!(ring.takes_press(false), "600 ms in, it shows fully: {}", ring.opacity);
        // the same dot set again does not fade in again
        ring.set(Some(busy), Some(Alert::UpdateReady));
        assert!(ring.takes_press(false));
        // the dot goes (the person asked: the restart's ring takes the repeat click)
        ring.set(Some(Want { restart_asked: true, ..busy }), None);
        assert!(!ring.dot_shown() && ring.dot_age().is_none());
        assert!(ring.takes_press(true));
    }

    /// Only a press on the dot itself is the dot's: the badge takes presses on the dot's square
    /// alone (around it the caption is the app's), and of that square only the dot.
    #[test]
    fn a_press_counts_only_on_the_dot() {
        let placed = Ring::place([900.0, 600.0], None);
        let (cx, cy) = (placed[0] + SIDE * 0.5, placed[1] + SIDE * 0.5);
        let dot = Ring::dot_rect(placed);
        assert_eq!(dot, [cx - RING * 0.5, cy - RING * 0.5, RING, RING]);
        assert!(dot[0] > placed[0] && dot[0] + dot[2] < placed[0] + placed[2], "inside the ring's badge");
        assert!(Ring::on_dot(placed, [cx, cy]));
        assert!(Ring::on_dot(placed, [cx + RING * 0.5 - 0.5, cy]));
        assert!(!Ring::on_dot(placed, [placed[0] + 1.0, placed[1] + 1.0]), "the badge's corner");
        assert!(!Ring::on_dot(placed, [cx + RING * 0.5 + 1.0, cy]));
    }

    #[test]
    fn faster_work_turns_faster_background_slower() {
        let fg_slow = pace(&Want { ahead: 5, rate: 1.0, ..Default::default() });
        let fg_fast = pace(&Want { ahead: 5, rate: 500.0, ..Default::default() });
        let bg = pace(&Want { o3: 5, rate: 500.0, ..Default::default() });
        assert!(fg_fast > fg_slow && bg < fg_fast && bg > 0.3, "{fg_slow} {fg_fast} {bg}");
    }

    #[test]
    fn the_tooltip_says_what_runs() {
        let w = Want { done: 30, pending: 70, ahead: 70, rate: 120.0, busy: Duration::from_millis(1800), ..Default::default() };
        assert_eq!(summary(Some(w), None), "compiling 70 fns · 30% · 120 fns/s · 1.8 s");
        let w = Want { done: 3, pending: 7, linking: true, ahead: 7, ..Default::default() };
        assert_eq!(summary(Some(w), None), "installing 7 cached fns · 30% · 0.0 s");
        let w = Want { settling: true, busy: Duration::from_secs(2), ..Default::default() };
        assert_eq!(summary(Some(w), None), "settle rebuild · 2.0 s");
        assert_eq!(summary(None, None), "settled");
    }

    fn ai_status(state: AiState, mode: &str, note: &str, elapsed_s: u64, at_ms: u64) -> AiStatus {
        AiStatus {
            state,
            mode: mode.into(),
            note: note.into(),
            elapsed: Duration::from_secs(elapsed_s),
            at_ms,
        }
    }

    #[test]
    fn ai_star_transitions_auto_expires_and_animates_pixels() {
        let mut ring = Ring::new();
        ring.window = Some(Id::new(1, 1));
        assert!(!ring.wanted());

        // Idle -> AiWorking (mode 4.0)
        let work = ai_status(AiState::Working, "implement", "Boards thumbnails", 12, 1000);
        ring.set_with_ai(None, None, Some(work.clone()));
        assert!(ring.wanted() && ring.showing_ai_star());
        assert!(!ring.takes_press(false), "AI star is hover-only, never takes clicks");
        let f1 = ring.look(false);
        assert_eq!(f1.mode, 4.0);
        ring.last -= Duration::from_millis(80);
        let f2 = ring.look(false);
        assert_eq!(f2.mode, 4.0);
        assert_ne!(f1.pixels(), f2.pixels(), "AI star pixels must animate across frames");
        assert_ne!(f1.pixels()[3], f2.pixels()[3], "AI star spin must advance");

        // AiWorking -> AiDone (mode 5.0), then auto-expires after AI_DONE_SHOW -> Idle
        let done = ai_status(AiState::Done, "implement", "Updated live", 15, 2000);
        ring.set_with_ai(None, None, Some(done.clone()));
        assert!(ring.wanted() && ring.showing_ai_star());
        assert!(!ring.takes_press(false), "AI done star never takes clicks");
        let d1 = ring.look(false);
        assert_eq!(d1.mode, 5.0);

        // Simulate elapsed time past AI_DONE_SHOW: ring auto-expires to idle and fades out as star
        ring.ai_terminal_since = Some((AiState::Done, 2000, Instant::now() - AI_DONE_SHOW - Duration::from_millis(10)));
        ring.set_with_ai(None, None, Some(done));
        assert!(!ring.wanted(), "expired AiDone must clear wanted()");
        let fading = ring.look(false);
        assert_eq!(fading.mode, 5.0, "fade-out preserves the emerald AI star shape");
        age(&mut ring, 30);
        assert!(ring.done(), "faded AI star reaches done() -> Idle");

        // AiFailed (mode 6.0)
        let fail = ai_status(AiState::Failed, "live_edit", "Patch rejected", 5, 3000);
        ring.set_with_ai(None, None, Some(fail));
        assert!(ring.wanted() && ring.showing_ai_star());
        assert!(!ring.takes_press(false));
        assert_eq!(ring.look(false).mode, 6.0);
    }

    #[test]
    fn critical_jit_alerts_and_fg_blocks_take_priority_over_ai_star() {
        let mut ring = Ring::new();
        ring.window = Some(Id::new(1, 1));
        let work = ai_status(AiState::Working, "implement", "Refining toolbar", 45, 1000);

        // Quiet background JIT tier-up yields to the glowing AI star
        let bg = Want { done: 5, pending: 20, o3: 20, rate: 5.0, ..Default::default() };
        ring.set_with_ai(Some(bg), None, Some(work.clone()));
        assert!(ring.showing_ai_star());
        assert_eq!(ring.look(false).mode, 4.0);

        // Active foreground JIT UI block takes priority over the AI star
        let block = Want { block: true, lazy: true, ..Default::default() };
        ring.set_with_ai(Some(block), None, Some(work.clone()));
        assert!(!ring.showing_ai_star());
        let l = ring.look(false);
        assert!(l.mode < 1.5, "UI block must render as JIT ring, got {}", l.mode);
        assert!(ring.tip_text().contains("AI: Refining toolbar (45s)"), "{}", ring.tip_text());

        // Alert::UpdateReady takes priority over AI star (and becomes clickable once shown)
        ring.set_with_ai(None, Some(Alert::UpdateReady), Some(work.clone()));
        assert!(!ring.showing_ai_star());
        assert_eq!(ring.look(false).mode, 2.0);
        assert!(ring.tip_text().contains("Update ready") && ring.tip_text().contains("Refining toolbar (45s)"), "{}", ring.tip_text());

        // Alert::Panic takes priority over AI star (red dot, mode 3.0)
        ring.set_with_ai(None, Some(Alert::Panic), Some(work));
        assert!(!ring.showing_ai_star());
        assert_eq!(ring.look(false).mode, 3.0);
    }

    #[test]
    fn ai_tooltip_formats_elapsed_mode_note_and_wide_plate() {
        assert_eq!(format_elapsed(Duration::from_secs(0)), "0s");
        assert_eq!(format_elapsed(Duration::from_secs(12)), "12s");
        assert_eq!(format_elapsed(Duration::from_secs(59)), "59s");
        assert_eq!(format_elapsed(Duration::from_secs(60)), "1m 00s");
        assert_eq!(format_elapsed(Duration::from_secs(444)), "7m 24s");

        let w1 = ai_status(AiState::Working, "implement", "Boards thumbnails + Crumbtree", 444, 1);
        assert_eq!(
            ai_tip_text(&w1),
            "\u{2726} AI \u{b7} Boards thumbnails + Crumbtree \u{b7} 7m 24s \u{b7} click to inspect & steer"
        );

        let w2 = ai_status(AiState::Working, "prototype", "Compact card", 12, 2);
        assert_eq!(
            ai_tip_text(&w2),
            "\u{2726} AI \u{b7} Prototype: Compact card \u{b7} 12s \u{b7} click to inspect & steer"
        );

        let w3 = ai_status(AiState::Working, "prototype", "", 8, 3);
        assert_eq!(
            ai_tip_text(&w3),
            "\u{2726} AI \u{b7} designing prototype \u{b7} 8s \u{b7} click to inspect & steer"
        );

        let d1 = ai_status(AiState::Done, "prototype", "Prototype P3 ready", 20, 4);
        assert_eq!(
            ai_tip_text(&d1),
            "\u{2726} AI done \u{b7} Prototype P3 ready \u{b7} click to inspect & steer"
        );

        let f1 = ai_status(AiState::Failed, "live_edit", "Build failed", 9, 5);
        assert_eq!(
            ai_tip_text(&f1),
            "\u{2726} AI failed \u{b7} Build failed \u{b7} click to inspect & steer"
        );

        // Wide tooltip expands cleanly up to TIP_MAX_W on wide windows.
        let r = Ring::place([1200.0, 800.0], None);
        let tip = Ring::place_tip(r, 400.0, [1200.0, 800.0]);
        assert_eq!(tip[2], (400.0 + 2.0 * TIP_PAD).ceil());
        let clamped = Ring::place_tip(r, 900.0, [1200.0, 800.0]);
        assert_eq!(clamped[2], TIP_MAX_W);
    }
}
