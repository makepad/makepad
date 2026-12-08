//! Find in page (Cmd/Ctrl+F), native engine: a floating bar under the toolbar's right end with
//! the query, a `3 / 12` counter, previous / next and close. Enter and Shift+Enter step through
//! the matches (wrapping at the ends), Esc closes the bar.
//!
//! The search runs over the active tab's layout (`PageSession::paint_tree`): every text fragment
//! of the document, not only what is on screen, ignoring case. A match's box is measured with
//! the surface's own text measurer; the boxes are kept in document px and drawn as a highlight
//! over the page (the active one stronger), and the active one is scrolled into view.
//! Cost: one pass over the document's text per query change or step (O(text), on the UI
//! thread), nothing per frame but the visible boxes' quads.
#![forbid(unsafe_code)]

use crate::native_backend::NativeBackend;
use crate::tabs::TabId;
use crate::webview::WebView;
use makepad_web_renderer::wt::TextMeasurer;
use makepad_web_renderer::{wt, WebSurface};
use makepad_widgets::*;

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*

    let FindButton = MpToolButton{
        width: 28
        height: 28
        margin: Inset{}
        icon_walk: Walk{width: 14 height: 14}
        draw_bg +: {border_radius: 14.0}
    }

    // The bar, under the toolbar's right end.
    mod.widgets.FindBarLayer = View{
        width: Fill
        height: Fill
        flow: Right
        align: Align{x: 1.0 y: 0.0}
        padding: Inset{top: 46 right: 56 left: 0 bottom: 0}
        find_bar := RoundedShadowView{
            visible: false
            width: 372
            height: Fit
            flow: Right
            align: Align{x: 0.0 y: 0.5}
            padding: Inset{left: 12 right: 6 top: 5 bottom: 5}
            spacing: 2
            draw_bg +: {
                color: mod.browser_theme.menu_bg
                border_radius: 8.0
                border_size: 1.0
                border_color: mod.browser_theme.menu_border
                shadow_color: mod.browser_theme.menu_shadow
                shadow_radius: 16.0
                shadow_offset: vec2(0.0, 4.0)
            }
            find_input := TextInputFlat{
                width: Fill
                height: 30
                empty_text: "Find in page"
                padding: Inset{left: 2 right: 4 top: 6.6 bottom: 8.6}
                draw_bg +: {
                    border_radius: 0.0
                    border_size: 0.0
                    color: #00000000
                    color_hover: #00000000
                    color_focus: #00000000
                    color_down: #00000000
                    color_empty: #00000000
                    border_color: #00000000
                    border_color_hover: #00000000
                    border_color_focus: #00000000
                    border_color_down: #00000000
                    border_color_empty: #00000000
                }
                draw_selection +: {
                    color: mod.browser_theme.omnibox_selection
                    color_hover: mod.browser_theme.omnibox_selection
                    color_focus: mod.browser_theme.omnibox_selection
                    color_down: mod.browser_theme.omnibox_selection
                }
                draw_cursor +: {color: mod.browser_theme.omnibox_cursor}
                draw_text +: {
                    color: mod.browser_theme.omnibox_text
                    color_hover: mod.browser_theme.omnibox_text
                    color_focus: mod.browser_theme.omnibox_text
                    color_empty: mod.browser_theme.omnibox_placeholder
                    color_empty_hover: mod.browser_theme.omnibox_placeholder
                    text_style: theme.font_regular{font_size: 10.0}
                }
            }
            find_count := Label{
                width: Fit
                margin: Inset{left: 4 right: 6}
                text: ""
                draw_text +: {color: mod.browser_theme.tab_text_inactive text_style: theme.font_regular{font_size: 9.2}}
            }
            SolidView{width: 1 height: 20 draw_bg +: {color: mod.browser_theme.menu_divider}}
            find_prev := FindButton{draw_icon.svg: crate_resource("self:resources/icons/chevron_up.svg")}
            find_next := FindButton{draw_icon.svg: crate_resource("self:resources/icons/chevron_down.svg")}
            find_close := FindButton{draw_icon.svg: crate_resource("self:resources/icons/close.svg")}
        }
    }
}

