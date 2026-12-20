//! `SynthTrack{}`: the selected voice's timeline and its melody variants,
//! drawn by the voice tree unfolded under the voice whose "variations" was
//! pressed (where the panel lists it, it takes no room). The arrangement shows where the voice plays; its
//! part (one cycle) is a roll, where a drag picks the bars the next
//! variants change (none: the whole part). The variant buttons make them:
//! the procedural ones at once and seeded (variations, more syncopated,
//! simpler, darker, answer phrase, re-harmonise, busier, humanise), the AI
//! ones from the score's agent. Each variant is a card showing what it
//! changed (its new notes bright, the original's it dropped as ghosts):
//! play it in place in the song (play the original to compare), keep it,
//! apply it (one undo step), or pick it bar by bar under the cards and
//! apply the merge.

use crate::host::{self as synth, Inline, Track, Variants, VaryAction};
use makepad_value_pickers::panel::control::{DrawPanelShape, R_CONTROL};
use makepad_widgets::*;

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*

    mod.widgets.SynthTrackBase = #(SynthTrack::register_widget(vm))
    /** The selected voice's timeline and melody variants (audition, keep, apply, merge). */
    mod.widgets.SynthTrack = set_type_default() do mod.widgets.SynthTrackBase{
        width: Fill height: Fit
        asks: "4 variations|more syncopated|darker and simpler|an answer phrase|re-harmonise it"
        draw_bg +: {color: #x00000000}
        draw_cell +: {color: #x00000000}
        draw_text +: {max_lines: 1 text_overflow: TextOverflow.Ellipsis text_style: theme.font_regular{font_size: 8}}
        draw_bold +: {max_lines: 1 text_overflow: TextOverflow.Ellipsis text_style: theme.font_bold{font_size: 8.5}}
        draw_small +: {max_lines: 1 text_overflow: TextOverflow.Ellipsis text_style: theme.font_regular{font_size: 8}}
    }
}

fn color(value: u32, alpha: f32) -> Vec4f {
    let mut c = Vec4f::from_u32(value);
    c.w *= alpha;
    c
}

const ROLL: f64 = 64.0;
const CHIP: f64 = 20.0;
const CARD: f64 = 72.0;
const LEFT: Align = Align { x: 0.0, y: 0.5 };
const CENTER: Align = Align { x: 0.5, y: 0.5 };

/// The last bar may be partial. A drag outside the roll stays in the phrase.
fn bar_at(fraction: f64, beats: f64, bar: f64) -> f64 {
    let count = (beats / bar).ceil().max(1.0);
    (fraction * beats / bar).floor().clamp(0.0, count - 1.0)
}

#[derive(Clone, Debug, PartialEq)]
enum Hot {
    Make(String, bool),
    Play(usize),
    Keep(usize),
    Apply(usize),
    Pick(usize, usize),
    Merge,
    Clear,
    Roll,
}

#[derive(Script, ScriptHook, Widget)]
pub struct SynthTrack {
    #[uid]
    uid: WidgetUid,
    #[walk]
    walk: Walk,
    #[redraw]
    #[live]
    draw_bg: DrawColor,
    #[live]
    draw_cell: DrawColor,
    #[live]
    draw_button: DrawPanelShape,
    #[live]
    draw_text: DrawText,
    #[live]
    draw_bold: DrawText,
    #[live]
    draw_small: DrawText,
    /// The AI asks offered, `|` between them.
    #[live]
    asks: String,
    #[rust]
    hots: Vec<(Rect, Hot)>,
    #[rust]
    roll: Rect,
    #[rust]
    hover: Option<Hot>,
    /// The bars a drag on the roll picked (from, to), while dragging.
    #[rust]
    drag: Option<(f64, f64)>,
    /// Bar by bar, which card the merge takes (0 the original).
    #[rust]
    picks: Vec<usize>,
    #[rust]
    picks_for: String,
    #[rust]
    next_frame: NextFrame,
    /// Drawn by the tree this frame, and so in the last (its events).
    #[rust]
    drawn: bool,
    #[rust]
    inline: bool,
}

impl SynthTrack {
    /// The selected voice, as long as its part (its phrase) once read.
    fn voice(&self) -> Option<(Track, Variants)> {
        let selected = synth::selected()?;
        let mut track = synth::tracks().into_iter().find(|t| t.name == selected)?;
        let variants = synth::variants(&track.name);
        if variants.beats > 0.0 {
            track.beats = variants.beats;
        }
        Some((track, variants))
    }

    fn bar_at(&self, x: f64, track: &Track) -> f64 {
        bar_at((x - self.roll.pos.x) / self.roll.size.x.max(1.0), track.beats, track.beats_per_bar.max(1.0))
    }

    fn draw_notes(&mut self, cx: &mut Cx2d, r: Rect, notes: &[(f64, f32, f32, f32, bool)], beats: f64, ink: u32) {
        let (lo, hi) = notes.iter().filter(|n| !n.4).fold((f32::MAX, f32::MIN), |(a, b), n| (a.min(n.1), b.max(n.1)));
        let span = if hi > lo { (hi - lo) as f64 } else { 12.0 };
        for n in notes {
            let nx = r.pos.x + n.0 / beats.max(1.0) * r.size.x;
            let nw = (n.2 as f64 / beats.max(1.0) * r.size.x).max(2.0).min((r.pos.x + r.size.x - nx).max(0.0));
            let ny = if n.4 { r.pos.y + r.size.y * 0.5 - 1.5 } else { r.pos.y + r.size.y - 4.0 - ((n.1 - lo) as f64 / span) * (r.size.y - 8.0) };
            self.draw_cell.color = color(ink, 0.35 + 0.65 * n.3.clamp(0.0, 1.0));
            self.draw_cell.draw_abs(cx, Rect { pos: dvec2(nx, ny), size: dvec2(nw, 3.0) });
        }
    }

    /// A card's notes against the original's: the notes it changed bright,
    /// those it keeps dim, the original's it dropped as faint ghosts. The
    /// number it changed.
    fn draw_diff(&mut self, cx: &mut Cx2d, r: Rect, notes: &[(f64, f32, f32, f32, bool)], original: &[(f64, f32, f32, f32, bool)], beats: f64) -> usize {
        let p = makepad_look::palette::get(cx);
        let (lo, hi) = notes.iter().chain(original).filter(|n| !n.4).fold((f32::MAX, f32::MIN), |(a, b), n| (a.min(n.1), b.max(n.1)));
        let span = if hi > lo { (hi - lo) as f64 } else { 12.0 };
        // Phrase notes are in beat order. Compare only simultaneous notes.
        let contains = |part: &[(f64, f32, f32, f32, bool)], n: &(f64, f32, f32, f32, bool)| {
            let from = part.partition_point(|m| m.0 < n.0 - 1e-3);
            part[from..].iter().take_while(|m| m.0 < n.0 + 1e-3).any(|m| (m.0 - n.0).abs() < 1e-3 && m.1 == n.1 && m.4 == n.4)
        };
        let place = |n: &(f64, f32, f32, f32, bool)| {
            let nx = r.pos.x + n.0 / beats.max(1.0) * r.size.x;
            let nw = (n.2 as f64 / beats.max(1.0) * r.size.x).max(2.0).min((r.pos.x + r.size.x - nx).max(0.0));
            let ny = if n.4 { r.pos.y + r.size.y * 0.5 - 1.5 } else { r.pos.y + r.size.y - 4.0 - ((n.1 - lo) as f64 / span) * (r.size.y - 8.0) };
            Rect { pos: dvec2(nx, ny), size: dvec2(nw, 3.0) }
        };
        for o in original.iter().filter(|o| !contains(notes, o)) {
            self.draw_cell.color = color(p.muted, 0.35);
            self.draw_cell.draw_abs(cx, place(o));
        }
        let mut changed = 0;
        for n in notes {
            let kept = contains(original, n);
            if !kept {
                changed += 1;
            }
            self.draw_cell.color = if kept { color(p.info, 0.3) } else { color(p.accent, 0.6 + 0.4 * n.3.clamp(0.0, 1.0)) };
            self.draw_cell.draw_abs(cx, place(n));
        }
        changed
    }

    fn button(&mut self, cx: &mut Cx2d, r: Rect, text: &str, on: bool, hot: Hot) {
        let p = makepad_look::palette::get(cx);
        let hover = self.hover.as_ref() == Some(&hot);
        let look = p.pick(on, hover, p.raised);
        self.draw_button.edged_round(cx, r, color(look.fill, 1.0), color(if hover { p.accent } else { look.edge }, 1.0), 1.0, R_CONTROL);
        let ink = match hot {
            Hot::Make(_, true) => p.info,
            _ if on => p.accent,
            _ => look.ink,
        };
        self.draw_small.color = color(ink, 1.0);
        let line = Walk::fixed((r.size.x - 8.0).max(0.0), 12.0).with_abs_pos(r.pos + dvec2(4.0, (r.size.y - 12.0) * 0.5));
        self.draw_small.draw_walk_with_wrap(cx, line, CENTER, false, text);
        self.hots.push((r, hot));
    }

    fn chip(&mut self, cx: &mut Cx2d, text: &str, on: bool, hot: Hot) {
        let width = makepad_widgets::badge::advance(&self.draw_small, cx, text) + 14.0;
        let r = cx.walk_turtle(Walk::fixed(width.min(cx.turtle().inner_rect().size.x), CHIP));
        self.button(cx, r, text, on, hot);
    }
}

impl Widget for SynthTrack {
    fn handle_event(&mut self, cx: &mut Cx, event: &Event, _scope: &mut Scope) {
        synth::register_inline(Inline::Track, self.uid);
        if self.next_frame.is_event(event).is_some() {
            self.redraw(cx);
        }
        if !self.inline {
            return;
        }
        let hot_at = |abs: DVec2, hots: &[(Rect, Hot)]| hots.iter().find(|(r, _)| r.contains(abs)).map(|(_, h)| h.clone());
        match event.hits(cx, self.draw_bg.area()) {
            Hit::FingerHoverIn(fe) | Hit::FingerHoverOver(fe) => {
                let hover = hot_at(fe.abs, &self.hots);
                cx.set_cursor(match hover {
                    Some(Hot::Roll) => MouseCursor::EwResize,
                    Some(_) => MouseCursor::Hand,
                    None => MouseCursor::Default,
                });
                if hover != self.hover {
                    self.hover = hover;
                    self.redraw(cx);
                }
            }
            Hit::FingerHoverOut(_) => {
                self.hover = None;
                self.redraw(cx);
            }
            Hit::FingerDown(fe) if fe.is_primary_hit() && self.roll.contains(fe.abs) => {
                let Some((track, _)) = self.voice() else { return };
                let b = self.bar_at(fe.abs.x, &track);
                self.drag = Some((b, b));
                self.redraw(cx);
            }
            Hit::FingerMove(fe) => {
                if let Some((a, _)) = self.drag {
                    let Some((track, _)) = self.voice() else { return };
                    self.drag = Some((a, self.bar_at(fe.abs.x, &track)));
                    self.redraw(cx);
                }
            }
            Hit::FingerUp(fe) => {
                if fe.cancelled {
                    self.drag = None;
                    self.redraw(cx);
                    return;
                }
                let Some((track, vars)) = self.voice() else { return };
                if let Some((a, b)) = self.drag.take() {
                    let (a, b) = (a.min(b), a.max(b));
                    // A tap on the roll: the whole part again.
                    let region = (fe.was_tap() && a == b).then_some(None).unwrap_or(Some((a * track.beats_per_bar, (b + 1.0) * track.beats_per_bar)));
                    synth::vary(&track.name, VaryAction::Region(region));
                    self.redraw(cx);
                    return;
                }
                if !(fe.is_over && fe.was_tap()) {
                    return;
                }
                let playing = vars.playing;
                let action = match hot_at(fe.abs, &self.hots) {
                    Some(Hot::Make(kind, ai)) => Some(VaryAction::Make { kind, ai, n: 4 }),
                    Some(Hot::Play(i)) => Some(VaryAction::Audition(if playing == Some(i) { None } else { Some(i) })),
                    Some(Hot::Keep(i)) => Some(VaryAction::Keep(i)),
                    Some(Hot::Apply(i)) => Some(VaryAction::Apply(i)),
                    Some(Hot::Pick(bar, card)) => {
                        if self.picks.len() <= bar {
                            self.picks.resize(bar + 1, 0);
                        }
                        self.picks[bar] = if self.picks[bar] == card { 0 } else { card };
                        None
                    }
                    Some(Hot::Merge) => Some(VaryAction::Merge(self.picks.clone())),
                    Some(Hot::Clear) => Some(VaryAction::Clear),
                    _ => None,
                };
                if let Some(action) = action {
                    // Applied or cleared: the cards change, the bar picks go.
                    if matches!(action, VaryAction::Apply(_) | VaryAction::Merge(_) | VaryAction::Clear) {
                        self.picks.clear();
                    }
                    synth::vary(&track.name, action);
                }
                self.redraw(cx);
            }
            _ => {}
        }
    }

    fn draw_walk(&mut self, cx: &mut Cx2d, _scope: &mut Scope, walk: Walk) -> DrawStep {
        if !synth::drawing_inline() {
            // The panel's own pass: the tree drew it (or not) already.
            synth::register_inline(Inline::Track, self.uid);
            self.inline = std::mem::take(&mut self.drawn);
            cx.walk_turtle(Walk { height: Size::Fixed(0.0), ..walk });
            return DrawStep::done();
        }
        let Some((track, vars)) = self.voice() else {
            cx.walk_turtle(Walk { height: Size::Fixed(0.0), ..walk });
            return DrawStep::done();
        };
        self.drawn = true;
        if self.picks_for != track.name {
            self.picks_for = track.name.clone();
            self.picks.clear();
        }
        let p = makepad_look::palette::get(cx);
        let bar = track.beats_per_bar.max(1.0);
        let bars = (track.beats / bar).ceil().max(1.0) as usize;
        let row = |h| Walk::new(Size::fill(), Size::Fixed(h));
        let wrap = Layout { spacing: 4.0, wrap_spacing: 4.0, align: LEFT, ..Layout::flow_right_wrap() };
        self.draw_bg.color = color(p.well, 1.0);
        self.draw_bg.begin(cx, walk, Layout {
            padding: Inset { left: 8.0, right: 8.0, top: 6.0, bottom: 8.0 }, spacing: 6.0, ..Layout::flow_down()
        });
        self.hots.clear();
        self.draw_bold.color = color(p.text_hi, 1.0);
        self.draw_bold.draw_walk(cx, row(14.0), LEFT, &format!("{}  ·  {bars} bar{}", track.name, if bars == 1 { "" } else { "s" }));
        let strip = cx.walk_turtle(row(8.0));
        let (x0, x1, y) = (strip.pos.x, strip.pos.x + strip.size.x, strip.pos.y);
        // The arrangement: where it plays.
        let song: f64 = track.sections.iter().map(|s| s.1).sum::<f64>().max(1.0);
        let mut sx = x0;
        for (_, beats, plays) in &track.sections {
            let w = beats / song * (x1 - x0);
            self.draw_cell.color = color(if *plays { p.accent } else { p.control }, if *plays { 0.7 } else { 1.0 });
            self.draw_cell.draw_abs(cx, Rect { pos: dvec2(sx, y), size: dvec2((w - 1.0).max(1.0), 8.0) });
            sx += w;
        }
        // The part: one cycle, bars marked, the region shaded.
        self.roll = cx.walk_turtle(row(ROLL));
        let y = self.roll.pos.y;
        self.draw_cell.color = color(p.panel, 1.0);
        self.draw_cell.draw_abs(cx, self.roll);
        let region = match self.drag {
            Some((a, b)) => Some((a.min(b) * track.beats_per_bar, (a.max(b) + 1.0) * track.beats_per_bar)),
            None => vars.region,
        };
        if let Some((a, b)) = region {
            let ra = self.roll.pos.x + a / track.beats * self.roll.size.x;
            let rb = self.roll.pos.x + b.min(track.beats) / track.beats * self.roll.size.x;
            self.draw_cell.color = color(p.accent_wash, 1.0);
            self.draw_cell.draw_abs(cx, Rect { pos: dvec2(ra, y), size: dvec2(rb - ra, ROLL) });
        }
        for b in 1..bars {
            let bx = self.roll.pos.x + b as f64 * bar / track.beats * self.roll.size.x;
            self.draw_cell.color = color(p.line, 1.0);
            self.draw_cell.draw_abs(cx, Rect { pos: dvec2(bx, y), size: dvec2(1.0, ROLL) });
        }
        let original = vars.cards.first().map_or(&track.notes, |c| &c.notes);
        let roll = self.roll;
        self.draw_notes(cx, roll, original, track.beats, p.accent);
        self.hots.push((self.roll, Hot::Roll));
        let note = match (&vars.busy, region) {
            (Some(busy), _) => busy.clone(),
            (None, Some((a, b))) => format!("Bars {}–{}  ·  Tap roll to reset", (a / bar) as usize + 1, (b / bar).ceil() as usize),
            (None, None) => "Whole phrase  ·  Drag to select bars".into(),
        };
        self.draw_text.color = color(if vars.busy.is_some() { p.amber } else { p.secondary }, 1.0);
        self.draw_text.draw_walk(cx, row(13.0), LEFT, &note);
        cx.begin_turtle(Walk::fill_fit(), wrap);
        for (kind, label) in makepad_score_live::vary::KINDS {
            self.chip(cx, label, false, Hot::Make(kind.to_string(), false));
        }
        cx.end_turtle();
        if !self.asks.is_empty() {
            cx.begin_turtle(Walk::fill_fit(), wrap);
            let asks = self.asks.clone();
            for ask in asks.split('|').map(str::trim).filter(|a| !a.is_empty()) {
                self.chip(cx, &format!("AI · {ask}"), false, Hot::Make(ask.into(), true));
            }
            cx.end_turtle();
        }
        cx.begin_turtle(Walk::fill_fit(), wrap);
        let playing = vars.playing == Some(0);
        self.chip(cx, if playing { "Stop original" } else { "Play original" }, playing, Hot::Play(0));
        if vars.cards.iter().skip(1).any(|card| !card.kept) {
            self.chip(cx, "Clear unkept", false, Hot::Clear);
        }
        cx.end_turtle();

        for (i, card) in vars.cards.iter().enumerate().skip(1) {
            let r = cx.walk_turtle(row(CARD));
            let playing = vars.playing == Some(i);
            self.draw_button.fill_round(cx, r, color(if playing { p.accent_wash } else { p.panel }, 1.0), R_CONTROL);
            let width = (r.size.x - 12.0).max(0.0);
            let roll = Rect { pos: r.pos + dvec2(6.0, 28.0), size: dvec2(width, 26.0) };
            let changed = self.draw_diff(cx, roll, &card.notes, original, track.beats);
            let actions = [
                (if playing { "Revert" } else { "Play" }, playing, Hot::Play(i)),
                (if card.kept { "Kept" } else { "Keep" }, card.kept, Hot::Keep(i)),
                ("Apply", false, Hot::Apply(i)),
            ];
            let button_w = (width / 4.0).min(46.0);
            let left = width - button_w * 3.0 - 8.0;
            let name = Walk::fixed((left - 4.0).max(0.0), 14.0).with_abs_pos(r.pos + dvec2(6.0, 7.0));
            self.draw_bold.draw_walk(cx, name, LEFT, &format!("{}  ·  +{changed}", card.label));
            for (j, (label, active, hot)) in actions.into_iter().enumerate() {
                let at = r.pos + dvec2(6.0 + left + j as f64 * (button_w + 4.0), 4.0);
                self.button(cx, Rect { pos: at, size: dvec2(button_w, CHIP) }, label, active, hot);
            }
            // Each pick covers the part of the roll it will contribute.
            for b in 0..bars {
                let start = b as f64 * bar / track.beats * width;
                let end = ((b + 1) as f64 * bar / track.beats).min(1.0) * width;
                let cell = Rect { pos: roll.pos + dvec2(start, 28.0), size: dvec2(end - start, 12.0) };
                let hot = Hot::Pick(b, i);
                let picked = self.picks.get(b).copied() == Some(i);
                let fill = if picked { p.accent } else if self.hover.as_ref() == Some(&hot) { p.control_hover } else { p.control };
                self.draw_cell.color = color(fill, 1.0);
                self.draw_cell.draw_abs(cx, Rect { pos: cell.pos + dvec2(0.0, 2.0), size: dvec2((cell.size.x - 2.0).max(cell.size.x * 0.5), 8.0) });
                self.hots.push((cell, hot));
            }
        }
        let picked = self.picks.iter().filter(|&&i| i > 0).count();
        if picked > 0 {
            self.chip(cx, &format!("Apply merge  ·  {picked} of {bars} bars"), true, Hot::Merge);
        }
        self.draw_bg.end(cx);
        if vars.busy.is_some() {
            self.next_frame = cx.new_next_frame();
        }
        DrawStep::done()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn region_drag_stays_in_the_phrase() {
        assert_eq!(bar_at(-0.2, 8.0, 4.0), 0.0);
        assert_eq!(bar_at(0.5, 8.0, 4.0), 1.0);
        assert_eq!(bar_at(1.0, 8.0, 4.0), 1.0);
        assert_eq!(bar_at(1.3, 10.0, 4.0), 2.0);
    }
}
