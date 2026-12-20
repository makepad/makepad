//! The native DevTools drawer. Only the selected pane reads the page.
#![forbid(unsafe_code)]

use crate::devtools_application::ApplicationPane;
use crate::devtools_dom::ElementsPane;
use crate::devtools_network::NetworkPane;
use crate::devtools_perf::PerformancePane;
use crate::devtools_sources::SourcesPane;
use makepad_widgets::*;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DevToolsTab {
    #[default]
    Console,
    Elements,
    Network,
    Performance,
    Sources,
    Application,
}

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*

    // A header tab: a soft rounded pill on hover, a faint tint plus a 2px
    // rounded accent bar on the header's bottom edge while active. Every
    // colour is premultiplied before it reaches the framebuffer.
    let ToolTab = DtButton{
        height: Fill padding: Inset{left: 9 right: 9}
        draw_text +: {
            color: mod.browser_theme.tab_text_inactive color_hover: mod.browser_theme.tab_text
            color_down: mod.browser_theme.tab_text color_focus: mod.browser_theme.tab_text_inactive
        }
        draw_bg +: {
            active: instance(0.0)
            accent: uniform(mod.browser_theme.dt_accent)
            tint: uniform(mod.browser_theme.dt_tab_active)
            pixel: fn() {
                let sdf = Sdf2d.viewport(self.pos * self.rect_size)
                let w = self.rect_size.x
                let h = self.rect_size.y
                let lit = Pal.premul(mix(self.color_hover, self.color_down, self.down)) * self.hover
                let face = lit + Pal.premul(self.tint) * self.active * (1.0 - lit.w)
                sdf.box(1.0, 5.0, w - 2.0, h - 10.0, 2.5)
                sdf.fill_premul(face)
                sdf.box(7.0, h - 2.0, max(w - 14.0, 0.0), 2.0, 0.5)
                sdf.fill(vec4(self.accent.rgb, self.accent.a * self.active))
                return sdf.result
            }
        }
    }
    // The element picker: a glowing accent pill with a crisp ring while armed.
    let PickTab = ToolTab{
        width: 30 padding: 0
        draw_text +: {text_style: theme.font_regular{font_size: 12}}
        draw_bg +: {
            glow: uniform(mod.browser_theme.dt_pill_active)
            pixel: fn() {
                let sdf = Sdf2d.viewport(self.pos * self.rect_size)
                let w = self.rect_size.x
                let h = self.rect_size.y
                let lit = Pal.premul(mix(self.color_hover, self.color_down, self.down)) * self.hover
                let face = lit + Pal.premul(self.glow) * self.active * (1.0 - lit.w)
                sdf.box(2.0, 6.0, w - 4.0, h - 12.0, 3.0)
                sdf.fill_keep_premul(face)
                sdf.stroke(vec4(self.accent.rgb, self.accent.a * self.active * 0.8), 0.5)
                return sdf.result
            }
        }
    }
    let AdaptiveTabs = set_type_default() do #(DevToolsTabs::register_widget(vm)){
        width: Fill height: Fill flow: Right align: Align{y: 0.5} spacing: 1
    }
    mod.widgets.MpDevToolsPanel = SolidView{
        visible: false width: Fill height: Fill flow: Down
        draw_bg.color: mod.browser_theme.console_bg
        DtBar{
            height: 36 spacing: 1 padding: Inset{left: 4 right: 6 bottom: 1}
            draw_bg +: {color: mod.browser_theme.dt_toolbar_bg}
            picker := PickTab{text: "⌖" a11y_name: "Select an element"}
            DtVDivider{margin: Inset{left: 3 right: 4}}
            AdaptiveTabs{
                tab_elements := ToolTab{text: "Elements" a11y_name: "Elements"}
                tab_console := ToolTab{text: "Console" a11y_name: "Console"}
                tab_network := ToolTab{text: "Network" a11y_name: "Network"}
                tab_perf := ToolTab{text: "Performance" a11y_name: "Performance"}
                tab_sources := ToolTab{text: "Sources" a11y_name: "Sources"}
                tab_application := ToolTab{text: "Application" a11y_name: "Application"}
                View{width: Fill height: 1}
                tools_summary := Label{width: Fit margin: Inset{left: 8 right: 6}
                    draw_text +: {color: mod.browser_theme.tab_text_inactive text_style: theme.font_code{font_size: 8.5}}}
            }
            DtVDivider{margin: Inset{left: 2 right: 4}}
            tools_clear := DtButton{text: "Clear" draw_text +: {color: mod.browser_theme.tab_text_inactive}}
            tools_dock := DtButton{text: "Dock →" draw_text +: {color: mod.browser_theme.tab_text_inactive}}
            tools_close := DtButton{text: "×" width: 24 a11y_name: "Close DevTools"
                draw_text +: {color: mod.browser_theme.tab_text_inactive text_style: theme.font_regular{font_size: 12}}}
        }
        log_loss := DtBar{visible: false height: 24
            draw_bg +: {color: mod.browser_theme.dt_info_bg}
            loss_text := DtCode{max_lines: 1 draw_text +: {color: mod.browser_theme.dt_warn}}
        }
        console_pane := MpConsolePane{}
        elements_pane := ElementsPane{visible: false}
        network_pane := NetworkPane{visible: false}
        perf_pane := DtPerformance{visible: false}
        sources_pane := DtSources{visible: false}
        application_pane := DtApplication{visible: false}
    }
}