fn fold(c: char) -> char {
    c.to_lowercase().next().unwrap_or(c)
}

/// Where `query` occurs in `text`, ignoring case: `(first char, char count)` of each, left to
/// right, not overlapping.
pub fn match_spans(text: &str, query: &str) -> Vec<(usize, usize)> {
    let q: Vec<char> = query.chars().map(fold).collect();
    let t: Vec<char> = text.chars().map(fold).collect();
    let mut out = Vec::new();
    if q.is_empty() {
        return out;
    }
    let mut i = 0;
    while i + q.len() <= t.len() {
        if t[i..i + q.len()] == q[..] {
            out.push((i, q.len()));
            i += q.len();
        } else {
            i += 1;
        }
    }
    out
}

/// The search of one tab: its query, the matches' boxes (document px) and the active one.
#[derive(Clone, Debug, Default)]
pub struct FindState {
    pub tab: Option<TabId>,
    pub query: String,
    pub matches: Vec<wt::Rect>,
    pub active: usize,
}

impl FindState {
    /// The counter: "3 / 12", "0 / 0" when nothing matches, empty without a query.
    pub fn label(&self) -> String {
        match (self.query.is_empty(), self.matches.len()) {
            (true, _) => String::new(),
            (false, 0) => "0 / 0".to_string(),
            (false, n) => format!("{} / {n}", self.active + 1),
        }
    }

    /// New matches for the same query keep the active index where it can stay.
    pub fn set_matches(&mut self, tab: Option<TabId>, query: &str, matches: Vec<wt::Rect>) {
        if self.tab != tab || self.query != query { self.active = 0; }
        (self.tab, self.query, self.matches) = (tab, query.to_string(), matches);
        if self.active >= self.matches.len() { self.active = 0; }
    }

    /// The next (or previous) match, wrapping around at the ends.
    pub fn step(&mut self, forward: bool) {
        let n = self.matches.len();
        if n > 0 { self.active = if forward { (self.active + 1) % n } else { (self.active + n - 1) % n }; }
    }

    pub fn active_rect(&self) -> Option<wt::Rect> {
        self.matches.get(self.active).copied()
    }
}

impl NativeBackend {
    /// The boxes (document px) of every match of `query` in the tab's text, in document order.
    pub fn find_rects(&self, cx: &mut Cx, surface: &mut WebSurface, id: TabId, query: &str) -> Vec<wt::Rect> {
        let Some(session) = self.session(id) else { return Vec::new() };
        let mut measurer = surface.text_measurer(cx);
        let mut out = Vec::new();
        let paint_tree = session.paint_tree();
        for item in paint_tree.nodes.iter().flat_map(|n| &n.lines).flat_map(|l| &l.items) {
            let makepad_web_layout::LineItem::Text(frag) = item else { continue };
            let spans = match_spans(&frag.text, query);
            if spans.is_empty() {
                continue;
            }
            // The fragment's own width is the truth; the measurer only splits it.
            let font = paint_tree.fragment_font(frag);
            let full = measurer.measure_width(font, &frag.text);
            let k = if full > 0.0 && frag.rect.width > 0.0 { frag.rect.width / full } else { 1.0 };
            let byte = |c: usize| frag.text.char_indices().nth(c).map_or(frag.text.len(), |(b, _)| b);
            for (start, len) in spans {
                let (b0, b1) = (byte(start), byte(start + len));
                let x = measurer.measure_width(font, &frag.text[..b0]) * k;
                let w = measurer.measure_width(font, &frag.text[b0..b1]) * k;
                out.push(wt::Rect::new(frag.rect.x + x, frag.rect.y, w, frag.rect.height));
            }
        }
        out
    }
}

impl WebView {
    /// Searches the active tab for `query` (native engine); the counter's text.
    pub fn find(&mut self, cx: &mut Cx, query: &str) -> String {
        let id = self.tabs.active_id();
        let matches = match (&self.native, id) {
            (Some(native), Some(id)) if !query.is_empty() => native.find_rects(cx, &mut self.native_surface, id, query),
            _ => Vec::new(),
        };
        self.find.set_matches(id, query, matches);
        self.reveal_active_match(cx);
        self.find.label()
    }

