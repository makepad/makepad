//! The pure-Rust page engine behind the page area: one `PageSession` per tab,
//! each with its own fetch worker, all shown through one `WebSurface`.
//!
//! Cost on the UI thread: a command or a worker's answer runs only the style,
//! layout and paint it dirtied, for that tab. A scroll builds the display list
//! again and nothing else. A tab switch swaps two resource stores and uploads
//! nothing. Fetching and picture decoding stay on the workers, which signal
//! the UI when they have an answer.

use crate::tabs::{Tab, TabId};
use crate::webview::WebViewAction;
use makepad_web_renderer::{wt, WebFonts, WebResourceStore, WebSurface};
use makepad_web_runtime::{
    NavigationInitiator, OriginStorage, PageSession, PageStats, ResourceOp, RuntimeConfig, RuntimeEvent, SharedCookieJar, WakeFn,
};
use makepad_widgets::*;
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::time::Duration;
use std::rc::Rc;
use std::sync::Arc;

/// The viewport a page is laid out in until the page area has been drawn once.
const FIRST_VIEWPORT: (f32, f32) = (1280.0, 770.0);

#[derive(Clone)]
pub struct ConsoleEntry { pub level: u8, pub text: Rc<str> }

struct NativeTab {
    log: VecDeque<ConsoleEntry>,
    log_revision: u64,
    session: PageSession,
    display_list: Option<Rc<wt::DisplayList>>,
    /// This tab's pictures and fonts. While the tab is shown they live in the surface.
    resources: WebResourceStore,
    cursor: wt::CursorKind,
    hovered_url: Option<String>,
    stats: PageStats,
    /// The size and density the session was last told.
    viewport: Option<(f32, f32, f32)>,
}

impl NativeTab {
    fn append_log(&mut self, level: u8, text: String) {
        if self.log.len() == 500 { self.log.pop_front(); }
        self.log.push_back(ConsoleEntry { level, text: text.into() });
        self.log_revision += 1;
    }
}

pub struct NativeBackend {
    webview_uid: WidgetUid,
    storage: Arc<OriginStorage>,
    /// The profile's cookies, shared by every tab and kept on disk between runs.
    cookies: Arc<SharedCookieJar>,
    next_eval: u64,
    tabs: HashMap<TabId, NativeTab>,
    active: Option<TabId>,
    last_font_generation: u64,
    wake: WakeFn,
    dark: bool,
    viewport: Option<(f32, f32, f32)>,
    /// Something the chrome shows is different since [`Self::take_changed`].
    changed: bool,
}

/// The folder of the browser profile: `.makepad-native-browser` in the home
/// folder. Hidden (automated) runs keep no profile on disk.
fn default_profile_dir() -> Option<PathBuf> {
    if std::env::var_os("MAKEPAD_HIDE_WINDOWS").is_some() {
        return None;
    }
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).filter(|h| !h.is_empty())?;
    Some(PathBuf::from(home).join(".makepad-native-browser"))
}

impl Drop for NativeBackend {
    fn drop(&mut self) {
        let _ = self.cookies.flush_if_dirty();
    }
}

impl NativeBackend {
    pub fn new(webview_uid: WidgetUid, dark: bool) -> Self {
        Self::new_with_profile_dir(webview_uid, dark, default_profile_dir())
    }

    /// A backend whose cookies persist in `profile_dir/cookies.json`; `None`
    /// keeps them in memory only.
    pub fn new_with_profile_dir(webview_uid: WidgetUid, dark: bool, profile_dir: Option<PathBuf>) -> Self {
        let cookies = match profile_dir {
            Some(dir) => SharedCookieJar::load_or_create(dir.join("cookies.json")),
            None => SharedCookieJar::in_memory(),
        };
        NativeBackend {
            webview_uid,
            tabs: HashMap::new(), storage: Arc::default(), next_eval: 0, cookies: Arc::new(cookies),
            active: None,
            last_font_generation: 0,
            wake: Arc::new(|| SignalToUI::set_ui_signal()),
            dark,
            viewport: None,
            changed: false,
        }
    }

    /// Whether the chrome has to read the tabs again.
    pub fn has_changes(&self) -> bool {
        self.changed
    }

    pub fn take_changed(&mut self) -> bool {
        std::mem::take(&mut self.changed)
    }