#[derive(Script, ScriptHook, Widget)]
struct DevToolsTabs {
    #[source]
    source: ScriptObjectRef,
    #[deref]
    view: View,
    #[rust]
    compact: Option<bool>,
    #[rust]
    summary_visible: Option<bool>,
}
impl Widget for DevToolsTabs {
    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) {
        self.view.handle_event(cx, event, scope);
    }
    fn draw_walk(&mut self, cx: &mut Cx2d, scope: &mut Scope, walk: Walk) -> DrawStep {
        let width = cx.peek_walk_turtle(walk).size.x;
        let compact = width < 455.;
        if self.compact != Some(compact) {
            for ((_, path, _), (name, icon)) in PANES.into_iter().zip([
                ("Console", ">_"),
                ("Elements", "<>"),
                ("Network", "⇄"),
                ("Performance", "▥"),
                ("Sources", "{}"),
                ("Application", "▦"),
            ]) {
                self.view.button(cx, path).set_text(cx, if compact { icon } else { name });
            }
            self.compact = Some(compact);
        }
        let summary = width >= 545.;
        if self.summary_visible != Some(summary) {
            self.view.label(cx, ids!(tools_summary)).set_visible(cx, summary);
            self.summary_visible = Some(summary);
        }
        self.view.draw_walk(cx, scope, walk)
    }
}

fn count_label(count: usize, noun: &str) -> String {
    let plural = if count == 1 { "" } else { "s" };
    format!("{count} {noun}{plural}")
}

pub(crate) fn mark_button(cx: &mut Cx, mut button: ButtonRef, selected: bool) {
    // Focus colours follow the state too: a just-clicked pill keeps key focus,
    // and its focus face must not hide the active pill.
    if selected {
        script_apply_eval!(cx, button, {
            draw_bg +: {
                color: mod.browser_theme.dt_pill_active color_focus: mod.browser_theme.dt_pill_active
                color_hover: mod.browser_theme.dt_pill_active_hover color_down: mod.browser_theme.dt_pill_active_hover
            }
            draw_text +: {
                color: mod.browser_theme.dt_accent_text color_hover: mod.browser_theme.dt_accent_text
                color_down: mod.browser_theme.dt_accent_text color_focus: mod.browser_theme.dt_accent_text
            }
        });
    } else {
        script_apply_eval!(cx, button, {
            draw_bg +: {
                color: #0000 color_focus: #0000
                color_hover: mod.browser_theme.btn_hover color_down: mod.browser_theme.btn_down
            }
            draw_text +: {
                color: mod.browser_theme.tab_text_inactive color_hover: mod.browser_theme.tab_text
                color_down: mod.browser_theme.tab_text color_focus: mod.browser_theme.tab_text_inactive
            }
        });
    }
}

