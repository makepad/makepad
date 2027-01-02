//! The window manager as a module host (aicontrol.md §3): app instances
//! that run IN-PROCESS, one splash isolate each, instead of as child
//! processes.
//!
//! Creating one: allocate the isolate (the widget universe is installed
//! by the allocation itself), install the WM's system theme sheet,
//! let the module register its own families, and call `create` — all
//! inside ONE trusted entry into the isolate, so the module never holds a
//! second `&mut Cx` beside the VM. The root comes back minted in that
//! heap; the tile (`module_view.rs`) draws it; the executor answers the
//! assistant's calls through the bus's in-process leg (`ai_bus.rs`).
//!
//! Tearing one down, in order: the tile drops the root FIRST (so nothing
//! draws a widget whose heap is about to go), the instance's `shutdown`
//! runs in the isolate, the executor and the host's own root ref are
//! dropped, the isolate is freed — its script timers stop with it. What
//! the scope token does NOT yet reach — native timers, audio lanes,
//! native layers, HTTP requests the instance opened through the platform
//! — is the InstanceScope gap the next phase closes.

use makepad_app_host::ClientId;
use makepad_ai_services::wire::{ServiceCall, ServiceManifest};
use makepad_app_module::*;
use makepad_widgets::widget_async::{with_isolate, IsolateCx};
use makepad_widgets::*;
use makepad_wm_api::os_settings::HardwareAction;
use makepad_wm_api::WmRequest;
use std::collections::HashMap;
use std::sync::mpsc::Receiver;

pub struct AppInstance {
    pub client: ClientId,
    pub module: &'static dyn AppModule,
    pub vm_id: SplashVmId,
    pub scope: InstanceScope,
    /// The n-th instance of this app in this session: `sheets.2`.
    pub instance_no: u64,
    pub root: WidgetRef,
    executor: Box<dyn ServiceExecutor>,
    shutdown: Option<Box<dyn FnOnce(&mut ScriptVm)>>,
    /// Results and publications the executor sent later.
    upstream: Receiver<ModuleUpstream>,
}

impl AppInstance {
    pub fn manifest(&self) -> ServiceManifest {
        self.executor.manifest()
    }
}

/// What an instance asked of this desktop, under the client it runs as.
#[derive(Clone, Debug)]
pub(crate) struct ModuleRequest {
    pub client: ClientId,
    pub request: WmRequest,
}

/// Runs `f`, code of the instance `client`: each `WmRequest` it makes becomes a [`ModuleRequest`].
/// The host names the sender, never the module, and answers no request without a name.
/// Every call into an instance runs in here, also the ones that draw it.
pub(crate) fn as_client<C: IsolateCx, R>(cx: &mut C, client: ClientId, f: impl FnOnce(&mut C) -> R) -> R {
    let start = cx.isolate_cx().new_actions.len();
    let out = f(cx);
    let actions = &mut cx.isolate_cx().new_actions;
    // (`f` may have taken some that were there before it)
    let from = start.min(actions.len());
    for action in &mut actions[from..] {
        let Some(request) = action.downcast_ref::<WmRequest>().cloned() else { continue };
        *action = Box::new(ModuleRequest { client, request });
    }
    out
}

#[derive(Default)]
pub struct ModuleHost {
    instances: HashMap<ClientId, AppInstance>,
    next_scope: u64,
    per_app: HashMap<String, u64>,
    style: Option<desktop_style::StyleSheet>,
}

pub(crate) fn module_grants(module: &dyn AppModule) -> HostGrants {
    let mut grants = HostGrants::LOCAL_RESOURCES
        .union(HostGrants::CLIPBOARD)
        .union(HostGrants::OPEN_URL)
        .union(HostGrants::DRAG)
        .union(HostGrants::FILE_DIALOGS);
    let capabilities = module.capabilities();
    if capabilities.contains(&"net") {
        grants = grants.union(HostGrants::NETWORK);
    }
    if capabilities.contains(&"location") {
        grants = grants.union(HostGrants::DEVICE_IO);
    }
    grants
}

