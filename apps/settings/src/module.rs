//! Settings as a module, and the two tools both hosts offer the assistant.

use crate::app::SettingsView;
use crate::panes::Pane;
use makepad_ai_services::wire::{Risk, ServiceCall, ServiceManifest, ToolDef, ToolResult};
use makepad_app_module::*;
use makepad_widgets::makepad_micro_serde::*;
use makepad_widgets::widget_async::{current_splash_vm_id, with_isolate};
use makepad_widgets::*;

pub struct SettingsModule;

pub static SETTINGS_MODULE: SettingsModule = SettingsModule;

impl AppModule for SettingsModule {
    fn id(&self) -> &'static str {
        "settings"
    }

    fn label(&self) -> &'static str {
        "System Settings"
    }

    fn register(&self, vm: &mut ScriptVm) {
        crate::script_mod(vm);
    }

    fn open_schema(&self) -> OpenSchema {
        OpenSchema::new(1)
    }

    fn create(&self, vm: &mut ScriptVm, _open: ValidatedOpen, _handles: InstanceHandles) -> InstanceParts {
        let value = script_eval!(vm, {
            use mod.widgets.*
            SettingsView {}
        });
        let root = WidgetRef::script_from_value(vm, value);
        if let Some(mut view) = root.borrow_mut::<SettingsView>() {
            view.in_module = true;
        }
        let vm_id = vm.with_cx_mut(current_splash_vm_id);
        InstanceParts {
            root: root.clone(),
            executor: Box::new(SettingsExecutor { root, vm_id }),
            shutdown: Box::new(|_| {}),
        }
    }

    fn capabilities(&self) -> &'static [&'static str] {
        &[]
    }
}

pub fn manifest() -> ServiceManifest {
    // not "settings": that name is the desktop's own service (apps/wm)
    ServiceManifest::new("settings_window", "Settings Window", "The settings window that is open.")
        .with_tool(ToolDef::new(
            "state",
            "The open pane, whether the desktop answers, the style, appearance and wallpaper.",
            r#"{"type":"object","properties":{},"additionalProperties":false}"#,
            Risk::Read,
        ))
        .with_tool(ToolDef::new(
            "open_pane",
            "Show one pane of the settings.",
            r#"{"type":"object","properties":{"pane":{"type":"string","enum":["wallpaper","menubar","dock","displays","sound","network","printers","storage","privacy","general"]}},"required":["pane"],"additionalProperties":false}"#,
            Risk::Act,
        ))
}

#[derive(DeJson)]
struct OpenPane {
    pane: String,
}

/// Answers one tool call on the view.
pub fn answer(cx: &mut Cx, view: &mut SettingsView, call: &ServiceCall) -> ToolResult {
    match call.tool.as_str() {
        "state" => ToolResult::ok(&call.call_id, view.summary(), ""),
        "open_pane" => match OpenPane::deserialize_json(&call.args).ok().and_then(|a| Pane::from_name(&a.pane)) {
            Some(pane) => {
                view.open_pane(cx, pane);
                ToolResult::ok(&call.call_id, view.summary(), format!("opened {}", pane.title()))
            }
            None => ToolResult::refused(&call.call_id, "no such pane"),
        },
        other => ToolResult::refused(&call.call_id, format!("no tool {other}")),
    }
}

struct SettingsExecutor {
    root: WidgetRef,
    vm_id: SplashVmId,
}

impl ServiceExecutor for SettingsExecutor {
    fn manifest(&self) -> ServiceManifest {
        manifest()
    }

    fn execute(&mut self, cx: &mut Cx, call: &ServiceCall) -> ExecOutcome {
        let result = self
            .root
            .borrow_mut::<SettingsView>()
            .map(|mut view| with_isolate(cx, self.vm_id, |cx| answer(cx, &mut view, call)))
            .unwrap_or_else(|| ToolResult::unavailable(&call.call_id, "the settings window is gone"));
        ExecOutcome::Done(result)
    }
}