const PANES: [(DevToolsTab, &[LiveId], &[LiveId]); 6] = [
    (DevToolsTab::Console, ids!(tab_console), ids!(console_pane)),
    (DevToolsTab::Elements, ids!(tab_elements), ids!(elements_pane)),
    (DevToolsTab::Network, ids!(tab_network), ids!(network_pane)),
    (DevToolsTab::Performance, ids!(tab_perf), ids!(perf_pane)),
    (DevToolsTab::Sources, ids!(tab_sources), ids!(sources_pane)),
    (DevToolsTab::Application, ids!(tab_application), ids!(application_pane)),
];

pub(crate) struct DockState {
    right: bool,
    bottom_size: f64,
    right_size: f64,
}

impl Default for DockState {
    fn default() -> Self {
        Self { right: false, bottom_size: 280., right_size: 440. }
    }
}

impl crate::App {
    pub(crate) fn set_devtools(&mut self, cx: &mut Cx, tab: Option<DevToolsTab>) {
        if tab != Some(DevToolsTab::Elements) {
            self.set_picker(cx, false);
        }
        self.with_webview(cx, |cx, w| w.inspect_tab(cx, tab));
        if tab != Some(DevToolsTab::Network) {
            if let Some(mut pane) = self.ui.widget(cx, ids!(network_pane)).borrow_mut::<NetworkPane>() {
                pane.clear_detail(cx);
            }
        }
        let split = self.ui.splitter(cx, ids!(devtools_split));
        if tab.is_some() {
            split.set_solo(cx, None);
        }
        cx.stop_timer(std::mem::take(&mut self.storage_timer));
        if tab == Some(DevToolsTab::Application) {
            self.storage_timer = cx.start_interval(1.0);
            if let Some(mut pane) = self.ui.widget(cx, ids!(application_pane)).borrow_mut::<ApplicationPane>() {
                pane.activate();
            }
        }
        self.devtools_open = tab.is_some();
        self.focus_console_after_draw = tab == Some(DevToolsTab::Console);
        self.ui.view(cx, ids!(console_panel)).set_visible(cx, self.devtools_open);
        if tab.is_none() {
            split.set_solo(cx, Some(SplitterSide::A));
        }
        if let Some(tab) = tab {
            self.focus_omnibox_pending = false;
            self.devtools_tab = tab;
            for (kind, button, pane) in PANES {
                let active = kind == tab;
                self.ui.widget(cx, pane).set_visible(cx, active);
                let mut button = self.ui.button(cx, button);
                if active {
                    script_apply_eval!(cx, button, {draw_bg +: {active: 1.0}
                        draw_text +: {color: mod.browser_theme.tab_text color_focus: mod.browser_theme.tab_text}});
                } else {
                    script_apply_eval!(cx, button, {draw_bg +: {active: 0.0}
                        draw_text +: {color: mod.browser_theme.tab_text_inactive color_focus: mod.browser_theme.tab_text_inactive}});
                }
            }
            self.ui
                .button(cx, ids!(tools_clear))
                .set_visible(cx, matches!(tab, DevToolsTab::Console | DevToolsTab::Network | DevToolsTab::Performance));
            self.ui.label(cx, ids!(tools_summary)).set_text(cx, "");
            self.console_revision = None;
            self.ui.view(cx, ids!(log_loss)).set_visible(cx, false);
            self.refresh_devtools(cx);
        }
        if self.focus_console_after_draw {
            self.ui.text_input(cx, ids!(console_input)).set_key_focus(cx);
        } else if tab.is_none() {
            self.with_webview(cx, |cx, w| w.focus(cx));
        }
    }