impl ModuleHost {
    /// Build one instance of `module` for the client id the WM gave it.
    /// `viewport` is the tile size the layout will give it.
    pub fn create(
        &mut self,
        cx: &mut Cx,
        client: ClientId,
        module: &'static dyn AppModule,
        open: ValidatedOpen,
        viewport: DVec2,
    ) -> Result<(), String> {
        if self.instances.contains_key(&client) {
            return Err(format!("client {client} already hosts an instance"));
        }
        self.next_scope += 1;
        let scope = InstanceScope::new(client, self.next_scope);
        let instance_no = {
            let n = self.per_app.entry(module.id().to_string()).or_insert(0);
            *n += 1;
            *n
        };
        // The storage jail: a namespace of the Cx storage API, one per
        // instance (§3b's mount and the web's IndexedDB sit under it).
        let storage = cx.storage(&format!("{}.{}", module.id(), instance_no));
        let (replies, upstream) = ReplySink::pair();
        let handles = InstanceHandles { scope, storage, viewport: Viewport { size: viewport }, replies };
        // With the WM's system theme sheet the isolate registers its library once, styled, as for
        // a child process (not the stock library first and the sheet's over it).
        // Linked native modules are trusted host code and load their own resources.
        let vm_id = match self.style.clone() {
            Some(sheet) => cx.alloc_splash_vm_with_grants(module_grants(module), Some(std::rc::Rc::new(move |vm: &mut ScriptVm| {
                // A live edit's reload pass keeps the sheet the isolate wears now
                // (`apply_style` may have restyled it since).
                if !vm.is_reload() {
                    desktop_style::install(vm, sheet.clone());
                }
                makepad_widgets::theme_mod(vm);
                makepad_widgets::isolate_widgets_mod(vm);
                desktop_style::apply_widgets(vm);
            }))),
            None => cx.alloc_splash_vm_with_grants(module_grants(module), None),
        };
        let parts = as_client(cx, client, |cx| cx.with_script_vm_id(vm_id, |vm| {
            module.register(vm);
            // Registered after the isolate's UI: its reload passes register it again after theirs.
            vm.keep_for_reload(id!(wm_module), move |vm| module.register(vm));
            module.create(vm, open, handles)
        }));
        log!(
            "wm: module instance {}.{} for client {} in isolate {:?} (scope {})",
            module.id(),
            instance_no,
            client,
            vm_id,
            scope
        );
        self.instances.insert(
            client,
            AppInstance {
                client,
                module,
                vm_id,
                scope,
                instance_no,
                root: parts.root,
                executor: parts.executor,
                shutdown: Some(parts.shutdown),
                upstream,
            },
        );
        Ok(())
    }

    /// After a live edit: each instance's isolate registers its UI and its module again (its
    /// reload pass, on this first entry), and its root takes them as `apply_style` applies a
    /// sheet, so the instance draws the edited code.
    pub fn follow_live_edit(&mut self, cx: &mut Cx) {
        for instance in self.instances.values_mut() {
            as_client(cx, instance.client, |cx| {
                cx.with_script_vm_id(instance.vm_id, |vm| {
                    let source = instance.root.widget_type_id().and_then(|ty| vm.heap().type_default_for_id(ty)).unwrap_or_else(|| instance.root.script_source());
                    instance.root.script_apply(vm, &Apply::ScriptReapply, &mut Scope::empty(), source.into());
                });
                instance.root.redraw(cx);
            });
        }
    }

    pub fn apply_style(&mut self,cx:&mut Cx,sheet:&desktop_style::StyleSheet) {
        self.style=Some(sheet.clone());
        for instance in self.instances.values_mut() {
            as_client(cx,instance.client,|cx| {
                cx.with_script_vm_id(instance.vm_id,|vm| {
                    desktop_style::install(vm,sheet.clone());
                    vm.with_reload(|vm| {
                        makepad_widgets::widgets_mod(vm);
                        desktop_style::apply_widgets(vm);
                        instance.module.register(vm);
                    });
                    let source=instance.root.widget_type_id().and_then(|ty|vm.heap().type_default_for_id(ty)).unwrap_or_else(||instance.root.script_source());
                    instance.root.script_apply(vm,&Apply::ScriptReapply,&mut Scope::empty(),source.into());
                });
                instance.root.redraw(cx);
            });
        }
    }

    pub fn is_module(&self, client: ClientId) -> bool {
        self.instances.contains_key(&client)
    }

    /// Whether this desktop does `action` for `client`. Only System Settings clears the Relax cache:
    /// it is a module this desktop made, so no hosted process or domain can pass for it.
    pub fn may_ask(&self, client: ClientId, action: &HardwareAction) -> bool {
        *action != HardwareAction::ClearCache || self.get(client).is_some_and(|i| i.module.id() == crate::mobile::SETTINGS_APP)
    }

