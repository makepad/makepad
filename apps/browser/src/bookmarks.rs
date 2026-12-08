//! Bookmarks: the omnibox star toggles the page (filled and tinted while bookmarked; Cmd/Ctrl+D
//! too), the ⋮ menu lists the newest ones and opens a page with all of them. They are kept in the
//! profile's `bookmarks.json` (newest first), written whenever they change; hidden (automated)
//! runs keep them in memory only.
#![forbid(unsafe_code)]

use makepad_strict_json::{obj, s, Value};
use makepad_widgets::*;
use std::path::PathBuf;

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*

    mod.widgets.BookmarkListBase = #(BookmarkList::register_widget(vm))

    // The ⋮ menu's bookmark rows: a star and the title, a hand and a hover tint over each.
    mod.widgets.BookmarkList = set_type_default() do mod.widgets.BookmarkListBase{
        width: Fill
        height: Fit
        draw_hover +: {color: mod.browser_theme.menu_hover}
        draw_text +: {
            color: mod.browser_theme.tab_text
            text_style: theme.font_regular{font_size: 9.8}
        }
        draw_star +: {
            svg: crate_resource("self:resources/icons/star_filled.svg")
            color: mod.browser_theme.omnibox_ring
        }
    }
}

/// How many of the newest bookmarks the ⋮ menu lists; "All bookmarks" opens the rest.
pub const MENU_ROWS: usize = 10;
const ROW_H: f64 = 30.0;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bookmark {
    pub url: String,
    pub title: String,
}

impl Bookmark {
    /// What the menu shows: the title, or the address for a page without one.
    pub fn label(&self) -> &str {
        if self.title.trim().is_empty() { &self.url } else { &self.title }
    }
}

/// The profile's bookmarks, newest first.
#[derive(Default)]
pub struct Bookmarks {
    list: Vec<Bookmark>,
    /// Where they are kept; `None` keeps them in memory only.
    path: Option<PathBuf>,
}

impl Bookmarks {
    /// The bookmarks in `path`; a missing or unreadable file is an empty list.
    pub fn load(path: Option<PathBuf>) -> Self {
        let text = path.as_ref().and_then(|p| std::fs::read(p).ok()).unwrap_or_default();
        let mut list = Vec::new();
        if let Ok(json) = makepad_strict_json::parse(&text) {
            for entry in json.get("bookmarks").and_then(|a| a.as_arr()).unwrap_or(&[]) {
                let field = |k| entry.get(k).and_then(|v| v.as_str()).map(str::to_string);
                if let (Some(url), title) = (field("url").filter(|u| !u.is_empty()), field("title").unwrap_or_default()) {
                    list.push(Bookmark { url, title });
                }
            }
        }
        Self { list, path }
    }

    /// The bookmarks of the browser profile (`bookmarks.json` beside its cookies).
    pub fn profile() -> Self {
        Self::load(crate::native_backend::default_profile_dir().map(|dir| dir.join("bookmarks.json")))
    }

    pub fn list(&self) -> &[Bookmark] {
        &self.list
    }

    pub fn contains(&self, url: &str) -> bool {
        !url.is_empty() && self.list.iter().any(|b| b.url == url)
    }

    /// Bookmarks `url` (newest first) or removes it; whether it is bookmarked now.
    pub fn toggle(&mut self, url: &str, title: &str) -> bool {
        if url.is_empty() {
            return false;
        }
        let had = self.contains(url);
        if had {
            self.list.retain(|b| b.url != url);
        } else {
            self.list.insert(0, Bookmark { url: url.to_string(), title: title.to_string() });
        }
        self.save();
        !had
    }

    pub fn to_json(&self) -> String {
        let rows = self.list.iter().map(|b| obj(vec![("url", s(b.url.clone())), ("title", s(b.title.clone()))])).collect();
        let mut out = String::new();
        obj(vec![("bookmarks", Value::Arr(rows))]).write_into(&mut out);
        out
    }

