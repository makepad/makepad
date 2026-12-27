//! The font service as a session sees it (HAL.md 13): the host owns the font files and the glyph
//! atlases, this side opens fonts, asks for glyphs and samples the lent atlas textures. The text
//! stack (`makepad-draw`) drives it; the answers arrive as HAL events, are queued here and taken
//! by the next draw (`Cx::hal_take_font_events`).

use super::lent_id;
use crate::{draw_list::DrawListId, event::LentId, Cx};
use std::collections::{HashMap, HashSet};
pub use makepad_hal::font::{wire as hal_font_wire, FontSource as HalFontSource, GlyphEntry as HalGlyphEntry};

/// The glyphs the current draw shows as blank gate its presentation (bounded by the event
/// loop's wait): a frame never presents a glyph that has nothing to show. The text client
/// reports only those (`Outbox::pending`): a glyph drawn with a stand-in (another size, another
/// instance of a variable font) shows ink and does not wait; background requests never wait.
#[derive(Default)]
pub(crate) struct GlyphWait {
    pub(crate) pending: HashSet<(u32, u32, u32, u32)>,
    /// Requests still awaiting a host answer (font, glyph, kind, size bits), across draws.
    /// A session that reopens a font id with requests in flight may leave them counted, as its client would.
    unanswered: HashSet<(u32, u32, u32, u32)>,
    /// The text client's count of requests it holds for its draw's end, not yet sent here
    /// (`Cx::hal_count_queued_glyph_requests`).
    client_queued: Option<fn(&Cx) -> usize>,
    answers_received: u64,
    /// Background requests the host hasn't answered yet (font, glyph, kind, size bits).
    pub(crate) background: HashSet<(u32, u32, u32, u32)>,
    /// The lists that redraw once `background` empties, with the recording that drew each one's
    /// stand-ins: a list recorded again since then already drew whatever had arrived.
    pub(crate) lists_awaiting_background: HashMap<DrawListId, u64>,
    /// The lists that drew a glyph still on its way (blank or as a stand-in), with the recording
    /// that drew it: the next answer redraws them unless they were recorded again, which marked
    /// them anew if they still wait.
    lists_awaiting_answers: HashMap<DrawListId, u64>,
    /// A glyph on its way was looked up outside any list: the next answer redraws everything.
    redraw_all_on_answer: bool,
    pub(crate) presented: HashSet<makepad_hal::Id>,
    /// The glyphs missing when a window's first frame was first drawn, until that frame goes.
    pub(crate) first_missing: Option<HashSet<(u32, u32, u32, u32)>>,
    pub(crate) timed_out: bool,
    /// Glyphs the current draw shows blank (reported, answered or not).
    pub(crate) drawn_blank: usize,
    /// Frames presented with a blank glyph (only after the bounded wait ran out).
    pub(crate) blank_frames: u64,
}

impl GlyphWait {
    /// This draw shows these glyphs (font, glyph, kind, size bits) blank.
    pub(crate) fn note(&mut self, glyphs: &[(u32, u32, u32, u32)]) {
        self.drawn_blank += glyphs.len();
        self.pending.extend(glyphs.iter().copied());
    }

    /// The host answered these glyphs of `font` (any answer: an image or none). Says what should
    /// draw again now: an answer to a background request waits for the last of them.
    pub(crate) fn answered(&mut self, font: u32, entries: &[HalGlyphEntry]) -> GlyphRedraw {
        let mut redraw = GlyphRedraw::Nothing;
        for entry in entries {
            // an upgrade answers no request, but the text that uses it still draws again
            if entry.replaces != 0 {
                redraw = GlyphRedraw::All;
                continue;
            }
            let key = (font, entry.glyph, entry.kind, entry.dpxs_bits);
            self.unanswered.remove(&key);
            self.answers_received += 1;
            let was_pending = self.pending.remove(&key);
            let was_background = self.background.remove(&key);
            if was_pending || !was_background {
                redraw = redraw.max(GlyphRedraw::WaitingLists);
            }
        }
        redraw
    }
}

