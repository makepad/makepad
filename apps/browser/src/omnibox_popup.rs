//! An overlay attached to the live address field. Keyboard focus stays in the field.
#![forbid(unsafe_code)]

use crate::history_store::{now_ms, OmniboxSuggestion, SuggestionKind};
use makepad_widgets::*;

const MAX_ROWS: usize = 8;
const ROW_HEIGHT: f64 = 38.0;

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*

    mod.widgets.OmniboxPopupBase = #(OmniboxPopup::register_widget(vm))
    mod.widgets.OmniboxPopup = set_type_default() do mod.widgets.OmniboxPopupBase{
        width: Fill height: Fit
        draw_card +: {color: mod.browser_theme.menu_bg}
        draw_highlight +: {color: mod.browser_theme.menu_hover}
        draw_title +: {color: mod.browser_theme.tab_text text_style: theme.font_regular{font_size: 10.5}}
        draw_url +: {color: mod.browser_theme.tab_text_inactive text_style: theme.font_regular{font_size: 9}}
        draw_star +: {svg: crate_resource("self:resources/icons/star_filled.svg") color: mod.browser_theme.omnibox_ring}
        draw_search +: {svg: crate_resource("self:resources/icons/search.svg") color: mod.browser_theme.toolbar_icon_muted}
        draw_clock +: {
            color: uniform(mod.browser_theme.toolbar_icon_muted)
            pixel: fn() {
                let sdf = Sdf2d.viewport_px(self.pos * self.rect_size, 0.0)
                sdf.circle(8.0, 8.0, 6.0)
                sdf.stroke(self.color, 1.3)
                sdf.move_to(8.0, 4.0)
                sdf.line_to(8.0, 8.0)
                sdf.line_to(11.0, 10.0)
                sdf.stroke(self.color, 1.3)
                return sdf.result
            }
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub enum OmniboxPopupAction {
    #[default]
    None,
    Select(String),
    /// The pointer came to rest over the row of this address.
    Point(String),
}

#[derive(Script, ScriptHook, Widget)]
pub struct OmniboxPopup {
    #[uid] uid: WidgetUid,
    #[source] source: ScriptObjectRef,
    #[walk] walk: Walk,
    #[redraw] #[rust] area: Area,
    #[live] draw_card: DrawColor,
    #[live] draw_highlight: DrawColor,
    #[live] draw_title: DrawText,
    #[live] draw_url: DrawText,
    #[live] draw_clock: DrawQuad,
    #[live] draw_star: DrawSvg,
    #[live] draw_search: DrawSvg,
    #[rust] anchor: WidgetRef,
    #[rust] rows: Vec<DisplayRow>,
    #[rust] selected: Option<usize>,
    #[rust] hovered: Option<usize>,
    #[rust] first: usize,
}

struct DisplayRow {
    kind: SuggestionKind,
    title: String,
    url: String,
    target: String,
}

impl OmniboxPopup {
    fn set_rows(&mut self, cx: &mut Cx, anchor: WidgetRef, rows: Vec<OmniboxSuggestion>) {
        self.anchor = anchor;
        self.rows = rows.into_iter().map(|row| DisplayRow {
            kind: row.kind,
            title: crate::chrome::security::display(&row.title).text,
            url: crate::chrome::security::display(&row.url).text,
            target: row.url,
        }).collect();
        self.selected = None;
        self.hovered = None;
        self.first = 0;
        self.redraw(cx);
        self.anchor.redraw(cx);
    }

    pub fn hide(&mut self, cx: &mut Cx) {
        if !self.rows.is_empty() {
            self.rows.clear();
            self.selected = None;
            self.hovered = None;
            self.redraw(cx);
            self.anchor.redraw(cx);
        }
    }

    pub fn move_selection(&mut self, cx: &mut Cx, delta: isize) {
        let n = self.rows.len() as isize;
        if n == 0 { return }
        let start = self.selected.map(|i| i as isize).unwrap_or(if delta < 0 { 0 } else { -1 });
        self.selected = Some((start + delta).rem_euclid(n) as usize);
        self.hovered = None;
        self.redraw(cx);
    }

    pub fn selected_url(&self) -> Option<&str> {
        self.rows.get(self.selected?).map(|s| s.target.as_str())
    }

    fn row_at(&self, cx: &Cx, pos: Vec2d) -> Option<usize> {
        let rect = self.area.rect(cx);
        if !rect.contains(pos) { return None }
        let i = self.first + ((pos.y - rect.pos.y) / ROW_HEIGHT) as usize;
        (i < self.rows.len()).then_some(i)
    }
}

impl Widget for OmniboxPopup {
    fn handle_event(&mut self, cx: &mut Cx, event: &Event, _: &mut Scope) {
        if self.rows.is_empty() { return }
        match event.hits(cx, self.area) {
            Hit::FingerDown(fe) => cx.fingers.mark_press_as_keeping_key_focus(fe.digit_id),
            Hit::FingerHoverIn(fe) | Hit::FingerHoverOver(fe) => {
                cx.set_cursor(MouseCursor::Hand);
                let hovered = self.row_at(cx, fe.abs);
                if self.hovered != hovered {
                    self.hovered = hovered;
                    if let Some(i) = hovered { cx.widget_action(self.uid, OmniboxPopupAction::Point(self.rows[i].target.clone())); }
                    self.redraw(cx);
                }
            }
            Hit::FingerHoverOut(_) => { self.hovered = None; self.redraw(cx); }
            Hit::FingerUp(fe) if fe.is_over && fe.was_tap() && self.row_at(cx, fe.abs_start) == self.row_at(cx, fe.abs) => {
                if let Some(i) = self.row_at(cx, fe.abs) {
                    cx.widget_action(self.uid, OmniboxPopupAction::Select(self.rows[i].target.clone()));
                }
            }
            _ => {}
        }
    }

    fn draw_walk(&mut self, cx: &mut Cx2d, _: &mut Scope, _: Walk) -> DrawStep {
        if self.rows.is_empty() || !self.anchor.area().is_valid(cx) { return DrawStep::done() }
        let anchor = self.anchor.area().rect(cx);
        let y = anchor.pos.y + anchor.size.y + 2.0;
        let body = cx.turtle().rect();
        let available = (body.pos.y + body.size.y - y).max(0.0);
        let count = self.rows.len().min((available / ROW_HEIGHT).floor() as usize);
        if count == 0 { return DrawStep::done() }
        if let Some(i) = self.selected {
            self.first = self.first.min(i).max((i + 1).saturating_sub(count));
        }
        self.first = self.first.min(self.rows.len() - count);
        let rect = Rect { pos: dvec2(anchor.pos.x, y), size: dvec2(anchor.size.x, ROW_HEIGHT * count as f64) };
        cx.begin_turtle(Walk::abs_rect(rect), Layout { clip_x: true, clip_y: true, ..Layout::default() });
        self.draw_card.draw_abs(cx, rect);
        for (i, row) in self.rows.iter().enumerate().skip(self.first).take(count) {
            let pos = rect.pos + dvec2(0.0, (i - self.first) as f64 * ROW_HEIGHT);
            if Some(i) == self.hovered.or(self.selected) {
                self.draw_highlight.draw_abs(cx, Rect { pos, size: dvec2(rect.size.x, ROW_HEIGHT) });
            }
            let icon = Rect { pos: pos + dvec2(10.0, (ROW_HEIGHT - 16.0) * 0.5), size: dvec2(16.0, 16.0) };
            match row.kind {
                SuggestionKind::History => self.draw_clock.draw_abs(cx, icon),
                SuggestionKind::Bookmark => self.draw_star.draw_abs(cx, icon),
                SuggestionKind::Search => self.draw_search.draw_abs(cx, icon),
            }
            self.draw_title.draw_abs(cx, pos + dvec2(36.0, 3.0), &row.title);
            self.draw_url.draw_abs(cx, pos + dvec2(36.0, 20.0), &row.url);
        }
        cx.end_turtle_with_area(&mut self.area);
        DrawStep::done()
    }
}

impl crate::App {
    pub(crate) fn update_suggestions(&self, cx: &mut Cx, text: &str) {
        let anchor = self.ui.widget(cx, ids!(omnibox_frame));
        let popup = self.ui.widget(cx, ids!(omnibox_popup));
        let rows = self.history.suggest(text, self.bookmarks.list(), now_ms(), MAX_ROWS);
        let typed = crate::native_backend::preconnect::typed_target(text, &rows);
        if let Some(mut popup) = popup.borrow_mut::<OmniboxPopup>() {
            popup.set_rows(cx, anchor, rows);
        };
        if let Some(url) = typed { self.omnibox_preconnect(cx, &url, crate::native_backend::preconnect::TYPED); }
    }

    pub(crate) fn hide_suggestions(&self, cx: &mut Cx) {
        if let Some(mut popup) = self.ui.widget(cx, ids!(omnibox_popup)).borrow_mut::<OmniboxPopup>() {
            popup.hide(cx);
        }
    }

    pub(crate) fn suggestion_key(&self, cx: &mut Cx, ke: &KeyEvent) -> bool {
        if !self.omnibox_focused || ke.modifiers.any() { return false }
        let delta = match ke.key_code {
            KeyCode::ArrowDown => 1,
            KeyCode::ArrowUp => -1,
            _ => return false,
        };
        let widget = self.ui.widget(cx, ids!(omnibox_popup));
        let Some(mut popup) = widget.borrow_mut::<OmniboxPopup>() else { return false };
        if popup.rows.is_empty() { return false }
        popup.move_selection(cx, delta);
        let selected = popup.selected_url().map(str::to_owned);
        drop(popup);
        if let Some(url) = selected { self.omnibox_preconnect(cx, &url, crate::native_backend::preconnect::POINTED); }
        true
    }

    pub(crate) fn selected_suggestion(&self, cx: &Cx) -> Option<String> {
        self.ui.widget(cx, ids!(omnibox_popup)).borrow::<OmniboxPopup>()?.selected_url().map(str::to_owned)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{history_store, native_backend::NativeBackend, App, EngineMode};
    use makepad_web_renderer::wt::PageCommand;

    #[test]
    fn committed_background_visit_reaches_the_omnibox_and_internal_pages() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.init_cx_os();
        let mut app = cx.with_vm(|vm| App::from_script_mod(vm, <App as AppMain>::script_mod));
        let actions = cx.capture_actions(|cx| {
            app.with_webview(cx, |cx, view| {
                view.native = Some(NativeBackend::new(view.widget_uid(), false, Default::default()));
                view.set_engine_mode(cx, EngineMode::Native, &Default::default());
                let background = view.new_tab(cx, "about:blank", true);
                view.new_tab(cx, "about:blank", true);
                view.native.as_mut().unwrap().command(cx, &mut view.native_surface, background,
                    PageCommand::LoadHtml { base_url: "https://example.test/guide".into(), html: "<title>Field guide</title>".into() });
                view.after_native(cx);
            });
        });
        app.handle_actions(&mut cx, &actions);
        assert_eq!(app.history.entries().len(), 1);
        assert_eq!(app.history.entries()[0].title, "Field guide");
        app.omnibox_focused = true;
        app.update_suggestions(&mut cx, "gui");
        assert!(app.suggestion_key(&mut cx, &KeyEvent { key_code: KeyCode::ArrowDown, ..KeyEvent::default() }));
        assert_eq!(app.selected_suggestion(&cx).as_deref(), Some("https://example.test/guide"));
        app.navigate_from_omnibox(&mut cx, history_store::HISTORY);
        assert_eq!(app.shown_url, history_store::HISTORY);
        assert!(app.selected_suggestion(&cx).is_none());
        assert_eq!(app.with_webview(&mut cx, |_, v| v.active_info().url).as_deref(), Some(history_store::HISTORY));
        app.navigate_from_omnibox(&mut cx, history_store::DOWNLOADS);
        assert_eq!(app.shown_url, history_store::DOWNLOADS);
        assert_eq!(app.history.entries()[0].visit_count, 1, "chrome refreshes and internal pages do not count as visits");
    }
}
