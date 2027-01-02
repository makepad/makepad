#![forbid(unsafe_code)]
//! The panels a session may never open: each is registered and built when it is first asked for.
//! Until then its place in the window is an empty, hidden [`LazyPanel`], and looking the panel up
//! finds nothing.

use makepad_widgets::*;

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*

    mod.widgets.LazyPanel = #(LazyPanel::register_widget(vm)){
        visible: false width: Fill height: Fill flow: Overlay
    }
}

struct Panel {
    name: LiveId,
    /// The [`LazyPanel`] in the window that holds it.
    slot: LiveId,
    /// Registers the panel's modules and returns it as the window's script would name it.
    define: fn(&mut ScriptVm) -> ScriptValue,
}

const PANELS: [Panel; 7] = [
    Panel { name: id!(console_panel), slot: id!(console_slot), define: |vm| {
        for module in [crate::theme::script_mod, crate::console::script_mod, crate::devtools_styles::script_mod,
            crate::devtools_dom::script_mod, crate::devtools_network::script_mod, crate::devtools_application::script_mod,
            crate::devtools_perf::script_mod, crate::devtools_sources::script_mod, crate::devtools::script_mod] { module(vm); }
        script_eval!(vm, {use mod.widgets.* MpDevToolsPanel{}})
    } },
    Panel { name: id!(settings_layer), slot: id!(settings_slot), define: |vm| {
        crate::settings_page::script_mod(vm);
        script_eval!(vm, {use mod.widgets.* SettingsLayer{}})
    } },
    Panel { name: id!(download_layer), slot: id!(download_slot), define: |vm| {
        makepad_file_preview::script_mod(vm);
        crate::downloads::script_mod(vm);
        script_eval!(vm, {use mod.widgets.* DownloadLayer{}})
    } },
    Panel { name: id!(print_sheet), slot: id!(print_slot), define: |vm| {
        makepad_print_ui::script_mod(vm);
        script_eval!(vm, {use mod.widgets.* PrintSheet{}})
    } },
    Panel { name: id!(find_bar_layer), slot: id!(find_bar_slot), define: |vm| {
        crate::find_bar::script_mod(vm);
        script_eval!(vm, {use mod.widgets.* FindBarLayer{}})
    } },
    Panel { name: id!(site_perms_layer), slot: id!(site_perms_slot), define: |vm| {
        crate::site_perms_ui::script_mod(vm);
        script_eval!(vm, {use mod.widgets.* SitePermsLayer{}})
    } },
    // Its module has the toolbar's pills too, so it is registered already.
    Panel { name: id!(media_prompt_layer), slot: id!(media_prompt_slot), define: |vm| {
        script_eval!(vm, {use mod.widgets.* MediaPromptLayer{}})
    } },
];

#[derive(Script, Widget)]
pub struct LazyPanel {
    #[source]
    source: ScriptObjectRef,
    #[deref]
    view: View,
    #[rust]
    panel: Option<(&'static Panel, WidgetRef)>,
}

impl ScriptHook for LazyPanel {
    fn on_after_apply(&mut self, vm: &mut ScriptVm, apply: &Apply, scope: &mut Scope, _value: ScriptValue) {
        // A restyle or an edit reaches a panel through its definition, as it does the window's own widgets.
        let Some((panel, widget)) = self.panel.as_mut().filter(|_| !apply.is_eval()) else { return };
        let value = (panel.define)(vm);
        widget.script_apply(vm, apply, scope, value);
        self.view.visible = true;
    }
}

impl Widget for LazyPanel {
    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) { self.view.handle_event(cx, event, scope); }

    fn draw_walk(&mut self, cx: &mut Cx2d, scope: &mut Scope, walk: Walk) -> DrawStep { self.view.draw_walk(cx, scope, walk) }
}

impl LazyPanel {
    fn build(&mut self, cx: &mut Cx, panel: &'static Panel) {
        if self.panel.is_some() { return; }
        let widget = cx.with_vm(|vm| {
            let value = (panel.define)(vm);
            WidgetRef::script_from_value(vm, value)
        });
        // The window's own resources were loaded before its modules' could be known.
        cx.load_all_script_resources();
        self.view.children.push((panel.name, widget.clone()));
        self.panel = Some((panel, widget.clone()));
        self.view.set_visible(cx, true);
        cx.widget_tree_insert_child_deep(self.view.widget_uid(), panel.name, widget);
    }
}

/// Builds panel `name` unless it is there already. Every way to open one comes through here.
pub fn ensure(cx: &mut Cx, ui: &WidgetRef, name: LiveId) {
    let panel = PANELS.iter().find(|p| p.name == name).expect("a panel of the window");
    if let Some(mut slot) = ui.widget(cx, &[panel.slot]).borrow_mut::<LazyPanel>() { slot.build(cx, panel); }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::App;

    #[test]
    fn a_panel_is_built_once_in_its_place_and_follows_a_restyle() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.init_cx_os();
        let mut app = cx.with_vm(|vm| App::from_script_mod(vm, <App as AppMain>::script_mod));
        assert!(cx.with_vm(|vm| vm.take_errors()).is_empty());
        for panel in &PANELS {
            assert!(app.ui.widget(&cx, &[panel.name]).is_empty(), "{} waits to be opened", panel.name);
            ensure(&mut cx, &app.ui, panel.name);
            let errors = cx.with_vm(|vm| vm.take_errors());
            assert!(errors.is_empty(), "{}: {errors:?}", panel.name);
            let built = app.ui.widget(&cx, &[panel.name]).widget_uid();
            assert!(!app.ui.widget(&cx, &[panel.slot, panel.name]).is_empty(), "{} is in its slot", panel.name);
            ensure(&mut cx, &app.ui, panel.name);
            assert_eq!(app.ui.widget(&cx, &[panel.name]).widget_uid(), built, "{} is built once", panel.name);
        }
        let title = app.ui.label(&cx, ids!(settings_title));
        let ink = title.borrow().unwrap().draw_text.color;
        title.borrow_mut().unwrap().draw_text.color = vec4(1., 0., 1., 1.);
        cx.with_vm(|vm| {
            let value = <App as AppMain>::script_mod(vm);
            app.script_apply(vm, &Apply::ScriptReapply, &mut Scope::empty(), value);
        });
        assert!(cx.with_vm(|vm| vm.take_errors()).is_empty());
        assert_eq!(title.borrow().unwrap().draw_text.color, ink, "the panel that is there takes the style again");
        assert_eq!(app.ui.label(&cx, ids!(settings_title)).widget_uid(), title.widget_uid());
        for panel in &PANELS { assert!(app.ui.widget(&cx, &[panel.slot]).visible(), "{} stays in the window", panel.name); }
    }
}