    fn switch_dock(&mut self, cx: &mut Cx) {
        let split = self.ui.splitter(cx, ids!(devtools_split));
        if let Some(SplitterAlign::FromB(size)) = split.align() {
            if self.dock.right {
                self.dock.right_size = size;
            } else {
                self.dock.bottom_size = size;
            }
        }
        self.dock.right = !self.dock.right;
        let (axis, size, label) = if self.dock.right {
            (SplitterAxis::Horizontal, self.dock.right_size, "Dock ↓")
        } else {
            (SplitterAxis::Vertical, self.dock.bottom_size, "Dock →")
        };
        split.set_axis(cx, axis);
        split.set_align(cx, SplitterAlign::FromB(size));
        self.ui.button(cx, ids!(tools_dock)).set_text(cx, label);
    }

    pub(crate) fn toggle_picker(&mut self, cx: &mut Cx) {
        let active = self.with_webview(cx, |_, w| w.picker.active).unwrap_or_default();
        self.set_devtools(cx, Some(DevToolsTab::Elements));
        self.set_picker(cx, !active);
    }

    pub(crate) fn set_picker(&self, cx: &mut Cx, active: bool) {
        self.with_webview(cx, |cx, w| {
            if w.picker.active && !active {
                cx.set_cursor(MouseCursor::Default);
            }
            w.picker.active = active;
            w.highlight(cx, None);
        });
        let mut button = self.ui.button(cx, ids!(picker));
        if active {
            script_apply_eval!(cx, button, {draw_bg +: {active: 1.0}
                draw_text +: {color: mod.browser_theme.dt_accent_text color_hover: mod.browser_theme.dt_accent_text
                    color_focus: mod.browser_theme.dt_accent_text}});
        } else {
            script_apply_eval!(cx, button, {draw_bg +: {active: 0.0}
                draw_text +: {color: mod.browser_theme.tab_text_inactive color_hover: mod.browser_theme.tab_text
                    color_focus: mod.browser_theme.tab_text_inactive}});
        }
    }
    pub(crate) fn reveal_element(&mut self, cx: &mut Cx, node: u32) {
        self.set_picker(cx, false);
        self.set_devtools(cx, Some(DevToolsTab::Elements));
        let widget = self.ui.widget(cx, ids!(elements_pane));
        if let Some(mut pane) = widget.borrow_mut::<ElementsPane>() {
            pane.select_node(cx, node);
        }
        self.refresh_devtools(cx);
    }

    pub(crate) fn toggle_console(&mut self, cx: &mut Cx) {
        let open = !self.devtools_open || self.devtools_tab != DevToolsTab::Console;
        self.set_devtools(cx, open.then_some(DevToolsTab::Console));
    }

    pub(crate) fn toggle_devtools(&mut self, cx: &mut Cx) {
        self.set_devtools(cx, (!self.devtools_open).then_some(self.devtools_tab));
    }

    fn show_log_loss(&self, cx: &mut Cx, dropped: u64) {
        self.ui.view(cx, ids!(log_loss)).set_visible(cx, dropped != 0);
        if dropped == 0 { return; }
        let count = if self.devtools_tab == DevToolsTab::Network && dropped == u64::from(u32::MAX) {
            format!("{dropped}+")
        } else {
            dropped.to_string()
        };
        let noun = if dropped == 1 { "entry" } else { "entries" };
        self.ui.label(cx, ids!(loss_text)).set_text(cx, &format!("Log full · {count} older {noun} removed"));
    }

