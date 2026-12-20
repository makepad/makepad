#![forbid(unsafe_code)]

use crate::{native_chrome_ux::http_host, tabs::TabId, WebView};
use makepad_web_runtime::{DevToolsStorageKind as Storage, SharedCookieJar, SiteQuery};
use makepad_widgets::makepad_platform::thread::Class;
use makepad_widgets::*;
use std::sync::Arc;

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*
    // A rounded attribute badge; the wrapper carries the pill, the label its text.
    let Badge = RoundedView{width: Fit height: 16 padding: Inset{left: 6 right: 6} margin: Inset{right: 4}
        align: Align{y: 0.5} draw_bg +: {color: mod.browser_theme.dt_info_bg border_radius: 4.0}}
    let BadgeText = DtCode{width: Fit draw_text +: {color: mod.browser_theme.dt_accent_text text_style: theme.font_code{font_size: 8}}}
    let RowLine = SolidView{
        draw_bg +: {
            line: uniform(mod.browser_theme.dt_row_line)
            pixel: fn() {
                if self.pos.y * self.rect_size.y >= self.rect_size.y - 1.0 {return Pal.premul(self.line)}
                return Pal.premul(self.color)
            }
        }
    }
    mod.widgets.DtApplication = set_type_default() do #(ApplicationPane::register_widget(vm)){
        width: Fill height: Fill flow: Down
        DtBar{
            DtSegment{
                cookie_tab := DtPillOn{text: "Cookies"}
                local_tab := DtPill{text: "localStorage"} session_tab := DtPill{text: "sessionStorage"}
            }
            View{width: Fill height: 1}
            clear_all := DtDangerButton{text: "Clear all"}
        }
        kv_editor := DtBar{visible: false
            draw_bg +: {color: mod.browser_theme.console_bg}
            storage_key := DtField{empty_text: "Key"} storage_value := DtField{empty_text: "Value"}
            save := DtPillOn{text: "Set" height: 22 margin: Inset{left: 2}}
        }
        storage_info := DtMuted{max_lines: 1 text_overflow: TextOverflow.Ellipsis padding: Inset{left: 10 top: 6 bottom: 4}}
        entries := PortalList{width: Fill height: Fill flow: Down
            // Cookies as calm cards: name and value, scope, then attribute badges.
            Cookie := View{width: Fill height: 78 flow: Down padding: Inset{left: 8 right: 8 top: 3 bottom: 3}
                RoundedView{width: Fill height: Fill flow: Down padding: Inset{left: 10 right: 6 top: 4 bottom: 6}
                    draw_bg +: {
                        color: mod.browser_theme.dt_card_bg border_size: 1.0
                        border_color: mod.browser_theme.dt_hairline border_radius: 3.0
                    }
                    View{width: Fill height: 23 flow: Right align: Align{y: 0.5} spacing: 8
                        name := DtCode{max_lines: 1 text_overflow: TextOverflow.Ellipsis
                            draw_text +: {color: mod.browser_theme.dt_prop text_style: theme.font_code{font_size: 9.5}}}
                        value := DtCode{max_lines: 1 text_overflow: TextOverflow.Ellipsis}
                        delete := DtDangerButton{text: "Delete"}
                    }
                    scope := DtMuted{height: 18 max_lines: 1}
                    View{width: Fill height: 20 flow: Right align: Align{y: 0.5}
                        Badge{same_site := BadgeText{}}
                        http_only_pill := Badge{http_only := BadgeText{text: "HttpOnly"}}
                        secure_pill := Badge{secure := BadgeText{text: "Secure"}}
                        Badge{draw_bg +: {color: mod.browser_theme.dt_badge_bg}
                            expiry := BadgeText{draw_text +: {color: mod.browser_theme.tab_text_inactive}}}
                    }
                }
            }
            Pair := RowLine{width: Fill height: 26 flow: Right align: Align{y: 0.5} padding: Inset{left: 4 right: 6} spacing: 8
                key := DtButton{width: Fill align: Align{x: 0.0 y: 0.5}
                    draw_text +: {
                        color: mod.browser_theme.dt_prop color_hover: mod.browser_theme.dt_prop
                        color_down: mod.browser_theme.dt_prop color_focus: mod.browser_theme.dt_prop
                        text_style: theme.font_code{font_size: 9}
                    }
                }
                value := DtCode{max_lines: 1 text_overflow: TextOverflow.Ellipsis}
                delete := DtDangerButton{text: "Delete"}
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Cookie {
    domain: String,
    host_only: bool,
    path: String,
    name: String,
    value: String,
    expires: Option<i64>,
    secure: bool,
    http_only: bool,
    same_site: String,
}

impl Cookie {
    fn read(jar: &SharedCookieJar, host: &str) -> Vec<Self> {
        let cookies = jar.lock().unwrap_or_else(|e| e.into_inner()).cookies_for_host(host);
        cookies
            .into_iter()
            .map(|c| Self {
                domain: c.domain,
                host_only: c.host_only,
                path: c.path,
                name: c.name,
                value: c.value,
                expires: c.expires,
                secure: c.secure,
                http_only: c.http_only,
                same_site: format!("SameSite={:?}", c.same_site),
            })
            .collect()
    }
}

// Civil date from the UTC day number, with March as month zero (Gregorian 400-year eras).
fn expiry(t: Option<i64>) -> String {
    let Some(t) = t else { return "Session".into() };
    let day = t.div_euclid(86400) + 719468;
    let era = day.div_euclid(146097);
    let d = day.rem_euclid(146097);
    let y = (d - d / 1460 + d / 36524 - d / 146096) / 365;
    let doy = d - (365 * y + y / 4 - y / 100);
    let mp = (5 * doy + 2) / 153;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + era * 400 + i64::from(month <= 2);
    let date = doy - (153 * mp + 2) / 5 + 1;
    let seconds = t.rem_euclid(86400);
    format!("{year:04}-{month:02}-{date:02} {:02}:{:02}:{:02} UTC", seconds / 3600, seconds / 60 % 60, seconds % 60)
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum StorageEdit {
    Set(String, String),
    Remove(String),
    Clear,
}

impl StorageEdit {
    fn save(previous: Option<&str>, key: String, value: String) -> impl Iterator<Item = Self> {
        // Only remove the old key after the new value has been accepted.
        let remove = previous.filter(|p| *p != key).map(|p| Self::Remove(p.into()));
        std::iter::once(Self::Set(key, value)).chain(remove)
    }
    fn query(self, kind: Storage) -> SiteQuery {
        match self {
            Self::Set(key, value) => SiteQuery::SetStorageEntry { kind, key, value },
            Self::Remove(key) => SiteQuery::RemoveStorageEntry { kind, key },
            Self::Clear => SiteQuery::ClearStorage { kind },
        }
    }
}

enum CookieOp {
    Read,
    Clear,
    Delete(Cookie),
}

#[derive(Debug)]
struct CookieUpdate {
    request: u64,
    context: (TabId, u64, u64),
    rows: Arc<Vec<Cookie>>,
    error: Option<String>,
}

#[derive(Script, ScriptHook, Widget)]
pub struct ApplicationPane {
    #[source]
    source: ScriptObjectRef,
    #[deref]
    view: View,
    #[rust]
    context: Option<(TabId, u64, u64)>,
    #[rust]
    origin: String,
    #[rust]
    kind: Option<Storage>,
    #[rust]
    edited: Option<String>,
    #[rust]
    cookies: Arc<Vec<Cookie>>,
    #[rust]
    cookie_request: u64,
    #[rust]
    cookie_busy: bool,
    #[rust]
    pairs: Vec<(String, String)>,
    /// The page is asked for the pairs.
    #[rust]
    reading: bool,
}

impl ApplicationPane {
    fn request_cookies(&mut self, cx: &mut Cx, w: &WebView, op: CookieOp) {
        let Some(context) = self.context else { return };
        let Some(host) = http_host(&self.origin).map(str::to_owned) else { return };
        if self.cookie_busy && matches!(op, CookieOp::Read) {
            return;
        }
        let Some(native) = &w.native else { return };
        let jar = native.cookies.clone();
        self.cookie_request += 1;
        let request = self.cookie_request;
        let result = cx.task_pool().submit(Class::Visible, move || {
            let removed = match op {
                CookieOp::Read => false,
                CookieOp::Clear => jar.lock().unwrap_or_else(|e| e.into_inner()).clear_for_host(&host) > 0,
                CookieOp::Delete(c) => jar.lock().unwrap_or_else(|e| e.into_inner()).delete_cookie(
                    &c.domain,
                    c.host_only,
                    &c.path,
                    &c.name,
                ),
            };
            let error = if removed { jar.flush_if_dirty().err().map(|e| e.to_string()) } else { None };
            let rows = Arc::new(Cookie::read(&jar, &host));
            Cx::post_action(CookieUpdate { request, context, rows, error });
        });
        match result {
            Ok(h) => {
                h.detach();
                self.cookie_busy = true;
            }
            Err(e) => {
                self.cookie_busy = false;
                self.view.label(cx, ids!(storage_info)).set_text(cx, &e.to_string());
            }
        }
    }

    pub fn activate(&mut self) {
        self.cookie_busy = false;
        self.context = None;
    }
    fn reset_editor(&mut self, cx: &mut Cx) {
        self.edited = None;
        self.view.text_input(cx, ids!(storage_key)).set_text(cx, "");
        self.view.text_input(cx, ids!(storage_value)).set_text(cx, "");
    }
    /// Reads the page's storage again when it shows another document or on `force`, and takes up
    /// what came of the last edit or question.
    pub fn refresh(&mut self, cx: &mut Cx, w: &mut WebView, force: bool) -> Option<()> {
        let (id, document) = w.shown_document()?;
        let key = (id, w.active_placement_id()?, document);
        let switched = self.context != Some(key);
        if switched {
            self.reset_editor(cx);
            self.view.portal_list(cx, ids!(entries)).set_first_id_and_scroll(0, 0.);
            self.context = Some(key);
            self.cookie_busy = false;
            self.cookies = Arc::default();
            self.pairs.clear();
        }
        self.origin = w.native.as_ref()?.tab_origin(id).unwrap_or_default();
        let Some(kind) = self.kind else {
            if switched || force {
                self.request_cookies(cx, w, CookieOp::Read);
                self.show_count(cx, self.cookies.len());
            }
            return Some(());
        };
        if switched || force {
            w.devtools_renew();
            self.reading = true;
        }
        match w.take_storage_edit() {
            Some(Ok(())) => self.reset_editor(cx),
            Some(Err(err)) => {
                self.view.label(cx, ids!(storage_info)).set_text(cx, &err);
                self.reading = false;
            }
            None => {}
        }
        if !self.reading { return None; }
        let pairs = w.devtools_storage_entries(cx, kind)?;
        self.reading = false;
        if self.pairs != pairs {
            self.pairs = pairs;
            self.redraw(cx);
        }
        self.show_count(cx, self.pairs.len());
        Some(())
    }
    fn show_count(&self, cx: &mut Cx, count: usize) {
        let scope = if self.origin.is_empty() { "Opaque origin" } else { &self.origin };
        let info = format!("{scope} · {count} {}", if self.kind.is_some() { "keys" } else { "cookies" });
        self.view.label(cx, ids!(storage_info)).set_text(cx, &info);
    }
    pub fn actions(&mut self, cx: &mut Cx, a: &Actions, w: &mut WebView) {
        let (Some((id, document)), Some(wire)) = (w.shown_document(), w.active_placement_id()) else { return };
        if self.context != Some((id, wire, document)) {
            self.refresh(cx, w, true);
            return;
        }
        for update in a.iter().filter_map(|a| a.downcast_ref::<CookieUpdate>()) {
            if self.context == Some(update.context) && self.cookie_request == update.request {
                self.cookie_busy = false;
                if self.kind.is_none() {
                    if self.cookies != update.rows {
                        self.cookies = update.rows.clone();
                        self.redraw(cx);
                    }
                    self.show_count(cx, self.cookies.len());
                    if let Some(err) = &update.error {
                        self.view.label(cx, ids!(storage_info)).set_text(cx, err);
                    }
                }
            }
        }
        let tabs = [
            (ids!(cookie_tab), None),
            (ids!(local_tab), Some(Storage::Local)),
            (ids!(session_tab), Some(Storage::Session)),
        ];
        for (path, kind) in tabs {
            if self.view.button(cx, path).clicked(a) {
                self.kind = kind;
                self.cookie_busy = false;
                self.pairs.clear();
                for (p, k) in tabs {
                    crate::devtools::mark_button(cx, self.view.button(cx, p), k == kind);
                }
                self.view.widget(cx, ids!(kv_editor)).set_visible(cx, kind.is_some());
                self.reset_editor(cx);
                self.view.portal_list(cx, ids!(entries)).set_first_id_and_scroll(0, 0.);
                self.refresh(cx, w, true);
                self.redraw(cx);
                return;
            }
        }
        let clear = self.view.button(cx, ids!(clear_all)).clicked(a);
        let mut delete = None;
        for (i, item) in self.view.portal_list(cx, ids!(entries)).items_with_actions(a) {
            if item.button(cx, ids!(delete)).clicked(a) {
                delete = Some(i);
            }
            if self.kind.is_some() && item.button(cx, ids!(key)).clicked(a) {
                if let Some((k, v)) = self.pairs.get(i) {
                    self.edited = Some(k.clone());
                    self.view.text_input(cx, ids!(storage_key)).set_text(cx, k);
                    self.view.text_input(cx, ids!(storage_value)).set_text(cx, v);
                }
            }
        }
        if let Some(kind) = self.kind {
            let value = self.view.text_input(cx, ids!(storage_value));
            let edits = if clear {
                vec![StorageEdit::Clear]
            } else if let Some((k, _)) = delete.and_then(|i| self.pairs.get(i)) {
                vec![StorageEdit::Remove(k.clone())]
            } else if self.view.button(cx, ids!(save)).clicked(a) || value.returned(a).is_some() {
                StorageEdit::save(
                    self.edited.as_deref(),
                    self.view.text_input(cx, ids!(storage_key)).text(),
                    value.text(),
                )
                .collect()
            } else {
                return;
            };
            self.reading = true;
            w.devtools_edit_storage(cx, edits.into_iter().map(|edit| edit.query(kind)).collect());
            self.refresh(cx, w, false);
        } else {
            let op = if clear {
                CookieOp::Clear
            } else if let Some(c) = delete.and_then(|i| self.cookies.get(i)) {
                CookieOp::Delete(c.clone())
            } else {
                return;
            };
            self.request_cookies(cx, w, op);
        }
    }
}

impl Widget for ApplicationPane {
    fn handle_event(&mut self, cx: &mut Cx, e: &Event, s: &mut Scope) {
        self.view.handle_event(cx, e, s);
    }
    fn draw_walk(&mut self, cx: &mut Cx2d, s: &mut Scope, w: Walk) -> DrawStep {
        while let Some(step) = self.view.draw_walk(cx, s, w).step() {
            if let Some(mut list) = step.as_portal_list().borrow_mut() {
                let kv = self.kind.is_some();
                list.set_item_range(cx, 0, if kv { self.pairs.len() } else { self.cookies.len() });
                while let Some(i) = list.next_visible_item(cx) {
                    if kv {
                        let Some((k, v)) = self.pairs.get(i) else { continue };
                        let item = list.item(cx, i, id!(Pair));
                        item.button(cx, ids!(key)).set_text(cx, k);
                        item.label(cx, ids!(value)).set_text(cx, v);
                        item.draw_all(cx, s);
                    } else {
                        let Some(c) = self.cookies.get(i) else { continue };
                        let item = list.item(cx, i, id!(Cookie));
                        item.label(cx, ids!(name)).set_text(cx, &c.name);
                        item.label(cx, ids!(value)).set_text(cx, &c.value);
                        item.label(cx, ids!(scope)).set_text(
                            cx,
                            &format!("{}  {}{}", c.domain, c.path, if c.host_only { " · host-only" } else { "" }),
                        );
                        item.label(cx, ids!(same_site)).set_text(cx, &c.same_site);
                        item.widget(cx, ids!(http_only_pill)).set_visible(cx, c.http_only);
                        item.widget(cx, ids!(secure_pill)).set_visible(cx, c.secure);
                        item.label(cx, ids!(expiry)).set_text(cx, &expiry(c.expires));
                        item.draw_all(cx, s);
                    }
                }
            }
        }
        DrawStep::done()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn application_cookie_expiry_and_storage_edit_formatting() {
        assert_eq!(expiry(None), "Session");
        assert_eq!(expiry(Some(-1)), "1969-12-31 23:59:59 UTC");
        assert_eq!(expiry(Some(951782400)), "2000-02-29 00:00:00 UTC");
        let path = std::env::temp_dir().join(format!("browser-cookie-test-{}.json", std::process::id()));
        std::fs::write(&path,r#"{"version":1,"cookies":[{"name":"key","value":"live","domain":"example.test","host_only":true,"path":"/","expires":253402300799,"created_at":1,"last_access":1,"secure":true,"http_only":true,"same_site":"Strict"}]}"#).unwrap();
        let jar = SharedCookieJar::load_or_create(path.clone());
        std::fs::remove_file(path).unwrap();
        let rows = Cookie::read(&jar, "example.test");
        assert_eq!(rows.len(), 1);
        assert!(rows[0].secure && rows[0].http_only);
        assert_eq!(rows[0].same_site, "SameSite=Strict");
        let set = StorageEdit::Set("k".into(), "".into());
        assert_eq!(StorageEdit::save(None, "k".into(), "".into()).collect::<Vec<_>>(), [set.clone()]);
        assert_eq!(StorageEdit::save(Some("k"), "k".into(), "".into()).collect::<Vec<_>>(), [set.clone()]);
        assert_eq!(
            StorageEdit::save(Some("old"), "k".into(), "".into()).collect::<Vec<_>>(),
            [set, StorageEdit::Remove("old".into())]
        );
    }
}
