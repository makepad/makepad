#![forbid(unsafe_code)]
//! The page area's native-engine controls: zoom, site permissions, media, 3D,
//! the console, and the cached per-site numbers the chrome reads.

use super::WebView;
use crate::tabs::TabId;
use makepad_web_runtime::PerfFrameSample;
use makepad_widgets::*;

impl WebView {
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

    /// The shown tab's cached frame samples, with their revision; never asks the page.
    pub fn active_perf(&self) -> Option<(TabId, u64, &[PerfFrameSample])> {
        self.native.as_ref()?.active_perf()
    }

    /// The shown page's compositor numbers (commit rate, scrolls it took by itself or left to
    /// the page); read from the surface, never from the page.
    pub(crate) fn page_telemetry(&self) -> Option<crate::fps_hud::PageTelemetry> {
        self.native.as_ref()?;
        let c = self.native_surface.compositor();
        c.last_commit_at?;
        Some(crate::fps_hud::PageTelemetry {
            commit_hz: c.commit_hz(std::time::Instant::now()), commit_ms: c.last_commit_interval_ms,
            commit_count: c.commit_count, async_hits: c.async_scroll_hits, fallback_hits: c.fallback_scroll_hits,
        })
    }

    /// The shown tab's news revision (frames, logs, chrome), for panes that refresh on change.
    pub fn active_news_revision(&self) -> Option<u64> {
        let id = self.tabs.active_id()?;
        Some(self.native.as_ref()?.tabs.get(&id)?.revision)
    }

    /// The shown tab's current placement token (`wire_id`), unique across re-homes and crashes.
    pub fn active_placement_id(&self) -> Option<u64> {
        let id = self.tabs.active_id()?;
        Some(self.native.as_ref()?.tabs.get(&id)?.wire_id)
    }
}