    pub(crate) fn refresh_devtools(&mut self, cx: &mut Cx) {
        if !self.devtools_open {
            return;
        }
        let summary = self.ui.label(cx, ids!(tools_summary));
        match self.devtools_tab {
            DevToolsTab::Console => {
                let node = self.with_webview(cx, |cx, w| w.devtools_inspected_node(cx)).flatten();
                let pill = self.ui.button(cx, ids!(inspected));
                pill.set_visible(cx, node.is_some());
                if let Some(n) = node {
                    pill.set_text(cx, &format!("$0 · {n}"));
                }
                let old = self.console_revision;
                let update = self
                    .with_webview(cx, |_, w| {
                        let (id, version, rows) = w.console()?;
                        if old == Some((id, version)) { return None; }
                        let evicted = w.native.as_ref()?.tabs.get(&id)?.log_evicted();
                        Some(((id, version), evicted, rows.iter().cloned().collect::<Vec<_>>()))
                    })
                    .flatten();
                if let Some((revision, evicted, rows)) = update {
                    self.show_log_loss(cx, evicted);
                    self.console_revision = Some(revision);
                    let errors = rows.iter().filter(|row| row.level == 3).count();
                    summary.set_text(cx, &format!("{} entries · {errors} errors", rows.len()));
                    if let Some(mut log) =
                        self.ui.widget(cx, ids!(console_log)).borrow_mut::<crate::chrome::ConsoleLogView>()
                    {
                        log.set_rows(cx, rows);
                    }
                }
            }
            DevToolsTab::Elements => {
                let widget = self.ui.widget(cx, ids!(elements_pane));
                self.with_webview(cx, |cx, w| {
                    let count = widget.borrow_mut::<ElementsPane>()?.refresh(cx, w)?;
                    summary.set_text(cx, &count_label(count, "element"));
                    Some(())
                });
            }
            DevToolsTab::Network => {
                let widget = self.ui.widget(cx, ids!(network_pane));
                self.with_webview(cx, |cx, w| {
                    let (count, evicted) = widget.borrow_mut::<NetworkPane>()?.refresh(cx, w)?;
                    self.show_log_loss(cx, u64::from(evicted));
                    summary.set_text(cx, &count_label(count, "request"));
                    Some(())
                });
            }
            DevToolsTab::Performance => {
                let widget = self.ui.widget(cx, ids!(perf_pane));
                self.with_webview(cx, |cx, w| widget.borrow_mut::<PerformancePane>()?.refresh(cx, w));
                summary.set_text(cx, "");
            }
            DevToolsTab::Sources => {
                let widget = self.ui.widget(cx, ids!(sources_pane));
                self.with_webview(cx, |cx, w| widget.borrow_mut::<SourcesPane>()?.refresh(cx, w));
                summary.set_text(cx, "");
            }
            DevToolsTab::Application => {
                self.refresh_application(cx, false);
                summary.set_text(cx, "");
            }
        }
    }

    pub(crate) fn refresh_application(&self, cx: &mut Cx, force: bool) {
        let widget = self.ui.widget(cx, ids!(application_pane));
        self.with_webview(cx, |cx, w| widget.borrow_mut::<ApplicationPane>()?.refresh(cx, w, force));
    }