    fn save(&self) {
        let Some(path) = &self.path else { return };
        let _ = path.parent().map(std::fs::create_dir_all);
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, self.to_json()).and_then(|_| std::fs::rename(&tmp, path)).is_err() {
            log!("browser: the bookmarks could not be saved");
        }
    }

    /// Every bookmark on one page, in the theme's colours, as a `data:` URL.
    pub fn page_url(&self, background: &str, foreground: &str) -> String {
        let esc = |t: &str| t.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;");
        let rows: String = self.list.iter().map(|b| format!(
            "<li><a href=\"{}\">{}</a><div>{}</div></li>", esc(&b.url), esc(b.label()), esc(&b.url))).collect();
        let html = format!(
            "<!doctype html><title>Bookmarks</title><body style=\"background:{background};color:{foreground};\
             font:14px -apple-system,Helvetica,sans-serif;padding:32px\"><h2 style=\"font-weight:500\">Bookmarks</h2>\
             <ul style=\"list-style:none;padding:0;line-height:1.5\">{rows}</ul>\
             <style>a{{color:#8ab4f8}}li{{margin-bottom:12px}}li div{{opacity:.6;font-size:12px}}</style></body>");
        format!("data:text/html;charset=utf-8,{}", crate::theme::percent_encode(&html))
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub enum BookmarkListAction {
    #[default]
    None,
    Open(String),
}

#[derive(Script, ScriptHook, Widget)]
pub struct BookmarkList {
    #[uid]
    uid: WidgetUid,
    #[source]
    source: ScriptObjectRef,
    #[walk]
    walk: Walk,
    #[redraw]
    #[rust]
    area: Area,
    #[live]
    draw_hover: DrawColor,
    #[live]
    draw_text: DrawText,
    #[live]
    draw_star: DrawSvg,
    /// (label, address) of each row.
    #[rust]
    rows: Vec<(String, String)>,
    #[rust]
    hover: Option<usize>,
}

impl BookmarkList {
    pub fn set_rows(&mut self, cx: &mut Cx, bookmarks: &[Bookmark]) {
        let rows: Vec<(String, String)> = bookmarks.iter().take(MENU_ROWS).map(|b| (b.label().to_string(), b.url.clone())).collect();
        if rows != self.rows {
            self.rows = rows;
            self.hover = None;
            self.redraw(cx);
        }
    }

    fn row_at(&self, cx: &Cx, abs: Vec2d) -> Option<usize> {
        let rect = self.area.rect(cx);
        if !rect.contains(abs) { return None; }
        let i = ((abs.y - rect.pos.y) / ROW_H).floor();
        (i >= 0.0 && (i as usize) < self.rows.len()).then_some(i as usize)
    }

    fn set_hover(&mut self, cx: &mut Cx, hover: Option<usize>) {
        if hover != self.hover {
            self.hover = hover;
            self.redraw(cx);
        }
    }
}

impl Widget for BookmarkList {
    fn handle_event(&mut self, cx: &mut Cx, event: &Event, _scope: &mut Scope) {
        match event.hits(cx, self.area) {
            Hit::FingerHoverIn(fe) | Hit::FingerHoverOver(fe) => {
                cx.set_cursor(MouseCursor::Hand);
                let row = self.row_at(cx, fe.abs);
                self.set_hover(cx, row);
            }
            Hit::FingerHoverOut(_) => self.set_hover(cx, None),
            Hit::FingerUp(fe) if fe.is_over => {
                if let Some(url) = self.row_at(cx, fe.abs).and_then(|i| self.rows.get(i)).map(|r| r.1.clone()) {
                    cx.widget_action(self.uid, BookmarkListAction::Open(url));
                }
            }
            _ => {}
        }
    }

    fn draw_walk(&mut self, cx: &mut Cx2d, _scope: &mut Scope, walk: Walk) -> DrawStep {
        let rect = cx.walk_turtle(Walk { height: Size::Fixed(self.rows.len() as f64 * ROW_H), ..walk });
        for (i, (label, _)) in self.rows.iter().enumerate() {
            let row = Rect { pos: rect.pos + dvec2(0.0, i as f64 * ROW_H), size: dvec2(rect.size.x, ROW_H) };
            if self.hover == Some(i) {
                self.draw_hover.draw_abs(cx, row);
            }
            self.draw_star.draw_abs(cx, Rect { pos: row.pos + dvec2(16.0, (ROW_H - 13.0) * 0.5), size: dvec2(13.0, 13.0) });
            cx.begin_turtle(
                Walk { abs_pos: Some(row.pos + dvec2(38.0, 0.0)), width: Size::Fixed((row.size.x - 54.0).max(0.0)), height: Size::Fixed(ROW_H), ..Walk::default() },
                Layout { clip_x: true, clip_y: true, align: Align { x: 0.0, y: 0.5 }, ..Layout::default() },
            );
            self.draw_text.draw_walk(cx, Walk::fit(), Align::default(), label);
            cx.end_turtle();
        }
        cx.begin_turtle(Walk::abs_rect(rect), Layout::default());
        cx.end_turtle_with_area(&mut self.area);
        DrawStep::done()
    }
}

impl crate::App {
    /// The star (and Cmd/Ctrl+D): bookmarks the active page or removes it.
    pub(crate) fn toggle_bookmark(&mut self, cx: &mut Cx) {
        let info = self.with_webview(cx, |_, wv| wv.active_info()).unwrap_or_default();
        if info.url.is_empty() || crate::theme::is_new_tab_url(&info.url) { return; }
        self.bookmarks.toggle(&info.url, &info.title);
        self.sync_bookmarks(cx, &info.url);
    }

    /// The star follows whether `url` is bookmarked; the ⋮ menu lists the newest bookmarks.
    pub(crate) fn sync_bookmarks(&mut self, cx: &mut Cx, url: &str) {
        let on = self.bookmarks.contains(url);
        self.ui.widget(cx, ids!(star_btn)).set_visible(cx, !self.window_narrow && !on);
        self.ui.widget(cx, ids!(star_on_btn)).set_visible(cx, !self.window_narrow && on);
        let any = !self.bookmarks.list().is_empty();
        if let Some(mut list) = self.ui.widget(cx, ids!(bookmark_list)).borrow_mut::<BookmarkList>() {
            list.set_rows(cx, self.bookmarks.list());
        }
        for path in [ids!(menu_bookmarks_divider), ids!(menu_bookmarks_all)] {
            self.ui.widget(cx, path).set_visible(cx, any);
        }
        self.ui.widget(cx, ids!(omnibox_frame)).redraw(cx);
    }

    /// The menu's bookmark rows and "All bookmarks", and the star; whether one was pressed.
    pub(crate) fn handle_bookmark_actions(&mut self, cx: &mut Cx, actions: &Actions) -> bool {
        if self.ui.button(cx, ids!(star_btn)).clicked(actions) || self.ui.button(cx, ids!(star_on_btn)).clicked(actions) {
            self.toggle_bookmark(cx);
            return true;
        }
        let open = actions.iter().filter_map(|a| a.as_widget_action()).find_map(|a| match a.cast::<BookmarkListAction>() {
            BookmarkListAction::Open(url) => Some(url),
            BookmarkListAction::None => None,
        });
        let open = open.or_else(|| self.ui.button(cx, ids!(menu_bookmarks_all)).clicked(actions).then(|| {
            let palette = crate::palette();
            self.bookmarks.page_url(&palette.darker_background, &palette.foreground)
        }));
        let Some(url) = open else { return false };
        self.set_menu_open(cx, false);
        self.new_tab(cx, Some(url));
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bookmarks_save_load_roundtrip() {
        let dir = std::env::temp_dir().join(format!("browser-bookmarks-{}", std::process::id()));
        let path = dir.join("bookmarks.json");
        let _ = std::fs::remove_file(&path);
        let mut marks = Bookmarks::load(Some(path.clone()));
        assert!(marks.list().is_empty(), "a new profile has no bookmarks");
        assert!(marks.toggle("https://a.test/", "A \"quoted\" <title>"), "the star bookmarks the page");
        assert!(marks.toggle("https://b.test/x", ""));
        assert!(!marks.toggle("", "nothing"), "an empty address is never bookmarked");
        assert!(marks.contains("https://a.test/") && !marks.contains(""));

        let reloaded = Bookmarks::load(Some(path.clone()));
        assert_eq!(reloaded.list(), marks.list(), "what is saved comes back, newest first");
        assert_eq!(reloaded.list()[0].label(), "https://b.test/x", "a page without a title shows its address");
        assert_eq!(reloaded.list()[1].title, "A \"quoted\" <title>");

        assert!(!marks.toggle("https://a.test/", "A"), "the star again removes it");
        assert_eq!(Bookmarks::load(Some(path.clone())).list().len(), 1, "the removal reaches the disk");

        let page = reloaded.page_url("#202124", "#e8eaed");
        assert!(page.starts_with("data:text/html") && page.contains("%26lt%3Btitle%26gt%3B"), "titles are escaped on the page");
        std::fs::write(&path, b"{not json").unwrap();
        assert!(Bookmarks::load(Some(path.clone())).list().is_empty(), "a broken file is an empty list");
        assert!(Bookmarks::default().toggle("https://m.test/", "m"), "memory-only bookmarks still toggle");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
