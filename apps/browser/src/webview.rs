#![forbid(unsafe_code)]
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
use crate::scroll_coalesce::WheelCoalescer;
use crate::tabs::{TabId, TabModel, TabSummary};
use makepad_browser_view::{BrowserViews, ViewOp};
use makepad_web_renderer::{wt, WebSurface, WebSurfaceAction};
use makepad_web_runtime::{
    DevToolsBoxModel, DevToolsDomSnapshot, DevToolsStyleEntry, NavigationInitiator, PageStats,
};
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
        tooltip_text +: {color: #fff text_style: theme.font_code{font_size: 9.5}}
        tooltip_bg +: {pixel: fn() {
            let sdf = Sdf2d.viewport(self.pos * self.rect_size)
            sdf.box(0.0, 0.0, self.rect_size.x, self.rect_size.y, 4.0)
            return sdf.fill(#x202124ee)
        }}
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
    /// Only the address under the pointer changed: the hover pill shows it.
    HoverUrlChanged,
    DevToolsChanged,
    DevToolsElementPicked(u32),
    DownloadRequested { url: String, filename: String, mime: String, bytes: std::sync::Arc<Vec<u8>> },
    Visited { url: String, title: String },
    /// The page script asked to open a browsing context or navigate its own.
    OpenUrl { source: TabId, url: String, new_tab: bool, initiator: NavigationInitiator },
    /// A tab's camera / microphone prompt appeared, grew or went away.
    MediaPromptChanged,
    /// A tab's live camera / microphone capture started or stopped.
    CaptureStateChanged,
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
    pub nav_generation: u64,
    pub can_go_back: bool,
    pub can_go_forward: bool,
    /// The address under the pointer (native engine).
    pub hovered_url: Option<std::rc::Rc<str>>,
    pub engine_label: &'static str,
    /// The page's numbers (native engine).
    pub stats: Option<PageStats>,
    /// What the page did with 3D graphics, once it asked for them (native engine).
    pub web3d: Option<crate::gpu_permissions::Tab3d>,
    /// Live capture, the waiting camera / microphone prompt and the tab's sound (native engine).
    pub media: Option<crate::media_perm::TabMedia>,
    /// The page zoom (native engine).
    pub zoom: Option<f32>,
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
    #[rust]
    pub picker: crate::devtools_overlay::Picker,
    #[live]
    pub tooltip_bg: DrawQuad,
    #[live]
    pub tooltip_text: DrawText,
    #[live]
    draw_status: DrawText,
    #[live]
    pub native_surface: WebSurface,
    #[live]
    mark_ink: DrawColor,
    #[live]
    capture_painter: makepad_web_renderer::DisplayListPainter,
    /// The find-in-page highlight (`crate::find_bar`).
    #[live]
    pub find_ink: DrawColor,
    #[rust]
    pub find: crate::find_bar::FindState,
    #[rust]
    pub remote: crate::remote_ai::RemoteState,
    /// The native engine, once it is the one in use.
    #[rust]
    pub native: Option<NativeBackend>,
    #[rust]
    native_frame: NextFrame,
    /// Wheel scrolls held for the next frame.
    #[rust]
    wheel_coalescer: WheelCoalescer,
    #[rust]
    native_timer: Timer,
    #[rust]
    consumed_link_press: Option<MouseButton>,
    #[rust]
    mode: EngineMode,
    #[rust]
    pub tabs: TabModel,
    #[rust]
    views: Option<BrowserViews>,
    #[rust]
    first_frame_logged: bool,
    #[rust]
    page_appearance: Option<(bool, u32)>,
}

impl WebView {
    pub(crate) fn remember_profile_page(&mut self, data: &str, alias: &'static str) {
        self.tabs.profile_pages.remember(data, alias);
    }

    fn sync_page_appearance(&mut self, cx: &mut Cx) {
        let wanted = crate::palette_appearance();
        if self.page_appearance == Some(wanted) {
            return;
        }
        let palette = crate::palette();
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
        native.sync_font_generation(cx);
        // Wheel scrolls come as actions, gathered into one scroll a frame.
        self.native_surface.set_emit_wheel_actions(true);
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
        self.new_tab_from(cx, url, activate, None, None)
    }

    fn new_tab_from(&mut self, cx: &mut Cx, url: &str, activate: bool, opener: Option<TabId>, initiator: Option<NavigationInitiator>) -> TabId {
        self.flush_wheel(cx, true);
        let id = self.tabs.insert(url, activate, opener);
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
        self.flush_wheel(cx, true);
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
        self.flush_wheel(cx, true);
        if self.tabs.activate(id) {
            self.apply_active_visibility(cx);
            self.focus(cx);
            self.notify(cx);
        }
    }

    pub fn activate_offset(&mut self, cx: &mut Cx, delta: isize) {
        self.flush_wheel(cx, true);
        self.tabs.activate_offset(delta);
        self.apply_active_visibility(cx);
        self.focus(cx);
        self.notify(cx);
    }

    pub fn activate_index(&mut self, cx: &mut Cx, index: usize) {
        self.flush_wheel(cx, true);
        self.tabs.activate_index(index);
        self.apply_active_visibility(cx);
        self.focus(cx);
        self.notify(cx);
    }

    pub fn active_id(&self) -> Option<TabId> {
        self.tabs.active_id()
    }

    pub fn active_session(&self) -> Option<&makepad_web_runtime::PageSession> {
        self.native.as_ref()?.session(self.active_id()?)
    }

    pub fn devtools_dom_snapshot(&self, max_nodes: usize) -> Option<DevToolsDomSnapshot> {
        Some(self.active_session()?.devtools_dom_snapshot(max_nodes))
    }

    pub fn devtools_node_styles(&self, node: u32) -> (Vec<DevToolsStyleEntry>, Option<DevToolsBoxModel>) {
        self.active_session().map(|page| page.devtools_node_styles(node)).unwrap_or_default()
    }

    pub fn active_hovered_url(&self) -> Option<&str> {
        self.native.as_ref()?.active_hovered_url()
    }

    pub fn tab_count(&self) -> usize {
        self.tabs.len()
    }

    pub fn summaries(&self) -> Vec<TabSummary> {
        self.tabs.summaries()
    }

    pub fn has_cef_frame(&self) -> bool {
        self.tabs.active().and_then(|tab| tab.view).and_then(|id| self.views.as_ref()?.frame(id))
            .is_some_and(|frame| frame.info.width > 0 && frame.info.height > 0)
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
            url: tab.profile_address.unwrap_or(&tab.url).into(),
            title: tab.display_title(),
            loading: tab.loading,
            nav_generation: tab.nav_generation,
            can_go_back: tab.can_go_back,
            can_go_forward: tab.can_go_forward,
            web3d: self.native.as_ref().and_then(|native| native.web3d_status(tab.id)),
            media: self.native.as_ref().and_then(|native| native.media_status(tab.id)),
            zoom: self.native.as_ref().and_then(|native| native.zoom(tab.id)),
        }
    }

    /// Zooms the active tab in, out or back to 100% (native engine).
    pub fn zoom_step(&mut self, cx: &mut Cx, step: crate::zoom::ZoomStep) {
        let (Some(native), Some(id)) = (&mut self.native, self.tabs.active_id()) else { return };
        let zoom = crate::zoom::step(native.zoom(id).unwrap_or(1.0), step);
        native.set_zoom(cx, &mut self.native_surface, id, zoom);
        self.after_native(cx);
        self.redraw(cx);
    }

    /// The active tab's site permissions (native engine, a page with a real origin).
    pub fn site_perms(&self) -> Option<crate::site_perms_ui::SitePerms> {
        self.native.as_ref()?.site_perms(self.tabs.active_id()?)
    }

    pub fn site_perm_command(&mut self, cx: &mut Cx, command: crate::site_perms_ui::SitePermsCommand) {
        let (Some(native), Some(id)) = (&mut self.native, self.tabs.active_id()) else { return };
        native.site_perm_command(cx, &mut self.native_surface, id, command);
        self.after_native(cx);
        self.notify(cx);
    }

    /// App exit: the browser host's pages close, and the native engine's sessions end with their
    /// captures, peer connections and workers; the camera and microphone close. Idempotent.
    pub fn shutdown_all(&mut self, cx: &mut Cx) {
        if let Some(mut views) = self.views.take() {
            views.shutdown(cx);
        }
        cx.stop_timer(self.native_timer);
        if let Some(mut native) = self.native.take() {
            native.shutdown(cx);
        }
        self.tabs.tabs.clear();
    }

    /// A press on the prompt card, the red pill, the audio chip or their ⋮ entries, for the
    /// active tab (native engine).
    pub fn media_command(&mut self, cx: &mut Cx, command: crate::media_ui::MediaUiCommand) {
        use crate::media_ui::MediaUiCommand as C;
        let (Some(native), Some(id)) = (&mut self.native, self.tabs.active_id()) else { return };
        let surface = &mut self.native_surface;
        match command {
            C::Prompt(choice) => native.respond_media_permission(cx, surface, id, choice),
            C::StopCapture => native.revoke_media_capture(cx, surface, id),
            C::ToggleWebAudio => native.toggle_web_audio(cx, surface, id),
            C::ToggleMute => native.toggle_tab_mute(cx, surface, id),
            C::ResetSite => native.reset_site_media(id),
        }
        self.after_native(cx);
        self.notify(cx);
    }

    /// Mutes or unmutes any tab (its speaker in the strip).
    pub fn toggle_tab_mute(&mut self, cx: &mut Cx, id: TabId) {
        let Some(native) = &mut self.native else { return };
        native.toggle_tab_mute(cx, &mut self.native_surface, id);
        self.after_native(cx);
        self.notify(cx);
    }

    /// Turns 3D graphics on or off for the active tab's site and reloads it (native engine).
    pub fn toggle_web_3d(&mut self, cx: &mut Cx) {
        if let (Some(native), Some(id)) = (&mut self.native, self.tabs.active_id()) {
            native.toggle_web_3d(cx, &mut self.native_surface, id);
        }
    }

    /// The native engine's `chrome://gpu` page; `None` under Chromium, which has its own.
    pub fn gpu_status_url(&self, background: &str, foreground: &str) -> Option<String> {
        self.native.as_ref().map(|native| native.gpu_status_url(background, foreground))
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
        self.flush_wheel(cx, true);
        cx.a11y.retire_parts(self.uid.0);
        if let Some(tab) = self.tabs.tabs.get_mut(self.tabs.active) {
            tab.set_url(url, &self.tabs.profile_pages);
            tab.title.clear();
            tab.favicon = None;
            tab.loading = true;
            tab.nav_generation += 1;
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
            self.new_tab_from(cx, url, self.tabs.active == index, Some(source), Some(initiator));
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
        self.flush_wheel(cx, true);
        let mut cef_changed = false;
        match &mut self.native {
            Some(native) => {
                if let Some(id) = self.tabs.active_id() {
                    native.command(cx, &mut self.native_surface, id, command);
                }
            }
            None => {
                if let Some(tab) = self.tabs.active_mut() {
                    match op {
                        ViewOp::Reload if tab.view.is_some() => {
                            tab.loading = true;
                            tab.nav_generation += 1;
                            cef_changed = true;
                        }
                        ViewOp::Back if tab.can_go_back => {
                            tab.loading = true;
                            tab.nav_generation += 1;
                            cef_changed = true;
                        }
                        ViewOp::Forward if tab.can_go_forward => {
                            tab.loading = true;
                            tab.nav_generation += 1;
                            cef_changed = true;
                        }
                        ViewOp::Stop if tab.loading => {
                            tab.loading = false;
                            cef_changed = true;
                        }
                        _ => {}
                    }
                }
                self.send_active(op);
            }
        }
        self.focus(cx);
        if cef_changed {
            self.notify(cx);
        } else {
            self.after_native(cx);
        }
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
                native.sync_tab(tab, &self.tabs.profile_pages);
            }
        } else {
            self.redraw(cx);
        }
        cx.widget_action(self.uid, WebViewAction::TabsChanged);
    }

    /// Tells the chrome when the native engine has news for it.
    fn schedule_native_wakeup(&mut self, cx: &mut Cx) {
        let Some(native) = &self.native else { return };
        cx.stop_timer(self.native_timer);
        self.native_timer = Timer::default();
        if native.has_pending_raf() || self.wheel_coalescer.has_pending() {
            if !cx.next_frame_is_pending(self.native_frame) { self.native_frame = cx.new_next_frame(); }
        } else if let Some(delay) = native.next_wakeup() {
            self.native_timer = cx.start_timeout(delay.as_secs_f64().clamp(0.001,3600.0));
        }
    }

    pub(crate) fn after_native(&mut self, cx: &mut Cx) {
        self.schedule_native_wakeup(cx);
        if let Some(native)=self.native.as_mut().filter(|n| n.inspector.is_some()) {
            if let Some(id)=self.tabs.active_id(){native.notify_inspector(cx,id);}
        }
        if self.native.as_ref().is_some_and(NativeBackend::has_changes) {
            self.notify(cx);
        } else if self.native.as_mut().is_some_and(NativeBackend::take_hover_change) {
            cx.widget_action(self.uid, WebViewAction::HoverUrlChanged);
        }
    }

    /// Hands the page the wheel scrolls gathered since the last frame, between
    /// the trackpad gesture's start and end. `cancel` ends the gesture too, ahead
    /// of input that must land after the scroll and outside it. Returns whether
    /// the page was told anything.
    fn flush_wheel(&mut self, cx: &mut Cx, cancel: bool) -> bool {
        let Some(native) = &mut self.native else { return false };
        flush_wheel_into(&mut self.wheel_coalescer, native, cx, &mut self.native_surface, cancel)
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
        if self.picker_event(cx, event) { return }
        let area = self.native_surface.area();
        if let Event::MouseDown(mouse) = event {
            self.consumed_link_press = None;
            if mouse.handled.get().is_empty() && area.is_valid(cx) && area.clipped_rect(cx).contains(mouse.abs)
                && matches!(event.hits(cx, area), Hit::FingerDown(_))
            {
                cx.set_key_focus(self.native_surface.area());
                let primary_mod = mouse.button.is_primary() && crate::shortcuts::command_key(&mouse.modifiers);
                // The scroll so far lands first: the link under the pointer is the one after it.
                if self.flush_wheel(cx, true) { self.after_native(cx); }
                if let Some((url, activate)) = crate::native_chrome_ux::modifier_link_open(
                    self.active_hovered_url(), mouse.button.is_middle(), primary_mod, mouse.modifiers.shift,
                ) {
                    self.consumed_link_press = Some(mouse.button);
                    self.new_tab_from(cx, &url, activate, self.active_id(), None);
                    return;
                }
            }
        } else if let Event::MouseUp(mouse) = event {
            if self.consumed_link_press == Some(mouse.button) {
                self.consumed_link_press = None;
                event.hits(cx, area);
                return;
            }
        }
        // A frame's gathered wheel scrolls reach the page ahead of the frame's turn.
        let frame = self.native_frame.is_event(event).is_some();
        let flushed = frame && self.flush_wheel(cx, false);
        let Some(native) = &mut self.native else { return };
        // A page's clipboard read is answered on the session's next turn, taken right away.
        if let Event::Clipboard(answer) = event {
            if native.deliver_clipboard_read(answer) {
                native.tick(cx, &mut self.native_surface, false);
                self.after_native(cx);
                return;
            }
        }
        // Camera and microphone lists, OS permission answers and the capture handles' ops.
        native.media_event(cx, &mut self.native_surface, event);
        let mut touched = flushed || frame || matches!(event, Event::Signal) || self.native_timer.is_event(event).is_some();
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
                // Held for the next frame, which is all it asks for.
                WebSurfaceAction::Wheel { x, y, dx, dy, phase, is_mouse } => {
                    if self.wheel_coalescer.push(x, y, dx, dy, phase, is_mouse) && !cx.next_frame_is_pending(self.native_frame) {
                        self.native_frame = cx.new_next_frame();
                    }
                    continue;
                }
                WebSurfaceAction::Input(input) => {
                    // Earlier scrolls land first; a press or a move ends the gesture.
                    let cancel = matches!(input, wt::WebInputEvent::MouseDown { .. } | wt::WebInputEvent::MouseMove { .. });
                    flush_wheel_into(&mut self.wheel_coalescer, native, cx, &mut self.native_surface, cancel);
                    native.input(cx, &mut self.native_surface, input)
                }
                WebSurfaceAction::ScrollTo { x, y } => {
                    flush_wheel_into(&mut self.wheel_coalescer, native, cx, &mut self.native_surface, false);
                    native.scroll_to(cx, &mut self.native_surface, x, y)
                }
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
            popups.extend(views.take_popups(view).into_iter().map(|url| (tab.id, url)));
            let Some(state) = views.state(view) else { continue };
            if let Some(error) = &state.error {
                if tab.init_error.is_none() {
                    tab.init_error = Some(error.clone());
                    changed = true;
                }
            }
            if !state.loading && state.error.is_none() && crate::history_store::browsable(&state.url)
                && tab.last_cef_visit.as_ref().is_none_or(|(epoch, url)| *epoch != state.navigation_epoch || *url != state.url)
            {
                tab.last_cef_visit = Some((state.navigation_epoch, state.url.clone()));
                crate::history_store::emit_visit(cx, self.uid, &state.url, &state.title);
            }
            if !state.url.is_empty() && (tab.url != state.url || tab.title != state.title || tab.loading != state.loading
                || tab.can_go_back != state.can_go_back || tab.can_go_forward != state.can_go_forward)
            {
                tab.set_url(&state.url, &self.tabs.profile_pages);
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
        for (source, url) in popups {
            self.tabs.insert(&url, self.tabs.active_id() == Some(source), Some(source));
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
    fn semantics(&self, _cx: &Cx, node: &mut a11y_tree::Node) {
        let info = self.active_info();
        node.role = a11y_tree::Role::Document;
        node.name = info.title;
        node.description = info.url;
        node.states.insert(a11y_tree::States::FOCUSABLE);
    }

    fn semantics_parts(&self, cx: &Cx, out: &mut Vec<(u64, Option<u64>, a11y_tree::Node)>) {
        self.publish_parts(cx, None, out);
    }

    fn semantics_lookup(&self, cx: &Cx, lookup: &SemanticLookup, out: &mut Vec<(u64, Option<u64>, a11y_tree::Node)>) {
        self.publish_parts(cx, Some(lookup), out);
    }

    fn handle_action(&mut self, cx: &mut Cx, request: &a11y_tree::ActionRequest, _scope: &mut Scope) -> a11y_tree::ActionResult {
        let Some(key) = cx.a11y.action_part_key(request.node) else {
            return if request.node == a11y_tree::NodeId::widget(self.uid.0) { a11y_tree::ActionResult::Unhandled }
                else { a11y_tree::ActionResult::NoSuchNode };
        };
        self.handle_web_action(cx, key, request)
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) {
        self.sync_page_appearance(cx);
        if let Event::Shutdown = event {
            return self.shutdown_all(cx);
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
            if cx.a11y.on || self.remote.overlay {
                native.prepare_parts(cx, &mut self.native_surface);
            }
            let step = self.native_surface.draw_walk(cx, scope, walk);
            if native.inspector.is_some() {
                if let Some(id) = self.tabs.active_id() { native.record_draw(id, &self.native_surface); }
            }
            self.remote.draw(cx, native, &mut self.native_surface, &mut self.capture_painter, rect, self.tabs.active_id(), &mut self.mark_ink);
            // Fonts that arrived with this draw, and news for the chrome, are
            // taken up outside it.
            if (native.check_fonts(cx) || native.has_changes() || native.has_hover_change()) && !cx.next_frame_is_pending(self.native_frame) {
                self.native_frame = cx.new_next_frame();
            }
            cx.add_nav_stop(self.native_surface.area(), NavRole::TextInput, Inset::default());
            self.draw_find(cx, rect);
            self.draw_devtools_overlay(cx, rect);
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
        self.remote.captures.draw_cef(cx,self.tabs.active_id(),rect.size,&mut self.draw_bg);
        self.draw_bg.draw_walk(cx, walk);
        cx.add_nav_stop(self.draw_bg.area(), NavRole::TextInput, Inset::default());
        DrawStep::done()
    }
}

/// [`WebView::flush_wheel`] on borrowed parts, for callers that hold the engine.
fn flush_wheel_into(coalescer: &mut WheelCoalescer, native: &mut NativeBackend, cx: &mut Cx, surface: &mut WebSurface, cancel: bool) -> bool {
    let flush = if cancel { coalescer.cancel_gesture() } else { coalescer.take_flush() };
    let Some(flush) = flush else { return false };
    if flush.gesture_transition == Some(true) {
        native.set_scroll_gesture_active(cx, surface, true);
    }
    if let Some(w) = flush.wheel {
        native.input(cx, surface, wt::WebInputEvent::Wheel { x: w.x, y: w.y, dx: w.dx, dy: w.dy });
    }
    if flush.gesture_transition == Some(false) {
        native.set_scroll_gesture_active(cx, surface, false);
    }
    true
}

#[cfg(test)]
#[path = "webview_tests.rs"]
mod tests;