    pub(crate) fn devtools_actions(&mut self, cx: &mut Cx, actions: &Actions) {
        if actions.iter().any(|a| a.is::<FileDialogAction>() || crate::devtools_perf::is_export_result(a)) {
            if let Some(mut pane) = self.ui.widget(cx, ids!(perf_pane)).borrow_mut::<PerformancePane>() {
                pane.finish_export(cx, actions);
            }
        }
        if self.ui.button(cx, ids!(console_btn)).clicked(actions)
            || self.ui.button(cx, ids!(menu_console)).clicked(actions)
        {
            self.set_menu_open(cx, false);
            self.toggle_devtools(cx);
            return;
        }
        if !self.devtools_open {
            return;
        }
        if self.ui.button(cx, ids!(tools_close)).clicked(actions) {
            self.set_devtools(cx, None);
            return;
        }
        if self.ui.button(cx, ids!(tools_dock)).clicked(actions) {
            self.switch_dock(cx);
            return;
        }
        if self.ui.button(cx, ids!(picker)).clicked(actions) {
            self.toggle_picker(cx);
            return;
        }
        for (tab, button, _) in PANES {
            if self.ui.button(cx, button).clicked(actions) {
                self.set_devtools(cx, Some(tab));
                return;
            }
        }
        match self.devtools_tab {
            DevToolsTab::Elements => {
                let widget = self.ui.widget(cx, ids!(elements_pane));
                self.with_webview(cx, |cx, w| {
                    if let Some(mut pane) = widget.borrow_mut::<ElementsPane>() {
                        pane.actions(cx, actions, w);
                    }
                });
                self.refresh_devtools(cx);
            }
            DevToolsTab::Console => {
                if self.ui.button(cx, ids!(tools_clear)).clicked(actions) {
                    self.with_webview(cx, |cx, w| w.clear_console(cx));
                    self.refresh_devtools(cx);
                }
                let pane = self.ui.widget(cx, ids!(console_pane));
                self.with_webview(cx, |cx, w| {
                    if let Some(mut p) = pane.borrow_mut::<crate::console::ConsolePane>() {
                        p.actions(cx, actions, w);
                    }
                });
            }
            DevToolsTab::Network => {
                let clear = self.ui.button(cx, ids!(tools_clear)).clicked(actions);
                let widget = self.ui.widget(cx, ids!(network_pane));
                self.with_webview(cx, |cx, w| {
                    if let Some(mut pane) = widget.borrow_mut::<NetworkPane>() {
                        pane.actions(cx, actions, w, clear);
                    }
                });
                self.refresh_devtools(cx);
            }
            DevToolsTab::Performance => {
                let widget = self.ui.widget(cx, ids!(perf_pane));
                let clear = self.ui.button(cx, ids!(tools_clear)).clicked(actions);
                for action in
                    actions.filter_widget_actions_cast::<crate::devtools_perf::PerfAction>(widget.widget_uid())
                {
                    if let crate::devtools_perf::PerfAction::Reveal(node) = action {
                        self.reveal_element(cx, node);
                        return;
                    }
                }
                self.with_webview(cx, |cx, w| widget.borrow_mut::<PerformancePane>()?.actions(cx, actions, w, clear));
                self.refresh_devtools(cx);
            }
            DevToolsTab::Sources => {
                let widget = self.ui.widget(cx, ids!(sources_pane));
                self.with_webview(cx, |cx, w| {
                    if let Some(mut pane) = widget.borrow_mut::<SourcesPane>() {
                        pane.actions(cx, actions, w);
                    }
                });
            }
            DevToolsTab::Application => {
                let widget = self.ui.widget(cx, ids!(application_pane));
                self.with_webview(cx, |cx, w| {
                    if let Some(mut pane) = widget.borrow_mut::<ApplicationPane>() {
                        pane.actions(cx, actions, w);
                    }
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn devtools_dock_toggle_and_splitter_solo_state() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.init_cx_os();
        let mut app = cx.with_vm(|vm| crate::App::from_script_mod(vm, <crate::App as AppMain>::script_mod));
        let panel = app.ui.widget(&cx, ids!(console_panel));
        let split = app.ui.splitter(&cx, ids!(devtools_split));
        let visits = |split: &SplitterRef| {
            let mut ids = Vec::new();
            split.borrow().unwrap().visit_cancel(&mut |id, _| {
                ids.push(id);
            });
            ids
        };
        app.set_devtools(&mut cx, None);
        assert_eq!(visits(&split), vec![id!(a)]);
        assert!(!panel.visible());
        app.toggle_console(&mut cx);
        assert!(panel.visible() && visits(&split).contains(&id!(console_panel)));
        let warning = app.ui.widget(&cx, ids!(log_loss));
        assert!(!warning.visible());
        app.show_log_loss(&mut cx, 13);
        assert!(warning.visible());
        assert!(app.ui.label(&cx, ids!(loss_text)).text().contains("13 older entries"));
        app.show_log_loss(&mut cx, 0);
        assert!(!warning.visible());
        assert!(matches!(split.align(), Some(SplitterAlign::FromB(280.))));
        split.set_align(&mut cx, SplitterAlign::FromB(318.));
        app.switch_dock(&mut cx);
        assert_eq!(split.axis(), Some(SplitterAxis::Horizontal));
        assert!(matches!(split.align(), Some(SplitterAlign::FromB(440.))));
        split.set_align(&mut cx, SplitterAlign::FromB(480.));
        app.switch_dock(&mut cx);
        assert_eq!(split.axis(), Some(SplitterAxis::Vertical));
        assert!(matches!(split.align(), Some(SplitterAlign::FromB(318.))));
        app.switch_dock(&mut cx);
        assert!(matches!(split.align(), Some(SplitterAlign::FromB(480.))));
    }
}