    /// Loads `url` in the tab, giving it a session if it has none.
    pub fn open(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId, url: &str, initiator: Option<NavigationInitiator>) {
        if !self.tabs.contains_key(&id) {
            let config = RuntimeConfig {
                allow_file_urls: true, shared_storage: Some(self.storage.clone()),
                shared_cookies: Some(self.cookies.clone()),
                wake: Some(self.wake.clone()),
                random_bytes: makepad_platform::makepad_network::os_random,
                ..RuntimeConfig::default()
            };
            let (width, height) = self.viewport.map_or(FIRST_VIEWPORT, |v| (v.0, v.1));
            self.tabs.insert(
                id,
                NativeTab {
                    log: VecDeque::new(), log_revision: 0,
                    session: PageSession::new(wt::Size::new(width, height), config),
                    display_list: None,
                    resources: WebResourceStore::new(),
                    cursor: wt::CursorKind::Default,
                    hovered_url: None,
                    stats: PageStats::default(),
                    viewport: None,
                },
            );
            self.command(cx, surface, id, wt::PageCommand::SetDarkMode(self.dark));
        }
        if let Some(initiator) = initiator {
            self.changed = true;
            self.run_in_tab(cx, surface, id, |session, measurer| session.open_from(url, initiator, measurer));
        } else {
            self.command(cx, surface, id, wt::PageCommand::Navigate { url: url.to_string() });
        }
    }

    pub fn command(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId, command: wt::PageCommand) {
        // A navigation changes what the chrome shows even when it says little.
        self.changed |= !matches!(command, wt::PageCommand::Input(_) | wt::PageCommand::SetDarkMode(_));
        self.run_in_tab(cx, surface, id, |session, measurer| session.handle_command(command, measurer));
    }

    /// Loads `url` over the tab's current page, adding nothing to its history.
    pub fn replace(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId, url: &str) {
        self.changed = true;
        self.run_in_tab(cx, surface, id, |session, measurer| session.replace(url, measurer));
    }

    fn run_in_tab(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId,
        run: impl FnOnce(&mut PageSession, &mut dyn wt::TextMeasurer) -> Vec<RuntimeEvent>) {
        let Some(tab) = self.tabs.get_mut(&id) else { return };
        let shown = self.active == Some(id);
        let mut measurer = if shown { surface.text_measurer(cx) } else { surface.text_measurer_with(cx, &tab.resources) };
        let events = run(&mut tab.session, &mut measurer);
        self.apply(cx, surface, id, events);
    }

    /// What the user did over the page.
    pub fn input(&mut self, cx: &mut Cx, surface: &mut WebSurface, input: wt::WebInputEvent) {
        if let Some(id) = self.active {
            self.command(cx, surface, id, wt::PageCommand::Input(input));
        }
    }

    /// Moves the shown page's viewport to where the surface's scroll bar was
    /// dragged. Like a wheel scroll it builds the display list again and
    /// nothing else.
    pub fn scroll_to(&mut self, cx: &mut Cx, surface: &mut WebSurface, x: f32, y: f32) {
        let Some(id) = self.active else { return };
        let Some(tab) = self.tabs.get_mut(&id) else { return };
        let mut measurer = surface.text_measurer(cx);
        let events = tab.session.scroll_viewport_to(x, y, &mut measurer);
        self.apply(cx, surface, id, events);
    }

    /// Takes the workers' answers, for every tab: those in the background load
    /// too.
    pub fn tick(&mut self, cx: &mut Cx, surface: &mut WebSurface, run_raf: bool) {
        let ids: Vec<TabId> = self.tabs.keys().copied().collect();
        for id in ids {
            let Some(tab) = self.tabs.get_mut(&id) else { continue };
            let shown = self.active == Some(id);
            let mut measurer = if shown { surface.text_measurer(cx) } else { surface.text_measurer_with(cx, &tab.resources) };
            let events = tab.session.tick(run_raf, &mut measurer);
            self.apply(cx, surface, id, events);
        }
    }

    pub fn has_pending_raf(&self) -> bool { self.tabs.values().any(|t| t.session.has_pending_raf()) }
    pub fn next_wakeup(&self) -> Option<Duration> { self.tabs.values().filter_map(|t| t.session.next_wakeup()).min() }

