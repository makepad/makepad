//! The page area. One widget shows every tab's page; the active tab's page
//! is what gets drawn and gets the input, background tabs are told they are
//! hidden so they stop painting.
//!
//! Two engines can be behind it. With CEF the pages live in the browser host
//! (libs/browser_view): Chromium runs in that process, never in this one. Each
//! tab is one page of it, a hosted window whose frames arrive as a shared GPU
//! texture the quad samples directly; input goes to it the hosted-app way. The
//! native engine ([`NativeBackend`]) runs the pages in this process and shows
//! them through a `WebSurface`.

use crate::native_backend::NativeBackend;
use crate::tabs::{TabId, TabModel, TabSummary};
use makepad_browser_view::{BrowserViews, ViewOp};
use makepad_web_renderer::{wt, WebSurface, WebSurfaceAction};
use makepad_web_runtime::{NavigationInitiator, PageStats};
use makepad_widgets::image::DrawImage;
use makepad_widgets::*;

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*

    mod.widgets.WebViewBase = #(WebView::register_widget(vm))

    mod.widgets.WebView = set_type_default() do mod.widgets.WebViewBase{
        width: Fill
        height: Fill
        native_surface: WebSurface{
            draw_bg +: {
                color: mod.theme.color_bg_container
            }
        }
        draw_empty +: {
            color: uniform(mod.theme.color_bg_container)
            pixel: fn() {
                return self.color
            }
        }
        draw_status +: {
            color: mod.theme.color_text_disabled
            text_style: theme.font_regular{
                font_size: 11
            }
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub enum WebViewAction {
    #[default]
    None,
    /// Titles / URLs / loading state / favicons / the tab list changed.
    TabsChanged,
    /// The page script asked to open a browsing context or navigate its own.
    OpenUrl { source: TabId, url: String, new_tab: bool, initiator: NavigationInitiator },
}

/// Which engine shows the pages.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum EngineMode {
    /// CEF where there is a browser host, else the native engine.
    #[default]
    Auto,
    Native,
    Cef,
}

/// What the chrome shows for the active tab.
#[derive(Clone, Debug, Default)]
pub struct ActiveInfo {
    pub id: Option<TabId>,
    pub url: String,
    pub title: String,
    pub loading: bool,
    pub can_go_back: bool,
    pub can_go_forward: bool,
    /// The address under the pointer (native engine).
    pub hovered_url: Option<String>,
    pub engine_label: &'static str,
    /// The page's numbers (native engine).
    pub stats: Option<PageStats>,
}

/// The profile the pages keep cookies and logins in: the one this app's
/// own Chromium kept before the pages moved to the browser host.
const PROFILE: &str = "makepad-app-browser";

#[derive(Script, ScriptHook, Widget)]
pub struct WebView {
    #[uid]
    uid: WidgetUid,
    #[source]
    source: ScriptObjectRef,
    #[walk]
    walk: Walk,
    #[redraw]
    #[live]
    draw_bg: DrawImage,
    #[live]
    draw_empty: DrawQuad,
    #[live]
    draw_status: DrawText,
    #[live]
    native_surface: WebSurface,
    /// The native engine, once it is the one in use.
    #[rust]
    native: Option<NativeBackend>,
    #[rust]
    native_frame: NextFrame,
    #[rust]
    native_timer: Timer,
    #[rust]
    mode: EngineMode,
    #[rust]
    tabs: TabModel,
    #[rust]
    views: Option<BrowserViews>,
    #[rust]
    first_frame_logged: bool,
    #[rust]
    page_appearance: Option<(bool, u32)>,
}

impl WebView {
    fn sync_page_appearance(&mut self, cx: &mut Cx) {
        let palette = crate::palette();
        let wanted = (palette.is_dark(), palette.page_background_argb());
        if self.page_appearance == Some(wanted) {
            return;
        }
        let theme_changed = self.page_appearance.is_some();
        self.page_appearance = Some(wanted);
        // A tab with no frame yet shows the theme's ground, not white.
        if let Some(ground) = crate::theme::parse_hex(&palette.darker_background) {
            self.native_surface.set_fallback_bg(cx, ground);
        }
        if let Some(native) = &mut self.native {
            native.set_dark(cx, &mut self.native_surface, wanted.0);
            // The built-in pages carry the theme's colours in their address.
            if theme_changed {
                for tab in &mut self.tabs.tabs {
                    let url = if crate::theme::is_new_tab_url(&tab.url) {
                        palette.new_tab_url()
                    } else if crate::theme::is_native_welcome_url(&tab.url) {
                        crate::theme::native_welcome_url(&palette)
                    } else {
                        continue;
                    };
                    native.replace(cx, &mut self.native_surface, tab.id, &url);
                    tab.url = url;
                }
                self.notify(cx);
            }
            return;
        }
        let Some(views) = &mut self.views else { return };
        for tab in &mut self.tabs.tabs {
            let Some(view) = tab.view else { continue };
            views.send(view, ViewOp::Appearance { dark: wanted.0, background: wanted.1 });
            if crate::theme::is_new_tab_url(&tab.url) {
                let url = palette.new_tab_url();
                views.send(view, ViewOp::Navigate { url: url.clone() });
                tab.url = url;
            }
        }
        log!("browser: page color scheme {}", if wanted.0 { "dark" } else { "light" });
        self.redraw(cx);
    }

    // ------------------------------------------------------------------
    // Tab operations (called by the app from chrome actions / shortcuts)
    // ------------------------------------------------------------------

    /// Which engine shows the pages from now on. The native engine, once
    /// started, takes over every tab.
    pub fn set_engine_mode(&mut self, cx: &mut Cx, mode: EngineMode) {
        self.mode = mode;
        if mode == EngineMode::Native {
            self.start_native(cx);
        }
    }

    fn start_native(&mut self, cx: &mut Cx) {
        if self.native.is_some() {
            return;
        }
        if let Some(mut views) = self.views.take() {
            views.shutdown(cx);
        }
        let mut native = NativeBackend::new(self.uid, crate::palette().is_dark());
        for tab in &mut self.tabs.tabs {
            tab.view = None;
            tab.init_error = None;
            native.open(cx, &mut self.native_surface, tab.id, &tab.initial_url, None);
        }
        self.native = Some(native);
        log!("browser: pages are shown by the native engine");
        self.apply_active_visibility(cx);
        self.schedule_native_wakeup(cx);
        self.notify(cx);
    }

    pub fn new_tab(&mut self, cx: &mut Cx, url: &str, activate: bool) -> TabId {
        self.new_tab_from(cx, url, activate, None)
    }

    fn new_tab_from(&mut self, cx: &mut Cx, url: &str, activate: bool, initiator: Option<NavigationInitiator>) -> TabId {
        let id = self.tabs.insert(url, activate);
        if let Some(native) = &mut self.native {
            native.open(cx, &mut self.native_surface, id, url, initiator);
        }
        self.apply_active_visibility(cx);
        if activate {
            self.focus(cx);
        }
        self.schedule_native_wakeup(cx);
        self.notify(cx);
        id
    }

    pub fn close_tab(&mut self, cx: &mut Cx, id: TabId) {
        if let Some((tab, _was_active)) = self.tabs.remove(id) {
            if let Some(native) = &mut self.native {
                native.close(cx, &mut self.native_surface, id);
            }
            if let (Some(view), Some(views)) = (tab.view, &mut self.views) {
                views.close(view);
                views.service(cx);
            }
        }
        self.apply_active_visibility(cx);
        self.schedule_native_wakeup(cx);
        self.notify(cx);
    }

    pub fn activate(&mut self, cx: &mut Cx, id: TabId) {
        if self.tabs.activate(id) {
            self.apply_active_visibility(cx);
            self.focus(cx);
            self.notify(cx);
        }
    }

    pub fn activate_offset(&mut self, cx: &mut Cx, delta: isize) {
        self.tabs.activate_offset(delta);
        self.apply_active_visibility(cx);
        self.focus(cx);
        self.notify(cx);
    }

    pub fn activate_index(&mut self, cx: &mut Cx, index: usize) {
        self.tabs.activate_index(index);
        self.apply_active_visibility(cx);
        self.focus(cx);
        self.notify(cx);
    }

    pub fn active_id(&self) -> Option<TabId> {
        self.tabs.active_id()
    }

    pub fn tab_count(&self) -> usize {
        self.tabs.len()
    }

    pub fn summaries(&self) -> Vec<TabSummary> {
        self.tabs.summaries()
    }

    /// Title, URL and active marker for the browser's AI `tabs` tool.
    pub fn ai_tabs(&self) -> Vec<(String, String, bool)> {
        self.tabs
            .tabs
            .iter()
            .enumerate()
            .map(|(index, tab)| (tab.display_title(), tab.url.clone(), index == self.tabs.active))
            .collect()
    }

    pub fn active_info(&self) -> ActiveInfo {
        let engine_label = if self.native.is_some() { "Native" } else { "CEF" };
        let Some(tab) = self.tabs.active() else {
            return ActiveInfo { engine_label, ..ActiveInfo::default() };
        };
        let status = self.native.as_ref().and_then(|native| native.status(tab.id));
        let (hovered_url, stats) = status.map_or((None, None), |(url, stats)| (url, Some(stats)));
        ActiveInfo {
            hovered_url,
            engine_label,
            stats,
            id: Some(tab.id),
            url: tab.url.clone(),
            title: tab.display_title(),
            loading: tab.loading,
            can_go_back: tab.can_go_back,
            can_go_forward: tab.can_go_forward,
        }
    }

    pub fn eval_js(&mut self,cx: &mut Cx,source: String) {
        if let (Some(native),Some(id)) = (&mut self.native,self.tabs.active_id()) {
            native.eval_js(cx,&mut self.native_surface,id,source);
            self.after_native(cx);
        }
    }
    pub fn console(&self) -> Option<(TabId,u64,&std::collections::VecDeque<crate::native_backend::ConsoleEntry>)> {
        let id=self.tabs.active_id()?;
        let (revision,rows)=self.native.as_ref()?.console(id)?;
        Some((id,revision,rows))
    }
    pub fn clear_console(&mut self,cx: &mut Cx) {
        if let (Some(native),Some(id))=(&mut self.native,self.tabs.active_id()) {
            native.clear_console(id);self.after_native(cx);
        }
    }

    pub fn navigate(&mut self, cx: &mut Cx, url: &str) {
        if let Some(tab) = self.tabs.active_mut() {
            tab.url = url.to_string();
            tab.title.clear();
            tab.favicon = None;
            tab.loading = true;
            if let Some(native) = &mut self.native {
                native.open(cx, &mut self.native_surface, tab.id, url, None);
            } else {
                match (tab.view, &mut self.views) {
                    (Some(view), Some(views)) => views.send(view, ViewOp::Navigate { url: url.to_string() }),
                    _ => tab.initial_url = url.to_string(),
                }
            }
        }
        self.focus(cx);
        self.schedule_native_wakeup(cx);
        self.notify(cx);
    }

    pub fn open_from_page(&mut self, cx: &mut Cx, source: TabId, url: &str, new_tab: bool, initiator: NavigationInitiator) {
        let Some(index) = self.tabs.index_of(source) else { return };
        if new_tab {
            self.new_tab_from(cx, url, self.tabs.active == index, Some(initiator));
        } else if let Some(native) = &mut self.native {
            native.open(cx, &mut self.native_surface, source, url, Some(initiator));
            self.after_native(cx);
        }
    }

    fn send_active(&mut self, op: ViewOp) {
        let Some(view) = self.tabs.active().and_then(|tab| tab.view) else { return };
        if let Some(views) = &mut self.views {
            views.send(view, op);
        }
    }

    /// A history or loading command, to whichever engine runs the active tab.
    fn page_command(&mut self, cx: &mut Cx, command: wt::PageCommand, op: ViewOp) {
        match &mut self.native {
            Some(native) => {
                if let Some(id) = self.tabs.active_id() {
                    native.command(cx, &mut self.native_surface, id, command);
                }
            }
            None => self.send_active(op),
        }
        self.focus(cx);
        self.after_native(cx);
    }

    pub fn go_back(&mut self, cx: &mut Cx) {
        self.page_command(cx, wt::PageCommand::Back, ViewOp::Back);
    }

    pub fn go_forward(&mut self, cx: &mut Cx) {
        self.page_command(cx, wt::PageCommand::Forward, ViewOp::Forward);
    }

    pub fn reload(&mut self, cx: &mut Cx) {
        self.page_command(cx, wt::PageCommand::Reload, ViewOp::Reload);
    }

    pub fn stop(&mut self, cx: &mut Cx) {
        self.page_command(cx, wt::PageCommand::Stop, ViewOp::Stop);
    }

    pub fn focus(&mut self, cx: &mut Cx) {
        let area = if self.native.is_some() { self.native_surface.area() } else { self.draw_bg.area() };
        if area.is_valid(cx) {
            cx.set_key_focus(area);
        }
        self.send_active(ViewOp::Focus { on: true });
    }

    // ------------------------------------------------------------------

    fn notify(&mut self, cx: &mut Cx) {
        if let Some(native) = &mut self.native {
            native.take_changed();
            for tab in &mut self.tabs.tabs {
                native.sync_tab(tab);
            }
            self.native_surface.redraw(cx);
        }
        cx.widget_action(self.uid, WebViewAction::TabsChanged);
        self.redraw(cx);
    }

    /// Tells the chrome when the native engine has news for it.
    fn schedule_native_wakeup(&mut self, cx: &mut Cx) {
        let Some(native) = &self.native else { return };
        cx.stop_timer(self.native_timer);
        self.native_timer = Timer::default();
        if native.has_pending_raf() {
            if !cx.next_frame_is_pending(self.native_frame) { self.native_frame = cx.new_next_frame(); }
        } else if let Some(delay) = native.next_wakeup() {
            self.native_timer = cx.start_timeout(delay.as_secs_f64().clamp(0.001,3600.0));
        }
    }

    fn after_native(&mut self, cx: &mut Cx) {
        self.schedule_native_wakeup(cx);
        if self.native.as_ref().is_some_and(NativeBackend::has_changes) {
            self.notify(cx);
        }
    }

    /// Background tabs stop painting; the active one is shown.
    fn apply_active_visibility(&mut self, cx: &mut Cx) {
        if let Some(native) = &mut self.native {
            native.show(cx, &mut self.native_surface, self.tabs.active_id());
            return;
        }
        let active = self.tabs.active;
        let Some(views) = &mut self.views else { return };
        for (i, tab) in self.tabs.tabs.iter().enumerate() {
            if let Some(view) = tab.view {
                views.send(view, ViewOp::Hidden { on: i != active });
            }
        }
    }

    fn handle_native_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) {
        let Some(native) = &mut self.native else { return };
        let frame = self.native_frame.is_event(event).is_some();
        let mut touched = frame || matches!(event, Event::Signal) || self.native_timer.is_event(event).is_some();
        if touched {
            native.tick(cx, &mut self.native_surface,frame);
        }
        // The input is taken here, in the same event, so hover, clicks,
        // scrolling and typing show in the next frame.
        if matches!(event, Event::KeyDown(ke) | Event::KeyUp(ke) if crate::is_app_shortcut(ke)) {
            if touched { self.after_native(cx); }
            return;
        }
        let surface = &mut self.native_surface;
        let actions = cx.capture_actions(|cx| surface.handle_event(cx, event, scope));
        for action in actions.filter_widget_actions(self.native_surface.widget_uid()) {
            match action.cast() {
                // The size is told ahead of the draw, by `draw_walk`.
                WebSurfaceAction::Input(wt::WebInputEvent::Resize { .. }) => continue,
                WebSurfaceAction::Input(input) => native.input(cx, &mut self.native_surface, input),
                WebSurfaceAction::ScrollTo { x, y } => native.scroll_to(cx, &mut self.native_surface, x, y),
                _ => continue,
            }
            touched = true;
        }
        if touched { self.after_native(cx); }
    }

    /// The active tab's page exists and is `size` points big.
    fn ensure_active_page(&mut self, cx: &mut Cx, size: Vec2d, dpi: f64) {
        let (dark, background) = (crate::palette().is_dark(), crate::palette().page_background_argb());
        let active = self.tabs.active;
        let fall_back = self.mode == EngineMode::Auto;
        let views = self.views.get_or_insert_with(|| BrowserViews::new(PROFILE));
        let Some(tab) = self.tabs.tabs.get_mut(active) else { return };
        if tab.view.is_none() && tab.init_error.is_none() {
            match views.open(&tab.initial_url, dark, background) {
                Some(view) => tab.view = Some(view),
                None if fall_back => return self.start_native(cx),
                // No browser host: no page, quietly (browser_view said why once).
                None => tab.init_error = Some("no browser engine".to_string()),
            }
        }
        if let Some(view) = tab.view {
            views.set_size(view, size, dpi);
        }
        views.service(cx);
    }

    /// The pages' news: states, popups, errors, frames.
    fn sync_tabs(&mut self, cx: &mut Cx, event: &Event) {
        let Some(views) = &mut self.views else { return };
        if !views.handle_event(cx, event) {
            return;
        }
        let active = self.tabs.active;
        let mut changed = false;
        let mut popups = Vec::new();
        for (i, tab) in self.tabs.tabs.iter_mut().enumerate() {
            let Some(view) = tab.view else { continue };
            popups.extend(views.take_popups(view));
            let Some(state) = views.state(view) else { continue };
            if let Some(error) = &state.error {
                if tab.init_error.is_none() {
                    tab.init_error = Some(error.clone());
                    changed = true;
                }
            }
            if !state.url.is_empty() && (tab.url != state.url || tab.title != state.title || tab.loading != state.loading
                || tab.can_go_back != state.can_go_back || tab.can_go_forward != state.can_go_forward)
            {
                tab.url = state.url.clone();
                tab.title = state.title.clone();
                tab.loading = state.loading;
                tab.can_go_back = state.can_go_back;
                tab.can_go_forward = state.can_go_forward;
                changed = true;
            }
            if i == active && !self.first_frame_logged && views.frame(view).is_some() {
                self.first_frame_logged = true;
                log!("browser: first page frame at {} ms", crate::uptime_ms());
            }
        }
        for url in popups {
            self.tabs.insert(&url, true);
            changed = true;
        }
        if changed {
            self.apply_active_visibility(cx);
            cx.widget_action(self.uid, WebViewAction::TabsChanged);
        }
        self.redraw(cx);
    }
}

