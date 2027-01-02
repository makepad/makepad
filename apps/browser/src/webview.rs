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

use crate::native_backend::{NativeBackend, NativeProfile, NativeTab};
use crate::scroll_coalesce::WheelCoalescer;
use crate::tabs::{TabId, TabModel, TabSummary};
use makepad_browser_view::{BrowserViews, ViewOp};
use makepad_web_renderer::{wt, WebSurface, WebSurfaceAction};
use crate::scroll_coalesce::{wheel_scale, CoalescedFlush, GestureTransition, PendingWheel};
use makepad_web_runtime::site_wire::WheelAct;
use makepad_web_runtime::{NavigationInitiator, PageStats};
use makepad_widgets::image::DrawImage;
use makepad_widgets::*;
#[cfg(test)]
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How far (surface points) a hand turning the wheel may nudge the mouse within a frame before
/// the notch is looked up anew.
const WHEEL_JITTER: f32 = 3.;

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
    /// The active page's counters changed.
    StatusChanged,
    /// Only the address under the pointer changed: the hover pill shows it.
    HoverUrlChanged,
    /// The search in the active page got further (`crate::find_bar`).
    FindChanged,
    DevToolsChanged,
    DevToolsElementPicked(u32),
    Download(std::sync::Arc<makepad_web_runtime::RuntimeEvent>),
    Visited { url: String, title: String },
    /// The page script asked to open a browsing context or navigate its own.
    OpenUrl { source: TabId, url: String, new_tab: bool, initiator: NavigationInitiator },
    /// A tab's camera / microphone prompt appeared, grew or went away.
    MediaPromptChanged,
    /// A tab's live camera / microphone capture started or stopped.
    CaptureStateChanged,
    /// The active page is read and ready to be laid out for printing.
    Print(std::sync::Arc<crate::print::PrintRequest>),
    PrintFailed(&'static str),
}

/// Which engine shows the pages.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum EngineMode {
    /// The pure-Rust native Makepad browser engine (always the default).
    #[default]
    Native,
    /// Explicit opt-in CEF mode (`--cef` or `MAKEPAD_BROWSER_ENGINE=cef`).
    Cef,
}

/// What the chrome shows for the active tab.
#[derive(Clone, Debug, Default)]
pub struct ActiveInfo {
    pub id: Option<TabId>,
    pub url: String,
    pub title: String,
    pub loading: bool,
    pub navigation: crate::tabs::Navigation,
    /// Stop has something to end: a load, or a page that no longer answers.
    pub can_stop: bool,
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
    /// The site's trouble (unresponsive, crashed), shown in the status bar instead of loading.
    pub site_status: Option<String>,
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
    #[redraw]
    #[live]
    pub native_surface: WebSurface,
    #[live]
    mark_ink: DrawColor,
    /// Paints the page for a screenshot, from the first one on.
    #[rust]
    capture_painter: Option<makepad_web_renderer::DisplayListPainter>,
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
    /// Tabs may be edited before the profile is ready. Neither engine may
    /// navigate them until the stores for the requested mode are attached.
    #[rust]
    pub opening: Option<EngineMode>,
    #[rust]
    initial_audio: Option<makepad_platform::audio::AudioDevicesEvent>,
    #[rust]
    initial_video: Option<makepad_platform::video::VideoInputsEvent>,
    #[rust]
    native_frame: NextFrame,
    /// The title and address of the page the native engine is reading for printing.
    #[rust]
    printing: Option<(String, String)>,
    /// One wake shared by the shown page's videos, with its absolute deadline.
    #[rust]
    video_timer: Option<(Timer, Instant)>,
    #[rust]
    fps_hud_monitoring: bool,
    /// A DevTools pane refresh held back by its throttle.
    #[rust]
    inspector_timer: Timer,
    /// Wheel scrolls held for the next frame.
    #[rust]
    wheel_coalescer: WheelCoalescer,
    #[rust]
    consumed_link_press: Option<MouseButton>,
    #[rust]
    pub tabs: TabModel,
    #[rust]
    views: Option<BrowserViews>,
    #[rust]
    first_frame_logged: bool,
    #[rust]
    page_appearance: Option<(bool, u32)>,
}

/// The chrome above the page: tab strip and toolbar, in points.
const CHROME_HEIGHT: f64 = 90.0;