    pub fn console(&self, id: TabId) -> Option<(u64, &VecDeque<ConsoleEntry>)> {
        self.tabs.get(&id).map(|t| (t.log_revision,&t.log))
    }
    pub fn clear_console(&mut self, id: TabId) {
        if let Some(t) = self.tabs.get_mut(&id) { t.log.clear(); t.log_revision += 1; self.changed = true; }
    }
    pub fn eval_js(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId, source: String) {
        let Some(t) = self.tabs.get_mut(&id) else { return };
        t.append_log(4, format!("› {source}"));
        self.next_eval += 1;
        self.command(cx,surface,id,wt::PageCommand::EvalJs {id:self.next_eval,source});
    }

    /// Shows the tab: its pictures, frame and cursor move into the surface.
    pub fn show(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: Option<TabId>) {
        let id = id.filter(|id| self.tabs.contains_key(id));
        if id == self.active {
            return;
        }
        // The one surface paints every tab, and a static page paints once: without this the
        // layer textures of the tab left behind stay until some later paint trims them.
        surface.release_layers(cx);
        if let Some(old) = self.active.take().and_then(|old| self.tabs.get_mut(&old)) {
            std::mem::swap(surface.resources(), &mut old.resources);
        }
        self.active = id;
        self.changed = true;
        let Some(tab) = id.and_then(|id| self.tabs.get_mut(&id)) else {
            surface.clear_display_list(cx);
            surface.set_cursor(wt::CursorKind::Default);
            return;
        };
        std::mem::swap(surface.resources(), &mut tab.resources);
        surface.set_cursor(tab.cursor);
        match &tab.display_list {
            Some(list) => surface.set_display_list(cx, list.clone()),
            None => surface.clear_display_list(cx),
        }
    }

    pub fn close(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId) {
        if self.active == Some(id) {
            self.show(cx, surface, None);
        }
        // The session's worker is left to finish on its own if it is busy.
        if let Some(mut tab) = self.tabs.remove(&id) {
            tab.resources.clear_with_cx(cx);
        }
    }

    /// Tells the shown page the size of the page area, before it is drawn.
    pub fn sync_viewport(&mut self, cx: &mut Cx, surface: &mut WebSurface, size: Vec2d, dpi: f64) {
        let viewport = (size.x as f32, size.y as f32, dpi as f32);
        self.viewport = Some(viewport);
        let Some(id) = self.active else { return };
        let Some(tab) = self.tabs.get_mut(&id) else { return };
        if tab.viewport == Some(viewport) {
            return;
        }
        tab.viewport = Some(viewport);
        let (width, height, dpi) = viewport;
        self.command(cx, surface, id, wt::PageCommand::Input(wt::WebInputEvent::Resize { width, height, dpi }));
    }

    /// True when the fonts text is measured with changed since the last call;
    /// every page then lays out again at its next poll.
    pub fn check_fonts(&mut self, cx: &mut Cx) -> bool {
        let generation = WebFonts::generation(cx);
        if generation == self.last_font_generation {
            return false;
        }
        self.last_font_generation = generation;
        for tab in self.tabs.values_mut() {
            tab.session.invalidate_fonts();
        }
        true
    }

    pub fn set_dark(&mut self, cx: &mut Cx, surface: &mut WebSurface, dark: bool) {
        self.dark = dark;
        let ids: Vec<TabId> = self.tabs.keys().copied().collect();
        for id in ids {
            self.command(cx, surface, id, wt::PageCommand::SetDarkMode(dark));
        }
    }

    /// Copies what the chrome shows from the tab's session into the model.
    pub fn sync_tab(&self, model: &mut Tab) {
        let Some(tab) = self.tabs.get(&model.id) else { return };
        let session = &tab.session;
        model.url = session.url().to_string();
        model.title = session.title().to_string();
        model.loading = session.is_loading();
        model.can_go_back = session.can_go_back();
        model.can_go_forward = session.can_go_forward();
    }

    /// The address under the pointer and the page's numbers.
    pub fn status(&self, id: TabId) -> Option<(Option<String>, PageStats)> {
        self.tabs.get(&id).map(|tab| (tab.hovered_url.clone(), tab.stats))
    }

    fn apply(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId, events: Vec<RuntimeEvent>) {
        self.apply_inner(cx, surface, id, events, 0);
    }