    /// Every hosted instance.
    pub fn instances(&self) -> impl Iterator<Item = &AppInstance> {
        self.instances.values()
    }
    pub fn get(&self, client: ClientId) -> Option<&AppInstance> {
        self.instances.get(&client)
    }

    pub fn len(&self) -> usize {
        self.instances.len()
    }

    pub fn is_empty(&self) -> bool {
        self.instances.is_empty()
    }

    /// An event the desktop makes for one instance (the phone's keys, its back, its face), past the
    /// tile and to its root. False: `client` is no instance.
    pub fn send_event(&self, cx: &mut Cx, client: ClientId, event: &Event) -> bool {
        let Some(AppInstance { vm_id, root, .. }) = self.get(client) else { return false };
        as_client(cx, client, |cx| with_isolate(cx, *vm_id, |cx| root.handle_event(cx, event, &mut Scope::empty())));
        true
    }

    /// One of the assistant's calls, to the instance's executor.
    pub fn execute(&mut self, cx: &mut Cx, client: ClientId, call: &ServiceCall) -> Option<ExecOutcome> {
        let instance = self.instances.get_mut(&client)?;
        Some(as_client(cx, client, |cx| instance.executor.execute(cx, call)))
    }

    pub fn cancel(&mut self, cx: &mut Cx, client: ClientId, call_id: &str) {
        if let Some(instance) = self.instances.get_mut(&client) {
            as_client(cx, client, |cx| instance.executor.cancel(cx, call_id));
        }
    }

    pub fn subscribe(
        &mut self,
        cx: &mut Cx,
        client: ClientId,
        sub_id: &str,
        topic: &str,
        filter: Option<&str>,
    ) {
        if let Some(instance) = self.instances.get_mut(&client) {
            as_client(cx, client, |cx| instance.executor.subscribe(cx, sub_id, topic, filter));
        }
    }

    pub fn unsubscribe(&mut self, cx: &mut Cx, client: ClientId, sub_id: &str) {
        if let Some(instance) = self.instances.get_mut(&client) {
            as_client(cx, client, |cx| instance.executor.unsubscribe(cx, sub_id));
        }
    }

    pub fn chat_open(&mut self, cx: &mut Cx, open: bool) {
        for instance in self.instances.values_mut() {
            as_client(cx, instance.client, |cx| instance.executor.chat_open(cx, open));
        }
    }

    /// Every result or publication an executor sent later, with its client.
    pub fn drain_upstream(&mut self) -> Vec<(ClientId, ModuleUpstream)> {
        let mut out = Vec::new();
        for (client, instance) in &self.instances {
            while let Ok(message) = instance.upstream.try_recv() {
                out.push((*client, message));
            }
        }
        out
    }

    /// End the instance: its shutdown runs in its isolate, then the isolate
    /// is freed. The caller has already cleared the tile's root.
    pub fn teardown(&mut self, cx: &mut Cx, client: ClientId) -> bool {
        let Some(mut instance) = self.instances.remove(&client) else {
            return false;
        };
        if let Some(shutdown) = instance.shutdown.take() {
            // A shutdown that panics (an instance already broken — the
            // reason it is being torn down) must not stop the teardown:
            // the isolate is freed either way.
            let vm_id = instance.vm_id;
            let ended = as_client(cx, client, |cx| std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                cx.with_script_vm_id(vm_id, |vm| shutdown(vm))
            })));
            if ended.is_err() {
                error!("wm: module instance {}.{} panicked in shutdown; freeing its isolate anyway", instance.module.id(), instance.instance_no);
            }
        }
        let vm_id = instance.vm_id;
        let label = format!("{}.{}", instance.module.id(), instance.instance_no);
        // The last refs into the isolate's heap go before the heap does.
        drop(instance);
        cx.free_splash_vm(vm_id);
        log!("wm: module instance {label} torn down; isolate {vm_id:?} freed");
        true
    }
}

#[cfg(test)]
mod tests {
    use makepad_widgets::*;