    /// The next or previous match, searching again first (the page may have changed).
    pub fn find_step(&mut self, cx: &mut Cx, forward: bool) -> String {
        let query = self.find.query.clone();
        self.find(cx, &query);
        self.find.step(forward);
        self.reveal_active_match(cx);
        self.find.label()
    }

    pub fn find_clear(&mut self, cx: &mut Cx) {
        self.find = FindState::default();
        self.redraw(cx);
    }

    /// Scrolls the active match into view when it is off screen, a third from the top.
    fn reveal_active_match(&mut self, cx: &mut Cx) {
        self.redraw(cx);
        let (Some(rect), Some(id)) = (self.find.active_rect(), self.find.tab) else { return };
        let Some(native) = &mut self.native else { return };
        let Some(tree) = native.session(id).map(|s| s.paint_tree()) else { return };
        let (scroll, view) = (tree.viewport_scroll, tree.viewport);
        let visible = rect.y >= scroll.y && rect.y + rect.height <= scroll.y + view.height
            && rect.x >= scroll.x && rect.x + rect.width <= scroll.x + view.width;
        if !visible {
            let x = if rect.x + rect.width <= view.width { 0.0 } else { (rect.x - view.width / 3.0).max(0.0) };
            native.scroll_page_to(cx, &mut self.native_surface, x, (rect.y - view.height / 3.0).max(0.0));
            self.after_native(cx);
        }
    }

    /// The matches' highlight over the page drawn in `area` (its rect on screen).
    pub(crate) fn draw_find(&mut self, cx: &mut Cx2d, area: Rect) {
        let (Some(native), Some(id)) = (&self.native, self.find.tab) else { return };
        if self.find.matches.is_empty() || self.tabs.active_id() != Some(id) { return; }
        let Some(scroll) = native.session(id).map(|s| s.paint_tree().viewport_scroll) else { return };
        let z = native.zoom(id).unwrap_or(1.0) as f64;
        for (i, r) in self.find.matches.iter().enumerate() {
            let pos = area.pos + dvec2((r.x - scroll.x) as f64 * z, (r.y - scroll.y) as f64 * z);
            let rect = Rect { pos, size: dvec2(r.width as f64 * z, r.height as f64 * z) };
            if rect.pos.y + rect.size.y < area.pos.y || rect.pos.y > area.pos.y + area.size.y
                || rect.pos.x + rect.size.x < area.pos.x || rect.pos.x > area.pos.x + area.size.x { continue; }
            self.find_ink.color = if i == self.find.active { vec4(1.0, 0.59, 0.0, 0.55) } else { vec4(1.0, 0.92, 0.23, 0.45) };
            self.find_ink.draw_abs(cx, rect);
        }
    }
}

/// What a press or key in the bar asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FindCommand {
    Query(String),
    Next,
    Prev,
    Close,
}

pub fn is_open(cx: &Cx, ui: &WidgetRef) -> bool {
    ui.view(cx, ids!(find_bar)).visible()
}

/// Shows the bar with its query selected, ready to type over.
pub fn open(cx: &mut Cx, ui: &WidgetRef) {
    ui.view(cx, ids!(find_bar)).set_visible(cx, true);
    let input = ui.text_input(cx, ids!(find_input));
    input.set_key_focus(cx);
    input.borrow_mut().map(|mut inner| inner.select_all(cx));
    ui.redraw(cx);
}

pub fn close(cx: &mut Cx, ui: &WidgetRef) {
    ui.view(cx, ids!(find_bar)).set_visible(cx, false);
    ui.redraw(cx);
}

pub fn set_label(cx: &mut Cx, ui: &WidgetRef, label: &str) {
    let count = ui.label(cx, ids!(find_count));
    if count.text() != label { count.set_text(cx, label); }
}

