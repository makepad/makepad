//! codedb as a module: the app a host seats in a tile in-process, and its two
//! tools on the AI bus.

use crate::view::CodeDbView;
use makepad_ai_services::wire::{Risk, ServiceCall, ServiceManifest, ToolDef, ToolResult};
use makepad_app_module::*;
use makepad_widgets::*;

pub struct CodeDbModule;

/// The one linked instance of the module description: immutable, no state.
pub static CODEDB_MODULE: CodeDbModule = CodeDbModule;

pub fn service_manifest() -> ServiceManifest {
    ServiceManifest::new(
        "codedb",
        "CodeDB",
        "A read-only viewer of the checked program's semantic index. Read what the person is looking at, or point the viewer at an item.",
    )
    .with_tool(ToolDef::new(
        "state",
        "The loaded package, the selected item's key and path, the view mode and the slice token budget.",
        r#"{"type":"object","properties":{}}"#,
        Risk::Read,
    ))
    .with_tool(ToolDef::new(
        "select",
        "Show an item (key, path or unique suffix), optionally in a mode: inspector, graph, slice or audit.",
        r#"{"type":"object","properties":{"symbol":{"type":"string"},"mode":{"type":"string"}},"required":["symbol"]}"#,
        Risk::Act,
    ))
}

impl AppModule for CodeDbModule {
    fn id(&self) -> &'static str {
        "codedb"
    }

    fn label(&self) -> &'static str {
        "CodeDB"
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
            CodeDbView {}
        });
        let root = WidgetRef::script_from_value(vm, value);
        let shutdown_root = root.clone();
        InstanceParts {
            root: root.clone(),
            executor: Box::new(CodeDbExecutor { root }),
            shutdown: Box::new(move |vm| {
                if let Some(mut view) = shutdown_root.borrow_mut::<CodeDbView>() {
                    view.shutdown(vm.cx_mut());
                }
            }),
        }
    }

    fn capabilities(&self) -> &'static [&'static str] {
        &["clipboard"]
    }
}

struct CodeDbExecutor {
    root: WidgetRef,
}

impl ServiceExecutor for CodeDbExecutor {
    fn manifest(&self) -> ServiceManifest {
        service_manifest()
    }

    fn execute(&mut self, cx: &mut Cx, call: &ServiceCall) -> ExecOutcome {
        match self.root.borrow_mut::<CodeDbView>() {
            Some(mut view) => view.ai_execute(cx, call),
            None => ExecOutcome::Done(ToolResult::unavailable(&call.call_id, "the viewer is gone")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{model::Tree, view::Mode};
    use makepad_ai_services::wire::CallOrigin;
    use makepad_strict_json as json;

    #[test]
    fn the_tools_read_the_view_and_select_an_item() {
        assert_eq!((CODEDB_MODULE.id(), CODEDB_MODULE.label()), ("codedb", "CodeDB"));
        let tools: Vec<(String, Risk)> = service_manifest().tools.into_iter().map(|t| (t.name, t.risk)).collect();
        assert_eq!(tools, [("state".to_owned(), Risk::Read), ("select".to_owned(), Risk::Act)]);

        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.init_cx_os();
        let root = cx.with_vm(|vm| {
            makepad_widgets::script_mod(vm);
            crate::script_mod(vm);
            let value = script_eval!(vm, {
                use mod.widgets.*
                CodeDbView {}
            });
            WidgetRef::script_from_value(vm, value)
        });
        root.borrow_mut::<CodeDbView>().unwrap().start(&mut cx, crate::worker::tests::Fixture);
        let mut executor = CodeDbExecutor { root: root.clone() };
        let mut call = |tool: &str, args: &str| {
            let call = ServiceCall { call_id: "1".into(), tool: tool.into(), args: args.into(), caller: None, origin: CallOrigin::Conversation };
            let ExecOutcome::Done(result) = executor.execute(&mut cx, &call) else { panic!("pending") };
            result
        };
        assert!(call("select", r#"{"symbol":"restore"}"#).text.contains("no package index"));
        {
            let mut view = root.borrow_mut::<CodeDbView>().unwrap();
            view.state.package = "trash".into();
            view.state.set_tree(Tree::parse(crate::model::fixture::TREE).unwrap(), 1.0);
        }
        assert!(call("select", r#"{"symbol":"restore","mode":"graph"}"#).text.ends_with("TrashStore::restore"));
        let state = json::parse(call("state", "{}").text.as_bytes()).unwrap();
        assert_eq!(state.get("mode").and_then(|v| v.as_str()), Some(Mode::Graph.name()));
        assert_eq!(state.get("selected_key").and_then(|v| v.as_str()), Some("00000000000000000000000000000005"));
        assert_eq!(state.get("budget_tokens").and_then(|v| v.as_u64()), Some(4000));
    }
}
