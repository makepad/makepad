#![forbid(unsafe_code)]
//! The page area's native-engine controls: zoom, site permissions, media, 3D,
//! the console, and the cached per-site numbers the chrome reads.

use super::{WebView, WebViewAction};
use crate::print::PrintRequest;
use crate::tabs::TabId;
use std::sync::Arc;
use makepad_web_runtime::PerfFrameSample;
use makepad_widgets::*;

impl WebView {
    /// Zooms the active tab in, out or back to 100% (native engine).
    pub fn zoom_step(&mut self, cx: &mut Cx, step: crate::zoom::ZoomStep) {
        // Deliver input collected in the previous CSS coordinate system.
        self.flush_pending_mouse_move(cx);
        self.cancel_wheel(cx);
        let (Some(native), Some(id)) = (&mut self.native, self.tabs.active_id()) else { return };
        let zoom = crate::zoom::step(native.zoom(id).unwrap_or(1.0), step);
        self.native_surface.reset_pinch(cx);
        native.set_zoom(cx, &mut self.native_surface, id, zoom);
        self.after_native(cx);
        self.redraw(cx);
    }

    /// Reads the active page for printing; [`WebViewAction::Print`] carries it, at once when
    /// there is no native page to read. Never waits.
    pub fn print_page(&mut self, cx: &mut Cx) {
        let info = self.active_info();
        let Some(id) = info.id else {
            return cx.widget_action(self.uid, WebViewAction::PrintFailed("No page to print"));
        };
        if crate::history_store::private_url(&info.url) || crate::history_store::private_text(&info.title) {
            return cx.widget_action(self.uid, WebViewAction::PrintFailed("Private sign-in pages are not printed"));
        }
        // A built-in or inline page's address is its whole document: its title stands for it.
        let url = if info.url.starts_with("data:") { String::new() } else { info.url };
        let unread = if self.native.is_none() {
            Some("The text of a Chromium page is not available to the PDF export.")
        } else if url == "about:blank" {
            Some("This page is blank.")
        } else { None };
        if let Some(why) = unread {
            let request = PrintRequest { title: info.title, url, content: Err(why) };
            return cx.widget_action(self.uid, WebViewAction::Print(Arc::new(request)));
        }
        let Some(native) = &mut self.native else { return };
        match native.request_print(cx, &mut self.native_surface, id) {
            Ok(()) => {
                self.printing = Some((info.title, url));
                self.after_native(cx);
            }
            Err(why) => cx.widget_action(self.uid, WebViewAction::PrintFailed(why)),
        }
    }

    pub(super) fn take_print(&mut self, cx: &mut Cx) {
        if self.printing.is_none() { return; }
        let Some(answer) = self.native.as_mut().and_then(|native| native.take_print()) else { return };
        let Some((title, url)) = self.printing.take() else { return };
        cx.widget_action(self.uid, match answer {
            Ok(text) => WebViewAction::Print(Arc::new(PrintRequest { title, url, content: Ok(text.into()) })),
            Err(why) => WebViewAction::PrintFailed(why),
        });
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

    /// A press on the prompt card, the red pill, the audio chip or their ⋮ entries, for the
    /// active tab (native engine).
    pub fn media_command(&mut self, cx: &mut Cx, command: crate::media_ui::MediaUiCommand) {
        use crate::media_ui::MediaUiCommand as C;
        let Some(id) = self.tabs.active_id() else { return };
        let Some(native) = &mut self.native else {
            if command == C::ToggleMute { self.toggle_tab_mute(cx, id); }
            return;
        };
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
        let Some(native) = &mut self.native else {
            if self.opening == Some(super::EngineMode::Native) {
                if let Some(tab) = self.tabs.tabs.iter_mut().find(|t| t.id == id) {
                    tab.muted = !tab.muted;
                    tab.speaker = tab.muted;
                    self.notify(cx);
                }
            }
            return;
        };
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

    /// The shown tab's cached frame samples, with their revision; never asks the page.
    pub fn active_perf(&self) -> Option<(TabId, u64, &[PerfFrameSample])> {
        self.native.as_ref()?.active_perf()
    }

    /// The shown page's compositor numbers (its frame rate, scrolls it took by itself or left to
    /// the page); read from the surface, never from the page.
    pub(crate) fn page_telemetry(&self) -> Option<crate::fps_hud::PageTelemetry> {
        self.native.as_ref()?;
        let c = self.native_surface.compositor();
        if c.commit_count == 0 { return None; }
        Some(crate::fps_hud::PageTelemetry {
            frames: c.page_frames.stats(std::time::Instant::now()),
            commit_count: c.commit_count, async_hits: c.async_scroll_hits, fallback_hits: c.fallback_scroll_hits,
        })
    }

    /// The shown tab's page frames, as its compositor timed them; never asks the page.
    pub(crate) fn active_page_frames(&self) -> Option<(TabId, &makepad_web_renderer::PageFrameClock)> {
        self.native.as_ref()?;
        Some((self.tabs.active_id()?, &self.native_surface.compositor().page_frames))
    }

    /// The shown tab's current placement token (`wire_id`), unique across re-homes and crashes.
    pub fn active_placement_id(&self) -> Option<u64> {
        let id = self.tabs.active_id()?;
        Some(self.native.as_ref()?.tabs.get(&id)?.wire_id)
    }
}
