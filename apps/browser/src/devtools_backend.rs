#![forbid(unsafe_code)]

use crate::{devtools::DevToolsTab, native_backend::NativeBackend, tabs::TabId, WebView};
use makepad_web_renderer::WebSurface;
use makepad_web_runtime::{PageSession, PerfTrace};
use makepad_widgets::*;
use std::path::Path;

impl NativeBackend {
    pub(crate) fn notify_inspector(&mut self, cx: &mut Cx, id: TabId) {
        let Some(tab) = self.inspector else { return };
        let Some(p) = self.session(id) else { return };
        let (doc, dom, revision) = match tab {
            DevToolsTab::Network => (0, 0, p.devtools_network_revision()),
            DevToolsTab::Performance => (0, 0, p.devtools_perf_revision()),
            DevToolsTab::Sources => {
                let d = p.devtools_dom_snapshot(0);
                (d.doc_id, d.dom_generation, p.devtools_network_revision())
            }
            _ => return,
        };
        let key = Some((id, tab, doc, dom, revision));
        if self.inspector_revision != key {
            self.inspector_revision = key;
            cx.widget_action(self.webview_uid, crate::WebViewAction::DevToolsChanged);
        }
    }
    pub(crate) fn session_mut(&mut self, id: TabId) -> Option<&mut PageSession> {
        Some(&mut self.tabs.get_mut(&id)?.session)
    }

    pub(crate) fn record_draw(&mut self, id: TabId, surface: &WebSurface) {
        let monitoring = self.inspector == Some(DevToolsTab::Performance);
        let Some(tab) = self.tabs.get_mut(&id) else { return };
        if !monitoring && !tab.session.devtools_is_perf_recording() {
            return;
        }
        let profile = surface.render_profile_snapshot();
        tab.session.devtools_record_render_profile(
            profile.paint_plan_us,
            profile.draw_submit_us,
            std::mem::take(&mut tab.upload_us),
            profile.glyph_width_cache.hit_rate_pct(),
            profile.image_cache.hit_rate_pct(),
            profile.svg_raster_cache.hit_rate_pct(),
            profile.paint_stats.culled,
            profile.paint_stats.layers,
        );
    }
}

impl WebView {
    pub(crate) fn inspected_session_mut(&mut self) -> Option<&mut PageSession> {
        let id = self.active_id()?;
        self.native.as_mut()?.session_mut(id)
    }

    pub(crate) fn inspect_tab(&mut self, tab: Option<DevToolsTab>) {
        if let Some(native) = &mut self.native {
            if tab.is_none() && native.inspector.is_some() {
                for state in native.tabs.values_mut() {
                    if state.session.devtools_is_perf_recording() {
                        state.session.devtools_stop_perf_recording();
                    }
                    state.upload_us = 0;
                }
            }
            native.inspector = tab;
        }
        if let Some(page) = self.inspected_session_mut() {
            page.devtools_set_perf_monitoring(tab == Some(DevToolsTab::Performance));
        }
    }

    pub(crate) fn set_inline_style(&mut self, cx: &mut Cx, node: u32, css: &str) {
        let Some(id) = self.active_id() else { return };
        if let Some(native) = &mut self.native {
            native.with_session(cx, &mut self.native_surface, id, |page, measurer| {
                ((), page.devtools_set_inline_style_attr(node, css, measurer))
            });
            self.after_native(cx);
        }
    }
}

pub(crate) fn export_trace(path: &Path, trace: &PerfTrace) -> std::io::Result<()> {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let file = crate::downloads::StagedFile::write(parent, trace.to_chrome_trace_json().as_bytes())?;
    std::fs::rename(&file.0, path)
}