/// The size and scale the page area is going to have, from the window it opens in: a page can
/// start on it at once, and [`NativeBackend::sync_viewport`] corrects it at the first draw.
pub(crate) fn page_area_before_first_draw(cx: &Cx) -> (Vec2d, f64) {
    let Some(id) = cx.windows.id_iter().next() else { return (Vec2d::default(), 0.0) };
    let window = &cx.windows[id];
    let known = window.get_inner_size();
    let size = if known.x > 0.0 && known.y > 0.0 { known } else { window.create_geom().1 };
    (dvec2(size.x, size.y - CHROME_HEIGHT), window.effective_dpi_factor())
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

    fn new_native(&mut self, cx: &mut Cx, mut native: NativeBackend) -> NativeBackend {
        if cx.gpu_backend() != makepad_platform::GpuBackend::Headless {
            let (size, dpi) = page_area_before_first_draw(cx);
            native.expect_viewport(size, dpi);
        }
        native.perf_hud_active = self.fps_hud_monitoring;
        native.init_fonts(cx);
        // Wheel scrolls come as actions, gathered into one scroll a frame.
        self.native_surface.set_emit_wheel_actions(true);
        native
    }

    fn pass_initial_devices(&mut self, cx: &mut Cx) {
        let Some(native) = &mut self.native else { return };
        if let Some(devices) = self.initial_audio.take() {
            native.media_event(cx, &mut self.native_surface, &Event::AudioDevices(devices));
        }
        if let Some(inputs) = self.initial_video.take() {
            native.media_event(cx, &mut self.native_surface, &Event::VideoInputs(inputs));
        }
    }

    /// Lets the start page show while the profile is being opened, which it has no use for.
    pub(crate) fn start_before_profile(&mut self, cx: &mut Cx) {
        if self.opening != Some(EngineMode::Native) || self.native.is_some() || !self.tabs.tabs.is_empty() { return; }
        let native = NativeBackend::before_profile(self.uid, crate::palette().is_dark());
        self.native = Some(self.new_native(cx, native));
    }

    pub(crate) fn attach_profile(&mut self, cx: &mut Cx, profile: Option<NativeProfile>, downloads: Option<makepad_web_runtime::DownloadSink>) {
        self.opening = None;
        self.redraw(cx);
        let Some(profile) = profile else { return };
        if let Some(native) = &mut self.native {
            native.download_sink = downloads;
            for tab in self.tabs.tabs.iter().filter(|tab| tab.profile_address.is_some()) {
                native.readdress_held(tab.id, &tab.initial_url);
            }
            native.adopt(cx, &mut self.native_surface, profile);
            self.pass_initial_devices(cx);
            self.notify(cx);
            return;
        }
        let mut native = self.new_native(cx, NativeBackend::from_profile(self.uid, crate::palette().is_dark(), profile));
        native.download_sink = downloads;
        for tab in &self.tabs.tabs {
            // Stop during startup leaves an unplaced, reloadable tab.
            let mut pending = NativeTab::new();
            pending.muted = tab.muted;
            if !tab.loading { pending.intended_url.clone_from(&tab.initial_url); }
            native.tabs.insert(tab.id, pending);
            if tab.loading {
                native.open(cx, &mut self.native_surface, tab.id, &tab.initial_url, None);
            }
        }
        self.native = Some(native);
        self.pass_initial_devices(cx);
        log!("browser: pages are shown by the native engine");
        self.apply_active_visibility(cx);
        self.notify(cx);
    }

    pub fn set_smooth_scroll(&mut self, cx: &mut Cx, enabled: bool) {
        self.wheel_coalescer.set_smooth_scroll(enabled);
        // A coast this stops ends its gesture, with any move it held, on the next frame.
        self.schedule_native_wakeup(cx);
    }

    pub fn smooth_scroll(&self) -> bool {
        self.wheel_coalescer.smooth_scroll()
    }

    pub fn set_fps_hud_monitoring(&mut self, enabled: bool) {
        self.fps_hud_monitoring = enabled;
        if let Some(native) = &mut self.native {
            native.perf_hud_active = enabled;
            native.sync_perf_monitoring();
        }
    }

    pub fn new_tab(&mut self, cx: &mut Cx, url: &str, activate: bool) -> TabId {
        self.new_tab_from(cx, url, activate, None, None)
    }

    fn new_tab_from(&mut self, cx: &mut Cx, url: &str, activate: bool, opener: Option<TabId>, initiator: Option<NavigationInitiator>) -> TabId {
        if activate {
            self.flush_pending_mouse_move(cx);
            self.cancel_wheel(cx);
        }
        let id = self.tabs.insert(url, activate, opener);
        if let Some(native) = &mut self.native {
            native.open(cx, &mut self.native_surface, id, url, initiator);
        }
        self.apply_active_visibility(cx);
        if activate {
            self.focus(cx);
        }
        self.notify(cx);
        id
    }

    pub fn close_tab(&mut self, cx: &mut Cx, id: TabId) {
        if self.tabs.active_id() == Some(id) {
            self.flush_pending_mouse_move(cx);
            self.cancel_wheel(cx);
        }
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
        self.notify(cx);
    }

    pub fn activate(&mut self, cx: &mut Cx, id: TabId) {
        self.flush_pending_mouse_move(cx);
        self.cancel_wheel(cx);
        if self.tabs.activate(id) {
            self.apply_active_visibility(cx);
            self.focus(cx);
            self.notify(cx);
        }
    }

    pub fn activate_offset(&mut self, cx: &mut Cx, delta: isize) {
        self.flush_pending_mouse_move(cx);
        self.cancel_wheel(cx);
        self.tabs.activate_offset(delta);
        self.apply_active_visibility(cx);
        self.focus(cx);
        self.notify(cx);
    }

    pub fn activate_index(&mut self, cx: &mut Cx, index: usize) {
        self.flush_pending_mouse_move(cx);
        self.cancel_wheel(cx);
        self.tabs.activate_index(index);
        self.apply_active_visibility(cx);
        self.focus(cx);
        self.notify(cx);
    }

    pub fn active_id(&self) -> Option<TabId> {
        self.tabs.active_id()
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

    /// The fields used by the status bar, without copying the page URL or reading permissions.
    pub(crate) fn active_status_info(&self) -> ActiveInfo {
        let site_status = self.tabs.active().and_then(|tab| self.native.as_ref()?.site_status(tab.id));
        let engine_label = if self.native.is_some() || self.opening == Some(EngineMode::Native) { "Native" } else { "CEF" };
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
            loading: tab.loading,
            can_stop: tab.loading || tab.unresponsive,
            site_status,
            ..ActiveInfo::default()
        }
    }

    pub fn active_info(&self) -> ActiveInfo {
        let status = self.active_status_info();
        let Some(tab) = self.tabs.active() else { return status };
        ActiveInfo {
            url: tab.profile_address.unwrap_or(&tab.url).into(),
            title: tab.display_title(),
            navigation: tab.navigation,
            can_go_back: tab.can_go_back,
            can_go_forward: tab.can_go_forward,
            web3d: self.native.as_ref().and_then(|native| native.web3d_status(tab.id)),
            media: if self.opening == Some(EngineMode::Native) && self.native.is_none() {
                let mut media = crate::media_perm::TabMedia::default();
                media.audio.muted = tab.muted;
                Some(media)
            } else { self.native.as_ref().and_then(|native| native.media_status(tab.id)) },
            zoom: self.native.as_ref().and_then(|native| native.zoom(tab.id)),
            ..status
        }
    }

    /// App exit: the browser host's pages close, and the native engine's sessions end with their
    /// captures, peer connections and workers; the camera and microphone close. Idempotent.
    pub fn shutdown_all(&mut self, cx: &mut Cx) {
        self.wheel_coalescer.clear_held_pointer();
        self.cancel_video_timer(cx);
        if let Some(mut views) = self.views.take() {
            views.shutdown(cx);
        }
        if let Some(mut native) = self.native.take() {
            self.native_surface.clear_with_cx(cx);
            native.shutdown(cx);
        }
        self.tabs.tabs.clear();
    }

    pub fn navigate(&mut self, cx: &mut Cx, url: &str) {
        self.flush_pending_mouse_move(cx);
        self.cancel_wheel(cx);
        cx.a11y.retire_parts(self.uid.0);
        if let Some(tab) = self.tabs.tabs.get_mut(self.tabs.active) {
            tab.set_url(url, &self.tabs.profile_pages);
            tab.title.clear();
            tab.favicon = None;
            tab.loading = true;
            tab.navigation.begin();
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

    pub fn open_from_page(&mut self, cx: &mut Cx, source: TabId, url: &str, new_tab: bool, mut initiator: NavigationInitiator) {
        use makepad_web_runtime::{PopupAction, SiteCommand, TabHandle};
        let Some(index) = self.tabs.index_of(source) else { return };
        let opener = TabHandle(source.0);
        if initiator.popup_action != PopupAction::Open {
            // `window.close()` of the page's own window: a script closes only a tab a page opened.
            if initiator.popup_proxy_id.is_none() {
                if initiator.popup_action == PopupAction::Close && self.tabs.tabs[index].opener.is_some() {
                    self.close_tab(cx, source);
                }
                return;
            }
            let Some(native) = &mut self.native else { return };
            let Some((target, proxy)) = initiator.popup_proxy_id.and_then(|p| native.group(source).route(opener, p)) else { return };
            let id = TabId(target.0);
            if matches!(initiator.popup_action, PopupAction::Navigate | PopupAction::Replace) {
                // A popup that its opener navigates keeps that opener; an opener gains none.
                if proxy != 0 { initiator.popup_proxy_id = None; }
                native.open(cx, &mut self.native_surface, id, url, Some(initiator));
                self.after_native(cx);
                return;
            }
            match initiator.popup_action {
                PopupAction::Close if proxy == 0 => self.close_tab(cx, id),
                PopupAction::Close => {}
                PopupAction::Focus => self.activate(cx, id),
                action => {
                    let Some(origin) = native.popup_origin(source) else { return };
                    if let PopupAction::Message { target_origin, .. } = &action {
                        if target_origin != "*" && native.popup_origin(id).as_ref() != Some(target_origin) { return; }
                    }
                    if action == PopupAction::Sever {
                        if proxy == 0 { return; }
                        native.sever(source);
                    }
                    native.send_tab(cx, &mut self.native_surface, id, |tab_id| SiteCommand::Popup { tab_id, proxy, origin, action });
                }
            }
            return;
        }
        if new_tab {
            if initiator.noopener {
                self.new_tab_from(cx, url, self.tabs.active == index, Some(source), Some(initiator));
                return;
            }
            initiator.opener_tab_id = Some(source.0);
            initiator.opener_group_id = self.native.as_mut().map(|n| n.group(source).group_id);
            let name = initiator.target.clone();
            let proxy = initiator.popup_proxy_id;
            let target = if let Some(existing) = self.native.as_mut().and_then(|n| n.group(source).named(&name)) {
                let id = TabId(existing.0);
                if let Some(native) = &mut self.native {
                    native.open(cx, &mut self.native_surface, id, url, Some(initiator));
                }
                self.activate(cx, id);
                id
            } else {
                self.new_tab_from(cx, url, self.tabs.active == index, Some(source), Some(initiator))
            };
            if let (Some(native), Some(proxy)) = (&mut self.native, proxy) {
                native.group(source).register(opener, TabHandle(target.0), proxy, &name);
            }
        } else {
            if self.tabs.active_id() == Some(source) {
                self.flush_pending_mouse_move(cx);
                self.cancel_wheel(cx);
            }
            let Some(native) = &mut self.native else { return };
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
        self.flush_pending_mouse_move(cx);
        self.cancel_wheel(cx);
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
                        ViewOp::Reload => {
                            tab.loading = true;
                            tab.navigation.begin();
                            cef_changed = true;
                        }
                        ViewOp::Back if tab.can_go_back => {
                            tab.loading = true;
                            tab.navigation.begin();
                            cef_changed = true;
                        }
                        ViewOp::Forward if tab.can_go_forward => {
                            tab.loading = true;
                            tab.navigation.begin();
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

    fn cancel_video_timer(&mut self, cx: &mut Cx) {
        if let Some((timer, _)) = self.video_timer.take() { cx.stop_timer(timer); }
    }

    /// The next callback builds the frame for the following presentation.
    /// If neither display tick can show the picture, wake one tick before
    /// its deadline. Keep that wake across unrelated signals.
    fn video_wake(now: Instant, due: Instant, period: Duration, armed: Option<Instant>) -> Option<Instant> {
        let wake = due.checked_sub(period)?;
        if wake <= now { return None; }
        if let Some(at) = armed.filter(|&at| now < at && at < due) {
            // The timer samples the clock again. Advance it if the picture moved earlier.
            return Some(at.min(wake));
        }
        (due - now > period * 2).then_some(wake)
    }

    /// Input and animation always get the next frame. For video alone, sleep
    /// until close to the next picture, then take display ticks until it shows.
    fn schedule_native_wakeup(&mut self, cx: &mut Cx) {
        let Some(native) = &mut self.native else { return };
        let frame = native.has_pending_raf(&self.native_surface) || self.wheel_coalescer.has_pending() || self.wheel_coalescer.pointer_due();
        let due = if frame { None } else { native.next_video_due() };
        if cx.next_frame_is_pending(self.native_frame) {
            self.cancel_video_timer(cx);
            return;
        }
        if let Some(due) = due {
            let now = Instant::now();
            let armed = self.video_timer.map(|(_, at)| at);
            if let Some(wake) = Self::video_wake(now, due, Duration::from_secs_f64(cx.display_frame_interval()), armed) {
                if armed != Some(wake) {
                    self.cancel_video_timer(cx);
                    self.video_timer = Some((cx.start_timeout((wake - now).as_secs_f64()), wake));
                }
                return;
            }
        }
        self.cancel_video_timer(cx);
        if frame || due.is_some() || self.native_surface.retirement_beat_due(cx) {
            self.native_frame = cx.new_next_frame();
        }
    }

    pub(crate) fn after_native(&mut self, cx: &mut Cx) {
        self.take_answers(cx);
        if self.native.as_mut().is_some_and(|native| native.panes.take_news()) {
            cx.widget_action(self.uid, WebViewAction::DevToolsChanged);
        }
        self.schedule_native_wakeup(cx);
        if self.picker.highlighted.is_some() { self.refresh_highlight(cx); }
        self.take_print(cx);
        if let (Some(native), Some(id)) = (self.native.as_mut().filter(|n| n.inspector.is_some()), self.tabs.active_id()) {
            if let Some(wait) = native.notify_inspector(cx, id).filter(|_| self.inspector_timer.is_empty()) {
                self.inspector_timer = cx.start_timeout(wait.as_secs_f64());
            }
        }
        if self.native.as_ref().is_some_and(NativeBackend::has_changes) {
            self.notify(cx);
        } else if let Some(native) = &mut self.native {
            let hover = native.take_hover_change();
            if native.take_status_changed() {
                // Refreshing the status bar also updates the hover pill.
                cx.widget_action(self.uid, WebViewAction::StatusChanged);
            } else if hover {
                cx.widget_action(self.uid, WebViewAction::HoverUrlChanged);
            }
        }
    }

    pub(crate) fn cancel_wheel(&mut self, cx: &mut Cx) -> bool {
        let flush = self.wheel_coalescer.cancel_all();
        let Some(native) = &mut self.native else { return false };
        native.drop_wheel_asks();
        flush_wheel_into(flush, native, cx, &mut self.native_surface)
    }

    fn flush_wheel_at(&mut self, cx: &mut Cx, now_secs: f64) -> bool {
        if !self.wheel_coalescer.has_pending() { return false; }
        self.wheel_coalescer.set_frame_interval(cx.display_frame_interval());
        let Some(native) = &mut self.native else { return false };
        let surface = &self.native_surface;
        let flush = self.wheel_coalescer.take_flush_when(now_secs, |w|
            native.start_glide(surface, wt::Point::new(w.x, w.y), wt::Point::new(w.dx, w.dy)));
        let flushed = flush_wheel_into(flush, native, cx, &mut self.native_surface);
        if native.take_glide_ended() { self.wheel_coalescer.stop_coast(); }
        flushed
    }

    /// Whether gathered wheel `w` lands at `(x, y)` as where it was turned, so it may follow the
    /// pointer there: a place where it lands differently must not absorb it.
    fn wheel_lands_at(&self, w: PendingWheel, x: f32, y: f32) -> bool {
        ((w.x - x).abs() <= WHEEL_JITTER && (w.y - y).abs() <= WHEEL_JITTER) || self.native.as_ref().is_some_and(|native| native.wheel_lands_alike(
            &self.native_surface, wt::Point::new(w.x, w.y), wt::Point::new(x, y), wt::Point::new(w.dx, w.dy)))
    }

    /// Non-scroll input: the held pointer move goes now and ends any scroll gesture.
    fn flush_pending_mouse_move(&mut self, cx: &mut Cx) -> bool {
        self.release_mouse_move(cx, true)
    }

    /// The held pointer move goes unless a scroll gesture is still under way.
    fn release_mouse_move(&mut self, cx: &mut Cx, force: bool) -> bool {
        let flush = self.wheel_coalescer.release_pointer(force);
        let Some(native) = &mut self.native else { return false };
        flush_wheel_into(flush, native, cx, &mut self.native_surface)
    }

    /// Background tabs stop painting; the active one is shown.
    fn apply_active_visibility(&mut self, cx: &mut Cx) {
        if let Some(native) = &mut self.native {
            native.show(cx, &mut self.native_surface, self.tabs.active_id());
            self.schedule_native_wakeup(cx);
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
        // A press anywhere stops the coast, including a press taken by chrome or the picker.
        if matches!(event, Event::MouseDown(_)) {
            let moved = self.flush_pending_mouse_move(cx);
            if self.cancel_wheel(cx) || moved {
                self.after_native(cx);
            }
        }
        if self.inspector_timer.is_event(event).is_some() {
            self.inspector_timer = Timer::empty();
            self.after_native(cx);
        }
        if self.video_timer.is_some_and(|(timer, _)| timer.is_event(event).is_some()) {
            self.video_timer = None;
            self.after_native(cx);
        }
        if self.picker_event(cx, event) { return }
        let area = self.native_surface.area();
        if let Event::MouseDown(mouse) = event {
            self.consumed_link_press = None;
            if mouse.handled.get().is_empty() && area.is_valid(cx) && area.clipped_rect(cx).contains(mouse.abs)
                && matches!(event.hits(cx, area), Hit::FingerDown(_))
            {
                cx.set_key_focus(self.native_surface.area());
                let primary_mod = mouse.button.is_primary() && crate::shortcuts::command_key(&mouse.modifiers);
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
        let frame_event = self.native_frame.is_event(event);
        let frame_time = frame_event.map(|e| e.time);
        let frame = frame_time.is_some();
        if let Some(time) = frame_time {
            self.wheel_coalescer.begin_frame();
            self.flush_wheel_at(cx, time);
            self.release_mouse_move(cx, false);
        }
        let Some(native) = &mut self.native else { return };
        // A page's clipboard read goes to its site, which answers it on its next turn.
        if let Event::Clipboard(answer) = event {
            if native.deliver_clipboard_read(answer) {
                self.after_native(cx);
                return;
            }
        }
        // Camera and microphone lists, OS permission answers and the capture handles' ops.
        native.media_event(cx, &mut self.native_surface, event);
        let is_signal = matches!(event, Event::Signal);
        let mut touched = frame || is_signal;
        if touched {
            // The sites' news, bounded per site; then the shown page's turn for this frame.
            native.drain_events(cx, &mut self.native_surface);
            while let Some((wheel, joins)) = native.next_allowed_wheel(&self.native_surface) {
                self.wheel_coalescer.allow(wheel, joins);
            }
            if let Some(time) = frame_time {
                native.render_frame(cx, &mut self.native_surface, (time * 1e9) as u64);
            } else {
                native.resume_render(cx, &mut self.native_surface);
            }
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
            touched |= self.handle_native_action(cx, action.cast());
        }
        if touched { self.after_native(cx); }
    }

    /// Returns whether input reached the page and its chrome needs synchronizing.
    fn handle_native_action(&mut self, cx: &mut Cx, action: WebSurfaceAction) -> bool {
        match action {
            WebSurfaceAction::Input(wt::WebInputEvent::MouseMove { x, y }) => {
                // A hand on the mouse jitters it while the wheel turns: the notch follows the
                // pointer wherever it lands alike, and stays where it was turned elsewhere.
                if self.wheel_coalescer.pending_notch().is_some_and(|w| self.wheel_lands_at(w, x, y)) {
                    self.wheel_coalescer.update_smooth_pointer(x, y);
                }
                self.wheel_coalescer.hold_pointer(x, y);
                // A move a scroll gesture holds back goes with the flush that ends it.
                if self.wheel_coalescer.pointer_due() && !cx.next_frame_is_pending(self.native_frame) {
                    self.native_frame = cx.new_next_frame();
                }
                if let Some(native) = &mut self.native {
                    if flush_wheel_into(self.wheel_coalescer.take_drag(), native, cx, &mut self.native_surface) {
                        return true;
                    }
                }
                false
            }
            WebSurfaceAction::Wheel { x, y, dx, dy, phase, is_mouse } => {
                let scale = if is_mouse { wheel_scale(cx.os_type()) } else { 1. };
                let (dx, dy) = (dx * scale, dy * scale);
                let mode = self.native.as_ref().map_or(wt::input::WheelCoalescing::Axes,
                    |native| native.wheel_coalescing(&self.native_surface, wt::Point::new(x, y)));
                // A finger on the trackpad takes over from a notch still at the page.
                if !is_mouse && phase != makepad_web_renderer::SurfaceScrollPhase::None {
                    if let Some(native) = &mut self.native { native.drop_wheel_asks(); }
                }
                if self.wheel_coalescer.pending_notch().filter(|w| (w.x, w.y) != (x, y)).is_some_and(|w| self.wheel_lands_at(w, x, y)) {
                    self.wheel_coalescer.update_smooth_pointer(x, y);
                }
                let prior = self.wheel_coalescer.before_wheel(x, y, dx, dy, phase, is_mouse, mode);
                let flushed = self.native.as_mut().is_some_and(|native| flush_wheel_into(prior, native, cx, &mut self.native_surface));
                let moved = self.release_mouse_move(cx, false);
                if self.wheel_coalescer.push(x, y, dx, dy, phase, is_mouse) {
                    if !cx.next_frame_is_pending(self.native_frame) { self.native_frame = cx.new_next_frame(); }
                    if let Some(native) = &mut self.native {
                        let early = self.wheel_coalescer.take_site_wheel(|w| {
                            !native.glides_on(&self.native_surface, wt::Point::new(w.x, w.y)) && self.tabs.active_id().and_then(|id| native.zoom(id)).is_some_and(|zoom| {
                                self.native_surface.compositor().in_wheel_transaction(wt::Point::new(w.x / zoom, w.y / zoom))
                            })
                        });
                        if flush_wheel_into(early, native, cx, &mut self.native_surface) { return true; }
                    }
                }
                moved || flushed
            }
            // The size is told ahead of the draw, by `draw_walk`.
            WebSurfaceAction::Input(wt::WebInputEvent::Resize { .. }) => false,
            WebSurfaceAction::Input(input) => {
                self.wheel_coalescer.track_buttons(&input);
                self.flush_pending_mouse_move(cx);
                let Some(native) = &mut self.native else { return false };
                let flush = match input {
                    wt::WebInputEvent::MouseDown { .. } => self.wheel_coalescer.cancel_all(),
                    // The key scrolls from where the page is; the old glide must not add to it.
                    wt::WebInputEvent::KeyDown { ref key, .. } if matches!(key.as_str(),
                        "ArrowUp" | "ArrowDown" | "ArrowLeft" | "ArrowRight" | "PageUp" | "PageDown" | "Home" | "End" | " ")
                        => { native.drop_wheel_asks(); self.wheel_coalescer.cancel_all() }
                    _ if self.wheel_coalescer.pending_notch().is_some() => self.wheel_coalescer.cancel_all(),
                    _ if self.wheel_coalescer.has_pending_os_event() => self.wheel_coalescer.take_pending(),
                    _ => None,
                };
                flush_wheel_into(flush, native, cx, &mut self.native_surface);
                native.input(cx, &mut self.native_surface, input);
                true
            }
            WebSurfaceAction::ScrollTo { x, y } => {
                self.flush_pending_mouse_move(cx);
                self.cancel_wheel(cx);
                let Some(native) = &mut self.native else { return false };
                native.scroll_to(cx, &mut self.native_surface, x, y);
                true
            }
            _ => false,
        }
    }

    /// The active tab's page exists and is `size` points big.
    fn ensure_active_page(&mut self, cx: &mut Cx, size: Vec2d, dpi: f64) {
        let (dark, background) = (crate::palette().is_dark(), crate::palette().page_background_argb());
        let active = self.tabs.active;
        let views = self.views.get_or_insert_with(|| BrowserViews::new(PROFILE));
        let Some(tab) = self.tabs.tabs.get_mut(active) else { return };
        if tab.loading && tab.view.is_none() && tab.init_error.is_none() {
            match views.open(&tab.initial_url, dark, background) {
                Some(view) => tab.view = Some(view),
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
        if self.opening == Some(EngineMode::Native) {
            // Initial device lists can arrive only once, before the first page.
            match event {
                Event::AudioDevices(devices) => self.initial_audio = Some(devices.clone()),
                Event::VideoInputs(inputs) => self.initial_video = Some(inputs.clone()),
                _ => {}
            }
            if self.native.is_none() { return; }
        }
        if self.native.is_some() {
            return self.handle_native_event(cx, event, scope);
        }
        self.sync_tabs(cx, event);

        let Some(view) = self.tabs.active().and_then(|tab| tab.view) else { return };
        if matches!(event, Event::MouseDown(m) if !m.handled.get().is_empty()) { return; }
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
        if self.opening == Some(EngineMode::Native) && self.native.is_none() {
            return self.native_surface.draw_walk(cx, scope, walk);
        }
        if self.native.is_none() && self.opening.is_none() {
            self.ensure_active_page(cx, rect.size, dpi);
        }
        if let Some(native) = &mut self.native {
            // Laid out for this size before it is drawn.
            native.sync_viewport(cx, &mut self.native_surface, rect.size, dpi);
            if cx.a11y.on || self.remote.overlay {
                native.prepare_parts(cx, &mut self.native_surface);
            }
            let step = self.native_surface.draw_walk(cx, scope, walk);
            if native.inspector.is_some() || native.perf_hud_active {
                if let Some(id) = self.tabs.active_id() { native.record_draw(id, &self.native_surface); }
            }
            if self.remote.overlay || self.remote.captures.pending() {
                let painter = self.capture_painter.get_or_insert_with(|| cx.with_vm(makepad_web_renderer::DisplayListPainter::script_new_with_default));
                self.remote.draw(cx, native, &mut self.native_surface, painter, rect, self.tabs.active_id(), &mut self.mark_ink);
            }
            // Fonts that arrived with this draw, and news for the chrome, are
            // taken up outside it.
            if (native.check_fonts(cx) || native.has_changes() || native.has_hover_change() || native.has_status_change())
                && !cx.next_frame_is_pending(self.native_frame) {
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
        let mut visible = rect;
        match shown {
            Some(frame) if frame.info.width > 0 && frame.info.height > 0 => {
                // One texture pixel per device pixel. The slot may contain
                // unused space beyond the last frame during a resize.
                visible.size.x = rect.size.x.min(frame.info.width as f64 / dpi);
                visible.size.y = rect.size.y.min(frame.info.height as f64 / dpi);
                self.draw_bg.image_scale = vec2((rect.size.x * dpi) as f32 / frame.alloc[0] as f32,
                    (rect.size.y * dpi) as f32 / frame.alloc[1] as f32);
                self.draw_bg.draw_vars.set_texture(0, &frame.texture);
                self.draw_bg.opacity = 1.0;
            }
            _ => {
                self.draw_bg.image_scale = vec2(1.0, 1.0);
                self.draw_bg.draw_vars.empty_texture(0);
                self.draw_bg.opacity = 0.0;
            }
        }
        self.remote.captures.draw_cef(cx, self.tabs.active_id(), rect.size, visible.size, &mut self.draw_bg);
        cx.push_clip_rect(visible);
        self.draw_bg.draw_walk(cx, walk);
        cx.pop_clip_rect();
        cx.add_nav_stop(self.draw_bg.area(), NavRole::TextInput, Inset::default());
        DrawStep::done()
    }
}

/// The gesture starts before its first wheel and ends after its last one.
fn flush_wheel_into(flush: Option<CoalescedFlush>, native: &mut NativeBackend, cx: &mut Cx, surface: &mut WebSurface) -> bool {
    let Some(flush) = flush else { return false };
    if flush.gesture_transition.is_some_and(GestureTransition::starts) {
        native.set_scroll_gesture_active(cx, surface, true);
    }
    let heard = flush.heard.map(|(dx, dy)| wt::Point::new(dx, dy));
    if let Some(w) = flush.ask {
        native.wheel_step(cx, surface, w.x, w.y, w.dx, w.dy, Some(wt::Point::new(w.dx, w.dy)), WheelAct::Ask);
    }
    match flush.wheel {
        Some(w) if flush.glides => native.glide_step(cx, surface, w, heard),
        Some(w) => native.wheel_step(cx, surface, w.x, w.y, w.dx, w.dy, heard, WheelAct::Scroll),
        None => {}
    }
    if let Some((x, y)) = flush.pointer {
        native.input(cx, surface, wt::WebInputEvent::MouseMove { x, y });
    }
    if let Some(transition) = flush.gesture_transition {
        surface.set_scroll_gesture_active(cx, !transition.ends());
        if transition.ends() { native.set_scroll_gesture_active(cx, surface, false); }
    }
    true
}

#[path = "webview_native.rs"]
mod webview_native;

#[cfg(test)]
#[path = "webview_tests.rs"]
mod tests;