impl Widget for WebView {
    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) {
        self.sync_page_appearance(cx);
        if let Event::Shutdown = event {
            if let Some(views) = &mut self.views {
                views.shutdown(cx);
            }
            cx.stop_timer(self.native_timer);
            self.native = None;
            self.tabs.tabs.clear();
            return;
        }
        if self.native.is_some() {
            return self.handle_native_event(cx, event, scope);
        }
        self.sync_tabs(cx, event);

        let Some(view) = self.tabs.active().and_then(|tab| tab.view) else { return };
        let area = self.draw_bg.area();
        let hit = event.hits_with_capture_overload(cx, area, true);
        match &hit {
            Hit::KeyFocus(_) => self.send_active(ViewOp::Focus { on: true }),
            Hit::KeyFocusLost(_) => self.send_active(ViewOp::Focus { on: false }),
            // Browser-level shortcuts (Cmd+T/W/L/R/[ ]) are the app's; they
            // never reach the page.
            Hit::KeyDown(key) | Hit::KeyUp(key) if crate::is_app_shortcut(key) => return,
            Hit::FingerDown(_) => cx.set_key_focus(area),
            _ => {}
        }
        let rect = area.is_valid(cx).then(|| area.rect(cx));
        let Some(views) = &mut self.views else { return };
        views.forward_hit(cx, view, &hit, |abs| rect.map(|rect| abs - rect.pos));
    }

    fn draw_walk(&mut self, cx: &mut Cx2d, scope: &mut Scope, walk: Walk) -> DrawStep {
        let rect = cx.peek_walk_turtle(walk);
        let dpi = cx.current_dpi_factor();
        if self.native.is_none() {
            self.ensure_active_page(cx, rect.size, dpi);
        }
        if let Some(native) = &mut self.native {
            // Laid out for this size before it is drawn.
            native.sync_viewport(cx, &mut self.native_surface, rect.size, dpi);
            let step = self.native_surface.draw_walk(cx, scope, walk);
            // Fonts that arrived with this draw, and news for the chrome, are
            // taken up outside it.
            if (native.check_fonts(cx) || native.has_changes()) && !cx.next_frame_is_pending(self.native_frame) {
                self.native_frame = cx.new_next_frame();
            }
            cx.add_nav_stop(self.native_surface.area(), NavRole::TextInput, Inset::default());
            return step;
        }

        // Themed ground under the page, so a tab that has not painted yet
        // (or a transparent page) never shows black.
        self.draw_empty.draw_abs(cx, rect);
        let shown = self.tabs.active().and_then(|tab| tab.view).and_then(|view| self.views.as_ref()?.frame(view));
        match shown {
            Some(frame) if frame.info.width > 0 && frame.info.height > 0 => {
                // The frame's share of the slot, stretched over the current
                // rect: mid-drag the last good frame at a slightly older
                // size, never a blank margin.
                self.draw_bg.image_scale = vec2(frame.info.width as f32 / frame.alloc[0] as f32, frame.info.height as f32 / frame.alloc[1] as f32);
                self.draw_bg.draw_vars.set_texture(0, &frame.texture);
                self.draw_bg.opacity = 1.0;
            }
            _ => {
                self.draw_bg.image_scale = vec2(1.0, 1.0);
                self.draw_bg.draw_vars.empty_texture(0);
                self.draw_bg.opacity = 0.0;
            }
        }
        self.draw_bg.draw_walk(cx, walk);
        cx.add_nav_stop(self.draw_bg.area(), NavRole::TextInput, Inset::default());
        DrawStep::done()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_open_routes_actions_to_the_originating_tab() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.init_cx_os();
        let mut app = cx.with_vm(|vm| crate::App::from_script_mod(vm, <crate::App as AppMain>::script_mod));
        let (opener, active) = app.with_webview(&mut cx, |cx, view| {
            view.native = Some(NativeBackend::new_with_profile_dir(view.uid, false, None));
            let opener = view.new_tab(cx, "about:blank", true);
            view.native.as_mut().unwrap().command(cx, &mut view.native_surface, opener, wt::PageCommand::LoadHtml {
                base_url: "https://example.org/page".into(), html: "<title>Opener</title>".into(),
            });
            let active = view.new_tab(cx, "about:blank", true);
            (opener, active)
        }).unwrap();
        let actions = cx.capture_actions(|cx| {
            app.with_webview(cx, |cx, view| {
                view.native.as_mut().unwrap().eval_js(cx, &mut view.native_surface, opener,
                    "window.open('data:text/html,popup', '_blank'); window.open('data:text/html,replaced', '_self')".into());
            });
        });
        app.handle_actions(&mut cx, &actions);
        app.with_webview(&mut cx, |_, view| {
            assert_eq!(view.active_id(), Some(active), "a background opener keeps the foreground tab selected");
            assert_eq!(view.active_info().url, "about:blank");
            assert_eq!(view.tab_count(), 3);
            let source = &view.tabs.tabs[view.tabs.index_of(opener).unwrap()];
            assert_eq!(source.url, "data:text/html,replaced");
            assert!(view.tabs.tabs.iter().any(|tab| tab.url == "data:text/html,popup" && tab.id != opener));
        }).unwrap();
    }
}