/// How much of the app an answer from the font service redraws, least first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum GlyphRedraw {
    Nothing,
    /// The lists that drew a glyph still on its way.
    WaitingLists,
    All,
}

/// What the font service told this session.
#[derive(Clone, Debug)]
pub enum HalFontEvent {
    /// `FontOpen` was answered (`hal_font_wire::font_status`).
    Opened { font: u32, status: u32, len: u64, hash: u64, path: String },
    /// An atlas the session may sample (`hal_font_wire::atlas`): draw it through `texture`
    /// (`Texture::set_hal_lent`). A new `generation` voids the entries of the older one.
    Atlas { kind: u32, texture: LentId, width: u32, height: u32, generation: u32 },
    /// Glyphs of the session's font `font` are in the atlas (an entry with `replaces` != 0
    /// upgrades the slot it names, for any font).
    Ready { font: u32, entries: Vec<HalGlyphEntry> },
    /// The host took atlas slots back (slot, generation): drop what names them.
    Evicted { kind: u32, generation: u32, slots: Vec<(u32, u32)> },
}

impl Cx {
    /// Opens a font under the app's own id `font`; answered by `HalFontEvent::Opened`.
    pub fn hal_font_open(&mut self, font: u32, index: u32, vars: &[(u32, f32)], source: HalFontSource<'_>) {
        self.hal.frames.w.open_font(font, index, vars, source);
    }

    /// Asks for glyphs (id, pixels per em) of an open font; `kind` is `hal_font_wire::kind`.
    pub fn hal_glyph_request(&mut self, font: u32, kind: u32, glyphs: &[(u32, f32)]) {
        self.hal_request_glyphs(font, kind, glyphs, false);
    }

    /// `hal_glyph_request` for glyphs nothing waits on, since the app draws stand-ins for them:
    /// their answers redraw nothing until the last one is in.
    pub fn hal_glyph_request_background(&mut self, font: u32, kind: u32, glyphs: &[(u32, f32)]) {
        self.hal_request_glyphs(font, kind, glyphs, true);
    }

    fn hal_request_glyphs(&mut self, font: u32, kind: u32, glyphs: &[(u32, f32)], background: bool) {
        let wait = &mut self.hal.glyph_wait;
        for &(glyph, dpxs) in glyphs {
            // The host answers SLUG requests at size zero because curves are independent of size.
            let bits = if kind == hal_font_wire::kind::SLUG { 0 } else { dpxs.to_bits() };
            let key = (font, glyph, kind, bits);
            wait.unanswered.insert(key);
            if background {
                wait.background.insert(key);
            }
        }
        self.hal.frames.w.request_glyphs(font, kind, glyphs);
    }

    /// Glyph requests still awaiting a host answer. A draw can use any answer already queued.
    pub fn hal_glyph_requests_unanswered(&self) -> usize {
        self.hal.glyph_wait.unanswered.len()
    }

    /// The text client batches a draw's requests and sends them at the draw's end: `count` says
    /// how many it holds now, so they are glyph loads in flight from their lookup on. A draw that
    /// asks mid-draw whether what it recorded is complete (a list recorded once and kept, a
    /// render target's frame) sees the glyphs it just asked for.
    pub fn hal_count_queued_glyph_requests(&mut self, count: fn(&Cx) -> usize) {
        self.hal.glyph_wait.client_queued = Some(count);
    }

    /// The "glyph" loads in flight: requests the text client holds for its draw's end, and those
    /// sent and not yet answered. Between draws the client holds none.
    pub fn hal_glyph_loads(&self) -> usize {
        let queued = self.hal.glyph_wait.client_queued.map_or(0, |count| count(self));
        queued + self.hal_glyph_requests_unanswered()
    }

    /// Glyph answers received by this session, including answers already taken and excluding upgrades.
    pub fn hal_glyph_answers_received(&self) -> u64 {
        self.hal.glyph_wait.answers_received
    }

    /// Glyph answers waiting for a draw to take them. Counted on demand for stall diagnostics.
    pub fn hal_glyph_answers_queued(&self) -> usize {
        self.hal.font_events.iter()
            .map(|event| match event {
                HalFontEvent::Ready { entries, .. } => entries.iter().filter(|entry| entry.replaces == 0).count(),
                _ => 0,
            })
            .sum()
    }