pub fn query(cx: &Cx, ui: &WidgetRef) -> String {
    ui.text_input(cx, ids!(find_input)).text()
}

/// The bar's press or key, if any: Enter is next, Shift+Enter previous, Esc closes.
pub fn command(cx: &mut Cx, ui: &WidgetRef, actions: &Actions) -> Option<FindCommand> {
    let input = ui.text_input(cx, ids!(find_input));
    if let Some((_, modifiers)) = input.returned(actions) {
        input.set_key_focus(cx);
        return Some(if modifiers.shift { FindCommand::Prev } else { FindCommand::Next });
    }
    if input.escaped(actions) || ui.button(cx, ids!(find_close)).clicked(actions) { return Some(FindCommand::Close); }
    if let Some(text) = input.changed(actions) { return Some(FindCommand::Query(text)); }
    if ui.button(cx, ids!(find_next)).clicked(actions) { return Some(FindCommand::Next); }
    if ui.button(cx, ids!(find_prev)).clicked(actions) { return Some(FindCommand::Prev); }
    None
}

impl crate::App {
    /// Carries out a find command on the active tab and shows the counter.
    pub(crate) fn run_find(&mut self, cx: &mut Cx, command: FindCommand) {
        let label = match command {
            FindCommand::Query(query) => self.with_webview(cx, |cx, wv| wv.find(cx, &query)),
            FindCommand::Next => self.with_webview(cx, |cx, wv| wv.find_step(cx, true)),
            FindCommand::Prev => self.with_webview(cx, |cx, wv| wv.find_step(cx, false)),
            FindCommand::Close => {
                close(cx, &self.ui);
                self.with_webview(cx, |cx, wv| { wv.find_clear(cx); wv.focus(cx); });
                return;
            }
        };
        set_label(cx, &self.ui, &label.unwrap_or_default());
    }

    /// Cmd/Ctrl+F: opens the bar, searching again for what it holds.
    pub(crate) fn open_find(&mut self, cx: &mut Cx) {
        open(cx, &self.ui);
        let query = query(cx, &self.ui);
        if !query.is_empty() { self.run_find(cx, FindCommand::Query(query)); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn find_counts_matches_and_wraps_around() {
        assert_eq!(match_spans("Banana bandana", "ana"), vec![(1, 3), (11, 3)], "case-insensitive, not overlapping");
        assert_eq!(match_spans("ÄPFEL äpfel", "äpfel"), vec![(0, 5), (6, 5)], "beyond ASCII");
        assert!(match_spans("abc", "").is_empty() && match_spans("ab", "abc").is_empty());

        let rect = |i: usize| wt::Rect::new(0.0, i as f32 * 20.0, 10.0, 16.0);
        let mut state = FindState::default();
        assert_eq!(state.label(), "", "no query, no counter");
        state.set_matches(None, "x", Vec::new());
        assert_eq!(state.label(), "0 / 0", "nothing found");
        state.step(true);
        assert_eq!(state.active_rect(), None, "stepping with no matches does nothing");

        state.set_matches(None, "ana", (0..12).map(rect).collect());
        assert_eq!(state.label(), "1 / 12", "a new query starts at the first match");
        state.step(true);
        state.step(true);
        assert_eq!((state.label(), state.active_rect()), ("3 / 12".to_string(), Some(rect(2))));
        state.step(false);
        state.step(false);
        state.step(false);
        assert_eq!(state.label(), "12 / 12", "previous from the first wraps to the last");
        state.step(true);
        assert_eq!(state.label(), "1 / 12", "next from the last wraps to the first");
        for _ in 0..5 { state.step(true); }
        state.set_matches(None, "ana", (0..12).map(rect).collect());
        assert_eq!(state.label(), "6 / 12", "searching again for the same query keeps the place");
        state.set_matches(None, "ana", (0..3).map(rect).collect());
        assert_eq!(state.label(), "1 / 3", "a place past the new end starts over");
        state.set_matches(None, "band", (0..3).map(rect).collect());
        assert_eq!(state.active, 0, "a new query starts over");
    }
}