    fn apply_inner(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId, events: Vec<RuntimeEvent>, depth: u8) -> bool {
        let gen_before = WebFonts::generation(cx);
        let mut fonts_changed = false;
        let shown = self.active == Some(id);
        let Some(tab) = self.tabs.get_mut(&id) else { return false };
        for event in events {
            match event {
                RuntimeEvent::Resource(op) => {
                    let redraw = shown && matches!(op, ResourceOp::PutCanvasRgba { .. } | ResourceOp::RemoveCanvas { .. });
                    let store = if shown { surface.resources() } else { &mut tab.resources };
                    let put = match op {
                        ResourceOp::Clear => {
                            let had_fonts = store.has_fonts();
                            store.clear_with_cx(cx);
                            fonts_changed |= had_fonts;
                            Ok(())
                        }
                        ResourceOp::PutImageRgba { handle, width, height, rgba } => {
                            store.put_image_rgba(cx, handle, width, height, &rgba)
                        }
                        ResourceOp::PutSvg { handle, source } => store.put_svg(handle, &source).map(|_| ()),
                        ResourceOp::PutCanvasRgba { handle, width, height, rgba } => {
                            store.put_rgba(cx, handle, width, height, &rgba);
                            Ok(())
                        }
                        ResourceOp::PutFont { handle, family, weight_min, weight_max, italic, unicode_ranges, sfnt_bytes } => {
                            let result = store.put_font(cx, handle.0, &family, weight_min, weight_max, italic, unicode_ranges, &sfnt_bytes);
                            fonts_changed |= result.is_ok();
                            result
                        }
                        ResourceOp::RemoveFont { handle } => {
                            fonts_changed |= store.remove_font(cx, handle.0);
                            Ok(())
                        }
                        ResourceOp::SetFontOrder { handles } => {
                            let order: Vec<_> = handles.into_iter().map(|h| h.0).collect();
                            fonts_changed |= store.set_font_order(&order);
                            Ok(())
                        }
                        ResourceOp::RemoveCanvas { handle } => { store.remove_canvas(handle); Ok(()) }
                    };
                    if redraw { surface.redraw(cx); }
                    if let Err(err) = put {
                        log!("browser: a page resource could not be used: {err}");
                    }
                }
                RuntimeEvent::Page(wt::PageEvent::Frame(list)) => {
                    let list = Rc::new(list);
                    tab.display_list = Some(list.clone());
                    if shown {
                        surface.set_display_list(cx, list);
                    }
                }
                RuntimeEvent::Page(wt::PageEvent::CursorChanged(cursor)) => {
                    tab.cursor = cursor;
                    if shown {
                        surface.apply_event(cx, &wt::PageEvent::CursorChanged(cursor));
                    }
                }
                RuntimeEvent::Page(wt::PageEvent::Console { level, message }) => {
                    tab.append_log(level,message); self.changed = true;
                }
                RuntimeEvent::Page(wt::PageEvent::EvalResult { ok, value, .. }) => {
                    tab.append_log(if ok { 5 } else { 3 },value); self.changed = true;
                }
                RuntimeEvent::OpenUrl { url, new_tab, initiator } => {
                    cx.widget_action(self.webview_uid, WebViewAction::OpenUrl { source: id, url, new_tab, initiator });
                }
                RuntimeEvent::Page(_) | RuntimeEvent::NavigationStateChanged { .. } => self.changed = true,
                RuntimeEvent::HoverUrlChanged(url) => {
                    tab.hovered_url = url;
                    self.changed = true;
                }
                RuntimeEvent::StatsUpdated(stats) => {
                    tab.stats = stats;
                    self.changed = true;
                }
            }
        }
        let stats = tab.session.stats();
        if stats != tab.stats { tab.stats = stats; self.changed = true; }
        if fonts_changed && depth == 0 {
            tab.session.invalidate_fonts();
            let mut measurer = if shown { surface.text_measurer(cx) } else { surface.text_measurer_with(cx, &tab.resources) };
            let reflow_events = tab.session.poll(&mut measurer);
            let nested_changed = self.apply_inner(cx, surface, id, reflow_events, 1);
            if shown { surface.redraw(cx); }
            if !nested_changed && gen_before == self.last_font_generation {
                self.last_font_generation = WebFonts::generation(cx);
            }
        }
        fonts_changed
    }
}