    /// The list being recorded drew a stand-in for a background glyph, so it redraws once those
    /// are all in, unless it's recorded again before that.
    pub fn hal_redraw_list_after_background_glyphs(&mut self, list: DrawListId) {
        let recording_gen = self.draw_lists[list].recording_gen;
        self.hal.glyph_wait.lists_awaiting_background.insert(list, recording_gen);
    }

    /// The list being recorded drew a glyph still on its way, so the next answer redraws it
    /// unless it is recorded again first.
    pub fn hal_redraw_list_on_glyph_answer(&mut self, list: DrawListId) {
        let recording_gen = self.draw_lists[list].recording_gen;
        self.hal.glyph_wait.lists_awaiting_answers.insert(list, recording_gen);
    }

    /// A glyph still on its way was looked up outside any list: the next answer redraws everything.
    pub fn hal_redraw_all_on_glyph_answer(&mut self) {
        self.hal.glyph_wait.redraw_all_on_answer = true;
    }

    /// Redraws what waits for an answer: everything when a lookup had no list, else each list
    /// not recorded again since it drew the glyph.
    fn redraw_lists_awaiting_answers(&mut self) {
        let lists = std::mem::take(&mut self.hal.glyph_wait.lists_awaiting_answers);
        if std::mem::take(&mut self.hal.glyph_wait.redraw_all_on_answer) {
            self.redraw_all();
            return;
        }
        for (list, recording_gen) in lists {
            if self.draw_lists.checked_index(list).is_some_and(|draw_list| draw_list.recording_gen == recording_gen) {
                self.redraw_list(list);
            }
        }
    }

    /// Marks unresolved requests used by this draw: (font, glyph, kind, size bits).
    /// Repeated references are folded together; requests from older draws count only if used.
    pub fn hal_glyphs_pending(&mut self, glyphs: &[(u32, u32, u32, u32)]) {
        self.hal.glyph_wait.note(glyphs);
    }

    /// Frames this session presented with a glyph drawn blank (its pixels not there yet). The
    /// present waits for missing glyphs, so this stays 0 unless that bounded wait ran out.
    pub fn blank_glyph_frames(&self) -> u64 {
        self.hal.glyph_wait.blank_frames
    }

    /// Lets go of atlas slots this session no longer draws from.
    pub fn hal_glyph_release(&mut self, slots: &[(u32, u32)]) {
        self.hal.frames.w.release_glyphs(slots);
    }

    /// Names the atlas slots this session drew from since its last touch.
    pub fn hal_glyph_touch(&mut self, slots: &[(u32, u32)]) {
        self.hal.frames.w.touch_glyphs(slots);
    }

    /// The font service events that arrived since the last call.
    pub fn hal_take_font_events(&mut self) -> Vec<HalFontEvent> {
        std::mem::take(&mut self.hal.font_events)
    }