    #[test]
    fn module_grants_follow_declared_capabilities_and_exclude_shell_nav_layers() {
        use makepad_app_module::*;

        struct Stub(&'static [&'static str]);
        impl AppModule for Stub {
            fn id(&self) -> &'static str { "stub" }
            fn label(&self) -> &'static str { "Stub" }
            fn register(&self, _: &mut ScriptVm) {}
            fn open_schema(&self) -> OpenSchema { OpenSchema::new(1) }
            fn create(&self, _: &mut ScriptVm, _: ValidatedOpen, _: InstanceHandles) -> InstanceParts {
                unreachable!("checking declarations never creates an instance")
            }
            fn capabilities(&self) -> &'static [&'static str] { self.0 }
        }

        let base = HostGrants::LOCAL_RESOURCES.union(HostGrants::CLIPBOARD)
            .union(HostGrants::OPEN_URL).union(HostGrants::DRAG).union(HostGrants::FILE_DIALOGS);
        let forbidden = HostGrants::DESKTOP_SHELL.union(HostGrants::BROWSER_NAV).union(HostGrants::NATIVE_LAYERS);
        for (module, extra) in [
            (Stub(&[]), HostGrants::NONE),
            (Stub(&["storage"]), HostGrants::NONE),
            (Stub(&["net"]), HostGrants::NETWORK),
            (Stub(&["location"]), HostGrants::DEVICE_IO),
            (Stub(&["storage", "location", "net"]), HostGrants::NETWORK.union(HostGrants::DEVICE_IO)),
        ] {
            let grants = super::module_grants(&module);
            assert!(grants.intersection(forbidden).is_empty(), "WM-only powers escaped to {:?}", module.0);
            assert_eq!(grants, base.union(extra), "exact grants for {:?}", module.0);
        }
    }

    #[test]
    fn only_system_settings_clears_the_relax_cache() {
        use super::{as_client, HardwareAction, ModuleHost, ModuleRequest, WmRequest};
        use crate::module_view::MpModuleView;
        use makepad_app_module::*;
        use makepad_app_settings::SETTINGS_MODULE;

        /// Another app, with the very page of System Settings.
        struct Other;
        impl AppModule for Other {
            fn id(&self) -> &'static str { "sheets" }
            fn label(&self) -> &'static str { "Settings" }
            fn register(&self, vm: &mut ScriptVm) { SETTINGS_MODULE.register(vm) }
            fn open_schema(&self) -> OpenSchema { SETTINGS_MODULE.open_schema() }
            fn create(&self, vm: &mut ScriptVm, open: ValidatedOpen, handles: InstanceHandles) -> InstanceParts {
                SETTINGS_MODULE.create(vm, open, handles)
            }
            fn capabilities(&self) -> &'static [&'static str] { &[] }
        }
        static OTHER: Other = Other;

        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(|vm| {
            makepad_widgets::script_mod(vm);
            vm.eval(makepad_widgets::makepad_script::script! { mod.wm_theme = { background: #000 } true });
            crate::module_view::script_mod(vm);
        });
        let mut host = ModuleHost { style: Some(desktop_style::StyleSheet::load(desktop_style::DesktopStyle::Macos.sheet(false))), ..Default::default() };
        let modules: [(_, &'static dyn AppModule); 2] = [(1, &SETTINGS_MODULE), (2, &OTHER)];
        for (client, module) in modules {
            let open = module.open_schema().empty_open().unwrap();
            host.create(&mut cx, client, module, open, dvec2(920.0, 640.0)).unwrap();
        }
        let may = |action: HardwareAction| [1, 2, 3].map(|client| host.may_ask(client, &action));
        assert_eq!(may(HardwareAction::ClearCache), [true, false, false], "client 3 is a hosted process");
        assert_eq!(may(HardwareAction::Watch(true)), [true; 3]);

        // Both are open, and each request carries the client of the tile it came from.
        let mut asked = Vec::new();
        for client in [1, 2] {
            let (vm_id, root) = host.get(client).map(|i| (i.vm_id, i.root.clone())).unwrap();
            let mut view = cx.with_vm(|vm| MpModuleView::script_from_value(vm, NIL));
            view.set_root(&mut cx, client, vm_id, root);
            let actions = cx.capture_actions(|cx| view.handle_event(cx, &Event::Signal, &mut Scope::empty()));
            assert!(!actions.iter().any(|a| a.downcast_ref::<WmRequest>().is_some()), "a request without its sender");
            asked.extend(actions.iter().filter_map(|a| a.downcast_ref::<ModuleRequest>().cloned()));
        }
        assert!(matches!(&asked[..], [ModuleRequest { client: 1, request: WmRequest::SettingsGet }, ModuleRequest { client: 2, request: WmRequest::SettingsGet }]), "{asked:?}");
        let clear = WmRequest::SettingsApply { patch_json: HardwareAction::ClearCache.to_json() };
        let actions = cx.capture_actions(|cx| as_client(cx, 2, |cx| cx.action(clear)));
        let ModuleRequest { client, request: WmRequest::SettingsApply { patch_json } } = actions[0].downcast_ref::<ModuleRequest>().unwrap() else { panic!("{actions:?}") };
        assert!(!host.may_ask(*client, &HardwareAction::from_json(patch_json).unwrap()), "System Settings is open, but did not ask");
    }

    /// Whatever the desktop calls in an instance, what it asks there carries its client.
    #[test]
    fn every_call_into_a_module_names_its_sender() {
        use super::{ModuleHost, ModuleRequest, ServiceCall, ServiceManifest, WmRequest};
        use crate::module_view::MpModuleView;
        use makepad_app_module::*;

        fn ask(cx: &mut Cx, title: &str) { cx.action(WmRequest::Title { title: title.into() }) }

        // (a registered type: a restyle applies to it, and drops a root of any other)
        #[derive(Script, ScriptHook, WidgetRegister)]
        struct Root {
            #[uid]
            uid: WidgetUid,
            #[source]
            source: ScriptObjectRef,
        }
        impl WidgetNode for Root {
            fn widget_uid(&self) -> WidgetUid { self.uid }
            fn walk(&mut self, _: &mut Cx) -> Walk { Walk::default() }
            fn area(&self) -> Area { Area::Empty }
            fn redraw(&mut self, cx: &mut Cx) { ask(cx, "redraw") }
        }
        impl Widget for Root {
            fn handle_event(&mut self, cx: &mut Cx, _: &Event, _: &mut Scope) { ask(cx, "event") }
            fn draw_walk(&mut self, cx: &mut Cx2d, _: &mut Scope, _: Walk) -> DrawStep {
                ask(cx, "draw");
                DrawStep::done()
            }
        }
        struct Tools;
        impl ServiceExecutor for Tools {
            fn manifest(&self) -> ServiceManifest { ServiceManifest::default() }
            fn execute(&mut self, cx: &mut Cx, _: &ServiceCall) -> ExecOutcome { ask(cx, "execute"); ExecOutcome::Pending }
            fn cancel(&mut self, cx: &mut Cx, _: &str) { ask(cx, "cancel") }
            fn subscribe(&mut self, cx: &mut Cx, _: &str, _: &str, _: Option<&str>) { ask(cx, "subscribe") }
            fn unsubscribe(&mut self, cx: &mut Cx, _: &str) { ask(cx, "unsubscribe") }
            fn chat_open(&mut self, cx: &mut Cx, _: bool) { ask(cx, "chat") }
        }
        struct Asks;
        impl AppModule for Asks {
            fn id(&self) -> &'static str { "asks" }
            fn label(&self) -> &'static str { "Asks" }
            fn register(&self, _: &mut ScriptVm) {}
            fn open_schema(&self) -> OpenSchema { OpenSchema::new(1) }
            fn create(&self, vm: &mut ScriptVm, _: ValidatedOpen, _: InstanceHandles) -> InstanceParts {
                ask(vm.cx_mut(), "create");
                let root = Root::register_widget(vm);
                InstanceParts {
                    root: WidgetRef::script_from_value(vm, root),
                    executor: Box::new(Tools),
                    shutdown: Box::new(|vm| {
                        ask(vm.cx_mut(), "shutdown");
                        panic!("a shutdown that fails still asked");
                    }),
                }
            }
            fn capabilities(&self) -> &'static [&'static str] { &[] }
        }
        static ASKS: Asks = Asks;

        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(|vm| {
            makepad_widgets::script_mod(vm);
            vm.eval(makepad_widgets::makepad_script::script! { mod.wm_theme = { background: #000 } true });
            crate::module_view::script_mod(vm);
        });
        let mut host = ModuleHost::default();
        let actions = cx.capture_actions(|cx| {
            let host = &mut host;
            host.create(cx, 7, &ASKS, ASKS.open_schema().empty_open().unwrap(), dvec2(300.0, 200.0)).unwrap();
            let call = ServiceCall { call_id: "1".into(), tool: "x".into(), args: "{}".into(), caller: None, origin: makepad_ai_services::wire::CallOrigin::Conversation };
            host.execute(cx, 7, &call).unwrap();
            host.cancel(cx, 7, "1");
            host.subscribe(cx, 7, "s", "t", None);
            host.unsubscribe(cx, 7, "s");
            host.chat_open(cx, true);
            assert!(host.send_event(cx, 7, &Event::Signal) && !host.send_event(cx, 8, &Event::Signal));
            host.follow_live_edit(cx);
            host.apply_style(cx, &desktop_style::StyleSheet::load(desktop_style::DesktopStyle::Macos.sheet(false)));

            let (vm_id, root) = host.get(7).map(|i| (i.vm_id, i.root.clone())).unwrap();
            let mut view = cx.with_vm(|vm| MpModuleView::script_from_value(vm, NIL));
            view.set_root(cx, 7, vm_id, root);
            let view = WidgetRef::new_with_inner(Box::new(view));
            ui_checks::UiCheckTarget::new(cx).draw(cx, &view, dvec2(300.0, 200.0));
            view.borrow_mut::<MpModuleView>().unwrap().clear_root(cx);
            assert!(host.teardown(cx, 7));
        });
        assert!(!actions.iter().any(|a| a.downcast_ref::<WmRequest>().is_some()), "a request without its sender");
        let mut asked: Vec<_> = actions.iter().filter_map(|a| a.downcast_ref::<ModuleRequest>()).map(|r| match r {
            ModuleRequest { client: 7, request: WmRequest::Title { title } } => title.as_str(),
            other => panic!("{other:?}"),
        }).collect();
        asked.dedup();
        assert_eq!(asked, ["create", "redraw", "execute", "cancel", "subscribe", "unsubscribe", "chat", "event", "redraw", "draw", "shutdown"]);
    }

    /// `self:` inside a script module names the crate that module was
    /// written in, wherever it evaluates: the shell's icons stay the WM's
    /// in the main heap, and a widgets theme evaluated in a fresh isolate
    /// registers the widgets crate's files — never apps/wm's — under that
    /// isolate's own heap, resolvable by (heap, handle) alone.
    #[test]
    fn self_resources_name_their_own_crate_in_the_host_and_in_an_isolate() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(|vm| {
            makepad_widgets::script_mod(vm);
            crate::shell::ui::script_mod(vm);
        });
        let main = cx.with_vm(|vm| vm.heap_key());
        let wm_icon = "libs/shell_kit/resources/icons/menu.svg".replace('/', std::path::MAIN_SEPARATOR_STR);
        let (path, handle) = {
            let resources = cx.script_data.resources.resources.borrow();
            let res = resources.iter().find(|r| r.abs_path.ends_with(&wm_icon)).expect("the shell's menu glyph is registered");
            let (_, handle) = res.handles.iter().copied().find(|(heap, _)| *heap == main).expect("by the main heap");
            (res.abs_path.clone(), handle)
        };
        assert!(std::path::Path::new(&path).is_file(), "{path}");
        assert_eq!(cx.get_resource_abs_path(main, handle).as_deref(), Some(path.as_str()));
        // A fresh isolate: the widgets' iOS theme registers the widgets
        // crate's own fonts and icons, none of them under apps/wm.
        let vm_id = cx.alloc_splash_vm_with_grants(HostGrants::LOCAL_RESOURCES, None);
        let isolate = cx.with_script_vm_id(vm_id, |vm| {
            desktop_style::install(vm, desktop_style::StyleSheet::load(desktop_style::DesktopStyle::Ios.sheet(false)));
            vm.with_reload(makepad_widgets::widgets_mod);
            vm.heap_key()
        });
        assert_ne!(isolate, main);
        let resources = cx.script_data.resources.resources.borrow();
        let isolate_paths: Vec<&str> = resources.iter().filter(|r| r.handles.iter().any(|(heap, _)| *heap == isolate)).map(|r| r.abs_path.as_str()).collect();
        assert!(!isolate_paths.is_empty(), "the theme registered resources in the isolate");
        assert!(isolate_paths.iter().all(|p| !p.contains(&"apps/wm/".replace('/', std::path::MAIN_SEPARATOR_STR))), "{isolate_paths:?}");
        assert!(isolate_paths.iter().any(|p| p.contains(&"widgets/".replace('/', std::path::MAIN_SEPARATOR_STR))), "{isolate_paths:?}");
        // The isolate's handle values overlap the main heap's; the pair keeps them apart.
        for res in resources.iter() {
            for (heap, handle) in &res.handles {
                if *heap == isolate {
                    if let Some(other) = cx.get_resource_abs_path(main, *handle) {
                        assert!(other != res.abs_path || res.handles.contains(&(main, *handle)));
                    }
                }
            }
        }
    }
}