    pub(crate) fn hal_font_event(&mut self, event: makepad_hal::HalEvent<'_>) {
        use makepad_hal::HalEvent as E;
        let event = match event {
            E::FontOpened { font, status, len, hash, path } => HalFontEvent::Opened { font, status, len, hash, path: String::from_utf8_lossy(path).into_owned() },
            E::AtlasInfo { kind, texture, w, h, generation } => HalFontEvent::Atlas { kind, texture: lent_id(texture), width: w, height: h, generation },
            E::GlyphsReady { font, count, entries } => HalFontEvent::Ready { font, entries: hal_font_wire::read_entries(entries, count) },
            E::AtlasEvicted { kind, generation, count, slots } => HalFontEvent::Evicted { kind, generation, slots: hal_font_wire::read_slots(slots, count) },
            _ => return,
        };
        let had_background_requests = !self.hal.glyph_wait.background.is_empty();
        let mut redraw = GlyphRedraw::All;
        match &event {
            HalFontEvent::Opened { font, status, .. } if *status != hal_font_wire::font_status::OPENED => {
                self.hal.glyph_wait.unanswered.retain(|(f, _, _, _)| f != font);
                self.hal.glyph_wait.pending.retain(|(f, _, _, _)| f != font);
                self.hal.glyph_wait.background.retain(|(f, _, _, _)| f != font);
            }
            // an open that worked changes nothing a draw shows: its glyphs are asked for after it
            HalFontEvent::Opened { .. } => redraw = GlyphRedraw::Nothing,
            HalFontEvent::Ready { font, entries } => redraw = self.hal.glyph_wait.answered(*font, entries),
            _ => {}
        }
        self.hal.font_events.push(event);
        // Not in the background, where the text would only ask again for what the host just took
        // back. The draw once it's back takes these answers.
        if self.hal.in_background {
            return;
        }
        // the text draws again: it takes the answers before it lays out glyphs
        match redraw {
            GlyphRedraw::Nothing => {}
            GlyphRedraw::WaitingLists => self.redraw_lists_awaiting_answers(),
            GlyphRedraw::All => self.redraw_all(),
        }
        if had_background_requests && self.hal.glyph_wait.background.is_empty() {
            let mut redrew_a_list = false;
            for (list, recording_gen) in std::mem::take(&mut self.hal.glyph_wait.lists_awaiting_background) {
                if self.draw_lists.checked_index(list).is_some_and(|draw_list| draw_list.recording_gen == recording_gen) {
                    self.redraw_list(list);
                    redrew_a_list = true;
                }
            }
            // with no list left to redraw, the text still has to draw once to take these answers
            if !redrew_a_list {
                self.redraw_all();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answer(glyph: u32, size: f32) -> HalGlyphEntry {
        HalGlyphEntry {
            glyph, dpxs_bits: size.to_bits(), kind: 1, atlas_kind: 1, plane: 0, rect: [0; 4], padding: 0,
            origin: [0.0; 2], scale: size, size_h: 0.0, slot: 3, slot_gen: 1, replaces: 0, replaces_gen: 0,
        }
    }

    /// An answer redraws the lists waiting on a glyph, everything for an upgrade, and a background
    /// answer nothing until the last of them.
    #[test]
    fn answers_say_how_much_to_redraw() {
        let mut wait = GlyphWait::default();
        let key = (7, 44, 1, 14.0f32.to_bits());
        wait.note(&[key]);
        assert_eq!(wait.answered(7, &[answer(44, 14.0)]), GlyphRedraw::WaitingLists);
        let mut upgrade = answer(44, 14.0);
        upgrade.replaces = 3;
        assert_eq!(wait.answered(7, &[answer(45, 14.0), upgrade]), GlyphRedraw::All);
        let background = (7, 46, 1, 14.0f32.to_bits());
        wait.background.insert(background);
        assert_eq!(wait.answered(7, &[answer(46, 14.0)]), GlyphRedraw::Nothing);
        assert!(GlyphRedraw::Nothing < GlyphRedraw::WaitingLists && GlyphRedraw::WaitingLists < GlyphRedraw::All);
    }

    /// A glyph answered once can be drawn blank again later (its slot was released after it
    /// went undrawn, or evicted, and no other size of it is held): that draw waits for it like
    /// for a glyph never seen. Before, a glyph seen once never held a frame again, and text
    /// scrolled back into view flashed blank for a frame or more (Stage's code pane, 2026-10-13).
    #[test]
    fn a_glyph_seen_before_still_holds_a_frame_that_shows_it_blank() {
        let mut wait = GlyphWait::default();
        let key = (7, 44, 1, 14.0f32.to_bits());
        wait.note(&[key]);
        wait.answered(7, &[answer(44, 14.0)]);
        assert!(wait.pending.is_empty());
        // later: the same glyph, blank again
        wait.note(&[key]);
        assert!(wait.pending.contains(&key), "a blank glyph holds the frame even when seen before");
        // an answer for another size does not release it
        wait.answered(7, &[answer(44, 20.0)]);
        assert!(wait.pending.contains(&key));
        wait.answered(7, &[answer(44, 14.0)]);
        assert!(wait.pending.is_empty());
    }
}
